//! What the app asks of groups, and how devices get into them (M9 design 8.1, 8.2, 8.4): what an
//! answer to an invite brought, the group lists of this account's own devices, requests that nobody
//! granted, and account records that changed.
//!
//! What a device still has to do to get in is in its rows (`group_store::join`). This only looks at
//! them again, at the actor's ticks. A device whose branch lost gets into the other one the same way.
use super::*;
use crate::group::service::{GroupRequest, GroupResponse};
use crate::group::wire::MyGroup;
use crate::message::group_store::join::Times;
use sha2::{Digest, Sha256};

impl Manager {
    fn group_times(&self) -> Times {
        Times {
            now: self.schedule_now(),
            wall: self.services.clock.wall_ms(),
        }
    }

    pub(in crate::account::manager) async fn group_asked(
        &mut self,
        asked: GroupRequest,
        request: Request,
    ) -> Result<GroupResponse, CoreError> {
        let wall = self.services.clock.wall_ms();
        let (group, op) = match asked {
            GroupRequest::Create {
                title,
                name,
                invite,
            } => {
                let op = GroupDbOp::Create {
                    title,
                    name,
                    invite,
                    wall,
                };
                (NO_GROUP, op)
            }
            GroupRequest::Invite(group, peers) => (group, GroupDbOp::Invite { peers, wall }),
            GroupRequest::Card(key) => (key.conversation, GroupDbOp::Card { key, wall }),
            GroupRequest::Join(key, name) => {
                let op = GroupDbOp::Accept {
                    key,
                    name,
                    at: self.group_times(),
                    reach: self.group_reach(),
                };
                (key.conversation, op)
            }
            GroupRequest::Decline(key) => (key.conversation, GroupDbOp::Decline { key, wall }),
            GroupRequest::View(group) => (group, GroupDbOp::View { wall }),
            GroupRequest::Leave(group) => {
                self.load_groups(request).await?;
                let linked = self.is_met(group);
                (group, GroupDbOp::Leave { linked, wall })
            }
            GroupRequest::Remove(group, peer) => (group, GroupDbOp::Remove { peer, wall }),
            GroupRequest::Rename(group, title) => (group, GroupDbOp::Rename { title, wall }),
            GroupRequest::Text(group, id, body) => {
                let now = self.schedule_now();
                let op = GroupDbOp::Write {
                    id,
                    body,
                    now,
                    wall,
                };
                (group, op)
            }
            GroupRequest::Read(group, lamport) => (group, GroupDbOp::Read { lamport }),
        };
        Ok(match self.groups_db(group, op, request).await? {
            GroupDbReply::Created { group, .. } => {
                self.group_spread(group, Vec::new(), request).await;
                GroupResponse::Group(group)
            }
            GroupDbReply::Accepted { group, news } => {
                self.queue_changed();
                self.group_spread(group, news.entries, request).await;
                GroupResponse::Group(group)
            }
            GroupDbReply::Mended(news) => {
                self.group_spread(group, news.entries, request).await;
                GroupResponse::Done
            }
            GroupDbReply::Card(card) => GroupResponse::Card(card),
            GroupDbReply::View(view) => GroupResponse::View(*view),
            GroupDbReply::Written(text) => {
                self.group_has_more(group);
                GroupResponse::Text(text)
            }
            GroupDbReply::Read(items) => {
                self.group_has_more(group);
                if !items.is_empty() {
                    self.push_read_clear();
                }
                self.publish_notify(items);
                GroupResponse::Done
            }
            _ => GroupResponse::Done,
        })
    }

    /// An answer to an invite of this account put these into the group's log. If this fails, they
    /// are applied at the next start, and the others get them with a `Hello`.
    pub(in crate::account::manager) async fn group_answered(
        &mut self,
        from: PeerId,
        (group, entries): (GroupId, Vec<EntryHash>),
        request: Request,
    ) {
        let wall = self.services.clock.wall_ms();
        let settled = self.groups_db(group, GroupDbOp::Settle { wall }, request);
        if settled.await.is_err() {
            return;
        }
        self.group_spread(group, entries, request).await;
        // Its devices may not have taken what they were given while they did not know the group.
        let links = self.messages.group.links.iter_mut();
        for (_, link) in links.filter(|link| link.0.peer == from) {
            link.tell_again(group);
        }
    }

    /// Another device of this account says which groups there are.
    pub(super) async fn learn_groups(
        &mut self,
        groups: Vec<MyGroup>,
        request: Request,
    ) -> Result<(), CoreError> {
        for mine in groups {
            let (group, at) = (mine.group, self.group_times());
            let left = mine.phase != 0;
            let reach = self.group_reach();
            let op = GroupDbOp::Learn { mine, at, reach };
            match self.groups_db(group, op, request).await {
                // A group that is over has nobody to tell, but this account's other devices.
                Ok(GroupDbReply::Mended(news)) if left || !news.entries.is_empty() => {
                    self.queue_changed();
                    self.group_spread(group, news.entries, request).await;
                }
                Ok(_) => {}
                // It is not for the others to wait for.
                Err(error) if error.code == ErrorCode::InvalidMessage => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// A device that waits for a Welcome looks from time to time whether to ask once more, or to stop.
    /// Every member may have forgotten the request, and none would say so. The first look comes a
    /// little after the start, or when it has everything that a member's device gives and is still
    /// out.
    pub(super) async fn ask_to_get_in(&mut self, request: Request) -> Result<(), CoreError> {
        let at = self.group_times();
        let runtime = &mut self.messages.group;
        let mut due = Vec::new();
        for (group, known) in runtime.groups.iter_mut().flatten() {
            if known.has_to_look(at.now) {
                known.look_at = at.now.saturating_add(ASK_AGAIN_MS);
                known.stale |= known.lost;
                due.push((*group, known.leaving, known.is_behind()));
            }
        }
        for (group, leaving, behind) in due {
            let linked = if leaving { self.is_met(group) } else { behind };
            let reach = self.group_reach();
            let op = GroupDbOp::AskIn { linked, at, reach };
            match self.groups_db(group, op, request).await? {
                GroupDbReply::Mended(news) if !news.entries.is_empty() => {
                    self.queue_changed();
                    self.group_spread(group, news.entries, request).await;
                }
                GroupDbReply::Later(at) => {
                    if let Some(known) = self.known_group(group) {
                        known.look_at = at;
                    }
                }
                GroupDbReply::Stopped(_) => self.refresh_group(group, request).await?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether another person's device is linked that is in the group, as far as this one knows.
    fn is_met(&self, group: GroupId) -> bool {
        let own = self.group_me().map(|me| me.peer).ok();
        let mut there = self.listeners(group).into_iter();
        let known = self.messages.group.groups.as_ref();
        let known = known.and_then(|groups| groups.get(&group));
        there.any(|device| {
            Some(device.peer) != own && known.is_some_and(|known| known.members.contains(&device))
        })
    }

    /// Reads the groups again after an account record changed here, which may be a member's, or this
    /// person revoked a device.
    pub(super) fn follow_records(&mut self) -> Result<(), CoreError> {
        let mut records = Sha256::new();
        for record in self.held_records()?.into_values().flatten() {
            records.update(record.hash);
        }
        for revoke in &self.local()?.records.tombstones {
            records.update(revoke.nonce);
        }
        let records = records.finalize().into();
        let runtime = &mut self.messages.group;
        if std::mem::replace(&mut runtime.records, records) != records {
            for known in runtime.groups.iter_mut().flat_map(BTreeMap::values_mut) {
                known.stale = true;
            }
        }
        Ok(())
    }

    /// The records of every person this device knows, also those that a contact's user did not
    /// confirm yet: whether a device is that person's is for the account's key to say.
    fn held_records(&self) -> Result<BTreeMap<PeerId, Vec<&SignedRecord>>, CoreError> {
        let local = self.local()?;
        let own = local.records.accepted.iter().collect();
        let own = (local.keys.peer_id(), own);
        let others = local.remote.iter().map(|remote| {
            let held = remote.conflict.iter().chain([&remote.accepted]);
            (remote.peer, held.collect())
        });
        Ok([own].into_iter().chain(others).collect())
    }

    /// Gives the group what this person revoked, and the records that count for more there than the
    /// group's own and name other devices. The others are about nothing the group needs, and each
    /// stays with every member.
    pub(super) async fn mend_records(
        &mut self,
        group: GroupId,
        known: &GroupStatus,
        request: Request,
    ) -> Result<(), CoreError> {
        let local = self.local()?;
        let me = local.keys.peer_id();
        let mut revokes = Vec::new();
        if known.roster.people.contains_key(&me) {
            let own = known.revokes.iter().filter(|revoke| revoke.peer_id == me);
            revokes = newest_revokes(own.chain(&local.records.tombstones));
        }
        let revoked = revoked(known.revokes.iter().chain(revokes.iter().copied()));
        revokes.retain(|revoke| !known.revokes.contains(revoke));
        let revokes: Vec<_> = revokes.into_iter().cloned().collect();

        let mut records = Vec::new();
        for (peer, held) in self.held_records()? {
            let none = BTreeSet::new();
            let revoked = revoked.get(&peer).unwrap_or(&none);
            let best = held.into_iter().max_by_key(|record| rank(record, revoked));
            if let Some(best) = best
                && let Some(known) = known.records.iter().find(|known| signer(known) == peer)
                && rank(known, revoked) < rank(best, revoked)
                && known.record.devices != best.record.devices
            {
                records.push(best.clone());
            }
        }
        if records.is_empty() && revokes.is_empty() {
            return Ok(());
        }
        let wall = self.services.clock.wall_ms();
        let op = GroupDbOp::Records {
            records,
            revokes,
            wall,
        };
        if let GroupDbReply::Mended(news) = self.groups_db(group, op, request).await?
            && !news.entries.is_empty()
        {
            Box::pin(self.group_spread(group, news.entries, request)).await;
        }
        Ok(())
    }
}

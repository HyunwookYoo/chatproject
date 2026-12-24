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
                let at = self.group_times();
                (key.conversation, GroupDbOp::Accept { key, name, at })
            }
            GroupRequest::Decline(key) => (key.conversation, GroupDbOp::Decline { key, wall }),
            GroupRequest::View(group) => (group, GroupDbOp::View { wall }),
        };
        Ok(match self.groups_db(group, op, request).await? {
            GroupDbReply::Created { group, .. } => {
                self.group_spread(group, Vec::new(), request).await;
                GroupResponse::Group(group)
            }
            GroupDbReply::Accepted { group, entries } => {
                self.group_spread(group, entries, request).await;
                GroupResponse::Group(group)
            }
            GroupDbReply::Card(card) => GroupResponse::Card(card),
            GroupDbReply::View(view) => GroupResponse::View(*view),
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
            let op = GroupDbOp::Learn { mine, at };
            match self.groups_db(group, op, request).await {
                Ok(GroupDbReply::Mended(entries)) if !entries.is_empty() => {
                    self.group_spread(group, entries, request).await;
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
    /// while after the start, or after its branch lost, when others had time to tell what happened in
    /// the group.
    pub(super) async fn ask_to_get_in(&mut self, request: Request) -> Result<(), CoreError> {
        let at = self.group_times();
        let runtime = &mut self.messages.group;
        let mut due = Vec::new();
        for (group, known) in runtime.groups.iter_mut().flatten() {
            if (known.state && !known.lost) || known.look_at > at.now {
                continue;
            }
            let first = known.look_at == 0;
            known.look_at = at.now.saturating_add(ASK_AGAIN_MS);
            known.stale |= known.lost;
            if first {
                continue;
            }
            let linked = runtime.links.iter().any(|(device, link)| {
                known.members.contains(device)
                    && runtime.versions.get(device) == Some(&Version::M9)
                    && link.since.saturating_add(ASK_AGAIN_MS) <= at.now
            });
            due.push((*group, linked));
        }
        for (group, linked) in due {
            let op = GroupDbOp::AskIn { linked, at };
            match self.groups_db(group, op, request).await? {
                GroupDbReply::Mended(entries) if !entries.is_empty() => {
                    self.group_spread(group, entries, request).await;
                }
                GroupDbReply::Stopped(_) => self.refresh_group(group, request).await?,
                _ => {}
            }
        }
        Ok(())
    }

    /// Reads the groups again after an account record changed here: it may be a member's.
    pub(super) fn follow_records(&mut self) -> Result<(), CoreError> {
        let mut records = Sha256::new();
        for (_, record) in self.newest_records()? {
            records.update(record.hash);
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

    /// The newest record of every person this device knows, also one that a contact's user did not
    /// confirm yet: whether a device is that person's is for the account's key to say.
    fn newest_records(&self) -> Result<Vec<(PeerId, &SignedRecord)>, CoreError> {
        let local = self.local()?;
        let own = local.records.accepted.as_ref();
        let own = own.map(|record| (local.keys.peer_id(), record));
        let others = local.remote.iter().map(|remote| {
            let newest = remote.conflict.iter().chain([&remote.accepted]);
            let newest = newest.max_by_key(|record| record.seq);
            (remote.peer, newest.unwrap_or(&remote.accepted))
        });
        Ok(own.into_iter().chain(others).collect())
    }

    /// Gives the group the records that name other devices of a member than the group's own do. The
    /// others are about nothing the group needs, and each stays with every member.
    pub(super) async fn mend_records(
        &mut self,
        group: GroupId,
        known: &[SignedRecord],
        request: Request,
    ) -> Result<(), CoreError> {
        let mut newer = Vec::new();
        for (peer, record) in self.newest_records()? {
            let person = |known: &&SignedRecord| known.packet.public_key().to_bytes() == peer.0;
            if let Some(known) = known.iter().find(person)
                && known.seq < record.seq
                && known.record.devices != record.record.devices
            {
                newer.push(record.clone());
            }
        }
        if newer.is_empty() {
            return Ok(());
        }
        let wall = self.services.clock.wall_ms();
        let op = GroupDbOp::Records {
            records: newer,
            wall,
        };
        if let GroupDbReply::Mended(entries) = self.groups_db(group, op, request).await?
            && !entries.is_empty()
        {
            Box::pin(self.group_spread(group, entries, request)).await;
        }
        Ok(())
    }
}

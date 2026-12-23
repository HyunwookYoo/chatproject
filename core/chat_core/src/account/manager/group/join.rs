//! What the app asks of groups, and how devices get into them (M9 design 8.1, 8.2): what an answer
//! to an invite brought, and the group lists of this account's own devices.
//!
//! What a device still has to do to get in is in its rows (`group_store::join`).
use super::*;
use crate::group::service::{GroupRequest, GroupResponse};
use crate::group::wire::MyGroup;
use crate::message::group_store::join::Times;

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
}

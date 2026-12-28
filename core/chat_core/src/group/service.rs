//! What the app asks of group conversations, on the same account actor as its messages.
use std::fmt;

use super::GroupId;
use crate::account::PeerId;
use crate::message::service::{MessageReply, MessageRequest};
use crate::message::{GroupPhase, MessageId, MessageKey, MessageView};
use crate::{AccountHandle, CoreError};

#[derive(Clone)]
pub struct GroupHandle(pub(crate) AccountHandle);

pub(crate) enum GroupRequest {
    Create {
        title: String,
        name: String,
        invite: Vec<PeerId>,
    },
    Invite(GroupId, Vec<PeerId>),
    Card(MessageKey),
    Join(MessageKey, String),
    Decline(MessageKey),
    View(GroupId),
    Leave(GroupId),
    Remove(GroupId, PeerId),
    Rename(GroupId, String),
    Text(GroupId, MessageId, String),
    Read(GroupId, u64),
}
pub(crate) enum GroupResponse {
    Group(GroupId),
    Card(InviteCard),
    View(GroupView),
    Text(MessageView),
    Done,
}

/// An invite as its message shows it. All of it is what the inviter says.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteCard {
    pub group: GroupId,
    pub inviter: PeerId,
    /// Empty when the group has no name yet.
    pub title: String,
    pub names: Vec<String>,
    pub count: u32,
    pub expires_at_ms: u64,
    pub state: InviteState,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteState {
    Open,
    Expired,
    Joined,
    Declined,
}
#[derive(Clone, PartialEq, Eq)]
pub struct GroupMember {
    pub peer: PeerId,
    /// What the person goes by in the group.
    pub name: String,
    pub owner: bool,
    pub me: bool,
    pub contact: bool,
}
/// Somebody who is not in the group, and of whom the conversation still shows something.
#[derive(Clone, PartialEq, Eq)]
pub struct FormerMember {
    pub peer: PeerId,
    /// What the person went by in the group.
    pub name: String,
}
#[derive(Clone, PartialEq, Eq)]
pub struct GroupView {
    pub id: GroupId,
    pub title: String,
    pub phase: GroupPhase,
    /// This device waits for a member to let it in, and the person is a member, or may be one on another
    /// own device. If it is false while `phase` is `Joining`, the person may still cancel.
    pub connecting: bool,
    pub i_am_owner: bool,
    pub members: Vec<GroupMember>,
    pub former: Vec<FormerMember>,
    /// Whom this account invited and who can still accept. No other member knows of them.
    pub invited: Vec<PeerId>,
    /// There is no place for another person.
    pub full: bool,
}
impl fmt::Debug for InviteCard {
    /// Never prints ids, names or the title.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InviteCard")
            .field("count", &self.count)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}
impl fmt::Debug for GroupMember {
    /// Never prints the id or the name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GroupMember")
    }
}
impl fmt::Debug for FormerMember {
    /// Never prints the id or the name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FormerMember")
    }
}
impl fmt::Debug for GroupView {
    /// Never prints ids, names or the title.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupView")
            .field("phase", &self.phase)
            .field("connecting", &self.connecting)
            .field("members", &self.members.len())
            .field("full", &self.full)
            .finish_non_exhaustive()
    }
}

impl AccountHandle {
    pub fn groups(&self) -> GroupHandle {
        GroupHandle(self.clone())
    }
}
impl GroupHandle {
    async fn ask(&self, request: GroupRequest) -> Result<GroupResponse, CoreError> {
        match self.0.message(MessageRequest::Group(request)).await? {
            MessageReply::Group(response) => Ok(response),
            _ => unreachable!(),
        }
    }
    /// Founds a group and invites these contacts. The invites go like messages, so nobody has to be
    /// online.
    pub async fn create(
        &self,
        title: String,
        my_name: String,
        invite: Vec<PeerId>,
    ) -> Result<GroupId, CoreError> {
        let name = my_name;
        let request = GroupRequest::Create {
            title,
            name,
            invite,
        };
        match self.ask(request).await? {
            GroupResponse::Group(group) => Ok(group),
            _ => unreachable!(),
        }
    }
    /// Invites contacts into a group, all or none. Any member may.
    pub async fn invite(&self, group: GroupId, peers: Vec<PeerId>) -> Result<(), CoreError> {
        self.ask(GroupRequest::Invite(group, peers)).await?;
        Ok(())
    }
    /// The invite that a message of kind `Invite` carries.
    pub async fn invite_card(&self, key: MessageKey) -> Result<InviteCard, CoreError> {
        match self.ask(GroupRequest::Card(key)).await? {
            GroupResponse::Card(card) => Ok(card),
            _ => unreachable!(),
        }
    }
    /// Accepts an invite. The conversation is there at once; the device is in when a member's device
    /// has answered.
    pub async fn join(&self, key: MessageKey, my_name: String) -> Result<GroupId, CoreError> {
        match self.ask(GroupRequest::Join(key, my_name)).await? {
            GroupResponse::Group(group) => Ok(group),
            _ => unreachable!(),
        }
    }
    /// Nobody is told.
    pub async fn decline(&self, key: MessageKey) -> Result<(), CoreError> {
        self.ask(GroupRequest::Decline(key)).await?;
        Ok(())
    }
    /// Leaves the group on all devices of this account, or gives up before getting in. Whoever is
    /// left makes that so in the group. The conversation and what is in it stay.
    pub async fn leave(&self, group: GroupId) -> Result<(), CoreError> {
        self.ask(GroupRequest::Leave(group)).await?;
        Ok(())
    }
    /// Takes a member out. Only the founder may, and only the founder can invite the person again.
    pub async fn remove(&self, group: GroupId, peer: PeerId) -> Result<(), CoreError> {
        self.ask(GroupRequest::Remove(group, peer)).await?;
        Ok(())
    }
    /// Gives the group another title. Only the founder may.
    pub async fn rename(&self, group: GroupId, title: String) -> Result<(), CoreError> {
        self.ask(GroupRequest::Rename(group, title)).await?;
        Ok(())
    }
    /// Writes a text to everyone in the group. It is stored at once and goes out by itself, however
    /// long that takes. The same `id` with the same text again changes nothing.
    pub async fn send_text(
        &self,
        group: GroupId,
        id: MessageId,
        body: String,
    ) -> Result<MessageView, CoreError> {
        match self.ask(GroupRequest::Text(group, id, body)).await? {
            GroupResponse::Text(view) => Ok(view),
            _ => unreachable!(),
        }
    }
    /// The person has seen everything up to this lamport. The members hear of it if the person
    /// shares that.
    pub async fn mark_read(&self, group: GroupId, lamport: u64) -> Result<(), CoreError> {
        self.ask(GroupRequest::Read(group, lamport)).await?;
        Ok(())
    }
    pub async fn view(&self, group: GroupId) -> Result<GroupView, CoreError> {
        match self.ask(GroupRequest::View(group)).await? {
            GroupResponse::View(view) => Ok(view),
            _ => unreachable!(),
        }
    }
}

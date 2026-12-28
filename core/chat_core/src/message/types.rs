use crate::account::{InstallationId, PeerId};
use std::fmt;

macro_rules! id {
    ($(#[$attribute:meta])* $name:ident, $n:expr) => {
        $(#[$attribute])*
        #[derive(
            Clone,
            Copy,
            PartialEq,
            Eq,
            PartialOrd,
            Ord,
            Hash,
            serde::Serialize,
            serde::Deserialize,
        )]
        pub struct $name(pub [u8; $n]);
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    &data_encoding::BASE32_NOPAD
                        .encode(&self.0)
                        .to_ascii_lowercase(),
                )
            }
        }
    };
}
id!(ConversationId, 32);
impl fmt::Debug for ConversationId {
    /// Never prints the id: it may be a group's.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConversationId")
    }
}
id!(
    /// Random for each text. That of a receipt, or of what says how to reach a device, is a hash. It
    /// names neither the conversation nor its people.
    #[derive(Debug)]
    MessageId,
    16
);
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub struct MessageKey {
    pub conversation: ConversationId,
    pub sender: PeerId,
    pub installation: InstallationId,
    pub id: MessageId,
}
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct MessageCursor {
    pub lamport: u64,
    pub installation: InstallationId,
    pub id: MessageId,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeliveryState {
    Queued,
    SentDirect,
    Delivered,
    Read,
    Blocked,
    Failed,
    Cancelled,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BlockReason {
    Account,
    ContactRequired,
    Storage,
}
/// What a row of a conversation is. All but `Text` and `Invite` are lines this device writes
/// into a group conversation itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MessageKind {
    Text,
    Invite,
    Joined,
    Left,
    Removed,
    Renamed,
    /// Texts are missing here.
    Gap,
    /// What came before this device joined is not shown.
    Start,
}
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageView {
    pub key: MessageKey,
    pub lamport: u64,
    pub sent_at_ms: u64,
    pub body: String,
    pub outgoing: bool,
    pub state: DeliveryState,
    pub cancel_requested: bool,
    pub block: Option<BlockReason>,
    pub kind: MessageKind,
    /// People other than the sender who have read this far. Always 0 in a 1:1 conversation,
    /// where `state` says it.
    pub read_by: u32,
}
impl MessageView {
    /// Whether this is an invite to a group without a title, whose `body` is a word of this device. It is
    /// also true for a group that is really called that. The card has the title in both cases.
    pub fn is_untitled_invite(&self) -> bool {
        self.kind == MessageKind::Invite && self.body == super::group_store::invite::NO_TITLE
    }
}
impl fmt::Debug for MessageView {
    /// Never prints the key: its conversation may be a group.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageView")
            .field("kind", &self.kind)
            .field("lamport", &self.lamport)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessagePage {
    pub revision: u64,
    pub items: Vec<MessageView>,
    pub next: Option<MessageCursor>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum GroupPhase {
    /// Accepted, but no member has let this device in yet.
    Joining,
    Member,
    Leaving,
    Left,
}
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GroupSummary {
    pub title: String,
    pub members: u32,
    pub phase: GroupPhase,
}
impl fmt::Debug for GroupSummary {
    /// Never prints the title.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupSummary")
            .field("members", &self.members)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}
/// A 1:1 conversation has a `peer`, a group conversation has a `group`.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationView {
    pub id: ConversationId,
    pub peer: Option<PeerId>,
    pub group: Option<GroupSummary>,
    pub last: Option<MessageView>,
    pub unread: u64,
    pub change_revision: u64,
}
impl fmt::Debug for ConversationView {
    /// Never prints the ids.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConversationView")
            .field("group", &self.group)
            .field("last", &self.last)
            .field("unread", &self.unread)
            .field("change_revision", &self.change_revision)
            .finish_non_exhaustive()
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationCursor {
    pub change_revision: u64,
    pub id: ConversationId,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConversationPage {
    pub revision: u64,
    pub items: Vec<ConversationView>,
    pub next: Option<ConversationCursor>,
}

//! Handing the past conversations of this device to another device of the account (M9b).
//!
//! The device that gives answers with pages, and the one that takes asks for each of them.

pub(crate) mod service;
pub(crate) mod wire;

use std::fmt;
use std::time::Duration;

use crate::account::PeerId;
use crate::message::types::{ConversationId, MessageId, MessageKey};

/// Most items in one [`HistoryPage`].
pub(crate) const PAGE_ITEMS: usize = 512;
/// How long a permission lasts after the last request of the device that takes: 7 days.
pub(crate) const GIVE_DAYS_MS: u64 = 604_800_000;
/// The wait before asking again doubles from the first of these to the second.
pub(crate) const RETRY_MIN_MS: u64 = 1_000;
pub(crate) const RETRY_MAX_MS: u64 = 30_000;
/// After this many `Busy` answers in a row to an `Offer` the other device counts as an old version,
/// and the wait grows up to `OLD_MAX_MS`.
pub(crate) const OLD_AFTER: u32 = 3;
pub(crate) const OLD_MAX_MS: u64 = 300_000;
/// A device that does not get on with the usual sync or the groups for so long does not hold up a
/// hand-over.
pub(crate) const SYNC_WAIT_MS: u64 = 30_000;
/// How long a page may be on its way. It has up to 61 KB, and a link can be slow.
pub(crate) const PAGE_LIMIT: Duration = Duration::from_secs(30);
/// A device that takes asks for the next page before this, unless it goes on with another giver: the
/// longest wait for a page and then the longest one before it asks again.
pub(crate) const ASKS_MS: u64 = PAGE_LIMIT.as_millis() as u64 + RETRY_MAX_MS;
/// Least time between two counts of the texts that only the device that gives still sends.
pub(crate) const UNSENT_GAP_MS: u64 = 1_000;
/// Least time between two reports of the progress to the app.
pub(crate) const PROGRESS_GAP_MS: u64 = 250;

/// One hand-over. Random.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct HistoryId(pub [u8; 16]);
impl fmt::Debug for HistoryId {
    /// Never prints the id.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HistoryId")
    }
}

/// How far a hand-over is. The steps follow each other in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryAt {
    /// After this part (counted from 0) of the head of this conversation.
    Heads {
        after: Option<(ConversationId, u32)>,
    },
    /// Before this `(sent_at_ms, rowid)`: the newest texts come first.
    Texts { before: Option<(u64, u64)> },
    /// After this rowid, or 0 at first: what came since the start, and what was put off.
    Last { after: u64 },
}

#[expect(clippy::large_enum_variant, reason = "Nearly all items are texts")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryItem {
    Head(HistoryHead),
    Text(HistoryText),
}

/// What a device needs to show a conversation before its texts come.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoryHead {
    pub conversation: ConversationId,
    pub lamport_max: u64,
    /// When the last text was sent, 0 if there is none.
    pub last_at_ms: u64,
    pub of: HeadOf,
}
impl fmt::Debug for HistoryHead {
    /// Never prints the ids, the title or a name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryHead")
            .field("of", &self.of)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum HeadOf {
    Direct {
        peer: PeerId,
    },
    Group {
        title: String,
        members: u32,
        left: bool,
        /// Those who wrote. A long list goes in several heads.
        names: Vec<(PeerId, String)>,
        starts: Vec<StartLine>,
    },
}
impl fmt::Debug for HeadOf {
    /// Never prints the ids, the title or a name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Direct { .. } => "Direct",
            Self::Group { .. } => "Group",
        })
    }
}

/// Where the line belongs that says that earlier texts are not shown. `None`: nowhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartLine {
    pub id: MessageId,
    pub lamport: Option<u64>,
}

/// A row of a conversation as the device that gives has it.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoryText {
    pub key: MessageKey,
    /// `message.kind`, 1 to 7.
    pub kind: u8,
    pub lamport: u64,
    pub prev_hash: [u8; 32],
    pub payload_hash: [u8; 32],
    pub sent_at_ms: u64,
    pub recv_at_ms: u64,
    /// At most 16,384 B.
    pub body: String,
    pub delivered_at_ms: Option<u64>,
    pub read_at_ms: Option<u64>,
    pub seen: bool,
    /// It came by MLS: there is a `processed_ct` of codec 2.
    pub over_mls: bool,
    /// The usual sync brings it too, so it counts as a new text where it is missing.
    pub late: bool,
    /// Only with kind 2.
    pub invite: Option<HistoryInvite>,
}
impl fmt::Debug for HistoryText {
    /// Never prints the key or the body.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryText")
            .field("kind", &self.kind)
            .field("late", &self.late)
            .finish_non_exhaustive()
    }
}

/// The card of an invite: what `group_invite` has and neither the text's key nor the signed invite
/// says. The group, the inviter and the expiry are in the signed invite.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoryInvite {
    /// The signed `Invite` change.
    pub invite: Vec<u8>,
    pub title: String,
    pub names: Vec<String>,
    pub count: u32,
    /// `group_invite.state`: 0 open, 1 joined, 2 declined.
    pub state: u8,
    /// The first message that said that somebody accepted. Another one is not notified.
    pub accepted_by: Option<MessageId>,
}
impl fmt::Debug for HistoryInvite {
    /// Never prints the invite, the title or a name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryInvite")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    pub items: Vec<HistoryItem>,
    /// What to ask for next. `None`: that was all.
    pub next: Option<HistoryAt>,
    /// Items left out: no page can carry them, or this device could not read them.
    pub failed: u32,
}

/// How a hand-over ended for the device that takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryEnd {
    Done,
    Stopped,
    /// It has no room left.
    Full,
}

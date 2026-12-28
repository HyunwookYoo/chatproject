//! Chat core. All app state lives here; the UI only renders what this crate reports
//! (design 12.1).

pub mod account;
pub mod error;
pub mod event;
mod group;
mod history;
mod mailbox;
pub mod runtime;
pub mod message;
// Only `mls::nse` is public, and only for the notification extension.
#[cfg(feature = "nse")]
pub mod mls;
#[cfg(not(feature = "nse"))]
mod mls;
pub mod push;
pub mod queue;
mod storage;
pub mod transport;

pub use error::{CoreError, ErrorCode};
pub use event::{ConnectionSnapshot, CoreEvent, EventBus, EventSink, NotifyItem};
pub use runtime::{CORE_VERSION, CoreConfig, CoreInfo, CoreSlot};
pub use transport::{
    NetworkHandle, NetworkInfo, NetworkOp, NetworkReply, NetworkState, PeerInfo, PeerPath, PeerPhase,
};

#[cfg(all(feature = "test-hooks", debug_assertions))]
pub mod puppet;

pub use account::{AccountHandle, CandidateInfo};

#[cfg(all(feature = "test-hooks", debug_assertions))]
#[path = "storage/fixture.rs"]
pub mod storage_fixture;

/// The rules every member device runs, for the simulation in `tests/group_convergence.rs`.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub mod group_fixture {
    pub use crate::group::choose::{Tip, compare, ends};
    pub use crate::group::roster::{Person, Roster};
    pub use crate::group::wire::{GroupFrame, GroupHello, GroupReply, MyGroup, OpenInvite};
    pub use crate::group::work::{Work, grant, turn_wait_ms, work};
    pub use crate::group::{ChangeId, CommitHash, DeviceId, EntryHash, GroupId, MAX_PEOPLE, StayId, TIP_COMMITS};
}

pub use group::GroupId;
pub use group::service::{
    FormerMember, GroupHandle, GroupMember, GroupView, InviteCard, InviteState,
};
pub use history::service::{
    HistoryHandle, HistoryRole, HistoryState, HistorySummary, HistoryView,
};
pub use message::{
    BlockReason, ConversationCursor, ConversationId, ConversationPage, ConversationView,
    DeliveryState, GroupPhase, GroupSummary, MessageCursor, MessageHandle, MessageId, MessageKey,
    MessageKind, MessagePage, MessageView,
};

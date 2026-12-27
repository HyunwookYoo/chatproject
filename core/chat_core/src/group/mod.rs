//! Group conversations: who is a member, and the data the member devices keep in step.
//!
//! Nothing here knows the network, the database or the clock. Items are consumed by the later
//! M9 tasks, hence the blanket `dead_code` allowance until they land.
#![allow(dead_code)]

pub(crate) mod card;
pub(crate) mod change;
pub(crate) mod choose;
pub(crate) mod mls;
pub(crate) mod roster;
pub(crate) mod service;
pub(crate) mod valid;
pub(crate) mod wire;
pub(crate) mod work;

use std::fmt;

use crate::account::{InstallationId, PeerId};
use crate::message::ConversationId;
use crate::{CoreError, ErrorCode};

pub(crate) const MAX_NAME_BYTES: usize = 64;
pub(crate) const MAX_TITLE_BYTES: usize = 128;
pub(crate) const MAX_CHANGE_BYTES: usize = 16 * 1024;
pub const MAX_PEOPLE: usize = 50;
pub(crate) const MAX_DEVICES: usize = 120;
/// Devices that one Commit adds.
pub(crate) const MAX_ADDS: usize = 20;
/// Longest KeyPackage of a `card::DeviceJoin`. This app's have 463 B. Its leaf is in every Welcome,
/// and the largest one known for 120 devices has room for 39 B more in each of them.
pub(crate) const MAX_JOIN_PACKAGE: usize = 490;
/// Revoked devices of a person that a group knows of. It is more than an account has devices, so a
/// person who loses one a week is still rid of the oldest after months.
pub(crate) const MAX_REVOKES: usize = 16;
/// Stays that one `Remove` keeps. They take 34 B each.
pub(crate) const MAX_KEPT_STAYS: usize = 400;
/// Stays that one `Leave` names. Each stay has one that counts, so all the `Leave`s of a person are read
/// at every step.
pub(crate) const MAX_LEFT_STAYS: usize = 32;
/// How many of its newest Commits a [`choose::Tip`] names.
pub const TIP_COMMITS: usize = 32;
/// Frame kind of `wire::GroupFrame` and `wire::GroupReply`.
pub(crate) const FRAME_KIND: u8 = 19;
/// Ids in one `wire::Entry::Reflected`.
pub(crate) const MAX_REFLECTED: usize = 1_800;
/// Hashes or entries in one frame.
pub(crate) const MAX_PAGE: usize = 512;
/// Invites in one `Offers`.
pub(crate) const MAX_OFFERS: usize = 64;
/// Groups in one `wire::GroupFrame::Hello`, and online devices named for each.
pub(crate) const MAX_HELLOS: usize = 40;
pub(crate) const MAX_ONLINE: usize = 16;
/// How long the first device waits with its Commit, and how much longer that is at random.
pub(crate) const WAIT_MS: u64 = 500;
pub(crate) const WAIT_SPREAD_MS: u64 = 1_000;
/// How much longer each device waits than the one before it in the order of turns.
pub(crate) const TURN_MS: u64 = 10_000;
/// How old the keys of a leaf get, and how much earlier than that some devices make new ones.
pub(crate) const KEYS_MS: u64 = 30 * 86_400_000;
pub(crate) const KEYS_EARLY_MS: u64 = 2 * 86_400_000;
/// How long an entry and a state that was left are kept.
pub(crate) const KEEP_MS: u64 = 30 * 86_400_000;
/// States are kept this many epochs back from the newest, and this many in all.
pub(crate) const KEEP_BACK: u64 = 5;
pub(crate) const KEEP_STATES: usize = 12;
/// How long an invite can be accepted, and how long after that the inviter still takes the answer.
pub(crate) const INVITE_MS: u64 = 7 * 86_400_000;
pub(crate) const LATE_ANSWER_MS: u64 = 7 * 86_400_000;
/// An invite that says it is good for longer than this is refused: `INVITE_MS`, and room for a clock
/// that is wrong.
pub(crate) const MAX_INVITE_MS: u64 = INVITE_MS + 30 * 86_400_000;
/// How long a device that came in keeps the private keys of the KeyPackage it came in with.
pub(crate) const JOIN_KEY_MS: u64 = 7 * 86_400_000;
/// How long a device waits for a Welcome before it asks for one (again), and for missed texts before
/// a line says that they are missing. Both begin once, not at each start of the app.
pub(crate) const ASK_AGAIN_MS: u64 = 30_000;
/// Between the two looks that end the wait of a device that leaves. After a start a member may still
/// come and hear of it, and a clock that is far ahead for one look ends nothing.
pub(crate) const UNHEARD_MS: u64 = 60_000;
/// How long a device that leaves waits at most, however short its app is open.
pub(crate) const GIVE_UP_MS: u64 = 60 * 86_400_000;
/// How old a text gets before it is sealed though no member's device is linked.
pub(crate) const ALONE_MS: u64 = 10_000;
/// Between two read positions that a device tells the others.
pub(crate) const READ_EVERY_MS: u64 = 5_000;
/// How long after a start the devices that are on may take to be linked.
pub(crate) const LINK_MS: u64 = 5_000;
/// How many members' devices each group gets a session with, and how many sessions a device has at
/// most only because of groups.
pub(crate) const GROUP_LINKS: usize = 8;
pub(crate) const MAX_GROUP_LINKS: usize = 16;
/// How long another device's word that its branch wins counts, unless it says so again.
pub(crate) const LOST_MS: u64 = 86_400_000;
/// A state that says it is further ahead than this is not believed.
pub(crate) const MAX_LEAD: u64 = 10_000;
/// How long before it is made a KeyPackage is good (seconds): one device's clock may be a day ahead
/// and another's a day behind.
pub(crate) const ASK_EARLY_S: u64 = 2 * 86_400;
/// MLS extension numbers from the private range: ours in the GroupContext and in every leaf.
pub(crate) const CONTEXT_EXTENSION: u16 = 0xF0C9;
pub(crate) const LEAF_EXTENSION: u16 = 0xF0CA;

/// Also the conversation id, the MLS group id and the `mls_kv` scope.
pub type GroupId = ConversationId;

macro_rules! hash_id {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub [u8; 32]);
        impl fmt::Debug for $name {
            /// Never prints the id.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(stringify!($name))
            }
        }
    };
}
hash_id!(
    /// SHA-256 of a signed change with its signature, or of an account record packet.
    ChangeId
);
hash_id!(
    /// One time a person is in the group: the id of the `Invite` that began it. The founder's
    /// first stay is the group id.
    StayId
);
hash_id!(
    /// SHA-256 of an MLS Commit. The first state has the group id.
    CommitHash
);
hash_id!(
    /// SHA-256 of an entry's bytes.
    EntryHash
);

/// The field order is the order in which devices take turns.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeviceId {
    pub installation: InstallationId,
    pub peer: PeerId,
}
impl fmt::Debug for DeviceId {
    /// Never prints the ids.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DeviceId")
    }
}

type R<T> = Result<T, CoreError>;

fn invalid() -> CoreError {
    CoreError::new(ErrorCode::InvalidMessage, "invalid_group_change")
}

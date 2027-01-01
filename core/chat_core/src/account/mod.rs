pub(crate) mod auth;
pub(crate) mod connection;
mod certificate;
pub mod clock;
mod creation;
mod devices;
mod diagnostics;
mod keys;
mod pkarr_backend;
mod publication;
mod record;
mod record_routes;
#[cfg(feature = "push-http")]
mod relay_backend;
mod recovery;
pub mod storage;
mod types;
mod wire;
pub use devices::{RevocationNotifier, RevokeIntent};
pub use pkarr_backend::{Lookup, PkarrBackend, RecordBackend, RecordFuture};
pub use record_routes::RecordRoutes;
pub use publication::{AccountServices, GoneDevice, PublicationState, PublicationView, PublishProgress, PublishStep};

pub use certificate::{InstallationCert, sign_cert, verify_cert};
pub use record::{
    IdentityRecord, MAX_ACCOUNT_PACKET_BYTES, RECORD_LIFETIME_SECONDS, RECORD_TTL_SECONDS,
    RecordDevice, parse_record, record_hash, record_packet,
};
pub(crate) use publication::SignedRecord;
pub(crate) use record::parse_stored_record;

pub use keys::{
    AccountKeys, DeviceKeys, decode_recovery, derive_account, derive_device, encode_recovery,
    random_secret,
};
pub use types::{DeviceKind, FlowId, Generation, InstallationId, PeerId, Secret32, StoreId, TxId};

mod manager;
pub use creation::RecoveryDisplay;
#[cfg(test)]
pub(crate) use recovery::local_account;
pub use crate::message::mailbox_store::ServiceSettings;
pub use manager::{
    AccountHandle, AccountPhase, AccountView, CandidateInfo, GroupState, MailboxStateView,
    PublishIntent, QueueStateView,
};
pub use crate::mailbox::verdict::{QueueMode, Verdict};

pub(crate) mod invite;
mod intro;
pub(crate) mod contacts;
mod safety;
pub use invite::parse_invite;
pub use types::{EndpointHint, InvitePreview, ContactView, SafetyDisplay};
pub use safety::{safety_digest, safety_display};

pub(crate) mod pair;
pub use pair::{PairDirection, PairDisplay, PairPhase, PairView, PairRole, PairResumeView};
#[cfg(all(feature="test-hooks",debug_assertions))]
pub use pair::PairTestStop;

pub use connection::RemoteRecordView;

#[cfg(all(feature="test-hooks",debug_assertions))]
pub use manager::{GroupTrace,GroupWant,group_dials_from_start,group_targets,HistoryPoint,MailboxCounters,MessageMutation,MessagePause,MessagePoint};
#[cfg(all(feature="test-hooks",debug_assertions))]
pub(crate) use manager::HistoryTest;

mod endpoint;
pub mod frame;
mod manager;
mod session;
#[cfg(all(feature = "test-hooks", debug_assertions))]
mod trace;
mod types;
pub use endpoint::NetworkProfile;
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub use endpoint::trust_local_relay_for_test;
pub use manager::{NetworkHandle, NetworkOp, NetworkReply};
pub use types::{NetworkInfo, NetworkState, PeerInfo, PeerPath, PeerPhase};

pub(crate) use manager::Gate;

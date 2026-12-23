//! Commands and events the Flutter UI uses (design 12.1). Keep this file thin:
//! logic lives in chat_core, this module only converts types.

use std::path::PathBuf;
use std::sync::Arc;

use crate::convert::FrbSink;
use crate::frb_generated::StreamSink;
use crate::global::{BUS, CORE};

#[flutter_rust_bridge::frb(init)]
pub fn init_app() {
    flutter_rust_bridge::setup_default_user_utils();
}

pub struct CoreInfo {
    pub version: String,
    pub instance_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    InvalidConfig,
    AlreadyStartedDifferentConfig,
    CoreNotStarted,
    NetworkNotStarted,
    InvalidPeerAddress,
    SelfConnection,
    PeerNotConnected,
    MessageTooLarge,
    Busy,
    NetworkTimeout,
    TransportFailed,
    NotAvailable,
    InvalidRecovery,
    StorageLocked,
    StorageMissing,
    StorageCorrupt,
    StorageFull,
    AccountExists,
    WriterBusy,
    InvalidInvite,
    InviteExpired,
    DeviceLimit,
    PairMismatch,
    PairExpired,
    RecordConflict,
    RecordUnavailable,
    AuthFailed,
    AccountRestricted,
    PairHistoryFull,
    InvalidMessage,
    MessageConflict,
    MessageNotFound,
    ContactRequired,
    UnsupportedMessageVersion,
    StorageUncertain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkState {
    Stopped,
    Starting,
    Online,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerPhase {
    Connecting,
    Connected,
    Reconnecting,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerPath {
    Unknown,
    Relay,
    Direct,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkInfo {
    pub revision: u64,
    pub state: NetworkState,
    pub endpoint_id: Option<String>,
    pub ticket: Option<String>,
    pub peers: Vec<PeerInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerInfo {
    pub peer_id: String,
    pub phase: PeerPhase,
    pub path: PeerPath,
    pub connect_ms: Option<u64>,
    pub direct_ms: Option<u64>,
}

#[derive(Debug)]
pub struct CoreError {
    pub code: ErrorCode,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryState { Queued, SentDirect, Delivered, Read, Blocked, Failed, Cancelled }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageKey {
    pub conversation: Vec<u8>,
    pub sender: Vec<u8>,
    pub installation: Vec<u8>,
    pub id: Vec<u8>,
}
/// One conversation of a `ChatEvent::Notify`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotifyItem {
    pub conversation: Vec<u8>,
    /// `None` for a group.
    pub peer: Option<Vec<u8>>,
    /// Messages from the other account stored by this processing and still unread at its end.
    pub new_messages: u32,
    /// The conversation's unread count (0: clear its notification).
    pub unread: u64,
    /// The contact's alias; empty without one (show "새 메시지").
    pub title: String,
    /// The notification body: the start of the last unread text, with " 외 N개" for the N
    /// other unread ones. `None` when no text is known: show "새 메시지 N개" (N = `unread`).
    pub preview: Option<String>,
    /// With `new_messages == 0`: new texts that do not alert (a generic push notification
    /// alerted for them, Ruling R13); shown also when no notification of the conversation is.
    pub silenced: bool,
}
#[derive(Debug, Clone, PartialEq)]
pub enum ChatEvent {
    MessagesChanged { revision: u64, conversation: Vec<u8> },
    MessageStateChanged { revision: u64, key: MessageKey, state: DeliveryState, cancel_requested: bool },
    AccountChanged { revision: u64, view: Box<super::account::AccountView> },
    AccountAuthChanged { peer_id: String, installation_id: String, ready: bool },
    AccountCacheUsed { peer_id: String },
    ConnectionState {
        direct_peers: u32,
        mailbox_ok: bool,
        /// This device uses a server queue (M8 spec 4).
        using_queue: bool,
        /// The account has a qualified mailbox (M8 spec 5.1). The home card shows while
        /// `using_queue` and not `has_mailbox` (spec 4).
        has_mailbox: bool,
    },
    Error {
        code: ErrorCode,
        detail: String,
    },
    NetworkChanged {
        info: NetworkInfo,
    },
    PeerChanged {
        revision: u64,
        peer: PeerInfo,
    },
    ProbeTextReceived {
        peer_id: String,
        text: String,
    },
    /// New messages to notify about, grouped by conversation.
    Notify {
        items: Vec<NotifyItem>,
    },
    /// An account added this one as a contact with an invite of this one (invite consent
    /// spec 4); `alias` is the name it gave, empty without one.
    ContactIntroduced {
        peer: Vec<u8>,
        conversation: Vec<u8>,
        alias: String,
    },
}

#[flutter_rust_bridge::frb(sync)]
pub fn core_version() -> String {
    chat_core::CORE_VERSION.to_string()
}

/// Starts the core, or returns the running one (see `chat_core::CoreSlot::start`).
pub fn core_start(data_dir: String) -> Result<CoreInfo, CoreError> {
    let config = chat_core::CoreConfig { data_dir: PathBuf::from(data_dir) };
    CORE.start(config, &BUS).map(CoreInfo::from).map_err(CoreError::from)
}

async fn run_network(op: chat_core::NetworkOp) -> Result<chat_core::NetworkReply, CoreError> {
    let network = CORE.network().map_err(CoreError::from)?;
    network.execute(op).await.map_err(CoreError::from)
}

fn unexpected_network_reply() -> CoreError {
    CoreError { code: ErrorCode::TransportFailed, detail: "unexpected network reply".into() }
}

fn network_info_reply(reply: chat_core::NetworkReply) -> Result<NetworkInfo, CoreError> {
    match reply {
        chat_core::NetworkReply::Info(info) => Ok(info.into()),
        chat_core::NetworkReply::Peer(_) | chat_core::NetworkReply::Done => {
            Err(unexpected_network_reply())
        }
    }
}

fn done_reply(reply: chat_core::NetworkReply) -> Result<(), CoreError> {
    match reply {
        chat_core::NetworkReply::Done => Ok(()),
        chat_core::NetworkReply::Info(_) | chat_core::NetworkReply::Peer(_) => {
            Err(unexpected_network_reply())
        }
    }
}

pub async fn network_start() -> Result<NetworkInfo, CoreError> {
    network_info_reply(run_network(chat_core::NetworkOp::Start).await?)
}

pub async fn network_info() -> Result<NetworkInfo, CoreError> {
    network_info_reply(run_network(chat_core::NetworkOp::Info).await?)
}

pub async fn connect_peer(target: String) -> Result<PeerInfo, CoreError> {
    match run_network(chat_core::NetworkOp::Connect { target }).await? {
        chat_core::NetworkReply::Peer(peer) => Ok(peer.into()),
        chat_core::NetworkReply::Info(_) | chat_core::NetworkReply::Done => {
            Err(unexpected_network_reply())
        }
    }
}

pub async fn send_probe_text(peer_id: String, text: String) -> Result<(), CoreError> {
    done_reply(run_network(chat_core::NetworkOp::Send { peer_id, text }).await?)
}

pub async fn disconnect_peer(peer_id: String) -> Result<(), CoreError> {
    done_reply(run_network(chat_core::NetworkOp::Disconnect { peer_id }).await?)
}

pub async fn network_stop() -> Result<(), CoreError> {
    done_reply(run_network(chat_core::NetworkOp::Stop).await?)
}

/// The single event stream of the UI (design 12.2 rule 1).
pub fn events(sink: StreamSink<ChatEvent>) -> Result<(), CoreError> {
    BUS.subscribe(Arc::new(FrbSink(sink)));
    Ok(())
}

/// Debug control startup waits until this core has an isolated Local profile.
pub async fn test_hooks_start(control_url: String, name: String) -> Result<(), CoreError> {
    CORE.test_hooks_start(control_url, name).await.map_err(CoreError::from)
}

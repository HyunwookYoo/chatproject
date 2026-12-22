//! The server queue as the Flutter app shows it (M8 spec 4): the "오프라인 메시지" setting, the
//! mailbox verdict, and the debug queue server address. Whether this device uses a queue right
//! now also comes as `ChatEvent::ConnectionState { using_queue }`.
use chat_core::account::AccountHandle;

use super::chat::CoreError;

/// The "오프라인 메시지" setting (spec 5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueMode {
    /// A queue only while the account has no qualified mailbox ("자동").
    Auto,
    /// Always a queue ("항상 서버 사용").
    Always,
    /// No server queue. Account record relay is a separate choice.
    Never,
}

/// Whether the account has a qualified mailbox it saw lately (spec 5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    HasMailbox,
    NoMailbox,
}

/// This device's queue setting and what it sees (spec 4, 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueStateView {
    pub mode: QueueMode,
    pub record_relay: bool,
    pub connection_relay: bool,
    pub push_send: bool,
    pub share_read: bool,
    pub queue_configured: bool,
    pub record_relay_configured: bool,
    pub push_configured: bool,
    pub verdict: Verdict,
    /// This device uses a queue (the home card).
    pub using_queue: bool,
    /// This device's time up as a mailbox within the last 7 days, per mille of them.
    pub uptime_7d_permille: u32,
}

fn handle() -> Result<AccountHandle, CoreError> {
    crate::global::CORE.account().map_err(Into::into)
}

/// Debug `--queue-url`, best before the account opens: the address it opens with instead of
/// this build's (`CHATPROJECT_QUEUE_URL`, which every open takes with no call). An account open
/// already takes it now. Release builds take only this build's address (`InvalidConfig`).
pub fn queue_configure(server_url: Option<String>) -> Result<(), CoreError> {
    crate::global::CORE
        .queue_configure(server_url)
        .map_err(Into::into)
}

pub async fn queue_state() -> Result<QueueStateView, CoreError> {
    handle()?
        .queue_state()
        .await
        .map(Into::into)
        .map_err(Into::into)
}

/// Sets "오프라인 메시지". The queues follow at the account's next poll, and `using_queue` with
/// them. Switching to `Never`, a request already on its way still ends (one at most).
pub async fn queue_set_mode(mode: QueueMode) -> Result<(), CoreError> {
    handle()?
        .set_queue_mode(mode.into())
        .await
        .map_err(Into::into)
}

pub async fn queue_set_services(
    record_relay: bool,
    connection_relay: bool,
    push_send: bool,
    share_read: bool,
) -> Result<(), CoreError> {
    handle()?
        .set_service_settings(chat_core::account::ServiceSettings {
            record_relay,
            connection_relay,
            push_send,
            share_read,
        })
        .await
        .map_err(Into::into)
}

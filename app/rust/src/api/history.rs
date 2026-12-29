//! Handing past conversations to another device of the account (M9b).
use std::fmt;

use chat_core::account::InstallationId;

use super::chat::CoreError;
use super::message::id;

/// What this device could give to another one of the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistorySummary {
    pub direct: u32,
    pub groups: u32,
    pub texts: u64,
}

/// Which side of a hand-over this device is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryRole {
    Give,
    Take,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryState {
    /// It goes on when the other device is here and answers.
    Waiting,
    Running,
    /// What is left are the last texts. The device that takes asks for them once it is in its groups.
    Finishing,
    /// It ended before everything was there.
    Partial,
    Done,
    /// The device that takes has no room left or, with `Give`, one of the two.
    Full,
    /// The other device does not know hand-overs yet. Only with `Give`.
    Outdated,
}

/// The last hand-over with another device of the account, one for each role.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoryView {
    /// The other device.
    pub installation: Vec<u8>,
    pub role: HistoryRole,
    pub state: HistoryState,
    /// Texts handed over so far.
    pub count: u64,
    /// Texts there were at the start. `count` may end above or below it.
    pub total: u64,
    /// Texts that could not be handed over.
    pub lost: u32,
    pub ended_at_ms: Option<u64>,
    /// Own texts that only this device still sends. Only with `Give`.
    pub unsent: u32,
}
impl fmt::Debug for HistoryView {
    /// Never prints the installation.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryView")
            .field("role", &self.role)
            .field("state", &self.state)
            .field("count", &self.count)
            .field("total", &self.total)
            .field("lost", &self.lost)
            .field("ended_at_ms", &self.ended_at_ms)
            .field("unsent", &self.unsent)
            .finish_non_exhaustive()
    }
}

fn handle() -> Result<chat_core::HistoryHandle, CoreError> {
    crate::global::CORE
        .account()
        .map(|account| account.history())
        .map_err(Into::into)
}
/// What there is to hand over. An invite that is still open does not count.
pub async fn history_summary() -> Result<HistorySummary, CoreError> {
    handle()?
        .summary()
        .await
        .map(Into::into)
        .map_err(Into::into)
}
/// Lets another device of the account have all conversations. They go over whenever both devices
/// are here. Giving again starts anew and leaves out what is there already.
pub async fn history_give(installation: Vec<u8>) -> Result<(), CoreError> {
    let to = InstallationId(id(installation)?);
    handle()?.give(to).await.map_err(Into::into)
}
/// Ends the hand-over with that device, whichever side this one is on. What went over stays.
pub async fn history_stop(installation: Vec<u8>) -> Result<(), CoreError> {
    let other = InstallationId(id(installation)?);
    handle()?.stop(other).await.map_err(Into::into)
}
/// Goes on with a hand-over that ended as `Full`.
pub async fn history_retry(installation: Vec<u8>) -> Result<(), CoreError> {
    let other = InstallationId(id(installation)?);
    handle()?.retry(other).await.map_err(Into::into)
}
/// All hand-overs, those that ended too. `ChatEvent::HistoryChanged` brings the same list.
pub async fn history_views() -> Result<Vec<HistoryView>, CoreError> {
    let views = handle()?.views().await?;
    Ok(views.into_iter().map(Into::into).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::chat::ErrorCode;

    /// No account is open here, so an installation of the right length ends in another error.
    #[tokio::test]
    async fn a_short_installation_is_refused() {
        for length in [0, 31, 32, 33] {
            let installation = vec![1; length];
            for result in [
                history_give(installation.clone()).await,
                history_stop(installation.clone()).await,
                history_retry(installation.clone()).await,
            ] {
                let code = result.expect_err("no account is open").code;
                assert_eq!(code == ErrorCode::InvalidMessage, length != 32, "{length}");
            }
        }
    }
}

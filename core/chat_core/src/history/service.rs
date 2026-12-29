//! What the app asks of a hand-over.
use serde::{Deserialize, Serialize};

use crate::account::InstallationId;
use crate::message::service::{MessageReply, MessageRequest};
use crate::{AccountHandle, CoreError};

/// What this device could give to another one of the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistorySummary {
    pub direct: u32,
    pub groups: u32,
    pub texts: u64,
}

/// Which side of a hand-over this device is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistoryRole {
    Give,
    Take,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryView {
    pub installation: InstallationId,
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

#[derive(Clone)]
pub struct HistoryHandle(AccountHandle);

pub(crate) enum HistoryRequest {
    Summary,
    Give(InstallationId),
    Stop(InstallationId),
    Retry(InstallationId),
    Views,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    Test(crate::account::HistoryTest),
}
pub(crate) enum HistoryResponse {
    Summary(HistorySummary),
    Views(Vec<HistoryView>),
    Done,
}

impl AccountHandle {
    pub fn history(&self) -> HistoryHandle {
        HistoryHandle(self.clone())
    }
}
impl HistoryHandle {
    async fn ask(&self, request: HistoryRequest) -> Result<HistoryResponse, CoreError> {
        match self.0.message(MessageRequest::History(request)).await? {
            MessageReply::History(response) => Ok(response),
            _ => unreachable!(),
        }
    }
    /// What there is to hand over. An invite that is still open does not count.
    pub async fn summary(&self) -> Result<HistorySummary, CoreError> {
        match self.ask(HistoryRequest::Summary).await? {
            HistoryResponse::Summary(summary) => Ok(summary),
            _ => unreachable!(),
        }
    }
    /// Lets `to`, another device of the account, have all conversations. They go over whenever both
    /// devices are here. Giving again starts anew and leaves out what is there already.
    pub async fn give(&self, to: InstallationId) -> Result<(), CoreError> {
        self.ask(HistoryRequest::Give(to)).await?;
        Ok(())
    }
    /// Ends the hand-over with `other`, whichever side this device is on. What went over stays.
    pub async fn stop(&self, other: InstallationId) -> Result<(), CoreError> {
        self.ask(HistoryRequest::Stop(other)).await?;
        Ok(())
    }
    /// Goes on with a hand-over that ended as `Full`.
    pub async fn retry(&self, other: InstallationId) -> Result<(), CoreError> {
        self.ask(HistoryRequest::Retry(other)).await?;
        Ok(())
    }
    pub async fn views(&self) -> Result<Vec<HistoryView>, CoreError> {
        match self.ask(HistoryRequest::Views).await? {
            HistoryResponse::Views(views) => Ok(views),
            _ => unreachable!(),
        }
    }
}

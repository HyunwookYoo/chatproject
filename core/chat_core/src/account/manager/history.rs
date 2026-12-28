//! Handing past conversations to another own device, and taking those of one (M9b).
use super::*;
use crate::history::service::{HistoryRequest, HistoryResponse};
use crate::message::{
    history_store::{HistoryDbOp, HistoryDbReply},
    store::{MessageDbOp, MessageDbReply},
};

impl Manager {
    async fn history_db(
        &mut self,
        op: HistoryDbOp,
        request: Request,
    ) -> Result<HistoryDbReply, CoreError> {
        match self.message_db(MessageDbOp::History(op), request).await? {
            MessageDbReply::History(reply) => Ok(reply),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    pub(super) async fn history_asked(
        &mut self,
        asked: HistoryRequest,
        request: Request,
    ) -> Result<HistoryResponse, CoreError> {
        let now = self.services.clock.wall_ms();
        match asked {
            HistoryRequest::Summary => {
                match self.history_db(HistoryDbOp::Summary { now }, request).await? {
                    HistoryDbReply::Summary(summary) => Ok(HistoryResponse::Summary(summary)),
                    _ => Err(unavailable(ErrorCode::InvalidMessage)),
                }
            }
            _ => Err(unavailable(ErrorCode::NotAvailable)),
        }
    }
}

//! The taking side.
#![expect(unused_variables, reason = "M9b Task 4 writes these")]
use super::{Here, HistoryDbReply, R, TakeRow};
use crate::account::InstallationId;
use crate::history::{HistoryEnd, HistoryId, HistoryPage};
use crate::{CoreError, ErrorCode};

fn not_yet() -> CoreError {
    CoreError::new(ErrorCode::NotAvailable, "history_take")
}

pub(super) fn offered(
    here: &Here<'_>,
    from: InstallationId,
    id: HistoryId,
    texts: u64,
    now: u64,
) -> R<HistoryDbReply> {
    Err(not_yet())
}

pub(super) fn take(
    here: &Here<'_>,
    from: InstallationId,
    id: HistoryId,
    page: HistoryPage,
    now: u64,
) -> R<HistoryDbReply> {
    Err(not_yet())
}

pub(super) fn end(
    here: &Here<'_>,
    from: InstallationId,
    end: HistoryEnd,
    now: u64,
) -> R<HistoryDbReply> {
    Err(not_yet())
}

pub(super) fn told(here: &Here<'_>, from: InstallationId, id: HistoryId) -> R<HistoryDbReply> {
    Err(not_yet())
}

/// Empty while nothing here writes a row.
pub(super) fn rows(here: &Here<'_>) -> R<Vec<TakeRow>> {
    Ok(Vec::new())
}

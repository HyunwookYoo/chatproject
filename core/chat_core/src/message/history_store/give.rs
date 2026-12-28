//! The giving side.
#![expect(unused_variables, reason = "M9b Task 3 writes these")]
use super::{GiveRow, Here, HistoryDbReply, R};
use crate::account::InstallationId;
use crate::history::service::HistorySummary;
use crate::history::{HistoryAt, HistoryEnd, HistoryId};
use crate::{CoreError, ErrorCode};

fn not_yet() -> CoreError {
    CoreError::new(ErrorCode::NotAvailable, "history_give")
}

pub(super) fn summary(here: &Here<'_>, now: u64) -> R<HistorySummary> {
    Err(not_yet())
}

pub(super) fn give(
    here: &Here<'_>,
    to: InstallationId,
    id: HistoryId,
    now: u64,
) -> R<HistoryDbReply> {
    Err(not_yet())
}

pub(super) fn page(
    here: &Here<'_>,
    to: InstallationId,
    id: HistoryId,
    at: HistoryAt,
    got: u64,
    now: u64,
) -> R<HistoryDbReply> {
    Err(not_yet())
}

/// `got` texts are there and `skipped` are not.
pub(super) fn ended(
    here: &Here<'_>,
    to: InstallationId,
    id: HistoryId,
    end: HistoryEnd,
    (got, skipped): (u64, u32),
    now: u64,
) -> R<HistoryDbReply> {
    Err(not_yet())
}

pub(super) fn stop(here: &Here<'_>, to: InstallationId, now: u64) -> R<HistoryDbReply> {
    Err(not_yet())
}

pub(super) fn expire(here: &Here<'_>, now: u64) -> R<HistoryDbReply> {
    Err(not_yet())
}

/// Empty while nothing here writes a row.
pub(super) fn rows(here: &Here<'_>) -> R<Vec<GiveRow>> {
    Ok(Vec::new())
}

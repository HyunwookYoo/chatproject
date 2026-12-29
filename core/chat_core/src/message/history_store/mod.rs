//! What this device gives of its past conversations to the account's other devices (`give`), and
//! what it takes of theirs (`take`). One operation is one transaction, so a page and the place
//! after it are stored together or not at all.
mod give;
mod take;

pub(crate) use take::{DONE, FULL, OFFERED, RUNNING, STOPPED};

use super::mls_store::{Fault, finish};
use super::store::{Identity, MessageDbReply, sql_error};
use super::types::ConversationId;
use crate::CoreError;
use crate::account::{InstallationId, storage::schema::LocalAccount};
use crate::history::service::HistorySummary;
use crate::history::{HistoryAt, HistoryEnd, HistoryId, HistoryPage};
use rusqlite::{Connection, Transaction};

type R<T> = Result<T, CoreError>;

pub enum HistoryDbOp {
    /// What there is to give. An invite that is still open does not count.
    Summary {
        now: u64,
    },
    /// The person lets `to` have everything. This takes the place of an earlier permission.
    Give {
        to: InstallationId,
        id: HistoryId,
        now: u64,
    },
    /// `to` asks for the page at `at`, and has `got` texts so far.
    Page {
        to: InstallationId,
        id: HistoryId,
        at: HistoryAt,
        got: u64,
        now: u64,
    },
    /// `to` says how it ended. `skipped` texts are not there.
    GiveEnded {
        to: InstallationId,
        id: HistoryId,
        end: HistoryEnd,
        got: u64,
        skipped: u32,
        now: u64,
    },
    StopGive {
        to: InstallationId,
        now: u64,
    },
    /// Ends the permissions that nobody has used for `GIVE_DAYS_MS`, and the takes that heard nothing for
    /// as long. A time ahead of `now` becomes `now`, or they would last longer.
    Expire {
        now: u64,
    },
    /// `from` offers `texts` texts.
    Offered {
        from: InstallationId,
        id: HistoryId,
        texts: u64,
        now: u64,
    },
    Take {
        from: InstallationId,
        id: HistoryId,
        page: Box<HistoryPage>,
        now: u64,
    },
    EndTake {
        from: InstallationId,
        end: HistoryEnd,
        now: u64,
    },
    /// `from` has heard how it ended.
    TakeTold {
        from: InstallationId,
        id: HistoryId,
    },
    Rows,
    /// `GiveRow::unsent`
    Unsent,
}
impl HistoryDbOp {
    pub(crate) fn writes(&self) -> bool {
        !matches!(self, Self::Summary { .. } | Self::Rows | Self::Unsent)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum HistoryDbReply {
    Summary(HistorySummary),
    Given(HistoryId),
    Page(HistoryPage),
    /// There is no such hand-over, or it goes on no more.
    Gone,
    Took {
        next: Option<HistoryAt>,
        /// The conversations that show something else now.
        changed: Vec<ConversationId>,
        /// A new text waits to be notified (`mailbox_notify`, with the giver as its holder).
        alerts: bool,
    },
    Rows {
        gives: Vec<GiveRow>,
        takes: Vec<TakeRow>,
    },
    Unsent(u32),
    Done,
}

/// A row of `history_give`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GiveRow {
    pub to: InstallationId,
    pub id: HistoryId,
    pub state: u8,
    pub asked_at_ms: u64,
    pub total: u64,
    pub given: u64,
    pub lost: u32,
    pub ended_at_ms: Option<u64>,
    /// Own texts that only this device still sends. Counted, not stored.
    pub unsent: u32,
}

/// A row of `history_take`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakeRow {
    pub from: InstallationId,
    pub id: HistoryId,
    pub state: u8,
    pub started_at_ms: u64,
    pub heard_at_ms: u64,
    pub at: Option<HistoryAt>,
    pub total: u64,
    pub got: u64,
    pub lost: u32,
    pub told: bool,
    pub ended_at_ms: Option<u64>,
}

/// The transaction of one operation, and whose store it is.
struct Here<'a> {
    tx: &'a Transaction<'a>,
    me: Identity,
    local: &'a LocalAccount,
}

pub(super) fn history_op(
    c: &mut Connection,
    me: Identity,
    local: &LocalAccount,
    op: HistoryDbOp,
    fault: Fault,
) -> R<MessageDbReply> {
    let tx = c.transaction().map_err(sql_error)?;
    let here = Here { tx: &tx, me, local };
    let reply = match op {
        HistoryDbOp::Summary { now } => HistoryDbReply::Summary(give::summary(&here, now)?),
        HistoryDbOp::Give { to, id, now } => give::give(&here, to, id, now)?,
        HistoryDbOp::Page {
            to,
            id,
            at,
            got,
            now,
        } => give::page(&here, to, id, at, got, now)?,
        HistoryDbOp::GiveEnded {
            to,
            id,
            end,
            got,
            skipped,
            now,
        } => give::ended(&here, to, id, end, (got, skipped), now)?,
        HistoryDbOp::StopGive { to, now } => give::stop(&here, to, now)?,
        HistoryDbOp::Expire { now } => {
            give::expire(&here, now)?;
            take::expire(&here, now)?;
            HistoryDbReply::Done
        }
        HistoryDbOp::Offered {
            from,
            id,
            texts,
            now,
        } => take::offered(&here, from, id, texts, now)?,
        HistoryDbOp::Take {
            from,
            id,
            page,
            now,
        } => take::take(&here, from, id, *page, now)?,
        HistoryDbOp::EndTake { from, end, now } => take::end(&here, from, end, now)?,
        HistoryDbOp::TakeTold { from, id } => take::told(&here, from, id)?,
        HistoryDbOp::Rows => HistoryDbReply::Rows {
            gives: give::rows(&here)?,
            takes: take::rows(&here)?,
        },
        HistoryDbOp::Unsent => HistoryDbReply::Unsent(give::unsent(&here)?),
    };
    finish(tx, fault)?;
    Ok(MessageDbReply::History(reply))
}

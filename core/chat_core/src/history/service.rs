//! What the app asks of a hand-over.

/// What this device could give to another one of the account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistorySummary {
    pub direct: u32,
    pub groups: u32,
    pub texts: u64,
}

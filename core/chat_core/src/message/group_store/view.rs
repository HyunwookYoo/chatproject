//! What the app shows of a group conversation.
use super::super::{
    store::{invalid, sql_error},
    types::{ConversationId, GroupPhase, GroupSummary},
};
use crate::CoreError;
use rusqlite::{Connection, OptionalExtension, params};

pub(in crate::message) fn summary(
    c: &Connection,
    group: ConversationId,
) -> Result<GroupSummary, CoreError> {
    let phase = phase(c, group)?.ok_or_else(invalid)?;
    let (title, members) = c
        .query_row(
            "SELECT title,members FROM group_chat WHERE conversation=?1",
            params![group.0.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql_error)?;
    Ok(GroupSummary {
        title,
        members,
        phase,
    })
}

pub(super) fn phase(
    c: &Connection,
    group: ConversationId,
) -> Result<Option<GroupPhase>, CoreError> {
    let row = c
        .query_row(
            "SELECT phase,joined_at_ms IS NOT NULL FROM group_chat WHERE conversation=?1",
            params![group.0.as_slice()],
            |r| Ok((r.get::<_, u8>(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    row.map(|row| match row {
        (0, false) => Ok(GroupPhase::Joining),
        (0, true) => Ok(GroupPhase::Member),
        (1, _) => Ok(GroupPhase::Leaving),
        (2, _) => Ok(GroupPhase::Left),
        _ => Err(invalid()),
    })
    .transpose()
}

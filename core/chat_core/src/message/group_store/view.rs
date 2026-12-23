//! What the app shows of a group conversation.
use super::super::{
    store::{invalid, sql_error},
    types::{ConversationId, GroupPhase, GroupSummary},
};
use crate::CoreError;
use rusqlite::{Connection, params};

pub(in crate::message) fn summary(
    c: &Connection,
    group: ConversationId,
) -> Result<GroupSummary, CoreError> {
    let (title, members, phase, joined) = c
        .query_row(
            "SELECT title,members,phase,joined_at_ms IS NOT NULL FROM group_chat WHERE conversation=?1",
            params![group.0.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, u8>(2)?, r.get(3)?)),
        )
        .map_err(sql_error)?;
    let phase = match (phase, joined) {
        (0, false) => GroupPhase::Joining,
        (0, true) => GroupPhase::Member,
        (1, _) => GroupPhase::Leaving,
        (2, _) => GroupPhase::Left,
        _ => return Err(invalid()),
    };
    Ok(GroupSummary {
        title,
        members,
        phase,
    })
}

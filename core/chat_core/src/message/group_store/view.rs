//! What the app shows of a group conversation.
use super::super::{
    store::{invalid, sql_error},
    types::{ConversationId, GroupPhase, GroupSummary},
};
use super::{Group, invite, states};
use crate::CoreError;
use crate::group::service::{GroupMember, GroupView};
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

/// The group as this person sees it.
pub(super) fn view(g: &Group<'_>, wall: u64) -> Result<GroupView, CoreError> {
    let members = g.now.people.iter().map(|(peer, person)| GroupMember {
        peer: *peer,
        name: person.name.clone(),
        owner: g.now.owner == Some(*peer),
        me: *peer == g.me.peer,
        contact: invite::is_contact(g, *peer),
    });
    let title = match g.phase {
        // The changes are gone.
        GroupPhase::Left => summary(g.tx, g.id)?.title,
        _ => g.now.title.clone(),
    };
    Ok(GroupView {
        id: g.id,
        title,
        phase: g.phase,
        connecting: g.now.people.contains_key(&g.me.peer) && states::current(g)?.is_none(),
        i_am_owner: g.now.owner == Some(g.me.peer),
        members: members.collect(),
        invited: invite::invited(g, wall)?,
        full: invite::is_full(g),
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

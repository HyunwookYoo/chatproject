//! What the app shows of a group conversation.
use super::super::{
    store::{bytes, invalid, preview_text, sql_error},
    types::{ConversationId, GroupPhase, GroupSummary},
};
use super::{Group, facts, invite, one, states};
use crate::CoreError;
use crate::account::storage::schema::LocalAccount;
use crate::account::{PeerId, contacts::Contact};
use crate::group::change::ChangeBody;
use crate::group::roster::ChangeSet;
use crate::group::service::{GroupMember, GroupView};
use crate::push::ios_state::Writer;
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

/// The title and the text of a notification for the group. The text is that of the last unread
/// message, after the name of who wrote it: this person's own name for a contact, and of the others
/// the one they go by in the group.
pub(in crate::message) fn notice(
    c: &Connection,
    contacts: &[Contact],
    group: ConversationId,
    unread: u64,
) -> Result<(String, Option<String>), CoreError> {
    let title = summary(c, group)?.title;
    let last = one(
        c,
        "SELECT sender_peer,body FROM message WHERE conversation=?1 AND outgoing=0 AND seen_local=0 ORDER BY lamport DESC,sender_install DESC,msg_id DESC LIMIT 1",
        params![group.0.as_slice()],
        |r| Ok((PeerId(bytes(r, 0)?), r.get::<_, String>(1)?)),
    )?;
    let Some((sender, body)) = last else {
        return Ok((title, None));
    };
    let more = u32::try_from(unread.saturating_sub(1)).unwrap_or(u32::MAX);
    let text = preview_text(&body, more);
    let name = match alias(contacts, sender) {
        Some(alias) => Some(alias),
        None => name(&facts(c, group)?, sender),
    };
    Ok((
        title,
        Some(match name.filter(|name| !name.is_empty()) {
            Some(name) => format!("{name}: {text}"),
            // The group's changes are gone, or somebody's name was never here.
            None => text,
        }),
    ))
}

fn alias(contacts: &[Contact], person: PeerId) -> Option<String> {
    let contact = contacts.iter().find(|contact| contact.peer == person)?;
    Some(contact.alias.clone())
}
/// The title of a group, and the other people who are in it now with the names that `notice` has for them.
pub(in crate::message) fn writers(
    c: &Connection,
    local: &LocalAccount,
    group: ConversationId,
) -> Result<(String, Vec<Writer<'static>>), CoreError> {
    let title = summary(c, group)?.title;
    let (people, me) = (facts(c, group)?.roster().people, local.keys.peer_id());
    let others = people.into_iter().filter(|(person, _)| *person != me);
    let writers = others.map(|(person, known)| Writer {
        person,
        name: alias(&local.contacts, person).unwrap_or(known.name).into(),
        devices: known.devices.into_iter().collect(),
    });
    Ok((title, writers.collect()))
}

/// Also of somebody who is out by now.
fn name(facts: &ChangeSet, person: PeerId) -> Option<String> {
    if let Some(person) = facts.roster().people.remove(&person) {
        return Some(person.name);
    }
    let last = facts.all_accepts(person).last()?;
    match &last.body {
        ChangeBody::Accept { name, .. } => Some(name.clone()),
        _ => None,
    }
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

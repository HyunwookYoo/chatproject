//! What the app shows of a group conversation.
use super::super::{
    store::{bytes, invalid, preview_text, said_by, sql_error},
    types::{ConversationId, GroupPhase, GroupSummary},
};
use super::{Group, facts, invite, join, one, rows, states, write};
use crate::CoreError;
use crate::account::storage::schema::LocalAccount;
use crate::account::{PeerId, contacts::{Contact, is_name}};
use crate::group::roster::ChangeSet;
use crate::group::service::{FormerMember, GroupMember, GroupView};
use crate::group::wire::Entry;
use crate::push::ios_state::Writer;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;

pub(in crate::message) fn summary(
    c: &Connection,
    group: ConversationId,
) -> Result<GroupSummary, CoreError> {
    let phase = phase(c, group)?.ok_or_else(invalid)?;
    let (mut title, members) = c
        .query_row(
            "SELECT title,members FROM group_chat WHERE conversation=?1",
            params![group.0.as_slice()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(sql_error)?;
    if String::is_empty(&title) {
        title = invited_to(c, group)?;
    }
    Ok(GroupSummary {
        title,
        members,
        phase,
    })
}
/// What the inviter called a group that has not told this device its title yet.
fn invited_to(c: &Connection, group: ConversationId) -> Result<String, CoreError> {
    let title = one(
        c,
        "SELECT title FROM group_invite WHERE group_id=?1 ORDER BY state=1 DESC,expires_at_ms DESC LIMIT 1",
        params![group.0.as_slice()],
        |r| r.get(0),
    )?;
    Ok(title.unwrap_or_default())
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
        None => names(c, group, facts(c, group)?)?.remove(&sender),
    };
    Ok((
        title,
        Some(match name.filter(|name| !name.is_empty()) {
            Some(name) => said_by(&name, &text),
            // The group's changes are gone, or somebody's name was never here.
            None => text,
        }),
    ))
}

/// `None`: the name that the person took in the group is shown.
fn alias(contacts: &[Contact], person: PeerId) -> Option<String> {
    let contact = contacts.iter().find(|contact| contact.peer == person)?;
    is_name(&contact.alias).then(|| contact.alias.clone())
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

/// What everybody goes by who is in the group by these facts, or whose messages may still be here.
pub(in crate::message) fn names(
    c: &Connection,
    group: ConversationId,
    mut facts: ChangeSet,
) -> Result<BTreeMap<PeerId, String>, CoreError> {
    let kept = rows(
        c,
        "SELECT person,name FROM group_name WHERE conversation=?1",
        params![group.0.as_slice()],
        |r| Ok((PeerId(bytes(r, 0)?), r.get(1)?)),
    )?;
    // The change that has the name may not count any more.
    for body in rows(
        c,
        "SELECT body FROM group_change g WHERE conversation=?1 AND counts=0 AND kind=1 AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=?1 AND m.sender_peer=g.person)",
        params![group.0.as_slice()],
        |r| r.get::<_, Vec<u8>>(0),
    )? {
        facts.insert(Entry::stored_fact(&body)?)?;
    }
    let mut names: BTreeMap<PeerId, String> = kept.into_iter().collect();
    names.extend(facts.names());
    Ok(names)
}
/// The names of the other people of whom the conversation shows a message or a line.
fn writers_names(g: &Group<'_>) -> Result<Vec<FormerMember>, CoreError> {
    let mut names = names(g.tx, g.id, g.facts.clone())?;
    names.remove(&g.me.peer);
    let mut writers = Vec::new();
    for (peer, name) in names {
        let wrote = one(
            g.tx,
            "SELECT 1 FROM message WHERE conversation=?1 AND sender_peer=?2 LIMIT 1",
            params![g.id.0.as_slice(), peer.0.as_slice()],
            |_| Ok(()),
        )?;
        if wrote.is_some() {
            writers.push(FormerMember { peer, name });
        }
    }
    Ok(writers)
}
/// Before the changes go, which are what has the names.
pub(super) fn keep_names(g: &Group<'_>) -> Result<(), CoreError> {
    for FormerMember { peer, name } in writers_names(g)? {
        write(
            g.tx,
            "INSERT OR REPLACE INTO group_name VALUES(?1,?2,?3)",
            params![g.id.0.as_slice(), peer.0.as_slice(), name],
        )?;
    }
    Ok(())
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
    // Only a guest may take its `Accept` back. That would also end the stay on an own device that is in,
    // so what an own device said counts until the group's changes are here.
    let may_be_in = g.phase == GroupPhase::Joining && join::is_learned(g)?;
    let is_in = g.now.people.contains_key(&g.me.peer);
    let mut former = writers_names(g)?;
    former.retain(|person| !g.now.people.contains_key(&person.peer));
    Ok(GroupView {
        id: g.id,
        title: summary(g.tx, g.id)?.title,
        phase: g.phase,
        connecting: may_be_in || (is_in && states::current(g)?.is_none()),
        i_am_owner: g.now.owner == Some(g.me.peer),
        members: members.collect(),
        former,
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

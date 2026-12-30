//! This device's own texts, and what the people in the group have read (M9 design 7.4, 9.1, 10).
//!
//! Everything a text still needs is in its rows, so a crash or a lost link leaves nothing behind
//! that a later turn does not find:
//!
//! | an own text | `message` | `group_text` |
//! |---|---|---|
//! | is written, and waits to be sealed | `outcome` 0 | `hash` NULL |
//! | is sealed, and nobody else has it | `outcome` 0 | `hash` and the state it was sealed in, `sealed` 1 |
//! | somebody else has it, and this device knows of a reason why they may not open it, or somebody is `still_to_come` | `outcome` 0 | `sealed` 2 |
//! | the same, and it knows of none: the text is sent | `outcome` 1 | `sealed` 1 |
//! | is sent, and they can open it | `outcome` 1 | `sealed` 2 |
//! | its branch lost (`states::lost_texts`), or they cannot open it (`settle`) | `outcome` 0 | `hash` NULL, `sealed` 1 |
//! | was written `alone`, and somebody came before it was sealed (again) | `outcome` 0 | `hash` NULL, `sealed` 2 |
//! | will not go any more (`cancel`) | `cancel_requested` 1 | no row |
//! | lost its branch before the app was updated to this table: it waits to be sealed again | `outcome` 1 | `hash` NULL |
//!
//! A text is for whoever is in when it goes out. As long as the others cannot open what was sealed, it has
//! not gone out, and is sealed again for everybody who is in by then. But what was written while nobody
//! else was in never goes to anybody else.
//!
//! On the person's other devices it is one sent text, without a `group_text` row. How many have read
//! it is counted from `group_read`, which has one position for each time a person was in.
use super::super::mls_group::signer_of;
use super::super::mls_store::TEXT_LIMIT;
use super::super::store::{bytes, find, integer, invalid, notify_items, uint};
use super::entries::{self, DONE, JOINED_LINE, LAMPORT_LEAD, LEFT_LINE, REMOVED_LINE};
use super::states::{self, State};
use super::*;
use crate::account::{InstallationId, random_secret};
use crate::event::NotifyItem;
use crate::group::KEEP_BACK;
use crate::group::mls::{self, Mark};
use crate::group::work::work;
use crate::mls::MAX_PAST_EPOCHS;
use crate::mls::payload::{ChatMessage, Content};

/// Who else is in the group now, and the lines about whoever came or went, by their place in the
/// conversation. That tells whether nobody else was in when an own device wrote a text. The first line about
/// a person after the text says whether they were in before it, and without one they were in as they are now.
struct Company {
    now: BTreeSet<PeerId>,
    lines: Vec<Line>,
    joined_at: Option<i64>,
}
struct Line {
    row: i64,
    at: i64,
    person: PeerId,
    kind: u8,
}
impl Company {
    fn read(g: &Group<'_>) -> R<Self> {
        let mut lines = rows(g.tx, &lines_sql(), params![g.id.0.as_slice()], |r| {
            Ok(Line {
                row: r.get(0)?,
                at: r.get(1)?,
                person: PeerId(bytes(r, 2)?),
                kind: r.get(3)?,
            })
        })?;
        lines.retain(|line| line.person != g.me.peer);
        let joined_at = one(
            g.tx,
            "SELECT joined_at_ms FROM group_chat WHERE conversation=?1",
            params![g.id.0.as_slice()],
            |r| r.get(0),
        )?;
        let now = g.now.people.keys().copied();
        Ok(Self {
            now: now.filter(|person| *person != g.me.peer).collect(),
            lines,
            joined_at: joined_at.flatten(),
        })
    }
    /// The lines after a text of this device, and since when they count.
    ///
    /// What this device stored after its own text is such a line, unless its time is older: then it came with
    /// a history. The time this device came in at bounds that, for a clock that was set back.
    fn after(&self, row: i64, sent_at: i64) -> (&[Line], i64) {
        let from = self.lines.partition_point(|line| line.row <= row);
        let since = self.joined_at.map_or(i64::MAX, |at| at.min(sent_at));
        (&self.lines[from..], since)
    }
    /// A text of another own device may come here long after it was written, so there only the times tell.
    fn since(&self, sent_at: i64) -> (&[Line], i64) {
        (&self.lines, sent_at)
    }
    fn alone(&self, (lines, since): (&[Line], i64)) -> bool {
        let lines = lines.iter().rev().filter(|line| line.at >= since);
        // The last one that goes in here is the first line. The rows tell which one that is, and not the times:
        // the clock may have been set back between two lines. Those of a history come newest first, so there it
        // is the last line. That is accepted, as it needs somebody who left and came back.
        let first: BTreeMap<_, _> = lines.map(|line| (&line.person, line.kind)).collect();
        let mut people = self.now.iter().chain(first.keys().copied());
        people.all(|person| first.get(person) == Some(&JOINED_LINE))
    }
}
/// The index `message_line` has just these.
fn lines_sql() -> String {
    format!(
        "SELECT rowid,recv_at_ms,sender_peer,kind FROM message WHERE conversation=?1 AND kind IN ({JOINED_LINE},{LEFT_LINE},{REMOVED_LINE}) AND sender_install=zeroblob(32) ORDER BY rowid"
    )
}
/// Whether nobody else was in the group when an own device wrote this text, as far as that shows here.
pub(super) fn alone(g: &Group<'_>, maker: InstallationId, id: MessageId) -> R<bool> {
    let company = Company::read(g)?;
    let text = one(
        g.tx,
        "SELECT rowid,sent_at_ms FROM message WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            maker.0.as_slice(),
            id.0.as_slice()
        ],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some((row, sent_at)) = text else {
        return Ok(company.now.is_empty());
    };
    Ok(company.alone(if maker == g.me.installation {
        company.after(row, sent_at)
    } else {
        company.since(sent_at)
    }))
}
/// The texts of this device that are not sent. The index `message_unsent` has just these, so what was sent
/// is not read.
const UNSENT: &str = "sender_install=?1 AND outgoing=1 AND outcome=0 AND cancel_requested=0";
fn unsent_groups_sql() -> String {
    format!(
        "SELECT conversation FROM group_chat c WHERE EXISTS(SELECT 1 FROM message m WHERE m.conversation=c.conversation AND {UNSENT})"
    )
}
fn unsent_sql() -> String {
    format!("SELECT rowid,sent_at_ms FROM message WHERE conversation=?2 AND {UNSENT}")
}
const UNSEALED: &str = "SELECT count(*) FROM group_text t CROSS JOIN message m ON m.conversation=t.conversation AND m.sender_peer=?1 AND m.sender_install=?2 AND m.msg_id=t.msg_id WHERE t.conversation=?3 AND t.hash IS NULL AND t.sealed<2 AND m.outcome=0 AND m.cancel_requested=0";
/// The groups with a text of this device that is not sent.
pub(in crate::message) fn unsent_groups(
    tx: &Transaction<'_>,
    me: InstallationId,
) -> R<Vec<GroupId>> {
    rows(tx, &unsent_groups_sql(), params![me.0.as_slice()], |r| {
        bytes(r, 0).map(ConversationId)
    })
}
/// How many texts of this device nobody else has, and somebody else may still get.
pub(in crate::message) fn unsent(g: &Group<'_>) -> R<u32> {
    let unsealed: Option<u32> = one(
        g.tx,
        UNSEALED,
        params![
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            g.id.0.as_slice()
        ],
        |r| r.get(0),
    )?;
    Ok(unsealed.unwrap_or(0) + owed(g)?)
}
/// How many of them are sealed. What was written `alone` never goes to anybody else, so it is none of them.
/// It stays unsent for good, so there can be many such texts, and none of them is looked at one by one.
fn owed(g: &Group<'_>) -> R<u32> {
    let company = Company::read(g)?;
    if company.now.is_empty() && company.lines.is_empty() {
        return Ok(0);
    }
    let mut count = 0;
    let texts = rows(
        g.tx,
        &unsent_sql(),
        params![g.me.installation.0.as_slice(), g.id.0.as_slice()],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
    )?;
    // The same lines count for all texts between two of them, so it is judged once for these.
    let mut judged = BTreeMap::new();
    for (row, sent_at) in texts {
        let (lines, since) = company.after(row, sent_at);
        let counted = lines.iter().filter(|line| line.at >= since).count();
        let alone = *judged
            .entry((lines.len(), counted))
            .or_insert_with(|| company.alone((lines, since)));
        if !alone {
            let sealed = one(
                g.tx,
                "SELECT 1 FROM message m JOIN group_text t USING(conversation,msg_id) WHERE m.rowid=?1 AND t.hash IS NOT NULL",
                params![row],
                |_| Ok(()),
            )?;
            count += u32::from(sealed.is_some());
        }
    }
    Ok(count)
}
/// The first epoch that whoever is in this state still has keys of (`states::trim`).
fn keys_from(state: &State) -> u64 {
    state.epoch.saturating_sub(MAX_PAST_EPOCHS as u64 + KEEP_BACK)
}

/// The own texts (`t`, `m`) that wait to be sealed.
const TO_SEAL: &str = "group_text t JOIN message m ON m.conversation=t.conversation AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=t.msg_id WHERE t.conversation=?1 AND t.hash IS NULL AND (t.sealed<2 OR m.outcome=1)";

/// What this device seals next in a group.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Due {
    /// The first text that waits.
    Text,
    /// How far this person has read.
    Read,
}

fn own_key(g: &Group<'_>, id: MessageId) -> MessageKey {
    MessageKey {
        conversation: g.id,
        sender: g.me.peer,
        installation: g.me.installation,
        id,
    }
}

/// Writes a text of this device. The same one again changes nothing.
pub(super) fn write_text(
    g: &Group<'_>,
    id: MessageId,
    body: String,
    now: u64,
    wall: u64,
) -> R<MessageView> {
    let key = own_key(g, id);
    if let Some(before) = find(g.tx, key)? {
        return if before.body == body {
            Ok(before)
        } else {
            Err(CoreError::new(
                ErrorCode::MessageConflict,
                "message_id_conflict",
            ))
        };
    }
    if body.is_empty() {
        return Err(invalid());
    }
    if body.len() > TEXT_LIMIT {
        return Err(CoreError::new(
            ErrorCode::MessageTooLarge,
            "message_text_too_large",
        ));
    }
    // A person who is in may write before this device is: the text waits for its state.
    let member = match g.phase {
        GroupPhase::Member => true,
        GroupPhase::Joining => g.now.people.contains_key(&g.me.peer),
        GroupPhase::Leaving | GroupPhase::Left => false,
    };
    if !member {
        return Err(CoreError::new(ErrorCode::NotAvailable, "group_not_member"));
    }
    write(
        g.tx,
        "UPDATE conversation SET lamport_max=min(lamport_max,9223372036854775806)+1 WHERE id=?1",
        params![g.id.0.as_slice()],
    )?;
    write(
        g.tx,
        "INSERT INTO message SELECT ?1,?2,?3,?4,lamport_max,zeroblob(32),zeroblob(32),?5,?5,?6,1,0,NULL,NULL,1,0,NULL,NULL,X'',1 FROM conversation WHERE id=?1",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            id.0.as_slice(),
            integer(wall)?,
            body
        ],
    )?;
    write(
        g.tx,
        "INSERT INTO group_text VALUES(?1,?2,NULL,NULL,0,?3)",
        params![g.id.0.as_slice(), id.0.as_slice(), integer(now)?],
    )?;
    g.changed()?;
    find(g.tx, key)?.ok_or_else(corrupt)
}

/// This device just came in, and the newest text of whoever let it in has this `place`. The next text goes
/// below that, and before it those that were written while it had no state: they are not sealed yet.
/// Any member can say any number, so it counts no more than the lamport of a text (`entries::place`).
pub(super) fn go_below(g: &Group<'_>, place: u64) -> R<()> {
    let here = entries::newest_lamport(g.tx, g.id)?;
    let mut last = place.min(here.saturating_add(LAMPORT_LEAD)).max(here);
    let waiting = rows(
        g.tx,
        &format!("SELECT m.rowid FROM {TO_SEAL} ORDER BY m.lamport"),
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
        |r| r.get::<_, i64>(0),
    )?;
    for row in waiting {
        last += 1;
        write(
            g.tx,
            "UPDATE message SET lamport=?2 WHERE rowid=?1",
            params![row, integer(last)?],
        )?;
    }
    write(
        g.tx,
        "UPDATE conversation SET lamport_max=?2 WHERE id=?1",
        params![g.id.0.as_slice(), integer(last)?],
    )?;
    Ok(())
}

/// Seals what is due in the current state and keeps the entry. `Busy`: somebody who has to go could
/// read it. That is judged here, where it is sealed, and nothing is.
pub(super) fn seal(
    g: &Group<'_>,
    due: Due,
    (push, met): (bool, bool),
    (now, wall): (u64, u64),
) -> R<GroupDbReply> {
    let nothing = GroupDbReply::Sealed {
        entry: None,
        more: false,
    };
    let Some(state) = states::current(g)?.filter(|_| may_seal(g)) else {
        return Ok(nothing);
    };
    let leaves = entries::leaves(g)?;
    let others = others(g, &leaves);
    if met {
        settle(g, &state, &leaves)?;
    }
    let message = match due {
        Due::Text => match next_text(g)? {
            Some(first) if others && alone(g, g.me.installation, first.msg_id)? => {
                pass_alone(g)?;
                next_text(g)?
            }
            first => first,
        },
        Due::Read => next_read(g, wall)?,
    };
    let Some(message) = message else {
        return Ok(nothing);
    };
    if leaves.iter().any(|leaf| !g.now.allows(leaf.device)) {
        return Ok(GroupDbReply::Busy);
    }
    let mark = match due {
        Due::Text => Mark::text(g.me, message.msg_id),
        Due::Read => Mark::Read,
    };
    let entry = seal_app(g, &state, mark, &message.encode_padded()?, wall)?;
    let hash = Entry::hash(&entry);
    let sealed_in = state.hash.0.as_slice();
    match message.content {
        Content::GroupRead { lamport } => {
            write(
                g.tx,
                "UPDATE group_chat SET read_to=?2,read_in=?3,read_at_ms=?4 WHERE conversation=?1",
                params![
                    g.id.0.as_slice(),
                    integer(lamport)?,
                    sealed_in,
                    integer(now)?
                ],
            )?;
        }
        _ => {
            queue::add(g, &[hash], &queue::with_queue(g)?, wall)?;
            entries::carries(g, hash, g.me, message.msg_id)?;
            let first = write(
                g.tx,
                "UPDATE group_text SET sealed=1 WHERE conversation=?1 AND msg_id=?2 AND sealed=0",
                params![g.id.0.as_slice(), message.msg_id.0.as_slice()],
            )?;
            if push && first > 0 {
                super::push::wait_for(g, message.msg_id, wall)?;
            } else if push {
                super::push::wait_for_newcomers(g, message.msg_id, hash, &leaves, wall)?;
            }
            write(
                g.tx,
                "UPDATE group_text SET hash=?3,commit_hash=?4,sealed=1 WHERE conversation=?1 AND msg_id=?2",
                params![
                    g.id.0.as_slice(),
                    message.msg_id.0.as_slice(),
                    hash.0.as_slice(),
                    sealed_in
                ],
            )?;
            // Nobody has this entry yet, whatever a version before said of the last one.
            if set_sent(g, message.msg_id, false)? {
                g.changed()?;
            }
        }
    }
    let more = due == Due::Text && next_text(g)?.is_some();
    Ok(GroupDbReply::Sealed {
        entry: Some(hash),
        more,
    })
}
/// The texts up to the first that was not written `alone` are not sealed any more. There may be thousands.
fn pass_alone(g: &Group<'_>) -> R<()> {
    let company = Company::read(g)?;
    let texts = rows(
        g.tx,
        &format!("SELECT m.rowid,m.sent_at_ms,m.msg_id FROM {TO_SEAL} ORDER BY m.lamport"),
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
        |r| Ok((r.get(0)?, r.get(1)?, MessageId(bytes(r, 2)?))),
    )?;
    let mut news = false;
    for (row, sent_at, id) in texts {
        if !company.alone(company.after(row, sent_at)) {
            break;
        }
        set_sealed(g, id, 2)?;
        news |= set_sent(g, id, false)?;
    }
    if news {
        g.changed()?;
    }
    Ok(())
}
fn others(g: &Group<'_>, leaves: &[Leaf]) -> bool {
    leaves.iter().any(|leaf| leaf.device.peer != g.me.peer)
}
/// The sealed texts of which it only shows where the others are whether they can open them, and whether
/// they can if this device is there now. One that nobody else has is among them only if not: it is still to
/// be handed on.
///
/// Whoever came after a text was sealed cannot open it. That does not count for one that is sent by all
/// that this device knew: the others may have read it long before. While somebody is `still_to_come`, a
/// text that the others can open is not among them: it is sealed again when that one has a leaf, and not
/// before.
fn unsure(g: &Group<'_>, state: &State, leaves: &[Leaf]) -> R<Vec<(MessageId, bool)>> {
    if !others(g, leaves) {
        return Ok(Vec::new());
    }
    let texts = rows(
        g.tx,
        "SELECT t.msg_id,t.sealed=2,m.outcome=1,e.epoch FROM group_text t JOIN message m ON m.conversation=t.conversation AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=t.msg_id JOIN group_entry e ON e.conversation=t.conversation AND e.hash=t.hash WHERE t.conversation=?1 AND NOT(t.sealed=2 AND m.outcome=1)",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
        |r| {
            let (had, sent) = (r.get::<_, bool>(1)?, r.get::<_, bool>(2)?);
            Ok((MessageId(bytes(r, 0)?), had, sent, uint(r, 3)?))
        },
    )?;
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let oldest = texts.iter().map(|text| text.3).min().unwrap_or(0);
    let (keys, all_in) = (keys_from(state), all_in_since(g, state, oldest)?);
    let to_come = still_to_come(g, leaves)?;
    let open = texts.into_iter().filter_map(|(id, had, sent, epoch)| {
        let opens = epoch >= keys && (sent || epoch >= all_in);
        (sent || !opens || had && !to_come).then_some((id, opens))
    });
    Ok(open.collect())
}
/// Whether somebody is in who has no leaf, and whom the next Commit gives one. Nothing that is sealed before
/// that is for them. Another device of somebody who has a leaf does not count.
fn still_to_come(g: &Group<'_>, leaves: &[Leaf]) -> R<bool> {
    let has_leaf = |person: &PeerId| leaves.iter().any(|leaf| leaf.device.peer == *person);
    if g.now.people.keys().all(has_leaf) {
        return Ok(false);
    }
    let asking = entries::asking(g, leaves)?.into_iter();
    let joins = asking.map(|(device, join)| (device, join.join_at));
    let have: Vec<_> = leaves
        .iter()
        .map(|leaf| (leaf.device, leaf.join_at))
        .collect();
    let next = work(&g.now, g.me, &have, &joins.collect());
    Ok(next.add.iter().any(|device| !has_leaf(&device.peer)))
}
/// `serve::all_in_since`, which only has to be known for a text from before this state.
fn all_in_since(g: &Group<'_>, state: &State, epoch: u64) -> R<u64> {
    if epoch < state.epoch {
        serve::all_in_since(g)
    } else {
        Ok(0)
    }
}
/// This device is where the others are: what is `unsure` is sent, or waits to be sealed again.
fn settle(g: &Group<'_>, state: &State, leaves: &[Leaf]) -> R<()> {
    let texts = unsure(g, state, leaves)?;
    for (id, opens) in &texts {
        if *opens {
            set_sealed(g, *id, 2)?;
            set_sent(g, *id, true)?;
        } else {
            unseal(g, *id)?;
        }
    }
    if !texts.is_empty() {
        g.changed()?;
    }
    Ok(())
}
/// The text waits to be sealed again. Whoever has the entry may not open it.
pub(super) fn unseal(g: &Group<'_>, id: MessageId) -> R<()> {
    write(
        g.tx,
        "UPDATE group_text SET hash=NULL,commit_hash=NULL,sealed=1 WHERE conversation=?1 AND msg_id=?2",
        params![g.id.0.as_slice(), id.0.as_slice()],
    )?;
    set_sent(g, id, false).map(|_| ())
}
/// Whether that is news.
fn set_sent(g: &Group<'_>, id: MessageId, sent: bool) -> R<bool> {
    let changed = write(
        g.tx,
        "UPDATE message SET outcome=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4 AND outcome=1-?5",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            id.0.as_slice(),
            sent
        ],
    )?;
    Ok(changed > 0)
}
fn set_sealed(g: &Group<'_>, id: MessageId, sealed: u8) -> R<()> {
    write(
        g.tx,
        "UPDATE group_text SET sealed=?3 WHERE conversation=?1 AND msg_id=?2",
        params![g.id.0.as_slice(), id.0.as_slice(), sealed],
    )?;
    Ok(())
}
/// A device of somebody else has this entry, or its queue, and it carries this text. Returns whether the
/// text is sent now. If this device may not be where the others are, `settle` tells for good.
pub(super) fn landed(g: &Group<'_>, id: MessageId, hash: EntryHash, met: Met) -> R<bool> {
    let now = one(
        g.tx,
        "SELECT t.sealed=2,m.outcome=1,e.epoch FROM group_text t JOIN message m ON m.conversation=t.conversation AND m.sender_peer=?2 AND m.sender_install=?3 AND m.msg_id=t.msg_id JOIN group_entry e ON e.conversation=t.conversation AND e.hash=t.hash WHERE t.conversation=?1 AND t.msg_id=?4 AND t.hash=?5",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            id.0.as_slice(),
            hash.0.as_slice()
        ],
        |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?, uint(r, 2)?)),
    )?;
    let Some((had, sent, epoch)) = now else {
        return Ok(false);
    };
    let opens = match states::current(g)? {
        Some(state) if epoch >= keys_from(&state) => {
            sent || epoch >= all_in_since(g, &state, epoch)?
                && !still_to_come(g, &entries::leaves(g)?)?
        }
        _ => false,
    };
    match met {
        Met::Yes if opens => {
            set_sealed(g, id, 2)?;
            set_sent(g, id, true)
        }
        Met::Unknown if opens && !had => set_sent(g, id, true),
        _ if !sent => set_sealed(g, id, 2).map(|()| false),
        _ => Ok(false),
    }
}
fn may_seal(g: &Group<'_>) -> bool {
    g.phase == GroupPhase::Member && g.now.allows(g.me)
}
/// Seals bytes in the current state and keeps them as an entry of this device.
pub(super) fn seal_app(
    g: &Group<'_>,
    state: &State,
    mark: Mark,
    plaintext: &[u8],
    wall: u64,
) -> R<Vec<u8>> {
    let provider = states::open(g, state)?;
    let (signer, _) = signer_of(g.local);
    let ciphertext = mls::seal(&provider, &signer, g.id, mark, plaintext)?;
    g.flush(&provider)?;
    let epoch = state.epoch;
    let entry = Entry::App { epoch, ciphertext }.encode();
    entries::keep(g, &entry, DONE, Some(g.me), wall)?;
    Ok(entry)
}

fn next_text(g: &Group<'_>) -> R<Option<ChatMessage>> {
    one(
        g.tx,
        &format!(
            "SELECT m.msg_id,m.lamport,m.sent_at_ms,m.body FROM {TO_SEAL} ORDER BY m.lamport LIMIT 1"
        ),
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
        |r| {
            Ok(ChatMessage {
                msg_id: MessageId(bytes(r, 0)?),
                lamport: uint(r, 1)?,
                prev_hash: [0; 32],
                sent_at_ms: uint(r, 2)?,
                content: Content::Text { body: r.get(3)? },
            })
        },
    )
}
/// How far this person has read, if the others were not told that yet and may be.
fn untold_read(g: &Group<'_>) -> R<Option<(u64, u64)>> {
    one(
        g.tx,
        "SELECT r.lamport,c.read_at_ms FROM group_chat c JOIN group_read r ON r.conversation=c.conversation AND r.person=?2 WHERE c.conversation=?1 AND r.lamport>c.read_to AND (SELECT share_read FROM service_local WHERE id=1) ORDER BY r.lamport DESC LIMIT 1",
        params![g.id.0.as_slice(), g.me.peer.0.as_slice()],
        |r| Ok((uint(r, 0)?, uint(r, 1)?)),
    )
}
fn next_read(g: &Group<'_>, wall: u64) -> R<Option<ChatMessage>> {
    let Some((lamport, _)) = untold_read(g)? else {
        return Ok(None);
    };
    let random = random_secret()?;
    let id = random.as_bytes().first_chunk().copied();
    Ok(Some(ChatMessage {
        msg_id: MessageId(id.ok_or_else(corrupt)?),
        lamport: 0,
        prev_hash: [0; 32],
        sent_at_ms: wall,
        content: Content::GroupRead { lamport },
    }))
}

/// What waits to be sealed, and what this device could not open. All of it is empty while this device
/// can do nothing about it.
#[derive(Clone, Default)]
pub struct Waiting {
    /// When the oldest text was written that can be sealed (scheduler time).
    pub text_since: Option<u64>,
    /// There is one that is known to be sent, or has to be sealed again, once this device has met the others.
    pub unsure: bool,
    /// There is one that is sealed, and somebody is `still_to_come` whom it is for too.
    pub owes: bool,
    /// When the last read position was sealed (scheduler time), if there is a newer one.
    pub read_after: Option<u64>,
    /// The place in the log of the newest entry with a text that no state here opens, 0 if there is
    /// none.
    pub unopened: u64,
}
/// `leaves` are the current state's.
pub(super) fn waiting(g: &Group<'_>, leaves: &[Leaf]) -> R<Waiting> {
    let Some(state) = states::current(g)?.filter(|_| may_seal(g)) else {
        return Ok(Waiting::default());
    };
    let id = params![g.id.0.as_slice()];
    let since = one(
        g.tx,
        &format!("SELECT min(t.written_at_ms) FROM {TO_SEAL}"),
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
        |r| Ok(r.get::<_, Option<i64>>(0)?.map(i64::unsigned_abs)),
    )?;
    let newest = one(
        g.tx,
        &format!("SELECT seq FROM group_entry WHERE {UNOPENED} ORDER BY seq DESC LIMIT 1"),
        id,
        |r| uint(r, 0),
    )?;
    Ok(Waiting {
        text_since: since.flatten(),
        unsure: !unsure(g, &state, leaves)?.is_empty(),
        owes: still_to_come(g, leaves)? && owed(g)? > 0,
        read_after: untold_read(g)?.map(|read| read.1),
        unopened: newest.unwrap_or(0).max(missed::newest(g)?),
    })
}
/// Entries whose text every member's device is asked for. One that says it is a read position is not
/// among them: whoever changed what an entry says made another entry, which its maker does not know.
const UNOPENED: &str = "conversation=?1 AND state=2 AND kind=2 AND tag IS NOT X''";
/// The first of them after this place and up to that one, or `any`, each as likely as the others. A
/// device of somebody else is asked for the missed ones here too, and an own one by `missed::next`.
pub(super) fn next_unopened(
    g: &Group<'_>,
    from: DeviceId,
    after: u64,
    to: u64,
    any: bool,
) -> R<Option<(u64, EntryHash)>> {
    let order = if any { "random()" } else { "seq" };
    one(
        g.tx,
        &format!(
            "SELECT seq,hash FROM (SELECT seq,hash FROM group_entry WHERE {UNOPENED} UNION ALL SELECT seq,hash FROM group_entry WHERE ?4 AND conversation=?1 AND state=4) WHERE seq>?2 AND seq<=?3 ORDER BY {order} LIMIT 1"
        ),
        params![
            g.id.0.as_slice(),
            integer(after)?,
            integer(to)?,
            from.peer != g.me.peer
        ],
        |r| Ok((uint(r, 0)?, EntryHash(bytes(r, 1)?))),
    )
}

// Reads

/// The person has seen everything up to `lamport` on this device. The others hear of it later, if the
/// person shares that. Returns the notification as it is now, if that changed.
pub(super) fn read(g: &Group<'_>, lamport: u64) -> R<Vec<NotifyItem>> {
    let lamport = lamport.min(i64::MAX as u64);
    let changed = see(g, lamport)?;
    let seen = one(
        g.tx,
        "SELECT max(lamport) FROM message WHERE conversation=?1 AND kind=1 AND outgoing=0 AND lamport<=?2 AND (SELECT share_read FROM service_local WHERE id=1)",
        params![g.id.0.as_slice(), integer(lamport)?],
        |r| Ok(r.get::<_, Option<i64>>(0)?.map(i64::unsigned_abs)),
    )?;
    if let Some(seen) = seen.flatten().filter(|_| g.phase == GroupPhase::Member) {
        raise(g, g.me.peer, seen)?;
    }
    if !changed {
        return Ok(Vec::new());
    }
    notify_items(g.tx, &g.local.contacts, &[], &[g.id])
}
/// Nothing up to `lamport` is unread any more. Whether the notification has to follow that.
fn see(g: &Group<'_>, lamport: u64) -> R<bool> {
    let seen = write(
        g.tx,
        "UPDATE message SET seen_local=1 WHERE conversation=?1 AND outgoing=0 AND seen_local=0 AND lamport<=?2",
        params![g.id.0.as_slice(), integer(lamport)?],
    )?;
    if seen > 0 {
        write(
            g.tx,
            "UPDATE conversation SET unread=unread-?2 WHERE id=?1",
            params![g.id.0.as_slice(), seen as i64],
        )?;
        g.changed()?;
    }
    let ended = super::super::push_store::read_up(g.tx, g.id)?;
    Ok(seen > 0 || ended)
}
/// A person's position never goes back. Whether it went on.
fn raise(g: &Group<'_>, person: PeerId, lamport: u64) -> R<bool> {
    let raised = write(
        g.tx,
        "INSERT INTO group_read SELECT ?1,?2,coalesce(max(since),0),max(?3,coalesce(max(since),0)) FROM group_read WHERE conversation=?1 AND person=?2 ON CONFLICT DO UPDATE SET lamport=excluded.lamport WHERE excluded.lamport>lamport",
        params![g.id.0.as_slice(), person.0.as_slice(), integer(lamport)?],
    )?;
    Ok(raised > 0)
}
/// This person, or all, have read nothing that is newer than the newest message here.
pub(super) fn end_reads(tx: &Transaction<'_>, group: GroupId, person: Option<PeerId>) -> R<()> {
    write(
        tx,
        "UPDATE group_read SET lamport=min(lamport,max(since,(SELECT lamport_max FROM conversation WHERE id=?1))) WHERE conversation=?1 AND person=coalesce(?2,person)",
        params![
            group.0.as_slice(),
            person.as_ref().map(|person| person.0.as_slice())
        ],
    )?;
    Ok(())
}
/// After a change: the reads of whoever went end, and whoever came reads what comes from now on.
/// This person's own position stays one: it is told to the others, who would take a new one for a read.
pub(super) fn follow_people(g: &Group<'_>, before: &Roster) -> R<()> {
    let went = |person: &&PeerId| !g.now.people.contains_key(person);
    for person in before.people.keys().filter(went) {
        end_reads(g.tx, g.id, Some(*person))?;
    }
    let came = |person: &&PeerId| **person != g.me.peer && !before.people.contains_key(person);
    for person in g.now.people.keys().filter(came) {
        write(
            g.tx,
            "INSERT INTO group_read SELECT id,?2,lamport_max,lamport_max FROM conversation WHERE id=?1 ON CONFLICT DO NOTHING",
            params![g.id.0.as_slice(), person.0.as_slice()],
        )?;
    }
    Ok(())
}
/// `maker` says how far its person has read. Whether that was another device of this account and the
/// notification has to follow: what is read there is read here, and the others were told.
pub(super) fn take_read(g: &Group<'_>, maker: DeviceId, lamport: u64) -> R<bool> {
    if g.phase != GroupPhase::Member || !g.now.allows(maker) {
        return Ok(false);
    }
    let here = entries::newest_lamport(g.tx, g.id)?;
    let most = here.saturating_add(LAMPORT_LEAD).min(i64::MAX as u64);
    let lamport = lamport.min(most);
    if raise(g, maker.peer, lamport)? {
        g.changed()?;
    }
    if maker.peer != g.me.peer {
        return Ok(false);
    }
    write(
        g.tx,
        "UPDATE group_chat SET read_in=NULL,read_to=?2 WHERE conversation=?1 AND read_to<=?2",
        params![g.id.0.as_slice(), integer(lamport)?],
    )?;
    // Not `lamport_max`, which may be the place of texts that this device never had (`go_below`).
    let newest = one(
        g.tx,
        "SELECT lamport FROM message WHERE conversation=?1 ORDER BY lamport DESC LIMIT 1",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )?;
    let newest = newest.unwrap_or(0);
    if lamport > newest {
        write(
            g.tx,
            "UPDATE group_chat SET ahead_from=iif(ahead_to>=?2,ahead_from,?2),ahead_to=max(ahead_to,?3) WHERE conversation=?1",
            params![g.id.0.as_slice(), integer(newest)?, integer(lamport)?],
        )?;
    }
    see(g, lamport)
}
/// Whether the person read texts on another device that are not known to have come here.
pub(super) fn is_read_ahead(tx: &Transaction<'_>, group: GroupId) -> R<bool> {
    let ahead = one(
        tx,
        "SELECT ahead_from<ahead_to FROM group_chat WHERE conversation=?1",
        params![group.0.as_slice()],
        |r| r.get(0),
    )?;
    Ok(ahead.unwrap_or(false))
}
/// A device gave everything it has. What was read elsewhere is here now, or never comes: it is from before
/// this device's time. A text that comes later was not read, whatever lamport it has.
pub(super) fn end_read_ahead(tx: &Transaction<'_>, group: GroupId) -> R<()> {
    if is_read_ahead(tx, group)? {
        write(
            tx,
            "UPDATE group_chat SET ahead_from=ahead_to WHERE conversation=?1",
            params![group.0.as_slice()],
        )?;
    }
    Ok(())
}
/// Whether the person read a text on another device before it came here. A text that is older than what
/// was here then is new to that device too, if it was not there yet: somebody wrote it offline.
pub(super) fn read_elsewhere(g: &Group<'_>, lamport: i64) -> R<bool> {
    let read = one(
        g.tx,
        "SELECT ?2>ahead_from AND ?2<=ahead_to FROM group_chat WHERE conversation=?1",
        params![g.id.0.as_slice(), lamport],
        |r| r.get(0),
    )?;
    Ok(read.unwrap_or(false))
}
/// The state that this device told its position in is on a branch it left: it tells the last one again.
pub(super) fn lost_read(g: &Group<'_>, state: CommitHash) -> R<()> {
    write(
        g.tx,
        "UPDATE group_chat SET read_to=0,read_in=NULL WHERE conversation=?1 AND read_in=?2",
        params![g.id.0.as_slice(), state.0.as_slice()],
    )?;
    Ok(())
}

/// This device's texts that nobody else has will not go any more, or while the person is `leaving`
/// those that are not sealed yet. No text of the group is notified from now on.
pub(super) fn cancel(tx: &Transaction<'_>, group: GroupId, leaving: bool) -> R<()> {
    write(
        tx,
        "UPDATE message SET cancel_requested=1 WHERE conversation=?1 AND kind=1 AND outgoing=1 AND outcome=0 AND (NOT ?2 OR msg_id IN (SELECT msg_id FROM group_text WHERE conversation=?1 AND hash IS NULL))",
        params![group.0.as_slice(), leaving],
    )?;
    write(
        tx,
        "DELETE FROM group_text WHERE conversation=?1 AND msg_id IN (SELECT msg_id FROM message WHERE conversation=?1 AND outgoing=1 AND cancel_requested=1)",
        params![group.0.as_slice()],
    )?;
    write(
        tx,
        "DELETE FROM mailbox_notify WHERE conversation=?1",
        params![group.0.as_slice()],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The count runs while the person writes, so it must not read what was sent.
    #[test]
    fn unsent_texts_are_found_by_their_index() {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../storage/schema.sql"))
            .unwrap();
        let id = [1u8; 32];
        let plan = |sql: &str, params: &[&dyn rusqlite::ToSql]| {
            let mut statement = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let steps = statement.query_map(params, |r| r.get::<_, String>(3)).unwrap();
            steps.collect::<Result<Vec<_>, _>>().unwrap()
        };
        let groups = plan(&unsent_groups_sql(), &[&id]);
        let of_it = "SEARCH m EXISTS USING COVERING INDEX message_unsent (conversation=? AND sender_install=?)";
        assert!(groups.iter().any(|step| step == of_it), "{groups:?}");
        let of_group = "SEARCH message USING COVERING INDEX message_unsent (conversation=? AND sender_install=?)";
        assert_eq!(plan(&unsent_sql(), &[&id, &id]), [of_group]);
        let lines = "SEARCH message USING INDEX message_line (conversation=?)";
        assert_eq!(plan(&lines_sql(), &[&id]), [lines]);
        let unsealed = plan(UNSEALED, &[&id, &id, &id]);
        let waiting = "SEARCH t USING INDEX group_text_hash (conversation=? AND hash=?)";
        assert_eq!(unsealed[0], waiting, "{unsealed:?}");
        assert!(unsealed[1].starts_with("SEARCH m "), "{unsealed:?}");
    }
}

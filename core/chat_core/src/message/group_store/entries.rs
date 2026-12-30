//! The group's log: taking an entry, and looking again at the ones that wait.
//!
//! An entry goes in waiting, and `settle` applies what it can until nothing moves any more. So a
//! device that dies in between, or gets entries in any order, ends in the same place.
use super::super::mailbox_store::mark_notify;
use super::super::mls_store::TEXT_LIMIT;
use super::super::store::{bytes, find, integer, invalid, uint};
use super::serve::may_give;
use super::states::{self, Followed, Joined, Leaves, State, hash_or_null};
use super::*;
use crate::account::{InstallationId, PeerId};
use crate::group::card::{DeviceCard, DeviceJoin};
use crate::group::change::{Change, ChangeBody};
use crate::group::mls::Mark;
use crate::group::wire::Entry;
use crate::group::{
    GIVE_UP_MS, JOIN_KEY_MS, KEEP_MS, MAX_JOIN_PACKAGE, MAX_REFLECTED, StayId, mls,
};
use crate::mls::MAX_PAST_EPOCHS;
use crate::mls::group::{Opened, open};
use crate::mls::identity::verify_leaf;
use crate::mls::payload::{ChatMessage, Content};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::BTreeSet;

/// `group_entry.kind`, the number that starts the entry (`wire::Entry`).
pub(super) const FACT: u8 = 1;
pub(super) const APP: u8 = 2;
pub(super) const COMMIT: u8 = 3;
pub(super) const WELCOME: u8 = 4;
pub(super) const REFLECTED: u8 = 5;
pub(super) const JOIN: u8 = 6;
const CARD: u8 = 7;
/// `group_entry.state`.
pub(super) const WAITING: u8 = 0;
pub(super) const DONE: u8 = 1;
pub(super) const NOT_OPENED: u8 = 2;
pub(super) const DROPPED: u8 = 3;
/// A text sealed while this device was on a branch that lost (`missed`).
pub(super) const MISSED: u8 = 4;
/// It opened, but this version cannot tell what is in it, or cannot keep the text, or the person was
/// leaving. It does not need to be sealed again.
pub(super) const UNREADABLE: u8 = 5;
/// The holder of a group text's `mailbox_notify` row. No device has this id.
pub(crate) const NOTIFIER: InstallationId = InstallationId([0; 32]);
/// `message.kind` of the lines a change makes.
pub(super) const JOINED_LINE: u8 = 3;
pub(super) const LEFT_LINE: u8 = 4;
pub(super) const REMOVED_LINE: u8 = 5;
const RENAMED_LINE: u8 = 6;
/// What was before this one cannot be seen.
const START_LINE: u8 = 8;
/// How many ways to put a list of reflected changes together are tried.
const MAX_WAYS: usize = 256;
/// How many changes that do not count may wait for what makes them count.
const MAX_GROUNDLESS: usize = 16;
/// How long an entry that this device did not follow keeps the changes it names from `prune`. Anybody can
/// name anything there, and whoever gives what the entry still waits for gives them again.
const NAMED_MS: u64 = 86_400_000;
/// A text that says it is further ahead of the last known lamport than this is only this far ahead.
pub(in crate::message) const LAMPORT_LEAD: u64 = 1_000_000;

/// The detail of the error of an entry that is not its giver's to give.
pub(crate) const REFUSED: &str = "group_entry_refused";
fn refused() -> CoreError {
    CoreError::new(ErrorCode::AccountRestricted, REFUSED)
}

/// What the log says of an entry besides its bytes.
struct Head {
    kind: u8,
    /// Of an `App` the epoch it was sealed in, of the others the one their Commit leads to.
    epoch: Option<u64>,
    commit: Option<CommitHash>,
    parent: Option<CommitHash>,
    maker: Option<DeviceId>,
    /// Of an `App` that says so.
    mark: Option<Mark>,
}
/// Refuses what no honest device passes on: an `App` or a `Commit` that holds something else, and
/// an invite that nobody accepted, which would tell the group whom somebody asked.
fn head(group: GroupId, entry: &Entry) -> R<Head> {
    let mut head = Head {
        kind: FACT,
        epoch: None,
        commit: None,
        parent: None,
        maker: None,
        mark: None,
    };
    match entry {
        Entry::Fact(Fact::Change(change)) if matches!(change.body, ChangeBody::Invite { .. }) => {
            return Err(invalid());
        }
        Entry::Fact(_) => {}
        Entry::App { epoch, ciphertext } => {
            let (sealed_in, mark) = mls::marked(group, ciphertext).ok_or_else(invalid)?;
            if sealed_in != *epoch {
                return Err(invalid());
            }
            (head.kind, head.epoch, head.mark) = (APP, Some(*epoch), mark);
        }
        Entry::Commit { parent, commit, .. } => {
            let epoch = mls::sealed_in(group, commit).and_then(|epoch| epoch.checked_add(1));
            (head.kind, head.epoch) = (COMMIT, Some(epoch.ok_or_else(invalid)?));
            head.commit = Some(CommitHash(Sha256::digest(commit).into()));
            head.parent = Some(*parent);
        }
        Entry::Welcome { commits, .. } => {
            let (epoch, commit) = commits.last().ok_or_else(invalid)?;
            (head.kind, head.epoch, head.commit) = (WELCOME, Some(*epoch), Some(*commit));
        }
        Entry::Reflected { commit, .. } => (head.kind, head.commit) = (REFLECTED, Some(*commit)),
        Entry::Join(join) => (head.kind, head.maker) = (JOIN, Some(join.device)),
        Entry::Card(card) => (head.kind, head.maker) = (CARD, Some(card.device)),
    }
    Ok(head)
}

fn blob(hash: &Option<CommitHash>) -> Option<&[u8]> {
    hash.as_ref().map(|hash| hash.0.as_slice())
}
/// Puts an entry in to wait for `settle`, unless it is here.
pub(super) fn put(g: &Group<'_>, entry: &Entry, wall: u64) -> R<Option<EntryHash>> {
    let body = entry.encode();
    if known(g, entry, Entry::hash(&body))? {
        return Ok(None);
    }
    insert(g, &head(g.id, entry)?, &body, WAITING, wall).map(Some)
}
/// Takes an entry of this device, unless it is here.
pub(super) fn take_own(g: &mut Group<'_>, entry: &Entry, wall: u64, news: &mut News) -> R<()> {
    let body = entry.encode();
    let taken = take(g, g.me, None, &body, wall)?;
    news.entries.extend(taken.fresh.then(|| Entry::hash(&body)));
    news.entries.extend(taken.made);
    news.cards.extend(taken.cards);
    Ok(())
}
/// The same for one that this device just made: it goes into the others' queues too.
pub(super) fn make(g: &mut Group<'_>, entry: &Entry, wall: u64, news: &mut News) -> R<()> {
    let before = news.entries.len();
    take_own(g, entry, wall, news)?;
    queue::add(g, &news.entries[before..], &queue::with_queue(g)?, wall)
}
/// Notes that this device itself made a change, and did not get it from another own one.
pub(super) fn make_own(
    tx: &Transaction<'_>,
    group: GroupId,
    me: DeviceId,
    hash: EntryHash,
) -> R<()> {
    write(
        tx,
        "UPDATE group_entry SET maker_peer=?3,maker_install=?4 WHERE conversation=?1 AND hash=?2",
        params![
            group.0.as_slice(),
            hash.0.as_slice(),
            me.peer.0.as_slice(),
            me.installation.0.as_slice()
        ],
    )?;
    Ok(())
}
pub(super) fn made_here(g: &Group<'_>, hash: EntryHash) -> R<bool> {
    let made = one(
        g.tx,
        "SELECT 1 FROM group_entry WHERE conversation=?1 AND hash=?2 AND maker_install=?3",
        params![
            g.id.0.as_slice(),
            hash.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
        |_| Ok(()),
    )?;
    Ok(made.is_some())
}
fn insert(g: &Group<'_>, head: &Head, body: &[u8], state: u8, wall: u64) -> R<EntryHash> {
    let hash = Entry::hash(body);
    write(
        g.tx,
        "INSERT INTO group_entry(conversation,hash,kind,epoch,commit_hash,parent,body,maker_peer,maker_install,state,recorded_at_ms,tag) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            g.id.0.as_slice(),
            hash.0.as_slice(),
            head.kind,
            head.epoch.map(integer).transpose()?,
            blob(&head.commit),
            blob(&head.parent),
            body,
            head.maker.as_ref().map(|maker| maker.peer.0.as_slice()),
            head.maker
                .as_ref()
                .map(|maker| maker.installation.0.as_slice()),
            state,
            integer(wall)?,
            head.mark.as_ref().map(Mark::tag)
        ],
    )?;
    Ok(hash)
}
/// Records an entry that this device made.
pub(super) fn keep(
    g: &Group<'_>,
    body: &[u8],
    state: u8,
    maker: Option<DeviceId>,
    wall: u64,
) -> R<EntryHash> {
    let head = Head {
        maker,
        ..head(g.id, &Entry::decode(g.id, body)?)?
    };
    insert(g, &head, body, state, wall)
}

/// Whether an entry is one that `from` may give.
pub(super) fn may_take(g: &Group<'_>, from: DeviceId, body: &[u8]) -> R<bool> {
    let entry = Entry::decode(g.id, body)?;
    may_give(g, from, head(g.id, &entry)?.kind, &entry)
}
pub(super) fn take(
    g: &mut Group<'_>,
    from: DeviceId,
    seq: Option<u64>,
    body: &[u8],
    wall: u64,
) -> R<Taken> {
    let entry = Entry::decode(g.id, body)?;
    let head = head(g.id, &entry)?;
    if !may_give(g, from, head.kind, &entry)? {
        return Err(refused());
    }
    if let Some(seq) = seq {
        pass(g, from, seq)?;
    }
    if known(g, &entry, Entry::hash(body))? {
        return Ok(Taken::default());
    }
    insert(g, &head, body, WAITING, wall)?;
    let seq = g.tx.last_insert_rowid() as u64;
    Ok(Taken {
        fresh: true,
        ..settle(g, Some(seq), wall)?
    })
}

pub(super) fn cursor(c: &Connection, group: GroupId, from: DeviceId) -> R<u64> {
    let after = one(
        c,
        "SELECT after_seq FROM group_cursor WHERE conversation=?1 AND peer=?2 AND installation=?3",
        params![
            group.0.as_slice(),
            from.peer.0.as_slice(),
            from.installation.0.as_slice()
        ],
        |r| uint(r, 0),
    )?;
    Ok(after.unwrap_or(0))
}
/// The cursor for `from` moves to `seq`, never back.
fn pass(g: &Group<'_>, from: DeviceId, seq: u64) -> R<()> {
    write(
        g.tx,
        "INSERT INTO group_cursor VALUES(?1,?2,?3,?4,0) ON CONFLICT DO UPDATE SET after_seq=max(after_seq,excluded.after_seq)",
        params![
            g.id.0.as_slice(),
            from.peer.0.as_slice(),
            from.installation.0.as_slice(),
            integer(seq)?
        ],
    )?;
    Ok(())
}
/// This device has a session with these at `wall`.
pub(super) fn saw(tx: &Transaction<'_>, group: GroupId, devices: &[DeviceId], wall: u64) -> R<()> {
    for device in devices {
        write(
            tx,
            "INSERT INTO group_cursor VALUES(?1,?2,?3,0,?4) ON CONFLICT DO UPDATE SET seen_at_ms=excluded.seen_at_ms",
            params![
                group.0.as_slice(),
                device.peer.0.as_slice(),
                device.installation.0.as_slice(),
                integer(wall)?
            ],
        )?;
    }
    Ok(())
}
/// When this device had a session with others last.
pub(super) fn seen(g: &Group<'_>) -> R<Vec<(DeviceId, u64)>> {
    rows(
        g.tx,
        "SELECT peer,installation,seen_at_ms FROM group_cursor WHERE conversation=?1 AND seen_at_ms>0",
        params![g.id.0.as_slice()],
        |r| Ok((device(r)?, uint(r, 2)?)),
    )
}
/// The relay in the newest card that a device gave to any group.
pub(super) fn relay(c: &Connection, of: DeviceId) -> R<Option<String>> {
    let cards = rows(
        c,
        "SELECT conversation,body FROM group_card WHERE peer=?1 AND installation=?2 ORDER BY serial DESC",
        params![of.peer.0.as_slice(), of.installation.0.as_slice()],
        |r| Ok((ConversationId(bytes(r, 0)?), r.get::<_, Vec<u8>>(1)?)),
    )?;
    Ok(cards
        .into_iter()
        .find_map(|(group, card)| match Entry::decode(group, &card).ok()? {
            Entry::Card(card) => card.relay,
            _ => None,
        }))
}
/// The entries of a page of `from` that are not here, in its order. What is here before the first of
/// them is done with, so the cursor passes it. An entry that is refused or cannot be read stays in
/// front of the cursor, and each later sync asks for it again.
pub(super) fn not_here(
    g: &Group<'_>,
    from: DeviceId,
    heads: &[(Option<u64>, EntryHash)],
) -> R<Vec<EntryHash>> {
    let (mut missing, mut done) = (Vec::new(), None);
    let mut kept: Option<BTreeSet<EntryHash>> = None;
    for (seq, hash) in heads {
        // A change, a join or a card outlives its log entry.
        let here = logged(g, *hash)? || {
            if kept.is_none() {
                kept = Some(tables(g)?);
            }
            kept.as_ref().is_some_and(|kept| kept.contains(hash))
        };
        if !here {
            missing.push(*hash);
        } else if missing.is_empty() {
            done = done.max(*seq);
        }
    }
    if let Some(done) = done
        && done > cursor(g.tx, g.id, from)?
    {
        pass(g, from, done)?;
    }
    Ok(missing)
}
fn tables(g: &Group<'_>) -> R<BTreeSet<EntryHash>> {
    let bodies = rows(
        g.tx,
        "SELECT body FROM group_change WHERE conversation=?1 UNION ALL SELECT body FROM group_card WHERE conversation=?1 UNION ALL SELECT body FROM group_join WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| r.get::<_, Vec<u8>>(0),
    )?;
    Ok(bodies.iter().map(|body| Entry::hash(body)).collect())
}

fn logged(g: &Group<'_>, hash: EntryHash) -> R<bool> {
    let logged = one(
        g.tx,
        "SELECT 1 FROM group_entry WHERE conversation=?1 AND hash=?2",
        params![g.id.0.as_slice(), hash.0.as_slice()],
        |_| Ok(()),
    )?;
    Ok(logged.is_some())
}
/// A change, a join or a card outlives its log entry, so its own table is asked too. What does not
/// count is taken like the rest: what makes it count, or a Commit that names it, may come after it.
/// `trim` drops it if nothing does, and `fact_entries` gives it to nobody until then.
fn known(g: &Group<'_>, entry: &Entry, hash: EntryHash) -> R<bool> {
    Ok(logged(g, hash)?
        || match entry {
            Entry::Fact(fact) => g.has(fact.id())?,
            Entry::Join(join) => !newer(g, JOINS, join.device, join.join_at, hash)?,
            Entry::Card(card) => !newer(g, CARDS, card.device, card.serial, hash)?,
            _ => false,
        })
}

/// The two tables that keep one entry of each device, and the column with its number.
const JOINS: (&str, &str) = ("group_join", "join_at");
const CARDS: (&str, &str) = ("group_card", "serial");
/// Whether an entry is newer than the one a table has of the device. A device may sign two with one
/// number; of those all keep the one with the smaller hash.
fn newer(
    g: &Group<'_>,
    (table, column): (&str, &str),
    device: DeviceId,
    number: u64,
    hash: EntryHash,
) -> R<bool> {
    let held = one(
        g.tx,
        &format!(
            "SELECT {column},body FROM {table} WHERE conversation=?1 AND peer=?2 AND installation=?3"
        ),
        params![
            g.id.0.as_slice(),
            device.peer.0.as_slice(),
            device.installation.0.as_slice()
        ],
        |r| Ok((uint(r, 0)?, Reverse(Entry::hash(&r.get::<_, Vec<u8>>(1)?)))),
    )?;
    Ok(held.is_none_or(|held| (number, Reverse(hash)) > held))
}

struct Row {
    seq: u64,
    kind: u8,
    epoch: Option<u64>,
    commit: Option<CommitHash>,
    parent: Option<CommitHash>,
    body: Vec<u8>,
}
/// The places of the waiting entries, or `only` this one if it waits. Their bodies are read one at a
/// time, as any member can send many that wait for ever.
fn waiting(g: &Group<'_>, only: Option<u64>) -> R<Vec<u64>> {
    rows(
        g.tx,
        "SELECT seq FROM group_entry WHERE conversation=?1 AND state=0 AND (?2 IS NULL OR seq=?2) ORDER BY seq",
        params![g.id.0.as_slice(), only.map(integer).transpose()?],
        |r| uint(r, 0),
    )
}
fn row(g: &Group<'_>, seq: u64) -> R<Row> {
    one(
        g.tx,
        "SELECT seq,kind,epoch,commit_hash,parent,body FROM group_entry WHERE seq=?1",
        params![integer(seq)?],
        |r| {
            Ok(Row {
                seq: uint(r, 0)?,
                kind: r.get(1)?,
                epoch: r.get::<_, Option<i64>>(2)?.map(|epoch| epoch as u64),
                commit: hash_or_null(r, 3)?,
                parent: hash_or_null(r, 4)?,
                body: r.get(5)?,
            })
        },
    )?
    .ok_or_else(corrupt)
}

/// One run of `settle`.
struct Pass {
    taken: Taken,
    wall: u64,
    facts: bool,
    states: bool,
}

/// Applies the waiting entries that can be applied, `only` one of them first if it just came.
/// Then it goes to the best branch, once.
pub(super) fn settle(g: &mut Group<'_>, only: Option<u64>, wall: u64) -> R<Taken> {
    if g.phase == GroupPhase::Left {
        return Ok(Taken::default());
    }
    let mut pass = Pass {
        taken: Taken::default(),
        wall,
        facts: false,
        states: only.is_none(),
    };
    let mut first = only;
    loop {
        let mut moved = false;
        for seq in waiting(g, first)? {
            let row = row(g, seq)?;
            moved |= step(g, &row, &mut pass)?;
            // Nothing ever waits for an `App`. Something may wait for any other new entry.
            moved |= first.is_some() && row.kind != APP;
        }
        if !moved {
            break;
        }
        first = None;
    }
    if pass.facts {
        g.shown()?;
    }
    if pass.facts || pass.states {
        states::choose(g, wall, &mut pass.taken)?;
        if leave::is_last(g)? {
            pass.taken.cards.extend(leave::finish(g, wall)?);
        }
    }
    if g.phase == GroupPhase::Left {
        return Ok(pass.taken);
    }
    if pass.taken.moved {
        let asking = asking(g, &leaves(g)?)?.into_values();
        pass.taken.asking = asking
            .map(|join| Entry::hash(&Entry::Join(join).encode()))
            .collect();
    }
    let mut changes = BTreeSet::new();
    for seq in waiting(g, only)? {
        let row = row(g, seq)?;
        let missing = missing(g, &row)?;
        pass.taken.ahead |= row.kind == APP;
        pass.taken.parent = pass.taken.parent.or(missing.parent);
        changes.extend(missing.changes);
    }
    pass.taken.changes = changes.into_iter().collect();
    Ok(pass.taken)
}

/// Applies one entry, if what it needs is here. Returns whether it waits no longer.
fn step(g: &mut Group<'_>, row: &Row, pass: &mut Pass) -> R<bool> {
    let entry = if row.kind == FACT {
        Entry::Fact(Entry::stored_fact(&row.body)?)
    } else {
        Entry::decode(g.id, &row.body)?
    };
    let state = match entry {
        Entry::Fact(fact) => {
            add(g, fact, &row.body, pass.wall, &mut pass.taken)?;
            pass.facts = true;
            Some(DONE)
        }
        Entry::Join(join) => take_join(g, &join, &row.body)?,
        Entry::Card(card) => take_card(g, &card)?,
        Entry::Commit { commit, ids, .. } => take_commit(g, row, &commit, &ids, pass)?,
        Entry::Welcome { commits, welcome } => take_welcome(g, row, &commits, &welcome, pass)?,
        // It is for the Welcome of the same Commit.
        Entry::Reflected { .. } => (!wants_in(g)?).then_some(DONE),
        Entry::App { epoch, ciphertext } => take_app(g, row, epoch, &ciphertext, pass)?,
    };
    let Some(state) = state else {
        return Ok(false);
    };
    write(
        g.tx,
        "UPDATE group_entry SET state=?2 WHERE seq=?1",
        params![integer(row.seq)?, state],
    )?;
    Ok(true)
}

struct Missing {
    parent: Option<CommitHash>,
    changes: Vec<ChangeId>,
}
/// What a waiting `Commit` or `Welcome` waits for that another device can give.
fn missing(g: &Group<'_>, row: &Row) -> R<Missing> {
    let mut missing = Missing {
        parent: None,
        changes: Vec::new(),
    };
    let has_state = states::current(g)?.is_some();
    let ids = match Entry::decode(g.id, &row.body)? {
        Entry::Commit { ids, .. } if has_state => {
            missing.parent = missing_parent(g, row)?;
            ids
        }
        Entry::Welcome { .. } => {
            let commit = row.commit.ok_or_else(corrupt)?;
            let parts = reflected(g, commit)?;
            let ids: Vec<_> = parts.into_iter().flat_map(|part| part.ids).collect();
            // With every change here, it is the Commit or the true `Reflected` that is not.
            if commit_row(g, commit)?.is_none() || has_all(g, &ids)? {
                missing.parent = Some(commit);
            }
            ids
        }
        _ => Vec::new(),
    };
    for id in ids {
        if !g.has(id)? {
            missing.changes.push(id);
        }
    }
    Ok(missing)
}
fn has_all(g: &Group<'_>, ids: &[ChangeId]) -> R<bool> {
    for id in ids {
        if !g.has(*id)? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// The first Commit that is not here, going back from this one. An entry can name any parent, so
/// the way back ends where the epochs do not go down.
fn missing_parent(g: &Group<'_>, row: &Row) -> R<Option<CommitHash>> {
    let states = states::held(g)?;
    let (mut at, mut below) = (row.parent, row.epoch);
    while let Some(hash) = at {
        if states.iter().any(|state| state.hash == hash) {
            return Ok(None);
        }
        let Some(commit) = commit_row(g, hash)? else {
            return Ok(Some(hash));
        };
        if Some(commit.epoch) >= below {
            return Ok(None);
        }
        (at, below) = (commit.parent, Some(commit.epoch));
    }
    Ok(None)
}

struct CommitRow {
    epoch: u64,
    parent: Option<CommitHash>,
    state: u8,
}
/// What the log knows of a Commit. `DROPPED` is a verdict on the Commit itself and counts before
/// what any other entry says of it.
fn commit_row(g: &Group<'_>, hash: CommitHash) -> R<Option<CommitRow>> {
    one(
        g.tx,
        "SELECT epoch,parent,state FROM group_entry WHERE conversation=?1 AND commit_hash=?2 AND kind=3 ORDER BY state=3 DESC,state LIMIT 1",
        params![g.id.0.as_slice(), hash.0.as_slice()],
        |r| {
            Ok(CommitRow {
                epoch: uint(r, 0)?,
                parent: hash_or_null(r, 1)?,
                state: r.get(2)?,
            })
        },
    )
}

// Changes

pub(super) fn person(fact: &Fact) -> PeerId {
    match fact {
        Fact::Change(change) => change.signer,
        Fact::Record(record) => PeerId(record.packet.public_key().to_bytes()),
        Fact::Revoke(revoke) => revoke.peer_id,
    }
}
/// Whether it counts is for `count` to say.
pub(super) fn store_fact(g: &Group<'_>, fact: &Fact, body: &[u8]) -> R<()> {
    let kind = match fact {
        Fact::Change(_) | Fact::Revoke(_) => 1,
        Fact::Record(_) => 2,
    };
    write(
        g.tx,
        "INSERT INTO group_change VALUES(?1,?2,?3,?4,0,?5)",
        params![
            g.id.0.as_slice(),
            fact.id().0.as_slice(),
            kind,
            person(fact).0.as_slice(),
            body
        ],
    )?;
    Ok(())
}
/// Finds what counts of `all`, which has at least everything that did and what is new. Returns whether
/// there is something now that does not, and what counts now and did not.
pub(super) fn count(g: &mut Group<'_>, all: &ChangeSet) -> R<(bool, Vec<ChangeId>)> {
    let kept = all.kept_by(g.me.peer);
    let before = std::mem::replace(
        &mut g.facts,
        all.pick(&Vec::from_iter(kept.iter().copied()))
            .map_err(|_| corrupt())?,
    );
    let (mut idle, mut began) = (false, Vec::new());
    for id in all.ids() {
        let counts = kept.contains(&id);
        idle |= !counts;
        began.extend((counts && !before.contains(id)).then_some(id));
        if counts != before.contains(id) {
            write(
                g.tx,
                "UPDATE group_change SET counts=?3 WHERE conversation=?1 AND id=?2",
                params![g.id.0.as_slice(), id.0.as_slice(), counts],
            )?;
        }
    }
    Ok((idle, began))
}
/// Drops what does not count, or anybody could fill the disk, but for what a kept state or entry names
/// and the newest others. In a `prune` at that time old records are not among those, as a person's devices
/// sign new ones, and an entry has kept what it names for long enough. Between two of them it keeps all: a
/// Commit that waited for days gets its changes one by one.
fn trim(g: &Group<'_>, prune: Option<u64>) -> R<()> {
    let mut idle = rows(
        g.tx,
        "SELECT id,kind=2,kind=1 AND EXISTS(SELECT 1 FROM message m WHERE m.conversation=?1 AND m.sender_peer=c.person) FROM group_change c WHERE conversation=?1 AND counts=0 ORDER BY rowid DESC",
        params![g.id.0.as_slice()],
        |r| Ok((ChangeId(bytes(r, 0)?), r.get(1)?, r.get(2)?)),
    )?;
    if idle.len() <= MAX_GROUNDLESS && prune.is_none() {
        return Ok(());
    }
    let named = named(g, prune)?;
    idle.retain(|(id, ..)| !named.contains(id));
    let mut waiting = 0;
    idle.retain(|&(_, record, _): &(_, bool, bool)| {
        let goes = record && prune.is_some();
        waiting += usize::from(!goes);
        goes || waiting > MAX_GROUNDLESS
    });
    // The name of somebody whose messages are here goes with the `Accept`.
    if idle.iter().any(|&(.., wrote)| wrote) {
        view::keep_names(g)?;
    }
    for (id, ..) in idle {
        let body = g.body(id)?.ok_or_else(corrupt)?;
        write(
            g.tx,
            "DELETE FROM group_change WHERE conversation=?1 AND id=?2",
            params![g.id.0.as_slice(), id.0.as_slice()],
        )?;
        // Its log entry would say that it is still here, should it count later.
        write(
            g.tx,
            "DELETE FROM group_entry WHERE conversation=?1 AND hash=?2",
            params![g.id.0.as_slice(), Entry::hash(&body).0.as_slice()],
        )?;
    }
    Ok(())
}
fn add(g: &mut Group<'_>, fact: Fact, body: &[u8], wall: u64, taken: &mut Taken) -> R<()> {
    let mine = |g: &Group<'_>| g.facts.stays_of(g.me.peer).living.len();
    let left = match &fact {
        Fact::Change(change) if change.signer == g.me.peer => {
            matches!(change.body, ChangeBody::Leave { .. }).then_some(change)
        }
        _ => None,
    };
    if let Some(leave) = left {
        taken.cards.extend(invite::used_up(g.tx, leave)?);
    }
    let stays = left.map(|_| mine(g));
    store_fact(g, &fact, body)?;
    // Nothing else can make another one count.
    let mut all = match &fact {
        Fact::Revoke(_)
        | Fact::Change(Change {
            body: ChangeBody::Found { .. } | ChangeBody::Accept { .. } | ChangeBody::Remove { .. },
            ..
        }) => g.everything()?,
        _ => g.facts.clone(),
    };
    all.insert(fact.clone())?;
    // While this device comes in, everything may come before its ground.
    let (idle, began) = count(g, &all)?;
    if states::current(g)?.is_some() {
        // Nobody was given these while they did not count, and this device may be the only one with them.
        for id in began.into_iter().filter(|id| *id != fact.id()) {
            let body = g.body(id)?.ok_or_else(corrupt)?;
            taken.made.push(Entry::hash(&body));
        }
        if idle {
            trim(g, None)?;
        }
    }
    if let Fact::Change(Change {
        body: ChangeBody::Accept {
            invite: accepted, ..
        },
        ..
    }) = &fact
    {
        taken.cards.extend(invite::accepted(g, accepted)?);
    }
    let before = std::mem::replace(&mut g.now, g.facts.roster());
    let gone = |device: &DeviceId| !g.now.allows(*device);
    // What a device that is not in yet has to know of that is in the changes (`queue::came_in`).
    if g.phase == GroupPhase::Member && before.devices().iter().any(gone) {
        queue::somebody_is_out(g)?;
    }
    let in_now = |roster: &Roster| roster.people.contains_key(&g.me.peer);
    if in_now(&g.now) && !in_now(&before) {
        taken.cards.extend(invite::came_in(g)?);
    }
    texts::follow_people(g, &before)?;
    // What the group was before this device came in is no news.
    if g.phase == GroupPhase::Member && matches!(fact, Fact::Change(_)) {
        lines(g, &before, &fact, wall)?;
    }
    if stays.is_some_and(|stays| mine(g) < stays)
        && let Some(Entry::Fact(rest)) = leave::end_rest(g)?
    {
        add_own(g, rest, wall, taken)?;
    }
    leave::follow(g, wall)
}
/// A change of a group that this device is just making.
pub(super) fn add_own(g: &mut Group<'_>, fact: Fact, wall: u64, taken: &mut Taken) -> R<()> {
    let body = Entry::Fact(fact.clone()).encode();
    let hash = keep(g, &body, DONE, Some(g.me), wall)?;
    taken.made.push(hash);
    add(g, fact, &body, wall, taken)?;
    queue::add(g, &[hash], &queue::with_queue(g)?, wall)
}

/// Writes who came or went and what the group is called now into the conversation. The line is the
/// person's, and its text is that person's name in the group, or the new title.
fn lines(g: &Group<'_>, before: &Roster, fact: &Fact, wall: u64) -> R<()> {
    let Fact::Change(change) = fact else {
        return Ok(());
    };
    // An accept may also bring in people whose own accept came before it.
    for (peer, person) in &g.now.people {
        let begun = person
            .stays
            .iter()
            .find_map(|stay: &StayId| g.facts.accept(*stay));
        if let (false, Some(accept)) = (before.people.contains_key(peer), begun) {
            line(g, JOINED_LINE, *peer, accept, &person.name, wall)?;
        }
    }
    let gone = match change.body {
        ChangeBody::Leave { .. } => Some(LEFT_LINE),
        ChangeBody::Remove { .. } => Some(REMOVED_LINE),
        _ => None,
    };
    for (peer, person) in &before.people {
        if let (Some(kind), false) = (gone, g.now.people.contains_key(peer)) {
            line(g, kind, *peer, change.id(), &person.name, wall)?;
        }
    }
    // The first title is no change.
    let renamed = !before.title.is_empty() && g.now.title != before.title;
    if matches!(change.body, ChangeBody::Rename { .. }) && renamed {
        line(
            g,
            RENAMED_LINE,
            change.signer,
            change.id(),
            &g.now.title,
            wall,
        )?;
    }
    Ok(())
}
/// The line over everything this device will ever see of the group. It comes from the stay, so
/// there is one for each time the person is in the group. It goes where the history says, which may be
/// nowhere. That holds too for what a giver said before its hand-over is over, or was stopped.
pub(super) fn start(g: &Group<'_>, wall: u64) -> R<()> {
    // Nobody, if the Welcome came after the person was removed again.
    let me = g.now.people.get(&g.me.peer);
    let Some((me, stay)) = me.and_then(|me| Some((me, me.stays.first()?))) else {
        return Ok(());
    };
    let id = &stay.0[..16];
    let said = one(
        g.tx,
        "SELECT lamport,from_install=zeroblob(32) FROM history_start WHERE conversation=?1 AND line=?2 ORDER BY 2 DESC,1 DESC LIMIT 1",
        params![g.id.0.as_slice(), id],
        |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, bool>(1)?)),
    )?;
    let put = |at| put_start(g.tx, g.id, (g.me.peer, &me.name), id, at, wall);
    match said {
        Some((Some(at), _)) => put(at),
        Some((None, true)) => Ok(()),
        // The head has raised `lamport_max` to the last text. Above it is the place of the next one: with
        // the line there, a text that was read on another device before it came here would be unread.
        Some((None, false)) => put(i64::MAX),
        None => line(g, START_LINE, g.me.peer, ChangeId(stay.0), &me.name, wall),
    }
}
/// Whether the person was in the group before the stay with this line, as far as this device knows.
pub(in crate::message) fn is_return(
    tx: &Transaction<'_>,
    group: GroupId,
    me: PeerId,
    line: MessageId,
) -> R<bool> {
    let first = super::facts(tx, group)?.first_stay(me);
    Ok(first.is_some_and(|stay| stay.0[..16] != line.0))
}
/// Writes that line at a place in the history, if it is not here.
pub(in crate::message) fn put_start(
    tx: &Transaction<'_>,
    group: GroupId,
    (me, name): (PeerId, &str),
    id: &[u8],
    at: i64,
    wall: u64,
) -> R<()> {
    write(
        tx,
        "INSERT OR IGNORE INTO message SELECT id,?2,zeroblob(32),?3,min(?4,lamport_max),zeroblob(32),zeroblob(32),?5,?5,?6,0,1,NULL,NULL,1,0,NULL,NULL,X'',?7 FROM conversation WHERE id=?1",
        params![
            group.0.as_slice(),
            me.0.as_slice(),
            id,
            at,
            integer(wall)?,
            name,
            START_LINE
        ],
    )?;
    Ok(())
}
/// The id of the line comes from the change, so a change makes it once.
pub(super) fn line(
    g: &Group<'_>,
    kind: u8,
    peer: PeerId,
    change: ChangeId,
    text: &str,
    wall: u64,
) -> R<()> {
    let wall = integer(wall)?;
    let new = write(
        g.tx,
        "INSERT OR IGNORE INTO message SELECT ?1,?2,zeroblob(32),?3,min(lamport_max,9223372036854775806)+1,zeroblob(32),?4,?5,?5,?6,0,1,NULL,NULL,1,0,NULL,NULL,X'',?7 FROM conversation WHERE id=?1",
        params![
            g.id.0.as_slice(),
            peer.0.as_slice(),
            &change.0[..16],
            change.0.as_slice(),
            wall,
            text,
            kind
        ],
    )?;
    if new > 0 {
        write(
            g.tx,
            "UPDATE conversation SET lamport_max=min(lamport_max,9223372036854775806)+1 WHERE id=?1",
            params![g.id.0.as_slice()],
        )?;
    }
    Ok(())
}

// Joins and cards

pub(super) fn device_body(g: &Group<'_>, device: DeviceId) -> R<Option<DeviceJoin>> {
    let body: Option<Vec<u8>> = one(
        g.tx,
        "SELECT body FROM group_join WHERE conversation=?1 AND peer=?2 AND installation=?3",
        params![
            g.id.0.as_slice(),
            device.peer.0.as_slice(),
            device.installation.0.as_slice()
        ],
        |r| r.get(0),
    )?;
    match body.map(|body| Entry::decode(g.id, &body)).transpose()? {
        Some(Entry::Join(join)) => Ok(Some(join)),
        Some(_) => Err(corrupt()),
        None => Ok(None),
    }
}
pub(super) fn forget_join(g: &Group<'_>, device: DeviceId) -> R<()> {
    write(
        g.tx,
        "DELETE FROM group_join WHERE conversation=?1 AND peer=?2 AND installation=?3",
        params![
            g.id.0.as_slice(),
            device.peer.0.as_slice(),
            device.installation.0.as_slice()
        ],
    )?;
    Ok(())
}
pub(super) fn device(row: &rusqlite::Row<'_>) -> rusqlite::Result<DeviceId> {
    Ok(DeviceId {
        peer: PeerId(bytes(row, 0)?),
        installation: InstallationId(bytes(row, 1)?),
    })
}
fn joins(g: &Group<'_>) -> R<BTreeMap<DeviceId, u64>> {
    let joins = rows(
        g.tx,
        "SELECT peer,installation,join_at FROM group_join WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| Ok((device(r)?, uint(r, 2)?)),
    )?;
    Ok(joins.into_iter().collect())
}

/// The requests that a Commit can still grant: from a member's device that has no leaf or an older
/// one, not expired, and with a key that no other leaf has, because MLS allows a key once. Devices
/// with the same state and changes agree on them.
pub(super) fn asking(g: &Group<'_>, leaves: &[Leaf]) -> R<BTreeMap<DeviceId, DeviceJoin>> {
    let mut asking = BTreeMap::new();
    for (device, join_at) in joins(g)? {
        let has = |leaf: &Leaf| leaf.device == device && leaf.join_at >= join_at;
        if !g.now.allows(device) || leaves.iter().any(has) {
            continue;
        }
        let join = device_body(g, device)?.ok_or_else(corrupt)?;
        let Ok(asked) = mls::asked_leaf(&join.key_package) else {
            continue;
        };
        let taken = |leaf: &Leaf| leaf.device != device && leaf.mls_public == asked.mls_public;
        if !leaves.iter().any(taken) {
            asking.insert(device, join);
        }
    }
    Ok(asking)
}

/// The newest request of this device, while it has the key for a Welcome: `prune` drops both at once.
pub(super) fn own_request(g: &Group<'_>) -> R<Option<DeviceJoin>> {
    let Some(join) = device_body(g, g.me)? else {
        return Ok(None);
    };
    let kept = logged(g, Entry::hash(&Entry::Join(join.clone()).encode()))?;
    Ok(kept.then_some(join))
}

/// Waits until the device's person is a member and the record that names the device is here.
fn take_join(g: &Group<'_>, join: &DeviceJoin, body: &[u8]) -> R<Option<u8>> {
    if join.key_package.len() > MAX_JOIN_PACKAGE {
        return Ok(Some(DROPPED));
    }
    let DeviceId { peer, installation } = join.device;
    let Some(record) = g.facts.record(peer).filter(|_| g.now.allows(join.device)) else {
        return Ok(None);
    };
    let Ok(leaf) = mls::asked_leaf(&join.key_package) else {
        return Ok(Some(DROPPED));
    };
    let fine = leaf.device == join.device
        && leaf.join_at == join.join_at
        && join.verify(&leaf.mls_public).is_ok()
        && verify_leaf(
            &leaf.credential().encode(),
            &leaf.mls_public,
            peer,
            &record.record,
        )
        .is_ok();
    if !fine {
        return Ok(Some(DROPPED));
    }
    if newer(g, JOINS, join.device, join.join_at, Entry::hash(body))? {
        write(
            g.tx,
            "INSERT OR REPLACE INTO group_join VALUES(?1,?2,?3,?4,?5)",
            params![
                g.id.0.as_slice(),
                peer.0.as_slice(),
                installation.0.as_slice(),
                integer(join.join_at)?,
                body
            ],
        )?;
    }
    put_card(g, &join.card)?;
    Ok(Some(DONE))
}
/// Waits until the device's key is known, from its leaf or from its join.
fn take_card(g: &Group<'_>, card: &DeviceCard) -> R<Option<u8>> {
    let leaf = leaves(g)?
        .into_iter()
        .find(|leaf| leaf.device == card.device);
    let leaf = match leaf {
        Some(leaf) => Some(leaf),
        None => {
            device_body(g, card.device)?.and_then(|join| mls::asked_leaf(&join.key_package).ok())
        }
    };
    let Some(leaf) = leaf else {
        return Ok(None);
    };
    if card.verify(&leaf.mls_public).is_err() {
        return Ok(Some(DROPPED));
    }
    put_card(g, card)?;
    Ok(Some(DONE))
}
fn put_card(g: &Group<'_>, card: &DeviceCard) -> R<()> {
    let body = Entry::Card(card.clone()).encode();
    if newer(g, CARDS, card.device, card.serial, Entry::hash(&body))? {
        write(
            g.tx,
            "INSERT OR REPLACE INTO group_card VALUES(?1,?2,?3,?4,?5,0)",
            params![
                g.id.0.as_slice(),
                card.device.peer.0.as_slice(),
                card.device.installation.0.as_slice(),
                integer(card.serial)?,
                body
            ],
        )?;
    }
    Ok(())
}

// Commits and Welcomes

pub(super) fn leaves(g: &Group<'_>) -> R<Vec<Leaf>> {
    match states::current(g)? {
        Some(state) => Ok(mls::seen(&states::open(g, &state)?, g.id)?.leaves),
        None => Ok(Vec::new()),
    }
}

fn take_commit(
    g: &Group<'_>,
    row: &Row,
    commit: &[u8],
    ids: &[ChangeId],
    pass: &mut Pass,
) -> R<Option<u8>> {
    let states = states::held(g)?;
    let (hash, parent) = row.commit.zip(row.parent).ok_or_else(corrupt)?;
    // Several entries may carry this Commit, and past it nothing here tells which one is its own:
    // the state and the parent that this device knows may come from a Welcome, and nothing signs what
    // that says of them. So no entry is dropped, and others who can check them get them all.
    let filed = |known| {
        Some(if known == Some(parent) {
            DONE
        } else {
            NOT_OPENED
        })
    };
    if let Some(state) = states.iter().find(|state| state.hash == hash) {
        return Ok(filed(state.parent));
    }
    let Some(current) = states.iter().find(|state| state.current) else {
        return Ok(None);
    };
    // This device's branch went past it, and its state is gone.
    if let Some(at) = current.commits.iter().position(|commit| commit.1 == hash) {
        let before = at.checked_sub(1).map(|before| current.commits[before].1);
        return Ok(filed(before));
    }
    if commit_row(g, hash)?.is_some_and(|commit| commit.state == DROPPED) {
        return Ok(Some(DROPPED));
    }
    let Some(parent) = states.iter().find(|state| state.hash == parent) else {
        let before = commit_row(g, parent)?.map(|before| before.state);
        let passed = current.commits.iter().any(|commit| commit.1 == parent);
        return Ok(match before {
            Some(DROPPED) => not_its_entry(g, row)?,
            // The state before it was here and is gone, or could not be reached.
            Some(DONE | NOT_OPENED) => cannot_follow(pass),
            None if passed => cannot_follow(pass),
            _ => None,
        });
    };
    if !has_all(g, ids)? {
        return Ok(None);
    }
    let followed = if row.epoch == Some(parent.epoch + 1) {
        states::follow(g, parent, hash, commit, ids, pass.wall)?
    } else {
        Followed::WrongIds
    };
    Ok(match followed {
        Followed::To { by, leaves } => {
            followed_by(g, hash, by)?;
            self::followed(g, hash, &leaves, Some(Entry::hash(&row.body)))?;
            if by != g.me {
                states::prove(g, parent.hash)?;
            }
            reached(g, hash, parent.epoch + 1)?;
            pass.states = true;
            Some(DONE)
        }
        Followed::Invalid => Some(DROPPED),
        Followed::WrongIds => not_its_entry(g, row)?,
        Followed::CannotFollow => cannot_follow(pass),
    })
}
/// Drops an entry whose parent or ids are not the Commit's, or whose parent is invalid. Nothing
/// signs them, so it says nothing about the Commit, whose own entry may be here or still come.
fn not_its_entry(g: &Group<'_>, row: &Row) -> R<Option<u8>> {
    write(
        g.tx,
        "UPDATE group_entry SET commit_hash=NULL,parent=NULL WHERE seq=?1",
        params![integer(row.seq)?],
    )?;
    Ok(Some(DROPPED))
}
fn cannot_follow(pass: &mut Pass) -> Option<u8> {
    pass.taken.cannot_follow = true;
    Some(NOT_OPENED)
}
fn followed_by(g: &Group<'_>, commit: CommitHash, by: DeviceId) -> R<()> {
    write(
        g.tx,
        "UPDATE group_entry SET maker_peer=?3,maker_install=?4 WHERE conversation=?1 AND commit_hash=?2 AND kind=3",
        params![
            g.id.0.as_slice(),
            commit.0.as_slice(),
            by.peer.0.as_slice(),
            by.installation.0.as_slice()
        ],
    )?;
    Ok(())
}
/// Notes on a Commit's entries whose leaves it added. Whose it removed is noted only on `real`, the
/// entry this device made the state from. A Welcome has no such entry: who is gone then may have
/// left by any of the Commits that this device missed.
pub(super) fn followed(
    g: &Group<'_>,
    commit: CommitHash,
    (came, went): &Leaves,
    real: Option<EntryHash>,
) -> R<()> {
    let packed = |devices: &[DeviceId]| -> Vec<u8> {
        devices
            .iter()
            .flat_map(|device| [device.installation.0, device.peer.0])
            .flatten()
            .collect()
    };
    write(
        g.tx,
        "UPDATE group_entry SET came=?3 WHERE conversation=?1 AND commit_hash=?2 AND kind=3",
        params![g.id.0.as_slice(), commit.0.as_slice(), packed(came)],
    )?;
    if let Some(real) = real {
        write(
            g.tx,
            "UPDATE group_entry SET went=?3 WHERE conversation=?1 AND hash=?2",
            params![g.id.0.as_slice(), real.0.as_slice(), packed(went)],
        )?;
    }
    Ok(())
}
/// Looks again at what no state could take before: texts sealed in the new state and Commits on it.
fn reached(g: &Group<'_>, hash: CommitHash, epoch: u64) -> R<()> {
    write(
        g.tx,
        "UPDATE group_entry SET state=0 WHERE conversation=?1 AND ((kind=2 AND state IN (2,4) AND epoch=?2) OR (kind=3 AND state=2 AND parent=?3))",
        params![g.id.0.as_slice(), integer(epoch)?, hash.0.as_slice()],
    )?;
    Ok(())
}

/// Looks again at the Commits up to a state that a Welcome gave. This device could not follow them.
fn passed(g: &Group<'_>, commits: &[(u64, CommitHash)]) -> R<()> {
    for (_, commit) in commits {
        write(
            g.tx,
            "UPDATE group_entry SET state=0 WHERE conversation=?1 AND commit_hash=?2 AND kind=3 AND state=2",
            params![g.id.0.as_slice(), commit.0.as_slice()],
        )?;
    }
    Ok(())
}

/// Whether this device asked for a leaf that it does not have yet. On a branch that lost any Welcome
/// for one of its requests brings it further.
fn wants_in(g: &Group<'_>) -> R<bool> {
    if g.phase == GroupPhase::Leaving {
        return Ok(false);
    }
    let mine = leaves(g)?.into_iter().find(|leaf| leaf.device == g.me);
    Ok(mine.is_none_or(|leaf| leaf.join_at < g.join_at) || states::lost(g)?.is_some())
}

/// One `Reflected`: part `part` of `parts`.
struct Part {
    part: u8,
    parts: u8,
    ids: Vec<ChangeId>,
}
fn reflected(g: &Group<'_>, commit: CommitHash) -> R<Vec<Part>> {
    let bodies = rows(
        g.tx,
        "SELECT body FROM group_entry WHERE conversation=?1 AND commit_hash=?2 AND kind=5",
        params![g.id.0.as_slice(), commit.0.as_slice()],
        |r| r.get::<_, Vec<u8>>(0),
    )?;
    let mut found = Vec::new();
    for body in bodies {
        if let Entry::Reflected {
            part, parts, ids, ..
        } = Entry::decode(g.id, &body)?
        {
            found.push(Part { part, parts, ids });
        }
    }
    Ok(found)
}
/// What the state after a Commit may reflect. Nothing signs a `Reflected`, so these are the ways
/// to put together the parts that are here, and the Welcome tells which one is true. Of a list in
/// more than one part no more than `MAX_WAYS` are tried.
fn ways<'a>(g: &Group<'_>, found: &'a [Part]) -> R<Vec<Vec<&'a [ChangeId]>>> {
    let mut known = Vec::new();
    for part in found {
        if has_all(g, &part.ids)? {
            known.push(part);
        }
    }
    let here = one(
        g.tx,
        "SELECT count(*) FROM group_change WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )?;
    let most = here.unwrap_or(0) as usize / MAX_REFLECTED + 1;
    let counts: BTreeSet<_> = known.iter().map(|part| part.parts).collect();
    let mut ways = Vec::new();
    for parts in counts
        .into_iter()
        .filter(|parts| usize::from(*parts) <= most)
    {
        let limit = if parts == 1 { usize::MAX } else { MAX_WAYS };
        let mut begun = vec![Vec::new()];
        for n in 0..parts {
            let next = known
                .iter()
                .filter(|part| (part.part, part.parts) == (n, parts));
            begun = begun
                .iter()
                .flat_map(|way| {
                    next.clone()
                        .map(|part| [way.as_slice(), &[&part.ids[..]]].concat())
                })
                .take(limit)
                .collect();
        }
        ways.extend(begun);
    }
    Ok(ways)
}

fn take_welcome(
    g: &Group<'_>,
    row: &Row,
    commits: &[(u64, CommitHash)],
    welcome: &[u8],
    pass: &mut Pass,
) -> R<Option<u8>> {
    if !wants_in(g)? {
        return Ok(Some(DONE));
    }
    // Nothing signs the list of a Welcome. Its end must at least be a Commit that is here.
    let hash = row.commit.ok_or_else(corrupt)?;
    let Some(commit) = commit_row(g, hash)? else {
        return Ok(None);
    };
    let parts = reflected(g, hash)?;
    let ways = ways(g, &parts)?;
    if ways.is_empty() {
        return Ok(None);
    }
    if row.epoch != Some(commit.epoch) || commit.state == DROPPED {
        return Ok(Some(DROPPED));
    }
    Ok(match states::join(g, commits, welcome, &ways, pass.wall)? {
        Joined::Yes {
            leaves,
            reseal,
            place,
        } => {
            followed(g, hash, &leaves, None)?;
            passed(g, commits)?;
            reached(g, hash, commit.epoch)?;
            if g.phase == GroupPhase::Joining {
                start(g, pass.wall)?;
                texts::go_below(g, place)?;
                g.changed()?;
            }
            pass.states = true;
            pass.taken.moved = true;
            pass.taken.reseal.extend(reseal);
            Some(DONE)
        }
        Joined::NotMine => Some(NOT_OPENED),
        Joined::WrongIds => None,
        Joined::Refused => {
            pass.taken.cannot_follow = true;
            Some(DROPPED)
        }
        Joined::Worse => Some(DONE),
    })
}

// Messages

fn take_app(
    g: &Group<'_>,
    row: &Row,
    epoch: u64,
    ciphertext: &[u8],
    pass: &mut Pass,
) -> R<Option<u8>> {
    let states = states::held(g)?;
    let Some(current) = states.iter().find(|state| state.current) else {
        return Ok(None);
    };
    // A state also opens what was sealed a few epochs before it on its branch.
    let near = |state: &&State| {
        (epoch..=epoch.saturating_add(MAX_PAST_EPOCHS as u64)).contains(&state.epoch)
    };
    let mut near: Vec<_> = states.iter().filter(near).collect();
    near.sort_by_key(|state| !state.current);
    for state in near {
        let provider = states::open(g, state)?;
        let Ok(opened) = open(&provider, &g.id.0, ciphertext) else {
            continue;
        };
        let (peer, installation, message) = match opened {
            Opened::Application {
                account,
                sender,
                message,
            } => (account, sender, Some(message)),
            Opened::Undecodable { account, sender } => (account, sender, None),
            Opened::Commit { .. } => return Err(corrupt()),
        };
        let maker = DeviceId { installation, peer };
        let sealed_in = state
            .commits
            .iter()
            .find(|commit| commit.0 == epoch)
            .map(|commit| commit.1);
        let sealed_in = states
            .iter()
            .find(|state| Some(state.hash) == sealed_in)
            .unwrap_or(state);
        states::save(g, state, &provider)?;
        write(
            g.tx,
            "UPDATE group_entry SET maker_peer=?2,maker_install=?3 WHERE seq=?1",
            params![
                integer(row.seq)?,
                peer.0.as_slice(),
                installation.0.as_slice()
            ],
        )?;
        if maker != g.me {
            states::prove(g, sealed_in.hash)?;
        }
        let read = match &message {
            Some(message) => match &message.content {
                // Whoever is leaving reads no more.
                Content::Text { .. } if g.phase == GroupPhase::Leaving => false,
                Content::Text { body } => {
                    let hash = Entry::hash(&row.body);
                    let stored = store_text(g, maker, message, body, hash, pass.wall)?;
                    pass.taken.stored.extend(stored);
                    can_keep(message, body)
                }
                Content::GroupRead { lamport } => {
                    pass.taken.read |= texts::take_read(g, maker, *lamport)?;
                    pass.taken.ahead |=
                        maker.peer == g.me.peer && texts::is_read_ahead(g.tx, g.id)?;
                    true
                }
                content => !matches!(content, Content::Custom { .. }),
            },
            None => false,
        };
        return Ok(Some(if read { DONE } else { UNREADABLE }));
    }
    if epoch > current.epoch {
        return Ok(None);
    }
    Ok(Some(
        match mls::marked(g.id, ciphertext).and_then(|m| m.1) {
            Some(Mark::Text(tag)) if had_before(g, row.seq, tag)? => DONE,
            Some(Mark::Text(_)) | None if missed::was_out(g, epoch)? => MISSED,
            _ => NOT_OPENED,
        },
    ))
}
/// Whether the text of an entry that cannot be opened came with another one. Then nothing is missing,
/// and this device can tell its account's other ones what is in it.
fn had_before(g: &Group<'_>, seq: u64, tag: [u8; 16]) -> R<bool> {
    let had = write(
        g.tx,
        "UPDATE group_entry SET (maker_peer,maker_install,msg_id)=(SELECT maker_peer,maker_install,msg_id FROM group_entry WHERE conversation=?1 AND length(tag)=16 AND tag=?3 AND kind=2 AND state=1 AND msg_id IS NOT NULL LIMIT 1) WHERE seq=?2 AND EXISTS(SELECT 1 FROM group_entry WHERE conversation=?1 AND length(tag)=16 AND tag=?3 AND kind=2 AND state=1 AND msg_id IS NOT NULL)",
        params![g.id.0.as_slice(), integer(seq)?, tag.as_slice()],
    )?;
    Ok(had > 0)
}

/// Where a text goes in the list. Its sender may say any lamport, and a device that comes in later
/// starts at 0, so a text is never refused for it. Another person's text with the same installation
/// id and message id may have the place; then it is the next free one.
pub(in crate::message) fn place(tx: &Transaction<'_>, key: MessageKey, said: u64) -> R<i64> {
    let most = newest_lamport(tx, key.conversation)?
        .saturating_add(LAMPORT_LEAD)
        .min(i64::MAX as u64);
    let lamport = integer(said.min(most))?;
    for free in (lamport..=i64::MAX).chain((0..lamport).rev()) {
        let taken = one(
            tx,
            "SELECT 1 FROM message WHERE conversation=?1 AND lamport=?2 AND sender_install=?3 AND msg_id=?4",
            params![
                key.conversation.0.as_slice(),
                free,
                key.installation.0.as_slice(),
                key.id.0.as_slice()
            ],
            |_| Ok(()),
        )?;
        if taken.is_none() {
            return Ok(free);
        }
    }
    Err(corrupt())
}

pub(in crate::message) fn newest_lamport(tx: &Transaction<'_>, id: ConversationId) -> R<u64> {
    let newest = one(
        tx,
        "SELECT lamport_max FROM conversation WHERE id=?1",
        params![id.0.as_slice()],
        |r| uint(r, 0),
    )?;
    newest.ok_or_else(corrupt)
}

fn can_keep(message: &ChatMessage, body: &str) -> bool {
    !body.is_empty() && body.len() <= TEXT_LIMIT && integer(message.sent_at_ms).is_ok()
}

/// Stores the text of an entry once under its logical key, however many times it was sealed. `None`
/// when it is here already or cannot be stored (`can_keep`).
pub(super) fn store_text(
    g: &Group<'_>,
    maker: DeviceId,
    message: &ChatMessage,
    body: &str,
    hash: EntryHash,
    wall: u64,
) -> R<Option<MessageKey>> {
    let key = MessageKey {
        conversation: g.id,
        sender: maker.peer,
        installation: maker.installation,
        id: message.msg_id,
    };
    if find(g.tx, key)?.is_some() {
        carries(g, hash, maker, key.id)?;
        return Ok(None);
    }
    if !can_keep(message, body) {
        return Ok(None);
    }
    let lamport = place(g.tx, key, message.lamport)?;
    // Another device of this account: sent already, and nothing to read.
    let own = maker.peer == g.me.peer;
    let seen = own || texts::read_elsewhere(g, lamport)?;
    write(
        g.tx,
        "INSERT INTO message VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11,iif(?11,NULL,?9),NULL,?12,0,NULL,NULL,X'',1)",
        params![
            g.id.0.as_slice(),
            maker.peer.0.as_slice(),
            maker.installation.0.as_slice(),
            message.msg_id.0.as_slice(),
            lamport,
            message.prev_hash.as_slice(),
            hash.0.as_slice(),
            integer(message.sent_at_ms)?,
            integer(wall)?,
            body,
            own,
            seen
        ],
    )?;
    write(
        g.tx,
        "UPDATE conversation SET lamport_max=max(lamport_max,?2),unread=unread+?3 WHERE id=?1",
        params![g.id.0.as_slice(), lamport, !seen],
    )?;
    if !seen {
        mark_notify(g.tx, key, NOTIFIER)?;
    }
    carries(g, hash, maker, key.id)?;
    g.changed()?;
    Ok(Some(key))
}
/// Keeps which of its maker's texts an entry carries. It may not be the one that the text came with,
/// and others that this device cannot open may carry it too: they are done with.
pub(super) fn carries(g: &Group<'_>, hash: EntryHash, maker: DeviceId, text: MessageId) -> R<()> {
    let mark = Mark::text(maker, text);
    write(
        g.tx,
        "UPDATE group_entry SET msg_id=?3,tag=?4 WHERE conversation=?1 AND hash=?2",
        params![
            g.id.0.as_slice(),
            hash.0.as_slice(),
            text.0.as_slice(),
            mark.tag()
        ],
    )?;
    write(
        g.tx,
        "UPDATE group_entry SET state=1,maker_peer=?3,maker_install=?4,msg_id=?5 WHERE conversation=?1 AND length(tag)=16 AND tag=?2 AND kind=2 AND state IN (2,4)",
        params![
            g.id.0.as_slice(),
            mark.tag(),
            maker.peer.0.as_slice(),
            maker.installation.0.as_slice(),
            text.0.as_slice()
        ],
    )?;
    Ok(())
}

/// `by` has these entries. A queued text may then be `sent`, and an own Commit is no longer unproven. That
/// takes no more than a leaf: whoever left may be the only one linked, and waits for the next Commit.
pub(super) fn handed(
    g: &Group<'_>,
    hashes: &[EntryHash],
    by: DeviceId,
    met: Met,
) -> R<Vec<MessageKey>> {
    let mut sent = Vec::new();
    let allowed = g.now.allows(by);
    if by == g.me || !allowed && leaves(g)?.iter().all(|leaf| leaf.device != by) {
        return Ok(sent);
    }
    for hash in hashes {
        queue::given(g, *hash, by)?;
        push::given(g, *hash, by)?;
        let commit = one(
            g.tx,
            "SELECT commit_hash FROM group_entry WHERE conversation=?1 AND hash=?2 AND kind=3",
            params![g.id.0.as_slice(), hash.0.as_slice()],
            |r| hash_or_null(r, 0),
        )?;
        if let Some(Some(commit)) = commit {
            states::prove(g, commit)?;
        }
        if allowed {
            sent.extend(self::sent(g, *hash, by.peer, met)?);
        }
    }
    if !sent.is_empty() {
        g.changed()?;
    }
    Ok(sent)
}
/// A device of `by` has the entry, or its queue. If it carries a queued text, that may be sent now
/// (`texts::landed`). Own devices do not make it that.
pub(super) fn sent(g: &Group<'_>, hash: EntryHash, by: PeerId, met: Met) -> R<Option<MessageKey>> {
    if by == g.me.peer {
        return Ok(None);
    }
    let text = one(
        g.tx,
        "SELECT msg_id FROM group_text WHERE conversation=?1 AND hash=?2",
        params![g.id.0.as_slice(), hash.0.as_slice()],
        |r| bytes(r, 0).map(MessageId),
    )?;
    let Some(id) = text else { return Ok(None) };
    Ok(texts::landed(g, id, hash, met)?.then_some(MessageKey {
        conversation: g.id,
        sender: g.me.peer,
        installation: g.me.installation,
        id,
    }))
}

/// Forgets the group if this device has waited to be out for `KEEP_MS`, or only says so (`Unheard`) if
/// this is not the `last` look. After `GIVE_UP_MS` there is no second one, which a phone that is only
/// open for seconds never comes to. Otherwise forgets what is older than that: entries and left states.
/// What counts, texts and the cards of members stay, and their joins until the KeyPackage expires. While
/// nobody is known to have this device's last Commit, everything stays that it takes to follow its own
/// ones, and so does each of its texts that nobody has. Its requests stay as long as a Welcome may
/// still answer them.
pub(super) fn prune(g: &mut Group<'_>, last: bool, wall: u64) -> R<GroupDbReply> {
    let unheard = leave::unheard_for(g, wall)?;
    if unheard > KEEP_MS {
        return Ok(match last || unheard > GIVE_UP_MS {
            true => GroupDbReply::Stopped(leave::finish(g, wall)?),
            false => GroupDbReply::Unheard,
        });
    }
    let g = &*g;
    let oldest = wall.saturating_sub(KEEP_MS);
    queue::prune(g, oldest)?;
    held::prune(g, wall)?;
    let lost = states::lost(g)?;
    // What this device came in with. A Welcome of a branch that wins later may need its keys for a
    // while (design 8.3), and one of a branch that wins now may be on its way.
    let in_since = one(
        g.tx,
        "SELECT joined_at_ms FROM group_chat WHERE conversation=?1 AND joined_at_ms<=?2",
        params![
            g.id.0.as_slice(),
            integer(wall.saturating_sub(JOIN_KEY_MS))?
        ],
        |r| uint(r, 0),
    )?;
    let in_since = in_since.filter(|_| lost.is_none());
    let mine = leaves(g)?.into_iter().find(|leaf| leaf.device == g.me);
    let used = in_since.and(mine).map(|leaf| leaf.join_at);
    let mut asked = join::asked(g.tx, g.id, Some((g.me, g.local)))?;
    // The newest request can be answered until this device has the leaf it asks for. One before it may
    // have been granted by who had not heard of the next one yet, and that Welcome goes like any other
    // entry.
    let newer: Vec<_> = asked.iter().skip(1).map(|next| next.made_at).collect();
    let mut newer = newer.into_iter();
    let over = asked.extract_if(.., |asked| {
        let passed = newer.next().is_some_and(|made_at| made_at < oldest);
        passed || Some(asked.join_at) <= used
    });
    join::forget_keys(g.tx, &over.collect::<Vec<_>>())?;
    let kept: Vec<_> = asked.iter().map(|asked| asked.seq.to_string()).collect();
    missed::tell_gone(g, oldest, wall)?;
    let alone = states::current(g)?.is_some_and(|state| state.unproven);
    write(
        g.tx,
        &format!(
            "DELETE FROM group_entry WHERE conversation=?1 AND recorded_at_ms<?2 AND NOT (?3 AND kind IN (3,4,5) AND maker_peer IS ?4 AND maker_install IS ?5) AND seq NOT IN ({}) AND hash NOT IN (SELECT hash FROM group_text t JOIN message m USING(conversation,msg_id) WHERE t.conversation=?1 AND t.hash IS NOT NULL AND m.outgoing=1 AND m.outcome=0)",
            kept.join(",")
        ),
        params![
            g.id.0.as_slice(),
            integer(oldest)?,
            alone,
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice()
        ],
    )?;
    write(
        g.tx,
        "DELETE FROM group_text WHERE conversation=?1 AND hash IS NOT NULL AND NOT EXISTS(SELECT 1 FROM group_entry e WHERE e.conversation=?1 AND e.hash=group_text.hash)",
        params![g.id.0.as_slice()],
    )?;
    states::prune(g, wall)?;
    if states::beaten(g)?.is_none() {
        states::forget_lost(g)?;
    }
    let leaves: BTreeSet<_> = leaves(g)?.iter().map(|leaf| leaf.device).collect();
    for table in ["group_card", "group_join"] {
        let devices = rows(
            g.tx,
            &format!("SELECT peer,installation FROM {table} WHERE conversation=?1"),
            params![g.id.0.as_slice()],
            device,
        )?;
        for device in devices {
            if !g.now.allows(device) && !leaves.contains(&device) {
                write(
                    g.tx,
                    &format!(
                        "DELETE FROM {table} WHERE conversation=?1 AND peer=?2 AND installation=?3"
                    ),
                    params![
                        g.id.0.as_slice(),
                        device.peer.0.as_slice(),
                        device.installation.0.as_slice()
                    ],
                )?;
            }
        }
    }
    for device in joins(g)?.into_keys() {
        let join = device_body(g, device)?.ok_or_else(corrupt)?;
        if mls::asked_leaf(&join.key_package).is_err() {
            forget_join(g, device)?;
        }
    }
    trim(g, Some(wall))?;
    Ok(GroupDbReply::Done)
}
/// The changes and records that a kept state or entry names. An entry that was not followed counts only
/// while it can still apply, and in a `prune` not for long, unless this device is still coming in.
fn named(g: &Group<'_>, prune: Option<u64>) -> R<BTreeSet<ChangeId>> {
    let mut named: BTreeSet<_> = states::held(g)?
        .into_iter()
        .flat_map(|state| state.ids)
        .collect();
    let since = match prune {
        Some(wall) if states::current(g)?.is_some() => wall.saturating_sub(NAMED_MS),
        _ => 0,
    };
    let bodies = rows(
        g.tx,
        "SELECT body FROM group_entry WHERE conversation=?1 AND kind IN (3,5) AND (went IS NOT NULL OR state<>3 AND recorded_at_ms>=?2)",
        params![g.id.0.as_slice(), integer(since)?],
        |r| r.get::<_, Vec<u8>>(0),
    )?;
    for body in bodies {
        if let Entry::Commit { ids, .. } | Entry::Reflected { ids, .. } =
            Entry::decode(g.id, &body)?
        {
            named.extend(ids);
        }
    }
    Ok(named)
}

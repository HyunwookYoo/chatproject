//! The MLS states of a group: the current one, whose keys are in `mls_kv`, and those this device
//! can come back to, each as it was left. A state is never made twice from the same Commit,
//! because its message keys would start again and the others would refuse them.
use super::super::mls_group::signer_of;
use super::super::store::{bytes, integer, invalid, uint};
use super::*;
use crate::group::card::{StateInfo, put_commits, take_commits};
use crate::group::change::{Change, ChangeBody, found_group};
use crate::group::choose::{self, compare};
use crate::group::mls::{self, Applied, Refusal, Seen};
use crate::group::wire::{Entry, MAX_ENTRY};
use crate::group::work::{grant, work};
use crate::group::{KEEP_BACK, KEEP_MS, KEEP_STATES, MAX_LEAD, TIP_COMMITS, valid};
use crate::mls::kv::KvStore;
use crate::mls::membership::TOO_LARGE;
use minicbor::{Decoder, Encoder};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;

/// The most changes one Commit names. They take 34 B each, so 27 KB of the frame are left for the
/// MLS Commit, which with 20 new devices in a group of 120 is 18 KB.
const MAX_NAMED: usize = 1_000;

pub(super) struct State {
    pub hash: CommitHash,
    pub parent: Option<CommitHash>,
    pub epoch: u64,
    /// The changes it reflects, sorted.
    pub ids: Vec<ChangeId>,
    /// `Tip.commits`.
    pub commits: Vec<(u64, CommitHash)>,
    pub current: bool,
    /// Made here, and nobody else is known to have it (column `own`).
    pub unproven: bool,
    /// Since when this device's leaf has its keys.
    pub keys_at: u64,
}

/// By epoch, then by hash.
pub(super) fn all(c: &Connection, group: GroupId) -> R<Vec<State>> {
    let rows = rows(
        c,
        "SELECT hash,parent,epoch,ids,commits,snapshot IS NULL,own,keys_at_ms FROM group_state WHERE conversation=?1 ORDER BY epoch,hash",
        params![group.0.as_slice()],
        |r| {
            let commits: Vec<u8> = r.get(4)?;
            let ids: Vec<u8> = r.get(3)?;
            let state = State {
                hash: CommitHash(bytes(r, 0)?),
                parent: hash_or_null(r, 1)?,
                epoch: uint(r, 2)?,
                ids: ids.as_chunks().0.iter().map(|id| ChangeId(*id)).collect(),
                commits: Vec::new(),
                current: r.get(5)?,
                unproven: r.get(6)?,
                keys_at: uint(r, 7)?,
            };
            Ok((state, commits))
        },
    )?;
    let epochs: BTreeMap<_, _> = rows
        .iter()
        .map(|(state, _)| (state.hash, state.epoch))
        .collect();
    rows.into_iter()
        .map(|(mut state, commits)| {
            state.commits = take_commits(&mut Decoder::new(&commits), group)?;
            // The parent of a state that a Welcome gave is only said by its giver, who must not be
            // able to make a circle.
            let sound = |parent: &CommitHash| epochs.get(parent).is_none_or(|at| *at < state.epoch);
            state.parent = state.parent.filter(sound);
            Ok(state)
        })
        .collect()
}
pub(super) fn hash_or_null(
    row: &rusqlite::Row<'_>,
    n: usize,
) -> rusqlite::Result<Option<CommitHash>> {
    match row.get_ref(n)? {
        rusqlite::types::ValueRef::Null => Ok(None),
        _ => bytes(row, n).map(|hash| Some(CommitHash(hash))),
    }
}
pub(super) fn held(g: &Group<'_>) -> R<Vec<State>> {
    all(g.tx, g.id)
}
pub(super) fn current(g: &Group<'_>) -> R<Option<State>> {
    Ok(held(g)?.into_iter().find(|state| state.current))
}

/// The keys of a state, to be dropped or given to `save`.
pub(super) fn open(g: &Group<'_>, state: &State) -> R<MlsProvider> {
    if state.current {
        return Ok(MlsProvider::new(KvStore::load_scope(g.tx, g.id.0)?));
    }
    let store = KvStore::from_rows([])?;
    store.restore(&snapshot(g, state.hash)?)?;
    Ok(MlsProvider::new(store))
}
fn snapshot(g: &Group<'_>, hash: CommitHash) -> R<Vec<u8>> {
    one(
        g.tx,
        "SELECT snapshot FROM group_state WHERE conversation=?1 AND hash=?2",
        params![g.id.0.as_slice(), hash.0.as_slice()],
        |r| r.get(0),
    )?
    .ok_or_else(corrupt)
}
pub(super) fn save(g: &Group<'_>, state: &State, provider: &MlsProvider) -> R<()> {
    if state.current {
        return g.flush(provider);
    }
    write(
        g.tx,
        "UPDATE group_state SET snapshot=?3 WHERE conversation=?1 AND hash=?2",
        params![
            g.id.0.as_slice(),
            state.hash.0.as_slice(),
            provider.storage().snapshot()?
        ],
    )?;
    Ok(())
}

/// Adds a state: the current one, or one that was left as `snapshot` at `wall`.
fn put(g: &Group<'_>, state: &State, snapshot: Option<&[u8]>, wall: u64) -> R<()> {
    let mut commits = Encoder::new(Vec::new());
    put_commits(&mut commits, &state.commits);
    let ids: Vec<u8> = state.ids.iter().flat_map(|id| id.0).collect();
    let left = snapshot.map(|_| integer(wall)).transpose()?;
    // The row that is replaced has no keys: a Commit took this device's leaf out, and now the
    // Welcome gives it a new one.
    write(
        g.tx,
        "INSERT OR REPLACE INTO group_state VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![
            g.id.0.as_slice(),
            state.hash.0.as_slice(),
            state.parent.as_ref().map(|parent| parent.0.as_slice()),
            integer(state.epoch)?,
            ids,
            commits.into_writer(),
            snapshot,
            left,
            state.unproven,
            integer(state.keys_at)?
        ],
    )?;
    Ok(())
}
fn leave(g: &Group<'_>, state: &State, snapshot: &[u8], wall: u64) -> R<()> {
    write(
        g.tx,
        "UPDATE group_state SET snapshot=?3,left_at_ms=?4 WHERE conversation=?1 AND hash=?2",
        params![
            g.id.0.as_slice(),
            state.hash.0.as_slice(),
            snapshot,
            integer(wall)?
        ],
    )?;
    Ok(())
}
fn at(g: &Group<'_>, hash: CommitHash, epoch: u64) -> R<()> {
    write(
        g.tx,
        "UPDATE group_chat SET tip=?2,epoch=?3 WHERE conversation=?1",
        params![g.id.0.as_slice(), hash.0.as_slice(), integer(epoch)?],
    )?;
    Ok(())
}
/// `Tip.commits` of the state that this Commit makes of `parent`.
fn commits_after(parent: &State, epoch: u64, hash: CommitHash) -> Vec<(u64, CommitHash)> {
    let mut commits = parent.commits.clone();
    commits.push((epoch, hash));
    commits.drain(..commits.len().saturating_sub(TIP_COMMITS));
    commits
}

/// Leaves the current state for one that was left before.
pub(super) fn enter(g: &Group<'_>, to: CommitHash, wall: u64) -> R<()> {
    let states = held(g)?;
    let find = |wanted: &dyn Fn(&State) -> bool| states.iter().find(|state| wanted(state));
    let from = find(&|state| state.current).ok_or_else(corrupt)?;
    let to = find(&|state| state.hash == to).ok_or_else(corrupt)?;
    if to.current {
        return Ok(());
    }
    let kept = snapshot(g, to.hash)?;
    let provider = open(g, from)?;
    leave(g, from, &provider.storage().snapshot()?, wall)?;
    write(
        g.tx,
        "UPDATE group_state SET snapshot=NULL,left_at_ms=NULL WHERE conversation=?1 AND hash=?2",
        params![g.id.0.as_slice(), to.hash.0.as_slice()],
    )?;
    provider.storage().restore(&kept)?;
    g.flush(&provider)?;
    at(g, to.hash, to.epoch)
}

/// The rows of a group this device founds or wants to join, or stopped trying to. The conversation of
/// an earlier time in it goes on.
pub(super) fn begin(
    tx: &Transaction<'_>,
    group: GroupId,
    phase: GroupPhase,
    join_at: u64,
    wall: u64,
) -> R<()> {
    let revision = integer(bump(tx)?)?;
    let begun = write(
        tx,
        "INSERT INTO conversation VALUES(?1,NULL,0,zeroblob(32),?2,0,2) ON CONFLICT DO UPDATE SET change_revision=excluded.change_revision WHERE kind=2",
        params![group.0.as_slice(), revision],
    )?;
    if begun == 0 {
        return Err(invalid());
    }
    let wall = integer(wall)?;
    let joined = (phase == GroupPhase::Member).then_some(wall);
    write(
        tx,
        "INSERT INTO group_chat VALUES(?1,?1,0,?5,?2,?3,?4,0,0,'',0,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,0,0,0,0,0,0)",
        params![
            group.0.as_slice(),
            wall,
            joined,
            integer(join_at)?,
            if phase == GroupPhase::Left { 2 } else { 0 }
        ],
    )?;
    Ok(())
}

pub(super) fn create(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    me: DeviceId,
    title: String,
    name: String,
    wall: u64,
) -> R<GroupId> {
    let record = local.records.accepted.clone();
    let record =
        record.ok_or_else(|| CoreError::new(ErrorCode::NotAvailable, "group_needs_record"))?;
    let (group, found) = found_group(&local.keys, name)?;
    let rename = Change::sign(group, &local.keys, ChangeBody::Rename { number: 1, title })?;
    begin(tx, group, GroupPhase::Member, wall, wall)?;
    let mut g = Group::load(tx, group, local, me)?;
    for fact in [
        Fact::Change(found),
        Fact::Change(rename),
        Fact::Record(record),
    ] {
        entries::add_own(&mut g, fact, wall, &mut Taken::default())?;
    }
    let (signer, credential) = signer_of(local);
    let ids = g.facts.reflectable();
    let provider = MlsProvider::new(KvStore::load_scope(tx, group.0)?);
    mls::create(&provider, &signer, &credential, group, &ids, wall)?;
    let first = CommitHash(group.0);
    let state = State {
        hash: first,
        parent: None,
        epoch: 0,
        ids,
        commits: vec![(0, first)],
        current: true,
        unproven: false,
        keys_at: wall,
    };
    put(&g, &state, None, wall)?;
    g.flush(&provider)?;
    g.shown()?;
    Ok(group)
}

/// Devices that got and that lost their leaf between two states. One whose leaf was replaced is in
/// neither.
pub(super) type Leaves = (Vec<DeviceId>, Vec<DeviceId>);
fn between(before: &Seen, after: &Seen) -> Leaves {
    let set = |seen: &Seen| {
        seen.leaves
            .iter()
            .map(|leaf| leaf.device)
            .collect::<BTreeSet<_>>()
    };
    let (before, after) = (set(before), set(after));
    (
        after.difference(&before).copied().collect(),
        before.difference(&after).copied().collect(),
    )
}

pub(super) enum Followed {
    To { by: DeviceId, leaves: Leaves },
    Invalid,
    WrongIds,
    CannotFollow,
}
/// Makes the state after another device's Commit on `parent` and keeps it. The current state stays
/// the current one, so a branch is there to be compared before anything moves.
pub(super) fn follow(
    g: &Group<'_>,
    parent: &State,
    hash: CommitHash,
    commit: &[u8],
    new: &[ChangeId],
    wall: u64,
) -> R<Followed> {
    let facts = g.with(&[&parent.ids, new].concat())?.ok_or_else(corrupt)?;
    let ids = valid::reflected(&facts, &parent.ids, new);
    let provider = open(g, parent)?;
    let leaves = RefCell::default();
    // The ids are judged only here, where MLS has shown that the Commit was made on this state. A
    // Welcome may have given the state another Commit's name.
    let check = |before: &Seen, after: &Seen| {
        let ids = ids.as_ref().ok_or(Refusal::WrongIds)?;
        valid::commit(&facts, ids, before, after)?;
        leaves.replace(between(before, after));
        Ok(())
    };
    Ok(match mls::apply(&provider, g.id, commit, &check) {
        Applied::Moved { epoch, by, .. } => {
            let state = State {
                hash,
                parent: Some(parent.hash),
                epoch,
                ids: ids.ok_or_else(corrupt)?,
                commits: commits_after(parent, epoch, hash),
                current: false,
                unproven: false,
                keys_at: parent.keys_at,
            };
            put(g, &state, Some(&provider.storage().snapshot()?), wall)?;
            Followed::To {
                by,
                leaves: leaves.into_inner(),
            }
        }
        Applied::Invalid => Followed::Invalid,
        Applied::WrongIds => Followed::WrongIds,
        Applied::CannotFollow => Followed::CannotFollow,
    })
}

/// Whether the next Commit has to wait until another device is known to have the one that made
/// `state`, the current one. Without another member in the state nobody could ever say so.
pub(super) fn unproven(g: &Group<'_>, state: &State, leaves: &[Leaf]) -> bool {
    let mut others = leaves.iter().filter(|leaf| leaf.device != g.me);
    state.unproven && others.any(|leaf| g.now.allows(leaf.device))
}
/// Another device has the state `hash`, and so everything before it.
pub(super) fn prove(g: &Group<'_>, hash: CommitHash) -> R<()> {
    let states = held(g)?;
    let mut at = Some(hash);
    while let Some(state) = states.iter().find(|state| Some(state.hash) == at) {
        if state.unproven {
            write(
                g.tx,
                "UPDATE group_state SET own=0 WHERE conversation=?1 AND hash=?2",
                params![g.id.0.as_slice(), state.hash.0.as_slice()],
            )?;
        }
        at = state.parent;
    }
    Ok(())
}

pub(super) enum Joined {
    Yes {
        leaves: Leaves,
        reseal: Vec<MessageId>,
        /// How far the texts go on the device that let this one in.
        place: u64,
    },
    /// Not for a KeyPackage of this device.
    NotMine,
    /// None of the ids that were tried are those of the state.
    WrongIds,
    Refused,
    /// This device's own state is the better one, or the same.
    Worse,
}
/// Takes the state that a Welcome gives (design 8.3) as the current one. `commits` is the list that
/// came with it, and one of `ways` should be all the changes it reflects.
pub(super) fn join(
    g: &Group<'_>,
    commits: &[(u64, CommitHash)],
    welcome: &[u8],
    ways: &[Vec<&[ChangeId]>],
    wall: u64,
) -> R<Joined> {
    let &(epoch, hash) = commits.last().ok_or_else(invalid)?;
    let old = match current(g)? {
        Some(state) => {
            let provider = open(g, &state)?;
            let seen = mls::seen(&provider, g.id)?;
            Some((state, seen, provider.storage().snapshot()?))
        }
        None => None,
    };
    // The private keys of the KeyPackage are among the global rows.
    let provider = MlsProvider::new(KvStore::load(g.tx, g.id.0)?);
    let refused = Cell::new(Joined::NotMine);
    let true_ids = RefCell::default();
    let check = |seen: &Seen, maker: DeviceId| {
        let mut lists = ways.iter().map(|parts| parts.concat());
        let ids = lists.find(|ids| mls::ids_hash(ids) == seen.ids_hash);
        let ids = ids.ok_or_else(|| {
            refused.set(Joined::WrongIds);
            invalid()
        })?;
        refused.set(Joined::Refused);
        let facts = g.with(&ids)?.ok_or_else(corrupt)?;
        let fine = seen.group == g.id
            && seen.epoch == epoch
            && g.now.allows(maker)
            && valid::state(&facts, &ids, seen).is_ok();
        true_ids.replace(ids);
        fine.then_some(()).ok_or_else(invalid)
    };
    let Ok((seen, place)) = mls::join(&provider, welcome, &check) else {
        return Ok(refused.into_inner());
    };
    let ids = true_ids.into_inner();
    let state = State {
        hash,
        parent: commits.iter().rev().nth(1).map(|commit| commit.1),
        epoch,
        ids,
        commits: commits.to_vec(),
        current: true,
        unproven: false,
        // Its keys were made with the request.
        keys_at: seen
            .leaves
            .iter()
            .find(|leaf| leaf.device == g.me)
            .map_or(wall, |leaf| leaf.join_at),
    };
    let mut leaves = Leaves::default();
    let mut reseal = Vec::new();
    let first = old.is_none();
    if let Some((old, before, snapshot)) = old {
        // The same state must not be made again either: its message keys would start anew.
        if compare(&tip(&state, &seen), &tip(&old, &before), &g.now).is_ge() {
            return Ok(Joined::Worse);
        }
        leaves = between(&before, &seen);
        leave(g, &old, &snapshot, wall)?;
        reseal = lost_texts(g, &old, &state)?;
        missed::came_back(g, &old, &state)?;
    }
    put(g, &state, None, wall)?;
    g.flush(&provider)?;
    at(g, hash, epoch)?;
    // The requests of a guest do not count against it once it is in.
    write(
        g.tx,
        "UPDATE group_chat SET joined_at_ms=?2,rejoin_count=iif(?3,0,rejoin_count),rejoin_after_ms=iif(?3,0,rejoin_after_ms) WHERE conversation=?1",
        params![g.id.0.as_slice(), integer(wall)?, first],
    )?;
    if first {
        queue::came_in(g)?;
    }
    Ok(Joined::Yes {
        leaves,
        reseal,
        place,
    })
}

pub(super) fn tip(state: &State, seen: &Seen) -> Tip {
    Tip {
        commits: state.commits.clone(),
        leaves: seen.leaves.iter().map(|leaf| leaf.device).collect(),
    }
}

fn own_tip(g: &Group<'_>) -> R<Option<Tip>> {
    let Some(state) = current(g)? else {
        return Ok(None);
    };
    let seen = mls::seen(&open(g, &state)?, g.id)?;
    Ok(Some(tip(&state, &seen)))
}

pub(super) fn info(g: &Group<'_>, to: DeviceId) -> R<Option<StateInfo>> {
    let Some(tip) = own_tip(g)?.filter(|_| g.now.allows(to)) else {
        return Ok(None);
    };
    let (signer, credential) = signer_of(g.local);
    StateInfo::sign(g.id, &credential, tip, &signer).map(Some)
}

/// What another device's word about its state means for this one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Judged {
    /// This device is there already, or its own state wins. The other one finds that out itself.
    Mine,
    /// The other one wins, and only a Welcome brings this device there.
    Theirs,
    /// Nothing follows from it.
    Ignore,
}
/// Compares by the rule for all branches (design 7.3), with the members of now.
///
/// A state from before this device's list of Commits may be one that its own branch went through. If
/// that wins, it is only until the next Commits take out whoever has to go.
fn against(g: &Group<'_>, info: &StateInfo, mine: &Tip) -> Judged {
    let ends = (mine.commits.first(), mine.commits.last());
    let ((Some(first), Some(last)), Some(theirs)) = (ends, info.tip.commits.last()) else {
        return Judged::Ignore;
    };
    let near = first.0..=last.0.saturating_add(MAX_LEAD);
    if !g.now.allows(info.from) || !near.contains(&theirs.0) {
        Judged::Ignore
    } else if mine.commits.contains(theirs) || compare(&info.tip, mine, &g.now).is_ge() {
        Judged::Mine
    } else {
        Judged::Theirs
    }
}
/// Keeps what `from` said if its state wins (`lost`), and since when, unless it is about a loss that
/// this device knew of, however long ago that was. Welcomes to its branch that this device did not
/// want before are looked at again: one may be for a request that it still has the key of.
pub(super) fn judge(g: &Group<'_>, from: DeviceId, info: &StateInfo, now: u64) -> R<Judged> {
    let record = g.facts.record(from.peer);
    let said = info.group == g.id
        && info.from == from
        && record.is_some_and(|record| info.verify(&record.record).is_ok());
    let Some(mine) = own_tip(g)?.filter(|_| said && g.phase == GroupPhase::Member) else {
        return Ok(Judged::Ignore);
    };
    let judged = against(g, info, &mine);
    if judged == Judged::Theirs {
        write(
            g.tx,
            "UPDATE group_chat SET lost_to=?2,lost_at_ms=?3,waits_since_ms=iif(?4,waits_since_ms,?3) WHERE conversation=?1",
            params![
                g.id.0.as_slice(),
                info.encode(),
                integer(now)?,
                beaten(g)?.is_some()
            ],
        )?;
        let news = info.tip.commits.iter();
        for (_, commit) in news.filter(|commit| !mine.commits.contains(commit)) {
            write(
                g.tx,
                "UPDATE group_entry SET state=0 WHERE conversation=?1 AND commit_hash=?2 AND kind=4 AND state=1",
                params![g.id.0.as_slice(), commit.0.as_slice()],
            )?;
        }
    }
    Ok(judged)
}
/// Whether another branch wins that this device cannot go to by itself: when a device that is there
/// said so last.
pub(super) fn lost(g: &Group<'_>) -> R<Option<u64>> {
    Ok(beaten(g)?.flatten())
}
/// The same, and `Some(None)` if that is too long ago to count (`outdate_lost`). This is worked out
/// anew each time, so it ends when this device gets there or its own branch wins, and when the other
/// one may be in the group no more.
pub(super) fn beaten(g: &Group<'_>) -> R<Option<Option<u64>>> {
    let kept = one(
        g.tx,
        "SELECT lost_to,lost_at_ms FROM group_chat WHERE conversation=?1 AND lost_to IS NOT NULL",
        params![g.id.0.as_slice()],
        |r| {
            let said_at: Option<i64> = r.get(1)?;
            Ok((r.get::<_, Vec<u8>>(0)?, said_at.map(i64::unsigned_abs)))
        },
    )?;
    let Some((info, said_at)) = kept else {
        return Ok(None);
    };
    let info = StateInfo::decode(&info)?;
    let theirs = |mine: &Tip| against(g, &info, mine) == Judged::Theirs;
    Ok(own_tip(g)?.filter(theirs).map(|_| said_at))
}
/// Nobody said for long that the other branch wins. If somebody does so again, it is still the same
/// loss, and this device has waited already.
pub(super) fn outdate_lost(g: &Group<'_>) -> R<()> {
    write(
        g.tx,
        "UPDATE group_chat SET lost_at_ms=NULL WHERE conversation=?1",
        params![g.id.0.as_slice()],
    )?;
    Ok(())
}
pub(super) fn forget_lost(g: &Group<'_>) -> R<()> {
    write(
        g.tx,
        "UPDATE group_chat SET lost_to=NULL,lost_at_ms=NULL WHERE conversation=?1",
        params![g.id.0.as_slice()],
    )?;
    Ok(())
}

/// Goes to the end of the best branch (design 7.3 and 7.4).
pub(super) fn choose(g: &mut Group<'_>, wall: u64, taken: &mut Taken) -> R<()> {
    let states = held(g)?;
    let Some(current) = states.iter().find(|state| state.current) else {
        return Ok(());
    };
    let commits: Vec<_> = states
        .iter()
        .map(|state| (state.hash, state.parent))
        .collect();
    let mut best: Option<(&State, Tip, bool)> = None;
    let ends = choose::ends(&commits);
    if ends != [current.hash] {
        for state in states.iter().filter(|state| ends.contains(&state.hash)) {
            let provider = open(g, state)?;
            let tip = tip(state, &mls::seen(&provider, g.id)?);
            if best
                .as_ref()
                .is_none_or(|best| compare(&tip, &best.1, &g.now).is_lt())
            {
                best = Some((state, tip, mls::is_in(&provider, g.id)?));
            }
        }
    }
    match best {
        Some((state, _, true)) if !state.current => {
            enter(g, state.hash, wall)?;
            taken.reseal.extend(lost_texts(g, current, state)?);
            taken.moved = true;
        }
        // The branch that wins took this device's leaf out. If the device is still a member, its
        // new leaf comes with a Welcome, and until then it works on in the state it has.
        Some((_, _, false)) if g.now.allows(g.me) => taken.cannot_follow = true,
        // It ends when a member has its `Leave` (`leave::said_out`).
        Some((_, _, false)) if leave::holds_back(g)? => {}
        Some((_, _, false)) if g.phase != GroupPhase::Left => {
            taken.removed_me = true;
            taken.cards.extend(leave::finish(g, wall)?);
            return Ok(());
        }
        _ => {}
    }
    trim(g)
}

/// The own texts that were sealed in a state of the `old` branch that is not on the `new` one. They
/// are marked as not sealed, so that a restart does not forget them, and so is the last read position.
/// This has no limit: a member who makes branches must not keep a text from the others.
fn lost_texts(g: &Group<'_>, old: &State, new: &State) -> R<Vec<MessageId>> {
    let lost = old.commits.iter().filter(|(epoch, hash)| {
        match new.commits.binary_search_by_key(epoch, |commit| commit.0) {
            Ok(at) => new.commits[at].1 != *hash,
            Err(_) => *epoch > new.epoch,
        }
    });
    let mut texts = Vec::new();
    for (_, hash) in lost {
        texts::lost_read(g, *hash)?;
        let sealed = params![g.id.0.as_slice(), hash.0.as_slice()];
        let here = rows(
            g.tx,
            "SELECT msg_id FROM group_text WHERE conversation=?1 AND commit_hash=?2",
            sealed,
            |r| bytes(r, 0).map(MessageId),
        )?;
        for id in &here {
            texts::unseal(g, *id)?;
        }
        texts.extend(here);
    }
    Ok(texts)
}

/// Keeps no state further back than `KEEP_BACK` and no more than `KEEP_STATES`. The states before
/// the current one stay longest, as another branch may start there. A state goes before the ones
/// that follow it, or it would look like the end of its branch.
fn trim(g: &Group<'_>) -> R<()> {
    let states = held(g)?;
    let Some(current) = states.iter().find(|state| state.current) else {
        return Ok(());
    };
    let own: BTreeSet<_> = current.commits.iter().map(|(_, hash)| *hash).collect();
    let (old, near): (Vec<_>, Vec<_>) = states
        .iter()
        .partition(|state| state.epoch + KEEP_BACK < current.epoch);
    let excess = near.len().saturating_sub(KEEP_STATES);
    let others = near.into_iter().filter(|state| !own.contains(&state.hash));
    for state in old.into_iter().chain(others.take(excess)) {
        write(
            g.tx,
            "DELETE FROM group_state WHERE conversation=?1 AND hash=?2",
            params![g.id.0.as_slice(), state.hash.0.as_slice()],
        )?;
    }
    Ok(())
}
pub(super) fn prune(g: &Group<'_>, wall: u64) -> R<()> {
    write(
        g.tx,
        "DELETE FROM group_state WHERE conversation=?1 AND left_at_ms<?2",
        params![g.id.0.as_slice(), integer(wall.saturating_sub(KEEP_MS))?],
    )?;
    Ok(())
}

/// Makes one Commit of all the work there is (design 7.1).
pub(super) fn commit(
    g: &Group<'_>,
    why: CommitWhy,
    winner_here: bool,
    wall: u64,
) -> R<Option<MadeCommit>> {
    let removals_only = why == CommitWhy::Removals;
    let Some(state) = current(g)? else {
        return Ok(None);
    };
    if g.phase != GroupPhase::Member || !g.now.allows(g.me) {
        return Ok(None);
    }
    let seen = mls::seen(&open(g, &state)?, g.id)?;
    if !removals_only && unproven(g, &state, &seen.leaves) {
        return Ok(None);
    }
    let leaves: Vec<_> = seen
        .leaves
        .iter()
        .map(|leaf| (leaf.device, leaf.join_at))
        .collect();
    let here: Vec<_> = leaves.iter().map(|leaf| leaf.0).collect();
    let facts = g.with(&state.ids)?.ok_or_else(corrupt)?;
    loop {
        let mut asked = BTreeMap::new();
        if !removals_only {
            asked = entries::asking(g, &seen.leaves)?;
            grant(&mut asked, &leaves, winner_here);
        }
        let mut joins: BTreeMap<_, _> = asked
            .iter()
            .map(|(device, join)| (*device, join.join_at))
            .collect();
        let all = work(&g.now, g.me, &leaves, &joins);
        if all.add.is_empty() && all.remove.is_empty() && why != CommitWhy::Keys {
            return Ok(None);
        }

        // The Commit is judged by the changes it names, so the work is planned by them too.
        let mut new = facts.by_need(&state.ids, &here, &all.add);
        new.truncate(MAX_NAMED);
        let then = facts.pick(&[&state.ids[..], &new].concat());
        let then = then.map_err(|_| corrupt())?;
        // Without room for all, the ground of some may be among the others.
        let ids = then.reflectable();
        new.retain(|id| ids.binary_search(id).is_ok());
        new.sort();
        let new = (&new[..], &ids[..]);
        let then = then.roster();
        if !then.allows(g.me) {
            return Ok(None);
        }
        joins.retain(|device, _| all.add.contains(device));
        let work = work(&then, g.me, &leaves, &joins);
        let mut add = Vec::new();
        for device in &work.add {
            let join = asked.remove(device).ok_or_else(corrupt)?;
            add.push((*device, join.key_package));
        }
        let remove = |add: &[(DeviceId, Vec<u8>)]| {
            let replaced = |device: &&DeviceId| add.iter().any(|(added, _)| added == *device);
            let replaced = work.replace.iter().filter(replaced);
            work.remove
                .iter()
                .chain(replaced)
                .copied()
                .collect::<Vec<_>>()
        };
        if let Ok(built) = build(g, &state, &add, &remove(&add), new, wall)? {
            return store(g, &state, built, wall).map(Some);
        }

        // MLS refuses one of them, or they do not fit into a frame together. One that it refuses
        // alone has to ask again, and the others wait for the next Commit.
        let mut good = Vec::new();
        let mut forgot = false;
        for one in add {
            good.push(one);
            if build(g, &state, &good, &remove(&good), new, wall)?.is_err() {
                let one = &good.split_off(good.len() - 1);
                if let Err(Unfit::Refused) = build(g, &state, one, &remove(one), new, wall)? {
                    entries::forget_join(g, one[0].0)?;
                    forgot = true;
                }
            }
        }
        if good.is_empty() && !work.add.is_empty() && work.remove.is_empty() {
            if forgot {
                continue;
            }
            // One that only names changes brings the removal nearer that needs more of them.
            if all.remove.is_empty() {
                return Ok(None);
            }
        }
        return match build(g, &state, &good, &remove(&good), new, wall)? {
            Ok(built) => store(g, &state, built, wall).map(Some),
            Err(_) => Err(invalid()),
        };
    }
}

/// A Commit that is made but not stored.
struct Built {
    provider: MlsProvider,
    /// The state it leaves, as a snapshot.
    before: Vec<u8>,
    state: State,
    /// The Commit, then its Welcome and `Reflected` when it adds a device.
    entries: Vec<Vec<u8>>,
    /// Whom it adds, also in place of an older leaf.
    adds: Vec<DeviceId>,
    leaves: Leaves,
}
enum Unfit {
    Refused,
    /// An entry would not fit into a frame.
    TooLarge,
}
/// The Commit names `new`, and the state after it reflects `ids`.
fn build(
    g: &Group<'_>,
    parent: &State,
    add: &[(DeviceId, Vec<u8>)],
    remove: &[DeviceId],
    (new, ids): (&[ChangeId], &[ChangeId]),
    wall: u64,
) -> R<Result<Built, Unfit>> {
    let provider = open(g, parent)?;
    let before = provider.storage().snapshot()?;
    let (signer, _) = signer_of(g.local);
    let packages: Vec<_> = add.iter().map(|(_, bytes)| bytes.clone()).collect();
    let place = entries::newest_lamport(g.tx, g.id)?;
    let made = match mls::commit(&provider, &signer, g.id, &packages, remove, ids, place) {
        Ok(made) => made,
        Err(error) if error.detail == TOO_LARGE => return Ok(Err(Unfit::TooLarge)),
        Err(_) => return Ok(Err(Unfit::Refused)),
    };
    let hash = CommitHash(Sha256::digest(&made.commit).into());
    let state = State {
        hash,
        parent: Some(parent.hash),
        epoch: made.epoch,
        commits: commits_after(parent, made.epoch, hash),
        ids: ids.to_vec(),
        current: true,
        unproven: true,
        keys_at: wall,
    };
    let mut entries = vec![Entry::Commit {
        parent: parent.hash,
        commit: made.commit,
        ids: new.to_vec(),
    }];
    if let Some(welcome) = made.welcome {
        entries.push(Entry::Welcome {
            commits: state.commits.clone(),
            welcome,
        });
        entries.extend(Entry::reflected(hash, &state.ids)?);
    }
    let entries: Vec<_> = entries.iter().map(Entry::encode).collect();
    if entries.iter().any(|entry| entry.len() > MAX_ENTRY) {
        return Ok(Err(Unfit::TooLarge));
    }
    let came = add.iter().map(|(device, _)| *device);
    let went = remove.iter().copied();
    let leaves = (
        came.clone()
            .filter(|device| !remove.contains(device))
            .collect(),
        went.filter(|gone| came.clone().all(|device| device != *gone))
            .collect(),
    );
    Ok(Ok(Built {
        provider,
        before,
        state,
        entries,
        adds: came.collect(),
        leaves,
    }))
}
/// Moves to the state of a Commit. The Commit, its Welcome and what the state reflects are stored
/// together, so any member can pass them on.
fn store(g: &Group<'_>, parent: &State, built: Built, wall: u64) -> R<MadeCommit> {
    let (hash, epoch) = (built.state.hash, built.state.epoch);
    leave(g, parent, &built.before, wall)?;
    put(g, &built.state, None, wall)?;
    g.flush(&built.provider)?;
    at(g, hash, epoch)?;
    let entries = built
        .entries
        .iter()
        .map(|entry| entries::keep(g, entry, entries::DONE, Some(g.me), wall))
        .collect::<R<Vec<_>>>()?;
    entries::followed(g, hash, &built.leaves, entries.first().copied())?;
    // What the new ones have to know comes first. Nobody else needs the Welcome.
    let queues = queue::with_queue(g)?;
    let mut new = queues.clone();
    new.retain(|device| built.adds.contains(device));
    queue::add_reflected(g, &built.state.ids, &new, wall)?;
    queue::add(g, &entries[..1], &queues, wall)?;
    queue::add(g, &entries[1..], &new, wall)?;
    trim(g)?;
    Ok(MadeCommit {
        commit: hash,
        epoch,
        entries,
    })
}

/// Also a Commit that is not valid, as a rogue may name anything.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(super) fn make(
    g: &Group<'_>,
    add: &[(DeviceId, Vec<u8>)],
    remove: &[DeviceId],
    new: &[ChangeId],
    wall: u64,
) -> R<MadeCommit> {
    let parent = current(g)?.ok_or_else(corrupt)?;
    let mut all = [&parent.ids, new].concat();
    all.sort();
    let facts = g.with(&all)?;
    let ids = facts.and_then(|facts| valid::reflected(&facts, &parent.ids, new));
    let ids = ids.unwrap_or(all);
    let built = build(g, &parent, add, remove, (new, &ids), wall)?.map_err(|_| invalid())?;
    store(g, &parent, built, wall)
}

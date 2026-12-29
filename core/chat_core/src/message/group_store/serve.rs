//! What another device may have of the group, and what this one says about itself.
use super::super::store::{bytes, integer, uint};
use super::entries::{
    APP, COMMIT, DROPPED, FACT, JOIN, REFLECTED, WAITING, asking, device, handed, leaves,
    own_request,
};
use super::states::{self, hash_or_null};
use super::*;
use crate::group::MAX_PAGE;
use crate::group::wire::{Entry, one_frame};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::ops::RangeInclusive;

/// How a device stands to the group, as far as this device knows.
enum Standing {
    /// Also someone who left when this device did not follow, so it cannot tell by which Commit.
    Stranger,
    /// A member's device that no Commit on this branch gave a leaf yet.
    Waiting,
    /// It has a leaf since the state of epoch `from`.
    Leaf { from: u64 },
    /// The same, but it is no longer allowed. The others may have a Commit already that took the
    /// leaf, so only what is part of the current state, of epoch `until`, is surely from before that.
    Leaving { from: u64, until: u64 },
    /// The Commit `by`, to the epoch `until`, took its leaf. These `later` ones came after it, `None`
    /// if this device did not follow each of them.
    Gone {
        from: u64,
        until: u64,
        by: CommitHash,
        later: Option<Vec<CommitHash>>,
    },
}
/// A Commit of the log: its hash and parent, its epoch, whose leaves it added and removed as far as that
/// is known, and whether this device has its state.
type Logged = (
    (Option<CommitHash>, Option<CommitHash>),
    u64,
    (Option<Vec<u8>>, Option<Vec<u8>>),
    bool,
);
/// What a `Standing` is judged by, read once for any number of devices.
struct Branch {
    /// The epoch and the hash of the current state.
    state: Option<(u64, CommitHash)>,
    leaves: Vec<Leaf>,
    log: Vec<Logged>,
}
impl Branch {
    fn read(g: &Group<'_>) -> R<Self> {
        let state = states::current(g)?.map(|state| (state.epoch, state.hash));
        let log = rows(
            g.tx,
            "SELECT commit_hash,parent,epoch,came,went,state=1 FROM group_entry WHERE conversation=?1 AND kind=3 AND state IN (1,2) ORDER BY epoch DESC",
            params![g.id.0.as_slice()],
            |r| {
                Ok((
                    (hash_or_null(r, 0)?, hash_or_null(r, 1)?),
                    uint(r, 2)?,
                    (r.get(3)?, r.get(4)?),
                    r.get(5)?,
                ))
            },
        )?;
        Ok(Self {
            state,
            leaves: leaves(g)?,
            log,
        })
    }
}
fn standing(g: &Group<'_>, device: DeviceId) -> R<Standing> {
    Ok(stands(g, &Branch::read(g)?, device))
}
/// The first epoch whose entries every device of somebody else with a leaf can open.
pub(super) fn all_in_since(g: &Group<'_>) -> R<u64> {
    let on = Branch::read(g)?;
    let others = on.leaves.iter().map(|leaf| leaf.device);
    let since = others
        .filter(|device| device.peer != g.me.peer)
        .map(|device| match stands(g, &on, device) {
            Standing::Leaf { from } => from,
            _ => 0,
        });
    Ok(since.max().unwrap_or(0))
}
fn stands(g: &Group<'_>, on: &Branch, device: DeviceId) -> Standing {
    let allowed = g.now.allows(device);
    let Some((epoch, tip)) = on.state else {
        return if allowed {
            Standing::Waiting
        } else {
            Standing::Stranger
        };
    };
    let has_leaf = on.leaves.iter().any(|leaf| leaf.device == device);
    let id = [device.installation.0, device.peer.0].concat();
    let has = |devices: &Option<Vec<u8>>| {
        let devices = devices.as_ref();
        devices.is_some_and(|all| all.chunks(64).any(|one| one == id))
    };
    // The way back ends at the first state, where everything here is from the device's time, or where
    // a Commit is not here. What is older than that may be from before its time.
    let (mut at, mut from, mut until) = (epoch, epoch, None);
    // Of several entries of one Commit each may lack what the others know, so all of them count.
    let mut branch = BTreeSet::from([Some(tip)]);
    let mut later = BTreeMap::new();
    let current = epoch;
    for &((commit, parent), epoch, (ref came, ref went), done) in &on.log {
        let (leaves_known, followed) = (came.is_some(), went.is_some());
        let (came, went) = (has(came), has(went));
        if epoch + 1 < at {
            break;
        }
        if !branch.contains(&commit) {
            continue;
        }
        // A device whose leaf is not from this Commit had it in the state before.
        (at, from) = (
            epoch,
            from.min(epoch.saturating_sub(u64::from(leaves_known))),
        );
        if done && parent == Some(CommitHash(g.id.0)) {
            from = 0;
        }
        if done {
            branch.insert(parent);
        }
        if !has_leaf && until.is_none() {
            until = commit.filter(|_| went).map(|by| (epoch, by));
            if let Some(commit) = commit {
                *later.entry(commit).or_insert(false) |= followed;
            }
        } else if came {
            from = epoch;
            break;
        }
    }
    match (has_leaf, until) {
        (true, _) if allowed => Standing::Leaf { from },
        (true, _) => Standing::Leaving {
            from,
            until: current,
        },
        (false, _) if allowed => Standing::Waiting,
        (false, Some((until, by))) => {
            later.remove(&by);
            let all = later.values().all(|followed| *followed);
            Standing::Gone {
                from,
                until,
                by,
                later: all.then(|| later.into_keys().collect()),
            }
        }
        (false, None) => Standing::Stranger,
    }
}

pub(super) fn may_give(g: &Group<'_>, from: DeviceId, kind: u8, entry: &Entry) -> R<bool> {
    if g.phase == GroupPhase::Left {
        return Ok(false);
    }
    if states::current(g)?.is_none() {
        // While it gets in, this device cannot tell who the members are. A change proves itself.
        return Ok(kind == FACT || from == g.me || g.now.allows(from));
    }
    Ok(match standing(g, from)? {
        // Whoever was in on another branch may have a `Leave` that nobody else has. Of anything more it
        // could sign without end, as each newer record of whoever was in counts.
        Standing::Stranger => match entry {
            Entry::Fact(Fact::Change(leave)) if leave.signer == from.peer => {
                g.everything()?.is_first_leave(leave)
            }
            _ => false,
        },
        // One that is on a branch that wins has what brings this device there.
        Standing::Waiting => matches!(kind, FACT | JOIN) || states::lost(g)?.is_some(),
        Standing::Leaf { .. } | Standing::Leaving { .. } => true,
        // It may have come back and left again, and this device has to hear of that stay before its end.
        // This is for as long as the log has the Commit that took it out.
        Standing::Gone { .. } => kind == FACT,
    })
}

/// The entries of those of these changes that are here, each after what it needs to count.
pub(super) fn bodies_of(g: &Group<'_>, ids: &[ChangeId]) -> R<Vec<(EntryHash, Vec<u8>)>> {
    let mut here = Vec::new();
    for id in ids {
        here.extend(g.has(*id)?.then_some(*id));
    }
    let facts = g.with(&here)?.and_then(|facts| facts.pick(&here).ok());
    let mut bodies = Vec::new();
    for id in facts.ok_or_else(corrupt)?.in_order() {
        let body = g.body(id)?.ok_or_else(corrupt)?;
        bodies.push((Entry::hash(&body), body));
    }
    Ok(bodies)
}
/// The changes, then for members (`leaves` are the current state's) the cards and joins, those by
/// hash. The changes come first because a device that is coming in knows from them whose cards
/// it can take. This names only what devices with the same state and changes agree on: the changes
/// that count and those the state reflects, cards of devices
/// that are in or ask, and joins that still ask. What else is here goes when each device prunes. A
/// device whose branch lost also names its own request, which the others on that branch may have
/// granted.
fn fact_entries(g: &Group<'_>, leaves: Option<&[Leaf]>) -> R<Vec<(EntryHash, Vec<u8>)>> {
    let by_hash = |bodies: Vec<Vec<u8>>| {
        let entries: BTreeMap<_, _> = bodies
            .into_iter()
            .map(|body| (Entry::hash(&body), body))
            .collect();
        entries.into_iter()
    };
    let mut ids = g.facts.counting();
    ids.extend(states::current(g)?.map_or(Vec::new(), |state| state.ids));
    let mut entries = bodies_of(g, &Vec::from_iter(ids))?;
    if let Some(leaves) = leaves {
        let mut asking = asking(g, leaves)?;
        if states::lost(g)?.is_some() {
            asking.extend(own_request(g)?.map(|join| (g.me, join)));
        }
        let mut cards = rows(
            g.tx,
            "SELECT peer,installation,body FROM group_card WHERE conversation=?1",
            params![g.id.0.as_slice()],
            |r| Ok((device(r)?, r.get(2)?)),
        )?;
        cards.retain(|(device, _)| {
            g.now.allows(*device)
                && (asking.contains_key(device) || leaves.iter().any(|leaf| leaf.device == *device))
        });
        let joins = asking.into_values().map(|join| Entry::Join(join).encode());
        entries.extend(by_hash(
            cards.into_iter().map(|card| card.1).chain(joins).collect(),
        ));
    }
    Ok(entries)
}
/// The changes that someone who is out may still have: what ended its time, and what is surely from
/// before that. No title is among them.
fn facts_until(
    g: &Group<'_>,
    standing: &Standing,
    device: DeviceId,
) -> R<Vec<(EntryHash, Vec<u8>)>> {
    let mut ids: BTreeSet<ChangeId> = match standing {
        Standing::Leaving { .. } => states::current(g)?.map_or(Vec::new(), |state| state.ids),
        Standing::Gone { by, later, .. } => reflected_by(g, *by, later.as_deref())?,
        _ => Vec::new(),
    }
    .into_iter()
    .collect();
    // The `Accept` of whoever came by somebody who was removed does not count any more.
    ids.extend(g.everything()?.ends(device));
    bodies_of(g, &Vec::from_iter(ids))
}
/// What the state after a Commit on this branch reflects. When it is gone, that is what the current
/// one reflects without what the `later` Commits name, as far as this device followed them: nothing
/// signs the ids of an entry, and only then were they checked.
fn reflected_by(
    g: &Group<'_>,
    commit: CommitHash,
    later: Option<&[CommitHash]>,
) -> R<Vec<ChangeId>> {
    let states = states::held(g)?;
    if let Some(state) = states.iter().find(|state| state.hash == commit) {
        return Ok(state.ids.clone());
    }
    let current = states.into_iter().find(|state| state.current);
    let (Some(current), Some(later)) = (current, later) else {
        return Ok(Vec::new());
    };
    let mut ids: BTreeSet<_> = current.ids.into_iter().collect();
    for commit in later {
        let followed = rows(
            g.tx,
            "SELECT body FROM group_entry WHERE conversation=?1 AND commit_hash=?2 AND kind=3 AND went IS NOT NULL",
            params![g.id.0.as_slice(), commit.0.as_slice()],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        for body in followed {
            if let Entry::Commit { ids: named, .. } = Entry::decode(g.id, &body)? {
                ids.retain(|id| !named.contains(id));
            }
        }
    }
    Ok(ids.into_iter().collect())
}
fn facts_for(g: &Group<'_>, standing: &Standing, to: DeviceId) -> R<Vec<(EntryHash, Vec<u8>)>> {
    let mut facts = match standing {
        _ if g.phase == GroupPhase::Left => Ok(Vec::new()),
        Standing::Leaf { .. } => fact_entries(g, Some(&leaves(g)?)),
        Standing::Leaving { .. } | Standing::Gone { .. } | Standing::Stranger => {
            facts_until(g, standing, to)
        }
        Standing::Waiting => {
            let mut facts = fact_entries(g, None)?;
            // A device that is coming in itself also gives what it asks with.
            if (states::current(g)?.is_none() || states::lost(g)?.is_some())
                && let Some(join) = own_request(g)?
            {
                let body = Entry::Join(join).encode();
                facts.push((Entry::hash(&body), body));
            }
            Ok(facts)
        }
    }?;
    if g.phase == GroupPhase::Leaving
        && matches!(standing, Standing::Leaf { .. } | Standing::Waiting)
    {
        facts.extend(leave::unheard(g)?);
    }
    Ok(facts)
}
/// The epochs whose entries of this kind a device gets.
fn epochs(g: &Group<'_>, standing: &Standing, kind: u8) -> Option<RangeInclusive<u64>> {
    // The last epoch whose Commit it gets, and the last one whose other entries it gets.
    let (from, commits, others) = match *standing {
        _ if g.phase == GroupPhase::Left => return None,
        Standing::Stranger | Standing::Waiting => return None,
        Standing::Leaf { from } => (from, u64::MAX, u64::MAX),
        Standing::Leaving { from, until } => (from, until, until),
        Standing::Gone { from, until, .. } => (from, until, until.saturating_sub(1)),
    };
    let until = if kind == COMMIT { commits } else { others };
    (APP..=REFLECTED).contains(&kind).then_some(from..=until)
}
/// The epochs whose texts a device gets. As `visible`, for a query over the whole log.
pub(in crate::message) fn text_epochs(
    g: &Group<'_>,
    device: DeviceId,
) -> R<Option<RangeInclusive<u64>>> {
    Ok(epochs(g, &standing(g, device)?, APP))
}
/// Whether a device gets an entry of the log. It never gets one that was dropped.
fn visible(g: &Group<'_>, standing: &Standing, kind: u8, epoch: Option<u64>, state: u8) -> bool {
    let epochs = epochs(g, standing, kind);
    let its = epoch.is_some_and(|epoch| epochs.is_some_and(|epochs| epochs.contains(&epoch)));
    its && state != DROPPED
}
/// A `Reflected` has the epoch of its Commit.
const EPOCH: &str = "coalesce(e.epoch,(SELECT c.epoch FROM group_entry c WHERE c.conversation=e.conversation AND c.commit_hash=e.commit_hash AND c.kind=3 LIMIT 1))";
fn epoch(row: &rusqlite::Row<'_>, n: usize) -> rusqlite::Result<Option<u64>> {
    Ok(row.get::<_, Option<i64>>(n)?.map(|epoch| epoch as u64))
}

/// The changes that the Commits since `epoch` name, for a device that may have those Commits. The ones
/// that count no more are not among `facts_for` it, but it cannot follow a Commit without them. Only of a
/// Commit that this device followed the ids are true: any member can name what it likes in an entry that
/// waits.
fn named_since(g: &Group<'_>, standing: &Standing, epoch: u64) -> R<Vec<(EntryHash, Vec<u8>)>> {
    let Standing::Leaf { from } = *standing else {
        return Ok(Vec::new());
    };
    let commits = rows(
        g.tx,
        "SELECT body FROM group_entry WHERE conversation=?1 AND kind=3 AND went IS NOT NULL AND epoch>=?2",
        params![g.id.0.as_slice(), integer(epoch.max(from))?],
        |r| r.get::<_, Vec<u8>>(0),
    )?;
    let mut named = BTreeSet::new();
    for commit in commits {
        if let Entry::Commit { ids, .. } = Entry::decode(g.id, &commit)? {
            named.extend(ids);
        }
    }
    bodies_of(g, &Vec::from_iter(named))
}

pub(super) fn facts(g: &Group<'_>, to: DeviceId, skip: u32, epoch: u64) -> R<GroupDbReply> {
    let standing = standing(g, to)?;
    let mut all = facts_for(g, &standing, to)?;
    let given: BTreeSet<_> = all.iter().map(|entry| entry.0).collect();
    let mut named = named_since(g, &standing, epoch)?;
    named.retain(|entry| !given.contains(&entry.0));
    all.extend(named);
    let more = all.len() > skip as usize + MAX_PAGE;
    let page = all.into_iter().skip(skip as usize).take(MAX_PAGE);
    Ok(GroupDbReply::Facts {
        hashes: page.map(|entry| entry.0).collect(),
        more,
    })
}
pub(super) fn heads(g: &Group<'_>, to: DeviceId, after: u64) -> R<GroupDbReply> {
    let standing = standing(g, to)?;
    let log = rows(
        g.tx,
        &format!(
            "SELECT seq,hash,kind,{EPOCH},state FROM group_entry e WHERE conversation=?1 AND seq>?2 ORDER BY seq"
        ),
        params![g.id.0.as_slice(), integer(after)?],
        |r| {
            Ok((
                uint(r, 0)?,
                EntryHash(bytes(r, 1)?),
                r.get(2)?,
                epoch(r, 3)?,
                r.get(4)?,
            ))
        },
    )?;
    let mut heads: Vec<_> = log
        .into_iter()
        .filter(|(.., kind, epoch, state)| visible(g, &standing, *kind, *epoch, *state))
        .map(|(seq, hash, ..)| (seq, hash))
        .take(MAX_PAGE + 1)
        .collect();
    let more = heads.len() > MAX_PAGE;
    heads.truncate(MAX_PAGE);
    let next = heads.last().map_or(after, |head| head.0);
    Ok(GroupDbReply::Heads { heads, next, more })
}
pub(super) fn bodies(g: &Group<'_>, to: DeviceId, hashes: &[EntryHash]) -> R<Vec<Vec<u8>>> {
    let standing = standing(g, to)?;
    let mut facts: BTreeMap<_, _> = facts_for(g, &standing, to)?.into_iter().collect();
    let mut named: Option<BTreeMap<_, _>> = None;
    let mut found = Vec::new();
    for hash in hashes.iter().take(MAX_PAGE) {
        if let Some(body) = facts.remove(hash) {
            found.push(body);
            continue;
        }
        let entry = one(
            g.tx,
            &format!(
                "SELECT kind,{EPOCH},state,body FROM group_entry e WHERE conversation=?1 AND hash=?2"
            ),
            params![g.id.0.as_slice(), hash.0.as_slice()],
            |r| Ok((r.get(0)?, epoch(r, 1)?, r.get(2)?, r.get(3)?)),
        )?;
        if let Some((kind, epoch, state, body)) = entry
            && visible(g, &standing, kind, epoch, state)
        {
            found.push(body);
            continue;
        }
        if named.is_none() {
            named = Some(named_since(g, &standing, 0)?.into_iter().collect());
        }
        found.extend(named.as_mut().and_then(|named| named.remove(hash)));
    }
    Ok(one_frame(found))
}

/// What there is of an entry for a device.
pub(super) enum Give {
    Body(Vec<u8>),
    /// It waits here for something else. Whose it is shows then.
    Later,
    /// It is not here any more, or not for that device.
    Never,
}
/// The entries as many devices may have them, one by one.
pub(super) struct Shelf<'a> {
    g: &'a Group<'a>,
    branch: Branch,
    standings: BTreeMap<DeviceId, Standing>,
    /// `facts_for` a device with a leaf, and one without.
    facts: [Option<BTreeMap<EntryHash, Vec<u8>>>; 2],
}
impl<'a> Shelf<'a> {
    pub fn new(g: &'a Group<'a>) -> R<Self> {
        Ok(Self {
            g,
            branch: Branch::read(g)?,
            standings: BTreeMap::new(),
            facts: [None, None],
        })
    }
    /// What `bodies` would give to a member's device.
    pub fn give(&mut self, to: DeviceId, hash: EntryHash) -> R<Give> {
        let (g, branch) = (self.g, &self.branch);
        let standing = self.standings.entry(to);
        let standing = &*standing.or_insert_with(|| stands(g, branch, to));
        let which = match standing {
            Standing::Leaf { .. } => 0,
            Standing::Waiting => 1,
            _ => return Ok(Give::Never),
        };
        let facts = match &mut self.facts[which] {
            Some(facts) => facts,
            none => none.insert(facts_for(g, standing, to)?.into_iter().collect()),
        };
        if let Some(body) = facts.get(&hash) {
            return Ok(Give::Body(body.clone()));
        }
        let entry = one(
            g.tx,
            &format!(
                "SELECT kind,{EPOCH},state,body FROM group_entry e WHERE conversation=?1 AND hash=?2"
            ),
            params![g.id.0.as_slice(), hash.0.as_slice()],
            |r| Ok((r.get(0)?, epoch(r, 1)?, r.get(2)?, r.get(3)?)),
        )?;
        Ok(match entry {
            Some((kind, epoch, state, body)) if visible(g, standing, kind, epoch, state) => {
                Give::Body(body)
            }
            Some((.., WAITING, _)) => Give::Later,
            _ => Give::Never,
        })
    }
}

/// For each device the entries it may have, as `bodies` would give them.
pub(in crate::message) fn shown(
    g: &Group<'_>,
    hashes: &[EntryHash],
    to: &[DeviceId],
) -> R<Vec<Vec<EntryHash>>> {
    let mut logged = Vec::new();
    for hash in hashes {
        logged.push(one(
            g.tx,
            &format!(
                "SELECT kind,{EPOCH},state FROM group_entry e WHERE conversation=?1 AND hash=?2"
            ),
            params![g.id.0.as_slice(), hash.0.as_slice()],
            |r| Ok((r.get(0)?, epoch(r, 1)?, r.get(2)?)),
        )?);
    }
    let mut shown = Vec::new();
    for device in to {
        let standing = standing(g, *device)?;
        let facts: BTreeSet<_> = facts_for(g, &standing, *device)?
            .into_iter()
            .map(|entry| entry.0)
            .collect();
        let given = hashes.iter().zip(&logged).filter(|(hash, logged)| {
            facts.contains(hash)
                || logged
                    .is_some_and(|(kind, epoch, state)| visible(g, &standing, kind, epoch, state))
        });
        shown.push(given.map(|(hash, _)| *hash).collect());
    }
    Ok(shown)
}
/// `by` has all it may have up to `after`. Only this device's own texts and its last Commit wait for
/// somebody to have them.
pub(super) fn fetched(g: &Group<'_>, by: DeviceId, after: u64, met: Met) -> R<Vec<MessageKey>> {
    queue::given_up_to(g, after, by)?;
    let unproven = states::current(g)?.filter(|state| state.unproven);
    let hashes = rows(
        g.tx,
        "SELECT t.hash FROM group_text t JOIN message m USING(conversation,msg_id) JOIN group_entry e ON e.conversation=t.conversation AND e.hash=t.hash WHERE t.conversation=?1 AND m.outgoing=1 AND NOT(t.sealed=2 AND m.outcome=1) AND e.seq<=?2 UNION SELECT hash FROM group_entry WHERE conversation=?1 AND kind=3 AND commit_hash=?3 AND seq<=?2",
        params![
            g.id.0.as_slice(),
            integer(after)?,
            unproven.as_ref().map(|state| state.hash.0.as_slice())
        ],
        |r| bytes(r, 0).map(EntryHash),
    )?;
    if hashes.is_empty() {
        return Ok(Vec::new());
    }
    let given = shown(g, &hashes, &[by])?.remove(0);
    handed(g, &given, by, met)
}
/// The groups this device is in, comes into or leaves, and those that it left and still has a word
/// about for the person's other devices.
pub(super) fn list(c: &Connection) -> R<(Vec<GroupId>, Vec<GroupId>)> {
    let list = |which| {
        rows(
            c,
            &format!("SELECT conversation FROM group_chat g WHERE {which} ORDER BY conversation"),
            [],
            |r| bytes(r, 0).map(ConversationId),
        )
    };
    let over =
        "phase=2 AND EXISTS(SELECT 1 FROM group_change c WHERE c.conversation=g.conversation)";
    Ok((list("phase<2")?, list(over)?))
}

pub(super) fn status(g: &Group<'_>) -> R<GroupStatus> {
    let state = states::current(g)?;
    let leaves = leaves(g)?;
    let hashes: BTreeSet<_> = fact_entries(g, Some(&leaves))?
        .into_iter()
        .map(|entry| entry.0)
        .collect();
    let mut facts = Sha256::new();
    for hash in hashes {
        facts.update(hash.0);
    }
    let named = leave::named(g);
    let named = (!named.is_empty()).then(|| {
        let mut hash = Sha256::new();
        for named in named {
            hash.update([named.phase]);
            hash.update(Sha256::digest(&named.accept));
        }
        hash.finalize().into()
    });
    // Whoever is leaving asks for no texts.
    let reads = g.phase != GroupPhase::Leaving;
    let lost = states::lost(g)?.is_some();
    let mut listings = g.facts.listings();
    listings.retain(|person, _| g.now.people.contains_key(person));
    let revokes = listings.values().flat_map(|listing| &listing.revokes);
    Ok(GroupStatus {
        named,
        tip: Tip {
            commits: state
                .as_ref()
                .map(|state| state.commits.clone())
                .unwrap_or_default(),
            leaves: leaves.iter().map(|leaf| leaf.device).collect(),
        },
        joins: asking(g, &leaves)?
            .into_iter()
            .map(|(device, join)| (device, join.join_at))
            .collect(),
        roster: g.now.clone(),
        phase: g.phase,
        state: state.is_some(),
        waiting: texts::waiting(g, &leaves)?,
        lost,
        missed: if reads { missed::newest(g)? } else { 0 },
        untold: reads && missed::untold(g)?.is_some(),
        back_at_ms: missed::back_at(g)?,
        unproven: state
            .as_ref()
            .is_some_and(|state| states::unproven(g, state, &leaves)),
        keys_at_ms: state.map_or(0, |state| state.keys_at),
        leaves,
        waits: one(
            g.tx,
            "SELECT max(seq) FROM group_entry WHERE conversation=?1 AND state=0 AND kind IN (3,4)",
            params![g.id.0.as_slice()],
            |r| Ok(r.get::<_, Option<i64>>(0)?.map_or(0, i64::unsigned_abs)),
        )?
        .unwrap_or(0),
        facts: facts.finalize().into(),
        seen: super::entries::seen(g)?,
        records: listings
            .values()
            .filter_map(|listing| listing.record.cloned())
            .collect(),
        revokes: revokes.map(|revoke| (*revoke).clone()).collect(),
    })
}

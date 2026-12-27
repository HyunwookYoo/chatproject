#![cfg(all(feature = "test-hooks", debug_assertions))]
//! Do devices that follow the fixed rules end in one state (M9 design, section 14)? Each run is 14
//! days of phones and PCs that go on and off line and pass on what they know. Who wins, what is
//! left to commit and whose turn it is come from the real functions. There is no MLS, no database
//! and no network here, and membership is a cheap stand-in for the real roster rules: everyone
//! invited is in until the owner removes them, for good, and with them whom they invited and the
//! removal does not keep. A device forgets what does not count (design 6.2), so it may not be able to
//! follow an old Commit any more. Only the devices of the person with the lost phone come from the
//! real rule.
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use chat_core::account::{InstallationId, PeerId};
use chat_core::group_fixture::{
    CommitHash, DeviceId, MAX_PEOPLE, Person, Roster, TIP_COMMITS, Tip, Work, compare, ends, grant,
    turn_wait_ms, work,
};
use chat_core::storage_fixture::{TestChange, TestPerson, devices_by};

const SECOND: u64 = 1_000;
const HOUR: u64 = 3_600 * SECOND;
const DAY: u64 = 24 * HOUR;
/// Changes stop after ten days and the last four let the devices settle.
const CHANGES_END: u64 = 10 * DAY;
const END: u64 = 14 * DAY;
/// States a device keeps behind its own (design 7.4).
const STATES_BACK: u64 = 5;
/// The changes that a device keeps although they do not count and nothing names them.
const GROUNDLESS: usize = 16;
/// The number of the first state.
const ROOT: usize = 0;
/// The device that is removed and does not accept it. It has the smallest id.
const ATTACKER: usize = 0;
const ATTACKS: usize = 30;
/// The lost phone, and the PC of the same person, who has no other device.
const PHONE: usize = 1;
const PC: usize = 2;

/// splitmix64 (as `tests/mls_resilience.rs`).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn between(&mut self, low: u64, high: u64) -> u64 {
        low + self.next() % (high - low + 1)
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[(self.next() % items.len() as u64) as usize]
    }
    /// An exponentially distributed time.
    fn around(&mut self, mean: u64) -> u64 {
        let unit = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        (-(1.0 - unit).ln() * mean as f64) as u64
    }
}

/// A set of item numbers.
#[derive(Clone, Copy, PartialEq)]
struct Set([u64; 64]);
impl Default for Set {
    fn default() -> Self {
        Self([0; 64])
    }
}
impl Set {
    fn of(items: &[usize]) -> Self {
        let mut set = Self::default();
        items.iter().for_each(|item| set.insert(*item));
        set
    }
    fn insert(&mut self, item: usize) {
        self.0[item / 64] |= 1 << (item % 64);
    }
    fn has(&self, item: usize) -> bool {
        self.0[item / 64] >> (item % 64) & 1 == 1
    }
    fn add(&mut self, other: &Self) {
        self.0.iter_mut().zip(&other.0).for_each(|(a, b)| *a |= b);
    }
    fn without(&self, other: &Self) -> Self {
        Self(std::array::from_fn(|i| self.0[i] & !other.0[i]))
    }
    fn keep(&mut self, keep: impl Fn(usize) -> bool) {
        for item in self.iter().collect::<Vec<_>>() {
            if !keep(item) {
                self.0[item / 64] &= !(1 << (item % 64));
            }
        }
    }
    fn is_empty(&self) -> bool {
        self.0 == [0; 64]
    }
    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(i, word)| {
            let mut word = *word;
            std::iter::from_fn(move || {
                let bit = (word != 0).then(|| word.trailing_zeros() as usize)?;
                word &= word - 1;
                Some(i * 64 + bit)
            })
        })
    }
}

/// What the devices pass on to each other. An item's number is its place in `Sim::items`, so a
/// Commit has a larger number than its parent.
// Memory does not matter in this test, and a Box would only add code.
#[allow(clippy::large_enum_variant)]
enum Item {
    /// The people of the first state, who are never invited.
    First(Vec<DeviceId>),
    /// The second person came by an invite of the first.
    Accept(PeerId, PeerId),
    /// The devices of a person. Of several the one with the largest number counts.
    Record(PeerId, Vec<DeviceId>),
    /// The person, and those of its guests' `Accept`s that stay.
    Remove(PeerId, Set),
    /// A change that never counts, like the `Leave` of a stay that nobody has.
    Junk,
    /// An account record or a revoke of the person with the lost phone.
    Signed(TestChange),
    Join(DeviceId, u64),
    Commit(Commit),
}

struct Commit {
    parent: usize,
    /// The changes this state reflects, and those the Commit names.
    changes: Set,
    named: Set,
    leaves: BTreeMap<DeviceId, u64>,
    tip: Tip,
}
impl Commit {
    fn epoch(&self) -> u64 {
        self.tip.commits.last().unwrap().0
    }
    fn hash(&self) -> CommitHash {
        self.tip.commits.last().unwrap().1
    }
}

// As for `Item`. A Box would also cost an allocation for each `Receive`.
#[allow(clippy::large_enum_variant)]
enum Event {
    Flip(usize),
    /// The first finds the second on line.
    See(usize, usize),
    /// The first notices that the second is gone.
    Gone(usize, usize),
    Receive {
        to: usize,
        from: usize,
        items: Set,
    },
    Settle(usize),
    Commit(usize),
    Change,
    Heal,
    RemoveAttacker,
    Attack,
    /// The attacker signs what costs the others most.
    Flood,
    /// The PC revokes the lost phone.
    RevokePhone,
    /// The phone found no record of its account, and signs its old list again.
    OldList,
}

struct Device {
    id: DeviceId,
    pc: bool,
    commits: bool,
    on: bool,
    /// Whom this device believes to be on line.
    sees: BTreeSet<usize>,
    known: Set,
    /// The known Commits that this device could follow, or that let it in.
    usable: Set,
    /// The changes that its state reflects or that a Commit names which it knows. They stay.
    named: Set,
    /// Those that count, as far as this device knows.
    counts: Set,
    roster: Roster,
    joins: BTreeMap<DeviceId, u64>,
    head: usize,
    /// The Commit whose Welcome let this device in. It has no state before that.
    entered: usize,
    /// Its own Commit that nobody has confirmed.
    unproven: Option<usize>,
    /// What is left to commit in `head`, and what this device knew when it worked that out.
    plan: Work,
    planned: (usize, Set),
    /// Since when a branch wins that this device cannot follow.
    lost_since: Option<u64>,
    rejoins: Vec<u64>,
}

/// The devices of the person with the lost phone, and the `Item::Signed` that count.
type SignedDevices = (BTreeSet<InstallationId>, Vec<usize>);

struct Sim {
    rng: Rng,
    now: u64,
    events: BTreeMap<(u64, usize), Event>,
    scheduled: usize,
    /// Pairs that reach each other. Until the halves heal, only devices of one half do.
    reach: Vec<Vec<bool>>,
    split: bool,
    items: Vec<Item>,
    devices: Vec<Device>,
    guests: u8,
    attacker_out: bool,
    attacks: usize,
    evil: Option<usize>,
    /// The person with the lost phone, in the scene that has one.
    owner: Option<TestPerson>,
    /// The devices of that person by the known `Item::Signed`, and which of those count.
    signed: RefCell<BTreeMap<Vec<usize>, SignedDevices>>,
    old_lists: usize,
    made_up: u16,
    /// Moves from a state without the attacker back to one with it, by a device that knows of the
    /// removal.
    let_back: usize,
    /// When each change was made, until a Commit reflects it.
    pending: BTreeMap<usize, u64>,
    waits: Vec<u64>,
}

fn device_id(person: u8, device: u8) -> DeviceId {
    DeviceId {
        installation: InstallationId([device; 32]),
        peer: PeerId([person; 32]),
    }
}

impl Sim {
    fn new(seed: u64, scenario: &Scenario) -> Self {
        let &Scenario {
            devices: count,
            reach_percent,
            split_days,
            lost_phone,
            ..
        } = scenario;
        let mut rng = Rng(seed);
        let mut reach = vec![vec![false; count]; count];
        for (a, b) in (0..count).flat_map(|a| (0..a).map(move |b| (a, b))) {
            let ok = rng.chance(reach_percent);
            (reach[a][b], reach[b][a]) = (ok, ok);
        }
        // The attacker is a person of its own.
        let person = |i: usize| match i {
            ATTACKER => 0,
            PHONE | PC if lost_phone => 50,
            _ => 1 + (i % (count / 6)) as u8,
        };
        let ids: Vec<_> = (0..count).map(|i| device_id(person(i), i as u8)).collect();
        let root = Commit {
            parent: ROOT,
            changes: Set::of(&[1]),
            named: Set::default(),
            leaves: ids.iter().map(|id| (*id, 0)).collect(),
            tip: Tip {
                commits: vec![(0, CommitHash([0; 32]))],
                leaves: ids.clone(),
            },
        };
        let mut sim = Self {
            now: 0,
            events: BTreeMap::new(),
            scheduled: 0,
            reach,
            split: split_days > 0,
            items: vec![Item::Commit(root), Item::First(ids.clone())],
            devices: Vec::new(),
            guests: 0,
            attacker_out: false,
            attacks: 0,
            evil: None,
            owner: lost_phone.then(|| TestPerson::new(50)),
            signed: RefCell::default(),
            old_lists: 0,
            made_up: 0,
            let_back: 0,
            pending: BTreeMap::new(),
            waits: Vec::new(),
            rng,
        };
        for id in ids {
            let pc = sim.rng.chance(30);
            let on = sim.rng.chance(if pc { 25 } else { 8 });
            sim.devices.push(Device {
                id,
                pc,
                commits: !sim.rng.chance(30),
                on,
                sees: BTreeSet::new(),
                known: Set::default(),
                usable: Set::of(&[ROOT]),
                named: Set::default(),
                counts: Set::default(),
                roster: Roster::default(),
                joins: BTreeMap::new(),
                head: ROOT,
                entered: ROOT,
                unproven: None,
                plan: Work::default(),
                planned: (ROOT, Set::default()),
                lost_since: None,
                rejoins: Vec::new(),
            });
        }
        for i in 0..count {
            sim.learn(i, &Set::of(&[0, 1]));
            let time = sim.time_until_flip(i);
            sim.after(time, Event::Flip(i));
        }
        for i in 0..count {
            sim.devices[i].sees = sim.peers(i).into_iter().collect();
        }
        if split_days > 0 {
            sim.after(split_days * DAY, Event::Heal);
        }
        let first = sim.rng.around(DAY / 4);
        sim.after(first, Event::Change);
        sim
    }

    fn after(&mut self, delay: u64, event: Event) {
        self.scheduled += 1;
        self.events
            .insert((self.now + delay, self.scheduled), event);
    }
    fn latency(&mut self) -> u64 {
        self.rng.between(100, 3_000)
    }
    fn time_until_flip(&mut self, i: usize) -> u64 {
        let minutes = match (self.devices[i].pc, self.devices[i].on) {
            (false, true) => 5,
            (false, false) => 55,
            (true, true) => 120,
            (true, false) => 360,
        };
        self.rng.around(minutes * 60 * SECOND)
    }
    fn peers(&self, i: usize) -> Vec<usize> {
        let meets = |j: &usize| {
            let same_half = !self.split || i % 2 == j % 2;
            *j != i && self.devices[*j].on && self.reach[i][*j] && same_half
        };
        (0..self.devices.len()).filter(meets).collect()
    }
    fn commit(&self, item: usize) -> &Commit {
        let Item::Commit(commit) = &self.items[item] else {
            panic!("item {item} is not a commit")
        };
        commit
    }
    fn is_change(&self, item: usize) -> bool {
        !matches!(self.items[item], Item::Join(..) | Item::Commit(_))
    }

    /// The stand-in for `ChangeSet::counting`. The order of the changes does not matter.
    fn counting(&self, known: &Set) -> Set {
        let mut counting = Set::default();
        let mut removed: BTreeMap<PeerId, Set> = BTreeMap::new();
        let mut signed = Vec::new();
        for item in known.iter() {
            match &self.items[item] {
                Item::First(_) => counting.insert(item),
                Item::Remove(person, keep) => {
                    counting.insert(item);
                    removed.entry(*person).or_default().add(keep);
                }
                Item::Signed(_) => signed.push(item),
                _ => {}
            }
        }
        self.devices_by(signed).1.iter().for_each(|item| counting.insert(*item));
        // An invite is older than the invites of whom it brought in.
        let mut begun: BTreeSet<PeerId> = self.devices.iter().map(|device| device.id.peer).collect();
        let mut records = BTreeMap::new();
        for item in known.iter() {
            match &self.items[item] {
                Item::Accept(by, person) => {
                    let kept = removed.get(by).is_none_or(|keep| keep.has(item));
                    if begun.contains(by) && kept {
                        counting.insert(item);
                        begun.insert(*person);
                    }
                }
                Item::Record(person, _) => drop(records.insert(*person, item)),
                _ => {}
            }
        }
        let records = records.into_iter().filter(|(person, _)| begun.contains(person));
        records.for_each(|(_, item)| counting.insert(item));
        counting
    }
    /// The stand-in for `ChangeSet::roster`, of changes that count.
    fn roster(&self, counting: &Set) -> Roster {
        let mut roster = Roster::default();
        let mut signed = Vec::new();
        for item in counting.iter() {
            let devices = match &self.items[item] {
                Item::First(devices) | Item::Record(_, devices) => devices,
                Item::Signed(_) => {
                    signed.push(item);
                    continue;
                }
                _ => continue,
            };
            for id in devices {
                let person = roster.people.entry(id.peer).or_insert_with(|| Person {
                    name: String::new(),
                    stays: BTreeSet::new(),
                    devices: BTreeSet::new(),
                });
                person.devices.insert(id.installation);
            }
        }
        if !signed.is_empty() {
            let person = roster.people.get_mut(&self.devices[PHONE].id.peer);
            person.unwrap().devices = self.devices_by(signed).0;
        }
        for item in counting.iter() {
            if let Item::Remove(person, _) = &self.items[item] {
                roster.people.remove(person);
            }
        }
        roster
    }

    fn devices_by(&self, signed: Vec<usize>) -> SignedDevices {
        if signed.is_empty() {
            return Default::default();
        }
        let mut known = self.signed.borrow_mut();
        let found = known.entry(signed).or_insert_with_key(|signed| {
            let fact = |item: &usize| match &self.items[*item] {
                Item::Signed(fact) => fact,
                _ => unreachable!(),
            };
            let (devices, counting) = devices_by(&signed.iter().map(fact).collect::<Vec<_>>());
            let owner = self.owner.as_ref().unwrap();
            let has = |i: &usize| devices.contains(&owner.device(*i as u8).installation);
            let mine = [PHONE, PC].into_iter().filter(has);
            let counting = signed.iter().filter(|item| counting.contains(&fact(item).id));
            (
                mine.map(|i| self.devices[i].id.installation).collect(),
                counting.copied().collect(),
            )
        });
        found.clone()
    }

    /// A real device hears of the changes before it has the Commits that name them, and may forget some at
    /// once. It asks for them again when it has the Commits, so it ends as if all came together.
    fn learn(&mut self, i: usize, new: &Set) {
        self.devices[i].known.add(new);
        let known = self.devices[i].known;
        for item in new.iter() {
            match &self.items[item] {
                Item::Join(id, at) => {
                    let join = self.devices[i].joins.entry(*id).or_insert(*at);
                    *join = *at.max(join);
                }
                Item::Commit(commit) => self.devices[i].named.add(&commit.named),
                _ => {}
            }
        }
        let me = self.devices[i].id;
        for item in known.without(&self.devices[i].usable).iter() {
            let Item::Commit(commit) = &self.items[item] else {
                continue;
            };
            let has = |changes: &Set| changes.without(&known).is_empty();
            let follows = self.devices[i].usable.has(commit.parent) && has(&commit.named);
            let leaf = commit.leaves.get(&me);
            let let_in = leaf.is_some() && leaf != self.commit(commit.parent).leaves.get(&me);
            if follows || (let_in && has(&commit.changes)) {
                let changes = commit.changes;
                self.devices[i].named.add(&changes);
                self.devices[i].usable.insert(item);
            }
        }
        if new.iter().any(|item| self.is_change(item)) {
            self.forget(i);
        }
    }
    /// Keeps what counts, what is named and the newest others.
    fn forget(&mut self, i: usize) {
        let known = self.devices[i].known;
        let counts = self.counting(&known);
        let mut others = known.without(&counts).without(&self.devices[i].named);
        others.keep(|item| self.is_change(item));
        let others: Vec<_> = others.iter().collect();
        let old = Set::of(&others[..others.len().saturating_sub(GROUNDLESS)]);
        self.devices[i].known = known.without(&old);
        self.devices[i].roster = self.roster(&counts);
        self.devices[i].counts = counts;
    }
    /// What a device gives: of the changes only those that count and those its state reflects, and on
    /// request what a Commit names that it followed and the other one cannot follow yet.
    fn given(&self, i: usize, items: &Set, to: usize) -> Set {
        let (from, to) = (&self.devices[i], &self.devices[to]);
        let state = self.commit(from.head).changes;
        let mut given = *items;
        given.keep(|item| !self.is_change(item) || from.counts.has(item) || state.has(item));
        let mut commits = given;
        commits.add(&to.known);
        commits.keep(|item| from.usable.has(item));
        for item in commits.without(&to.usable).iter() {
            if let Item::Commit(commit) = &self.items[item] {
                let here = commit.named.without(&from.known);
                given.add(&commit.named.without(&here));
            }
        }
        given
    }

    fn send(&mut self, from: usize, items: Set, to: &[usize]) {
        for to in to.iter().copied() {
            let items = self.given(from, &items, to);
            let latency = self.latency();
            self.after(latency, Event::Receive { to, from, items });
        }
    }

    /// Makes items on one device and tells everyone it reaches.
    fn publish(&mut self, i: usize, items: Vec<Item>) {
        let first = self.items.len();
        self.items.extend(items);
        let new: Vec<_> = (first..self.items.len()).collect();
        let new = Set::of(&new);
        self.learn(i, &new);
        self.send(i, new, &self.peers(i));
    }

    fn receive(&mut self, to: usize, from: usize, items: Set) {
        if !self.devices[to].on {
            return;
        }
        let sender = &mut self.devices[from];
        if sender.on && sender.unproven.is_some_and(|commit| items.has(commit)) {
            sender.unproven = None;
            let latency = self.latency();
            self.after(latency, Event::Settle(from));
        }
        let new = items.without(&self.devices[to].known);
        if new.is_empty() {
            return;
        }
        self.learn(to, &new);
        let others: Vec<_> = self.peers(to).into_iter().filter(|j| *j != from).collect();
        self.send(to, new, &others);
        self.settle(to);
    }

    fn best(&self, i: usize) -> usize {
        let device = &self.devices[i];
        let known = device.usable.iter().map(|item| {
            let commit = self.commit(item);
            let parent = (item != ROOT).then(|| self.commit(commit.parent).hash());
            (commit.hash(), parent)
        });
        let ends = ends(&known.collect::<Vec<_>>());
        let candidates = device
            .usable
            .iter()
            .filter(|item| ends.contains(&self.commit(*item).hash()));
        let better = |a: &usize, b: &usize| {
            compare(&self.commit(*a).tip, &self.commit(*b).tip, &device.roster)
        };
        candidates.min_by(better).unwrap()
    }

    fn common(&self, mut a: usize, mut b: usize) -> usize {
        while a != b {
            if self.commit(a).epoch() >= self.commit(b).epoch() {
                a = self.commit(a).parent;
            } else {
                b = self.commit(b).parent;
            }
        }
        a
    }

    /// Goes to the state of `tip`, by a Welcome on the way there or from a state it still has.
    fn follow(&mut self, i: usize, tip: usize) -> bool {
        let (me, head) = (self.devices[i].id, self.devices[i].head);
        let common = self.common(head, tip);
        let leaf = |commit: usize| self.commit(commit).leaves.get(&me);
        let attacker = self.devices[ATTACKER].id;
        let inside = |commit: usize| self.commit(commit).leaves.contains_key(&attacker);
        let let_back = !self.devices[i].roster.allows(attacker) && !inside(head) && inside(tip);
        let mut at = tip;
        while at != common {
            let parent = self.commit(at).parent;
            if leaf(at).is_some() && leaf(at) != leaf(parent) {
                (self.devices[i].head, self.devices[i].entered) = (tip, at);
                self.let_back += usize::from(let_back);
                return true;
            }
            at = parent;
        }
        let back = self.commit(head).epoch() - self.commit(common).epoch();
        let entered = self.commit(self.devices[i].entered).epoch();
        if back > STATES_BACK || self.commit(common).epoch() < entered {
            return false;
        }
        self.devices[i].head = tip;
        self.let_back += usize::from(let_back);
        true
    }

    fn settle(&mut self, i: usize) {
        if !self.devices[i].on || (i == ATTACKER && self.attacker_out) {
            return;
        }
        let device = &self.devices[i];
        if device.planned != (device.head, device.known) || device.lost_since.is_some() {
            self.choose(i);
            let device = &self.devices[i];
            let planned = (device.head, device.known);
            let plan = self.work(i);
            (self.devices[i].plan, self.devices[i].planned) = (plan, planned);
        }
        if let Some(own) = self.devices[i].unproven
            && self.common(own, self.devices[i].head) != own
        {
            self.devices[i].unproven = None;
        }
        self.take_turn(i);
    }

    fn choose(&mut self, i: usize) {
        let best = self.best(i);
        let there = best == self.devices[i].head || self.follow(i, best);
        match Some(best).filter(|_| !there).or_else(|| self.beyond(i)) {
            None => self.devices[i].lost_since = None,
            Some(best) => self.ask_in(i, best),
        }
    }
    /// The best state that a linked device says it has and that this one cannot get to: a change that
    /// the way there names does not count any more, so nobody gives it.
    fn beyond(&self, i: usize) -> Option<usize> {
        let device = &self.devices[i];
        let linked = device.sees.iter().map(|j| &self.devices[*j]);
        let linked = linked.filter(|other| other.on && device.roster.allows(other.id));
        let heads = linked.map(|other| other.head);
        let far = heads.filter(|head| device.known.has(*head) && !device.usable.has(*head));
        let tip = |commit: usize| &self.commit(commit).tip;
        let far = far.filter(|head| {
            compare(tip(*head), tip(device.head), &device.roster).is_lt()
                && self.common(*head, device.head) != *head
        });
        far.min_by(|a, b| compare(tip(*a), tip(*b), &device.roster))
    }

    /// Whether a device that lost has a session with one that stands on a branch that wins.
    fn winner_here(&self, i: usize) -> bool {
        let device = &self.devices[i];
        let mut others = device.sees.iter().map(|j| &self.devices[*j]);
        device.lost_since.is_some()
            && others.any(|other| {
                let (theirs, mine) = (self.commit(other.head), self.commit(device.head));
                device.roster.allows(other.id)
                    && self.common(other.head, device.head) != other.head
                    && compare(&theirs.tip, &mine.tip, &device.roster).is_lt()
            })
    }

    /// The device keeps its old state, and commits in it, until a Welcome comes.
    fn ask_in(&mut self, i: usize, best: usize) {
        let me = self.devices[i].id;
        let since = *self.devices[i].lost_since.get_or_insert(self.now);
        let asked = self.devices[i].joins.get(&me).copied().unwrap_or(0);
        if self.commit(best).leaves.get(&me) != Some(&asked) {
            return;
        }
        if self.now < since + 30 * SECOND {
            return self.after(since + 30 * SECOND - self.now, Event::Settle(i));
        }
        // Only a device that stands there tells it that it has lost.
        if !self.winner_here(i) {
            return;
        }
        self.devices[i].rejoins.push(self.now);
        self.publish(i, vec![Item::Join(me, self.now)]);
    }

    fn work(&self, i: usize) -> Work {
        let device = &self.devices[i];
        let leaves = &self.commit(device.head).leaves;
        let leaves: Vec<_> = leaves.iter().map(|(id, at)| (*id, *at)).collect();
        let mut joins = device.joins.clone();
        grant(&mut joins, &leaves, self.winner_here(i));
        work(&device.roster, device.id, &leaves, &joins)
    }

    fn take_turn(&mut self, i: usize) {
        if !self.devices[i].on || !self.devices[i].commits {
            return;
        }
        let device = &self.devices[i];
        let work = device.plan.clone();
        // Half the time a device that sees a leaf without a right to be there is about to write a
        // text. Then it commits at once, whoever's turn it is.
        if !work.remove.is_empty() && self.rng.chance(50) {
            self.devices[i].unproven = None;
            let soon = self.rng.between(50, 500);
            self.after(soon, Event::Commit(i));
        }
        let device = &self.devices[i];
        if work == Work::default() || device.unproven.is_some() {
            return;
        }
        let online = device.sees.iter().map(|j| self.devices[*j].id).collect();
        let jitter = self.rng.between(500, 1_500);
        let wait = turn_wait_ms(self.devices[i].id, &online, &work.remove, jitter);
        self.after(wait, Event::Commit(i));
    }

    fn make_commit(&mut self, i: usize) {
        let device = &self.devices[i];
        let work = self.work(i);
        let waits = !device.on || device.unproven.is_some();
        if waits || work == Work::default() || (i == ATTACKER && self.attacker_out) {
            return;
        }
        let mut leaves = self.commit(device.head).leaves.clone();
        leaves.retain(|id, _| !work.remove.contains(id) && !work.replace.contains(id));
        leaves.extend(work.add.iter().map(|id| (*id, device.joins[id])));
        // What the state reflects no longer counts once this device knows more.
        let changes = device.counts;
        for change in changes.iter() {
            if let Some(made) = self.pending.remove(&change) {
                self.waits.push(self.now - made);
            }
        }
        let commit = self.child(device.head, changes, leaves);
        let number = self.items.len();
        self.devices[i].head = number;
        self.devices[i].unproven = Some(number);
        self.publish(i, vec![Item::Commit(commit)]);
    }

    fn child(&mut self, parent: usize, changes: Set, leaves: BTreeMap<DeviceId, u64>) -> Commit {
        let hash = CommitHash(std::array::from_fn(|_| self.rng.next() as u8));
        let before = self.commit(parent);
        let mut commits = before.tip.commits.clone();
        commits.push((before.epoch() + 1, hash));
        commits.drain(..commits.len().saturating_sub(TIP_COMMITS));
        Commit {
            parent,
            changes,
            named: changes.without(&before.changes),
            tip: Tip {
                commits,
                leaves: leaves.keys().copied().collect(),
            },
            leaves,
        }
    }

    /// Someone on line invites a guest, or removes one or one of its devices. Guests never come on
    /// line themselves.
    fn change(&mut self, i: usize) {
        let roster = &self.devices[i].roster;
        let own: BTreeSet<_> = self.devices.iter().map(|device| device.id.peer).collect();
        let devices = roster.devices().into_iter();
        let guests: Vec<_> = devices.filter(|id| !own.contains(&id.peer)).collect();
        let full = roster.people.len() + 5 >= MAX_PEOPLE;
        let items = if !guests.is_empty() && (full || self.rng.chance(33)) {
            let guest = self.rng.pick(&guests);
            match self.rng.chance(50) {
                true => vec![self.removal(i, guest.peer)],
                false => {
                    let mut left = roster.devices();
                    left.retain(|id| id.peer == guest.peer && *id != guest);
                    vec![Item::Record(guest.peer, left)]
                }
            }
        } else {
            let count = self.rng.between(1, 2) as u8;
            let ids: Vec<_> = (0..count)
                .map(|d| device_id(100 + self.guests, 100 + 2 * self.guests + d))
                .collect();
            self.guests += 1;
            let joins = ids.iter().map(|id| Item::Join(*id, self.now + 1));
            let (me, guest) = (self.devices[i].id.peer, ids[0].peer);
            let guest = [Item::Record(guest, ids.clone()), Item::Accept(me, guest)];
            joins.chain(guest).collect()
        };
        self.change_made(i, items);
    }

    /// Removes a person, and keeps the invites by which somebody has a leaf in the state of `i`.
    fn removal(&self, i: usize, person: PeerId) -> Item {
        let counts = self.devices[i].counts;
        let came = |item: usize| match self.items[item] {
            Item::Accept(by, who) => Some((who, (by, item))),
            _ => None,
        };
        let came: BTreeMap<_, _> = counts.iter().filter_map(came).collect();
        let mut keep = Set::default();
        for leaf in self.commit(self.devices[i].head).leaves.keys() {
            let mut at = leaf.peer;
            while let Some((by, item)) = came.get(&at) {
                if *by == person {
                    keep.insert(*item);
                }
                at = *by;
            }
        }
        Item::Remove(person, keep)
    }

    /// Made-up people of whom each invited the next, some of whom want a leaf, and changes that never
    /// count.
    fn flood(&mut self) {
        let (mut by, mut items) = (self.devices[ATTACKER].id.peer, Vec::new());
        let asks = self.made_up.is_multiple_of(36);
        for n in 0..3 {
            self.made_up += 1;
            let mut peer = [1; 32];
            peer[..2].copy_from_slice(&self.made_up.to_be_bytes());
            let (peer, installation) = (PeerId(peer), InstallationId(peer));
            let id = DeviceId { installation, peer };
            if asks && n == 2 {
                items.push(Item::Join(id, self.now + 1));
            }
            items.extend([Item::Accept(by, peer), Item::Record(peer, vec![id])]);
            by = peer;
        }
        items.extend([Item::Junk, Item::Junk]);
        self.publish(ATTACKER, items);
        if self.now < 7 * DAY {
            self.after(HOUR, Event::Flood);
        }
    }

    fn change_made(&mut self, i: usize, items: Vec<Item>) {
        self.publish(i, items);
        self.pending.insert(self.items.len() - 1, self.now);
        self.settle(i);
    }

    /// Makes the removed device's branch longer than every other. Its states all have its leaf, and
    /// they leave the removal out, so each is valid by what it reflects.
    fn attack(&mut self) {
        let out = |set: &Set| {
            let mut changes = set.iter();
            changes.any(|x| matches!(&self.items[x], Item::Remove(p, _) if p.0 == [0; 32]))
        };
        let usable = self.devices[ATTACKER].usable;
        let longest = usable.iter().map(|x| self.commit(x).epoch()).max().unwrap();
        let before = usable.iter().filter(|x| !out(&self.commit(*x).changes));
        let before = before.max_by_key(|x| self.commit(*x).epoch()).unwrap();
        let mut parent = self.evil.unwrap_or(before);
        loop {
            let (changes, leaves) = (
                self.commit(parent).changes,
                self.commit(parent).leaves.clone(),
            );
            let commit = self.child(parent, changes, leaves);
            let epoch = commit.epoch();
            parent = self.items.len();
            self.publish(ATTACKER, vec![Item::Commit(commit)]);
            if epoch > longest {
                break;
            }
        }
        self.evil = Some(parent);
        self.attacks += 1;
        if self.attacks < ATTACKS {
            self.after(4 * HOUR, Event::Attack);
        }
    }

    fn run(&mut self) {
        while let Some(((time, _), event)) = self.events.pop_first() {
            if time >= END {
                break;
            }
            self.now = time;
            match event {
                Event::Flip(ATTACKER) if self.attacker_out => {}
                Event::Flip(i) => {
                    self.devices[i].on = !self.devices[i].on;
                    let time = self.time_until_flip(i);
                    self.after(time, Event::Flip(i));
                    if self.devices[i].on {
                        self.devices[i].sees.clear();
                        self.meet(i);
                        self.after(5 * SECOND, Event::Settle(i));
                    } else {
                        for j in 0..self.devices.len() {
                            let notices = self.rng.between(SECOND, 30 * SECOND);
                            self.after(notices, Event::Gone(j, i));
                        }
                    }
                }
                Event::See(i, j) => {
                    if self.devices[i].on && self.devices[j].on {
                        self.devices[i].sees.insert(j);
                        self.send(i, self.devices[i].known, &[j]);
                        if self.devices[i].lost_since.is_some() {
                            self.settle(i);
                        }
                    }
                }
                Event::Gone(i, j) => {
                    if !self.devices[j].on {
                        self.devices[i].sees.remove(&j);
                        self.settle(i);
                    }
                }
                Event::Receive { to, from, items } => self.receive(to, from, items),
                Event::Settle(i) => self.settle(i),
                Event::Commit(i) => self.make_commit(i),
                Event::Change => {
                    let mut on: Vec<_> = (0..self.devices.len())
                        .filter(|i| self.devices[*i].on && !(self.attacker_out && *i == ATTACKER))
                        .collect();
                    for _ in 0..if self.rng.chance(30) { 2 } else { 1 } {
                        if !on.is_empty() {
                            let i = self.rng.pick(&on);
                            on.retain(|j| *j != i);
                            self.change(i);
                        }
                    }
                    let next = self.rng.around(DAY / 4);
                    if self.now + next < CHANGES_END {
                        self.after(next, Event::Change);
                    }
                }
                Event::Heal => {
                    self.split = false;
                    for i in 0..self.devices.len() {
                        if self.devices[i].on {
                            self.meet(i);
                        }
                    }
                }
                Event::RemoveAttacker => {
                    let honest = 1..self.devices.len();
                    let owner = honest.clone().find(|i| self.devices[*i].on).unwrap_or(1);
                    let attacker = self.devices[ATTACKER].id.peer;
                    // From now on the attacker never goes off line.
                    self.devices[ATTACKER].on = true;
                    self.attacker_out = true;
                    self.meet(ATTACKER);
                    self.change_made(owner, vec![self.removal(owner, attacker)]);
                    if self.made_up == 0 {
                        self.after(HOUR, Event::Attack);
                    }
                }
                Event::Attack => self.attack(),
                Event::Flood => self.flood(),
                Event::RevokePhone if self.devices[PC].on => {
                    let (owner, now) = (self.owner.as_ref().unwrap(), self.now);
                    let shorter = owner.record(&[PC as u8], now);
                    let revoke = owner.revoke(PHONE as u8, now / SECOND);
                    self.change_made(PC, vec![Item::Signed(shorter), Item::Signed(revoke)]);
                    self.after(DAY, Event::OldList);
                }
                Event::RevokePhone => self.after(HOUR, Event::RevokePhone),
                Event::OldList if self.devices[PHONE].on => {
                    let owner = self.owner.as_ref().unwrap();
                    let list = owner.record(&[PHONE as u8, PC as u8], self.now);
                    let join = Item::Join(self.devices[PHONE].id, self.now);
                    self.publish(PHONE, vec![Item::Signed(list), join]);
                    self.old_lists += 1;
                    if self.now < CHANGES_END {
                        self.after(DAY, Event::OldList);
                    }
                }
                Event::OldList => self.after(HOUR, Event::OldList),
            }
        }
    }

    fn meet(&mut self, i: usize) {
        for j in self.peers(i) {
            let latency = self.latency();
            self.after(latency, Event::See(i, j));
            self.after(latency, Event::See(j, i));
        }
    }
}

struct Scenario {
    name: &'static str,
    devices: usize,
    reach_percent: u64,
    split_days: u64,
    attacked: bool,
    lost_phone: bool,
    flooded: bool,
}
const SIX: Scenario = Scenario {
    name: "6 devices",
    devices: 6,
    reach_percent: 100,
    split_days: 0,
    attacked: false,
    lost_phone: false,
    flooded: false,
};
const TWENTY: Scenario = Scenario {
    name: "20 devices",
    devices: 20,
    ..SIX
};
const SPLIT: Scenario = Scenario {
    name: "20 devices split for two days",
    split_days: 2,
    ..TWENTY
};
const SIXTY: Scenario = Scenario {
    name: "60 devices reaching 80%",
    devices: 60,
    reach_percent: 80,
    ..SIX
};
const REMOVED: Scenario = Scenario {
    name: "20 devices and a removed one",
    attacked: true,
    ..TWENTY
};
const LOST_PHONE: Scenario = Scenario {
    name: "20 devices and a revoked phone that signs its old list each day",
    lost_phone: true,
    ..TWENTY
};

const FLOODED: Scenario = Scenario {
    name: "20 devices and a member who floods until it is removed and after",
    flooded: true,
    ..TWENTY
};

/// How many changes a step may read at the end, however many somebody signed who is out.
const MOST_FOLDED: usize = 200;

struct Totals {
    /// The seeds that end in different states, and those that end in one that lacks a change.
    split: Vec<u64>,
    lost: Vec<u64>,
    rejoins: usize,
    let_back: usize,
}

fn play(scenario: &Scenario, seeds: Range<u64>) -> Totals {
    let mut totals = Totals {
        split: Vec::new(),
        lost: Vec::new(),
        rejoins: 0,
        let_back: 0,
    };
    let runs = seeds.end - seeds.start;
    let (mut changes, mut made, mut kept, mut waits) = (0, 0, 0, Vec::new());
    let mut old_lists = 0;
    let mut folded = Vec::new();
    for seed in seeds {
        let (attacked, lost_phone) = (scenario.attacked, scenario.lost_phone);
        let mut sim = Sim::new(seed, scenario);
        if scenario.flooded {
            sim.after(HOUR, Event::Flood);
        }
        let removed = attacked || scenario.flooded;
        if removed {
            sim.after(3 * DAY, Event::RemoveAttacker);
        }
        if lost_phone {
            sim.after(DAY, Event::RevokePhone);
        }
        sim.run();
        assert_eq!(sim.attacks, if attacked { ATTACKS } else { 0 });

        let everything: Vec<_> = (0..sim.items.len()).filter(|x| sim.is_change(*x)).collect();
        let mut members = sim.roster(&sim.counting(&Set::of(&everything))).devices();
        assert_eq!(members.contains(&sim.devices[ATTACKER].id), !removed);
        assert_eq!(members.contains(&sim.devices[PHONE].id), !lost_phone);
        // Nobody waits for a made-up person that never asked for a leaf.
        members.retain(|id| {
            let asked = |item: &Item| matches!(item, Item::Join(join, _) if join == id);
            sim.devices.iter().any(|device| device.id == *id) || sim.items.iter().any(asked)
        });
        assert_eq!(sim.old_lists > 0, lost_phone);
        old_lists += sim.old_lists;
        let phone = lost_phone.then_some(PHONE);
        let honest = usize::from(removed)..sim.devices.len();
        let honest = honest.filter(|i| Some(*i) != phone);
        let honest: Vec<_> = honest.map(|i| &sim.devices[i]).collect();
        let head = honest[0].head;
        if honest.iter().any(|device| device.head != head) {
            totals.split.push(seed);
        } else if !sim.commit(head).leaves.keys().eq(&members) {
            totals.lost.push(seed);
        }
        for device in honest {
            let four_in_a_day = |times: &[u64]| times[3] - times[0] < DAY;
            assert!(!device.rejoins.windows(4).any(four_in_a_day));
            totals.rejoins += device.rejoins.len();
            folded.push(device.counts.iter().count());
        }
        totals.let_back += sim.let_back;
        changes += everything.len() - 1;
        let commits = sim.items.iter().filter(|x| matches!(x, Item::Commit(_)));
        made += commits.count() - 1;
        kept += sim.commit(head).epoch();
        waits.append(&mut sim.waits);
    }
    // A phone that is off for days signs few of them, and the scene needs many.
    assert!(!scenario.lost_phone || old_lists > 5 * runs as usize);
    waits.sort();
    folded.sort();
    println!(
        "{}: {runs} runs, split {:?}, lost {:?}, {changes} changes, {} rejoins, {} let back, \
         {old_lists} old lists, commits made {made} kept {kept}, wait p50 {:.1} s p95 {:.1} s, \
         changes that count p50 {} most {}",
        scenario.name,
        totals.split,
        totals.lost,
        totals.rejoins,
        totals.let_back,
        waits[waits.len() / 2] as f64 / 1e3,
        waits[waits.len() * 95 / 100] as f64 / 1e3,
        folded[folded.len() / 2],
        folded[folded.len() - 1],
    );
    assert!(folded[folded.len() - 1] <= MOST_FOLDED);
    totals
}

/// `most_rejoins` is a little above what these seeds give. A device that kept no older states would
/// need several times as many.
fn converge(scenario: &Scenario, seeds: Range<u64>, most_rejoins: usize) {
    let name = scenario.name;
    let runs = (seeds.end - seeds.start) as usize;
    let totals = play(scenario, seeds);
    let (split, lost) = (totals.split, totals.lost);
    assert!(
        split.is_empty(),
        "{name}: seeds {split:?} end in different states"
    );
    assert!(lost.is_empty(), "{name}: seeds {lost:?} lose a change");
    assert!(
        totals.rejoins <= most_rejoins,
        "{name}: {} rejoins",
        totals.rejoins
    );
    // Not zero: when a guest is removed, an attacker's branch from before that guest came has fewer
    // outsiders until the next Commit. That is less than one move a run over 400 seeds. If only length
    // counted there would be about 80.
    assert!(
        totals.let_back <= 2 * runs,
        "{name}: {} moves back",
        totals.let_back
    );
}

#[test]
fn six_devices() {
    converge(&SIX, 0..20, 10);
}

#[test]
fn twenty_devices() {
    converge(&TWENTY, 0..20, 10);
}

#[test]
fn twenty_devices_split_for_two_days() {
    converge(&SPLIT, 0..20, 40);
}

/// Devices that always counted their own state as a candidate ended in two states here.
#[test]
fn split_seed_328() {
    converge(&SPLIT, 328..329, 5);
}

#[test]
fn sixty_devices_reaching_80_percent() {
    // 20 seeds pass too, but take almost a minute alone.
    converge(&SIXTY, 0..10, 10);
}

#[test]
fn a_removed_device_does_not_stay() {
    converge(&REMOVED, 0..20, 20);
}

#[test]
fn a_revoked_phone_that_signs_its_old_list_each_day_stays_out() {
    converge(&LOST_PHONE, 0..20, 10);
}

#[test]
fn a_flood_ends_with_the_member() {
    converge(&FLOODED, 0..20, 40);
}

/// 4 minutes with `--config profile.test.package.chat_core.opt-level=3`, and far more without.
#[test]
#[ignore = "long run of 2,400 groups"]
fn four_hundred_seeds() {
    let scenarios = [SIX, TWENTY, SPLIT, REMOVED, LOST_PHONE, FLOODED];
    let totals = scenarios.map(|scenario| play(&scenario, 0..400));
    for totals in totals {
        assert_eq!((totals.split, totals.lost), (Vec::new(), Vec::new()));
    }
}

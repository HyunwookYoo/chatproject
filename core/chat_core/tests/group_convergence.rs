#![cfg(all(feature = "test-hooks", debug_assertions))]
//! Do devices that follow the fixed rules end in one state (M9 design, section 14)? Each run is 14
//! days of phones and PCs that go on and off line and pass on what they know. Who wins, what is
//! left to commit and whose turn it is come from the real functions. There is no MLS, no database
//! and no network here, and membership is a cheap stand-in for the real roster rules: everyone
//! invited is in until the owner removes them, for good.
use std::collections::{BTreeMap, BTreeSet};

use chat_core::account::{InstallationId, PeerId};
use chat_core::group_fixture::{
    CommitHash, DeviceId, MAX_PEOPLE, Person, Roster, TIP_COMMITS, Tip, Work, compare,
    turn_wait_ms, work,
};

const SECOND: u64 = 1_000;
const HOUR: u64 = 3_600 * SECOND;
const DAY: u64 = 24 * HOUR;
/// Changes stop after ten days and the last four let the devices settle.
const CHANGES_END: u64 = 10 * DAY;
const END: u64 = 14 * DAY;
/// States a device keeps behind its own (design 7.4).
const STATES_BACK: u64 = 5;
/// The number of the first state.
const ROOT: usize = 0;
/// The device that is removed and does not accept it. It has the smallest id.
const ATTACKER: usize = 0;
const ATTACKS: usize = 30;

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
#[derive(Clone, Copy, Default, PartialEq)]
struct Set([u64; 16]);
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
    fn is_empty(&self) -> bool {
        self.0 == [0; 16]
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
enum Item {
    Accept(Vec<DeviceId>),
    Remove(PeerId),
    Revoke(DeviceId),
    Join(DeviceId, u64),
    Commit(Commit),
}

struct Commit {
    parent: usize,
    /// The changes this state reflects.
    changes: Set,
    leaves: BTreeMap<DeviceId, u64>,
    tip: Tip,
}
impl Commit {
    fn epoch(&self) -> u64 {
        self.tip.commits.last().unwrap().0
    }
}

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
}

struct Device {
    id: DeviceId,
    pc: bool,
    commits: bool,
    on: bool,
    /// Whom this device believes to be on line.
    sees: BTreeSet<usize>,
    known: Set,
    /// The known Commits whose ancestors and changes are known too.
    usable: Set,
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
    /// Moves from a state without the attacker back to one with it, by a device that knows of the
    /// removal.
    let_back: usize,
    deepest: u64,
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
    fn new(seed: u64, count: usize, reach_percent: u64, split_days: u64) -> Self {
        let mut rng = Rng(seed);
        let mut reach = vec![vec![false; count]; count];
        for a in 0..count {
            for b in 0..a {
                let ok = rng.chance(reach_percent);
                (reach[a][b], reach[b][a]) = (ok, ok);
            }
        }
        // The attacker is a person of its own.
        let person = |i: usize| match i {
            ATTACKER => 0,
            _ => 1 + (i % (count / 6)) as u8,
        };
        let ids: Vec<_> = (0..count).map(|i| device_id(person(i), i as u8)).collect();
        let root = Commit {
            parent: ROOT,
            changes: Set::of(&[1]),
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
            items: vec![Item::Commit(root), Item::Accept(ids.clone())],
            devices: Vec::new(),
            guests: 0,
            attacker_out: false,
            attacks: 0,
            evil: None,
            let_back: 0,
            deepest: 0,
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

    /// The stand-in for `ChangeSet::roster`. The order of the changes does not matter.
    fn roster(&self, known: &Set) -> Roster {
        let mut roster = Roster::default();
        for item in known.iter() {
            let Item::Accept(devices) = &self.items[item] else {
                continue;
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
        for item in known.iter() {
            match &self.items[item] {
                Item::Remove(person) => {
                    roster.people.remove(person);
                }
                Item::Revoke(id) => {
                    if let Some(person) = roster.people.get_mut(&id.peer) {
                        person.devices.remove(&id.installation);
                    }
                }
                _ => {}
            }
        }
        roster
    }

    fn learn(&mut self, i: usize, new: &Set) {
        self.devices[i].known.add(new);
        let known = self.devices[i].known;
        if new.iter().any(|item| self.is_change(item)) {
            self.devices[i].roster = self.roster(&known);
        }
        for item in new.iter() {
            if let Item::Join(id, at) = self.items[item] {
                let join = self.devices[i].joins.entry(id).or_insert(at);
                *join = at.max(*join);
            }
        }
        for item in known.without(&self.devices[i].usable).iter() {
            if let Item::Commit(commit) = &self.items[item]
                && self.devices[i].usable.has(commit.parent)
                && commit.changes.without(&known).is_empty()
            {
                self.devices[i].usable.insert(item);
            }
        }
    }

    fn send(&mut self, from: usize, items: Set, to: &[usize]) {
        for to in to.iter().copied() {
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

    /// The candidates are this device's state, its children and the ends of all branches. A state
    /// that others have built on is none: one from before a guest came has no outsider once the
    /// guest is removed, and would beat today's.
    fn best(&self, i: usize) -> usize {
        let device = &self.devices[i];
        let mut built_on = Set::default();
        for item in device.usable.iter().filter(|item| *item != ROOT) {
            built_on.insert(self.commit(item).parent);
        }
        let ends = device
            .usable
            .iter()
            .filter(|item| !built_on.has(*item) || self.commit(*item).parent == device.head);
        ends.fold(device.head, |best, item| {
            let (a, b) = (&self.commit(item).tip, &self.commit(best).tip);
            if compare(a, b, &device.roster).is_lt() {
                item
            } else {
                best
            }
        })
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
        self.deepest = self.deepest.max(back);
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
        loop {
            let best = self.best(i);
            if best == self.devices[i].head {
                self.devices[i].lost_since = None;
                return;
            }
            if !self.follow(i, best) {
                return self.ask_in(i, best);
            }
        }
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
        self.devices[i].rejoins.push(self.now);
        self.publish(i, vec![Item::Join(me, self.now)]);
    }

    fn work(&self, i: usize) -> Work {
        let device = &self.devices[i];
        let leaves = &self.commit(device.head).leaves;
        let leaves: Vec<_> = leaves.iter().map(|(id, at)| (*id, *at)).collect();
        work(&device.roster, &leaves, &device.joins)
    }

    fn take_turn(&mut self, i: usize) {
        if !self.devices[i].on || !self.devices[i].commits {
            return;
        }
        let device = &self.devices[i];
        let work = device.plan.clone();
        // Half the time a device that sees a leaf without a right to be there is about to write a
        // text. Then it commits at once, whoever's turn it is.
        if work.remove.iter().any(|id| !device.roster.allows(*id)) && self.rng.chance(50) {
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
        // MLS has no Commit that removes its own maker.
        let itself = work.remove.contains(&device.id);
        let waits = !device.on || device.unproven.is_some();
        if waits || itself || work == Work::default() || (i == ATTACKER && self.attacker_out) {
            return;
        }
        let mut leaves = self.commit(device.head).leaves.clone();
        leaves.retain(|id, _| !work.remove.contains(id));
        leaves.extend(work.add.iter().map(|id| (*id, device.joins[id])));
        let known: Vec<_> = device.known.iter().filter(|x| self.is_change(*x)).collect();
        for change in &known {
            if let Some(made) = self.pending.remove(change) {
                self.waits.push(self.now - made);
            }
        }
        let commit = self.child(device.head, Set::of(&known), leaves);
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
                true => vec![Item::Remove(guest.peer)],
                false => vec![Item::Revoke(guest)],
            }
        } else {
            let count = self.rng.between(1, 2) as u8;
            let ids: Vec<_> = (0..count)
                .map(|d| device_id(100 + self.guests, 100 + 2 * self.guests + d))
                .collect();
            self.guests += 1;
            let joins = ids.iter().map(|id| Item::Join(*id, self.now + 1));
            joins.chain([Item::Accept(ids.clone())]).collect()
        };
        self.change_made(i, items);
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
            changes.any(|x| matches!(&self.items[x], Item::Remove(p) if p.0 == [0; 32]))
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
                    self.change_made(owner, vec![Item::Remove(attacker)]);
                    self.after(HOUR, Event::Attack);
                }
                Event::Attack => self.attack(),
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

struct Runs {
    seeds: u64,
    devices: usize,
    reach_percent: u64,
    split_days: u64,
    attacked: bool,
}

fn converge(name: &str, runs: Runs) {
    let (mut rejoins, mut deepest, mut made, mut kept) = (0, 0, 0, 0);
    let (mut changes, mut let_back, mut waits) = (0, 0, Vec::new());
    for seed in 0..runs.seeds {
        let mut sim = Sim::new(seed, runs.devices, runs.reach_percent, runs.split_days);
        if runs.attacked {
            sim.after(3 * DAY, Event::RemoveAttacker);
        }
        sim.run();

        let everything: Vec<_> = (0..sim.items.len()).filter(|x| sim.is_change(*x)).collect();
        changes += everything.len() - 1;
        let members = sim.roster(&Set::of(&everything)).devices();
        let honest = &sim.devices[usize::from(runs.attacked)..];
        let head = honest[0].head;
        let heads: BTreeSet<_> = honest.iter().map(|device| device.head).collect();
        if heads.len() > 1 {
            for (i, d) in sim.devices.iter().enumerate() {
                let c = sim.commit(d.head);
                let all = sim.devices.iter().fold(Set::default(), |mut a, d| {
                    a.add(&d.known);
                    a
                });
                let lens: Vec<_> = c
                    .leaves
                    .keys()
                    .filter(|k| !d.roster.allows(**k))
                    .count()
                    .to_string()
                    .chars()
                    .collect();
                println!(
                    "dev {i} pc {} on {} commits {} head {} epoch {} best {} entered {} unproven {:?} lost {:?} rejoins {:?} unknown items {:?} unusable {} refused {:?} work {:?} times {:?}",
                    d.pc,
                    d.on,
                    d.commits,
                    d.head,
                    c.epoch(),
                    sim.best(i),
                    d.entered,
                    d.unproven,
                    d.lost_since,
                    d.rejoins,
                    all.without(&d.known).iter().collect::<Vec<_>>(),
                    d.known
                        .without(&d.usable)
                        .iter()
                        .filter(|x| !sim.is_change(*x) && matches!(sim.items[*x], Item::Commit(_)))
                        .count(),
                    lens,
                    (sim.work(i).remove.len(), sim.work(i).add.len()),
                    sim.now
                );
            }
        }
        assert_eq!(
            heads.len(),
            1,
            "{name}, seed {seed}: devices end in different states"
        );
        let leaves: Vec<_> = sim.commit(head).leaves.keys().copied().collect();
        assert!(leaves == members, "{name}, seed {seed}: a change is lost");
        assert_eq!(leaves.contains(&sim.devices[ATTACKER].id), !runs.attacked);
        assert_eq!(sim.attacks, if runs.attacked { ATTACKS } else { 0 });
        for device in honest {
            let four_in_a_day = |times: &[u64]| times[3] - times[0] < DAY;
            assert!(!device.rejoins.windows(4).any(four_in_a_day));
            rejoins += device.rejoins.len();
        }
        deepest = deepest.max(sim.deepest);
        let_back += sim.let_back;
        let commits = sim.items.iter().filter(|x| matches!(x, Item::Commit(_)));
        made += commits.count() - 1;
        kept += sim.commit(head).epoch();
        waits.append(&mut sim.waits);
    }
    waits.sort();
    println!(
        "{name}: {} runs, {changes} changes, {rejoins} rejoins, {let_back} let back, deepest {deepest}, commits \
         made {made} kept {kept}, wait p50 {:.1} s p95 {:.1} s",
        runs.seeds,
        waits[waits.len() / 2] as f64 / 1e3,
        waits[waits.len() * 95 / 100] as f64 / 1e3,
    );
    // `follow` goes no further back. What would need more shows up as a rejoin.
    assert!(deepest <= STATES_BACK);
    // Not zero: when a guest is removed, an attacker's branch from before that guest came has fewer
    // outsiders until the next Commit. If only length counted there would be about 80 moves a run.
    assert!(
        let_back <= runs.seeds as usize,
        "{name}: {let_back} moves back"
    );
}

#[test]
fn six_devices() {
    converge(
        "6",
        Runs {
            seeds: 20,
            devices: 6,
            reach_percent: 100,
            split_days: 0,
            attacked: false,
        },
    );
}

#[test]
fn twenty_devices() {
    converge(
        "20",
        Runs {
            seeds: 20,
            devices: 20,
            reach_percent: 100,
            split_days: 0,
            attacked: false,
        },
    );
}

#[test]
fn twenty_devices_split_for_two_days() {
    converge(
        "20 split",
        Runs {
            seeds: 20,
            devices: 20,
            reach_percent: 100,
            split_days: 2,
            attacked: false,
        },
    );
}

#[test]
fn sixty_devices_reaching_80_percent() {
    converge(
        "60",
        Runs {
            // 20 seeds pass too, but take 90 s.
            seeds: 10,
            devices: 60,
            reach_percent: 80,
            split_days: 0,
            attacked: false,
        },
    );
}

#[test]
fn a_removed_device_does_not_stay() {
    converge(
        "removed",
        Runs {
            seeds: 20,
            devices: 20,
            reach_percent: 100,
            split_days: 0,
            attacked: true,
        },
    );
}

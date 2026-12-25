//! Who is a member (design 6.2). [`ChangeSet::roster`] is the only place that decides it, and it
//! uses nothing but the facts: devices with the same facts get the same roster in any order.
//!
//! A change that does not count is kept, because a later one can make it count.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use super::change::{Change, ChangeBody, Fact};
use super::{ChangeId, DeviceId, GroupId, R, StayId, invalid};
use crate::account::{InstallationId, PeerId, SignedRecord};

/// The facts of one group, in no order.
#[derive(Clone)]
pub struct ChangeSet {
    group: GroupId,
    facts: BTreeMap<ChangeId, Fact>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    /// The stays that have not ended.
    pub stays: BTreeSet<StayId>,
    pub devices: BTreeSet<InstallationId>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Roster {
    pub people: BTreeMap<PeerId, Person>,
    /// The founder while its first stay lasts, then nobody.
    pub owner: Option<PeerId>,
    /// Empty before the first `Rename`.
    pub title: String,
}

/// The stays of one person that a device knows of.
#[derive(Default)]
pub struct OwnStays {
    pub over: BTreeSet<StayId>,
    pub living: BTreeSet<StayId>,
}
impl OwnStays {
    /// Whether the person was in, or wanted in, and nothing of that is left.
    pub fn is_out(&self) -> bool {
        self.living.is_empty() && !self.over.is_empty()
    }
}

/// An invite that its invitee accepted, or the founder's first stay.
struct Stay<'a> {
    owner: PeerId,
    name: &'a str,
    /// The founder's `Remove`s that do not end this stay.
    lifts: &'a [ChangeId],
    /// The stay that invited to it, and the change that accepted. The founder's first has neither.
    origin: Option<(StayId, ChangeId)>,
}

struct Removal<'a> {
    id: ChangeId,
    keep: &'a [StayId],
}

/// Every stay of a group and what ended it.
struct Stays<'a> {
    founder: PeerId,
    all: BTreeMap<StayId, Stay<'a>>,
    removals: BTreeMap<PeerId, Vec<Removal<'a>>>,
    left: BTreeMap<(PeerId, StayId), ChangeId>,
    /// Those whose invite counts, each after the one that invited to it.
    begun: Vec<StayId>,
    /// Those of `begun` that did not end.
    living: BTreeSet<StayId>,
}

impl ChangeSet {
    pub fn new(group: GroupId) -> Self {
        Self {
            group,
            facts: BTreeMap::new(),
        }
    }

    /// Whether the fact was new. A change of another group is an error.
    pub fn insert(&mut self, fact: Fact) -> R<bool> {
        if matches!(&fact, Fact::Change(change) if change.group != self.group) {
            return Err(invalid());
        }
        Ok(self.facts.insert(fact.id(), fact).is_none())
    }

    /// The set of just these facts, or the ids that are not here.
    pub fn pick(&self, ids: &[ChangeId]) -> Result<ChangeSet, Vec<ChangeId>> {
        let mut picked = Self::new(self.group);
        let mut missing = Vec::new();
        for id in ids {
            match self.facts.get(id) {
                Some(fact) => {
                    picked.facts.insert(*id, fact.clone());
                }
                None => missing.push(*id),
            }
        }
        if missing.is_empty() {
            Ok(picked)
        } else {
            Err(missing)
        }
    }

    /// The sorted ids that an MLS state can reflect: no `Rename`, and only each person's newest
    /// record.
    pub fn reflectable(&self) -> Vec<ChangeId> {
        let mut ids: Vec<_> = self
            .changes()
            .filter(|(_, change)| !matches!(change.body, ChangeBody::Rename { .. }))
            .map(|(id, _)| id)
            .chain(self.records().values().map(|r| ChangeId(r.hash)))
            .collect();
        ids.sort();
        ids
    }

    pub fn len(&self) -> usize {
        self.facts.len()
    }

    pub fn contains(&self, id: ChangeId) -> bool {
        self.facts.contains_key(&id)
    }

    /// Whether somebody may have been in the group after `since`, in milliseconds, who is not in it `now`,
    /// or a device. When somebody went is not known, nor which devices a newer record leaves out.
    pub fn may_have_lost_some(&self, now: &Roster, since: u64) -> bool {
        self.facts.values().any(|fact| match fact {
            Fact::Change(change) => !now.people.contains_key(&change.signer),
            Fact::Record(record) => {
                let person = now.people.get(&signer(record));
                person.is_some_and(|person| {
                    record.record.issued_at > since / 1_000
                        || !devices(record).is_subset(&person.devices)
                })
            }
        })
    }

    /// The stays that are over of people who are not in the group `now`.
    pub fn over(&self, now: &Roster) -> BTreeSet<StayId> {
        let Some(stays) = self.stays() else {
            return BTreeSet::new();
        };
        let out = stays.all.iter();
        let out = out.filter(|(_, stay)| !now.people.contains_key(&stay.owner));
        let over = out.filter(|(id, _)| stays.end(**id).is_some());
        over.map(|(id, _)| *id).collect()
    }
    /// Whether `record` has a device that is not in the group `now`, and that a newer record from after
    /// `since`, in milliseconds, was the first to leave out. Its person is in.
    pub fn had_more(&self, record: &SignedRecord, now: &Roster, since: u64) -> bool {
        let Some(person) = now.people.get(&signer(record)) else {
            return false;
        };
        let records = self.facts.values().filter_map(|fact| match fact {
            Fact::Record(other) => Some(other),
            Fact::Change(_) => None,
        });
        let newer = records
            .filter(|other| signer(other) == signer(record) && position(other) > position(record));
        let newer: Vec<_> = newer.collect();
        devices(record).difference(&person.devices).any(|device| {
            let without = newer
                .iter()
                .filter(|other| !devices(other).contains(device));
            let went = without.map(|other| other.record.issued_at).min();
            went.is_some_and(|went| went >= since / 1_000)
        })
    }

    /// The person's newest record.
    pub fn record(&self, person: PeerId) -> Option<&SignedRecord> {
        self.records().remove(&person)
    }

    /// The change that began a stay. The founder's first stay has none.
    pub fn accept(&self, stay: StayId) -> Option<ChangeId> {
        let mut accepts = self.changes().filter(|(_, change)| {
            matches!(&change.body, ChangeBody::Accept { invite, .. } if invite.id().0 == stay.0)
        });
        accepts.next().map(|(id, _)| id)
    }

    /// The founder's `Remove`s of a person.
    pub fn removals(&self, person: PeerId) -> Vec<ChangeId> {
        let removals = self
            .stays()
            .and_then(|mut stays| stays.removals.remove(&person));
        let removals = removals.into_iter().flatten();
        removals.map(|removal| removal.id).collect()
    }

    /// Which stays of a person are known to have ended. What the person says about leaving counts
    /// also without the `Found`, as a device that is coming in may get that last.
    pub fn stays_of(&self, person: PeerId) -> OwnStays {
        let stays = self.stays();
        let (mut all, mut left) = (BTreeSet::new(), BTreeSet::new());
        for (_, change) in self.changes().filter(|(_, c)| c.signer == person) {
            match &change.body {
                ChangeBody::Found { .. } => drop(all.insert(StayId(self.group.0))),
                ChangeBody::Accept { invite, .. } => drop(all.insert(StayId(invite.id().0))),
                ChangeBody::Leave { stays } => left.extend(stays),
                _ => {}
            }
        }
        all.extend(&left);
        let ended = |stay| {
            stays
                .as_ref()
                .is_some_and(|stays| stays.end(stay).is_some())
        };
        let (over, living) = all
            .into_iter()
            .partition(|stay| left.contains(stay) || ended(*stay));
        OwnStays { over, living }
    }

    /// The `Accept`s of a person whose stays are not known to have ended.
    pub fn accepts(&self, person: PeerId) -> Vec<&Change> {
        let living = self.stays_of(person).living;
        let accepts = self
            .all_accepts(person)
            .filter(|change| match &change.body {
                ChangeBody::Accept { invite, .. } => living.contains(&StayId(invite.id().0)),
                _ => false,
            });
        accepts.collect()
    }
    /// Also those whose stays have ended.
    pub fn all_accepts(&self, person: PeerId) -> impl Iterator<Item = &Change> {
        self.changes()
            .map(|(_, change)| change)
            .filter(move |c| c.signer == person && matches!(c.body, ChangeBody::Accept { .. }))
    }

    /// The `Leave`s of a person.
    pub fn leaves(&self, person: PeerId) -> impl Iterator<Item = &Change> {
        self.changes()
            .map(|(_, change)| change)
            .filter(move |c| c.signer == person && matches!(c.body, ChangeBody::Leave { .. }))
    }

    /// The accepted invites of a person that count, for the `keep` of a `Remove`. Those of people who
    /// left are among them, as others may have come by an invite of theirs. If there are too many for
    /// one `Remove`, those come first that the people who are in depend on, one stay of each. So
    /// nobody can keep the founder from removing them.
    pub fn invited_by(&self, person: PeerId) -> Vec<StayId> {
        let Some(stays) = self.stays() else {
            return Vec::new();
        };
        let origin = |id: &StayId| stays.all[id].origin.map(|(by, _)| by);
        let theirs = |id: &StayId| origin(id).is_some_and(|by| stays.all[&by].owner == person);
        let mut met = BTreeSet::from([person]);
        let mut order = Vec::new();
        for id in stays.begun.iter().filter(|id| stays.living.contains(id)) {
            let mut at = met.insert(stays.all[id].owner).then_some(*id);
            while let Some(id) = at {
                order.extend(theirs(&id).then_some(id));
                at = origin(&id);
            }
        }
        order.extend(stays.begun.iter().filter(|id| theirs(id)));
        let mut named = BTreeSet::new();
        order.retain(|id| named.insert(*id));
        order
    }

    /// The number of the founder's next `Rename`.
    pub fn next_rename(&self) -> Option<u64> {
        let founder = self.stays()?.founder;
        let numbers = self.changes().filter_map(|(_, change)| match change.body {
            ChangeBody::Rename { number, .. } if change.signer == founder => Some(number),
            _ => None,
        });
        numbers.max().unwrap_or(0).checked_add(1)
    }

    /// The invites that a person accepted, also those whose stays have ended.
    pub fn taken_up(&self, person: PeerId) -> impl Iterator<Item = &Change> {
        self.changes()
            .filter_map(move |(_, change)| match &change.body {
                ChangeBody::Accept { invite, .. } if change.signer == person => Some(&**invite),
                _ => None,
            })
    }

    /// The sorted ids that a Commit adds to a state that reflects `held`. A record comes with it
    /// only when it changes a member's devices, because each device signs a new one every day.
    pub fn unreflected(&self, held: &[ChangeId]) -> Vec<ChangeId> {
        let known = |id: &ChangeId| held.binary_search(id).is_ok();
        let mut reflected = Self::new(self.group);
        let records = self.facts.iter().filter(|(id, _)| known(id));
        reflected.facts = records.map(|(id, fact)| (*id, fact.clone())).collect();
        let (reflected, people) = (reflected.records(), self.roster().people);
        let news = self.records().into_iter().filter(|(person, record)| {
            let old = reflected.get(person).map(|old| &old.record.devices);
            people.contains_key(person) && old != Some(&record.record.devices)
        });
        let mut ids: Vec<_> = news.map(|(_, record)| ChangeId(record.hash)).collect();
        ids.extend(
            self.changes()
                .filter(|(_, change)| !matches!(change.body, ChangeBody::Rename { .. }))
                .map(|(id, _)| id),
        );
        ids.retain(|id| !known(id));
        ids.sort();
        ids
    }

    /// `unreflected(held)`, those first that a Commit cannot do without, for one that has no room for
    /// all.
    pub fn by_need(
        &self,
        held: &[ChangeId],
        leaves: &[DeviceId],
        asked: &[DeviceId],
    ) -> Vec<ChangeId> {
        let new = self.unreflected(held);
        let Some(now) = self.stays() else {
            return new;
        };
        // One that began a stay which is over would bring its person back without what ended it.
        let (over, rest): (Vec<ChangeId>, Vec<_>) =
            new.iter().partition(|id| match &self.facts[id] {
                Fact::Change(Change {
                    body: ChangeBody::Accept { invite, .. },
                    ..
                }) => !now.living.contains(&StayId(invite.id().0)),
                _ => false,
            });
        let mut order = self.needed(&now, held, leaves, asked);
        order.extend(rest.into_iter().chain(over));
        let mut left: BTreeSet<_> = new.into_iter().collect();
        order.retain(|id| left.remove(id));
        order
    }

    /// What ended the stays of the people who still have a leaf and what allows the others, then
    /// what allows the people of `asked`. Whoever takes few changes comes before whoever takes many,
    /// so nobody is kept in or out by how much somebody else signs.
    fn needed(
        &self,
        now: &Stays<'_>,
        held: &[ChangeId],
        leaves: &[DeviceId],
        asked: &[DeviceId],
    ) -> Vec<ChangeId> {
        let known = |id: &ChangeId| held.binary_search(id).is_ok();
        let mut before = Self::new(self.group);
        let reflected = self.facts.iter().filter(|(id, _)| known(id));
        before.facts = reflected.map(|(id, fact)| (*id, fact.clone())).collect();
        let (before, records) = (before.roster().people, self.records());

        let people = |devices: &[DeviceId]| -> BTreeSet<_> {
            devices.iter().map(|device| device.peer).collect()
        };
        let (here, coming) = (people(leaves), people(asked));
        // Each person's living stay that takes the fewest new changes, and how many.
        let mut cost = BTreeMap::new();
        let mut best: BTreeMap<PeerId, (usize, StayId)> = BTreeMap::new();
        for id in &now.begun {
            let own = now.grounds(*id).filter(|id| !known(id)).count();
            let before = now.all[id].origin.and_then(|(by, _)| cost.get(&by));
            let all = own + before.copied().unwrap_or_default();
            cost.insert(*id, all);
            if now.living.contains(id) {
                let best = best.entry(now.all[id].owner).or_insert((all, *id));
                *best = (*best).min((all, *id));
            }
        }
        let needed = |person: &PeerId| {
            let mut ids = Vec::new();
            if let Some((_, stay)) = best.get(person) {
                let mut at = Some(*stay);
                while let Some(id) = at {
                    ids.extend(now.grounds(id));
                    at = now.all[&id].origin.map(|(by, _)| by);
                }
            } else if let Some(old) = before.get(person) {
                ids.extend(old.stays.iter().filter_map(|id| now.end(*id)));
            }
            ids.extend(records.get(person).map(|record| ChangeId(record.hash)));
            ids.retain(|id| !known(id));
            ids
        };
        let mut order = Vec::new();
        for people in [here.clone(), &coming - &here] {
            let mut lists: Vec<_> = people.iter().map(needed).collect();
            lists.sort_by_key(Vec::len);
            order.extend(lists.into_iter().flatten());
        }
        order
    }

    /// What tells a device that it is out: what ended its person's stays, or that person's newest
    /// record when the person is still in and the record does not name the device.
    pub fn ends(&self, device: DeviceId) -> Vec<ChangeId> {
        let Some(stays) = self.stays() else {
            return Vec::new();
        };
        let own = stays.all.iter().filter(|stay| stay.1.owner == device.peer);
        let own: Vec<_> = own.map(|stay| *stay.0).collect();
        if !own.iter().any(|id| stays.living.contains(id)) {
            return own.into_iter().filter_map(|id| stays.end(id)).collect();
        }
        let records = self.records();
        let record = records.get(&device.peer);
        let record = record.filter(|record| !devices(record).contains(&device.installation));
        record
            .map(|record| ChangeId(record.hash))
            .into_iter()
            .collect()
    }

    pub fn roster(&self) -> Roster {
        let Some(stays) = self.stays() else {
            return Roster::default();
        };
        let mut title = None;
        for (id, change) in self.changes().filter(|(_, c)| c.signer == stays.founder) {
            if let ChangeBody::Rename { number, title: new } = &change.body {
                title = title.max(Some((*number, Reverse(id), new)));
            }
        }
        let records = self.records();
        let mut people = BTreeMap::new();
        for id in &stays.living {
            let stay = &stays.all[id];
            let person = people.entry(stay.owner).or_insert_with(|| Person {
                name: stay.name.to_owned(),
                stays: BTreeSet::new(),
                devices: records
                    .get(&stay.owner)
                    .map(|r| devices(r))
                    .unwrap_or_default(),
            });
            person.stays.insert(*id);
        }
        let first = StayId(self.group.0);
        Roster {
            people,
            owner: stays.living.contains(&first).then_some(stays.founder),
            title: title.map(|(_, _, title)| title.clone()).unwrap_or_default(),
        }
    }

    /// `None` without the group's `Found`.
    fn stays(&self) -> Option<Stays<'_>> {
        let first = StayId(self.group.0);
        let mut founder = None;
        let mut all = BTreeMap::new();
        let mut invited: BTreeMap<StayId, Vec<(StayId, PeerId)>> = BTreeMap::new();
        let mut left = BTreeMap::new();
        for (id, change) in self.changes() {
            match &change.body {
                // Facts come in id order, so of two names for one stay the smaller id wins.
                ChangeBody::Found { name, .. } if founder.is_none() => {
                    founder = Some(change.signer);
                    let owner = change.signer;
                    all.insert(
                        first,
                        Stay {
                            owner,
                            name,
                            lifts: &[],
                            origin: None,
                        },
                    );
                }
                ChangeBody::Accept { invite, name } => {
                    let ChangeBody::Invite { by, to, lifts, .. } = &invite.body else {
                        continue;
                    };
                    let stay = StayId(invite.id().0);
                    if change.signer != *to || invite.signer == *to || all.contains_key(&stay) {
                        continue;
                    }
                    // Only the founder's first stay can bring back someone it removed.
                    let lifts = if *by == first { lifts.as_slice() } else { &[] };
                    all.insert(
                        stay,
                        Stay {
                            owner: *to,
                            name,
                            lifts,
                            origin: Some((*by, id)),
                        },
                    );
                    invited.entry(*by).or_default().push((stay, invite.signer));
                }
                ChangeBody::Leave { stays } => {
                    for stay in stays {
                        left.entry((change.signer, *stay)).or_insert(id);
                    }
                }
                _ => {}
            }
        }
        let founder = founder?;

        let mut removals: BTreeMap<PeerId, Vec<Removal<'_>>> = BTreeMap::new();
        for (id, change) in self.changes().filter(|(_, c)| c.signer == founder) {
            match &change.body {
                ChangeBody::Remove { target, keep, .. } if *target != founder => {
                    removals
                        .entry(*target)
                        .or_default()
                        .push(Removal { id, keep });
                }
                _ => {}
            }
        }

        // An invite counts when the stay that made it began, so walk from the founder's first
        // stay to the stays it invited, and on. Every stay has one inviter and is met once.
        let mut stays = Stays {
            founder,
            all,
            removals,
            left,
            begun: vec![first],
            living: BTreeSet::new(),
        };
        let mut met = 0;
        while let Some(&id) = stays.begun.get(met) {
            met += 1;
            let stay = &stays.all[&id];
            let guests = invited.get(&id).into_iter().flatten();
            let guests = guests
                .filter(|(guest, signer)| *signer == stay.owner && stays.keeps(stay, guest))
                .map(|(guest, _)| *guest)
                .collect::<Vec<_>>();
            let ended = stays.ended_by(stay).next().is_some();
            if !ended && !stays.left.contains_key(&(stay.owner, id)) {
                stays.living.insert(id);
            }
            stays.begun.extend(guests);
        }
        Some(stays)
    }

    fn changes(&self) -> impl Iterator<Item = (ChangeId, &Change)> {
        self.facts.iter().filter_map(|(id, fact)| match fact {
            Fact::Change(change) => Some((*id, change)),
            Fact::Record(_) => None,
        })
    }

    /// Each person's newest record, by its signed sequence. The generation gives no order: it is
    /// drawn at random on every recovery. Of two with the same sequence the smaller id wins.
    pub fn records(&self) -> BTreeMap<PeerId, &SignedRecord> {
        let mut newest: BTreeMap<PeerId, &SignedRecord> = BTreeMap::new();
        for fact in self.facts.values() {
            let Fact::Record(record) = fact else { continue };
            let held = newest.entry(signer(record)).or_insert(record);
            if position(record) > position(held) {
                *held = record;
            }
        }
        newest
    }
}

impl<'a> Stays<'a> {
    fn ended_by<'b>(&'b self, stay: &'b Stay<'a>) -> impl Iterator<Item = &'b Removal<'a>> {
        let removals = self.removals.get(&stay.owner).into_iter().flatten();
        removals.filter(|removal| !stay.lifts.contains(&removal.id))
    }

    /// Whether the invite of `stay` that began `guest` still counts.
    fn keeps(&self, stay: &Stay<'a>, guest: &StayId) -> bool {
        let mut ended_by = self.ended_by(stay).peekable();
        ended_by.peek().is_none() || ended_by.any(|removal| removal.keep.contains(guest))
    }

    /// One change that ended a stay. A `Remove` comes first, because it ends all of a person's.
    fn end(&self, id: StayId) -> Option<ChangeId> {
        let stay = self.all.get(&id)?;
        let removed = self.ended_by(stay).next().map(|removal| removal.id);
        let left = || self.left.get(&(stay.owner, id)).copied();
        removed.or_else(left).or_else(|| {
            // Its invite does not count any more, or one further back does not.
            let mut guest = id;
            while let Some((by, _)) = self.all.get(&guest)?.origin {
                let inviter = self.all.get(&by)?;
                if !self.keeps(inviter, &guest) {
                    return self.ended_by(inviter).next().map(|removal| removal.id);
                }
                guest = by;
            }
            None
        })
    }

    /// The changes that make a stay's own invite count, not those that make its inviter's count. An
    /// inviter whose own stay is over comes with what ended it.
    fn grounds(&self, id: StayId) -> impl Iterator<Item = ChangeId> {
        let origin = self.all[&id].origin.map(|(by, accept)| {
            let inviter = &self.all[&by];
            let mut ended_by = self.ended_by(inviter);
            let kept = ended_by.find(|removal| removal.keep.contains(&id));
            let left = self.left.get(&(inviter.owner, by)).copied();
            [Some(accept), left, kept.map(|removal| removal.id)]
        });
        origin.into_iter().flatten().flatten()
    }
}

/// The newest record of a person has the greatest.
fn position(record: &SignedRecord) -> (u64, Reverse<[u8; 32]>) {
    (record.seq, Reverse(record.hash))
}

fn signer(record: &SignedRecord) -> PeerId {
    PeerId(record.packet.public_key().to_bytes())
}

fn devices(record: &SignedRecord) -> BTreeSet<InstallationId> {
    let devices = record.record.devices.iter();
    devices.map(|d| d.installation_id).collect()
}

impl Roster {
    pub fn allows(&self, device: DeviceId) -> bool {
        self.people
            .get(&device.peer)
            .is_some_and(|person| person.devices.contains(&device.installation))
    }

    /// Every allowed device, sorted.
    pub fn devices(&self) -> Vec<DeviceId> {
        let mut devices: Vec<_> = self
            .people
            .iter()
            .flat_map(|(peer, person)| {
                person.devices.iter().map(|installation| DeviceId {
                    installation: *installation,
                    peer: *peer,
                })
            })
            .collect();
        devices.sort();
        devices
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use super::*;
    use crate::account::{
        AccountKeys, DeviceKind, Generation, IdentityRecord, RecordDevice, Secret32,
        derive_account, record_packet,
    };
    use crate::group::change::found_group;

    /// People by letter and stays by label. `O` founds the group and `G` is its first stay.
    #[derive(Clone)]
    struct Cast {
        group: GroupId,
        keys: Rc<BTreeMap<char, AccountKeys>>,
        labels: BTreeMap<&'static str, [u8; 32]>,
        invites: BTreeMap<&'static str, Change>,
        changes: Vec<Change>,
    }

    impl Cast {
        fn new() -> Self {
            let key = |c: char| {
                let seed = Secret32::from([c as u8; 32]);
                (c, derive_account(&seed).unwrap())
            };
            let keys: BTreeMap<_, _> = "OAMPXYZ".chars().map(key).collect();
            let (group, found) = found_group(&keys[&'O'], "O".into()).unwrap();
            Self {
                group,
                keys: Rc::new(keys),
                labels: BTreeMap::from([("G", group.0)]),
                invites: BTreeMap::new(),
                changes: vec![found],
            }
        }
        /// The owner invited A and M, and A invited P.
        fn base() -> Self {
            let mut c = Self::new();
            c.join("a", "G", 'A', 'O', &[]);
            c.join("m", "G", 'M', 'O', &[]);
            c.join("p", "a", 'P', 'A', &[]);
            c
        }
        fn peer(&self, who: char) -> PeerId {
            self.keys[&who].peer_id()
        }
        /// An unknown label is an id nobody has.
        fn id(&self, label: &str) -> [u8; 32] {
            self.labels.get(label).copied().unwrap_or([0xee; 32])
        }
        fn stays(&self, labels: &[&str]) -> Vec<StayId> {
            labels.iter().map(|l| StayId(self.id(l))).collect()
        }
        fn unique(&self) -> [u8; 16] {
            (self.changes.len() as u128).to_be_bytes()
        }
        fn sign(&mut self, who: char, body: ChangeBody) -> ChangeId {
            let change = Change::sign(self.group, &self.keys[&who], body).unwrap();
            let id = change.id();
            self.changes.push(change);
            id
        }
        fn invite(
            &mut self,
            label: &'static str,
            by: &str,
            to: char,
            signer: char,
            lifts: &[&str],
        ) {
            let body = ChangeBody::Invite {
                by: StayId(self.id(by)),
                to: self.peer(to),
                random: self.unique(),
                lifts: lifts.iter().map(|l| ChangeId(self.id(l))).collect(),
                expires_at_ms: 0,
            };
            let id = self.sign(signer, body);
            self.labels.insert(label, id.0);
            let change = self.changes.last().unwrap().clone();
            self.invites.insert(label, change);
        }
        fn accept(&mut self, label: &str, who: char, name: &str) -> ChangeId {
            let body = ChangeBody::Accept {
                invite: Box::new(self.invites[label].clone()),
                name: name.into(),
            };
            self.sign(who, body)
        }
        fn join(&mut self, label: &'static str, by: &str, to: char, signer: char, lifts: &[&str]) {
            self.invite(label, by, to, signer, lifts);
            self.accept(label, to, &to.to_string());
        }
        fn remove(&mut self, label: &'static str, target: char, keep: &[&str], signer: char) {
            let body = ChangeBody::Remove {
                target: self.peer(target),
                keep: self.stays(keep),
                random: self.unique(),
            };
            let id = self.sign(signer, body);
            self.labels.insert(label, id.0);
        }
        fn leave(&mut self, who: char, stays: &[&str]) {
            let stays = self.stays(stays);
            self.sign(who, ChangeBody::Leave { stays });
        }
        fn rename(&mut self, who: char, number: u64, title: &str) -> ChangeId {
            let title = title.into();
            self.sign(who, ChangeBody::Rename { number, title })
        }
        fn set(&self) -> ChangeSet {
            let mut set = ChangeSet::new(self.group);
            for change in &self.changes {
                assert!(set.insert(Fact::Change(change.clone())).unwrap());
            }
            set
        }
        fn letters(&self, roster: &Roster) -> String {
            let member = |c: &char| roster.people.contains_key(&self.peer(*c));
            self.keys.keys().copied().filter(member).collect()
        }
    }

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
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn pick<T: Copy>(&mut self, items: &[T]) -> T {
            items[self.below(items.len())]
        }
        fn shuffle<T>(&mut self, items: &mut [T]) {
            for i in (1..items.len()).rev() {
                items.swap(i, self.below(i + 1));
            }
        }
        /// Up to `most` different items, and at least `least`.
        fn some<T: Copy>(&mut self, items: &[T], least: usize, most: usize) -> Vec<T> {
            let mut items = items.to_vec();
            self.shuffle(&mut items);
            items.truncate(least + self.below(most - least + 1));
            items
        }
    }

    type Case = (&'static str, fn(&mut Cast), &'static str, bool);

    // The 26 cases of design section 14. Each row adds to `Cast::base` and names who is a member
    // then, and whether the group has an owner.
    const CASES: [Case; 26] = [
        ("plain group", |_| {}, "AMOP", true),
        ("removed", |c| c.remove("rm", 'M', &[], 'O'), "AOP", true),
        (
            "removed M accepts an old unused invite of the owner",
            |c| {
                c.join("m0", "G", 'M', 'O', &[]);
                c.remove("rm", 'M', &[], 'O');
            },
            "AOP",
            true,
        ),
        (
            "removed M invites itself",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.join("m2", "m", 'M', 'M', &[]);
            },
            "AOP",
            true,
        ),
        (
            "an accomplice re-invites M",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.join("m2", "a", 'M', 'A', &[]);
            },
            "AOP",
            true,
        ),
        (
            "an accomplice names the Remove",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.join("m2", "a", 'M', 'A', &["rm"]);
            },
            "AOP",
            true,
        ),
        (
            "M brings a second account",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.join("x", "m", 'X', 'M', &[]);
            },
            "AOP",
            true,
        ),
        (
            "M brings one through two accounts, and leaves",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.leave('M', &["m"]);
                c.join("x", "m", 'X', 'M', &[]);
                c.join("y", "x", 'Y', 'X', &[]);
            },
            "AOP",
            true,
        ),
        (
            "an invitee of M that the owner lists stays",
            |c| {
                c.join("y", "m", 'Y', 'M', &[]);
                c.remove("rm", 'M', &["y"], 'O');
            },
            "AOPY",
            true,
        ),
        (
            "M invited Y, Y invited Z, Y left, M removed: Z stays",
            |c| {
                c.join("y", "m", 'Y', 'M', &[]);
                c.join("z", "y", 'Z', 'Y', &[]);
                c.leave('Y', &["y"]);
                c.remove("rm", 'M', &["y"], 'O');
            },
            "AOPZ",
            true,
        ),
        (
            "two owner devices remove M, only one knew Y",
            |c| {
                c.join("y", "m", 'Y', 'M', &[]);
                c.remove("rm", 'M', &[], 'O');
                c.remove("rm2", 'M', &["y"], 'O');
            },
            "AOPY",
            true,
        ),
        (
            "the owner re-invites M",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.join("m2", "G", 'M', 'O', &["rm"]);
            },
            "AMOP",
            true,
        ),
        // Both removals name M and keep nothing. Without `random` they would be one change, which
        // the re-invite lifts, and M would stay.
        (
            "the owner re-invites M and removes it again",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.join("m2", "G", 'M', 'O', &["rm"]);
                c.remove("rm2", 'M', &[], 'O');
            },
            "AOP",
            true,
        ),
        (
            "a member re-invites M after that stay ended",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.join("m2", "G", 'M', 'O', &["rm"]);
                c.leave('M', &["m2"]);
                c.join("m3", "a", 'M', 'A', &[]);
            },
            "AOP",
            true,
        ),
        (
            "A leaves and P, whom it invited, stays",
            |c| c.leave('A', &["a"]),
            "MOP",
            true,
        ),
        (
            "A signs a second Leave and nobody else goes",
            |c| {
                c.leave('A', &["a"]);
                c.leave('A', &["a", "p", "m", "G"]);
            },
            "MOP",
            true,
        ),
        (
            "A comes back by P",
            |c| {
                c.leave('A', &["a"]);
                c.join("a2", "p", 'A', 'P', &[]);
            },
            "AMOP",
            true,
        ),
        (
            "P with two stays leaves both",
            |c| {
                c.join("p2", "G", 'P', 'O', &[]);
                c.leave('P', &["p", "p2"]);
            },
            "AMO",
            true,
        ),
        (
            "the owner leaves: no owner, everyone stays",
            |c| c.leave('O', &["G"]),
            "AMP",
            false,
        ),
        (
            "the owner leaves: its removals still count",
            |c| {
                c.remove("rm", 'M', &[], 'O');
                c.leave('O', &["G"]);
            },
            "AP",
            false,
        ),
        (
            "the owner returns as a plain member",
            |c| {
                c.leave('O', &["G"]);
                c.join("o2", "a", 'O', 'A', &[]);
            },
            "AMOP",
            false,
        ),
        (
            "a plain member signs a Remove",
            |c| c.remove("rx", 'M', &[], 'A'),
            "AMOP",
            true,
        ),
        (
            "someone else signs a Leave for P",
            |c| c.leave('A', &["p"]),
            "AMOP",
            true,
        ),
        (
            "someone else signs the Accept",
            |c| {
                c.invite("z", "a", 'Z', 'A', &[]);
                c.accept("z", 'A', "Z");
            },
            "AMOP",
            true,
        ),
        (
            "no Accept, no member",
            |c| c.invite("z", "a", 'Z', 'A', &[]),
            "AMOP",
            true,
        ),
        (
            "an Invite in the name of another's stay",
            |c| c.join("x", "a", 'X', 'M', &[]),
            "AMOP",
            true,
        ),
    ];

    #[test]
    fn design_cases() {
        let mut rng = Rng(1);
        for (name, add, members, owned) in CASES {
            let mut c = Cast::base();
            add(&mut c);
            for _ in 0..20 {
                let roster = c.set().roster();
                assert_eq!(c.letters(&roster), members, "{name}");
                assert_eq!(roster.people.len(), members.len(), "{name}");
                assert!(roster.owner == owned.then(|| c.peer('O')), "{name}");
                for (peer, person) in &roster.people {
                    assert!(*peer == c.peer(person.name.parse().unwrap()), "{name}");
                }
                rng.shuffle(&mut c.changes);
            }
        }
    }

    /// Adds what M, whom the owner removed, A, who may have left, and their other accounts X and
    /// Y care to sign.
    fn add_hostile(c: &mut Cast, rng: &mut Rng) {
        const NEW: [&str; 9] = ["h0", "h1", "h2", "h3", "h4", "h5", "h6", "h7", "h8"];
        const PEOPLE: [char; 6] = ['A', 'M', 'X', 'Y', 'P', 'O'];
        let mut stays = vec!["G", "a", "m", "p", "m0"];
        for label in &NEW[..1 + rng.below(NEW.len())] {
            let signer = rng.pick(&PEOPLE[..4]);
            match rng.below(100) {
                0..55 => {
                    let (by, to) = (rng.pick(&stays), rng.pick(&PEOPLE));
                    let lifts = rng.some(&["rm", "unknown"], 0, 2);
                    c.invite(label, by, to, signer, &lifts);
                    if PEOPLE[..4].contains(&to) && rng.below(10) < 8 {
                        c.accept(label, to, "h");
                    }
                    stays.push(label);
                }
                55..75 => {
                    let stays = rng.some(&stays, 1, stays.len());
                    c.leave(signer, &stays);
                }
                75..90 => {
                    let keep = rng.some(&stays, 0, 3);
                    c.remove("hostile remove", rng.pick(&PEOPLE), &keep, signer);
                }
                _ => {
                    let label = rng.pick(&stays[1..]);
                    c.accept(label, signer, "h");
                }
            }
        }
    }

    #[test]
    fn random_hostile_sets_hold() {
        let mut rng = Rng(7);
        let mut start = Cast::base();
        start.join("m0", "G", 'M', 'O', &[]);
        start.remove("rm", 'M', &[], 'O');
        let mut second_accounts = 0;
        for round in 0..20_000 {
            let mut c = start.clone();
            if round % 2 == 0 {
                c.leave('A', &["a"]);
            }
            let honest = c.changes.len();
            add_hostile(&mut c, &mut rng);
            // The same change may be made twice, so the inserts are not asserted to be new.
            let roster_of = |changes: &[Change]| {
                let mut set = ChangeSet::new(c.group);
                for change in changes {
                    set.insert(Fact::Change(change.clone())).unwrap();
                }
                set.roster()
            };
            let roster = roster_of(&c.changes);
            let members = c.letters(&roster);
            assert!(!members.contains('M'), "round {round}: M is back");
            for who in ['O', 'P'] {
                assert!(members.contains(who), "round {round}: {who} is gone");
            }
            assert!(roster.owner == Some(c.peer('O')), "round {round}");
            let accepted: BTreeSet<_> = c
                .changes
                .iter()
                .filter_map(|change| match &change.body {
                    ChangeBody::Accept { invite, .. } => {
                        Some((change.signer, StayId(invite.id().0)))
                    }
                    ChangeBody::Found { .. } => Some((change.signer, StayId(c.group.0))),
                    _ => None,
                })
                .collect();
            for (peer, person) in &roster.people {
                let own = person.stays.iter().all(|s| accepted.contains(&(*peer, *s)));
                assert!(own, "round {round}: a stay its member never accepted");
            }
            // A was a member and never removed, so only A can bring X or Y in.
            if members.contains(['X', 'Y']) {
                second_accounts += 1;
                let by_a = c.changes[honest..].iter().any(|change| {
                    change.signer == c.peer('A')
                        && matches!(change.body, ChangeBody::Invite { to, .. }
                            if to == c.peer('X') || to == c.peer('Y'))
                });
                assert!(by_a, "round {round}: a second account came in without A");
            }
            let mut shuffled = c.changes.clone();
            rng.shuffle(&mut shuffled);
            assert!(
                roster_of(&shuffled) == roster,
                "round {round}: order matters"
            );
        }
        assert!(
            second_accounts > 100,
            "the sets are too tame: {second_accounts}"
        );
    }

    /// A state reflects the `first` changes, and everybody who is a member by them has a leaf. All
    /// others by all changes ask for one. Checks that a Commit which names what `needed` says, or
    /// that and some of the rest, allows whom all changes allow. Returns how many are needed.
    fn few_decide(c: &Cast, first: usize) -> usize {
        let set_of = |changes: &[Change]| {
            let mut set = ChangeSet::new(c.group);
            for change in changes {
                set.insert(Fact::Change(change.clone())).unwrap();
            }
            set
        };
        let (before, all) = (set_of(&c.changes[..first]), set_of(&c.changes));
        let devices = |roster: &Roster| -> Vec<_> {
            let peers = roster.people.keys();
            let device = |peer: &PeerId| DeviceId {
                installation: InstallationId([1; 32]),
                peer: *peer,
            };
            peers.map(device).collect()
        };
        let (leaves, asked) = (devices(&before.roster()), devices(&all.roster()));
        let held = before.reflectable();
        let order = all.by_need(&held, &leaves, &asked);
        let mut sorted = order.clone();
        sorted.sort();
        assert!(sorted == all.unreflected(&held));

        let needed = all.needed(&all.stays().unwrap(), &held, &leaves, &asked);
        let needed = needed.into_iter().collect::<BTreeSet<_>>().len();
        let now = all.roster().people;
        for named in needed..=order.len() {
            let ids: Vec<_> = held.iter().chain(&order[..named]).copied().collect();
            let then = all.pick(&ids).ok().unwrap().roster().people;
            for DeviceId { peer, .. } in leaves.iter().chain(&asked) {
                assert_eq!(then.contains_key(peer), now.contains_key(peer));
            }
        }
        needed
    }

    #[test]
    fn a_few_changes_decide_about_everyone_at_hand() {
        let mut rng = Rng(11);
        let mut most = 0;
        for _ in 0..1_000 {
            let mut c = Cast::base();
            c.join("m0", "G", 'M', 'O', &[]);
            add_hostile(&mut c, &mut rng);
            let first = c.changes.len();
            for _ in 0..4 {
                add_hostile(&mut c, &mut rng);
                // The founder's devices do not all know the same invites.
                let who = rng.pick(&['A', 'M', 'P', 'X', 'Y']);
                let keep = rng.some(&["p", "h0", "h1", "h2", "h3", "h4"], 0, 6);
                if rng.below(3) == 0 {
                    c.remove("rm", who, &keep, 'O');
                }
                if rng.below(3) == 0 {
                    c.join("back", "G", who, 'O', &["rm"]);
                }
            }
            most = most.max(few_decide(&c, first));
        }
        assert!(most > 4, "the sets are too tame: {most}");
    }

    /// A came back, invited X and left again. What lets X in must not bring A back.
    #[test]
    fn an_inviter_that_left_is_not_brought_back() {
        let mut c = Cast::base();
        let first = c.changes.len();
        c.leave('A', &["a"]);
        c.join("a2", "G", 'A', 'O', &[]);
        c.join("x", "a2", 'X', 'A', &[]);
        c.leave('A', &["a2"]);
        assert_eq!(few_decide(&c, first), 4);
        for _ in 0..50 {
            let stays = vec![StayId([c.changes.len() as u8; 32])];
            c.sign('A', ChangeBody::Leave { stays });
        }
        assert_eq!(few_decide(&c, first), 4);
    }

    #[test]
    fn the_founder_cannot_be_removed() {
        let mut c = Cast::base();
        c.remove("ro", 'O', &[], 'O');
        let roster = c.set().roster();
        assert_eq!(c.letters(&roster), "AMOP");
        assert!(roster.owner == Some(c.peer('O')));
    }

    // Else a member could keep a spare stay that its `Leave` does not name.
    #[test]
    fn nobody_invites_themselves() {
        let mut c = Cast::base();
        c.join("a2", "a", 'A', 'A', &[]);
        c.leave('A', &["a"]);
        assert_eq!(c.letters(&c.set().roster()), "MOP");
    }

    #[test]
    fn a_chain_of_5000_invites_ends() {
        const LABELS: [&str; 2] = ["odd", "even"];
        let mut c = Cast::new();
        c.join("even", "G", 'A', 'O', &[]);
        for i in 1..5000 {
            let (to, signer) = if i % 2 == 1 { ('M', 'A') } else { ('A', 'M') };
            c.join(LABELS[(i + 1) % 2], LABELS[i % 2], to, signer, &[]);
        }
        let roster = c.set().roster();
        let stays = |who| roster.people[&c.peer(who)].stays.len();
        assert_eq!((stays('O'), stays('A'), stays('M')), (1, 2500, 2500));
    }

    #[test]
    fn two_accepts_of_one_invite_give_one_stay_and_one_name() {
        let mut c = Cast::new();
        c.invite("m", "G", 'M', 'O', &[]);
        let first = c.accept("m", 'M', "Mina");
        let second = c.accept("m", 'M', "Minjun");
        let name = if first < second { "Mina" } else { "Minjun" };
        for _ in 0..2 {
            let roster = c.set().roster();
            let person = &roster.people[&c.peer('M')];
            assert_eq!(person.name, name);
            assert!(person.stays == c.stays(&["m"]).into_iter().collect());
            c.changes.reverse();
        }
    }

    // The founder can sign its Found again with another name, and the group id stays the same.
    #[test]
    fn two_founds_give_one_founder_and_one_name() {
        let mut c = Cast::new();
        let ChangeBody::Found { random, .. } = c.changes[0].body.clone() else {
            panic!("not a Found");
        };
        let first = c.changes[0].id();
        let name = "Olive".to_string();
        let second = c.sign('O', ChangeBody::Found { random, name });
        let name = if first < second { "O" } else { "Olive" };
        for _ in 0..2 {
            let roster = c.set().roster();
            assert_eq!(roster.people[&c.peer('O')].name, name);
            assert_eq!(roster.people.len(), 1);
            c.changes.reverse();
        }
    }

    /// The founder removes A. Those come first whom A's invites still hold in the group.
    #[test]
    fn whom_a_person_invited_is_named_with_the_needed_ones_first() {
        let mut c = Cast::base();
        c.join("y", "a", 'Y', 'A', &[]);
        c.join("x", "a", 'X', 'A', &[]);
        c.join("z", "x", 'Z', 'X', &[]);
        c.leave('Y', &["y"]);
        c.leave('X', &["x"]);
        // Nobody took this one up.
        c.invite("m2", "a", 'M', 'A', &[]);
        let invited = c.set().invited_by(c.peer('A'));
        let needed: BTreeSet<_> = invited[..2].iter().copied().collect();
        assert_eq!(needed, c.stays(&["p", "x"]).into_iter().collect());
        assert_eq!(invited[2..], c.stays(&["y"])[..]);
        assert!(c.set().invited_by(c.peer('M')).is_empty());

        c.remove("r", 'A', &["p", "x"], 'O');
        assert_eq!(c.letters(&c.set().roster()), "MOPZ");
    }

    /// A device that is coming in may have the `Found` last, and must know that its person left.
    #[test]
    fn a_person_is_out_by_its_own_word_without_the_found() {
        let mut c = Cast::base();
        c.changes.remove(0);
        let own = |c: &Cast| c.set().stays_of(c.peer('A'));
        assert!(!own(&c).is_out());
        c.leave('A', &["a"]);
        assert!(own(&c).is_out());
        assert!(c.set().accepts(c.peer('A')).is_empty());
        c.join("a2", "G", 'A', 'O', &[]);
        assert!(!own(&c).is_out());
        assert_eq!(own(&c).over, c.stays(&["a"]).into_iter().collect());
        assert!(!c.set().stays_of(c.peer('Z')).is_out(), "never was in");
    }

    #[test]
    fn a_name_is_the_one_of_the_smallest_living_stay() {
        let mut c = Cast::new();
        for (label, name) in [("one", "One"), ("two", "Two")] {
            c.invite(label, "G", 'M', 'O', &[]);
            c.accept(label, 'M', name);
        }
        let name = |c: &Cast| c.set().roster().people[&c.peer('M')].name.clone();
        let (small, small_name, other_name) = if c.id("one") < c.id("two") {
            ("one", "One", "Two")
        } else {
            ("two", "Two", "One")
        };
        assert_eq!(name(&c), small_name);
        c.leave('M', &[small]);
        assert_eq!(name(&c), other_name);
    }

    #[test]
    fn without_its_found_a_group_has_nobody() {
        let mut c = Cast::base();
        c.changes.remove(0);
        assert!(c.set().roster() == Roster::default());
    }

    fn record(
        c: &Cast,
        who: char,
        generation: u8,
        issued_at: u64,
        seq: u64,
        devices: &[u8],
    ) -> Fact {
        let record = IdentityRecord {
            generation: Generation([generation; 16]),
            issued_at,
            expires_at: issued_at + 100,
            devices: devices
                .iter()
                .map(|d| RecordDevice {
                    installation_id: InstallationId([*d; 32]),
                    transport_public_key: [*d; 32],
                    kind: DeviceKind::Desktop,
                })
                .collect(),
        };
        let packet = record_packet(&c.keys[&who], &record, seq).unwrap();
        Fact::Record(SignedRecord::new(packet, c.peer(who)).unwrap())
    }

    fn device(c: &Cast, who: char, installation: u8) -> DeviceId {
        DeviceId {
            installation: InstallationId([installation; 32]),
            peer: c.peer(who),
        }
    }

    #[test]
    fn newest_record_gives_the_devices() {
        let c = Cast::base();
        let check = |facts: [&Fact; 3], winner: &Fact, installation: u8| {
            for order in [
                [0, 1, 2],
                [0, 2, 1],
                [1, 0, 2],
                [1, 2, 0],
                [2, 0, 1],
                [2, 1, 0],
            ] {
                let mut set = c.set();
                for i in order {
                    assert!(set.insert(facts[i].clone()).unwrap());
                    assert!(!set.insert(facts[i].clone()).unwrap());
                }
                assert!(set.roster().devices() == [device(&c, 'A', installation)]);
                let kept = set.reflectable();
                for fact in facts {
                    assert_eq!(kept.contains(&fact.id()), fact.id() == winner.id());
                }
            }
        };
        // A recovery draws a new random generation, and its clock may be behind.
        let old = record(&c, 'A', 9, 900, 10, &[1]);
        let same_second = record(&c, 'A', 9, 900, 11, &[2]);
        for issued_at in [900, 100] {
            let recovered = record(&c, 'A', 1, issued_at, 12, &[3]);
            check([&old, &same_second, &recovered], &recovered, 3);
        }

        let tied = [4, 5].map(|d| record(&c, 'A', d, 900 + u64::from(d), 11, &[d]));
        let smaller = usize::from(tied[1].id() < tied[0].id());
        check([&old, &tied[0], &tied[1]], &tied[smaller], [4, 5][smaller]);
    }

    #[test]
    fn only_a_members_own_devices_are_allowed() {
        let mut c = Cast::base();
        c.remove("rm", 'M', &[], 'O');
        let mut set = c.set();
        for (who, devices) in [('A', [1, 4]), ('P', [2, 3]), ('M', [5, 6]), ('Z', [7, 8])] {
            set.insert(record(&c, who, 1, 900, 1, &devices)).unwrap();
        }
        let roster = set.roster();
        let all = [('A', 1), ('P', 2), ('P', 3), ('A', 4)].map(|(who, d)| device(&c, who, d));
        assert!(roster.devices() == all);
        assert!(all.iter().all(|d| roster.allows(*d)));
        for (who, d) in [('A', 2), ('M', 5), ('Z', 7), ('O', 1)] {
            assert!(!roster.allows(device(&c, who, d)), "{who}{d}");
        }
    }

    /// What a device that comes in knows of who knew its queue, which it made at second 900.
    #[test]
    fn whoever_may_have_gone_leaves_a_trace() {
        let base = Cast::base();
        let lost = |c: &Cast, records: &[Fact]| {
            let mut set = c.set();
            for record in records {
                set.insert(record.clone()).unwrap();
            }
            set.may_have_lost_some(&set.roster(), 900_500)
        };
        let old = record(&base, 'A', 1, 800, 1, &[1, 2]);
        assert!(!lost(&base, &[]));
        assert!(!lost(&base, std::slice::from_ref(&old)));
        // A person, and what is known of somebody who never was one.
        let mut smaller = base.clone();
        smaller.remove("rm", 'M', &[], 'O');
        assert!(lost(&smaller, &[]));
        assert!(!lost(&base, &[record(&base, 'Z', 1, 901, 1, &[7])]));
        // A device, whether the record that had it is here or not.
        let less = record(&base, 'A', 1, 850, 2, &[1]);
        assert!(lost(&base, &[old, less.clone()]));
        assert!(!lost(&base, &[less]));
        assert!(lost(&base, &[record(&base, 'A', 1, 901, 2, &[1])]));
    }

    /// The older record comes last.
    #[test]
    fn a_device_that_came_and_went_leaves_a_trace() {
        let mut base = Cast::base();
        let Fact::Record(more) = record(&base, 'A', 1, 800, 2, &[1, 2]) else {
            unreachable!()
        };
        let first = record(&base, 'A', 1, 700, 1, &[1]);
        let (less, daily) = (
            record(&base, 'A', 1, 900, 3, &[1]),
            record(&base, 'A', 1, 990, 4, &[1]),
        );
        let had_more = |c: &Cast, records: &[&Fact], since| {
            let mut set = c.set();
            for record in records {
                set.insert((*record).clone()).unwrap();
            }
            set.had_more(&more, &set.roster(), since)
        };
        assert!(had_more(&base, &[&first, &less], 900_500));
        // A queue from after that is not known to the device, whatever is signed every day.
        assert!(!had_more(&base, &[&first, &less, &daily], 901_000));
        // The device is in, or the person is not.
        assert!(!had_more(&base, &[&first], 0));
        let still = record(&base, 'A', 1, 900, 3, &[1, 2]);
        assert!(!had_more(&base, &[&still], 0));
        base.remove("rm", 'A', &[], 'O');
        assert!(!had_more(&base, &[&less], 0));
    }

    #[test]
    fn title_is_the_highest_rename_and_ties_take_the_smaller_id() {
        let mut c = Cast::base();
        assert_eq!(c.set().roster().title, "");
        let first = c.rename('O', 2, "Trip");
        let second = c.rename('O', 2, "Picnic");
        c.rename('A', 9, "Not the founder's");
        let title = if first < second { "Trip" } else { "Picnic" };
        assert_eq!(c.set().roster().title, title);
        c.rename('O', 3, "Hike");
        assert_eq!(c.set().roster().title, "Hike");
        c.changes.reverse();
        assert_eq!(c.set().roster().title, "Hike");
    }

    #[test]
    fn a_record_is_reflected_when_its_devices_change() {
        let mut c = Cast::base();
        c.rename('O', 1, "Trip");
        let mut set = c.set();
        let first = record(&c, 'A', 1, 100, 10, &[1]);
        set.insert(first.clone()).unwrap();
        let mut held = set.unreflected(&[]);
        assert!(held == set.reflectable() && held.contains(&first.id()));

        let next = |set: &mut ChangeSet, who, seq, devices: &[u8]| {
            let record = record(&c, who, 1, 100, seq, devices);
            set.insert(record.clone()).unwrap();
            record.id()
        };
        next(&mut set, 'A', 11, &[1]);
        next(&mut set, 'X', 11, &[2]);
        assert_eq!(
            set.unreflected(&held),
            [],
            "the same devices, and no member"
        );
        let changed = next(&mut set, 'A', 12, &[1, 3]);
        assert_eq!(set.unreflected(&held), [changed]);
        held.push(changed);
        held.sort();
        assert_eq!(set.unreflected(&held), []);
    }

    #[test]
    fn a_rename_is_not_reflected() {
        let mut c = Cast::base();
        let mut ids: Vec<_> = c.changes.iter().map(Change::id).collect();
        ids.sort();
        c.rename('O', 1, "Trip");
        assert!(c.set().reflectable() == ids);
    }

    #[test]
    fn a_missing_id_is_named() {
        let mut c = Cast::base();
        let before: Vec<_> = c.changes.iter().map(Change::id).collect();
        c.remove("rm", 'M', &[], 'O');
        let set = c.set();
        let Ok(picked) = set.pick(&before) else {
            panic!("every id is here");
        };
        assert_eq!(c.letters(&picked.roster()), "AMOP");
        assert_eq!(c.letters(&set.roster()), "AOP");
        let (gone, lost) = (ChangeId([1; 32]), ChangeId([2; 32]));
        let missing = set.pick(&[gone, before[0], lost]).err();
        assert!(missing == Some(vec![gone, lost]));
    }
}

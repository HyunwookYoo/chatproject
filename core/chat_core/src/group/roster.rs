//! Who is a member (design 6.2). [`ChangeSet::roster`] is the only place that decides it, and it
//! uses nothing but the facts: devices with the same facts get the same roster in any order.
//!
//! Nothing but what counts ([`ChangeSet::counting`]) has an effect on it, so nothing else is kept.
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use super::change::{Change, ChangeBody, Fact, revoke_id};
use super::{ChangeId, DeviceId, GroupId, MAX_REVOKES, R, StayId, invalid};
use crate::account::{InstallationId, PeerId, RecordDevice, RevokeIntent, SignedRecord};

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

/// What gives the devices of one person: of all its facts, those that count.
#[derive(Default)]
pub struct Listing<'a> {
    /// The one with the greatest [`rank`].
    pub record: Option<&'a SignedRecord>,
    pub revokes: Vec<&'a RevokeIntent>,
}
impl<'a> Listing<'a> {
    fn of(
        records: impl IntoIterator<Item = &'a SignedRecord>,
        revokes: impl IntoIterator<Item = &'a RevokeIntent>,
    ) -> Self {
        let revokes = newest_revokes(revokes);
        let out = revokes.iter().map(|r| r.target_installation).collect();
        let record = records.into_iter().max_by_key(|record| rank(record, &out));
        Self { record, revokes }
    }

    fn revoke(&self, installation: InstallationId) -> Option<&'a RevokeIntent> {
        let mut revokes = self.revokes.iter().copied();
        revokes.find(|revoke| revoke.target_installation == installation)
    }

    /// The revokes first: a record alone may let a revoked device in.
    pub fn ids(&self) -> Vec<ChangeId> {
        let revokes = self.revokes.iter().map(|revoke| revoke_id(revoke));
        let record = self.record.map(|record| ChangeId(record.hash));
        revokes.chain(record).collect()
    }

    /// `None` without a record.
    pub fn devices(&self) -> Option<Vec<&'a RecordDevice>> {
        let devices = self.record?.record.devices.iter();
        let mine = devices.filter(|device| self.revoke(device.installation_id).is_none());
        Some(mine.collect())
    }
}

/// Those of one person that count: one for each installation, and the newest [`MAX_REVOKES`] of
/// them. Of two from one second the smaller id counts.
pub fn newest_revokes<'a>(
    revokes: impl IntoIterator<Item = &'a RevokeIntent>,
) -> Vec<&'a RevokeIntent> {
    let mut newest: Vec<_> = revokes.into_iter().collect();
    newest.sort_by_cached_key(|revoke| (Reverse(revoke.issued_at), revoke_id(revoke)));
    let mut met = BTreeSet::new();
    newest.retain(|revoke| met.insert(revoke.target_installation));
    newest.truncate(MAX_REVOKES);
    newest
}

/// The devices that each person revoked.
pub type Revoked = BTreeMap<PeerId, BTreeSet<InstallationId>>;
pub fn revoked<'a>(revokes: impl IntoIterator<Item = &'a RevokeIntent>) -> Revoked {
    let mut revoked = Revoked::new();
    for revoke in revokes {
        let of_person = revoked.entry(revoke.peer_id).or_default();
        of_person.insert(revoke.target_installation);
    }
    revoked
}

/// The greatest of a person's records counts. One that lists a `revoked` device comes after all
/// that do not, however new it is, as the lost device can sign its old list again. The generation
/// gives no order: it is drawn at random on every recovery. Of two with the same sequence the
/// smaller id wins.
pub fn rank(
    record: &SignedRecord,
    revoked: &BTreeSet<InstallationId>,
) -> (bool, u64, Reverse<[u8; 32]>) {
    let clean = devices(record).is_disjoint(revoked);
    (clean, record.seq, Reverse(record.hash))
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
    found: ChangeId,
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

    /// What has an effect: of all others the roster is the same with and without them, and so is what
    /// counts. Without the `Found` that is nothing. A stay below somebody who was removed did not begin,
    /// so all that a removed person made up stops to count, with what the made-up people signed.
    pub fn counting(&self) -> BTreeSet<ChangeId> {
        let Some(stays) = self.stays() else {
            return BTreeSet::new();
        };
        let mut ids = BTreeSet::from([stays.found]);
        ids.extend(stays.removals.values().flatten().map(|removal| removal.id));
        ids.extend(self.title(stays.founder).map(|(id, _)| id));
        let listings = self.listings();
        for id in &stays.begun {
            let stay = &stays.all[id];
            ids.extend(stay.origin.map(|(_, accept)| accept));
            ids.extend(stays.left.get(&(stay.owner, *id)));
            ids.extend(listings.get(&stay.owner).into_iter().flat_map(Listing::ids));
        }
        ids
    }

    /// What a device of `person` keeps. It says of the group what all facts say.
    pub fn kept_by(&self, person: PeerId) -> BTreeSet<ChangeId> {
        let mut ids = self.counting();
        ids.extend(self.own(person));
        ids
    }
    /// What the devices of `person` keep although it may not count: the changes that the person signed,
    /// and the stays that led to its own, with the `Leave`s that ended them. Somebody who was removed may
    /// be the one who invited it, and another `Remove` can still keep it. Then nobody else may have what
    /// makes it count, or what keeps an inviter out who left.
    fn own(&self, person: PeerId) -> BTreeSet<ChangeId> {
        let (mut ids, mut ways) = (BTreeSet::new(), Vec::new());
        let (mut accepts, mut left) = (BTreeMap::new(), BTreeMap::new());
        for (id, change) in self.changes() {
            let own = change.signer == person;
            ids.extend(own.then_some(id));
            if let Some((stay, invite)) = begun_by(change) {
                ways.extend(own.then_some(invite.by));
                let accept = (id, change.signer, invite.by);
                accepts.entry(stay).or_insert(accept);
            }
            if let ChangeBody::Leave { stays } = &change.body {
                for stay in stays {
                    left.entry((change.signer, *stay)).or_insert(id);
                }
            }
        }
        while let Some(stay) = ways.pop() {
            if let Some((id, owner, by)) = accepts.remove(&stay) {
                ids.insert(id);
                ids.extend(left.get(&(owner, stay)));
                ways.push(by);
            }
        }
        ids.extend(self.listings().get(&person).into_iter().flat_map(Listing::ids));
        ids
    }

    /// The sorted ids that an MLS state can reflect: all that count but the `Rename`.
    pub fn reflectable(&self) -> Vec<ChangeId> {
        let mut ids = self.counting();
        ids.retain(|id| !self.is_rename(id));
        ids.into_iter().collect()
    }
    fn is_rename(&self, id: &ChangeId) -> bool {
        let body = match &self.facts[id] {
            Fact::Change(change) => &change.body,
            _ => return false,
        };
        matches!(body, ChangeBody::Rename { .. })
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.facts.len()
    }
    pub fn ids(&self) -> impl Iterator<Item = ChangeId> {
        self.facts.keys().copied()
    }

    /// All ids, each after what it needs to count, so that a device which takes them in this order never
    /// has many that wait. The revokes come before the records: an old list alone may let a revoked
    /// device in.
    pub fn in_order(&self) -> Vec<ChangeId> {
        let stays = self.stays();
        let begun = stays.iter().flat_map(|stays| {
            let origin = stays.begun.iter().map(|id| stays.all[id].origin);
            origin.enumerate()
        });
        let begun = begun.filter_map(|(at, origin)| Some((origin?.1, at)));
        let begun: BTreeMap<_, _> = begun.collect();
        let place = |(id, fact): (&ChangeId, &Fact)| match fact {
            Fact::Change(change) => match change.body {
                ChangeBody::Found { .. } => (0, 0),
                ChangeBody::Remove { .. } => (1, 0),
                ChangeBody::Accept { .. } => (2, begun.get(id).copied().unwrap_or(usize::MAX)),
                _ => (3, 0),
            },
            Fact::Revoke(_) => (4, 0),
            Fact::Record(_) => (5, 0),
        };
        let mut ids: Vec<_> = self.facts.iter().map(|fact| (place(fact), *fact.0)).collect();
        ids.sort();
        ids.into_iter().map(|(_, id)| id).collect()
    }

    pub fn contains(&self, id: ChangeId) -> bool {
        self.facts.contains_key(&id)
    }

    /// Whether somebody may have been in the group after `since`, in milliseconds, who is not in it `now`,
    /// or a device. When somebody went is not known, nor which devices a newer record leaves out.
    pub fn may_have_lost_some(&self, now: &Roster, since: u64) -> bool {
        self.facts.values().any(|fact| match fact {
            // Whoever a `Remove` ended may have left no other trace, as the person is back or came by one who is.
            Fact::Change(change) => {
                matches!(change.body, ChangeBody::Remove { .. })
                    || !now.people.contains_key(&change.signer)
            }
            Fact::Record(record) => {
                let person = now.people.get(&signer(record));
                person.is_some_and(|person| {
                    record.record.issued_at > since / 1_000
                        || !devices(record).is_subset(&person.devices)
                })
            }
            Fact::Revoke(revoke) => {
                now.people.contains_key(&revoke.peer_id) && revoke.issued_at > since / 1_000
            }
        })
    }

    /// The person's record that counts.
    pub fn record(&self, person: PeerId) -> Option<&SignedRecord> {
        self.listings().remove(&person)?.record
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

    /// What everybody goes by who is in the group, was in it or wanted in. Whoever is out goes by the
    /// name for its newest invite.
    pub fn names(&self) -> BTreeMap<PeerId, String> {
        let mut newest = BTreeMap::new();
        for (id, change) in self.changes() {
            let (at, name) = match &change.body {
                ChangeBody::Found { name, .. } => (None, name),
                ChangeBody::Accept { invite, name } => match invite.body {
                    ChangeBody::Invite { expires_at_ms, .. } => (Some(expires_at_ms), name),
                    _ => continue,
                },
                _ => continue,
            };
            let known = newest.entry(change.signer).or_insert((at, id, name));
            *known = (*known).max((at, id, name));
        }
        let names = newest.into_iter();
        let mut names: BTreeMap<_, _> = names.map(|(who, (_, _, n))| (who, n.clone())).collect();
        let people = self.roster().people.into_iter();
        names.extend(people.map(|(peer, person)| (peer, person.name)));
        names
    }

    /// The `Leave`s of a person.
    pub fn leaves(&self, person: PeerId) -> impl Iterator<Item = &Change> {
        self.changes()
            .map(|(_, change)| change)
            .filter(move |c| c.signer == person && matches!(c.body, ChangeBody::Leave { .. }))
    }

    /// Whether this ends a stay of its signer that is here, and no `Leave` here does.
    pub fn is_first_leave(&self, leave: &Change) -> bool {
        let (ChangeBody::Leave { stays: ends }, Some(stays)) = (&leave.body, self.stays()) else {
            return false;
        };
        ends.iter().any(|id| {
            let own = stays.all.get(id).is_some_and(|stay| stay.owner == leave.signer);
            own && !stays.left.contains_key(&(leave.signer, *id))
        })
    }

    /// The accepted invites of a person that brought in somebody of `here`, for the `keep` of a `Remove`.
    /// Those of people who left are among them, as others may have come by an invite of theirs. If there
    /// are too many for one `Remove`, those come first that one stay of each depends on. So nobody can
    /// keep the founder from removing them.
    pub fn invited_by(&self, person: PeerId, here: &BTreeSet<PeerId>) -> Vec<StayId> {
        let Some(stays) = self.stays() else {
            return Vec::new();
        };
        let origin = |id: &StayId| stays.all[id].origin.map(|(by, _)| by);
        let theirs = |id: &StayId| origin(id).is_some_and(|by| stays.all[&by].owner == person);
        let mut met = BTreeSet::from([person]);
        let living = stays.begun.iter().filter(|id| stays.living.contains(id));
        let living = living.filter(|id| here.contains(&stays.all[id].owner));
        let (firsts, others): (Vec<&StayId>, Vec<&StayId>) =
            living.partition(|id| met.insert(stays.all[id].owner));
        let (mut order, mut seen) = (Vec::new(), BTreeSet::new());
        for id in firsts.into_iter().chain(others) {
            let mut at = Some(*id);
            while let Some(id) = at.filter(|id| seen.insert(*id)) {
                order.extend(theirs(&id).then_some(id));
                at = origin(&id);
            }
        }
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

    /// The stay with which a person was in the group for the first time.
    pub fn first_stay(&self, person: PeerId) -> Option<StayId> {
        let found = |(_, change): (ChangeId, &Change)| {
            change.signer == person && matches!(change.body, ChangeBody::Found { .. })
        };
        if self.changes().any(found) {
            return Some(StayId(self.group.0));
        }
        let invites = self.taken_up(person).filter_map(|invite| match invite.body {
            ChangeBody::Invite { expires_at_ms, .. } => Some((expires_at_ms, invite.id())),
            _ => None,
        });
        invites.min().map(|(_, id)| StayId(id.0))
    }

    /// The sorted ids that a Commit adds to a state that reflects `held`. A record comes with it
    /// only when the member's devices are others without it, because each device signs a new one
    /// every day.
    pub fn unreflected(&self, held: &[ChangeId]) -> Vec<ChangeId> {
        let known = |id: &ChangeId| held.binary_search(id).is_ok();
        let mut reflected = Self::new(self.group);
        let people = self.roster().people;
        let mut listings = self.listings();
        listings.retain(|person, _| people.contains_key(person));
        let revokes = listings.values().flat_map(|listing| &listing.revokes);
        let mut ids: Vec<_> = revokes.map(|revoke| revoke_id(revoke)).collect();
        let new: BTreeSet<_> = ids.iter().copied().collect();
        let facts = self.facts.iter();
        let facts = facts.filter(|(id, _)| known(id) || new.contains(id));
        reflected.facts = facts.map(|(id, fact)| (*id, fact.clone())).collect();
        let reflected = reflected.listings();
        let news = listings.iter().filter(|(person, listing)| {
            let old = reflected.get(person).and_then(Listing::devices);
            old != listing.devices()
        });
        let news = news.filter_map(|(_, listing)| listing.record);
        ids.extend(news.map(|record| ChangeId(record.hash)));
        let counting = self.reflectable().into_iter();
        ids.extend(counting.filter(|id| matches!(self.facts[id], Fact::Change(_))));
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
        let (before, listings) = (before.roster().people, self.listings());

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
            ids.extend(listings.get(person).into_iter().flat_map(Listing::ids));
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

    /// What tells a device that it is out: what ended its person's stays or, when the person is still
    /// in, that person's revoke of it, and the record that counts if it does not name the device.
    pub fn ends(&self, device: DeviceId) -> Vec<ChangeId> {
        let Some(stays) = self.stays() else {
            return Vec::new();
        };
        let own = stays.all.iter().filter(|stay| stay.1.owner == device.peer);
        let own: Vec<_> = own.map(|stay| *stay.0).collect();
        if !own.iter().any(|id| stays.living.contains(id)) {
            return own.into_iter().filter_map(|id| stays.end(id)).collect();
        }
        let listing = self.listings().remove(&device.peer).unwrap_or_default();
        let revoke = listing.revoke(device.installation).map(revoke_id);
        let record = listing.record;
        let record = record.filter(|record| !devices(record).contains(&device.installation));
        let record = record.map(|record| ChangeId(record.hash));
        revoke.into_iter().chain(record).collect()
    }

    pub fn roster(&self) -> Roster {
        let Some(stays) = self.stays() else {
            return Roster::default();
        };
        let title = self.title(stays.founder);
        let listings = self.listings();
        let mut people = BTreeMap::new();
        for id in &stays.living {
            let stay = &stays.all[id];
            let person = people.entry(stay.owner).or_insert_with(|| Person {
                name: stay.name.to_owned(),
                stays: BTreeSet::new(),
                devices: listings
                    .get(&stay.owner)
                    .and_then(Listing::devices)
                    .map(|devices| devices.iter().map(|d| d.installation_id).collect())
                    .unwrap_or_default(),
            });
            person.stays.insert(*id);
        }
        let first = StayId(self.group.0);
        Roster {
            people,
            owner: stays.living.contains(&first).then_some(stays.founder),
            title: title.map(|(_, title)| title.to_owned()).unwrap_or_default(),
        }
    }
    /// The founder's `Rename` that counts.
    fn title(&self, founder: PeerId) -> Option<(ChangeId, &str)> {
        let renames = self.changes().filter(|(_, c)| c.signer == founder);
        let renames = renames.filter_map(|(id, change)| match &change.body {
            ChangeBody::Rename { number, title } => Some((*number, Reverse(id), title.as_str())),
            _ => None,
        });
        renames.max().map(|(_, Reverse(id), title)| (id, title))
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
                    founder = Some((change.signer, id));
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
                ChangeBody::Accept { name, .. } => {
                    let Some((stay, invite)) = begun_by(change) else {
                        continue;
                    };
                    if all.contains_key(&stay) {
                        continue;
                    }
                    let Invited { by, signer, lifts } = invite;
                    all.insert(
                        stay,
                        Stay {
                            owner: change.signer,
                            name,
                            lifts,
                            origin: Some((by, id)),
                        },
                    );
                    invited.entry(by).or_default().push((stay, signer));
                }
                ChangeBody::Leave { stays } => {
                    for stay in stays {
                        left.entry((change.signer, *stay)).or_insert(id);
                    }
                }
                _ => {}
            }
        }
        let (founder, found) = founder?;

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
            found,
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
            Fact::Record(_) | Fact::Revoke(_) => None,
        })
    }

    /// Of everybody who signed a record or a revoke, also of those who are out.
    pub fn listings(&self) -> BTreeMap<PeerId, Listing<'_>> {
        let mut facts: BTreeMap<PeerId, (Vec<_>, Vec<_>)> = BTreeMap::new();
        for fact in self.facts.values() {
            match fact {
                Fact::Change(_) => {}
                Fact::Record(record) => facts.entry(signer(record)).or_default().0.push(record),
                Fact::Revoke(revoke) => facts.entry(revoke.peer_id).or_default().1.push(revoke),
            }
        }
        let facts = facts.into_iter();
        facts
            .map(|(person, (records, revokes))| (person, Listing::of(records, revokes)))
            .collect()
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

struct Invited<'a> {
    by: StayId,
    signer: PeerId,
    lifts: &'a [ChangeId],
}
/// The stay that an `Accept` begins if its invite counts. Only the invitee can begin it, and nobody
/// invites themselves.
fn begun_by(change: &Change) -> Option<(StayId, Invited<'_>)> {
    let ChangeBody::Accept { invite, .. } = &change.body else {
        return None;
    };
    let ChangeBody::Invite { by, to, lifts, .. } = &invite.body else {
        return None;
    };
    let invited = Invited {
        by: *by,
        signer: invite.signer,
        lifts,
    };
    let fine = change.signer == *to && invite.signer != *to;
    fine.then(|| (StayId(invite.id().0), invited))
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
        AccountKeys, DeviceKind, Generation, IdentityRecord, RecordDevice, RevokeIntent, Secret32,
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
                expires_at_ms: self.changes.len() as u64,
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
    const CASES: [Case; 25] = [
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

    /// The ids are in no order of time, so several names show that none is right by chance.
    #[test]
    fn whoever_is_out_goes_by_its_last_name() {
        for n in 0..8 {
            let mut c = Cast::base();
            c.leave('O', &["G"]);
            c.leave('M', &["m"]);
            for (label, who) in [("o2", 'O'), ("m2", 'M')] {
                c.invite(label, "a", who, 'A', &[]);
                c.accept(label, who, &format!("{who} {n}"));
                c.leave(who, &[label]);
            }
            let names = c.set().names();
            for who in ['O', 'M'] {
                assert_eq!(names[&c.peer(who)], format!("{who} {n}"));
            }
            assert_eq!(names[&c.peer('P')], "P");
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
                    let mut lifts = rng.some(&["rm", "unknown"], 0, 2);
                    lifts.retain(|_| by == "G");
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

    /// The founder removes A. Only the invites are kept by which somebody with a leaf came in, one stay of
    /// each person first.
    #[test]
    fn whom_a_person_invited_is_named_with_the_needed_ones_first() {
        let mut c = Cast::base();
        c.join("y", "a", 'Y', 'A', &[]);
        c.join("x", "a", 'X', 'A', &[]);
        c.join("z", "x", 'Z', 'X', &[]);
        c.join("p2", "a", 'P', 'A', &[]);
        c.leave('X', &["x"]);
        // Nobody took this one up.
        c.invite("m2", "a", 'M', 'A', &[]);
        // Y has no device in the group, so it may be somebody that A made up.
        let here = ['A', 'M', 'O', 'P', 'Z'].map(|who| c.peer(who)).into();
        let invited = c.set().invited_by(c.peer('A'), &here);
        assert!(invited[..2].contains(&c.stays(&["x"])[0]));
        let all: BTreeSet<_> = invited.into_iter().collect();
        assert_eq!(all, c.stays(&["p", "p2", "x"]).into_iter().collect());
        assert!(c.set().invited_by(c.peer('M'), &here).is_empty());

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

    /// The person signs that this device of its account is out.
    fn revoke(c: &Cast, who: char, installation: u8, issued_at: u64) -> Fact {
        let device = RecordDevice {
            installation_id: InstallationId([installation; 32]),
            transport_public_key: [installation; 32],
            kind: DeviceKind::Desktop,
        };
        let (keys, generation) = (&c.keys[&who], Generation([1; 16]));
        let revoke = RevokeIntent::sign(keys, generation, [0; 32], &device, issued_at);
        Fact::Revoke(revoke.unwrap())
    }

    /// The set of these changes and facts, which come in any order.
    fn with(c: &Cast, rng: &mut Rng, facts: &[Fact]) -> ChangeSet {
        let changes = c.changes.iter().cloned().map(Fact::Change);
        let mut all: Vec<_> = changes.chain(facts.iter().cloned()).collect();
        rng.shuffle(&mut all);
        let mut set = ChangeSet::new(c.group);
        for fact in all {
            set.insert(fact).unwrap();
        }
        set
    }

    /// The installations of a person, by their first byte.
    fn installations(c: &Cast, set: &ChangeSet, who: char) -> Vec<u8> {
        let person = &set.roster().people[&c.peer(who)];
        person.devices.iter().map(|id| id.0[0]).collect()
    }

    #[test]
    fn a_revoked_device_is_never_one_of_its_person_again() {
        let (c, mut rng) = (Cast::base(), Rng(3));
        let both = record(&c, 'A', 1, 100, 10, &[1, 2]);
        let one = record(&c, 'A', 1, 200, 20, &[1]);
        let out = revoke(&c, 'A', 2, 150);
        // The revoked phone signs its old list again, more than once.
        let again = [30, 40].map(|seq| record(&c, 'A', 1, 300, seq, &[1, 2]));
        let later = record(&c, 'A', 1, 400, 50, &[1, 3]);
        let [first, second] = &again;
        type Case<'a> = (&'a [&'a Fact], &'a [u8], &'a Fact);
        let cases: [Case<'_>; 7] = [
            (&[&both, &one, first], &[1, 2], first),
            (&[&both, &out], &[1], &both),
            (&[&both, &one, &out], &[1], &one),
            (&[&both, &one, &out, first, second], &[1], &one),
            // Whoever does not have the shorter list any more.
            (&[&out, first, second], &[1], second),
            (&[&both, &one, &out, second, &later], &[1, 3], &later),
            (&[&out], &[], &out),
        ];
        for (n, (facts, devices, counts)) in cases.into_iter().enumerate() {
            let facts: Vec<_> = facts.iter().map(|fact| (*fact).clone()).collect();
            for _ in 0..20 {
                let set = with(&c, &mut rng, &facts);
                assert_eq!(installations(&c, &set, 'A'), devices, "case {n}");
                let reflects = set.reflectable();
                for fact in &facts {
                    let counts = [counts.id(), out.id()].contains(&fact.id());
                    assert_eq!(reflects.contains(&fact.id()), counts, "case {n}");
                }
            }
        }
    }

    #[test]
    fn a_revoke_counts_for_its_signer_only() {
        let (c, mut rng) = (Cast::base(), Rng(4));
        let devices = record(&c, 'A', 1, 100, 10, &[1, 2]);
        for who in ['O', 'M', 'Z'] {
            let set = with(&c, &mut rng, &[devices.clone(), revoke(&c, who, 2, 150)]);
            assert_eq!(installations(&c, &set, 'A'), [1, 2], "{who}");
        }
    }

    /// One device may be revoked more than once, on two devices at the same time. That takes one place.
    #[test]
    fn the_16_newest_revokes_of_a_person_count() {
        let (c, mut rng) = (Cast::base(), Rng(5));
        let mut facts = vec![record(&c, 'A', 1, 100, 10, &[1, 2, 3, 4, 200])];
        let revokes: Vec<_> = (2..=18)
            .map(|n| revoke(&c, 'A', n, 100 + u64::from(n)))
            .collect();
        facts.extend(revokes.iter().cloned());
        facts.extend([50, 300, 400].map(|at| revoke(&c, 'A', 18, at)));
        let newest = facts.last().unwrap().id();
        let set = with(&c, &mut rng, &facts);
        assert_eq!(installations(&c, &set, 'A'), [1, 2, 200], "2 is the 17th");
        let reflects = set.reflectable();
        let counting: Vec<_> = facts[1..].iter().map(Fact::id).collect();
        let counting: Vec<_> = counting.iter().filter(|id| reflects.contains(id)).collect();
        assert_eq!(counting.len(), 16);
        assert!(counting.contains(&&newest) && !counting.contains(&&revokes[0].id()));

        // Of two from one second the smaller id counts.
        let tied = [2, 200].map(|n| revoke(&c, 'A', n, 102));
        facts.truncate(1);
        facts.extend(revokes[2..].iter().cloned().chain(tied.clone()));
        let out = if tied[0].id() < tied[1].id() { 2 } else { 200 };
        let all = installations(&c, &with(&c, &mut rng, &facts), 'A');
        assert_eq!([2, 200].map(|n| all.contains(&n)), [out != 2, out != 200]);
    }

    /// A Commit names what counts, and by that alone everybody finds the devices that all facts give.
    #[test]
    fn a_commit_gives_the_devices_of_all_facts() {
        let mut rng = Rng(6);
        let (mut revoked, mut kept) = (0, 0);
        for round in 0..3_000 {
            let mut c = Cast::base();
            c.remove("rm", 'M', &[], 'O');
            let mut facts = Vec::new();
            for who in ['A', 'P', 'M'] {
                for _ in 0..1 + rng.below(5) {
                    let mut own = rng.some(&[1, 2, 3, 4], 1, 4);
                    own.sort();
                    let seq = 10 + rng.below(6) as u64;
                    facts.push(record(&c, who, 1, 100, seq, &own));
                }
                for _ in 0..rng.below(4) {
                    let (gone, at) = (rng.pick(&[1, 2, 3, 4]), 100 + rng.below(3) as u64);
                    facts.push(revoke(&c, who, gone, at));
                }
            }
            let known = rng.below(facts.len() + 1);
            let mut held = with(&c, &mut rng, &facts[..known]).unreflected(&[]);
            for facts in [&facts[..known], &facts[..]] {
                let set = with(&c, &mut rng, facts);
                let new = set.unreflected(&held);
                let leaves = ['A', 'P', 'M'].map(|who| device(&c, who, 1));
                let mut named = set.by_need(&held, &leaves, &[]);
                named.sort();
                assert_eq!(named, new, "round {round}");
                // One that M signed is of no use, as M is out.
                let of_m = facts
                    .iter()
                    .filter(|f| new.contains(&f.id()))
                    .any(|fact| match fact {
                        Fact::Change(_) => false,
                        Fact::Record(record) => signer(record) == c.peer('M'),
                        Fact::Revoke(revoke) => revoke.peer_id == c.peer('M'),
                    });
                assert!(!of_m, "round {round}");
                held.extend(new);
                held.sort();
                let then = set.pick(&held).ok().unwrap();
                assert!(then.roster() == set.roster(), "round {round}");
                assert_eq!(set.unreflected(&held), [], "round {round}");
                let all = set.roster().people[&c.peer('A')].devices.len();
                revoked += usize::from(all < 2);
                kept += usize::from(all > 1);
            }
        }
        assert!(revoked > 500 && kept > 500, "{revoked} and {kept}");
    }

    /// The Commit may have room for the first of them only. The old list alone would let the phone in.
    #[test]
    fn a_revoke_is_named_before_the_record() {
        let (c, mut rng) = (Cast::base(), Rng(8));
        let old = record(&c, 'A', 1, 100, 10, &[1, 2]);
        let out = revoke(&c, 'A', 2, 150);
        let set = with(&c, &mut rng, &[old.clone(), out.clone()]);
        let mut held: Vec<_> = c.changes.iter().map(Change::id).collect();
        held.sort();
        let order = set.by_need(&held, &[device(&c, 'A', 1)], &[]);
        assert_eq!(order, [out.id(), old.id()]);
    }

    #[test]
    fn a_revoked_device_is_told_why_it_is_out() {
        let (c, mut rng) = (Cast::base(), Rng(9));
        let old = record(&c, 'A', 1, 100, 10, &[1, 2]);
        let short = record(&c, 'A', 1, 100, 20, &[1]);
        let out = revoke(&c, 'A', 2, 150);
        let why = |facts: &[&Fact], rng: &mut Rng| {
            let facts: Vec<_> = facts.iter().map(|fact| (*fact).clone()).collect();
            let set = with(&c, rng, &facts);
            assert_eq!(set.ends(device(&c, 'A', 1)), []);
            set.ends(device(&c, 'A', 2))
                .into_iter()
                .collect::<BTreeSet<_>>()
        };
        let ids = |facts: &[&Fact]| facts.iter().map(|f| f.id()).collect::<BTreeSet<_>>();
        assert_eq!(why(&[&old], &mut rng), ids(&[]));
        assert_eq!(why(&[&old, &short], &mut rng), ids(&[&short]));
        assert_eq!(why(&[&old, &out], &mut rng), ids(&[&out]));
        assert_eq!(why(&[&old, &short, &out], &mut rng), ids(&[&short, &out]));
        // One that nobody revoked and no list names, and others that are out.
        let other = revoke(&c, 'A', 3, 150);
        assert_eq!(why(&[&old, &short, &other], &mut rng), ids(&[&short]));
    }

    /// What a device of `who` has left when it keeps only what it may keep.
    fn trimmed(c: &Cast, set: &ChangeSet, who: char) -> ChangeSet {
        let keep = Vec::from_iter(set.kept_by(c.peer(who)));
        set.pick(&keep).ok().unwrap()
    }

    /// Six people's devices each hear another part of what everybody signs, forget at once what does not
    /// count, and only then meet. Whoever signs something has it, and what it needs to count came later
    /// or not at all.
    #[test]
    fn what_counts_is_enough() {
        const PEOPLE: [char; 6] = ['O', 'A', 'M', 'P', 'X', 'Y'];
        let mut rng = Rng(12);
        let (mut all_changes, mut all_counting, mut other) = (0, 0, 0);
        let c = Cast::base();
        let lists: [&[u8]; 7] = [&[1], &[2], &[3], &[1, 2], &[1, 3], &[2, 3], &[1, 2, 3]];
        let mut signed = Vec::new();
        for who in PEOPLE {
            for list in lists {
                signed.extend((10..14).map(|seq| record(&c, who, 1, 100, seq, list)));
            }
            for at in 100..103 {
                signed.extend((1..=3).map(|n| revoke(&c, who, n, at)));
            }
        }
        let newer = PEOPLE.map(|who| record(&c, who, 1, 200, 100, &[4]));
        for round in 0..2_000 {
            let mut c = Cast::base();
            c.join("m0", "G", 'M', 'O', &[]);
            let mut facts: Vec<_> = c.changes.iter().cloned().map(Fact::Change).collect();
            let mut devices = PEOPLE.map(|who| trimmed(&c, &with(&c, &mut rng, &[]), who));
            for _ in 0..3 {
                let before = c.changes.len();
                add_hostile(&mut c, &mut rng);
                let who = rng.pick(&PEOPLE);
                // The founder's devices do not all know the same invites.
                let keep = rng.some(&["p", "h0", "h1", "h2", "h3", "h4"], 0, 6);
                match rng.below(4) {
                    0 | 1 => c.remove("rm", who, &keep, 'O'),
                    2 => c.join("back", "G", rng.pick(&PEOPLE[1..]), 'O', &["rm"]),
                    _ => drop(c.rename('O', rng.below(3) as u64, "Trip")),
                }
                let changes = c.changes[before..].iter().cloned();
                let mut new: Vec<_> = changes.map(Fact::Change).collect();
                new.extend((0..6).map(|_| signed[rng.below(signed.len())].clone()));
                for (device, who) in devices.iter_mut().zip(PEOPLE) {
                    let mine = |fact: &Fact| signed_by(fact) == c.peer(who);
                    let heard = new.iter().filter(|fact| mine(fact) || rng.below(3) == 0);
                    for fact in heard {
                        device.insert(fact.clone()).unwrap();
                    }
                    *device = trimmed(&c, device, who);
                }
                facts.append(&mut new);
            }
            let mut all = ChangeSet::new(c.group);
            for fact in facts {
                all.insert(fact).unwrap();
            }
            let counting = all.counting();
            all_changes += all.len();
            all_counting += counting.len();

            // Any of the others may be there or not.
            let mut some: Vec<_> = counting.iter().copied().collect();
            let rest = all.facts.keys().filter(|id| !counting.contains(id));
            some.extend(rest.filter(|_| rng.below(2) == 0));
            let part = all.pick(&some).ok().unwrap();
            assert!(part.counting() == counting, "round {round}");
            assert!(part.roster() == all.roster(), "round {round}");
            assert!(part.next_rename() == all.next_rename(), "round {round}");

            // A Commit without room for all gives a state that holds just what counts there.
            let held = devices[rng.below(6)].reflectable();
            let mut named = all.by_need(&held, &[], &[]);
            named.truncate(rng.below(named.len() + 1));
            let set = all.pick(&[held, named].concat()).ok().unwrap();
            let state = set.pick(&set.reflectable()).ok().unwrap();
            assert!(state.reflectable() == set.reflectable(), "round {round}");
            assert!(state.roster().people == set.roster().people);

            // They stop when no two of them say another thing.
            let mut say = devices.each_ref().map(ChangeSet::counting);
            for met in 0.. {
                let pairs = (0..36).map(|n| (n / 6, n % 6));
                let mut pairs: Vec<_> = pairs.collect();
                pairs.retain(|(from, to)| say[*from] != say[*to]);
                if pairs.is_empty() {
                    break;
                }
                assert!(met < 1_000, "round {round}");
                let (from, to) = rng.pick(&pairs);
                for id in &say[from] {
                    let fact = devices[from].facts[id].clone();
                    devices[to].insert(fact).unwrap();
                }
                devices[to] = trimmed(&c, &devices[to], PEOPLE[to]);
                say[to] = devices[to].counting();
            }
            // An old list may be forgotten before a revoke makes it the best. Every device signs a new
            // one, at the latest the next day.
            for new in &newer {
                all.insert(new.clone()).unwrap();
                devices[0].insert(new.clone()).unwrap();
            }
            other += usize::from(devices[0].roster() != all.roster());
        }
        println!("{all_changes} changes, {all_counting} count, {other} other rosters");
        assert!(all_counting * 4 < all_changes * 3, "the sets are too tame");
        assert_eq!(other, 0);
    }
    /// Whoever takes the changes in order never has one that waits, however deep the invites go.
    #[test]
    fn each_change_comes_after_its_ground() {
        let mut rng = Rng(13);
        for _ in 0..200 {
            let mut c = Cast::base();
            c.join("m0", "G", 'M', 'O', &[]);
            add_hostile(&mut c, &mut rng);
            c.remove("rm", 'M', &["h0", "h1"], 'O');
            let of = |who| [record(&c, who, 1, 100, 10, &[1, 2]), revoke(&c, who, 2, 150)];
            let all = with(&c, &mut rng, &[of('A'), of('X')].concat());
            let counting = all.counting();
            let all = all.pick(&Vec::from_iter(counting)).ok().unwrap();
            let mut taken = ChangeSet::new(c.group);
            for id in all.in_order() {
                taken.insert(all.facts[&id].clone()).unwrap();
                assert_eq!(taken.counting().len(), taken.len());
            }
            assert_eq!(taken.len(), all.len());
        }
    }

    /// M left and will not say it again. Another device of the founder did not know that, and keeps the
    /// invite by which P, whom M invited, is in.
    #[test]
    fn whoever_left_stays_out_when_a_removal_keeps_its_guests() {
        let mut c = Cast::new();
        c.join("a", "G", 'A', 'O', &[]);
        c.join("m", "a", 'M', 'A', &[]);
        c.join("p", "m", 'P', 'M', &[]);
        c.leave('M', &["m"]);
        c.remove("rm", 'A', &[], 'O');
        let mut p = trimmed(&c, &c.set(), 'P');
        assert_eq!(c.letters(&p.roster()), "O");
        c.remove("rm2", 'A', &["m"], 'O');
        let kept = c.changes.last().unwrap().clone();
        p.insert(Fact::Change(kept)).unwrap();
        assert_eq!(c.letters(&p.roster()), "OP");
    }
    fn signed_by(fact: &Fact) -> PeerId {
        match fact {
            Fact::Change(change) => change.signer,
            Fact::Record(record) => signer(record),
            Fact::Revoke(revoke) => revoke.peer_id,
        }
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
        // M is back, and nobody has to keep what whoever came by M signed.
        smaller.join("m2", "G", 'M', 'O', &["rm"]);
        assert!(lost(&smaller, &[]));
        // A device, whether the record that had it is here or not.
        let less = record(&base, 'A', 1, 850, 2, &[1]);
        assert!(lost(&base, &[old, less.clone()]));
        assert!(!lost(&base, &[less]));
        assert!(lost(&base, &[record(&base, 'A', 1, 901, 2, &[1])]));
        // One that was revoked since. Before that it was out already.
        let now = record(&base, 'A', 1, 850, 2, &[1]);
        assert!(lost(&base, &[now.clone(), revoke(&base, 'A', 2, 901)]));
        assert!(!lost(&base, &[now.clone(), revoke(&base, 'A', 2, 899)]));
        assert!(!lost(&base, &[now, revoke(&base, 'Z', 2, 901)]));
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
        let mut ids = c.set().counting();
        assert!(c.set().reflectable().into_iter().eq(ids.clone()));
        ids.insert(c.rename('O', 1, "Trip"));
        assert_eq!(c.set().counting(), ids);
        assert_eq!(c.set().reflectable().len() + 1, ids.len());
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

//! What is left to commit and whose turn it is (design 7.1). The work is never stored: it is what
//! the state's leaves lack against the roster, so any device can take it over.
use std::collections::{BTreeMap, BTreeSet};

use super::roster::Roster;
use super::{DeviceId, KEYS_EARLY_MS, KEYS_MS, MAX_ADDS, MAX_DEVICES, MAX_PEOPLE, TURN_MS};
use crate::account::PeerId;

/// One Commit's worth of work.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Devices that are not allowed.
    pub remove: Vec<DeviceId>,
    /// The devices of `add` that still have an old leaf. The Commit removes it too.
    pub replace: Vec<DeviceId>,
    pub add: Vec<DeviceId>,
}

/// `leaves` and `joins` give each device's `join_at`. A new leaf for `me` is never in it, because
/// MLS has no Commit that removes its maker. `me` commits the rest and another device replaces it.
pub fn work(
    now: &Roster,
    me: DeviceId,
    leaves: &[(DeviceId, u64)],
    joins: &BTreeMap<DeviceId, u64>,
) -> Work {
    let (kept, gone): (Vec<_>, Vec<_>) = leaves.iter().partition(|(d, _)| now.allows(*d));
    let kept: BTreeMap<DeviceId, u64> = kept.into_iter().collect();
    let waits = |device: &DeviceId| {
        let Some(asked) = joins.get(device) else {
            return false;
        };
        let old = kept.get(device);
        now.allows(*device) && old.is_none_or(|leaf| leaf < asked && *device != me)
    };

    // Each person's devices in the group come before the ones that wait, so the order below gives
    // everyone a first device before anyone gets another.
    let mut devices_of: BTreeMap<PeerId, usize> = BTreeMap::new();
    for device in kept.keys().filter(|device| !waits(device)) {
        *devices_of.entry(device.peer).or_default() += 1;
    }
    let mut waiting: Vec<(usize, DeviceId)> = Vec::new();
    for device in joins.keys().filter(|device| waits(device)) {
        let place = devices_of.entry(device.peer).or_default();
        waiting.push((*place, *device));
        *place += 1;
    }
    waiting.sort();

    let mut work = Work {
        remove: gone.into_iter().map(|(device, _)| device).collect(),
        ..Work::default()
    };
    let mut size = kept.len();
    let mut people: BTreeSet<PeerId> = kept.keys().map(|device| device.peer).collect();
    for (_, device) in waiting {
        if work.add.len() == MAX_ADDS {
            break;
        }
        if kept.contains_key(&device) {
            work.replace.push(device);
        } else {
            let no_seat = people.len() >= MAX_PEOPLE && !people.contains(&device.peer);
            if size >= MAX_DEVICES || no_seat {
                continue;
            }
            size += 1;
            people.insert(device.peer);
        }
        work.add.push(device);
    }
    work
}

/// Leaves out the requests that a device does not grant now. Its branch has lost, and a device of the
/// one that wins is linked (`winner_here`): that one gives a new leaf for an old one where it counts,
/// and here the branch would only get longer. With nobody of that branch there, whoever cannot follow
/// this one has only this one to let it back in.
pub fn grant<T>(asking: &mut BTreeMap<DeviceId, T>, leaves: &[(DeviceId, u64)], winner_here: bool) {
    if winner_here {
        asking.retain(|device, _| leaves.iter().all(|leaf| leaf.0 != *device));
    }
}

/// The work a turn was set for. New work is never put in: a member that keeps making some up and
/// doing it itself holds the turn off once for each item it has in here, and then no more.
#[derive(Default)]
pub struct Goal {
    remove: BTreeSet<DeviceId>,
    /// With the `join_at` it asked with.
    add: BTreeMap<DeviceId, u64>,
}
impl Goal {
    pub fn new(work: &Work, joins: &BTreeMap<DeviceId, u64>) -> Self {
        let add = work.add.iter();
        Self {
            remove: work.remove.iter().copied().collect(),
            add: add
                .filter_map(|device| Some((*device, *joins.get(device)?)))
                .collect(),
        }
    }
    pub fn is_empty(&self) -> bool {
        self.remove.is_empty() && self.add.is_empty()
    }
    /// Keeps what is still to do. Returns whether a Commit did some of the rest, and not only a
    /// change of the members.
    pub fn follow(
        &mut self,
        now: &Roster,
        leaves: &[(DeviceId, u64)],
        joins: &BTreeMap<DeviceId, u64>,
    ) -> bool {
        let leaves: BTreeMap<_, _> = leaves.iter().copied().collect();
        let mut done = false;
        self.remove.retain(|device| {
            done |= !leaves.contains_key(device);
            leaves.contains_key(device) && !now.allows(*device)
        });
        self.add.retain(|device, asked| {
            let came = leaves.get(device).is_some_and(|leaf| leaf >= asked);
            done |= came;
            !came && joins.contains_key(device) && now.allows(*device)
        });
        done
    }
}

/// How old `me`'s leaf keys get. Its id says how much earlier than others it makes new ones.
pub fn keys_last_ms(me: DeviceId) -> u64 {
    let id = me.installation.0;
    let early = id.iter().fold(0, |rest, byte| {
        (rest * 256 + u64::from(*byte)) % KEYS_EARLY_MS
    });
    KEYS_MS - early
}

/// How long `me` waits before it commits. The devices of `leaving` take no turn, as nobody can
/// commit its own removal.
pub fn turn_wait_ms(
    me: DeviceId,
    online: &BTreeSet<DeviceId>,
    leaving: &[DeviceId],
    jitter_ms: u64,
) -> u64 {
    let ahead = online
        .iter()
        .filter(|device| **device < me && !leaving.contains(device))
        .count();
    jitter_ms + TURN_MS * ahead as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::InstallationId;
    use crate::group::roster::Person;

    /// Person `p`'s device `d`. Turns go by `d`.
    fn device(p: u8, d: u8) -> DeviceId {
        DeviceId {
            installation: InstallationId([d; 32]),
            peer: PeerId([p; 32]),
        }
    }

    const DAY: u64 = 86_400_000;

    /// A maker that is in none of the cases.
    const OTHER: DeviceId = DeviceId {
        installation: InstallationId([255; 32]),
        peer: PeerId([255; 32]),
    };

    fn roster(devices: &[DeviceId]) -> Roster {
        let mut roster = Roster::default();
        for device in devices {
            let person = roster.people.entry(device.peer).or_insert_with(|| Person {
                name: String::new(),
                stays: BTreeSet::new(),
                devices: BTreeSet::new(),
            });
            person.devices.insert(device.installation);
        }
        roster
    }

    fn at(devices: &[DeviceId], join_at: u64) -> Vec<(DeviceId, u64)> {
        devices.iter().map(|d| (*d, join_at)).collect()
    }

    /// `people` people with `each` devices, numbered from `first`.
    fn crowd(first: u8, people: u8, each: u8) -> Vec<DeviceId> {
        (0..people * each)
            .map(|i| device(first + i / each, first + i))
            .collect()
    }

    #[test]
    fn work_adds_the_first_device_of_each_person_first() {
        // 30 devices: ten people with three each, whose ids follow one another.
        let devices = crowd(1, 10, 3);
        let joins = at(&devices, 1).into_iter().collect();
        let first = work(&roster(&devices), OTHER, &[], &joins);
        assert_eq!(first.remove, []);
        assert_eq!(first.add.len(), 20);
        let people: BTreeSet<_> = first.add[..10].iter().map(|d| d.peer).collect();
        assert_eq!(people.len(), 10);

        let then = work(&roster(&devices), OTHER, &at(&first.add, 1), &joins);
        let added: BTreeSet<_> = first.add.iter().chain(&then.add).copied().collect();
        assert_eq!((then.add.len(), added.len()), (10, 30));

        // Someone who already has a device in the group waits behind someone who has none.
        let mut devices = crowd(1, 1, 22);
        devices.push(device(200, 200));
        let joins = at(&devices, 1).into_iter().collect();
        let work = work(&roster(&devices), OTHER, &at(&devices[..1], 1), &joins);
        assert_eq!(work.add[0], device(200, 200));
    }

    #[test]
    fn a_lost_branch_gives_no_new_leaf_for_an_old_one_while_the_winner_is_here() {
        let (old, new) = (device(1, 1), device(2, 2));
        for (winner_here, granted) in [(false, vec![old, new]), (true, vec![new])] {
            let mut asking = BTreeMap::from([(old, 8), (new, 8)]);
            grant(&mut asking, &[(old, 7)], winner_here);
            assert!(asking.into_keys().eq(granted));
        }
    }

    #[test]
    fn a_newer_join_replaces_the_leaf_and_an_older_one_does_nothing() {
        let a = device(1, 1);
        let with_join = |join_at| {
            let joins = BTreeMap::from([(a, join_at)]);
            work(&roster(&[a]), OTHER, &[(a, 7)], &joins)
        };
        let replaced = Work {
            replace: vec![a],
            add: vec![a],
            ..Work::default()
        };
        assert_eq!(with_join(8), replaced);
        assert_eq!(with_join(7), Work::default());
        assert_eq!(with_join(6), Work::default());
    }

    #[test]
    fn an_old_leaf_stays_until_its_new_one_fits_the_commit() {
        let devices = crowd(1, 25, 1);
        let joins = at(&devices, 8).into_iter().collect();
        let work = work(&roster(&devices), OTHER, &at(&devices, 7), &joins);
        assert_eq!(work.add.len(), 20);
        assert_eq!(work.replace, work.add);
        assert_eq!(work.remove, []);
    }

    #[test]
    fn an_unlisted_leaf_is_removed() {
        let (member, revoked, outsider) = (device(1, 1), device(1, 2), device(9, 9));
        // The join of a device that is not allowed does nothing.
        let joins = BTreeMap::from([(outsider, 8), (device(9, 10), 8)]);
        let leaves = at(&[member, revoked, outsider], 7);
        let work = work(&roster(&[member]), OTHER, &leaves, &joins);
        assert_eq!(work.remove, [revoked, outsider]);
        assert_eq!(work.add, []);
    }

    #[test]
    fn full_group_waits() {
        // 120 devices of 40 people, and two more devices of the first person.
        let full = crowd(1, 40, 3);
        let more = [device(1, 201), device(1, 202)];
        let all = [full.clone(), more.to_vec()].concat();
        let joins: BTreeMap<_, _> = at(&all, 1).into_iter().collect();
        assert_eq!(
            work(&roster(&all), OTHER, &at(&full, 1), &joins),
            Work::default()
        );

        // One leaves, so one comes in.
        let one_less = work(&roster(&all[1..]), OTHER, &at(&full, 1), &joins);
        assert_eq!(
            (one_less.remove, one_less.add),
            (vec![full[0]], vec![more[0]])
        );

        // A device that comes back takes its own place, also in a full group.
        let mut again = joins.clone();
        again.insert(full[5], 2);
        let back = work(&roster(&all), OTHER, &at(&full, 1), &again);
        assert_eq!((back.replace, back.add), (vec![full[5]], vec![full[5]]));
        assert_eq!(back.remove, []);

        // 50 people. The 51st waits, and a second device of the 50th does not.
        let people = crowd(1, 50, 1);
        let (late, second) = (device(51, 100), device(50, 101));
        let all = [people.clone(), vec![late, second]].concat();
        let joins = at(&all, 1).into_iter().collect();
        let waits = work(&roster(&all), OTHER, &at(&people, 1), &joins);
        assert_eq!((waits.remove, waits.add), (vec![], vec![second]));
        let left = work(&roster(&all[1..]), OTHER, &at(&people, 1), &joins);
        assert_eq!(
            (left.remove, left.add),
            (vec![people[0]], vec![late, second])
        );
    }

    #[test]
    fn a_leaving_device_does_not_take_a_turn() {
        let (gone, next, last) = (device(3, 1), device(2, 2), device(1, 3));
        let online = BTreeSet::from([gone, next, last]);
        assert_eq!(turn_wait_ms(next, &online, &[gone], 700), 700);
        assert_eq!(turn_wait_ms(last, &online, &[gone], 700), 10_700);
        assert_eq!(turn_wait_ms(last, &online, &[], 1_500), 21_500);
        // Whether `online` holds the device itself changes nothing.
        assert_eq!(turn_wait_ms(gone, &BTreeSet::from([next]), &[], 500), 500);
    }

    #[test]
    fn a_turn_lasts_as_long_as_what_it_was_set_for() {
        let (gone, own, guest, me) = (device(9, 9), device(5, 5), device(2, 2), device(1, 1));
        let leaves = at(&[me, own, gone], 7);
        let joins = BTreeMap::from([(guest, 8)]);
        let goal = |now: &Roster| Goal::new(&work(now, me, &leaves, &joins), &joins);

        // The member's own device is in the goal. That it is back in the record is no Commit.
        let mut turn = goal(&roster(&[me, guest]));
        let back = roster(&[me, guest, own]);
        assert!(!turn.follow(&back, &leaves, &joins));
        // The member asks again and again, and takes itself in. Neither was in the goal.
        for asked in 8..12 {
            let mut joins = joins.clone();
            joins.insert(own, asked + 1);
            let leaves = [(me, 7), (own, asked), (gone, 7)];
            assert!(!turn.follow(&back, &leaves, &joins));
        }
        // A Commit that does part of it starts the turn over, and the rest is still the goal.
        assert!(turn.follow(&back, &at(&[me, own], 7), &joins));
        assert!(!turn.is_empty() && !turn.follow(&back, &at(&[me, own], 7), &joins));
        assert!(turn.follow(&back, &[(me, 7), (own, 7), (guest, 8)], &BTreeMap::new()));
        assert!(turn.is_empty());

        // A guest that does not want to come in any more was not taken in.
        let mut turn = goal(&roster(&[me, own, guest]));
        assert!(!turn.follow(&roster(&[me, own, gone]), &leaves, &BTreeMap::new()));
        assert!(turn.is_empty());

        // What a member makes up and does itself counts once, although it makes up more.
        let mut turn = goal(&roster(&[me, guest]));
        let made_up = [own, device(5, 6), device(5, 7)];
        let mut restarts = 0;
        for next in made_up {
            restarts += usize::from(turn.follow(&back, &at(&[me, gone, next], 7), &joins));
            restarts += usize::from(turn.follow(&back, &at(&[me, gone], 7), &joins));
        }
        assert_eq!(restarts, 0, "`own` is allowed again before it goes");
        let mut turn = goal(&roster(&[me, guest]));
        let now = roster(&[me, guest]);
        for next in made_up {
            restarts += usize::from(turn.follow(&now, &at(&[me, gone, next], 7), &joins));
            restarts += usize::from(turn.follow(&now, &at(&[me, gone], 7), &joins));
        }
        assert_eq!(restarts, 1);
        assert!(!turn.is_empty());
    }

    #[test]
    fn devices_make_new_keys_on_days_of_their_own() {
        let last: Vec<_> = (1..=100)
            .map(|n| {
                let mut device = device(1, 0);
                device.installation = InstallationId([n; 32]);
                keys_last_ms(device)
            })
            .collect();
        assert!(last.iter().all(|ms| (28 * DAY + 1..=30 * DAY).contains(ms)));
        // In each half day there are some.
        for half in 56..60 {
            let part = half * DAY / 2..(half + 1) * DAY / 2;
            assert!(last.iter().any(|ms| part.contains(ms)), "{half}");
        }
    }

    #[test]
    fn devices_that_asked_to_rejoin_still_remove_others() {
        // The removed device has the smallest id, and a and b wait for a new leaf.
        let (gone, a, b, c) = (device(9, 1), device(1, 2), device(2, 3), device(3, 4));
        let now = roster(&[a, b, c]);
        let leaves = at(&[gone, a, b, c], 7);
        let joins = BTreeMap::from([(a, 8), (b, 8)]);
        let online = BTreeSet::from([gone, a, b, c]);
        let turn = |me| {
            let work = work(&now, me, &leaves, &joins);
            assert_eq!(work.remove, [gone]);
            assert_eq!(work.replace, work.add);
            (work.add, turn_wait_ms(me, &online, &work.remove, 700))
        };
        assert_eq!(turn(a), (vec![b], 700));
        assert_eq!(turn(b), (vec![a], 10_700));
        assert_eq!(turn(c), (vec![a, b], 20_700));

        // Its own new leaf alone is no work.
        let joins = BTreeMap::from([(a, 8)]);
        let alone = work(&now, a, &at(&[a, b, c], 7), &joins);
        assert_eq!(alone, Work::default());
    }
}

//! What is left to commit and whose turn it is (design 7.1). The work is never stored: it is what
//! the state's leaves lack against the roster, so any device can take it over.
use std::collections::{BTreeMap, BTreeSet};

use super::roster::Roster;
use super::{DeviceId, MAX_ADDS, MAX_DEVICES, MAX_PEOPLE, TURN_MS};
use crate::account::PeerId;

/// One Commit's worth of work.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Work {
    /// Devices whose leaf goes. One that is also in `add` gets a new leaf in the same Commit.
    pub remove: Vec<DeviceId>,
    pub add: Vec<DeviceId>,
}

/// `leaves` and `joins` give each device's `join_at`.
pub fn work(now: &Roster, leaves: &[(DeviceId, u64)], joins: &BTreeMap<DeviceId, u64>) -> Work {
    let (kept, gone): (Vec<_>, Vec<_>) = leaves.iter().partition(|(d, _)| now.allows(*d));
    let kept: BTreeMap<DeviceId, u64> = kept.into_iter().collect();
    let waits = |device: &DeviceId| {
        let asked = joins.get(device);
        now.allows(*device) && asked.is_some_and(|at| kept.get(device).is_none_or(|leaf| leaf < at))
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
        add: Vec::new(),
    };
    let mut size = kept.len();
    let mut people: BTreeSet<PeerId> = kept.keys().map(|device| device.peer).collect();
    for (_, device) in waiting {
        if work.add.len() == MAX_ADDS {
            break;
        }
        if kept.contains_key(&device) {
            work.remove.push(device);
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
        let first = work(&roster(&devices), &[], &joins);
        assert_eq!(first.remove, []);
        assert_eq!(first.add.len(), 20);
        let people: BTreeSet<_> = first.add[..10].iter().map(|d| d.peer).collect();
        assert_eq!(people.len(), 10);

        let then = work(&roster(&devices), &at(&first.add, 1), &joins);
        let added: BTreeSet<_> = first.add.iter().chain(&then.add).copied().collect();
        assert_eq!((then.add.len(), added.len()), (10, 30));

        // Someone who already has a device in the group waits behind someone who has none.
        let mut devices = crowd(1, 1, 22);
        devices.push(device(200, 200));
        let joins = at(&devices, 1).into_iter().collect();
        let work = work(&roster(&devices), &at(&devices[..1], 1), &joins);
        assert_eq!(work.add[0], device(200, 200));
    }

    #[test]
    fn a_newer_join_replaces_the_leaf_and_an_older_one_does_nothing() {
        let a = device(1, 1);
        let with_join = |join_at| {
            let joins = BTreeMap::from([(a, join_at)]);
            work(&roster(&[a]), &[(a, 7)], &joins)
        };
        let replaced = Work {
            remove: vec![a],
            add: vec![a],
        };
        assert_eq!(with_join(8), replaced);
        assert_eq!(with_join(7), Work::default());
        assert_eq!(with_join(6), Work::default());
    }

    #[test]
    fn an_old_leaf_stays_until_its_new_one_fits_the_commit() {
        let devices = crowd(1, 25, 1);
        let joins = at(&devices, 8).into_iter().collect();
        let work = work(&roster(&devices), &at(&devices, 7), &joins);
        assert_eq!(work.add.len(), 20);
        assert_eq!(work.remove, work.add);
    }

    #[test]
    fn an_unlisted_leaf_is_removed() {
        let (member, revoked, outsider) = (device(1, 1), device(1, 2), device(9, 9));
        // The join of a device that is not allowed does nothing.
        let joins = BTreeMap::from([(outsider, 8), (device(9, 10), 8)]);
        let leaves = at(&[member, revoked, outsider], 7);
        let work = work(&roster(&[member]), &leaves, &joins);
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
        assert_eq!(work(&roster(&all), &at(&full, 1), &joins), Work::default());

        // One leaves, so one comes in.
        let one_less = work(&roster(&all[1..]), &at(&full, 1), &joins);
        assert_eq!(
            (one_less.remove, one_less.add),
            (vec![full[0]], vec![more[0]])
        );

        // A device that comes back takes its own place, also in a full group.
        let mut again = joins.clone();
        again.insert(full[5], 2);
        let back = work(&roster(&all), &at(&full, 1), &again);
        assert_eq!((back.remove, back.add), (vec![full[5]], vec![full[5]]));

        // 50 people. The 51st waits, and a second device of the 50th does not.
        let people = crowd(1, 50, 1);
        let (late, second) = (device(51, 100), device(50, 101));
        let all = [people.clone(), vec![late, second]].concat();
        let joins = at(&all, 1).into_iter().collect();
        let waits = work(&roster(&all), &at(&people, 1), &joins);
        assert_eq!((waits.remove, waits.add), (vec![], vec![second]));
        let left = work(&roster(&all[1..]), &at(&people, 1), &joins);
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
}

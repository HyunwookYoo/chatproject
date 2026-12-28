//! What makes a state valid (design 7.2). Only the state before, the Commit and the changes it
//! names decide it, never a clock or what else a device knows. So all devices drop the same
//! Commits.
use std::collections::BTreeSet;

use super::mls::{Leaf, Refusal, Seen, ids_hash};
use super::roster::ChangeSet;
use super::{ChangeId, MAX_DEVICES, MAX_PEOPLE};
use crate::mls::identity::verify_leaf;

/// What the state after a Commit reflects: of `held` and the ids that the Commit adds those that
/// count. `facts` has them all. `None` unless `new` is in the one form that a Commit's ids have:
/// ascending, without any of `held`, and each of them counts. Otherwise one Commit could come in many
/// entries.
pub fn reflected(
    facts: &ChangeSet,
    held: &[ChangeId],
    new: &[ChangeId],
) -> Option<Vec<ChangeId>> {
    let ascending = new.windows(2).all(|pair| pair[0] < pair[1]);
    if !ascending || new.iter().any(|id| held.binary_search(id).is_ok()) {
        return None;
    }
    let ids = facts.pick(&[held, new].concat()).ok()?.reflectable();
    let count = new.iter().all(|id| ids.binary_search(id).is_ok());
    count.then_some(ids)
}

/// Checks the state after a Commit. `ids` are all the changes it reflects, and `facts` has them.
pub fn commit(
    facts: &ChangeSet,
    ids: &[ChangeId],
    before: &Seen,
    after: &Seen,
) -> Result<(), Refusal> {
    let set = named(facts, ids, after)?;
    let roster = set.roster();
    for old in &before.leaves {
        let founded = match after.leaves.iter().find(|leaf| leaf.device == old.device) {
            Some(new) => new == old || new.join_at > old.join_at,
            None => !roster.allows(old.device),
        };
        if !founded {
            return Err(Refusal::Invalid);
        }
    }
    members(&set, after, |leaf| !before.leaves.contains(leaf))
}

/// Checks a state that a Welcome gives, where there is no state before to compare with.
pub fn state(facts: &ChangeSet, ids: &[ChangeId], seen: &Seen) -> Result<(), Refusal> {
    let set = named(facts, ids, seen)?;
    if set.reflectable() != ids {
        return Err(Refusal::Invalid);
    }
    members(&set, seen, |_| true)
}

fn named(facts: &ChangeSet, ids: &[ChangeId], seen: &Seen) -> Result<ChangeSet, Refusal> {
    if ids_hash(ids) != seen.ids_hash {
        return Err(Refusal::WrongIds);
    }
    facts.pick(ids).map_err(|_| Refusal::WrongIds)
}

/// Whether every leaf is one device's only one and belongs to a member by `set`. A `new` leaf must
/// also carry the key that its person's record vouches for.
fn members(set: &ChangeSet, seen: &Seen, new: impl Fn(&Leaf) -> bool) -> Result<(), Refusal> {
    let roster = set.roster();
    let devices: BTreeSet<_> = seen.leaves.iter().map(|leaf| leaf.device).collect();
    let people: BTreeSet<_> = devices.iter().map(|device| device.peer).collect();
    let vouched = |leaf: &Leaf| {
        let credential = leaf.credential().encode();
        set.record(leaf.device.peer).is_some_and(|record| {
            verify_leaf(
                &credential,
                &leaf.mls_public,
                leaf.device.peer,
                &record.record,
            )
            .is_ok()
        })
    };
    let fine = devices.len() == seen.leaves.len()
        && devices.len() <= MAX_DEVICES
        && people.len() <= MAX_PEOPLE
        && devices.iter().all(|device| roster.allows(*device))
        && seen.leaves.iter().all(|leaf| !new(leaf) || vouched(leaf));
    if fine { Ok(()) } else { Err(Refusal::Invalid) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{
        AccountKeys, DeviceKind, Generation, IdentityRecord, RecordDevice, Secret32, SignedRecord,
        derive_account, derive_device, record_packet,
    };
    use crate::group::change::{Change, ChangeBody, Fact, found_group};
    use crate::group::{DeviceId, StayId};
    use crate::mls::identity::MlsCredential;

    /// The devices of one account, as its record lists them and as leaves.
    fn person(keys: &AccountKeys, devices: &[u8]) -> (SignedRecord, Vec<Leaf>) {
        let mut listed = Vec::new();
        let mut leaves = Vec::new();
        for seed in devices {
            let device = derive_device(Secret32::from([*seed; 32])).unwrap();
            let credential = MlsCredential::issue(keys.peer_id(), &device);
            listed.push(RecordDevice {
                installation_id: device.installation_id(),
                transport_public_key: device.transport_public_key(),
                kind: DeviceKind::Desktop,
            });
            leaves.push(Leaf {
                device: DeviceId {
                    installation: credential.installation,
                    peer: credential.peer,
                },
                mls_public: credential.mls_public,
                binding: credential.binding,
                join_at: 5,
            });
        }
        listed.sort_by_key(|device| device.installation_id);
        let record = IdentityRecord {
            generation: Generation([1; 16]),
            issued_at: 1_000,
            expires_at: 2_000,
            devices: listed,
        };
        let packet = record_packet(keys, &record, 1).unwrap();
        (SignedRecord::new(packet, keys.peer_id()).unwrap(), leaves)
    }

    /// The state of a group where this many people have this many devices each.
    fn crowd(people: u8, devices: u8) -> (ChangeSet, Seen) {
        let keys = |n: u8| derive_account(&Secret32::from([n; 32])).unwrap();
        let founder = keys(1);
        let (group, found) = found_group(&founder, "1".into()).unwrap();
        let mut facts = ChangeSet::new(group);
        let mut leaves = Vec::new();
        facts.insert(Fact::Change(found)).unwrap();
        for n in 1..=people {
            let keys = keys(n);
            if n > 1 {
                let invite = ChangeBody::Invite {
                    by: StayId(group.0),
                    to: keys.peer_id(),
                    random: [n; 16],
                    lifts: Vec::new(),
                    expires_at_ms: 0,
                };
                let invite = Box::new(Change::sign(group, &founder, invite).unwrap());
                let accept = ChangeBody::Accept {
                    invite,
                    name: "n".into(),
                };
                let accept = Change::sign(group, &keys, accept).unwrap();
                facts.insert(Fact::Change(accept)).unwrap();
            }
            let seeds: Vec<_> = (0..devices).map(|d| 1 + (n - 1) * devices + d).collect();
            let (record, theirs) = person(&keys, &seeds);
            facts.insert(Fact::Record(record)).unwrap();
            leaves.extend(theirs);
        }
        let ids_hash = ids_hash(&facts.reflectable());
        (
            facts,
            Seen {
                group,
                ids_hash,
                epoch: 1,
                leaves,
            },
        )
    }
    fn check((facts, seen): &(ChangeSet, Seen)) -> Result<(), Refusal> {
        state(facts, &facts.reflectable(), seen)
    }

    #[test]
    fn a_state_has_50_people_and_120_devices_at_most() {
        for (people, devices, fine) in
            [(50, 1, true), (51, 1, false), (24, 5, true), (25, 5, false)]
        {
            assert_eq!(
                check(&crowd(people, devices)).is_ok(),
                fine,
                "{people} with {devices}"
            );
        }
    }

    #[test]
    fn a_leaf_is_its_devices_only_one_and_has_its_key() {
        let (facts, seen) = crowd(2, 2);
        let with = |change: &dyn Fn(&mut Seen)| {
            let mut seen = seen.clone();
            change(&mut seen);
            state(&facts, &facts.reflectable(), &seen)
        };
        assert!(with(&|_| {}).is_ok());
        let twice = Leaf {
            join_at: 6,
            ..seen.leaves[1].clone()
        };
        assert!(matches!(
            with(&|seen| seen.leaves.push(twice.clone())),
            Err(Refusal::Invalid)
        ));
        let key = seen.leaves[0].mls_public;
        assert!(matches!(
            with(&|seen| seen.leaves[1].mls_public = key),
            Err(Refusal::Invalid)
        ));
        assert!(matches!(
            with(&|seen| seen.ids_hash = [0; 32]),
            Err(Refusal::WrongIds)
        ));
    }

    #[test]
    fn a_leaf_goes_only_for_a_newer_one_or_with_its_member() {
        let (facts, before) = crowd(2, 2);
        let after = |change: &dyn Fn(&mut Vec<Leaf>)| {
            let mut after = before.clone();
            change(&mut after.leaves);
            commit(&facts, &facts.reflectable(), &before, &after)
        };
        assert!(after(&|_| {}).is_ok());
        assert!(after(&|leaves| leaves[3].join_at = 6).is_ok());
        assert!(matches!(
            after(&|leaves| leaves[3].join_at = 4),
            Err(Refusal::Invalid)
        ));
        assert!(matches!(
            after(&|leaves| leaves.truncate(3)),
            Err(Refusal::Invalid)
        ));
    }

    #[test]
    fn a_commits_ids_have_one_form() {
        let (facts, _) = crowd(3, 1);
        let ids = facts.reflectable();
        let (new, held): (Vec<_>, Vec<_>) = ids.iter().enumerate().partition(|(n, _)| n % 2 == 1);
        let [new, held] = [new, held].map(|ids| ids.into_iter().map(|id| *id.1).collect::<Vec<_>>());
        assert_eq!(reflected(&facts, &held, &new), Some(ids));
        let [one, two] = [new[0], new[1]];
        for new in [[two, one], [one, one], [one, held[2]]] {
            assert_eq!(reflected(&facts, &held, &new), None);
        }
    }

    /// The founder removes somebody, whose guest then does not count. What the state reflects no more
    /// goes from its ids, and no Commit and no Welcome can name it.
    #[test]
    fn a_state_reflects_only_what_counts() {
        let keys = [1, 2, 3].map(|n| derive_account(&Secret32::from([n; 32])).unwrap());
        let (group, found) = found_group(&keys[0], "1".into()).unwrap();
        let join = |by: usize, stay: StayId, to: usize| {
            let invite = ChangeBody::Invite {
                by: stay,
                to: keys[to].peer_id(),
                random: [0; 16],
                lifts: Vec::new(),
                expires_at_ms: 0,
            };
            let invite = Box::new(Change::sign(group, &keys[by], invite).unwrap());
            let stay = StayId(invite.id().0);
            let name = "n".into();
            let accept = ChangeBody::Accept { invite, name };
            (Change::sign(group, &keys[to], accept).unwrap(), stay)
        };
        let (second, stay) = join(0, StayId(group.0), 1);
        let (third, _) = join(1, stay, 2);
        let removal = ChangeBody::Remove {
            target: keys[1].peer_id(),
            keep: Vec::new(),
            random: [0; 16],
        };
        let removal = Change::sign(group, &keys[0], removal).unwrap();
        let ids = |changes: &[&Change]| {
            let mut ids: Vec<_> = changes.iter().map(|change| change.id()).collect();
            ids.sort();
            ids
        };
        let mut facts = ChangeSet::new(group);
        for change in [&found, &second, &third, &removal] {
            facts.insert(Fact::Change(change.clone())).unwrap();
        }
        let before = ids(&[&found, &second, &third]);
        let after = ids(&[&found, &second, &removal]);
        assert_eq!(reflected(&facts, &before, &[removal.id()]), Some(after.clone()));
        assert_eq!(reflected(&facts, &after, &[third.id()]), None);
        assert_eq!(
            reflected(&facts, &ids(&[&found]), &ids(&[&third, &removal])),
            None
        );

        let seen = |ids: &[ChangeId]| Seen {
            group,
            ids_hash: ids_hash(ids),
            epoch: 1,
            leaves: Vec::new(),
        };
        assert!(state(&facts, &after, &seen(&after)).is_ok());
        let all = ids(&[&found, &second, &third, &removal]);
        assert!(matches!(
            state(&facts, &all, &seen(&all)),
            Err(Refusal::Invalid)
        ));
    }
}

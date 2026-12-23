//! Which branch wins (design 7.3). Devices with the same facts and the same tips must choose the
//! same one, or the group stays split.
use std::cmp::{Ordering, Reverse};
use std::collections::BTreeSet;

use super::roster::Roster;
use super::{CommitHash, DeviceId};

/// The end of one branch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tip {
    /// Epoch and hash of the newest Commits, oldest first and without gaps. The list must hold
    /// `TIP_COMMITS` or reach the first state. With shorter lists three branches can each beat the
    /// next in a circle.
    pub commits: Vec<(u64, CommitHash)>,
    pub leaves: Vec<DeviceId>,
}

/// The candidates: the ends of all branches, given every valid Commit this device knows with its
/// parent. The device's own state gets no special place. If it did, two devices that know the same
/// Commits could each stay where they are.
pub fn ends(commits: &[(CommitHash, Option<CommitHash>)]) -> Vec<CommitHash> {
    let parents: BTreeSet<_> = commits.iter().filter_map(|(_, parent)| *parent).collect();
    let hashes = commits.iter().map(|(hash, _)| *hash);
    hashes.filter(|hash| !parents.contains(hash)).collect()
}

/// `Less` when `a` wins. `now` is the roster of every fact this device knows, not of what either
/// branch reflects.
pub fn compare(a: &Tip, b: &Tip, now: &Roster) -> Ordering {
    let rank = |tip: &Tip| {
        let count = |refused: &dyn Fn(&DeviceId) -> bool| {
            tip.leaves.iter().filter(|leaf| refused(leaf)).count()
        };
        // An outsider's leaf is in the second count too. That changes nothing, because the second
        // count only matters between tips with as many outsiders.
        (
            count(&|leaf| !now.people.contains_key(&leaf.peer)),
            count(&|leaf| !now.allows(*leaf)),
            Reverse(tip.commits.last().map(|(epoch, _)| *epoch)),
        )
    };
    rank(a)
        .cmp(&rank(b))
        .then_with(|| where_they_part(&a.commits, &b.commits))
}

/// Compares the hashes of the oldest epoch that is in both lists and differs. Without a common
/// Commit that is the oldest epoch in both.
fn where_they_part(a: &[(u64, CommitHash)], b: &[(u64, CommitHash)]) -> Ordering {
    a.iter()
        .filter_map(|(epoch, hash)| {
            let other = b.binary_search_by_key(epoch, |commit| commit.0).ok()?;
            Some(hash.cmp(&b[other].1))
        })
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::account::{InstallationId, PeerId};
    use crate::group::TIP_COMMITS;
    use crate::group::roster::Person;

    /// Device `d` of person `p`.
    fn device(p: u8, d: u8) -> DeviceId {
        DeviceId {
            installation: InstallationId([d; 32]),
            peer: PeerId([p; 32]),
        }
    }

    /// Person 1 with devices 1 and 2, and person 2 with device 3.
    fn roster() -> Roster {
        let person = |devices: &[u8]| Person {
            name: String::new(),
            stays: BTreeSet::new(),
            devices: devices.iter().map(|d| InstallationId([*d; 32])).collect(),
        };
        Roster {
            people: BTreeMap::from([
                (PeerId([1; 32]), person(&[1, 2])),
                (PeerId([2; 32]), person(&[3])),
            ]),
            ..Roster::default()
        }
    }

    /// A branch whose Commits from epoch `first` on have these first hash bytes.
    fn tip(first: u64, hashes: &[u8], leaves: &[DeviceId]) -> Tip {
        let commit = |(i, hash): (usize, &u8)| (first + i as u64, CommitHash([*hash; 32]));
        Tip {
            commits: hashes.iter().enumerate().map(commit).collect(),
            leaves: leaves.to_vec(),
        }
    }

    #[track_caller]
    fn wins(a: &Tip, b: &Tip) {
        assert_eq!(compare(a, b, &roster()), Ordering::Less);
        assert_eq!(compare(b, a, &roster()), Ordering::Greater);
    }

    #[test]
    fn fewer_outsiders_beat_length() {
        let clean = tip(0, &[0, 9, 9, 9], &[device(1, 1)]);
        let hashes = [&[0][..], &[1; 30]].concat();
        let outsider = tip(0, &hashes, &[device(1, 1), device(7, 7)]);
        wins(&clean, &outsider);
    }

    #[test]
    fn then_revoked_then_length_then_hash() {
        let (good, revoked, outsider) = (device(1, 1), device(1, 9), device(7, 7));
        // One outsider loses to any number of revoked devices.
        wins(
            &tip(0, &[0, 9], &[good, revoked, device(2, 8)]),
            &tip(0, &[0, 1, 1], &[good, outsider]),
        );
        // With as many outsiders, a revoked device loses even on the longer branch.
        wins(
            &tip(0, &[0, 9], &[good, outsider]),
            &tip(0, &[0, 1, 1], &[good, outsider, revoked]),
        );
        // Then length, whatever the hashes and the number of good leaves.
        wins(
            &tip(0, &[0, 9, 9], &[good, revoked]),
            &tip(0, &[0, 1], &[good, device(1, 2), revoked]),
        );
        wins(&tip(0, &[0, 1], &[good]), &tip(0, &[0, 2], &[good]));
        let same = tip(0, &[0, 1], &[good]);
        assert_eq!(compare(&same, &same, &roster()), Ordering::Equal);
    }

    #[test]
    fn the_first_difference_decides() {
        wins(&tip(0, &[0, 5, 1, 9], &[]), &tip(0, &[0, 5, 2, 8], &[]));
        wins(
            &tip(0, &[0, 5, 1, 9, 9], &[]),
            &tip(0, &[0, 5, 2, 1, 1], &[]),
        );
    }

    #[test]
    fn without_a_common_commit_the_oldest_shared_epoch_decides() {
        let (mut a, mut b) = ([9; TIP_COMMITS], [1; TIP_COMMITS]);
        (a[0], b[0]) = (1, 2);
        wins(&tip(100, &a, &[]), &tip(100, &b, &[]));
        // Epochs 100 and 101 are in one list only, so 102 decides.
        wins(&tip(102, &[1, 9], &[]), &tip(100, &[0, 0, 2, 1], &[]));
    }

    #[test]
    fn only_commits_without_a_child_are_candidates() {
        let hash = |n: u8| CommitHash([n; 32]);
        // 0 has the children 1 and 2, and 1 has 3. The order of the list does not matter.
        let tree = [
            (hash(3), Some(hash(1))),
            (hash(0), None),
            (hash(2), Some(hash(0))),
            (hash(1), Some(hash(0))),
        ];
        assert_eq!(ends(&tree), [hash(3), hash(2)]);
        assert_eq!(ends(&tree[1..2]), [hash(0)]);
        // A device that joined at 1 does not know its parent.
        assert_eq!(ends(&tree[3..]), [hash(1)]);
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
    }

    #[test]
    fn compare_is_a_total_order() {
        let mut rng = Rng(0x4d39_6368_6f6f_7365);
        let now = roster();
        // Two allowed devices, two revoked ones and two outsiders.
        let pool = [(1, 1), (2, 3), (1, 8), (2, 9), (7, 7), (8, 8)].map(|(p, d)| device(p, d));
        // How often the hashes decided, so that they do not go untested.
        let mut by_hash = 0;
        for tree in 0..2_000 {
            // Whole branches, each forked from an earlier one. Most end at the same epoch, since
            // only then do hashes decide, and many parted before the epochs a tip names.
            let end = 2 + rng.below(3 * TIP_COMMITS);
            let mut branches = vec![vec![CommitHash([0; 32])]];
            for _ in 0..7 {
                let from = &branches[rng.below(branches.len())];
                let keep = 1 + rng.below(from.len());
                let mut branch = from[..keep].to_vec();
                let end = end + usize::from(rng.below(4) == 0);
                while branch.len() < end {
                    let mut hash = [0; 32];
                    hash[..8].copy_from_slice(&rng.next().to_be_bytes());
                    branch.push(CommitHash(hash));
                }
                branches.push(branch);
            }
            let tips: Vec<Tip> = branches
                .iter()
                .map(|branch| {
                    let first = branch.len().saturating_sub(TIP_COMMITS);
                    let commits = (first..branch.len()).map(|i| (i as u64, branch[i]));
                    // Few different counts, so that ties are common.
                    let leaves = pool.iter().filter(|_| rng.below(8) == 0);
                    Tip {
                        commits: commits.collect(),
                        leaves: leaves.copied().collect(),
                    }
                })
                .collect();
            let order: Vec<Vec<Ordering>> = tips
                .iter()
                .map(|a| tips.iter().map(|b| compare(a, b, &now)).collect())
                .collect();
            let refused = |tip: &Tip| {
                let outside = tip.leaves.iter().filter(|d| d.peer.0[0] > 2).count();
                (
                    outside,
                    tip.leaves.iter().filter(|d| !now.allows(**d)).count(),
                )
            };
            for a in 0..tips.len() {
                for b in 0..tips.len() {
                    assert_eq!(order[a][b], order[b][a].reverse(), "tree {tree}");
                    let same = branches[a] == branches[b];
                    assert!(order[a][b].is_ne() || same, "tree {tree}: two branches tie");
                    let tie = refused(&tips[a]) == refused(&tips[b]);
                    by_hash += usize::from(tie && !same && branches[a].len() == branches[b].len());
                    for c in 0..tips.len() {
                        if order[a][b].is_lt() && order[b][c].is_lt() {
                            assert!(order[a][c].is_lt(), "tree {tree}: a circle");
                        }
                    }
                }
            }
        }
        assert!(by_hash > 2_000, "hashes decided only {by_hash} pairs");
    }
}

#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Whose turn it is to commit what the member list and the MLS state differ in, and that it is done
//! whoever fails (M9 design 7.1, 7.5). The cores' clocks stand still between two steps of `pass`.
include!("support/group_network.rs");

use chat_core::storage_fixture::{CommitFault, entry_hash};

const DAY: u64 = 86_400_000;
const WALL: u64 = NOW * 1000;
/// Entry kinds, as `group_entry` and an entry's third byte have them.
const COMMIT: u8 = 3;
const WELCOME: u8 = 4;
const REFLECTED: u8 = 5;

impl GroupNet {
    /// The first `n` cores, whose turn comes first at the front.
    fn by_turn(&self, n: usize) -> Vec<usize> {
        let mut cores: Vec<_> = (0..n).collect();
        cores.sort_by_key(|core| self.id(*core));
        cores
    }
    /// Lets this much of the schedulers' time go by, and everything that comes of it happen.
    async fn pass(&self, ms: u64) {
        assert_eq!(ms % 500, 0);
        for _ in 0..ms / 500 {
            self.advance(500);
            self.settle().await;
        }
    }
    /// Everything between now and the smallest device's turn being over.
    async fn first_turn(&self) {
        self.pass(1_500).await;
    }
    /// The Commits that a device has since the first one, which `found` made.
    async fn commits(&self, n: usize, group: GroupId) -> Vec<EntryHash> {
        let entries = self.store(n).group_look(group).await.unwrap().entries;
        let commits = entries.into_iter().filter(|entry| entry.1 == COMMIT);
        commits.map(|entry| entry.0).skip(1).collect()
    }
    /// The Commits that a device gave to others as their maker.
    async fn made(&self, n: usize) -> BTreeSet<EntryHash> {
        let sent = self.trace(n).await.sent.into_iter();
        let entries = sent.filter_map(|frame| match GroupFrame::decode(&frame.1).unwrap() {
            GroupFrame::Put { entries, .. } => Some(entries),
            _ => None,
        });
        let commits = entries.flatten().filter(|entry| entry[2] == COMMIT);
        commits.map(|entry| entry_hash(&entry)).collect()
    }
    async fn tip(&self, n: usize, group: GroupId) -> (u64, CommitHash) {
        let status = self.store(n).group_status(group).await.unwrap();
        *status.tip.commits.last().unwrap()
    }
    /// The devices with a leaf in the state that `n` is in.
    async fn leaves(&self, n: usize, group: GroupId) -> Vec<DeviceId> {
        let status = self.store(n).group_status(group).await.unwrap();
        status.tip.leaves
    }
    async fn has(&self, n: usize, group: GroupId, device: usize) -> bool {
        self.leaves(n, group).await.contains(&self.id(device))
    }
    /// Someone the founder invited asks for a leaf, and `n` hears of it.
    async fn ask_in(&self, group: GroupId, founder: usize, n: usize, guest: usize) -> Vec<u8> {
        let (person, first) = (self.person(guest), StayId(group.0));
        let accept = person.accept(group, "guest", &self.person(founder), first, &[]);
        let record = person.published(&self.records[&self.cores[guest].account]);
        let join = self.store(guest).group_ask(group, WALL).await.unwrap();
        self.tell(group, n, &[&accept.entry, &record.entry, &join])
            .await;
        join
    }
    async fn tell(&self, group: GroupId, n: usize, entries: &[&Vec<u8>]) {
        let mut hashes = Vec::new();
        for entry in entries {
            hashes.push(self.change(n, group, entry).await);
        }
        self.spread(n, group, &hashes).await;
        self.settle().await;
    }
    async fn never_commit(&self, n: usize, never: bool) {
        let account = &self.core(n).account;
        account.group_test_never_commit(never).await.unwrap();
    }
}

#[tokio::test]
async fn the_smallest_online_device_commits() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let order = net.by_turn(3);
    // The last in the order founds the group and is the first to hear of the guest.
    let group = net.found(&[order[2], order[0], order[1]]).await;
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        net.link(a, b).await;
    }
    net.settle().await;
    net.ask_in(group, order[2], order[2], 3).await;
    net.first_turn().await;
    net.pass(30_000).await;
    let made = net.made(order[0]).await;
    assert_eq!(made.len(), 1);
    for n in order {
        assert_eq!(BTreeSet::from_iter(net.commits(n, group).await), made);
        assert!(net.has(n, group, 3).await);
    }
}

#[tokio::test]
async fn the_next_device_takes_over() {
    for off in [true, false] {
        let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let order = net.by_turn(3);
        let group = net.found(&[order[2], order[0], order[1]]).await;
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            net.link(a, b).await;
        }
        net.never_commit(order[0], !off).await;
        net.settle().await;
        net.ask_in(group, order[2], order[2], 3).await;
        if off {
            net.stop(order[0]).await;
        }
        // What others write meanwhile does not put it off. The writer itself would not wait for that long.
        net.never_commit(order[2], true).await;
        for n in 0..5 {
            net.say(order[2], group, &format!("text {n}")).await;
            net.pass(2_000).await;
        }
        assert!(net.commits(order[1], group).await.is_empty(), "too early");
        net.pass(2_000).await;
        assert_eq!(net.made(order[1]).await.len(), 1, "off {off}");
        for n in &order[1..] {
            assert_eq!(net.commits(*n, group).await.len(), 1);
            assert!(net.has(*n, group, 3).await);
        }
    }
}

/// Whoever did part of the work may be at the rest, so the next device gives it another turn.
#[tokio::test]
async fn a_commit_that_does_part_starts_the_turn_over() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let [first, next] = net.by_turn(2)[..] else {
        panic!()
    };
    let group = net.found(&[first, next, 2]).await;
    net.never_commit(first, true).await;
    let removal = net.person(first).remove(group, net.core(2).peer);
    net.tell(group, first, &[&removal.entry]).await;
    net.ask_in(group, first, first, 3).await;
    // The next device hears of both at once.
    net.link(first, next).await;
    net.settle().await;
    net.pass(8_000).await;
    let part = net.store(first).group_commit(group, true, WALL).await;
    net.spread(first, group, &part.unwrap().unwrap().entries)
        .await;
    net.settle().await;
    net.pass(10_000).await;
    assert_eq!(net.commits(next, group).await.len(), 1);
    net.pass(2_000).await;
    assert_eq!(net.commits(next, group).await.len(), 2);
    assert!(net.has(next, group, 3).await);
}

/// It has a session with everyone and knows that it has to go.
#[tokio::test]
async fn a_removal_ends_when_the_removed_device_is_the_smallest() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let [gone, next, last] = net.by_turn(3)[..] else {
        panic!()
    };
    let group = net.found(&[last, gone, next]).await;
    net.link_all().await;
    net.settle().await;
    let removal = net.person(last).remove(group, net.core(gone).peer);
    net.tell(group, last, &[&removal.entry]).await;
    net.first_turn().await;
    assert_eq!(net.made(next).await.len(), 1);
    assert!(net.made(gone).await.is_empty() && net.made(last).await.is_empty());
    assert!(!net.has(last, group, gone).await);
    assert!(net.store(gone).group_list().await.unwrap().is_empty());
}

/// It is alone and knows of a guest and of its own removal. Whatever it made would be invalid.
#[tokio::test]
async fn a_device_that_is_out_commits_nothing() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    net.ask_in(group, 0, 1, 2).await;
    let removal = net.person(0).remove(group, net.core(1).peer);
    net.tell(group, 1, &[&removal.entry]).await;
    net.pass(20_000).await;
    assert!(net.commits(1, group).await.is_empty());
    assert_eq!(net.trace(1).await.tries, 0);
}

/// Two devices without a session commit at the same moment, each what it knows.
#[tokio::test]
async fn racing_commits_converge_and_nothing_is_lost() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3], &[4]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.ask_in(group, 0, 0, 3).await;
    net.ask_in(group, 0, 1, 4).await;
    net.first_turn().await;
    let (a, b) = (net.tip(0, group).await, net.tip(1, group).await);
    assert_eq!((a.0, b.0), (2, 2));
    assert!(a.1 != b.1);

    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        net.link(a, b).await;
    }
    net.settle().await;
    // Maybe only the maker of the lost Commit still has the request, and it is third in turn.
    net.pass(24_000).await;
    let tip = net.tip(0, group).await;
    assert_eq!(tip.0, 3, "one Commit brings back what the lost one did");
    for n in 0..3 {
        assert_eq!(net.tip(n, group).await, tip);
        assert_eq!(net.leaves(n, group).await.len(), 5);
        assert!(net.has(n, group, 3).await && net.has(n, group, 4).await);
    }
}

#[tokio::test]
async fn no_second_commit_without_evidence() {
    for confirmed in [true, false] {
        let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let group = net.found(&[0, 1]).await;
        net.ask_in(group, 0, 0, 2).await;
        net.first_turn().await;
        assert_eq!(net.commits(0, group).await.len(), 1, "alone it commits");
        net.ask_in(group, 0, 0, 3).await;
        net.pass(60_000).await;
        assert_eq!(net.commits(0, group).await.len(), 1);

        if confirmed {
            net.never_commit(1, true).await;
            net.link(0, 1).await;
        } else {
            // The other device got the state in another way, and a text of its comes from there.
            let (mine, other) = (net.store(0), net.store(1));
            carry(group, &mine, &other, WALL).await.unwrap();
            let text = other.group_seal(group, "from the new state").await.unwrap();
            let text = other.group_bodies(group, net.id(0), &[text]).await.unwrap();
            mine.group_take(group, net.id(1), &text[0], WALL)
                .await
                .unwrap();
            net.reread(group, &[0]).await;
        }
        net.settle().await;
        net.pass(12_000).await;
        assert_eq!(net.commits(0, group).await.len(), 2, "{confirmed}");
        assert!(net.has(0, group, 3).await);
    }
}

/// Nobody has the last Commit of `0`, and the only other member has to go, so nobody will ever say
/// that it has it, or the one that takes the member out. The group goes on: a guest comes in, or a
/// second device of the person who is left.
#[tokio::test]
async fn the_last_device_left_still_lets_others_in() {
    let own: &[&[usize]] = &[&[0, 2], &[1]];
    for people in [&[&[0][..], &[1], &[2]][..], own] {
        let net = GroupNet::new(people).await;
        let group = net.found(&[0, 1]).await;
        net.store(0).group_renew(group, WALL).await.unwrap();
        let removal = net.person(0).remove(group, net.core(1).peer);
        net.tell(group, 0, &[&removal.entry]).await;
        net.pass(12_000).await;
        assert_eq!(net.leaves(0, group).await, [net.id(0)]);

        if people == own {
            let join = net.store(2).group_ask(group, WALL).await.unwrap();
            net.tell(group, 0, &[&join]).await;
        } else {
            net.ask_in(group, 0, 0, 2).await;
        }
        carry(group, &net.store(0), &net.store(2), WALL)
            .await
            .unwrap();
        net.reread(group, &[2]).await;
        net.link(0, 2).await;
        net.settle().await;
        net.pass(12_000).await;
        assert_eq!(net.commits(0, group).await.len(), 3);
        assert_eq!(net.tip(2, group).await, net.tip(0, group).await);
        assert!(!net.store(0).group_status(group).await.unwrap().unproven);
    }
}

/// A member swaps the device in its account record twice a second, so there is always other work.
#[tokio::test]
async fn a_member_cannot_put_off_what_others_wait_for() {
    for removal in [true, false] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let restless = &net.cores[1];
        let group = if removal {
            let group = net.found(&[0, 1, 2]).await;
            let removal = net.person(0).remove(group, net.core(2).peer);
            net.tell(group, 0, &[&removal.entry]).await;
            group
        } else {
            let group = net.found(&[0, 1]).await;
            net.ask_in(group, 0, 0, 2).await;
            group
        };
        for step in 1..=6 {
            let device = if step % 2 == 0 { restless.seed } else { 99 };
            let newer = record(restless.account, &[device], step);
            let newer = net.person(1).published(&newer);
            net.tell(group, 0, &[&newer.entry]).await;
            net.pass(500).await;
        }
        assert!(!net.commits(0, group).await.is_empty(), "{removal}");
        assert_eq!(net.has(0, group, 2).await, !removal);
    }
}

/// Dies at each write of the Commit, and then once more when only the answer is lost.
#[tokio::test]
async fn commit_and_welcome_are_one_transaction() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    let kinds = async || {
        let entries = net.store(0).group_look(group).await.unwrap().entries;
        let kinds = entries.into_iter().map(|entry| entry.1);
        kinds
            .filter(|kind| (COMMIT..=REFLECTED).contains(kind))
            .collect::<Vec<_>>()
    };
    let first = [COMMIT, WELCOME, REFLECTED];
    assert_eq!(kinds().await, first);
    // The core must not commit by itself, so its clock stands still.
    net.ask_in(group, 0, 0, 2).await;
    let store = net.store(0);
    let before = store.group_look(group).await.unwrap();
    for fault in [CommitFault::WriteDenied, CommitFault::BeforeCommit] {
        store.message_fault(fault).await;
        assert!(store.group_commit(group, false, WALL).await.is_err());
        assert_eq!(store.group_look(group).await.unwrap(), before);
    }
    let mut writes = 0;
    loop {
        store.group_fail_in(Some(writes)).await.unwrap();
        let made = store.group_commit(group, false, WALL).await;
        if store.group_fail_in(None).await.unwrap().is_some() {
            assert_eq!(made.unwrap().unwrap().entries.len(), 3);
            break;
        }
        assert!(made.is_err());
        assert_eq!(store.group_look(group).await.unwrap(), before, "{writes}");
        writes += 1;
    }
    assert!(writes > 5);
    assert_eq!(kinds().await, [first, first].concat());
    assert!(net.has(0, group, 2).await);
}

/// Storage fails while the device commits, which locks the account. It does the work after it is
/// opened again, and nobody has to tell it anything.
#[tokio::test]
async fn a_commit_that_fails_is_made_after_a_restart() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    net.ask_in(group, 0, 0, 2).await;
    net.store(0).group_fail_in(Some(4)).await.unwrap();
    net.advance(1_500);
    let account = &net.core(0).account;
    net.until(async || account.group_test_trace().await.is_err())
        .await;
    net.stop(0).await;
    net.start(0).await;
    net.settle().await;
    assert!(net.commits(0, group).await.is_empty());
    net.first_turn().await;
    assert_eq!(net.commits(0, group).await.len(), 1);
    assert!(net.has(0, group, 2).await);
}

/// Nothing comes of its first tries. It tries again by itself, and less and less often.
#[tokio::test]
async fn a_device_that_cannot_commit_tries_again() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    net.never_commit(0, true).await;
    net.ask_in(group, 0, 0, 2).await;
    net.pass(20_000).await;
    let tries = net.trace(0).await.tries;
    assert!((2..=4).contains(&tries), "{tries}");
    assert!(net.commits(0, group).await.is_empty());
    net.never_commit(0, false).await;
    net.pass(25_000).await;
    assert_eq!(net.commits(0, group).await.len(), 1);
}

#[tokio::test]
async fn thirty_joins_take_two_commits() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let order = net.by_turn(2);
    let (maker, other) = (order[0], order[1]);
    let group = net.found(&[maker, other]).await;
    net.never_commit(other, true).await;
    net.link(0, 1).await;
    net.settle().await;
    let mut entries = Vec::new();
    for seed in 30..36u8 {
        let person = TestPerson::new(seed);
        let devices: Vec<_> = (0..5)
            .map(|n| 5 * (seed - 29) + n)
            .map(|key| person.rogue(group, key, person.device(key).installation, key))
            .collect();
        let (founder, first) = (net.person(maker), StayId(group.0));
        entries.push(person.accept(group, "many", &founder, first, &[]).entry);
        let devices: Vec<_> = devices.iter().collect();
        entries.push(person.record_of(&devices, 10).entry);
        entries.extend(devices.iter().map(|device| device.ask(WALL, 3_600)));
    }
    net.tell(group, maker, &entries.iter().collect::<Vec<_>>())
        .await;
    for (commits, leaves) in [(1, 22), (2, 32)] {
        let mut waited = 0;
        while net.commits(other, group).await.len() < commits {
            assert!(waited < 1_500, "{commits}");
            net.pass(500).await;
            waited += 500;
        }
        assert_eq!(net.leaves(other, group).await.len(), leaves);
    }
    net.pass(12_000).await;
    assert_eq!(net.commits(other, group).await.len(), 2);
}

#[tokio::test]
async fn a_dated_record_with_the_same_devices_makes_no_commit() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 2).await;
    net.settle().await;
    let changes = async |n| net.store(n).group_look(group).await.unwrap().changes;
    let before = changes(0).await;
    let newer = record(net.cores[1].account, &[net.cores[1].seed], 5);
    let newer = net.person(1).published(&newer);
    net.tell(group, 0, &[&newer.entry]).await;
    net.pass(30_000).await;
    for n in [0, 2] {
        assert_eq!(changes(n).await, before + 1);
        assert!(net.commits(n, group).await.is_empty());
    }
}

/// `0` has had its keys for 30 days, or for 28, when no device is due yet, and `1` has new ones.
#[tokio::test]
async fn keys_older_than_30_days_are_renewed_when_connected() {
    for (days, renewed) in [(30, 1), (28, 0)] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1]).await;
        let (store, other) = (net.store(0), net.store(1));
        let old = store.group_renew(group, WALL - days * DAY).await.unwrap();
        carry(group, &store, &other, WALL).await.unwrap();
        let entries = old.unwrap().entries;
        let to = net.id(1);
        store.group_handed(group, &entries, to).await.unwrap();
        net.reread(group, &[0, 1]).await;
        let before = net.commits(0, group).await.len();
        net.pass(31_000).await;
        assert_eq!(net.commits(0, group).await.len(), before, "alone");

        net.link(0, 1).await;
        net.settle().await;
        net.pass(45_000).await;
        assert_eq!(net.commits(0, group).await.len(), before + renewed);
        assert_eq!(net.tip(0, group).await, net.tip(1, group).await);
    }
}

/// The Commit is for a guest, and gives its maker new keys too.
#[tokio::test]
async fn any_commit_counts_as_new_keys() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    let store = net.store(0);
    store.group_renew(group, WALL - 30 * DAY).await.unwrap();
    net.reread(group, &[0]).await;
    // Nobody has the old Commit yet, so nothing follows it before the devices meet.
    net.ask_in(group, 0, 0, 2).await;
    net.pass(12_000).await;
    assert_eq!(net.commits(0, group).await.len(), 1);
    net.never_commit(1, true).await;
    net.link(0, 1).await;
    net.settle().await;
    net.pass(45_000).await;
    assert_eq!(net.commits(0, group).await.len(), 2);
    assert!(net.has(1, group, 2).await);
}

#[tokio::test]
async fn a_repeated_join_adds_once() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    let join = net.ask_in(group, 0, 0, 2).await;
    for n in [0, 1] {
        net.tell(group, n, &[&join]).await;
    }
    // Without the changes the guest would not know them for members.
    carry(group, &net.store(0), &net.store(2), WALL)
        .await
        .unwrap();
    net.reread(group, &[2]).await;
    net.link(0, 2).await;
    net.link(1, 2).await;
    net.settle().await;
    net.pass(12_000).await;
    assert_eq!(net.commits(0, group).await.len(), 1);
    assert_eq!(net.tip(2, group).await, net.tip(0, group).await);

    // The guest gives its leaf new keys, and then its old request comes again.
    let renewed = net.store(2).group_renew(group, WALL).await.unwrap();
    net.spread(2, group, &renewed.unwrap().entries).await;
    net.settle().await;
    for n in 0..3 {
        net.tell(group, n, &[&join]).await;
    }
    net.pass(30_000).await;
    for n in 0..3 {
        assert_eq!(net.tip(n, group).await.0, 3);
        assert_eq!(net.tip(n, group).await, net.tip(0, group).await);
        assert_eq!(net.leaves(n, group).await.len(), 3);
    }
}

/// It asked for a new leaf, which only others can give it. Until then it does the rest.
#[tokio::test]
async fn a_device_that_waits_still_commits() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let again = net.store(1).group_ask(group, WALL + 1).await.unwrap();
    let removal = net.person(0).remove(group, net.core(2).peer);
    net.tell(group, 1, &[&again, &removal.entry]).await;
    net.first_turn().await;
    assert_eq!(net.commits(1, group).await.len(), 1);
    assert_eq!(net.leaves(1, group).await.len(), 2);
    net.pass(30_000).await;
    assert_eq!(net.commits(1, group).await.len(), 1);
}

/// The smallest device was off while someone was taken out and much was written. When it is back it
/// knows of the removal before it has come to the Commit, and that is not work for it.
#[tokio::test]
async fn a_device_that_catches_up_does_not_commit_what_is_done() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let order = net.by_turn(2);
    let (back, other) = (order[0], order[1]);
    let group = net.found(&[other, back, 2]).await;
    for n in 0..300 {
        net.write(other, group, &format!("text {n}")).await;
    }
    let removal = net.person(other).remove(group, net.core(2).peer);
    net.tell(group, other, &[&removal.entry]).await;
    net.first_turn().await;
    assert_eq!(net.commits(other, group).await.len(), 1);
    net.link(back, other).await;
    net.until(async || net.trace(back).await.taken.len() >= 20)
        .await;
    assert!(net.commits(back, group).await.is_empty(), "half way");
    net.advance(1_500);
    net.settle().await;
    net.pass(12_000).await;
    assert_eq!(net.texts(back, group).await.len(), 300);
    assert_eq!(net.commits(back, group).await.len(), 1);
    assert!(net.made(back).await.is_empty());
}

/// Before a text is sealed: at once, whoever's turn it is and whether or not others have the last
/// Commit.
#[tokio::test]
async fn removals_are_committed_before_a_text() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let order = net.by_turn(3);
    let [first, gone, last] = order[..] else {
        panic!()
    };
    let group = net.found(&[last, first, gone]).await;
    net.ask_in(group, last, last, 3).await;
    net.first_turn().await;
    assert_eq!(net.commits(last, group).await.len(), 1, "nobody has it");
    let account = &net.core(last).account;
    account.group_test_commit_removals(group).await.unwrap();
    assert_eq!(net.commits(last, group).await.len(), 1, "nobody has to go");

    let removal = net.person(last).remove(group, net.core(gone).peer);
    net.tell(group, last, &[&removal.entry]).await;
    account.group_test_commit_removals(group).await.unwrap();
    assert!(!net.has(last, group, gone).await);
    net.link(first, last).await;
    net.settle().await;
    assert_eq!(net.tip(first, group).await, net.tip(last, group).await);
}

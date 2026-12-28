#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A device that cannot follow the winning branch by itself finds that out, asks to come in again,
//! and loses as little as possible (M9 design 7.4, 8.3, 8.4).
include!("support/group_network.rs");

use chat_core::storage_fixture::{Judged, PlainRecord, entry_hash, with_join_at};

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 86_400_000;
const WALL: u64 = NOW * 1000;
/// Entry kinds, as `group_entry` and an entry's third byte have them.
const APP: u8 = 2;
const WELCOME: u8 = 4;
const JOIN: u8 = 6;

impl GroupNet {
    async fn tip(&self, n: usize, group: GroupId) -> (u64, CommitHash) {
        let status = self.store(n).group_status(group).await.unwrap();
        *status.tip.commits.last().unwrap()
    }
    /// `n` asks for a new leaf at this time of its clock, and nobody hears of it yet.
    async fn asks_again(&self, n: usize, group: GroupId, wall: u64) -> Vec<u8> {
        let store = self.store(n);
        let join = store.group_ask(group, wall).await.unwrap();
        let taken = store.group_take(group, self.id(n), &join, wall).await;
        assert!(taken.unwrap().fresh);
        join
    }
    /// `by` grants a request of `n`, which gets everything there is. Whether it is where `by` is.
    async fn granted(&self, by: usize, n: usize, group: GroupId, join: &[u8], wall: u64) -> bool {
        let (giver, store) = (self.store(by), self.store(n));
        let taken = giver.group_take(group, self.id(n), join, wall).await;
        assert!(taken.unwrap().fresh);
        let made = giver.group_commit(group, false, wall).await.unwrap();
        let made = made.expect("nothing to grant");
        carry(group, &giver, &store, wall).await.unwrap();
        let handed = giver.group_handed(group, &made.entries[..1], self.id(n));
        handed.await.unwrap();
        self.tip(n, group).await == self.tip(by, group).await
    }
    /// Lets this much of the schedulers' time go by in steps, and everything that comes of it happen.
    async fn pass(&self, ms: u64, step: u64) {
        for _ in 0..ms / step {
            self.advance(step);
            self.settle().await;
        }
    }
    /// `by` takes in someone who accepted an invite of `founder`. The others do not hear of it.
    /// Returns the guest's request.
    async fn comes_in(
        &self,
        group: GroupId,
        (founder, by): (usize, usize),
        guest: usize,
    ) -> Vec<u8> {
        let (person, first) = (self.person(guest), StayId(group.0));
        let accept = person.accept(group, "guest", &self.person(founder), first, &[]);
        let record = person.published(&self.records[&self.cores[guest].account]);
        let join = self.store(guest).group_ask(group, WALL).await.unwrap();
        for entry in [&accept.entry, &record.entry, &join] {
            self.change(by, group, entry).await;
        }
        let made = self.store(by).group_commit(group, false, WALL).await;
        made.unwrap().expect("nothing to commit");
        self.bring(group, by, &[guest]).await;
        join
    }
    /// `to` get everything `from` has for them, and `from` knows that.
    async fn bring(&self, group: GroupId, from: usize, to: &[usize]) {
        let giver = self.store(from);
        for n in to {
            carry(group, &giver, &self.store(*n), WALL).await.unwrap();
            let log = giver.group_heads(group, self.id(*n)).await.unwrap();
            let log: Vec<_> = log.into_iter().map(|head| head.1).collect();
            let handed = giver.group_handed(group, &log, self.id(*n)).await;
            handed.unwrap();
        }
    }
    /// `by` makes this many Commits that only these others get.
    async fn go_on(&self, group: GroupId, by: usize, others: &[usize], commits: usize) {
        for _ in 0..commits {
            let store = self.store(by);
            let made = store.group_make(group, None, &[], &[], &[], WALL).await;
            made.unwrap();
        }
        self.bring(group, by, others).await;
    }
    /// How many leaves these devices asked for as far as they told others.
    async fn rejoins(&self, cores: &[usize]) -> Vec<usize> {
        let mut rejoins = Vec::new();
        for n in cores {
            let sent = self.trace(*n).await.sent.into_iter();
            let entries = sent.filter_map(|frame| match GroupFrame::decode(&frame.1).unwrap() {
                GroupFrame::Put { entries, .. } => Some(entries),
                _ => None,
            });
            let joins = entries.flatten().filter(|entry| entry[2] == JOIN);
            let joins: BTreeSet<_> = joins.map(|entry| entry_hash(&entry)).collect();
            rejoins.push(joins.len());
        }
        rejoins
    }
    /// All of them are in the state that `first` is in, and just these have a leaf in it.
    async fn in_one_state(&self, group: GroupId, first: usize, others: &[usize]) {
        let status = self.store(first).group_status(group).await.unwrap();
        let mut all = vec![self.id(first)];
        for n in others {
            all.push(self.id(*n));
            assert_eq!(
                self.tip(*n, group).await,
                self.tip(first, group).await,
                "{n}"
            );
        }
        assert_eq!(
            BTreeSet::from_iter(status.tip.leaves),
            BTreeSet::from_iter(all)
        );
    }
    /// What `n` signs if it says that its state is this many epochs ahead, on a branch of its own.
    async fn claim(&self, n: usize, group: GroupId, ahead: u64) -> Vec<u8> {
        let (epoch, _) = self.tip(n, group).await;
        let end = epoch + ahead;
        let commits = (end - 31..=end).map(|epoch| (epoch, CommitHash([0xc1; 32])));
        let store = self.store(n);
        store.group_claim(group, commits.collect()).await.unwrap()
    }
    async fn lost(&self, n: usize, group: GroupId) -> bool {
        self.store(n).group_status(group).await.unwrap().lost
    }
    /// `n` hears from `from` where that one is.
    async fn judge(&self, n: usize, group: GroupId, from: usize, now: u64) -> Judged {
        let info = self.store(from).group_info(group, self.id(n)).await;
        let info = info.unwrap().expect("no state");
        let store = self.store(n);
        let judged = store.group_judge(group, self.id(from), &info, now).await;
        judged.unwrap()
    }
    async fn never_commit(&self, n: usize, never: bool) {
        let account = &self.core(n).account;
        account.group_test_never_commit(never).await.unwrap();
    }
    /// 0 and the others went on without each other for so long that the others cannot come over to
    /// the branch of 0, which wins.
    async fn split(&self, others: &[usize]) -> GroupId {
        let group = self.found(&[&[0], others].concat()).await;
        self.go_on(group, 0, &[], 12).await;
        self.go_on(group, others[0], &others[1..], 7).await;
        self.reread(group, &[&[0], others].concat()).await;
        group
    }
    async fn own_keys(&self, n: usize) -> usize {
        self.store(n).mls_global_rows(None).await.unwrap().len()
    }
}

// The keys of a request

/// A guest may wait for longer than entries are kept, and a Welcome for the request before the
/// newest one may still be on its way.
#[tokio::test]
async fn the_key_of_a_request_stays_while_it_can_be_answered() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let (store, before) = (net.store(1), net.own_keys(1).await);
    let first = net.asks_again(1, group, WALL + DAY).await;
    store.group_prune(group, WALL + 40 * DAY).await.unwrap();
    let second = net.asks_again(1, group, WALL + 40 * DAY).await;
    store.group_prune(group, WALL + 69 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before + 2);
    assert!(net.granted(0, 1, group, &first, WALL + 69 * DAY).await);
    assert!(net.granted(0, 1, group, &second, WALL + 69 * DAY).await);

    // 30 days after the newer one was made nothing of the older one is on its way any more.
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let (store, before) = (net.store(1), net.own_keys(1).await);
    net.asks_again(1, group, WALL + DAY).await;
    let second = net.asks_again(1, group, WALL + 2 * DAY).await;
    store.group_prune(group, WALL + 33 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before + 1);
    assert!(net.granted(0, 1, group, &second, WALL + 33 * DAY).await);
}

/// The seven days count from the Welcome that used the key, not from the first one of all.
#[tokio::test]
async fn the_key_of_a_rejoin_stays_for_7_days_too() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let (store, back) = (net.store(1), WALL + 40 * DAY);
    store.group_prune(group, back).await.unwrap();
    let before = net.own_keys(1).await;
    let join = net.asks_again(1, group, back).await;
    assert!(net.granted(0, 1, group, &join, back).await);
    store.group_prune(group, back + 6 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before + 1);
    store.group_prune(group, back + 8 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before);
}

/// Every new 1:1 conversation makes a KeyPackage, and of those only the newest 64 stay.
#[tokio::test]
async fn direct_key_packages_push_out_no_request() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let store = net.store(1);
    let join = net.asks_again(1, group, WALL).await;
    let messages = store.messages().await.unwrap();
    for _ in 0..70 {
        messages.mls_key_package().await.unwrap();
    }
    let kept = net.own_keys(1).await;
    messages.mls_key_package().await.unwrap();
    assert_eq!(net.own_keys(1).await, kept, "the limit still holds");
    assert!(net.granted(0, 1, group, &join, WALL).await);
}

/// Any member can put a copy of the KeyPackage into a request with another time.
#[tokio::test]
async fn a_forged_request_deletes_no_key() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let (store, late) = (net.store(1), WALL + 31 * DAY);
    let join = net.asks_again(1, group, WALL).await;
    let forged = with_join_at(group, &join, WALL + DAY);
    let taken = store.group_take(group, net.id(2), &forged, WALL).await;
    assert!(taken.unwrap().fresh);
    store.group_prune(group, late).await.unwrap();
    // It stays for no longer than other entries.
    let entries = store.group_look(group).await.unwrap().entries;
    assert!(entries.iter().all(|entry| entry.0 != entry_hash(&forged)));
    assert!(net.granted(0, 1, group, &join, late).await);
}

// Finding out

/// A line went for a while, and somebody came in on each side.
#[tokio::test]
async fn only_the_losing_side_rejoins() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.found(&[0, 1]).await;
    net.comes_in(group, (0, 0), 2).await;
    net.comes_in(group, (0, 1), 3).await;
    net.go_on(group, 0, &[2], 12).await;
    net.go_on(group, 1, &[3], 7).await;
    net.reread(group, &[0, 1, 2, 3]).await;
    for (a, b) in [(0, 1), (0, 2), (1, 3)] {
        net.link(a, b).await;
    }
    net.settle().await;
    for (a, b) in [(0, 3), (1, 2), (2, 3)] {
        net.link(a, b).await;
    }
    net.settle().await;
    net.pass(90_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2, 3]).await;
    assert_eq!(net.rejoins(&[0, 1, 2, 3]).await, [0, 1, 0, 1]);
}

/// Its path has a secret for everyone, and only one device finds its own broken.
#[tokio::test]
async fn a_commit_only_some_can_open_heals() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link_all().await;
    net.settle().await;
    net.store(2).group_lose_keys(group).await.unwrap();
    let made = net.store(0).group_renew(group, WALL).await.unwrap();
    net.spread(0, group, &made.unwrap().entries).await;
    net.settle().await;
    let (new, old) = (net.tip(0, group).await, net.tip(2, group).await);
    assert_eq!((net.tip(1, group).await, old.0 + 1), (new, new.0));
    net.pass(60_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2]).await;
    assert_eq!(net.rejoins(&[0, 1, 2]).await, [0, 0, 1]);
}

/// The device that won at first is the only one that can say when it does so no more.
#[tokio::test]
async fn a_branch_that_wins_later_is_heard_of() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.go_on(group, 0, &[], 7).await;
    net.go_on(group, 1, &[], 10).await;
    net.reread(group, &[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    let lost = async || [net.lost(0, group).await, net.lost(1, group).await];
    assert_eq!(lost().await, [true, false]);
    net.go_on(group, 0, &[], 6).await;
    net.reread(group, &[0]).await;
    net.settle().await;
    assert_eq!(lost().await, [false, true]);
    net.pass(60_000, 5_000).await;
    net.in_one_state(group, 0, &[1]).await;
    assert_eq!(net.rejoins(&[0, 1]).await, [0, 1]);
}

/// Nobody has the Commits any more that it would need to come after them.
#[tokio::test]
async fn a_device_that_was_off_for_40_days_comes_back() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.go_on(group, 0, &[2], 3).await;
    for n in [0, 2] {
        let store = net.store(n);
        store.group_prune(group, WALL + 40 * DAY).await.unwrap();
    }
    net.go_on(group, 0, &[2], 1).await;
    net.reread(group, &[0, 1, 2]).await;
    net.link_all().await;
    net.settle().await;
    net.pass(60_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2]).await;
    assert_eq!(net.rejoins(&[0, 1, 2]).await, [0, 1, 0]);
}

/// By its clock a KeyPackage is over that is good for the others. MLS asks the computer for the time
/// and not the test, so here the KeyPackage really ends before the device gets the Commit.
#[tokio::test]
async fn a_device_a_day_off_ends_in_the_same_state() {
    const GOOD_FOR: u64 = 4;
    // An account record is good for a day and renewed after 23 hours. Devices talk only while it is
    // good by both clocks, so with sessions no clock is off by more than this.
    const OFF: u64 = 22 * 3_600;
    for (wrong, before, after) in [(NOW + OFF, 0, 86_400), (NOW - OFF, OFF, 600)] {
        let net = GroupNet::lasting(&[&[0], &[1], &[2]], before, after).await;
        let group = net.found(&[0, 1, 2]).await;
        net.link_all().await;
        net.settle().await;
        net.core(1).clock.set_unix_seconds(wrong);

        let (person, first) = (TestPerson::new(50), StayId(group.0));
        let guest = person.rogue(group, 60, person.device(60).installation, 60);
        let accept = person.accept(group, "guest", &net.person(0), first, &[]);
        let record = person.record_of(&[&guest], 10);
        let mut hashes = Vec::new();
        for entry in [&accept.entry, &record.entry] {
            hashes.push(net.change(0, group, entry).await);
        }
        // Last, because it has to be good until `2` has the Commit.
        let started = tokio::time::Instant::now();
        let ask = guest.ask(WALL, GOOD_FOR);
        hashes.push(net.change(0, group, &ask).await);
        let made = net.store(0).group_commit(group, false, WALL).await;
        hashes.extend(made.unwrap().unwrap().entries);
        net.bring(group, 0, &[2]).await;
        assert_eq!(net.tip(2, group).await, net.tip(0, group).await);
        tokio::time::sleep_until(started + Duration::from_secs(GOOD_FOR + 2)).await;
        net.reread(group, &[2]).await;
        net.spread(0, group, &hashes).await;
        net.settle().await;
        assert_eq!(net.tip(1, group).await.0 + 1, net.tip(0, group).await.0);

        net.pass(60_000, 5_000).await;
        for n in [1, 2] {
            assert_eq!(net.tip(n, group).await, net.tip(0, group).await);
        }
        assert_eq!(net.rejoins(&[0, 1, 2]).await, [0, 1, 0]);
        let leaves = net.store(1).group_status(group).await.unwrap().tip.leaves;
        assert!(leaves.contains(&net.id(1)) && leaves.contains(&guest.id()));
    }
}

// Waiting

#[tokio::test]
async fn rejoins_wait_30_s_and_stop_at_3_a_day() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.split(&[1]).await;
    net.never_commit(0, true).await;
    net.link(0, 1).await;
    net.settle().await;
    let mut now = 0;
    for (at, asked) in [(20, 0), (30, 1), (80, 1), (90, 2), (140, 2), (150, 3)] {
        net.pass((at - now) * 1_000, 10_000).await;
        now = at;
        assert_eq!(net.rejoins(&[1]).await, [asked], "after {at} s");
    }
    net.pass(DAY - HOUR, HOUR).await;
    net.pass(55 * MINUTE, 5 * MINUTE).await;
    assert_eq!(net.rejoins(&[1]).await, [3]);
    net.pass(5 * MINUTE + 30_000, 30_000).await;
    assert_eq!(net.rejoins(&[1]).await, [4]);
}

/// The 30 s go on while the app is closed. A phone is often open for less.
#[tokio::test]
async fn a_phone_that_is_open_for_seconds_comes_back() {
    for seconds in [25, 10] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let group = net.split(&[1]).await;
        let asked = async |net: &GroupNet| {
            let entries = net.store(0).group_look(group).await.unwrap().entries;
            entries.iter().filter(|entry| entry.1 == JOIN).count()
        };
        let before = asked(&net).await;
        net.stop(1).await;
        let back = async |net: &GroupNet| net.tip(1, group).await == net.tip(0, group).await;
        let times = net.opened_until(1, &[0], seconds, back).await;
        assert!(times * seconds <= 60, "{times} times {seconds} s");
        assert_eq!(asked(&net).await, before + 1);
    }
}

/// This device looked already, and nobody was there who could let it in.
#[tokio::test]
async fn a_winner_that_comes_a_little_later_is_asked_at_once() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.split(&[1]).await;
    net.link(0, 1).await;
    net.settle().await;
    net.stop(1).await;
    net.pass(30_000, 30_000).await;
    net.open(1).await;
    net.pass(10_000, 5_000).await;
    assert_eq!(net.rejoins(&[1]).await, [0]);
    net.link(0, 1).await;
    net.pass(5_000, 5_000).await;
    assert_eq!(net.rejoins(&[1]).await, [1]);
    assert!(net.lost(1, group).await);
}

/// By then the word that it lost is too old to count, and the winner repeats it only after the first
/// look. It is still the same loss.
#[tokio::test]
async fn a_phone_that_is_opened_less_than_once_a_day_comes_back() {
    for seconds in [0, 6] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let group = net.split(&[1]).await;
        for asked in [0, 1, 0] {
            net.stop(1).await;
            net.open(1).await;
            net.pass(seconds * 1_000, 1_000).await;
            net.link(0, 1).await;
            net.settle().await;
            net.pass(10_000, 1_000).await;
            assert_eq!(net.rejoins(&[1]).await, [asked], "linked after {seconds} s");
            let day = net.store(1).group_age_loss(group, 25 * HOUR).await;
            day.unwrap();
        }
        assert_eq!(net.tip(1, group).await, net.tip(0, group).await);
    }
}

/// They count from when this loss was heard of, however long ago the device had lost before.
#[tokio::test]
async fn a_new_loss_waits_anew() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.go_on(group, 0, &[], 7).await;
    net.go_on(group, 1, &[], 10).await;
    net.reread(group, &[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    // 0 lost after 0 s and after 20 s, and won between.
    for (by, commits, lost) in [(0, 0, true), (0, 6, false), (1, 6, true)] {
        net.go_on(group, by, &[], commits).await;
        net.reread(group, &[by]).await;
        net.settle().await;
        assert_eq!(net.lost(0, group).await, lost);
        net.pass(10_000, 5_000).await;
    }
    net.pass(15_000, 5_000).await;
    assert_eq!(net.rejoins(&[0, 1]).await, [0, 0]);
    net.pass(10_000, 5_000).await;
    assert_eq!(net.rejoins(&[0, 1]).await, [1, 0]);
}

/// The clock was an hour ahead when the device heard of the loss.
#[tokio::test]
async fn a_clock_set_back_makes_no_wait_longer() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.split(&[1]).await;
    assert_eq!(net.judge(1, group, 0, WALL + HOUR).await, Judged::Theirs);
    for (after, asked) in [(0, 0), (29_999, 0), (30_000, 1)] {
        let made = net.store(1).group_ask_in(group, WALL + after, WALL).await;
        assert_eq!(made.unwrap().len(), asked, "{after}");
    }
}

/// 1 and 2 heard of the branch that wins, and then 0 was gone. Only they can help 3, which cannot open
/// a Commit of theirs.
#[tokio::test]
async fn a_lost_branch_lets_its_own_back_in_while_the_winner_is_away() {
    for met in [false, true] {
        let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let group = net.split(&[1, 2, 3]).await;
        for (a, b) in [(1, 2), (1, 3), (2, 3)] {
            net.link(a, b).await;
        }
        for n in [1, 2] {
            if met {
                net.link(0, n).await;
            }
        }
        net.settle().await;
        for (n, lost) in [(1, met), (2, met), (3, false)] {
            assert_eq!(net.lost(n, group).await, lost);
        }
        net.stop(0).await;
        net.store(3).group_lose_keys(group).await.unwrap();
        let made = net.store(1).group_renew(group, WALL).await.unwrap();
        net.spread(1, group, &made.unwrap().entries).await;
        net.settle().await;
        assert_ne!(net.tip(3, group).await, net.tip(1, group).await);
        net.pass(60_000, 5_000).await;
        for n in [2, 3] {
            assert_eq!(net.tip(n, group).await, net.tip(1, group).await, "{met}");
        }
        assert_eq!(net.rejoins(&[1, 2, 3]).await, [0, 0, 1]);

        // The branch of 0 still wins.
        net.open(0).await;
        for n in [1, 2, 3] {
            net.link(0, n).await;
        }
        net.settle().await;
        net.pass(120_000, 5_000).await;
        net.in_one_state(group, 0, &[1, 2, 3]).await;
    }
}

/// 1 let 2 in from a third branch. 2 once lost to 1, but now only to 0, which is gone. 3 needs its help.
#[tokio::test]
async fn a_device_half_way_to_the_winner_lets_others_in() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.go_on(group, 0, &[], 18).await;
    net.go_on(group, 1, &[3], 12).await;
    net.go_on(group, 2, &[], 7).await;
    net.reread(group, &[0, 1, 2, 3]).await;
    net.never_commit(0, true).await;
    for (a, b) in [(1, 2), (2, 0)] {
        net.link(a, b).await;
        net.settle().await;
    }
    net.pass(60_000, 5_000).await;
    assert_eq!(net.tip(2, group).await, net.tip(1, group).await);
    assert!(net.lost(2, group).await && !net.lost(1, group).await);
    net.stop(0).await;

    net.store(3).group_lose_keys(group).await.unwrap();
    let made = net.store(1).group_renew(group, WALL).await.unwrap();
    net.never_commit(1, true).await;
    net.link(2, 3).await;
    net.spread(1, group, &made.unwrap().entries).await;
    net.settle().await;
    assert_ne!(net.tip(3, group).await, net.tip(2, group).await);
    net.pass(60_000, 5_000).await;
    assert_eq!(net.tip(3, group).await, net.tip(2, group).await);
}

/// Everyone who is there has lost to a branch of which nobody is there.
#[tokio::test]
async fn two_halves_that_lost_to_an_absent_branch_find_each_other() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3], &[4]]).await;
    let group = net.found(&[0, 1, 2, 3, 4]).await;
    net.go_on(group, 0, &[], 18).await;
    net.go_on(group, 1, &[2], 12).await;
    net.go_on(group, 3, &[4], 7).await;
    net.reread(group, &[0, 1, 2, 3, 4]).await;
    for (a, b) in [(1, 2), (3, 4), (0, 1), (0, 2), (0, 3), (0, 4)] {
        net.link(a, b).await;
    }
    net.settle().await;
    net.stop(0).await;
    for (a, b) in [(1, 3), (1, 4), (2, 3), (2, 4)] {
        net.link(a, b).await;
    }
    net.settle().await;
    for n in 1..5 {
        assert!(net.lost(n, group).await, "{n}");
    }
    net.pass(60_000, 5_000).await;
    for n in 2..5 {
        assert_eq!(net.tip(n, group).await, net.tip(1, group).await, "{n}");
    }
    assert_eq!(net.rejoins(&[1, 2, 3, 4]).await, [0, 0, 1, 1]);

    net.open(0).await;
    for n in 1..5 {
        net.link(0, n).await;
    }
    net.settle().await;
    net.pass(120_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2, 3, 4]).await;
}

/// Otherwise everyone could wait to come back into a branch where nobody is.
#[tokio::test]
async fn a_device_that_waits_still_commits() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.split(&[1, 2, 3]).await;
    for n in [0, 3] {
        net.never_commit(n, true).await;
    }
    for (a, b) in [(0, 1), (0, 3), (1, 3)] {
        net.link(a, b).await;
    }
    net.settle().await;
    net.pass(40_000, 5_000).await;
    assert_eq!(net.rejoins(&[1, 3]).await, [1, 1]);
    let leaf = async || {
        let status = net.store(1).group_status(group).await.unwrap();
        let mut leaves = status.leaves.into_iter();
        leaves
            .find(|leaf| leaf.device == net.id(3))
            .unwrap()
            .join_at
    };
    let (before, asked_at) = (net.tip(1, group).await, leaf().await);
    let removal = net.person(0).remove(group, net.core(2).peer);
    let removal = net.change(1, group, &removal.entry).await;
    net.spread(1, group, &[removal]).await;
    net.pass(20_000, 5_000).await;
    assert_eq!(net.tip(1, group).await.0, before.0 + 1);
    let status = net.store(1).group_status(group).await.unwrap();
    assert!(!status.tip.leaves.contains(&net.id(2)));
    // The device that wins is there to give 3 its new leaf.
    assert_eq!(leaf().await, asked_at);
}

#[tokio::test]
async fn the_old_state_stays_until_the_welcome() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.split(&[1, 2]).await;
    net.never_commit(0, true).await;
    net.link_all().await;
    net.settle().await;
    net.pass(40_000, 5_000).await;
    assert_eq!(net.rejoins(&[1, 2]).await, [1, 1]);
    // They have each other's request too. A new leaf there would only make their branch longer.
    let before = net.tip(1, group).await;
    net.pass(60_000, 5_000).await;
    assert_eq!(
        [net.tip(1, group).await, net.tip(2, group).await],
        [before; 2]
    );
    net.say(2, group, "while we wait").await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["while we wait"]);

    net.never_commit(0, false).await;
    net.pass(60_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2]).await;
    net.say(2, group, "back again").await;
    net.settle().await;
    // What 2 wrote there was sealed again.
    for n in [0, 1] {
        assert_eq!(net.texts(n, group).await, ["while we wait", "back again"]);
    }
}

/// They left it to the device that wins to give them new leaves, and it went without doing so.
#[tokio::test]
async fn what_the_winner_did_not_do_is_done_when_it_goes() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.split(&[1, 2]).await;
    net.never_commit(0, true).await;
    net.link_all().await;
    net.settle().await;
    let before = net.tip(1, group).await;
    net.pass(60_000, 5_000).await;
    assert_eq!(net.rejoins(&[1, 2]).await, [1, 1]);
    assert_eq!(net.tip(1, group).await, before);
    net.cut(0, 1).await;
    net.cut(0, 2).await;
    net.pass(30_000, 5_000).await;
    assert!(net.tip(1, group).await.0 > before.0);
    assert_eq!(net.tip(2, group).await, net.tip(1, group).await);
}

// What another device says

#[tokio::test]
async fn a_state_info_from_a_removed_device_is_ignored() {
    for removed in [true, false] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        for n in 0..3 {
            net.never_commit(n, true).await;
        }
        let claim = net.claim(2, group, 100).await;
        net.core(2).account.group_test_claim(claim).await.unwrap();
        if removed {
            let removal = net.person(0).remove(group, net.core(2).peer);
            net.change(0, group, &removal.entry).await;
        }
        net.reread(group, &[0]).await;
        net.link(0, 1).await;
        net.link(0, 2).await;
        net.settle().await;
        let asked = net.asked(0, 2).await;
        let asks = |frame: &GroupFrame| matches!(frame, GroupFrame::StateInfo { .. });
        assert!(asked.iter().any(asks));
        net.pass(80_000, 5_000).await;
        assert_eq!(net.rejoins(&[0]).await, [usize::from(!removed)]);
    }
}

/// 0 came to another branch while 1 was taking what it has. So the `Hello` it said before names a
/// state that 1 knows, and only the Commits say that 0 is elsewhere.
#[tokio::test]
async fn a_giver_that_moved_since_its_hello_is_asked_where_it_is() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let old = net.store(0).group_status(group).await.unwrap().tip.commits;
    net.go_on(group, 0, &[], 12).await;
    net.go_on(group, 1, &[], 7).await;
    net.reread(group, &[0, 1]).await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    let old = net.store(0).group_claim(group, old).await.unwrap();
    net.core(0).account.group_test_claim(old).await.unwrap();
    net.link(0, 1).await;
    net.settle().await;
    let asks = |frame: &GroupFrame| matches!(frame, GroupFrame::StateInfo { .. });
    let asked = net.asked(1, 0).await;
    assert_eq!(asked.iter().filter(|frame| asks(frame)).count(), 1);
}

#[tokio::test]
async fn an_epoch_more_than_10000_ahead_is_ignored() {
    for (ahead, asked) in [(10_000, 1), (10_001, 0)] {
        let net = GroupNet::new(&[&[0], &[1]]).await;
        let group = net.found(&[0, 1]).await;
        let claim = net.claim(1, group, ahead).await;
        net.core(1).account.group_test_claim(claim).await.unwrap();
        net.link(0, 1).await;
        net.settle().await;
        net.pass(50_000, 5_000).await;
        assert_eq!(net.rejoins(&[0]).await, [asked], "{ahead}");
    }
}

/// The word of a member counts for itself only, in its own group, and while it is a member.
#[tokio::test]
async fn a_state_is_judged_by_who_signed_it() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let other = net.found(&[0, 1, 2]).await;
    let store = net.store(1);
    let claim = net.claim(2, group, 99).await;
    let elsewhere = net.claim(2, other, 99).await;
    let mut changed = claim.clone();
    *changed.last_mut().unwrap() ^= 1;
    for (from, info) in [(0, &claim), (2, &elsewhere), (2, &changed)] {
        let judged = store.group_judge(group, net.id(from), info, WALL).await;
        assert_eq!(judged.unwrap(), Judged::Ignore);
        assert!(!net.lost(1, group).await);
    }
    let judged = store.group_judge(group, net.id(2), &claim, WALL).await;
    assert_eq!(judged.unwrap(), Judged::Theirs);
    assert!(net.lost(1, group).await);
    assert_eq!(net.judge(1, group, 0, WALL).await, Judged::Mine);

    // It is no member any more, and what it said before does not count either.
    let removal = net.person(0).remove(group, net.core(2).peer);
    net.change(1, group, &removal.entry).await;
    assert!(!net.lost(1, group).await);
    let judged = store.group_judge(group, net.id(2), &claim, WALL).await;
    assert_eq!(judged.unwrap(), Judged::Ignore);
    // Who is no member gets no answer.
    let info = net.store(1).group_info(group, net.id(2)).await;
    assert!(info.unwrap().is_none());
}

/// A branch that lost can still win, and a word that nobody repeats ends after a day.
#[tokio::test]
async fn a_lost_branch_is_not_lost_for_ever() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.split(&[1]).await;
    assert_eq!(net.judge(1, group, 0, WALL).await, Judged::Theirs);
    assert_eq!(net.judge(0, group, 1, WALL).await, Judged::Mine);
    assert_eq!(
        [net.lost(0, group).await, net.lost(1, group).await],
        [false, true]
    );
    net.go_on(group, 1, &[], 6).await;
    assert!(!net.lost(1, group).await, "it is longer now");
    assert_eq!(net.judge(1, group, 0, WALL).await, Judged::Mine);
    assert_eq!(net.judge(0, group, 1, WALL).await, Judged::Theirs);

    let store = net.store(0);
    let asked = async |now| store.group_ask_in(group, now, WALL).await.unwrap().len();
    assert_eq!(asked(WALL + DAY - 1).await, 1);
    // The clock may also have been a day ahead when it was said.
    for now in [WALL + DAY, WALL - DAY] {
        assert_eq!(net.judge(0, group, 1, WALL).await, Judged::Theirs);
        assert_eq!(asked(now).await, 0);
        assert!(!net.lost(0, group).await);
    }
}

/// Then the next word is about the same loss, and the device has waited already. It is another loss
/// if its own branch won meanwhile, or if it got in.
#[tokio::test]
async fn a_word_that_is_too_old_to_count_ends_no_wait() {
    let ends = [
        ("", false),
        ("prune", false),
        ("won", true),
        ("got in", true),
    ];
    for (meanwhile, waits) in ends {
        let net = GroupNet::new(&[&[0], &[1]]).await;
        let group = net.split(&[1]).await;
        assert_eq!(net.judge(1, group, 0, WALL).await, Judged::Theirs);
        let request = net.asks_again(1, group, WALL).await;
        let store = net.store(1);
        let asked = async |now| store.group_ask_in(group, now, WALL).await.unwrap().len();
        // Who said it may be gone for good.
        for day in [1, 2] {
            assert_eq!(asked(WALL + day * DAY).await, 0);
            assert!(!net.lost(1, group).await);
        }
        match meanwhile {
            "prune" => store.group_prune(group, WALL + 2 * DAY).await.unwrap(),
            "won" => net.go_on(group, 1, &[], 6).await,
            "got in" => {
                let (add, old) = ([request], [net.id(1)]);
                let made = net.store(0);
                let made = made.group_make(group, None, &add, &old, &[], WALL).await;
                made.unwrap();
                net.bring(group, 0, &[1]).await;
                assert_eq!(net.tip(1, group).await, net.tip(0, group).await);
                net.go_on(group, 1, &[], 7).await;
            }
            _ => {}
        }
        net.go_on(group, 0, &[], 12).await;
        let now = WALL + 3 * DAY;
        assert_eq!(net.judge(1, group, 0, now).await, Judged::Theirs);
        assert_eq!(asked(now).await, usize::from(!waits), "{meanwhile}");
        if waits {
            assert_eq!(asked(now + 29_999).await, 0, "{meanwhile}");
            assert_eq!(asked(now + 30_000).await, 1, "{meanwhile}");
        }
    }
}

// Welcomes

/// A member puts a device that has a state into its own branch, with the KeyPackage of long ago.
#[tokio::test]
async fn a_welcome_i_did_not_ask_for_is_ignored() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0]).await;
    let join = net.comes_in(group, (0, 0), 1).await;
    net.go_on(group, 1, &[], 7).await;
    net.go_on(group, 0, &[], 12).await;
    let store = net.store(1);
    let (tip, keys) = (
        net.tip(1, group).await,
        store.group_keys(group).await.unwrap(),
    );
    let add = [join];
    let (giver, old) = (net.store(0), [net.id(1)]);
    let made = giver.group_make(group, None, &add, &old, &[], WALL).await;
    made.unwrap();
    net.bring(group, 0, &[1]).await;
    let entries = store.group_look(group).await.unwrap().entries;
    let welcomes = entries.iter().filter(|entry| entry.1 == WELCOME);
    assert_eq!(welcomes.count(), 2);
    assert_eq!(net.tip(1, group).await, tip);
    assert_eq!(store.group_keys(group).await.unwrap(), keys);

    // Now it hears that the branch wins, and it did make that request once.
    net.reread(group, &[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    net.in_one_state(group, 0, &[1]).await;
    assert_eq!(net.rejoins(&[0, 1]).await, [0, 0]);
}

/// 1 answers the request of 2 to come in again, in a longer branch that 2 cannot follow. 2 knows or does
/// not know that 1 was removed. 0 passes everything on.
#[tokio::test]
async fn a_welcome_of_a_removed_member_does_not_let_a_device_back_in() {
    // Later than the first request of 2.
    let wall = WALL + HOUR;
    for removed in [true, false] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        net.go_on(group, 2, &[], 7).await;
        net.go_on(group, 1, &[], 12).await;
        let join = net.asks_again(2, group, wall).await;
        let removal = net.person(0).remove(group, net.core(1).peer);
        if removed {
            net.change(2, group, &removal.entry).await;
        }
        let before = net.tip(2, group).await;

        let (gone, store) = (net.store(1), net.store(2));
        let (add, old) = ([join.clone()], [net.id(2)]);
        let made = gone.group_make(group, None, &add, &old, &[], wall).await;
        made.unwrap();
        let log = gone.group_heads(group, net.id(2)).await.unwrap();
        let log: Vec<_> = log.into_iter().map(|head| head.1).collect();
        for entry in gone.group_bodies(group, net.id(2), &log).await.unwrap() {
            let taken = store.group_take(group, net.id(0), &entry, wall).await;
            taken.unwrap();
        }
        let entries = store.group_look(group).await.unwrap().entries;
        let welcomes = entries.iter().filter(|entry| entry.1 == WELCOME);
        assert_eq!(welcomes.count(), 2);
        if removed {
            assert_eq!(net.tip(2, group).await, before);
            net.change(0, group, &removal.entry).await;
            assert!(net.granted(0, 2, group, &join, wall).await);
            net.in_one_state(group, 0, &[2]).await;
        } else {
            assert_eq!(net.tip(2, group).await, net.tip(1, group).await);
        }
    }
}

/// `0` does not know that `2` came in, and nobody else is there to tell it. The state of `2` wins, so
/// `2` may give the Commit that leads there.
#[tokio::test]
async fn who_is_in_a_better_state_gives_the_way_there() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1]).await;
    net.admit(group, 1, &[2]).await;
    net.reread(group, &[1, 2]).await;
    net.write(2, group, "from my other device").await;
    net.link(2, 0).await;
    net.settle().await;
    net.in_one_state(group, 0, &[1, 2]).await;
    assert_eq!(net.texts(0, group).await, ["from my other device"]);
    net.pass(60_000, 10_000).await;
    assert_eq!(net.rejoins(&[0]).await, [0]);
}

/// Everything it has to do is in its database.
#[tokio::test]
async fn a_restart_while_it_waits_costs_nothing() {
    for asked in [false, true] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let group = net.split(&[1]).await;
        net.never_commit(0, true).await;
        net.link(0, 1).await;
        net.settle().await;
        net.pass(if asked { 40_000 } else { 20_000 }, 5_000).await;
        assert_eq!(net.rejoins(&[1]).await, [usize::from(asked)]);
        net.stop(1).await;
        net.never_commit(0, false).await;
        net.pass(20_000, 5_000).await;
        net.start(1).await;
        net.link(0, 1).await;
        net.settle().await;
        if !asked {
            net.pass(60_000, 5_000).await;
        }
        net.in_one_state(group, 0, &[1]).await;
        assert_eq!(net.rejoins(&[1]).await, [usize::from(!asked)]);
    }
}

/// Only somebody who came in there is left of the branch that wins. The device knows the member, but
/// has never seen a leaf of it.
#[tokio::test]
async fn a_newcomer_lets_a_lost_device_in() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    net.comes_in(group, (0, 0), 2).await;
    net.go_on(group, 0, &[2], 12).await;
    net.go_on(group, 1, &[], 7).await;
    for hash in net.store(0).group_facts(group, net.id(1)).await.unwrap() {
        let bodies = net.store(0).group_bodies(group, net.id(1), &[hash]).await;
        for body in bodies.unwrap() {
            net.change(1, group, &body).await;
        }
    }
    net.reread(group, &[1, 2]).await;
    net.link(1, 2).await;
    net.settle().await;
    assert!(net.lost(1, group).await);
    net.pass(60_000, 5_000).await;
    assert_eq!(net.tip(1, group).await, net.tip(2, group).await);
    assert_eq!(net.rejoins(&[1, 2]).await, [1, 0]);
}

/// A member says to one device that it is far ahead, so that one asks three times for nothing. Another
/// one may not know that and give it a new leaf each time. Then it meets a branch that really wins,
/// and its last request still counts there.
#[tokio::test]
async fn a_lie_that_used_up_the_day_keeps_nobody_out() {
    for granted in [false, true] {
        let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let group = net.split(&[1, 2, 3]).await;
        net.never_commit(2, true).await;
        net.never_commit(3, !granted).await;
        let claim = net.claim(2, group, 5_000).await;
        net.core(2).account.group_test_claim(claim).await.unwrap();
        net.link(1, 2).await;
        net.link(1, 3).await;
        net.settle().await;
        let before = net.tip(1, group).await.0;
        net.pass(200_000, 10_000).await;
        assert_eq!(net.rejoins(&[1]).await, [3]);
        let grants = net.tip(1, group).await.0 - before;
        assert_eq!(grants, if granted { 3 } else { 0 });
        net.say(3, group, "still here").await;
        net.settle().await;
        assert_eq!(net.texts(1, group).await, ["still here"]);

        net.cut(1, 3).await;
        net.link(0, 1).await;
        net.settle().await;
        net.pass(30_000, 5_000).await;
        assert_eq!(net.tip(1, group).await, net.tip(0, group).await);
        assert_eq!(net.rejoins(&[1]).await, [3]);
    }
}

// Texts that it missed

/// `message.kind` of the line that says that some are missing.
const GAP: u8 = 7;
/// `group_entry.state` of a text that was missed.
const MISSED: u8 = 4;

impl GroupNet {
    /// `0` and `2` go on without `1`, and each writes a text, the first one in the last state that
    /// `1` had too. The branch of `1` loses, and is so long that `1` has no key of that state left.
    async fn go_on_without_1(&self, group: GroupId, texts: [&str; 2]) {
        self.write(0, group, texts[0]).await;
        self.go_on(group, 0, &[2], 7).await;
        self.write(2, group, texts[1]).await;
        self.bring(group, 2, &[0]).await;
        self.go_on(group, 0, &[2], 10).await;
        self.go_on(group, 1, &[], 12).await;
        self.reread(group, &[0, 1, 2]).await;
    }
    /// Lets time go by until `1` has the Welcome of `0`.
    async fn comes_back(&self, group: GroupId) {
        self.link(0, 1).await;
        self.settle().await;
        for _ in 0..20 {
            if self.tip(1, group).await == self.tip(0, group).await {
                return;
            }
            self.pass(5_000, 5_000).await;
        }
        panic!("it is still out");
    }
    /// These devices give no text in plain, as if they were not the ones that can.
    async fn say_nothing(&self, devices: &[usize]) {
        for n in devices {
            let account = &self.core(*n).account;
            let nothing = GroupReply::Plain(None);
            account.group_test_plain(&nothing).await.unwrap();
        }
    }
    async fn missed(&self, n: usize, group: GroupId) -> Vec<EntryHash> {
        let entries = self.store(n).group_look(group).await.unwrap().entries;
        let missed = entries.into_iter().filter(|entry| entry.2 == MISSED);
        missed.map(|entry| entry.0).collect()
    }
    async fn gaps(&self, n: usize, group: GroupId) -> usize {
        let messages = self.store(n).group_look(group).await.unwrap().messages;
        messages.iter().filter(|message| message.0 == GAP).count()
    }
    /// How many texts `from` asked `to` for in plain.
    async fn plain(&self, from: usize, to: usize) -> usize {
        let asked = self.asked(from, to).await.into_iter();
        asked
            .filter(|frame| matches!(frame, GroupFrame::Plain { .. }))
            .count()
    }
}

#[tokio::test]
async fn texts_missed_while_out_come_from_my_other_device_or_leave_one_gap_line() {
    let people: [&[&[usize]]; 2] = [&[&[0], &[1, 2]], &[&[0], &[1], &[2]]];
    for (own, people) in [true, false].into_iter().zip(people) {
        let net = GroupNet::new(people).await;
        let group = net.found(&[0, 1, 2]).await;
        let missed = ["are you there", "one of us is"];
        net.go_on_without_1(group, missed).await;
        net.say_nothing(if own { &[0] } else { &[0, 2] }).await;
        net.link_all().await;
        net.settle().await;
        net.pass(90_000, 5_000).await;
        net.in_one_state(group, 0, &[1, 2]).await;
        assert_eq!(net.rejoins(&[1]).await, [1]);
        let texts = if own { missed.to_vec() } else { Vec::new() };
        assert_eq!(net.texts(1, group).await, texts);
        assert_eq!(net.gaps(1, group).await, usize::from(!own));
        // The other one's text is unread, and the one from the own device is not.
        let unread = net.store(1).group_look(group).await.unwrap().unread;
        assert_eq!(unread, u64::from(own));
        // At most once for each text before the Welcome, and once after it.
        let asked = net.plain(1, 0).await;
        assert!(asked <= 4, "{asked}");

        net.say(0, group, "welcome back").await;
        net.settle().await;
        assert_eq!(net.texts(1, group).await.last().unwrap(), "welcome back");
        net.pass(60_000, 10_000).await;
        assert_eq!(net.gaps(1, group).await, usize::from(!own));
        assert_eq!([net.gaps(0, group).await, net.gaps(2, group).await], [0; 2]);
    }
}

/// Whoever wrote one is asked for it, before the Welcome and after it.
#[tokio::test]
async fn texts_of_that_time_come_from_their_writers_too() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let missed = ["are you there", "one of us is"];
    net.go_on_without_1(group, missed).await;
    net.link_all().await;
    net.settle().await;
    net.pass(90_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2]).await;
    assert_eq!(net.texts(1, group).await, missed);
    assert_eq!(net.gaps(1, group).await, 0);
}
/// 2 says that it is on a better branch, so 1 waits for a Welcome that never comes.
#[tokio::test]
async fn a_false_winner_keeps_no_text_away() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.write(0, group, "from afar").await;
    net.go_on(group, 1, &[], 14).await;
    net.reread(group, &[0, 1]).await;
    net.never_commit(2, true).await;
    let claim = net.claim(2, group, 5_000).await;
    net.core(2).account.group_test_claim(claim).await.unwrap();
    net.link(1, 2).await;
    net.settle().await;
    assert!(net.lost(1, group).await);
    net.link(0, 1).await;
    net.settle().await;
    assert!(net.lost(1, group).await);
    assert_eq!(net.texts(1, group).await, ["from afar"]);
}

/// Not every entry of that time is a text. A read position says so itself, and nobody is asked for it.
#[tokio::test]
async fn an_entry_without_a_text_leaves_no_line() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let missed = ["are you there", "one of us is"];
    net.store(0).group_seal_read(group, 1).await.unwrap();
    net.go_on_without_1(group, missed).await;
    net.say_nothing(&[0]).await;
    net.link_all().await;
    net.settle().await;
    net.pass(90_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2]).await;
    assert_eq!(net.texts(1, group).await, missed);
    assert_eq!(net.gaps(1, group).await, 0);
    assert!(net.missed(1, group).await.is_empty());
    assert_eq!(net.plain(1, 2).await, 2);
}

/// A member may say of a read position that it is a text. My other device opened it.
#[tokio::test]
async fn my_other_device_can_tell_that_there_is_no_text() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let missed = ["are you there", "one of us is"];
    let store = net.store(0);
    store.group_seal_misnamed_read(group, 1).await.unwrap();
    net.go_on_without_1(group, missed).await;
    net.say_nothing(&[0]).await;
    net.link_all().await;
    net.settle().await;
    net.pass(90_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2]).await;
    assert_eq!(net.texts(1, group).await, missed);
    assert_eq!(net.gaps(1, group).await, 0);
    assert!(net.missed(1, group).await.is_empty());
    assert_eq!(net.plain(1, 2).await, 3);
}

/// My other device opened it, but its version cannot tell what is in it, or cannot keep the text.
#[tokio::test]
async fn what_my_other_device_cannot_read_leaves_a_line() {
    for what in ["another kind", "no message", "empty", "too long"] {
        let net = GroupNet::new(&[&[0], &[1, 2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        let missed = ["are you there", "one of us is"];
        let store = net.store(0);
        let sealed = match what {
            "another kind" => store.group_seal_unknown(group).await,
            "no message" => store.group_seal_bytes(group).await,
            "empty" => store.group_seal_only(group, "").await,
            _ => store.group_seal_only(group, &"a".repeat(16_385)).await,
        };
        sealed.unwrap();
        net.go_on_without_1(group, missed).await;
        net.say_nothing(&[0]).await;
        net.link_all().await;
        net.settle().await;
        net.pass(90_000, 5_000).await;
        net.in_one_state(group, 0, &[1, 2]).await;
        assert_eq!(net.texts(1, group).await, missed);
        // That one was asked for before the Welcome and after it.
        assert_eq!(net.plain(1, 2).await, 4);
        assert_eq!(net.missed(1, group).await.len(), 1, "{what}");
        assert_eq!(net.gaps(1, group).await, 1, "{what}");
        assert_eq!([net.gaps(0, group).await, net.gaps(2, group).await], [0; 2]);
    }
}

/// It got the entry, but does not know more of it than this one.
#[tokio::test]
async fn my_other_device_may_have_been_out_too() {
    let net = GroupNet::new(&[&[0], &[1, 2], &[3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.write(0, group, "are you there").await;
    net.bring(group, 0, &[3]).await;
    net.go_on(group, 0, &[3], 17).await;
    net.go_on(group, 1, &[2], 12).await;
    net.reread(group, &[0, 1, 2, 3]).await;
    net.say_nothing(&[0]).await;
    net.link_all().await;
    net.settle().await;
    net.pass(120_000, 5_000).await;
    net.in_one_state(group, 0, &[1, 2, 3]).await;
    // Before the Welcome and after it.
    assert_eq!([net.plain(1, 2).await, net.plain(2, 1).await], [2; 2]);
    for n in [1, 2] {
        assert_eq!(net.missed(n, group).await.len(), 1);
        assert_eq!(net.gaps(n, group).await, 1);
    }
}

/// The other device may be off for long. The line is there by then, and the texts still come.
#[tokio::test]
async fn my_other_device_has_30_s_before_the_line_and_gives_the_texts_later_too() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let missed = ["are you there", "one of us is"];
    net.go_on_without_1(group, missed).await;
    net.say_nothing(&[0]).await;
    net.comes_back(group).await;
    net.pass(20_000, 5_000).await;
    assert_eq!(net.gaps(1, group).await, 0);
    net.pass(20_000, 5_000).await;
    assert_eq!(net.gaps(1, group).await, 1);
    assert_eq!(net.texts(1, group).await, [""; 0]);
    net.link(1, 2).await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, missed);
    net.pass(60_000, 10_000).await;
    assert_eq!(net.gaps(1, group).await, 1);
    assert_eq!(net.plain(1, 2).await, 2);
}

/// Those 30 s go on while the app is closed too.
#[tokio::test]
async fn a_phone_that_is_open_for_seconds_shows_the_line() {
    for seconds in [25, 10] {
        let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        net.go_on_without_1(group, ["one", "two"]).await;
        net.comes_back(group).await;
        assert_eq!(net.gaps(1, group).await, 0);
        net.stop(1).await;
        let told = async |net: &GroupNet| net.gaps(1, group).await > 0;
        let times = net.opened_until(1, &[0], seconds, told).await;
        assert!(times * seconds <= 50, "{times} times {seconds} s");
        net.pass(60_000, 10_000).await;
        assert_eq!(net.gaps(1, group).await, 1);
    }
}

/// It is asked for all of them first, however late it came.
#[tokio::test]
async fn my_other_device_that_just_came_is_asked_before_the_line() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let missed = ["are you there", "one of us is"];
    net.go_on_without_1(group, missed).await;
    net.comes_back(group).await;
    net.pass(25_000, 5_000).await;
    net.link(1, 2).await;
    net.advance(10_000);
    net.settle().await;
    assert_eq!(net.texts(1, group).await, missed);
    net.pass(60_000, 10_000).await;
    assert_eq!(net.gaps(1, group).await, 0);
}

/// Whichever request it does not answer.
#[tokio::test]
async fn my_other_device_may_be_busy_once() {
    for others in 0..8 {
        let net = GroupNet::new(&[&[0], &[1, 2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        let missed = ["are you there", "one of us is"];
        net.go_on_without_1(group, missed).await;
        let join = net.asks_again(1, group, WALL).await;
        assert!(net.granted(0, 1, group, &join, WALL).await);
        net.reread(group, &[1]).await;
        net.pass(10_000, 5_000).await;
        let account = &net.core(2).account;
        account.group_test_busy_after(others).await.unwrap();
        net.link(1, 2).await;
        net.settle_after(500).await;
        assert_eq!(net.texts(1, group).await, missed, "{others}");
    }
}

/// Somebody who was off had one more text. The other device gets it through this one, and only then
/// can it give the text back in plain.
#[tokio::test]
async fn a_text_that_comes_late_is_asked_for_when_my_other_device_can_have_it() {
    let net = GroupNet::new(&[&[0], &[1, 2], &[3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.go_on_without_1(group, ["are you there", "one of us is"])
        .await;
    net.bring(group, 0, &[3]).await;
    net.write(3, group, "sent on the way").await;
    net.link(0, 2).await;
    net.link(1, 2).await;
    net.comes_back(group).await;
    net.pass(60_000, 10_000).await;
    assert_eq!(net.texts(1, group).await.len(), 2);
    net.say_nothing(&[3]).await;
    net.link(1, 3).await;
    net.settle().await;
    net.pass(20_000, 5_000).await;
    for n in [1, 2] {
        assert_eq!(net.texts(n, group).await.len(), 3, "{n}");
        assert_eq!(net.gaps(n, group).await, 0);
    }
}

#[tokio::test]
async fn a_restart_after_the_welcome_loses_no_text() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let missed = ["are you there", "one of us is"];
    net.go_on_without_1(group, missed).await;
    net.comes_back(group).await;
    net.stop(1).await;
    net.pass(60_000, 10_000).await;
    net.start(1).await;
    net.link(1, 2).await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, missed);
    net.pass(60_000, 10_000).await;
    assert_eq!(net.gaps(1, group).await, 0);
}

/// The clock was ahead when the device came back.
#[tokio::test]
async fn a_clock_set_back_does_not_put_the_line_off() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.go_on_without_1(group, ["one", "two"]).await;
    net.pass(5 * MINUTE, MINUTE).await;
    net.stop(1).await;
    net.open(1).await;
    net.comes_back(group).await;
    net.stop(1).await;
    net.start(1).await;
    net.pass(30_000, 5_000).await;
    assert_eq!(net.gaps(1, group).await, 1);
}

/// A device that is out twice has two gaps, and one that missed nothing has none.
#[tokio::test]
async fn each_return_leaves_its_own_line() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 2).await;
    let mut gaps = Vec::new();
    for texts in [Some(["one", "two"]), None, Some(["three", "four"])] {
        match texts {
            Some(texts) => net.go_on_without_1(group, texts).await,
            None => {
                net.go_on(group, 0, &[2], 12).await;
                net.go_on(group, 1, &[], 7).await;
                net.reread(group, &[0, 1, 2]).await;
            }
        }
        net.comes_back(group).await;
        net.pass(40_000, 10_000).await;
        gaps.push(net.gaps(1, group).await);
        net.cut(0, 1).await;
    }
    assert_eq!(gaps, [1, 1, 2]);
}

/// It goes out again before anybody told it that texts are missing.
#[tokio::test]
async fn a_line_that_is_due_stays_due() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.go_on_without_1(group, ["one", "two"]).await;
    for (n, wall) in [WALL, WALL + MINUTE].into_iter().enumerate() {
        let join = net.asks_again(1, group, wall).await;
        assert!(net.granted(0, 1, group, &join, wall).await);
        let status = net.store(1).group_status(group).await.unwrap();
        assert!(status.untold, "{n}");
        net.go_on(group, 0, &[2], 12).await;
        net.go_on(group, 1, &[], 7).await;
    }
}

/// Any member can send what nobody can read and say that it is from the time when the device was out.
#[tokio::test]
async fn unreadable_texts_make_no_more_than_one_line() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.go_on_without_1(group, ["one", "two"]).await;
    net.say_nothing(&[0, 2]).await;
    let (giver, me) = (net.store(2), net.id(1));
    let log = giver.group_heads(group, me).await.unwrap();
    let log: Vec<_> = log.into_iter().map(|head| head.1).collect();
    let bodies = giver.group_bodies(group, me, &log).await.unwrap();
    let text = bodies.into_iter().find(|body| body[2] == APP).unwrap();
    let plant = async |some: std::ops::Range<u8>| {
        for n in some {
            let mut text = text.clone();
            *text.last_mut().unwrap() ^= n;
            let taken = net.store(1).group_take(group, net.id(2), &text, WALL).await;
            assert!(taken.unwrap().fresh);
        }
        net.reread(group, &[1]).await;
    };
    plant(1..4).await;
    net.comes_back(group).await;
    net.pass(40_000, 10_000).await;
    assert_eq!(net.missed(1, group).await.len(), 5);
    assert_eq!(net.gaps(1, group).await, 1);
    plant(4..7).await;
    net.pass(60_000, 10_000).await;
    assert_eq!(net.missed(1, group).await.len(), 8);
    assert_eq!(net.gaps(1, group).await, 1);
    // One of its own time is only one that it cannot read.
    let now = net.store(1).group_seal(group, "I am back").await.unwrap();
    let mut now = net.store(1).group_bodies(group, net.id(0), &[now]).await;
    let mut now = now.as_mut().unwrap().remove(0);
    *now.last_mut().unwrap() ^= 1;
    let taken = net.store(1).group_take(group, net.id(2), &now, WALL).await;
    assert!(taken.unwrap().fresh);
    assert_eq!(net.missed(1, group).await.len(), 8);
}

#[tokio::test]
async fn a_text_in_plain_is_for_my_own_devices_or_from_its_writer() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let other = net.found(&[0]).await;
    net.link_all().await;
    let hash = net.say(0, group, "to all of you").await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["to all of you"]);
    let ask = async |n: usize, group, hash| {
        let frame = GroupFrame::Plain { group, hash }.encode().to_vec();
        let reply = net.core(n).account.group_test_exchange(net.id(1), frame);
        GroupReply::decode(&opened(&reply.await.unwrap()).1).unwrap()
    };
    let given = ask(2, group, hash).await;
    let fine =
        |text: &PlainRecord| text.body == "to all of you" && text.sender_peer == net.id(0).peer;
    assert!(matches!(given, GroupReply::Plain(Some(text)) if fine(&text)));
    let unknown = ask(2, group, EntryHash([1; 32])).await;
    assert!(matches!(unknown, GroupReply::Plain(None)));
    // Also the one who wrote it gets nothing, and nobody hears which groups there are.
    for (n, group) in [(0, group), (0, other), (2, other)] {
        let nothing = ask(n, group, hash).await;
        assert!(matches!(nothing, GroupReply::Plain(None)));
    }
    let given = net.store(1).group_plain(group, net.id(0), hash).await;
    assert!(given.unwrap().is_none());
}

#[tokio::test]
async fn only_what_fits_a_missed_entry_is_taken_as_its_text() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.go_on_without_1(group, ["are you there", "one of us is"])
        .await;
    let join = net.asks_again(1, group, WALL).await;
    assert!(net.granted(0, 1, group, &join, WALL).await);
    let store = net.store(1);
    let missed = net.missed(1, group).await;
    assert_eq!(missed.len(), 2);
    let record = net.store(2).group_plain(group, net.id(1), missed[0]).await;
    let record = record.unwrap().unwrap();
    assert_eq!(record.body, "are you there");
    let before = store.group_look(group).await.unwrap();

    let me = net.id(1);
    let wrong: [&dyn Fn(&mut PlainRecord); 6] = [
        &|text| text.conversation = ConversationId([9; 32]),
        &|text| text.kind = 2,
        &|text| (text.sender_peer, text.sender_install) = (me.peer, me.installation),
        &|text| text.body.clear(),
        &|text| text.body = "a".repeat(16_385),
        &|text| text.sent_at_ms = u64::MAX,
    ];
    for (n, change) in wrong.into_iter().enumerate() {
        let mut wrong = record.clone();
        change(&mut wrong);
        let taken = store
            .group_take_plain(group, net.id(2), missed[0], wrong, WALL)
            .await;
        taken.unwrap();
        assert!(store.group_look(group).await.unwrap() == before, "{n}");
    }
    let done = before.entries.iter().find(|entry| entry.2 == 1).unwrap().0;
    for hash in [done, EntryHash([1; 32])] {
        let taken = store.group_take_plain(group, net.id(2), hash, record.clone(), WALL);
        taken.await.unwrap();
        assert!(store.group_look(group).await.unwrap() == before);
    }

    // The writer's account has no such device in the group.
    let stranger = DeviceId {
        installation: chat_core::account::InstallationId([9; 32]),
        peer: record.sender_peer,
    };
    let taken = store.group_take_plain(group, stranger, missed[0], record.clone(), WALL);
    taken.await.unwrap();
    assert!(store.group_look(group).await.unwrap() == before);

    // Any lamport is fine, and the other entry may hold the same text, sealed once more.
    let mut late = record.clone();
    late.lamport = u64::MAX;
    for hash in [missed[0], missed[1], missed[0]] {
        let taken = store.group_take_plain(group, net.id(2), hash, late.clone(), WALL);
        taken.await.unwrap();
        assert_eq!(net.texts(1, group).await, ["are you there"]);
    }
    assert!(net.missed(1, group).await.is_empty());
}

/// Somebody on the old branch wrote in a state of it that comes only now. This device still has the
/// one before that.
#[tokio::test]
async fn a_missed_text_is_opened_when_its_state_comes_after_all() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let (giver, store) = (net.store(0), net.store(1));
    net.go_on(group, 1, &[2], 1).await;
    net.go_on(group, 2, &[], 1).await;
    let text = net.write(2, group, "a little behind").await;
    net.go_on(group, 0, &[], 3).await;
    let join = net.asks_again(1, group, WALL).await;
    let taken = giver.group_take(group, net.id(1), &join, WALL).await;
    assert!(taken.unwrap().fresh);
    let old = [net.id(1)];
    let made = giver
        .group_make(group, None, &[join], &old, &[], WALL)
        .await;
    let made = made.unwrap();
    // It never gets the Commits between.
    let bodies = giver.group_bodies(group, net.id(1), &made.entries).await;
    for body in bodies.unwrap() {
        let taken = store.group_take(group, net.id(0), &body, WALL).await;
        taken.unwrap();
    }
    assert_eq!(net.tip(1, group).await, (made.epoch, made.commit));

    let log = net.store(2).group_heads(group, net.id(1)).await.unwrap();
    let commit = log[log.len() - 2].1;
    for (hash, missed) in [(text, 1), (commit, 0)] {
        let body = net.store(2).group_bodies(group, net.id(1), &[hash]).await;
        let body = body.unwrap().remove(0);
        let taken = store.group_take(group, net.id(2), &body, WALL).await;
        assert!(taken.unwrap().fresh);
        assert_eq!(net.missed(1, group).await.len(), missed);
    }
    assert_eq!(net.texts(1, group).await, ["a little behind"]);
}

// A device that its owner revoked

/// The user of a PC (1) and a phone (2) is in two groups with a contact of theirs (0), and with
/// somebody (3) who is nobody's contact. The phone is lost and off, and the PC revoked it.
struct Lost {
    net: GroupNet,
    groups: [GroupId; 2],
}
const A_DAY: u64 = DAY / 1_000;
/// An app signs its account record again when it is this old.
const RENEWAL: u64 = 23 * HOUR / 1_000;
impl Lost {
    /// Nobody revoked the phone yet.
    async fn just_now() -> Self {
        let people: [&[usize]; 4] = [&[0], &[1, 2], &[3], &[4]];
        let mut net = GroupNet::lasting(&people, 0, 6 * A_DAY).await;
        let account = &net.core(0).account;
        account.contact_test_add(net.id(1).peer).await.unwrap();
        let record = net.records[&net.cores[1].account].clone();
        account.group_test_keep(vec![record]).await.unwrap();
        let first = net.found(&[0, 1, 2, 3]).await;
        let groups = [first, net.found(&[3, 0, 1, 2]).await];
        for (a, b) in [(0, 1), (0, 3), (1, 3), (1, 2)] {
            net.link(a, b).await;
        }
        net.settle().await;
        net.stop(2).await;
        Self { net, groups }
    }
    async fn new() -> Self {
        let lost = Self::just_now().await;
        lost.net.revoke(1, 2).await;
        lost.is_told().await;
        lost
    }
    /// The PC meets the others, and tells them.
    async fn is_told(&self) {
        let net = &self.net;
        // The contact's user confirms the shorter list.
        let (account, person) = (&net.core(0).account, net.id(1).peer);
        assert!(account.refresh_record(person).await.is_err());
        let shorter = net.backend.packets.lock().unwrap()[&person].clone();
        let hash = chat_core::account::record_hash(&shorter);
        account.confirm_remote_record(person, hash).await.unwrap();
        for n in [0, 3] {
            net.link(1, n).await;
        }
        self.settle().await;
        self.is_out(&[0, 1, 3]).await;
    }
    async fn settle(&self) {
        self.net.settle().await;
        self.net.pass(60_000, 5_000).await;
    }
    async fn is_out(&self, others: &[usize]) {
        for group in self.groups {
            for n in others {
                let status = self.net.store(*n).group_status(group).await.unwrap();
                assert!(!status.tip.leaves.contains(&self.net.id(2)), "leaf at {n}");
                let devices = status.roster.devices();
                assert!(!devices.contains(&self.net.id(2)), "device at {n}");
                assert!(devices.contains(&self.net.id(1)), "the PC is out at {n}");
            }
        }
    }
    /// It is nearly a day later. The PC is off and the phone starts. It looks its account up, and unless it
    /// `finds` the PC's record, it signs its own list again as its app does every day.
    async fn starts_again(&mut self, finds: bool) {
        self.net.stop(1).await;
        for core in self.net.on() {
            core.clock.set_unix_seconds(NOW + RENEWAL + 60);
        }
        let person = self.net.id(2).peer;
        if !finds {
            self.net.backend.packets.lock().unwrap().remove(&person);
        }
        self.net.start_at(2, NOW + RENEWAL + 60).await;
        let looked = self.net.core(2).account.refresh_record(person).await;
        assert_eq!(looked.is_err(), finds);
        let shown = self.net.backend.packets.lock().unwrap()[&person].clone();
        assert_eq!(self.net.lists(&shown, 2), !finds);
    }
    /// The phone and `n` meet, and `n` looks its person up.
    async fn meets(&self, n: usize) {
        let account = &self.net.core(n).account;
        let person = self.net.id(2).peer;
        let shown = self.net.backend.packets.lock().unwrap()[&person].clone();
        let old = self.net.lists(&shown, 2);
        // What it finds is a conflict for a contact, whose user has to look at it. For the others it
        // is one record more.
        let looked = account.refresh_record(person).await;
        assert_eq!(looked.is_err(), old && n == 0);
        if n == 0 && old {
            let mut records = self.net.core(n).view().await.remote_records.into_iter();
            let held = records.find(|record| record.peer == person).unwrap();
            let hash = chat_core::account::record_hash(&shown);
            assert_eq!(held.conflict_hash, Some(hash));
        }
        for (a, b) in [(2, n), (n, 2)] {
            link(self.net.core(a), self.net.core(b)).await;
            let to = self.net.id(b);
            let ended = async || account.mls_test_sessions().await.unwrap().0;
            let before = ended().await;
            let dialed = self
                .net
                .core(a)
                .account
                .mls_test_dial(to.peer, to.installation);
            // The phone dials unless it found out that it is revoked. Nobody dials the phone.
            assert_eq!(dialed.await.unwrap(), old && a == 2, "{a} dials {b}");
            if old && a == 2 {
                self.net.until(async || ended().await > before).await;
            }
            self.settle().await;
            assert!(!self.net.sees(n, 2).await, "{n} took the old list");
        }
    }
    /// `n` writes to both groups, and the phone reads none of it.
    async fn keeps_secret(&self, n: usize) {
        for group in self.groups {
            self.net.say(n, group, "secret after the revoke").await;
        }
        self.settle().await;
        for group in self.groups {
            assert_eq!(self.net.texts(2, group).await, [""; 0]);
        }
    }
}
impl GroupNet {
    /// Whether `a` has a session with `b` that carries groups.
    async fn shares(&self, a: usize, b: usize) -> bool {
        let linked = self.core(a).account.group_test_linked().await.unwrap();
        linked.contains(&self.id(b))
    }
    /// `by` revokes its person's other device, and the network gets the shorter list.
    async fn revoke(&self, by: usize, device: usize) {
        let account = &self.core(by).account;
        let gone = self.id(device).installation;
        account.revoke_device(gone).await.unwrap();
        let person = self.id(by).peer;
        account.refresh_record(person).await.unwrap();
        let shown = self.backend.packets.lock().unwrap()[&person].clone();
        assert!(!self.lists(&shown, device));
    }
    /// Whether the record names the device.
    fn lists(&self, record: &SignedPacket, device: usize) -> bool {
        let id = self.id(device);
        let record = chat_core::account::parse_record(record, id.peer, NOW + A_DAY).unwrap();
        let mut devices = record.devices.iter();
        devices.any(|listed| listed.installation_id == id.installation)
    }
}

/// In M3 8 of 31 first lookups missed a record that was there.
#[tokio::test]
async fn a_revoked_phone_that_signs_its_old_list_again_stays_out() {
    for finds in [true, false] {
        let mut lost = Lost::new().await;
        lost.starts_again(finds).await;
        lost.meets(0).await;
        lost.is_out(&[0, 3]).await;
        lost.keeps_secret(0).await;
        lost.keeps_secret(3).await;
    }
}

#[tokio::test]
async fn a_revoked_phone_stays_out_through_a_member_who_is_no_contact() {
    let mut lost = Lost::new().await;
    lost.starts_again(false).await;
    lost.meets(3).await;
    lost.is_out(&[0, 3]).await;
    lost.keeps_secret(3).await;
}

/// It never saw the shorter list while that was the newest one.
#[tokio::test]
async fn a_revoked_phone_stays_out_through_a_member_who_came_later() {
    let mut lost = Lost::new().await;
    for (group, by) in lost.groups.into_iter().zip([0, 3]) {
        lost.net.admit(group, by, &[4]).await;
        lost.net.reread(group, &[0, 3, 4]).await;
    }
    lost.settle().await;
    lost.net.stop(0).await;
    lost.net.stop(3).await;
    lost.starts_again(false).await;
    // The phone knows whom to dial.
    let record = lost.net.records[&lost.net.cores[4].account].clone();
    let phone = &lost.net.core(2).account;
    phone.group_test_keep(vec![record]).await.unwrap();
    lost.meets(4).await;
    lost.is_out(&[4]).await;
    lost.keeps_secret(4).await;
}

/// The PC ran an app that knows no groups when its user revoked the phone.
#[tokio::test]
async fn a_revoke_from_before_the_update_is_given_after_it() {
    let mut lost = Lost::just_now().await;
    let account = &lost.net.core(1).account;
    account.group_test_m8_peer(true).await.unwrap();
    lost.net.revoke(1, 2).await;
    lost.settle().await;
    for group in lost.groups {
        let known = lost.net.store(1).group_status(group).await.unwrap();
        assert!(known.roster.devices().contains(&lost.net.id(2)));
    }
    lost.net.stop(1).await;
    lost.net.start(1).await;
    lost.is_told().await;

    lost.starts_again(false).await;
    lost.meets(3).await;
    lost.is_out(&[0, 3]).await;
    lost.keeps_secret(3).await;
}

/// The PC's list is the older one of the two, and the phone's is the one that a lookup finds.
#[tokio::test]
async fn a_member_who_heard_the_old_list_still_talks_to_the_pc() {
    let mut lost = Lost::new().await;
    let person = lost.net.id(1).peer;
    let shorter = lost.net.backend.packets.lock().unwrap()[&person].clone();
    lost.starts_again(false).await;
    for n in [0, 3] {
        lost.meets(n).await;
    }
    lost.net.stop(2).await;
    // The PC finds its own list, which it does not have to renew yet.
    publish(&lost.net.backend, 2, &shorter);
    lost.net.start_at(1, NOW + RENEWAL - 60).await;
    // The others renewed theirs.
    for n in [0, 3] {
        let account = &lost.net.core(1).account;
        let person = lost.net.id(n).peer;
        account.group_test_look_up(person).await.unwrap();
    }
    for (a, b) in [(1, 3), (3, 1), (1, 0)] {
        // A session with the contact is for groups only until the user confirms a list.
        let net = &lost.net;
        net.mend(a, b).await;
        link(net.core(a), net.core(b)).await;
        net.until(async || {
            if !net.is_dialing(a, b).await && !net.shares(a, b).await {
                net.dial(a, b).await;
            }
            net.turn(1_000).await;
            net.shares(a, b).await && net.shares(b, a).await
        })
        .await;
        for (from, to) in [(a, b), (b, a)] {
            for group in lost.groups {
                let body = format!("from {from} to {to}, {a} dialed");
                net.say(from, group, &body).await;
                lost.settle().await;
                assert!(net.texts(to, group).await.contains(&body));
            }
        }
        net.cut(a, b).await;
    }
    let shown = lost.net.core(1).view().await.publication.accepted_hash;
    assert_eq!(shown, Some(chat_core::account::record_hash(&shorter)));
}

/// Its account record is over, and no lookup finds one. Nobody revoked anything.
#[tokio::test]
async fn a_phone_that_is_the_only_device_keeps_its_groups_after_8_days() {
    let mut net = GroupNet::lasting(&[&[0], &[1]], 0, 6 * A_DAY).await;
    let group = net.found(&[0, 1]).await;
    net.link_all().await;
    net.settle().await;
    net.stop(1).await;
    let late = NOW + 8 * A_DAY;
    net.core(0).clock.set_unix_seconds(late);
    net.backend.packets.lock().unwrap().clear();
    net.start_at(1, late).await;
    for n in [0, 1] {
        let account = &net.core(n).account;
        account.refresh_record(net.id(n).peer).await.unwrap();
    }
    // The phone can dial only once the answer is here.
    for (a, b) in [(0, 1), (1, 0)] {
        let account = &net.core(a).account;
        account.refresh_record(net.id(b).peer).await.unwrap();
    }
    net.link(1, 0).await;
    for (from, to) in [(0, 1), (1, 0)] {
        let body = format!("from {from}");
        net.say(from, group, &body).await;
        net.settle().await;
        assert!(net.texts(to, group).await.contains(&body));
    }
    net.in_one_state(group, 0, &[1]).await;
}

/// The same, and the phone dials by itself. The lookup of the other person takes its time.
#[tokio::test]
async fn a_phone_back_after_8_days_dials_when_the_lookup_answers() {
    let mut net = GroupNet::lasting(&[&[0], &[1]], 0, 6 * A_DAY).await;
    let group = net.found(&[0, 1]).await;
    net.link_all().await;
    net.settle().await;
    net.stop(1).await;
    let late = NOW + 8 * A_DAY;
    net.core(0).clock.set_unix_seconds(late);
    net.backend.packets.lock().unwrap().clear();
    net.start_at(1, late).await;
    for n in [0, 1] {
        let account = &net.core(n).account;
        account.refresh_record(net.id(n).peer).await.unwrap();
    }
    let (person, hold) = (net.id(0).peer, Arc::new(tokio::sync::Notify::new()));
    let holds = &net.backend.lookup_holds;
    holds.lock().unwrap().insert(person, hold.clone());
    link(net.core(1), net.core(0)).await;
    let account = &net.core(1).account;
    account.group_test_dials(true).await.unwrap();
    let asked = || net.backend.lookup_starts.lock().unwrap().contains(&person);
    net.until(async || asked()).await;
    net.pass(120_000, 60_000).await;
    assert!(!net.is_dialing(1, 0).await && !net.sees(1, 0).await);

    // The clock stands still: the answer is what makes the phone dial.
    holds.lock().unwrap().clear();
    hold.notify_one();
    net.until(async || {
        net.turn(0).await;
        net.linked(0, 1).await
    })
    .await;
    net.say(0, group, "welcome back").await;
    net.settle().await;
    assert!(net.texts(1, group).await.contains(&"welcome back".into()));
    net.in_one_state(group, 0, &[1]).await;
}

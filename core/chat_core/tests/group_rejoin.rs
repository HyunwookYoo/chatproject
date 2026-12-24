#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A device that cannot follow the winning branch by itself finds that out, asks to come in again,
//! and loses as little as possible (M9 design 7.4, 8.3, 8.4).
include!("support/group_network.rs");

use chat_core::storage_fixture::{Judged, entry_hash, with_join_at};

const MINUTE: u64 = 60_000;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 86_400_000;
const WALL: u64 = NOW * 1000;
/// Entry kinds, as `group_entry` and an entry's third byte have them.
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
        let started = tokio::time::Instant::now();
        let mut hashes = Vec::new();
        for entry in [&accept.entry, &record.entry, &guest.ask(WALL, GOOD_FOR)] {
            hashes.push(net.change(0, group, entry).await);
        }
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

/// Otherwise everyone could wait to come back into a branch where nobody is.
#[tokio::test]
async fn a_device_that_waits_still_commits() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.split(&[1, 2]).await;
    net.never_commit(0, true).await;
    net.link(0, 1).await;
    net.settle().await;
    net.pass(40_000, 5_000).await;
    assert_eq!(net.rejoins(&[1]).await, [1]);
    let before = net.tip(1, group).await;
    let removal = net.person(0).remove(group, net.core(2).peer);
    let removal = net.change(1, group, &removal.entry).await;
    net.spread(1, group, &[removal]).await;
    net.pass(20_000, 5_000).await;
    assert_eq!(net.tip(1, group).await.0, before.0 + 1);
    let status = net.store(1).group_status(group).await.unwrap();
    assert!(!status.tip.leaves.contains(&net.id(2)));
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
    assert_eq!(net.texts(0, group).await, ["back again"]);
    assert_eq!(net.texts(1, group).await, ["while we wait", "back again"]);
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

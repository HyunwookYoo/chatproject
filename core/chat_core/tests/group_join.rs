#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A person founds a group, invites contacts over their 1:1 conversations, they accept, and all
//! their devices get in (M9 design 8). Everything goes through the public API, and the cores find
//! their way with what is in their databases.
include!("support/group_network.rs");

use chat_core::group_fixture::MyGroup;
use chat_core::storage_fixture::{CommitFault, fact_id, reflected_entry};
use chat_core::{GroupPhase, GroupView, InviteCard, InviteState, MessageKind};

const DAY: u64 = 86_400_000;
const WALL: u64 = NOW * 1000;
/// The kind of an entry, its third byte.
const JOIN: u8 = 6;

impl GroupNet {
    /// The two people have each other as contacts on all their devices that are on, and the first
    /// devices hold a session.
    async fn meet(&self, a: usize, b: usize) {
        let of = |n: usize| {
            let account = self.cores[n].account;
            let own = move |core: &&Core| core.account == account;
            self.cores
                .iter()
                .filter(own)
                .filter_map(|core| core.on.as_ref())
        };
        for x in of(a) {
            for y in of(b) {
                link(x, y).await;
            }
            befriend(x, self.core(b)).await;
        }
        for y in of(b) {
            befriend(y, self.core(a)).await;
        }
        let account = &self.core(a).account;
        account.connect_account(self.id(b).peer).await.unwrap();
        self.until(async || self.linked(a, b).await).await;
    }
    /// Looks again and again while the clocks go on, one second at a time.
    async fn pass_until(&self, mut done: impl AsyncFnMut() -> bool) {
        self.until(async || {
            self.advance(1_000);
            done().await
        })
        .await;
    }
    /// Lets the clocks go on for this many seconds, and everything that comes of it happen.
    async fn go_on(&self, seconds: usize) {
        for _ in 0..seconds {
            self.advance(1_000);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.settle_after(1_000).await;
    }
    /// A new device of `account`, whose record is `signed` now.
    async fn add_core(&mut self, account: u8, signed: &SignedPacket) {
        publish(&self.backend, account, signed);
        let seed = 100 + self.cores.len() as u8;
        let on = Fixture::new(account, seed, signed, self.backend.clone()).await;
        self.records.insert(account, signed.clone());
        self.cores.push(Core {
            account,
            seed,
            id: TestPerson::of_account(account).device(seed),
            on: Some(on),
            dir: None,
        });
    }
    /// The device goes by the record that its account has in the network now.
    async fn renew(&self, n: usize) {
        let (account, own) = (&self.core(n).account, self.id(n).peer);
        assert!(account.refresh_record(own).await.is_err());
        let signed = self.backend.packets.lock().unwrap()[&own].clone();
        let hash = chat_core::account::record_hash(&signed);
        account.confirm_record_conflict(hash).await.unwrap();
        account.refresh_record(own).await.unwrap();
    }
    async fn create(&self, n: usize, invite: &[usize]) -> GroupId {
        let invite = invite.iter().map(|guest| self.id(*guest).peer).collect();
        let groups = self.core(n).account.groups();
        groups
            .create("hiking".into(), self.name(n), invite)
            .await
            .unwrap()
    }
    fn name(&self, n: usize) -> String {
        format!("person {}", self.cores[n].account)
    }
    /// The invites that `from` sent to `n`, newest first.
    async fn invites(&self, n: usize, from: usize) -> Vec<MessageKey> {
        let conversation = conversation(self.core(n), self.core(from)).await;
        let shown = page(self.core(n), conversation).await.into_iter();
        let invites = shown.filter(|m| m.kind == MessageKind::Invite);
        invites.map(|message| message.key).collect()
    }
    /// Waits for the first invite that `from` sent to `n`.
    async fn invite_at(&self, n: usize, from: usize) -> MessageKey {
        let mut found = None;
        self.pass_until(async || {
            found = self.invites(n, from).await.first().copied();
            found.is_some()
        })
        .await;
        found.unwrap()
    }
    async fn card(&self, n: usize, key: MessageKey) -> InviteCard {
        let groups = self.core(n).account.groups();
        groups.invite_card(key).await.unwrap()
    }
    async fn accept(&self, n: usize, key: MessageKey) -> GroupId {
        let groups = self.core(n).account.groups();
        groups.join(key, self.name(n)).await.unwrap()
    }
    async fn view(&self, n: usize, group: GroupId) -> Option<GroupView> {
        self.core(n).account.groups().view(group).await.ok()
    }
    async fn is_in(&self, n: usize, group: GroupId) -> bool {
        let view = self.view(n, group).await;
        view.is_some_and(|view| view.phase == GroupPhase::Member && !view.connecting)
    }
    async fn all_in(&self, group: GroupId, cores: &[usize]) {
        self.pass_until(async || {
            let mut all = true;
            for n in cores {
                all &= self.is_in(*n, group).await;
            }
            all
        })
        .await;
    }
    /// Who is in the group as `n` sees it: the person, the name and whether it is the owner.
    async fn members(&self, n: usize, group: GroupId) -> Vec<(PeerId, String, bool)> {
        let members = self.view(n, group).await.unwrap().members.into_iter();
        members.map(|m| (m.peer, m.name, m.owner)).collect()
    }
    async fn leaves(&self, n: usize, group: GroupId) -> BTreeSet<DeviceId> {
        let status = self.store(n).group_status(group).await.unwrap();
        status.tip.leaves.into_iter().collect()
    }
    /// The `join_at` of the request of `guest` that `n` could still grant.
    async fn asks(&self, n: usize, group: GroupId, guest: usize) -> Option<u64> {
        let status = self.store(n).group_status(group).await.unwrap();
        status.joins.get(&self.id(guest)).copied()
    }
    async fn stays(&self, n: usize, group: GroupId, person: usize) -> Vec<StayId> {
        let status = self.store(n).group_status(group).await.unwrap();
        let person = &status.roster.people[&self.id(person).peer];
        person.stays.iter().copied().collect()
    }
    async fn never_commit(&self, n: usize, never: bool) {
        let account = &self.core(n).account;
        account.group_test_never_commit(never).await.unwrap();
    }
    /// The kinds of the lines that `n` shows in the group, oldest first.
    async fn lines(&self, n: usize, group: GroupId) -> Vec<MessageKind> {
        let mut shown = page(self.core(n), group).await;
        shown.sort_by_key(|message| message.lamport);
        shown.into_iter().map(|message| message.kind).collect()
    }
}

#[tokio::test]
async fn create_invite_accept_and_all_see_the_same_members() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    let founder = net.view(0, group).await.unwrap();
    assert_eq!(founder.title, "hiking");
    assert!(founder.i_am_owner && !founder.connecting && !founder.full);
    assert_eq!(
        BTreeSet::from_iter(founder.invited),
        BTreeSet::from([net.id(1).peer, net.id(2).peer])
    );

    for n in [1, 2] {
        let key = net.invite_at(n, 0).await;
        let card = net.card(n, key).await;
        assert_eq!(
            (card.inviter, card.state),
            (net.id(0).peer, InviteState::Open)
        );
        assert_eq!(
            (&card.title[..], &card.names[..], card.count),
            ("hiking", &[net.name(0)][..], 1)
        );
        assert_eq!(net.accept(n, key).await, group);
        assert_eq!(net.card(n, key).await.state, InviteState::Joined);
        // Again is not another time.
        assert_eq!(net.accept(n, key).await, group);
        net.all_in(group, &[n]).await;
    }
    net.link(1, 2).await;
    net.settle_after(500).await;
    net.pass_until(async || net.members(1, group).await.len() == 3)
        .await;
    let members = net.members(0, group).await;
    let all = BTreeSet::from_iter([0, 1, 2].map(|n| (net.id(n).peer, net.name(n), n == 0)));
    assert_eq!(BTreeSet::from_iter(members.clone()), all);
    let leaves = net.leaves(0, group).await;
    assert_eq!(leaves.len(), 3);
    for n in [0, 1, 2] {
        assert_eq!(net.members(n, group).await, members);
        assert_eq!(net.leaves(n, group).await, leaves);
        let view = net.view(n, group).await.unwrap();
        assert!(view.invited.is_empty());
        assert_eq!(view.i_am_owner, n == 0);
        for member in view.members {
            assert_eq!(member.me, member.peer == net.id(n).peer);
            let contact = !member.me && (n == 0 || member.peer == net.id(0).peer);
            assert_eq!(member.contact, contact);
        }
    }
    // A text goes through, so the keys fit too.
    net.say(1, group, "hello").await;
    net.settle().await;
    assert_eq!(net.texts(2, group).await, ["hello"]);
}

/// Two cores of two people in one group, and a third person whom the first one invited.
async fn invited() -> (GroupNet, GroupId, MessageKey) {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    let invite = vec![net.id(2).peer];
    let groups = net.core(0).account.groups();
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    (net, group, key)
}

#[tokio::test]
async fn nobody_is_in_before_accepting() {
    let (net, group, key) = invited().await;
    net.go_on(10).await;
    let guest = net.id(2).peer;
    let (founder, member) = (
        net.view(0, group).await.unwrap(),
        net.view(1, group).await.unwrap(),
    );
    assert_eq!((founder.members.len(), member.members.len()), (2, 2));
    assert_eq!(founder.invited, [guest]);
    // The other member does not hear whom the founder asked, not even in what it stores.
    assert!(member.invited.is_empty());
    let mut given = Vec::new();
    for hash in net.store(0).group_facts(group, net.id(1)).await.unwrap() {
        let store = net.store(0);
        given.extend(store.group_bodies(group, net.id(1), &[hash]).await.unwrap());
    }
    assert!(!given.is_empty());
    assert!(!given.iter().any(|entry| contains(entry, &guest.0)));
    assert!(net.view(2, group).await.is_none());
    assert_eq!(net.card(2, key).await.state, InviteState::Open);
}

#[tokio::test]
async fn declining_tells_nobody() {
    let (net, group, key) = invited().await;
    net.go_on(5).await;
    let sent = frames(net.core(2)).await.len();
    let groups = net.core(2).account.groups();
    groups.decline(key).await.unwrap();
    net.go_on(30).await;
    assert_eq!(frames(net.core(2)).await.len(), sent);
    assert_eq!(net.trace(2).await.sent, []);
    assert_eq!(net.card(2, key).await.state, InviteState::Declined);
    assert!(groups.join(key, "guest".into()).await.is_err());
    // The one who invited sees nothing of it, and nobody else ever knew.
    assert_eq!(net.view(0, group).await.unwrap().invited, [net.id(2).peer]);
    assert_eq!(net.view(1, group).await.unwrap().members.len(), 2);
}

#[tokio::test]
async fn an_expired_invite_shows_no_join_and_a_late_answer_counts_for_7_days() {
    // How many days ago the invite was made and accepted, and whether its answer still counts.
    for (made, accepted, counts) in [(13, 7, true), (15, 9, false)] {
        let net = GroupNet::new(&[&[0], &[1]]).await;
        net.meet(0, 1).await;
        let at = |n: usize, days: u64| net.core(n).clock.set_unix_seconds(NOW - days * 86_400);
        at(0, made);
        let group = net.create(0, &[1]).await;
        at(0, 0);
        let key = net.invite_at(1, 0).await;
        let groups = net.core(1).account.groups();
        assert_eq!(net.card(1, key).await.state, InviteState::Expired);
        let error = groups.join(key, "guest".into()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InviteExpired);
        // Nobody can answer it any more, so it is not among the open ones.
        assert!(net.view(0, group).await.unwrap().invited.is_empty());

        at(1, accepted);
        assert_eq!(net.card(1, key).await.state, InviteState::Open);
        net.accept(1, key).await;
        at(1, 0);
        match counts {
            true => net.all_in(group, &[1]).await,
            false => net.go_on(20).await,
        }
        let members = net.view(0, group).await.unwrap().members.len();
        assert_eq!(members == 2, counts, "{made} days");
        assert_eq!(net.is_in(1, group).await, counts);
    }
}

#[tokio::test]
async fn an_answer_reaches_an_offline_inviter_through_its_mailbox() {
    // The inviter's phone is 0 and its computer 1.
    let mut net = GroupNet::new(&[&[0, 1], &[2]]).await;
    net.meet(0, 2).await;
    net.link(0, 1).await;
    let group = net.create(0, &[2]).await;
    net.all_in(group, &[1]).await;
    let key = net.invite_at(2, 0).await;
    net.go_on(5).await;
    net.stop(0).await;
    net.core(1)
        .account
        .connect_account(net.id(2).peer)
        .await
        .unwrap();
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    assert_eq!(net.members(2, group).await, net.members(1, group).await);
    net.start(0).await;
    net.link(0, 1).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 3)
        .await;
    assert_eq!(net.members(0, group).await, net.members(1, group).await);
}

#[tokio::test]
async fn the_adder_dies_and_the_welcome_comes_from_another_member() {
    // The first in turn is not the one who invites.
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (maker, founder) = match net.id(0) < net.id(1) {
        true => (0, 1),
        false => (1, 0),
    };
    net.meet(founder, maker).await;
    net.meet(founder, 2).await;
    let group = net.create(founder, &[maker, 2]).await;
    let key = net.invite_at(maker, founder).await;
    net.accept(maker, key).await;
    net.all_in(group, &[maker]).await;

    net.never_commit(maker, true).await;
    net.never_commit(founder, true).await;
    let key = net.invite_at(2, founder).await;
    net.accept(2, key).await;
    let guest = net.id(2).peer;
    let knows = async |n: usize| {
        let view = net.view(n, group).await.unwrap();
        view.members.iter().any(|member| member.peer == guest)
    };
    net.pass_until(async || knows(maker).await && knows(founder).await)
        .await;
    net.stop(2).await;
    net.never_commit(maker, false).await;
    net.pass_until(async || net.leaves(founder, group).await.contains(&net.id(2)))
        .await;
    net.stop(maker).await;
    net.start(2).await;
    assert!(!net.is_in(2, group).await);
    net.link(founder, 2).await;
    net.settle().await;
    assert!(net.is_in(2, group).await);
    assert_eq!(net.leaves(2, group).await, net.leaves(founder, group).await);
}

#[tokio::test]
async fn forged_welcomes_are_refused() {
    let cases = [
        "false founder",
        "not accepted",
        "removed maker",
        "wrong ids",
    ];
    for case in cases {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        net.meet(0, 1).await;
        net.meet(0, 2).await;
        let group = net.create(0, &[1, 2]).await;
        let key = net.invite_at(1, 0).await;
        net.accept(1, key).await;
        net.all_in(group, &[1]).await;
        net.settle_after(500).await;
        for n in [0, 1] {
            net.never_commit(n, true).await;
        }
        let facts = async |n: usize| {
            let (store, to) = (net.store(n), net.id(n));
            let hashes = store.group_facts(group, to).await.unwrap();
            let mut facts = BTreeSet::new();
            for hash in hashes {
                facts.extend(store.group_bodies(group, to, &[hash]).await.unwrap());
            }
            facts
        };
        let before = facts(0).await;
        if case == "removed maker" {
            // It does not know yet, or it could not commit any more.
            net.cut(0, 1).await;
            let removal = net.person(0).remove(group, net.id(1).peer);
            let hash = net.change(0, group, &removal.entry).await;
            net.spread(0, group, &[hash]).await;
        }
        let key = net.invite_at(2, 0).await;
        net.accept(2, key).await;
        net.pass_until(async || net.asks(0, group, 2).await.is_some())
            .await;
        net.settle().await;
        let asked = net.asks(0, group, 2).await;
        let new: Vec<_> = facts(0).await.difference(&before).cloned().collect();
        let join = new.iter().find(|entry| entry[2] == JOIN).unwrap().clone();
        let new = new.iter().filter_map(|entry| fact_id(group, entry));
        let mut ids: Vec<_> = new.collect();
        ids.sort();

        let stranger = TestPerson::new(9);
        let rogue = stranger.rogue(group, 90, stranger.device(90).installation, 90);
        let entries = if case == "false founder" {
            rogue.found(&join, &ids)
        } else {
            let mut add = vec![join];
            if case == "not accepted" {
                add.push(rogue.ask(1, 86_400));
            }
            let maker = net.store(1);
            let made = maker.group_make(group, None, &add, &[], &ids, WALL);
            let made = made.await.unwrap();
            let own = net.id(1);
            let mut entries = Vec::new();
            for hash in &made.entries {
                entries.extend(maker.group_bodies(group, own, &[*hash]).await.unwrap());
            }
            if case == "wrong ids" {
                entries[2] = reflected_entry(made.commit, 0, 1, ids);
            }
            entries
        };
        assert_eq!(entries.len(), 3);
        for entry in &entries {
            let guest = net.store(2);
            let taken = guest.group_take(group, net.id(0), entry, WALL);
            assert!(taken.await.unwrap().fresh, "{case}");
        }
        net.reread(group, &[2]).await;
        assert!(!net.is_in(2, group).await, "{case}");
        assert!(net.view(2, group).await.unwrap().connecting);
        net.pass_until(async || net.asks(0, group, 2).await > asked)
            .await;
        assert!(!net.is_in(2, group).await, "{case}");
        if case != "removed maker" {
            net.never_commit(0, false).await;
            net.all_in(group, &[2]).await;
        }
    }
}

/// The only copies of a request can go: a member puts its key into its own leaf, and MLS refuses the
/// honest one. Nobody tells the guest.
#[tokio::test]
async fn a_request_that_everybody_forgot_is_made_again() {
    let (net, group, key) = invited().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.accept(2, key).await;
    net.pass_until(async || {
        net.asks(0, group, 2).await.is_some() && net.asks(1, group, 2).await.is_some()
    })
    .await;
    net.settle().await;
    let asked = net.asks(0, group, 2).await;
    for n in [0, 1] {
        net.store(n).group_forget(group, net.id(2)).await.unwrap();
        net.reread(group, &[n]).await;
        net.never_commit(n, false).await;
        assert_eq!(net.asks(n, group, 2).await, None);
    }
    net.go_on(10).await;
    assert_eq!(net.asks(0, group, 2).await, None, "too early");
    net.all_in(group, &[2]).await;
    let status = net.store(0).group_status(group).await.unwrap();
    let leaf = status.leaves.iter().find(|leaf| leaf.device == net.id(2));
    assert!(Some(leaf.unwrap().join_at) > asked);
}

/// Three times in a day and no more, however long nobody grants it.
#[tokio::test]
async fn a_device_asks_again_three_times_a_day() {
    let (net, group, key) = invited().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.accept(2, key).await;
    let mut asked = BTreeSet::new();
    net.pass_until(async || {
        asked.extend(net.asks(0, group, 2).await);
        asked.len() == 4
    })
    .await;
    for _ in 0..10 {
        net.advance(60_000);
        net.settle().await;
        asked.extend(net.asks(0, group, 2).await);
    }
    assert_eq!(asked.len(), 4);
}

#[tokio::test]
async fn a_welcome_made_before_someone_left_still_works() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || net.asks(0, group, 2).await.is_some())
        .await;
    net.settle().await;
    let asked = net.asks(0, group, 2).await;
    let mut net = net;
    net.stop(2).await;
    net.never_commit(0, false).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 3)
        .await;
    // The other member has this Commit, so the next one waits for nobody.
    net.settle().await;
    // The person's stay began with the invite that is in its accept.
    let stays = net.stays(0, group, 1).await;
    let leave = net.person(1).leave(group, &stays);
    let hash = net.change(0, group, &leave.entry).await;
    net.spread(0, group, &[hash]).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 2)
        .await;

    net.start(2).await;
    net.link(0, 2).await;
    net.settle().await;
    assert!(net.is_in(2, group).await);
    assert_eq!(net.leaves(2, group).await, net.leaves(0, group).await);
    assert_eq!(net.members(2, group).await.len(), 2);
    let status = net.store(2).group_status(group).await.unwrap();
    let leaf = status.leaves.iter().find(|leaf| leaf.device == net.id(2));
    assert_eq!(Some(leaf.unwrap().join_at), asked, "it did not ask again");
}

#[tokio::test]
async fn earlier_messages_never_arrive() {
    let (net, group, key) = invited().await;
    net.say(0, group, "before").await;
    net.settle().await;
    net.say(1, group, "also before").await;
    net.settle().await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    net.link(1, 2).await;
    net.go_on(5).await;
    assert_eq!(net.texts(2, group).await, [] as [&str; 0]);
    net.say(0, group, "after").await;
    net.settle().await;
    assert_eq!(net.texts(2, group).await, ["after"]);
    assert_eq!(
        net.lines(2, group).await,
        [MessageKind::Start, MessageKind::Text]
    );
    // Whoever was there sees the guest come. The founder's device made the group, so nothing was
    // before it.
    assert_eq!(
        net.texts(1, group).await,
        ["before", "also before", "after"]
    );
    for (n, starts) in [(0, 0), (1, 1)] {
        let lines = net.lines(n, group).await;
        let count = |kind| lines.iter().filter(|line| **line == kind).count();
        assert_eq!(count(MessageKind::Start), starts);
        assert_eq!(count(MessageKind::Joined), 2 - n);
    }
}

#[tokio::test]
async fn the_join_key_goes_after_7_days() {
    let (net, group, key) = invited().await;
    let guest = net.store(2);
    let keys = async || guest.mls_global_rows(None).await.unwrap().len();
    // The 1:1 conversation has a KeyPackage of its own, which stays.
    let before = keys().await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    assert!(keys().await > before);
    guest.group_prune(group, WALL + 6 * DAY).await.unwrap();
    assert!(keys().await > before);
    guest
        .group_prune(group, WALL + 7 * DAY + 60_000)
        .await
        .unwrap();
    assert_eq!(keys().await, before);
    assert!(net.is_in(2, group).await);
}

#[tokio::test]
async fn my_other_device_and_a_device_linked_later_get_in() {
    // The person's phone is 1 and the computer 2.
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.stop(2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    // The computer has no session with the one who invited.
    net.start(2).await;
    net.link(1, 2).await;
    net.all_in(group, &[2]).await;
    let members = net.members(0, group).await;
    assert_eq!(members.len(), 2);
    assert_eq!(net.members(2, group).await, members);

    let three = record(2, &[101, 102, 103], 1);
    net.add_core(2, &three).await;
    for n in [1, 2] {
        net.renew(n).await;
    }
    net.link(1, 3).await;
    net.all_in(group, &[3]).await;
    // The session with the one who invited ended, whose user confirms the new device list.
    let (inviter, peer) = (&net.core(0).account, net.id(1).peer);
    let signed = net.backend.packets.lock().unwrap()[&peer].clone();
    assert!(inviter.refresh_record(peer).await.is_err());
    let hash = chat_core::account::record_hash(&signed);
    inviter.confirm_remote_record(peer, hash).await.unwrap();
    net.link(0, 1).await;
    assert_eq!(net.members(3, group).await, members);
    let all = BTreeSet::from([0, 1, 2, 3].map(|n| net.id(n)));
    for n in [0, 1, 2, 3] {
        net.pass_until(async || net.leaves(n, group).await == all)
            .await;
    }
}

/// Every own device gives its request to whoever invited, so it needs no other own device.
#[tokio::test]
async fn my_other_device_gets_in_when_the_first_one_is_gone() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    net.settle_after(500).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    // The computer knows of the group as soon as the phone does, though neither is in.
    net.pass_until(async || net.view(2, group).await.is_some())
        .await;
    net.stop(1).await;
    net.never_commit(0, false).await;
    let peer = net.id(0).peer;
    net.core(2).account.connect_account(peer).await.unwrap();
    net.all_in(group, &[2]).await;
    assert!(net.leaves(0, group).await.contains(&net.id(2)));
}

#[tokio::test]
async fn a_removed_device_of_a_member_goes() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1, 2]).await;
    net.settle_after(500).await;
    assert_eq!(net.leaves(0, group).await.len(), 3);
    let members = net.members(0, group).await;

    let gone = net.id(2).installation;
    net.core(1).account.revoke_device(gone).await.unwrap();
    // The record counts once it was found in the network.
    net.core(1)
        .account
        .refresh_record(net.id(1).peer)
        .await
        .unwrap();
    let left = BTreeSet::from([net.id(0), net.id(1)]);
    net.pass_until(async || {
        net.leaves(0, group).await == left && net.leaves(1, group).await == left
    })
    .await;
    assert_eq!(net.members(0, group).await, members);
    assert_eq!(net.members(1, group).await, members);
}

#[tokio::test]
async fn a_recovered_account_is_out_until_invited_again() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    for n in [1, 2] {
        let key = net.invite_at(n, 0).await;
        net.accept(n, key).await;
        net.all_in(group, &[n]).await;
    }
    net.settle_after(500).await;
    net.stop(1).await;
    let new = recovered(2, &[103], 1);
    net.add_core(2, &new).await;
    let person = net.id(1).peer;
    // The contact's new record is not confirmed by hand yet. The group does not wait for that.
    let looked = net.core(0).account.refresh_record(person).await;
    assert!(looked.is_err(), "it differs from the known one");
    let left = BTreeSet::from([net.id(0), net.id(2)]);
    net.pass_until(async || {
        net.leaves(0, group).await == left && net.leaves(2, group).await == left
    })
    .await;
    assert!(net.view(3, group).await.is_none());

    let hash = chat_core::account::record_hash(&new);
    let inviter = &net.core(0).account;
    inviter.confirm_remote_record(person, hash).await.unwrap();
    net.meet(0, 3).await;
    inviter.groups().invite(group, vec![person]).await.unwrap();
    let key = net.invite_at(3, 0).await;
    net.accept(3, key).await;
    net.all_in(group, &[3]).await;
    net.settle_after(500).await;
    assert_eq!(net.members(3, group).await, net.members(2, group).await);
    assert!(net.leaves(2, group).await.contains(&net.id(3)));
}

#[tokio::test]
async fn whoever_was_removed_comes_back_into_the_same_conversation() {
    let (net, group, key) = invited().await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    net.say(0, group, "old").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(2, group).await, ["old"]);
    let before = net.members(2, group).await;

    let removal = net.person(0).remove(group, net.id(2).peer);
    net.change(0, group, &removal.entry).await;
    net.reread(group, &[0]).await;
    net.pass_until(async || {
        let phase = net.view(2, group).await.unwrap().phase;
        phase == GroupPhase::Left && net.leaves(0, group).await.len() == 2
    })
    .await;
    // The invite was for one stay, and that one is over.
    net.accept(2, key).await;
    assert_eq!(net.view(2, group).await.unwrap().phase, GroupPhase::Left);
    net.say(0, group, "away").await;
    net.settle_after(500).await;

    let person = net.id(2).peer;
    let groups = net.core(0).account.groups();
    groups.invite(group, vec![person]).await.unwrap();
    net.until(async || net.invites(2, 0).await.len() == 2).await;
    let again = net.invites(2, 0).await[0];
    net.accept(2, again).await;
    net.all_in(group, &[2]).await;
    net.say(0, group, "new").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(2, group).await, ["old", "new"]);
    let lines = net.lines(2, group).await;
    let starts = lines.iter().filter(|kind| **kind == MessageKind::Start);
    assert_eq!(starts.count(), 2);
    assert_eq!(net.members(2, group).await, before);
    assert_eq!(net.members(0, group).await, before);
}

#[tokio::test]
async fn a_full_group_makes_the_51st_wait() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    // 48 more people with one device each.
    let (founder, first) = (net.person(0), StayId(group.0));
    let store = net.store(0);
    let crowd: Vec<_> = (50..98).map(TestPerson::new).collect();
    let mut stays = Vec::new();
    for people in crowd.chunks(16) {
        let (mut ids, mut asked, mut changes) = (Vec::new(), Vec::new(), Vec::new());
        for (person, seed) in people.iter().zip(150 + stays.len() as u8..) {
            let device = person.device(seed);
            let rogue = person.rogue(group, seed, device.installation, seed);
            let accept = person.accept(group, "one of many", &founder, first, &[]);
            let record = person.record(&[seed], 5);
            ids.extend([accept.id, record.id]);
            changes.extend([accept.entry, record.entry]);
            asked.push(rogue.ask(1, 86_400));
            stays.push((device, accept.stay));
        }
        ids.sort();
        store.group_know(group, &changes).await.unwrap();
        let made = store.group_make(group, None, &asked, &[], &ids, WALL);
        let made = made.await.unwrap();
        let hashes = &made.entries[..1];
        let by = stays[0].0;
        store.group_handed(group, hashes, by).await.unwrap();
    }
    net.reread(group, &[0]).await;
    assert!(!net.view(0, group).await.unwrap().full);

    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    let view = net.view(0, group).await.unwrap();
    assert_eq!((view.members.len(), view.full), (50, true));
    let groups = net.core(0).account.groups();
    let more = groups.invite(group, vec![net.id(2).peer]).await;
    assert_eq!(more.unwrap_err().detail, "group_full");

    // This invite is from before.
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || net.asks(0, group, 2).await.is_some())
        .await;
    net.settle().await;
    let asked = net.asks(0, group, 2).await;
    for _ in 0..5 {
        net.advance(60_000);
        net.settle().await;
    }
    let view = net.view(2, group).await.unwrap();
    assert!(view.connecting && view.full);
    // It waits without asking again, which it may do three times only.
    assert_eq!(net.asks(0, group, 2).await, asked);

    let leave = crowd[0].leave(group, &[stays[0].1]);
    let hash = net.change(0, group, &leave.entry).await;
    net.spread(0, group, &[hash]).await;
    net.all_in(group, &[2]).await;
    assert_eq!(net.leaves(0, group).await.len(), 50);
}

#[tokio::test]
async fn only_my_own_devices_hear_which_groups_i_have() {
    let net = GroupNet::new(&[&[0, 1], &[2]]).await;
    net.meet(0, 2).await;
    net.link(0, 1).await;
    net.go_on(5).await;
    // Without a group nothing goes out, to own devices neither.
    for n in [0, 1, 2] {
        let trace = net.trace(n).await;
        assert!(trace.queries.is_empty() && trace.sent.is_empty());
    }
    let first = net.create(0, &[]).await;
    net.all_in(first, &[1]).await;
    net.settle_after(500).await;
    assert!(net.asked(0, 2).await.is_empty());
    assert!(!net.trace(0).await.queries.contains(&net.id(2)));

    // Not even of a group they share.
    let second = net.create(1, &[]).await;
    net.all_in(second, &[0]).await;
    let groups = net.core(0).account.groups();
    let guest = vec![net.id(2).peer];
    groups.invite(first, guest).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.all_in(first, &[2]).await;
    net.settle_after(500).await;
    for n in [0, 1] {
        let asked = net.asked(n, 2).await;
        let lists = asked
            .iter()
            .any(|frame| matches!(frame, GroupFrame::MyGroups(_)));
        assert!(!lists && (n == 1 || !asked.is_empty()));
    }
    // Nor does anybody else tell this device that it is in a group.
    let mine = MyGroup {
        group: ConversationId([7; 32]),
        phase: 0,
        accept: Vec::new(),
    };
    let frame = GroupFrame::MyGroups(vec![mine]).encode();
    let account = &net.core(2).account;
    let reply = account.group_test_exchange(net.id(0), frame.to_vec()).await;
    let (kind, inner) = opened(&reply.unwrap());
    assert_eq!(kind, 19);
    assert!(GroupReply::decode(&inner).unwrap() == GroupReply::Refused);
    assert_eq!(net.store(0).group_list().await.unwrap().len(), 2);
}

/// What `from` seals for one of its queued messages, as the other side gets it.
async fn sealed(from: &Fixture, key: MessageKey) -> Vec<u8> {
    let store = from.account.storage_test_fixture();
    let messages = store.messages().await.unwrap();
    messages.mls_seal(key, WALL).await.unwrap().unwrap();
    let wire = store.mls_outbox(key).await.unwrap().wire;
    mls_app_from_wire(&wire).unwrap().1
}
async fn open(at: &Fixture, from: &Fixture, id: ConversationId, sealed: &[u8]) -> bool {
    let messages = at.account.storage_test_fixture().messages().await.unwrap();
    let device = installation(from).await;
    let reply = messages.mls_open_app(from.peer, device, id, sealed.to_vec(), WALL);
    reply.await.is_ok_and(|reply| acked(&reply))
}

/// An invite and its answer in the databases alone: each comes with a death before the commit, then
/// twice, and then sealed again.
#[tokio::test]
async fn an_invite_and_an_answer_count_once_however_often_they_come() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let (a, b) = (net.core(0), net.core(1));
    let direct = conversation(a, b).await;
    grouped(a, b, direct).await;
    net.settle().await;
    for core in [a, b] {
        core.account
            .message_test_hold_scheduler(true)
            .await
            .unwrap();
    }
    let group = net.create(0, &[1]).await;
    let shown = page(a, direct).await;
    assert_eq!((shown.len(), shown[0].kind), (1, MessageKind::Invite));
    assert_eq!((&shown[0].body[..], shown[0].outgoing), ("hiking", true));
    let key = shown[0].key;
    let first = sealed(a, key).await;
    net.store(1)
        .message_open_fault(0, CommitFault::BeforeCommit)
        .await;
    assert!(!open(b, a, direct, &first).await);
    assert!(page(b, direct).await.is_empty());
    assert!(b.account.groups().invite_card(key).await.is_err());
    for _ in 0..2 {
        assert!(open(b, a, direct, &first).await);
    }
    let messages = net.store(0).messages().await.unwrap();
    messages.mls_reencrypt(key, WALL).await.unwrap();
    let again = sealed(a, key).await;
    assert_ne!(again, first);
    assert!(open(b, a, direct, &again).await);
    let shown = page(b, direct).await;
    assert_eq!((shown.len(), shown[0].kind), (1, MessageKind::Invite));
    let unread = b.account.messages().open_dm(a.peer).await.unwrap().unread;
    assert_eq!(unread, 1);
    assert_eq!(net.card(1, key).await.state, InviteState::Open);

    net.accept(1, key).await;
    let queued = net.store(1).messages().await.unwrap();
    let due = queued.due_keys(u64::MAX / 4).await.unwrap();
    let [answer] = due[..] else {
        panic!("one answer")
    };
    // Nobody sees an answer, neither here nor there.
    assert_eq!(page(b, direct).await.len(), 1);
    let waits = async || {
        let entries = net.store(0).group_look(group).await.unwrap().entries;
        let waits = entries.into_iter().filter(|entry| entry.2 == 0);
        waits.map(|entry| entry.1).collect::<Vec<_>>()
    };
    let first = sealed(b, answer).await;
    net.store(0)
        .message_open_fault(0, CommitFault::BeforeCommit)
        .await;
    assert!(!open(a, b, direct, &first).await);
    assert_eq!(waits().await, [] as [u8; 0]);
    for _ in 0..2 {
        assert!(open(a, b, direct, &first).await);
    }
    assert_eq!(waits().await, [1, 1, JOIN]);
    queued.mls_reencrypt(answer, WALL).await.unwrap();
    assert!(open(a, b, direct, &sealed(b, answer).await).await);
    assert_eq!(waits().await, [1, 1, JOIN]);
    assert_eq!(page(a, direct).await.len(), 1);
    let unread = a.account.messages().open_dm(b.peer).await.unwrap().unread;
    assert_eq!(unread, 0);

    // The inviter's app ended before it could do anything with that.
    drop((messages, queued));
    net.stop(0).await;
    net.start(0).await;
    net.link(0, 1).await;
    net.all_in(group, &[1]).await;
}

#[tokio::test]
async fn a_guest_that_ends_after_accepting_goes_on_by_itself() {
    let (mut net, group, key) = invited().await;
    let account = &net.core(2).account;
    account.message_test_hold_scheduler(true).await.unwrap();
    net.accept(2, key).await;
    net.stop(2).await;
    net.start(2).await;
    // It knows no member yet, so it cannot say who is in.
    let view = net.view(2, group).await.unwrap();
    assert!(view.phase == GroupPhase::Joining && view.members.is_empty());
    let peer = net.id(0).peer;
    link(net.core(2), net.core(0)).await;
    net.core(2).account.connect_account(peer).await.unwrap();
    net.all_in(group, &[2]).await;
}

/// The Commit that took the guest in is on a branch that lost. Whoever made it still has the
/// request, and the others hear of it at once.
#[tokio::test]
async fn a_request_outlives_the_branch_that_granted_it() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    let (person, first) = (net.person(2), StayId(group.0));
    let accept = person.accept(group, "guest", &net.person(0), first, &[]);
    let record = person.published(&net.records[&3]);
    let join = net.store(2).group_ask(group, WALL).await.unwrap();
    for entry in [&accept.entry, &record.entry, &join] {
        net.change(1, group, entry).await;
    }
    let made = net.store(1).group_commit(group, false, WALL).await.unwrap();
    assert!(made.is_some());
    // The other branch is longer.
    let longer = net.store(0);
    for _ in 0..2 {
        let made = longer.group_make(group, None, &[], &[], &[], WALL);
        made.await.unwrap();
    }
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.reread(group, &[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(net.leaves(1, group).await, net.leaves(0, group).await);
    assert_eq!(net.asks(1, group, 2).await, Some(WALL));
    assert_eq!(net.asks(0, group, 2).await, Some(WALL));
}

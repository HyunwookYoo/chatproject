#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! People write in a group: everybody gets each text once, whatever the devices and their links do,
//! and nobody who is out reads one (M9 design 7.1, 7.4, 8.5, 9.1, 10).
include!("support/group_people.rs");
use chat_core::NotifyItem;
use chat_core::storage_fixture::PlainRecord;

/// `group_entry.kind`.
const APP: u8 = 2;
const COMMIT: u8 = 3;
/// `message.kind`.
const GAP: u8 = 7;

impl GroupNet {
    /// `n` writes a text with the app's own call.
    async fn text(&self, n: usize, group: GroupId, id: u8, body: &str) -> MessageKey {
        let groups = self.core(n).account.groups();
        let view = groups.send_text(group, MessageId([id; 16]), body.into());
        view.await.unwrap().key
    }
    async fn read(&self, n: usize, group: GroupId, lamport: u64) {
        let groups = self.core(n).account.groups();
        groups.mark_read(group, lamport).await.unwrap();
    }
    async fn share_read(&self, n: usize, share: bool) {
        let account = &self.core(n).account;
        let mut settings = account.queue_state().await.unwrap().services;
        settings.share_read = share;
        account.set_service_settings(settings).await.unwrap();
    }
    async fn state_of(&self, n: usize, key: MessageKey) -> DeliveryState {
        delivery(self.core(n), key).await
    }
    async fn lamport(&self, n: usize, key: MessageKey) -> u64 {
        message(self.core(n), key).await.unwrap().lamport
    }
    async fn read_by(&self, n: usize, key: MessageKey) -> u32 {
        message(self.core(n), key).await.unwrap().read_by
    }
    /// What `n` was notified of in the group, oldest first.
    fn notices(&self, n: usize, group: GroupId) -> Vec<NotifyItem> {
        let events = self.core(n).events.0.lock().unwrap();
        let items = events.iter().filter_map(|event| match event {
            CoreEvent::Notify { items } => Some(items.clone()),
            _ => None,
        });
        let items = items.flatten().filter(|item| item.conversation == group);
        items.collect()
    }
    /// How many new texts it was notified of.
    fn alerts(&self, n: usize, group: GroupId) -> u32 {
        let notices = self.notices(n, group);
        notices.iter().map(|item| item.new_messages).sum()
    }
    /// The texts and the read positions that `n` has sealed, and how many it has of others.
    async fn sealed(&self, n: usize, group: GroupId) -> (usize, usize) {
        let look = self.store(n).group_look(group).await.unwrap();
        (look.own_texts, look.own_reads)
    }
    /// 0 if it has no text only as an entry that it cannot open.
    async fn lacks(&self, n: usize, group: GroupId) -> u64 {
        let status = self.store(n).group_status(group).await.unwrap();
        status.missed + status.waiting.unopened
    }
    async fn gaps(&self, n: usize, group: GroupId) -> usize {
        let look = self.store(n).group_look(group).await.unwrap();
        look.messages.iter().filter(|line| line.0 == GAP).count()
    }
    /// These devices show just these texts, and no line that some are missing.
    async fn all_show(&self, group: GroupId, cores: &[usize], texts: &[&str]) {
        for n in cores {
            assert_eq!(self.texts(*n, group).await, texts, "{n}");
            assert_eq!(self.gaps(*n, group).await, 0, "{n}");
        }
    }
    async fn epoch(&self, n: usize, group: GroupId) -> u64 {
        let status = self.store(n).group_status(group).await.unwrap();
        status.tip.commits.last().unwrap().0
    }
    /// All of them are in the state that `first` is in.
    async fn together(&self, group: GroupId, first: usize, others: &[usize]) {
        let tip = async |n: usize| {
            let status = self.store(n).group_status(group).await.unwrap();
            *status.tip.commits.last().unwrap()
        };
        for n in others {
            assert_eq!(tip(*n).await, tip(first).await, "{n}");
        }
    }
    /// Lets this much of the schedulers' time go by in steps, and everything that comes of it happen.
    async fn pass(&self, ms: u64, step: u64) {
        for _ in 0..ms / step {
            self.advance(step);
            self.settle().await;
        }
    }
    /// `by` makes this many Commits that only these others get.
    async fn commits(&self, group: GroupId, by: usize, others: &[usize], commits: usize) {
        let store = self.store(by);
        for _ in 0..commits {
            let made = store.group_make(group, None, &[], &[], &[], WALL).await;
            made.unwrap();
        }
        for n in others {
            carry(group, &store, &self.store(*n), WALL).await.unwrap();
            let log = store.group_heads(group, self.id(*n)).await.unwrap();
            let log: Vec<_> = log.into_iter().map(|head| head.1).collect();
            store.group_handed(group, &log, self.id(*n)).await.unwrap();
        }
        self.reread(group, &[&[by], others].concat()).await;
    }
    /// `to` gets the bodies of all Commits and texts that `from` has, as if a `member` passed them on
    /// who does not keep to the rules.
    async fn leak(
        &self,
        group: GroupId,
        (from, member, to): (usize, usize, usize),
        but: Option<EntryHash>,
    ) {
        let look = self.store(from).group_look(group).await.unwrap();
        for (hash, kind, _) in look.entries {
            if ![APP, COMMIT].contains(&kind) || Some(hash) == but {
                continue;
            }
            let (giver, taker) = (self.store(from), self.store(to));
            let bodies = giver.group_bodies(group, self.id(member), &[hash]).await;
            for body in bodies.unwrap() {
                let taken = taker.group_take(group, self.id(from), &body, WALL).await;
                taken.unwrap();
            }
        }
    }
    /// The frames of this kind that `n` has sent.
    async fn frames(&self, n: usize, wanted: impl Fn(&GroupFrame) -> bool) -> usize {
        let sent = self.trace(n).await.sent.into_iter();
        sent.filter(|frame| wanted(&GroupFrame::decode(&frame.1).unwrap()))
            .count()
    }
    /// What `to` tells `by` when that asks it for the text of an entry.
    async fn answer(&self, by: usize, to: usize, group: GroupId, hash: EntryHash) -> GroupReply {
        let frame = GroupFrame::Plain { group, hash }.encode();
        let account = &self.core(by).account;
        let reply = account.group_test_exchange(self.id(to), frame.to_vec());
        let (_, inner) = opened(&reply.await.unwrap());
        GroupReply::decode(&inner).unwrap()
    }
    /// How many texts `n` asked others for in plain.
    async fn plain(&self, n: usize) -> usize {
        let asked = |frame: &GroupFrame| matches!(frame, GroupFrame::Plain { .. });
        self.frames(n, asked).await
    }
    /// The entry that carries the newest own text of `n`.
    async fn newest_text(&self, n: usize, group: GroupId) -> EntryHash {
        let look = self.store(n).group_look(group).await.unwrap();
        look.newest_text.unwrap()
    }
}

// Sending

/// The first person has two devices.
#[tokio::test]
async fn a_text_reaches_everyone_once() {
    let net = GroupNet::new(&[&[0, 1], &[2], &[3], &[4]]).await;
    let group = net.found(&[0, 1, 2, 3, 4]).await;
    net.link_all().await;
    net.settle().await;
    let key = net.text(0, group, 1, "9 am?").await;
    net.settle().await;
    net.all_show(group, &[0, 1, 2, 3, 4], &["9 am?"]).await;
    for (n, alerts) in [(0, 0), (1, 0), (2, 1), (3, 1), (4, 1)] {
        assert_eq!(net.alerts(n, group), alerts, "{n}");
        let look = net.store(n).group_look(group).await.unwrap();
        assert_eq!((look.direct, look.unread), (0, u64::from(alerts)), "{n}");
        let view = message(net.core(n), key).await.unwrap();
        assert_eq!(view.outgoing, n < 2, "{n}");
        assert!(n > 1 || view.state == DeliveryState::SentDirect, "{n}");
    }
    // The app may not know that its call came through.
    net.text(0, group, 1, "9 am?").await;
    let groups = net.core(0).account.groups();
    let other = groups.send_text(group, MessageId([1; 16]), "10 am?".into());
    let code = other.await.unwrap_err().code;
    assert_eq!(code, ErrorCode::MessageConflict);
    net.settle().await;
    net.all_show(group, &[0, 2], &["9 am?"]).await;
    assert_eq!(net.alerts(2, group), 1);
}

#[tokio::test]
async fn sent_means_another_device_has_it() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let key = net.text(0, group, 1, "hi").await;
    net.pass(20_000, 1_000).await;
    assert_eq!(net.sealed(0, group).await.0, 1);
    assert_eq!(net.state_of(0, key).await, DeliveryState::Queued);
    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
    net.link(1, 2).await;
    net.settle().await;
    net.all_show(group, &[1, 2], &["hi"]).await;
}

/// As long as in 1:1, and no longer.
#[tokio::test]
async fn a_text_is_as_long_as_in_1_1() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    let longest = "w".repeat(16_384);
    net.text(0, group, 1, &longest).await;
    net.settle().await;
    net.all_show(group, &[1], &[&longest]).await;
    let groups = net.core(0).account.groups();
    let send = async |body: String| {
        let sent = groups.send_text(group, MessageId([2; 16]), body).await;
        sent.unwrap_err().code
    };
    assert_eq!(send("w".repeat(16_385)).await, ErrorCode::MessageTooLarge);
    assert_eq!(send(String::new()).await, ErrorCode::InvalidMessage);
    let elsewhere = groups.send_text(net.id_of_nothing(), MessageId([2; 16]), "hi".into());
    let code = elsewhere.await.unwrap_err().code;
    assert_eq!(code, ErrorCode::NotAvailable);
    assert!(net.is_in(0, group).await, "still open");
}
impl GroupNet {
    fn id_of_nothing(&self) -> GroupId {
        ConversationId([9; 32])
    }
}

/// Nobody can follow: a guest waits at the door while no device commits.
#[tokio::test]
async fn texts_flow_while_changes_wait() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.found(&[0, 1, 2]).await;
    for n in 0..3 {
        net.never_commit(n, true).await;
    }
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        net.link(a, b).await;
    }
    net.settle().await;
    let (guest, first) = (net.person(3), StayId(group.0));
    let accept = guest.accept(group, "guest", &net.person(0), first, &[]);
    let record = guest.published(&net.records[&net.cores[3].account]);
    let join = net.store(3).group_ask(group, WALL).await.unwrap();
    let mut asked = Vec::new();
    for entry in [&accept.entry, &record.entry, &join] {
        asked.push(net.change(0, group, entry).await);
    }
    net.spread(0, group, &asked).await;
    net.pass(20_000, 5_000).await;
    let before = net.epoch(1, group).await;
    let mut all = Vec::new();
    for id in 1..=10 {
        let body = format!("text {id}");
        net.text(usize::from(id % 3), group, id, &body).await;
        net.settle().await;
        all.push(body);
    }
    let all: Vec<_> = all.iter().map(String::as_str).collect();
    net.all_show(group, &[0, 1, 2], &all).await;
    assert_eq!(net.asks(1, group, 3).await, Some(WALL), "still waits");
    assert_eq!(net.epoch(1, group).await, before);
}

// Nobody who is out reads it

/// The removed device is not linked, so it still thinks that it is in. Somebody gives it everything.
#[tokio::test]
async fn a_text_right_after_a_removal_is_closed_to_the_removed() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.settle().await;
    net.text(0, group, 1, "before").await;
    net.settle().await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    net.text(0, group, 2, "after").await;
    net.settle().await;
    net.all_show(group, &[0, 1], &["before", "after"]).await;
    net.leak(group, (0, 1, 2), None).await;
    net.all_show(group, &[2], &["before"]).await;
}

/// 1 wrote it on a branch that lost, and hears of the removal together with the other branch, where
/// the removed one still has a leaf.
#[tokio::test]
async fn a_text_sealed_again_is_closed_to_the_removed_too() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    for n in [0, 2] {
        net.never_commit(n, true).await;
    }
    net.commits(group, 1, &[], 1).await;
    net.text(1, group, 1, "again").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 1);
    // 1 did not know of a removal when it sealed this one.
    let old = net.newest_text(1, group).await;
    net.commits(group, 0, &[2], 3).await;
    net.write(0, group, "to all").await;
    let removal = net.person(0).remove(group, net.id(2).peer);
    net.change(0, group, &removal.entry).await;
    net.reread(group, &[0]).await;
    net.link(0, 1).await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 2, "not sealed again");
    net.together(group, 0, &[1]).await;
    net.all_show(group, &[0, 1], &["again", "to all"]).await;
    assert_eq!(net.alerts(0, group), 1);
    // What it was given is of its own branch: it could open a text that was sealed there.
    net.leak(group, (1, 0, 2), Some(old)).await;
    net.all_show(group, &[2], &["to all"]).await;
}

/// It knows whom to take out, and no Commit of it comes to anything. Then the text waits. That does
/// not hold up the other groups.
#[tokio::test]
async fn a_text_waits_when_the_removal_cannot_be_committed() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let other = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.settle().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    let key = net.text(0, group, 1, "after").await;
    net.text(0, other, 1, "other").await;
    net.settle().await;
    net.all_show(other, &[1], &["other"]).await;
    net.pass(60_000, 5_000).await;
    assert_eq!(net.sealed(0, group).await.0, 0);
    assert_eq!(net.state_of(0, key).await, DeliveryState::Queued);
    // 1 commits. 0 only gets that Commit, and seals at once.
    net.never_commit(1, false).await;
    net.pass(20_000, 1_000).await;
    net.all_show(group, &[0, 1], &["after"]).await;
    net.leak(group, (0, 1, 2), None).await;
    net.all_show(group, &[2], &[]).await;
}

/// A device that is a member's and waits for its first state, and one whose branch lost.
#[tokio::test]
async fn a_text_waits_for_a_state() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0]).await;
    // Its person is in, and it has asked for its leaf.
    let (guest, first) = (net.person(1), StayId(group.0));
    let accept = guest.accept(group, "guest", &net.person(0), first, &[]);
    let record = guest.published(&net.records[&net.cores[1].account]);
    let join = net.store(1).group_ask(group, WALL).await.unwrap();
    for entry in [&accept.entry, &record.entry, &join] {
        net.change(0, group, entry).await;
    }
    for hash in net.store(0).group_facts(group, net.id(1)).await.unwrap() {
        let bodies = net.store(0).group_bodies(group, net.id(1), &[hash]).await;
        for body in bodies.unwrap() {
            let taken = net.store(1).group_take(group, net.id(0), &body, WALL).await;
            taken.unwrap();
        }
    }
    net.reread(group, &[0, 1]).await;
    let key = net.text(1, group, 1, "early").await;
    net.pass(20_000, 5_000).await;
    assert_eq!(net.state_of(1, key).await, DeliveryState::Queued);
    assert_eq!(net.sealed(1, group).await.0, 0);
    net.link(0, 1).await;
    net.pass(20_000, 1_000).await;
    net.all_show(group, &[0], &["early"]).await;
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
}

/// 2 is out and does not know. After the Commit that says so, nothing that it writes comes in from
/// itself. A device that has not heard of the removal could still pass it on (17).
#[tokio::test]
async fn a_removed_devices_texts_are_dropped() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.settle().await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    net.pass(20_000, 1_000).await;
    let key = net.text(2, group, 1, "still here").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(2, group).await.0, 1);
    net.link(2, 1).await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[0, 1], &[]).await;
    assert_eq!(net.alerts(1, group), 0);
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Left));
    assert_eq!(net.state_of(2, key).await, DeliveryState::Cancelled);
}

// Another state

/// 1 and 2 were on a branch that is shorter than the one 0 is on.
#[tokio::test]
async fn a_text_from_the_losing_branch_arrives_once() {
    for (apart, name) in [((1, 3), "switch"), ((7, 12), "rejoin")] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        for n in 0..3 {
            net.never_commit(n, true).await;
            net.share_read(n, true).await;
        }
        net.commits(group, 1, &[2], apart.0).await;
        net.commits(group, 0, &[], apart.1).await;
        net.link(1, 2).await;
        net.settle().await;
        let first = net.text(2, group, 1, "one").await;
        net.settle().await;
        let second = net.text(2, group, 2, "two").await;
        net.settle().await;
        for key in [first, second] {
            net.read(1, group, net.lamport(1, key).await).await;
            net.pass(6_000, 1_000).await;
        }
        net.text(1, group, 3, "three").await;
        net.settle().await;
        assert_eq!(net.read_by(2, second).await, 1, "{name}");
        assert_eq!(net.sealed(1, group).await, (1, 2), "{name}");

        for n in 0..3 {
            net.never_commit(n, false).await;
        }
        net.link(0, 1).await;
        net.link(0, 2).await;
        net.settle().await;
        net.pass(120_000, 5_000).await;
        net.together(group, 0, &[1, 2]).await;
        let all = ["one", "two", "three"];
        net.all_show(group, &[0, 1, 2], &all).await;
        for (n, alerts) in [(0, 3), (1, 2), (2, 1)] {
            assert_eq!(net.alerts(n, group), alerts, "{name} {n}");
            assert_eq!(net.lacks(n, group).await, 0, "{name} {n}");
        }
        // The second position went again, and not the first.
        assert_eq!(net.sealed(1, group).await, (2, 3), "{name}");
        assert_eq!(net.sealed(2, group).await.0, 4, "{name}");
        assert_eq!(net.read_by(0, second).await, 1, "{name}");
    }
}

/// The first text was sealed before the changes, and the second one waited for them.
#[tokio::test]
async fn an_offline_text_survives_six_epochs() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.text(1, group, 1, "first").await;
    net.pass(12_000, 1_000).await;
    net.text(1, group, 2, "second").await;
    net.settle().await;
    assert_eq!(net.sealed(1, group).await.0, 1);
    net.commits(group, 0, &[2], 6).await;
    net.link_all().await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[0, 1, 2], &["first", "second"]).await;
    for (n, alerts) in [(0, 2), (1, 0), (2, 2)] {
        assert_eq!(net.alerts(n, group), alerts, "{n}");
    }
}

/// More than one turn seals.
#[tokio::test]
async fn many_offline_texts_go_out_in_order() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let all: Vec<_> = (0..40).map(|n| format!("text {n}")).collect();
    for (id, body) in (0..).zip(&all) {
        net.text(1, group, id, body).await;
    }
    net.link(0, 1).await;
    net.settle().await;
    let all: Vec<_> = all.iter().map(String::as_str).collect();
    net.all_show(group, &[0, 1], &all).await;
    assert_eq!(net.alerts(0, group), 40);
}

/// 1 wrote while it was behind. 2, its own device 3 and 4 hear only what 0 passes on. 4 is still where 1
/// was then, so there the first copy opens, and then the second one comes.
#[tokio::test]
async fn a_text_sealed_far_behind_reaches_whoever_never_meets_its_writer() {
    for (behind, copies) in [(10, 1), (11, 2)] {
        let net = GroupNet::new(&[&[0], &[1, 3], &[2], &[4]]).await;
        let group = net.found(&[0, 1, 2, 3, 4]).await;
        for n in 0..5 {
            net.never_commit(n, true).await;
        }
        let key = net.text(1, group, 1, "from behind").await;
        net.pass(12_000, 1_000).await;
        assert_eq!(net.sealed(1, group).await.0, 1);
        net.commits(group, 0, &[2, 3], behind).await;
        net.link(0, 1).await;
        net.settle().await;
        for n in [2, 3, 4] {
            net.link(0, n).await;
        }
        net.settle().await;
        net.pass(12_000, 1_000).await;
        net.together(group, 0, &[1, 2, 3, 4]).await;
        net.all_show(group, &[0, 1, 2, 3, 4], &["from behind"]).await;
        assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
        assert_eq!(net.sealed(1, group).await.0, copies, "{behind}");
        for (n, alerts) in [(0, 1), (1, 0), (2, 1), (3, 0), (4, 1)] {
            assert_eq!(net.alerts(n, group), alerts, "{behind} {n}");
            assert_eq!(net.lacks(n, group).await, 0, "{behind} {n}");
        }
    }
}

/// 1 is as far behind as nobody has keys of, and seals its text before it gets on. If the log is `pruned`
/// it has everything of 0 by then and still waits for a Welcome. If its `own` device 3 came first, that one
/// is as far behind. 2 hears only what 0 passes on.
#[tokio::test]
async fn a_text_sealed_before_its_writer_gets_on_is_sealed_again() {
    for (pruned, own) in [(true, false), (false, true), (true, true)] {
        let net = GroupNet::new(&[&[0], &[1, 3], &[2]]).await;
        let group = net.found(&[0, 1, 2, 3]).await;
        for n in 0..4 {
            net.never_commit(n, true).await;
        }
        net.commits(group, 0, &[2], 11).await;
        for n in [0, 2] {
            if pruned {
                let store = net.store(n);
                store.group_prune(group, WALL + 40 * DAY).await.unwrap();
            }
        }
        net.reread(group, &[0, 2]).await;
        net.link(if own { 3 } else { 0 }, 1).await;
        net.settle().await;
        let key = net.text(1, group, 1, "from behind").await;
        net.settle().await;
        assert_eq!(net.epoch(1, group).await, 1, "{pruned} {own}");
        assert_eq!(net.sealed(1, group).await.0, 1, "{pruned} {own}");
        // Nobody else can open that.
        assert_eq!(net.state_of(1, key).await, DeliveryState::Queued);
        if own {
            net.cut(1, 3).await;
            net.link(0, 1).await;
        }
        net.never_commit(0, false).await;
        net.pass(120_000, 5_000).await;
        net.together(group, 0, &[1]).await;
        net.cut(0, 1).await;
        net.link(0, 2).await;
        net.settle().await;
        net.pass(12_000, 1_000).await;
        net.all_show(group, &[0, 1, 2], &["from behind"]).await;
        assert_eq!(net.lacks(2, group).await, 0, "{pruned} {own}");
        assert_eq!(net.sealed(1, group).await.0, 2, "{pruned} {own}");
        assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    }
}

/// The first text came to 0 at once and the second one was sealed again. From then on nothing is wrong
/// with either, however often the phone is behind.
#[tokio::test]
async fn a_phone_that_is_often_off_seals_no_text_again_and_again() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    for n in 0..3 {
        net.never_commit(n, true).await;
    }
    net.link(0, 1).await;
    net.settle().await;
    net.text(1, group, 1, "in time").await;
    net.settle().await;
    net.cut(0, 1).await;
    net.text(1, group, 2, "alone").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 2);
    for _ in 0..3 {
        net.commits(group, 0, &[2], 11).await;
        net.link(0, 1).await;
        net.settle().await;
        net.pass(12_000, 1_000).await;
        net.together(group, 0, &[1]).await;
        assert_eq!(net.sealed(1, group).await.0, 3);
        net.cut(0, 1).await;
    }
    net.all_show(group, &[0, 1], &["in time", "alone"]).await;
}

/// After more epochs than anyone keeps the keys of, the others that meet its writer ask for it too. They
/// do not wait for the second copy, which the writer seals when it is where they are.
#[tokio::test]
async fn a_text_older_than_all_keys_comes_in_plain() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let key = net.text(1, group, 1, "old").await;
    net.pass(12_000, 1_000).await;
    net.commits(group, 0, &[2], 14).await;
    for n in [0, 2] {
        net.endless(n, true).await;
    }
    net.link_all().await;
    net.until(async || {
        net.advance(500);
        !net.texts(0, group).await.is_empty() && !net.texts(2, group).await.is_empty()
    })
    .await;
    assert_eq!(net.sealed(1, group).await.0, 1);
    for n in [0, 2] {
        assert!(net.plain(n).await >= 1, "{n}");
        net.endless(n, false).await;
    }
    // It asks again only after a while, as nobody ever gave it everything.
    net.pass_until(async || net.sealed(1, group).await.0 == 2).await;
    net.settle_after(500).await;
    net.all_show(group, &[0, 1, 2], &["old"]).await;
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    // Its writer has sealed it again, for whoever does not meet it.
    assert_eq!(net.sealed(1, group).await.0, 2);
    for n in [0, 2] {
        assert_eq!(net.alerts(n, group), 1, "{n}");
        assert_eq!(net.lacks(n, group).await, 0, "{n}");
        // Each other device once.
        assert!(net.plain(n).await <= 2, "{n}");
    }
}

/// 0 writes while nobody else is in, and 1 comes after that. However often the group changes, 1 never gets
/// that text, and nothing says that anybody has it.
#[tokio::test]
async fn a_text_written_alone_is_for_nobody_who_came_after() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0]).await;
    net.share_read(1, true).await;
    let alone = net.text(0, group, 1, "before the guest").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(0, group).await.0, 1);
    net.admit(group, 0, &[1]).await;
    net.commits(group, 0, &[1], 11).await;
    net.link(0, 1).await;
    net.settle().await;
    let both = net.text(0, group, 2, "welcome").await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.read(1, group, net.lamport(1, both).await).await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[1], &["welcome"]).await;
    assert_eq!(net.alerts(1, group), 1);
    assert_eq!(net.lacks(1, group).await, 0);
    assert_eq!(net.sealed(0, group).await.0, 2);
    assert_eq!(net.state_of(0, alone).await, DeliveryState::Queued);
    assert_eq!(net.read_by(0, both).await, 1);
    assert_eq!(net.read_by(0, alone).await, 0);
}

/// 1 has written while only its own device 0 was in, and has not sealed that yet when it hears of 2.
#[tokio::test]
async fn a_text_written_alone_and_never_sealed_is_for_nobody_who_came_after() {
    let net = GroupNet::new(&[&[0, 1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    let alone = net.text(1, group, 1, "before the guest").await;
    net.admit(group, 0, &[2]).await;
    net.reread(group, &[0, 2]).await;
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        net.link(a, b).await;
        net.settle().await;
    }
    let both = net.text(1, group, 2, "welcome").await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[0, 2], &["welcome"]).await;
    assert_eq!(net.alerts(2, group), 1);
    assert_eq!(net.state_of(1, alone).await, DeliveryState::Queued);
    assert_eq!(net.state_of(1, both).await, DeliveryState::SentDirect);
}

/// 1 wrote while only its own device 0 was in, on a branch that lost. 2 came in on the other one, and may
/// have the entry by its epoch. Neither 1 nor 0 tells it what is in there.
#[tokio::test]
async fn a_text_written_alone_on_a_branch_that_lost_is_for_nobody_who_came_after() {
    for (apart, name) in [((2, 2), "switch"), ((7, 12), "rejoin")] {
        let net = GroupNet::new(&[&[0, 1], &[2]]).await;
        let group = net.found(&[0, 1]).await;
        for n in 0..3 {
            net.never_commit(n, true).await;
        }
        net.commits(group, 1, &[], apart.0).await;
        let key = net.text(1, group, 1, "to myself").await;
        net.pass(12_000, 1_000).await;
        assert_eq!(net.sealed(1, group).await.0, 1);
        net.admit(group, 0, &[2]).await;
        net.commits(group, 0, &[2], apart.1).await;
        for n in 0..3 {
            net.never_commit(n, false).await;
        }
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            net.link(a, b).await;
            net.settle().await;
        }
        net.pass(120_000, 5_000).await;
        net.together(group, 0, &[1, 2]).await;
        assert_eq!(net.texts(0, group).await, ["to myself"], "{name}");
        assert_eq!(net.texts(2, group).await, [""; 0], "{name}");
        assert_eq!(net.alerts(2, group), 0, "{name}");
        let state = net.state_of(1, key).await;
        assert_eq!(state, DeliveryState::Queued, "{name}");
    }
}

/// 1 was off while 3 came in and the group went on, and writes before it knows. It meets only 0, and the
/// others hear what 0 passes on. The text goes out when 1 is where they are, so all of them get it.
#[tokio::test]
async fn a_text_written_far_behind_reaches_everybody_who_is_in_when_it_goes_out() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.found(&[0, 1, 2]).await;
    for n in 0..4 {
        net.never_commit(n, true).await;
    }
    net.admit(group, 0, &[3]).await;
    net.commits(group, 0, &[2, 3], 11).await;
    let key = net.text(1, group, 1, "from behind").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 1);
    net.link(0, 1).await;
    net.settle().await;
    for n in [2, 3] {
        net.link(0, n).await;
        net.settle().await;
    }
    net.pass(12_000, 1_000).await;
    net.together(group, 0, &[1, 2, 3]).await;
    net.all_show(group, &[0, 1, 2, 3], &["from behind"]).await;
    for n in [0, 2, 3] {
        assert_eq!(net.alerts(n, group), 1, "{n}");
        assert_eq!(net.lacks(n, group).await, 0, "{n}");
    }
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    assert_eq!(net.sealed(1, group).await.0, 2);
}

/// 2 is in, and 1 has not heard of that when it writes and seals. The others can open the text, and 2 never
/// could. It goes out when 1 meets 0, so 2 gets it too.
#[tokio::test]
async fn a_text_goes_to_somebody_whom_its_writer_had_not_heard_of() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    net.admit(group, 0, &[2]).await;
    net.reread(group, &[0, 2]).await;
    let key = net.text(1, group, 1, "hello all").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 1);
    net.link(0, 1).await;
    net.settle().await;
    net.link(0, 2).await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[0, 1, 2], &["hello all"]).await;
    assert_eq!((net.alerts(0, group), net.alerts(2, group)), (1, 1));
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
}

/// 1 got the text of 0 in time: at once, or as soon as 0 was there again. 2 came in after that, and gets
/// nothing of it however far the group goes on.
#[tokio::test]
async fn a_text_that_went_out_is_not_sealed_again_for_whoever_comes_later() {
    for at_once in [true, false] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1]).await;
        for n in 0..3 {
            net.never_commit(n, true).await;
        }
        if at_once {
            net.link(0, 1).await;
            net.settle().await;
        }
        let key = net.text(0, group, 1, "for 1").await;
        net.pass(12_000, 1_000).await;
        if !at_once {
            // 1 takes the text before 0 has all that 1 gives. Only after that is it final.
            let account = &net.core(0).account;
            let slow = Duration::from_millis(300);
            account.group_test_slow(slow).await.unwrap();
            net.link(0, 1).await;
            net.settle().await;
            account.group_test_slow(Duration::ZERO).await.unwrap();
        }
        assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
        net.until(async || {
            let status = net.store(0).group_status(group).await;
            !status.unwrap().waiting.unsure
        })
        .await;
        net.cut(0, 1).await;
        net.admit(group, 0, &[2]).await;
        net.commits(group, 0, &[1, 2], 11).await;
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            net.link(a, b).await;
            net.settle().await;
        }
        net.pass(12_000, 1_000).await;
        net.together(group, 0, &[1, 2]).await;
        net.all_show(group, &[0, 1], &["for 1"]).await;
        net.all_show(group, &[2], &[]).await;
        assert_eq!(net.alerts(2, group), 0, "{at_once}");
        assert_eq!(net.lacks(2, group).await, 0, "{at_once}");
        assert_eq!(net.sealed(0, group).await.0, 1, "{at_once}");
        assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
    }
}

/// The first guest of 0 gets into the group and takes the text before it says where it stands. The text is
/// sent once 0 has all that the guest gives.
#[tokio::test]
async fn a_text_that_the_first_guest_took_is_sent() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0]).await;
    let (store, person) = (net.store(0), net.person(1));
    let accept = person.accept(group, "guest", &net.person(0), StayId(group.0), &[]);
    let record = person.published(&net.records[&net.cores[1].account]);
    let ask = net.store(1).group_ask(group, WALL).await.unwrap();
    for entry in [accept.entry, record.entry, ask] {
        let taken = store.group_take(group, net.id(0), &entry, WALL).await;
        taken.unwrap();
    }
    let made = store.group_commit(group, false, WALL).await.unwrap();
    // Nothing waits any more for somebody who has that Commit, so 0 does not look again for it.
    let commit = &made.unwrap().entries[..1];
    let handed = store.group_handed(group, commit, net.id(1)).await;
    handed.unwrap();
    net.reread(group, &[0, 1]).await;
    let key = net.text(0, group, 1, "to the guest").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(0, group).await.0, 1);
    let slow = Duration::from_millis(500);
    net.core(0).account.group_test_slow(slow).await.unwrap();
    net.link(0, 1).await;
    net.until(async || !net.texts(1, group).await.is_empty()).await;
    net.until(async || net.state_of(0, key).await == DeliveryState::SentDirect)
        .await;
    assert_eq!(net.sealed(0, group).await.0, 1);
}

/// 1 took the text of 0, and the session ended before 0 had all that 1 gives. 0 cannot tell then whether 1
/// could open it. It counts as sent, and is sealed again only once the group is more than 10 epochs further.
/// Then 2, who came in after that, gets it too.
#[tokio::test]
async fn a_text_that_went_out_as_the_session_ended_is_sealed_again_only_far_behind() {
    for (commits, copies, late) in [(5, 1, &[][..]), (11, 2, &["for 1"])] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1]).await;
        for n in 0..3 {
            net.never_commit(n, true).await;
        }
        let key = net.text(0, group, 1, "for 1").await;
        net.pass(12_000, 1_000).await;
        net.endless(1, true).await;
        net.link(0, 1).await;
        net.until(async || net.state_of(0, key).await == DeliveryState::SentDirect)
            .await;
        let status = net.store(0).group_status(group).await.unwrap();
        assert!(status.waiting.unsure, "{commits}");
        net.cut(0, 1).await;
        net.endless(1, false).await;
        net.admit(group, 0, &[2]).await;
        net.commits(group, 0, &[1, 2], commits).await;
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            net.link(a, b).await;
            net.settle().await;
        }
        net.pass(12_000, 1_000).await;
        net.together(group, 0, &[1, 2]).await;
        net.all_show(group, &[0, 1], &["for 1"]).await;
        net.all_show(group, &[2], late).await;
        assert_eq!(net.alerts(1, group), 1, "{commits}");
        assert_eq!(net.alerts(2, group), late.len() as u32, "{commits}");
        assert_eq!(net.sealed(0, group).await.0, copies, "{commits}");
        assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
    }
}

/// Nobody had the text of 0 when 2 came in and the group went on, so it has not gone out yet: 1, who was
/// in when it was written, and 2 both get it.
#[tokio::test]
async fn a_text_that_nobody_had_goes_to_whoever_is_in_by_then() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    for n in 0..3 {
        net.never_commit(n, true).await;
    }
    let key = net.text(0, group, 1, "to all").await;
    net.pass(12_000, 1_000).await;
    net.admit(group, 0, &[2]).await;
    net.commits(group, 0, &[2], 11).await;
    assert_eq!(net.state_of(0, key).await, DeliveryState::Queued);
    net.link(0, 2).await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[2], &["to all"]).await;
    net.link(0, 1).await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[0, 1, 2], &["to all"]).await;
    assert_eq!((net.alerts(1, group), net.alerts(2, group)), (1, 1));
    assert_eq!(net.lacks(1, group).await, 0);
    assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
}

/// 1 wrote on a branch that lost. 0 was in and could not open that, so the text goes out again on the
/// other branch, also to 2, who came in there.
#[tokio::test]
async fn a_text_from_a_branch_that_lost_reaches_everybody_who_is_in() {
    for (apart, name) in [((1, 2), "switch"), ((7, 12), "rejoin")] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1]).await;
        for n in 0..3 {
            net.never_commit(n, true).await;
        }
        net.commits(group, 1, &[], apart.0).await;
        let key = net.text(1, group, 1, "to all").await;
        net.pass(12_000, 1_000).await;
        assert_eq!(net.sealed(1, group).await.0, 1);
        net.admit(group, 0, &[2]).await;
        net.commits(group, 0, &[2], apart.1).await;
        for n in 0..3 {
            net.never_commit(n, false).await;
        }
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            net.link(a, b).await;
            net.settle().await;
        }
        net.pass(120_000, 5_000).await;
        net.together(group, 0, &[1, 2]).await;
        net.all_show(group, &[0, 1, 2], &["to all"]).await;
        let alerts = (net.alerts(0, group), net.alerts(2, group));
        assert_eq!(alerts, (1, 1), "{name}");
        assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    }
}

/// The app was updated after the branch of a text had lost and before the text was sealed again. The old
/// version left it marked as sent.
#[tokio::test]
async fn a_text_that_was_lost_before_an_update_goes_out_after_it() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let key = net.text(1, group, 1, "to all").await;
    net.pass(12_000, 1_000).await;
    net.store(1).group_lost_before(group).await.unwrap();
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    net.reread(group, &[1]).await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 2);
    // Nobody has the new one yet.
    assert_eq!(net.state_of(1, key).await, DeliveryState::Queued);
    net.link(0, 1).await;
    net.settle().await;
    net.all_show(group, &[0], &["to all"]).await;
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
}

/// The same with a text that 0 wrote alone, before 1 came in: it goes to nobody, and the next one goes out.
#[tokio::test]
async fn a_text_written_alone_and_lost_before_an_update_is_for_nobody() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0]).await;
    let alone = net.text(0, group, 1, "before the guest").await;
    net.pass(12_000, 1_000).await;
    net.admit(group, 0, &[1]).await;
    net.store(0).group_lost_before(group).await.unwrap();
    net.reread(group, &[0, 1]).await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.state_of(0, alone).await, DeliveryState::Queued);
    net.link(0, 1).await;
    net.settle().await;
    let both = net.text(0, group, 2, "welcome").await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[1], &["welcome"]).await;
    assert_eq!(net.sealed(0, group).await.0, 2);
    assert_eq!(net.state_of(0, alone).await, DeliveryState::Queued);
    assert_eq!(net.state_of(0, both).await, DeliveryState::SentDirect);
}

/// An own device has the text, and nobody else does until 2 comes.
#[tokio::test]
async fn a_text_that_only_own_devices_have_is_not_sent() {
    let net = GroupNet::new(&[&[0, 1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.settle().await;
    let key = net.text(0, group, 1, "hi").await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[1], &["hi"]).await;
    assert_eq!(net.state_of(0, key).await, DeliveryState::Queued);
    net.link(0, 2).await;
    net.settle().await;
    net.all_show(group, &[2], &["hi"]).await;
    assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
}

/// 3 is a new device of the person of 1 with an older app, so what it writes stands above what 1 knew long
/// before. 2, who was in all that time, cannot open its text and meets only 1.
#[tokio::test]
async fn an_own_device_gives_the_text_of_a_newer_one_to_whoever_was_in() {
    let net = GroupNet::new(&[&[0], &[1, 3], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    for n in 0..4 {
        net.never_commit(n, true).await;
    }
    for id in 1..=5 {
        net.text(0, group, id, "past").await;
    }
    net.link(0, 1).await;
    net.settle().await;
    net.cut(0, 1).await;
    net.admit(group, 0, &[2]).await;
    net.commits(group, 0, &[1, 2], 1).await;
    net.admit(group, 0, &[3]).await;
    net.reread(group, &[0, 3]).await;
    net.pass(5_000, 1_000).await;
    net.older_app(3, group).await;
    let key = net.text(3, group, 1, "from the new phone").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(3, group).await.0, 1);
    net.commits(group, 0, &[1, 2], 14).await;
    net.link(1, 3).await;
    net.settle().await;
    net.cut(1, 3).await;
    net.link(1, 2).await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    assert!(net.lamport(1, key).await < 6);
    net.all_show(group, &[2], &["from the new phone"]).await;
    assert_eq!(net.alerts(2, group), 1);
}

/// The person of 1 and 2 was in when 0 wrote, and has 2 in place of 1 by now.
#[tokio::test]
async fn a_text_sealed_far_behind_reaches_a_phone_that_replaced_another() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1]).await;
    net.text(0, group, 1, "for whoever was in").await;
    net.pass(12_000, 1_000).await;
    net.admit(group, 0, &[2]).await;
    net.commits(group, 0, &[2], 11).await;
    net.link(0, 2).await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[2], &["for whoever was in"]).await;
    assert_eq!(net.alerts(2, group), 1);
}

// Somebody is in, and has no leaf yet

impl GroupNet {
    /// The founders are linked, and `guests` are in as far as they know. None of them commits.
    async fn at_the_door(&self, founders: &[usize], guests: &[usize]) -> GroupId {
        let group = self.found(founders).await;
        for n in founders {
            self.never_commit(*n, true).await;
        }
        for (at, a) in founders.iter().enumerate() {
            for b in &founders[at + 1..] {
                self.link(*a, *b).await;
            }
        }
        self.settle().await;
        self.come(group, 0, guests).await;
        for (n, guest) in founders.iter().zip(guests.iter().cycle()) {
            let status = self.store(*n).group_status(group).await.unwrap();
            assert!(status.roster.people.contains_key(&self.id(*guest).peer));
            assert!(!status.tip.leaves.contains(&self.id(*guest)));
        }
        group
    }
    /// `by` commits again, and the guests are there for it.
    async fn let_in(&self, group: GroupId, by: usize, guests: &[usize]) {
        self.never_commit(by, false).await;
        for n in guests {
            self.link(by, *n).await;
        }
        self.all_in(group, guests).await;
        self.pass(12_000, 1_000).await;
    }
}

/// Everybody has read that 2 joined, and 1 writes before 2 has a leaf. 0 gets the text at once. It is not
/// sent before 2 has it, and until then it goes round in no circle.
#[tokio::test]
async fn a_text_for_whoever_just_came_in_reaches_them() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.at_the_door(&[0, 1], &[2]).await;
    let key = net.text(1, group, 1, "welcome").await;
    net.settle().await;
    net.all_show(group, &[0], &["welcome"]).await;
    assert_eq!(net.alerts(0, group), 1);
    net.pass(60_000, 5_000).await;
    assert_eq!(net.state_of(1, key).await, DeliveryState::Queued);
    assert_eq!(net.sealed(1, group).await.0, 1);
    net.let_in(group, 0, &[2]).await;
    net.all_show(group, &[0, 1, 2], &["welcome"]).await;
    assert_eq!((net.alerts(0, group), net.alerts(2, group)), (1, 1));
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    net.pass(60_000, 5_000).await;
    assert_eq!(net.sealed(1, group).await.0, 2);
    assert_eq!(net.lacks(2, group).await, 0);
}

/// The same in a group where nobody else was in before 1.
#[tokio::test]
async fn a_text_for_the_first_who_came_in_reaches_them() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.at_the_door(&[0], &[1]).await;
    let key = net.text(0, group, 1, "welcome").await;
    net.pass(20_000, 1_000).await;
    assert_eq!(net.state_of(0, key).await, DeliveryState::Queued);
    net.let_in(group, 0, &[1]).await;
    net.all_show(group, &[0, 1], &["welcome"]).await;
    assert_eq!(net.alerts(1, group), 1);
    assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
}

/// The devices in front of the writer are linked and never commit. It does not wait 10 s for each of them.
#[tokio::test]
async fn whoever_wrote_to_a_newcomer_waits_for_nobody_in_front() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.at_the_door(&[0, 1, 2], &[3]).await;
    let writer = (0..3).max_by_key(|n| net.id(*n)).unwrap();
    net.link(writer, 3).await;
    net.settle().await;
    net.never_commit(writer, false).await;
    net.pass(5_000, 100).await;
    assert!(!net.is_in(3, group).await, "it has no text to wait for");
    let key = net.text(writer, group, 1, "welcome").await;
    net.pass(1_000, 100).await;
    net.all_show(group, &[0, 1, 2, 3], &["welcome"]).await;
    assert_eq!(net.alerts(3, group), 1);
    assert_eq!(net.state_of(writer, key).await, DeliveryState::SentDirect);
}

/// 0 and 1 are one person's. What 0 wrote before 2 came never goes to 2, so 0 has no reason to hurry.
#[tokio::test]
async fn a_text_written_alone_does_not_wait_for_a_newcomer() {
    let net = GroupNet::new(&[&[0, 1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.link(0, 1).await;
    net.text(0, group, 1, "note").await;
    net.settle().await;
    assert_eq!(net.sealed(0, group).await.0, 1);
    net.come(group, 0, &[2]).await;
    let owes = async || net.store(0).group_status(group).await.unwrap().waiting.owes;
    assert!(!owes().await);
    net.text(0, group, 2, "welcome").await;
    net.settle().await;
    assert!(owes().await);
}

/// The first in turn and the writer let 2 in at the same moment, so there are two branches.
#[tokio::test]
async fn a_text_for_a_newcomer_shows_once_when_two_commits_meet() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.at_the_door(&[0, 1], &[2]).await;
    let key = net.text(1, group, 1, "welcome").await;
    net.settle().await;
    for n in [0, 1] {
        let made = net.store(n).group_commit(group, false, WALL).await;
        assert!(made.unwrap().is_some());
    }
    net.reread(group, &[0, 1]).await;
    net.let_in(group, 0, &[2]).await;
    net.link(1, 2).await;
    net.pass(60_000, 5_000).await;
    net.together(group, 0, &[1, 2]).await;
    net.all_show(group, &[0, 1, 2], &["welcome"]).await;
    assert_eq!((net.alerts(0, group), net.alerts(2, group)), (1, 1));
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
}

/// 2 goes again, is removed, or asked with something that no Commit can use. Then the text is sent as it is.
#[tokio::test]
async fn a_text_does_not_wait_for_whoever_gets_no_leaf() {
    for why in ["left", "removed", "refused"] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.at_the_door(&[0, 1], &[2]).await;
        let key = net.text(1, group, 1, "welcome").await;
        net.settle().await;
        assert_eq!(net.state_of(1, key).await, DeliveryState::Queued, "{why}");
        match why {
            "left" => {
                let stays = net.stays(0, group, 2).await;
                let leave = net.person(2).leave(group, &stays);
                let leave = net.change(0, group, &leave.entry).await;
                net.spread(0, group, &[leave]).await;
            }
            "removed" => {
                let groups = net.core(0).account.groups();
                groups.remove(group, net.id(2).peer).await.unwrap();
            }
            _ => {
                net.store(1).group_forget(group, net.id(2)).await.unwrap();
                net.reread(group, &[1]).await;
            }
        }
        net.settle().await;
        assert_eq!(
            net.state_of(1, key).await,
            DeliveryState::SentDirect,
            "{why}"
        );
        assert_eq!(net.sealed(1, group).await.0, 1, "{why}");
        net.all_show(group, &[0], &["welcome"]).await;
        assert_eq!(net.alerts(0, group), 1, "{why}");
    }
}

/// 2 and 3 come at once, and 4 only when 1 has written.
#[tokio::test]
async fn a_text_reaches_all_who_come_in_while_it_waits() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3], &[4]]).await;
    let group = net.at_the_door(&[0, 1], &[2, 3]).await;
    let key = net.text(1, group, 1, "welcome").await;
    net.settle().await;
    net.come(group, 0, &[4]).await;
    net.let_in(group, 0, &[2, 3, 4]).await;
    net.all_show(group, &[0, 1, 2, 3, 4], &["welcome"]).await;
    for n in [0, 2, 3, 4] {
        assert_eq!(net.alerts(n, group), 1, "{n}");
    }
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    assert_eq!(net.sealed(1, group).await.0, 2);
}

/// 1 ends right after 0 took the text, and 0 is gone when 1 is back. 1 lets 2 in by itself.
#[tokio::test]
async fn a_text_for_whoever_just_came_in_outlives_its_writers_app() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.at_the_door(&[0, 1], &[2]).await;
    let key = net.text(1, group, 1, "welcome").await;
    net.settle().await;
    assert_eq!(net.alerts(0, group), 1);
    net.stop(1).await;
    net.stop(0).await;
    net.open(1).await;
    assert_eq!(net.state_of(1, key).await, DeliveryState::Queued);
    net.let_in(group, 1, &[2]).await;
    net.all_show(group, &[2], &["welcome"]).await;
    assert_eq!(net.alerts(2, group), 1);
    net.open(0).await;
    net.link(0, 1).await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.all_show(group, &[0, 1, 2], &["welcome"]).await;
    assert_eq!(net.alerts(0, group), 0, "a second one after its start");
    assert_eq!(net.state_of(1, key).await, DeliveryState::SentDirect);
    assert_eq!(net.sealed(1, group).await.0, 2);
}

/// 1 and 2 are of one person, and 2 writes. 1 may let 3 in, and only 2 can seal the text again.
#[tokio::test]
async fn an_own_device_writes_for_whoever_just_came_in() {
    let net = GroupNet::new(&[&[0], &[1, 2], &[3]]).await;
    let group = net.at_the_door(&[0, 1, 2], &[3]).await;
    let key = net.text(2, group, 1, "welcome").await;
    net.settle().await;
    net.all_show(group, &[0, 1], &["welcome"]).await;
    assert_eq!(net.state_of(2, key).await, DeliveryState::Queued);
    net.let_in(group, 1, &[3]).await;
    net.all_show(group, &[0, 1, 2, 3], &["welcome"]).await;
    let alerts = [0, 1, 2, 3].map(|n| net.alerts(n, group));
    assert_eq!(alerts, [1, 0, 0, 1]);
    assert_eq!(net.state_of(2, key).await, DeliveryState::SentDirect);
    assert_eq!(net.sealed(2, group).await.0, 2);
}

#[tokio::test]
async fn an_offline_text_goes_out_after_10_s_without_a_peer() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.pass(10_000, 1_000).await;
    net.text(0, group, 1, "alone").await;
    net.pass(9_000, 1_000).await;
    assert_eq!(net.sealed(0, group).await.0, 0);
    net.pass(2_000, 1_000).await;
    assert_eq!(net.sealed(0, group).await.0, 1);
}

/// The wait begins once, not at each start.
#[tokio::test]
async fn a_phone_that_is_open_for_8_s_sends_its_text() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.settle().await;
    net.text(1, group, 1, "short").await;
    net.pass(8_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 0);
    net.stop(1).await;
    net.open(1).await;
    net.settle().await;
    net.pass(8_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.0, 1);
}

// A text that does not open

/// 1 opened it and 2 did not. 3 came in later, and 4 never was in.
#[tokio::test]
async fn a_text_that_does_not_open_comes_from_its_maker() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3], &[4]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let key = net.text(0, group, 1, "from afar").await;
    net.pass(12_000, 1_000).await;
    let hash = net.newest_text(0, group).await;
    net.give(group, (0, 2, 1), hash).await;
    net.commits(group, 1, &[], 14).await;
    let had = net.store(2).group_look(group).await.unwrap().entries;
    let look = net.store(1).group_look(group).await.unwrap();
    for (hash, kind, _) in look.entries {
        if kind == COMMIT && had.iter().all(|entry| entry.0 != hash) {
            net.give(group, (1, 1, 2), hash).await;
        }
    }
    net.give(group, (0, 1, 2), hash).await;
    net.reread(group, &[1, 2]).await;
    net.link(1, 2).await;
    net.settle().await;
    net.pass(5_000, 1_000).await;
    net.all_show(group, &[1], &["from afar"]).await;
    net.all_show(group, &[2], &[]).await;
    assert_eq!(net.plain(2).await, 1);
    net.link(0, 2).await;
    net.settle().await;
    net.all_show(group, &[0, 1, 2], &["from afar"]).await;
    assert_eq!(net.plain(2).await, 2);
    assert_eq!(net.alerts(2, group), 1);
    assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
    // Its maker had met nobody when it was sealed, and is asked for the first copy still.
    assert_eq!(net.sealed(0, group).await.0, 2);

    let nothing = GroupReply::Plain(None);
    let given = net.answer(2, 0, group, hash).await;
    assert!(matches!(given, GroupReply::Plain(Some(text)) if text.body == "from afar"));
    assert!(net.answer(2, 1, group, hash).await == nothing);
    assert!(net.answer(2, 0, group, EntryHash([7; 32])).await == nothing);
    net.admit(group, 0, &[3]).await;
    net.reread(group, &[0, 3]).await;
    net.link(0, 3).await;
    net.meet(0, 4).await;
    net.settle().await;
    for (n, group) in [(3, group), (4, group), (4, net.id_of_nothing())] {
        assert!(net.answer(n, 0, group, hash).await == nothing, "{n}");
    }
    // It still has its leaf.
    net.never_commit(0, true).await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    assert!(net.answer(2, 0, group, hash).await == nothing);
}
#[tokio::test]
async fn another_device_of_the_writer_gives_its_text() {
    let mut net = GroupNet::new(&[&[0, 3], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    let (hash, _) = net.far_text(group).await;
    net.give(group, (0, 1, 3), hash).await;
    net.reread(group, &[3]).await;
    net.stop(0).await;
    net.link(3, 2).await;
    net.settle().await;
    net.all_show(group, &[2, 3], &["from afar"]).await;
    assert_eq!((net.alerts(2, group), net.alerts(3, group)), (1, 0));
}
#[tokio::test]
async fn nobody_else_says_what_a_text_is() {
    for missed in [false, true] {
        lies_settle_nothing(missed).await;
    }
}
async fn lies_settle_nothing(missed: bool) {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.lacking(group, missed).await;
    let (maker, liar) = (net.id(0), net.id(1));
    let text = |peer, installation, id| {
        GroupReply::Plain(Some(PlainRecord {
            conversation: group,
            sender_peer: peer,
            sender_install: installation,
            msg_id: MessageId([id; 16]),
            lamport: 1,
            prev_hash: [0; 32],
            sent_at_ms: WALL,
            kind: 1,
            body: "a lie".into(),
        }))
    };
    let lies = [
        text(maker.peer, maker.installation, 1),
        text(liar.peer, liar.installation, 1),
        text(liar.peer, maker.installation, 1),
        // There is no text in it.
        GroupReply::Ok,
        GroupReply::Plain(None),
    ];
    for (asked, lie) in (1..).zip(lies) {
        let account = &net.core(1).account;
        account.group_test_plain(&lie).await.unwrap();
        net.link(1, 2).await;
        net.settle().await;
        net.pass(3_000, 1_000).await;
        assert_eq!(net.plain(2).await, asked, "{missed}");
        net.all_show(group, &[2], &[]).await;
        assert!(net.lacks(2, group).await > 0, "{asked}");
        net.cut(1, 2).await;
        net.settle().await;
    }
    net.link(0, 2).await;
    net.settle().await;
    net.all_show(group, &[2], &["from afar"]).await;
    assert_eq!(net.alerts(2, group), 1);
}

/// Whichever question 0 does not answer. It stays behind, so there is no second copy. When it is asked for
/// the text varies, so this goes on until that was the question.
#[tokio::test]
async fn a_maker_that_is_busy_once_is_asked_again() {
    let mut most = 0;
    for run in 0..30 {
        let others = run % 6;
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        net.far_text(group).await;
        net.endless(2, true).await;
        let account = &net.core(0).account;
        account.group_test_busy_after(others).await.unwrap();
        net.link(0, 2).await;
        net.until(async || {
            net.advance(500);
            !net.texts(2, group).await.is_empty()
        })
        .await;
        net.all_show(group, &[2], &["from afar"]).await;
        assert_eq!(net.sealed(0, group).await.0, 1, "{others}");
        most = most.max(net.plain(2).await);
        if run >= 5 && most > 1 {
            break;
        }
    }
    assert_eq!(most, 2, "it was never busy when the text was asked for");
}
/// 0 gives nothing but answers. Its text waits for a state that 2 does not get, and 2 asked for a later
/// entry before it went on to another one.
#[tokio::test]
async fn a_text_that_cannot_open_any_more_is_asked_for_too() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    for n in [0, 2] {
        net.never_commit(n, true).await;
    }
    net.commits(group, 0, &[], 1).await;
    net.text(0, group, 1, "ahead").await;
    net.pass(12_000, 1_000).await;
    let hash = net.newest_text(0, group).await;
    net.give(group, (0, 1, 2), hash).await;
    let junk = net.write(1, group, "junk").await;
    net.broken(group, (1, 1, 2), junk, 1..2).await;
    net.reread(group, &[2]).await;
    net.endless(0, true).await;
    net.link(0, 2).await;
    net.pass_until(async || net.plain(2).await > 0).await;
    net.run(5).await;
    assert_eq!(net.plain(2).await, 1);
    net.commits(group, 1, &[2], 3).await;
    net.run(5).await;
    net.until(async || net.texts(2, group).await.contains(&"ahead".into()))
        .await;
}

/// 0 was away for so long that nobody can open its text. Before it is back, 1 gives 2 broken copies
/// of entries, some of them in another group.
#[tokio::test]
async fn junk_does_not_keep_a_text_from_being_asked_for() {
    for (here, elsewhere) in [(64, 0), (100, 200), (200, 100)] {
        let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let group = net.found(&[0, 1, 2, 3]).await;
        let other = net.found(&[0, 1, 2, 3]).await;
        let key = net.text(0, group, 1, "from afar").await;
        net.text(0, other, 1, "there too").await;
        net.pass(12_000, 1_000).await;
        for (group, junk) in [(group, here), (other, elsewhere)] {
            let hash = net.newest_text(0, group).await;
            net.commits(group, 1, &[2], 14).await;
            let copied = net.junk(group, 1..1 + junk / 2).await;
            // The entry itself is in the middle of them.
            net.give(group, (0, 1, 2), hash).await;
            net.broken(group, (3, 1, 2), copied, 1 + junk / 2..junk + 70)
                .await;
        }
        net.reread(group, &[2]).await;
        net.reread(other, &[2]).await;
        net.link(0, 2).await;
        net.until(async || {
            net.advance(1_000);
            net.alerts(2, group) > 0 && net.alerts(2, other) > 0
        })
        .await;
        net.settle().await;
        net.all_show(group, &[2], &["from afar"]).await;
        net.all_show(other, &[2], &["there too"]).await;
        assert_eq!(net.alerts(2, group), 1);
        assert_eq!(net.state_of(0, key).await, DeliveryState::SentDirect);
    }
}
/// The group with the junk comes first where groups are gone through in order.
#[tokio::test]
async fn junk_in_one_group_does_not_hold_up_another() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let mut groups = [net.found(&[0, 1, 2]).await, net.found(&[0, 1, 2]).await];
    groups.sort();
    for group in groups {
        net.text(0, group, 1, "from afar").await;
    }
    net.pass(12_000, 1_000).await;
    for (group, junk) in groups.into_iter().zip([400, 0]) {
        let hash = net.newest_text(0, group).await;
        net.commits(group, 1, &[2], 14).await;
        // No copies of the text of 0: they would all be done with once that came.
        let other = net.write(1, group, "another").await;
        net.broken(group, (1, 1, 2), other, 1..1 + junk).await;
        net.give(group, (0, 1, 2), hash).await;
        net.reread(group, &[2]).await;
    }
    net.link(0, 2).await;
    net.settle().await;
    net.pass(5_000, 1_000).await;
    net.all_show(groups[1], &[2], &["from afar"]).await;
}
/// 0 and 2 meet for 8 s at a time. That is not enough for all the junk before the text, and more of it
/// comes each time.
#[tokio::test]
async fn short_sessions_get_to_every_text() {
    for missed in [false, true] {
        let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let group = net.found(&[0, 1, 2, 3]).await;
        let junk = net.junk(group, 1..300).await;
        net.lacking(group, missed).await;
        let mut sessions = 0;
        while net.texts(2, group).await.is_empty() {
            sessions += 1;
            assert!(sessions < 40, "{missed}");
            let more = 300 + sessions * 10;
            net.broken(group, (3, 1, 2), junk, more..more + 10).await;
            net.reread(group, &[2]).await;
            net.link(0, 2).await;
            net.settle().await;
            net.pass(8_000, 1_000).await;
            net.cut(0, 2).await;
        }
        assert_eq!(net.texts(2, group).await, ["from afar"]);
        assert_eq!(net.alerts(2, group), 1);
    }
}
impl GroupNet {
    /// `to` gets an entry that `from` has, as if `member` passed it on.
    async fn give(
        &self,
        group: GroupId,
        (from, member, to): (usize, usize, usize),
        hash: EntryHash,
    ) {
        let giver = self.store(from);
        let bodies = giver.group_bodies(group, self.id(member), &[hash]).await;
        self.take(group, (member, to), &bodies.unwrap()[0]).await;
    }
    async fn take(&self, group: GroupId, (member, to): (usize, usize), body: &[u8]) -> EntryHash {
        let store = self.store(to);
        let taken = store.group_take(group, self.id(member), body, WALL).await;
        assert!(taken.unwrap().fresh);
        chat_core::storage_fixture::entry_hash(body)
    }
    /// The same of copies that nobody can open, one for each number from 1 on.
    async fn broken(
        &self,
        group: GroupId,
        (from, member, to): (usize, usize, usize),
        hash: EntryHash,
        copies: std::ops::Range<u16>,
    ) -> Vec<EntryHash> {
        let giver = self.store(from);
        let bodies = giver.group_bodies(group, self.id(member), &[hash]).await;
        let body = bodies.unwrap().remove(0);
        let mut made = Vec::new();
        for copy in copies {
            let mut broken = body.clone();
            let end = broken.len() - 2;
            for (byte, change) in broken[end..].iter_mut().zip(copy.to_be_bytes()) {
                *byte ^= change;
            }
            made.push(self.take(group, (member, to), &broken).await);
        }
        made
    }
    /// 2 gets broken copies of a text of 3 from 1. Nobody else has that text, or a copy could be told from
    /// its mark, and all of them would be done with.
    async fn junk(&self, group: GroupId, copies: std::ops::Range<u16>) -> EntryHash {
        let hash = self.write(3, group, "another").await;
        self.broken(group, (3, 1, 2), hash, copies).await;
        hash
    }
    /// `to` gets this many Commits that nobody has the one before of, from `member`.
    async fn stray_commits(
        &self,
        group: GroupId,
        (from, member, to): (usize, usize, usize),
        copies: u16,
    ) {
        let giver = self.store(from);
        let tip = giver.group_status(group).await.unwrap().tip.commits;
        let [.., (_, parent), _] = &tip[..] else {
            panic!()
        };
        let log = giver.group_heads(group, self.id(member)).await.unwrap();
        let hashes: Vec<_> = log.into_iter().map(|head| head.1).collect();
        let mut body = Vec::new();
        for hash in hashes {
            let bodies = giver.group_bodies(group, self.id(member), &[hash]).await;
            for entry in bodies.unwrap() {
                if entry[2] == COMMIT && entry.windows(32).any(|part| part == parent.0) {
                    body = entry;
                }
            }
        }
        let at = body.windows(32).position(|part| part == parent.0).unwrap();
        for copy in 1..=copies {
            body[at..at + 2].copy_from_slice(&copy.to_be_bytes());
            self.take(group, (member, to), &body).await;
        }
        self.reread(group, &[to]).await;
    }
    async fn endless(&self, n: usize, endless: bool) {
        let account = &self.core(n).account;
        account.group_test_endless(endless).await.unwrap();
    }
    /// The time goes on although a pull without end never lets anything settle.
    async fn run(&self, seconds: usize) {
        for _ in 0..seconds {
            self.turn(1_000).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
    /// 2 has a text of 0 that it cannot open. Only 1 was linked to the two so far.
    async fn far_text(&self, group: GroupId) -> (EntryHash, MessageKey) {
        self.lacking(group, false).await
    }
    /// The same. If 2 `missed` the text, it was out when that was sealed, and is back.
    async fn lacking(&self, group: GroupId, missed: bool) -> (EntryHash, MessageKey) {
        let key = self.text(0, group, 1, "from afar").await;
        self.pass(12_000, 1_000).await;
        let hash = self.newest_text(0, group).await;
        if missed {
            self.out_and_back(group).await;
        } else {
            self.commits(group, 1, &[2], 14).await;
        }
        self.give(group, (0, 1, 2), hash).await;
        self.reread(group, &[2]).await;
        let status = self.store(2).group_status(group).await.unwrap();
        assert_eq!(status.missed > 0, missed);
        (hash, key)
    }
    /// 2 goes on alone for so long that it has no key left from before that, and comes back to the
    /// branch of 1 with a Welcome.
    async fn out_and_back(&self, group: GroupId) {
        self.commits(group, 2, &[], 12).await;
        self.commits(group, 1, &[], 17).await;
        let (giver, store, me) = (self.store(1), self.store(2), self.id(2));
        let join = store.group_ask(group, WALL).await.unwrap();
        for store in [&store, &giver] {
            store.group_take(group, me, &join, WALL).await.unwrap();
        }
        let (add, remove) = ([join], [me]);
        let made = giver.group_make(group, None, &add, &remove, &[], WALL);
        let commit = &made.await.unwrap().entries[..1];
        carry(group, &giver, &store, WALL).await.unwrap();
        giver.group_handed(group, commit, me).await.unwrap();
        self.reread(group, &[1, 2]).await;
        self.together(group, 1, &[2]).await;
    }
}

#[derive(Clone, Copy, Debug)]
enum Trouble {
    /// 0 passes on Commits that no Commit here leads to.
    StrayCommits,
    /// 1 always has more to give.
    HeldAsker,
    HeldMaker,
    EndlessMaker,
}
/// The maker and the one who lacks its text are linked for 8 s only.
#[tokio::test]
async fn a_text_comes_in_8_s_whatever_a_member_does() {
    use Trouble::*;
    for trouble in [StrayCommits, HeldAsker, HeldMaker, EndlessMaker] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        net.far_text(group).await;
        match trouble {
            StrayCommits => net.stray_commits(group, (1, 1, 0), 605).await,
            HeldAsker => {
                net.endless(1, true).await;
                net.link(1, 2).await;
                net.run(3).await;
            }
            HeldMaker => {
                net.endless(1, true).await;
                net.never_commit(0, true).await;
                net.link(1, 0).await;
                net.run(3).await;
            }
            EndlessMaker => net.endless(0, true).await,
        }
        net.link(0, 2).await;
        for _ in 0..8 {
            net.advance(1_000);
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The clocks stand still now.
        net.until(async || !net.texts(2, group).await.is_empty())
            .await;
        assert_eq!(net.texts(2, group).await, ["from afar"], "{trouble:?}");
        assert_eq!(net.gaps(2, group).await, 0, "{trouble:?}");
        // While entries still come in, a notification waits for a while.
        net.run(6).await;
        assert_eq!(net.alerts(2, group), 1, "{trouble:?}");
    }
}
/// 0 gets no Commit and is 30 of them behind 2, which can open nothing that is sealed there.
#[tokio::test]
async fn a_text_comes_from_a_maker_that_is_far_behind() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.never_commit(0, true).await;
    net.far_text(group).await;
    net.commits(group, 1, &[2], 16).await;
    for n in [1, 2] {
        net.endless(n, true).await;
    }
    net.link(1, 0).await;
    net.run(3).await;
    net.link(0, 2).await;
    net.run(8).await;
    net.until(async || !net.texts(2, group).await.is_empty())
        .await;
    net.run(6).await;
    net.all_show(group, &[2], &["from afar"]).await;
    assert_eq!(net.alerts(2, group), 1);
    let epochs = (net.epoch(0, group).await, net.epoch(2, group).await);
    assert_eq!(epochs, (1, 31));
    assert_eq!(net.sealed(0, group).await.0, 1);
}
/// 0 takes more than 1 s for each answer, and 2 has 1,500 questions.
#[tokio::test]
async fn questions_and_texts_take_turns_on_a_slow_link() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.commits(group, 1, &[2], 14).await;
    let junk = net.write(1, group, "junk").await;
    net.broken(group, (1, 1, 2), junk, 1..1_500).await;
    net.reread(group, &[2]).await;
    net.link(0, 2).await;
    net.settle().await;
    let account = &net.core(2).account;
    let slow = Duration::from_millis(1_100);
    account.group_test_slow(slow).await.unwrap();
    net.run(5).await;
    let before = net.asked(2, 0).await.len();
    net.text(2, group, 2, "new").await;
    for time in 0.. {
        assert!(time < 60, "the text did not go out");
        net.advance(1_000);
        tokio::time::sleep(Duration::from_millis(200)).await;
        if net.texts(0, group).await.contains(&"new".into()) {
            break;
        }
    }
    assert!(net.asked(2, 0).await.len() - before <= 3);
    let asked = net.plain(2).await;
    for _ in 0..15 {
        net.advance(1_000);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(net.plain(2).await > asked);
}
/// 1 gives 0 junk all the time, and 0 names it to 2. That is where the Commits are that 0 lacks.
#[tokio::test]
async fn news_without_end_stops_no_hello_and_no_pull() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let (hash, _) = net.far_text(group).await;
    net.endless(1, true).await;
    net.link(0, 1).await;
    net.run(1).await;
    let account = &net.core(0).account;
    let slow = Duration::from_millis(300);
    account.group_test_slow(slow).await.unwrap();
    net.link(0, 2).await;
    for time in 0..200 {
        let copies = 1 + time * 5..6 + time * 5;
        let junk = net.broken(group, (0, 2, 1), hash, copies).await;
        net.spread(1, group, &junk).await;
        net.advance(100);
        tokio::time::sleep(Duration::from_millis(100)).await;
        if net.epoch(0, group).await == 15 {
            return;
        }
    }
    panic!("0 is behind");
}
#[tokio::test]
async fn a_pull_without_end_does_not_stop_one_of_another_group() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let groups = [net.found(&[0, 1]).await, net.found(&[0, 1]).await];
    net.endless(1, true).await;
    net.link(0, 1).await;
    net.run(10).await;
    for wanted in groups {
        let asks =
            |f: &GroupFrame| matches!(f, GroupFrame::Heads { group, .. } if *group == wanted);
        assert!(net.frames(0, asks).await > 3);
    }
}

/// 0 and 2 each go on alone, and 1 is on the longer of the two branches each time.
#[tokio::test]
async fn a_text_survives_any_number_of_branches() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    for n in 0..3 {
        net.never_commit(n, true).await;
    }
    let key = net.text(1, group, 1, "still coming").await;
    for branch in 1..=5 {
        let winner = [2, 0][branch % 2];
        net.commits(group, winner, &[1], if branch == 1 { 1 } else { 2 })
            .await;
        net.together(group, winner, &[1]).await;
        net.pass(12_000, 1_000).await;
        assert_eq!(net.sealed(1, group).await.0, branch);
    }
    assert_eq!(net.state_of(1, key).await, DeliveryState::Queued);
    net.link_all().await;
    net.settle().await;
    net.pass(12_000, 1_000).await;
    net.together(group, 0, &[1, 2]).await;
    net.all_show(group, &[0, 1, 2], &["still coming"]).await;
    assert_eq!((net.alerts(0, group), net.alerts(2, group)), (1, 1));
}

/// 1 makes a Commit that only 2 cannot follow, and 0 writes a text after that one.
#[tokio::test]
async fn a_text_sealed_while_a_device_was_out_comes_from_its_writer() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link_all().await;
    net.settle().await;
    net.store(2).group_lose_keys(group).await.unwrap();
    let made = net.store(1).group_renew(group, WALL).await.unwrap();
    net.spread(1, group, &made.unwrap().entries).await;
    net.settle().await;
    net.text(0, group, 1, "are you there").await;
    net.settle().await;
    net.all_show(group, &[1], &["are you there"]).await;
    // It may still open it, so nobody is asked.
    net.all_show(group, &[2], &[]).await;
    assert_eq!(net.plain(2).await, 0);
    net.pass(120_000, 5_000).await;
    net.together(group, 0, &[1, 2]).await;
    net.all_show(group, &[0, 1, 2], &["are you there"]).await;
    assert_eq!((net.alerts(1, group), net.alerts(2, group)), (1, 1));
    // Each other device once.
    assert!(net.plain(2).await <= 2);
}
/// 0 sealed it in the last state that 2 had before it was out, and was away until long after that.
#[tokio::test]
async fn a_text_sealed_before_a_device_was_out_comes_from_its_writer() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.text(0, group, 1, "from afar").await;
    net.pass(12_000, 1_000).await;
    net.out_and_back(group).await;
    net.commits(group, 1, &[2], 8).await;
    net.link_all().await;
    net.settle().await;
    net.pass(60_000, 5_000).await;
    net.together(group, 0, &[1, 2]).await;
    net.all_show(group, &[0, 1, 2], &["from afar"]).await;
    assert_eq!((net.alerts(1, group), net.alerts(2, group)), (1, 1));
}
/// 1 is asked for a text of 0 that 2 missed, and only adds to the trouble. The line does not wait for
/// 1, and the text comes from 0 after it.
#[tokio::test]
async fn another_member_does_not_hold_up_the_line() {
    for trouble in ["no answer", "busy", "junk"] {
        let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let group = net.found(&[0, 1, 2, 3]).await;
        let key = net.text(0, group, 1, "from afar").await;
        net.pass(12_000, 1_000).await;
        let hash = net.newest_text(0, group).await;
        let junk = net.junk(group, 1..2).await;
        net.out_and_back(group).await;
        net.link(1, 2).await;
        net.settle().await;
        let (member, me) = (&net.core(1).account, &net.core(2).account);
        match trouble {
            "no answer" => me.group_test_slow(Duration::from_secs(600)).await,
            "busy" => member.group_test_plain(&GroupReply::Busy).await,
            _ => Ok(()),
        }
        .unwrap();
        net.give(group, (0, 1, 2), hash).await;
        net.reread(group, &[2]).await;
        for second in 0..40 {
            if trouble == "junk" {
                let copies = 2 + second * 10..12 + second * 10;
                net.broken(group, (3, 1, 2), junk, copies).await;
                net.reread(group, &[2]).await;
            }
            net.run(1).await;
            if second < 25 {
                assert_eq!(net.gaps(2, group).await, 0, "{trouble} {second}");
            }
        }
        assert_eq!(net.gaps(2, group).await, 1, "{trouble}");
        assert!(net.plain(2).await > 0, "{trouble}");
        me.group_test_slow(Duration::ZERO).await.unwrap();
        net.link(0, 2).await;
        net.until(async || {
            net.advance(1_000);
            net.alerts(2, group) > 0
        })
        .await;
        assert_eq!(net.texts(2, group).await, ["from afar"], "{trouble}");
        assert_eq!(net.lamport(2, key).await, net.lamport(0, key).await);
        assert_eq!(net.gaps(2, group).await, 1, "{trouble}");
        assert_eq!(net.alerts(2, group), 1, "{trouble}");
    }
}
/// 1 and 2 are of one person. Of the two groups in which 2 was out, the first one is full of junk.
#[tokio::test]
async fn missed_texts_of_two_groups_take_turns() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let mut groups = [net.found(&[0, 1, 2]).await, net.found(&[0, 1, 2]).await];
    groups.sort();
    for (group, junk) in groups.into_iter().zip([150, 0]) {
        let hash = net.write(0, group, "from afar").await;
        net.give(group, (0, 1, 1), hash).await;
        // No copies of that text: they would all be done with once it came.
        let other = net.write(0, group, "another").await;
        net.out_and_back(group).await;
        net.broken(group, (0, 1, 2), other, 1..1 + junk).await;
        net.reread(group, &[2]).await;
        let status = net.store(2).group_status(group).await.unwrap();
        assert!(status.missed > 0);
    }
    net.pass(12_000, 1_000).await;
    let account = &net.core(2).account;
    let slow = Duration::from_millis(50);
    account.group_test_slow(slow).await.unwrap();
    net.link(1, 2).await;
    net.until(async || !net.texts(2, groups[1]).await.is_empty())
        .await;
    let asked = net.plain(2).await;
    assert!(asked < 20, "{asked}");
}

/// One was missed on a branch that lost, two are of a later version.
#[tokio::test]
async fn others_are_asked_for_what_was_missed_and_not_for_what_cannot_be_read() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.store(0).group_seal_unknown(group).await.unwrap();
    net.store(0).group_seal_bytes(group).await.unwrap();
    net.commits(group, 1, &[], 7).await;
    net.commits(group, 0, &[], 12).await;
    net.write(0, group, "missed").await;
    net.commits(group, 0, &[], 1).await;
    net.link(0, 1).await;
    net.settle().await;
    net.pass(90_000, 5_000).await;
    net.together(group, 0, &[1]).await;
    net.all_show(group, &[0, 1], &["missed"]).await;
    assert_eq!(net.plain(1).await, 1);
}

// Going

#[tokio::test]
async fn leaving_cancels_waiting_texts() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let kept = net.text(1, group, 1, "sealed").await;
    net.pass(12_000, 1_000).await;
    let key = net.text(1, group, 2, "never").await;
    net.settle().await;
    let groups = net.core(1).account.groups();
    groups.leave(group).await.unwrap();
    assert_eq!(net.state_of(1, key).await, DeliveryState::Cancelled);
    assert_eq!(net.state_of(1, kept).await, DeliveryState::Queued);
    let late = groups.send_text(group, MessageId([3; 16]), "late".into());
    assert_eq!(late.await.unwrap_err().code, ErrorCode::NotAvailable);
    assert_eq!(net.sealed(1, group).await.0, 1);
    net.pass(12_000, 1_000).await;
    net.link(1, 2).await;
    net.pass(30_000, 1_000).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
    assert_eq!(net.state_of(1, key).await, DeliveryState::Cancelled);
    let texts = net.texts(2, group).await;
    assert!(!texts.contains(&"never".into()));
    let sent = net.frames(1, |f| match f {
        GroupFrame::Put { entries, .. } => entries.iter().any(|entry| entry[2] == APP),
        _ => false,
    });
    assert_eq!(sent.await, 0);
}

/// Everybody else is told of each way out by a Commit, or it takes 30 days. None of the texts waits
/// for ever.
#[tokio::test]
async fn no_text_waits_in_a_group_that_is_left() {
    // Removed, while a sealed and a written text are here.
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let sealed = net.text(1, group, 1, "sealed").await;
    net.pass(12_000, 1_000).await;
    let written = net.text(1, group, 2, "written").await;
    net.settle().await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(1).peer).await.unwrap();
    // The session that still tells it is one of its own, not the rest of an earlier one.
    net.pass(20_000, 1_000).await;
    net.link(1, 0).await;
    net.settle().await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
    for key in [sealed, written] {
        assert_eq!(net.state_of(1, key).await, DeliveryState::Cancelled);
    }
    net.all_show(group, &[0], &[]).await;

    // Alone.
    let group = net.found(&[0]).await;
    let key = net.text(0, group, 1, "to nobody").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(0, group).await.0, 1);
    net.core(0).account.groups().leave(group).await.unwrap();
    assert_eq!(net.phase(0, group).await, Some(GroupPhase::Left));
    assert_eq!(net.state_of(0, key).await, DeliveryState::Cancelled);
}

/// A text comes while the person leaves: not stored, not shown, not notified.
#[tokio::test]
async fn whoever_is_leaving_is_not_notified() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    for n in 0..2 {
        net.never_commit(n, true).await;
    }
    net.link(0, 1).await;
    net.settle().await;
    net.core(1).account.groups().leave(group).await.unwrap();
    net.settle().await;
    net.cut(0, 1).await;
    net.store(0).group_seal(group, "late").await.unwrap();
    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    net.all_show(group, &[1], &[]).await;
    assert_eq!(net.notices(1, group).len(), 0);
}

// Reading

/// The second person has two devices.
#[tokio::test]
async fn read_counts_people_not_devices() {
    let net = GroupNet::new(&[&[0, 1], &[2, 3], &[4]]).await;
    let group = net.found(&[0, 1, 2, 3, 4]).await;
    for n in 0..5 {
        net.share_read(n, true).await;
    }
    net.link_all().await;
    net.settle().await;
    let key = net.text(0, group, 1, "hi").await;
    net.settle().await;
    let lamport = net.lamport(0, key).await;
    net.read(2, group, lamport).await;
    net.settle().await;
    assert_eq!(net.read_by(0, key).await, 1);
    // What is read on one device is read on the person's others, and gone from the notification.
    let look = net.store(3).group_look(group).await.unwrap();
    assert_eq!(look.unread, 0);
    let last = net.notices(3, group).pop().unwrap();
    assert_eq!((last.new_messages, last.unread, last.preview), (0, 0, None));
    for n in [3, 0, 1] {
        net.read(n, group, lamport).await;
        net.pass(6_000, 1_000).await;
    }
    for n in 0..5 {
        assert_eq!(net.read_by(n, key).await, 1, "{n}");
    }
    assert_eq!(net.sealed(3, group).await.1, 0, "the others know it");
    net.read(4, group, lamport).await;
    net.settle().await;
    for n in 0..5 {
        assert_eq!(net.read_by(n, key).await, 2, "{n}");
    }
}

/// The person of 1 and 2 reads a text on 1, and 2 hears of that before it gets the text. A text that
/// 3 wrote long before is new to both.
#[tokio::test]
async fn what_was_read_on_another_device_comes_in_read() {
    let net = GroupNet::new(&[&[0], &[1, 2], &[3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.share_read(1, true).await;
    net.text(3, group, 9, "late").await;
    net.pass(12_000, 1_000).await;
    net.link(0, 1).await;
    net.link(0, 2).await;
    net.settle().await;
    for id in 1..=3 {
        net.text(0, group, id, "seen by both").await;
        net.settle().await;
    }
    net.read(2, group, net.newest_lamport(2, group).await).await;
    net.cut(0, 2).await;
    let key = net.text(0, group, 4, "read there").await;
    net.settle().await;
    let text = net.newest_text(0, group).await;
    net.read(1, group, net.lamport(1, key).await).await;
    net.settle().await;
    let read = net.newest_read(1, group).await;
    let before = net.alerts(2, group);
    net.give(group, (1, 1, 2), read).await;
    net.give(group, (0, 0, 2), text).await;
    net.reread(group, &[2]).await;
    net.settle().await;
    let look = net.store(2).group_look(group).await.unwrap();
    assert_eq!((look.unread, net.alerts(2, group)), (0, before));
    assert_eq!(net.texts(2, group).await.last().unwrap(), "read there");

    net.link(2, 3).await;
    net.settle().await;
    let look = net.store(2).group_look(group).await.unwrap();
    assert_eq!((look.unread, net.alerts(2, group)), (1, before + 1));
}
/// The same with a text that has a lower lamport than what was there before 2 came in: 3 has an app that
/// does not know the place of the last text (M9 10.3).
#[tokio::test]
async fn a_low_text_that_was_read_on_another_device_comes_in_read() {
    let net = GroupNet::new(&[&[0], &[1, 2], &[3]]).await;
    let group = net.found(&[0, 1]).await;
    net.share_read(1, true).await;
    net.link(0, 1).await;
    for id in 1..=5 {
        net.text(0, group, id, "past").await;
        net.settle().await;
    }
    net.admit(group, 0, &[2, 3]).await;
    net.reread(group, &[0, 1, 2, 3]).await;
    net.older_app(3, group).await;
    net.settle().await;
    net.link(0, 3).await;
    let key = net.text(3, group, 1, "hello").await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.texts(1, group).await[0], "hello");
    let text = net.newest_text(3, group).await;
    net.read(1, group, net.newest_lamport(1, group).await).await;
    net.settle().await;
    let read = net.newest_read(1, group).await;
    net.give(group, (1, 1, 2), read).await;
    net.give(group, (3, 3, 2), text).await;
    net.reread(group, &[2]).await;
    net.settle().await;
    assert!(net.lamport(2, key).await < 6);
    let look = net.store(2).group_look(group).await.unwrap();
    assert_eq!((look.unread, net.alerts(2, group)), (0, 0));
}
/// 2 is a new device of the person of 1, who reads on 1 what was written before 2 was linked. 3, who came
/// before that or after it, has seen none of those texts and has an app that does not know the place of the
/// last one, so its first one has a lower lamport than they.
/// 2 meets the others after the read, or before it and has no new session after that.
#[tokio::test]
async fn a_first_text_after_a_read_on_another_device_is_new() {
    for (before, met) in [(true, false), (false, false), (true, true)] {
        let net = GroupNet::new(&[&[0], &[1, 2], &[3]]).await;
        let group = net.found(&[0, 1]).await;
        net.share_read(1, true).await;
        net.link(0, 1).await;
        net.settle().await;
        for id in 1..=5 {
            net.text(0, group, id, "past").await;
            net.settle().await;
        }
        net.admit(group, 0, if before { &[2, 3] } else { &[2] })
            .await;
        net.reread(group, &[0, 1, 2, 3][..if before { 4 } else { 3 }])
            .await;
        net.link(1, 2).await;
        if met {
            net.link(0, 2).await;
            net.link(0, 3).await;
        }
        net.settle().await;
        net.read(1, group, net.newest_lamport(1, group).await).await;
        net.settle().await;
        net.newest_read(1, group).await;
        if !met {
            net.cut(1, 2).await;
        }
        if !before {
            net.admit(group, 0, &[3]).await;
            net.reread(group, &[0, 3]).await;
        }
        if !met {
            net.link(0, 2).await;
            net.link(0, 3).await;
        }
        net.settle().await;
        net.older_app(3, group).await;
        let first = net.text(3, group, 1, "hello").await;
        net.settle().await;
        net.pass(12_000, 1_000).await;
        assert!(net.lamport(2, first).await < 6, "{before} {met}");
        assert_eq!(net.texts(2, group).await, ["hello"], "{before} {met}");
        let look = net.store(2).group_look(group).await.unwrap();
        let new = (look.unread, net.alerts(2, group));
        assert_eq!(new, (1, 1), "{before} {met}");
    }
}
impl GroupNet {
    async fn newest_lamport(&self, n: usize, group: GroupId) -> u64 {
        let shown = page(self.core(n), group).await.into_iter();
        shown.map(|message| message.lamport).max().unwrap()
    }
    async fn newest_read(&self, n: usize, group: GroupId) -> EntryHash {
        let look = self.store(n).group_look(group).await.unwrap();
        look.newest_read.unwrap()
    }
}

/// 1 shares it and 2 does not.
#[tokio::test]
async fn reads_go_at_most_every_5_s_and_only_when_shared() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.share_read(1, true).await;
    net.share_read(2, false).await;
    net.link_all().await;
    net.settle().await;
    let mut keys = Vec::new();
    for id in 1..=4 {
        let key = net.text(0, group, id, &format!("text {id}")).await;
        net.settle().await;
        for n in [1, 2] {
            net.read(n, group, net.lamport(n, key).await).await;
        }
        net.settle().await;
        keys.push(key);
    }
    // The first one went at once, and the last one goes when it may.
    assert_eq!(net.sealed(1, group).await.1, 1);
    assert_eq!(net.read_by(0, keys[0]).await, 1);
    assert_eq!(net.read_by(0, keys[3]).await, 0);
    net.pass(4_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.1, 1);
    net.pass(20_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.1, 2);
    for n in 0..3 {
        assert_eq!(net.read_by(n, keys[3]).await, 1, "{n}");
        assert_eq!(net.sealed(n, group).await.1, [0, 2, 0][n], "{n}");
    }
    let look = net.store(2).group_look(group).await.unwrap();
    assert_eq!(look.unread, 0, "but it is read there");
    // What was read before the person began to share it stays untold.
    net.share_read(2, true).await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(2, group).await.1, 0);
}

/// Nor does a position that waits go out once the person shares it no more.
#[tokio::test]
async fn a_read_that_waits_is_not_told_after_sharing_ends() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.share_read(1, true).await;
    net.link(0, 1).await;
    net.settle().await;
    let mut last = 0;
    for id in 1..=2 {
        let key = net.text(0, group, id, "hi").await;
        net.settle().await;
        last = net.lamport(1, key).await;
        net.read(1, group, last).await;
        net.settle().await;
    }
    net.share_read(1, false).await;
    net.pass(12_000, 1_000).await;
    net.share_read(1, true).await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.1, 1);
    net.read(1, group, last).await;
    net.pass(12_000, 1_000).await;
    assert_eq!(net.sealed(1, group).await.1, 2);
}

/// The 5 s count on while the app is closed.
#[tokio::test]
async fn a_phone_that_is_open_for_8_s_tells_what_it_read() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.share_read(1, true).await;
    net.link(0, 1).await;
    net.settle().await;
    let mut key = None;
    for id in 1..=2 {
        let text = net.text(0, group, id, "hi").await;
        net.settle().await;
        net.read(1, group, net.lamport(1, text).await).await;
        net.settle().await;
        key = Some(text);
    }
    net.stop(1).await;
    net.advance(4_000);
    net.open(1).await;
    net.link(0, 1).await;
    net.pass(3_000, 1_000).await;
    assert_eq!(net.read_by(0, key.unwrap()).await, 1);
}

/// 1 cannot open the position, which was sealed while it was out. Nothing is missing.
#[tokio::test]
async fn a_missed_read_leaves_no_gap() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.commits(group, 1, &[], 7).await;
    net.commits(group, 0, &[2], 12).await;
    net.store(0).group_seal_read(group, 1).await.unwrap();
    net.commits(group, 0, &[2], 1).await;
    net.link_all().await;
    net.settle().await;
    net.pass(120_000, 5_000).await;
    net.together(group, 0, &[1, 2]).await;
    for n in 0..3 {
        assert_eq!(net.gaps(n, group).await, 0, "{n}");
        assert_eq!(net.plain(n).await, 0, "{n}");
    }
}

/// 2 is out, and 1 says a number that no text has.
#[tokio::test]
async fn only_a_member_says_what_it_read_and_no_number_breaks_anything() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.settle().await;
    let key = net.text(0, group, 1, "hi").await;
    net.settle().await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    net.pass(5_000, 1_000).await;
    let lamport = net.lamport(0, key).await;
    let read = net.store(2).group_seal_read(group, lamport).await.unwrap();
    let bodies = net.store(2).group_bodies(group, net.id(0), &[read]).await;
    let store = net.store(0);
    let taken = store
        .group_take(group, net.id(1), &bodies.unwrap()[0], WALL)
        .await;
    assert!(taken.unwrap().fresh);
    net.reread(group, &[0]).await;
    assert_eq!(net.read_by(0, key).await, 0);

    let read = net
        .store(1)
        .group_seal_read(group, i64::MAX as u64)
        .await
        .unwrap();
    net.spread(1, group, &[read]).await;
    net.settle().await;
    assert_eq!(net.read_by(0, key).await, 1);
    net.read(1, group, u64::MAX).await;
    net.text(1, group, 2, "still here").await;
    net.settle().await;
    net.all_show(group, &[0, 1], &["hi", "still here"]).await;
}

// Notifying

/// 1 has the founder as a contact with a name, and 2 as one without.
#[tokio::test]
async fn a_notification_names_the_group_and_the_sender() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    link(net.core(0), net.core(1)).await;
    befriend(net.core(1), net.core(0)).await;
    let contacts = net.core(1).account.contacts().await.unwrap();
    let alias = contacts[0].alias.clone();
    assert!(!alias.is_empty() && alias != "founder");
    let founder = net.id(0).peer;
    net.core(2).account.contact_test_add(founder).await.unwrap();
    net.link_all().await;
    net.settle().await;
    net.text(0, group, 1, "9 am?").await;
    net.settle().await;
    for (n, name) in [(1, alias.as_str()), (2, "founder")] {
        let notices = net.notices(n, group);
        let [item] = &notices[..] else {
            panic!("{n}: {notices:?}")
        };
        assert_eq!((item.title.as_str(), item.peer), ("hiking", None), "{n}");
        assert_eq!(
            item.preview,
            Some(format!("\u{2068}{name}\u{2069}: 9 am?")),
            "{n}"
        );
        assert_eq!((item.new_messages, item.unread), (1, 1), "{n}");
        assert!(!format!("{item:?}").contains("hiking"));
    }
    net.text(1, group, 2, "or 10?").await;
    net.settle().await;
    let last = net.notices(2, group).pop().unwrap();
    let other = net.name_in(2, group, 1).await;
    assert_eq!(
        last.preview,
        Some(format!("\u{2068}{other}\u{2069}: or 10? 외 1개"))
    );
    assert_eq!((last.new_messages, last.unread), (1, 2));
}
impl GroupNet {
    async fn name_in(&self, n: usize, group: GroupId, person: usize) -> String {
        let of = self.id(person).peer;
        let members = self.members(n, group).await.into_iter();
        members.filter(|m| m.0 == of).map(|m| m.1).next().unwrap()
    }
}

/// What came while the app was off is one notification, and each text is in it once.
#[tokio::test]
async fn texts_that_came_together_are_notified_together() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    for id in 0..30 {
        net.write(0, group, &format!("text {id}")).await;
    }
    net.reread(group, &[0]).await;
    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await.len(), 30);
    let notices = net.notices(1, group);
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!((notices[0].new_messages, notices[0].unread), (30, 30));
}

/// The app ends after it stored a text and before it notified it.
#[tokio::test]
async fn a_text_stored_before_a_crash_is_notified_after_it() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let hash = net.write(0, group, "hi").await;
    let bodies = net.store(0).group_bodies(group, net.id(1), &[hash]).await;
    let store = net.store(1);
    let taken = store
        .group_take(group, net.id(0), &bodies.unwrap()[0], WALL)
        .await;
    assert_eq!(taken.unwrap().stored.len(), 1);
    net.stop(1).await;
    net.open(1).await;
    net.settle().await;
    net.pass(20_000, 1_000).await;
    assert_eq!(net.alerts(1, group), 1);
    net.stop(1).await;
    net.open(1).await;
    net.settle().await;
    net.pass(20_000, 1_000).await;
    assert_eq!(net.alerts(1, group), 0, "a new core has its own list");
}

/// The app of the writer, or that of the reader, ends at any write of any step.
#[tokio::test]
async fn a_text_comes_once_whichever_write_fails() {
    for n in 0..2 {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        let group = net.found(&[0, 1]).await;
        net.link(0, 1).await;
        net.settle().await;
        let (mut all, mut failed) = (Vec::new(), true);
        while failed {
            let writes = all.len() as u32;
            let (id, body) = (MessageId([writes as u8 + 1; 16]), format!("text {writes}"));
            let before = net.alerts(1, group);
            net.store(n).group_fail_in(Some(writes)).await.unwrap();
            let groups = net.core(0).account.groups();
            let sent = groups.send_text(group, id, body.clone()).await.is_ok();
            let mut quiet = 0;
            while quiet < 4 {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let mut idle = true;
                for core in net.on() {
                    // One whose storage failed does nothing any more.
                    idle &= core.account.group_test_idle().await.unwrap_or(true);
                }
                quiet = if idle { quiet + 1 } else { 0 };
            }
            let left = net.store(n).group_fail_in(None).await.ok().flatten();
            failed = left.is_none();
            let mut alerts = net.alerts(1, group) - before;
            let again = if n == 1 { 0 } else { before + alerts };
            net.stop(n).await;
            net.open(n).await;
            if !sent {
                let groups = net.core(0).account.groups();
                groups.send_text(group, id, body.clone()).await.unwrap();
            }
            net.link(0, 1).await;
            net.settle().await;
            net.pass(6_000, 1_000).await;
            alerts += net.alerts(1, group) - again;
            assert_eq!(alerts, 1, "{n} {writes}");
            all.push(body);
        }
        assert!(all.len() > 5, "{}", all.len());
        let all: Vec<_> = all.iter().map(String::as_str).collect();
        net.all_show(group, &[0, 1], &all).await;
        assert_eq!(net.sealed(0, group).await.0, all.len());
    }
}

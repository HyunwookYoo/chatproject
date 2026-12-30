#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A person leaves a group, or gives up before getting in, and the founder takes people out and
//! renames the group (M9 design 5 and 8.5). Everything goes through the public API.
include!("support/group_people.rs");

/// `group_entry.kind`.
const APP: u8 = 2;
const COMMIT: u8 = 3;
const WELCOME: u8 = 4;

impl GroupNet {
    /// Devices of these people, in the order of their numbers. The first person founded a group and
    /// invited the others. All are in.
    async fn team(people: &[&[usize]]) -> (Self, GroupId) {
        let net = Self::new(people).await;
        for own in people {
            for n in &own[1..] {
                net.link(own[0], *n).await;
            }
        }
        for own in &people[1..] {
            net.meet(0, own[0]).await;
            // So that a 1:1 message comes to every device, whichever it is sent to.
            net.direct(0, own[0]).await;
        }
        let guests: Vec<_> = people[1..].iter().map(|own| own[0]).collect();
        let group = net.create(0, &guests).await;
        for n in guests {
            let key = net.invite_at(n, 0).await;
            net.accept(n, key).await;
        }
        let all: Vec<_> = people.concat();
        net.settled_in(group, &all).await;
        (net, group)
    }
    /// All are in, and on one branch: whoever leaves while it is on a lost one hears of no Commit
    /// that takes it out.
    async fn settled_in(&self, group: GroupId, cores: &[usize]) {
        self.all_in(group, cores).await;
        self.pass_until(async || {
            let mut tips = Vec::new();
            for n in cores {
                let status = self.store(*n).group_status(group).await.unwrap();
                tips.push(status.tip.commits.last().copied());
            }
            tips.iter().all(|tip| *tip == tips[0])
        })
        .await;
        self.settle_after(500).await;
    }
    async fn text(&self, n: usize, group: GroupId, id: u8, body: &str) -> MessageKey {
        let groups = self.core(n).account.groups();
        let view = groups.send_text(group, MessageId([id; 16]), body.into());
        view.await.unwrap().key
    }
    async fn share_read(&self, n: usize) {
        let account = &self.core(n).account;
        let mut settings = account.queue_state().await.unwrap().services;
        settings.share_read = true;
        account.set_service_settings(settings).await.unwrap();
    }
    /// `n` says that it has read all that will ever come.
    async fn claim_all(&self, n: usize, group: GroupId) {
        let read = self.store(n).group_seal_read(group, i64::MAX as u64).await;
        self.spread(n, group, &[read.unwrap()]).await;
        self.settle_after(500).await;
    }
    async fn read_by(&self, n: usize, key: MessageKey) -> u32 {
        message(self.core(n), key).await.unwrap().read_by
    }
    /// The person of these devices is taken out, and comes in again.
    async fn out_and_back(&self, group: GroupId, devices: &[usize]) {
        self.remove(0, group, devices[0]).await;
        self.all_at(group, GroupPhase::Left, devices).await;
        self.settle_after(500).await;
        self.back(group, devices).await;
    }
    async fn back(&self, group: GroupId, devices: &[usize]) {
        let key = self.invited_again(0, group, devices[0]).await;
        self.accept(devices[0], key).await;
        self.all_in(group, devices).await;
        self.settle_after(500).await;
    }
    async fn leave(&self, n: usize, group: GroupId) {
        self.core(n).account.groups().leave(group).await.unwrap();
    }
    /// The person left this many days ago on this device, which was off ever since and is so still.
    async fn left_long_ago(&mut self, n: usize, group: GroupId, days: i64) {
        self.clocks(&[n], -days * 86_400);
        self.leave(n, group).await;
        self.stop(n).await;
    }
    async fn remove(&self, n: usize, group: GroupId, whom: usize) {
        let groups = self.core(n).account.groups();
        groups.remove(group, self.id(whom).peer).await.unwrap();
    }
    async fn invite(&self, n: usize, group: GroupId, whom: usize) {
        let groups = self.core(n).account.groups();
        groups
            .invite(group, vec![self.id(whom).peer])
            .await
            .unwrap();
    }
    /// `by` invites the person of `n` once more. The new invite.
    async fn invited_again(&self, by: usize, group: GroupId, n: usize) -> MessageKey {
        let before = self.invites(n, by).await;
        self.invite(by, group, n).await;
        let mut new = None;
        self.pass_until(async || {
            let now = self.invites(n, by).await;
            new = now.into_iter().find(|key| !before.contains(key));
            new.is_some()
        })
        .await;
        new.unwrap()
    }
    async fn all_at(&self, group: GroupId, phase: GroupPhase, cores: &[usize]) {
        self.pass_until(async || {
            let mut all = true;
            for n in cores {
                all &= self.phase(*n, group).await == Some(phase);
            }
            all
        })
        .await;
    }
    async fn look(&self, n: usize, group: GroupId) -> chat_core::storage_fixture::GroupLook {
        self.store(n).group_look(group).await.unwrap()
    }
    /// Whether the list of conversations shows it.
    async fn is_listed(&self, n: usize, id: ConversationId) -> bool {
        let messages = self.core(n).account.messages();
        let page = messages.list_conversations(None, 50).await.unwrap();
        page.items.iter().any(|shown| shown.id == id)
    }
    /// Another own device's word about these changes of its person. Whether it was taken.
    async fn names(&self, by: usize, to: usize, group: GroupId, what: &[(u8, &TestChange)]) {
        let mine = what.iter().map(|(phase, change)| MyGroup {
            group,
            phase: *phase,
            accept: change_bytes(change),
        });
        let frame = GroupFrame::MyGroups(mine.collect()).encode();
        let account = &self.core(by).account;
        let reply = account.group_test_exchange(self.id(to), frame.to_vec());
        let (_, inner) = opened(&reply.await.unwrap());
        assert!(GroupReply::decode(&inner).unwrap() == GroupReply::Ok);
    }
    /// How often this device said that a conversation changed.
    fn events(&self, n: usize, id: ConversationId) -> usize {
        let events = self.core(n).events.0.lock().unwrap();
        let of = |event: &&CoreEvent| matches!(event, CoreEvent::MessagesChanged { conversation, .. } if *conversation == id);
        events.iter().filter(of).count()
    }
    /// The facts of `n` that `to` may have.
    async fn facts(&self, n: usize, group: GroupId, to: usize) -> Vec<EntryHash> {
        let store = self.store(n);
        store.group_facts(group, self.id(to)).await.unwrap()
    }
    /// Lets this many days go by for these devices, one look a day. Their clocks show the last one.
    async fn days(&self, cores: &[usize], day: i64) {
        self.clocks(cores, day * 86_400);
        self.advance(DAY);
        self.settle_after(1_000).await;
    }
}

#[tokio::test]
async fn leaving_is_read_only_at_once_on_all_my_devices() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
    net.link(0, 2).await;
    net.say(0, group, "early").await;
    net.settle().await;
    net.never_commit(0, true).await;

    net.leave(1, group).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    // Once more changes nothing.
    net.leave(1, group).await;
    net.all_at(group, GroupPhase::Leaving, &[2]).await;
    net.settle_after(500).await;
    let own = [1, 2];
    let mut before = Vec::new();
    for n in own {
        let look = net.look(n, group).await;
        assert_eq!(net.texts(n, group).await, ["early"]);
        before.push((look, net.events(n, group)));
    }
    net.say(0, group, "late").await;
    net.settle().await;
    for (n, (before, told)) in own.into_iter().zip(before) {
        let now = net.look(n, group).await;
        let came = |look: &chat_core::storage_fixture::GroupLook| {
            look.entries.iter().filter(|entry| entry.1 == APP).count()
        };
        // It is among the entries, which this device may pass on.
        assert_eq!(came(&now), came(&before) + 1);
        assert_eq!((now.messages, now.unread), (before.messages, before.unread));
        assert_eq!(net.events(n, group), told, "nothing to notify of");
        // What it takes to be heard and to hear of the Commit stays.
        assert!(!now.states.is_empty() && now.cards == before.cards);
        let groups = net.core(n).account.groups();
        let more = groups.invite(group, vec![net.id(0).peer]).await;
        assert_eq!(more.unwrap_err().code, ErrorCode::NotAvailable);
    }

    net.never_commit(0, false).await;
    net.all_at(group, GroupPhase::Left, &own).await;
    for n in own {
        assert_eq!(net.texts(n, group).await, ["early"]);
        let view = net.view(n, group).await.unwrap();
        assert_eq!((view.title.as_str(), view.members.len()), ("hiking", 0));
        assert!(net.is_listed(n, group).await);
    }
    assert_eq!(net.members(0, group).await.len(), 1);
}

#[tokio::test]
async fn a_leave_goes_out_after_a_restart() {
    let (mut net, group) = GroupNet::team(&[&[0], &[1]]).await;
    net.stop(0).await;
    net.leave(1, group).await;
    net.stop(1).await;
    net.start(0).await;
    net.start(1).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    assert_eq!(net.members(0, group).await.len(), 2);
    net.link(0, 1).await;
    net.all_at(group, GroupPhase::Left, &[1]).await;
    assert_eq!(net.members(0, group).await.len(), 1);
    assert_eq!(net.leaves(0, group).await, BTreeSet::from([net.id(0)]));
}

#[tokio::test]
async fn left_devices_delete_states_cards_and_entries() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2], &[3]]).await;
    net.say(0, group, "kept").await;
    net.settle().await;
    let mut keys = Vec::new();
    for n in [1, 2] {
        keys.push(net.store(n).group_keys(group).await.unwrap());
    }
    net.leave(1, group).await;
    net.all_at(group, GroupPhase::Left, &[1, 2]).await;
    for (n, before) in [1, 2].into_iter().zip(keys) {
        let look = net.look(n, group).await;
        assert!(look.entries.is_empty() && look.states.is_empty() && look.cursors.is_empty());
        assert_eq!((look.cards, look.joins, look.direct), (0, 0, 0));
        // It still knows which of its stays are over, and nothing of anybody else.
        assert_eq!(look.changes, 1);
        assert_eq!(net.texts(n, group).await, ["kept"]);
        // Nothing of them, as in a group that never was.
        let none = net.store(n).group_keys(ConversationId([9; 32])).await;
        assert_eq!(net.store(n).group_keys(group).await, none);
        assert_ne!(none, Ok(before));
        assert!(net.store(n).group_list().await.unwrap().is_empty());
    }
    // The others go on.
    net.say(3, group, "without them").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(0, group).await, ["kept", "without them"]);
}

#[tokio::test]
async fn leaving_unheard_ends_after_30_days() {
    // The clock may have been ahead by much when the person left, and set right since.
    for ahead in [0, 400] {
        let (mut net, group) = GroupNet::team(&[&[0], &[1]]).await;
        net.say(0, group, "kept").await;
        net.settle().await;
        net.stop(0).await;
        net.clocks(&[1], ahead * 86_400);
        net.leave(1, group).await;
        net.days(&[1], 0).await;
        net.days(&[1], 29).await;
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
        net.days(&[1], 31).await;
        net.go_on(60).await;
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
        let look = net.look(1, group).await;
        assert!(look.entries.is_empty() && look.states.is_empty());
        assert_eq!(net.texts(1, group).await, ["kept"]);
    }
}

/// It was off for all of the 30 days, and nobody has heard of the leave yet. Whoever comes in the
/// first minute does.
#[tokio::test]
async fn a_leave_of_long_ago_has_a_minute_to_be_heard() {
    for linked in [true, false] {
        let (mut net, group) = GroupNet::team(&[&[0], &[1]]).await;
        net.stop(0).await;
        net.left_long_ago(1, group, 31).await;
        net.start(1).await;
        net.start(0).await;
        for _ in 0..55 {
            net.advance(1_000);
            net.settle().await;
        }
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
        if linked {
            net.link(0, 1).await;
        }
        net.go_on(20).await;
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
        let left = if linked { 1 } else { 2 };
        assert_eq!(net.members(0, group).await.len(), left);
    }
}

/// A phone that is never open for a minute would keep the group's keys for good.
#[tokio::test]
async fn a_leave_of_60_days_ago_waits_for_no_minute() {
    for (days, phase) in [(59, GroupPhase::Leaving), (61, GroupPhase::Left)] {
        let (mut net, group) = GroupNet::team(&[&[0], &[1]]).await;
        net.stop(0).await;
        net.left_long_ago(1, group, days).await;
        net.start(1).await;
        net.go_on(8).await;
        assert_eq!(net.phase(1, group).await, Some(phase));
        let look = net.look(1, group).await;
        assert_eq!(look.states.is_empty(), phase == GroupPhase::Left);
    }
}

/// The text was sealed before, so others could still have got it from this device until now.
#[tokio::test]
async fn a_text_is_cancelled_when_the_wait_ends() {
    for days in [31, 61] {
        let (mut net, group) = GroupNet::team(&[&[0], &[1]]).await;
        net.stop(0).await;
        let key = net.text(1, group, 1, "nobody has it").await;
        net.go_on(12).await;
        net.left_long_ago(1, group, days).await;
        net.start(1).await;
        if days < 60 {
            assert_eq!(delivery(net.core(1), key).await, DeliveryState::Queued);
        }
        net.go_on(if days < 60 { 65 } else { 8 }).await;
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
        let state = delivery(net.core(1), key).await;
        assert_eq!(state, DeliveryState::Cancelled, "{days}");
    }
}

/// The person leaves on 1, and 2 has a text that was not sealed yet.
#[tokio::test]
async fn a_text_is_cancelled_when_the_person_leaves_on_another_device() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
    net.cut(0, 1).await;
    if net.linked(0, 2).await {
        net.cut(0, 2).await;
    }
    net.cut(1, 2).await;
    let key = net.text(2, group, 1, "too late").await;
    net.settle().await;
    net.leave(1, group).await;
    assert_eq!(delivery(net.core(2), key).await, DeliveryState::Queued);
    net.link(1, 2).await;
    net.settle().await;
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Leaving));
    let state = delivery(net.core(2), key).await;
    assert_eq!(state, DeliveryState::Cancelled);
    net.link(0, 2).await;
    net.all_at(group, GroupPhase::Left, &[2]).await;
    let texts = net.store(0).group_look(group).await.unwrap().messages;
    assert!(texts.iter().all(|message| message.0 != 1));
}

/// 2 says that it has read all that will ever come, and goes. Nothing from after that counts it, also
/// not when it is back.
#[tokio::test]
async fn nobody_reads_while_out() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
    let counts = async |keys: &[MessageKey]| {
        let mut counts = Vec::new();
        for n in [0, 1] {
            for key in keys {
                counts.push(message(net.core(n), *key).await.unwrap().read_by);
            }
        }
        counts
    };
    net.share_read(2).await;
    let before = net.text(0, group, 1, "before").await;
    net.settle_after(500).await;
    net.claim_all(2, group).await;
    assert_eq!(counts(&[before]).await, [1, 1]);

    net.remove(0, group, 2).await;
    net.all_at(group, GroupPhase::Left, &[2]).await;
    net.settle_after(500).await;
    let meanwhile = net.text(0, group, 2, "meanwhile").await;
    net.settle_after(500).await;
    assert_eq!(counts(&[before, meanwhile]).await, [1, 0, 1, 0]);

    net.back(group, &[2]).await;
    let after = net.text(0, group, 3, "after").await;
    net.settle_after(500).await;
    let all = [before, meanwhile, after];
    assert_eq!(counts(&all).await, [1, 0, 0, 1, 0, 0]);
    let lamport = message(net.core(2), after).await.unwrap().lamport;
    net.core(2)
        .account
        .groups()
        .mark_read(group, lamport)
        .await
        .unwrap();
    net.settle_after(1_000).await;
    assert_eq!(counts(&all).await, [1, 0, 1, 1, 0, 1]);
}

/// The person of 1 and 2 has not read the text, and neither device may say so.
#[tokio::test]
async fn coming_back_reads_nothing() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
    for n in [1, 2] {
        net.share_read(n).await;
    }
    let key = net.text(0, group, 1, "not seen yet").await;
    net.settle_after(500).await;
    let unread = async || {
        (
            net.look(1, group).await.unread,
            net.look(2, group).await.unread,
        )
    };
    assert_eq!(unread().await, (1, 1));
    net.out_and_back(group, &[1, 2]).await;
    net.go_on(12).await;
    assert_eq!(unread().await, (1, 1));
    assert_eq!(net.read_by(0, key).await, 0);
}

/// 1 was out in between, so it has not heard when 2 went.
#[tokio::test]
async fn nobody_reads_twice() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
    net.share_read(2).await;
    let first = net.text(0, group, 1, "first").await;
    net.settle_after(500).await;
    net.out_and_back(group, &[2]).await;
    net.claim_all(2, group).await;
    net.out_and_back(group, &[1]).await;
    let new = net.text(0, group, 2, "new").await;
    net.settle_after(500).await;
    assert!(net.read_by(1, new).await <= 1);
    let lamport = message(net.core(2), new).await.unwrap().lamport;
    let groups = net.core(2).account.groups();
    groups.mark_read(group, lamport).await.unwrap();
    net.settle_after(1_000).await;
    assert_eq!(
        (net.read_by(0, new).await, net.read_by(1, new).await),
        (1, 1)
    );

    // It does not hear at all that 2 goes, and finds it gone.
    net.remove(0, group, 1).await;
    net.all_at(group, GroupPhase::Left, &[1]).await;
    net.remove(0, group, 2).await;
    net.all_at(group, GroupPhase::Left, &[2]).await;
    net.back(group, &[1]).await;
    let last = net.text(0, group, 3, "last").await;
    net.settle_after(500).await;
    assert_eq!(
        (net.read_by(0, last).await, net.read_by(1, last).await),
        (0, 0)
    );
    assert_eq!(net.read_by(1, first).await, 0);
}

/// The clock is far ahead for one look, and right again after that.
#[tokio::test]
async fn a_clock_that_jumps_does_not_end_a_leave() {
    let (mut net, group) = GroupNet::team(&[&[0], &[1]]).await;
    net.stop(0).await;
    net.leave(1, group).await;
    net.go_on(5).await;
    for _ in 0..2 {
        let before = net.look(1, group).await;
        net.days(&[1], 31).await;
        net.clocks(&[1], 0);
        net.go_on(70).await;
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
        assert_eq!(net.look(1, group).await, before);
    }
}

#[tokio::test]
async fn the_last_member_leaves_at_once() {
    let net = GroupNet::new(&[&[0, 1]]).await;
    net.link(0, 1).await;
    let group = net.create(0, &[]).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    net.leave(0, group).await;
    assert_eq!(net.phase(0, group).await, Some(GroupPhase::Left));
    net.all_at(group, GroupPhase::Left, &[1]).await;
    for n in [0, 1] {
        let look = net.look(n, group).await;
        assert!(look.entries.is_empty() && look.states.is_empty());
    }
    // One goes, and then the other is alone.
    let (net, group) = GroupNet::team(&[&[0], &[1]]).await;
    net.leave(0, group).await;
    net.pass_until(async || net.members(1, group).await.len() == 1)
        .await;
    net.leave(1, group).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
}

/// An own device that is done with the group knew nobody else in it. That says nothing of the group,
/// so the one that knows a guest goes on telling it.
#[tokio::test]
async fn an_own_device_that_was_alone_does_not_end_it_for_the_other() {
    let mut net = GroupNet::new(&[&[0, 1], &[2]]).await;
    net.link(0, 1).await;
    net.meet(1, 2).await;
    let group = net.create(1, &[]).await;
    net.settled_in(group, &[0, 1]).await;
    net.stop(0).await;
    net.invite(1, group, 2).await;
    let key = net.invite_at(2, 1).await;
    net.accept(2, key).await;
    net.settled_in(group, &[1, 2]).await;
    net.stop(1).await;
    net.start(0).await;
    net.leave(0, group).await;
    assert_eq!(net.phase(0, group).await, Some(GroupPhase::Left));

    net.start(1).await;
    net.link(0, 1).await;
    net.all_at(group, GroupPhase::Leaving, &[1]).await;
    net.settle_after(500).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    net.link(1, 2).await;
    net.pass_until(async || net.members(2, group).await.len() == 1)
        .await;
    net.all_at(group, GroupPhase::Left, &[1]).await;
    assert_eq!(net.leaves(2, group).await, BTreeSet::from([net.id(2)]));
}

/// The first device is done because its 30 days went by, not because anybody heard of it.
#[tokio::test]
async fn an_own_device_that_gave_up_does_not_end_it_for_the_other() {
    let (mut net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
    net.stop(0).await;
    net.stop(2).await;
    net.left_long_ago(1, group, 31).await;
    net.start(1).await;
    net.go_on(65).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
    net.start(2).await;
    net.link(1, 2).await;
    net.all_at(group, GroupPhase::Leaving, &[2]).await;
    net.settle_after(500).await;
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Leaving));
    net.start(0).await;
    net.link(0, 2).await;
    net.all_at(group, GroupPhase::Left, &[2]).await;
    assert_eq!(net.members(0, group).await.len(), 1);
}

/// A device that never got in has nobody to tell, and is done when another own one is. A word about
/// the first time in the group says nothing of the second one.
#[tokio::test]
async fn an_old_word_does_not_end_a_later_leave() {
    let net = GroupNet::new(&[&[0, 1]]).await;
    // It passes these words on and has none of its own, which would be true and end the leave.
    net.core(0).account.group_test_m8_peer(true).await.unwrap();
    net.link(0, 1).await;
    let (me, inviter) = (net.person(0), TestPerson::new(9));
    let group = ConversationId([7; 32]);
    let [first, second] = [1, 2].map(|days| {
        let invite = inviter.invite_until(group, me.peer(), WALL + days * DAY);
        let accept = me.take_up(group, "me", &invite);
        (accept, me.leave(group, &[StayId(invite.id.0)]))
    });
    net.names(0, 1, group, &[(0, &first.0), (1, &first.1)])
        .await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    net.names(0, 1, group, &[(0, &second.0)]).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Joining));
    net.names(0, 1, group, &[(1, &second.1)]).await;
    net.names(0, 1, group, &[(2, &first.1)]).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));

    // With one time only, its end is the end.
    let group = ConversationId([8; 32]);
    let invite = inviter.invite_until(group, me.peer(), WALL + DAY);
    let accept = me.take_up(group, "me", &invite);
    let leave = me.leave(group, &[StayId(invite.id.0)]);
    net.names(0, 1, group, &[(0, &accept), (1, &leave)]).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    net.names(0, 1, group, &[(2, &leave)]).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
}

/// 0 founded the group, and 1 is in. The person of 2 and 3 has an invite from both.
async fn invited_twice() -> (GroupNet, GroupId, [MessageKey; 2]) {
    let net = GroupNet::new(&[&[0], &[1], &[2, 3]]).await;
    net.link(2, 3).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    net.meet(1, 3).await;
    net.link(1, 2).await;
    net.direct(0, 2).await;
    net.direct(1, 3).await;
    let group = net.create(0, &[1, 2]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    net.invite(1, group, 2).await;
    let keys = [net.invite_at(2, 0).await, net.invite_at(3, 1).await];
    (net, group, keys)
}

#[tokio::test]
async fn two_invites_make_one_member_and_one_leave_ends_both() {
    let (mut net, group, keys) = invited_twice().await;
    net.accept(2, keys[0]).await;
    net.settled_in(group, &[0, 1, 2, 3]).await;
    // The other invite is taken up on the other device. The first one hears of it from a member, and
    // its card changes too.
    let card = net.invite_at(2, 1).await;
    net.settle_after(500).await;
    net.stop(2).await;
    net.accept(3, keys[1]).await;
    net.pass_until(async || net.stays(0, group, 2).await.len() == 2)
        .await;
    net.stop(3).await;
    net.start(2).await;
    net.link(0, 2).await;
    net.pass_until(async || net.card(2, card).await.state == InviteState::Joined)
        .await;
    net.pass_until(async || net.events(2, card.conversation) > 0)
        .await;
    net.start(3).await;
    net.link(2, 3).await;
    let person = net.id(2).peer;
    net.pass_until(async || {
        let mut all = true;
        for n in [0, 1, 2, 3] {
            all &= net.stays(n, group, 2).await.len() == 2;
        }
        all
    })
    .await;
    for n in [0, 1, 2, 3] {
        let members = net.members(n, group).await;
        assert_eq!(members.iter().filter(|m| m.0 == person).count(), 1);
        assert_eq!(members.len(), 3);
    }
    net.link(0, 3).await;
    net.leave(2, group).await;
    net.all_at(group, GroupPhase::Left, &[2, 3]).await;
    net.settle_after(500).await;
    for n in [0, 1] {
        assert!(net.members(n, group).await.iter().all(|m| m.0 != person));
    }
    assert_eq!(net.leaves(0, group).await.len(), 2);
}

/// Nobody who could tell it of the first stay is there, so an own device names both.
#[tokio::test]
async fn own_devices_name_every_stay() {
    let (mut net, group, keys) = invited_twice().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
        net.stop(n).await;
    }
    net.accept(2, keys[0]).await;
    net.pass_until(async || net.view(3, group).await.is_some())
        .await;
    net.settle().await;
    // The second one goes over the link that is there.
    net.accept(3, keys[1]).await;
    net.pass_until(async || net.look(2, group).await.changes == 3)
        .await;
    net.cut(2, 3).await;
    net.leave(2, group).await;
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Leaving));
    net.link(2, 3).await;
    net.all_at(group, GroupPhase::Leaving, &[3]).await;
}

/// One device took up another invite and is off when the person leaves on the other one, which has
/// never heard of that.
#[tokio::test]
async fn a_leave_also_ends_the_stay_that_only_the_other_device_knew() {
    let (mut net, group, keys) = invited_twice().await;
    net.accept(2, keys[0]).await;
    net.all_in(group, &[2, 3]).await;
    net.settle_after(500).await;
    for n in [0, 1, 2] {
        net.stop(n).await;
    }
    net.accept(3, keys[1]).await;
    net.stop(3).await;
    net.start(2).await;
    net.leave(2, group).await;
    net.start(3).await;
    net.link(2, 3).await;
    net.settle_after(500).await;
    net.all_at(group, GroupPhase::Leaving, &[2, 3]).await;
    for n in [0, 1] {
        net.start(n).await;
        net.link(n, 3).await;
        net.link(n, 2).await;
    }
    net.link(0, 1).await;
    net.all_at(group, GroupPhase::Left, &[2, 3]).await;
    for n in [0, 1] {
        assert_eq!(net.members(n, group).await.len(), 2);
    }
}

/// The same, but the person is back by a new invite before the two devices meet. The stay that only
/// the other device knew ends, and the new one goes on.
#[tokio::test]
async fn a_return_outlives_the_stay_that_only_the_other_device_knew() {
    // Whether the person was out already when it came back, or still on its way.
    for out in [true, false] {
        let (mut net, group, keys) = invited_twice().await;
        net.accept(2, keys[0]).await;
        net.settled_in(group, &[0, 1, 2, 3]).await;
        for n in [0, 1, 2] {
            net.stop(n).await;
        }
        net.accept(3, keys[1]).await;
        net.stop(3).await;
        for n in [0, 1, 2] {
            net.start(n).await;
        }
        net.link(0, 1).await;
        net.link(0, 2).await;
        for n in [0, 1] {
            net.never_commit(n, !out).await;
        }
        net.leave(2, group).await;
        let phase = if out {
            GroupPhase::Left
        } else {
            GroupPhase::Leaving
        };
        net.all_at(group, phase, &[2]).await;
        net.settle_after(500).await;
        let key = net.invited_again(0, group, 2).await;
        net.accept(2, key).await;
        for n in [0, 1] {
            net.never_commit(n, false).await;
        }
        net.settled_in(group, &[0, 1, 2]).await;

        net.start(3).await;
        net.link(2, 3).await;
        net.settled_in(group, &[0, 1, 2, 3]).await;
        net.go_on(40).await;
        for n in [2, 3] {
            assert_eq!(net.phase(n, group).await, Some(GroupPhase::Member));
        }
        for n in [0, 1, 2, 3] {
            assert_eq!(net.members(n, group).await.len(), 3);
            assert_eq!(net.stays(n, group, 2).await.len(), 1);
        }
    }
}

#[tokio::test]
async fn only_the_founder_removes_and_renames() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
    let before = net.look(1, group).await;
    let (founder, member) = (net.core(0).account.groups(), net.core(1).account.groups());
    for person in [net.id(2).peer, net.id(0).peer, net.id(1).peer] {
        let error = member.remove(group, person).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::AccountRestricted);
    }
    let error = member.rename(group, "mine".into()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::AccountRestricted);
    net.settle_after(500).await;
    assert_eq!(net.look(1, group).await, before);

    // Nobody can be taken out who is not in, nor the founder.
    let before = net.look(0, group).await;
    for person in [net.id(0).peer, PeerId([9; 32])] {
        let error = founder.remove(group, person).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotAvailable);
    }
    for title in ["", " ", "a\nb", &"x".repeat(129)] {
        let error = founder.rename(group, title.into()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidMessage);
    }
    assert_eq!(net.look(0, group).await, before);

    for title in ["climbing", "hiking"] {
        founder.rename(group, title.into()).await.unwrap();
        net.pass_until(async || {
            let mut all = true;
            for n in [0, 1, 2] {
                all &= net.view(n, group).await.unwrap().title == title;
            }
            all
        })
        .await;
    }
    let renamed = net.lines(1, group).await.into_iter();
    assert_eq!(renamed.filter(|l| *l == MessageKind::Renamed).count(), 2);

    net.remove(0, group, 2).await;
    net.all_at(group, GroupPhase::Left, &[2]).await;
    for n in [0, 1] {
        net.pass_until(async || net.leaves(n, group).await.len() == 2)
            .await;
        assert_eq!(net.members(n, group).await.len(), 2);
        let lines = net.lines(n, group).await.into_iter();
        assert_eq!(lines.filter(|l| *l == MessageKind::Removed).count(), 1);
    }
}

#[tokio::test]
async fn a_removed_person_comes_back_only_by_the_founder() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
    net.meet(1, 2).await;
    net.settle_after(500).await;
    // The founder removes twice, so its invite has to lift both.
    for _ in 0..2 {
        net.remove(0, group, 2).await;
        net.all_at(group, GroupPhase::Left, &[2]).await;
        net.settle_after(500).await;

        let key = net.invited_again(1, group, 2).await;
        net.accept(2, key).await;
        net.go_on(40).await;
        for n in [0, 1] {
            assert_eq!(net.members(n, group).await.len(), 2);
            assert_eq!(net.leaves(n, group).await.len(), 2);
        }
        assert!(!net.is_in(2, group).await);

        let key = net.invited_again(0, group, 2).await;
        net.accept(2, key).await;
        net.all_in(group, &[2]).await;
        net.settle_after(500).await;
        for n in [0, 1, 2] {
            assert_eq!(net.members(n, group).await.len(), 3);
        }
    }
}

/// The founder and 1 both commit the removal of 2, which then comes back. The branch that lost has never had
/// its new leaf, so it wins when 2 is out once more, and no Commit there tells that to 2.
#[tokio::test]
async fn whoever_is_out_on_a_branch_that_it_never_saw_is_done() {
    for by_founder in [true, false] {
        let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
        net.meet(1, 2).await;
        net.settle_after(500).await;
        for n in [0, 1] {
            net.never_commit(n, true).await;
        }
        net.remove(0, group, 2).await;
        net.all_at(group, GroupPhase::Leaving, &[2]).await;
        net.settle_after(500).await;
        net.cut(0, 1).await;
        for n in [0, 1] {
            let made = net.store(n).group_commit(group, false, WALL).await;
            let made = made.unwrap().unwrap();
            net.spread(n, group, &made.entries).await;
        }
        net.all_at(group, GroupPhase::Left, &[2]).await;
        net.link(0, 1).await;
        net.settle_after(500).await;
        // Two rival Commits after one state. How many came before depends on who got in with whom.
        let mut ends = net.look(1, group).await.states;
        let last = ends.iter().map(|state| state.epoch).max();
        ends.retain(|state| Some(state.epoch) == last);
        let before = |at: usize| ends[at].commits.split_last().unwrap().1;
        assert_eq!(ends.len(), 2);
        assert!(before(0) == before(1));
        net.never_commit(0, false).await;
        net.back(group, &[2]).await;

        net.never_commit(0, true).await;
        if by_founder {
            net.remove(0, group, 2).await;
        } else {
            net.leave(2, group).await;
        }
        net.pass_until(async || !net.leaves(0, group).await.contains(&net.id(2)))
            .await;
        net.go_on(40).await;
        assert_eq!(net.phase(2, group).await, Some(GroupPhase::Leaving));
        net.clocks(&[2], 60);
        net.go_on(30).await;
        assert_eq!(net.phase(2, group).await, Some(GroupPhase::Left));
        for n in [0, 1] {
            assert_eq!(net.members(n, group).await.len(), 2);
        }
        net.never_commit(0, false).await;
        net.back(group, &[2]).await;
    }
}

/// Nobody was there when 1 took a lost phone (3) out. The first to come is 0, who left in the meantime, and
/// the PC (2) stays off. That 0 has the Commit is enough for the next one, which takes 0 out.
#[tokio::test]
async fn a_leave_ends_though_nobody_else_has_the_last_commit() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2, 3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.settle().await;
    for n in [2, 3] {
        net.stop(n).await;
    }
    let revoke = net.person(2).revoke(103, NOW);
    net.change(1, group, &revoke.entry).await;
    net.reread(group, &[1]).await;
    net.pass_until(async || !net.leaves(1, group).await.contains(&net.id(3)))
        .await;
    let leave = net.person(0).leave(group, &[StayId(group.0)]);
    for n in [0, 1] {
        net.change(n, group, &leave.entry).await;
    }
    net.reread(group, &[0, 1]).await;
    net.all_at(group, GroupPhase::Leaving, &[0]).await;

    net.link(0, 1).await;
    net.all_at(group, GroupPhase::Left, &[0]).await;
    assert!(!net.leaves(1, group).await.contains(&net.id(0)));
}

/// Nobody but 0, who left, has the last Commit and a text of 1. That makes no text sent. And 3, which has no
/// leaf any more, proves no Commit.
#[tokio::test]
async fn whoever_is_out_proves_a_commit_but_sends_no_text() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2, 3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.settle().await;
    for n in [2, 3] {
        net.stop(n).await;
    }
    let revoke = net.person(2).revoke(103, NOW);
    net.change(1, group, &revoke.entry).await;
    net.reread(group, &[1]).await;
    net.pass_until(async || !net.leaves(1, group).await.contains(&net.id(3)))
        .await;
    net.never_commit(1, true).await;
    let store = net.store(1);
    let unproven = async || store.group_status(group).await.unwrap().unproven;
    let key = store.group_write(group, 7, "kept").await.unwrap();
    let text = store.group_seal_next(group).await.unwrap().unwrap();
    let entries = store.group_look(group).await.unwrap().entries;
    let commits = entries.iter().filter(|entry| entry.1 == COMMIT);
    let commits: Vec<_> = commits.map(|entry| entry.0).collect();

    store.group_handed(group, &commits, net.id(3)).await.unwrap();
    assert!(unproven().await, "by a device without a leaf");
    let leave = net.person(0).leave(group, &[StayId(group.0)]);
    net.change(1, group, &leave.entry).await;
    let sent = store.group_handed(group, &[text], net.id(0)).await.unwrap();
    assert!(sent.is_empty());
    assert_eq!(delivery(net.core(1), key).await, DeliveryState::Queued);
    store.group_handed(group, &commits, net.id(0)).await.unwrap();
    assert!(!unproven().await);
}

/// Only the phone (3) was there when 1 took it out. It has that Commit, but nobody who is in does, so the log
/// keeps it for longer than 30 days and the PC (2) can still follow.
#[tokio::test]
async fn a_commit_that_only_a_removed_device_has_is_kept() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2, 3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.settle().await;
    for n in [0, 2] {
        net.stop(n).await;
    }
    net.link(1, 3).await;
    let revoke = net.person(2).revoke(103, NOW);
    net.change(1, group, &revoke.entry).await;
    net.reread(group, &[1]).await;
    net.all_at(group, GroupPhase::Left, &[3]).await;
    net.settle_after(500).await;
    net.stop(3).await;
    let store = net.store(1);
    store.group_prune(group, WALL + 31 * DAY).await.unwrap();

    net.start(2).await;
    net.link(1, 2).await;
    // Without the Commit it makes another one, and one of the two asks for a new leaf after 30 s.
    net.go_on(20).await;
    let tip = async |n: usize| net.store(n).group_status(group).await.unwrap().tip.commits;
    assert!(tip(2).await == tip(1).await, "two branches");
}

/// The founder does not know that 2 came back, so it says that 2 is out. It has to hear of that stay and
/// of its end first: nobody else could tell 1.
#[tokio::test]
async fn whoever_is_told_that_it_is_out_told_of_its_last_stay_before() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
    net.meet(1, 2).await;
    net.leave(2, group).await;
    net.all_at(group, GroupPhase::Left, &[2]).await;
    net.settle_after(500).await;
    net.cut(0, 1).await;
    net.cut(0, 2).await;
    let key = net.invited_again(1, group, 2).await;
    net.accept(2, key).await;
    net.pass_until(async || net.leaves(1, group).await.contains(&net.id(2)))
        .await;
    net.settle_after(500).await;
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Member));
    assert_eq!(net.members(0, group).await.len(), 2);

    net.cut(1, 2).await;
    net.leave(2, group).await;
    net.link(0, 2).await;
    net.go_on(40).await;
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Leaving));
    net.clocks(&[2], 60);
    net.go_on(30).await;
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Left));
    net.cut(0, 2).await;
    net.link(0, 1).await;
    net.pass_until(async || net.members(1, group).await.len() == 2)
        .await;
}

/// 2 invited 3, who leaves while it is alone. 0 removes 2 and does not know of 3, so 3's stay and its leave
/// count no more, and 3 hears of that before anybody has the leave. The founder's other device 1 keeps
/// the stay with its own removal of 2, and the leave has to count by then. 4 takes the leaf of 3 out
/// before, or 0, whose state never had it, says that 3 is out.
#[tokio::test]
async fn a_leave_that_does_not_count_is_told_before_the_device_is_done() {
    for by_commit in [false, true] {
        let net = GroupNet::new(&[&[0, 1], &[2], &[3], &[4]]).await;
        net.link(0, 1).await;
        let teller = if by_commit { 4 } else { 0 };
        for (a, b) in [(0, 2), (0, 3), (0, 4), (2, 3), (3, 4)] {
            net.meet(a, b).await;
        }
        net.direct(0, 2).await;
        net.direct(0, 4).await;
        let group = net.create(0, &[2, 4]).await;
        for n in [2, 4] {
            let key = net.invite_at(n, 0).await;
            net.accept(n, key).await;
        }
        net.settled_in(group, &[0, 1, 2, 4]).await;
        for n in 1..5 {
            net.cut(0, n).await;
        }
        net.link(1, 2).await;
        net.link(2, 4).await;
        net.invite(2, group, 3).await;
        let key = net.invite_at(3, 2).await;
        net.accept(3, key).await;
        net.settled_in(group, &[1, 2, 3, 4]).await;
        assert_eq!(net.members(0, group).await.len(), 3);

        for n in 0..5 {
            net.never_commit(n, true).await;
        }
        // Also those that dialed each other for 1:1.
        for (a, b) in (1..5).flat_map(|b| (0..b).map(move |a| (a, b))) {
            net.cut(a, b).await;
        }
        net.leave(3, group).await;
        net.remove(0, group, 2).await;
        net.remove(1, group, 2).await;
        // Only this way: 0 hears that 3 came in, and is not to follow the Commit that let it in.
        let (first, giver, store) = (net.store(0), net.store(4), net.store(3));
        carry(group, &first, &giver, WALL).await.unwrap();
        let known = giver.group_facts(group, net.id(0)).await.unwrap();
        for entry in giver.group_bodies(group, net.id(0), &known).await.unwrap() {
            let from = net.id(4);
            first.group_take(group, from, &entry, WALL).await.unwrap();
        }
        if by_commit {
            let made = giver.group_commit(group, false, WALL).await;
            assert!(made.unwrap().is_some());
        }
        carry(group, &giver, &store, WALL).await.unwrap();
        net.reread(group, &[0, 3, 4]).await;
        net.settle().await;
        net.link(teller, 3).await;
        net.clocks(&[3], 60);
        net.go_on(70).await;
        assert_eq!(net.phase(3, group).await, Some(GroupPhase::Left));

        net.cut(teller, 3).await;
        net.link(teller, 1).await;
        net.go_on(5).await;
        for n in [1, teller] {
            assert_eq!(net.members(n, group).await.len(), 2, "{by_commit} {n}");
        }
        // That leave does not end a later stay.
        net.link(teller, 3).await;
        net.never_commit(teller, false).await;
        let key = net.invited_again(teller, group, 3).await;
        net.accept(3, key).await;
        net.all_in(group, &[3]).await;
        net.settle_after(500).await;
        for n in [1, 3, teller] {
            assert_eq!(net.members(n, group).await.len(), 3, "{by_commit} {n}");
        }
    }
}

/// Both devices of a person leave while they are alone, and 2 knew of one more stay. Its `Leave` names all
/// that the one of 1 does and is the one that counts, so 1 waits for nobody to hear its own.
#[tokio::test]
async fn a_leave_that_another_one_covers_is_not_waited_for() {
    // The smaller id counts, and ids are random. This one leaves room for a smaller one: each of the 256
    // below is that with a chance of at least 1 in 4.
    let (net, group, stays, own) = loop {
        let (net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
        let stays = net.stays(1, group, 1).await;
        let own = net.person(1).leave(group, &stays);
        if own.id.0[0] > 63 {
            break (net, group, stays, own);
        }
    };
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        net.cut(a, b).await;
    }
    let person = net.person(1);
    let more = (0..=u8::MAX).map(|n| {
        let mut all = [stays.clone(), vec![StayId([n; 32])]].concat();
        all.sort();
        person.leave(group, &all)
    });
    let more = more.into_iter().find(|more| more.id < own.id).unwrap();
    net.leave(1, group).await;
    let (first, store) = (net.store(0), net.store(1));
    for taker in [&first, &store] {
        let taken = taker.group_take(group, net.id(2), &more.entry, WALL).await;
        assert!(taken.unwrap().fresh);
    }
    let made = first.group_commit(group, false, WALL).await.unwrap();
    assert!(made.is_some());
    carry(group, &first, &store, WALL).await.unwrap();
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
}

#[tokio::test]
async fn whoever_has_more_stays_than_one_change_names_leaves_them_all() {
    let (net, group) = GroupNet::team(&[&[0], &[1]]).await;
    let (owner, person) = (net.person(0), net.person(1));
    for _ in 0..70 {
        let accept = person.accept(group, "x", &owner, StayId(group.0), &[]);
        for n in [0, 1] {
            net.change(n, group, &accept.entry).await;
        }
    }
    net.settle().await;
    assert_eq!(net.stays(0, group, 1).await.len(), 71);
    net.leave(1, group).await;
    net.all_at(group, GroupPhase::Left, &[1]).await;
    assert_eq!(net.members(0, group).await.len(), 1);
}

/// 1 took up one of its stays itself, and the second of its `Leave`s names that one. The first makes 1
/// sign one more for it (`leave::end_rest`), which counts or not: of two for a stay the smaller id does.
#[tokio::test]
async fn a_leave_that_ends_what_a_later_one_names_holds_nobody_back() {
    for counts in [true, false] {
        // Stays go into the `Leave`s in order, 32 in each. Their ids are random, and enough of them have
        // to be smaller than this one.
        let (net, group, own) = loop {
            let (net, group) = GroupNet::team(&[&[0], &[1]]).await;
            let own = net.stays(1, group, 1).await[0];
            if own.0[0] > 63 {
                break (net, group, own);
            }
        };
        let (owner, person) = (net.person(0), net.person(1));
        let rest = person.leave(group, &[own]);
        let accepts = || person.accept(group, "x", &owner, StayId(group.0), &[]);
        let mut before = std::iter::repeat_with(accepts).filter(|accept| accept.stay < own);
        let mut accepts: Vec<_> = before.by_ref().take(32).collect();
        accepts.sort_by_key(|accept| accept.stay);
        let last = accepts[31].stay;
        let second = before.find(|accept| {
            let second = person.leave(group, &[accept.stay.max(last), own]);
            (rest.id < second.id) == counts
        });
        for accept in accepts.into_iter().chain(second) {
            for n in [0, 1] {
                net.change(n, group, &accept.entry).await;
            }
        }
        net.settle().await;
        net.leave(1, group).await;
        net.all_at(group, GroupPhase::Left, &[1]).await;
        assert_eq!(net.members(0, group).await.len(), 1);
    }
}

/// 1 invited 2, who is in, and somebody it made up, who has no device in the group.
#[tokio::test]
async fn a_removal_keeps_only_guests_who_are_in() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(1, 2).await;
    let group = net.create(0, &[1]).await;
    for (n, by) in [(1, 0), (2, 1)] {
        if by != 0 {
            net.invite(by, group, n).await;
        }
        let key = net.invite_at(n, by).await;
        net.accept(n, key).await;
        net.all_in(group, &[n]).await;
        net.settle_after(500).await;
    }
    let (hostile, stay) = (net.person(1), net.stays(0, group, 1).await[0]);
    let made_up = TestPerson::new(90);
    let accept = made_up.accept(group, "made up", &hostile, stay, &[]);
    net.change(0, group, &accept.entry).await;
    assert_eq!(net.members(0, group).await.len(), 4);

    net.remove(0, group, 1).await;
    let left = BTreeSet::from([0, 2].map(|n| net.id(n).peer));
    net.link(0, 2).await;
    for n in [0, 2] {
        net.pass_until(async || {
            let members = net.members(n, group).await.into_iter();
            members.map(|member| member.0).collect::<BTreeSet<_>>() == left
        })
        .await;
    }
    net.settle_after(500).await;
    assert_eq!(net.leaves(0, group).await.len(), 2);
}

/// 0 founded it and invited 1, who invited 2 and 3. 3 has left when 1 is removed.
#[tokio::test]
async fn people_a_removed_person_invited_stay() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3], &[4]]).await;
    net.meet(0, 1).await;
    for n in [2, 3] {
        net.meet(1, n).await;
    }
    net.meet(3, 4).await;
    let group = net.create(0, &[1]).await;
    for (n, by) in [(1, 0), (2, 1), (3, 1), (4, 3)] {
        if by != 0 {
            net.invite(by, group, n).await;
        }
        let key = net.invite_at(n, by).await;
        net.accept(n, key).await;
        net.all_in(group, &[n]).await;
        net.settle_after(500).await;
    }
    let kept = [
        net.stays(0, group, 2).await[0],
        net.stays(0, group, 3).await[0],
    ];
    net.leave(3, group).await;
    net.all_at(group, GroupPhase::Left, &[3]).await;
    net.settle_after(500).await;

    let before = net.facts(0, group, 0).await;
    net.remove(0, group, 1).await;
    let mut new = net.facts(0, group, 0).await;
    new.retain(|hash| !before.contains(hash));
    let store = net.store(0);
    let removal = store.group_bodies(group, net.id(0), &new).await.unwrap();
    assert_eq!(removal.len(), 1);
    assert!(contains(&removal[0], &net.id(1).peer.0));
    assert!(kept.iter().all(|stay| contains(&removal[0], &stay.0)));

    net.all_at(group, GroupPhase::Left, &[1]).await;
    net.link(0, 2).await;
    net.link(0, 4).await;
    net.settle_after(500).await;
    // 4 came by an invite of somebody who left and was invited by the one who was removed.
    let left = BTreeSet::from([0, 2, 4].map(|n| net.id(n)));
    for n in [0, 2, 4] {
        net.pass_until(async || net.leaves(n, group).await == left)
            .await;
        let members = net.members(n, group).await.into_iter();
        let members: BTreeSet<_> = members.map(|member| member.0).collect();
        assert_eq!(members, left.iter().map(|device| device.peer).collect());
    }
}

#[tokio::test]
async fn a_founder_who_left_leaves_no_owner() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
    net.leave(0, group).await;
    net.all_at(group, GroupPhase::Left, &[0]).await;
    net.link(1, 2).await;
    net.settle_after(500).await;
    for n in [0, 1, 2] {
        let view = net.view(n, group).await.unwrap();
        assert!(!view.i_am_owner && view.members.iter().all(|member| !member.owner));
        let groups = net.core(n).account.groups();
        for error in [
            groups.remove(group, net.id(1).peer).await.unwrap_err(),
            groups.rename(group, "mine".into()).await.unwrap_err(),
        ] {
            assert_eq!(error.code, ErrorCode::AccountRestricted);
        }
    }
    // The others talk, invite and leave. The founder comes back as anybody else.
    net.say(2, group, "still here").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(1, group).await, ["still here"]);
    let key = net.invited_again(1, group, 0).await;
    net.accept(0, key).await;
    net.all_in(group, &[0]).await;
    net.settle_after(500).await;
    for n in [0, 1, 2] {
        let view = net.view(n, group).await.unwrap();
        assert_eq!(view.members.len(), 3);
        assert!(!view.i_am_owner && view.members.iter().all(|member| !member.owner));
    }
    net.leave(2, group).await;
    net.all_at(group, GroupPhase::Left, &[2]).await;
}

#[tokio::test]
async fn someone_who_left_comes_back_in_the_same_conversation() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2], &[3]]).await;
    net.say(0, group, "old").await;
    net.settle().await;
    net.leave(1, group).await;
    net.all_at(group, GroupPhase::Left, &[1, 2]).await;
    net.say(3, group, "away").await;
    net.settle_after(500).await;

    let key = net.invited_again(0, group, 1).await;
    net.accept(1, key).await;
    net.settled_in(group, &[0, 1, 2, 3]).await;
    net.say(3, group, "new").await;
    net.settle_after(500).await;
    for n in [1, 2] {
        assert_eq!(net.texts(n, group).await, ["old", "new"]);
        let messages = net.core(n).account.messages();
        let page = messages.list_conversations(None, 50).await.unwrap();
        assert_eq!(page.items.iter().filter(|c| c.group.is_some()).count(), 1);
        let lines = net.lines(n, group).await;
        let last = lines.iter().rposition(|kind| *kind == MessageKind::Start);
        assert_eq!(
            lines[last.unwrap()..],
            [MessageKind::Start, MessageKind::Text]
        );
        assert!(lines[..last.unwrap()].contains(&MessageKind::Text));
    }
    assert_eq!(net.members(1, group).await, net.members(0, group).await);
}

/// It is a guest again, and its other device hears of that.
#[tokio::test]
async fn someone_who_comes_back_may_cancel_where_it_accepted() {
    // Whether it was out, or still on its way.
    for out in [true, false] {
        let (mut net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
        net.never_commit(0, !out).await;
        net.leave(1, group).await;
        let phase = [GroupPhase::Leaving, GroupPhase::Left][usize::from(out)];
        net.all_at(group, phase, &[1, 2]).await;
        let key = net.invited_again(0, group, 1).await;
        net.stop(0).await;
        net.accept(1, key).await;
        if out {
            net.all_at(group, GroupPhase::Joining, &[1, 2]).await;
            assert!(!net.view(1, group).await.unwrap().connecting);
            assert!(net.view(2, group).await.unwrap().connecting);
        } else {
            // They still have their states.
            net.all_at(group, GroupPhase::Member, &[1, 2]).await;
        }
    }
}

/// Each device took up an invite of its own, and then hears that the other one did too.
#[tokio::test]
async fn a_guest_that_hears_of_another_accept_says_that_it_changed() {
    let (mut net, group, keys) = invited_twice().await;
    for n in [0, 1] {
        net.stop(n).await;
    }
    net.cut(2, 3).await;
    for (n, key) in [(2, keys[0]), (3, keys[1])] {
        net.accept(n, key).await;
        assert!(!net.view(n, group).await.unwrap().connecting);
    }
    let changed = async |n: usize| {
        let messages = net.core(n).account.messages();
        let page = messages.list_conversations(None, 50).await.unwrap();
        let shown = page.items.into_iter().find(|shown| shown.id == group);
        shown.unwrap().change_revision
    };
    let before = [changed(2).await, changed(3).await];
    net.link(2, 3).await;
    for (n, before) in [2, 3].into_iter().zip(before) {
        net.pass_until(async || net.view(n, group).await.unwrap().connecting)
            .await;
        assert!(changed(n).await > before);
    }
}

/// What an own device said was about the time before the person left.
#[tokio::test]
async fn a_new_accept_after_a_cancel_may_be_cancelled() {
    let (mut net, group, keys) = invited_twice().await;
    for n in [0, 1] {
        net.stop(n).await;
    }
    net.accept(2, keys[0]).await;
    net.all_at(group, GroupPhase::Joining, &[3]).await;
    assert!(net.view(3, group).await.unwrap().connecting);
    net.leave(2, group).await;
    net.all_at(group, GroupPhase::Leaving, &[3]).await;
    net.accept(3, keys[1]).await;
    let view = net.view(3, group).await.unwrap();
    assert_eq!((view.phase, view.connecting), (GroupPhase::Joining, false));
}

#[tokio::test]
async fn whoever_left_has_no_open_invites() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let group = net.create(0, &[1]).await;
    let guest = net.id(1).peer;
    assert_eq!(net.view(0, group).await.unwrap().invited, [guest]);
    net.leave(0, group).await;
    assert_eq!(net.view(0, group).await.unwrap().invited, []);
}

/// Whoever wrote something keeps the name it had in the group, also when it or this person goes.
#[tokio::test]
async fn what_is_shown_keeps_the_names_of_its_writers() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2], &[3]]).await;
    let named = async |out: &[usize], left: bool| {
        let view = net.view(1, group).await.unwrap();
        assert_eq!(view.phase == GroupPhase::Left, left);
        let members = view.members.into_iter().map(|m| (m.peer, m.name));
        let members = BTreeMap::from_iter(members);
        let former = view.former.into_iter().map(|f| (f.peer, f.name));
        let former = BTreeMap::from_iter(former);
        for n in out {
            assert_eq!(former.get(&net.id(*n).peer), Some(&net.name(*n)));
            assert!(!members.contains_key(&net.id(*n).peer));
        }
        assert!(!former.contains_key(&net.id(1).peer));
        // Nobody else is named, and no line or text is without a name.
        let mut writers = BTreeSet::new();
        for message in page(net.core(1), group).await {
            writers.insert(message.key.sender);
        }
        writers.remove(&net.id(1).peer);
        assert!(former.keys().all(|person| writers.contains(person)));
        let known = |person: &PeerId| former.contains_key(person) || members.contains_key(person);
        assert!(writers.iter().all(known));
    };
    // Once the founder is out, nobody brings the news of the others.
    for n in [2, 3] {
        net.link(1, n).await;
    }
    for n in [0, 2] {
        net.say(n, group, "hello").await;
    }
    net.settle_after(500).await;
    named(&[], false).await;
    // The founder's name is in no answer to an invite.
    for n in [0, 2] {
        net.leave(n, group).await;
        net.pass_until(async || {
            let members = net.members(1, group).await.into_iter();
            members.map(|m| m.0).all(|person| person != net.id(n).peer)
        })
        .await;
    }
    named(&[0, 2], false).await;
    net.leave(1, group).await;
    net.all_at(group, GroupPhase::Left, &[1]).await;
    named(&[0, 2], true).await;
}

/// The person accepts another invite before anybody made the Commit that takes it out.
#[tokio::test]
async fn someone_who_is_leaving_can_change_their_mind() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
    net.say(0, group, "old").await;
    net.settle().await;
    net.never_commit(0, true).await;
    net.leave(1, group).await;
    net.all_at(group, GroupPhase::Leaving, &[1, 2]).await;
    net.say(0, group, "away").await;
    let key = net.invited_again(0, group, 1).await;
    net.accept(1, key).await;
    net.never_commit(0, false).await;
    net.settled_in(group, &[0, 1, 2]).await;
    net.say(0, group, "new").await;
    net.settle_after(500).await;
    for n in [1, 2] {
        assert_eq!(net.texts(n, group).await, ["old", "new"]);
        assert_eq!(net.members(n, group).await.len(), 2);
    }
    assert_eq!(net.leaves(0, group).await.len(), 3);
}

/// The person comes back while a member that has not heard of that yet takes it out. Its old request
/// lets it in again at once, so it never sees the Commit that took it out.
#[tokio::test]
async fn a_return_that_crosses_the_removal_gets_in() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2]]).await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.leave(2, group).await;
    for n in [0, 1] {
        net.pass_until(async || net.members(n, group).await.len() == 2)
            .await;
    }
    net.cut(0, 1).await;
    let key = net.invited_again(0, group, 2).await;
    net.accept(2, key).await;
    net.pass_until(async || net.members(0, group).await.len() == 3)
        .await;
    net.never_commit(1, false).await;
    net.pass_until(async || net.leaves(1, group).await.len() == 2)
        .await;
    net.link(0, 1).await;
    net.settled_in(group, &[0, 1, 2]).await;
    net.say(0, group, "again").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(2, group).await, ["again"]);
}

/// Whether a member is linked decides which way it goes.
#[tokio::test]
async fn cancelling_before_getting_in() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.pass_until(async || net.asks(0, group, 1).await.is_some())
        .await;
    net.settle_after(500).await;
    net.leave(1, group).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    assert_eq!(net.queued(1).await, []);
    net.pass_until(async || net.members(0, group).await.len() == 1)
        .await;
    net.never_commit(0, false).await;
    net.go_on(40).await;
    assert_eq!(net.leaves(0, group).await.len(), 1);
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    // It was never in, so the list does not show it. It can still be asked again.
    assert!(!net.is_listed(1, group).await);
    let key = net.invited_again(0, group, 1).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    assert!(net.is_listed(1, group).await);
}

/// The stay that an invite was for is over, so the card says so on every own device, whichever of the
/// invite and the leave it hears of first. Another invite is something else.
#[tokio::test]
async fn a_cancelled_invite_cannot_be_used_again() {
    // Whether the other device was on when the person took the invite up, and when it gave up.
    for (heard, linked) in [(true, true), (true, false), (false, false)] {
        let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
        net.meet(0, 1).await;
        net.link(1, 2).await;
        net.meet(0, 2).await;
        net.direct(0, 1).await;
        net.never_commit(0, true).await;
        let group = net.create(0, &[1]).await;
        let keys = [net.invite_at(1, 0).await, net.invite_at(2, 0).await];
        net.settle_after(500).await;
        if !heard {
            net.stop(2).await;
        }
        net.accept(1, keys[0]).await;
        if heard {
            net.pass_until(async || net.card(2, keys[1]).await.state == InviteState::Joined)
                .await;
        }
        if heard && !linked {
            net.stop(2).await;
        }
        net.settle_after(500).await;
        let direct = keys[0].conversation;
        let before = net.events(1, direct);
        net.leave(1, group).await;
        assert_eq!(net.card(1, keys[0]).await.state, InviteState::Declined);
        assert!(net.events(1, direct) > before);
        if !linked {
            net.start(2).await;
            assert_ne!(net.card(2, keys[1]).await.state, InviteState::Declined);
            net.link(1, 2).await;
        }
        net.pass_until(async || net.card(2, keys[1]).await.state == InviteState::Declined)
            .await;
        net.pass_until(async || net.events(2, direct) > 0).await;
        for (n, key) in [1, 2].into_iter().zip(keys) {
            let groups = net.core(n).account.groups();
            let error = groups.join(key, "guest".into()).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::NotAvailable);
        }
        net.never_commit(0, false).await;
        net.go_on(40).await;
        let again = net.invited_again(0, group, 1).await;
        net.accept(1, again).await;
        net.all_in(group, &[1, 2]).await;
        net.settle_after(500).await;
        assert_eq!(net.card(1, again).await.state, InviteState::Joined);
        for (n, key) in [1, 2].into_iter().zip(keys) {
            assert_eq!(net.card(n, key).await.state, InviteState::Declined);
        }
    }
}

/// The other own device says that the person left before the invite comes here.
#[tokio::test]
async fn an_invite_that_comes_after_its_leave_is_used_up() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let direct = net.direct(0, 1).await;
    let group = ConversationId([7; 32]);
    let (inviter, guest) = (net.person(0), net.person(1));
    let invite = inviter.invite_until(group, guest.peer(), WALL + DAY);
    let leave = guest.leave(group, &[StayId(invite.id.0)]);
    net.names(1, 2, group, &[(1, &leave)]).await;
    assert!(net.invite_comes((0, 2), direct, &invite, "x", 1).await);
    let key = net.invites(2, 0).await[0];
    assert_eq!(net.card(2, key).await.state, InviteState::Declined);

    // And of a second one after it, when the group is over here.
    let invite = inviter.invite_until(group, guest.peer(), WALL + 2 * DAY);
    let leave = guest.leave(group, &[StayId(invite.id.0)]);
    assert!(net.invite_comes((0, 2), direct, &invite, "x", 2).await);
    let mut new = net.invites(2, 0).await.into_iter();
    let new = new.find(|invite| *invite != key).unwrap();
    assert_eq!(net.card(2, new).await.state, InviteState::Open);
    let told = net.events(2, direct);
    net.names(1, 2, group, &[(1, &leave)]).await;
    assert_eq!(net.card(2, new).await.state, InviteState::Declined);
    net.pass_until(async || net.events(2, direct) > told).await;
}

/// The founder took the person out, and only the devices themselves say that this stay is over.
#[tokio::test]
async fn the_invite_of_a_removed_person_is_used_up_too() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
    let keys = [net.invite_at(1, 0).await, net.invite_at(2, 0).await];
    let told = [1, 2].map(|n| net.events(n, keys[0].conversation));
    net.remove(0, group, 1).await;
    net.all_at(group, GroupPhase::Left, &[1, 2]).await;
    for ((n, key), told) in [1, 2].into_iter().zip(keys).zip(told) {
        net.pass_until(async || net.events(n, key.conversation) > told)
            .await;
        assert_eq!(net.card(n, key).await.state, InviteState::Declined);
        let groups = net.core(n).account.groups();
        let error = groups.join(key, "guest".into()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::NotAvailable);
    }
}

/// It was let in while it was off, and gave up before it knew.
#[tokio::test]
async fn a_welcome_that_comes_after_the_cancel_brings_nobody_in() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.pass_until(async || net.asks(0, group, 1).await.is_some())
        .await;
    net.stop(1).await;
    net.never_commit(0, false).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 2)
        .await;
    net.stop(0).await;
    net.start(1).await;
    net.leave(1, group).await;
    net.start(0).await;
    net.link(0, 1).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 1)
        .await;
    net.settle_after(500).await;
    let look = net.look(1, group).await;
    assert!(look.entries.iter().any(|entry| entry.1 == WELCOME));
    assert!(look.states.is_empty());
    assert!(!net.is_listed(1, group).await);
}

#[tokio::test]
async fn cancelling_goes_to_the_inviter_when_nobody_is_there() {
    // Whether the inviter had the answer before.
    for heard in [false, true] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        net.meet(0, 1).await;
        net.direct(0, 1).await;
        let group = net.create(0, &[1]).await;
        let key = net.invite_at(1, 0).await;
        if heard {
            // It ends right after, so the guest knows nothing of the group.
            net.never_commit(0, true).await;
            let guest = &net.core(1).account;
            guest.group_test_m8_peer(true).await.unwrap();
            net.accept(1, key).await;
            net.pass_until(async || net.asks(0, group, 1).await.is_some())
                .await;
            net.stop(0).await;
        } else {
            net.stop(0).await;
            net.accept(1, key).await;
        }
        net.leave(1, group).await;
        assert_eq!(net.queued(1).await.len(), 1, "it replaces the answer");
        net.stop(1).await;
        net.start(0).await;
        net.start(1).await;
        net.link(0, 1).await;
        net.pass_until(async || net.queued(1).await.is_empty())
            .await;
        net.go_on(40).await;
        assert_eq!(net.queued(1).await, [], "once is enough");
        assert_eq!(net.members(0, group).await.len(), 1);
        assert_eq!(net.leaves(0, group).await.len(), 1);
        assert_eq!(net.asks(0, group, 1).await, None);
        assert!(!net.is_in(1, group).await);
        // Nobody sees somebody come who was gone already.
        let lines = net.lines(0, group).await;
        let gone = [MessageKind::Joined, MessageKind::Left];
        assert!(lines.ends_with(&gone) == heard && lines.contains(&MessageKind::Left) == heard);
    }
}

/// A member was linked when the person gave up, and was gone before it heard of that.
#[tokio::test]
async fn a_cancel_that_a_lost_link_held_up_goes_to_the_inviter() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    net.direct(0, 1).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.pass_until(async || net.asks(0, group, 1).await.is_some())
        .await;
    net.settle_after(500).await;
    // As after a crash: the change is stored, and nobody was told.
    let stays = net.stays(1, group, 1).await;
    let leave = net.person(1).leave(group, &stays);
    net.stop(0).await;
    net.change(1, group, &leave.entry).await;
    net.stop(1).await;
    net.start(1).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Leaving));
    net.pass_until(async || net.queued(1).await.len() == 1)
        .await;
    net.start(0).await;
    net.link(0, 1).await;
    net.pass_until(async || net.members(0, group).await.len() == 1)
        .await;
}

/// One person leaves and another one is removed while the group is in two parts, and each part makes
/// a Commit of its own.
#[tokio::test]
async fn removed_and_revoked_while_racing() {
    let (net, group) = GroupNet::team(&[&[0], &[1], &[2], &[3]]).await;
    net.link(1, 2).await;
    net.settle_after(500).await;
    net.cut(0, 1).await;
    net.cut(0, 2).await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.leave(2, group).await;
    net.remove(0, group, 3).await;
    for n in [0, 1] {
        net.never_commit(n, false).await;
    }
    for n in [0, 1] {
        net.pass_until(async || net.leaves(n, group).await.len() == 3)
            .await;
    }
    assert!(net.leaves(0, group).await != net.leaves(1, group).await);
    net.link(0, 1).await;
    let left = BTreeSet::from([net.id(0), net.id(1)]);
    net.pass_until(async || {
        net.leaves(0, group).await == left && net.leaves(1, group).await == left
    })
    .await;
    net.settle_after(500).await;
    let tip = async |n: usize| {
        let status = net.store(n).group_status(group).await.unwrap();
        status.tip.commits.last().copied()
    };
    assert_eq!(tip(0).await, tip(1).await);
    net.say(0, group, "to one").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(1, group).await, ["to one"]);
    // The two hear of it from whoever is there.
    net.link(0, 2).await;
    net.all_at(group, GroupPhase::Left, &[2, 3]).await;
}

/// It knows that it is out from the changes alone, long before any Commit.
#[tokio::test]
async fn a_removed_device_is_read_only_before_the_commit() {
    let (net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
    net.never_commit(0, true).await;
    net.remove(0, group, 1).await;
    net.all_at(group, GroupPhase::Leaving, &[1, 2]).await;
    net.settle_after(500).await;
    net.say(0, group, "late").await;
    net.settle_after(500).await;
    for n in [1, 2] {
        assert_eq!(net.texts(n, group).await, [] as [&str; 0]);
    }
    // The founder asks it back in, and nobody took it out so far.
    let key = net.invited_again(0, group, 1).await;
    net.accept(1, key).await;
    net.never_commit(0, false).await;
    net.all_in(group, &[1, 2]).await;
    assert_eq!(net.members(0, group).await.len(), 2);
}

/// A device was off when the person left, or was removed, and names the old stay again after the
/// others have forgotten the group. Nobody comes back by that.
#[tokio::test]
async fn an_old_accept_brings_nobody_back() {
    for removed in [false, true] {
        let (mut net, group) = GroupNet::team(&[&[0], &[1, 2]]).await;
        net.stop(2).await;
        if removed {
            net.remove(0, group, 1).await;
        } else {
            net.leave(1, group).await;
        }
        net.all_at(group, GroupPhase::Left, &[1]).await;
        net.stop(0).await;
        net.start(2).await;
        assert_eq!(net.phase(2, group).await, Some(GroupPhase::Member));
        net.link(1, 2).await;
        net.all_at(group, GroupPhase::Leaving, &[2]).await;
        net.go_on(40).await;
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
        assert_eq!(net.phase(2, group).await, Some(GroupPhase::Leaving));
        net.start(0).await;
        net.link(0, 2).await;
        net.all_at(group, GroupPhase::Left, &[2]).await;
        net.go_on(40).await;
        for n in [1, 2] {
            assert_eq!(net.phase(n, group).await, Some(GroupPhase::Left));
            assert!(net.look(n, group).await.entries.is_empty());
        }
        // A new invite that the person takes up is something else.
        net.link(0, 1).await;
        let key = net.invited_again(0, group, 1).await;
        net.accept(1, key).await;
        net.settled_in(group, &[0, 1, 2]).await;
        assert_eq!(net.members(0, group).await.len(), 2);
        assert_eq!(net.leaves(0, group).await.len(), 3);
    }
}

/// The words of other own devices, in any order and also about groups that this device never had.
#[tokio::test]
async fn an_own_device_that_never_had_the_group_does_not_come_in_either() {
    let net = GroupNet::new(&[&[0, 1]]).await;
    net.link(0, 1).await;
    let (me, inviter) = (net.person(0), TestPerson::new(9));
    let group = ConversationId([7; 32]);
    let invite = inviter.invite_until(group, me.peer(), WALL + DAY);
    let accept = me.take_up(group, "me", &invite);
    let leave = me.leave(group, &[StayId(invite.id.0)]);
    for phase in [2, 1] {
        net.names(0, 1, group, &[(phase, &leave)]).await;
        net.names(0, 1, group, &[(0, &accept)]).await;
        assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
        assert!(!net.is_listed(1, group).await);
    }
    // A later one counts, and the list still has the old end before it.
    let invite = inviter.invite_until(group, me.peer(), WALL + 2 * DAY);
    let again = me.take_up(group, "me", &invite);
    net.names(0, 1, group, &[(1, &leave), (0, &again)]).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Joining));
    net.names(0, 1, group, &[(1, &leave), (0, &accept)]).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Joining));

    // What does not fit together is left out.
    let other = ConversationId([8; 32]);
    let theirs = inviter.leave(other, &[StayId([1; 32])]);
    for (phase, change) in [(0, &leave), (1, &accept), (2, &accept), (1, &theirs)] {
        net.names(0, 1, other, &[(phase, change)]).await;
    }
    assert_eq!(net.phase(1, other).await, None);
}

/// The card of an invite shows on every own device that it was taken up, and an open conversation
/// hears of that.
#[tokio::test]
async fn the_card_changes_on_the_other_devices() {
    for expired in [false, true] {
        let net = GroupNet::new(&[&[0], &[1, 2]]).await;
        net.meet(0, 1).await;
        net.link(1, 2).await;
        net.meet(0, 2).await;
        net.direct(0, 1).await;
        // The invite is good for 100 more seconds. A clock that is so far off ends the sessions.
        let founder = &net.core(0).account;
        founder.message_test_hold_scheduler(true).await.unwrap();
        net.clocks(&[0], 100 - 7 * 86_400);
        let group = net.create(0, &[1]).await;
        net.clocks(&[0], 0);
        net.link(0, 1).await;
        net.link(0, 2).await;
        founder.message_test_hold_scheduler(false).await.unwrap();
        let keys = [net.invite_at(1, 0).await, net.invite_at(2, 0).await];
        net.settle_after(500).await;
        if expired {
            net.clocks(&[2], 200);
            assert_eq!(net.card(2, keys[1]).await.state, InviteState::Expired);
        }
        let direct = keys[1].conversation;
        let place = net.place(2, 0).await;
        let before = net.events(2, direct);
        // The answers that the two send change the conversation as well.
        for n in [1, 2] {
            let account = &net.core(n).account;
            account.message_test_hold_scheduler(true).await.unwrap();
        }
        net.accept(1, keys[0]).await;
        net.pass_until(async || net.card(2, keys[1]).await.state == InviteState::Joined)
            .await;
        net.pass_until(async || net.events(2, direct) > before)
            .await;
        assert_eq!(net.place(2, 0).await, place);
        assert!(net.phase(2, group).await.is_some());
    }
}

/// What a contact says of leaving counts only together with an answer that counts.
#[tokio::test]
async fn a_forged_cancel_puts_nothing_into_the_group() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let direct = net.direct(0, 1).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[2]).await;
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || net.members(0, group).await.len() == 2)
        .await;
    net.settle_after(500).await;
    let [me, guest, third] = [0, 1, 2].map(|n| net.person(n));
    let invite = me.invite(group, guest.peer());
    let accept = guest.take_up(group, "guest", &invite);
    let unsigned = guest.take_up(group, "guest", &third.invite(group, guest.peer()));
    let stay = StayId(invite.id.0);
    let leave = guest.leave(group, &[stay]);
    let theirs = third.leave(group, &net.stays(0, group, 2).await);
    let elsewhere = guest.leave(group, &[StayId([1; 32])]);
    let record = guest.published(&net.records[&2]);
    // What is in it, whether its sender may say it, and how much of it the group takes.
    let cases = [
        (vec![&accept, &theirs], false, 0),
        (vec![&leave], true, 0),
        (vec![&unsigned, &leave], true, 0),
        // That one says nothing about the stay it comes with.
        (vec![&accept, &elsewhere, &leave], true, 3),
        (vec![&accept, &leave], true, 0),
    ];
    for (at, (changes, fine, new)) in (1..).zip(cases) {
        let before = net.look(0, group).await.entries.len();
        let store = net.store(1);
        let sealed = store.group_seal_answer(direct, group, &changes, &record, None, at);
        let sealed = sealed.await.unwrap();
        assert_eq!(net.hostile((1, 0), direct, &sealed).await, fine, "{at}");
        let after = net.look(0, group).await.entries.len();
        assert_eq!(after - before, new, "{at}");
    }
    net.store(0).group_settle(group, WALL).await.unwrap();
    assert_eq!(net.members(0, group).await.len(), 2);
}

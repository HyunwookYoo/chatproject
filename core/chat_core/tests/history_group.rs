#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! M9b: the past conversations of groups go from one device of a person to another one, whenever that
//! one comes into the group.
include!("support/group_people.rs");
include!("support/history.rs");

use chat_core::account::HistoryPoint;
use chat_core::storage_fixture::MailboxReply;
use tokio::sync::oneshot;

/// The person's old device, which gives, and the new one. The others are other people.
const OLD: usize = 0;
const NEW: usize = 1;
const MINA: usize = 2;
const JUN: usize = 3;

/// When the new device gets into the group: before the hand-over, in the middle, or after it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Comes {
    Before,
    Between,
    After,
}
use Comes::*;

impl GroupNet {
    /// The new device has met nobody yet. Mina and Jun know the person, and not each other.
    async fn before_the_link() -> Self {
        let net = Self::new(&[&[OLD, NEW], &[MINA], &[JUN]]).await;
        for n in [OLD, MINA, JUN] {
            net.cut(NEW, n).await;
        }
        for n in [MINA, JUN] {
            net.meet(OLD, n).await;
        }
        net
    }
    /// The old device founded a group with Mina, or came into hers after she wrote in it. Both write.
    async fn with_past(founded: bool) -> (Self, GroupId) {
        let net = Self::before_the_link().await;
        let (founder, guest) = if founded { (OLD, MINA) } else { (MINA, OLD) };
        let group = net.create(founder, &[]).await;
        net.text(founder, group, 90, "before the guest").await;
        // Nobody else ever gets this one: it was written alone.
        net.settle_after(500).await;
        net.comes(group, founder, guest).await;
        // The list goes by the time of the last texts.
        net.clocks(&[OLD, NEW, MINA, JUN], 1);
        for id in 1..=6 {
            let n = [OLD, MINA][usize::from(id) % 2];
            net.text(n, group, id, &format!("past {id}")).await;
            net.settle_after(500).await;
        }
        (net, group)
    }
    /// `by` invites `guest`, who accepts and gets in.
    async fn comes(&self, group: GroupId, by: usize, guest: usize) {
        let before = self.invites(guest, by).await.len();
        let groups = self.core(by).account.groups();
        groups.invite(group, vec![self.id(guest).peer]).await.unwrap();
        self.pass_until(async || self.invites(guest, by).await.len() > before).await;
        let key = self.invites(guest, by).await[0];
        self.accept(guest, key).await;
        self.all_in(group, &[guest]).await;
        self.settle_after(500).await;
    }
    async fn text(&self, n: usize, group: GroupId, id: u8, body: &str) -> MessageKey {
        let groups = self.core(n).account.groups();
        let view = groups.send_text(group, MessageId([id; 16]), body.into());
        view.await.unwrap().key
    }
    async fn shows(&self, n: usize, key: MessageKey) -> bool {
        message(self.core(n), key).await.is_some()
    }
    /// The new device meets the old one, and Mina.
    async fn links_new(&self) {
        self.link(OLD, NEW).await;
        self.link(NEW, MINA).await;
        for n in [OLD, NEW] {
            self.core(n).account.mailbox_sync_now().await.unwrap();
        }
    }
    /// Whether anybody lets a device in.
    async fn door(&self, open: bool) {
        for n in [OLD, MINA, JUN] {
            self.never_commit(n, !open).await;
        }
    }
    async fn hands_over(&self, from: usize, to: usize) {
        give(self.core(from), self.core(to)).await;
        self.is_over(from, to, HistoryState::Done).await;
    }
    async fn is_over(&self, from: usize, to: usize, state: HistoryState) {
        self.pass_until(async || both(self.core(from), self.core(to), state).await)
            .await;
    }
    /// Links the new device and hands everything over to it.
    async fn moves(&self, group: GroupId, comes: Comes) {
        self.door(comes == Before).await;
        self.links_new().await;
        if comes == Before {
            self.all_in(group, &[NEW]).await;
        }
        let held = self.pause(HistoryPoint::AfterHeads).await;
        give(self.core(OLD), self.core(NEW)).await;
        let at = self.reached(held).await;
        if comes == Between {
            self.door(true).await;
            self.all_in(group, &[NEW]).await;
        }
        drop(at);
        self.is_over(OLD, NEW, HistoryState::Done).await;
        self.door(true).await;
        self.all_in(group, &[NEW]).await;
        self.settle_after(500).await;
    }
    async fn pause(&self, point: HistoryPoint) -> Held {
        let account = &self.core(NEW).account;
        account.history_test_pause(point).await.unwrap()
    }
    async fn reached(&self, mut held: Held) -> oneshot::Sender<()> {
        let mut at = Vec::new();
        self.pass_until(async || {
            at.extend(held.try_recv());
            !at.is_empty()
        })
        .await;
        at.remove(0)
    }
    /// What `n` shows in the group, oldest first.
    async fn all_of(&self, n: usize, group: GroupId) -> Vec<(MessageKind, String)> {
        let mut shown = page(self.core(n), group).await;
        shown.sort_by_key(|m| (m.lamport, m.key.installation, m.key.id));
        shown.into_iter().map(|m| (m.kind, m.body)).collect()
    }
    /// The places of the lines over what a device cannot see.
    async fn starts(&self, n: usize, group: GroupId) -> Vec<u64> {
        let shown = page(self.core(n), group).await.into_iter();
        let starts = shown.filter(|m| m.kind == MessageKind::Start);
        starts.map(|m| m.lamport).collect()
    }
    /// How many new texts of the group `n` was notified of.
    fn alerts(&self, n: usize, group: GroupId) -> u32 {
        let events = self.core(n).events.0.lock().unwrap();
        let items = events.iter().filter_map(|event| match event {
            CoreEvent::Notify { items } => Some(items),
            _ => None,
        });
        let of_group = items.flatten().filter(|item| item.conversation == group);
        of_group.map(|item| item.new_messages).sum()
    }
    async fn share_read(&self, n: usize) {
        let account = &self.core(n).account;
        let mut settings = account.queue_state().await.unwrap().services;
        settings.share_read = true;
        account.set_service_settings(settings).await.unwrap();
    }
    async fn own_reads(&self, n: usize, group: GroupId) -> usize {
        self.store(n).group_look(group).await.unwrap().own_reads
    }
}
type Held = oneshot::Receiver<oneshot::Sender<()>>;

#[tokio::test]
async fn group_history_comes_in_whenever_the_device_joins() {
    for comes in [Before, Between, After] {
        let (net, group) = GroupNet::with_past(true).await;
        net.moves(group, comes).await;
        all_is_there(net.core(OLD), net.core(NEW)).await;
        same_history(net.core(OLD), net.core(NEW)).await;
        assert_eq!(net.alerts(NEW, group), 0, "{comes:?}");
        let key = net.text(MINA, group, 50, "new").await;
        net.pass_until(async || net.shows(NEW, key).await).await;
        net.settle_after(500).await;
        assert_eq!(net.alerts(NEW, group), 1, "{comes:?}");
        let own = net.text(NEW, group, 51, "from the new one").await;
        for n in [OLD, MINA] {
            net.pass_until(async || net.shows(n, own).await).await;
        }
        let texts = net.all_of(NEW, group).await;
        let last: Vec<_> = texts.iter().rev().take(2).map(|m| &*m.1).collect();
        assert_eq!(last, ["from the new one", "new"], "{comes:?}");
    }
}

/// The new device cannot open what somebody writes before it is in the group, and the old one gives nothing
/// after the end. So it does not end before.
#[tokio::test]
async fn what_is_written_before_the_device_is_in_comes_with_the_end() {
    let (net, group) = GroupNet::with_past(true).await;
    net.door(false).await;
    net.links_new().await;
    give(net.core(OLD), net.core(NEW)).await;
    net.settle().await;
    let key = net.text(MINA, group, 50, "not in yet").await;
    net.settle().await;
    assert!(net.shows(OLD, key).await);
    net.door(true).await;
    net.is_over(OLD, NEW, HistoryState::Done).await;
    net.all_in(group, &[NEW]).await;
    net.settle_after(500).await;
    same_history(net.core(OLD), net.core(NEW)).await;
    assert_eq!(net.alerts(NEW, group), 1);
}

/// The person gives right after the link, and Mina writes as soon as both devices say that it is over.
#[tokio::test]
async fn a_text_written_right_after_the_end_is_on_the_new_device() {
    let (net, group) = GroupNet::with_past(true).await;
    net.links_new().await;
    give(net.core(OLD), net.core(NEW)).await;
    net.until(async || {
        net.turn(20).await;
        both(net.core(OLD), net.core(NEW), HistoryState::Done).await
    })
    .await;
    let key = net.text(MINA, group, 50, "right after").await;
    net.pass_until(async || net.shows(OLD, key).await).await;
    net.go_on(12).await;
    same_history(net.core(OLD), net.core(NEW)).await;
}

/// The person gives before the devices meet. The new one hears that the group exists some time before it has
/// the group's changes, which say who is in. It may not take itself for one that waits for no group then.
#[tokio::test]
async fn it_does_not_end_while_the_group_is_only_known_by_name() {
    let (net, group) = GroupNet::with_past(true).await;
    let slow = Duration::from_millis(500);
    net.core(NEW).account.group_test_slow(slow).await.unwrap();
    give(net.core(OLD), net.core(NEW)).await;
    net.links_new().await;
    net.until(async || {
        let given = is(net.core(OLD), HistoryRole::Give, net.core(NEW), HistoryState::Done).await;
        let taken = is(net.core(NEW), HistoryRole::Take, net.core(OLD), HistoryState::Done).await;
        if !given && !taken {
            net.turn(20).await;
        }
        given || taken
    })
    .await;
    assert!(net.is_in(NEW, group).await);
    let key = net.text(MINA, group, 50, "right after").await;
    net.pass_until(async || net.shows(NEW, key).await && net.shows(OLD, key).await).await;
    same_history(net.core(OLD), net.core(NEW)).await;
}

/// The person left the group, or was removed, before the new device was linked. Nobody lets that one in any
/// more, so it does not wait for it.
#[tokio::test]
async fn a_group_that_the_person_is_out_of_holds_up_nothing() {
    for removed in [false, true] {
        let (net, group) = GroupNet::with_past(false).await;
        let by = if removed { MINA } else { OLD };
        let groups = net.core(by).account.groups();
        if removed {
            groups.remove(group, net.id(OLD).peer).await.unwrap();
        } else {
            groups.leave(group).await.unwrap();
        }
        net.pass_until(async || net.phase(OLD, group).await == Some(GroupPhase::Left)).await;
        net.settle_after(500).await;
        give(net.core(OLD), net.core(NEW)).await;
        net.links_new().await;
        let since = net.passed.get();
        net.is_over(OLD, NEW, HistoryState::Done).await;
        assert!(net.passed.get() - since < 30_000, "{removed}");
        assert_eq!(net.phase(NEW, group).await, Some(GroupPhase::Left));
    }
}

/// The old device offers until it is asked for a page, so an offer may come right after the pages began.
#[tokio::test]
async fn a_late_offer_does_not_set_it_back() {
    let (net, _) = GroupNet::with_past(true).await;
    net.door(false).await;
    net.links_new().await;
    give(net.core(OLD), net.core(NEW)).await;
    net.is_over(OLD, NEW, HistoryState::Finishing).await;
    // The last request of the old device was the offer.
    let reply = net.core(NEW).account.history_test_again().await.unwrap();
    assert!(reply == MailboxReply::Ok);
    net.settle().await;
    assert!(both(net.core(OLD), net.core(NEW), HistoryState::Finishing).await);
}

/// Nobody lets the new device in, so it does not wait for that without an end.
#[tokio::test]
async fn it_ends_when_nobody_lets_the_device_in() {
    let (net, _) = GroupNet::with_past(true).await;
    net.door(false).await;
    net.links_new().await;
    give(net.core(OLD), net.core(NEW)).await;
    net.is_over(OLD, NEW, HistoryState::Finishing).await;
    net.is_over(OLD, NEW, HistoryState::Done).await;
    all_is_there(net.core(OLD), net.core(NEW)).await;
}

/// Whoever founded the group has no such line, and whoever came in later has one.
#[tokio::test]
async fn the_start_line_goes_where_the_giver_has_it() {
    for founded in [true, false] {
        for comes in [Before, Between, After] {
            let (net, group) = GroupNet::with_past(founded).await;
            net.moves(group, comes).await;
            let places = net.starts(NEW, group).await;
            assert_eq!(places.len(), usize::from(!founded), "{comes:?}");
            assert_eq!(places, net.starts(OLD, group).await, "{comes:?}");
            same_history(net.core(OLD), net.core(NEW)).await;
        }
    }
}

#[tokio::test]
async fn the_start_line_stays_when_it_ended_early() {
    for comes in [Before, After] {
        let (net, group) = GroupNet::with_past(true).await;
        net.door(comes == Before).await;
        net.links_new().await;
        if comes == Before {
            net.all_in(group, &[NEW]).await;
        }
        let held = net.pause(HistoryPoint::AfterHeads).await;
        give(net.core(OLD), net.core(NEW)).await;
        let at = net.reached(held).await;
        let old = installation(net.core(OLD)).await;
        net.core(NEW).account.history().stop(old).await.unwrap();
        drop(at);
        net.is_over(OLD, NEW, HistoryState::Partial).await;
        net.door(true).await;
        net.all_in(group, &[NEW]).await;
        net.settle_after(500).await;
        assert_eq!(net.starts(NEW, group).await.len(), 1, "{comes:?}");
        // All of it comes with the next one.
        net.hands_over(OLD, NEW).await;
        assert!(net.starts(NEW, group).await.is_empty());
    }
}

/// The third device of the person came into the group later than the first one, which founded it.
#[tokio::test]
async fn two_givers_agree_on_the_start_line() {
    const LATER: usize = 2;
    for founder_first in [true, false] {
        let net = GroupNet::new(&[&[OLD, NEW, LATER], &[3]]).await;
        for n in [OLD, LATER, 3] {
            net.cut(NEW, n).await;
        }
        net.cut(OLD, LATER).await;
        net.meet(OLD, 3).await;
        let group = net.create(OLD, &[]).await;
        net.text(OLD, group, 1, "first").await;
        net.comes(group, OLD, 3).await;
        net.link(OLD, LATER).await;
        net.all_in(group, &[LATER]).await;
        net.text(OLD, group, 2, "second").await;
        net.settle_after(500).await;
        assert_eq!(net.starts(LATER, group).await.len(), 1);
        for n in [OLD, LATER] {
            net.link(n, NEW).await;
        }
        for n in [OLD, NEW, LATER] {
            net.core(n).account.mailbox_sync_now().await.unwrap();
        }
        net.all_in(group, &[NEW]).await;
        let givers = if founder_first { [OLD, LATER] } else { [LATER, OLD] };
        for (giver, starts) in givers.into_iter().zip([usize::from(!founder_first), 0]) {
            net.hands_over(giver, NEW).await;
            assert_eq!(net.starts(NEW, group).await.len(), starts, "{founder_first}");
        }
        has_all_texts(&net, OLD, NEW, group).await;
    }
}

/// The person left the group, missed a text, and came back: the line over that gap is in the middle.
async fn with_return(net: &GroupNet, group: GroupId, by: usize) {
    net.core(OLD).account.groups().leave(group).await.unwrap();
    net.pass_until(async || net.phase(OLD, group).await == Some(GroupPhase::Left)).await;
    net.settle_after(500).await;
    net.text(by, group, 60, "while away").await;
    net.settle_after(500).await;
    net.comes(group, by, OLD).await;
    net.text(by, group, 61, "back again").await;
    net.settle_after(500).await;
}

/// A new device starts every group at the top, so its line of a return is there until the old one tells.
#[tokio::test]
async fn the_line_of_a_return_stays_over_the_gap() {
    for founded in [true, false] {
        for comes in [None, Some(Before), Some(Between), Some(After)] {
            let (net, group) = GroupNet::with_past(founded).await;
            with_return(&net, group, MINA).await;
            let places = net.starts(OLD, group).await;
            assert_eq!(places.len(), 2 - usize::from(founded));
            let gap = *places.iter().max().unwrap();
            assert!(gap > 5);
            if let Some(comes) = comes {
                net.moves(group, comes).await;
            } else {
                // The new device gives its few texts first.
                net.links_new().await;
                net.all_in(group, &[NEW]).await;
                net.text(MINA, group, 62, "all are here").await;
                net.settle_after(500).await;
                net.hands_over(NEW, OLD).await;
                assert_eq!(net.starts(OLD, group).await, places);
                net.hands_over(OLD, NEW).await;
            }
            assert_eq!(net.starts(NEW, group).await, [gap], "{founded} {comes:?}");
            net.hands_over(NEW, OLD).await;
            assert_eq!(net.starts(OLD, group).await, places, "{founded} {comes:?}");
        }
    }
}

/// The new device comes into the group after a hand-over that ended early, and then gives.
#[tokio::test]
async fn a_line_after_a_stop_moves_none_on_the_old_device() {
    for returned in [false, true] {
        let (net, group) = GroupNet::with_past(false).await;
        if returned {
            with_return(&net, group, MINA).await;
        }
        let places = net.starts(OLD, group).await;
        net.door(false).await;
        net.links_new().await;
        let held = net.pause(HistoryPoint::AfterHeads).await;
        give(net.core(OLD), net.core(NEW)).await;
        let at = net.reached(held).await;
        let old = installation(net.core(OLD)).await;
        net.core(NEW).account.history().stop(old).await.unwrap();
        drop(at);
        net.is_over(OLD, NEW, HistoryState::Partial).await;
        net.door(true).await;
        net.all_in(group, &[NEW]).await;
        net.text(MINA, group, 62, "all are here").await;
        net.settle_after(500).await;
        net.hands_over(NEW, OLD).await;
        assert_eq!(net.starts(OLD, group).await, places, "{returned}");
        net.hands_over(OLD, NEW).await;
        assert_eq!(net.starts(NEW, group).await.first(), places.first(), "{returned}");
    }
}

/// The third device of the person came into the group after the return.
#[tokio::test]
async fn two_givers_agree_on_the_line_of_a_return() {
    const LATER: usize = 2;
    for old_first in [true, false] {
        let net = GroupNet::new(&[&[OLD, NEW, LATER], &[3]]).await;
        for n in [OLD, LATER, 3] {
            net.cut(NEW, n).await;
        }
        net.cut(OLD, LATER).await;
        net.meet(OLD, 3).await;
        let group = net.create(OLD, &[]).await;
        net.comes(group, OLD, 3).await;
        for id in 1..=6 {
            net.text(3, group, id, "past").await;
            net.settle_after(500).await;
        }
        with_return(&net, group, 3).await;
        let gap = net.starts(OLD, group).await;
        net.link(OLD, LATER).await;
        net.all_in(group, &[LATER]).await;
        net.text(3, group, 62, "all are here").await;
        net.settle_after(500).await;
        for n in [OLD, LATER] {
            net.link(n, NEW).await;
        }
        for n in [OLD, NEW, LATER] {
            net.core(n).account.mailbox_sync_now().await.unwrap();
        }
        net.all_in(group, &[NEW]).await;
        let givers = if old_first { [OLD, LATER] } else { [LATER, OLD] };
        for giver in givers {
            net.hands_over(giver, NEW).await;
        }
        assert_eq!(net.starts(NEW, group).await, gap, "{old_first}");
        net.hands_over(NEW, OLD).await;
        net.hands_over(NEW, LATER).await;
        for n in [OLD, LATER] {
            assert_eq!(net.starts(n, group).await, gap, "{old_first} {n}");
        }
    }
}
async fn has_all_texts(net: &GroupNet, of: usize, n: usize, group: GroupId) {
    assert_eq!(net.texts(n, group).await, net.texts(of, group).await);
}

#[tokio::test]
async fn a_later_stay_gets_its_own_start_line() {
    let (net, group) = GroupNet::with_past(false).await;
    net.moves(group, Before).await;
    let first = net.starts(OLD, group).await;
    assert_eq!(net.starts(NEW, group).await, first);
    net.core(OLD).account.groups().leave(group).await.unwrap();
    net.pass_until(async || {
        let left = Some(GroupPhase::Left);
        net.phase(OLD, group).await == left && net.phase(NEW, group).await == left
    })
    .await;
    net.settle_after(500).await;
    let away = net.text(MINA, group, 60, "while away").await;
    net.settle_after(500).await;
    net.comes(group, MINA, OLD).await;
    net.all_in(group, &[NEW]).await;
    net.settle_after(500).await;
    let starts = net.starts(NEW, group).await;
    assert_eq!(starts.len(), 2);
    assert!(starts.contains(&first[0]));
    assert!(!net.shows(NEW, away).await);
}

/// Mina's group: people come, go, are taken out, and it is renamed, before and after the new device is
/// in it.
#[tokio::test]
async fn lines_and_names_are_the_same() {
    for comes in [Before, Between, After] {
        let (net, group) = GroupNet::with_past(true).await;
        let groups = net.core(OLD).account.groups();
        let jun = net.id(JUN).peer;
        net.comes(group, OLD, JUN).await;
        net.text(JUN, group, 20, "jun was here").await;
        net.settle_after(500).await;
        net.core(JUN).account.groups().leave(group).await.unwrap();
        net.pass_until(async || net.phase(JUN, group).await == Some(GroupPhase::Left)).await;
        net.settle_after(500).await;
        net.comes(group, OLD, JUN).await;
        groups.remove(group, jun).await.unwrap();
        net.settle_after(500).await;
        groups.rename(group, "climbing".into()).await.unwrap();
        net.settle_after(500).await;
        if comes == Before {
            // What happens once the new device is in, and before it knows of what was.
            net.links_new().await;
            net.all_in(group, &[NEW]).await;
            net.settle_after(500).await;
        }
        groups.rename(group, "swimming".into()).await.unwrap();
        net.comes(group, OLD, JUN).await;
        net.text(JUN, group, 21, "back again").await;
        net.settle_after(500).await;
        net.moves(group, comes).await;
        let (old, new) = (net.all_of(OLD, group).await, net.all_of(NEW, group).await);
        assert_eq!(new, old, "{comes:?}");
        for (kind, times) in [
            (MessageKind::Joined, 4),
            (MessageKind::Left, 1),
            (MessageKind::Removed, 1),
            (MessageKind::Renamed, 2),
            (MessageKind::Start, 0),
        ] {
            assert_eq!(new.iter().filter(|m| m.0 == kind).count(), times, "{kind:?}");
        }
        let names = async |n| {
            let view = net.view(n, group).await.unwrap();
            let former = view.former.into_iter().map(|f| (f.peer, f.name));
            let members = view.members.into_iter().map(|m| (m.peer, m.name));
            former.chain(members).collect::<BTreeMap<_, _>>()
        };
        assert_eq!(names(NEW).await, names(OLD).await);
    }
}

/// A line that says what this device cannot open belongs to the history too.
#[tokio::test]
async fn a_line_over_missing_texts_comes_once() {
    let (net, group) = GroupNet::with_past(true).await;
    // As `missed::note` writes it.
    let me: String = net.id(OLD).peer.0.iter().map(|b| format!("{b:02x}")).collect();
    let id: String = group.0.iter().map(|b| format!("{b:02x}")).collect();
    let gap = format!(
        "INSERT INTO message SELECT X'{id}',X'{me}',zeroblob(32),X'{}',lamport_max+1,zeroblob(32),zeroblob(32),{WALL},{WALL},'me',0,1,NULL,NULL,1,0,NULL,NULL,X'',7 FROM conversation WHERE id=X'{id}'",
        "ab".repeat(16)
    );
    net.store(OLD).sql(&gap).await.unwrap();
    let up = format!("UPDATE conversation SET lamport_max=lamport_max+1 WHERE id=X'{id}'");
    net.store(OLD).sql(&up).await.unwrap();
    net.moves(group, Between).await;
    same_history(net.core(OLD), net.core(NEW)).await;
    let gaps = net.lines(NEW, group).await.into_iter();
    assert_eq!(gaps.filter(|kind| *kind == MessageKind::Gap).count(), 1);
}

/// The person left before the new device was linked. That one hears of it from the list of the old one's
/// groups, or (`forgotten`) from the head alone, when the old one has no word of the leave either.
#[tokio::test]
async fn a_left_group_can_be_joined_again() {
    for forgotten in [false, true] {
        let (mut net, group) = GroupNet::with_past(false).await;
        net.core(OLD).account.groups().leave(group).await.unwrap();
        net.pass_until(async || net.phase(OLD, group).await == Some(GroupPhase::Left)).await;
        net.settle_after(500).await;
        if forgotten {
            for table in ["group_change", "group_entry"] {
                net.store(OLD).sql(&format!("DELETE FROM {table}")).await.unwrap();
            }
            net.stop(OLD).await;
            net.open(OLD).await;
            net.link(OLD, MINA).await;
        }
        net.links_new().await;
        net.hands_over(OLD, NEW).await;
        assert_eq!(net.lines(NEW, group).await, net.lines(OLD, group).await);
        assert_eq!(net.starts(NEW, group).await, net.starts(OLD, group).await);
        assert_eq!(net.starts(NEW, group).await.len(), 1);
        assert_eq!(net.phase(NEW, group).await, Some(GroupPhase::Left));
        let past = net.texts(OLD, group).await;
        assert_eq!(net.texts(NEW, group).await, past);

        net.comes(group, MINA, NEW).await;
        assert_eq!(net.phase(NEW, group).await, Some(GroupPhase::Member));
        net.text(MINA, group, 70, "welcome back").await;
        net.settle_after(500).await;
        let now = net.texts(NEW, group).await;
        assert_eq!(now, [past, vec!["welcome back".into()]].concat());
    }
}

/// It takes no position in the group from the history, and tells one once the person reads.
#[tokio::test]
async fn read_sharing_tells_nothing_of_history() {
    for comes in [Before, After] {
        let (net, group) = GroupNet::with_past(true).await;
        net.share_read(NEW).await;
        net.moves(group, comes).await;
        net.go_on(12).await;
        assert_eq!(net.own_reads(NEW, group).await, 0, "{comes:?}");
        let key = net.text(MINA, group, 50, "new").await;
        net.pass_until(async || net.shows(NEW, key).await).await;
        let lamport = message(net.core(NEW), key).await.unwrap().lamport;
        let groups = net.core(NEW).account.groups();
        groups.mark_read(group, lamport).await.unwrap();
        net.go_on(12).await;
        assert_eq!(net.own_reads(NEW, group).await, 1, "{comes:?}");
        let read_by = message(net.core(MINA), key).await.unwrap().read_by;
        assert_eq!(read_by, 1);
    }
}

/// The old device founds a group, or comes into one, while it hands over.
#[tokio::test]
async fn a_group_that_begins_meanwhile_is_joined() {
    for founded in [true, false] {
        for point in [HistoryPoint::AfterHeads, HistoryPoint::AfterStore] {
            let (net, first) = GroupNet::with_past(true).await;
            net.links_new().await;
            net.all_in(first, &[NEW]).await;
            let held = net.pause(point).await;
            give(net.core(OLD), net.core(NEW)).await;
            let at = net.reached(held).await;
            // The new device cannot hear of it before the pages go on.
            net.cut(OLD, NEW).await;
            net.cut(NEW, MINA).await;
            let (founder, guest) = if founded { (OLD, MINA) } else { (MINA, OLD) };
            let group = net.create(founder, &[]).await;
            net.text(founder, group, 30, "begun").await;
            net.settle_after(500).await;
            net.comes(group, founder, guest).await;
            net.text(OLD, group, 31, "meanwhile").await;
            net.settle_after(500).await;
            drop(at);
            net.links_new().await;
            net.is_over(OLD, NEW, HistoryState::Done).await;
            net.all_in(group, &[NEW]).await;
            net.settle_after(500).await;
            same_history(net.core(OLD), net.core(NEW)).await;
            assert_eq!(net.phase(NEW, group).await, Some(GroupPhase::Member));
        }
    }
}

/// The new device knows how far the group is, and has none of its last texts yet, when the old one says
/// what was read there.
#[tokio::test]
async fn what_was_read_on_the_giver_comes_in_read() {
    for comes in [Before, Between] {
        let (net, group) = GroupNet::with_past(true).await;
        net.share_read(OLD).await;
        net.door(comes == Before).await;
        net.links_new().await;
        if comes == Before {
            net.all_in(group, &[NEW]).await;
        }
        let held = net.pause(HistoryPoint::AfterHeads).await;
        give(net.core(OLD), net.core(NEW)).await;
        let at = net.reached(held).await;
        net.door(true).await;
        net.all_in(group, &[NEW]).await;
        net.settle_after(500).await;
        // Mina's text gets to the old device alone, and the word that it is read there comes first.
        net.cut(NEW, MINA).await;
        net.cut(NEW, OLD).await;
        let key = net.text(MINA, group, 40, "read there").await;
        net.settle_after(500).await;
        let look = async |n| net.store(n).group_look(group).await.unwrap();
        let lamport = message(net.core(OLD), key).await.unwrap().lamport;
        let groups = net.core(OLD).account.groups();
        groups.mark_read(group, lamport).await.unwrap();
        net.go_on(6).await;
        let read = look(OLD).await.newest_read.unwrap();
        let bodies = net.store(OLD).group_bodies(group, net.id(NEW), &[read]).await.unwrap();
        let store = net.store(NEW);
        store.group_take(group, net.id(OLD), &bodies[0], WALL).await.unwrap();
        net.reread(group, &[NEW]).await;
        let before = net.alerts(NEW, group);
        net.links_new().await;
        net.pass_until(async || net.shows(NEW, key).await).await;
        assert_eq!(look(NEW).await.unread, 0, "{comes:?}");
        drop(at);
        net.is_over(OLD, NEW, HistoryState::Done).await;
        net.settle_after(500).await;
        assert_eq!(look(NEW).await.unread, look(OLD).await.unread, "{comes:?}");
        assert_eq!(net.alerts(NEW, group), before, "{comes:?}");
    }
}

/// Jun has an older app, and starts at the top of the group. What the person read on the old device before
/// says nothing of it.
#[tokio::test]
async fn the_first_text_of_a_newcomer_alerts() {
    for is_over in [true, false] {
        let (net, group) = GroupNet::with_past(true).await;
        net.share_read(OLD).await;
        net.door(false).await;
        net.links_new().await;
        let held = net.pause(HistoryPoint::AfterHeads).await;
        give(net.core(OLD), net.core(NEW)).await;
        let mut at = Some(net.reached(held).await);
        net.door(true).await;
        net.all_in(group, &[NEW]).await;
        net.settle_after(500).await;
        let shown = page(net.core(OLD), group).await.into_iter();
        let last = shown.map(|m| m.lamport).max().unwrap();
        let groups = net.core(OLD).account.groups();
        groups.mark_read(group, last).await.unwrap();
        net.go_on(12).await;
        if is_over {
            at.take();
            net.is_over(OLD, NEW, HistoryState::Done).await;
        }
        let before = [OLD, NEW].map(|n| net.alerts(n, group));
        net.comes(group, OLD, JUN).await;
        net.older_app(JUN, group).await;
        let key = net.text(JUN, group, 60, "hello").await;
        net.pass_until(async || net.shows(OLD, key).await).await;
        assert!(message(net.core(OLD), key).await.unwrap().lamport < last);
        at.take();
        net.is_over(OLD, NEW, HistoryState::Done).await;
        net.pass_until(async || net.shows(NEW, key).await).await;
        net.settle_after(500).await;
        for (n, before) in [OLD, NEW].into_iter().zip(before) {
            let unread = net.store(n).group_look(group).await.unwrap().unread;
            let alerts = net.alerts(n, group) - before;
            assert_eq!((unread, alerts), (1, 1), "{is_over} {n}");
        }
    }
}

/// What the person writes on the new device goes below everything, also if a line of the group comes to
/// it by the group first.
#[tokio::test]
async fn a_text_written_meanwhile_is_at_the_bottom() {
    for comes in [Before, Between] {
        let (net, group) = GroupNet::with_past(true).await;
        net.door(comes == Before).await;
        net.links_new().await;
        if comes == Before {
            net.all_in(group, &[NEW]).await;
        }
        let held = net.pause(HistoryPoint::AfterHeads).await;
        give(net.core(OLD), net.core(NEW)).await;
        let at = net.reached(held).await;
        net.door(true).await;
        net.all_in(group, &[NEW]).await;
        let key = net.text(NEW, group, 41, "written meanwhile").await;
        drop(at);
        net.is_over(OLD, NEW, HistoryState::Done).await;
        net.pass_until(async || net.shows(OLD, key).await).await;
        for n in [OLD, NEW] {
            let last = net.all_of(n, group).await.pop().unwrap();
            assert_eq!(last.1, "written meanwhile", "{comes:?}");
        }
    }
}

/// The new device writes before it has keys, once before the history and once after it.
#[tokio::test]
async fn texts_from_before_the_keys_stand_below_the_history() {
    let (net, group) = GroupNet::with_past(true).await;
    net.door(false).await;
    net.links_new().await;
    let person = net.id(NEW).peer;
    net.pass_until(async || {
        let view = net.view(NEW, group).await;
        view.is_some_and(|view| view.members.iter().any(|member| member.peer == person))
    })
    .await;
    net.text(NEW, group, 41, "before the history").await;
    give(net.core(OLD), net.core(NEW)).await;
    net.pass_until(async || net.all_of(NEW, group).await.len() > 6).await;
    net.text(NEW, group, 42, "after the history").await;
    assert!(!net.is_in(NEW, group).await);
    net.door(true).await;
    net.all_in(group, &[NEW]).await;
    net.is_over(OLD, NEW, HistoryState::Done).await;
    let key = net.text(NEW, group, 43, "with keys").await;
    for n in [OLD, MINA] {
        net.pass_until(async || net.shows(n, key).await).await;
    }
    net.settle_after(500).await;
    for n in [OLD, NEW, MINA] {
        let shown = net.all_of(n, group).await;
        let last: Vec<_> = shown[shown.len() - 3..].iter().map(|line| &*line.1).collect();
        assert_eq!(last, ["before the history", "after the history", "with keys"], "{n}");
    }
}

/// The new device writes before the hand-over, which brings the line that Mina came. She was in long before
/// that text, so it is for her.
#[tokio::test]
async fn a_line_of_the_history_makes_no_text_one_written_alone() {
    let (net, group) = GroupNet::with_past(true).await;
    net.door(false).await;
    net.links_new().await;
    net.settle_after(500).await;
    let key = net.text(NEW, group, 50, "to Mina").await;
    net.hands_over(OLD, NEW).await;
    net.door(true).await;
    net.all_in(group, &[NEW]).await;
    net.pass_until(async || net.shows(MINA, key).await).await;
}

/// The same with a text that only the old device has when the line comes. Mina has gone on so far by then
/// that it has to be sealed again.
#[tokio::test]
async fn a_line_of_the_history_keeps_no_text_from_being_sealed_again() {
    let (net, group) = GroupNet::with_past(true).await;
    net.link(OLD, NEW).await;
    net.all_in(group, &[NEW]).await;
    net.cut(OLD, MINA).await;
    let key = net.text(NEW, group, 50, "to Mina").await;
    net.pass_until(async || net.shows(OLD, key).await).await;
    net.hands_over(OLD, NEW).await;
    for _ in 0..11 {
        let store = net.store(MINA);
        let made = store.group_make(group, None, &[], &[], &[], WALL).await;
        made.unwrap();
    }
    net.reread(group, &[MINA]).await;
    net.link(OLD, MINA).await;
    net.pass_until(async || net.shows(MINA, key).await).await;
}

/// The warning on the old device counts what somebody else is still to get, and not what the person wrote
/// alone, also in a group that is still theirs alone.
#[tokio::test]
async fn a_text_written_alone_is_not_unsent() {
    let (net, group) = GroupNet::with_past(true).await;
    let own = net.create(OLD, &[]).await;
    net.text(OLD, own, 70, "to myself").await;
    net.settle_after(500).await;
    net.moves(group, After).await;
    let unsent = async || {
        let give = handover(net.core(OLD), HistoryRole::Give, net.core(NEW));
        give.await.unwrap().unsent
    };
    net.go_on(15).await;
    assert_eq!(unsent().await, 0);
    net.cut(OLD, MINA).await;
    net.cut(NEW, MINA).await;
    net.text(OLD, group, 71, "to Mina").await;
    net.pass_until(async || unsent().await == 1).await;
    net.link(OLD, MINA).await;
    net.pass_until(async || unsent().await == 0).await;
}

#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! An invite reaches a device that could not open its message: this account's devices give each other
//! the open ones (M9 design 8.2). Core 0 invites, 1 is the guest's computer and 2 the guest's phone.
include!("support/group_people.rs");
use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use push_wire::BASE64URL_NOPAD;
use tower::ServiceExt;
include!("support/queue_server.rs");
use chat_core::NotifyItem;
use chat_core::group_fixture::OpenInvite;

const COMPUTER: usize = 1;
const PHONE: usize = 2;

impl GroupNet {
    /// Two devices of one account hold a session, or two of contacts. The device of the account with more
    /// devices dials then, so no other one is dialed.
    async fn near(&self, a: usize, b: usize) {
        if self.id(a).peer == self.id(b).peer {
            return self.link(a, b).await;
        }
        self.mend(a, b).await;
        link(self.core(a), self.core(b)).await;
        let devices = |n: usize| {
            let own = self
                .cores
                .iter()
                .filter(|core| core.account == self.cores[n].account);
            own.count()
        };
        let (from, to) = if devices(b) == 1 { (a, b) } else { (b, a) };
        self.until(async || {
            let _ = self
                .core(from)
                .account
                .connect_account(self.id(to).peer)
                .await;
            self.linked(a, b).await
        })
        .await;
    }
    /// The guest's devices know the inviter, and only the computer is linked with it.
    async fn guest(contacts: &[usize]) -> Self {
        let net = Self::new(&[&[0], &[COMPUTER, PHONE]]).await;
        for core in net.on() {
            core.account.intro_test_hold(true).await.unwrap();
        }
        befriend(net.core(0), net.core(COMPUTER)).await;
        for n in contacts {
            befriend(net.core(*n), net.core(0)).await;
        }
        net.near(0, COMPUTER).await;
        net
    }
    /// Until the computer has an invite that the phone cannot open, as it is not in the 1:1 group.
    async fn invite_without_the_phone(&self) -> (GroupId, MessageKey) {
        let group = self.create(0, &[COMPUTER]).await;
        let key = self.invite_at(COMPUTER, 0).await;
        self.settle_after(200).await;
        assert!(self.invites(PHONE, 0).await.is_empty());
        let direct = key.conversation;
        assert!(!agreed(self.core(0), self.core(PHONE), direct).await);
        (group, key)
    }
    fn notices(&self, n: usize, of: ConversationId) -> Vec<NotifyItem> {
        let events = self.core(n).events.0.lock().unwrap();
        let items = events.iter().filter_map(|event| match event {
            CoreEvent::Notify { items } => Some(items.clone()),
            _ => None,
        });
        let items = items.flatten().filter(|item| item.conversation == of);
        items.collect()
    }
    fn alerts(&self, n: usize, of: ConversationId) -> u32 {
        let notices = self.notices(n, of);
        notices.iter().map(|item| item.new_messages).sum()
    }
    async fn unread(&self, n: usize, of: ConversationId) -> u64 {
        let messages = self.core(n).account.messages();
        let shown = messages.list_conversations(None, 50).await.unwrap().items;
        shown.iter().find(|c| c.id == of).map_or(0, |c| c.unread)
    }
    /// The phone shows the invite as the computer does, and alerted for it once.
    async fn shows_once(&self, key: MessageKey) {
        assert_eq!(self.invites(PHONE, 0).await, [key]);
        let (here, there) = (self.card(PHONE, key).await, self.card(COMPUTER, key).await);
        assert!(here == there && here.state == InviteState::Open);
        assert_eq!((here.title.as_str(), here.count), ("hiking", 1));
        let (here, there) = (
            message(self.core(PHONE), key),
            message(self.core(COMPUTER), key),
        );
        let (here, there) = (here.await.unwrap(), there.await.unwrap());
        assert_eq!(
            (here.lamport, here.sent_at_ms),
            (there.lamport, there.sent_at_ms)
        );
        assert_eq!((here.outgoing, here.kind), (false, MessageKind::Invite));
        assert_eq!(self.unread(PHONE, key.conversation).await, 1);
        assert_eq!(self.alerts(PHONE, key.conversation), 1);
        let shown = self.notices(PHONE, key.conversation).remove(0).preview;
        assert_eq!(shown.as_deref(), Some("그룹 초대: \u{2068}hiking\u{2069}"));
    }
    /// The frames with invites that `from` sent to `to`.
    async fn offers(&self, from: usize, to: usize) -> Vec<Vec<OpenInvite>> {
        let asked = self.asked(from, to).await.into_iter();
        let offers = asked.filter_map(|frame| match frame {
            GroupFrame::Offers(offers) => Some(offers),
            _ => None,
        });
        offers.collect()
    }
}

/// The phone comes into the 1:1 group after the invite.
#[tokio::test]
async fn an_invite_from_before_the_phone_came_gets_to_it() {
    for (with_sender, mailbox, queue) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, false, true),
    ] {
        let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
        let _server = queue_server(&net.backend);
        if mailbox {
            let account = &net.core(COMPUTER).account;
            account.set_mailbox(true).await.unwrap();
        }
        if queue {
            for core in net.on() {
                configure(core, QUEUE_URL);
                core.account
                    .set_queue_mode(QueueMode::Always)
                    .await
                    .unwrap();
            }
        }
        let (group, key) = net.invite_without_the_phone().await;
        if with_sender {
            net.near(0, PHONE).await;
        }
        net.near(COMPUTER, PHONE).await;
        net.pass_until(async || !net.invites(PHONE, 0).await.is_empty())
            .await;
        net.go_on(30).await;
        net.shows_once(key).await;

        // Reading it there counts as reading any other message.
        let messages = net.core(PHONE).account.messages();
        enable_read_sharing(net.core(PHONE)).await;
        messages
            .mark_read(key.conversation, vec![key])
            .await
            .unwrap();
        if !with_sender {
            net.near(0, PHONE).await;
        }
        net.pass_until(async || {
            let sent = message(net.core(0), key).await.unwrap();
            sent.state == DeliveryState::Read
        })
        .await;
        // The answer from the phone counts, and the computer hears of it.
        assert_eq!(net.accept(PHONE, key).await, group);
        net.all_in(group, &[0, COMPUTER, PHONE]).await;
        let joined = InviteState::Joined;
        for n in [COMPUTER, PHONE] {
            assert!(net.card(n, key).await.state == joined);
            assert_eq!(net.alerts(n, key.conversation), 1);
        }
    }
}

/// The invite comes while the phone is linked with the computer and the inviter does not know the phone.
#[tokio::test]
async fn an_invite_that_comes_while_the_phone_is_there_gets_to_it() {
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    net.near(COMPUTER, PHONE).await;
    net.settle_after(500).await;
    net.create(0, &[COMPUTER]).await;
    let key = net.invite_at(COMPUTER, 0).await;
    net.pass_until(async || !net.invites(PHONE, 0).await.is_empty())
        .await;
    net.go_on(30).await;
    net.shows_once(key).await;
    // Only what is new was given.
    net.create(0, &[COMPUTER]).await;
    net.pass_until(async || net.invites(PHONE, 0).await.len() == 2)
        .await;
    net.go_on(30).await;
    assert_eq!(net.alerts(PHONE, key.conversation), 2);
    let offers = net.offers(COMPUTER, PHONE).await;
    assert_eq!(offers.iter().map(Vec::len).collect::<Vec<_>>(), [1, 1]);
}

/// The phone does not know the inviter yet. The contact comes later in the same session, or while the
/// phone is not linked.
#[tokio::test]
async fn an_invite_waits_for_the_contact() {
    for same_session in [true, false] {
        let net = GroupNet::guest(&[COMPUTER]).await;
        let (_, key) = net.invite_without_the_phone().await;
        // Else the contact comes with the 1:1 group.
        net.core(COMPUTER)
            .account
            .mls_test_hold_delivery(true)
            .await
            .unwrap();
        net.near(COMPUTER, PHONE).await;
        net.pass_until(async || !net.offers(COMPUTER, PHONE).await.is_empty())
            .await;
        net.go_on(10).await;
        assert!(net.core(PHONE).account.contacts().await.unwrap().is_empty());
        assert_eq!(net.alerts(PHONE, key.conversation), 0);
        if !same_session {
            net.cut(COMPUTER, PHONE).await;
        }
        befriend(net.core(PHONE), net.core(0)).await;
        if !same_session {
            net.near(COMPUTER, PHONE).await;
        }
        net.pass_until(async || !net.invites(PHONE, 0).await.is_empty())
            .await;
        net.go_on(10).await;
        net.shows_once(key).await;
    }
}

/// The invite comes to the phone by its own log, by the inviter's copy, and as an open one.
#[tokio::test]
async fn whichever_way_an_invite_comes_it_alerts_once() {
    for own_first in [true, false] {
        let mut net = GroupNet::new(&[&[0], &[COMPUTER, PHONE]]).await;
        net.near(COMPUTER, PHONE).await;
        net.meet(0, COMPUTER).await;
        net.near(0, PHONE).await;
        net.direct(0, COMPUTER).await;
        net.settle_after(500).await;
        net.stop(PHONE).await;
        net.create(0, &[COMPUTER]).await;
        let key = net.invite_at(COMPUTER, 0).await;
        net.settle_after(200).await;
        net.open(PHONE).await;
        let ways = if own_first {
            [COMPUTER, 0]
        } else {
            [0, COMPUTER]
        };
        for from in ways {
            net.near(from, PHONE).await;
            net.go_on(20).await;
        }
        net.shows_once(key).await;
    }
}

/// An answer on one device stays, whatever the other one says.
#[tokio::test]
async fn an_answered_invite_stays_as_it_is() {
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    let (_, first) = net.invite_without_the_phone().await;
    net.near(COMPUTER, PHONE).await;
    net.pass_until(async || !net.invites(PHONE, 0).await.is_empty())
        .await;
    // Declined on the computer, and open on the phone, which says so when they meet again.
    let groups = net.core(COMPUTER).account.groups();
    groups.decline(first).await.unwrap();
    net.cut(COMPUTER, PHONE).await;
    net.near(COMPUTER, PHONE).await;
    net.pass_until(async || !net.offers(PHONE, COMPUTER).await.is_empty())
        .await;
    net.go_on(10).await;
    assert!(net.card(COMPUTER, first).await.state == InviteState::Declined);
    assert!(net.card(PHONE, first).await.state == InviteState::Open);
    for n in [COMPUTER, PHONE] {
        assert_eq!(net.alerts(n, first.conversation), 1);
    }

    // Accepted on the computer. The phone hears of that and then of the invite, say from a third
    // device.
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    let (group, key) = net.invite_without_the_phone().await;
    let open = net.store(COMPUTER).group_offers(WALL).await.unwrap();
    net.accept(COMPUTER, key).await;
    net.near(COMPUTER, PHONE).await;
    net.all_in(group, &[0, COMPUTER, PHONE]).await;
    for offer in open {
        let taken = net.store(PHONE).group_take_offer(offer, WALL).await;
        assert!(!taken.unwrap());
    }

    // One that was declined before the phone came is not given.
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    let (_, key) = net.invite_without_the_phone().await;
    let groups = net.core(COMPUTER).account.groups();
    groups.decline(key).await.unwrap();
    net.near(COMPUTER, PHONE).await;
    net.go_on(20).await;
    assert!(net.invites(PHONE, 0).await.is_empty());
}

/// What was read on the computer is not new on the phone, and what is over does not come.
#[tokio::test]
async fn a_read_invite_does_not_alert_and_an_expired_one_does_not_come() {
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    let (_, key) = net.invite_without_the_phone().await;
    let messages = net.core(COMPUTER).account.messages();
    messages
        .mark_read(key.conversation, vec![key])
        .await
        .unwrap();
    net.near(COMPUTER, PHONE).await;
    net.pass_until(async || !net.invites(PHONE, 0).await.is_empty())
        .await;
    net.go_on(10).await;
    assert_eq!(net.unread(PHONE, key.conversation).await, 0);
    assert_eq!(net.alerts(PHONE, key.conversation), 0);

    // In the databases, as the account records do not last for as long as an invite.
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    let (_, key) = net.invite_without_the_phone().await;
    let (computer, phone) = (net.store(COMPUTER), net.store(PHONE));
    let ends = net.card(COMPUTER, key).await.expires_at_ms;
    assert!(computer.group_offers(ends).await.unwrap().is_empty());
    let open = computer.group_offers(ends - 1).await.unwrap().remove(0);
    let taken = async |wall| phone.group_take_offer(open.clone(), wall).await.unwrap();
    assert!(!taken(ends).await);
    assert!(taken(ends - 1).await);
    assert!(!taken(ends - 1).await);
}

/// An invite that this account sent shows on its other device, so that knows whom to wait for.
#[tokio::test]
async fn a_sent_invite_shows_on_an_own_device_that_came_later() {
    let net = GroupNet::new(&[&[COMPUTER - 1, PHONE - 1], &[2]]).await;
    for core in net.on() {
        core.account.intro_test_hold(true).await.unwrap();
    }
    befriend(net.core(2), net.core(0)).await;
    for n in [0, 1] {
        befriend(net.core(n), net.core(2)).await;
    }
    net.near(0, 2).await;
    let group = net.create(0, &[2]).await;
    let key = net.invite_at(2, 0).await;
    net.settle_after(200).await;
    // Another one that did not go out is not given.
    net.cut(0, 2).await;
    net.create(0, &[2]).await;
    assert_eq!(net.store(0).group_offers(WALL).await.unwrap().len(), 1);
    net.near(0, 1).await;
    net.all_in(group, &[1]).await;
    let guest = net.id(2).peer;
    net.pass_until(async || {
        let view = net.view(1, group).await.unwrap();
        view.invited == [guest]
    })
    .await;
    let shown = message(net.core(1), key).await.unwrap();
    assert!(shown.outgoing && shown.state != DeliveryState::Queued);
    net.go_on(10).await;
    assert_eq!(net.alerts(1, key.conversation), 0);
    assert_eq!(net.unread(1, key.conversation).await, 0);
}

/// Two devices with the same open invite tell each other once in a session, and those without any
/// say nothing.
#[tokio::test]
async fn devices_with_the_same_invites_say_so_once() {
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    net.near(COMPUTER, PHONE).await;
    net.go_on(5).await;
    for (from, to) in [(COMPUTER, PHONE), (PHONE, COMPUTER)] {
        assert!(net.asked(from, to).await.is_empty());
        assert!(!net.trace(from).await.queries.contains(&net.id(to)));
    }
    net.create(0, &[COMPUTER]).await;
    net.pass_until(async || !net.invites(PHONE, 0).await.is_empty())
        .await;
    net.cut(COMPUTER, PHONE).await;
    let before = [
        net.offers(COMPUTER, PHONE).await,
        net.offers(PHONE, COMPUTER).await,
    ];
    net.near(COMPUTER, PHONE).await;
    net.go_on(120).await;
    let after = [
        net.offers(COMPUTER, PHONE).await,
        net.offers(PHONE, COMPUTER).await,
    ];
    for (before, after) in before.iter().zip(&after) {
        assert_eq!(after.len(), before.len() + 1);
    }
}

/// An invite is given again if the other device could not take it, or what came before it.
#[tokio::test]
async fn a_busy_device_gets_the_invite_again() {
    for (busy, times) in [(0, 1), (1, 2)] {
        let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
        let (_, key) = net.invite_without_the_phone().await;
        let phone = &net.core(PHONE).account;
        phone.group_test_busy_after(busy).await.unwrap();
        net.near(COMPUTER, PHONE).await;
        net.pass_until(async || !net.invites(PHONE, 0).await.is_empty())
            .await;
        net.go_on(30).await;
        net.shows_once(key).await;
        assert_eq!(net.offers(COMPUTER, PHONE).await.len(), times);
    }
}

/// Only an own device may say which invites there are, and it can give no false one.
#[tokio::test]
async fn nobody_else_gives_an_invite_and_a_false_one_is_not_taken() {
    let net = GroupNet::guest(&[COMPUTER, PHONE]).await;
    net.invite_without_the_phone().await;
    let good = net
        .store(COMPUTER)
        .group_offers(WALL)
        .await
        .unwrap()
        .remove(0);
    let give = async |from: usize, offer: &OpenInvite| {
        let frame = GroupFrame::Offers(vec![offer.clone()]).encode();
        let account = &net.core(from).account;
        let reply = account.group_test_exchange(net.id(PHONE), frame.to_vec());
        let (kind, inner) = opened(&reply.await.unwrap());
        assert_eq!(kind, 19);
        GroupReply::decode(&inner).unwrap()
    };
    net.near(0, PHONE).await;
    assert!(give(0, &good).await == GroupReply::Refused);
    net.go_on(5).await;
    assert!(net.invites(PHONE, 0).await.is_empty());

    let invite = |by: usize, to: usize, group, ends| {
        let to = net.id(to).peer;
        change_bytes(&net.person(by).invite_until(group, to, ends))
    };
    let (elsewhere, soon) = (ConversationId([7; 32]), WALL + DAY);
    let direct = conversation(net.core(PHONE), net.core(0)).await;
    let false_ones = [
        // To somebody else, by somebody else, good for too long, and for a 1:1 conversation.
        invite(0, 0, elsewhere, soon),
        invite(PHONE, PHONE, elsewhere, soon),
        invite(0, PHONE, elsewhere, WALL + 60 * DAY),
        invite(0, PHONE, direct, soon),
        vec![7; 40],
    ];
    let offers = false_ones.map(|invite| OpenInvite {
        invite,
        ..good.clone()
    });
    let store = net.store(PHONE);
    for (n, offer) in offers.into_iter().enumerate() {
        assert!(store.group_take_offer(offer, WALL).await.is_err(), "{n}");
    }
    // One that the phone itself sent, which would be here.
    let own = OpenInvite {
        sender: net.id(PHONE),
        invite: invite(PHONE, 0, elsewhere, soon),
        ..good.clone()
    };
    assert!(!store.group_take_offer(own, WALL).await.unwrap());
    let fine = OpenInvite {
        invite: invite(0, PHONE, elsewhere, soon),
        ..good
    };
    assert!(store.group_take_offer(fine, WALL).await.unwrap());
}

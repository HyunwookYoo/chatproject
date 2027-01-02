#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! The contact's device B2 is out, and A2, my PC, is a mailbox that may not know it yet. What A1, my phone,
//! hands to A2 never shows on B2, and the contact's other device B1 gets it once.
include!("support/contact_network.rs");

async fn has(f: &Fixture, key: MessageKey) -> bool {
    message(f, key).await.is_some()
}

/// B1 and B2 are off and B2 is revoked. Nobody has seen the new list.
struct Scene {
    a1: Fixture,
    a2: Fixture,
    b1: Fixture,
    b2: Fixture,
    net: Arc<Backend>,
    conv: ConversationId,
}

impl Scene {
    async fn new() -> Self {
        let (devices, net, conv) = four().await;
        Self::of(devices, net, conv, record(B, &[B1], 1)).await
    }

    /// Everybody has a queue on the server. The lists are good for a week, as the queues need it.
    async fn with_queues() -> (Self, Arc<FakeQueueServer>) {
        let list = |devices: &[u8], at: u64| packet(B, devices, B, at, at + 604_800, at * 1_000_000);
        let rb = list(&[B1, B2], NOW + 200);
        let (mut a, b1, net, conv) = accounts_with(&[A1, A2], week_record(A, &[A1, A2]), rb.clone()).await;
        let (a1, a2) = (a.remove(0), a.remove(0));
        let b2 = device(B, B2, &rb, &net).await;
        for f in [&b1, &a1, &a2] {
            link(&b2, f).await;
        }
        befriend(&b2, &a1).await;
        let all = [&a1, &a2, &b1, &b2];
        settle!(all, agreed(&b2, &a1, conv).await && state(&a1, conv).await.deliveries.is_empty());
        let server = queue_server(&net);
        for f in all {
            configure(f, QUEUE_URL);
        }
        settle!(all, {
            let mut done = true;
            for f in all {
                done = done && announced_by(f).await;
            }
            for (a, b) in [(&a1, &b1), (&a1, &b2), (&a2, &b1), (&a2, &b2)] {
                done = done && peer_queue(a, conv, b).await.flatten().is_some();
            }
            done
        });
        (Self::of([a1, a2, b1, b2], net, conv, list(&[B1], NOW + 300)).await, server)
    }

    async fn of(
        [a1, a2, b1, b2]: [Fixture; 4],
        net: Arc<Backend>,
        conv: ConversationId,
        without_b2: SignedPacket,
    ) -> Self {
        a2.account.set_mailbox(true).await.unwrap();
        let (pc, marked) = (installation(&a2).await, NOW * 1000);
        a1.account.storage_test_fixture().mailbox_mark(pc, true, marked).await.unwrap();
        off(&b1, &[&a1, &a2, &b2]).await;
        off(&b2, &[&a1, &a2]).await;
        publish(&net, B, &without_b2);
        net.misses.store(true, Ordering::SeqCst);
        Self { a1, a2, b1, b2, net, conv }
    }

    async fn learns(&self, f: &Fixture) {
        self.net.misses.store(false, Ordering::SeqCst);
        f.account.refresh_record(self.b1.peer).await.unwrap();
        self.net.misses.store(true, Ordering::SeqCst);
    }

    async fn b2_is_out_of(&self, f: &Fixture) -> bool {
        !state(f, self.conv).await.members.contains(&id_of(B2))
    }

    /// B2 meets A2, then B1 is back. `keys` never show on B2, and on the others once and in this order.
    async fn ends_well(&self, keys: &[MessageKey]) {
        let Self { a1, a2, b1, b2, net, conv } = self;
        online(b2).await;
        link(a2, b2).await;
        let _ = b2.account.connect_account(a2.peer).await;
        pass(&[a1, a2, b2], 40).await;
        for key in keys {
            assert!(!has(b2, *key).await, "the revoked device shows a text");
            assert_ne!(delivery(a1, *key).await, DeliveryState::Delivered);
        }
        net.misses.store(false, Ordering::SeqCst);
        for f in [a1, b1] {
            online(f).await;
        }
        link(a1, a2).await;
        for f in [a1, a2] {
            link(f, b1).await;
            f.account.refresh_record(b1.peer).await.unwrap();
        }
        b1.account.connect_account(a1.peer).await.unwrap();
        settle!([a1, a2, b1], {
            let mut done = shown(b1, *conv).await == keys;
            for key in keys {
                done = done && delivery(a1, *key).await == DeliveryState::Delivered;
                done = done && delivery(a2, *key).await == DeliveryState::Delivered;
            }
            done
        });
        quiet(&[a1, a2, b1, b2]).await;
        for f in [a1, a2, b1] {
            assert_eq!(shown(f, *conv).await, keys);
        }
        assert!(page(b2, *conv).await.is_empty(), "the revoked device shows a text");
    }
}

/// A1 writes, learns `after` seconds later that B2 is out, and goes to the background at once.
async fn learns_then_goes_to_the_background(server: bool, after: usize) {
    let s = Scene::new().await;
    let _server = server.then(|| {
        configure(&s.a1, QUEUE_URL);
        queue_server(&s.net)
    });
    let key = send(&s.a1, &s.b1, 1, "text").await.key;
    for _ in 0..after * 10 {
        for f in [&s.a1, &s.a2] {
            f.clock.advance_monotonic_ms(100);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    s.learns(&s.a1).await;
    s.a1.account.mailbox_background().await.unwrap();
    s.ends_well(&[key]).await;
}

#[tokio::test]
async fn my_phone_learns_that_the_device_is_out_and_goes_to_the_background() {
    learns_then_goes_to_the_background(false, 2).await;
}

#[tokio::test]
async fn the_same_with_a_server() {
    learns_then_goes_to_the_background(true, 2).await;
}

#[tokio::test]
async fn the_same_with_a_server_and_late() {
    learns_then_goes_to_the_background(true, 20).await;
}

/// Two texts of A1 with one of A2 between them, the revoked device out of the group before the handoff.
/// Sealing again moves none of them.
#[tokio::test]
async fn texts_sealed_again_keep_their_place_on_my_devices() {
    let s = Scene::new().await;
    let mut keys = vec![send(&s.a1, &s.b1, 1, "one").await.key];
    settle!([&s.a1, &s.a2], has(&s.a2, keys[0]).await);
    keys.push(send(&s.a2, &s.b1, 2, "two").await.key);
    settle!([&s.a1, &s.a2], has(&s.a1, keys[1]).await);
    keys.push(send(&s.a1, &s.b1, 3, "three").await.key);
    settle!([&s.a1, &s.a2], has(&s.a2, keys[2]).await);
    s.learns(&s.a1).await;
    settle!([&s.a1, &s.a2], s.b2_is_out_of(&s.a1).await && s.b2_is_out_of(&s.a2).await);
    s.a1.account.mailbox_background().await.unwrap();
    for f in [&s.a1, &s.a2] {
        assert_eq!(shown(f, s.conv).await, keys);
    }
    s.ends_well(&keys).await;
}

/// The text lies at A2 already when A1 learns of it.
#[tokio::test]
async fn a_text_that_my_mailbox_has_already() {
    let s = Scene::new().await;
    let key = send(&s.a1, &s.b1, 1, "text").await.key;
    assert_eq!(s.a1.account.mailbox_background().await.unwrap(), 1);
    settle!([&s.a1, &s.a2], mailbox(&s.a2).await.handoffs == 1);
    s.learns(&s.a1).await;
    settle!([&s.a1, &s.a2], s.b2_is_out_of(&s.a1).await && s.b2_is_out_of(&s.a2).await);
    s.ends_well(&[key]).await;
}

/// The same, and the mailbox reaches the server only then. It puts the text into the queue of B1 alone.
#[tokio::test]
async fn my_mailbox_puts_nothing_into_the_queue_of_the_device_that_is_out() {
    let (s, server) = Scene::with_queues().await;
    let (b1, b2) = (active(&s.b1).await.remove(0), active(&s.b2).await.remove(0));
    server.refuse(503);
    // A1 puts nothing in by itself.
    s.a1.account.message_test_hold_scheduler(true).await.unwrap();
    send(&s.a1, &s.b1, 1, "text").await;
    assert_eq!(s.a1.account.mailbox_background().await.unwrap(), 1);
    settle!([&s.a1, &s.a2], mailbox(&s.a2).await.handoffs == 1);
    s.learns(&s.a1).await;
    settle!([&s.a1, &s.a2], s.b2_is_out_of(&s.a1).await && s.b2_is_out_of(&s.a2).await);
    server.refuse(0);
    let puts = server.sends(&s.a2).len();
    settle!([&s.a1, &s.a2], server.held(b1.queue_id) == 2 && server.sends(&s.a2).len() > puts);
    assert_eq!(server.held(b2.queue_id), 0);
}

/// My phone is off soon after the handoff. The contact comes back and has the text from the server.
#[tokio::test]
async fn with_a_server_the_contact_need_not_wait_for_my_phone() {
    let (s, _server) = Scene::with_queues().await;
    let key = send(&s.a1, &s.b1, 1, "text").await.key;
    settle!([&s.a1, &s.a2], has(&s.a2, key).await);
    s.learns(&s.a1).await;
    s.a1.account.mailbox_background().await.unwrap();
    pass(&[&s.a1, &s.a2], 3).await;
    off(&s.a1, &[&s.a2]).await;
    online(&s.b1).await;
    settle!([&s.a2, &s.b1], has(&s.b1, key).await);
}

/// The mailbox knows that B2 is out. A1 does not, and is off.
#[tokio::test]
async fn only_my_mailbox_knows_that_the_device_is_out() {
    let s = Scene::new().await;
    let key = send(&s.a1, &s.b1, 1, "text").await.key;
    assert_eq!(s.a1.account.mailbox_background().await.unwrap(), 1);
    settle!([&s.a1, &s.a2], mailbox(&s.a2).await.handoffs == 1);
    s.learns(&s.a2).await;
    settle!([&s.a1, &s.a2], s.b2_is_out_of(&s.a1).await && s.b2_is_out_of(&s.a2).await);
    off(&s.a1, &[&s.a2]).await;
    s.ends_well(&[key]).await;
}

/// B1 took the text and its answer was lost. Sealed again it shows once there.
#[tokio::test]
async fn a_text_that_the_contact_took_without_an_answer_shows_once() {
    let s = Scene::new().await;
    let key = send(&s.a1, &s.b1, 1, "text").await.key;
    let logged = mailbox(&s.a1).await.entries.pop().unwrap();
    let Ok(MlsFrame::App { ciphertext: sealed, .. }) = MlsFrame::decode(&logged.body) else { panic!("no text") };
    let phone = installation(&s.a1).await;
    let taken = store(&s.b1).await.mls_open_app(s.a1.peer, phone, s.conv, sealed, NOW * 1000).await;
    assert!(acked(&taken.unwrap()) && has(&s.b1, key).await);
    s.learns(&s.a1).await;
    settle!([&s.a1, &s.a2], s.b2_is_out_of(&s.a1).await && s.b2_is_out_of(&s.a2).await);
    s.a1.account.mailbox_background().await.unwrap();
    s.ends_well(&[key]).await;
}

#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Putting frames into other devices' server queues (M8 spec 8): after an attempt, every device
//! it did not reach that has a live queue (the peer's, and my other devices I have no session
//! with) gets the text, in one `SEND` for all of them, each entry the frame a direct attempt
//! writes (with the `Commit`s it lacks ahead of it). Receipts go to the message's sender the
//! same way; `Commit`s, `Welcome`s and `QueueRef`s with no text after them go by the standing
//! pass. The text stays sent until the receipt, goes in again once its hold ran out, and never
//! after the receipt. `gone` kills that queue; `full` and `limited` leave it to the outbox
//! retry. The mode "never", no address, or a queue on another server: no `SEND`.
include!("support/queue_network.rs");

use chat_core::push::{PushOutcome, ReceivedPush, Tag};
use queue_wire::{ENTRY_TTL_MS, ROTATE_MS};

async fn network(f: &Fixture, op: NetworkOp) {
    f.slot.network().unwrap().execute(op).await.unwrap();
}

/// Whether `f`'s latest word on a session with installation `id` is that it is ready.
fn ready_with(f: &Fixture, id: chat_core::account::InstallationId) -> bool {
    let id = id.to_string();
    f.events
        .0
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find_map(|event| match event {
            CoreEvent::AccountAuthChanged {
                installation_id,
                ready,
                ..
            } if *installation_id == id => Some(*ready),
            _ => None,
        })
        .unwrap_or(false)
}

/// `f`'s network goes off, and `others` see it gone.
async fn off(f: &Fixture, others: &[&Fixture]) {
    let id = installation(f).await;
    network(f, NetworkOp::Stop).await;
    settle!(
        others.iter().copied(),
        others.iter().all(|o| !ready_with(o, id))
    );
}

/// Items of the conversation that alerted (`new_messages > 0`).
fn alerts(f: &Fixture, conv: ConversationId) -> Vec<NotifyItem> {
    notify_events(f)
        .into_iter()
        .filter(|i| i.conversation == conv && i.new_messages > 0)
        .collect()
}

/// The entries `queue` holds, opened with its sender key.
fn entries_in(server: &FakeQueueServer, queue: &QueueOwnRow) -> Vec<QueueEntry> {
    server
        .stored(queue.queue_id)
        .iter()
        .map(|ct| QueueEntry::open(ct, &queue.sender_secret).unwrap())
        .collect()
}

/// The tag `f` holds for the conversation.
async fn own_tag(f: &Fixture, conv: ConversationId) -> Tag {
    push_state(f)
        .await
        .tags
        .into_iter()
        .find(|t| t.conversation == conv)
        .unwrap()
        .tag
}

/// `announced` on a queue server with `limits`.
async fn announced_limits(
    limits: queue_server::Limits,
) -> (
    Fixture,
    Fixture,
    Arc<Backend>,
    ConversationId,
    Arc<FakeQueueServer>,
) {
    let (mut a, b1, net, conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let server = queue_server_with(&net, limits);
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!(
        [&a1, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && peer_queue(&a1, conv, &b1).await.flatten().is_some()
            && queue_ref_deliveries_to(&a1, &b1).await == 0
            && queue_ref_deliveries_to(&b1, &a1).await == 0
    );
    (a1, b1, net, conv, server)
}

/// A1 and A2 with queues B1 keeps, and B1.
async fn two_queued_devices() -> (
    Fixture,
    Fixture,
    Fixture,
    ConversationId,
    Arc<FakeQueueServer>,
) {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    for f in [&a1, &a2, &b1] {
        configure(f, QUEUE_URL);
    }
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && peer_queue(&b1, conv, &a2).await.flatten().is_some()
            && announced_by(&a1).await
            && announced_by(&a2).await
            && announced_by(&b1).await
    );
    (a1, a2, b1, conv, server)
}

/// Spec 8.1: A1 is off, so B1's attempts do not reach it. The first one puts the text into
/// A1's queue, exactly the frame a direct attempt writes, naming B1; the retries that follow
/// put nothing more in while the server holds it.
#[tokio::test]
async fn unreached_device_with_queue_gets_one_send() {
    let (a1, b1, _net, conv, server) = announced().await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "into the queue").await.key;
    settle!([&b1], server.held(queue.queue_id) == 1);
    settle!([&b1], outbox(&b1, key).await.attempts >= 4);
    quiet(&[&b1]).await;

    let sends = server.sends(&b1);
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].queues, [queue.queue_id]);
    let entries = entries_in(&server, &queue);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].frame, outbox(&b1, key).await.wire);
    assert_eq!(entries[0].sender_peer, b1.peer);
    assert_eq!(entries[0].sender_install, installation(&b1).await);
    assert_eq!(alerts(&a1, conv).len(), 0);

    // A1 comes on with B1 off: it stores the text from its queue.
    let b_peer = b1.peer;
    let _b1 = stop(b1);
    online(&a1).await;
    settle!([&a1], message(&a1, key).await.is_some());
    assert_eq!(texts_from(&a1, conv, b_peer).await.len(), 1);
}

/// Spec 2 failure condition 1 (final review C1): the server's disk holds no account id, device
/// id or conversation id of either side once a text and the routing frames are in a queue.
#[tokio::test]
async fn server_disk_holds_no_account_device_or_conversation_id() {
    let (a1, b1, _net, conv, server) = announced().await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    send(&b1, &a1, 1, "into the queue").await;
    settle!([&b1], server.held(queue.queue_id) == 1);

    let disk = server.disk();
    let named = |id: &[u8; 32]| disk.windows(32).any(|w| w == id);
    for (what, id) in [
        ("A account", a1.peer.0),
        ("B account", b1.peer.0),
        ("A1 device", installation(&a1).await.0),
        ("B1 device", installation(&b1).await.0),
        ("conversation", conv.0),
    ] {
        assert!(!named(&id), "the server's disk holds the {what} id");
    }
    // What it holds opens with the queue's sender key, which every member has.
    assert_eq!(entries_in(&server, &queue)[0].sender_peer, b1.peer);
}

/// Plan Task 10 performance: one text, two devices off: one `SEND` request carrying both.
#[tokio::test]
async fn one_send_covers_every_unreached_device() {
    let (a1, a2, b1, _conv, server) = two_queued_devices().await;
    let (q1, q2) = (
        active(&a1).await.remove(0).queue_id,
        active(&a2).await.remove(0).queue_id,
    );
    off(&a1, &[&a2, &b1]).await;
    off(&a2, &[&b1]).await;
    let key = send(&b1, &a1, 1, "to both").await.key;
    settle!([&b1], server.held(q1) == 1 && server.held(q2) == 1);
    // One retry, not the three `unreached_device_with_queue_gets_one_send` waits for: an
    // attempt dials the two devices in turn and each dial takes 8 s of real time to give up.
    settle!([&b1], outbox(&b1, key).await.attempts >= 2);
    quiet(&[&b1]).await;
    let sends = server.sends(&b1);
    assert_eq!(sends.len(), 1);
    let mut queues = sends[0].queues.clone();
    queues.sort();
    let mut both = vec![q1, q2];
    both.sort();
    assert_eq!(queues, both);
}

/// Spec 8.1: the device the attempt reached gets nothing in its queue; the one it did not
/// (off) does, though the text is delivered.
#[tokio::test]
async fn reached_devices_get_no_send() {
    let (a1, a2, b1, _conv, server) = two_queued_devices().await;
    let (q1, q2) = (
        active(&a1).await.remove(0).queue_id,
        active(&a2).await.remove(0).queue_id,
    );
    off(&a2, &[&a1, &b1]).await;
    let key = send(&b1, &a1, 1, "A1 is on").await.key;
    settle!(
        [&a1, &b1],
        delivery(&b1, key).await == DeliveryState::Delivered && server.held(q2) == 1
    );
    quiet(&[&a1, &b1]).await;
    let sends = server.sends(&b1);
    assert_eq!(sends.len(), 1);
    assert_eq!(sends[0].queues, [q2]);
    assert_eq!(server.held(q1), 0);
}

/// Spec 3 (user decision), 8.2: a text in a queue is not delivered. It stays as it was until
/// A1 takes it from the queue and its receipt comes, then it is delivered.
#[tokio::test]
async fn queued_text_stays_sent_until_receipt() {
    let (a1, b1, _net, conv, server) = announced().await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "waits").await.key;
    let before = delivery(&b1, key).await;
    settle!([&b1], server.held(queue.queue_id) == 1);
    quiet(&[&b1]).await;
    assert_eq!(delivery(&b1, key).await, before);
    assert_ne!(before, DeliveryState::Delivered);

    online(&a1).await;
    link(&a1, &b1).await;
    settle!(
        [&a1, &b1],
        delivery(&b1, key).await == DeliveryState::Delivered
    );
    assert_eq!(texts_from(&a1, conv, b1.peer).await.len(), 1);
}

/// Spec 8.2 (Task 10 review C1): A1 is off for more than a day. B1's hold of its copy ends
/// after 24 h, and its next attempt (within minutes) puts the text in again, before the
/// server's hourly sweep dropped the old entry. The server holds it 24 h from that `SEND`, so
/// after the sweep that follows, A1 comes on (B1 off) about 25 h after the first `SEND` and
/// still stores it, once.
#[tokio::test]
async fn expired_queue_copy_is_sent_again_and_stored_once() {
    let (a1, b1, _net, conv, server) = announced().await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "kept a day").await.key;
    settle!([&b1], server.held(queue.queue_id) == 1);
    quiet(&[&b1]).await;
    assert_eq!(server.sends(&b1).len(), 1);

    let day = ENTRY_TTL_MS / 1000 + 120;
    b1.clock.advance_seconds(day).unwrap();
    a1.clock.advance_seconds(day).unwrap();
    settle!([&b1], server.sends(&b1).len() == 2);
    quiet(&[&b1]).await;
    assert_eq!(server.sends(&b1).len(), 2);
    let entries = entries_in(&server, &queue);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].frame, outbox(&b1, key).await.wire);

    // The server's next hourly sweep, an hour after the first entry's 24 h ran out.
    b1.clock.advance_seconds(3_600).unwrap();
    a1.clock.advance_seconds(3_600).unwrap();
    server.sweep(a1.clock.unix_seconds() * 1000).await;
    let b_peer = b1.peer;
    let _b1 = stop(b1);
    online(&a1).await;
    // The alert comes at the end of the fetch run, after the server took its `ACK`.
    settle!(
        [&a1],
        message(&a1, key).await.is_some()
            && server.held(queue.queue_id) == 0
            && alerts(&a1, conv).len() == 1
    );
    quiet(&[&a1]).await;
    assert_eq!(texts_from(&a1, conv, b_peer).await.len(), 1);
    assert_eq!(alerts(&a1, conv).len(), 1);
}

/// Spec 8.2: once the receipt came, nothing is put in again, even after the hold ran out.
#[tokio::test]
async fn receipt_clears_queue_delivery() {
    let (a1, b1, _net, _conv, server) = announced().await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "receipted").await.key;
    settle!([&b1], server.held(queue.queue_id) == 1);
    online(&a1).await;
    link(&a1, &b1).await;
    settle!(
        [&a1, &b1],
        delivery(&b1, key).await == DeliveryState::Delivered
    );
    off(&a1, &[&b1]).await;
    let sends = server.sends(&b1).len();
    b1.clock
        .advance_seconds(ENTRY_TTL_MS / 1000 + 3_600)
        .unwrap();
    quiet(&[&b1]).await;
    assert_eq!(server.sends(&b1).len(), sends);
}

/// Spec 8.3: the server no longer knows A1's queue (`gone`): B1 marks it dead and puts
/// nothing in it again, though its attempts go on.
#[tokio::test]
async fn gone_marks_peer_dead_and_stops() {
    let (a1, b1, _net, conv, server) = announced().await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    assert_eq!(
        server
            .delete_as(queue.queue_id, &queue.recipient_secret)
            .await,
        ItemResult::Ok
    );
    let ia1 = installation(&a1).await;
    let key = send(&b1, &a1, 1, "to a lost queue").await.key;
    settle!(
        [&b1],
        peer_row(&b1, conv, ia1).await.is_some_and(|r| r.dead)
    );
    settle!([&b1], outbox(&b1, key).await.attempts >= 4);
    quiet(&[&b1]).await;
    assert_eq!(server.sends(&b1).len(), 1);
}

/// Spec 8.3: a full queue (256 unacknowledged) takes nothing: nothing is noted and the next
/// attempts try again, until there is room.
#[tokio::test]
async fn full_queue_falls_back_to_outbox_retry() {
    let (a1, b1, _net, _conv, server) = announced_limits(queue_server::Limits {
        send_per_minute: 1_000,
        send_burst: 1_000,
        ..Default::default()
    })
    .await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    for n in 0..queue_wire::MAX_UNACKED {
        let filler = format!("filler {n}");
        assert_eq!(
            server
                .send_as(queue.queue_id, &queue.sender_secret, filler.as_bytes())
                .await,
            ItemResult::Ok
        );
    }
    let key = send(&b1, &a1, 1, "no room").await.key;
    settle!([&b1], server.sends(&b1).len() >= 2);
    assert_eq!(server.held(queue.queue_id), queue_wire::MAX_UNACKED);

    // Room again (the fillers expired): the next attempt puts it in, and that is the last.
    server.sweep(NOW * 1000 + ENTRY_TTL_MS + 1).await;
    settle!([&b1], server.held(queue.queue_id) == 1);
    let sends = server.sends(&b1).len();
    quiet(&[&b1]).await;
    assert_eq!(server.sends(&b1).len(), sends);
    assert_eq!(
        entries_in(&server, &queue)[0].frame,
        outbox(&b1, key).await.wire
    );
}

/// Spec 8.3: over the queue's `SEND` limit (`limited`): nothing is noted and the next attempts
/// try again; once the limit refills, the text goes in and the `SEND`s stop.
#[tokio::test]
async fn limited_falls_back_to_outbox_retry() {
    let (a1, b1, _net, _conv, server) = announced_limits(queue_server::Limits {
        send_per_minute: 1,
        send_burst: 1,
        ..Default::default()
    })
    .await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    // The queue's one token.
    assert_eq!(
        server
            .send_as(queue.queue_id, &queue.sender_secret, b"filler")
            .await,
        ItemResult::Ok
    );
    send(&b1, &a1, 1, "over the limit").await;
    settle!([&b1], server.sends(&b1).len() >= 2);
    assert_eq!(server.held(queue.queue_id), 1);

    b1.clock.advance_seconds(60).unwrap();
    settle!([&b1], server.held(queue.queue_id) == 2);
    let sends = server.sends(&b1).len();
    quiet(&[&b1]).await;
    assert_eq!(server.sends(&b1).len(), sends);
}

/// Task 11 review Minor 1: the site answers every request 404 (`/q/*` not routed to a queue
/// server). B1's attempts go on, but B1 asks the server once (the text's first `SEND`, or its
/// own fetch if that came first) and nothing more until the hourly check; once the site serves
/// the queue, the text goes in.
#[tokio::test]
async fn refused_send_waits_for_the_hourly_check() {
    let (a1, b1, _net, _conv, server) = announced().await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    server.refuse(404);
    let n = server.calls_from(&b1).len();
    let key = send(&b1, &a1, 1, "refused").await.key;
    settle!([&b1], outbox(&b1, key).await.attempts >= 4);
    quiet(&[&b1]).await;
    assert_eq!(server.calls_from(&b1).len(), n + 1);
    server.refuse(0);
    for _ in 0..130 {
        b1.clock.advance_monotonic_ms(30_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settle!([&b1], server.held(queue.queue_id) == 1);
}

/// Spec 8.2: A1 hands its text off to its mailbox A2 and goes off; B1 is off. A2's attempts
/// reach no device of B, so A2 puts the text into B1's queue, naming A1, which sealed it. B1
/// comes on and stores it once. (A1 has no queue address, so only A2 puts anything in.)
#[tokio::test]
async fn handed_off_entry_is_queued_by_mailbox() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    configure(&a2, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&a2, conv, &b1).await.flatten().is_some()
            && announced_by(&a2).await
            && announced_by(&b1).await
    );
    let queue = active(&b1).await.remove(0);
    a2.account.set_mailbox(true).await.unwrap();
    a1.account
        .storage_test_fixture()
        .mailbox_mark(installation(&a2).await, true, NOW * 1000)
        .await
        .unwrap();
    off(&b1, &[&a1, &a2]).await;
    a1.account.message_test_hold_scheduler(true).await.unwrap();
    let key = send(&a1, &b1, 1, "handed over").await.key;
    assert_eq!(a1.account.mailbox_background().await.unwrap(), 1);
    settle!([&a1, &a2], server.held(queue.queue_id) == 1);
    let _a1 = stop(a1);
    let entries = entries_in(&server, &queue);
    assert_eq!(entries[0].sender_install, key.installation);
    assert!(server.sends(&a2).len() == 1);

    online(&b1).await;
    settle!(
        [&a2, &b1],
        message(&b1, key).await.is_some() && server.held(queue.queue_id) == 0
    );
    assert_eq!(texts_from(&b1, conv, key.sender).await.len(), 1);
}

/// Invite consent spec 13.6: B1 refuses the text A1 handed to A2, and B2 takes it a moment later.
/// Nothing goes to the server for it.
#[tokio::test]
async fn handed_off_text_the_next_device_takes_is_not_queued() {
    let (ra, rb) = (week_record(A, &[A1, A2]), week_record(B, &[B1, B2]));
    let (mut a, b1, net, conv) = accounts_with(&[A1, A2], ra, rb.clone()).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let b2 = device(B, B2, &rb, &net).await;
    b2.account.intro_test_hold(true).await.unwrap();
    link(&a2, &b2).await;
    befriend(&b2, &a2).await;
    let ib2 = installation(&b2).await;
    a2.account.mls_test_dial(b2.peer, ib2).await.unwrap();
    let server = queue_server(&net);
    for f in [&a2, &b1, &b2] {
        configure(f, QUEUE_URL);
    }
    settle!(
        [&a1, &a2, &b1, &b2],
        ready_with(&a2, ib2)
            && agreed(&a1, &b2, conv).await
            && peer_queue(&a2, conv, &b1).await.flatten().is_some()
            && peer_queue(&a2, conv, &b2).await.flatten().is_some()
            && announced_by(&a2).await
    );
    a2.account.set_mailbox(true).await.unwrap();
    let marks = a1.account.storage_test_fixture();
    let ia2 = installation(&a2).await;
    marks.mailbox_mark(ia2, true, NOW * 1000).await.unwrap();
    b1.account.delete_contact(a2.peer).await.unwrap();
    a1.account.message_test_hold_scheduler(true).await.unwrap();
    let before = server.sends(&a2).len();
    let key = send(&a1, &b1, 1, "handed over").await.key;
    assert_eq!(a1.account.mailbox_background().await.unwrap(), 1);
    settle!(
        [&a1, &a2],
        message(&b2, key).await.is_some() && mailbox(&a2).await.handoff_rows.is_empty()
    );
    let tries = a2.account.mailbox_test_handoff_sends().await.unwrap();
    assert_eq!(tries.len(), 2, "B1, then B2");
    quiet(&[&a1, &a2, &b1, &b2]).await;
    assert_eq!(server.sends(&a2).len(), before);
}

/// A text handed to A2 that B1 cannot open yet, for want of the group, goes on being tried with
/// B1 itself. It is not put into B1's queue: a device with another group would take it from there
/// and drop it, and the same entry is not put in twice.
#[tokio::test]
async fn handed_off_text_of_a_group_to_come_is_not_queued() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    configure(&a2, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&a2, conv, &b1).await.flatten().is_some()
            && announced_by(&a2).await
            && announced_by(&b1).await
    );
    a2.account.set_mailbox(true).await.unwrap();
    a1.account
        .storage_test_fixture()
        .mailbox_mark(installation(&a2).await, true, NOW * 1000)
        .await
        .unwrap();
    let groups = b1.account.storage_test_fixture().messages().await.unwrap();
    groups.mls_drop_group(conv).await.unwrap();
    a1.account.message_test_hold_scheduler(true).await.unwrap();
    let before = server.sends(&a2).len();
    let key = send(&a1, &b1, 1, "handed over").await.key;
    assert_eq!(a1.account.mailbox_background().await.unwrap(), 1);
    settle!(
        [&a1, &a2],
        mailbox(&a2).await.handoff_rows.first().is_some_and(|r| r.attempts >= 3)
    );
    assert!(message(&b1, key).await.is_none());
    assert_eq!(server.sends(&a2).len(), before);
}

/// Global Constraints: a sender in the mode "never" puts nothing into any queue, though it
/// keeps A1's.
#[tokio::test]
async fn never_mode_sender_sends_nothing() {
    let (a1, b1, _net, conv, server) = announced().await;
    b1.account.set_queue_mode(QueueMode::Never).await.unwrap();
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "never").await.key;
    settle!([&b1], outbox(&b1, key).await.attempts >= 4);
    quiet(&[&b1]).await;
    assert!(peer_queue(&b1, conv, &a1).await.flatten().is_some());
    assert!(server.sends(&b1).is_empty());
}

/// Spec 7.2 (Task 8 review M6): B1 keeps A1's queue on its server; B1 is then pointed at
/// another server, and later at none. Neither puts anything into A1's queue (the test's
/// backend would take a request to any address, so a `SEND` would be counted).
#[tokio::test]
async fn queue_on_another_server_or_no_address_sends_nothing() {
    let (a1, b1, _net, conv, server) = announced().await;
    off(&a1, &[&b1]).await;
    configure(&b1, "https://other.test");
    let k1 = send(&b1, &a1, 1, "elsewhere").await.key;
    settle!([&b1], outbox(&b1, k1).await.attempts >= 2);
    quiet(&[&b1]).await;
    assert!(peer_queue(&b1, conv, &a1).await.flatten().is_some());
    assert!(server.sends(&b1).is_empty());

    b1.slot.queue_configure(None).unwrap();
    let k2 = send(&b1, &a1, 2, "nowhere").await.key;
    settle!([&b1], outbox(&b1, k2).await.attempts >= 2);
    quiet(&[&b1]).await;
    assert!(server.sends(&b1).is_empty());
}

/// Spec 8.1: push and queue decide from the same list, each on its own: A1, off, gets both a
/// `cipher` push and the queue entry. The push stores it; the queue's copy and B1's direct
/// retry once A1 is on store nothing more, and it alerts once.
#[tokio::test]
async fn push_and_queue_both_for_same_unreached_device() {
    let (a1, b1, net, conv, server) = announced().await;
    let proxy = proxy(&net);
    android(&a1, "token-a1").await;
    let ia1 = installation(&a1).await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, ia1).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
    b1.account.push_configure(config(None)).unwrap();
    let tag = own_tag(&a1, conv).await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "both ways").await.key;
    settle!(
        [&b1],
        server.held(queue.queue_id) == 1
            && proxy.push_requests().iter().any(|r| r
                .items
                .iter()
                .any(|i| matches!(i.kind, push_wire::PushItemKind::Cipher { .. })))
    );
    let (_, ciphertext) = mls_app_from_wire(&outbox(&b1, key).await.wire).unwrap();

    let push = ReceivedPush::Cipher { tag, ciphertext };
    assert_eq!(
        a1.account
            .push_received(push, Duration::from_secs(20))
            .await
            .unwrap(),
        PushOutcome::Notified
    );
    online(&a1).await;
    link(&a1, &b1).await;
    settle!(
        [&a1, &b1],
        server.held(queue.queue_id) == 0 && delivery(&b1, key).await == DeliveryState::Delivered
    );
    quiet(&[&a1, &b1]).await;
    assert_eq!(texts_from(&a1, conv, b1.peer).await.len(), 1);
    assert_eq!(alerts(&a1, conv).len(), 1);
}

/// Two new contacts whose devices have both made the group of the conversation. One group stays, and
/// the other device joins it, but only once the `Welcome`s go. Until then no device can open what the
/// other seals. Those that announce their queue and push handle in that time (`stays`, `leaves`) must
/// not lose them: afterwards each device is known to the other, and a text finds it with its app closed.
async fn announced_while_groups_cross(stays: bool, leaves: bool) {
    let (ra, rb) = (week_record(A, &[A1]), week_record(B, &[B1]));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let (server, proxy) = (queue_server(&net), proxy(&net));
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let conv = conversation(&b1, &a1).await;
    conversation(&a1, &b1).await;
    // Both know the queue server from the start, as an app does: without one a device takes no
    // address. The mode keeps a device from having a queue before it announces.
    for f in [&a1, &b1] {
        configure(f, QUEUE_URL);
        f.account.set_queue_mode(QueueMode::Never).await.unwrap();
    }
    quiet(&[&a1, &b1]).await;
    for f in [&a1, &b1] {
        f.account.mls_test_hold_delivery(true).await.unwrap();
    }
    let store = async |f: &Fixture| f.account.storage_test_fixture().messages().await.unwrap();
    let (ma, mb) = (store(&a1).await, store(&b1).await);
    let (ka, kb) = (
        ma.mls_key_package().await.unwrap(),
        mb.mls_key_package().await.unwrap(),
    );
    let of_a = ma.mls_create_group(conv, b1.peer, vec![kb], NOW * 1000).await.unwrap();
    let of_b = mb.mls_create_group(conv, a1.peer, vec![ka], NOW * 1000).await.unwrap();
    let both = if of_a.first_commit_hash < of_b.first_commit_hash {
        [&a1, &b1]
    } else {
        [&b1, &a1]
    };

    let announce = async |during: bool| {
        for (f, early) in both.into_iter().zip([stays, leaves]) {
            if early == during {
                f.account.set_queue_mode(QueueMode::Auto).await.unwrap();
                android(f, &format!("token {:?}", f.peer)).await;
            }
        }
    };
    announce(true).await;
    // Every frame was refused at least once.
    for (f, early) in both.into_iter().zip([stays, leaves]) {
        settle!(both, {
            let sent = push_state(f).await.deliveries;
            let refused: Vec<_> = sent.iter().filter(|d| d.attempts >= 1).map(|d| d.kind).collect();
            !early || refused == [1, 2]
        });
    }
    for f in both {
        f.account.mls_test_hold_delivery(false).await.unwrap();
    }
    settle!(both, agreed(&a1, &b1, conv).await);
    announce(false).await;
    for (f, from) in [(&a1, &b1), (&b1, &a1)] {
        let id = installation(from).await;
        settle!(
            both,
            peer_queue(f, conv, from).await.flatten().is_some()
                && peer_handle(f, conv, id).await.flatten().is_some()
                && push_state(from).await.deliveries.is_empty()
        );
    }

    for (n, (from, to)) in [(&a1, &b1), (&b1, &a1)].into_iter().enumerate() {
        let handle = BASE64URL_NOPAD.encode(&own_tag_handle(to, conv).await.unwrap());
        let queue = active(to).await.remove(0);
        off(to, &[from]).await;
        let key = send(from, to, n as u8 + 1, "to a closed app").await.key;
        let wire = sealed_wire(from, key).await;
        settle!(
            [from],
            entries_in(&server, &queue).iter().any(|e| e.frame == wire)
                && proxy.push_requests().iter().any(|r| r.items.iter().any(|i| i.handle == handle))
        );
        online(to).await;
        link(&a1, &b1).await;
        settle!(both, delivery(from, key).await == DeliveryState::Delivered);
    }
}

#[tokio::test]
async fn both_announce_while_groups_cross() {
    announced_while_groups_cross(true, true).await;
}

#[tokio::test]
async fn device_whose_group_stays_announces_while_groups_cross() {
    announced_while_groups_cross(true, false).await;
}

#[tokio::test]
async fn device_that_leaves_its_group_announces_while_groups_cross() {
    announced_while_groups_cross(false, true).await;
}

/// Invite consent spec 13.6: A1 removed B and refuses its text, and A2, which has B, is off. The
/// push and the queue entry go to A2 only.
#[tokio::test]
async fn device_that_removed_me_gets_no_push_and_no_queue_entry() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    let proxy = proxy(&net);
    for f in [&a1, &a2, &b1] {
        configure(f, QUEUE_URL);
    }
    android(&a1, "token-a1").await;
    android(&a2, "token-a2").await;
    let (ia1, ia2) = (installation(&a1).await, installation(&a2).await);
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && peer_queue(&b1, conv, &a2).await.flatten().is_some()
            && peer_handle(&b1, conv, ia1).await.flatten().is_some()
            && peer_handle(&b1, conv, ia2).await.flatten().is_some()
            && announced_by(&b1).await
    );
    b1.account.push_configure(config(None)).unwrap();
    let handle = peer_handle(&b1, conv, ia2).await.flatten().unwrap();
    let (q1, q2) = (active(&a1).await.remove(0), active(&a2).await.remove(0));
    a1.account.delete_contact(b1.peer).await.unwrap();
    off(&a2, &[&a1, &b1]).await;

    let key = send(&b1, &a1, 1, "for A2").await.key;
    settle!(
        [&a1, &b1],
        server.held(q2.queue_id) == 1 && !proxy.push_requests().is_empty()
    );
    settle!([&a1, &b1], outbox(&b1, key).await.attempts >= 4);
    quiet(&[&a1, &b1]).await;
    assert_eq!(server.held(q1.queue_id), 0);
    let pushes = proxy.push_requests();
    let items: Vec<_> = pushes.iter().flat_map(|r| &r.items).collect();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].handle, data_encoding::BASE64URL_NOPAD.encode(&handle));
    assert_eq!(delivery(&b1, key).await, DeliveryState::Queued);
}

/// Invite consent spec 11, 13.6: A1 does not have B yet and refuses B1's first text; A2 takes it.
/// A2's Welcome then brings B to A1, which announces its handle and its queue. Now A1 is off: B1's
/// next text gives it a push and a queue entry, less than five minutes after it refused.
#[tokio::test]
async fn device_that_got_me_by_a_welcome_gets_push_and_queue_entry() {
    let (ra, rb) = (week_record(A, &[A1, A2]), week_record(B, &[B1]));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let (server, proxy) = (queue_server(&net), proxy(&net));
    for f in [&a1, &a2, &b1] {
        f.account.intro_test_hold(true).await.unwrap();
        configure(f, QUEUE_URL);
    }
    b1.account.push_configure(config(None)).unwrap();
    link(&a1, &b1).await;
    link(&a2, &b1).await;
    befriend(&a2, &b1).await;
    befriend(&b1, &a2).await;
    let conv = conversation(&b1, &a2).await;
    let ia1 = installation(&a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();

    // Half a second of real time is one of the clock, so all this stays within the five minutes.
    let start = b1.clock.monotonic_ms();
    macro_rules! slowly {
        ($cond:expr) => {
            while !$cond {
                for d in [&a1, &a2, &b1] {
                    d.clock.advance_monotonic_ms(1_000);
                }
                let passed = b1.clock.monotonic_ms() - start;
                assert!(passed < 290_000, "never: {}", stringify!($cond));
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        };
    }
    let first = send(&b1, &a2, 1, "first").await.key;
    slowly!(delivery(&b1, first).await == DeliveryState::Delivered);
    assert!(message(&a2, first).await.is_some());
    assert!(a1.account.contacts().await.unwrap().is_empty());

    link(&a1, &a2).await;
    a2.account.mailbox_sync_now().await.unwrap();
    slowly!(state(&a1, conv).await.group_epoch.is_some());
    android(&a1, "token-a1").await;
    slowly!(
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && peer_handle(&b1, conv, ia1).await.flatten().is_some()
            && queue_ref_deliveries_to(&b1, &a1).await == 0
    );
    let handle = peer_handle(&b1, conv, ia1).await.flatten().unwrap();
    let handle = data_encoding::BASE64URL_NOPAD.encode(&handle);
    let queue = active(&a1).await.remove(0);
    network(&a1, NetworkOp::Stop).await;
    slowly!(!ready_with(&b1, ia1));
    send(&b1, &a2, 2, "second").await;
    slowly!(
        server.held(queue.queue_id) == 1
            && proxy
                .push_requests()
                .iter()
                .any(|r| r.items.iter().any(|i| i.handle == handle))
    );
}

/// B1's own Commit adding its device B2 (in B's record, never running): the new epoch.
async fn adds_b2(b1: &Fixture, a1: &Fixture, conv: ConversationId) -> u64 {
    b1.account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_commit(
            conv,
            a1.peer,
            vec![mls_detached_key_package(b1.peer, [B2; 32])],
            vec![],
            NOW * 1000,
        )
        .await
        .unwrap()
        .expect("an own Commit")
}

/// Carry (Task 9 fix): a text sealed after a Commit A1 lacks goes into A1's queue behind that
/// Commit, in the same `SEND`, as a direct attempt carries it ahead. A1 comes on while B1 is
/// off, applies the Commit and opens the text in one fetch.
#[tokio::test]
async fn commit_goes_into_the_queue_ahead_of_the_text() {
    let (a1, b1, _net, conv, server) = announced_with(&[B1, B2]).await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    let epoch = adds_b2(&b1, &a1, conv).await;
    let commit = delivery_entry(&b1, conv, &a1, 1, epoch, &queue).await;
    let key = send(&b1, &a1, 1, "after the Commit").await.key;
    settle!([&b1], server.held(queue.queue_id) == 2);
    let stored = server.stored(queue.queue_id);
    assert_eq!(stored[0], commit);
    assert_eq!(
        QueueEntry::open(&stored[1], &queue.sender_secret).unwrap().frame,
        outbox(&b1, key).await.wire
    );
    assert_eq!(server.sends(&b1).len(), 1);
    // Review minor 4: the queue holds the Commit already, so the next text goes in alone.
    let second = send(&b1, &a1, 2, "and another").await.key;
    settle!([&b1], server.held(queue.queue_id) == 3);
    let sends = server.sends(&b1);
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[1].queues, [queue.queue_id]);
    let b_peer = b1.peer;
    let _b1 = stop(b1);

    online(&a1).await;
    settle!(
        [&a1],
        message(&a1, key).await.is_some()
            && message(&a1, second).await.is_some()
            && server.held(queue.queue_id) == 0
    );
    assert_eq!(state(&a1, conv).await.group_epoch, Some(epoch));
    assert_eq!(texts_from(&a1, conv, b_peer).await.len(), 2);
}

/// Review minor 4 (fix2): two texts in a burst both lack the same Commit. While the first
/// `SEND` (Commit, text) is on its way, the second carries its text only: the Commit is sent
/// to A1's queue once, so it spends one of the queue's `SEND` tokens, not two.
#[tokio::test]
async fn commit_on_its_way_is_not_sent_again_in_a_burst() {
    let (a1, b1, _net, conv, server) = announced_with(&[B1, B2]).await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    adds_b2(&b1, &a1, conv).await;
    server.hold_sends(true);
    send(&b1, &a1, 1, "first").await;
    settle!([&b1], items_into(&server, &b1, queue.queue_id) == 2);
    send(&b1, &a1, 2, "second").await;
    settle!([&b1], items_into(&server, &b1, queue.queue_id) >= 3);
    server.hold_sends(false);
    settle!([&b1], server.held(queue.queue_id) == 3);
    quiet(&[&b1]).await;
    assert_eq!(items_into(&server, &b1, queue.queue_id), 3);
    assert_eq!(server.held(queue.queue_id), 3);
}

/// Review I1: a Commit with no text after it goes into the queue of the device it is queued
/// for by the standing pass. A1 comes on while B1 is off and takes the new epoch.
#[tokio::test]
async fn commit_with_no_text_after_it_goes_into_the_queue() {
    let (a1, b1, _net, conv, server) = announced_with(&[B1, B2]).await;
    let queue = active(&a1).await.remove(0);
    off(&a1, &[&b1]).await;
    let epoch = adds_b2(&b1, &a1, conv).await;
    let commit = delivery_entry(&b1, conv, &a1, 1, epoch, &queue).await;
    // The standing pass's period.
    b1.clock.advance_monotonic_ms(300_000);
    settle!([&b1], server.held(queue.queue_id) == 1);
    assert_eq!(server.stored(queue.queue_id), [commit]);
    let _b1 = stop(b1);

    online(&a1).await;
    settle!(
        [&a1],
        state(&a1, conv).await.group_epoch == Some(epoch) && server.held(queue.queue_id) == 0
    );
}

/// A1 asks B1 to let it in again and goes off while its Welcome waits for B2 (`WELCOME_HOLD_MS`). The
/// Welcome goes into A1's queue when the wait is over, and A1 is in the group though B1 is off.
#[tokio::test]
async fn welcome_goes_into_the_queue_when_its_wait_is_over() {
    let (a1, b1, _net, conv, server) = announced_with(&[B1, B2]).await;
    let queue = active(&a1).await.remove(0);
    let epoch = adds_b2(&b1, &a1, conv).await;
    settle!([&a1, &b1], state(&a1, conv).await.group_epoch == Some(epoch));
    let asks = b1.clock.monotonic_ms();
    assert!(a1.account.mls_test_rejoin(b1.peer).await.unwrap());
    settle!([&a1], state(&b1, conv).await.group_epoch == Some(epoch + 1));
    off(&a1, &[&b1]).await;
    let welcome = delivery_entry(&b1, conv, &a1, 2, epoch + 1, &queue).await;
    settle!([&b1], server.stored(queue.queue_id).contains(&welcome));
    let took = b1.clock.monotonic_ms() - asks;
    assert!((8_000..20_000).contains(&took), "it went after {took} ms");
    let _b1 = stop(b1);

    online(&a1).await;
    settle!([&a1], state(&a1, conv).await.group_epoch == Some(epoch + 1));
}

/// Review I1: A1 takes B1's text from its queue while B1 is off and reads it. Its `Delivered`
/// receipt and then its `Read` receipt go into B1's queue, and B1, coming on while A1 is off,
/// sees the text read.
#[tokio::test]
async fn receipt_goes_into_the_senders_queue() {
    let (a1, b1, _net, conv, server) = announced().await;
    let (qa, qb) = (
        active(&a1).await.remove(0).queue_id,
        active(&b1).await.remove(0),
    );
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "read me").await.key;
    settle!([&b1], server.held(qa) == 1);
    off(&b1, &[]).await;

    online(&a1).await;
    settle!(
        [&a1],
        message(&a1, key).await.is_some() && server.held(qb.queue_id) == 1
    );
    enable_read_sharing(&a1).await;
    a1.account
        .messages()
        .mark_read(conv, vec![key])
        .await
        .unwrap();
    settle!([&a1], server.held(qb.queue_id) == 2);
    let a1_id = installation(&a1).await;
    assert!(entries_in(&server, &qb).iter().all(|e| e.sender_install == a1_id));
    off(&a1, &[]).await;

    online(&b1).await;
    settle!(
        [&b1],
        delivery(&b1, key).await == DeliveryState::Read && server.held(qb.queue_id) == 0
    );
}

/// Review I1: A1 replaces its queue (7 days) while B1 is off. Its new `QueueRef` goes into B1's
/// queue; B1, coming on while A1 is off, takes it, and its next text goes into the new queue,
/// where A1 finds it.
#[tokio::test]
async fn rotated_queue_reaches_a_peer_that_is_off() {
    let (a1, b1, net, conv, server) = announced().await;
    let (old, qb) = (
        active(&a1).await.remove(0),
        active(&b1).await.remove(0).queue_id,
    );
    off(&b1, &[&a1]).await;
    // A1 renews its record on its own once 23 hours have passed. That renewal stays off the
    // record network here: B1's clock stays behind, and it would hold a record issued a week
    // ahead of it as a conflict.
    *net.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
    a1.clock
        .set_unix_seconds((old.created_at_ms + ROTATE_MS) / 1_000 + 1);
    settle!([&a1], {
        let now = active(&a1).await;
        now.len() == 1 && now[0].queue_id != old.queue_id && server.held(qb) == 1
    });
    let new = active(&a1).await.remove(0).queue_id;
    off(&a1, &[]).await;

    online(&b1).await;
    settle!(
        [&b1],
        peer_queue(&b1, conv, &a1).await.flatten().map(|q| q.1) == Some(new)
    );
    let key = send(&b1, &a1, 1, "to the new queue").await.key;
    settle!([&b1], server.held(new) == 1);
    let _b1 = stop(b1);

    online(&a1).await;
    settle!([&a1], message(&a1, key).await.is_some());
}

/// The same week passes for B1 while it is off, so it replaces its own queue too when it comes
/// on. It tells A1 of its new queue before it has read A1's `QueueRef`, and that goes into the
/// queue A1 is retiring. Its text then goes into A1's new queue once, with the `QueueRef` A1
/// has not confirmed ahead of it. A1, coming on with B1 off, stores the text and keeps B1's new
/// queue.
#[tokio::test]
async fn rotated_queue_reaches_a_peer_that_rotated_too() {
    let (a1, b1, _net, conv, server) = announced().await;
    let (old, qb) = (
        active(&a1).await.remove(0),
        active(&b1).await.remove(0).queue_id,
    );
    off(&b1, &[&a1]).await;
    let later = (old.created_at_ms + ROTATE_MS) / 1_000 + 1;
    a1.clock.set_unix_seconds(later);
    b1.clock.set_unix_seconds(later);
    settle!([&a1], {
        let now = active(&a1).await;
        now.len() == 1 && now[0].queue_id != old.queue_id && server.held(qb) == 1
    });
    let new = active(&a1).await.remove(0);
    off(&a1, &[]).await;

    online(&b1).await;
    settle!(
        [&b1],
        peer_queue(&b1, conv, &a1).await.flatten().map(|q| q.1) == Some(new.queue_id)
    );
    let key = send(&b1, &a1, 1, "to the new queue").await.key;
    // Until the attempt has ended: B1's `QueueRef` is in the new queue at once, the text only
    // after the dial to A1 gave up, and B1 stopped between the two never puts the text in.
    settle!(
        [&b1],
        outbox(&b1, key).await.attempts >= 1 && server.held(new.queue_id) >= 1
    );
    let wire = outbox(&b1, key).await.wire;
    let texts = |queue: &QueueOwnRow| {
        entries_in(&server, queue)
            .iter()
            .filter(|e| e.frame == wire)
            .count()
    };
    assert_eq!((texts(&new), texts(&old)), (1, 0));
    let (b1_id, b1_new) = (
        installation(&b1).await,
        active(&b1).await.remove(0).queue_id,
    );
    assert_ne!(b1_new, qb);
    let _b1 = stop(b1);

    online(&a1).await;
    settle!(
        [&a1],
        message(&a1, key).await.is_some()
            && peer_row(&a1, conv, b1_id)
                .await
                .and_then(|r| r.queue)
                .map(|q| q.1)
                == Some(b1_new)
    );
}

/// Review I2 (spec 7.1): my other devices send in the conversation too. A1 is off and A2 sends:
/// A1's queue gets A2's text, and A1 stores it while A2 and B1 are off.
#[tokio::test]
async fn own_device_off_gets_my_text_from_its_queue() {
    let (a1, a2, b1, conv, server) = two_queued_devices().await;
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&a2, conv, &a1).await.flatten().is_some()
    );
    let q1 = active(&a1).await.remove(0);
    off(&a1, &[&a2, &b1]).await;
    let key = send(&a2, &b1, 1, "from my other device").await.key;
    settle!(
        [&a2, &b1],
        delivery(&a2, key).await == DeliveryState::Delivered && server.held(q1.queue_id) == 1
    );
    assert_eq!(entries_in(&server, &q1)[0].sender_install, key.installation);
    let _a2 = stop(a2);
    let _b1 = stop(b1);

    online(&a1).await;
    settle!(
        [&a1],
        message(&a1, key).await.is_some() && server.held(q1.queue_id) == 0
    );
}

/// Review minor 6: A1 puts its text into B1's queue, then hands it off to its mailbox A2,
/// which puts it in too. Both entries name A1, which sealed it, so they are the same entry and
/// the server keeps one.
#[tokio::test]
async fn origin_and_mailbox_put_one_entry() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    for f in [&a1, &a2, &b1] {
        configure(f, QUEUE_URL);
    }
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&a1, conv, &b1).await.flatten().is_some()
            && peer_queue(&a2, conv, &b1).await.flatten().is_some()
            && announced_by(&a1).await
            && announced_by(&a2).await
            && announced_by(&b1).await
    );
    let queue = active(&b1).await.remove(0);
    a2.account.set_mailbox(true).await.unwrap();
    a1.account
        .storage_test_fixture()
        .mailbox_mark(installation(&a2).await, true, NOW * 1000)
        .await
        .unwrap();
    off(&b1, &[&a1, &a2]).await;
    let key = send(&a1, &b1, 1, "twice put").await.key;
    settle!([&a1], server.held(queue.queue_id) == 1);
    assert_eq!(a1.account.mailbox_background().await.unwrap(), 1);
    settle!([&a1, &a2], !server.sends(&a2).is_empty());
    quiet(&[&a1, &a2]).await;
    assert_eq!(server.held(queue.queue_id), 1);
    assert_eq!(
        entries_in(&server, &queue)[0].sender_install,
        key.installation
    );
}

/// Fix2 I3: the standing pass's request leaves a device out (two devices' `Commit`s together
/// pass `MAX_BODY`) and the server takes nothing (`limited`: every queue's burst is spent).
/// The pass does not come again at once: over 20 minutes B1 makes one standing `SEND` per
/// `STANDING_EVERY_MS` (5 min), not one a poll. Once the server takes them, it does.
#[tokio::test]
async fn standing_pass_that_stores_nothing_waits_its_period() {
    let (a1, a2, b1, conv, server) = two_queued_devices().await;
    let queues = [active(&a1).await.remove(0), active(&a2).await.remove(0)];
    off(&a1, &[&b1, &a2]).await;
    off(&a2, &[&b1]).await;
    for queue in &queues {
        for n in 0..20u32 {
            assert_eq!(
                server
                    .send_as(queue.queue_id, &queue.sender_secret, &n.to_be_bytes())
                    .await,
                ItemResult::Ok
            );
        }
    }
    // Eight Commits of 60 KiB for each device: one device's fit in a request, both do not.
    let fixture = b1.account.storage_test_fixture();
    for (d, f) in [&a1, &a2].into_iter().enumerate() {
        let to = installation(f).await;
        for epoch in 0..8u64 {
            let body = vec![(d * 8) as u8 + epoch as u8; 61_440];
            fixture
                .mls_set_delivery(conv, to, 1, 100 + epoch, Some((body, NOW * 1000 + DAY_MS)))
                .await
                .unwrap();
        }
    }
    let before = server.sends(&b1).len();
    b1.clock.advance_monotonic_ms(300_000);
    settle!([&b1], server.sends(&b1).len() > before);
    for _ in 0..60 {
        b1.clock.advance_monotonic_ms(20_000);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sends = server.sends(&b1)[before..].to_vec();
    assert!(
        (4..=6).contains(&sends.len()),
        "{} standing SENDs in 20 min",
        sends.len()
    );
    // Each request carried one device's eight Commits.
    assert!(sends.iter().all(|s| s.queues.len() == 8));
    let held = || server.held(queues[0].queue_id) + server.held(queues[1].queue_id);
    assert_eq!(held(), 40);

    // The limit refills: the next pass stores one device's Commits and, having left the other
    // out, comes again at once (no scheduler time passes) for the other's.
    b1.clock.advance_seconds(60).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    if held() == 40 {
        // The minute did not bring the pass round: one period does, once.
        b1.clock.advance_monotonic_ms(300_000);
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while held() < 56 {
        assert!(tokio::time::Instant::now() < deadline, "held {}", held());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The `SEND` items `from` put into `queue`.
fn items_into(server: &FakeQueueServer, from: &Fixture, queue: QueueId) -> usize {
    server
        .sends(from)
        .iter()
        .map(|c| c.queues.iter().filter(|q| **q == queue).count())
        .sum()
}

/// Fix2 I4 (spec 3: "받는 기기가 실제로 받으면 `전달됨`"): A1 takes B1's text from its queue
/// while B1 is off, and its `Delivered` receipt goes into B1's queue. A1 goes off; B1 comes on,
/// never meeting A1, and shows the text delivered (not read). B1 then puts it in no more, even
/// after its 24 h hold.
#[tokio::test]
async fn queue_taken_text_is_delivered_without_meeting_and_not_put_again() {
    let (a1, b1, _net, conv, server) = announced().await;
    let (qa, qb) = (
        active(&a1).await.remove(0).queue_id,
        active(&b1).await.remove(0),
    );
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "taken from the queue").await.key;
    settle!([&b1], server.held(qa) == 1);
    off(&b1, &[]).await;

    online(&a1).await;
    settle!(
        [&a1],
        message(&a1, key).await.is_some() && server.held(qb.queue_id) == 1
    );
    assert_eq!(entries_in(&server, &qb)[0].sender_install, installation(&a1).await);
    off(&a1, &[]).await;

    online(&b1).await;
    settle!(
        [&b1],
        delivery(&b1, key).await == DeliveryState::Delivered && server.held(qb.queue_id) == 0
    );
    assert_eq!(texts_from(&a1, conv, b1.peer).await.len(), 1);
    let sends = server.sends(&b1).len();
    b1.clock
        .advance_seconds(ENTRY_TTL_MS / 1000 + 3_600)
        .unwrap();
    quiet(&[&b1]).await;
    assert_eq!(server.sends(&b1).len(), sends);
    assert_eq!(server.held(qa), 0);
    assert_eq!(delivery(&b1, key).await, DeliveryState::Delivered);
}

/// Fix2 I4: the text reaches A1 from its queue first (one `Delivered` receipt, into B1's queue
/// while B1 is off), then directly when the two meet (a duplicate: acknowledged, no second
/// receipt). Each copy is stored once and A1 puts one receipt into B1's queue.
#[tokio::test]
async fn text_from_the_queue_then_directly_gets_one_receipt() {
    let (a1, b1, _net, conv, server) = announced().await;
    let (qa, qb) = (
        active(&a1).await.remove(0).queue_id,
        active(&b1).await.remove(0).queue_id,
    );
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "both ways").await.key;
    settle!([&b1], server.held(qa) == 1);
    off(&b1, &[]).await;

    online(&a1).await;
    settle!(
        [&a1],
        message(&a1, key).await.is_some() && server.held(qb) == 1
    );
    // B1 comes on and its outbox retry reaches A1 directly.
    online(&b1).await;
    link(&a1, &b1).await;
    settle!(
        [&a1, &b1],
        delivery(&b1, key).await == DeliveryState::Delivered
            && server.held(qb) == 0
            && receipt_jobs(&a1).await == 0
    );
    quiet(&[&a1, &b1]).await;
    assert_eq!(items_into(&server, &a1, qb), 1);
    assert_eq!(receipt_jobs(&a1).await, 0);
    assert_eq!(texts_from(&a1, conv, b1.peer).await.len(), 1);
}

/// Fix2 I4: the text reaches A1 directly first (its `Ack` is the delivery), and the queue's
/// copy comes after it: a duplicate, so no receipt job and nothing into B1's queue.
#[tokio::test]
async fn text_taken_directly_gets_no_receipt_for_its_queue_copy() {
    let (a1, b1, _net, conv, server) = announced().await;
    let (qa, qb) = (
        active(&a1).await.remove(0).queue_id,
        active(&b1).await.remove(0).queue_id,
    );
    off(&a1, &[&b1]).await;
    let key = send(&b1, &a1, 1, "direct first").await.key;
    settle!([&b1], server.held(qa) == 1);
    server.hold_recv(true);
    online(&a1).await;
    link(&a1, &b1).await;
    settle!(
        [&a1, &b1],
        delivery(&b1, key).await == DeliveryState::Delivered
    );
    off(&b1, &[&a1]).await;
    server.hold_recv(false);
    settle!([&a1], server.held(qa) == 0);
    quiet(&[&a1]).await;
    assert_eq!(receipt_jobs(&a1).await, 0);
    assert_eq!(items_into(&server, &a1, qb), 0);
    assert_eq!(texts_from(&a1, conv, b1.peer).await.len(), 1);
}

/// The phone's queue and handle, and the servers they are on.
struct Phone {
    server: Arc<FakeQueueServer>,
    proxy: Arc<FakePushProxy>,
    queue: QueueOwnRow,
    handle: Vec<u8>,
}

impl Phone {
    /// The handles that texts were pushed to, in order.
    fn pushes(&self) -> Vec<String> {
        let requests = self.proxy.push_requests().into_iter();
        requests
            .flat_map(|request| request.items)
            .filter(|item| matches!(item.kind, push_wire::PushItemKind::Cipher { .. }))
            .map(|item| item.handle)
            .collect()
    }

    /// The phone was told of one text: one push, and one entry in its queue.
    async fn is_told_once(&self, pc: &Fixture, b1: &Fixture) {
        let queue = self.queue.queue_id;
        settle!(
            [pc, b1],
            self.server.held(queue) == 1 && !self.pushes().is_empty()
        );
        quiet(&[pc, b1]).await;
        assert_eq!(self.pushes(), [BASE64URL_NOPAD.encode(&self.handle)]);
        assert_eq!(items_into(&self.server, b1, queue), 1);
        assert_eq!(self.server.held(queue), 1);
    }

    /// The PC, whose account the phone is of, puts one entry into the phone's queue. `offline`: its
    /// network is off when the phone's answer is due.
    async fn gets_an_entry(&self, pc: &Fixture, b1: &Fixture, offline: bool) {
        let queue = self.queue.queue_id;
        if offline {
            network(pc, NetworkOp::Stop).await;
            quiet(&[pc, b1]).await;
            assert_eq!(self.server.held(queue), 0);
            online(pc).await;
        }
        settle!([pc, b1], self.server.held(queue) == 1);
        quiet(&[pc, b1]).await;
        assert_eq!(items_into(&self.server, pc, queue), 1);
        assert!(self.pushes().is_empty());
    }

    /// Nothing goes to a server for the phone, also when B1 has given up on an answer (after 5 s, in
    /// real time).
    async fn is_told_nothing(&self, pc: &Fixture, b1: &Fixture) {
        tokio::time::sleep(Duration::from_secs(6)).await;
        quiet(&[pc, b1]).await;
        assert!(self.pushes().is_empty());
        assert_eq!(items_into(&self.server, b1, self.queue.queue_id), 0);
    }
}

/// A's devices and B1, which keeps a handle and a queue of each. B1's texts go to the first of A's
/// devices, the PC, and as copies to the others. The second is the phone.
async fn pc_and_phone<const N: usize>(
    seeds: [u8; N],
) -> ([Fixture; N], Fixture, Arc<Backend>, ConversationId, Phone) {
    let (mut a, b1, net, conv) = queue_accounts(&seeds).await;
    let server = queue_server(&net);
    let proxy = proxy(&net);
    // First: a device ignores a queue that is announced to it before it has the server's address.
    configure(&b1, QUEUE_URL);
    settle!([&b1], !active(&b1).await.is_empty());
    let mut ids = Vec::new();
    for (n, f) in a.iter().enumerate() {
        configure(f, QUEUE_URL);
        android(f, &format!("token-{n}")).await;
        ids.push(installation(f).await);
    }
    settle!(a.iter().chain([&b1]), {
        let mut announced = announced_by(&b1).await;
        for (f, id) in a.iter().zip(&ids) {
            announced = announced
                && announced_by(f).await
                && peer_queue(&b1, conv, f).await.flatten().is_some()
                && peer_handle(&b1, conv, *id).await.flatten().is_some();
        }
        announced
    });
    b1.account.push_configure(config(None)).unwrap();
    let (_, sessions) = b1.account.mls_test_sessions().await.unwrap();
    let mut order = sessions
        .iter()
        .filter_map(|s| ids.iter().position(|id| *id == s.0));
    a.swap(0, order.next().unwrap());
    let phone = Phone {
        server,
        proxy,
        queue: active(&a[1]).await.remove(0),
        handle: own_tag_handle(&a[1], conv).await.unwrap(),
    };
    let a = a.try_into().unwrap_or_else(|_| unreachable!());
    (a, b1, net, conv, phone)
}

/// B1 sends a text, and the PC takes it.
async fn taken_by_pc(b1: &Fixture, pc: &Fixture) -> MessageKey {
    let key = send(b1, pc, 1, "are you there").await.key;
    settle!(
        [pc, b1],
        delivery(b1, key).await == DeliveryState::Delivered && message(pc, key).await.is_some()
    );
    key
}

/// The phone left the network a moment ago, so its session still looks ready and it is sent a copy.
/// It does not answer, and is told by a push and by its queue.
#[tokio::test]
async fn phone_that_just_left_gets_one_push_and_one_queue_entry() {
    let ([pc, off], b1, _net, _conv, phone) = pc_and_phone([A1, A2]).await;
    let _off = stop(off);
    taken_by_pc(&b1, &pc).await;
    phone.is_told_once(&pc, &b1).await;
}

#[tokio::test]
async fn copy_answered_in_time_asks_no_server() {
    let ([pc, on], b1, _net, _conv, phone) = pc_and_phone([A1, A2]).await;
    let key = taken_by_pc(&b1, &pc).await;
    phone.is_told_nothing(&pc, &b1).await;
    assert!(message(&on, key).await.is_some());
}

/// The phone has the text, but its answer is late or its session ends first. The push that B1 sends
/// then shows nothing new there.
#[tokio::test]
async fn late_answer_shows_one_notification() {
    for closed in [false, true] {
        let ([pc, on], b1, _net, conv, phone) = pc_and_phone([A1, A2]).await;
        let point = chat_core::account::MessagePoint::Response;
        let mut answer = on.account.message_test_pause(point).await.unwrap();
        let key = taken_by_pc(&b1, &pc).await;
        answer.wait_entered().await;
        if closed {
            off(&on, &[&b1]).await;
        }
        phone.is_told_once(&pc, &b1).await;
        answer.release();
        assert!(message(&on, key).await.is_some());
        assert_eq!(alerts(&on, conv).len(), 1);
        let kind = phone.proxy.push_requests().remove(0).items.remove(0).kind;
        let push_wire::PushItemKind::Cipher { e } = kind else {
            panic!("not a cipher item");
        };
        let push = ReceivedPush::Cipher {
            tag: own_tag(&on, conv).await,
            ciphertext: BASE64URL_NOPAD.decode(e.as_bytes()).unwrap(),
        };
        let outcome = on
            .account
            .push_received(push, Duration::from_secs(20))
            .await;
        assert_eq!(outcome.unwrap(), PushOutcome::Updated);
        assert_eq!(alerts(&on, conv).len(), 1);
    }
}

/// B1 is stopped while it waits for the phone. It has no other device of its own, so nothing but the
/// open copy keeps the ciphertext in its log when it starts.
#[tokio::test]
async fn open_copy_is_decided_after_a_restart() {
    let ([pc, off], b1, net, _conv, phone) = pc_and_phone([A1, A2]).await;
    let _off = stop(off);
    taken_by_pc(&b1, &pc).await;
    let b1 = start_as(B, stop(b1), net).await;
    configure(&b1, QUEUE_URL);
    b1.account.push_configure(config(None)).unwrap();
    phone.is_told_once(&pc, &b1).await;
}

/// The same, but the phone is back when B1 starts. The PC is off, so the phone can have the text from
/// B1's copy only.
#[tokio::test]
async fn phone_back_on_a_new_session_gets_the_copy_and_no_push() {
    let ([pc, off], b1, net, _conv, phone) = pc_and_phone([A1, A2]).await;
    let off = stop(off);
    let key = taken_by_pc(&b1, &pc).await;
    let b1 = stop(b1);
    let _pc = stop(pc);
    let on = start(off, net.clone()).await;
    let b1 = start_as(B, b1, net).await;
    link(&b1, &on).await;
    configure(&b1, QUEUE_URL);
    b1.account.push_configure(config(None)).unwrap();
    let id = installation(&on).await;
    b1.account.mls_test_dial(on.peer, id).await.unwrap();
    // B1's clock stands still until then, so that it does not decide before.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while !ready_with(&b1, id) {
        assert!(tokio::time::Instant::now() < deadline, "no session");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settle!([&on, &b1], message(&on, key).await.is_some());
    phone.is_told_nothing(&on, &b1).await;
}

/// The `SEND` for the device that was off all along is still out when the phone's is due.
#[tokio::test]
async fn slow_first_send_does_not_swallow_the_late_one() {
    let ([pc, leaving, away], b1, _net, _conv, phone) = pc_and_phone([A1, A2, A3]).await;
    let queue = active(&away).await.remove(0).queue_id;
    off(&away, &[&b1]).await;
    phone.server.hold_sends(true);
    let _leaving = stop(leaving);
    taken_by_pc(&b1, &pc).await;
    let handle = BASE64URL_NOPAD.encode(&phone.handle);
    settle!([&pc, &b1], phone.pushes().contains(&handle));
    assert_eq!(phone.server.held(queue), 0);
    phone.server.hold_sends(false);
    settle!(
        [&pc, &b1],
        phone.server.held(queue) == 1 && phone.server.held(phone.queue.queue_id) == 1
    );
}

#[tokio::test]
async fn push_off_still_fills_the_queue() {
    let ([pc, off], b1, _net, _conv, phone) = pc_and_phone([A1, A2]).await;
    let mut settings = b1.account.queue_state().await.unwrap().services;
    settings.push_send = false;
    b1.account.set_service_settings(settings).await.unwrap();
    let _off = stop(off);
    taken_by_pc(&b1, &pc).await;
    settle!([&pc, &b1], phone.server.held(phone.queue.queue_id) == 1);
    quiet(&[&pc, &b1]).await;
    assert!(phone.pushes().is_empty());
}

/// B1 learns that the phone was unlinked, or deletes the contact, while it waits for the phone.
#[tokio::test]
async fn revoked_device_and_deleted_contact_get_nothing_late() {
    for deleted in [false, true] {
        let ([pc, off], b1, net, _conv, phone) = pc_and_phone([A1, A2]).await;
        let id = installation(&off).await;
        let _off = stop(off);
        taken_by_pc(&b1, &pc).await;
        if deleted {
            b1.account.delete_contact(pc.peer).await.unwrap();
        } else {
            let is_off = |seed: u8| {
                let device = derive_device(Secret32::from([seed; 32])).unwrap();
                device.installation_id() == id
            };
            let left = if is_off(A1) { A2 } else { A1 };
            let (at, until) = (NOW + 301, NOW + 604_800);
            let newer = packet(A, &[left], A, at, until, at * 1_000_000);
            publish(&net, A, &newer);
            b1.clock.set_unix_seconds(NOW + 1);
            b1.account.refresh_record(pc.peer).await.unwrap();
        }
        phone.is_told_nothing(&pc, &b1).await;
    }
}

/// The phone deleted B, and answers so.
#[tokio::test]
async fn copy_that_is_refused_gets_no_push() {
    let ([pc, on], b1, _net, conv, phone) = pc_and_phone([A1, A2]).await;
    on.account.delete_contact(b1.peer).await.unwrap();
    let key = taken_by_pc(&b1, &pc).await;
    let id = installation(&on).await;
    assert!(peer_handle(&b1, conv, id).await.flatten().is_some());
    phone.is_told_nothing(&pc, &b1).await;
    assert!(message(&on, key).await.is_none());
}

/// B1 is off, so A's text is pushed and goes into B1's queue first. B1 comes back and takes it from the
/// PC, and the phone, another device of A, gets its copy then. Returns B1 and the text.
async fn taken_after_a_push(
    pc: &Fixture,
    b1: Fixture,
    net: &Arc<Backend>,
    before_b1_is_back: impl FnOnce(),
) -> (Fixture, MessageKey) {
    off(&b1, &[pc]).await;
    let b1 = stop(b1);
    let key = send_to_b(pc, "from the PC").await;
    settle!(
        [pc],
        outbox(pc, key).await.pushed && outbox(pc, key).await.attempts > 0
    );
    before_b1_is_back();
    let b1 = start_as(B, b1, net.clone()).await;
    link(pc, &b1).await;
    settle!(
        [pc, &b1],
        delivery(pc, key).await == DeliveryState::Delivered
    );
    (b1, key)
}

async fn send_to_b(pc: &Fixture, body: &str) -> MessageKey {
    let messages = pc.account.messages();
    let sent = messages.send_text(peer_of(B), MessageId([1; 16]), body.into());
    sent.await.unwrap().key
}

/// The phone answers. Its queue has nothing to tell it.
#[tokio::test]
async fn copy_of_a_text_pushed_before_asks_no_server_for_my_phone() {
    let ([pc, on], b1, net, _conv, phone) = pc_and_phone([A1, A2]).await;
    pc.account.push_configure(config(None)).unwrap();
    let (b1, key) = taken_after_a_push(&pc, b1, &net, || ()).await;
    phone.is_told_nothing(&b1, &pc).await;
    assert!(message(&on, key).await.is_some());
}

/// The phone just left. Its queue gets the text, without a push, also when the PC is offline while it
/// would decide.
#[tokio::test]
async fn my_phone_that_just_left_gets_a_text_pushed_before() {
    for offline in [false, true] {
        let ([pc, on], b1, net, _conv, phone) = pc_and_phone([A1, A2]).await;
        pc.account.push_configure(config(None)).unwrap();
        let leave = || drop(stop(on));
        let (b1, _) = taken_after_a_push(&pc, b1, &net, leave).await;
        phone.gets_an_entry(&pc, &b1, offline).await;
    }
}

/// The phone of the sender itself. The text comes to it from its queue, without a push.
#[tokio::test]
async fn own_phone_that_just_left_gets_a_queue_entry() {
    for offline in [false, true] {
        let ([pc, off], b1, _net, _conv, phone) = pc_and_phone([A1, A2]).await;
        pc.account.push_configure(config(None)).unwrap();
        let _off = stop(off);
        let key = send_to_b(&pc, "from the PC").await;
        settle!(
            [&pc, &b1],
            delivery(&pc, key).await == DeliveryState::Delivered
        );
        phone.gets_an_entry(&pc, &b1, offline).await;
    }
}

/// A1 made a group that B1 never joined, and has announced its handle and its queue there. One of the
/// two (`a_deletes`) deletes the other, adds it again, at once or `later`, and writes to it. B1 gets A1's
/// handle and queue address like a new contact, without waiting for new ones, and A1 asks for no other
/// handle.
async fn deleted_and_added_again(a_deletes: bool, later: bool) {
    let (ra, rb) = (week_record(A, &[A1]), week_record(B, &[B1]));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let (_server, proxy) = (queue_server(&net), proxy(&net));
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let conv = conversation(&b1, &a1).await;
    let all = [&a1, &b1];
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    android(&a1, "token-a1").await;
    a1.account.mls_test_hold_delivery(true).await.unwrap();
    ensure(&a1, b1.peer).await;
    settle!(all, {
        let sent = push_state(&a1).await.deliveries;
        let refused = sent.iter().filter(|d| d.attempts >= 1);
        refused.map(|d| d.kind).collect::<Vec<_>>() == [1, 2]
    });

    let (me, other) = if a_deletes { (&a1, &b1) } else { (&b1, &a1) };
    me.account.delete_contact(other.peer).await.unwrap();
    a1.account.mls_test_hold_delivery(false).await.unwrap();
    if later {
        quiet(&all).await;
    }
    befriend(me, other).await;
    send(me, other, 1, "again").await;
    let id = installation(&a1).await;
    settle!(
        all,
        peer_handle(&b1, conv, id).await.flatten().is_some()
            && peer_queue(&b1, conv, &a1).await.flatten().is_some()
    );
    assert_eq!(proxy.handle_requests().len(), 1);
}

#[tokio::test]
async fn contact_i_added_again_gets_my_handle_and_queue_at_once() {
    for later in [false, true] {
        deleted_and_added_again(true, later).await;
    }
}

#[tokio::test]
async fn contact_that_added_me_again_gets_my_handle_and_queue_at_once() {
    for later in [false, true] {
        deleted_and_added_again(false, later).await;
    }
}

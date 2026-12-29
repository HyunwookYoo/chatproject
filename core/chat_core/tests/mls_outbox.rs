#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Task 8: the send-side guarantees the M4 suites (`message_auth.rs`, `message_outbox.rs`) prove
//! for kind 16, proved again between two M5 cores, where texts travel sealed (kind 17) and the
//! recipient's `Ack` takes the place of the M4 `Receipt`.
include!("support/mls_messaging.rs");

use chat_core::account::{AccountPhase, MessagePoint};

/// A third account, offline in one test.
const C: u8 = 3;
const C1: u8 = 15;
const A3: u8 = 16;

/// Two M5 cores sharing a group; attempts are driven by hand.
async fn manual() -> (Fixture, Fixture, Arc<Backend>, ConversationId) {
    let (a, b, net, conv) = setup(&[B1]).await;
    grouped(&a, &b, conv).await;
    for f in [&a, &b] {
        f.account.message_test_hold_scheduler(true).await.unwrap();
    }
    (a, b, net, conv)
}
async fn facts(f: &Fixture, key: MessageKey) -> chat_core::storage_fixture::MessageFacts {
    f.account
        .storage_test_fixture()
        .message_facts(key)
        .await
        .unwrap()
}
/// The delivery state as stored (readable also while the account's record has expired).
async fn stored_state(f: &Fixture, key: MessageKey) -> Option<MessageView> {
    f.account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .load_messages(key.conversation, None, 50)
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|m| m.key == key)
}
async fn attempt(f: &Fixture, key: MessageKey) -> Result<(), CoreError> {
    f.account
        .message_test_attempt(key, false, MessageMutation::None)
        .await
}
async fn lifecycle(f: &Fixture, suspend: bool) {
    if suspend {
        f.account.request_suspend();
    } else {
        f.account.request_resume();
    }
    lifecycle_idle_handle(&f.account).await;
}

#[tokio::test]
async fn lost_text_ack_retries_same_payload_without_duplicate_storage() {
    let (a, b, _net, conv) = manual().await;
    let m = send(&a, &b, 9, "private text").await;
    let mut pause = b
        .account
        .message_test_pause(MessagePoint::Response)
        .await
        .unwrap();
    let account = a.account.clone();
    let task = tokio::spawn(async move { attempt_on(&account, m.key).await });
    pause.wait_entered().await;
    // B stored the text; its record expires before the Ack is written.
    let stored = state(&b, conv).await.processed_mls;
    b.clock.set_unix_seconds(NOW + 600);
    pause.release();
    assert!(task.await.unwrap().is_err());
    b.clock.set_unix_seconds(NOW);
    assert_ne!(
        stored_state(&a, m.key).await.unwrap().state,
        DeliveryState::Delivered
    );
    let sealed = outbox(&a, m.key).await.wire;
    a.account.connect_account(b.peer).await.unwrap();
    attempt(&a, m.key).await.unwrap();
    // The same ciphertext went again; B recognised it and stored nothing new.
    let cts = app_ciphertexts(&a).await;
    assert_eq!(cts.len(), 2);
    assert_eq!(cts[0], cts[1]);
    assert_eq!(cts[0], mls_app_from_wire(&sealed).unwrap().1);
    assert_eq!(state(&b, conv).await.processed_mls, stored);
    assert_eq!(facts(&b, m.key).await.messages, 1);
    assert_eq!(delivery(&a, m.key).await, DeliveryState::Delivered);
    assert_eq!(facts(&a, m.key).await.jobs, 0);
}
async fn attempt_on(account: &AccountHandle, key: MessageKey) -> Result<(), CoreError> {
    account
        .message_test_attempt(key, false, MessageMutation::None)
        .await
}

#[tokio::test]
async fn same_wire_after_lost_ack_and_crash() {
    let (a, b, net, conv) = setup(&[B1]).await;
    grouped(&a, &b, conv).await;
    let mut pause = b
        .account
        .message_test_pause(MessagePoint::Response)
        .await
        .unwrap();
    // Automatic delivery sends it; B stores it, and A's app dies before the Ack arrives.
    let m = send(&a, &b, 9, "private text").await;
    tokio::time::timeout(Duration::from_secs(10), pause.wait_entered())
        .await
        .unwrap();
    let before = outbox(&a, m.key).await;
    assert_eq!(before.codec, Some(2));
    assert_eq!(facts(&b, m.key).await.messages, 1);
    let processed = state(&b, conv).await.processed_mls;
    let a = start(stop(a), net).await;
    link(&a, &b).await;
    let recovered = outbox(&a, m.key).await;
    assert_eq!(recovered.dispatch_state, 0);
    assert_eq!(recovered.wire, before.wire, "the same ciphertext is kept");
    settle!(
        [&a, &b],
        delivery(&a, m.key).await == DeliveryState::Delivered
    );
    pause.release();
    // B has the text once and opened no second ciphertext.
    assert_eq!(
        page(&b, conv)
            .await
            .iter()
            .filter(|x| x.key == m.key)
            .count(),
        1
    );
    assert_eq!(state(&b, conv).await.processed_mls, processed);
    for ct in app_ciphertexts(&a).await {
        assert_eq!(ct, mls_app_from_wire(&before.wire).unwrap().1);
    }
}

#[tokio::test]
async fn expiry_after_db_commit_sends_no_ack() {
    let (a, b, _net, _conv) = manual().await;
    let m = send(&a, &b, 9, "private text").await;
    // B's record expires right after B committed the opened text.
    b.account
        .storage_test_fixture()
        .message_clock_after_operation(b.clock.clone(), NOW + 600)
        .await;
    assert!(attempt(&a, m.key).await.is_err());
    let remote = facts(&b, m.key).await;
    assert_eq!(
        (remote.messages, remote.processed, remote.receipt_jobs),
        (1, 1, 0)
    );
    assert_eq!(facts(&a, m.key).await.jobs, 1);
    assert_ne!(
        stored_state(&a, m.key).await.unwrap().state,
        DeliveryState::Delivered
    );
}

#[tokio::test]
async fn expiry_after_response_handoff_sends_no_ack() {
    let (a, b, _net, _conv) = manual().await;
    let m = send(&a, &b, 9, "private text").await;
    // The checkpoint is keyed: it holds exactly the Ack that stores this text.
    let replies = b.account.message_test_write_starts().await.unwrap().1;
    let (mut response, _first_byte) = b.account.message_ack_pause(m.key).await.unwrap();
    let account = a.account.clone();
    let task = tokio::spawn(async move { attempt_on(&account, m.key).await });
    response.wait_entered().await;
    assert_eq!(facts(&b, m.key).await.messages, 1);
    b.clock.set_unix_seconds(NOW + 600);
    response.release();
    assert!(task.await.unwrap().is_err());
    assert_eq!(
        b.account.message_test_write_starts().await.unwrap().1,
        replies,
        "no Ack was written"
    );
    assert_eq!(facts(&a, m.key).await.jobs, 1);
}

#[tokio::test]
async fn expiry_after_stream_open_sends_no_message_bytes() {
    let (a, b, _net, _conv) = manual().await;
    let m = send(&a, &b, 9, "private text").await;
    let counts = b
        .account
        .storage_test_fixture()
        .message_counts()
        .await
        .unwrap();
    let mut pause = a
        .account
        .message_test_pause(MessagePoint::FirstByte)
        .await
        .unwrap();
    let account = a.account.clone();
    let task = tokio::spawn(async move { attempt_on(&account, m.key).await });
    pause.wait_entered().await;
    let local = facts(&a, m.key).await;
    assert_eq!(local.attempted_receivers, vec![installation(&b).await]);
    assert_eq!(local.dispatch_state, Some(1));
    a.clock.set_unix_seconds(NOW + 600);
    pause.release();
    assert!(task.await.unwrap().is_err());
    assert_eq!(a.account.message_test_write_starts().await.unwrap().0, 0);
    assert_eq!(app_ciphertexts(&a).await.len(), 0);
    assert_eq!(
        b.account
            .storage_test_fixture()
            .message_counts()
            .await
            .unwrap(),
        counts
    );
    // The own record ran over under it. The text is not refused.
    assert_eq!(stored_state(&a, m.key).await.unwrap().state, DeliveryState::Queued);
}

#[tokio::test]
async fn delayed_connection_acquisition_lifecycle_sends_zero_payload() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a = device(A, A1, &ra, &net).await;
    let b = device(B, B1, &rb, &net).await;
    link(&a, &b).await;
    // No invite introductions: they would dial and send before the message path does.
    for f in [&a, &b] {
        f.account.intro_test_hold(true).await.unwrap();
    }
    befriend(&a, &b).await;
    befriend(&b, &a).await;
    // No session yet: the message path acquires one (and is stopped on the way).
    let mut pause = a
        .account
        .message_test_pause(MessagePoint::Proof)
        .await
        .unwrap();
    let m = send(&a, &b, 9, "private text").await;
    tokio::time::timeout(Duration::from_secs(5), pause.wait_entered())
        .await
        .unwrap();
    lifecycle(&a, true).await;
    pause.release();
    a.account.snapshot().await.unwrap();
    assert_eq!(
        b.account
            .storage_test_fixture()
            .message_counts()
            .await
            .unwrap()
            .0,
        0
    );
    lifecycle(&a, false).await;
    assert_eq!(a.account.message_test_write_starts().await.unwrap().0, 0);
    assert!(frames(&a).await.is_empty(), "nothing at all was sent");
    online(&a).await;
    link(&a, &b).await;
    settle!(
        [&a, &b],
        delivery(&a, m.key).await == DeliveryState::Delivered
    );
    assert!(frames(&a).await.iter().all(|f| kind(f) == 17));
}

#[tokio::test]
async fn live_attempt_survives_lifecycle_until_actual_completion_without_duplicate() {
    let (a, b, _net, conv) = setup(&[B1]).await;
    grouped(&a, &b, conv).await;
    a.account.message_test_hold_scheduler(true).await.unwrap();
    let m = send(&a, &b, 9, "private text").await;
    let mut pause = a
        .account
        .message_test_pause(MessagePoint::FirstByte)
        .await
        .unwrap();
    let account = a.account.clone();
    let task = tokio::spawn(async move { attempt_on(&account, m.key).await });
    pause.wait_entered().await;
    lifecycle(&a, true).await;
    lifecycle(&a, false).await;
    online(&a).await;
    link(&a, &b).await;
    a.clock.advance_monotonic_ms(300_000);
    // The actual task is still at its pause: restore cannot claim it completed.
    let local = facts(&a, m.key).await;
    assert_eq!(local.dispatch_state, Some(1));
    assert_eq!(local.retry.unwrap().0, 1);
    assert_eq!(a.account.message_test_write_starts().await.unwrap().0, 0);
    a.account.message_test_hold_scheduler(false).await.unwrap();
    pause.release();
    assert!(task.await.unwrap().is_err());
    settle!(
        [&a, &b],
        delivery(&a, m.key).await == DeliveryState::Delivered
    );
    assert_eq!(a.account.message_test_write_starts().await.unwrap().0, 1);
    assert_eq!(app_ciphertexts(&a).await.len(), 1);
}

#[tokio::test]
async fn cancel_then_late_receipt_keeps_both_facts() {
    let (a, b, _net, conv) = setup(&[B1]).await;
    grouped(&a, &b, conv).await;
    let mut pause = a
        .account
        .message_test_pause(MessagePoint::FirstByte)
        .await
        .unwrap();
    let m = send(&a, &b, 9, "private text").await;
    tokio::time::timeout(Duration::from_secs(10), pause.wait_entered())
        .await
        .expect("the automatic attempt must enter the checkpoint");
    let cancelled = a.account.messages().cancel_send(m.key).await.unwrap();
    assert!(cancelled.cancel_requested);
    assert_eq!(cancelled.state, DeliveryState::Cancelled);
    assert_eq!(facts(&a, m.key).await.jobs, 0);
    // The App frame already on its way is stored and Acked: delivered, and still cancelled.
    pause.release();
    settle!(
        [&a, &b],
        delivery(&a, m.key).await == DeliveryState::Delivered
    );
    let view = message(&a, m.key).await.unwrap();
    assert!(view.cancel_requested);
    assert_eq!(facts(&a, m.key).await.jobs, 0);
    assert!(message(&b, m.key).await.is_some());
    assert!(attempt(&a, m.key).await.is_err());
}

#[tokio::test]
async fn backoff_caps_without_exhaustion() {
    let (a, b, _net, conv) = manual().await;
    let m = send(&a, &b, 9, "never opened").await;
    // B lost its group: every attempt is refused (class 4) and backs off, nothing is spent.
    b.account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_drop_group(conv)
        .await
        .unwrap();
    let mut delays = Vec::new();
    for count in 1..=11 {
        assert!(attempt(&a, m.key).await.is_err());
        let local = facts(&a, m.key).await;
        let (attempts, delay, _) = local.retry.unwrap();
        assert_eq!(attempts, count);
        assert_eq!(local.jobs, 1);
        delays.push(delay / 1000);
    }
    assert_eq!(delays, [1, 2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
    assert_eq!(outbox(&a, m.key).await.reencrypts, 0);
    a.account
        .storage_test_fixture()
        .saturate_message_attempts(m.key, false)
        .await
        .unwrap();
    assert!(attempt(&a, m.key).await.is_err());
    let local = facts(&a, m.key).await;
    let (attempts, delay, _) = local.retry.unwrap();
    assert_eq!((attempts, delay), (u32::MAX as u64, 300_000));
    assert_eq!(local.jobs, 1);
    assert_eq!(delivery(&a, m.key).await, DeliveryState::Queued);
}

#[tokio::test]
async fn offline_peer_does_not_starve_other_peer() {
    let (a, b, net, _conv) = setup(&[B1]).await;
    let rc = record(C, &[C1], 0);
    publish(&net, C, &rc);
    let c = device(C, C1, &rc, &net).await;
    befriend(&a, &c).await;
    befriend(&c, &a).await;
    a.route(&c).await;
    c.slot
        .network()
        .unwrap()
        .execute(NetworkOp::Stop)
        .await
        .unwrap();
    let messages = a.account.storage_test_fixture().messages().await.unwrap();
    for id in 0..40 {
        messages
            .enqueue(c.peer, MessageId([id; 16]), "queued".into(), NOW * 1000)
            .await
            .unwrap();
    }
    let online_text = send(&a, &b, 99, "to the online peer").await;
    settle!(
        [&a, &b],
        delivery(&a, online_text.key).await == DeliveryState::Delivered
    );
    let page = messages.list_conversations(None, 50).await.unwrap();
    let blocked = page.items.iter().find(|x| x.peer == Some(c.peer)).unwrap();
    let rows = messages.load_messages(blocked.id, None, 50).await.unwrap();
    assert_eq!(rows.items.len(), 40);
    assert!(
        rows.items
            .iter()
            .all(|x| x.state != DeliveryState::Delivered)
    );
}

#[tokio::test]
async fn lost_ack_after_restart_is_not_taken_for_an_m4_refusal() {
    let (a, b, net, conv) = setup(&[B1]).await;
    grouped(&a, &b, conv).await;
    // A restarts: what it saw this run is gone, but B's device still holds a leaf in the group.
    let a = start(stop(a), net).await;
    link(&a, &b).await;
    for f in [&a, &b] {
        f.account.message_test_hold_scheduler(true).await.unwrap();
    }
    a.account.connect_account(b.peer).await.unwrap();
    let m = send(&a, &b, 9, "private text").await;
    let mut pause = b
        .account
        .message_test_pause(MessagePoint::Response)
        .await
        .unwrap();
    let account = a.account.clone();
    let task = tokio::spawn(async move { attempt_on(&account, m.key).await });
    pause.wait_entered().await;
    // B closes the connection without an answer (its record expired before the Ack).
    b.clock.set_unix_seconds(NOW + 600);
    pause.release();
    assert!(task.await.unwrap().is_err());
    b.clock.set_unix_seconds(NOW);
    // An M5 peer's lost answer, not an M4 refusal: written, and not waiting for an update.
    let row = outbox(&a, m.key).await;
    assert!(!row.waiting_peer_update);
    assert_eq!(
        stored_state(&a, m.key).await.unwrap().state,
        DeliveryState::SentDirect
    );
}

/// A queued text starts its first attempt at once: with the actor's 100 ms tick held, nothing
/// but the send itself can start it, and it still reaches the network and is delivered.
#[tokio::test]
async fn queued_text_goes_out_without_waiting_for_the_tick() {
    let (a, b, _net, conv) = setup(&[B1]).await;
    grouped(&a, &b, conv).await;
    a.account.message_test_hold_tick(true).await.unwrap();
    let mut pause = a
        .account
        .message_test_pause(MessagePoint::Prelaunch)
        .await
        .unwrap();
    let m = send(&a, &b, 9, "private text").await;
    tokio::time::timeout(Duration::from_secs(10), pause.wait_entered())
        .await
        .expect("the first attempt waited for the tick");
    pause.release();
    // No clock moves here: the poll a clock change wakes does not run either.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while delivery(&a, m.key).await != DeliveryState::Delivered {
        assert!(tokio::time::Instant::now() < deadline, "not delivered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

const DAYS_8: u64 = 8 * 86_400;

/// Whether the record servers answer.
fn servers(net: &Backend, answer: bool) {
    net.offline.store(!answer, Ordering::SeqCst);
    *net.publish_error.lock().unwrap() = (!answer).then_some(ErrorCode::RecordUnavailable);
}
/// `f` publishes an account record that is good now, and sees it.
async fn gets_its_record(f: &Fixture) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while f.view().await.phase != AccountPhase::Active {
        assert!(tokio::time::Instant::now() < deadline, "no good record");
        let _ = f.account.refresh_record(f.peer).await;
    }
}
/// Waits until the text is delivered. No clock moves, so no wait between two tries ends. It is never blocked.
async fn arrives(f: &Fixture, key: MessageKey) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        match stored_state(f, key).await.unwrap().state {
            DeliveryState::Delivered => return,
            state => assert_ne!(state, DeliveryState::Blocked),
        }
        assert!(tokio::time::Instant::now() < deadline, "not delivered");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
/// 20 seconds of the scheduler's clock in which the text waits.
async fn waits(f: &Fixture, key: MessageKey) {
    for _ in 0..20 {
        f.clock.advance_monotonic_ms(1_000);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(stored_state(f, key).await.unwrap().state, DeliveryState::Queued);
    }
}
/// A and B share a group. A writes a text that does not go out, and opens the app again after 8 days.
/// B was on all the time.
async fn back_after_8_days(
    answer: bool,
) -> (Fixture, Fixture, Arc<Backend>, ConversationId, MessageKey) {
    let (a, b, net, conv) = manual().await;
    let m = send(&a, &b, 9, "from before").await;
    let dir = stop(a);
    b.clock.set_unix_seconds(NOW + DAYS_8);
    gets_its_record(&b).await;
    servers(&net, answer);
    let a = start_as_at(A, dir, net.clone(), NOW + DAYS_8).await;
    link(&a, &b).await;
    (a, b, net, conv, m.key)
}

#[tokio::test]
async fn texts_wait_for_the_own_record_after_8_days_and_then_go_at_once() {
    for at_once in [true, false] {
        let (a, b, net, _, before) = back_after_8_days(at_once).await;
        let after = send(&a, &b, 10, "from after").await.key;
        if !at_once {
            waits(&a, before).await;
            waits(&a, after).await;
            servers(&net, true);
        }
        gets_its_record(&a).await;
        arrives(&a, before).await;
        arrives(&a, after).await;
    }
}

/// After 8 days the contact's record is over as well. The servers do not have the new one yet.
#[tokio::test]
async fn a_text_waits_for_the_record_of_its_contact() {
    let (a, b, net, _, before) = back_after_8_days(false).await;
    servers(&net, true);
    let record = net.packets.lock().unwrap().remove(&b.peer).unwrap();
    gets_its_record(&a).await;
    waits(&a, before).await;
    net.packets.lock().unwrap().insert(b.peer, record);
    settle!([&a], stored_state(&a, before).await.unwrap().state == DeliveryState::Delivered);
}

/// The contact is the one who comes back. It lets nobody in before its own record is good.
#[tokio::test]
async fn a_text_to_a_contact_who_is_back_after_8_days_is_not_blocked() {
    let (a, b, net, _) = manual().await;
    let (dir_a, dir, late) = (stop(a), stop(b), NOW + DAYS_8);
    let a = start_as_at(A, dir_a, net.clone(), late).await;
    gets_its_record(&a).await;
    // B's new record is out, and B does not see it yet.
    publish(&net, B, &packet(B, &[B1], B, late, late + 600, late * 1_000_000));
    a.account.refresh_record(peer_of(B)).await.unwrap();
    let hold = Arc::new(tokio::sync::Notify::new());
    net.lookup_holds.lock().unwrap().insert(peer_of(B), hold.clone());
    let b = start_as_at(B, dir, net.clone(), late).await;
    link(&a, &b).await;
    assert_ne!(b.view().await.phase, AccountPhase::Active);
    let m = send(&a, &b, 9, "hello").await;
    waits(&a, m.key).await;

    net.lookup_holds.lock().unwrap().clear();
    hold.notify_waiters();
    gets_its_record(&b).await;
    settle!([&a], stored_state(&a, m.key).await.unwrap().state == DeliveryState::Delivered);
}

/// A is back after 8 days and has a good record. Its contact B is gone: the servers have only the
/// record of B that is over. The texts of A are from before.
async fn contact_is_gone(
    texts: u8,
    mailbox: bool,
) -> (Fixture, tempfile::TempDir, Arc<Backend>, Vec<MessageKey>) {
    let (a, b, net, _) = manual().await;
    let mut keys = Vec::new();
    for n in 0..texts {
        keys.push(send(&a, &b, 20 + n, "from before").await.key);
    }
    a.account.set_mailbox(mailbox).await.unwrap();
    let (dir_a, dir_b) = (stop(a), stop(b));
    let a = start_as_at(A, dir_a, net.clone(), NOW + DAYS_8).await;
    gets_its_record(&a).await;
    (a, dir_b, net, keys)
}
/// B is back after 8 days as well, with a good record that the servers have.
async fn contact_is_back(dir: tempfile::TempDir, net: &Arc<Backend>) -> Fixture {
    let b = start_as_at(B, dir, net.clone(), NOW + DAYS_8).await;
    gets_its_record(&b).await;
    b
}
/// How often B was looked up.
fn lookups(net: &Backend) -> usize {
    let looked_up = net.looked_up.lock().unwrap();
    looked_up.iter().filter(|peer| **peer == peer_of(B)).count()
}
async fn pass(f: &Fixture, seconds: u64, step: u64) {
    for _ in 0..seconds / step {
        f.clock.advance_monotonic_ms(step * 1_000);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}
async fn is_looked_up_at_once(net: &Backend, before: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while lookups(net) == before {
        assert!(tokio::time::Instant::now() < deadline, "no lookup");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Both are connected, so no text waits for its next try, whoever connected.
#[tokio::test]
async fn texts_that_wait_go_at_once_when_the_contact_is_back() {
    for contact_connects in [true, false] {
        let (a, b, net, _) = manual().await;
        let mut keys = Vec::new();
        for n in 0..3 {
            keys.push(send(&a, &b, 20 + n, "from before").await.key);
        }
        let (dir_a, dir_b) = (stop(a), stop(b));
        let a = start(dir_a, net.clone()).await;
        // Each text waits for a minute or more now.
        pass(&a, 200, 1).await;
        for key in &keys {
            let (_, delay, _) = facts(&a, *key).await.retry.unwrap();
            assert!(delay >= 64_000, "{delay}");
        }
        let b = start_as_at(B, dir_b, net.clone(), NOW).await;
        link(&a, &b).await;
        if contact_connects {
            b.account.connect_account(a.peer).await.unwrap();
        } else {
            keys.push(send(&a, &b, 9, "from after").await.key);
        }
        for key in keys {
            arrives(&a, key).await;
        }
    }
}

/// The device of a contact that is there ends the connection at each text. No text makes the others
/// try again.
#[tokio::test]
async fn texts_that_end_the_connection_do_not_wake_each_other() {
    let (a, b, _, _) = manual().await;
    b.account.message_test_m4_peer_closing(true).await.unwrap();
    link(&a, &b).await;
    for n in 0..3 {
        send(&a, &b, 20 + n, "hello").await;
    }
    a.account.message_test_hold_scheduler(false).await.unwrap();
    pass(&a, 120, 1).await;
    // The waits of each text have grown to 64 s. No clock moves from here.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = a.account.message_test_write_starts().await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(a.account.message_test_write_starts().await.unwrap(), before);
}

/// The contact is gone for good. It is looked up once for all its texts, soon at first and then less
/// often, but at least once an hour.
#[tokio::test]
async fn a_contact_who_is_gone_is_looked_up_once_an_hour() {
    let day = async |texts, mailbox| {
        let (a, _dir, net, _) = contact_is_gone(texts, mailbox).await;
        let before = lookups(&net);
        pass(&a, 70, 1).await;
        let first = lookups(&net) - before;
        assert!((5..=8).contains(&first), "{texts} {mailbox}: {first} in 70 s");
        pass(&a, 86_400 - 70, 90).await;
        let all = lookups(&net) - before;
        assert!((28..=40).contains(&all), "{texts} {mailbox}: {all} in a day");
    };
    tokio::join!(day(1, false), day(3, false), day(1, true), day(3, true));
}

/// Such a rest ends when the person does something, and when the contact is there.
#[tokio::test]
async fn the_rest_of_a_contact_ends_with_a_new_text_a_retry_and_a_start() {
    let (a, dir, net, keys) = contact_is_gone(3, false).await;
    pass(&a, 4 * 3_600, 90).await;
    let rest = lookups(&net);
    pass(&a, 600, 30).await;
    assert_eq!(lookups(&net), rest, "it does not rest");

    // "Try again" at a text needs a good record of the contact, so it says no, but it looks for one.
    a.account.messages().retry_send(keys[0]).await.unwrap_err();
    is_looked_up_at_once(&net, rest).await;
    pass(&a, 4 * 3_600, 90).await;

    let before = lookups(&net);
    let messages = a.account.messages();
    messages.send_text(peer_of(B), MessageId([9; 16]), "new".into()).await.unwrap();
    is_looked_up_at_once(&net, before).await;
    pass(&a, 4 * 3_600, 90).await;

    // The app goes to the background and comes back.
    let before = lookups(&net);
    a.account.request_suspend();
    lifecycle_idle_handle(&a.account).await;
    a.account.request_resume();
    lifecycle_idle_handle(&a.account).await;
    pass(&a, 300, 10).await;
    assert!(lookups(&net) > before, "a start");
    pass(&a, 4 * 3_600, 90).await;

    let a = start_as_at(A, stop(a), net.clone(), NOW + DAYS_8).await;
    let before = lookups(&net);
    pass(&a, 300, 10).await;
    assert!(lookups(&net) > before, "a start of the process");
    pass(&a, 4 * 3_600, 90).await;

    let b = contact_is_back(dir, &net).await;
    link(&a, &b).await;
    b.account.connect_account(a.peer).await.unwrap();
    for key in keys {
        arrives(&a, key).await;
    }
}

/// The person comes back to the app on Android or a desktop. It looks for the contact at once, but a
/// desktop says so at each window focus, and those that come one after the other start no more lookups.
#[tokio::test]
async fn the_rest_of_a_contact_ends_when_the_person_comes_back() {
    let (a, _dir, net, _) = contact_is_gone(3, true).await;
    pass(&a, 4 * 3_600, 90).await;
    let rest = lookups(&net);
    pass(&a, 600, 30).await;
    assert_eq!(lookups(&net), rest, "it does not rest");
    a.account.nudge_record().await.unwrap();
    is_looked_up_at_once(&net, rest).await;
    for _ in 0..10 {
        a.account.nudge_record().await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert_eq!(lookups(&net), rest + 1);
}

/// Without an answer nobody knows whether the contact is back.
#[tokio::test]
async fn a_contact_is_looked_up_soon_after_the_servers_come_back() {
    let (a, _dir, net, _) = contact_is_gone(3, true).await;
    net.offline.store(true, Ordering::SeqCst);
    let before = lookups(&net);
    pass(&a, 4 * 3_600, 90).await;
    let out = lookups(&net) - before;
    assert!(out <= 60, "{out} without a server");
    net.offline.store(false, Ordering::SeqCst);
    let before = lookups(&net);
    pass(&a, 360, 10).await;
    assert!(lookups(&net) > before);
}

/// Earlier versions blocked a text when an account record was only over.
#[tokio::test]
async fn a_text_an_earlier_version_blocked_goes_after_a_restart_unless_it_is_refused() {
    use chat_core::BlockReason::{Account, ContactRequired};
    for (reason, changed) in [(Account, false), (ContactRequired, false), (Account, true)] {
        let (a, b, net, _) = manual().await;
        let m = send(&a, &b, 9, "from before").await;
        a.account.storage_test_fixture().messages().await.unwrap().hold(m.key, reason).await.unwrap();
        if changed {
            // A recovery of B's account: a new list of the same generation asks nothing.
            publish(&net, B, &packet(B, &[B2], 9, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000));
            let error = a.account.refresh_record(b.peer).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::RecordConflict);
        }
        let a = start(stop(a), net.clone()).await;
        link(&a, &b).await;
        if (reason, changed) == (Account, false) {
            settle!([&a], stored_state(&a, m.key).await.unwrap().state == DeliveryState::Delivered);
            continue;
        }
        stays_blocked(&a, m.key, reason).await;
    }
}
async fn stays_blocked(a: &Fixture, key: MessageKey, reason: chat_core::BlockReason) {
    for _ in 0..20 {
        a.clock.advance_monotonic_ms(1_000);
        tokio::time::sleep(Duration::from_millis(50)).await;
        let text = stored_state(a, key).await.unwrap();
        assert_eq!((text.state, text.block), (DeliveryState::Blocked, Some(reason)));
    }
    let tried = |e: &CoreEvent| matches!(e, CoreEvent::MessageStateChanged { .. });
    assert!(!a.events.0.lock().unwrap().iter().any(tried), "it was tried again");
}

/// The own account is what holds the text back: a conflict, also of a record that is over, or this
/// device was removed.
#[tokio::test]
async fn a_text_an_earlier_version_blocked_stays_while_the_own_account_is_not_good() {
    use chat_core::BlockReason::Account;
    for (removed, late) in [(false, 0), (false, DAYS_8), (true, 0)] {
        let (ra, rb) = (record(A, &[A1, A2, A3], 0), record(B, &[B1], 0));
        let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
        let a = device(A, A1, &ra, &net).await;
        let b = device(B, B1, &rb, &net).await;
        link(&a, &b).await;
        befriend(&a, &b).await;
        befriend(&b, &a).await;
        a.account.message_test_hold_scheduler(true).await.unwrap();
        let m = send(&a, &b, 9, "from before").await;
        a.account.storage_test_fixture().messages().await.unwrap().hold(m.key, Account).await.unwrap();
        if removed {
            // A2 removes A1, and A3 tells it so.
            let a2 = device(A, A2, &ra, &net).await;
            let a3 = device(A, A3, &ra, &net).await;
            link(&a, &a3).await;
            a3.account.connect_account(a.peer).await.unwrap();
            let own = installation(&a).await;
            let _ = a2.account.revoke_device(own).await;
            let revoke = a2.view().await.publication.tombstones.remove(0);
            let _ = a3.account.mls_test_exchange_bytes(own, revoke.to_frame()[4..].to_vec()).await;
            assert_eq!(a.view().await.publication.tombstones, [revoke]);
            publish(&net, A, &ra);
        } else {
            publish(&net, A, &record(A, &[A2], 1));
            let error = a.account.refresh_record(a.peer).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::RecordConflict);
        }
        let a = start_as_at(A, stop(a), net.clone(), NOW + late).await;
        link(&a, &b).await;
        stays_blocked(&a, m.key, Account).await;
    }
}

/// A phone that was empty can start with an old clock. A record that is too new for it is no reason to
/// block a text either: the own one, or the contact's.
#[tokio::test]
async fn a_text_waits_while_the_clock_is_behind() {
    for (behind, step) in [(3_600, 0), (500, 500)] {
        let (a, b, net, _) = manual().await;
        if step > 0 {
            for f in [&a, &b] {
                f.clock.set_unix_seconds(NOW + step);
            }
            publish(&net, B, &record(B, &[B1], step));
            for f in [&a, &b] {
                f.account.refresh_record(b.peer).await.unwrap();
            }
        }
        let a = start_as_at(A, stop(a), net.clone(), NOW + step - behind).await;
        link(&a, &b).await;
        let m = send(&a, &b, 9, "hello").await;
        waits(&a, m.key).await;
        a.clock.set_unix_seconds(NOW + step);
        settle!([&a], stored_state(&a, m.key).await.unwrap().state == DeliveryState::Delivered);
    }
}

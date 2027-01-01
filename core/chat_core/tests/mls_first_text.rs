#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! The first text of a chat, when the other side does not join at the first Welcome. It answers `Busy`
//! until it knows the group's first-Commit hash, and the text that came with the Welcome backs off. The
//! text goes as soon as the device has joined, not at the end of that back-off.
include!("support/contact_network.rs");

/// A wrote `texts` texts offline, and each was tried often enough to wait for a minute and more. B is here
/// now and does not get the hash, so that it takes no Welcome. Every text was tried with one. Returns A, B,
/// the backend, the conversation and the texts. The clocks stand still.
async fn refused(texts: u8) -> (Fixture, Fixture, Arc<Backend>, ConversationId, Vec<MessageKey>) {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a = device(A, A1, &ra, &net).await;
    let b = device(B, B1, &rb, &net).await;
    befriend(&b, &a).await;
    befriend(&a, &b).await;
    let conv = conversation(&a, &b).await;
    conversation(&b, &a).await;
    offline(&a, true).await;
    let mut keys = Vec::new();
    for n in 1..=texts {
        keys.push(send(&a, &b, n, &format!("text {n}")).await.key);
    }
    for key in &keys {
        settle!([&a], outbox(&a, *key).await.attempts >= 7);
    }
    b.account.mls_test_hold_answers(true).await.unwrap();
    offline(&a, false).await;
    online(&a).await;
    link(&a, &b).await;
    a.account.connect_account(b.peer).await.unwrap();
    for key in &keys {
        until("no try with a Welcome", async || last_try(&a, *key).await == Some("transient_busy")).await;
    }
    (a, b, net, conv, keys)
}

async fn offline(f: &Fixture, offline: bool) {
    f.slot.network().unwrap().execute(NetworkOp::SetOffline { offline }).await.unwrap();
}

async fn last_try(f: &Fixture, key: MessageKey) -> Option<&'static str> {
    f.account.message_test_outbox(key).await.unwrap().attempt
}

/// Waits for this while no clock moves.
async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !done().await {
        assert!(tokio::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The devices' clocks go on, second by second with time to answer in between, until B has the group.
/// Returns how many of `keys` B has without another second.
async fn joins(a: &Fixture, b: &Fixture, conv: ConversationId, keys: &[MessageKey]) -> usize {
    for _ in 0..40 {
        if state(b, conv).await.group_epoch.is_some() {
            break;
        }
        a.clock.advance_seconds(1).unwrap();
        b.clock.advance_seconds(1).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert!(state(b, conv).await.group_epoch.is_some(), "B took no Welcome");
    // Long for the texts to go one after the other, and no time at all for the clocks.
    for _ in 0..200 {
        if arrived(b, keys).await == keys.len() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    arrived(b, keys).await
}

async fn arrived(b: &Fixture, keys: &[MessageKey]) -> usize {
    let mut n = 0;
    for key in keys {
        n += usize::from(message(b, *key).await.is_some());
    }
    n
}

/// What A sent B1: the Welcomes and texts, and the Welcomes that went without a text.
async fn sent_to_b(a: &Fixture) -> (usize, usize) {
    (frames(a).await.len(), a.account.mls_test_sent_frames_to(id_of(B1)).await.unwrap().len())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_goes_once_its_welcome_is_taken() {
    let (a, b, _net, conv, keys) = refused(1).await;
    b.account.mls_test_hold_answers(false).await.unwrap();
    assert_eq!(joins(&a, &b, conv, &keys).await, 1, "B has the group, and the text still waits");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_text_that_waits_goes_once_the_welcome_is_taken() {
    let (a, b, _net, conv, keys) = refused(3).await;
    b.account.mls_test_hold_answers(false).await.unwrap();
    assert_eq!(joins(&a, &b, conv, &keys).await, 3, "texts that B has");
}

/// A starts again while its text waits for B to join.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_goes_once_its_welcome_is_taken_after_a_restart() {
    let (a, b, net, conv, keys) = refused(1).await;
    let a = start(stop(a), net).await;
    link(&a, &b).await;
    a.account.connect_account(b.peer).await.unwrap();
    until("no try after the restart", async || last_try(&a, keys[0]).await == Some("transient_busy")).await;
    b.account.mls_test_hold_answers(false).await.unwrap();
    assert_eq!(joins(&a, &b, conv, &keys).await, 1, "B has the group, and the text still waits");
}

/// B never joins. In ten minutes the Welcome goes as often as its back-off allows, and the text as often as
/// its own does: each about ten times at most.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_device_that_never_joins_is_not_asked_more_often() {
    let (a, b, _net, conv, keys) = refused(1).await;
    let before = sent_to_b(&a).await;
    pass(&[&a, &b], 600).await;
    let after = sent_to_b(&a).await;
    assert!(after.0 - before.0 + after.1 - before.1 <= 20, "{before:?} {after:?}");
    assert_eq!(state(&b, conv).await.group_epoch, None);
    assert_eq!(arrived(&b, &keys).await, 0);
}

/// B took the Welcome, and A deletes it before the answer comes. Nothing goes to B any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_contact_gets_no_text_when_it_joins() {
    let (a, b, _net, conv, keys) = refused(1).await;
    a.account.mls_test_hold_welcomes(true).await.unwrap();
    b.account.mls_test_hold_answers(false).await.unwrap();
    assert_eq!(joins(&a, &b, conv, &keys).await, 0);
    a.account.delete_contact(b.peer).await.unwrap();
    let before = sent_to_b(&a).await;
    a.account.mls_test_hold_welcomes(false).await.unwrap();
    pass(&[&a, &b], 400).await;
    assert_eq!(sent_to_b(&a).await, before);
    assert_eq!(arrived(&b, &keys).await, 0);
}

/// B has two devices, and only B2 joins. The text that B1 refused is not sent on and on for that. When B1
/// joins too, both have it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_reaches_both_devices_that_join_one_after_the_other() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let b2 = device(B, B2, &rb, &net).await;
    for b in [&b1, &b2] {
        link(&a, b).await;
        befriend(b, &a).await;
        conversation(b, &a).await;
    }
    befriend(&a, &b1).await;
    let conv = conversation(&a, &b1).await;
    for b in [&b1, &b2] {
        b.account.connect_account(a.peer).await.unwrap();
    }
    settle!([&a, &b1, &b2], reaches(&b1, A1).await && reaches(&b2, A1).await);
    for b in [&b1, &b2] {
        b.account.mls_test_hold_answers(true).await.unwrap();
    }
    let key = send(&a, &b1, 1, "text").await.key;
    settle!([&a], outbox(&a, key).await.attempts >= 4);
    let before = outbox(&a, key).await.attempts;
    b2.account.mls_test_hold_answers(false).await.unwrap();
    joins(&a, &b2, conv, &[]).await;
    pass(&[&a, &b1, &b2], 2).await;
    let tries = outbox(&a, key).await.attempts - before;
    assert!(tries <= 3, "{tries} more tries as B2 joined");
    b1.account.mls_test_hold_answers(false).await.unwrap();
    assert_eq!(joins(&a, &b1, conv, &[key]).await, 1, "B1 has the group, and the text still waits");
    settle!([&a, &b1, &b2], message(&b2, key).await.is_some());
}

#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared M4 harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A contact links or removes a device (spec 2026-12-28): the 1:1 chat goes on without a question,
//! and this person only sees that there is a new device.
include!("support/mls_messaging.rs");
use chat_core::account::{AccountPhase, ContactView, PairDirection, PairPhase};

async fn contact(f: &Fixture) -> ContactView {
    f.account.contacts().await.unwrap().remove(0)
}
async fn asks(f: &Fixture) -> bool {
    f.view().await.remote_records.iter().any(|r| r.conflict.is_some())
}
async fn has_session(f: &Fixture, with: &Fixture) -> bool {
    let (_, sessions) = f.account.mls_test_sessions().await.unwrap();
    let with = installation(with).await;
    sessions.iter().any(|session| session.0 == with)
}

/// Links a new device to the account of `old`, as its user does: the new device shows the QR code,
/// both confirm the code and the old one approves.
async fn link_new_device(old: &Fixture, net: &Arc<Backend>) -> Fixture {
    let new = start_as(A, tempfile::tempdir().unwrap(), net.clone()).await;
    let shown = new.account.pair_begin(PairDirection::NewDisplays, None).await.unwrap();
    old.route(&new).await;
    let flow = old.account.pair_scan(shown.qr.clone()).await.unwrap();
    let phase = async |f: &Fixture| f.account.pair_view().await.unwrap().map(|v| v.phase);
    let code = async |f: &Fixture| f.account.pair_view().await.unwrap().and_then(|v| v.sas);
    settle!([old, &new], code(&new).await.is_some() && code(old).await.is_some());
    for f in [old, &new] {
        f.account.pair_confirm_code(flow, true).await.unwrap();
    }
    settle!([old, &new], phase(old).await == Some(PairPhase::AwaitingApproval));
    old.account.pair_approve(flow).await.unwrap();
    settle!([old, &new], new.view().await.phase == AccountPhase::Active);
    new
}

/// What the user did on 2026-12-28. B has A as a contact and A links a second device. B sends a text
/// without confirming anything, both devices of A get it, and B sees that there is a new device.
#[tokio::test]
async fn a_text_reaches_the_device_that_a_contact_just_linked() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let first = send(&b1, &a1, 1, "before").await;
    settle!([&a1, &b1], delivery(&b1, first.key).await == DeliveryState::Delivered);
    assert!(!contact(&b1).await.new_device);

    let a2 = link_new_device(&a1, &net).await;
    link(&a2, &b1).await;
    link(&a2, &a1).await;
    let sent = send(&b1, &a1, 2, "after").await;
    let all = [&a1, &a2, &b1];
    settle!(
        all,
        message(&a1, sent.key).await.is_some() && message(&a2, sent.key).await.is_some()
    );
    settle!(all, delivery(&b1, sent.key).await == DeliveryState::Delivered);
    assert!(!asks(&b1).await);
    assert!(contact(&b1).await.new_device);
    let back = send(&a2, &b1, 3, "from the new device").await;
    settle!(all, message(&b1, back.key).await.is_some());
}

/// A contact's list without a device: that device has no session any more, at once and for good. Nobody
/// is asked, and there is nothing to see.
#[tokio::test]
async fn a_device_that_a_contact_removed_loses_its_session_at_once() {
    let (both, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
    let net = backend(&[(A, both.clone()), (B, rb.clone())]);
    // A2 does not hear that it is out.
    let behind = backend(&[(A, both.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &both, &net).await;
    let a2 = device(A, A2, &both, &behind).await;
    let b1 = device(B, B1, &rb, &net).await;
    befriend(&b1, &a1).await;
    for a in [&a1, &a2] {
        link(a, &b1).await;
        befriend(a, &b1).await;
        a.account.connect_account(b1.peer).await.unwrap();
    }
    settle!([&b1], has_session(&b1, &a1).await && has_session(&b1, &a2).await);
    publish(&net, A, &record(A, &[A1], 1));
    b1.account.refresh_record(a1.peer).await.unwrap();
    assert!(!has_session(&b1, &a2).await);
    assert!(!asks(&b1).await);
    assert!(!contact(&b1).await.new_device);
    // It dials with the old list.
    let _ = a2.account.connect_account(b1.peer).await;
    b1.account.snapshot().await.unwrap();
    assert!(!has_session(&b1, &a2).await);
    assert!(!asks(&b1).await);
}

/// The second device of a contact did not see today's renewal yet, or not even the list after it. It
/// connects under the list that this device has, whoever of the two dials.
#[tokio::test]
async fn a_device_that_shows_an_older_list_connects_under_the_newer_one() {
    for before in [&[A1, A2][..], &[A1, A2, 16]] {
        for b_dials in [false, true] {
            let (old, new, rb) =
                (record(A, before, 0), record(A, &[A1, A2], 1), record(B, &[B1], 0));
            let net = backend(&[(A, new.clone()), (B, rb.clone())]);
            let behind = backend(&[(A, old.clone()), (B, rb.clone())]);
            let a1 = device(A, A1, &new, &net).await;
            let a2 = device(A, A2, &old, &behind).await;
            let b1 = device(B, B1, &rb, &net).await;
            befriend(&b1, &a1).await;
            link(&a2, &b1).await;
            b1.account.refresh_record(a1.peer).await.unwrap();
            if b_dials {
                let to = installation(&a2).await;
                assert!(b1.account.mls_test_dial(a1.peer, to).await.unwrap());
            } else {
                a2.account.connect_account(b1.peer).await.unwrap();
            }
            settle!([&b1], has_session(&b1, &a2).await && has_session(&a2, &b1).await);
            assert!(!asks(&b1).await, "{before:?} {b_dials}");
            // The lookups after it say nothing else.
            b1.account.refresh_record(a1.peer).await.unwrap();
            assert!(has_session(&b1, &a2).await);
        }
    }
}

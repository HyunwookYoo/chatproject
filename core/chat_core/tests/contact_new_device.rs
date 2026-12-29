#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared M4 harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A contact links or removes a device (spec 2026-12-28): the 1:1 chat goes on without a question,
//! and this person only sees that there is a new device.
include!("support/mls_messaging.rs");
use chat_core::account::{AccountPhase, ContactView, InstallationId, PairDirection, PairPhase};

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
    // The app does this whenever it comes to the foreground.
    a2.account.mailbox_sync_now().await.unwrap();
    let sent = send(&b1, &a1, 2, "after").await;
    let all = [&a1, &a2, &b1];
    settle!(
        all,
        message(&a1, sent.key).await.is_some() && message(&a2, sent.key).await.is_some()
    );
    settle!(all, delivery(&b1, sent.key).await == DeliveryState::Delivered);
    assert!(!asks(&b1).await);
    assert!(contact(&b1).await.new_device);
    for (n, from) in [(3, &a2), (4, &a1)] {
        let back = send(from, &b1, n, "back").await;
        settle!(all, message(&b1, back.key).await.is_some());
    }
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

/// The second device of a contact shows an older list. That ends nothing with the first one, and the
/// text on its way there arrives. Before, it was kept as a conflict, which closed every session with the
/// contact and blocked the text.
#[tokio::test]
async fn an_older_list_from_one_device_leaves_the_others_connected() {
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
            befriend(&a1, &b1).await;
            link(&a1, &b1).await;
            link(&a2, &b1).await;
            a1.account.connect_account(b1.peer).await.unwrap();
            settle!([&a1, &b1], has_session(&b1, &a1).await);
            // On its way: the text waits for the group with A1 that these hold back.
            b1.account.mls_test_hold_delivery(true).await.unwrap();
            let sent = send(&b1, &a1, 1, "on its way").await;
            let (first, second) = (installation(&a1).await, installation(&a2).await);
            let ended = not_ready(&b1, a1.peer, first);

            if b_dials {
                assert!(b1.account.mls_test_dial(a1.peer, second).await.unwrap());
            } else {
                a2.account.connect_account(b1.peer).await.unwrap();
            }
            settle!([&b1], has_session(&b1, &a2).await);
            assert!(has_session(&b1, &a1).await, "{before:?} {b_dials}");
            assert_eq!(not_ready(&b1, a1.peer, first), ended);
            assert!(!asks(&b1).await);

            b1.account.mls_test_hold_delivery(false).await.unwrap();
            settle!(
                [&a1, &b1],
                delivery(&b1, sent.key).await == DeliveryState::Delivered
            );
            assert!(message(&a1, sent.key).await.is_some());
            assert_eq!(not_ready(&b1, a1.peer, first), ended);
        }
    }
}

/// A contact recovers the account on a new phone, whose first lookup does not find the old list, and
/// replaces that list later by a press. This person confirms the recovery, as any other: the new phone
/// writes and gets texts, and the old one has no session any more.
#[tokio::test]
async fn a_contact_that_replaced_its_old_list_late_is_taken_and_the_old_device_is_out() {
    replaced_late(false).await;
}

/// The same when the old list also names the key of the new phone under another installation, as any
/// device with the account key can sign it. The contact takes the phone under its own installation.
#[tokio::test]
async fn a_replaced_list_that_named_the_key_of_the_new_phone_does_not_shut_it_out() {
    replaced_late(true).await;
}

async fn replaced_late(names_the_phone: bool) {
    let (a1, b1, net, _) = setup(&[B1]).await;
    settle!([&a1, &b1], has_session(&b1, &a1).await);
    let old = net.packets.lock().unwrap().remove(&a1.peer).unwrap();
    let phone = start_as(A, tempfile::tempdir().unwrap(), net.clone()).await;
    let words = chat_core::account::encode_recovery(&Secret32::from([A; 32])).unwrap();
    phone.account.recover(words, true).await.unwrap();
    online(&phone).await;
    let old = if names_the_phone {
        let keys = derive_account(&Secret32::from([A; 32])).unwrap();
        let mine = net.packets.lock().unwrap()[&a1.peer].clone();
        let mine = chat_core::account::parse_record(&mine, a1.peer, NOW).unwrap();
        let mut list = chat_core::account::parse_record(&old, a1.peer, NOW).unwrap();
        list.devices.push(RecordDevice {
            installation_id: derive_device(Secret32::from([99; 32])).unwrap().installation_id(),
            ..mine.devices[0].clone()
        });
        list.devices.sort_by_key(|d| d.installation_id);
        let list = record_packet(&keys, &list, NOW * 1_000_000 + 10).unwrap();
        net.packets.lock().unwrap().insert(a1.peer, list.clone());
        // The contact goes by that list before the phone replaces it.
        b1.account.refresh_record(a1.peer).await.unwrap();
        list
    } else {
        old
    };
    net.packets.lock().unwrap().insert(a1.peer, old.clone());
    let refused = phone.account.refresh_record(phone.peer).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::RecordConflict);
    phone.account.confirm_record_conflict(chat_core::account::record_hash(&old)).await.unwrap();
    phone.account.refresh_record(phone.peer).await.unwrap();
    assert_eq!(phone.view().await.phase, AccountPhase::Active);

    // Another generation needs a word of this person (contact design of 2026-12-28).
    assert_eq!(
        b1.account.refresh_record(a1.peer).await.unwrap_err().code,
        ErrorCode::RecordConflict
    );
    let hash = b1.view().await.remote_records[0].conflict_hash.unwrap();
    b1.account.confirm_remote_record(a1.peer, hash).await.unwrap();
    b1.account.refresh_record(a1.peer).await.unwrap();
    assert!(!asks(&b1).await);

    link(&phone, &b1).await;
    befriend(&phone, &b1).await;
    phone.account.connect_account(b1.peer).await.unwrap();
    for (n, from, to) in [(1, &phone, &b1), (2, &b1, &phone)] {
        let sent = send(from, to, n, "after the recovery").await;
        settle!([&phone, &b1], delivery(from, sent.key).await == DeliveryState::Delivered);
        assert!(message(to, sent.key).await.is_some());
    }

    // The old device still dials with the list that was replaced.
    let _ = a1.account.connect_account(b1.peer).await;
    b1.account.snapshot().await.unwrap();
    assert!(!has_session(&b1, &a1).await);
    assert!(has_session(&b1, &phone).await);
    assert!(!asks(&b1).await);
}

/// How often `f` told that its session with this device ended.
fn not_ready(f: &Fixture, peer: PeerId, installation: InstallationId) -> usize {
    let (peer, installation) = (peer.to_string(), installation.to_string());
    let events = f.events.0.lock().unwrap();
    let ended = events.iter().filter(|event| {
        matches!(event, CoreEvent::AccountAuthChanged { peer_id, installation_id, ready: false }
            if *peer_id == peer && *installation_id == installation)
    });
    ended.count()
}

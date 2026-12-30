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

/// A links a second device and hands nothing over to it. What it writes first stands below the old texts.
#[tokio::test]
async fn the_first_text_of_a_new_device_stands_below_the_old_ones() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    for n in 1..=5 {
        let old = send(&b1, &a1, n, "old").await;
        settle!([&a1, &b1], delivery(&b1, old.key).await == DeliveryState::Delivered);
    }
    let a2 = link_new_device(&a1, &net).await;
    link(&a2, &b1).await;
    link(&a2, &a1).await;
    a2.account.mailbox_sync_now().await.unwrap();
    let all = [&a1, &a2, &b1];
    settle!(all, agreed(&a2, &b1, conv).await);
    for n in [6, 7] {
        let new = send(&a2, &b1, n, "new").await;
        settle!(all, message(&a1, new.key).await.is_some() && message(&b1, new.key).await.is_some());
        for f in [&a1, &b1] {
            assert_eq!(page(f, conv).await[0].key, new.key, "text {n}");
        }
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

/// Some time on the clocks of `devices`, as fast as real time.
async fn go_on(devices: &[&Fixture], ms: u64) {
    for _ in 0..ms / 50 {
        for device in devices {
            device.clock.advance_monotonic_ms(50);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The list of `me` is another one. Waits until `contact` has it, so the session between them does not
/// count there any more. No clock moves.
async fn old_proof(me: &Fixture, contact: &Fixture) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while has_session(contact, me).await {
        assert!(tokio::time::Instant::now() < deadline, "the list did not arrive");
        let _ = me.account.refresh_record(me.peer).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// My list changes, and so the contact takes nothing more on the session that was proven under the old
/// one. The first text to that contact proves a new one and goes. Before, the end of the old session
/// looked like an app that knows no MLS, and after a restart the text waited 5 minutes for its update.
#[tokio::test]
async fn the_first_text_after_my_list_changed_goes_at_once() {
    for revoke in [false, true] {
        let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
        let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
        let a1 = device(A, A1, &ra, &net).await;
        let b1 = device(B, B1, &rb, &net).await;
        link(&a1, &b1).await;
        befriend(&a1, &b1).await;
        befriend(&b1, &a1).await;
        a1.account.connect_account(b1.peer).await.unwrap();
        let told = async |f: &Fixture| f.account.mls_test_sent_frames().await.unwrap().len();
        settle!([&a1, &b1], told(&a1).await == 1 && told(&b1).await == 1);
        go_on(&[&a1, &b1], 5_000).await;
        // The app of A1 starts again and knows nothing more of what B1 answered.
        let a1 = start(stop(a1), net.clone()).await;
        link(&a1, &b1).await;
        a1.account.connect_account(b1.peer).await.unwrap();
        settle!([&a1, &b1], has_session(&b1, &a1).await);

        if revoke {
            let me = installation(&a1).await;
            let devices = a1.view().await.devices;
            let other = devices.iter().find(|d| d.installation_id != me).unwrap();
            a1.account.revoke_device(other.installation_id).await.unwrap();
        } else {
            publish(&net, A, &record(A, &[A1, A2], 1));
        }
        old_proof(&a1, &b1).await;
        assert!(has_session(&a1, &b1).await, "A1 was told nothing");

        let sent = send(&a1, &b1, 1, "the first text").await;
        let mut ms = 0;
        while delivery(&a1, sent.key).await != DeliveryState::Delivered {
            assert!(!outbox(&a1, sent.key).await.waiting_peer_update, "revoke {revoke}, {ms} ms");
            assert!(ms < 1_000, "revoke {revoke}: it waited for its next try");
            go_on(&[&a1, &b1], 50).await;
            ms += 50;
        }
    }
}

/// A refused frame brings a new session at once, but only one in 30 s: a contact that refuses again and
/// again is not dialed without end.
#[tokio::test]
async fn a_refused_proof_brings_one_dial_in_30_seconds() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    for f in [&a1, &b1] {
        f.account.intro_test_hold(true).await.unwrap();
    }
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let to = installation(&b1).await;
    for (step, dials) in [(1, true), (2, false), (3, true)] {
        publish(&net, A, &record(A, &[A1], step));
        old_proof(&a1, &b1).await;
        assert!(a1.account.mls_test_query(b1.peer).await.unwrap().is_empty(), "{step}");
        // No clock moves, so nothing else is due.
        let until = tokio::time::Instant::now() + Duration::from_secs(if dials { 20 } else { 1 });
        let mut dialed = false;
        while !dialed && tokio::time::Instant::now() < until {
            dialed = a1.account.mls_test_is_dialing(to).await.unwrap()
                || has_session(&a1, &b1).await && has_session(&b1, &a1).await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(dialed, dials, "{step}");
        if step == 2 {
            go_on(&[&a1, &b1], 30_000).await;
        }
        a1.account.connect_account(b1.peer).await.unwrap();
        settle!([&a1, &b1], has_session(&a1, &b1).await && has_session(&b1, &a1).await);
    }
}

/// The session that comes after a refused proof brings a waiting text at once. One that comes later than
/// that is as any other: the question for the group keeps its pause.
#[tokio::test]
async fn only_the_session_after_a_refused_proof_skips_the_pause() {
    for (seconds, at_once) in [(0, true), (30, false)] {
        let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
        let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
        let a1 = device(A, A1, &ra, &net).await;
        let b1 = device(B, B1, &rb, &net).await;
        link(&a1, &b1).await;
        for f in [&a1, &b1] {
            f.account.intro_test_hold(true).await.unwrap();
        }
        befriend(&a1, &b1).await;
        befriend(&b1, &a1).await;
        a1.account.connect_account(b1.peer).await.unwrap();
        let both = async || has_session(&a1, &b1).await && has_session(&b1, &a1).await;
        settle!([&a1, &b1], both().await);
        publish(&net, A, &record(A, &[A1], 1));
        old_proof(&a1, &b1).await;
        assert!(a1.account.mls_test_query(b1.peer).await.unwrap().is_empty());
        until_now(both).await;
        for _ in 0..seconds {
            for f in [&a1, &b1] {
                f.clock.advance_monotonic_ms(1_000);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // The session ends while the question for the group is out, so that has its pause.
        let asked = async || a1.account.mls_test_sent_frames().await.unwrap().len();
        let before = asked().await;
        a1.account.mls_test_hold_answers(true).await.unwrap();
        let sent = send(&a1, &b1, 1, "a text").await;
        until_now(async || asked().await > before).await;
        let before = asked().await;
        b1.account.mls_test_close_session(installation(&a1).await).await.unwrap();
        until_now(async || !has_session(&a1, &b1).await).await;
        a1.account.mls_test_hold_answers(false).await.unwrap();
        a1.account.connect_account(b1.peer).await.unwrap();
        until_now(both).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(asked().await > before, at_once, "{seconds}");
        settle!([&a1, &b1], delivery(&a1, sent.key).await == DeliveryState::Delivered);
    }
}
/// Waits for this while no clock moves.
async fn until_now(mut done: impl AsyncFnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while !done().await {
        assert!(tokio::time::Instant::now() < deadline, "it needs a clock that moves");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The contact saw another list of my account and has to look at it first, so the two go by different
/// lists all the time. A text brings no more dials than its own pace.
#[tokio::test]
async fn lists_that_stay_different_bring_no_loop_of_dials() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let seen_by_b = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let b1 = device(B, B1, &rb, &seen_by_b).await;
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    settle!([&a1, &b1], has_session(&a1, &b1).await && has_session(&b1, &a1).await);

    let other = packet(A, &[A1], 77, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
    publish(&seen_by_b, A, &other);
    assert!(b1.account.refresh_record(a1.peer).await.is_err());
    assert!(asks(&b1).await);

    let before = b1.account.mls_test_sessions().await.unwrap().0;
    let sent = send(&a1, &b1, 1, "waits for the question").await;
    for _ in 0..300 {
        for f in [&a1, &b1] {
            f.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let dials = b1.account.mls_test_sessions().await.unwrap().0 - before;
    assert!(dials <= 30, "{dials} dials in 300 s");
    assert_ne!(delivery(&a1, sent.key).await, DeliveryState::Delivered);
}

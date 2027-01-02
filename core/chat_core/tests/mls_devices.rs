#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared M4 harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Application messages between accounts with more than one device, through the actors: a
//! device that fell behind one sender recovers by itself (C1).
include!("support/mls_messaging.rs");
use chat_core::account::clock::Clock;
use chat_core::storage_fixture::MlsFrame;

/// A third installation of account A.
const A3: u8 = 15;

/// A = [A1, A2], B = [B1]. A1 and A2 each have B as a contact and dial B1 (B1 dials nobody, so
/// no `connect_account` of B's takes A's sessions away). B1 makes the group with both.
async fn three() -> (Fixture, Fixture, Fixture, Arc<Backend>, ConversationId) {
    three_with(&[B1], true).await
}

/// `three` with B's record listing `b_devices` (only B1 ever runs). Without `a2_member` A2 does
/// not dial B1, so B1 makes the group with A1 alone and has no session with A2.
async fn three_with(
    b_devices: &[u8],
    a2_member: bool,
) -> (Fixture, Fixture, Fixture, Arc<Backend>, ConversationId) {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, b_devices, 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    link(&a2, &b1).await;
    if !a2_member {
        // A2 stays without a session with B1: its invite introduction would dial B1.
        a2.account.intro_test_hold(true).await.unwrap();
    }
    befriend(&a1, &b1).await;
    befriend(&a2, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    if a2_member {
        a2.account.connect_account(b1.peer).await.unwrap();
    }
    let conv = conversation(&b1, &a1).await;
    conversation(&a1, &b1).await;
    conversation(&a2, &b1).await;
    ensure(&b1, a1.peer).await;
    settle!(
        [&a1, &a2, &b1],
        agreed(&a1, &b1, conv).await
            && (!a2_member || agreed(&a2, &b1, conv).await)
            && state(&b1, conv).await.deliveries.is_empty()
    );
    (a1, a2, b1, net, conv)
}

/// `n` messages from `from` that only `to` receives, sealed and opened through the two stores
/// (the message path would take 100 ms per message): they move `from`'s sender ratchet `n`
/// generations on, exactly like `n` messages the scheduler sends to `to` alone.
async fn sent_only_to(from: &Fixture, to: &Fixture, conv: ConversationId, n: u32) {
    let fixture = from.account.storage_test_fixture();
    let messages = fixture.messages().await.unwrap();
    let opener = to.account.storage_test_fixture().messages().await.unwrap();
    let sender = installation(from).await;
    for i in 0..n {
        let mut id = [0xC1; 16];
        id[..4].copy_from_slice(&i.to_be_bytes());
        let sent = messages
            .enqueue(to.peer, MessageId(id), format!("burst {i}"), NOW * 1000)
            .await
            .unwrap();
        messages
            .mls_seal(sent.key, NOW * 1000)
            .await
            .unwrap()
            .unwrap();
        let wire = fixture.mls_outbox(sent.key).await.unwrap().wire;
        let (_, ct) = mls_app_from_wire(&wire).unwrap();
        let reply = opener
            .mls_open_app(from.peer, sender, conv, ct, NOW * 1000)
            .await
            .unwrap();
        assert!(acked(&reply), "message {i}");
        fixture.deliver_message(sent.key).await.unwrap();
    }
}

fn no_failure(events: &Events) {
    for event in events.0.lock().unwrap().iter() {
        match event {
            CoreEvent::MessageStateChanged { state, .. } => {
                assert_ne!(*state, DeliveryState::Failed, "{event:?}")
            }
            CoreEvent::Error { .. } => panic!("an error event: {event:?}"),
            _ => {}
        }
    }
}

/// C1: B1 sent more than `maximum_forward_distance` (1000) messages in one epoch, all to A1.
/// A2 saw none of them, so B1's next ciphertext is too far ahead of A2's ratchet for B1 to
/// ever fix by sealing again in that epoch. A2 moves the group to a new epoch itself (an empty
/// Commit); B1 waits for it, seals the message again there without spending its re-encryption
/// budget, and A2 stores it. B1 never shows the message as failed; A2 shows nothing of it.
#[tokio::test]
async fn lagging_device_recovers_when_a_sender_ran_far_ahead() {
    let (a1, a2, b1, _net, conv) = three().await;
    b1.account.message_test_hold_scheduler(true).await.unwrap();
    sent_only_to(&b1, &a1, conv, 1_001).await;
    let epoch = state(&b1, conv).await.group_epoch.unwrap();
    // A1 goes away: the next message can only go to A2.
    drop(a1);
    let (events_b, events_a) = (Arc::new(Events::default()), Arc::new(Events::default()));
    b1.bus.subscribe(events_b.clone());
    a2.bus.subscribe(events_a.clone());
    b1.account.message_test_hold_scheduler(false).await.unwrap();
    let sent = send(&b1, &a2, 7, "after the burst").await;
    settle!(
        [&a2, &b1],
        matches!(
            delivery(&b1, sent.key).await,
            DeliveryState::Delivered | DeliveryState::Failed
        )
    );
    assert_eq!(delivery(&b1, sent.key).await, DeliveryState::Delivered);
    no_failure(&events_b);
    no_failure(&events_a);
    // A2 moved the group on by itself, once, and B1 followed it.
    assert_eq!(a2.account.mls_test_recovery_total().await.unwrap(), 1);
    assert_eq!(state(&a2, conv).await.group_epoch, Some(epoch + 1));
    assert_eq!(state(&b1, conv).await.group_epoch, Some(epoch + 1));
    // The first ciphertext (resent as is while B1 waited for the Commit), then one sealed in
    // the new epoch.
    let mut cts = app_ciphertexts(&b1).await;
    let last = cts.last().cloned().unwrap();
    cts.dedup();
    assert_eq!(cts.len(), 2, "two ciphertexts");
    assert!(cts[1] == last);
    let stored: Vec<_> = page(&a2, conv)
        .await
        .into_iter()
        .filter(|m| m.key == sent.key)
        .collect();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].body, "after the burst");
}

/// A = [A1]; B = [B1, B2] where B2 still runs the released M4 app (the M4-peer fixture). B2
/// dials A1 first, so its session is the first of B's in A1's registry. B1 makes the group.
async fn mixed() -> (Fixture, Fixture, Fixture, Arc<Backend>, ConversationId) {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let b2 = device(B, B2, &rb, &net).await;
    b2.account.message_test_m4_peer(true).await.unwrap();
    link(&a1, &b1).await;
    link(&a1, &b2).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    befriend(&b2, &a1).await;
    b2.account.connect_account(a1.peer).await.unwrap();
    b1.account.connect_account(a1.peer).await.unwrap();
    let conv = conversation(&a1, &b1).await;
    conversation(&b1, &a1).await;
    conversation(&b2, &a1).await;
    ensure(&b1, a1.peer).await;
    settle!(
        [&a1, &b1, &b2],
        agreed(&a1, &b1, conv).await && state(&b1, conv).await.deliveries.is_empty()
    );
    (a1, b1, b2, net, conv)
}

/// I2: one account, one device on M5 and one on M4. A's messages go to the M5 device that is a
/// group member, not to the M4 device that refuses kind 17 (which must not make the whole
/// account wait for an update). After B1 spoke MLS, B2's plaintext texts are still taken: the
/// downgrade guard refuses plaintext only from an installation that itself spoke MLS.
#[tokio::test]
async fn m5_and_m4_devices_of_one_peer_account() {
    let (a1, b1, b2, _net, conv) = mixed().await;
    let ib2 = installation(&b2).await;
    // A1's first session to B is B2's, the M4 app.
    let sent = send(&a1, &b1, 1, "to the device that can read it").await;
    settle!(
        [&a1, &b1, &b2],
        delivery(&a1, sent.key).await == DeliveryState::Delivered
            || outbox(&a1, sent.key).await.waiting_peer_update
    );
    assert_eq!(delivery(&a1, sent.key).await, DeliveryState::Delivered);
    assert!(message(&b1, sent.key).await.is_some());
    assert!(!state(&a1, conv).await.members.contains(&ib2));
    // B1 speaks MLS to A1.
    let from_b1 = send(&b1, &a1, 2, "over mls").await;
    settle!(
        [&a1, &b1, &b2],
        delivery(&b1, from_b1.key).await == DeliveryState::Delivered
    );
    assert!(state(&a1, conv).await.peer_spoke);
    // B2, which never spoke MLS, still gets its M4 text through.
    let from_b2 = send(&b2, &a1, 3, "from the M4 app").await;
    settle!(
        [&a1, &b1, &b2],
        matches!(
            delivery(&b2, from_b2.key).await,
            DeliveryState::Delivered | DeliveryState::Failed
        )
    );
    assert_eq!(delivery(&b2, from_b2.key).await, DeliveryState::Delivered);
    assert_eq!(
        message(&a1, from_b2.key).await.unwrap().body,
        "from the M4 app"
    );
    // And A's next message still goes to B1 without waiting for B's "update".
    let again = send(&a1, &b1, 4, "still to B1").await;
    settle!(
        [&a1, &b1, &b2],
        delivery(&a1, again.key).await == DeliveryState::Delivered
            || outbox(&a1, again.key).await.waiting_peer_update
    );
    assert_eq!(delivery(&a1, again.key).await, DeliveryState::Delivered);
    // B2 holds no leaf and refused kind 17: no copy went to it.
    assert_eq!(app_ciphertexts(&a1).await.len(), 2);
}

/// The two seeds ordered by installation id: a dial to the account reaches the first.
fn ordered(x: u8, y: u8) -> (u8, u8) {
    let id = |seed: u8| {
        derive_device(Secret32::from([seed; 32]))
            .unwrap()
            .installation_id()
    };
    if id(x) < id(y) { (x, y) } else { (y, x) }
}

/// A = [A1, A2], B = [B1, B2], returned as each account's first and second device by
/// installation id (`af`, `as`, `bf`, `bs`): a dial to an account reaches its first device.
/// The sessions come from dials that end there (`bf` and `bs` dial A, `as` dials A and B, `bs`
/// dials B); `af` dials nobody, so none of its own dials takes them away. `af` and `bf` reach
/// all three other devices; `as` and `bs` reach the two first devices.
async fn four() -> (
    Fixture,
    Fixture,
    Fixture,
    Fixture,
    Arc<Backend>,
    ConversationId,
) {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let ((a_first, a_second), (b_first, b_second)) = (ordered(A1, A2), ordered(B1, B2));
    let af = device(A, a_first, &ra, &net).await;
    let a_s = device(A, a_second, &ra, &net).await;
    let bf = device(B, b_first, &rb, &net).await;
    let bs = device(B, b_second, &rb, &net).await;
    for (x, y) in [(&af, &bf), (&af, &bs), (&af, &a_s), (&a_s, &bf), (&bf, &bs)] {
        link(x, y).await;
    }
    befriend(&af, &bf).await;
    befriend(&a_s, &bf).await;
    befriend(&bf, &af).await;
    befriend(&bs, &af).await;
    bf.account.connect_account(af.peer).await.unwrap();
    bs.account.connect_account(af.peer).await.unwrap();
    a_s.account.connect_account(af.peer).await.unwrap();
    bs.account.connect_account(bf.peer).await.unwrap();
    a_s.account.connect_account(bf.peer).await.unwrap();
    let conv = conversation(&af, &bf).await;
    for f in [&a_s, &bf, &bs] {
        conversation(f, if f.peer == af.peer { &bf } else { &af }).await;
    }
    ensure(&af, bf.peer).await;
    settle!(
        [&af, &a_s, &bf, &bs],
        agreed(&af, &a_s, conv).await
            && agreed(&af, &bf, conv).await
            && agreed(&af, &bs, conv).await
            && state(&af, conv).await.deliveries.is_empty()
    );
    (af, a_s, bf, bs, net, conv)
}

async fn unread(f: &Fixture, conv: ConversationId) -> u64 {
    f.account
        .messages()
        .list_conversations(None, 50)
        .await
        .unwrap()
        .items
        .iter()
        .find(|c| c.id == conv)
        .map_or(0, |c| c.unread)
}

/// I3 (spec 5.3): a text goes to one device of the peer, which makes it Delivered, and the same
/// ciphertext goes best effort to the peer's other device and to the sender's own other device.
/// The own copy is the sender account's outgoing message there: shown sent, not unread, never
/// answered with a receipt. Both directions, two devices per account.
#[tokio::test]
async fn texts_reach_the_other_devices_of_both_accounts() {
    let (af, a_s, bf, bs, _net, conv) = four().await;
    let all = [&af, &a_s, &bf, &bs];
    let sent = send(&af, &bf, 1, "to every device").await;
    settle!(
        all,
        delivery(&af, sent.key).await == DeliveryState::Delivered
            && message(&bf, sent.key).await.is_some()
            && message(&bs, sent.key).await.is_some()
            && message(&a_s, sent.key).await.is_some()
    );
    for b in [&bf, &bs] {
        let got = message(b, sent.key).await.unwrap();
        assert!(!got.outgoing);
        assert_eq!(
            (got.body.as_str(), got.lamport),
            ("to every device", sent.lamport)
        );
        assert_eq!(page(b, conv).await.len(), 1);
    }
    let copy = message(&a_s, sent.key).await.unwrap();
    assert!(copy.outgoing);
    // Sent; Delivered once A1's delivery note came through the device log (M6, spec 6.4).
    assert!(matches!(
        copy.state,
        DeliveryState::SentDirect | DeliveryState::Delivered
    ));
    assert_eq!(
        (copy.body.as_str(), copy.lamport),
        ("to every device", sent.lamport)
    );
    assert_eq!(unread(&a_s, conv).await, 0);
    assert_eq!(receipt_jobs(&a_s).await, 0);
    assert!(
        a_s.account
            .messages()
            .mark_read(conv, vec![sent.key])
            .await
            .is_err(),
        "an own message is never read with a receipt"
    );

    let back = send(&bf, &af, 2, "and back").await;
    settle!(
        all,
        delivery(&bf, back.key).await == DeliveryState::Delivered
            && message(&af, back.key).await.is_some()
            && message(&a_s, back.key).await.is_some()
            && message(&bs, back.key).await.is_some()
    );
    for a in [&af, &a_s] {
        assert!(!message(a, back.key).await.unwrap().outgoing);
    }
    let copy = message(&bs, back.key).await.unwrap();
    assert!(copy.outgoing);
    assert!(matches!(
        copy.state,
        DeliveryState::SentDirect | DeliveryState::Delivered
    ));
    // Copies changed no status: each sender's message is Delivered. A2's copy follows A1's
    // (M6, spec 6.4: the delivery note in A1's log), never past it.
    settle!(
        all,
        delivery(&a_s, sent.key).await == DeliveryState::Delivered
    );
    idle(&all, 5).await;
    assert_eq!(delivery(&af, sent.key).await, DeliveryState::Delivered);
    assert_eq!(delivery(&a_s, sent.key).await, DeliveryState::Delivered);
    assert_eq!(page(&a_s, conv).await.len(), 2);
}

/// Lets `devices` run for `rounds` more seconds of back-off time.
async fn idle(devices: &[&Fixture], rounds: usize) {
    for _ in 0..rounds {
        for d in devices {
            d.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn key_packages_kept(f: &Fixture) -> usize {
    f.account
        .storage_test_fixture()
        .mls_global_rows(None)
        .await
        .unwrap()
        .iter()
        .filter(|label| *label == "KeyPackage")
        .count()
}

/// I1: a KeyPackageRequest from one installation is answered at most once a second, and only
/// its newest 4 KeyPackages are kept (each holds private keys until it is used).
#[tokio::test]
async fn key_package_requests_are_rate_limited_and_capped() {
    let (a1, b1, _net, _conv) = setup(&[B1]).await;
    let ask = || async { a1.account.mls_test_ask_key_package(b1.peer).await.unwrap() };
    let ib = installation(&b1).await;
    assert_eq!(ask().await, vec![(ib, true)]);
    assert_eq!(ask().await, vec![(ib, false)], "too soon: Busy");
    for _ in 0..10 {
        b1.clock.advance_monotonic_ms(1_100);
        assert_eq!(ask().await, vec![(ib, true)]);
    }
    assert_eq!(key_packages_kept(&b1).await, 4);
}

/// I1: a device whose `JoinRequest` keeps being refused asks again and again; each time it
/// deletes the KeyPackage of the request before, so it never keeps more than one.
#[tokio::test]
async fn a_stuck_join_keeps_one_key_package() {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    link(&a1, &a2).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    befriend(&a2, &b1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let conv = conversation(&a1, &b1).await;
    conversation(&b1, &a1).await;
    conversation(&a2, &b1).await;
    grouped(&a1, &b1, conv).await;
    // A1 cannot add it either.
    a1.account.mls_test_refuse_joins(true).await.unwrap();
    a2.account.mls_test_answer_key_packages(Some(MlsReply::Busy)).await.unwrap();
    a2.account.connect_account(a2.peer).await.unwrap();
    ensure(&a2, b1.peer).await;
    settle!(
        [&a1, &a2, &b1],
        a2.account
            .mls_test_sent_frames()
            .await
            .unwrap()
            .iter()
            .filter(|f| *f == "join_request")
            .count()
            >= 4
    );
    assert_eq!(state(&a2, conv).await.group_epoch, None);
    assert!(key_packages_kept(&a2).await <= 1);
}

/// The transport key (endpoint id) of the installation derived from `seed`.
fn transport(seed: u8) -> [u8; 32] {
    derive_device(Secret32::from([seed; 32]))
        .unwrap()
        .transport_public_key()
}

/// How many account dials `from` asked for to the installation derived from `seed`.
fn dials(from: &Fixture, seed: u8) -> usize {
    from.slot
        .network()
        .unwrap()
        .account_dials_for_test(transport(seed))
}

/// How many frames of `kind` ("commit", "welcome", ...) `from` sent to `to`.
async fn sent_to(from: &Fixture, to: chat_core::account::InstallationId, kind: &str) -> usize {
    from.account
        .mls_test_sent_frames_to(to)
        .await
        .unwrap()
        .iter()
        .filter(|label| label.split(':').next() == Some(kind))
        .count()
}

/// Spec 10.2: B1 calling `connect_account(A)` while A1 and A2 both have a ready session with it
/// takes neither session away, and B1's next message reaches both of A's devices.
#[tokio::test]
async fn connect_account_keeps_other_device_sessions_ready() {
    let (a1, a2, b1, _net, _conv) = three().await;
    let events = Arc::new(Events::default());
    b1.bus.subscribe(events.clone());
    let not_ready = |events: &Events| {
        events
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| matches!(e, CoreEvent::AccountAuthChanged { ready: false, .. }))
            .count()
    };
    b1.account.connect_account(a1.peer).await.unwrap();
    assert_eq!(not_ready(&events), 0, "a session with A went not ready");
    let sent = send(&b1, &a1, 1, "to both of A's devices").await;
    settle!(
        [&a1, &a2, &b1],
        message(&a1, sent.key).await.is_some() && message(&a2, sent.key).await.is_some()
    );
    assert_eq!(not_ready(&events), 0, "a session with A went not ready");
}

/// Spec 10.1: B1 has no session with A2 when it adds a device of B's; it dials A2 for the
/// Commit, and A2 reaches the new epoch with exactly one Commit sent to it.
#[tokio::test]
async fn commit_to_member_without_session_dials_it() {
    let (a1, a2, b1, _net, conv) = three_with(&[B1, B2], true).await;
    let ia2 = installation(&a2).await;
    b1.account.mls_test_close_session(ia2).await.unwrap();
    let before = sent_to(&b1, ia2, "commit").await;
    let epoch = b1
        .account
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
        .expect("an own Commit");
    settle!(
        [&a1, &a2, &b1],
        state(&a2, conv).await.group_epoch == Some(epoch)
    );
    assert!(dials(&b1, A2) >= 1, "B1 dialed A2");
    assert_eq!(sent_to(&b1, ia2, "commit").await - before, 1);
}

/// Spec 10.1: B1 made the group with A1 alone and has no session with A2; it adds A2 (with a
/// KeyPackage A2 made) and dials A2 for the Welcome, which A2 joins.
#[tokio::test]
async fn welcome_to_member_without_session_dials_it() {
    let (a1, a2, b1, _net, conv) = three_with(&[B1], false).await;
    let ia2 = installation(&a2).await;
    assert_eq!(state(&a2, conv).await.group_epoch, None);
    let key_package = a2
        .account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_key_package()
        .await
        .unwrap();
    let epoch = b1
        .account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_commit(conv, a1.peer, vec![key_package], vec![], NOW * 1000)
        .await
        .unwrap()
        .expect("an own Commit");
    settle!(
        [&a1, &a2, &b1],
        agreed(&a2, &b1, conv).await && state(&a2, conv).await.group_epoch == Some(epoch)
    );
    assert!(dials(&b1, A2) >= 1, "B1 dialed A2");
    assert!(sent_to(&b1, ia2, "welcome").await >= 1);
}

/// B1 made the group with A1 alone, and A1 added A2, whose Welcome stays on A1 (A1 cannot reach
/// A2 here). B1 has the Commit. Returns the Commit's epoch.
async fn a1_adds_a2(a1: &Fixture, a2: &Fixture, b1: &Fixture, conv: ConversationId) -> u64 {
    let store = async |f: &Fixture| f.account.storage_test_fixture().messages().await.unwrap();
    let key_package = store(a2).await.mls_key_package().await.unwrap();
    let added = store(a1).await;
    let added = added.mls_commit(conv, b1.peer, vec![key_package], vec![], NOW * 1000).await;
    let epoch = added.unwrap().expect("an own Commit");
    settle!([a1, b1], state(b1, conv).await.group_epoch == Some(epoch));
    epoch
}

/// `a1_adds_a2`, and A1 went off before the Welcome left it. A2 has a session with B1 only. B's
/// record lists `b_devices`.
async fn left_without_a_welcome(
    b_devices: &[u8],
) -> (Fixture, Fixture, Arc<Backend>, ConversationId) {
    let (a1, a2, b1, net, conv) = three_with(b_devices, false).await;
    a1_adds_a2(&a1, &a2, &b1, conv).await;
    let ia1 = installation(&a1).await;
    drop(a1);
    b1.account.mls_test_close_session(ia1).await.unwrap();
    a2.account.connect_account(b1.peer).await.unwrap();
    (a2, b1, net, conv)
}

/// M9 spec 16: a device that cannot open what comes waits 30 s for the Welcome of whoever added
/// it. Then it asks another device that has the group.
#[tokio::test]
async fn the_adder_dies_before_the_welcome() {
    let (a2, b1, _net, conv) = left_without_a_welcome(&[B1]).await;
    let ib1 = installation(&b1).await;
    let sent = send(&b1, &a2, 1, "to the device added last").await;
    settle!([&a2, &b1], app_ciphertexts(&b1).await.len() >= 2);
    idle(&[&a2, &b1], 20).await;
    assert_eq!(sent_to(&a2, ib1, "group_query").await, 0);
    assert_eq!(sent_to(&a2, ib1, "join_request").await, 0);
    settle!(
        [&a2, &b1],
        message(&a2, sent.key).await.is_some()
            && delivery(&b1, sent.key).await == DeliveryState::Delivered
    );
    assert_eq!(sent_to(&a2, ib1, "join_request").await, 1);
    assert!(agreed(&a2, &b1, conv).await);
    // Both ways, and nothing more is asked or committed.
    let back = send(&a2, &b1, 2, "back").await;
    settle!(
        [&a2, &b1],
        delivery(&a2, back.key).await == DeliveryState::Delivered
    );
    let epoch = state(&b1, conv).await.group_epoch;
    idle(&[&a2, &b1], 120).await;
    assert_eq!(state(&b1, conv).await.group_epoch, epoch);
    assert_eq!(sent_to(&a2, ib1, "join_request").await, 1);
}

/// B2 has a session with A2 and no group. A2 asks everybody who has the group, and sends its
/// `JoinRequest` to B1. With B1 gone too it asks nobody to let it in, and it makes no group of its
/// own.
#[tokio::test]
async fn the_join_goes_to_a_device_that_has_the_group() {
    for b1_stays in [true, false] {
        let (a2, b1, net, conv) = left_without_a_welcome(&[B1, B2]).await;
        let b2 = device(B, B2, &record(B, &[B1, B2], 0), &net).await;
        b2.account.intro_test_hold(true).await.unwrap();
        link(&b2, &a2).await;
        befriend(&b2, &a2).await;
        conversation(&b2, &a2).await;
        b2.account.connect_account(a2.peer).await.unwrap();
        let (ib1, ib2) = (installation(&b1).await, installation(&b2).await);
        let sent = send(&b1, &a2, 1, "to the device added last").await;
        settle!([&a2, &b1, &b2], app_ciphertexts(&b1).await.len() >= 2);
        if b1_stays {
            settle!([&a2, &b1, &b2], message(&a2, sent.key).await.is_some());
            assert_eq!(sent_to(&a2, ib1, "join_request").await, 1);
        } else {
            drop(b1);
            a2.account.mls_test_close_session(ib1).await.unwrap();
            settle!([&a2, &b2], sent_to(&a2, ib2, "group_query").await >= 1);
            idle(&[&a2, &b2], 60).await;
            assert_eq!(state(&a2, conv).await.group_id, None);
            assert_eq!(sent_to(&a2, ib2, "key_package_request").await, 0);
        }
        assert!(sent_to(&a2, ib2, "group_query").await >= 1);
        assert_eq!(sent_to(&a2, ib2, "join_request").await, 0);
    }
}

/// B1 is away for long, and B2 has no group. Once B1 is back and writes, A2 asks as soon as it does after a
/// first text.
#[tokio::test]
async fn questions_to_nobody_do_not_delay_the_next_text() {
    let (a2, b1, net, conv) = left_without_a_welcome(&[B1, B2]).await;
    let b2 = device(B, B2, &record(B, &[B1, B2], 0), &net).await;
    b2.account.intro_test_hold(true).await.unwrap();
    link(&b2, &a2).await;
    befriend(&b2, &a2).await;
    conversation(&b2, &a2).await;
    b2.account.connect_account(a2.peer).await.unwrap();
    let (ia2, ib1, ib2) = (installation(&a2).await, installation(&b1).await, installation(&b2).await);
    send(&b1, &a2, 1, "to the device added last").await;
    settle!([&a2, &b1, &b2], app_ciphertexts(&b1).await.len() >= 2);
    let apart = async |apart: bool| {
        a2.account.mls_test_bar(ib1, apart).await.unwrap();
        b1.account.mls_test_bar(ia2, apart).await.unwrap();
    };
    apart(true).await;
    a2.account.mls_test_close_session(ib1).await.unwrap();
    settle!([&a2, &b1, &b2], sent_to(&a2, ib2, "group_query").await >= 1);
    for _ in 0..5 {
        a2.clock.advance_monotonic_ms(300_000);
        idle(&[&a2, &b1, &b2], 3).await;
    }
    assert!(sent_to(&a2, ib2, "group_query").await >= 1);
    apart(false).await;
    b1.account.connect_account(a2.peer).await.unwrap();
    let start = a2.clock.monotonic_ms();
    let sent = send(&b1, &a2, 2, "back").await;
    settle!([&a2, &b1, &b2], message(&a2, sent.key).await.is_some());
    let took = a2.clock.monotonic_ms() - start;
    assert!(took < 90_000, "it took {took} ms");
    assert!(agreed(&a2, &b1, conv).await);
}

/// A2 fetches A1's log, with a text that is older than A2. That is no reason to ask for the group.
#[tokio::test]
async fn an_old_text_from_a_log_does_not_make_a_device_ask() {
    let (a1, a2, b1, _net, conv) = three_with(&[B1], false).await;
    let old = send(&b1, &a1, 1, "before A2").await;
    settle!([&a1, &b1], message(&a1, old.key).await.is_some());
    a1.account.mls_test_hold_delivery(true).await.unwrap();
    link(&a1, &a2).await;
    let ia1 = installation(&a1).await;
    a2.account.connect_account(a2.peer).await.unwrap();
    a2.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2, &b1], message(&a2, old.key).await.is_some());
    idle(&[&a1, &a2, &b1], 60).await;
    assert_eq!(state(&a2, conv).await.group_id, None);
    assert_eq!(sent_to(&a2, ia1, "join_request").await, 0);
}

/// A2 deletes the contact while it waits: it asks nobody for that group any more.
#[tokio::test]
async fn a_deleted_contact_ends_the_wait_for_a_welcome() {
    let (a2, b1, _net, _conv) = left_without_a_welcome(&[B1]).await;
    let ib1 = installation(&b1).await;
    send(&b1, &a2, 1, "to the device added last").await;
    settle!([&a2, &b1], app_ciphertexts(&b1).await.len() >= 2);
    idle(&[&a2, &b1], 5).await;
    a2.account.delete_contact(b1.peer).await.unwrap();
    idle(&[&a2, &b1], 60).await;
    assert_eq!(sent_to(&a2, ib1, "group_query").await, 0);
}

/// B1 refuses every `JoinRequest`. A2 waits twice as long after each one, up to 5 min.
#[tokio::test]
async fn a_device_that_is_not_let_in_asks_less_and_less() {
    let (a2, b1, _net, conv) = left_without_a_welcome(&[B1, B2]).await;
    b1.account.mls_test_refuse_joins(true).await.unwrap();
    let ib1 = installation(&b1).await;
    send(&b1, &a2, 1, "to a device that B1 refuses").await;
    settle!([&a2, &b1], sent_to(&a2, ib1, "join_request").await >= 1);
    idle(&[&a2, &b1], 600).await;
    let asked = sent_to(&a2, ib1, "join_request").await;
    assert!((3..=6).contains(&asked), "A2 asked {asked} times");
    assert_eq!(state(&a2, conv).await.group_id, None);
}

/// A1 comes back with the first Welcome while B1 lets A2 in. All end in one state, no Commit
/// follows, and texts arrive.
#[tokio::test]
async fn the_adder_comes_back_while_another_device_lets_the_new_one_in() {
    let (a1, a2, b1, _net, conv) = three_with(&[B1], false).await;
    a1_adds_a2(&a1, &a2, &b1, conv).await;
    let ib1 = installation(&b1).await;
    a1.account.mls_test_hold_delivery(true).await.unwrap();
    link(&a1, &a2).await;
    a2.account.connect_account(b1.peer).await.unwrap();
    let first = send(&b1, &a2, 1, "sealed before").await;
    let all = [&a1, &a2, &b1];
    settle!(all, sent_to(&a2, ib1, "join_request").await >= 1);
    a1.account.mls_test_hold_delivery(false).await.unwrap();
    a2.account.connect_account(a2.peer).await.unwrap();
    let texts = [
        send(&b1, &a2, 2, "from B1").await,
        send(&a2, &b1, 3, "from A2").await,
        send(&a1, &b1, 4, "from A1").await,
    ];
    settle!(all, {
        let mut there = message(&a2, first.key).await.is_some();
        for text in &texts {
            for f in all {
                there &= message(f, text.key).await.is_some();
            }
        }
        there && agreed(&a1, &b1, conv).await && agreed(&a2, &b1, conv).await
    });
    idle(&all, 60).await;
    let epoch = state(&b1, conv).await.group_epoch;
    idle(&all, 120).await;
    assert_eq!(state(&b1, conv).await.group_epoch, epoch);
    assert!(agreed(&a1, &b1, conv).await && agreed(&a2, &b1, conv).await);
}

/// A2's `JoinRequest` comes to B1 after the `Welcome` of A1 brought A2 in. B1 gives A2 a new leaf, and
/// texts from before and after that arrive.
#[tokio::test]
async fn a_join_request_that_comes_late_loses_nothing() {
    let (a1, a2, b1, _net, conv) = three_with(&[B1], true).await;
    let ib1 = installation(&b1).await;
    link(&a1, &a2).await;
    a2.account.connect_account(a2.peer).await.unwrap();
    let all = [&a1, &a2, &b1];
    let before = state(&b1, conv).await.group_epoch;
    let early = send(&b1, &a2, 1, "sealed before").await;
    let messages = a2.account.storage_test_fixture().messages().await.unwrap();
    let late = MlsFrame::JoinRequest {
        conversation: conv,
        key_package: messages.mls_key_package().await.unwrap(),
    };
    let reply = a2.account.mls_test_exchange(ib1, late).await.unwrap();
    assert!(reply == MlsReply::Accepted);
    let texts = [
        early,
        send(&b1, &a2, 2, "from B1").await,
        send(&a2, &b1, 3, "from A2").await,
        send(&a1, &b1, 4, "from A1").await,
    ];
    settle!(all, {
        let mut there = true;
        for text in &texts {
            for f in all {
                there &= message(f, text.key).await.is_some();
            }
        }
        there && agreed(&a1, &b1, conv).await && agreed(&a2, &b1, conv).await
    });
    let epoch = state(&b1, conv).await.group_epoch;
    assert!(epoch > before);
    idle(&all, 120).await;
    assert_eq!(state(&b1, conv).await.group_epoch, epoch);
}

/// How often `from` asked `to` for a KeyPackage.
async fn asked_for_key(from: &Fixture, to: &Fixture) -> usize {
    sent_to(from, installation(to).await, "key_package_request").await
}

/// B1 had a group with A1. A recovered the account: A2 is A's only device now, B1 confirmed that, and
/// they have no session yet. With `silent`, A2 sends B1 nothing over MLS by itself.
async fn recovered(silent: bool) -> (Fixture, Fixture, ConversationId, u64) {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let epoch = state(&b1, conv).await.group_epoch.unwrap();
    (replaced(a1, &b1, &net, silent).await, b1, conv, epoch)
}
/// See `recovered`.
async fn replaced(a1: Fixture, b1: &Fixture, net: &Arc<Backend>, silent: bool) -> Fixture {
    let (ia1, person) = (installation(&a1).await, a1.peer);
    drop(a1);
    b1.account.mls_test_close_session(ia1).await.unwrap();
    let new = packet(A, &[A2], 77, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
    publish(net, A, &new);
    let a2 = device(A, A2, &new, net).await;
    a2.account.intro_test_hold(silent).await.unwrap();
    assert!(b1.account.refresh_record(person).await.is_err());
    let hash = chat_core::account::record_hash(&new);
    b1.account.confirm_remote_record(person, hash).await.unwrap();
    link(&a2, b1).await;
    befriend(&a2, b1).await;
    conversation(&a2, b1).await;
    a2
}

/// A types the phrase into a new device, which revokes A1 by that. The new device asks B1 to let it in,
/// and B1 does so in the Commit that takes the leaf of A1 out: B1 changes nothing by itself as long as it
/// waits for the KeyPackage of B2.
#[tokio::test]
async fn a_recovered_device_is_let_in_as_the_old_leaf_goes() {
    let (a1, b1, net, conv) = setup(&[B1, B2]).await;
    grouped(&a1, &b1, conv).await;
    b1.account.mls_test_hold_answers(true).await.unwrap();
    let b2 = device(B, B2, &record(B, &[B1, B2], 0), &net).await;
    b2.account.intro_test_hold(true).await.unwrap();
    link(&b1, &b2).await;
    b2.account.connect_account(b1.peer).await.unwrap();
    settle!([&b1, &b2], asked_for_key(&b1, &b2).await >= 1);
    let (ia1, ib1, person) = (installation(&a1).await, installation(&b1).await, a1.peer);
    drop(a1);
    b1.account.mls_test_close_session(ia1).await.unwrap();
    let a2 = start_as(A, tempfile::tempdir().unwrap(), net.clone()).await;
    let words = chat_core::account::encode_recovery(&Secret32::from([A; 32])).unwrap();
    a2.account.recover(words, true).await.unwrap();
    online(&a2).await;
    a2.account.refresh_record(person).await.unwrap();
    let ia2 = installation(&a2).await;
    assert!(b1.account.refresh_record(person).await.is_err());
    let new = net.packets.lock().unwrap()[&person].clone();
    let hash = chat_core::account::record_hash(&new);
    b1.account.confirm_remote_record(person, hash).await.unwrap();
    link(&a2, &b1).await;
    befriend(&a2, &b1).await;
    conversation(&a2, &b1).await;
    a2.account.connect_account(b1.peer).await.unwrap();
    let before = state(&b1, conv).await.group_epoch.unwrap();
    let first = send(&a2, &b1, 1, "from the new device").await;
    settle!([&a2], state(&b1, conv).await.members.contains(&ia2));
    assert!(sent_to(&a2, ib1, "join_request").await >= 1);
    let after = state(&b1, conv).await;
    assert_eq!(after.group_epoch, Some(before + 1));
    assert!(!after.members.contains(&ia1), "the old leaf stayed");

    link(&a2, &b2).await;
    befriend(&b2, &a2).await;
    b1.account.mls_test_hold_answers(false).await.unwrap();
    let all = [&a2, &b1, &b2];
    let second = send(&b1, &a2, 2, "from the contact").await;
    settle!(
        all,
        message(&b1, first.key).await.is_some()
            && message(&a2, second.key).await.is_some()
            && agreed(&a2, &b1, conv).await
            && agreed(&b2, &b1, conv).await
            && !state(&b1, conv).await.members.contains(&ia1)
    );
    let third = send(&a2, &b1, 3, "once more").await;
    let fourth = send(&b1, &a2, 4, "and back").await;
    settle!(
        all,
        delivery(&a2, third.key).await == DeliveryState::Delivered
            && delivery(&b1, fourth.key).await == DeliveryState::Delivered
    );
    idle(&all, 120).await;
    assert!(agreed(&a2, &b1, conv).await && agreed(&b2, &b1, conv).await);
    let members = state(&a2, conv).await.members;
    assert_eq!(members, state(&b1, conv).await.members);
    assert_eq!(members.len(), 3);
}

/// `from` dials `to` again, and the new connection takes the place of the one that they have.
async fn replace_session(from: &Fixture, to: &Fixture) {
    let settled = async |f: &Fixture| f.account.mls_test_sessions().await.unwrap().0;
    let before = (settled(from).await, settled(to).await);
    let dialed = from.account.mls_test_dial(to.peer, installation(to).await);
    assert!(dialed.await.unwrap());
    settle!(
        [from, to],
        settled(from).await > before.0 && settled(to).await > before.1
    );
}

/// A2 has no KeyPackage to give at first, so B1 takes A1 out alone. B1 asks A2 again, and nobody has
/// to write, connect or ask for that.
#[tokio::test]
async fn a_recovered_device_that_was_busy_gets_in() {
    let (a2, b1, conv, epoch) = recovered(false).await;
    let busy = Some(MlsReply::Busy);
    a2.account.mls_test_answer_key_packages(busy).await.unwrap();
    b1.account.connect_account(a2.peer).await.unwrap();

    settle!([&a2, &b1], asked_for_key(&b1, &a2).await >= 1);
    settle!([&a2, &b1], state(&b1, conv).await.group_epoch > Some(epoch));
    let alone = state(&b1, conv).await;
    assert_eq!(alone.members, [installation(&b1).await]);
    idle(&[&a2, &b1], 10).await;
    a2.account.mls_test_answer_key_packages(None).await.unwrap();
    settle!([&a2, &b1], agreed(&a2, &b1, conv).await);
    assert_eq!(state(&b1, conv).await.group_epoch, Some(epoch + 2));
}

/// A2 has nothing of what was written before the account was recovered. What it writes first stands
/// below that on B1.
#[tokio::test]
async fn the_first_text_of_a_recovered_device_stands_below_the_old_ones() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    for n in 1..=5 {
        let old = send(&b1, &a1, n, "old").await;
        settle!([&a1, &b1], delivery(&b1, old.key).await == DeliveryState::Delivered);
    }
    let a2 = replaced(a1, &b1, &net, false).await;
    b1.account.connect_account(a2.peer).await.unwrap();
    settle!([&a2, &b1], agreed(&a2, &b1, conv).await);
    for n in [6, 7] {
        let new = send(&a2, &b1, n, "new").await;
        settle!([&a2, &b1], message(&b1, new.key).await.is_some());
        assert_eq!(page(&b1, conv).await[0].key, new.key, "text {n}");
    }
}

/// B1 says that it has this many texts, and A2 has some of its own. A2 goes on above its own ones, and no
/// more than 1,000,000 above them.
#[tokio::test]
async fn a_recovered_device_takes_a_place_as_it_takes_a_text() {
    for (said, own, next) in [(5_000_000_000u64, 0, 1_000_001), (5, 100, 101)] {
        let (a2, b1, conv, _) = recovered(false).await;
        for (f, last) in [(&b1, said), (&a2, own)] {
            let sql = format!("UPDATE conversation SET lamport_max={last}");
            f.account.storage_test_fixture().sql(&sql).await.unwrap();
        }
        b1.account.connect_account(a2.peer).await.unwrap();
        settle!([&a2, &b1], agreed(&a2, &b1, conv).await);
        let first = send(&a2, &b1, 6, "new").await;
        assert_eq!(first.lamport, next);
        settle!([&a2, &b1], message(&b1, first.key).await.is_some());
    }
}

/// The session is replaced while A2's answer is on its way. B1 has never heard MLS from A2, and that
/// is no sign of an app before MLS.
#[tokio::test]
async fn a_recovered_device_whose_session_is_replaced_gets_in() {
    let (a2, b1, conv, epoch) = recovered(true).await;
    let mut pause = a2
        .account
        .message_test_pause(chat_core::account::MessagePoint::Response)
        .await
        .unwrap();
    b1.account.connect_account(a2.peer).await.unwrap();
    pause.wait_entered().await;
    assert_eq!(asked_for_key(&b1, &a2).await, 1);
    replace_session(&b1, &a2).await;
    pause.release();
    settle!([&a2, &b1], state(&b1, conv).await.group_epoch > Some(epoch));
    let before = b1.clock.monotonic_ms();
    settle!([&a2, &b1], agreed(&a2, &b1, conv).await);
    assert!(b1.clock.monotonic_ms() - before < 60_000);
}

/// The same while a new group is made, at each of its two questions.
#[tokio::test]
async fn a_new_group_is_made_with_a_device_whose_session_is_replaced() {
    for question in ["group_query", "key_package_request"] {
        let (a1, b1, _net, conv) = setup_without_intros(&[B1]).await;
        let point = chat_core::account::MessagePoint::Response;
        let mut pause = b1.account.message_test_pause(point).await.unwrap();
        let text = send(&a1, &b1, 1, "the first text").await;
        pause.wait_entered().await;
        if question != "group_query" {
            let next = b1.account.message_test_pause(point).await.unwrap();
            std::mem::replace(&mut pause, next).release();
            pause.wait_entered().await;
        }
        assert_eq!(sent_to(&a1, installation(&b1).await, question).await, 1);
        replace_session(&a1, &b1).await;
        pause.release();
        let before = a1.clock.monotonic_ms();
        settle!([&a1, &b1], message(&b1, text.key).await.is_some());
        assert!(a1.clock.monotonic_ms() - before < 60_000, "{question}");
        assert!(agreed(&a1, &b1, conv).await);
        assert!(!outbox(&a1, text.key).await.waiting_peer_update);
    }
}

/// The same while a text is on its way to A2: it does not wait for an update of A's app then.
#[tokio::test]
async fn a_text_does_not_wait_for_an_update_when_the_session_is_replaced() {
    let ([a1, a2, _a3, b1], _conv) = two_to_come().await;
    b1.account.message_test_hold_tick(true).await.unwrap();
    b1.account.message_test_hold_scheduler(true).await.unwrap();
    let ia1 = installation(&a1).await;
    drop(a1);
    b1.account.mls_test_close_session(ia1).await.unwrap();
    a2.account.connect_account(b1.peer).await.unwrap();
    let mut pause = a2
        .account
        .message_test_pause(chat_core::account::MessagePoint::Response)
        .await
        .unwrap();
    let text = send(&b1, &a2, 1, "on its way").await;
    let account = b1.account.clone();
    let attempt = tokio::spawn(async move {
        let sent = account.message_test_attempt(text.key, false, MessageMutation::None);
        sent.await
    });
    pause.wait_entered().await;
    replace_session(&a2, &b1).await;
    pause.release();
    let _ = attempt.await.unwrap();
    assert!(!outbox(&b1, text.key).await.waiting_peer_update);
}

/// B1 has the KeyPackages of A2 and A3 when A1 lets A2 in. No Commit of B1 can add A2 then, and A3
/// comes in with the next one.
#[tokio::test]
async fn a_device_whose_commit_failed_gets_in() {
    let ([a1, a2, a3, b1], conv) = two_to_come().await;
    let all = [&a1, &a2, &a3, &b1];
    b1.account.mls_test_hold_answers(true).await.unwrap();
    b1.account.message_test_hold_tick(true).await.unwrap();
    for a in [&a2, &a3] {
        a.account.connect_account(b1.peer).await.unwrap();
    }
    settle!(all, b1.account.mls_test_sessions().await.unwrap().1.len() == 3);
    b1.account.message_test_hold_tick(false).await.unwrap();
    settle!(
        all,
        asked_for_key(&b1, &a2).await == 1 && asked_for_key(&b1, &a3).await == 1
    );
    link(&a1, &a2).await;
    a1.account.connect_account(a1.peer).await.unwrap();
    let ia2 = installation(&a2).await;
    settle!(all, state(&b1, conv).await.members.contains(&ia2));
    b1.account.mls_test_hold_answers(false).await.unwrap();
    settle!(all, agreed(&a3, &b1, conv).await && agreed(&a2, &b1, conv).await);
}

/// A2 was an M4 app when B1 asked it, and was updated. B1 lets it in when it hears MLS from it, else
/// when the time is over in which it is not asked. The session is the same all the time.
#[tokio::test]
async fn a_device_that_was_updated_gets_in() {
    for speaks in [true, false] {
        let (a1, a2, b1, _net, conv) = three_with(&[B1], false).await;
        a2.account.message_test_m4_peer(true).await.unwrap();
        a2.account.connect_account(b1.peer).await.unwrap();
        let all = [&a1, &a2, &b1];
        settle!(all, asked_for_key(&b1, &a2).await == 1);
        idle(&all, 60).await;
        a2.account.message_test_m4_peer(false).await.unwrap();
        assert_eq!(asked_for_key(&b1, &a2).await, 1);
        if speaks {
            let query = MlsFrame::GroupQuery { conversation: conv };
            let to = installation(&b1).await;
            a2.account.mls_test_exchange(to, query).await.unwrap();
        }
        let before = b1.clock.monotonic_ms();
        settle!(all, agreed(&a2, &b1, conv).await);
        let waited = b1.clock.monotonic_ms() - before;
        assert_eq!(waited < 60_000, speaks, "{waited} ms");
    }
}

/// A device that never gives a usable KeyPackage is asked less and less, no Commit comes of it,
/// and texts between the others go on.
#[tokio::test]
async fn a_device_without_a_usable_key_package_is_asked_less_and_less() {
    let other = mls_detached_key_package(peer_of(A), [A3; 32]);
    let answers = [
        MlsReply::Busy,
        MlsReply::KeyPackage(vec![7; 40]),
        MlsReply::KeyPackage(other),
    ];
    for answer in answers {
        let (a1, a2, b1, _net, conv) = three_with(&[B1], false).await;
        let (answer, epoch) = (Some(answer), state(&b1, conv).await.group_epoch);
        a2.account.mls_test_answer_key_packages(answer).await.unwrap();
        a2.account.connect_account(b1.peer).await.unwrap();
        idle(&[&a1, &a2, &b1], 200).await;
        let asked = asked_for_key(&b1, &a2).await;
        assert!((5..=10).contains(&asked), "B1 asked {asked} times");
        assert_eq!(state(&b1, conv).await.group_epoch, epoch);
        let text = send(&b1, &a1, 1, "goes on").await;
        settle!([&a1, &b1], message(&a1, text.key).await.is_some());
    }
}

/// A1 and B1 have a group. A2 and A3 know B1 and have no session with it yet.
async fn two_to_come() -> ([Fixture; 4], ConversationId) {
    let ra = record(A, &[A1, A2, A3], 0);
    let rb = record(B, &[B1], 0);
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let a3 = device(A, A3, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    for a in [&a1, &a2, &a3] {
        a.account.intro_test_hold(true).await.unwrap();
        link(a, &b1).await;
        befriend(a, &b1).await;
        conversation(a, &b1).await;
    }
    befriend(&b1, &a1).await;
    let conv = conversation(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    grouped(&b1, &a1, conv).await;
    ([a1, a2, a3, b1], conv)
}

/// A2 and A3 come at once, and what A2 gives is no KeyPackage. A3 gets in all the same.
#[tokio::test]
async fn nonsense_from_one_device_keeps_no_other_out() {
    let ([a1, a2, a3, b1], conv) = two_to_come().await;
    let nonsense = Some(MlsReply::KeyPackage(vec![7; 40]));
    a2.account.mls_test_answer_key_packages(nonsense).await.unwrap();
    a2.account.connect_account(b1.peer).await.unwrap();
    a3.account.connect_account(b1.peer).await.unwrap();
    settle!([&a1, &a2, &a3, &b1], agreed(&a3, &b1, conv).await);
    let ia2 = installation(&a2).await;
    assert!(!state(&b1, conv).await.members.contains(&ia2));
}

/// B has two devices, and B2 gives nonsense, or a KeyPackage of B1. A1's first text reaches B1 all
/// the same, and B2 gets in once it gives one of its own.
#[tokio::test]
async fn a_device_without_a_usable_key_package_keeps_no_first_text_back() {
    for bad in [vec![7; 40], mls_detached_key_package(peer_of(B), [B1; 32])] {
        let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
        let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
        let a1 = device(A, A1, &ra, &net).await;
        let b1 = device(B, B1, &rb, &net).await;
        let b2 = device(B, B2, &rb, &net).await;
        let all = [&a1, &b1, &b2];
        for d in all {
            d.account.intro_test_hold(true).await.unwrap();
        }
        let bad = Some(MlsReply::KeyPackage(bad));
        b2.account.mls_test_answer_key_packages(bad).await.unwrap();
        befriend(&a1, &b1).await;
        for b in [&b1, &b2] {
            link(&a1, b).await;
            befriend(b, &a1).await;
            b.account.connect_account(a1.peer).await.unwrap();
        }
        let conv = conversation(&a1, &b1).await;
        settle!(all, a1.account.mls_test_sessions().await.unwrap().1.len() == 2);
        let text = send(&a1, &b1, 1, "the first text").await;
        settle!(all, message(&b1, text.key).await.is_some());
        assert!(asked_for_key(&a1, &b2).await >= 1);
        b2.account.mls_test_answer_key_packages(None).await.unwrap();
        settle!(all, agreed(&a1, &b2, conv).await);
    }
}

/// A2 is an M4 app, which its answer says. B1 does not ask it again while it goes on to ask A3.
#[tokio::test]
async fn an_m4_device_is_not_asked_again_with_the_others() {
    let ([a1, a2, a3, b1], _conv) = two_to_come().await;
    a2.account.message_test_m4_peer(true).await.unwrap();
    let busy = Some(MlsReply::Busy);
    a3.account.mls_test_answer_key_packages(busy).await.unwrap();
    let all = [&a1, &a2, &a3, &b1];
    a2.account.connect_account(b1.peer).await.unwrap();
    settle!(all, asked_for_key(&b1, &a2).await == 1);
    a3.account.connect_account(b1.peer).await.unwrap();
    settle!(all, asked_for_key(&b1, &a3).await >= 1);
    let before = asked_for_key(&b1, &a2).await;
    idle(&all, 100).await;
    assert!(asked_for_key(&b1, &a3).await >= 5);
    assert_eq!(asked_for_key(&b1, &a2).await, before);
}

/// The app goes to the background, comes back and dials `to`.
async fn back_from_the_background(f: &Fixture, to: &Fixture) {
    for suspend in [true, false] {
        match suspend {
            true => f.account.request_suspend(),
            false => f.account.request_resume(),
        };
        while f.account.lifecycle_status() == 1 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    online(f).await;
    link(f, to).await;
    f.account.mls_test_hold_answers(false).await.unwrap();
    f.account.connect_account(to.peer).await.unwrap();
}

/// A1 goes to the background while B1's answer about a new group is out, and asks again.
#[tokio::test]
async fn an_app_that_was_suspended_while_it_asked_asks_again() {
    let (a1, b1, _net, conv) = setup(&[B1]).await;
    a1.account.mls_test_hold_answers(true).await.unwrap();
    let text = send(&a1, &b1, 1, "before the background").await;
    let ib1 = installation(&b1).await;
    settle!([&a1, &b1], sent_to(&a1, ib1, "group_query").await == 1);
    idle(&[&a1, &b1], 2).await;
    back_from_the_background(&a1, &b1).await;
    settle!([&a1, &b1], message(&b1, text.key).await.is_some());
    assert!(agreed(&a1, &b1, conv).await);
}

/// The same while the KeyPackage of a device that is not in the group yet is on its way.
#[tokio::test]
async fn an_app_that_was_suspended_while_it_added_a_device_adds_it() {
    let (a1, a2, b1, _net, conv) = three_with(&[B1], false).await;
    b1.account.mls_test_hold_answers(true).await.unwrap();
    a2.account.connect_account(b1.peer).await.unwrap();
    settle!([&a1, &a2, &b1], asked_for_key(&b1, &a2).await == 1);
    idle(&[&a1, &a2, &b1], 2).await;
    back_from_the_background(&b1, &a2).await;
    settle!([&a1, &a2, &b1], agreed(&a2, &b1, conv).await);
}

/// A1 revoked A2 and still has a delivery queued for it: A2 is never dialed. A delivery queued
/// for B's device B2 (in B's record, never online) is, so the dialing itself runs.
#[tokio::test]
async fn revoked_member_is_not_dialed() {
    let (a1, a2, b1, _net, conv) = three_with(&[B1, B2], true).await;
    let (ia2, ib1) = (installation(&a2).await, installation(&b1).await);
    a1.account.revoke_device(ia2).await.unwrap();
    // A1 removes A2 from the group and B1 takes the Commit.
    settle!(
        [&a1, &b1],
        !state(&a1, conv).await.members.contains(&ia2)
            && state(&a1, conv)
                .await
                .deliveries
                .iter()
                .all(|(to, _, _)| *to != ib1)
    );
    let epoch = state(&a1, conv).await.group_epoch.unwrap();
    let ib2 = derive_device(Secret32::from([B2; 32]))
        .unwrap()
        .installation_id();
    let fixture = a1.account.storage_test_fixture();
    for to in [ia2, ib2] {
        fixture
            .mls_set_delivery(conv, to, 1, epoch + 1, Some((vec![0], 0)))
            .await
            .unwrap();
    }
    // `connect_account` in the setup may have dialed B2 already.
    let before = (dials(&a1, A2), dials(&a1, B2));
    idle(&[&a1, &b1], 35).await;
    assert!(dials(&a1, B2) > before.1, "B2 was not dialed");
    assert_eq!(dials(&a1, A2), before.0, "the revoked A2 was dialed");
}

/// A2 is off and B1 has a Commit queued for it: over 61 s B1 dials A2 at most every 30 s.
#[tokio::test]
async fn unreachable_member_is_dialed_at_most_every_30s() {
    let (a1, a2, b1, _net, conv) = three().await;
    let ia2 = installation(&a2).await;
    drop(a2);
    b1.account.mls_test_close_session(ia2).await.unwrap();
    b1.account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_update(conv, a1.peer, NOW * 1000)
        .await
        .unwrap()
        .expect("an own Commit");
    for _ in 0..61 {
        for d in [&a1, &b1] {
            d.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Lets B1's actor finish its turn.
        b1.account.mls_test_sent_frames().await.unwrap();
    }
    let n = dials(&b1, A2);
    assert!((2..=3).contains(&n), "{n} dials to A2 in 61 s");
}

/// The dial of an unreachable member runs outside B1's actor: while it is in flight (a dial to
/// A2's dead address takes seconds), B1 answers A1's kind 17 request right away.
#[tokio::test]
async fn dialing_an_unreachable_member_does_not_block_inbound_requests() {
    let (a1, a2, b1, _net, conv) = three().await;
    let ia2 = installation(&a2).await;
    drop(a2);
    b1.account.mls_test_close_session(ia2).await.unwrap();
    let before = dials(&b1, A2);
    b1.account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_update(conv, a1.peer, NOW * 1000)
        .await
        .unwrap()
        .expect("an own Commit");
    settle!([&a1, &b1], dials(&b1, A2) > before);
    let started = tokio::time::Instant::now();
    let answers = a1.account.mls_test_query(b1.peer).await.unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(
        answers.contains(&(installation(&b1).await, true)),
        "{answers:?}"
    );
}

/// What an M8 device does with a `GroupsQuery`: it answers a kind 17 op it does not know and keeps
/// the session. Shown with an op that no version knows.
#[tokio::test]
async fn an_unknown_kind_17_command_is_answered_and_the_session_stays() {
    let (a1, b1, _net, _conv) = setup(&[B1]).await;
    let ib = installation(&b1).await;
    // [1, 17, h'[1, 99]']
    let unknown = vec![0x83, 1, 17, 0x44, 0x82, 1, 0x18, 99];
    let reply = a1.account.mls_test_exchange_bytes(ib, unknown).await;
    let expected = MlsReply::DecryptFailed { class: 5, epoch: 0 };
    assert!(reply.unwrap() == expected);
    // Over the same session: nothing dials while this asks.
    let reply = a1
        .account
        .mls_test_exchange(ib, MlsFrame::GroupsQuery)
        .await;
    assert!(reply.unwrap() == MlsReply::GroupsSpoken);
}

/// A1 opens the conversation, deletes B before B1 took the Welcome, and adds B again. B1 has learned the
/// first-Commit hash of the group that is gone. It joins the new group with the new group's.
#[tokio::test]
async fn a_contact_that_was_added_again_joins_with_the_hash_of_the_new_group() {
    let (a1, b1, _net, conv) = setup(&[B1]).await;
    let all = [&a1, &b1];
    let id = installation(&a1).await;
    ensure(&a1, b1.peer).await;
    settle!(all, sent_to(&b1, id, "group_query").await > 0);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(state(&b1, conv).await.group_id.is_none(), "B1 took the first Welcome already");
    a1.account.delete_contact(b1.peer).await.unwrap();
    assert!(state(&a1, conv).await.group_id.is_none());
    befriend(&a1, &b1).await;
    ensure(&a1, b1.peer).await;
    settle!(all, state(&b1, conv).await.group_id.is_some());
    settle!(all, agreed(&a1, &b1, conv).await);
}

/// B1 asked who has the group and sent its `JoinRequest` to A1. Before the Welcome leaves A1, A1 has
/// another group. B1 joins that one with its own hash, not with the one A1 told before.
#[tokio::test]
async fn a_hash_learned_for_a_join_is_not_used_for_another_group() {
    let (a1, b1, _net, conv) = setup(&[B1]).await;
    let all = [&a1, &b1];
    grouped(&a1, &b1, conv).await;
    a1.account.mls_test_hold_delivery(true).await.unwrap();
    let (ma, mb) = (a1.account.storage_test_fixture(), b1.account.storage_test_fixture());
    let (ma, mb) = (ma.messages().await.unwrap(), mb.messages().await.unwrap());
    mb.mls_drop_group(conv).await.unwrap();
    settle!(all, ensure(&b1, a1.peer).await == GroupState::Joining);
    settle!(all, state(&a1, conv).await.deliveries.iter().any(|d| d.1 == 2));
    ma.mls_drop_group(conv).await.unwrap();
    let key_package = mb.mls_key_package().await.unwrap();
    ma.mls_create_group(conv, b1.peer, vec![key_package], NOW * 1000).await.unwrap();
    a1.account.mls_test_hold_delivery(false).await.unwrap();
    settle!(all, state(&b1, conv).await.group_id.is_some());
    settle!(all, agreed(&a1, &b1, conv).await);
}

/// `connect_account(A)` on B1 with A1 ready and A2 presenting another record of A's than the
/// one B1 holds: the conflict takes every session with A out of use, so the call fails instead
/// of reporting A connected.
#[tokio::test]
async fn connect_fails_when_another_device_shows_a_conflicting_record() {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    // A recovered the account on A2, which runs under that record on a record network that does not
    // have the published one (a partition), so it never sees it and keeps presenting its own. It
    // looks its record up again within seconds (first-publish spec 4.2), so being offline only at
    // start would not keep it apart.
    let partition = backend(&[(B, rb.clone())]);
    let new = packet(A, &[A2], 77, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
    let a2 = device(A, A2, &new, &partition).await;
    link(&a1, &b1).await;
    link(&a2, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let result = b1.account.connect_account(a1.peer).await;
    let conflict = b1
        .view()
        .await
        .remote_records
        .iter()
        .any(|r| r.peer == a1.peer && r.conflict_hash.is_some());
    assert!(conflict, "A2 did not show its record");
    assert!(
        result.is_err(),
        "connected although A's record is in conflict"
    );
}

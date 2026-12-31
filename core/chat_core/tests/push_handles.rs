#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! PushHandle lifecycle (M7 spec 5.1, 5.2, 8): a device issues a handle per conversation at the
//! proxy, announces it to the peer's devices over MLS, renews it after 7 days and on a new
//! token, withdraws it when push goes off, hands queued frames to its mailbox, carries its
//! own-device handle in the kind 18 `Announce`, and drops what revoked devices announced.
include!("support/push_network.rs");

/// More accounts and their one installation, for a device with several conversations.
const C: u8 = 3;
const D: u8 = 4;
const C1: u8 = 16;
const D1: u8 = 17;

#[tokio::test]
async fn first_token_issues_and_announces_handle_per_conversation() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    android(&a1, "token-a1").await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
    let mine = push_state(&a1).await;
    assert_eq!(mine.tags.len(), 1);
    let tag = &mine.tags[0];
    assert!(tag.announced);
    assert_eq!(peer_handle(&b1, conv, a1_id).await.flatten(), tag.handle);
    // One conversation, and no other own device to need an own-device handle.
    assert_eq!(proxy.handle_requests().len(), 1);
    assert_eq!(asked_for(&proxy, &tag.tag), 1);
    let plain = proxy.open(tag.handle.as_ref().unwrap());
    assert_eq!(plain.token, "token-a1");
    assert_eq!(plain.tag, tag.tag);
    assert_eq!(plain.platform, Platform::Fcm);
    assert_eq!(peer_rows(&b1).await.len(), 1);
    let status = a1.account.push_status().await.unwrap();
    assert!(status.enabled);
    assert_eq!(status.platform, Some(Platform::Fcm));
    assert_eq!(status.handles, 1);
    assert_eq!(status.oldest_issued_at_ms, tag.issued_at_ms);
    assert!(proxy.push_requests().is_empty());
}

#[tokio::test]
async fn renewal_after_seven_days_only() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    android(&a1, "token-a1").await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
    );
    let first = own_tag_handle(&a1, conv).await.unwrap();
    let issued = push_state(&a1).await.tags[0].issued_at_ms.unwrap();

    // 6 days 23 hours later nothing is due.
    let summary = a1
        .account
        .push_renew_due(issued + RENEW_AFTER_MS - 3_600_000)
        .await
        .unwrap();
    assert_eq!(summary, RenewSummary::default());
    assert_eq!(proxy.handle_requests().len(), 1);

    // 7 days: one new handle, announced.
    let summary = a1
        .account
        .push_renew_due(issued + RENEW_AFTER_MS)
        .await
        .unwrap();
    assert_eq!(
        summary,
        RenewSummary {
            issued: 1,
            announced: 1,
            withdrawn: 0
        }
    );
    assert_eq!(proxy.handle_requests().len(), 2);
    let renewed = own_tag_handle(&a1, conv).await.unwrap();
    assert_ne!(renewed, first);
    assert_eq!(
        push_state(&a1).await.tags[0].issued_at_ms,
        Some(issued + RENEW_AFTER_MS)
    );
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await == Some(Some(renewed.clone()))
    );
    // Asked again at the same time: nothing more.
    let summary = a1
        .account
        .push_renew_due(issued + RENEW_AFTER_MS)
        .await
        .unwrap();
    assert_eq!(summary, RenewSummary::default());
    assert_eq!(proxy.handle_requests().len(), 2);
}

/// A1 has push on and a contact C that has its handle. Then it gets a new contact B, also with push on.
/// Each looks at its handles while there is no group yet, and the next such check is an hour away. The
/// first text makes the group: from then on each has the other's handle. C gets nothing again.
#[tokio::test]
async fn new_contact_gets_a_handle_when_the_group_is_made() {
    let records = [(A, A1), (B, B1), (C, C1)].map(|(acct, seed)| (acct, record(acct, &[seed], 0)));
    let net = backend(&records);
    let proxy = proxy(&net);
    let a1 = device(A, A1, &records[0].1, &net).await;
    let b1 = device(B, B1, &records[1].1, &net).await;
    let c1 = device(C, C1, &records[2].1, &net).await;
    let ids = [installation(&a1).await, installation(&b1).await];
    let all = [&a1, &b1, &c1];
    let mut convs = Vec::new();
    for x in [&c1, &b1] {
        android(x, &format!("token {:?}", x.peer)).await;
        link(&a1, x).await;
        befriend(&a1, x).await;
        befriend(x, &a1).await;
        a1.account.connect_account(x.peer).await.unwrap();
        convs.push(conversation(&a1, x).await);
        conversation(x, &a1).await;
        if x.peer == c1.peer {
            grouped(&a1, &c1, convs[0]).await;
            android(&a1, "token-a1").await;
            settle!(all, peer_handle(&c1, convs[0], ids[0]).await.flatten().is_some());
        }
    }
    let [with_c, with_b] = convs[..] else { panic!() };
    quiet(&all).await;
    let c_has = peer_rows(&c1).await;
    let asked = proxy.handle_requests().len();
    assert_eq!(peer_handle(&b1, with_b, ids[0]).await, None);

    send(&a1, &b1, 1, "first").await;
    settle!(
        all,
        peer_handle(&b1, with_b, ids[0]).await.flatten().is_some()
            && peer_handle(&a1, with_b, ids[1]).await.flatten().is_some()
    );
    quiet(&all).await;
    // One for each side of the new conversation.
    assert_eq!(proxy.handle_requests().len(), asked + 2);
    assert_eq!(peer_rows(&c1).await, c_has);
    assert_ne!(with_c, with_b);
}

/// The proxy cannot be reached when it is to issue a handle. It is asked again soon, but less and less
/// often, and the contact gets the handle soon after the proxy is back. A refusal waits for the hourly
/// check.
#[tokio::test]
async fn proxy_that_is_down_is_asked_again_soon() {
    for (error, asked) in [
        (PushError::Network, 6..=12),
        (PushError::Status(502), 6..=12),
        (PushError::Status(400), 1..=1),
    ] {
        let (a1, b1, net, conv) = setup(&[B1]).await;
        let all = [&a1, &b1];
        grouped(&a1, &b1, conv).await;
        let proxy = proxy(&net);
        proxy.fail(Some(error));
        android(&a1, "token-a1").await;
        for _ in 0..200 {
            step(&all, 3_000).await;
        }
        let tries = proxy.handle_requests().len();
        assert!(asked.contains(&tries), "{tries} requests in 10 min after {error:?}");
        if tries == 1 {
            continue;
        }
        proxy.fail(None);
        let a1_id = installation(&a1).await;
        let mut rounds = 0;
        while peer_handle(&b1, conv, a1_id).await.flatten().is_none() {
            rounds += 1;
            assert!(rounds < 300, "no handle 15 min after the proxy came back");
            step(&all, 3_000).await;
        }
        quiet(&all).await;
        assert_eq!(proxy.handle_requests().len(), tries + 1);
    }
}

/// Review Focus 3: a new token issues every conversation's handle again, and each peer gets
/// the new one.
#[tokio::test]
async fn token_change_reissues_every_conversation_handle() {
    let ra = record(A, &[A1], 0);
    let others = [(B, B1), (C, C1), (D, D1)];
    let mut records = vec![(A, ra.clone())];
    records.extend(others.iter().map(|(acct, seed)| (*acct, record(*acct, &[*seed], 0))));
    let net = backend(&records);
    let a1 = device(A, A1, &ra, &net).await;
    let mut peers = Vec::new();
    for (acct, seed) in others {
        let x = device(acct, seed, &record(acct, &[seed], 0), &net).await;
        link(&a1, &x).await;
        befriend(&a1, &x).await;
        befriend(&x, &a1).await;
        a1.account.connect_account(x.peer).await.unwrap();
        let conv = conversation(&a1, &x).await;
        conversation(&x, &a1).await;
        grouped(&a1, &x, conv).await;
        peers.push((x, conv));
    }
    let proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    let mut all = vec![&a1];
    all.extend(peers.iter().map(|(x, _)| x));
    let token_at = |token: &'static str| {
        let proxy = proxy.clone();
        move |handle: Option<Option<Vec<u8>>>| {
            handle
                .flatten()
                .is_some_and(|h| proxy.open(&h).token == token)
        }
    };

    android(&a1, "token-1").await;
    let first = token_at("token-1");
    settle!(all.iter().copied(), {
        let mut ok = true;
        for (x, conv) in &peers {
            ok = ok && first(peer_handle(x, *conv, a1_id).await);
        }
        ok
    });
    assert_eq!(proxy.handle_requests().len(), 3);

    a1.account
        .push_set_token(Platform::Fcm, "token-2".into())
        .await
        .unwrap();
    let second = token_at("token-2");
    settle!(all.iter().copied(), {
        let mut ok = true;
        for (x, conv) in &peers {
            ok = ok && second(peer_handle(x, *conv, a1_id).await);
        }
        ok
    });
    assert_eq!(proxy.handle_requests().len(), 6);
    for (x, conv) in &peers {
        assert_eq!(
            peer_handle(x, *conv, a1_id).await.flatten(),
            own_tag_handle(&a1, *conv).await
        );
    }
    // The same token again changes nothing.
    a1.account
        .push_set_token(Platform::Fcm, "token-2".into())
        .await
        .unwrap();
    quiet(&all).await;
    assert_eq!(proxy.handle_requests().len(), 6);
}

/// Review Focus 4: push goes off while a renewal's `/handle` reply is held. The reply, released
/// afterwards, stores nothing; B1 keeps a withdrawal; the proxy is asked nothing after that.
#[tokio::test]
async fn turning_push_off_mid_renewal_sends_nothing_after() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    android(&a1, "token-a1").await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
    let issued = push_state(&a1).await.tags[0].issued_at_ms.unwrap();

    proxy.hold(true);
    let account = a1.account.clone();
    let renewal =
        tokio::spawn(async move { account.push_renew_due(issued + RENEW_AFTER_MS).await });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while proxy.handle_requests().len() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "renewal never asked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    a1.account.push_set_enabled(false).await.unwrap();
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await == Some(None)
    );
    proxy.hold(false);
    let summary = renewal.await.unwrap().unwrap();
    assert_eq!(summary.issued, 0);

    let mine = push_state(&a1).await;
    assert!(!mine.enabled);
    assert_eq!(mine.token, None);
    assert_eq!(mine.own_handle, None);
    assert!(mine.tags.iter().all(|t| t.handle.is_none() && t.announced));
    // The withdrawal was sent later than the handle it withdraws.
    assert!(mine.tags[0].issued_at_ms.unwrap() > issued);
    assert!(!a1.account.push_status().await.unwrap().enabled);

    // Nothing reaches the proxy while push is off: no renewal, and a token is not taken.
    quiet(&[&a1, &b1]).await;
    let summary = a1
        .account
        .push_renew_due(issued + 3 * RENEW_AFTER_MS)
        .await
        .unwrap();
    assert_eq!(summary.issued, 0);
    a1.account
        .push_set_token(Platform::Fcm, "token-later".into())
        .await
        .unwrap();
    quiet(&[&a1, &b1]).await;
    assert_eq!(proxy.handle_requests().len(), 2);
    assert!(proxy.push_requests().is_empty());
    assert_eq!(peer_handle(&b1, conv, a1_id).await, Some(None));
    assert_eq!(push_state(&a1).await.token, None);
}

/// M6 spec 7: B1 is off when A1 renews; A1 hands the queued frame to its mailbox A2 and goes
/// off itself; B1 comes back and gets A1's new handle from A2.
#[tokio::test]
async fn renewal_reaches_offline_contact_through_my_mailbox() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let proxy = proxy(&net);
    let (a1_id, a2_id, b1_id) = (
        installation(&a1).await,
        installation(&a2).await,
        installation(&b1).await,
    );
    a2.account.set_mailbox(true).await.unwrap();
    a1.account
        .storage_test_fixture()
        .mailbox_mark(a2_id, true, NOW * 1000)
        .await
        .unwrap();
    let b_dir = stop(b1);

    android(&a1, "token-a1").await;
    settle!(
        [&a1, &a2],
        push_state(&a1)
            .await
            .deliveries
            .iter()
            .any(|d| d.conversation == conv && d.recipient == b1_id)
    );
    let handle = own_tag_handle(&a1, conv).await.unwrap();
    assert!(a1.account.mailbox_background().await.unwrap() >= 1);
    assert!(push_state(&a1).await.deliveries.iter().all(|d| d.handed_off));
    settle!([&a1, &a2], !mailbox(&a2).await.handoff_rows.is_empty());
    let _a1_dir = stop(a1);

    let b1 = start_as(B, b_dir, net.clone()).await;
    link(&b1, &a2).await;
    settle!(
        [&a2, &b1],
        peer_handle(&b1, conv, a1_id).await == Some(Some(handle.clone()))
    );
    assert!(!proxy.handle_requests().is_empty());
}

/// `a1` and `b1` each make a group of the conversation, and no device of `all` delivers a `Welcome`
/// until the test lets it. No other device has a group. A1's has `with_a1` too. The one of `stays`
/// would stay.
async fn groups_apart(
    a1: &Fixture,
    b1: &Fixture,
    all: &[&Fixture],
    conv: ConversationId,
    with_a1: Option<&Fixture>,
    stays: PeerId,
) {
    let store = async |f: &Fixture| f.account.storage_test_fixture().messages().await.unwrap();
    for f in all {
        f.account.mls_test_hold_delivery(true).await.unwrap();
        store(f).await.mls_drop_group(conv).await.unwrap();
    }
    let (ma, mb) = (store(a1).await, store(b1).await);
    loop {
        let ka = ma.mls_key_package().await.unwrap();
        let mut in_a = vec![mb.mls_key_package().await.unwrap()];
        if let Some(f) = with_a1 {
            in_a.push(store(f).await.mls_key_package().await.unwrap());
        }
        let of_a = ma.mls_create_group(conv, b1.peer, in_a, NOW * 1000).await.unwrap();
        let of_b = mb.mls_create_group(conv, a1.peer, vec![ka], NOW * 1000).await.unwrap();
        // The smaller first-Commit hash stays.
        if (of_a.first_commit_hash < of_b.first_commit_hash) == (stays == a1.peer) {
            return;
        }
        ma.mls_drop_group(conv).await.unwrap();
        mb.mls_drop_group(conv).await.unwrap();
    }
}

/// Moves the clocks of `all` by `ms`, and lets each device look at them.
async fn step(all: &[&Fixture], ms: u64) {
    for f in all {
        f.clock.advance_monotonic_ms(ms);
    }
    for f in all {
        let _ = f.account.snapshot().await;
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
}

/// A1 and B1 stay in different groups for good. A1's handle is sent again and again at first, as B1
/// could still join, but that ends after about a day.
#[tokio::test]
async fn handle_that_nobody_can_open_is_given_up() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    let _proxy = proxy(&net);
    groups_apart(&a1, &b1, &[&a1, &b1], conv, None, a1.peer).await;
    android(&a1, "token-a1").await;
    settle!([&a1, &b1], push_state(&a1).await.deliveries.iter().any(|d| d.attempts >= 1));
    let (mut rounds, mut tries) = (0, 0);
    while let Some(row) = push_state(&a1).await.deliveries.first() {
        (rounds, tries) = (rounds + 1, row.attempts);
        assert!(rounds < 900, "still sent after {tries} tries");
        step(&[&a1, &b1], 300_000).await;
    }
    assert!((200..300).contains(&tries), "{tries} tries");
    // Nothing is queued again by the hourly check.
    for _ in 0..20 {
        step(&[&a1, &b1], 300_000).await;
        assert!(push_state(&a1).await.deliveries.is_empty());
    }
}

/// A1 hands its new handle to its mailbox A2, and then its group loses to that of B1. A1 seals the
/// handle again in B1's group and brings it to B1 itself. Nobody can open what A2 has, so after a while
/// A2 sends it once an hour only, but a text, which A1 may still replace, as often as before. That stays
/// so when B1 is away.
#[tokio::test]
async fn mailbox_seldom_tries_a_handle_of_a_lost_group() {
    let (a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let [a1, a2] = <[Fixture; 2]>::try_from(a).ok().unwrap();
    let _proxy = proxy(&net);
    let (a1_id, a2_id) = (installation(&a1).await, installation(&a2).await);
    let all = [&a1, &a2, &b1];
    groups_apart(&a1, &b1, &all, conv, None, b1.peer).await;
    a1.account.message_test_hold_scheduler(true).await.unwrap();
    let text = send(&a1, &b1, 1, "of a lost group").await.key;
    android(&a1, "token-a1").await;
    settle!(all, push_state(&a1).await.deliveries.iter().any(|d| d.attempts >= 1));
    a2.account.set_mailbox(true).await.unwrap();
    let fixture = a1.account.storage_test_fixture();
    fixture.mailbox_mark(a2_id, true, NOW * 1000).await.unwrap();
    a1.account.mailbox_background().await.unwrap();
    let handed = async || mailbox(&a2).await.handoff_rows;
    settle!(
        all,
        handed().await.len() == 2
            && handed().await.iter().all(|r| r.attempts >= 1)
            && message(&a2, text).await.is_some()
    );
    let old = handed().await;
    // From here A1 hands nothing over: that would replace the old handle.
    a1.account.mls_test_bar(a2_id, true).await.unwrap();
    a1.account.mls_test_close_session(a2_id).await.unwrap();

    for f in [&a1, &b1] {
        f.account.mls_test_hold_delivery(false).await.unwrap();
    }
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
    let _a1 = stop(a1);
    // The tries of the text, and those of the handle.
    let tries = async || {
        let rows = handed().await;
        assert!(rows.iter().zip(&old).all(|(now, old)| now.ciphertext == old.ciphertext));
        let (text, handle): (Vec<_>, Vec<_>) = rows.iter().partition(|r| r.msg_id == text.id);
        (text[0].attempts, handle[0].attempts)
    };
    let hours = async |on: &[&Fixture], hours: u32| {
        let before = tries().await;
        for _ in 0..hours * 120 {
            step(on, 30_000).await;
        }
        let after = tries().await;
        (after.0 - before.0, after.1 - before.1)
    };
    let (_, handle) = hours(&[&a2, &b1], 2).await;
    assert!(handle > 100, "{handle} tries of the handle");
    hours(&[&a2, &b1], 3).await;
    let (text, handle) = hours(&[&a2, &b1], 4).await;
    assert!(text > 200, "{text} tries of the text");
    assert!((3..=5).contains(&handle), "{handle} tries of the handle");
    let b1_id = installation(&b1).await;
    let _b1 = stop(b1);
    a2.account.mls_test_close_session(b1_id).await.unwrap();
    let (text, handle) = hours(&[&a2], 4).await;
    assert!(text > 200, "{text} tries of the text with B1 away");
    assert!((3..=5).contains(&handle), "{handle} tries of the handle with B1 away");
}

/// B1 deleted A1, and has refused A1's handle for an hour. Then B1 goes off.
async fn deleted_by_a_contact_that_left() -> (Fixture, tempfile::TempDir, Arc<Backend>, ConversationId) {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let _proxy = proxy(&net);
    b1.account.delete_contact(a1.peer).await.unwrap();
    android(&a1, "token-a1").await;
    for _ in 0..120 {
        step(&[&a1, &b1], 30_000).await;
    }
    assert!(push_state(&a1).await.deliveries[0].attempts >= 9);
    let b1_id = installation(&b1).await;
    let b1 = stop(b1);
    a1.account.mls_test_close_session(b1_id).await.unwrap();
    (a1, b1, net, conv)
}

#[tokio::test]
async fn contact_that_deleted_me_is_not_dialed_for_a_handle() {
    let (a1, _b1, _net, _conv) = deleted_by_a_contact_that_left().await;
    let to_b1 = derive_device(Secret32::from([B1; 32])).unwrap().transport_public_key();
    let network = a1.slot.network().unwrap();
    let before = network.account_dials_for_test(to_b1);
    for _ in 0..120 {
        step(&[&a1], 30_000).await;
    }
    assert_eq!(network.account_dials_for_test(to_b1) - before, 0);
    assert_eq!(push_state(&a1).await.deliveries.len(), 1);
}

/// A1 does not look for B1, but still has the handle for it.
#[tokio::test]
async fn contact_that_deleted_me_and_adds_me_again_gets_the_handle() {
    let (a1, b1, net, conv) = deleted_by_a_contact_that_left().await;
    let b1 = start_as(B, b1, net).await;
    link(&a1, &b1).await;
    let a1_id = installation(&a1).await;
    assert_eq!(peer_handle(&b1, conv, a1_id).await.flatten(), None);
    befriend(&b1, &a1).await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
}

/// B1 deleted A. The phone A1 hands its handle for B1 to its mailbox A2, `with_text` a text too, and goes
/// off. B1 is connected to A2 for 3 hours and refuses what A2 brings.
async fn mailbox_of_a_contact_that_deleted_me(
    with_text: bool,
) -> (Fixture, Fixture, Arc<Backend>, ConversationId) {
    let (a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let [a1, a2] = <[Fixture; 2]>::try_from(a).ok().unwrap();
    let _proxy = proxy(&net);
    let all = [&a1, &a2, &b1];
    b1.account.delete_contact(a1.peer).await.unwrap();
    let mut text = None;
    if with_text {
        a1.account.message_test_hold_scheduler(true).await.unwrap();
        text = Some(send(&a1, &b1, 1, "to a contact that deleted me").await.key);
    }
    android(&a1, "token-a1").await;
    settle!(all, push_state(&a1).await.deliveries.iter().any(|d| d.attempts >= 1));
    a2.account.set_mailbox(true).await.unwrap();
    let fixture = a1.account.storage_test_fixture();
    fixture.mailbox_mark(installation(&a2).await, true, NOW * 1000).await.unwrap();
    a1.account.mailbox_background().await.unwrap();
    settle!(
        all,
        mailbox(&a2).await.handoff_rows.len() == 1 + usize::from(with_text)
            && match text {
                Some(text) => message(&a2, text).await.is_some(),
                None => true,
            }
    );
    drop(stop(a1));
    for _ in 0..360 {
        step(&[&a2, &b1], 30_000).await;
    }
    (a2, b1, net, conv)
}

/// The tries of what A2 has while the clocks of `on` move by 2 hours, the most tried last.
async fn tries_in_2_hours(a2: &Fixture, on: &[&Fixture]) -> Vec<u64> {
    let tries = async || {
        let rows = mailbox(a2).await.handoff_rows;
        rows.iter().map(|r| r.attempts).collect::<Vec<_>>()
    };
    let before = tries().await;
    for _ in 0..240 {
        step(on, 30_000).await;
    }
    let mut more: Vec<_> = tries().await.iter().zip(before).map(|(now, old)| now - old).collect();
    more.sort_unstable();
    more
}

/// B1 goes off, and `f` sees it gone.
async fn goes_off(b1: Fixture, f: &Fixture) -> tempfile::TempDir {
    let id = installation(&b1).await;
    let dir = stop(b1);
    f.account.mls_test_close_session(id).await.unwrap();
    dir
}

/// B1 gets the handle at once when it has added A again, whether it was away or not.
#[tokio::test]
async fn mailbox_seldom_tries_a_contact_that_deleted_me_for_a_handle() {
    for away in [true, false] {
        let (a2, mut b1, net, conv) = mailbox_of_a_contact_that_deleted_me(false).await;
        let handle = tries_in_2_hours(&a2, &[&a2, &b1]).await;
        assert!((1..=3).contains(&handle[0]), "{handle:?} tries, connected");
        if away {
            let dir = goes_off(b1, &a2).await;
            let to_b1 = derive_device(Secret32::from([B1; 32])).unwrap().transport_public_key();
            let network = a2.slot.network().unwrap();
            let before = network.account_dials_for_test(to_b1);
            let handle = tries_in_2_hours(&a2, &[&a2]).await;
            assert!((1..=3).contains(&handle[0]), "{handle:?} tries, away");
            let dials = network.account_dials_for_test(to_b1) - before;
            assert!(dials <= 3, "{dials} dials");
            b1 = start_as(B, dir, net).await;
            link(&a2, &b1).await;
        }
        befriend(&b1, &a2).await;
        let a1_id = derive_device(Secret32::from([A1; 32])).unwrap().installation_id();
        let mut rounds = 0;
        while peer_handle(&b1, conv, a1_id).await.flatten().is_none() {
            rounds += 1;
            assert!(rounds <= 60, "no handle a minute after B1 added A again, away: {away}");
            step(&[&a2, &b1], 1_000).await;
        }
    }
}

#[tokio::test]
async fn mailbox_keeps_trying_a_contact_that_deleted_me_for_a_text() {
    let (a2, b1, _net, _conv) = mailbox_of_a_contact_that_deleted_me(true).await;
    let tries = tries_in_2_hours(&a2, &[&a2, &b1]).await;
    assert!(tries[0] <= 3 && tries[1] > 100, "{tries:?} tries, connected");
    let _b1 = goes_off(b1, &a2).await;
    let tries = tries_in_2_hours(&a2, &[&a2]).await;
    assert!(tries[0] <= 3 && tries[1] > 100, "{tries:?} tries, away");
}

/// B1 did not get what A1 said in a group that is lost: its handle, or that push is off. The group that
/// A1 makes when it joins again finds none tells B1.
#[tokio::test]
async fn group_made_after_a_rejoin_tells_what_the_lost_one_did_not() {
    for off in [false, true] {
        let (a1, b1, net, conv) = setup(&[B1]).await;
        let all = [&a1, &b1];
        grouped(&a1, &b1, conv).await;
        let _proxy = proxy(&net);
        let a1_id = installation(&a1).await;
        let has_handle = async || peer_handle(&b1, conv, a1_id).await.flatten().is_some();
        if off {
            android(&a1, "token-a1").await;
            settle!(all, has_handle().await && push_state(&a1).await.deliveries.is_empty());
        }
        groups_apart(&a1, &b1, &all, conv, None, a1.peer).await;
        if off {
            a1.account.push_set_enabled(false).await.unwrap();
        } else {
            android(&a1, "token-a1").await;
        }
        settle!(all, push_state(&a1).await.deliveries.iter().any(|d| d.attempts >= 1));
        assert_eq!(has_handle().await, off);

        let store = b1.account.storage_test_fixture().messages().await.unwrap();
        store.mls_drop_group(conv).await.unwrap();
        for f in all {
            f.account.mls_test_hold_delivery(false).await.unwrap();
        }
        assert!(a1.account.mls_test_rejoin(b1.peer).await.unwrap());
        settle!(all, agreed(&a1, &b1, conv).await);
        settle!(all, has_handle().await != off);
    }
}

/// B1 has asked for the first-Commit hash of A1's group when A1 leaves that group and makes another.
/// B1 joins the new one with the hash of the new one.
#[tokio::test]
async fn a_hash_learned_for_a_lost_group_is_not_used_for_the_next_one() {
    let (a1, b1, _net, conv) = setup(&[B1]).await;
    let all = [&a1, &b1];
    grouped(&a1, &b1, conv).await;
    let a1_id = installation(&a1).await;
    groups_apart(&a1, &b1, &all, conv, None, a1.peer).await;
    b1.account.storage_test_fixture().messages().await.unwrap().mls_drop_group(conv).await.unwrap();
    let asked = async || {
        let sent = b1.account.mls_test_sent_frames_to(a1_id).await.unwrap();
        sent.iter().filter(|label| *label == "group_query").count()
    };
    let before = asked().await;
    for f in all {
        f.account.mls_test_hold_delivery(false).await.unwrap();
    }
    // No clock moves meanwhile, so the Welcome does not come a second time.
    while asked().await == before {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(a1.account.mls_test_rejoin(b1.peer).await.unwrap());
    settle!(all, agreed(&a1, &b1, conv).await);
}

/// B1 has A1's handle from a group they had. A1 turns push off while each of them has a group of its
/// own, and A1's is the one that is lost. B1 still learns that it must not push to A1 any more.
#[tokio::test]
async fn push_turned_off_in_a_lost_group_is_told_after_the_join() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let _proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    android(&a1, "token-a1").await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
    groups_apart(&a1, &b1, &[&a1, &b1], conv, None, b1.peer).await;
    a1.account.push_set_enabled(false).await.unwrap();
    settle!([&a1, &b1], push_state(&a1).await.deliveries.iter().any(|d| d.attempts >= 1));
    assert!(peer_handle(&b1, conv, a1_id).await.flatten().is_some());

    for f in [&a1, &b1] {
        f.account.mls_test_hold_delivery(false).await.unwrap();
    }
    settle!([&a1, &b1], agreed(&a1, &b1, conv).await);
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await == Some(None)
            && push_state(&a1).await.deliveries.is_empty()
    );
}

/// B1 leaves its own group for one that A1 made for both devices of A. B1's handle, which it sealed in
/// its own group, reaches both of them.
#[tokio::test]
async fn both_devices_of_a_contact_get_the_handle_after_the_join() {
    let (a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let [a1, a2] = <[Fixture; 2]>::try_from(a).ok().unwrap();
    let _proxy = proxy(&net);
    let b1_id = installation(&b1).await;
    let all = [&a1, &a2, &b1];
    // Each has to get it from B1: they do not read each other's log.
    for f in [&a1, &a2] {
        f.account.mailbox_test_halt_after(0).await.unwrap();
    }
    groups_apart(&a1, &b1, &all, conv, Some(&a2), a1.peer).await;
    android(&b1, "token-b1").await;
    settle!(all, {
        let sent = push_state(&b1).await.deliveries;
        sent.len() == 2 && sent.iter().all(|d| d.attempts >= 1)
    });
    for f in [&a1, &a2] {
        assert_eq!(peer_handle(f, conv, b1_id).await, None);
    }

    for f in all {
        f.account.mls_test_hold_delivery(false).await.unwrap();
    }
    settle!(
        all,
        peer_handle(&a1, conv, b1_id).await.flatten().is_some()
            && peer_handle(&a2, conv, b1_id).await.flatten().is_some()
            && push_state(&b1).await.deliveries.is_empty()
    );
}

/// Spec 5.2: an Android device's own-device handle rides its `Announce`, and my other device
/// keeps it; an M6 `Announce` (three fields) still decodes.
#[tokio::test]
async fn own_handle_rides_announce_and_m6_announce_still_decodes() {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    android(&a1, "token-a1").await;
    settle!([&a1, &a2, &b1], {
        let own = push_state(&a1).await.own_handle;
        own.is_some() && push_state(&a2).await.own == vec![(a1_id, own.unwrap())]
    });
    let mine = push_state(&a1).await;
    // One conversation and the own-device handle.
    assert_eq!(proxy.handle_requests().len(), 2);
    assert_eq!(asked_for(&proxy, &mine.own_tag), 1);
    let plain = proxy.open(mine.own_handle.as_ref().unwrap());
    assert_eq!(plain.tag, mine.own_tag);
    assert_ne!(mine.own_tag, mine.tags[0].tag);
    // A device without a handle announces none: A1 keeps nothing for A2.
    assert!(mine.own.is_empty());

    // M6 sends `[1, 4, mailbox]`; M7 `[1, 4, mailbox, handle or null]`; M8 adds `qualified`,
    // only when it is true (an M7 device refuses five fields).
    let m6 = [0x83, 0x01, 0x04, 0xf5];
    assert!(
        MailboxFrame::decode(&m6).unwrap()
            == MailboxFrame::Announce {
                mailbox: true,
                handle: None,
                qualified: false,
            }
    );
    let with = MailboxFrame::Announce {
        mailbox: false,
        handle: Some(vec![7; 40]),
        qualified: false,
    };
    assert!(MailboxFrame::decode(&with.inner()).unwrap() == with);
    let without = MailboxFrame::Announce {
        mailbox: true,
        handle: None,
        qualified: false,
    };
    assert_eq!(*without.inner(), [0x84, 0x01, 0x04, 0xf5, 0xf6]);
    assert!(MailboxFrame::decode(&without.inner()).unwrap() == without);
    for bad in [
        &[0x84, 0x01, 0x04, 0xf5, 0x40][..],
        &[0x85, 0x01, 0x04, 0xf5, 0xf6, 0xf6][..],
        &[0x82, 0x01, 0x04][..],
    ] {
        assert!(MailboxFrame::decode(bad).is_err());
    }

    // Push off: my other device forgets the own-device handle.
    a1.account.push_set_enabled(false).await.unwrap();
    settle!(
        [&a1, &a2, &b1],
        push_state(&a2).await.own.is_empty()
    );
}

/// e2e m7 run 2: an own-device `Announce` my other device could not take (it answered `Busy`)
/// was never sent again over that session, so that device never learned the own-device handle
/// (and never sent the read clear push). It is sent again until that device takes it.
#[tokio::test]
async fn own_handle_reaches_my_device_that_was_busy_when_announced() {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let _proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    let before = a1.account.mailbox_test_announces().await.unwrap().len();
    // A2 answers every own-device request `Busy` while A1 announces its new handle.
    a2.account.mailbox_test_hold(true).await.unwrap();
    android(&a1, "token-a1").await;
    settle!([&a1, &b1], {
        push_state(&a1).await.own_handle.is_some()
            && a1.account.mailbox_test_announces().await.unwrap().len() > before
    });
    // The Busy answer is back before A2 takes requests again.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(push_state(&a2).await.own.is_empty());
    a2.account.mailbox_test_hold(false).await.unwrap();
    let own = push_state(&a1).await.own_handle.unwrap();
    settle!(
        [&a1, &a2, &b1],
        push_state(&a2).await.own == vec![(a1_id, own.clone())]
    );
    // Taken: not sent again while nothing changes.
    let told = a1.account.mailbox_test_announces().await.unwrap().len();
    for _ in 0..10 {
        for d in [&a1, &a2, &b1] {
            d.clock.advance_monotonic_ms(10_000);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        a1.account.mailbox_test_announces().await.unwrap().len(),
        told
    );
}

/// An own device that keeps answering `Busy` (an M6 device cannot decode the four-field
/// `Announce`) is told again with gaps doubling from 5 s, never more often than every 5 minutes
/// once at the cap, and still told (the cap does not stop it).
#[tokio::test]
async fn announce_to_a_busy_device_backs_off_to_a_cap() {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let _proxy = proxy(&net);
    let a2_id = installation(&a2).await;
    a2.account.mailbox_test_hold(true).await.unwrap();
    android(&a1, "token-a1").await;
    settle!([&a1, &b1], push_state(&a1).await.own_handle.is_some());
    async fn sent(a1: &Fixture, to: chat_core::account::InstallationId) -> usize {
        let all = a1.account.mailbox_test_announces().await.unwrap();
        all.iter().filter(|(i, ..)| *i == to).count()
    }
    // Scheduler time in 5 s steps, each step long enough for the Busy answer to come back.
    async fn run(a1: &Fixture, seconds: u64) {
        for _ in 0..seconds / 5 {
            a1.clock.advance_monotonic_ms(5_000);
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
    let start = sent(&a1, a2_id).await;
    // 0–1,200 s: retries at about 5, 15, 35, 75, 155, 315, 615, 915 s (5 s every time would
    // be 240).
    run(&a1, 1_200).await;
    let first = sent(&a1, a2_id).await - start;
    assert!((5..=12).contains(&first), "first 1,200 s: {first} Announces");
    // At the cap: one per 300 s, still going.
    let capped = sent(&a1, a2_id).await;
    run(&a1, 1_500).await;
    let later = sent(&a1, a2_id).await - capped;
    assert!((4..=6).contains(&later), "next 1,500 s: {later} Announces");
    // It takes it once it answers again; then nothing more is sent.
    a2.account.mailbox_test_hold(false).await.unwrap();
    run(&a1, 300).await;
    let own = push_state(&a1).await.own_handle.unwrap();
    settle!(
        [&a1, &a2, &b1],
        push_state(&a2).await.own.iter().any(|(_, h)| *h == own)
    );
    let taken = sent(&a1, a2_id).await;
    run(&a1, 1_200).await;
    assert_eq!(sent(&a1, a2_id).await, taken);
}

/// Spec 5.2: what a device announced goes once it is revoked (M3) or no longer listed.
#[tokio::test]
async fn revoked_device_handles_are_dropped() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let _proxy = proxy(&net);
    let (a1_id, b1_id) = (installation(&a1).await, installation(&b1).await);
    android(&a1, "token-a1").await;
    android(&b1, "token-b1").await;
    settle!(
        [&a1, &a2, &b1],
        push_state(&a2).await.own.iter().any(|(i, _)| *i == a1_id)
            && peer_handle(&a1, conv, b1_id).await.flatten().is_some()
            && peer_handle(&a2, conv, b1_id).await.flatten().is_some()
    );

    // B's record no longer lists B1, and A1 takes it.
    let newer = record(B, &[B2], 1);
    publish(&net, B, &newer);
    if a1.account.refresh_record(b1.peer).await.is_err() {
        a1.account
            .confirm_remote_record(b1.peer, chat_core::account::record_hash(&newer))
            .await
            .unwrap();
    }
    settle!(
        [&a1, &a2],
        peer_handle(&a1, conv, b1_id).await.is_none()
    );

    // A2 revokes A1: the own-device handle A1 announced goes.
    a2.account.revoke_device(a1_id).await.unwrap();
    settle!([&a2], push_state(&a2).await.own.is_empty());
}

/// M9 spec 16: only a Commit that adds a device makes the others seal their handles again.
#[tokio::test]
async fn nothing_is_sealed_again_when_nobody_was_added() {
    let (a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let [a1, a2] = <[Fixture; 2]>::try_from(a).ok().unwrap();
    let _proxy = proxy(&net);
    let (a1_id, a2_id, b1_id) = (
        installation(&a1).await,
        installation(&a2).await,
        installation(&b1).await,
    );
    for (f, token) in [(&a1, "token-a1"), (&a2, "token-a2"), (&b1, "token-b1")] {
        android(f, token).await;
    }
    settle!(
        [&a1, &a2, &b1],
        peer_handle(&a1, conv, b1_id).await.flatten().is_some()
            && peer_handle(&a2, conv, b1_id).await.flatten().is_some()
            && peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && peer_handle(&b1, conv, a2_id).await.flatten().is_some()
    );
    quiet(&[&a1, &a2, &b1]).await;
    // A1's log keeps what A2 has not fetched, so A2 goes off.
    let _a2 = stop(a2);
    for f in [&a1, &b1] {
        f.account.mls_test_close_session(a2_id).await.unwrap();
    }
    let log = async |f: &Fixture| {
        let log = f.account.storage_test_fixture().mailbox_state().await.unwrap().entries;
        let from = |id| log.iter().filter(|row| row.sender_install == id).count();
        (from(a1_id), from(b1_id))
    };
    let before = log(&a1).await;
    // A key update, and then a Commit that removes A2.
    let store = async |f: &Fixture| f.account.storage_test_fixture().messages().await.unwrap();
    let update = store(&b1).await.mls_update(conv, a1.peer, NOW * 1000).await;
    let epoch = update.unwrap().expect("an own Commit");
    settle!(
        [&a1, &b1],
        state(&a1, conv).await.group_epoch == Some(epoch)
            && !state(&b1, conv).await.own_commit_unacked.unwrap()
    );
    let removed = store(&b1).await;
    let removed = removed.mls_commit(conv, a1.peer, vec![], vec![a2_id], NOW * 1000).await;
    let epoch = removed.unwrap().expect("an own Commit");
    settle!(
        [&a1, &b1],
        state(&a1, conv).await.group_epoch == Some(epoch)
    );
    // The two Commits, and nothing from A1.
    assert_eq!(log(&a1).await, (before.0, before.1 + 2));
    for f in [&a1, &b1] {
        assert!(push_state(f).await.deliveries.is_empty());
    }
}

/// Spec 3: a background renewal starts the core, configures push and asks for what is due at
/// once; the configuration counts although the actor has not polled since.
#[tokio::test]
async fn renew_due_right_after_configure_issues() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    // Without an address the token is stored but nothing is asked.
    a1.account
        .push_set_token(Platform::Fcm, "token-a1".into())
        .await
        .unwrap();
    // The actor's own check would issue it first and leave nothing to count.
    a1.account.message_test_hold_tick(true).await.unwrap();
    a1.account.push_configure(config(Some(Platform::Fcm))).unwrap();
    let summary = a1.account.push_renew_due(NOW * 1000).await.unwrap();
    a1.account.message_test_hold_tick(false).await.unwrap();
    assert_eq!(
        summary,
        RenewSummary {
            issued: 1,
            announced: 1,
            withdrawn: 0
        }
    );
    assert_eq!(proxy.handle_requests().len(), 1);
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
    );
}

async fn network_state(f: &Fixture) -> NetworkState {
    match f.slot.network().unwrap().execute(NetworkOp::Info).await.unwrap() {
        NetworkReply::Info(info) => info.state,
        _ => panic!("no network info"),
    }
}

/// A1's handle is issued and announced, then A1's network goes off (the app is in the
/// background): a background renewal 7 days later seals a new handle for B1, which is off.
async fn renewal_with_network_off() -> (Fixture, Fixture, Arc<Backend>, u64) {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    proxy(&net);
    let a1_id = installation(&a1).await;
    android(&a1, "token-a1").await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
    let issued = push_state(&a1).await.tags[0].issued_at_ms.unwrap();
    a1.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
    assert_eq!(network_state(&a1).await, NetworkState::Stopped);
    b1.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
    (a1, b1, net, issued + RENEW_AFTER_MS)
}

async fn until_online(f: &Fixture) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while network_state(f).await != NetworkState::Online {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the renewal started the network");
}

/// Ruling R15: the background renewal holds the network through the push lease for what it
/// sealed, and gives back only what it started: with no other start the network is off again.
#[tokio::test]
async fn background_renewal_starts_the_network_and_stops_it_again() {
    let (a1, _b1, _net, due) = renewal_with_network_off().await;
    let account = a1.account.clone();
    let task = tokio::spawn(async move {
        account
            .push_renew_background(due, Duration::from_secs(3))
            .await
    });
    until_online(&a1).await;
    let summary = task.await.unwrap().unwrap();
    assert_eq!((summary.issued, summary.announced), (1, 1));
    assert_eq!(network_state(&a1).await, NetworkState::Stopped);
}

/// Ruling R15: the app starts the network (it came to the foreground) while the background
/// renewal holds it: the renewal's end leaves it running.
#[tokio::test]
async fn background_renewal_leaves_an_app_start_running() {
    let (a1, _b1, _net, due) = renewal_with_network_off().await;
    let account = a1.account.clone();
    let task = tokio::spawn(async move {
        account
            .push_renew_background(due, Duration::from_secs(3))
            .await
    });
    until_online(&a1).await;
    assert!(!task.is_finished());
    a1.slot
        .network()
        .unwrap()
        .execute(NetworkOp::Start)
        .await
        .unwrap();
    let summary = task.await.unwrap().unwrap();
    assert_eq!((summary.issued, summary.announced), (1, 1));
    assert_eq!(network_state(&a1).await, NetworkState::Online);
}

/// Nothing sealed (nothing due yet): the network is not touched.
#[tokio::test]
async fn background_renewal_with_nothing_due_leaves_the_network_off() {
    let (a1, _b1, _net, due) = renewal_with_network_off().await;
    let summary = a1
        .account
        .push_renew_background(due - 3_600_000, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(summary, RenewSummary::default());
    assert_eq!(network_state(&a1).await, NetworkState::Stopped);
}

/// Who looks at the handles first after `push_configure`.
#[derive(Clone, Copy, Debug, PartialEq)]
enum First {
    /// The background job.
    Job,
    /// The actor's own check. Its `/handle` request is still out when the job asks.
    CheckRunning,
    /// The actor's own check, which has ended when the job asks.
    CheckDone,
}

/// Moves the clocks at the speed of real time until it is dropped. The hold of a background job runs in
/// real time and the pause between dials by these clocks, so a job only shows with both at one speed
/// whether its dial comes in time (`settle!` moves the clocks about 20 times as fast).
fn real_time(devices: &[&Fixture]) -> tokio_util::task::AbortOnDropHandle<()> {
    let clocks: Vec<_> = devices.iter().map(|d| d.clock.clone()).collect();
    tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        let mut last = tokio::time::Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let now = tokio::time::Instant::now();
            for clock in &clocks {
                clock.advance_monotonic_ms((now - last).as_millis() as u64);
            }
            last = now;
        }
    }))
}

/// A1's network is off and B1's is on. The background job runs `later` after its first handle was due, and
/// 2 s after what came first if that is `CheckDone`. B1 has the handle when the job ends, the job ends
/// as soon as it has, and the network is off again.
async fn job_gives_the_contact_the_handle(first: First, later: Duration) {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let proxy = proxy(&net);
    let a1_id = installation(&a1).await;
    a1.account
        .push_set_token(Platform::Fcm, "token-a1".into())
        .await
        .unwrap();
    a1.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
    let _time = real_time(&[&a1, &b1]);
    let still: [&Fixture; 0] = [];

    a1.account.message_test_hold_tick(first == First::Job).await.unwrap();
    proxy.hold(first == First::CheckRunning);
    a1.account.push_configure(config(Some(Platform::Fcm))).unwrap();
    match first {
        First::Job => {}
        First::CheckRunning => settle!(still, proxy.handle_requests().len() == 1),
        First::CheckDone => {
            settle!(still, !push_state(&a1).await.deliveries.is_empty());
            a1.clock.advance_monotonic_ms(later.as_millis() as u64);
            // A1 looks after its queue meanwhile, with the network off.
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    let account = a1.account.clone();
    let now = NOW * 1000 + 1 + later.as_millis() as u64;
    let job = tokio::spawn(async move {
        let begun = tokio::time::Instant::now();
        let done = account.push_renew_background(now, Duration::from_secs(30)).await;
        done.map(|_| begun.elapsed())
    });
    match first {
        First::Job => settle!(still, proxy.handle_requests().len() == 1),
        // The job's command is with the actor before the check ends.
        First::CheckRunning => tokio::time::sleep(Duration::from_millis(300)).await,
        First::CheckDone => {}
    }
    proxy.hold(false);
    a1.account.message_test_hold_tick(false).await.unwrap();

    let took = job.await.unwrap().unwrap();
    assert!(peer_handle(&b1, conv, a1_id).await.flatten().is_some(), "not sent in {took:?}");
    assert!(push_state(&a1).await.deliveries.is_empty());
    // It may hold the network for 10 s.
    assert!(took < Duration::from_secs(9), "held on for {took:?}");
    assert_eq!(network_state(&a1).await, NetworkState::Stopped);
    assert_eq!(proxy.handle_requests().len(), 1);
}

/// The handle leaves the phone in the background job, whoever sealed it.
#[tokio::test]
async fn background_job_sends_the_handle_it_issued() {
    job_gives_the_contact_the_handle(First::Job, Duration::ZERO).await;
}
#[tokio::test]
async fn background_job_sends_the_handle_of_a_running_check() {
    job_gives_the_contact_the_handle(First::CheckRunning, Duration::ZERO).await;
}
#[tokio::test]
async fn background_job_sends_the_handle_of_a_check_before_it() {
    job_gives_the_contact_the_handle(First::CheckDone, Duration::ZERO).await;
}
/// So does one that was issued with the network off the day before, as after a new token.
#[tokio::test]
async fn background_job_sends_the_handle_of_the_day_before() {
    job_gives_the_contact_the_handle(First::CheckDone, Duration::from_secs(86_400)).await;
}

/// B1 is off for days. The jobs of the first two days hold the network for its handle, the later ones do not.
#[tokio::test]
async fn a_contact_that_stays_off_does_not_cost_the_network_every_day() {
    let (a1, _b1, _net, due) = renewal_with_network_off().await;
    for (hours, held) in [(0, true), (24, true), (47, true), (48, false), (72, false)] {
        let account = a1.account.clone();
        let job = tokio::spawn(async move {
            account
                .push_renew_background(due + hours * 3_600_000, Duration::from_secs(3))
                .await
        });
        if held {
            until_online(&a1).await;
        }
        let begun = tokio::time::Instant::now();
        job.await.unwrap().unwrap();
        assert!(held || begun.elapsed() < Duration::from_secs(2), "{hours} h: held");
        assert_eq!(network_state(&a1).await, NetworkState::Stopped, "{hours} h");
        assert_eq!(push_state(&a1).await.deliveries.len(), 1, "{hours} h");
    }
}

#[tokio::test]
async fn windows_and_disabled_devices_never_call_proxy() {
    let (a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let proxy = proxy(&net);
    // A1 runs on Windows: no platform.
    a1.account.push_configure(config(None)).unwrap();
    // B1 is Android with push turned off before its token comes.
    b1.account
        .push_configure(config(Some(Platform::Fcm)))
        .unwrap();
    b1.account.push_set_enabled(false).await.unwrap();
    b1.account
        .push_set_token(Platform::Fcm, "token-b1".into())
        .await
        .unwrap();
    quiet(&[&a1, &b1]).await;
    let later = NOW * 1000 + 5 * RENEW_AFTER_MS;
    assert_eq!(
        a1.account.push_renew_due(later).await.unwrap(),
        RenewSummary::default()
    );
    assert_eq!(
        b1.account.push_renew_due(later).await.unwrap(),
        RenewSummary::default()
    );
    assert!(proxy.handle_requests().is_empty());
    assert!(proxy.push_requests().is_empty());
    let (a, b) = (
        a1.account.push_status().await.unwrap(),
        b1.account.push_status().await.unwrap(),
    );
    assert_eq!((a.platform, a.handles), (None, 0));
    assert_eq!((b.enabled, b.handles), (false, 0));
    assert_eq!(push_state(&b1).await.token, None);
    assert!(peer_rows(&a1).await.is_empty() && peer_rows(&b1).await.is_empty());
}

#[cfg(feature = "push-http")]
#[test]
fn release_proxy_url_must_be_https() {
    use chat_core::push::{HttpPushProxy, Url, check_proxy_url};
    let new = |url: &str| HttpPushProxy::new(Url::parse(url).unwrap()).map(|_| ());
    assert!(new("https://push.example").is_ok());
    assert!(new("https://push.example/base").is_ok());
    assert_eq!(
        new("ftp://push.example").unwrap_err().code,
        ErrorCode::InvalidConfig
    );
    // Only a debug build may use a local plain-HTTP proxy.
    assert_eq!(new("http://127.0.0.1:1").is_ok(), cfg!(debug_assertions));
    assert_eq!(
        check_proxy_url("http://127.0.0.1:1").is_ok(),
        cfg!(debug_assertions)
    );
    assert!(check_proxy_url("https://push.example").is_ok());
    assert_eq!(
        check_proxy_url("push.example").unwrap_err().code,
        ErrorCode::InvalidConfig
    );
}

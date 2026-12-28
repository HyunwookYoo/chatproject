#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Contact deletion (spec 13). Deleting cancels this device's unsent texts to the account and
//! drops the contact in one commit that also records it as removed. A removed account is not
//! added back by an invite issued before the removal, nor by this account's other device's
//! Welcome; adding it by hand, or an invite made after, does. History and the group stay.
include!("support/mls_messaging.rs");

use chat_core::storage_fixture::IntroResult;

/// A third account and its device.
const C: u8 = 3;
const C1: u8 = 15;

/// A1 and B1, neither a contact of the other, with a session A1 dialed.
async fn strangers() -> (Fixture, Fixture, Arc<Backend>) {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    (a1, b1, net)
}

/// Sends the introduction `invite` makes from `from` by hand and returns its result.
async fn intro(from: &Fixture, invite: &str, name: Option<&str>) -> Option<IntroResult> {
    match from
        .account
        .intro_test_send(invite.into(), name.map(Into::into))
        .await
        .unwrap()
    {
        MlsReply::Introduced(result) => Some(result),
        _ => None,
    }
}

async fn peers(f: &Fixture) -> Vec<PeerId> {
    f.account
        .contacts()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.peer_id)
        .collect()
}

async fn introducing(f: &Fixture, peer: PeerId) -> bool {
    f.account
        .contacts()
        .await
        .unwrap()
        .iter()
        .any(|c| c.peer_id == peer && c.introducing)
}

/// The conversation `f` lists with `peer`, if any (listing creates none).
async fn listed(f: &Fixture, peer: PeerId) -> Option<ConversationId> {
    f.account
        .messages()
        .list_conversations(None, 50)
        .await
        .unwrap()
        .items
        .iter()
        .find(|c| c.peer == Some(peer))
        .map(|c| c.id)
}

/// The bodies `f` holds in its conversation with `peer`.
async fn bodies(f: &Fixture, peer: PeerId) -> Vec<String> {
    match listed(f, peer).await {
        Some(conv) => page(f, conv).await.into_iter().map(|m| m.body).collect(),
        None => vec![],
    }
}

async fn idle(devices: &[&Fixture], rounds: usize) {
    for _ in 0..rounds {
        for d in devices {
            d.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// `a` adds `b`'s invite, and `b` has `a` once the introduction is answered.
async fn befriended(a: &Fixture, b: &Fixture) {
    befriend(a, b).await;
    settle!([a, b], !introducing(a, b.peer).await);
    assert!(peers(b).await.contains(&a.peer));
}

async fn offline(f: &Fixture) {
    f.slot
        .network()
        .unwrap()
        .execute(NetworkOp::Stop)
        .await
        .unwrap();
}

/// `f`'s network starts again, and each side may dial the other.
async fn back_online(f: &Fixture, others: &[&Fixture]) {
    online(f).await;
    for o in others {
        link(f, o).await;
    }
}

/// Spec 13.2, 13.3: deleting drops the contact, and again is a no-op. The removal is account
/// state: after a restart the old invite's introduction is `Unknown`, adds nothing, announces
/// nothing.
#[tokio::test]
async fn delete_removes_contact_and_refuses_old_invite_after_reopen() {
    let (a1, b1, net) = strangers().await;
    let x = b1.account.create_invite(None).await.unwrap();
    assert_eq!(intro(&a1, &x, Some("에이")).await, Some(IntroResult::Added));
    assert_eq!(b1.introduced().len(), 1);

    b1.account.delete_contact(a1.peer).await.unwrap();
    assert!(peers(&b1).await.is_empty());
    b1.account.delete_contact(a1.peer).await.unwrap();

    let b1 = start_as(B, stop(b1), net.clone()).await;
    link(&a1, &b1).await;
    b1.account.connect_account(a1.peer).await.unwrap();
    // B's dial can finish before A installs it. A's original outbound session
    // may still look ready, so wait for the inbound session from the reopened B.
    let b = installation(&b1).await;
    settle!(
        [&a1, &b1],
        a1.account.mls_test_sessions().await.unwrap().1.contains(&(b, false))
    );
    assert_eq!(intro(&a1, &x, None).await, Some(IntroResult::Unknown));
    assert!(peers(&b1).await.is_empty());
    // The restarted core announced nothing more.
    assert!(b1.introduced().is_empty());
}

/// Spec 13.3: an invite made after the removal adds the account again (and removes it from the
/// list), so the older invite is then `Known`.
#[tokio::test]
async fn invite_made_after_delete_adds_again() {
    let (a1, b1, _net) = strangers().await;
    let x = b1.account.create_invite(None).await.unwrap();
    assert_eq!(intro(&a1, &x, None).await, Some(IntroResult::Added));
    b1.account.delete_contact(a1.peer).await.unwrap();

    b1.clock.set_unix_seconds(NOW + 1);
    let y = b1.account.create_invite(None).await.unwrap();
    assert_eq!(intro(&a1, &y, None).await, Some(IntroResult::Added));
    assert_eq!(b1.introduced().len(), 2);
    assert_eq!(peers(&b1).await, vec![a1.peer]);
    assert_eq!(intro(&a1, &x, None).await, Some(IntroResult::Known));
}

/// Spec 13.3, 13.4: while removed, A's text is refused (`ContactRequired`) and not stored. B adding
/// A by hand clears the removal; B's introduction is `Known` on A, which lets the held text go with
/// no retry. The group B kept carries on: B asks for no new one.
#[tokio::test]
async fn manual_readd_clears_guard_and_reuses_group() {
    let (a1, b1, _net) = strangers().await;
    let x = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(x.clone(), "비".into(), None)
        .await
        .unwrap();
    let one = send(&a1, &b1, 1, "1").await;
    settle!(
        [&a1, &b1],
        delivery(&a1, one.key).await == DeliveryState::Delivered
    );
    b1.account.delete_contact(a1.peer).await.unwrap();

    let two = send(&a1, &b1, 2, "2").await;
    settle!(
        [&a1, &b1],
        delivery(&a1, two.key).await == DeliveryState::Blocked
    );
    assert_eq!(
        message(&a1, two.key).await.unwrap().block,
        Some(BlockReason::ContactRequired)
    );
    assert!(!bodies(&b1, a1.peer).await.contains(&"2".to_string()));

    let n = b1.account.mls_test_sent_frames().await.unwrap().len();
    let a_invite = a1.account.create_invite(None).await.unwrap();
    b1.account
        .accept_invite(a_invite, "에이".into(), None)
        .await
        .unwrap();
    settle!(
        [&a1, &b1],
        delivery(&a1, two.key).await == DeliveryState::Delivered
    );
    let three = send(&b1, &a1, 3, "3").await;
    settle!(
        [&a1, &b1],
        delivery(&b1, three.key).await == DeliveryState::Delivered
    );
    let sent = b1.account.mls_test_sent_frames().await.unwrap();
    assert!(
        !sent[n..]
            .iter()
            .any(|l| l == "join_request" || l == "key_package_request"),
        "{:?}",
        &sent[n..]
    );
    assert_eq!(intro(&a1, &x, None).await, Some(IntroResult::Known));
}

/// Spec 13.2 step 1, 13.4: deleting cancels this device's texts to the account still waiting, and
/// only those. Received and delivered rows, the conversation, and other conversations stay; the
/// cancelled texts never reach the account.
#[tokio::test]
async fn delete_cancels_waiting_texts_keeps_history() {
    let (ra, rb, rc) = (
        record(A, &[A1], 0),
        record(B, &[B1], 0),
        record(C, &[C1], 0),
    );
    let net = backend(&[(A, ra.clone()), (B, rb.clone()), (C, rc.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let c1 = device(C, C1, &rc, &net).await;
    link(&a1, &b1).await;
    link(&b1, &c1).await;
    befriended(&a1, &b1).await;
    let hi = send(&a1, &b1, 1, "hi").await;
    settle!([&a1, &b1], message(&b1, hi.key).await.is_some());
    let d = send(&b1, &a1, 2, "d").await;
    settle!(
        [&a1, &b1],
        delivery(&b1, d.key).await == DeliveryState::Delivered
    );
    offline(&a1).await;
    let w1 = send(&b1, &a1, 3, "w1").await;
    let w2 = send(&b1, &a1, 4, "w2").await;
    befriended(&b1, &c1).await;
    offline(&c1).await;
    let c = send(&b1, &c1, 5, "c").await;
    idle(&[&b1], 5).await;
    for key in [w1.key, w2.key, c.key] {
        assert_eq!(delivery(&b1, key).await, DeliveryState::Queued);
    }

    b1.account.delete_contact(a1.peer).await.unwrap();
    let rows = page(&b1, w1.key.conversation).await;
    let state = |key: MessageKey| rows.iter().find(|m| m.key == key).unwrap().state;
    assert!(rows.iter().any(|m| m.key == hi.key && !m.outgoing));
    assert_eq!(state(d.key), DeliveryState::Delivered);
    assert_eq!(state(w1.key), DeliveryState::Cancelled);
    assert_eq!(state(w2.key), DeliveryState::Cancelled);
    assert_eq!(listed(&b1, a1.peer).await, Some(w1.key.conversation));
    assert_eq!(delivery(&b1, c.key).await, DeliveryState::Queued);

    back_online(&a1, &[&b1]).await;
    idle(&[&a1, &b1], 30).await;
    let got = bodies(&a1, b1.peer).await;
    assert!(!got.contains(&"w1".to_string()) && !got.contains(&"w2".to_string()));
}

/// Spec 13.3 (4.4a): B1 removed A while B2 still has it. B2's member sync adds B1 to the group
/// with A, but B1 refuses that Welcome and stays without A; once B1 adds A by hand, B2's resent
/// Welcome joins it and A's next text is stored on B1.
#[tokio::test]
async fn own_welcome_does_not_readd_deleted_contact_until_manual_add() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let b2 = device(B, B2, &rb, &net).await;
    for (x, y) in [(&a1, &b1), (&a1, &b2), (&b1, &b2)] {
        link(x, y).await;
    }
    b2.account.connect_account(b1.peer).await.unwrap();
    let x = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(x, "비".into(), None)
        .await
        .unwrap();
    settle!(
        [&a1, &b1, &b2],
        !introducing(&a1, b1.peer).await && peers(&b1).await == vec![a1.peer]
    );
    b1.account.delete_contact(a1.peer).await.unwrap();
    let a_invite = a1.account.create_invite(None).await.unwrap();
    b2.account
        .accept_invite(a_invite.clone(), "에이".into(), None)
        .await
        .unwrap();
    assert_eq!(peers(&b2).await, vec![a1.peer]);

    let one = send(&a1, &b1, 1, "1").await;
    settle!(
        [&a1, &b1, &b2],
        delivery(&a1, one.key).await == DeliveryState::Delivered
    );
    assert!(message(&b2, one.key).await.is_some());
    let ib1 = installation(&b1).await;
    for _ in 0..120 {
        idle(&[&a1, &b1, &b2], 1).await;
        assert!(peers(&b1).await.is_empty());
        assert_eq!(listed(&b1, a1.peer).await, None);
    }
    assert!(
        b2.account
            .mls_test_sent_frames_to(ib1)
            .await
            .unwrap()
            .iter()
            .any(|l| l == "welcome"),
        "B2 never sent B1 a Welcome"
    );

    b1.account
        .accept_invite(a_invite, "에이".into(), None)
        .await
        .unwrap();
    let conv = one.key.conversation;
    settle!(
        [&a1, &b1, &b2],
        state(&b1, conv).await.group_epoch.is_some()
    );
    let two = send(&a1, &b1, 2, "2").await;
    settle!([&a1, &b1, &b2], message(&b1, two.key).await.is_some());
}

/// Spec 13.2: the pending introduction goes with the contact; nothing is sent after.
#[tokio::test]
async fn delete_drops_pending_intro() {
    let (a1, b1, _net) = strangers().await;
    b1.account.intro_test_hold(true).await.unwrap();
    let a_invite = a1.account.create_invite(None).await.unwrap();
    b1.account
        .accept_invite(a_invite, "에이".into(), Some("비".into()))
        .await
        .unwrap();
    assert!(introducing(&b1, a1.peer).await);
    b1.account.delete_contact(a1.peer).await.unwrap();
    b1.account.intro_test_hold(false).await.unwrap();
    idle(&[&a1, &b1], 30).await;
    let sent = b1.account.mls_test_sent_frames().await.unwrap();
    assert_eq!(sent.iter().filter(|l| *l == "contact_intro").count(), 0);
    assert!(peers(&a1).await.is_empty());
}

/// Spec 13.2 step 3: a conversation waiting for a group stops waiting. Once A can be reached
/// again B starts no group with it.
#[tokio::test]
async fn delete_before_any_group_sends_no_group_frames() {
    let (a1, b1, _net) = strangers().await;
    befriended(&a1, &b1).await;
    offline(&a1).await;
    let w = send(&b1, &a1, 1, "w").await;
    idle(&[&b1], 5).await;
    assert_eq!(delivery(&b1, w.key).await, DeliveryState::Queued);
    // The conversation waits for a group (A cannot be asked now).
    assert_eq!(ensure(&b1, a1.peer).await, GroupState::WaitingForPeer);
    let ia1 = installation(&a1).await;
    b1.account.delete_contact(a1.peer).await.unwrap();
    let before = b1.account.mls_test_sent_frames_to(ia1).await.unwrap().len();

    back_online(&a1, &[&b1]).await;
    // A session is up again: a conversation still waiting would query A over it.
    a1.account.connect_account(b1.peer).await.unwrap();
    idle(&[&a1, &b1], 30).await;
    let sent = b1.account.mls_test_sent_frames_to(ia1).await.unwrap();
    assert!(
        !sent[before..].iter().any(|l| l == "group_query"
            || l == "key_package_request"
            || l == "welcome"
            || l.starts_with("commit:")),
        "{:?}",
        &sent[before..]
    );
    assert_eq!(listed(&a1, b1.peer).await, None);
}

/// Spec 13.2 step 3: B1 asked A1 for the conversation's group, and the answers are still on
/// their way when B1 deletes A (B1 holds them until the delete is done). They find no setup to continue: B1 makes no group with A and
/// sends it no group frames.
#[tokio::test]
async fn delete_while_group_setup_is_out_makes_no_group() {
    let (a1, b1, _net) = strangers().await;
    befriended(&a1, &b1).await;
    let conv = conversation(&b1, &a1).await;
    let ia1 = installation(&a1).await;
    b1.account.mls_test_hold_answers(true).await.unwrap();
    assert_eq!(ensure(&b1, a1.peer).await, GroupState::WaitingForPeer);
    b1.account.delete_contact(a1.peer).await.unwrap();
    let before = b1.account.mls_test_sent_frames_to(ia1).await.unwrap().len();
    b1.account.mls_test_hold_answers(false).await.unwrap();
    idle(&[&a1, &b1], 30).await;
    assert_eq!(state(&b1, conv).await.group_epoch, None);
    let sent = b1.account.mls_test_sent_frames_to(ia1).await.unwrap();
    assert!(
        !sent[before..].iter().any(|l| l == "group_query"
            || l == "key_package_request"
            || l == "welcome"
            || l.starts_with("commit:")),
        "{:?}",
        &sent[before..]
    );
}

/// Spec 13.2: the cancel and the commit are two steps. A failed commit leaves the contact with
/// its text cancelled; deleting again ends the same, across restarts.
#[tokio::test]
async fn failed_delete_commit_retries_to_the_same_end() {
    let (a1, b1, net) = strangers().await;
    befriended(&a1, &b1).await;
    offline(&a1).await;
    let w = send(&b1, &a1, 1, "w").await;
    assert_eq!(delivery(&b1, w.key).await, DeliveryState::Queued);

    b1.account
        .storage_test_fixture()
        .fault(chat_core::storage_fixture::CommitFault::BeforeCommit)
        .await;
    assert!(b1.account.delete_contact(a1.peer).await.is_err());

    let b1 = start_as(B, stop(b1), net.clone()).await;
    assert_eq!(peers(&b1).await, vec![a1.peer]);
    assert_eq!(delivery(&b1, w.key).await, DeliveryState::Cancelled);
    b1.account.delete_contact(a1.peer).await.unwrap();
    assert!(peers(&b1).await.is_empty());

    let b1 = start_as(B, stop(b1), net.clone()).await;
    assert!(peers(&b1).await.is_empty());
}

/// The accounts whose records `f` keeps in its account state.
async fn records(f: &Fixture) -> Vec<PeerId> {
    f.view().await.remote_records.iter().map(|r| r.peer).collect()
}

/// Deleting a contact with no conversation group drops its record from this device's state, and
/// it stays out after a restart.
#[tokio::test]
async fn delete_drops_record_without_a_group() {
    let (a1, b1, net) = strangers().await;
    let x = b1.account.create_invite(None).await.unwrap();
    assert_eq!(intro(&a1, &x, None).await, Some(IntroResult::Added));
    assert_eq!(records(&b1).await, vec![a1.peer]);

    b1.account.delete_contact(a1.peer).await.unwrap();
    assert!(records(&b1).await.is_empty(), "kept a deleted contact's record");
    let b1 = start_as(B, stop(b1), net.clone()).await;
    assert!(records(&b1).await.is_empty(), "kept a deleted contact's record after a restart");
}

/// Spec 13.4: the group stays after a delete and its members are still synced, so the deleted
/// account's record stays too, across a restart.
#[tokio::test]
async fn delete_keeps_record_of_a_conversation_with_a_group() {
    let (a1, b1, net) = strangers().await;
    befriended(&a1, &b1).await;
    let one = send(&a1, &b1, 1, "1").await;
    settle!(
        [&a1, &b1],
        delivery(&a1, one.key).await == DeliveryState::Delivered
    );
    b1.account.delete_contact(a1.peer).await.unwrap();
    assert_eq!(records(&b1).await, vec![a1.peer]);
    let b1 = start_as(B, stop(b1), net.clone()).await;
    assert_eq!(records(&b1).await, vec![a1.peer]);
}

/// Spec 13.4: B1 made the group a moment before the delete, and A1 has not taken its Welcome
/// (it is still queued). The delete drops the group: B1 sends A1 no Welcome or other group frame
/// after it, A1 asks B1 nothing about it, and A's record goes as for a contact without a group.
#[tokio::test]
async fn delete_drops_a_group_the_contact_never_joined() {
    let (a1, b1, _net) = strangers().await;
    befriended(&a1, &b1).await;
    let conv = conversation(&b1, &a1).await;
    let (ia1, ib1) = (installation(&a1).await, installation(&b1).await);
    b1.account.mls_test_hold_delivery(true).await.unwrap();
    assert_eq!(ensure(&b1, a1.peer).await, GroupState::WaitingForPeer);
    settle!([&a1, &b1], state(&b1, conv).await.group_epoch == Some(1));
    let b_before = b1.account.mls_test_sent_frames_to(ia1).await.unwrap().len();
    let a_before = a1.account.mls_test_sent_frames_to(ib1).await.unwrap().len();

    b1.account.delete_contact(a1.peer).await.unwrap();
    b1.account.mls_test_hold_delivery(false).await.unwrap();
    idle(&[&a1, &b1], 30).await;

    assert_eq!(state(&b1, conv).await.group_epoch, None);
    assert_eq!(state(&a1, conv).await.group_epoch, None);
    let sent = b1.account.mls_test_sent_frames_to(ia1).await.unwrap();
    assert!(
        !sent[b_before..].iter().any(|l| l == "welcome"
            || l == "group_query"
            || l == "key_package_request"
            || l == "join_request"
            || l.starts_with("commit:")),
        "{:?}",
        &sent[b_before..]
    );
    let asked = a1.account.mls_test_sent_frames_to(ib1).await.unwrap();
    assert!(
        !asked[a_before..].iter().any(|l| l == "group_query"),
        "{:?}",
        &asked[a_before..]
    );
    assert!(records(&b1).await.is_empty(), "kept a deleted contact's record");

    // Added back by hand, the conversation gets one new group both hold.
    let a_invite = a1.account.create_invite(None).await.unwrap();
    b1.account
        .accept_invite(a_invite, "에이".into(), None)
        .await
        .unwrap();
    let text = send(&b1, &a1, 1, "again").await;
    settle!(
        [&a1, &b1],
        delivery(&b1, text.key).await == DeliveryState::Delivered
    );
    assert!(agreed(&a1, &b1, conv).await);
    assert_eq!(state(&b1, conv).await.group_epoch, Some(1));
}

/// Spec 13.4: B1 made the group and A1 took its Welcome. The delete keeps the group and A's
/// record.
#[tokio::test]
async fn delete_keeps_a_group_the_contact_joined() {
    let (a1, b1, _net) = strangers().await;
    befriended(&a1, &b1).await;
    let conv = conversation(&b1, &a1).await;
    let ia1 = installation(&a1).await;
    assert_eq!(ensure(&b1, a1.peer).await, GroupState::WaitingForPeer);
    settle!(
        [&a1, &b1],
        agreed(&a1, &b1, conv).await && state(&b1, conv).await.deliveries.is_empty()
    );
    let sent = b1.account.mls_test_sent_frames_to(ia1).await.unwrap();
    assert!(sent.iter().any(|l| l == "welcome"), "{sent:?}");

    b1.account.delete_contact(a1.peer).await.unwrap();
    assert_eq!(state(&b1, conv).await.group_epoch, Some(1));
    assert_eq!(records(&b1).await, vec![a1.peer]);
}

/// Waits (real time, no clock moving) until `$cond`: no back-off passes meanwhile.
macro_rules! until {
    ($cond:expr) => {{
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !$cond {
            assert!(
                tokio::time::Instant::now() < deadline,
                "never: {}",
                stringify!($cond)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }};
}

async fn connected(a: &Fixture, b: &Fixture) -> bool {
    let id = installation(b).await;
    let (_, sessions) = a.account.mls_test_sessions().await.unwrap();
    sessions.iter().any(|(i, _)| *i == id)
}

/// `a` dials `b`'s device.
async fn dial(a: &Fixture, b: &Fixture) {
    let id = installation(b).await;
    a.account.mls_test_dial(b.peer, id).await.unwrap();
    until!(connected(a, b).await);
}

/// A1, B1 and B2 in one group, contacts of each other. A1 has a session with both; B1's is the
/// older one, so a text goes to B1 first.
async fn two_devices() -> (Fixture, Fixture, Fixture, ConversationId) {
    let (a1, b1, net, conv) = setup(&[B1, B2]).await;
    grouped(&a1, &b1, conv).await;
    let b2 = device(B, B2, &record(B, &[B1, B2], 0), &net).await;
    link(&a1, &b2).await;
    befriend(&b2, &a1).await;
    dial(&a1, &b2).await;
    settle!(
        [&a1, &b1, &b2],
        agreed(&a1, &b1, conv).await
            && agreed(&a1, &b2, conv).await
            && state(&a1, conv).await.deliveries.is_empty()
            && !introducing(&a1, b1.peer).await
            && !introducing(&b1, a1.peer).await
            && !introducing(&b2, a1.peer).await
    );
    (a1, b1, b2, conv)
}

/// `f`'s network stops and `other` sees it gone.
async fn gone(f: &Fixture, other: &Fixture) {
    offline(f).await;
    settle!([other], !connected(other, f).await);
}

/// B1 removed A and B2 is off. A1's text was refused by B1 and could not reach B2 three times
/// since; that took A1 a minute, and it waits. Returns it and how many frames it had cost.
async fn waiting(a1: &Fixture, b1: &Fixture, b2: &Fixture) -> (MessageKey, usize) {
    b1.account.delete_contact(a1.peer).await.unwrap();
    gone(b2, a1).await;
    let before = app_ciphertexts(a1).await.len();
    let key = send(a1, b1, 1, "1").await.key;
    until!(app_ciphertexts(a1).await.len() > before);
    for _ in 0..3 {
        let attempts = outbox(a1, key).await.attempts;
        a1.clock.advance_monotonic_ms(20_000);
        until!({
            assert!(!held(a1, key).await);
            outbox(a1, key).await.attempts > attempts
        });
    }
    assert_eq!(delivery(a1, key).await, DeliveryState::Queued);
    (key, app_ciphertexts(a1).await.len() - before)
}

async fn held(f: &Fixture, key: MessageKey) -> bool {
    let view = message(f, key).await.unwrap();
    view.state == DeliveryState::Blocked && view.block == Some(BlockReason::ContactRequired)
}

/// Spec 13.6: B1 removed A, B2 has it. A's texts are delivered by B2, at once and in their order.
/// B1 is asked to take the first one only; after that it gets the copies that go to every device.
#[tokio::test]
async fn text_goes_to_the_device_that_still_has_me() {
    let (a1, b1, b2, _conv) = two_devices().await;
    b1.account.delete_contact(a1.peer).await.unwrap();
    let before = app_ciphertexts(&a1).await.len();
    let mut keys = Vec::new();
    for n in 1..=3 {
        keys.push(send(&a1, &b1, n, &n.to_string()).await.key);
    }
    until!({
        let mut done = Vec::new();
        for key in &keys {
            assert!(!held(&a1, *key).await);
            done.push(delivery(&a1, *key).await == DeliveryState::Delivered);
        }
        assert!(done.is_sorted_by(|a, b| a >= b), "out of order: {done:?}");
        done.iter().all(|d| *d)
    });
    assert_eq!(bodies(&b2, a1.peer).await.len(), 3);
    assert!(bodies(&b1, a1.peer).await.is_empty());
    // B1, B2 and the copy for B1; then twice B2 and the copy.
    assert_eq!(app_ciphertexts(&a1).await.len() - before, 7);
}

/// Spec 13.6: both devices of B removed A. Each is asked once, then the text is held; the user's
/// retry asks each once more. That is so too when one of them has shown since that it has A.
#[tokio::test]
async fn text_no_device_takes_is_held_and_not_asked_again() {
    let (a1, b1, b2, _conv) = two_devices().await;
    for b in [&b1, &b2] {
        b.account.delete_contact(a1.peer).await.unwrap();
    }
    let before = app_ciphertexts(&a1).await.len();
    let key = send(&a1, &b1, 1, "1").await.key;
    until!(held(&a1, key).await);
    assert_eq!(app_ciphertexts(&a1).await.len() - before, 2);
    idle(&[&a1, &b1, &b2], 60).await;
    assert!(held(&a1, key).await);
    assert_eq!(app_ciphertexts(&a1).await.len() - before, 2);

    a1.account.messages().retry_send(key).await.unwrap();
    until!(held(&a1, key).await && app_ciphertexts(&a1).await.len() - before == 4);

    // Both add A back. B2 shows it with a text and goes off, and nothing tells A1 of B1.
    for b in [&b1, &b2] {
        b.account.intro_test_hold(true).await.unwrap();
        befriend(b, &a1).await;
    }
    let shown = send(&b2, &a1, 1, "back").await.key;
    until!(message(&a1, shown).await.is_some());
    gone(&b2, &a1).await;
    assert!(held(&a1, key).await);
    a1.account.messages().retry_send(key).await.unwrap();
    until!(delivery(&a1, key).await == DeliveryState::Delivered);
    assert_eq!(bodies(&b1, a1.peer).await, ["1"]);
}

/// Spec 13.6: both devices of B removed A, the text is held, and B2 goes off. A new session with
/// B1 lets the text go once more: B1 refuses again and the text is held again, as is a new one.
/// B2 did refuse, so nothing waits for it.
#[tokio::test]
async fn text_stays_held_when_a_device_that_refused_goes_off() {
    let (a1, b1, b2, _conv) = two_devices().await;
    for b in [&b1, &b2] {
        b.account.delete_contact(a1.peer).await.unwrap();
    }
    let key = send(&a1, &b1, 1, "1").await.key;
    until!(held(&a1, key).await);
    gone(&b2, &a1).await;

    let before = app_ciphertexts(&a1).await.len();
    let ib1 = installation(&b1).await;
    a1.account.mls_test_close_session(ib1).await.unwrap();
    until!(!connected(&a1, &b1).await && !connected(&b1, &a1).await);
    b1.account.connect_account(a1.peer).await.unwrap();
    until!(app_ciphertexts(&a1).await.len() == before + 1 && held(&a1, key).await);

    let new = send(&a1, &b1, 2, "2").await.key;
    until!(held(&a1, new).await);
    assert!(held(&a1, key).await);
    assert_eq!(app_ciphertexts(&a1).await.len(), before + 2, "B1 was asked for each");
}

/// Spec 13.6: both devices of B removed A and the text is held. B2 adds A back, which nothing tells
/// A1, and has no session with it. The user's retry reaches B2 too: it is dialed and takes the text.
#[tokio::test]
async fn retry_asks_a_device_without_a_session_too() {
    let (a1, b1, b2, _conv) = two_devices().await;
    for b in [&b1, &b2] {
        b.account.delete_contact(a1.peer).await.unwrap();
    }
    let key = send(&a1, &b1, 1, "1").await.key;
    until!(held(&a1, key).await);
    b2.account.intro_test_hold(true).await.unwrap();
    befriend(&b2, &a1).await;
    let ib2 = installation(&b2).await;
    a1.account.mls_test_close_session(ib2).await.unwrap();
    until!(!connected(&a1, &b2).await);

    a1.account.messages().retry_send(key).await.unwrap();
    until!(delivery(&a1, key).await == DeliveryState::Delivered);
    assert!(bodies(&b2, a1.peer).await.contains(&"1".to_string()));
}

/// Spec 13.6: B1 removed A and B2 is off. The text waits as for anyone who is off, and B1 is not
/// asked again meanwhile. It goes to B2 once that is there.
#[tokio::test]
async fn text_waits_for_the_other_device_that_is_off() {
    let (a1, b1, b2, _conv) = two_devices().await;
    let (key, asked) = waiting(&a1, &b1, &b2).await;
    assert_eq!(asked, 1);

    back_online(&b2, &[&a1]).await;
    settle!([&a1, &b1, &b2], {
        assert!(!held(&a1, key).await);
        delivery(&a1, key).await == DeliveryState::Delivered
    });
    assert_eq!(bodies(&b2, a1.peer).await, ["1"]);
    assert!(bodies(&b1, a1.peer).await.is_empty());
}

/// Spec 13.6: the text waits for B2, which is off, when B1 adds A back. It goes to B1 at once.
#[tokio::test]
async fn device_that_adds_me_back_gets_the_waiting_text() {
    let (a1, b1, b2, _conv) = two_devices().await;
    let (key, _) = waiting(&a1, &b1, &b2).await;
    befriend(&b1, &a1).await;
    until!(delivery(&a1, key).await == DeliveryState::Delivered);
    assert!(bodies(&b1, a1.peer).await.contains(&"1".to_string()));
}

/// As above, but nothing tells A1 that B1 added A back (it told another device of A). A1 asks B1
/// again five minutes after it refused.
#[tokio::test]
async fn device_that_adds_me_back_unnoticed_gets_the_waiting_text_later() {
    let (a1, b1, b2, _conv) = two_devices().await;
    let (key, _) = waiting(&a1, &b1, &b2).await;
    b1.account.intro_test_hold(true).await.unwrap();
    befriend(&b1, &a1).await;
    a1.clock.advance_monotonic_ms(300_000);
    until!(delivery(&a1, key).await == DeliveryState::Delivered);
    assert!(bodies(&b1, a1.peer).await.contains(&"1".to_string()));
}

/// Spec 13.6: B1 removed A, and B2, which has A, is in no group with it yet. The text waits until
/// B2 is there, joins and takes it.
#[tokio::test]
async fn text_goes_to_a_device_that_joins_the_group_later() {
    let (a1, b1, net, conv) = setup(&[B1, B2]).await;
    grouped(&a1, &b1, conv).await;
    settle!([&a1, &b1], !introducing(&a1, b1.peer).await);
    b1.account.delete_contact(a1.peer).await.unwrap();
    let key = send(&a1, &b1, 1, "1").await.key;
    for _ in 0..20 {
        idle(&[&a1, &b1], 1).await;
        assert_eq!(delivery(&a1, key).await, DeliveryState::Queued);
    }
    let b2 = device(B, B2, &record(B, &[B1, B2], 0), &net).await;
    befriend(&b2, &a1).await;
    link(&a1, &b2).await;
    settle!([&a1, &b1, &b2], {
        assert!(!held(&a1, key).await);
        delivery(&a1, key).await == DeliveryState::Delivered
    });
    assert_eq!(bodies(&b2, a1.peer).await, ["1"]);
}

/// A1 has B as a contact and a session with B1 only. No introduction goes, there is no group yet,
/// and B1 does not have A. B2 can be dialed.
async fn no_group_yet() -> (Fixture, Fixture, Fixture) {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let b2 = device(B, B2, &rb, &net).await;
    for d in [&a1, &b1, &b2] {
        d.account.intro_test_hold(true).await.unwrap();
    }
    link(&a1, &b1).await;
    link(&a1, &b2).await;
    befriend(&a1, &b1).await;
    b1.account.connect_account(a1.peer).await.unwrap();
    until!(connected(&a1, &b1).await);
    (a1, b1, b2)
}

/// Spec 13.6: the first text to B, before there is a group. B1 gives no KeyPackage because it does
/// not have A. B2 is dialed, and it takes the text.
#[tokio::test]
async fn first_text_goes_to_the_device_that_has_me() {
    let (a1, b1, b2) = no_group_yet().await;
    befriend(&b2, &a1).await;
    let key = send(&a1, &b1, 1, "1").await.key;
    settle!([&a1, &b1, &b2], {
        assert!(!held(&a1, key).await);
        delivery(&a1, key).await == DeliveryState::Delivered
    });
    assert_eq!(bodies(&b2, a1.peer).await, ["1"]);
}

/// Spec 13.6: as above, but B2 does not have A either: the text is held.
#[tokio::test]
async fn first_text_no_device_takes_is_held() {
    let (a1, b1, b2) = no_group_yet().await;
    let key = send(&a1, &b1, 1, "1").await.key;
    settle!([&a1, &b1, &b2], held(&a1, key).await);
    assert!(connected(&a1, &b2).await, "B2 was not asked");
}

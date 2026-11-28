#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Invite consent, the inviter's side (spec 8, 10): an account that presents one of this
//! installation's invites over a direct session is added as a contact once, with one event, and
//! an introduction from an account that is a contact already lets this device's held texts to it
//! go again. The invitee's sending tick is not here: the tests send each introduction by hand.
include!("support/mls_messaging.rs");

use chat_core::storage_fixture::IntroResult;

/// A third account and its device.
const C: u8 = 3;
const C1: u8 = 15;

/// The result an introduction was answered with, if it was answered as one.
fn answer(reply: MlsReply) -> Option<IntroResult> {
    match reply {
        MlsReply::Introduced(result) => Some(result),
        _ => None,
    }
}

/// A record of `account` that stays current for a week, so a device's wall clock can step past
/// an invite's expiry.
fn lasting(account: u8, devices: &[u8]) -> SignedPacket {
    packet(account, devices, account, NOW, NOW + 604_800, NOW * 1_000_000)
}

/// A1 and B1, neither a contact of the other, with a session A1 dialed.
async fn strangers_with(ra: SignedPacket, rb: SignedPacket) -> (Fixture, Fixture, Arc<Backend>) {
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    (a1, b1, net)
}

async fn strangers() -> (Fixture, Fixture, Arc<Backend>) {
    strangers_with(record(A, &[A1], 0), record(B, &[B1], 0)).await
}

async fn intro(from: &Fixture, invite: &str, name: Option<&str>) -> Option<IntroResult> {
    answer(
        from.account
            .intro_test_send(invite.into(), name.map(Into::into))
            .await
            .unwrap(),
    )
}

/// Spec 8 steps 5, 7, 8: the first introduction adds the account with the name it shows and no
/// safety verification, and announces it once; the same one again is `Known` and changes nothing.
#[tokio::test]
async fn intro_adds_contact_once_and_emits_one_event() {
    let (a1, b1, _net) = strangers().await;
    let invite = b1.account.create_invite(None).await.unwrap();

    assert_eq!(intro(&a1, &invite, Some("에이")).await, Some(IntroResult::Added));
    let contacts = b1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].peer_id, a1.peer);
    assert_eq!(contacts[0].alias, "에이");
    assert!(!contacts[0].verified);
    assert_eq!(b1.introduced(), vec![(a1.peer, "에이".to_string())]);

    assert_eq!(intro(&a1, &invite, Some("다른 이름")).await, Some(IntroResult::Known));
    assert_eq!(b1.introduced().len(), 1);
    let contacts = b1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].alias, "에이");
}

/// Spec 8 steps 2, 3: a nonce no longer in the issued list (pushed out by 32 newer invites) is
/// `Unknown`, and one past its expiry plus the skew on the inviter's clock is `Expired`. Neither
/// adds a contact or announces one. (The unknown one goes first: invites made after the clock
/// step would not parse on A1, whose clock stays.)
#[tokio::test]
async fn expired_and_unknown_nonces_add_nothing() {
    let (a1, b1, _net) = strangers_with(lasting(A, &[A1]), lasting(B, &[B1])).await;
    let pushed_out = b1.account.create_invite(None).await.unwrap();
    let mut newest = String::new();
    for _ in 0..32 {
        newest = b1.account.create_invite(None).await.unwrap();
    }
    assert_eq!(b1.account.intro_test_issued().await.unwrap(), 32);
    assert_eq!(intro(&a1, &pushed_out, None).await, Some(IntroResult::Unknown));

    // Issued at NOW, so it expires at NOW + 86_400 and is refused from 300 s after.
    b1.clock.set_unix_seconds(NOW + 86_400 + 300);
    assert_eq!(intro(&a1, &newest, None).await, Some(IntroResult::Expired));

    assert!(b1.account.contacts().await.unwrap().is_empty());
    assert!(b1.introduced().is_empty());
}

/// The issued list is account state: an invite made before the inviter restarted is still
/// recognized after.
#[tokio::test]
async fn intro_after_inviter_restart_is_added() {
    let (a1, b1, net) = strangers().await;
    let invite = b1.account.create_invite(None).await.unwrap();
    let b1 = start_as(B, stop(b1), net.clone()).await;
    link(&a1, &b1).await;
    // The restarted device dials: A1 replaces its dead connection with the new one.
    b1.account.connect_account(a1.peer).await.unwrap();

    assert_eq!(intro(&a1, &invite, None).await, Some(IntroResult::Added));
    let contacts = b1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].peer_id, a1.peer);
    assert_eq!(contacts[0].alias, "");
    assert_eq!(b1.introduced(), vec![(a1.peer, String::new())]);
}

/// An invite is not used up: two accounts that hold the same one are both added.
#[tokio::test]
async fn one_invite_used_by_two_accounts_adds_both() {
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
    link(&c1, &b1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    c1.account.connect_account(b1.peer).await.unwrap();
    let invite = b1.account.create_invite(None).await.unwrap();

    assert_eq!(intro(&a1, &invite, Some("에이")).await, Some(IntroResult::Added));
    assert_eq!(intro(&c1, &invite, Some("씨")).await, Some(IntroResult::Added));
    let mut peers: Vec<_> = b1
        .account
        .contacts()
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.peer_id)
        .collect();
    peers.sort();
    let mut expected = vec![a1.peer, c1.peer];
    expected.sort();
    assert_eq!(peers, expected);
    assert_eq!(
        b1.introduced(),
        vec![(a1.peer, "에이".to_string()), (c1.peer, "씨".to_string())]
    );
}

/// Spec 10 / 8 step 5: A added B and texted it while B did not have A (held `ContactRequired`).
/// B then adds A from A's invite and introduces itself: A has B already (`Known`), and that is
/// what lets A's held text go, with no retry and no event on A.
#[tokio::test]
async fn known_intro_releases_my_blocked_texts() {
    let (a1, b1, _net) = strangers().await;
    befriend(&a1, &b1).await;
    let sent = send(&a1, &b1, 1, "held text").await;
    settle!(
        [&a1, &b1],
        delivery(&a1, sent.key).await == DeliveryState::Blocked
    );
    assert_eq!(
        message(&a1, sent.key).await.unwrap().block,
        Some(BlockReason::ContactRequired)
    );

    let a_invite = a1.account.create_invite(None).await.unwrap();
    b1.account
        .accept_invite(a_invite.clone(), "에이".into(), None)
        .await
        .unwrap();
    // B having A changes nothing on A by itself.
    for _ in 0..10 {
        for d in [&a1, &b1] {
            d.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(delivery(&a1, sent.key).await, DeliveryState::Blocked);

    assert_eq!(intro(&b1, &a_invite, None).await, Some(IntroResult::Known));
    settle!(
        [&a1, &b1],
        delivery(&a1, sent.key).await == DeliveryState::Delivered
    );
    assert!(a1.introduced().is_empty());
    assert_eq!(a1.account.contacts().await.unwrap()[0].alias, "remote");
}

#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Invite consent (spec 8-10). The inviter's side: an account that presents one of this
//! installation's invites over a direct session is added as a contact once, with one event, and
//! an introduction from an account that is a contact already lets this device's held texts to it
//! go again; those tests send each introduction by hand. The invitee's side: adding an invite
//! sends the introduction on its own, a text waits for it instead of being held, and each way it
//! can end (answered, expired, device gone, no answer) is shown.
include!("support/mls_messaging.rs");
include!("support/local_relay.rs");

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

/// The accounts `f` announced as added through its invites, with their aliases.
fn added(f: &Fixture) -> Vec<(PeerId, String)> {
    f.introduced()
        .into_iter()
        .map(|(peer, _, alias)| (peer, alias))
        .collect()
}

/// Whether `f` still holds a pending introduction to `peer`.
async fn introducing(f: &Fixture, peer: PeerId) -> bool {
    f.account
        .contacts()
        .await
        .unwrap()
        .iter()
        .find(|c| c.peer_id == peer)
        .expect("a contact")
        .introducing
}

/// How many introductions `f` sent.
async fn intros_sent(f: &Fixture) -> usize {
    f.account
        .mls_test_sent_frames()
        .await
        .unwrap()
        .iter()
        .filter(|label| *label == "contact_intro")
        .count()
}

/// Moves every listed device's clock one second per round for `rounds` rounds.
async fn idle(devices: &[&Fixture], rounds: usize) {
    for _ in 0..rounds {
        for d in devices {
            d.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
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
    assert_eq!(
        b1.introduced(),
        vec![(a1.peer, conversation(&b1, &a1).await, "에이".to_string())]
    );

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
    let id = installation(&b1).await;
    // B1 finishes dialing before A1 necessarily installs the new inbound session.
    // The old outbound session can still look ready after the restart.
    b1.account.connect_account(a1.peer).await.unwrap();
    settle!([&a1, &b1], {
        let (_, sessions) = a1.account.mls_test_sessions().await.unwrap();
        sessions.contains(&(id, false))
    });

    assert_eq!(intro(&a1, &invite, None).await, Some(IntroResult::Added));
    let contacts = b1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].peer_id, a1.peer);
    assert_eq!(contacts[0].alias, "");
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
}

async fn two_guests() -> (Fixture, Fixture, Fixture, Arc<Backend>) {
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
    (a1, b1, c1, net)
}

#[tokio::test]
async fn single_invite_accepts_only_one_new_account_even_after_restart_and_deletion() {
    let (a1, b1, c1, net) = two_guests().await;
    let invite = b1.account.create_single_use_invite(None).await.unwrap();
    let (a, c) = tokio::join!(intro(&a1, &invite, None), intro(&c1, &invite, None));
    let (winner, other) = match (a, c) {
        (Some(IntroResult::Added), Some(IntroResult::Unknown)) => (&a1, &c1),
        (Some(IntroResult::Unknown), Some(IntroResult::Added)) => (&c1, &a1),
        results => panic!("unexpected introductions: {results:?}"),
    };
    assert_eq!(added(&b1), vec![(winner.peer, String::new())]);

    let b1 = start_as(B, stop(b1), net).await;
    let id = installation(&b1).await;
    for guest in [winner, other] {
        link(guest, &b1).await;
        b1.account.connect_account(guest.peer).await.unwrap();
        settle!([guest, &b1], {
            let (_, sessions) = guest.account.mls_test_sessions().await.unwrap();
            sessions.contains(&(id, false))
        });
    }
    assert_eq!(intro(winner, &invite, None).await, Some(IntroResult::Known));
    assert_eq!(intro(other, &invite, None).await, Some(IntroResult::Unknown));
    let fresh = b1.account.create_single_use_invite(None).await.unwrap();
    assert_eq!(intro(winner, &fresh, None).await, Some(IntroResult::Known));
    b1.account.delete_contact(winner.peer).await.unwrap();
    assert_eq!(intro(winner, &invite, None).await, Some(IntroResult::Unknown));
    assert_eq!(intro(other, &invite, None).await, Some(IntroResult::Unknown));
    assert_eq!(intro(other, &fresh, None).await, Some(IntroResult::Added));
    assert_eq!(added(&b1), vec![(other.peer, String::new())]);
}

/// A reusable invite accepts both accounts.
#[tokio::test]
async fn one_invite_used_by_two_accounts_adds_both() {
    let (a1, b1, c1, _net) = two_guests().await;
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
        added(&b1),
        vec![(a1.peer, "에이".to_string()), (c1.peer, "씨".to_string())]
    );
}

/// Spec 10 / 8 step 5: A added B and texted it while B did not have A (held `ContactRequired`).
/// B then adds A from A's invite and introduces itself: A has B already (`Known`), and that is
/// what lets A's held text go, with no retry and no event on A. Both devices' own introductions
/// are held: A's text is held as before invite consent, and B's introduction goes only by hand.
#[tokio::test]
async fn known_intro_releases_my_blocked_texts() {
    let (a1, b1, _net) = strangers().await;
    for d in [&a1, &b1] {
        d.account.intro_test_hold(true).await.unwrap();
    }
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

/// Spec 9.2, 10: A adds B's invite and texts at once. The introduction goes on its own, B adds A
/// with the name A shows, and the text is delivered with no retry and without ever being held.
#[tokio::test]
async fn one_way_add_delivers_without_retry() {
    let (a1, b1, _net) = strangers().await;
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), Some("에이".into()))
        .await
        .unwrap();
    let sent = send(&a1, &b1, 1, "first text").await;
    settle!([&a1, &b1], {
        let state = delivery(&a1, sent.key).await;
        assert_ne!(state, DeliveryState::Blocked);
        state == DeliveryState::Delivered
    });
    let contacts = b1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].peer_id, a1.peer);
    assert_eq!(contacts[0].alias, "에이");
    assert_eq!(added(&b1), vec![(a1.peer, "에이".to_string())]);
    assert!(!introducing(&a1, b1.peer).await);
    assert_eq!(a1.account.contacts().await.unwrap()[0].alias, "비");
}

/// Spec 9.1: an empty name, or one of only spaces, is no name. Adding the invite alone, with no text,
/// adds A on B.
#[tokio::test]
async fn intro_alone_adds_contact_before_any_text() {
    for my_name in ["", " "] {
        intro_without_a_name(my_name).await;
    }
}
async fn intro_without_a_name(my_name: &str) {
    let (a1, b1, _net) = strangers().await;
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), Some(my_name.into()))
        .await
        .unwrap();
    settle!([&a1, &b1], !b1.account.contacts().await.unwrap().is_empty());
    let contacts = b1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].peer_id, a1.peer);
    assert_eq!(contacts[0].alias, "");
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
    settle!([&a1, &b1], !introducing(&a1, b1.peer).await);
}

/// Spec 9.2 step 3: A adds B's invite with no session to B1, no record of B held, and no text.
/// The introduction's own lookup finds B1 and dials it at once, so B adds A within seconds, not
/// one retry window (30 s) later.
#[tokio::test]
async fn intro_without_session_dials_after_its_own_lookup() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), Some("에이".into()))
        .await
        .unwrap();
    // 100 ms on both clocks a round, for at most 10 s.
    let mut rounds = 0;
    while b1.account.contacts().await.unwrap().is_empty() {
        rounds += 1;
        assert!(rounds <= 100, "B had not added A after 10 s");
        for d in [&a1, &b1] {
            d.clock.advance_monotonic_ms(100);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(added(&b1), vec![(a1.peer, "에이".to_string())]);
}

/// An invite made with the network up carries the inviting device's home relay by its name, no
/// IP. A, which accepts it, finds that device through it: both devices are on a relay of their
/// own with no route between them, and the local network has no address lookup, so a dial by
/// bare id finds nothing. B adds A as it would after any introduction.
#[tokio::test]
async fn invite_with_the_home_relay_reaches_the_inviter_without_address_lookup() {
    let relay = local_relay().await;
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = Fixture::on_relay(A, A1, &ra, net.clone(), &relay.url).await;
    let b1 = Fixture::on_relay(B, B1, &rb, net.clone(), &relay.url).await;
    let invite = b1.account.create_invite(None).await.unwrap();
    let hint = chat_core::account::parse_invite(&invite, NOW)
        .unwrap()
        .endpoint_hint;
    let carried = hint.relay_url.as_deref().map(|u| u.parse::<iroh::RelayUrl>().unwrap());
    assert_eq!(carried.as_ref(), Some(&relay.url), "the invite does not carry the home relay");
    let host = relay.url.host_str().unwrap();
    assert!(host.parse::<std::net::IpAddr>().is_err());
    a1.account
        .accept_invite(invite, "비".into(), Some("에이".into()))
        .await
        .unwrap();
    settle!([&a1, &b1], !b1.account.contacts().await.unwrap().is_empty());
    assert_eq!(added(&b1), vec![(a1.peer, "에이".to_string())]);
}

/// How many account dials `from` asked for to the installation derived from `seed`.
fn dials(from: &Fixture, seed: u8) -> usize {
    let transport = derive_device(Secret32::from([seed; 32]))
        .unwrap()
        .transport_public_key();
    from.slot
        .network()
        .unwrap()
        .account_dials_for_test(transport)
}

/// The background dial used by contact introduction and an explicit connect can start in
/// either order. Holding the first dial keeps it pending while the other request arrives.
#[tokio::test]
async fn connect_shares_a_dial_with_contact_intro() {
    for background_first in [true, false] {
        let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
        let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
        let a1 = device(A, A1, &ra, &net).await;
        let b1 = device(B, B1, &rb, &net).await;
        link(&a1, &b1).await;
        a1.account.intro_test_hold(true).await.unwrap();
        befriend(&a1, &b1).await;
        a1.account.refresh_record(b1.peer).await.unwrap();
        let target = installation(&b1).await;
        a1.account.mls_test_hold_dials(true).await.unwrap();
        if background_first {
            assert!(a1.account.mls_test_dial(b1.peer, target).await.unwrap());
        }
        // The parallel lookup signals that the actor has processed the connect.
        let hold = Arc::new(tokio::sync::Notify::new());
        net.lookup_holds.lock().unwrap().insert(b1.peer, hold.clone());
        let connect = a1.account.connect_account(b1.peer);
        tokio::pin!(connect);
        tokio::select! {
            result = &mut connect => panic!("held dial finished early: {result:?}"),
            started = tokio::time::timeout(Duration::from_secs(5), async {
                while !net.lookup_starts.lock().unwrap().contains(&b1.peer) {
                    tokio::task::yield_now().await;
                }
            }) => started.unwrap(),
        }
        hold.notify_one();
        if !background_first {
            assert!(!a1.account.mls_test_dial(b1.peer, target).await.unwrap());
        }
        a1.account.mls_test_hold_dials(false).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), connect).await.unwrap().unwrap();
        assert_eq!(dials(&a1, B1), 1);
    }
}

/// Spec 9.2 step 3: B1 dials A1 while A's introduction looks B up, so a session with B1 is up
/// when the lookup comes back. A1 does not dial B1 then: a second dial would replace that
/// session. The introduction goes over it.
#[tokio::test]
async fn intro_lookup_does_not_dial_beside_a_live_session() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    net.lookup_holds
        .lock()
        .unwrap()
        .insert(b1.peer, hold.clone());
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !net.lookup_starts.lock().unwrap().contains(&b1.peer) {
            a1.clock.advance_monotonic_ms(100);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Only the introduction's lookup waits: A1 looks B up again to take B1's dial.
    net.lookup_holds.lock().unwrap().remove(&b1.peer);
    b1.account.connect_account(a1.peer).await.unwrap();
    hold.notify_one();
    settle!([&a1, &b1], !introducing(&a1, b1.peer).await);
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
    assert_eq!(dials(&a1, B1), 0);
}

/// Spec 9.2 step 3: B1 dials A1 just after A's introduction's lookup came back, as an app does
/// when it connects right after adding the invite. A1 does not dial B1 across it (two dials that
/// cross replace each other's sessions): its dial waits `INTRO_DIAL_GRACE_MS`, and by then the
/// introduction goes over B1's session.
#[tokio::test]
async fn intro_lookup_leaves_room_for_the_other_side_to_dial() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    net.lookup_holds
        .lock()
        .unwrap()
        .insert(b1.peer, hold.clone());
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !net.lookup_starts.lock().unwrap().contains(&b1.peer) {
            a1.clock.advance_monotonic_ms(100);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    net.lookup_holds.lock().unwrap().remove(&b1.peer);
    hold.notify_one();
    // A1 has taken the lookup's answer (its clock stays, so no tick passes the grace).
    tokio::time::sleep(Duration::from_millis(200)).await;
    b1.account.connect_account(a1.peer).await.unwrap();
    settle!([&a1, &b1], !introducing(&a1, b1.peer).await);
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
    assert_eq!(dials(&a1, B1), 0);
}

/// Spec 9.2 step 3: another dial to B1 is on its way when A's introduction's lookup comes back.
/// A1 starts no second dial beside it, which would replace the session the first one makes.
#[tokio::test]
async fn intro_lookup_does_not_dial_beside_a_dial_on_its_way() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    net.lookup_holds
        .lock()
        .unwrap()
        .insert(b1.peer, hold.clone());
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !net.lookup_starts.lock().unwrap().contains(&b1.peer) {
            a1.clock.advance_monotonic_ms(100);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    net.lookup_holds.lock().unwrap().remove(&b1.peer);
    a1.account.refresh_record(b1.peer).await.unwrap();
    a1.account.mls_test_hold_dials(true).await.unwrap();
    let ib1 = installation(&b1).await;
    assert!(a1.account.mls_test_dial(b1.peer, ib1).await.unwrap());
    hold.notify_one();
    // Past the dial's grace after the lookup, with the other dial still held.
    idle(&[&a1, &b1], 5).await;
    a1.account.mls_test_hold_dials(false).await.unwrap();
    settle!([&a1, &b1], !introducing(&a1, b1.peer).await);
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
    assert_eq!(dials(&a1, B1), 1);
}

/// Spec 9.2 step 3: A texts B at once, and the text's own dial to B1 is on its way when the
/// introduction's lookup comes back. A1 starts no second dial beside it.
#[tokio::test]
async fn intro_lookup_does_not_dial_beside_a_text_dial() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &b1).await;
    let hold = Arc::new(tokio::sync::Notify::new());
    net.lookup_holds
        .lock()
        .unwrap()
        .insert(b1.peer, hold.clone());
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !net.lookup_starts.lock().unwrap().contains(&b1.peer) {
            a1.clock.advance_monotonic_ms(100);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    net.lookup_holds.lock().unwrap().remove(&b1.peer);
    let mut pause = a1
        .account
        .message_test_pause(chat_core::account::MessagePoint::Proof)
        .await
        .unwrap();
    let sent = send(&a1, &b1, 1, "first text").await;
    let clock = a1.clock.clone();
    let ticking = tokio::spawn(async move {
        loop {
            clock.advance_monotonic_ms(100);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), pause.wait_entered())
        .await
        .unwrap();
    ticking.abort();
    hold.notify_one();
    // Past the dial's grace after the lookup, with the text's dial still paused.
    idle(&[&a1, &b1], 5).await;
    pause.release();
    settle!(
        [&a1, &b1],
        delivery(&a1, sent.key).await == DeliveryState::Delivered
    );
    assert_eq!(dials(&a1, B1), 1);
}

/// An invite of B whose issuing device is C's device C1 (B's record lists C1's keys). A1 has a
/// session with C1, but under C's account: A's introduction to B does not go over it, so C, which
/// never invited A, is not asked to add it.
#[tokio::test]
async fn intro_goes_only_to_the_inviting_account() {
    let (ra, rb, rc) = (
        record(A, &[A1], 0),
        record(B, &[B1, C1], 0),
        record(C, &[C1], 0),
    );
    let net = backend(&[(A, ra.clone()), (B, rb.clone()), (C, rc.clone())]);
    let invite = {
        let forged = device(B, C1, &rb, &net).await;
        forged.account.create_invite(None).await.unwrap()
    };
    let a1 = device(A, A1, &ra, &net).await;
    let c1 = device(C, C1, &rc, &net).await;
    link(&a1, &c1).await;
    a1.account.connect_account(c1.peer).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    idle(&[&a1, &c1], 5).await;
    assert_eq!(intros_sent(&a1).await, 0);
    assert!(introducing(&a1, peer_of(B)).await);
    assert!(c1.account.contacts().await.unwrap().is_empty());
    assert!(c1.introduced().is_empty());
}

/// Spec 9.3: the inviting device B1 cannot be reached and B's other device B2 does not have A.
/// The text waits (B2's `ContactRequired` means "not yet") and the introduction stays; once B1
/// can be reached the introduction goes and the text is delivered.
#[tokio::test]
async fn issuing_device_offline_waits_then_delivers() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let b2 = device(B, B2, &rb, &net).await;
    link(&a1, &b2).await;
    a1.account.connect_account(b2.peer).await.unwrap();
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    let sent = send(&a1, &b1, 1, "waits for B1").await;
    for _ in 0..120 {
        idle(&[&a1, &b1, &b2], 1).await;
        assert_eq!(delivery(&a1, sent.key).await, DeliveryState::Queued);
    }
    assert!(introducing(&a1, b1.peer).await);
    assert!(b2.account.contacts().await.unwrap().is_empty());

    link(&a1, &b1).await;
    settle!([&a1, &b1, &b2], {
        let state = delivery(&a1, sent.key).await;
        assert_ne!(state, DeliveryState::Blocked);
        state == DeliveryState::Delivered
    });
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
    assert!(b2.introduced().is_empty());
}

/// A device of an account it has just created on `backend` (account `A`'s place, any keys).
async fn created(backend: &Arc<Backend>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let slot = CoreSlot::new();
    let bus = EventBus::new();
    let events = Arc::new(Events::default());
    bus.subscribe(events.clone());
    slot.start(
        CoreConfig {
            data_dir: dir.path().into(),
        },
        &bus,
    )
    .unwrap();
    let network = slot.network().unwrap();
    network.configure_local(None).await.unwrap();
    let clock = Arc::new(FakeClock::new(NOW, 0));
    let account = slot
        .open_account_with_services(support::protector(), services(backend.clone(), clock.clone()))
        .unwrap();
    lifecycle_idle_handle(&account).await;
    let d = account.begin_create().await.unwrap();
    let answers = d.positions.map(|p| d.words[usize::from(p - 1)].clone());
    account.confirm_create(d.flow, answers).await.unwrap();
    // Creating the account started the network.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(
            network.execute(NetworkOp::Info).await.unwrap(),
            NetworkReply::Info(info) if info.state == NetworkState::Online
        ) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let peer = account.snapshot().await.unwrap().public_peer_id.unwrap();
    Fixture {
        _sql: sql_store::Store::from_fixture(account.storage_test_fixture()),
        _dir: dir,
        slot,
        bus,
        events,
        account,
        peer,
        clock,
    }
}

/// First-publish spec 4.2: a new account cannot dial the inviting device before its own record
/// is observed, so its introduction waits a retry window (`INTRO_RETRY_MS`, 30 s). The commit
/// that first observes the record lets the introduction go at once.
#[tokio::test]
async fn intro_goes_right_after_first_observation() {
    use chat_core::account::AccountPhase;
    let rb = record(B, &[B1], 0);
    let net = backend(&[(B, rb.clone())]);
    let b1 = device(B, B1, &rb, &net).await;
    // The record network takes no publish: the new account's record is not observed.
    *net.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
    let a = created(&net).await;
    link(&a, &b1).await;
    let invite = b1.account.create_invite(None).await.unwrap();
    a.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    // The introduction's lookup, its dial grace, then a dial this device may not make yet.
    idle(&[&a, &b1], 5).await;
    assert!(b1.account.contacts().await.unwrap().is_empty());
    assert_ne!(a.view().await.phase, AccountPhase::Active);

    *net.publish_error.lock().unwrap() = None;
    a.account.refresh_record(a.peer).await.unwrap();
    a.account.refresh_record(a.peer).await.unwrap();
    assert_eq!(a.view().await.phase, AccountPhase::Active);
    // 2 s on both clocks, 50 ms a round.
    let mut rounds = 0;
    while b1.account.contacts().await.unwrap().is_empty() {
        rounds += 1;
        assert!(rounds <= 40, "B had not added A 2 s after A's record was observed");
        for d in [&a, &b1] {
            d.clock.advance_monotonic_ms(50);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(added(&b1), vec![(a.peer, String::new())]);
}

/// A1 added B1's invite with its introduction held, then its clock passed the invite's expiry
/// plus the skew. Records last a week so the session outlives the step.
async fn expired_unsent() -> (Fixture, Fixture, Arc<Backend>) {
    let (a1, b1, net) = strangers_with(lasting(A, &[A1]), lasting(B, &[B1])).await;
    a1.account.intro_test_hold(true).await.unwrap();
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    // Issued at NOW, so it expires at NOW + 86_400 and ends 300 s after.
    a1.clock.set_unix_seconds(NOW + 86_400 + 300);
    a1.account.intro_test_hold(false).await.unwrap();
    settle!([&a1, &b1], !introducing(&a1, b1.peer).await);
    (a1, b1, net)
}

/// Spec 9.2 step 1: an introduction past its invite's expiry ends unsent, and a text to B is then
/// held `ContactRequired` as before invite consent.
#[tokio::test]
async fn expired_intro_falls_back_to_contact_block() {
    let (a1, b1, _net) = expired_unsent().await;
    assert_eq!(intros_sent(&a1).await, 0);
    let sent = send(&a1, &b1, 1, "held text").await;
    settle!(
        [&a1, &b1],
        delivery(&a1, sent.key).await == DeliveryState::Blocked
    );
    assert_eq!(
        message(&a1, sent.key).await.unwrap().block,
        Some(BlockReason::ContactRequired)
    );
    assert!(b1.account.contacts().await.unwrap().is_empty());
}

/// Spec 9.1, 10: after the introduction failed, a new invite from B, added again (the contact
/// keeps its alias), sends a new introduction, and its `Added` lets the held text go with no retry.
#[tokio::test]
async fn rescan_after_failed_intro_delivers_blocked_text() {
    let (a1, b1, _net) = expired_unsent().await;
    let sent = send(&a1, &b1, 1, "held text").await;
    settle!(
        [&a1, &b1],
        delivery(&a1, sent.key).await == DeliveryState::Blocked
    );
    b1.clock.set_unix_seconds(NOW + 86_400 + 300);
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "다른 별칭".into(), None)
        .await
        .unwrap();
    settle!(
        [&a1, &b1],
        delivery(&a1, sent.key).await == DeliveryState::Delivered
    );
    assert_eq!(a1.account.contacts().await.unwrap()[0].alias, "비");
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
}

/// Spec 9.2: a released M4 app closes the connection on the introduction. After three sends in a
/// row with no answer the introduction ends, and nothing is sent after.
#[tokio::test]
async fn silent_peer_ends_intro_after_three_tries() {
    let (a1, b1, _net) = strangers().await;
    b1.account.message_test_m4_peer_closing(true).await.unwrap();
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    settle!([&a1, &b1], !introducing(&a1, b1.peer).await);
    assert_eq!(intros_sent(&a1).await, 3);
    idle(&[&a1, &b1], 60).await;
    assert_eq!(intros_sent(&a1).await, 3);
}

/// Spec 9.2 step 4: B's record no longer lists the inviting device. The lookup the introduction
/// starts shows that, and the introduction ends unsent; a text is then held as before.
#[tokio::test]
async fn unlinked_issuing_device_ends_intro() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let b2 = device(B, B2, &rb, &net).await;
    link(&a1, &b1).await;
    link(&a1, &b2).await;
    let invite = b1.account.create_invite(None).await.unwrap();
    // B2 takes B's newer record (as the device that unlinked B1 would) and publishes it.
    let newer = record(B, &[B2], 1);
    publish(&net, B, &newer);
    if b2.account.refresh_record(b2.peer).await.is_err() {
        b2.account
            .confirm_record_conflict(chat_core::account::record_hash(&newer))
            .await
            .unwrap();
    }
    settle!(
        [&a1, &b1, &b2],
        b2.view().await.publication.pending_count == 0 || {
            let _ = b2.account.refresh_record(b2.peer).await;
            false
        }
    );
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    settle!([&a1, &b1, &b2], !introducing(&a1, b1.peer).await);
    assert_eq!(intros_sent(&a1).await, 0);
    assert!(b1.introduced().is_empty() && b2.introduced().is_empty());

    a1.account.connect_account(b2.peer).await.unwrap();
    let sent = send(&a1, &b2, 1, "held text").await;
    settle!(
        [&a1, &b1, &b2],
        delivery(&a1, sent.key).await == DeliveryState::Blocked
    );
    assert_eq!(
        message(&a1, sent.key).await.unwrap().block,
        Some(BlockReason::ContactRequired)
    );
}

/// Spec 12: A and B add each other's invites at about the same time. Both introductions are
/// `Known`: each keeps its own alias, neither announces anything, and texts go both ways.
#[tokio::test]
async fn mutual_scans_converge_without_events() {
    let (a1, b1, _net) = strangers().await;
    // Both contacts exist before either introduction goes.
    for d in [&a1, &b1] {
        d.account.intro_test_hold(true).await.unwrap();
    }
    let (from_a, from_b) = (
        a1.account.create_invite(None).await.unwrap(),
        b1.account.create_invite(None).await.unwrap(),
    );
    a1.account
        .accept_invite(from_b, "비".into(), Some("에이 본인".into()))
        .await
        .unwrap();
    b1.account
        .accept_invite(from_a, "에이".into(), Some("비 본인".into()))
        .await
        .unwrap();
    for d in [&a1, &b1] {
        d.account.intro_test_hold(false).await.unwrap();
    }
    settle!(
        [&a1, &b1],
        !introducing(&a1, b1.peer).await && !introducing(&b1, a1.peer).await
    );
    assert!(intros_sent(&a1).await >= 1 && intros_sent(&b1).await >= 1);
    let (a_has, b_has) = (
        a1.account.contacts().await.unwrap(),
        b1.account.contacts().await.unwrap(),
    );
    assert_eq!((a_has.len(), a_has[0].alias.as_str()), (1, "비"));
    assert_eq!((b_has.len(), b_has[0].alias.as_str()), (1, "에이"));
    assert!(a1.introduced().is_empty() && b1.introduced().is_empty());

    let (ab, ba) = (
        send(&a1, &b1, 1, "a to b").await,
        send(&b1, &a1, 2, "b to a").await,
    );
    settle!(
        [&a1, &b1],
        delivery(&a1, ab.key).await == DeliveryState::Delivered
            && delivery(&b1, ba.key).await == DeliveryState::Delivered
    );
}

/// Two people who scanned each other text at once, and each has made a group of its own before it
/// heard of the other's. One of the two groups stays, and its `Welcome` may take a while. Until
/// it is there neither text can be opened, however often it is sealed again: both wait for it,
/// and both arrive.
#[tokio::test]
async fn crossed_first_texts_wait_for_the_group_that_stays() {
    let (a1, b1, _net) = strangers().await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    settle!(
        [&a1, &b1],
        !introducing(&a1, b1.peer).await && !introducing(&b1, a1.peer).await
    );
    let conv = conversation(&a1, &b1).await;
    for d in [&a1, &b1] {
        d.account.mls_test_hold_delivery(true).await.unwrap();
    }
    let (ma, mb) = (
        a1.account.storage_test_fixture().messages().await.unwrap(),
        b1.account.storage_test_fixture().messages().await.unwrap(),
    );
    let (ka, kb) = (
        ma.mls_key_package().await.unwrap(),
        mb.mls_key_package().await.unwrap(),
    );
    ma.mls_create_group(conv, b1.peer, vec![kb], NOW * 1000).await.unwrap();
    mb.mls_create_group(conv, a1.peer, vec![ka], NOW * 1000).await.unwrap();

    let (ab, ba) = (
        send(&a1, &b1, 1, "a to b").await,
        send(&b1, &a1, 2, "b to a").await,
    );
    // Each text is refused again and again, for longer than a device without a group waits
    // before it asks for one (30 s; the sixth try is 31 s after the first).
    settle!(
        [&a1, &b1],
        outbox(&a1, ab.key).await.attempts >= 7 && outbox(&b1, ba.key).await.attempts >= 7
    );
    for (d, key) in [(&a1, ab.key), (&b1, ba.key)] {
        assert_ne!(delivery(d, key).await, DeliveryState::Failed);
        let tried = d.account.message_test_outbox(key).await.unwrap().attempt;
        assert_eq!(tried, Some("decrypt_failed"));
        // It has a group: it does not ask to be let into the other one.
        let frames = d.account.mls_test_sent_frames().await.unwrap();
        assert!(!frames.iter().any(|f| f == "join_request"), "{frames:?}");
    }

    for d in [&a1, &b1] {
        d.account.mls_test_hold_delivery(false).await.unwrap();
    }
    settle!(
        [&a1, &b1],
        delivery(&a1, ab.key).await == DeliveryState::Delivered
            && delivery(&b1, ba.key).await == DeliveryState::Delivered
    );
}

/// Spec 11: the inviter's other device B2 learns A from B1's Welcome (4.4a), with no alias and no
/// event, and stores A's later text. Only B1 announces A.
#[tokio::test]
async fn inviter_other_device_learns_contact_through_own_welcome() {
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1, B2], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    let b2 = device(B, B2, &rb, &net).await;
    for (x, y) in [(&a1, &b1), (&a1, &b2), (&b1, &b2)] {
        link(x, y).await;
    }
    b2.account.connect_account(b1.peer).await.unwrap();
    let invite = b1.account.create_invite(None).await.unwrap();
    a1.account
        .accept_invite(invite, "비".into(), None)
        .await
        .unwrap();
    let first = send(&a1, &b1, 1, "first").await;
    settle!([&a1, &b1, &b2], {
        let state = delivery(&a1, first.key).await;
        assert_ne!(state, DeliveryState::Blocked);
        state == DeliveryState::Delivered
    });
    settle!(
        [&a1, &b1, &b2],
        b2.account
            .contacts()
            .await
            .unwrap()
            .iter()
            .any(|c| c.peer_id == a1.peer)
    );
    let contacts = b2.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].alias, "");
    let next = send(&a1, &b1, 2, "next").await;
    settle!([&a1, &b1, &b2], message(&b2, next.key).await.is_some());
    assert_eq!(added(&b1), vec![(a1.peer, String::new())]);
    assert!(b2.introduced().is_empty());
}

/// The accounts whose records `f` keeps in its account state.
async fn records(f: &Fixture) -> Vec<PeerId> {
    f.view().await.remote_records.iter().map(|r| r.peer).collect()
}

/// An account B does not know authenticates and introduces itself with B's invite as before.
/// Its record enters B's state only once it is a contact, and stays there across a restart.
#[tokio::test]
async fn introduced_account_record_is_kept_from_the_introduction() {
    let (a1, b1, net) = strangers().await;
    let invite = b1.account.create_invite(None).await.unwrap();
    assert!(records(&b1).await.is_empty(), "stored before the account was a contact");

    assert_eq!(intro(&a1, &invite, None).await, Some(IntroResult::Added));
    assert_eq!(records(&b1).await, vec![a1.peer]);
    let b1 = start_as(B, stop(b1), net.clone()).await;
    assert_eq!(records(&b1).await, vec![a1.peer]);
    let contacts = b1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1);
    assert_eq!(contacts[0].peer_id, a1.peer);
}

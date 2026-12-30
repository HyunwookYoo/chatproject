//! Invite consent on the actor without an endpoint: the answers `receive_intro` gives from the
//! account state alone, and `add_contact` keeping one entry per account.
use super::super::mls::Origin;
use super::*;
use crate::account::clock::Clock;
use crate::account::contacts::{Contact, MAX_CONTACTS};
use crate::account::intro::{INTRO_SILENT_LIMIT, IssuedInvite, PendingIntro};
use crate::mls::wire::{IntroResult, MlsReply};

const NONCE: [u8; 16] = [7; 16];

/// Account `seed` with one invite issued now.
fn inviting(seed: u8) -> LocalAccount {
    let mut local = local_fixture(seed);
    local.invites.issue(
        IssuedInvite {
            usage: crate::account::intro::InviteUse::Reusable,
            nonce: NONCE,
            issued_at: NOW,
            expires_at: NOW + 86_400,
        },
        NOW,
    );
    local
}

fn contact(peer: PeerId) -> Contact {
    Contact {
        peer,
        alias: String::new(),
        verified_digest: None,
        known_installation: None,
        new_device: false,
        intro: None,
        left: Vec::new(),
        named_at: 0,
    }
}

fn introduced(h: &Harness) -> usize {
    h.events
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, crate::CoreEvent::ContactIntroduced { .. }))
        .count()
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
#[tokio::test]
async fn failed_contact_commit_does_not_claim_a_single_invite() {
    use crate::account::intro::InviteUse;
    let mut local = local_fixture(1);
    let invite = IssuedInvite {
        usage: InviteUse::Single,
        nonce: NONCE,
        issued_at: NOW,
        expires_at: NOW + 86_400,
    };
    local.invites.issue(invite, NOW);
    let mut h = Harness::new(local, None).await;
    let request = h.manager.ready().unwrap();
    crate::storage_fixture::Fixture::from_handle(h.manager.store.clone())
        .fault(crate::storage_fixture::CommitFault::BeforeCommit)
        .await;
    let guest = local_fixture(2);
    let from = Origin {
        peer: guest.keys.peer_id(),
        installation: guest.device.installation_id(),
    };
    let reply = h.manager.receive_intro(from, NONCE, None, request).await;
    assert!(matches!(reply, MlsReply::Busy));
    let local = h.manager.local().unwrap();
    assert_eq!(local.invites.check(&NONCE, NOW).unwrap(), invite);
    assert!(local.contacts.is_empty());
    assert_eq!(introduced(&h), 0);
}

/// Spec 8 step 1: my other device holding my invite has no use for it.
#[tokio::test]
async fn intro_from_my_own_account_is_unknown() {
    let local = inviting(1);
    let own = local.keys.peer_id();
    let mut h = Harness::new(local, None).await;
    let before = h.bytes();
    let request = h.manager.ready().unwrap();
    let from = Origin {
        peer: own,
        installation: InstallationId([9; 32]),
    };
    let reply = h.manager.receive_intro(from, NONCE, None, request).await;
    assert!(matches!(reply, MlsReply::Introduced(IntroResult::Unknown)));
    assert_eq!(h.bytes(), before);
    assert_eq!(introduced(&h), 0);
}

/// Spec 8 step 6: at the contact limit a valid introduction is `Full` and adds nothing. The
/// 1,000 contacts are seeded into the stored state, the one way to hold that many without 1,000
/// accounts on the network.
#[tokio::test]
async fn intro_at_the_contact_limit_is_full_and_adds_nothing() {
    let mut local = inviting(1);
    local.contacts = (0..MAX_CONTACTS as u16)
        .map(|i| {
            let mut id = [0xff; 32];
            id[..2].copy_from_slice(&i.to_be_bytes());
            contact(PeerId(id))
        })
        .collect();
    let mut h = Harness::new(local, None).await;
    let before = h.bytes();
    let request = h.manager.ready().unwrap();
    let stranger = local_fixture(2);
    let from = Origin {
        peer: stranger.keys.peer_id(),
        installation: stranger.device.installation_id(),
    };
    let reply = h
        .manager
        .receive_intro(from, NONCE, Some("씨".into()), request)
        .await;
    assert!(matches!(reply, MlsReply::Introduced(IntroResult::Full)));
    assert_eq!(h.bytes(), before);
    assert_eq!(h.manager.local().unwrap().contacts.len(), MAX_CONTACTS);
    assert_eq!(introduced(&h), 0);
}

/// Spec 10: one entry per account, in release builds too. A second add of the same account is
/// refused and commits nothing.
#[tokio::test]
async fn add_contact_refuses_a_second_entry_for_one_account() {
    let mut local = local_fixture(1);
    let peer = PeerId([5; 32]);
    local.contacts = vec![contact(peer)];
    let mut h = Harness::new(local, None).await;
    let before = h.bytes();
    let request = h.manager.ready().unwrap();
    let mut again = contact(peer);
    again.alias = "again".into();
    let error = h.manager.add_contact(again, None, request).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::AccountExists);
    assert_eq!(h.bytes(), before);
    assert_eq!(h.manager.revision, 1);
}

/// Answers the record lookups and dials the actor started, as its loop would.
async fn read_inputs(h: &mut Harness) {
    while let Ok(Some(input)) =
        tokio::time::timeout(Duration::from_millis(20), h.manager.auth.input.recv()).await
    {
        if let crate::account::connection::Input::Mls(event) = input {
            h.manager.mls_event(event).await;
        }
    }
}

/// Spec 9.2 step 3: with no session to the inviting device, an introduction gets one try per
/// `INTRO_RETRY_MS`. Here this device is not authorized (its own record is in conflict), so no
/// dial can start. The lookup finds the inviter's record listing that device; it is not made
/// again on the next ticks, nor once the window ends while that record is held.
#[tokio::test]
async fn unauthorized_device_looks_up_once_per_retry_window() {
    let mut local = local_fixture(1);
    let accepted = local.records.accepted.clone().unwrap();
    local.records.conflict = Some(signed(&local.keys, &accepted.record, OLD_SEQ));
    local.records.state = PublicationState::Conflict;
    let inviter = local_fixture(2);
    let mut invited = contact(inviter.keys.peer_id());
    invited.intro = Some(PendingIntro {
        to: inviter.device.installation_id(),
        nonce: NONCE,
        expires_at: NOW + 86_400,
        name: None,
    });
    local.contacts = vec![invited];
    let packet = inviter.records.accepted.as_ref().unwrap().packet.clone();
    let mut h = Harness::new(local, Some(packet)).await;
    assert!(!h.manager.local_authorized());
    let lookups = |h: &Harness| h.backend.lookups.load(Ordering::SeqCst);
    // Ticks every 100 ms for 29 s, each lookup answered as it comes.
    for _ in 0..29 {
        for _ in 0..10 {
            h.manager.poll_intro().await;
            read_inputs(&mut h).await;
        }
        h.clock.set_unix_seconds(h.clock.unix_seconds() + 1);
    }
    assert_eq!(lookups(&h), 1);
    // Two more windows: the record held lists the device, so each try is a dial (refused).
    for _ in 0..61 {
        h.manager.poll_intro().await;
        read_inputs(&mut h).await;
        h.clock.set_unix_seconds(h.clock.unix_seconds() + 1);
    }
    assert_eq!(lookups(&h), 1);
    assert!(h.manager.local().unwrap().contacts[0].intro.is_some());
}

/// Spec 9.2: an answer whose commit fails leaves the introduction pending. The failed account
/// commit locks the account until it is opened again, so no tick tries the introduction
/// meanwhile: there is no try per tick while commits fail.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[tokio::test]
async fn failed_intro_commit_makes_no_more_tries_while_locked() {
    let inviter = local_fixture(2);
    let peer = inviter.keys.peer_id();
    let mut local = local_fixture(1);
    let mut invited = contact(peer);
    invited.intro = Some(PendingIntro {
        to: inviter.device.installation_id(),
        nonce: NONCE,
        expires_at: NOW + 86_400,
        name: None,
    });
    local.contacts = vec![invited];
    let mut h = Harness::new(local, None).await;
    let request = h.manager.ready().unwrap();
    crate::storage_fixture::Fixture::from_handle(h.manager.store.clone())
        .fault(crate::storage_fixture::CommitFault::BeforeCommit)
        .await;
    h.manager
        .intro_answered(
            peer,
            NONCE,
            Ok(MlsReply::Introduced(IntroResult::Added)),
            request,
        )
        .await;
    assert!(h.manager.local().unwrap().contacts[0].intro.is_some());
    assert!(h.manager.ready().is_err());
    // Ticks every 100 ms for 61 s, two retry windows.
    for _ in 0..61 {
        for _ in 0..10 {
            h.manager.poll_intro().await;
            read_inputs(&mut h).await;
        }
        h.clock.set_unix_seconds(h.clock.unix_seconds() + 1);
    }
    assert_eq!(h.backend.lookups.load(Ordering::SeqCst), 0);
}

/// Spec 9.1: adding a contact's newer invite replaces its introduction. What the old one left
/// does not end the new one: neither an answer to the old nonce still on its way, nor the old
/// one's sends that got no answer.
#[tokio::test]
async fn replaced_intro_ignores_the_old_answer_and_silent_count() {
    let inviter = local_fixture(2);
    let peer = inviter.keys.peer_id();
    let mut local = local_fixture(1);
    let mut invited = contact(peer);
    invited.intro = Some(PendingIntro {
        to: inviter.device.installation_id(),
        nonce: NONCE,
        expires_at: NOW + 86_400,
        name: None,
    });
    local.contacts = vec![invited];
    let mut h = Harness::new(local, None).await;
    let request = h.manager.ready().unwrap();
    for _ in 0..INTRO_SILENT_LIMIT - 1 {
        h.manager
            .intro_answered(peer, NONCE, Err(ErrorCode::PeerNotConnected), request)
            .await;
    }
    let (text, issued) =
        crate::account::invite::create(&inviter.keys, &inviter.cert, None, None, NOW).unwrap();
    h.manager
        .accept_invite(&text, "비".into(), None)
        .await
        .unwrap();
    let pending = |h: &Harness| {
        h.manager.local().unwrap().contacts[0]
            .intro
            .as_ref()
            .map(|i| i.nonce)
    };
    assert_eq!(pending(&h), Some(issued.nonce));
    h.manager
        .intro_answered(
            peer,
            NONCE,
            Ok(MlsReply::Introduced(IntroResult::Expired)),
            request,
        )
        .await;
    assert_eq!(pending(&h), Some(issued.nonce));
    h.manager
        .intro_answered(
            peer,
            issued.nonce,
            Err(ErrorCode::PeerNotConnected),
            request,
        )
        .await;
    assert_eq!(pending(&h), Some(issued.nonce));
}

/// The app's message probe needs a contact without a second account. The test hook adds one
/// through `add_contact`: it takes the account off the removed list and refuses a second entry.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[tokio::test]
async fn contact_test_add_goes_through_add_contact() {
    let mut local = local_fixture(1);
    let peer = PeerId([5; 32]);
    local.removed.record(peer, NOW);
    let mut h = Harness::new(local, None).await;
    h.manager.contact_test_add(peer).await.unwrap();
    let local = h.manager.local().unwrap();
    assert_eq!(local.contacts.iter().map(|c| c.peer).collect::<Vec<_>>(), vec![peer]);
    assert!(!local.removed.contains(peer));
    let error = h.manager.contact_test_add(peer).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::AccountExists);
}

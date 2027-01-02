#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Texts of the moment in which a new device is linked come to it too, and a device whose link came to
//! nothing gets none.
include!("support/contact_network.rs");
use chat_core::account::{AccountPhase, PairDirection, PairPhase, PublicationState};

async fn has(f: &Fixture, key: MessageKey) -> bool {
    message(f, key).await.is_some()
}

/// What the lookups of the old device miss, as the DHT does at times.
#[derive(Clone, Copy, PartialEq)]
enum Misses {
    /// The new list once it is put: the new device is active, and the old one did not take the list yet.
    NewList,
    /// Everything from the approval on: the new device has the keys and waits.
    All,
}

/// Both confirm the code and `old` approves. Ends in the state that `misses` says.
async fn approve(old: &Fixture, net: &Arc<Backend>, misses: Misses) -> Fixture {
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
    if misses == Misses::All {
        net.misses.store(true, Ordering::SeqCst);
        old.account.pair_approve(flow).await.unwrap();
        settle!([] as [&Fixture; 0], phase(old).await == Some(PairPhase::ReceiptVerified));
        return new;
    }
    let puts = net.publishes.lock().unwrap().len();
    *net.put_takes.lock().unwrap() = Duration::from_millis(300);
    old.account.pair_approve(flow).await.unwrap();
    settle!([] as [&Fixture; 0], net.publishes.lock().unwrap().len() > puts);
    net.misses.store(true, Ordering::SeqCst);
    settle!([old, &new], new.view().await.phase == AccountPhase::Active);
    new
}

/// `f` takes the lists that wait for it. Its own schedule needs a minute of real time for that.
async fn settled(f: &Fixture) {
    settle!([] as [&Fixture; 0], {
        let _ = f.account.refresh_record(f.peer).await;
        f.view().await.publication.state == PublicationState::Observed
    });
}

/// `f` finds a list of mine that it has a question about, and the person says that it is right.
async fn confirms_the_list(f: &Fixture) {
    let asks = async || f.view().await.publication.conflict_hash;
    settle!([] as [&Fixture; 0], {
        let _ = f.account.refresh_record(f.peer).await;
        asks().await.is_some()
    });
    f.account.confirm_record_conflict(asks().await.unwrap()).await.unwrap();
    settled(f).await;
}

/// A text of the contact and one of the old device itself, written before the old device has taken the
/// list with the new one. Both come to the new device. The text from before the link does not.
async fn texts_of_the_link_come(misses: Misses, restarts: bool) {
    let (mut a1, b1, net, conv) = setup(&[B1]).await;
    grouped(&a1, &b1, conv).await;
    let before = delivered(&b1, &a1, &[], 1).await;
    let a2 = approve(&a1, &net, misses).await;
    let keys = [delivered(&b1, &a1, &[], 2).await, delivered(&a1, &b1, &[], 3).await];
    assert_eq!(a1.view().await.devices.len(), 1, "the old device has the new list already");
    if restarts {
        a1 = on(stop(a1), &net, &[&b1]).await;
    }
    net.misses.store(false, Ordering::SeqCst);
    settle!([&a1, &a2, &b1], a2.view().await.phase == AccountPhase::Active);
    link(&a2, &b1).await;
    link(&a2, &a1).await;
    for f in [&a1, &a2] {
        f.account.mailbox_sync_now().await.unwrap();
    }
    b1.account.connect_account(a1.peer).await.unwrap();
    let all = [&a1, &a2, &b1];
    settle!(all, agreed(&a2, &b1, conv).await);
    let later = send(&b1, &a1, 4, "later").await.key;
    settle!(all, has(&a2, later).await);
    quiet(&all).await;
    for key in keys {
        assert!(has(&a2, key).await, "text {} is missing", key.id.0[0]);
    }
    assert!(!has(&a2, before).await, "nobody handed the history over");
}

#[tokio::test]
async fn while_the_old_device_has_not_found_the_new_list() {
    texts_of_the_link_come(Misses::NewList, false).await;
}

#[tokio::test]
async fn while_the_new_device_waits_for_the_list() {
    texts_of_the_link_come(Misses::All, false).await;
}

#[tokio::test]
async fn while_the_new_device_waits_and_the_old_one_restarts() {
    texts_of_the_link_come(Misses::All, true).await;
}

/// The contact is off while A1 links a device. Each of the `old` devices writes before A1 has taken the
/// list. Every device of mine shows all of it while the contact is still off, and the contact gets it once.
async fn with_the_contact_off(old: &[u8]) {
    let (mine, b1, net, conv) = accounts(old, &[B1]).await;
    let all: Vec<&Fixture> = mine.iter().collect();
    off(&b1, &all).await;
    let new = approve(&mine[0], &net, Misses::NewList).await;
    let mut keys = Vec::new();
    for (n, f) in mine.iter().enumerate() {
        keys.push(send(f, &b1, 20 + n as u8, "in between").await.key);
    }
    assert_eq!(mine[0].view().await.devices.len(), old.len(), "the old device has the new list already");
    net.misses.store(false, Ordering::SeqCst);
    link(&new, &mine[0]).await;
    new.account.mailbox_sync_now().await.unwrap();
    let all: Vec<&Fixture> = mine.iter().chain([&new]).collect();
    // A list with a new device is a question on the other old ones. Until the person answers it they give
    // nothing, and what they tried to send is held.
    for (other, key) in mine.iter().zip(&keys).skip(1) {
        confirms_the_list(other).await;
        other.account.messages().retry_send(*key).await.unwrap();
    }
    settle!(all.iter().copied(), {
        let mut shown = true;
        for f in &all {
            for key in &keys {
                shown = shown && has(f, *key).await;
            }
        }
        shown
    });
    online(&b1).await;
    for f in &all {
        link(f, &b1).await;
    }
    let everyone: Vec<&Fixture> = all.iter().copied().chain([&b1]).collect();
    settle!(everyone.iter().copied(), {
        let mut there = true;
        for (f, key) in mine.iter().zip(&keys) {
            there = there && has(&b1, *key).await && delivery(f, *key).await == DeliveryState::Delivered;
        }
        there
    });
    assert_eq!(page(&b1, conv).await.len(), keys.len());
}

#[tokio::test]
async fn while_the_contact_is_off() {
    with_the_contact_off(&[A1]).await;
}

#[tokio::test]
async fn while_the_contact_is_off_and_two_devices_write() {
    with_the_contact_off(&[A1, A2]).await;
}

/// A2 revokes the new device before A1, which linked it, has found the list with it.
#[tokio::test]
async fn a_device_revoked_before_its_link_is_finished_gets_no_text() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let new = approve(&a1, &net, Misses::NewList).await;
    let out = installation(&new).await;
    let waits = async || mailbox(&a1).await.cursors.iter().any(|(device, _)| *device == out);
    assert!(waits().await);
    off(&a1, &[&a2, &b1, &new]).await;
    net.misses.store(false, Ordering::SeqCst);
    confirms_the_list(&a2).await;
    assert_eq!(a2.view().await.devices.len(), 3);
    a2.account.revoke_device(out).await.unwrap();
    settled(&a2).await;
    online(&a1).await;
    for f in [&a2, &b1, &new] {
        link(&a1, f).await;
    }
    confirms_the_list(&a1).await;
    let all = [&a1, &a2, &b1, &new];
    settle!(all, !waits().await);
    let _ = new.account.mailbox_sync_now().await;
    let key = delivered(&b1, &a1, &[&a2, &new], 5).await;
    settle!(all, has(&a2, key).await);
    quiet(&all).await;
    let page = new.account.messages().load_messages(conv, None, 50).await;
    assert!(page.map_or(true, |p| p.items.is_empty()));
}

/// The new device has the keys, and then my list changes in another way, so that the link cannot be
/// finished any more. The log of the old device keeps nothing for it.
#[tokio::test]
async fn a_link_that_cannot_be_finished_keeps_no_texts() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let new = approve(&a1, &net, Misses::All).await;
    let out = installation(&new).await;
    assert!(mailbox(&a1).await.cursors.iter().any(|(device, _)| *device == out));
    off(&a2, &[&a1, &b1]).await;
    publish(&net, A, &record(A, &[A1], 5));
    net.misses.store(false, Ordering::SeqCst);
    a1.account.refresh_record(a1.peer).await.unwrap();
    settle!([&a1, &b1], mailbox(&a1).await.cursors.is_empty());
    b1.account.refresh_record(a1.peer).await.unwrap();
    delivered(&b1, &a1, &[], 5).await;
    pass(&[&a1, &b1], 20).await;
    a1.clock.advance_monotonic_ms(3_600_000);
    settle!([&a1], mailbox(&a1).await.entries.is_empty());
    let _ = conv;
}

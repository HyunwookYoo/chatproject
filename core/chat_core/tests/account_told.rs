#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Own devices tell each other about a new list (M3 5.1, 2027-01-01). A1 is the phone, A2 the PC that
//! revokes it. From then on every lookup answers "nothing", as the DHT did on 2027-01-01.
include!("support/contact_network.rs");
use chat_core::account::{AccountPhase, PublicationState, RevokeIntent};
use std::time::Instant;

/// Waits at real speed until `done`, and returns how long that took.
async fn real_time(what: &str, devices: &[&Fixture], done: impl AsyncFn() -> bool) -> Duration {
    let start = Instant::now();
    let mut last = start;
    while !done().await {
        assert!(start.elapsed() < Duration::from_secs(15), "{what}: still not after 15 s");
        tokio::time::sleep(Duration::from_millis(50)).await;
        let passed = last.elapsed().as_millis() as u64;
        last = Instant::now();
        for d in devices {
            d.clock.advance_monotonic_ms(passed);
        }
    }
    println!("{what}: {} ms", start.elapsed().as_millis());
    start.elapsed()
}
async fn is_left_out(f: &Fixture) -> bool {
    f.view().await.publication.left_out
}
/// The devices that `f` marks as gone.
async fn marks(f: &Fixture) -> Vec<Installation> {
    f.view().await.publication.gone.iter().map(|g| g.installation_id).collect()
}
async fn sessions(f: &Fixture) -> usize {
    f.account.mls_test_sessions().await.unwrap().1.len()
}
/// A2 revokes A1. `seen`: a lookup of A2 found the new list before they all miss it.
async fn revoke(a2: &Fixture, net: &Backend, seen: bool) {
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    if seen {
        a2.account.refresh_record(a2.peer).await.unwrap();
    }
    net.misses.store(true, Ordering::SeqCst);
    let state = a2.view().await.publication.state;
    assert_eq!(state, if seen { PublicationState::Observed } else { PublicationState::Pending });
}
/// The phone knows, and nobody else has anything to ask.
async fn only_the_phone_is_out(a1: &Fixture, others: &[&Fixture]) {
    let view = a1.view().await;
    assert_eq!(view.phase, AccountPhase::Conflict);
    let list = view.publication.conflict.unwrap();
    assert!(list.devices.iter().all(|d| d.installation_id != id_of(A1)));
    assert_eq!(sessions(a1).await, 0);
    for f in others {
        let view = f.view().await;
        assert!(!view.publication.left_out && view.publication.conflict.is_none());
        assert!(view.remote_records.iter().all(|r| r.conflict.is_none()));
        assert!(!reaches(f, A1).await);
    }
}

#[tokio::test]
async fn a_connected_phone_learns_within_seconds_that_it_was_revoked() {
    for seen in [false, true] {
        let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
        let (a1, a2) = (a.remove(0), a.remove(0));
        revoke(&a2, &net, seen).await;
        let took = real_time("connected", &[&a1, &a2, &b1], async || is_left_out(&a1).await).await;
        assert!(took < Duration::from_secs(8), "{took:?}");
        only_the_phone_is_out(&a1, &[&a2, &b1]).await;
        // The contact goes on with the PC.
        text(&a2, &b1, 1, &[]).await;
        text(&b1, &a2, 2, &[]).await;

        // The phone can go, and is linked again as a new one (`account_erase.rs`).
        a1.slot.erase_account(None, &a1.bus).await.unwrap();
        assert!(a1._dir.path().join("account.erase").exists());
        // The erase ended the SQL thread that this would stop.
        std::mem::forget(a1._sql);
    }
}

#[tokio::test]
async fn a_phone_that_was_off_learns_it_when_it_meets_the_pc() {
    for seen in [false, true] {
        let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
        let (a1, a2) = (a.remove(0), a.remove(0));
        let phone = stop(a1);
        revoke(&a2, &net, seen).await;
        let a1 = start_as(A, phone, net.clone()).await;
        assert!(!is_left_out(&a1).await);
        link(&a1, &a2).await;
        a1.account.mailbox_sync_now().await.unwrap();
        let took = real_time("came back", &[&a1, &a2, &b1], async || is_left_out(&a1).await).await;
        assert!(took < Duration::from_secs(8), "{took:?}");
        only_the_phone_is_out(&a1, &[&a2, &b1]).await;
    }
}

/// The tablet A3 is connected when the PC revokes the phone. It has a mark, and the PC has none.
#[tokio::test]
async fn a_third_device_that_is_connected_has_nothing_to_ask() {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    revoke(&a2, &net, false).await;
    let all = [&a1, &a2, &a3, &b1];
    real_time("one of three", &all, async || is_left_out(&a1).await).await;
    only_the_phone_is_out(&a1, &[&a2, &a3, &b1]).await;
    let tombstones = a3.view().await.publication.tombstones;
    assert_eq!(tombstones.iter().map(|t| t.target_installation).collect::<Vec<_>>(), [id_of(A1)]);
    meet(&a2, &a3).await;
    only_the_phone_is_out(&a1, &[&a2, &a3, &b1]).await;
    assert_eq!(marks(&a3).await, [id_of(A1)]);
    assert!(marks(&a2).await.is_empty());
    let a3 = restarted(A, a3, &net, &[&a2]).await;
    let gone = a3.view().await.publication.gone;
    assert_eq!(gone.iter().map(|g| g.installation_id).collect::<Vec<_>>(), [id_of(A1)]);
    a3.account.dismiss_gone_devices(gone).await.unwrap();
    assert!(marks(&a3).await.is_empty());
}

/// The tablet A3 was off when the PC revoked the phone. It learns of the new list from the PC, takes it
/// without a question, and takes no old list from the phone.
#[tokio::test]
async fn a_third_device_that_was_off_learns_of_the_new_list_at_the_meeting() {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    let (phone, tablet) = (stop(a1), stop(a3));
    settle!([&a2], sessions(&a2).await <= 1);
    revoke(&a2, &net, true).await;
    let new = a2.view().await.publication.accepted_hash;
    let a3 = start_as(A, tablet, net.clone()).await;
    link(&a3, &a2).await;
    a3.account.mailbox_sync_now().await.unwrap();
    let took = real_time("a tablet came back", &[&a2, &a3], async || {
        a3.view().await.publication.accepted_hash == new && own_session(&a3, &a2).await
    })
    .await;
    assert!(took < Duration::from_secs(8), "{took:?}");
    assert_eq!(a3.view().await.phase, AccountPhase::Active);
    assert!(!is_left_out(&a3).await);
    assert_eq!(marks(&a3).await, [id_of(A1)]);

    // The phone comes back too. It meets the tablet with the list of before, and may learn it there.
    let a1 = start_as(A, phone, net.clone()).await;
    link(&a1, &a3).await;
    let before = (a2.view().await.publication, a3.view().await.publication);
    assert!(a1.account.connect_account(a1.peer).await.is_err());
    let after = (a2.view().await.publication, a3.view().await.publication);
    assert!(before.0 == after.0 && before.1 == after.1);
    link(&a1, &a2).await;
    let _ = a1.account.mailbox_sync_now().await;
    real_time("the phone came back", &[&a1, &a2, &a3], async || is_left_out(&a1).await).await;
    assert!(a2.view().await.publication == before.0 && a3.view().await.publication == before.1);

    // No lookup finds the list. The tablet is one of the two.
    link(&a3, &b1).await;
    text(&a3, &b1, 1, &[&a2]).await;
    text(&b1, &a3, 2, &[&a2]).await;
    only_the_phone_is_out(&a1, &[&a2, &a3, &b1]).await;
    assert!(a2.view().await.publication == before.0);
}

/// On a real network the put of the list takes seconds, and the notice waits for a device whose link is
/// lost. The phone waits for neither.
#[tokio::test]
async fn a_phone_learns_it_before_the_notice_and_the_put_are_over() {
    for (lost, put) in [(false, 3), (false, 10), (true, 0)] {
        let (mut a, _b1, net, _conv) = accounts(&[A1, A2, A3], &[B1]).await;
        let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
        meet(&a2, &a3).await;
        meet(&a2, &a1).await;
        if lost {
            a2.account.mailbox_test_mute(id_of(A3)).await.unwrap();
        }
        *net.put_takes.lock().unwrap() = Duration::from_secs(put);
        let start = Instant::now();
        let revoke = async {
            let _ = a2.account.revoke_device(id_of(A1)).await;
            start.elapsed()
        };
        let learn = async {
            // The lookup of the revoke goes before.
            tokio::time::sleep(Duration::from_millis(50)).await;
            net.misses.store(true, Ordering::SeqCst);
            real_time("before the put", &[&a1, &a2, &a3], async || is_left_out(&a1).await).await;
            start.elapsed()
        };
        let (revoked, learned) = tokio::join!(revoke, learn);
        println!("link lost {lost}, put {put} s: the revoke took {revoked:?}, the phone knew after {learned:?}");
        assert!(revoked > Duration::from_millis(2_900) && learned < Duration::from_millis(2_500), "{learned:?}");
        assert!(!reaches(&a2, A1).await && sessions(&a1).await == 0);
    }
}

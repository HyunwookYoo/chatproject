#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A revoke reaches the network whatever happens to the other own devices (M3 5.1, 2027-01-01). A1 is the
//! phone that is revoked, A2 the PC that revokes it, A3 a tablet that is lost at that moment.
include!("support/contact_network.rs");
use chat_core::account::PublicationState;
use std::time::Instant;

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
/// What the put may take after a device did not answer the notice.
const SOON: Duration = Duration::from_secs(7);

/// Lists that are good for a week, as those of the app are.
fn week(account: u8, devices: &[u8], at: u64, seq: u64) -> SignedPacket {
    packet(account, devices, account, at, at + 7 * DAY, seq)
}
async fn of_a(seeds: &[u8]) -> (Vec<Fixture>, Fixture, Arc<Backend>) {
    let (ra, rb) = (week(A, seeds, NOW, NOW * 1_000_000), week(B, &[B1], NOW, NOW * 1_000_000));
    let (a, b1, net, _conv) = accounts_with(seeds, ra, rb).await;
    net.keeps_newest.store(true, Ordering::SeqCst);
    (a, b1, net)
}
/// The devices that the network lists for A.
fn listed(net: &Backend, now: u64) -> Vec<Installation> {
    let packet = net.packets.lock().unwrap()[&peer_of(A)].clone();
    let record = chat_core::account::parse_record(&packet, peer_of(A), now).unwrap();
    record.devices.iter().map(|d| d.installation_id).collect()
}
fn ids(seeds: &[u8]) -> Vec<Installation> {
    let mut ids: Vec<_> = seeds.iter().map(|s| id_of(*s)).collect();
    ids.sort();
    ids
}
async fn until(what: &str, done: impl AsyncFn() -> bool) {
    let start = Instant::now();
    while !done().await {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}: still not after 20 s");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
async fn mute(f: &Fixture, other: u8) {
    f.account.mailbox_test_mute(id_of(other)).await.unwrap();
}
/// The next thing that `f` would store is not stored, and it closes: the notice is lost.
async fn breaks(f: &Fixture) {
    f.account.storage_test_fixture().fault(chat_core::storage_fixture::CommitFault::BeforeCommit).await;
}
async fn knows(f: &Fixture) -> Vec<Installation> {
    f.view().await.publication.tombstones.iter().map(|t| t.target_installation).collect()
}
/// The devices that `f` marks as gone.
async fn marks(f: &Fixture) -> Vec<Installation> {
    f.view().await.publication.gone.iter().map(|g| g.installation_id).collect()
}
async fn no_question(f: &Fixture) {
    let view = f.view().await.publication;
    assert!(view.conflict.is_none() && view.state != PublicationState::Conflict, "{:?}", view.state);
}
/// The PC revokes the phone while the put fails and the tablet does not answer. That leaves the account as
/// an app from before this rule left it: the list waits, with the notice to the tablet.
async fn stuck() -> (Fixture, Fixture, Fixture, Arc<Backend>) {
    let (mut a, b1, net) = of_a(&[A1, A2, A3]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    mute(&a2, A3).await;
    *net.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
    a2.account.revoke_device(id_of(A1)).await.unwrap_err();
    assert_eq!(a2.view().await.publication.pending_notifications.len(), 1);
    stop(a1);
    *net.publish_error.lock().unwrap() = None;
    (a2, a3, b1, net)
}

/// The tablet never comes back. The list is out at once, the tablet can be revoked as well, and the PC
/// still reaches its contact after the old lists ran out.
#[tokio::test]
async fn a_device_lost_for_good_does_not_hold_up_a_revoke() {
    let (mut a, b1, net) = of_a(&[A1, A2, A3]).await;
    let (_a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    mute(&a2, A3).await;
    let start = Instant::now();
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    assert!(start.elapsed() < SOON);
    assert_eq!(listed(&net, NOW), ids(&[A2, A3]));
    stop(a3);
    b1.account.refresh_record(a2.peer).await.unwrap();
    assert!(!reaches(&b1, A1).await);

    a2.account.revoke_device(id_of(A3)).await.unwrap();
    assert_eq!(listed(&net, NOW), ids(&[A2]));
    a2.account.refresh_record(a2.peer).await.unwrap();
    assert_eq!(a2.view().await.publication.state, PublicationState::Observed);

    let later = NOW + 8 * DAY;
    let (a2, b1) = (stop(a2), stop(b1));
    let a2 = start_as_at(A, a2, net.clone(), later).await;
    let b1 = start_as_at(B, b1, net.clone(), later).await;
    until("the PC renewed", async || a2.view().await.publication.state == PublicationState::Pending).await;
    a2.account.refresh_record(a2.peer).await.unwrap();
    b1.account.refresh_record(b1.peer).await.unwrap();
    link(&a2, &b1).await;
    a2.account.connect_account(b1.peer).await.unwrap();
    text(&a2, &b1, 1, &[]).await;
    text(&b1, &a2, 2, &[]).await;
}

/// The tablet comes back after the list is out. It goes on by itself, and marks the phone until the person
/// closes that. The PC, where the person took the phone out, has no mark.
#[tokio::test]
async fn a_device_that_comes_back_learns_of_the_revoke() {
    for (after, misses) in [(HOUR, false), (HOUR, true), (DAY, false), (DAY, true), (8 * DAY, false)] {
        println!("after {} h, lookups find nothing: {misses}", after / HOUR);
        let (mut a, b1, net) = of_a(&[A1, A2, A3]).await;
        let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
        breaks(&a3).await;
        a2.account.revoke_device(id_of(A1)).await.unwrap();
        let tablet = stop(a3);
        stop(a1);
        a2.account.refresh_record(a2.peer).await.unwrap();
        assert_eq!(a2.view().await.publication.state, PublicationState::Observed);
        let now = NOW + after;
        a2.clock.set_unix_seconds(now);
        b1.clock.set_unix_seconds(now);
        a2.account.refresh_record(a2.peer).await.unwrap();
        b1.account.refresh_record(b1.peer).await.unwrap();
        b1.account.refresh_record(a2.peer).await.unwrap();

        net.misses.store(misses, Ordering::SeqCst);
        let a3 = start_as_at(A, tablet, net.clone(), now).await;
        link(&a3, &a2).await;
        link(&a3, &b1).await;
        link(&a2, &b1).await;
        let _ = a3.account.mailbox_sync_now().await;
        let start = Instant::now();
        until("the tablet goes on", async || {
            for f in [&a2, &a3, &b1] {
                f.clock.advance_monotonic_ms(50);
            }
            no_question(&a3).await;
            a3.view().await.devices.len() == 2 && own_session(&a3, &a2).await
        })
        .await;
        println!("  the tablet went on after {:?}", start.elapsed());
        assert!(!a3.view().await.publication.left_out);
        text(&a3, &b1, 1, &[&a2]).await;
        text(&b1, &a3, 2, &[&a2]).await;
        assert!(!reaches(&a3, A1).await);
        assert_eq!(listed(&net, now), ids(&[A2, A3]));
        assert!(marks(&a2).await.is_empty());

        // The mark is there after a restart too, until the person closes it.
        let a3 = start_as_at(A, stop(a3), net.clone(), now).await;
        let gone = a3.view().await.publication.gone;
        assert_eq!(gone.len(), 1);
        assert_eq!((gone[0].installation_id, gone[0].at), (id_of(A1), now));
        a3.account.dismiss_gone_devices(gone).await.unwrap();
        let a3 = start_as_at(A, stop(a3), net.clone(), now).await;
        assert!(marks(&a3).await.is_empty());
        let _ = a3.account.refresh_record(a3.peer).await;
        assert!(marks(&a3).await.is_empty());
        for f in [&a2, &a3] {
            no_question(f).await;
        }
    }
}

/// The PC revoked the phone while the tablet and the contact were off. Who has the phone signs a list of
/// the phone and the tablet above that. Decided on 2027-01-02: the tablet goes on with it, and the mark
/// names the PC. The person looks, and takes the phone out on the tablet. Then it stays out.
#[tokio::test]
async fn a_lost_phone_that_takes_the_pc_out_leaves_a_mark() {
    let (mut a, b1, net) = of_a(&[A1, A2, A3]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    let (phone, tablet, contact) = (stop(a1), stop(a3), stop(b1));
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    a2.account.refresh_record(a2.peer).await.unwrap();
    assert_eq!(listed(&net, NOW), ids(&[A2, A3]));

    // The phone stays in a network of its own, where it does not learn that it is out.
    let own = Arc::new(Backend::default());
    publish(&own, A, &week(A, &[A1, A2, A3], NOW, NOW * 1_000_000));
    let now = NOW + 60;
    let a1 = start_as_at(A, phone, own.clone(), now).await;
    a1.account.refresh_record(a1.peer).await.unwrap();
    a1.account.revoke_device(id_of(A2)).await.unwrap();
    let list = own.packets.lock().unwrap()[&peer_of(A)].clone();
    publish(&net, A, &list);
    assert_eq!(listed(&net, now), ids(&[A1, A3]));

    let a3 = start_as_at(A, tablet, net.clone(), now).await;
    until("the tablet takes the list", async || a3.view().await.devices.len() == 2).await;
    no_question(&a3).await;
    assert_eq!(marks(&a3).await, [id_of(A2)]);

    a3.account.refresh_record(a3.peer).await.unwrap();
    a3.account.revoke_device(id_of(A1)).await.unwrap();
    assert_eq!(listed(&net, now), ids(&[A3]));
    assert_eq!(marks(&a3).await, [id_of(A2)], "the phone went out here");
    a3.account.refresh_record(a3.peer).await.unwrap();
    // The phone signs its list once more.
    publish(&net, A, &week(A, &[A1, A3], now, (now + 60) * 1_000_000));
    a3.account.refresh_record(a3.peer).await.unwrap_err();
    assert_eq!(a3.view().await.devices.len(), 1);
    assert!(!reaches(&a3, A1).await);
    let b1 = start_as_at(B, contact, net.clone(), now).await;
    link(&a3, &b1).await;
    assert!(!reaches(&b1, A1).await);
}

/// The person took the lost phone out on the PC and linked a new one. The tablet comes back and asks about
/// the new phone. Before the person answers, who has the lost phone signs a list of it and the tablet above
/// that. The tablet still asks, after many looks and a restart, and has no session with the lost phone.
#[tokio::test]
async fn a_lost_phone_does_not_answer_the_question_of_the_tablet() {
    const NEW: u8 = 21;
    let (mut a, _b1, net) = of_a(&[A1, A2, A3]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    let (phone, _pc, tablet) = (stop(a1), stop(a2), stop(a3));
    let now = NOW + 60;
    publish(&net, A, &week(A, &[A2, A3, NEW], now, now * 1_000_000));
    let a3 = start_as_at(A, tablet, net.clone(), now).await;
    let asks = async |f: &Fixture, devices: &[u8]| {
        let list = f.view().await.publication;
        list.state == PublicationState::Conflict
            && list.conflict.is_some_and(|c| c.devices.iter().map(|d| d.installation_id).collect::<Vec<_>>() == ids(devices))
    };
    until("the tablet asks", async || asks(&a3, &[A2, A3, NEW]).await).await;

    let list = week(A, &[A1, A3], now, (now + 1) * 1_000_000);
    publish(&net, A, &list);
    let own = Arc::new(Backend::default());
    publish(&own, A, &list);
    let a1 = start_as_at(A, phone, own, now).await;
    let mut a3 = a3;
    for round in 0..3 {
        for _ in 0..3 {
            a3.account.refresh_record(a3.peer).await.unwrap_err();
            link(&a1, &a3).await;
            let _ = a1.account.mailbox_sync_now().await;
            pass(&[&a1, &a3], 5).await;
            assert!(asks(&a3, &[A1, A3]).await, "round {round}");
            let (_, sessions) = a3.account.mls_test_sessions().await.unwrap();
            assert!(sessions.iter().all(|(id, _)| *id != id_of(A1)), "round {round}");
        }
        a3 = start_as_at(A, stop(a3), net.clone(), now).await;
    }
    assert!(marks(&a3).await.is_empty());
}

/// Only the answer of the tablet is lost. It knows of the revoke and has nothing to ask.
#[tokio::test]
async fn a_device_whose_answer_was_lost_has_nothing_to_ask() {
    let (mut a, _b1, net) = of_a(&[A1, A2, A3]).await;
    let (_a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    mute(&a2, A3).await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    assert_eq!(listed(&net, NOW), ids(&[A2, A3]));
    assert_eq!(a2.view().await.publication.pending_notifications.len(), 1);
    let a3 = restarted(A, a3, &net, &[&a2]).await;
    assert_eq!(knows(&a3).await, [id_of(A1)]);
    a2.account.refresh_record(a2.peer).await.unwrap();
    let new = a2.view().await.publication;
    assert_eq!((new.state, new.pending_count), (PublicationState::Observed, 0));
    meet(&a3, &a2).await;
    settle!([&a2, &a3], a3.view().await.publication.accepted_hash == new.accepted_hash);
    no_question(&a3).await;
}

/// Two devices are lost, and one is there. It is told, and the two cost the time of one.
#[tokio::test]
async fn several_lost_devices_cost_the_time_of_one() {
    const A4: u8 = 204;
    const A5: u8 = 205;
    let (mut a, _b1, net) = of_a(&[A1, A2, A3, A4, A5]).await;
    let (_a1, a2) = (a.remove(0), a.remove(0));
    mute(&a2, A3).await;
    mute(&a2, A4).await;
    let start = Instant::now();
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    assert!(start.elapsed() < SOON);
    assert_eq!(listed(&net, NOW), ids(&[A2, A3, A4, A5]));
    assert_eq!(knows(&a[2]).await, [id_of(A1)]);
}

#[tokio::test]
async fn an_ordinary_revoke_is_out_within_a_second() {
    let (mut a, _b1, net) = of_a(&[A1, A2, A3]).await;
    let (_a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    let start = Instant::now();
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
    assert_eq!(listed(&net, NOW), ids(&[A2, A3]));
    assert!(a2.view().await.publication.pending_notifications.is_empty());
    assert_eq!(a3.view().await.publication.tombstones.len(), 1);
}

/// The account was stuck before the app was updated. The new app starts, and nobody does anything.
/// `renewed`: a device that does not know of the revoke renewed the old list meanwhile, with the number of
/// an app of today or by the clock, as an older app does.
#[tokio::test]
async fn an_account_that_is_stuck_gets_out_of_it_by_itself() {
    let renewal = |now| NOW * 1_000_000 + (now - NOW);
    for (after, renewed) in [(HOUR, None), (DAY, Some(false)), (DAY, Some(true)), (8 * DAY, None), (8 * DAY, Some(false))] {
        println!("stuck for {} h, renewed by the clock: {renewed:?}", after / HOUR);
        let (a2, _a3, b1, net) = stuck().await;
        let pc = stop(a2);
        let now = NOW + after;
        if let Some(by_clock) = renewed {
            let at = now - HOUR / 2;
            let seq = if by_clock { at * 1_000_000 } else { renewal(at) };
            publish(&net, A, &week(A, &[A1, A2, A3], at, seq));
        }
        b1.clock.set_unix_seconds(now);
        let a2 = start_as_at(A, pc, net.clone(), now).await;
        until("the list is out", async || listed(&net, now) == ids(&[A2, A3])).await;
        no_question(&a2).await;
        // Found, a list that is a day old is renewed.
        for _ in 0..2 {
            a2.account.refresh_record(a2.peer).await.unwrap();
        }
        let view = a2.view().await.publication;
        assert_eq!((view.state, view.pending_count), (PublicationState::Observed, 0));
        b1.account.refresh_record(b1.peer).await.unwrap();
        b1.account.refresh_record(a2.peer).await.unwrap();
        link(&a2, &b1).await;
        text(&a2, &b1, 1, &[]).await;
        // The tablet is gone for good.
        a2.account.revoke_device(id_of(A3)).await.unwrap();
        assert_eq!(listed(&net, now), ids(&[A2]));
    }
}

/// The network refuses the put: a node has a list with a higher number, which the lookups after it miss.
/// The PC signs the revoke again above its old number, so it goes out without the person. `times`: how many
/// puts are refused. `restart`: the app starts again after each.
#[tokio::test]
async fn a_refused_revoke_goes_out_by_itself() {
    let old = week(A, &[A1, A2, A3], NOW, NOW * 1_000_000);
    let below = week(A, &[A1, A2, A3], NOW + 1, NOW * 1_000_000 + 1);
    let above = week(A, &[A1, A2, A3], NOW + 1, (NOW + 60) * 1_000_000);
    for (what, found) in [("below", Some(&below)), ("above", Some(&above)), ("accepted", Some(&old)), ("nothing", None)] {
        for (times, restart) in [(1, false), (2, false), (2, true)] {
            println!("{what}, refused {times} times, restart {restart}");
            let (mut a, _b1, net) = of_a(&[A1, A2, A3]).await;
            let (_a1, mut a2, _a3) = (a.remove(0), a.remove(0), a.remove(0));
            *net.publish_error.lock().unwrap() = Some(ErrorCode::RecordConflict);
            a2.account.revoke_device(id_of(A1)).await.unwrap_err();
            if let Some(found) = found {
                publish(&net, A, found);
            }
            net.misses.store(found.is_none(), Ordering::SeqCst);
            for _ in 1..times {
                if restart {
                    a2 = start_as(A, stop(a2), net.clone()).await;
                }
                let _ = a2.account.refresh_record(a2.peer).await;
                assert_eq!(a2.view().await.publication.state, PublicationState::Conflict);
            }
            *net.publish_error.lock().unwrap() = None;
            if restart {
                a2 = start_as(A, stop(a2), net.clone()).await;
            } else {
                a2.account.refresh_record(a2.peer).await.unwrap();
            }
            until("the list is out", async || listed(&net, NOW) == ids(&[A2, A3])).await;
            no_question(&a2).await;
            net.misses.store(false, Ordering::SeqCst);
            a2.account.refresh_record(a2.peer).await.unwrap();
            let view = a2.view().await.publication;
            assert_eq!((view.state, view.pending_count), (PublicationState::Observed, 0));
        }
    }
}

/// The app ends, or is suspended, while the notice or the put is out. The list goes out at the next start.
#[tokio::test]
async fn a_revoke_that_is_cut_off_goes_on_at_the_next_start() {
    for (what, suspend) in [("notice", false), ("put", false), ("notice", true), ("put", true)] {
        println!("{what}, suspend {suspend}");
        let (mut a, _b1, net) = of_a(&[A1, A2, A3]).await;
        let (_a1, a2, _a3) = (a.remove(0), a.remove(0), a.remove(0));
        if what == "notice" {
            mute(&a2, A3).await;
        } else {
            *net.put_takes.lock().unwrap() = Duration::from_secs(9);
        }
        let handle = a2.account.clone();
        let revoke = tokio::spawn(async move { handle.revoke_device(id_of(A1)).await });
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        assert!(!revoke.is_finished());
        assert_eq!(listed(&net, NOW).len(), 3);
        *net.put_takes.lock().unwrap() = Duration::ZERO;
        let a2 = if suspend {
            a2.account.request_suspend();
            lifecycle_idle_handle(&a2.account).await;
            revoke.await.unwrap().unwrap_err();
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(listed(&net, NOW).len(), 3, "put while suspended");
            a2.account.request_resume();
            lifecycle_idle_handle(&a2.account).await;
            a2
        } else {
            revoke.abort();
            let _ = revoke.await;
            start_as(A, stop(a2), net.clone()).await
        };
        until("the list is out", async || listed(&net, NOW) == ids(&[A2, A3])).await;
        no_question(&a2).await;
    }
}

/// Two own devices revoke at the same moment. Neither answers the other's notice while its own is out. The
/// same device: nobody has anything to ask. Two devices: the person confirms, as the spec has it for two
/// changes at once, and both are out.
#[tokio::test]
async fn two_devices_revoke_at_once() {
    const A4: u8 = 204;
    for other in [A1, A4] {
        let (mut a, _b1, net) = of_a(&[A1, A2, A3, A4]).await;
        let (_a1, a2, a3, _a4) = (a.remove(0), a.remove(0), a.remove(0), a.remove(0));
        let (one, two) = tokio::join!(a2.account.revoke_device(id_of(A1)), a3.account.revoke_device(id_of(other)));
        assert!(one.is_ok() || two.is_ok());
        for _ in 0..4 {
            for f in [&a2, &a3] {
                let _ = f.account.refresh_record(f.peer).await;
                if let Some(list) = f.view().await.publication.conflict_hash {
                    assert_ne!(other, A1, "nothing to ask");
                    f.account.confirm_record_conflict(list).await.unwrap();
                }
            }
        }
        for f in [&a2, &a3] {
            no_question(f).await;
        }
        assert_eq!(listed(&net, NOW), if other == A1 { ids(&[A2, A3, A4]) } else { ids(&[A2, A3]) });
    }
}

#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! The number of a list (M3 5.1, 2026-12-31): one that was only renewed stays below every later change, so an
//! own device that was off cannot put its old list above the newer one. The renewals of healthy devices go on.
include!("support/contact_network.rs");
use chat_core::account::{AccountPhase, PairDirection, PairPhase, PublicationState, parse_record, record_hash};

const HOUR: u64 = 3600;
const DAY: u64 = 24 * HOUR;
const WEEK: u64 = 7 * DAY;

/// A's list as a change signs it at `at`, and as the app before 2026-12-31 also renewed it. It is good for 7 days.
fn listed(devices: &[u8], at: u64) -> SignedPacket {
    packet(A, devices, A, at, at + WEEK, at * 1_000_000)
}
fn number(packet: &SignedPacket) -> u64 {
    packet.timestamp().as_u64()
}
fn issued(packet: &SignedPacket, now: u64) -> u64 {
    parse_record(packet, peer_of(A), now).unwrap().issued_at
}
fn puts(net: &Backend) -> Vec<SignedPacket> {
    net.publishes.lock().unwrap().iter().filter(|p| p.as_bytes()[..32] == peer_of(A).0).cloned().collect()
}
fn held(net: &Backend) -> SignedPacket {
    net.packets.lock().unwrap().get(&peer_of(A)).cloned().unwrap()
}
fn forget(net: &Backend) {
    net.packets.lock().unwrap().remove(&peer_of(A));
}
async fn accepts(f: &Fixture, list: &SignedPacket) -> bool {
    let publication = f.view().await.publication;
    publication.state == PublicationState::Observed && publication.accepted_hash == Some(record_hash(list))
}
async fn asks_about(f: &Fixture, list: &SignedPacket) -> bool {
    f.view().await.publication.conflict_hash == Some(record_hash(list))
}
/// The list of A that the contact goes by.
async fn contact_has(contact: &Fixture) -> Option<[u8; 32]> {
    let view = contact.view().await;
    view.remote_records.iter().find(|r| r.peer == peer_of(A)).map(|r| r.accepted_hash)
}
/// A2 accepted `old`, signed at `NOW`, and is off.
async fn away_with(old: &SignedPacket) -> tempfile::TempDir {
    stop(device(A, A2, old, &backend(&[(A, old.clone())])).await)
}
/// The device is opened at `now` for a moment: it looks, puts what it has to put, and finds that.
async fn opened(dir: tempfile::TempDir, now: u64, net: &Arc<Backend>) -> tempfile::TempDir {
    let f = start_as_at(A, dir, net.clone(), now).await;
    settle!([] as [&Fixture; 0], {
        let _ = f.account.refresh_record(f.peer).await;
        f.view().await.publication.state == PublicationState::Observed
    });
    stop(f)
}
/// Links a new device to the account of `old`, as its user does (`contact_new_device.rs`).
async fn link_new_device(old: &Fixture, net: &Arc<Backend>) -> Fixture {
    let new = start_as_at(A, tempfile::tempdir().unwrap(), net.clone(), old.clock.unix_seconds()).await;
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

/// The list changed a minute after A2 last saw it. For days no lookup finds the newer list, only nothing or the
/// old one. Then A2 meets the newer one on the network, whose nodes refuse A2's. It asks about it, but
/// takes one that is good and only lost a device.
#[tokio::test]
async fn an_old_list_never_goes_above_the_newer_one() {
    for away in [22 * HOUR, DAY, 5 * DAY, 8 * DAY, 30 * DAY] {
        for (before, after) in [([A1, A2].as_slice(), [A1, A2, A3].as_slice()), (&[A1, A2, A3], &[A1, A2])] {
            for finds_old in [false, true] {
                let case = format!("{} h, {} to {} devices, {finds_old}", away / HOUR, before.len(), after.len());
                let (old, new) = (listed(before, NOW), listed(after, NOW + 60));
                let net = if finds_old { backend(&[(A, old.clone())]) } else { Arc::new(Backend::default()) };
                let mut dir = away_with(&old).await;
                for day in 0..4 {
                    dir = opened(dir, NOW + away + day * DAY, &net).await;
                }
                let now = NOW + away + 4 * DAY;
                for put in puts(&net) {
                    assert!(number(&put) < number(&new), "{case}");
                }
                assert!(parse_record(&held(&net), peer_of(A), now).unwrap().expires_at > now, "{case}");

                let a2 = start_as_at(A, dir, net.clone(), now).await;
                settle!([&a2], accepts(&a2, &held(&net)).await && issued(&held(&net), now) == now);
                net.keeps_newest.store(true, Ordering::SeqCst);
                publish(&net, A, &new);
                a2.clock.advance_seconds(HOUR).unwrap();
                let now = now + HOUR;
                if after.len() < before.len() && now < NOW + 60 + WEEK {
                    // It takes the list and renews it.
                    settle!([] as [&Fixture; 0], accepts(&a2, &held(&net)).await && issued(&held(&net), now) == now);
                    assert_eq!(a2.view().await.devices.len(), after.len(), "{case}");
                    continue;
                }
                settle!([] as [&Fixture; 0], asks_about(&a2, &new).await);
                assert_eq!(held(&net).as_bytes(), new.as_bytes(), "{case}");
            }
        }
    }
}

/// Two own devices, both on. Each day the list is renewed, and both sign the same bytes in the same second.
#[tokio::test]
async fn devices_that_are_on_renew_the_list_daily() {
    let first = listed(&[A1, A2], NOW);
    let net = backend(&[(A, first.clone())]);
    net.keeps_newest.store(true, Ordering::SeqCst);
    let (a1, a2) = (device(A, A1, &first, &net).await, device(A, A2, &first, &net).await);
    let mut last = first;
    for day in 1..=10 {
        for f in [&a1, &a2] {
            f.clock.advance_seconds(DAY).unwrap();
        }
        let now = NOW + day * DAY;
        settle!([] as [&Fixture; 0], {
            let list = held(&net);
            issued(&list, now) == now && accepts(&a1, &list).await && accepts(&a2, &list).await
        });
        let list = held(&net);
        assert!(number(&list) > number(&last), "day {day}");
        for put in puts(&net).iter().filter(|p| issued(p, now) == now) {
            assert_eq!(put.as_bytes(), list.as_bytes(), "day {day}");
        }
        last = list;
    }
}

/// Two own devices are never on together and never find what the other one put. The contact takes each renewal.
#[tokio::test]
async fn devices_that_renew_in_turns_outrank_each_other() {
    let first = listed(&[A1, A2], NOW);
    let net = backend(&[(A, first.clone())]);
    let mut dirs = [A1, A2].map(|_| None);
    for (dir, seed) in dirs.iter_mut().zip([A1, A2]) {
        *dir = Some(stop(device(A, seed, &first, &net).await));
    }
    let b1 = device(B, B1, &week_record(B, &[B1]), &net).await;
    for day in 1..=8 {
        let (now, turn) = (NOW + day * DAY, day as usize % 2);
        forget(&net);
        dirs[turn] = Some(opened(dirs[turn].take().unwrap(), now, &net).await);
        b1.clock.advance_seconds(DAY).unwrap();
        settle!([] as [&Fixture; 0], b1.account.refresh_record(peer_of(A)).await.is_ok());
        assert_eq!(issued(&held(&net), now), now, "day {day}");
        assert_eq!(contact_has(&b1).await, Some(record_hash(&held(&net))), "day {day}");
    }
}

/// A1 renewed the list for 100 days and then went off for good. A2 was off all the time and finds nothing. The
/// contact takes its renewal.
#[tokio::test]
async fn a_device_that_was_off_for_long_takes_over_the_renewals() {
    let first = listed(&[A1, A2], NOW);
    let away = away_with(&first).await;
    let net = backend(&[(A, first.clone())]);
    let a1 = device(A, A1, &first, &net).await;
    let b1 = device(B, B1, &week_record(B, &[B1]), &net).await;
    for day in 1..=100 {
        a1.clock.advance_seconds(DAY).unwrap();
        b1.clock.advance_seconds(DAY).unwrap();
        settle!([] as [&Fixture; 0], {
            let _ = a1.account.refresh_record(a1.peer).await;
            let list = held(&net);
            issued(&list, NOW + day * DAY) == NOW + day * DAY && accepts(&a1, &list).await
        });
    }
    settle!([] as [&Fixture; 0], b1.account.refresh_record(peer_of(A)).await.is_ok());
    let last = held(&net);
    assert_eq!(contact_has(&b1).await, Some(record_hash(&last)));
    stop(a1);
    forget(&net);
    b1.clock.advance_seconds(HOUR).unwrap();
    opened(away, NOW + 100 * DAY + HOUR, &net).await;
    assert!(held(&net).as_bytes() != last.as_bytes());
    b1.account.refresh_record(peer_of(A)).await.unwrap();
    assert_eq!(contact_has(&b1).await, Some(record_hash(&held(&net))));
}

/// A1 with the app before 2026-12-31 renewed the list by the clock and then went off for good. A2 comes back with
/// an older copy, which the contact ignores as long as the last one is good. Then it goes by A2's renewals.
#[tokio::test]
async fn a_contact_goes_on_after_the_last_renewal_of_an_app_that_went_by_the_clock() {
    let net = Arc::new(Backend::default());
    let away = away_with(&listed(&[A1, A2], NOW)).await;
    let last = listed(&[A1, A2], NOW + 3 * DAY);
    publish(&net, A, &last);
    let b1 = device(B, B1, &week_record(B, &[B1]), &net).await;
    b1.clock.advance_seconds(3 * DAY).unwrap();
    settle!([] as [&Fixture; 0], b1.account.refresh_record(peer_of(A)).await.is_ok());
    forget(&net);
    let a2 = start_as_at(A, away, net.clone(), NOW + 5 * DAY).await;
    for day in 5..=12 {
        let now = NOW + day * DAY;
        a2.clock.set_unix_seconds(now);
        b1.clock.set_unix_seconds(now);
        settle!([&a2], !puts(&net).is_empty() && issued(&held(&net), now) == now && accepts(&a2, &held(&net)).await);
        settle!([&b1], b1.account.refresh_record(peer_of(A)).await.is_ok());
        let counts = if day < 10 { last.clone() } else { held(&net) };
        assert_eq!(contact_has(&b1).await, Some(record_hash(&counts)), "day {day}");
    }
}

/// The network refuses A2's renewal, as a node has a newer list, but A2 never finds that list. It tries once more
/// at each look. The devices with the newer list go off for good, and the network forgets it: A2's renewal goes out.
#[tokio::test]
async fn a_renewal_that_was_refused_goes_out_once_the_network_forgot_the_newer_list() {
    let away = away_with(&listed(&[A1, A2], NOW)).await;
    let now = NOW + DAY;
    let net = backend(&[(A, listed(&[A1, A2, A3], NOW + HOUR))]);
    net.keeps_newest.store(true, Ordering::SeqCst);
    net.misses.store(true, Ordering::SeqCst);
    let a2 = start_as_at(A, away, net.clone(), now).await;
    // The first put, and the one of the quick look after it.
    settle!([] as [&Fixture; 0], puts(&net).len() == 2);
    // The hourly look goes by the real clock: the test asks for it. The old list is over by the last one.
    for hours in [1, 7 * 24] {
        a2.clock.advance_seconds(hours * HOUR).unwrap();
        let before = puts(&net).len();
        assert_eq!(a2.account.refresh_record(a2.peer).await.unwrap_err().code, ErrorCode::RecordUnavailable);
        assert_eq!(puts(&net).len(), before + 1);
        let publication = a2.view().await.publication;
        assert_eq!((publication.state, publication.pending_count), (PublicationState::LocalBlocked, 0));
    }

    forget(&net);
    net.misses.store(false, Ordering::SeqCst);
    a2.clock.advance_seconds(HOUR).unwrap();
    settle!([&a2], {
        let _ = a2.account.refresh_record(a2.peer).await;
        !net.packets.lock().unwrap().is_empty() && accepts(&a2, &held(&net)).await
    });
    assert_eq!(a2.view().await.phase, AccountPhase::Active);
}

/// A2 is the only device that is ever on, and the network has forgotten the list each time it is opened. The list
/// is renewed at each opening, and is never over.
#[tokio::test]
async fn a_list_does_not_run_out_when_the_app_is_opened_now_and_then() {
    for hours in [[1, 96].as_slice(), &[48, 96, 144], &[72, 144, 216, 300], &[1, 26, 51], &[165, 330]] {
        let old = listed(&[A1, A2], NOW);
        let mut dir = away_with(&old).await;
        let net = Arc::new(Backend::default());
        let mut list = old;
        for hour in hours {
            let now = NOW + hour * HOUR;
            assert!(parse_record(&list, peer_of(A), now).unwrap().expires_at > now, "{hours:?}, over at {hour}");
            forget(&net);
            dir = opened(dir, now, &net).await;
            let due = now >= issued(&list, now) + 23 * HOUR;
            list = held(&net);
            assert_eq!(issued(&list, now) == now, due, "{hours:?}, hour {hour}");
        }
    }
}

/// With real cores and the queue server. A2 is opened every 12 h for a moment, and is off from hour 165 on. The
/// contact writes at hour 169, when the first list is over, and goes off. A2 has the text.
#[tokio::test]
async fn a_text_reaches_a_device_that_was_only_opened_for_a_moment() {
    let rb = week_record(B, &[B1]);
    let (mut a, b1, net, conv) = accounts_with(&[A2], listed(&[A1, A2], NOW), rb).await;
    let a2 = a.remove(0);
    let server = queue_server(&net);
    configure(&a2, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!(
        [&a2, &b1],
        peer_queue(&b1, conv, &a2).await.flatten().is_some()
            && peer_queue(&a2, conv, &b1).await.flatten().is_some()
            && queue_ref_deliveries_to(&a2, &b1).await == 0
            && queue_ref_deliveries_to(&b1, &a2).await == 0
    );
    let queue = active(&a2).await.remove(0);
    let mut dir = stop(a2);
    let mut at = 0;
    for hour in [1, 9].into_iter().chain((21..=165).step_by(12)) {
        b1.clock.advance_seconds((hour - at) * HOUR).unwrap();
        at = hour;
        forget(&net);
        dir = opened(dir, NOW + hour * HOUR, &net).await;
    }
    b1.clock.advance_seconds(4 * HOUR).unwrap();
    let messages = b1.account.messages();
    let key = messages.send_text(peer_of(A), MessageId([1; 16]), "text 1".into()).await.unwrap().key;
    settle!([&b1], {
        let wire = outbox(&b1, key).await.wire;
        let entries = server.stored(queue.queue_id);
        entries.iter().any(|ct| QueueEntry::open(ct, &queue.sender_secret).unwrap().frame == wire)
    });
    let _b1 = stop(b1);
    let a2 = start_as_at(A, dir, net.clone(), NOW + 176 * HOUR).await;
    configure(&a2, QUEUE_URL);
    settle!([&a2], message(&a2, key).await.is_some());
}

/// With real cores. A2 is off while A1 links C, comes back a day later and finds nothing. For a while the network
/// has only A2's old list. The contact keeps C, and texts reach it. Then the newer list is put again, and A2 asks.
#[tokio::test]
async fn a_device_linked_meanwhile_stays_in() {
    let rb = week_record(B, &[B1]);
    let (mut a, b1, net, conv) = accounts_with(&[A1, A2], listed(&[A1, A2], NOW), rb).await;
    net.keeps_newest.store(true, Ordering::SeqCst);
    let (a1, a2) = (a.remove(0), a.remove(0));
    text(&b1, &a1, 1, &[&a2]).await;
    let away = stop(a2);
    let c = link_new_device(&a1, &net).await;
    let c_id = installation(&c).await;
    link(&c, &b1).await;
    link(&c, &a1).await;
    c.account.mailbox_sync_now().await.unwrap();
    let three = [&a1, &b1, &c];
    text(&b1, &a1, 2, &[&c]).await;
    settle!(three, agreed(&c, &b1, conv).await);

    // A day on, the list is renewed.
    let now = NOW + DAY;
    for f in three {
        f.clock.advance_seconds(DAY).unwrap();
    }
    settle!(three, {
        let newest = held(&net);
        issued(&newest, now) >= now && accepts(&a1, &newest).await && accepts(&c, &newest).await
    });
    let good = held(&net);
    b1.account.refresh_record(peer_of(A)).await.unwrap();

    forget(&net);
    let a2 = start_as_at(A, away, net.clone(), now).await;
    settle!([] as [&Fixture; 0], a2.view().await.publication.state == PublicationState::Observed);
    let old = held(&net);
    assert!(number(&old) < number(&good));
    b1.account.refresh_record(peer_of(A)).await.unwrap();
    assert_eq!(contact_has(&b1).await, Some(record_hash(&good)));
    text(&b1, &a1, 3, &[&c]).await;

    let four = [&a1, &a2, &b1, &c];
    for f in three {
        f.clock.advance_seconds(HOUR).unwrap();
    }
    settle!(four, held(&net).as_bytes() == good.as_bytes());
    a2.clock.advance_seconds(HOUR).unwrap();
    settle!(four, asks_about(&a2, &good).await);
    assert_eq!(held(&net).as_bytes(), good.as_bytes());
    b1.account.refresh_record(peer_of(A)).await.unwrap();
    text(&b1, &a1, 4, &[&c]).await;
    assert!(state(&b1, conv).await.members.contains(&c_id));
}

/// With real cores. A2 comes back after a day. Its lookups miss, and the network refuses its renewal, as a node has
/// a newer list. While its own list is good, a text goes out all the same: A1 may only have renewed the list with
/// the app before 2026-12-31, or linked A3. If A1 took A2 out, the contact takes nothing. Once a lookup finds the
/// newer list, A2 takes the renewal, and asks about a change.
#[tokio::test]
async fn a_text_goes_out_while_the_renewal_is_refused() {
    for newer in [[A1, A2].as_slice(), &[A1, A2, A3], &[A1]] {
        let (mut a, b1, net, _) = accounts_with(&[A2], listed(&[A1, A2], NOW), week_record(B, &[B1])).await;
        net.keeps_newest.store(true, Ordering::SeqCst);
        let a2 = a.remove(0);
        text(&a2, &b1, 1, &[]).await;
        let away = stop(a2);
        let list = listed(newer, NOW + 23 * HOUR);
        publish(&net, A, &list);
        b1.clock.advance_seconds(DAY).unwrap();
        settle!([&b1], b1.account.refresh_record(peer_of(A)).await.is_ok());

        net.misses.store(true, Ordering::SeqCst);
        let a2 = start_as_at(A, away, net.clone(), NOW + DAY).await;
        settle!([] as [&Fixture; 0], !puts(&net).is_empty());
        link(&a2, &b1).await;
        let key = send(&a2, &b1, 2, "text 2").await.key;
        let both = [&a2, &b1];
        if newer.contains(&A2) {
            settle!(both, delivery(&a2, key).await == DeliveryState::Delivered);
            text(&b1, &a2, 3, &[]).await;
        } else {
            pass(&both, 60).await;
            assert!(message(&b1, key).await.is_none());
        }
        assert_eq!(held(&net).as_bytes(), list.as_bytes());

        net.misses.store(false, Ordering::SeqCst);
        settle!(both, {
            let _ = a2.account.refresh_record(a2.peer).await;
            if newer == [A1, A2] { accepts(&a2, &list).await } else { asks_about(&a2, &list).await }
        });
        assert_eq!(a2.view().await.publication.left_out, !newer.contains(&A2));
    }
}

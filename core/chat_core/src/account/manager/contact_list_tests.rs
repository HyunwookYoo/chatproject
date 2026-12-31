//! A contact's changed device list (spec 2026-12-28): the newest list of a generation is taken
//! without a question, and an added device is only shown.
use super::*;
use crate::account::connection::Out;
use std::collections::BTreeSet;

/// This account and the contact whose record it holds: `contact_fixture` with the contact itself.
fn fixture() -> (LocalAccount, LocalAccount, SignedRecord) {
    let (mut local, contact, accepted, _) = contact_fixture();
    local.contacts.push(crate::account::contacts::Contact {
        peer: contact.keys.peer_id(),
        alias: "contact".into(),
        verified_digest: Some(crate::account::safety_digest(
            local.keys.peer_id(),
            contact.keys.peer_id(),
        )),
        known_installation: None,
        new_device: false,
        intro: None,
        left: Vec::new(),
        named_at: 0,
    });
    (local, contact, accepted)
}
fn device(seed: u8) -> RecordDevice {
    let device = crate::account::derive_device(Secret32::from([seed; 32])).unwrap();
    RecordDevice {
        installation_id: device.installation_id(),
        transport_public_key: device.transport_public_key(),
        kind: DeviceKind::Mobile,
    }
}
fn revoked(seed: u8) -> Out {
    Out {
        revoked: BTreeSet::from([device(seed).installation_id]),
        ..Default::default()
    }
}
fn listing(mut devices: Vec<RecordDevice>) -> Vec<RecordDevice> {
    devices.sort_by_key(|d| d.installation_id);
    devices
}
/// `base` with these devices.
fn with(contact: &LocalAccount, base: &SignedRecord, devices: Vec<RecordDevice>, seq: u64) -> SignedRecord {
    let mut record = base.record.clone();
    record.devices = listing(devices);
    signed(&contact.keys, &record, seq)
}
/// `base` after the person typed the recovery phrase into a new device.
fn recovered(contact: &LocalAccount, base: &SignedRecord, seq: u64) -> SignedRecord {
    let mut record = base.record.clone();
    record.generation = Generation([9; 16]);
    record.devices = vec![device(60)];
    signed(&contact.keys, &record, seq)
}

/// Added, removed or both: the newer list counts at once, however it comes, and stays after a
/// restart. Only an added device is shown. The safety number stays confirmed.
#[tokio::test]
async fn a_newer_list_of_a_contact_is_taken_without_a_question() {
    for by_lookup in [true, false] {
        for (case, shown) in
            [("added", true), ("removed", false), ("replaced", true), ("renewal", false)]
        {
            let (mut local, contact, first) = fixture();
            let peer = contact.keys.peer_id();
            let mine = first.record.devices[0].clone();
            let two = vec![mine.clone(), device(50)];
            let base = if case == "removed" {
                with(&contact, &first, two.clone(), ACCEPTED_SEQ)
            } else {
                first.clone()
            };
            local.remote[0].accepted = base.clone();
            let next = match case {
                "added" => two,
                "removed" => vec![mine],
                "replaced" => vec![device(51)],
                _ => base.record.devices.clone(),
            };
            let next = with(&contact, &base, next, ACCEPTED_SEQ + 1);
            let mut h = Harness::new(local, Some(next.packet.clone())).await;
            let result = if by_lookup {
                h.remote_record(peer).await.map(|r| r.hash)
            } else {
                let request = h.manager.ready().unwrap();
                let shown = h.manager.observe_remote(peer, next.clone(), request, true).await;
                shown.map(|()| next.hash)
            };
            assert_eq!(result.map_err(|e| e.code), Ok(next.hash), "{case} {by_lookup}");
            h.reload().await;
            let local = h.manager.local().unwrap();
            assert_eq!(local.remote[0].accepted.hash, next.hash, "{case}");
            assert_eq!(local.remote[0].floor, next.seq, "{case}");
            assert!(local.remote[0].conflict.is_none(), "{case}");
            assert_eq!(local.contacts[0].new_device, shown, "{case} {by_lookup}");
            assert!(local.contacts[0].verified_digest.is_some());
            h.no_effects();
        }
    }
}

/// Whatever a record with a lower seq lists, a lookup that finds it finds nothing new, and a device
/// that shows it says nothing.
#[tokio::test]
async fn an_older_list_of_a_contact_is_no_news_whatever_it_lists() {
    for case in ["devices", "generation", "expired", "future"] {
        let (local, contact, accepted) = fixture();
        let peer = contact.keys.peer_id();
        let mut record = accepted.record.clone();
        match case {
            "devices" => record.devices = listing(vec![device(50), device(51)]),
            "generation" => record.generation = Generation([9; 16]),
            "expired" => {
                record.devices = vec![device(50)];
                record.expires_at = NOW;
            }
            _ => record.issued_at = 1400,
        }
        let older = signed(&contact.keys, &record, OLD_SEQ);
        let mut h = Harness::new(local, Some(older.packet.clone())).await;
        let before = h.bytes();
        let found = h.remote_record(peer).await.map(|r| r.hash).map_err(|e| e.code);
        assert_eq!(found, Ok(accepted.hash), "{case}");
        // No lookup confirmed the record that this device goes on with.
        assert!(h.manager.auth.cached_lookups.contains(&peer), "{case}");
        let request = h.manager.ready().unwrap();
        let shown = h.manager.observe_remote(peer, older, request, true).await;
        assert!(shown.is_ok(), "{case}");
        assert_eq!(h.bytes(), before, "{case}");
    }
}

/// People who are blocked by an earlier version are freed at the next lookup. Without an answer a
/// newer list that was held back gets no authority yet.
#[tokio::test]
async fn a_saved_conflict_over_a_list_ends_at_the_next_lookup() {
    for case in ["newer", "older"] {
        for answer in ["same", "accepted", "nothing", "none"] {
            let (mut local, contact, accepted) = fixture();
            let peer = contact.keys.peer_id();
            let both = vec![accepted.record.devices[0].clone(), device(50)];
            let newer = case == "newer";
            let seq = if newer { ACCEPTED_SEQ + 1 } else { OLD_SEQ };
            let held = with(&contact, &accepted, both, seq);
            local.remote[0].floor = seq.max(ACCEPTED_SEQ);
            local.remote[0].conflict = Some(held.clone());
            let packet = match answer {
                "same" => Some(held.packet.clone()),
                "accepted" => Some(accepted.packet.clone()),
                _ => None,
            };
            let mut h = Harness::new(local, packet).await;
            h.backend.unavailable.store(answer == "none", Ordering::SeqCst);
            let counts = if newer { &held } else { &accepted };
            let found = h.remote_record(peer).await.map(|r| r.hash).map_err(|e| e.code);
            h.reload().await;
            let local = h.manager.local().unwrap();
            if newer && matches!(answer, "nothing" | "none") {
                assert_eq!(found, Err(ErrorCode::AccountRestricted), "{answer}");
                assert_eq!(local.remote[0].conflict.as_ref().unwrap().hash, held.hash);
                continue;
            }
            assert_eq!(found, Ok(counts.hash), "{case} {answer}");
            assert!(local.remote[0].conflict.is_none(), "{case} {answer}");
            assert_eq!(local.remote[0].accepted.hash, counts.hash, "{case} {answer}");
            assert_eq!(local.contacts[0].new_device, newer, "{case} {answer}");
        }
    }
}

/// A recovered account and two records with one seq are for the person to look at. A lookup that
/// finds the accepted record again does not end that, and neither does a restart.
#[tokio::test]
async fn another_generation_or_an_equal_seq_still_asks() {
    for case in ["generation", "equal"] {
        let (local, contact, accepted) = fixture();
        let peer = contact.keys.peer_id();
        let next = if case == "generation" {
            recovered(&contact, &accepted, ACCEPTED_SEQ + 1)
        } else {
            with(&contact, &accepted, vec![device(50)], ACCEPTED_SEQ)
        };
        let mut h = Harness::new(local, Some(next.packet.clone())).await;
        for packet in [&next, &accepted, &next] {
            *h.backend.lookup.lock().unwrap() = Some(packet.packet.clone());
            let refused = h.remote_record(peer).await.err().unwrap().code;
            assert_eq!(refused, ErrorCode::RecordConflict, "{case}");
            h.reload().await;
            let local = h.manager.local().unwrap();
            assert_eq!(local.remote[0].accepted.hash, accepted.hash, "{case}");
            assert_eq!(local.remote[0].conflict.as_ref().unwrap().hash, next.hash, "{case}");
            assert!(!local.contacts[0].new_device, "{case}");
        }
        h.manager.confirm_remote(peer, next.hash).await.unwrap();
        let local = h.manager.local().unwrap();
        assert_eq!(local.remote[0].accepted.hash, next.hash, "{case}");
        // The new list has a device that the last one did not have.
        assert!(local.contacts[0].new_device, "{case}");
    }
}

/// Only the person ends a question about a recovered account. The old phone may be the lost one, and it
/// goes on signing newer lists of the old generation, with new devices, without or with one that is out.
#[tokio::test]
async fn a_question_about_a_recovered_account_waits_for_the_person() {
    let (mut local, contact, accepted) = fixture();
    local.contacts[0].left = vec![device(52).installation_id];
    let peer = contact.keys.peer_id();
    let question = recovered(&contact, &accepted, ACCEPTED_SEQ + 5);
    let old = |device, seq| with(&contact, &accepted, vec![device], ACCEPTED_SEQ + seq);
    let mut h = Harness::new(local, None).await;
    for found in [&question, &old(device(50), 2), &old(device(51), 9), &old(device(52), 10)] {
        *h.backend.lookup.lock().unwrap() = Some(found.packet.clone());
        let refused = h.remote_record(peer).await.err().unwrap().code;
        assert_eq!(refused, ErrorCode::RecordConflict);
        h.reload().await;
        let local = h.manager.local().unwrap();
        assert_eq!(local.remote[0].conflict.as_ref().unwrap().hash, question.hash);
        assert_eq!(local.remote[0].accepted.hash, accepted.hash);
        assert!(!local.contacts[0].new_device);
    }
    *h.backend.lookup.lock().unwrap() = Some(question.packet.clone());
    h.manager.confirm_remote(peer, question.hash).await.unwrap();
    assert_eq!(h.remote_record(peer).await.unwrap().hash, question.hash);
}

/// A device that was in the accepted list and is out of it comes back only if the person says so, also
/// after a restart. It is no new device then. Others are taken as before.
#[tokio::test]
async fn a_device_that_left_the_list_asks_when_it_comes_back() {
    let (mut local, contact, first) = fixture();
    let peer = contact.keys.peer_id();
    let mine = first.record.devices[0].clone();
    let listing = |others: &[u8], step| {
        let mut devices = vec![mine.clone()];
        devices.extend(others.iter().map(|seed| device(*seed)));
        with(&contact, &first, devices, ACCEPTED_SEQ + step)
    };
    local.remote[0].accepted = listing(&[50], 0);
    let mut h = Harness::new(local, None).await;
    let lists = [listing(&[], 1), listing(&[51], 2), listing(&[], 3)];
    for list in &lists {
        *h.backend.lookup.lock().unwrap() = Some(list.packet.clone());
        assert_eq!(h.remote_record(peer).await.unwrap().hash, list.hash);
        h.reload().await;
    }
    h.manager.dismiss_new_device(peer, lists[2].hash).await.unwrap();
    for (step, back) in [(4, 50), (5, 51)] {
        let back = listing(&[back], step);
        for packet in [&back, &lists[2], &back] {
            *h.backend.lookup.lock().unwrap() = Some(packet.packet.clone());
            let refused = h.remote_record(peer).await.err().unwrap().code;
            assert_eq!(refused, ErrorCode::RecordConflict, "{step}");
            h.reload().await;
            let held = &h.manager.local().unwrap().remote[0];
            assert_eq!(held.accepted.hash, lists[2].hash, "{step}");
            assert_eq!(held.conflict.as_ref().unwrap().hash, back.hash, "{step}");
            assert!(
                h.manager.view().remote_records[0].conflict_returns,
                "{step}"
            );
        }
    }
    // The newest list needs nobody any more, so the question is over.
    let new = listing(&[52], 6);
    *h.backend.lookup.lock().unwrap() = Some(new.packet.clone());
    assert_eq!(h.remote_record(peer).await.unwrap().hash, new.hash);
    assert!(h.manager.local().unwrap().contacts[0].new_device);
    h.manager.dismiss_new_device(peer, new.hash).await.unwrap();

    let back = listing(&[50, 52], 7);
    *h.backend.lookup.lock().unwrap() = Some(back.packet.clone());
    assert!(h.remote_record(peer).await.is_err());
    h.manager.confirm_remote(peer, back.hash).await.unwrap();
    let local = h.manager.local().unwrap();
    assert_eq!(local.remote[0].accepted.hash, back.hash);
    assert!(!local.contacts[0].new_device);
    // The person said so once, and its renewals go on.
    let renewed = listing(&[50, 52], 8);
    *h.backend.lookup.lock().unwrap() = Some(renewed.packet.clone());
    assert_eq!(h.remote_record(peer).await.unwrap().hash, renewed.hash);
}

/// A record from the future gives nothing until its time has come. Then it needs nobody.
#[tokio::test]
async fn a_list_from_the_future_waits_for_its_time() {
    let (local, contact, accepted) = fixture();
    let peer = contact.keys.peer_id();
    let mut record = accepted.record.clone();
    record.devices = vec![device(50)];
    (record.issued_at, record.expires_at) = (1400, 3000);
    let future = signed(&contact.keys, &record, 1_400_000_000);
    let mut h = Harness::new(local, Some(future.packet.clone())).await;
    assert_eq!(h.remote_record(peer).await.err().unwrap().code, ErrorCode::RecordConflict);
    assert!(h.manager.local().unwrap().remote[0].conflict.is_some());
    h.clock.set_unix_seconds(1400);
    assert_eq!(h.remote_record(peer).await.unwrap().hash, future.hash);
}

/// The first list of a contact shows no new device, even if the invite came from a device that it
/// does not name.
#[tokio::test]
async fn the_first_list_of_a_contact_shows_no_new_device() {
    let (mut local, contact, accepted) = fixture();
    let peer = contact.keys.peer_id();
    local.remote.clear();
    local.contacts[0].known_installation = Some(device(50).installation_id);
    let mut h = Harness::new(local, Some(accepted.packet.clone())).await;
    assert_eq!(h.remote_record(peer).await.unwrap().hash, accepted.hash);
    assert!(!h.manager.local().unwrap().contacts[0].new_device);
}

/// Putting the notice away is for good, and for that contact. The next new device shows again.
#[tokio::test]
async fn the_notice_is_put_away_until_the_next_new_device() {
    for invited_by in [None, Some(device(50).installation_id)] {
        let (mut local, contact, accepted) = fixture();
        local.contacts[0].known_installation = invited_by;
        let peer = contact.keys.peer_id();
        let mut devices = accepted.record.devices.clone();
        let mut h = Harness::new(local, None).await;
        for step in 1..=2 {
            devices.push(device(50 + step));
            let next = with(&contact, &accepted, devices.clone(), ACCEPTED_SEQ + u64::from(step));
            *h.backend.lookup.lock().unwrap() = Some(next.packet.clone());
            h.remote_record(peer).await.unwrap();
            h.reload().await;
            assert!(h.manager.local().unwrap().contacts[0].new_device, "{step}");

            // Nobody has that one, and the other list has no device that this one added.
            for (peer, shown) in [(PeerId([7; 32]), next.hash), (peer, accepted.hash)] {
                h.manager.dismiss_new_device(peer, shown).await.unwrap();
                assert!(h.manager.local().unwrap().contacts[0].new_device, "{step}");
            }
            for _ in 0..2 {
                h.manager.dismiss_new_device(peer, next.hash).await.unwrap();
            }
            h.reload().await;
            // The same list again is not news.
            h.remote_record(peer).await.unwrap();
            let shown = &h.manager.local().unwrap().contacts[0];
            assert!(!shown.new_device, "{step}");
            assert!(shown.verified_digest.is_some());
        }
    }
}

/// No list brings back a device that its account revoked, however new it is, and it asks nothing. A
/// conflict held over such a list ends.
#[test]
fn a_list_with_a_revoked_device_is_no_news() {
    let (local, contact, accepted) = fixture();
    let mut held = local.remote[0].clone();
    let revoked = revoked(50);
    let both = vec![accepted.record.devices[0].clone(), device(50)];
    let same = with(&contact, &accepted, both, ACCEPTED_SEQ + 1);
    let mut other = same.record.clone();
    other.generation = Generation([9; 16]);
    let other = signed(&contact.keys, &other, ACCEPTED_SEQ + 2);
    for list in [&same, &other] {
        held.observe(list.clone(), NOW, &revoked).unwrap();
        assert_eq!(held.accepted.hash, accepted.hash);
        assert_eq!(held.floor, ACCEPTED_SEQ, "it takes the authority of the good list away");
        assert!(held.conflict.is_none());
    }
    held.conflict = Some(other);
    assert!(held.drop_old(&revoked) && held.conflict.is_none());
    // Unless it is known, the newer list counts.
    held.observe(same.clone(), NOW, &Out::default()).unwrap();
    assert_eq!(held.accepted.hash, same.hash);
}

/// A question that ends because its device is revoked takes the floor it raised with it. Above the
/// accepted list, the floor would block the contact with nothing for the person to press.
#[test]
fn a_question_that_is_dropped_leaves_the_accepted_list_good() {
    for by_lookup in [true, false] {
        let (local, contact, accepted) = fixture();
        let mut held = local.remote[0].clone();
        let question = recovered(&contact, &accepted, ACCEPTED_SEQ + 5);
        assert!(held.observe(question.clone(), NOW, &Out::default()).is_err());
        assert_eq!(held.floor, question.seq);
        let revoked = revoked(60);
        if by_lookup {
            held.observe(accepted.clone(), NOW, &revoked).unwrap();
        } else {
            assert!(held.drop_old(&revoked));
        }
        assert!(held.conflict.is_none());
        assert_eq!(held.floor, accepted.seq, "{by_lookup}");
    }
}

/// The accepted list is over. A list with a lower seq counts only if it is that same list, signed later and
/// still good, and names nobody who is out.
#[tokio::test]
async fn a_list_that_is_over_goes_on_with_a_later_renewal_of_itself() {
    let cases = ["renewed", "accepted is good", "over too", "other devices", "generation", "left"];
    for case in cases {
        let (mut local, contact, accepted) = fixture();
        let peer = contact.keys.peer_id();
        let mut record = accepted.record.clone();
        (record.issued_at, record.expires_at) = (1900, 3000);
        match case {
            "over too" => record.expires_at = 2100,
            "other devices" => record.devices = vec![device(50)],
            "generation" => record.generation = Generation([9; 16]),
            "left" => local.contacts[0].left = vec![record.devices[0].installation_id],
            _ => {}
        }
        let found = signed(&contact.keys, &record, OLD_SEQ);
        let mut h = Harness::new(local, Some(found.packet.clone())).await;
        let now = if case == "accepted is good" { 1950 } else { 2200 };
        h.clock.set_unix_seconds(now);
        let result = h.remote_record(peer).await.map(|r| r.hash).map_err(|e| e.code);
        h.reload().await;
        let local = h.manager.local().unwrap();
        let held = &local.remote[0];
        assert!(held.conflict.is_none(), "{case}");
        if case == "renewed" {
            assert_eq!((held.accepted.hash, held.floor), (found.hash, found.seq));
        } else {
            assert_eq!((held.accepted.hash, held.floor), (accepted.hash, accepted.seq), "{case}");
            assert_eq!(result.is_ok(), case == "accepted is good", "{case}");
        }
    }
}

/// The accepted list went on with a renewal that has a lower seq. A list with a higher seq that is over, the one from
/// before or one with another device, does not take its place.
#[tokio::test]
async fn a_list_that_is_over_does_not_replace_a_good_one() {
    for with_another in [false, true] {
        let (local, contact, accepted) = fixture();
        let peer = contact.keys.peer_id();
        let mut record = accepted.record.clone();
        (record.issued_at, record.expires_at) = (1900, 3000);
        let good = signed(&contact.keys, &record, OLD_SEQ);
        let mut h = Harness::new(local, Some(good.packet.clone())).await;
        h.clock.set_unix_seconds(2200);
        assert!(h.remote_record(peer).await.unwrap().hash == good.hash);
        let mut over = accepted.clone();
        if with_another {
            let mut record = accepted.record.clone();
            record.devices = listing([record.devices.clone(), vec![device(77)]].concat());
            over = signed(&contact.keys, &record, OLD_SEQ + 5);
        }
        *h.backend.lookup.lock().unwrap() = Some(over.packet.clone());
        assert!(h.remote_record(peer).await.unwrap().hash == good.hash, "{with_another}");
        let local = h.manager.local().unwrap();
        assert!(local.remote[0].conflict.is_none() && !local.contacts[0].new_device, "{with_another}");
    }
}

//! Another device of mine takes devices out of the account (M3 5.1, 2027-01-02). This one goes on without
//! a question, and a mark says which device went out until the person closes it.
use super::*;
use crate::account::GoneDevice;

const LATER: u64 = ACCEPTED_SEQ + 50_000_000;

fn me(local: &LocalAccount) -> RecordDevice {
    let id = local.device.installation_id();
    let list = local.records.accepted.as_ref().unwrap();
    list.record.devices.iter().find(|d| d.installation_id == id).unwrap().clone()
}
/// This device with 41 and 42. Device 43 was revoked before, here.
fn three() -> LocalAccount {
    let mut local = linked_fixture();
    let accepted = local.records.accepted.as_ref().unwrap();
    let list = listing(&accepted.record, [accepted.record.devices.clone(), vec![device(42)]].concat());
    local.records.accepted = Some(signed(&local.keys, &list, ACCEPTED_SEQ));
    local
}
fn list(local: &LocalAccount, devices: Vec<RecordDevice>, seq: u64) -> SignedRecord {
    let accepted = local.records.accepted.as_ref().unwrap();
    signed(&local.keys, &listing(&accepted.record, devices), seq)
}
/// The list without device 42, as another device of mine signs it.
fn without_42(local: &LocalAccount) -> SignedRecord {
    list(local, vec![me(local), device(41)], LATER)
}
fn gone(seed: u8, at: u64) -> GoneDevice {
    GoneDevice { installation_id: device(seed).installation_id, kind: DeviceKind::Desktop, at }
}
/// My packet `record` waits since `seq`, with the nonce of its revoke.
fn waits(local: &mut LocalAccount, operation: PacketOperation, record: &IdentityRecord, seq: u64, nonce: Option<[u8; 16]>) {
    local.records.pending.push(PacketIntent {
        signed: signed(&local.keys, record, seq),
        base_hash: Some(local.records.accepted.as_ref().unwrap().hash),
        operation,
        status: PacketStatus::Ready,
        revoke_nonce: nonce,
        recipients: nonce.map(|_| vec![]),
    });
    local.records.allocated_seq = local.records.allocated_seq.max(seq);
    local.records.state = PublicationState::Pending;
}
/// A revoke of `target` that waits on this device.
fn revokes(local: &mut LocalAccount, target: u8, seq: u64) {
    let intent = revoke(local, &device(target));
    let nonce = intent.nonce;
    local.records.tombstones.push(intent);
    let mut record = local.records.accepted.as_ref().unwrap().record.clone();
    record.devices.retain(|d| *d != device(target));
    waits(local, PacketOperation::Revoke, &record, seq, Some(nonce));
}
/// `found` reaches this device by a lookup, by a device that shows it, or as a question that an older
/// version saved.
async fn comes(local: LocalAccount, found: &SignedRecord, way: &str) -> (Harness, Result<(), ErrorCode>) {
    let mut local = local;
    if way.starts_with("saved") {
        save_conflict(&mut local, found);
    }
    let packet = (way == "lookup" || way == "saved, found").then(|| found.packet.clone());
    let mut h = Harness::new(local, packet).await;
    h.backend.unavailable.store(way == "saved, no answer", Ordering::SeqCst);
    let result = if way == "shown" {
        let request = h.manager.ready().unwrap();
        h.manager.apply_record_change(found, request).await.map_err(|e| e.code)
    } else {
        refresh(&mut h).await
    };
    h.reload().await;
    (h, result)
}
const WAYS: [&str; 5] = ["lookup", "shown", "saved, found", "saved, nothing", "saved, no answer"];

#[tokio::test]
async fn a_list_that_only_leaves_devices_out_is_taken_without_a_question() {
    for way in WAYS {
        for waiting in ["nothing", "renewal", "refused renewal", "revoke of 42", "later revoke of 42", "refused revoke of 42", "confirmed list"] {
            let case = format!("{way}, {waiting} waits");
            let mut local = three();
            let record = local.records.accepted.as_ref().unwrap().record.clone();
            match waiting {
                "renewal" | "refused renewal" => waits(&mut local, PacketOperation::Renew, &record, ACCEPTED_SEQ + 20, None),
                "revoke of 42" | "refused revoke of 42" => revokes(&mut local, 42, ACCEPTED_SEQ + 20),
                "later revoke of 42" => revokes(&mut local, 42, LATER + 20),
                "confirmed list" => waits(&mut local, PacketOperation::Resolve, &record, ACCEPTED_SEQ + 20, None),
                _ => {}
            }
            if waiting.starts_with("refused") {
                local.records.pending[0].status = PacketStatus::Held;
                local.records.state = PublicationState::Conflict;
            }
            let found = without_42(&local);
            let (h, result) = comes(local, &found, way).await;
            let wanted = if way == "saved, no answer" { Err(ErrorCode::RecordUnavailable) } else { Ok(()) };
            assert_eq!(result, wanted, "{case}");
            let records = &h.manager.local().unwrap().records;
            assert!(records.accepted.as_ref().unwrap().hash == found.hash, "{case}");
            assert!(records.conflict.is_none() && records.state != PublicationState::Conflict, "{case}");
            assert!(records.pending.is_empty() && h.manager.local_authorized(), "{case}");
            assert!(records.accepted.as_ref().unwrap().seq == records.observed_seq, "{case}");
            // The person who revoked it here is not told.
            let marks = if waiting.contains("revoke") { vec![] } else { vec![gone(42, NOW)] };
            assert_eq!(h.manager.view().publication.gone, marks, "{case}");
        }
    }
}

#[tokio::test]
async fn any_other_list_asks_as_before() {
    for way in ["lookup", "shown"] {
        for what in [
            "added", "added for 42", "another key", "another kind", "another generation", "one number", "expired",
            "future", "without this one", "another key for this one", "with a revoked one", "an add waits",
            "a revoke of 41 waits", "a later renewal waits", "a later revoke of 41 waits",
        ] {
            let case = format!("{way}, {what}");
            let mut local = three();
            let mine = me(&local);
            let other = |change: fn(&mut RecordDevice)| {
                let mut device = device(41);
                change(&mut device);
                device
            };
            let accepted = local.records.accepted.clone().unwrap();
            let mut found = match what {
                "added" => list(&local, [accepted.record.devices.clone(), vec![device(44)]].concat(), LATER),
                "added for 42" => list(&local, vec![mine, device(41), device(44)], LATER),
                "another key" => list(&local, vec![mine, other(|d| d.transport_public_key = device(45).transport_public_key)], LATER),
                "another kind" => list(&local, vec![mine, other(|d| d.kind = DeviceKind::Mobile)], LATER),
                "one number" => list(&local, vec![mine, device(41)], ACCEPTED_SEQ),
                "without this one" => list(&local, vec![device(41), device(42)], LATER),
                "another key for this one" => list(&local, vec![RecordDevice { transport_public_key: device(45).transport_public_key, ..mine }, device(41)], LATER),
                "with a revoked one" => list(&local, vec![mine, device(43)], LATER),
                _ => without_42(&local),
            };
            match what {
                "another generation" => {
                    let record = IdentityRecord { generation: Generation([9; 16]), ..found.record.clone() };
                    found = signed(&local.keys, &record, LATER);
                }
                "expired" => {
                    let record = IdentityRecord { issued_at: 900, expires_at: NOW - 1, ..found.record.clone() };
                    found = signed(&local.keys, &record, LATER);
                }
                "future" => found = signed(&local.keys, &found.record, 2_000_000_000),
                "an add waits" => {
                    let record = listing(&accepted.record, [accepted.record.devices.clone(), vec![device(44)]].concat());
                    waits(&mut local, PacketOperation::Add, &record, ACCEPTED_SEQ + 20, None);
                }
                "a revoke of 41 waits" => revokes(&mut local, 41, ACCEPTED_SEQ + 20),
                // It is on the network perhaps, and would bring 42 back.
                "a later renewal waits" => waits(&mut local, PacketOperation::Renew, &accepted.record, LATER + 20, None),
                "a later revoke of 41 waits" => revokes(&mut local, 41, LATER + 20),
                _ => {}
            }
            let (h, result) = comes(local, &found, way).await;
            let records = &h.manager.local().unwrap().records;
            assert!(records.accepted.as_ref().unwrap().hash == accepted.hash, "{case}");
            assert!(h.manager.view().publication.gone.is_empty(), "{case}");
            // A lost device that shows an old list does not close the sessions of the others.
            if way == "shown" && (what == "with a revoked one" || what.contains("revoke of 41")) {
                assert_eq!(result, Ok(()), "{case}");
                assert!(records.conflict.is_none(), "{case}");
                continue;
            }
            assert!(result.is_err() && !h.manager.local_authorized(), "{case}");
            assert!(records.conflict.as_ref().unwrap().hash == found.hash, "{case}");
        }
    }
}

/// A question about another generation waits: the account was restored elsewhere, or the holder of a lost
/// device made that up. A shorter list of the generation here is the new question, also after more looks
/// and a restart, so the person can confirm it. Then the next shorter list is taken again.
#[tokio::test]
async fn after_another_generation_the_person_is_asked_about_a_shorter_list() {
    for way in ["lookup", "shown"] {
        for other in [vec![44], vec![41, 42], vec![41, 42, 1]] {
            let case = format!("{way}, {other:?}");
            let mut local = three();
            let mine = me(&local);
            // 1 stands for this device.
            let devices = other.iter().map(|d| if *d == 1 { mine.clone() } else { device(*d) }).collect();
            let record = local.records.accepted.as_ref().unwrap().record.clone();
            let restored = IdentityRecord { generation: Generation([9; 16]), ..listing(&record, devices) };
            let restored = signed(&local.keys, &restored, LATER - 1);
            save_conflict(&mut local, &restored);
            let found = without_42(&local);
            let accepted = local.records.accepted.as_ref().unwrap().hash;
            let mut h = Harness::new(local, Some(found.packet.clone())).await;
            for look in 0..3 {
                let result = if way == "lookup" {
                    refresh(&mut h).await
                } else {
                    let request = h.manager.ready().unwrap();
                    h.manager.apply_record_change(&found, request).await.map_err(|e| e.code)
                };
                assert_eq!(result, Err(ErrorCode::RecordConflict), "{case}, look {look}");
                h.reload().await;
                let records = &h.manager.local().unwrap().records;
                assert!(records.accepted.as_ref().unwrap().hash == accepted, "{case}, look {look}");
                assert!(records.conflict.as_ref().unwrap().hash == found.hash, "{case}, look {look}");
                assert!(!h.manager.view().publication.left_out, "{case}, look {look}");
            }
            h.manager.publication(Action::Confirm(found.hash)).await.unwrap();
            h.reload().await;
            assert!(h.manager.local_authorized(), "{case}");
            assert_eq!(h.manager.view().publication.gone, [gone(42, NOW)], "{case}");

            // The confirm signs the list again, and the next change goes above that.
            let local = h.manager.local().unwrap();
            let next = list(local, vec![mine], local.records.allocated_seq.max(LATER) + 1);
            finds(&h, &next);
            assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
            let records = &h.manager.local().unwrap().records;
            assert!(records.accepted.as_ref().unwrap().hash == next.hash && records.conflict.is_none(), "{case}");
        }
    }
}

/// A lost phone signs a list of another generation between the question that leaves it out and its own
/// shorter list. That does not open the way for it.
#[tokio::test]
async fn another_generation_in_between_brings_nobody_back() {
    for way in ["lookup", "shown"] {
        for other in [vec![], vec![41, 42]] {
            let mut local = three();
            let mine = me(&local);
            let first = list(&local, vec![mine.clone(), device(41), device(44)], LATER - 2);
            save_conflict(&mut local, &first);
            let devices = [vec![mine.clone()], other.iter().map(|d| device(*d)).collect()].concat();
            let between = IdentityRecord { generation: Generation([9; 16]), ..listing(&first.record, devices) };
            let between = signed(&local.keys, &between, LATER - 1);
            let back = list(&local, vec![mine, device(42)], LATER);
            let accepted = local.records.accepted.as_ref().unwrap().hash;
            let mut h = Harness::new(local, None).await;
            for (look, found) in [&between, &back, &back, &back].into_iter().enumerate() {
                finds(&h, found);
                let result = if way == "lookup" {
                    refresh(&mut h).await
                } else {
                    let request = h.manager.ready().unwrap();
                    h.manager.apply_record_change(found, request).await.map_err(|e| e.code)
                };
                assert_eq!(result, Err(ErrorCode::RecordConflict), "{way}, {other:?}, look {look}");
                h.reload().await;
                let records = &h.manager.local().unwrap().records;
                assert!(records.accepted.as_ref().unwrap().hash == accepted, "{way}, {other:?}, look {look}");
                assert!(records.conflict.as_ref().unwrap().hash == found.hash, "{way}, {other:?}, look {look}");
            }
        }
    }
}

/// A question waits about a list that leaves a device out, and a newer and shorter list names that device
/// again: whoever has the lost device signed it. That stays a question, however often this device looks.
/// A shorter list that brings nobody back ends the question.
#[tokio::test]
async fn a_shorter_list_does_not_bring_back_what_the_question_leaves_out() {
    for way in ["lookup", "shown"] {
        for what in ["another one", "this one", "nobody", "nobody, old question"] {
            let case = format!("{way}, {what} comes back");
            let mut local = three();
            let mine = me(&local);
            let (held, then) = match what {
                "another one" => (list(&local, vec![mine.clone(), device(41), device(44)], LATER - 1), vec![mine, device(42)]),
                "this one" => (list(&local, vec![device(41), device(44)], LATER - 1), vec![mine, device(42)]),
                "nobody" => (list(&local, vec![mine.clone(), device(41), device(44)], LATER - 1), vec![mine, device(41)]),
                // An earlier version saved it. It is from before the accepted list.
                _ => (list(&local, vec![mine.clone(), device(42)], ACCEPTED_SEQ - 1), vec![mine, device(41)]),
            };
            let asks = !what.starts_with("nobody");
            save_conflict(&mut local, &held);
            let accepted = local.records.accepted.as_ref().unwrap().hash;
            let mut h = Harness::new(local, None).await;
            let mut newest = [0; 32];
            // The same list twice, a newer one, and then a lookup that finds nothing.
            for (look, seq) in [LATER, LATER, LATER + 1, LATER + 1].into_iter().enumerate() {
                let found = list(h.manager.local().unwrap(), then.clone(), seq);
                newest = found.hash;
                *h.backend.lookup.lock().unwrap() = (look < 3).then(|| found.packet.clone());
                let result = if way == "shown" && look < 3 {
                    let request = h.manager.ready().unwrap();
                    h.manager.apply_record_change(&found, request).await.map_err(|e| e.code)
                } else {
                    refresh(&mut h).await
                };
                let wanted = if asks { Err(ErrorCode::RecordConflict) } else { Ok(()) };
                assert_eq!(result, wanted, "{case}, look {look}");
                h.reload().await;
            }
            let records = &h.manager.local().unwrap().records;
            if !asks {
                assert!(records.conflict.is_none(), "{case}");
                assert_eq!(h.manager.view().publication.gone, [gone(42, NOW)], "{case}");
                continue;
            }
            // It asks about the newest list, so the person can answer.
            assert!(records.accepted.as_ref().unwrap().hash == accepted, "{case}");
            assert!(records.conflict.as_ref().unwrap().hash == newest, "{case}");
            assert!(h.manager.view().publication.gone.is_empty(), "{case}");
            h.manager.publication(Action::Confirm(newest)).await.unwrap();
            assert_eq!(h.manager.view().publication.gone, [gone(41, NOW)], "{case}");
        }
    }
}

/// The device that went out signs the list from before again, above every number. That is a question.
#[tokio::test]
async fn a_device_that_went_out_does_not_come_back_by_an_old_list() {
    for way in ["lookup", "shown"] {
        let local = three();
        let (old, found) = (local.records.accepted.clone().unwrap(), without_42(&local));
        let mut h = Harness::new(local, Some(found.packet.clone())).await;
        assert_eq!(refresh(&mut h).await, Ok(()));
        let again = signed(&h.manager.local().unwrap().keys, &old.record, LATER + 1);
        finds(&h, &again);
        let result = if way == "lookup" {
            refresh(&mut h).await
        } else {
            let request = h.manager.ready().unwrap();
            h.manager.apply_record_change(&again, request).await.map_err(|e| e.code)
        };
        assert_eq!(result, Err(ErrorCode::RecordConflict), "{way}");
        assert!(h.manager.local().unwrap().records.accepted.as_ref().unwrap().hash == found.hash, "{way}");
    }
}

/// Every device that goes out is marked, until the person closes what the screen showed.
#[tokio::test]
async fn the_marks_stay_until_the_person_closes_them() {
    let local = three();
    let (first, second) = (without_42(&local), list(&local, vec![me(&local)], LATER + 1));
    let mut h = Harness::new(local, Some(first.packet.clone())).await;
    refresh(&mut h).await.unwrap();
    let shown = h.manager.view().publication.gone;
    h.clock.set_unix_seconds(NOW + 60);
    finds(&h, &second);
    refresh(&mut h).await.unwrap();
    h.reload().await;
    assert_eq!(h.manager.view().publication.gone, [gone(42, NOW), gone(41, NOW + 60)]);
    h.manager.dismiss_gone_devices(shown).await.unwrap();
    h.reload().await;
    assert_eq!(h.manager.view().publication.gone, [gone(41, NOW + 60)]);
    h.manager.dismiss_gone_devices(vec![gone(41, NOW)]).await.unwrap();
    assert_eq!(h.manager.view().publication.gone, [gone(41, NOW + 60)], "that was another time");
    h.manager.dismiss_gone_devices(vec![gone(41, NOW + 60)]).await.unwrap();
    assert!(h.manager.view().publication.gone.is_empty());
    // Found again, the list says nothing new.
    refresh(&mut h).await.unwrap();
    assert!(h.manager.view().publication.gone.is_empty());
}

/// The person confirms a question whose list leaves a device out. The question does not name that one, so
/// the mark does. A device whose key was exchanged went out too, though its id is still in the list.
#[tokio::test]
async fn a_confirmed_list_marks_what_it_leaves_out() {
    for found in [true, false] {
        for what in ["left out", "another key", "another kind"] {
            let mut local = three();
            let in_its_place = match what {
                "left out" => device(44),
                "another key" => RecordDevice { transport_public_key: device(45).transport_public_key, ..device(42) },
                _ => RecordDevice { kind: DeviceKind::Mobile, ..device(42) },
            };
            let changed = list(&local, vec![me(&local), device(41), in_its_place], LATER);
            save_conflict(&mut local, &changed);
            let mut h = Harness::new(local, found.then(|| changed.packet.clone())).await;
            h.manager.publication(Action::Confirm(changed.hash)).await.unwrap();
            let marks = if what == "another kind" { vec![] } else { vec![gone(42, NOW)] };
            assert_eq!(h.manager.view().publication.gone, marks, "{what}, found {found}");
        }
    }
}

/// Data from before the marks is read and written as it was, and marks are bounded.
#[test]
fn marks_are_stored_only_when_there_are_some() {
    let mut local = three();
    let peer = local.keys.peer_id();
    let plain = local.records.encode();
    assert_eq!(plain[0], 0x89);
    assert!(RecordState::decode(&plain, peer).unwrap().view().gone.is_empty());
    for n in 0..20 {
        local.records.mark_gone(&device(100 + n), NOW + u64::from(n));
    }
    local.records.mark_gone(&device(110), NOW + 50);
    let marks = local.records.view().gone;
    assert_eq!(marks.len(), 16);
    assert_eq!((marks[0], marks[15]), (gone(104, NOW + 4), gone(110, NOW + 50)));
    let bytes = local.records.encode();
    assert_eq!(bytes[0], 0x8a);
    assert_eq!(RecordState::decode(&bytes, peer).unwrap().view().gone, marks);
    local.records.gone.clear();
    assert_eq!(local.records.encode(), plain);
    // An empty list, one device twice, or one too many is no form that this app writes.
    let bad = |marks: &[u8]| RecordState::decode(&[&[0x8a], &plain[1..], marks].concat(), peer).is_err();
    let one = &bytes[bytes.len() - 16 * 39 - 1..][1..40];
    assert!(bad(&[0x80]));
    assert!(bad(&[&[0x82], one, one].concat()));
    assert!(!bad(&[&[0x81], one].concat()));
}

/// That a question brings a device back is stored with it, with marks or without, and never without a question.
#[test]
fn what_a_question_brings_back_is_stored_with_it() {
    for marks in [0, 1] {
        let mut local = three();
        let peer = local.keys.peer_id();
        local.records.gone = vec![gone(43, NOW); marks];
        let first = list(&local, vec![me(&local), device(41)], LATER);
        let then = list(&local, vec![me(&local), device(42)], LATER + 1);
        let plain = local.records.encode();
        local.records.brings_back = true;
        assert_eq!(local.records.encode(), plain);
        local.records.ask(first);
        assert!(!RecordState::decode(&local.records.encode(), peer).unwrap().brings_back);
        local.records.ask(then);
        let bytes = local.records.encode();
        let read = RecordState::decode(&bytes, peer).unwrap();
        assert!(read.brings_back && read.gone == local.records.gone);
        // No other form of it is valid.
        assert!(RecordState::decode(&[&bytes[..bytes.len() - 1], &[0xf4]].concat(), peer).is_err());
    }
}

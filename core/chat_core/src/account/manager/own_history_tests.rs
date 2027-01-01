//! A packet of my own record with a lower seq than the accepted one is history (M3 5.1).
use super::*;

fn device(seed: u8) -> RecordDevice {
    let device = crate::account::derive_device(Secret32::from([seed; 32])).unwrap();
    RecordDevice {
        installation_id: device.installation_id(),
        transport_public_key: device.transport_public_key(),
        kind: DeviceKind::Desktop,
    }
}
fn listing(record: &IdentityRecord, mut devices: Vec<RecordDevice>) -> IdentityRecord {
    devices.sort_by_key(|d| d.installation_id);
    IdentityRecord { devices, ..record.clone() }
}
fn revoke(local: &LocalAccount, target: &RecordDevice) -> RevokeIntent {
    let accepted = local.records.accepted.as_ref().unwrap();
    RevokeIntent::sign(&local.keys, local.records.generation, accepted.hash, target, NOW).unwrap()
}
/// This device and device 41, valid from 900 to 2000. Device 43 was revoked before.
fn linked_fixture() -> LocalAccount {
    let mut local = local_fixture(1);
    let me = local.records.accepted.as_ref().unwrap().record.clone();
    let list = listing(&me, vec![me.devices[0].clone(), device(41)]);
    local.records.accepted = Some(signed(&local.keys, &list, ACCEPTED_SEQ));
    local.records.tombstones = vec![revoke(&local, &device(43))];
    local
}
/// An older packet of the account, as `list` says.
fn history(local: &LocalAccount, list: &str) -> SignedRecord {
    let mut record = local.records.accepted.as_ref().unwrap().record.clone();
    match list {
        "same" => {}
        "before_the_link" => record.devices.retain(|d| *d != device(41)),
        "with_a_revoked_device" => {
            let devices = [record.devices.clone(), vec![device(43)]].concat();
            record = listing(&record, devices);
        }
        "generation" => record.generation = Generation([9; 16]),
        "issued_in_the_future" => record.issued_at = 1400,
        _ => unreachable!(),
    }
    signed(&local.keys, &record, OLD_SEQ)
}
/// A packet of mine that waits to be observed.
fn wait_for(local: &mut LocalAccount, change: &str) {
    let accepted = local.records.accepted.clone().unwrap();
    let mut record = accepted.record.clone();
    let mut revoke_nonce = None;
    let operation = match change {
        "nothing" => return,
        "renewal" => PacketOperation::Renew,
        "resolve" => PacketOperation::Resolve,
        "add" => {
            record = listing(&record, [record.devices.clone(), vec![device(42)]].concat());
            PacketOperation::Add
        }
        "revoke" => {
            record.devices.retain(|d| *d != device(41));
            let intent = revoke(local, &device(41));
            revoke_nonce = Some(intent.nonce);
            local.records.tombstones.push(intent);
            PacketOperation::Revoke
        }
        _ => unreachable!(),
    };
    local.records.pending.push(PacketIntent {
        signed: signed(&local.keys, &record, ACCEPTED_SEQ + 20),
        base_hash: Some(accepted.hash),
        operation,
        status: PacketStatus::Ready,
        revoke_nonce,
        recipients: revoke_nonce.map(|_| vec![]),
    });
    local.records.state = PublicationState::Pending;
}
fn save_conflict(local: &mut LocalAccount, held: &SignedRecord) {
    local.records.conflict = Some(held.clone());
    local.records.observed_seq = local.records.observed_seq.max(held.seq);
    local.records.state = PublicationState::Conflict;
    for pending in &mut local.records.pending {
        pending.status = PacketStatus::Held;
    }
}
fn finds(h: &Harness, packet: &SignedRecord) {
    *h.backend.lookup.lock().unwrap() = Some(packet.packet.clone());
}
fn last_sent(h: &Harness) -> SignedRecord {
    let sent = h.backend.published_bytes.lock().unwrap().last().unwrap().clone();
    SignedRecord::decode(&sent, h.manager.local().unwrap().keys.peer_id()).unwrap()
}
async fn refresh(h: &mut Harness) -> Result<(), ErrorCode> {
    h.manager.publication(Action::Refresh).await.map_err(|e| e.code)
}

#[tokio::test]
async fn history_is_never_a_conflict_whatever_it_lists_and_whatever_waits() {
    for list in ["same", "before_the_link", "with_a_revoked_device", "generation", "issued_in_the_future"] {
        for change in ["nothing", "renewal", "resolve", "add", "revoke"] {
            for (saved, expired) in [(false, false), (false, true), (true, false), (true, true)] {
                let case = format!("{list}, {change} waits, saved={saved}, expired={expired}");
                let mut local = linked_fixture();
                let old = history(&local, list);
                wait_for(&mut local, change);
                if saved {
                    save_conflict(&mut local, &old);
                }
                let accepted = local.records.accepted.clone().unwrap();
                let tombstones = local.records.tombstones.clone();
                // An expired add is not signed again without a confirmed list.
                let waits = local.records.pending.last().filter(|_| change != "add" || !expired);
                let wanted = waits.map_or(&accepted, |p| &p.signed).record.devices.clone();
                let mut h = Harness::new(local, Some(old.packet.clone())).await;
                h.clock.set_unix_seconds(if expired { 2001 } else { NOW });

                assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
                h.reload().await;
                let records = &h.manager.local().unwrap().records;
                assert!(records.conflict.is_none(), "{case}");
                assert!(records.accepted.as_ref().unwrap().hash == accepted.hash, "{case}");
                assert_eq!(records.observed_seq, ACCEPTED_SEQ, "{case}");
                assert_eq!(h.manager.local_authorized(), !expired, "no authority from it: {case}");

                let sent = last_sent(&h);
                assert_eq!(sent.record.devices, wanted, "{case}");
                finds(&h, &sent);
                assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
                let records = &h.manager.local().unwrap().records;
                assert_eq!(records.state, PublicationState::Observed, "{case}");
                assert_eq!(records.tombstones, tombstones, "{case}");
                assert!(h.manager.local_authorized(), "{case}");
            }
        }
    }
}

/// The person confirms a list, and the device stays off until it has expired: the packet from
/// before the confirmed one is no new conflict, and the confirmed list goes out.
#[tokio::test]
async fn a_confirmed_list_survives_an_older_copy_after_a_week_off() {
    let mut local = linked_fixture();
    let accepted = local.records.accepted.clone().unwrap();
    let list = listing(&accepted.record, [accepted.record.devices.clone(), vec![device(44)]].concat());
    let changed = signed(&local.keys, &list, ACCEPTED_SEQ + 1);
    save_conflict(&mut local, &changed);
    let mut h = Harness::new(local, Some(changed.packet.clone())).await;
    h.manager.publication(Action::Confirm(changed.hash)).await.unwrap();
    assert!(h.manager.local().unwrap().records.pending[0].operation == PacketOperation::Resolve);
    h.clock.set_unix_seconds(NOW + crate::account::RECORD_LIFETIME_SECONDS + 1);
    h.reload().await;
    finds(&h, &accepted);
    assert_eq!(refresh(&mut h).await, Ok(()));
    let sent = last_sent(&h);
    assert_eq!(sent.record.devices, list.devices);
    finds(&h, &sent);
    assert_eq!(refresh(&mut h).await, Ok(()));
    assert!(h.manager.local_authorized());
}

/// A revoke needs a fresh base, and history is none.
#[tokio::test]
async fn history_is_no_base_for_a_revoke() {
    for expired in [false, true] {
        let local = linked_fixture();
        let old = history(&local, "before_the_link");
        let mut h = Harness::new(local, Some(old.packet)).await;
        h.clock.set_unix_seconds(if expired { 2001 } else { NOW });
        let before = h.bytes();
        let target = device(41).installation_id;
        let code = h.manager.publication(Action::Revoke(target)).await.unwrap_err().code;
        assert_eq!(code, ErrorCode::RecordUnavailable);
        assert_eq!(h.bytes(), before);
        h.no_effects();
    }
}

/// The place where a new list is staged asks whether the last lookup found the accepted record.
/// No caller has to: a refresh that finds nothing also ends well.
#[tokio::test]
async fn a_new_list_is_staged_only_on_a_list_that_the_last_lookup_found() {
    fn stage_add(h: &Harness) -> Result<(), ErrorCode> {
        let local = h.manager.local().unwrap();
        let new = crate::account::derive_device(Secret32::from([42; 32])).unwrap();
        let cert = crate::account::sign_cert(&local.keys, &new, DeviceKind::Desktop, NOW).unwrap();
        let mut records = local.records.clone();
        let base = records.accepted.as_ref().unwrap().hash;
        let generation = records.generation;
        records.stage_add(local, &cert, base, generation, NOW).map(|_| ()).map_err(|e| e.code)
    }
    let local = linked_fixture();
    let accepted = local.records.accepted.clone().unwrap();
    let old = history(&local, "same");
    let renewed = signed(&local.keys, &accepted.record, ACCEPTED_SEQ + 1);
    let mut h = Harness::new(local, None).await;
    assert_eq!(stage_add(&h), Err(ErrorCode::RecordUnavailable), "no lookup yet");
    for (case, answer) in [("older copy", Some(&old)), ("nothing", None), ("no answer", None)] {
        finds(&h, &accepted);
        assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
        assert_eq!(stage_add(&h), Ok(()), "{case}");
        *h.backend.lookup.lock().unwrap() = answer.map(|a| a.packet.clone());
        h.backend.unavailable.store(case == "no answer", Ordering::SeqCst);
        assert_eq!(refresh(&mut h).await.is_ok(), case != "no answer", "{case}");
        assert_eq!(stage_add(&h), Err(ErrorCode::RecordUnavailable), "{case}");
        h.backend.unavailable.store(false, Ordering::SeqCst);
    }
    // A renewal that another device shows is taken, but no lookup found it yet.
    finds(&h, &accepted);
    assert_eq!(refresh(&mut h).await, Ok(()));
    let request = h.manager.ready().unwrap();
    h.manager.apply_record_change(&renewed, request).await.unwrap();
    assert_eq!(stage_add(&h), Err(ErrorCode::RecordUnavailable));
    finds(&h, &renewed);
    assert_eq!(refresh(&mut h).await, Ok(()));
    assert_eq!(stage_add(&h), Ok(()));
}

/// One of my devices that shows history when it authenticates starts no conflict and gets no
/// session by it.
#[tokio::test]
async fn history_shown_at_authentication_is_no_conflict() {
    for list in ["same", "before_the_link", "with_a_revoked_device", "generation"] {
        let mut local = linked_fixture();
        wait_for(&mut local, "add");
        let old = history(&local, list);
        let mut h = Harness::new(local, None).await;
        let before = h.bytes();
        let request = h.manager.ready().unwrap();
        h.manager.apply_record_change(&old, request).await.unwrap_or_else(|e| panic!("{list}: {e:?}"));
        assert_eq!(h.bytes(), before, "{list}");
        assert!(h.manager.auth.registry.0.lock().unwrap().is_empty(), "{list}");
    }
}

/// A real conflict that a confirm finds while history is held takes its place, and stays.
#[tokio::test]
async fn a_real_conflict_takes_the_place_of_held_history() {
    let mut local = linked_fixture();
    let old = history(&local, "same");
    save_conflict(&mut local, &old);
    let mut other = local.records.accepted.as_ref().unwrap().record.clone();
    other.issued_at += 1;
    let real = signed(&local.keys, &other, ACCEPTED_SEQ);
    let mut h = Harness::new(local, Some(real.packet.clone())).await;
    let confirm = h.manager.publication(Action::Confirm(old.hash)).await;
    assert_eq!(confirm.unwrap_err().code, ErrorCode::RecordConflict);
    finds(&h, &old);
    assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict));
    assert!(h.manager.local().unwrap().records.conflict.as_ref().unwrap().hash == real.hash);
    h.no_effects();
}

/// Two of my devices change the list at once. The network keeps the higher seq: that device goes
/// on. The other one finds it as a conflict that the person can confirm, and its own revoke is in
/// the list that follows.
#[tokio::test]
async fn of_two_changes_at_once_the_lower_seq_shows_the_conflict_and_keeps_its_revoke() {
    let (mut a, mut b) = (local_fixture(1), local_fixture(1));
    let mine = |local: &LocalAccount| local.records.accepted.as_ref().unwrap().record.devices[0].clone();
    let (dev_a, dev_b) = (mine(&a), mine(&b));
    let record = listing(
        &a.records.accepted.as_ref().unwrap().record,
        vec![dev_a.clone(), dev_b.clone(), device(41), device(42)],
    );
    let base = signed(&a.keys, &record, ACCEPTED_SEQ);
    for local in [&mut a, &mut b] {
        local.records.tombstones.clear();
        local.records.accepted = Some(base.clone());
    }
    let mut a = Harness::new(a, Some(base.packet.clone())).await;
    let mut b = Harness::new(b, Some(base.packet.clone())).await;
    b.clock.set_unix_seconds(NOW + 1);
    a.manager.publication(Action::Revoke(device(41).installation_id)).await.unwrap();
    b.manager.publication(Action::Revoke(device(42).installation_id)).await.unwrap();
    let (from_a, from_b) = (last_sent(&a), last_sent(&b));
    assert!(from_a.seq < from_b.seq);

    finds(&b, &from_b);
    assert_eq!(refresh(&mut b).await, Ok(()));
    // A node that still has the change that lost is no news to the winner.
    finds(&b, &from_a);
    assert_eq!(refresh(&mut b).await, Ok(()));
    assert_eq!(b.manager.local().unwrap().records.state, PublicationState::Observed);
    assert!(b.manager.local_authorized());

    finds(&a, &from_b);
    assert_eq!(refresh(&mut a).await, Err(ErrorCode::RecordConflict));
    assert!(!a.manager.local_authorized());
    a.reload().await;
    let shown = a.manager.view().publication;
    assert_eq!(shown.conflict_hash, Some(from_b.hash));
    a.manager.publication(Action::Confirm(from_b.hash)).await.unwrap();
    let resolved = last_sent(&a);
    assert_eq!(resolved.record.devices, listing(&record, vec![dev_a, dev_b]).devices);
    finds(&a, &resolved);
    assert_eq!(refresh(&mut a).await, Ok(()));
    let records = &a.manager.local().unwrap().records;
    assert_eq!(records.state, PublicationState::Observed);
    assert!(records.tombstones.iter().any(|t| t.target_installation == device(41).installation_id));
}

/// The clock was wrong once: a lookup then found my renewal, which looked like one from the future
/// and only raised the highest seq seen. The accepted record, or one before it, is no conflict
/// after that. The renewal goes on.
#[tokio::test]
async fn a_higher_seq_without_its_record_does_not_lock_the_account() {
    for list in ["accepted", "same", "before_the_link"] {
        for saved in [false, true] {
            let case = format!("{list} saved={saved}");
            let mut local = linked_fixture();
            wait_for(&mut local, "renewal");
            let renewal = local.records.pending[0].signed.clone();
            let accepted = local.records.accepted.clone().unwrap();
            let found = if list == "accepted" { accepted } else { history(&local, list) };
            let mut h = Harness::new(local, Some(renewal.packet.clone())).await;
            h.clock.set_unix_seconds(NOW - 400);
            assert_eq!(refresh(&mut h).await, Err(ErrorCode::AccountRestricted), "{case}");
            assert_eq!(h.manager.local().unwrap().records.observed_seq, renewal.seq, "{case}");
            h.clock.set_unix_seconds(NOW);
            if saved {
                // As earlier versions left it.
                let mut records = h.manager.local().unwrap().records.clone();
                records.conflict = Some(found.clone());
                records.state = PublicationState::Conflict;
                records.pending[0].status = PacketStatus::Held;
                let request = h.manager.ready().unwrap();
                h.manager.commit_records(records, request).await.unwrap();
            }
            finds(&h, &found);
            assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
            assert!(h.manager.local().unwrap().records.conflict.is_none(), "{case}");
            assert!(!h.manager.local_authorized(), "{case}");
            assert!(last_sent(&h).hash == renewal.hash, "{case}");
            finds(&h, &renewal);
            assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
            assert!(h.manager.local_authorized(), "{case}");
        }
    }
}

/// An add that expired before it was observed is signed again only on a list that the lookup
/// found. Without one, and with another device in the list, it is dropped and the accepted list
/// goes on. A revoke still goes out.
#[tokio::test]
async fn an_expired_add_is_not_signed_again_without_a_confirmed_list() {
    for found in ["accepted", "same", "before_the_link", "nothing"] {
        for change in ["add", "revoke"] {
            let case = format!("{change}, found {found}");
            let mut local = linked_fixture();
            wait_for(&mut local, change);
            let accepted = local.records.accepted.clone().unwrap();
            let changed = local.records.pending[0].signed.record.devices.clone();
            let answer = match found {
                "nothing" => None,
                "accepted" => Some(accepted.clone()),
                list => Some(history(&local, list)),
            };
            let mut h = Harness::new(local, answer.map(|a| a.packet)).await;
            h.clock.set_unix_seconds(2001);
            assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
            let dropped = change == "add" && found != "accepted";
            let wanted = if dropped { &accepted.record.devices } else { &changed };
            let sent = last_sent(&h);
            assert_eq!(&sent.record.devices, wanted, "{case}");
            finds(&h, &sent);
            assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
            assert!(h.manager.local_authorized(), "{case}");
            assert!(h.manager.local().unwrap().records.pending.is_empty(), "{case}");
        }
    }
}

/// A recovery that knew no list to replace, off for a week: its first packet, found after it was
/// signed again, is not the list it replaces. The person can confirm the second one.
#[tokio::test]
async fn a_recovery_never_revokes_its_own_device() {
    let (local, _) = recovery_fixture();
    let mut h = Harness::new(local, None).await;
    assert_eq!(refresh(&mut h).await, Ok(()));
    let first = last_sent(&h);
    h.clock.set_unix_seconds(NOW + crate::account::RECORD_LIFETIME_SECONDS + 1);
    assert_eq!(refresh(&mut h).await, Ok(()));
    let second = last_sent(&h);
    assert!(second.seq > first.seq);
    for found in [&first, &second] {
        finds(&h, found);
        assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict));
        assert!(h.manager.local().unwrap().records.tombstones.is_empty());
    }
    h.manager.publication(Action::Confirm(second.hash)).await.unwrap();
    let resolved = last_sent(&h);
    finds(&h, &resolved);
    assert_eq!(refresh(&mut h).await, Ok(()));
    assert!(h.manager.local_authorized());
    assert!(h.manager.local().unwrap().records.tombstones.is_empty());
}

/// Mine was never observed. Another device recovered the account three days later, and mine comes
/// back after a week, finds nothing and signs again. The other one is no list that I replaced.
#[tokio::test]
async fn an_old_unfinished_recovery_shows_a_newer_one_as_a_conflict() {
    let (local, _) = recovery_fixture();
    let mut h = Harness::new(local, None).await;
    assert_eq!(refresh(&mut h).await, Ok(()));
    let day_3 = NOW + 3 * 86_400;
    let newer = IdentityRecord {
        generation: Generation([8; 16]),
        issued_at: day_3,
        expires_at: day_3 + crate::account::RECORD_LIFETIME_SECONDS,
        devices: vec![device(60)],
    };
    let newer = signed(&h.manager.local().unwrap().keys, &newer, day_3 * 1_000_000);
    h.clock.set_unix_seconds(NOW + crate::account::RECORD_LIFETIME_SECONDS + 1);
    assert_eq!(refresh(&mut h).await, Ok(()));
    assert!(last_sent(&h).seq > newer.seq);
    let sent = h.backend.published.load(Ordering::SeqCst);
    finds(&h, &newer);
    assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict));
    assert_eq!(h.manager.view().publication.conflict_hash, Some(newer.hash));
    assert!(h.manager.local().unwrap().records.tombstones.is_empty());
    assert_eq!(h.backend.published.load(Ordering::SeqCst), sent);
}

/// The account of `linked_fixture` recovered by phrase on a new device, and records of the list
/// it replaces: (first, renewed by an old device with one more device, before the first).
fn recovery_fixture() -> (LocalAccount, [SignedRecord; 3]) {
    let keys = crate::account::derive_account(&Secret32::from([1; 32])).unwrap();
    let local = crate::account::recovery::local_account(keys, PublishIntent::Replacement, 1).unwrap();
    let record = IdentityRecord {
        generation: Generation([7; 16]),
        issued_at: 900,
        expires_at: 2000,
        devices: vec![],
    };
    let at = |devices, seq| signed(&local.keys, &listing(&record, devices), seq);
    let old = [
        at(vec![device(50), device(51)], OLD_SEQ),
        at(vec![device(50), device(51), device(52)], OLD_SEQ + 10),
        at(vec![device(50)], OLD_SEQ - 10),
    ];
    (local, old)
}

/// A recovery whose replacement has not reached the network is not locked out by the list that it
/// replaces.
#[tokio::test]
async fn the_replaced_list_does_not_lock_out_a_recovery() {
    for saved in [false, true] {
        let case = format!("saved={saved}");
        let (local, [old, renewed, before]) = recovery_fixture();
        let mut h = Harness::new(local, Some(old.packet.clone())).await;
        assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
        let replacement = last_sent(&h);
        if saved {
            // As earlier versions left it.
            let mut records = h.manager.local().unwrap().records.clone();
            records.observed_seq = renewed.seq;
            records.conflict = Some(renewed.clone());
            records.state = PublicationState::Conflict;
            records.pending[0].status = PacketStatus::Held;
            let request = h.manager.ready().unwrap();
            h.manager.commit_records(records, request).await.unwrap();
        }
        for found in [&old, &renewed, &before, &old] {
            finds(&h, found);
            let sent = h.backend.published.load(Ordering::SeqCst);
            assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
            assert_eq!(h.backend.published.load(Ordering::SeqCst), sent + 1, "{case}");
            h.reload().await;
            let records = &h.manager.local().unwrap().records;
            assert!(records.conflict.is_none(), "{case}");
            assert!(records.pending[0].signed.hash == replacement.hash, "{case}");
            assert!(last_sent(&h).hash == replacement.hash, "put again: {case}");
            assert!(!h.manager.local_authorized(), "{case}");
        }
        // The devices of every list it replaces are revoked, once each.
        let mut revoked: Vec<_> = h.manager.local().unwrap().records.tombstones.iter()
            .map(|t| t.target_installation).collect();
        revoked.sort();
        let mut wanted = [50, 51, 52].map(|d| device(d).installation_id);
        wanted.sort();
        assert_eq!(revoked, wanted, "{case}");
        finds(&h, &replacement);
        assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
        assert!(h.manager.local_authorized(), "{case}");
        finds(&h, &renewed);
        assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
        assert!(h.manager.local_authorized(), "{case}");
    }
}

/// What the person did not replace stays a conflict: a list that an old device made after the
/// replacement, and another recovery of the account, also one from before mine.
#[tokio::test]
async fn a_recovery_still_meets_a_newer_list_and_another_recovery() {
    for other_recovery in [false, true] {
        let (local, [old, ..]) = recovery_fixture();
        let mut h = Harness::new(local, Some(old.packet.clone())).await;
        assert_eq!(refresh(&mut h).await, Ok(()));
        let mut record = old.record.clone();
        let mut seq = last_sent(&h).seq + 1;
        if other_recovery {
            record.generation = Generation([8; 16]);
            seq = OLD_SEQ + 1;
        }
        let other = signed(&h.manager.local().unwrap().keys, &record, seq);
        finds(&h, &other);
        assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict), "{other_recovery}");
        let records = &h.manager.local().unwrap().records;
        assert!(records.conflict.as_ref().unwrap().hash == other.hash, "{other_recovery}");
        assert_eq!(records.tombstones.len(), 2, "{other_recovery}");
    }
}

fn can_replace(h: &Harness) -> bool {
    h.manager.view().publication.can_replace_conflict
}
async fn confirm(h: &mut Harness, shown: &SignedRecord) -> Result<(), ErrorCode> {
    h.manager.publication(Action::Confirm(shown.hash)).await.map_err(|e| e.code)
}
fn revoked(h: &Harness) -> Vec<InstallationId> {
    let tombstones = &h.manager.local().unwrap().records.tombstones;
    let mut revoked: Vec<_> = tombstones.iter().map(|t| t.target_installation).collect();
    revoked.sort();
    revoked
}
fn ids<const N: usize>(seeds: [u8; N]) -> Vec<InstallationId> {
    let mut ids = seeds.map(|seed| device(seed).installation_id).to_vec();
    ids.sort();
    ids
}
fn sent(h: &Harness) -> usize {
    h.backend.published.load(Ordering::SeqCst)
}
/// A recovery whose first lookup found nothing and signed its replacement, and that then found
/// `list`.
async fn late_find(local: LocalAccount, list: &SignedRecord) -> Harness {
    let mut h = Harness::new(local, None).await;
    assert_eq!(refresh(&mut h).await, Ok(()));
    finds(&h, list);
    assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict));
    h
}

/// The way out of a recovery that found the list it replaces too late: the person presses, the
/// devices of that list are out, and the account is good once the new replacement is found.
#[tokio::test]
async fn a_recovery_replaces_a_list_that_it_found_late_when_the_person_says_so() {
    for expired in [false, true] {
        let (local, [old, ..]) = recovery_fixture();
        let mut h = late_find(local, &old).await;
        let first = last_sent(&h);
        h.clock.set_unix_seconds(if expired { 2001 } else { NOW });
        h.reload().await;
        assert!(can_replace(&h), "expired={expired}");
        for _ in 0..2 {
            assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict), "expired={expired}");
        }
        assert_eq!((sent(&h), revoked(&h)), (1, vec![]), "nothing without the press");

        assert_eq!(confirm(&mut h, &old).await, Ok(()), "expired={expired}");
        h.reload().await;
        let second = last_sent(&h);
        assert_eq!(sent(&h), 2);
        assert!(second.seq > first.seq && second.seq > old.seq);
        let local = h.manager.local().unwrap();
        let me: Vec<_> = second.record.devices.iter().map(|d| d.installation_id).collect();
        assert_eq!(me, [local.device.installation_id()]);
        assert_eq!(second.record.generation, local.records.generation);
        assert_eq!(revoked(&h), ids([50, 51]));
        assert!(!can_replace(&h));
        assert!(!h.manager.local_authorized(), "no authority before it is found");

        // A node that still has the old list is no news.
        for _ in 0..2 {
            assert_eq!(refresh(&mut h).await, Ok(()), "expired={expired}");
            assert!(last_sent(&h).hash == second.hash);
            assert!(!h.manager.local_authorized());
        }
        finds(&h, &second);
        assert_eq!(refresh(&mut h).await, Ok(()));
        assert!(h.manager.local_authorized());
        finds(&h, &old);
        assert_eq!(refresh(&mut h).await, Ok(()));
        assert!(h.manager.local_authorized());
        assert_eq!(revoked(&h), ids([50, 51]));
    }
}

/// The person agreed to the list on the screen, not to what the lookup finds at the press.
#[tokio::test]
async fn a_press_for_a_list_that_changed_is_refused_and_shows_the_new_one() {
    let (local, [old, renewed, _]) = recovery_fixture();
    let mut h = late_find(local, &old).await;
    for answer in ["nothing", "no answer", "renewed"] {
        *h.backend.lookup.lock().unwrap() = (answer == "renewed").then(|| renewed.packet.clone());
        h.backend.unavailable.store(answer == "no answer", Ordering::SeqCst);
        let refused = match answer {
            "renewed" => ErrorCode::RecordConflict,
            _ => ErrorCode::RecordUnavailable,
        };
        assert_eq!(confirm(&mut h, &old).await, Err(refused), "{answer}");
        h.reload().await;
        assert_eq!((sent(&h), revoked(&h)), (1, vec![]), "{answer}");
        let shown = if answer == "renewed" { &renewed } else { &old };
        assert_eq!(h.manager.view().publication.conflict_hash, Some(shown.hash), "{answer}");
        assert!(can_replace(&h), "{answer}");
    }
    assert_eq!(confirm(&mut h, &old).await, Err(ErrorCode::RecordConflict));
    assert_eq!(confirm(&mut h, &renewed).await, Ok(()));
    assert_eq!(revoked(&h), ids([50, 51, 52]));
}

/// With a clock that is behind, no packet above my first one can be signed, and a list may look
/// like one from the future: nothing changes.
#[tokio::test]
async fn a_press_with_a_wrong_clock_changes_nothing() {
    for (now, shown) in [(NOW - 400, true), (NOW - 500, false)] {
        let (local, [old, ..]) = recovery_fixture();
        let mut h = late_find(local, &old).await;
        h.clock.set_unix_seconds(now);
        assert_eq!(can_replace(&h), shown);
        assert_eq!(confirm(&mut h, &old).await, Err(ErrorCode::AccountRestricted));
        h.reload().await;
        assert_eq!((sent(&h), revoked(&h)), (1, vec![]));
        h.clock.set_unix_seconds(NOW);
        assert!(can_replace(&h));
        assert_eq!(confirm(&mut h, &old).await, Ok(()));
    }
}

/// The person confirms a list that another own device showed, while the lookup does not find it: this
/// device takes that signed list as it is, and signs nothing.
#[tokio::test]
async fn a_press_takes_the_list_that_is_held_when_the_lookup_finds_nothing_newer() {
    for (case, taken) in [
        ("nothing waits", true),
        ("renewal", true),
        ("add", false),
        ("revoke", false),
        ("resolve", false),
        ("same seq", false),
        ("a higher seq was seen", false),
        ("expired", false),
        ("without this device", false),
        ("another recovery", false),
        ("with a revoked device", false),
    ] {
        for answer in ["nothing", "older", "no answer"] {
            let mut local = linked_fixture();
            let accepted = local.records.accepted.clone().unwrap();
            let mut record = accepted.record.clone();
            record.devices.retain(|d| *d != device(41));
            let mut seq = ACCEPTED_SEQ + 30;
            match case {
                "renewal" | "add" | "revoke" | "resolve" => wait_for(&mut local, case),
                "same seq" => seq = ACCEPTED_SEQ,
                "expired" => record.expires_at = NOW - 1,
                "without this device" => record.devices = vec![device(41)],
                "another recovery" => record.generation = Generation([8; 16]),
                "with a revoked device" => record = listing(&record, [record.devices.clone(), vec![device(43)]].concat()),
                _ => {}
            }
            let held = signed(&local.keys, &record, seq);
            save_conflict(&mut local, &held);
            if case == "a higher seq was seen" {
                local.records.observed_seq += 1;
            }
            let older = if case == "same seq" { history(&local, "same") } else { accepted.clone() };
            let found = (answer == "older").then_some(older.packet);
            let mut h = Harness::new(local, found).await;
            h.backend.unavailable.store(answer == "no answer", Ordering::SeqCst);
            let result = confirm(&mut h, &held).await;
            h.reload().await;
            let publication = h.manager.view().publication;
            assert_eq!((sent(&h), revoked(&h)), (0, if case == "revoke" { ids([41, 43]) } else { ids([43]) }));
            if !taken || answer == "no answer" {
                let refused = if answer == "no answer" { ErrorCode::RecordUnavailable } else { ErrorCode::RecordConflict };
                assert_eq!(result, Err(refused), "{case} {answer}");
                assert_eq!(publication.conflict_hash, Some(held.hash), "{case} {answer}");
                assert_eq!(publication.accepted_hash, Some(accepted.hash), "{case} {answer}");
                continue;
            }
            assert_eq!(result, Ok(()), "{case} {answer}");
            assert_eq!((publication.accepted_hash, publication.conflict_hash), (Some(held.hash), None), "{case} {answer}");
            assert_eq!((publication.state, publication.pending_count), (PublicationState::Pending, 0), "{case} {answer}");
            assert!(h.manager.local_authorized(), "{case} {answer}");
            // The next look puts the same packet, as that of any accepted list.
            assert_eq!(refresh(&mut h).await, Ok(()), "{case} {answer}");
            assert!(last_sent(&h).hash == held.hash, "{case} {answer}");
            assert_eq!(h.manager.view().publication.state, PublicationState::Observed, "{case} {answer}");
        }
    }
}

/// Every other conflict is as it was: the person cannot replace the list.
#[tokio::test]
async fn no_other_conflict_can_be_replaced() {
    // Lists of the account that this device is in, or was.
    for case in ["another own device", "same seq", "another recovery", "an add waits", "a renewal waits"] {
        let mut local = linked_fixture();
        let accepted = local.records.accepted.clone().unwrap();
        let mut record = accepted.record.clone();
        let mut seq = ACCEPTED_SEQ + 30;
        match case {
            "same seq" => (record.issued_at, seq) = (901, ACCEPTED_SEQ),
            "another recovery" => {
                record = IdentityRecord { generation: Generation([8; 16]), devices: vec![device(60)], ..record }
            }
            _ => record = listing(&record, [record.devices.clone(), vec![device(44)]].concat()),
        }
        match case {
            "an add waits" => wait_for(&mut local, "add"),
            "a renewal waits" => wait_for(&mut local, "renewal"),
            _ => {}
        }
        let found = signed(&local.keys, &record, seq);
        let mut h = Harness::new(local, Some(found.packet.clone())).await;
        assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict), "{case}");
        assert!(!can_replace(&h), "{case}");
        if case == "another recovery" {
            assert_eq!(confirm(&mut h, &found).await, Err(ErrorCode::AccountRestricted), "{case}");
        }
        assert_eq!(revoked(&h), ids([43]), "{case}");
    }

    // A new account, not a recovery, meets another list before its first packet was found.
    let (mut local, [old, ..]) = recovery_fixture();
    local.intent = PublishIntent::LocalCreate;
    let mut h = late_find(local, &old).await;
    assert!(!can_replace(&h));
    assert_eq!(confirm(&mut h, &old).await, Err(ErrorCode::AccountRestricted));

    // A recovery that found its list at once, and then another recovery.
    let (local, [old, ..]) = recovery_fixture();
    let mut h = Harness::new(local, Some(old.packet.clone())).await;
    assert_eq!(refresh(&mut h).await, Ok(()));
    let other = IdentityRecord { generation: Generation([8; 16]), devices: vec![device(60)], ..old.record.clone() };
    let other = signed(&h.manager.local().unwrap().keys, &other, OLD_SEQ + 1);
    finds(&h, &other);
    assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict));
    assert!(!can_replace(&h));
    assert_eq!(confirm(&mut h, &other).await, Err(ErrorCode::AccountRestricted));
    assert_eq!(revoked(&h), ids([50, 51]));

    // My own first packet, found after I signed again.
    let (local, _) = recovery_fixture();
    let mut h = Harness::new(local, None).await;
    assert_eq!(refresh(&mut h).await, Ok(()));
    let first = last_sent(&h);
    h.clock.set_unix_seconds(NOW + crate::account::RECORD_LIFETIME_SECONDS + 1);
    assert_eq!(refresh(&mut h).await, Ok(()));
    finds(&h, &first);
    assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict));
    assert!(!can_replace(&h));
}

/// My first replacement did reach a node: found after the press, it is a normal conflict that the
/// person confirms. The devices of the replaced list stay out.
#[tokio::test]
async fn the_first_replacement_found_after_the_press_can_be_confirmed() {
    let (local, [old, ..]) = recovery_fixture();
    let mut h = late_find(local, &old).await;
    let first = last_sent(&h);
    assert_eq!(confirm(&mut h, &old).await, Ok(()));
    finds(&h, &first);
    assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict));
    assert!(!can_replace(&h));
    assert_eq!(confirm(&mut h, &first).await, Ok(()));
    let resolved = last_sent(&h);
    finds(&h, &resolved);
    assert_eq!(refresh(&mut h).await, Ok(()));
    assert!(h.manager.local_authorized());
    assert_eq!(revoked(&h), ids([50, 51]));
}

/// A list of the generation of `old` that names the transport key of this device under another
/// installation. Any device that has the account key can sign one.
fn naming_my_key(local: &LocalAccount, old: &SignedRecord) -> SignedRecord {
    let mut other = device(70);
    other.transport_public_key = local.device.transport_public_key();
    signed(&local.keys, &listing(&old.record, vec![device(50), other]), OLD_SEQ + 10)
}

/// This device never revokes itself: such a revoke has no end and locks the account for good.
#[tokio::test]
async fn a_press_for_a_list_that_names_this_devices_key_does_not_revoke_it() {
    let (local, [old, ..]) = recovery_fixture();
    let list = naming_my_key(&local, &old);
    let mut h = late_find(local, &list).await;
    assert_eq!(confirm(&mut h, &list).await, Ok(()));
    h.reload().await;
    assert_eq!(revoked(&h), ids([50]));
    let mine = last_sent(&h);
    is_good(&mut h, &mine).await;
}

/// The same for a recovery that knew its list, and takes a later copy of it without a question.
#[tokio::test]
async fn a_later_copy_that_names_this_devices_key_does_not_revoke_it() {
    let (local, [old, ..]) = recovery_fixture();
    let list = naming_my_key(&local, &old);
    let mut h = Harness::new(local, Some(old.packet.clone())).await;
    assert_eq!(refresh(&mut h).await, Ok(()));
    finds(&h, &list);
    assert_eq!(refresh(&mut h).await, Ok(()));
    h.reload().await;
    assert_eq!(revoked(&h), ids([50, 51]));
    let mine = last_sent(&h);
    is_good(&mut h, &mine).await;
}

/// The person agreed to one list. A week later the replacement has expired, and it is signed again
/// above all that happened meanwhile, whether the lookup finds nothing or a stale copy of that list.
/// A later list of the same generation is a new question then: it may be the answer of another
/// recovery to mine.
#[tokio::test]
async fn an_expired_replacement_asks_again_about_a_later_list() {
    for (pressed, stale) in [(false, false), (false, true), (true, false), (true, true)] {
        let case = format!("pressed={pressed}, stale={stale}");
        let (local, [old, ..]) = recovery_fixture();
        let mut h = if pressed {
            let mut h = late_find(local, &old).await;
            assert_eq!(confirm(&mut h, &old).await, Ok(()));
            h
        } else {
            let mut h = Harness::new(local, Some(old.packet.clone())).await;
            assert_eq!(refresh(&mut h).await, Ok(()));
            h
        };
        let day_3 = NOW + 3 * 86_400;
        let later = IdentityRecord {
            issued_at: day_3,
            expires_at: day_3 + crate::account::RECORD_LIFETIME_SECONDS,
            ..listing(&old.record, vec![device(50), device(61)])
        };
        let later = signed(&h.manager.local().unwrap().keys, &later, day_3 * 1_000_000);
        h.clock.set_unix_seconds(NOW + crate::account::RECORD_LIFETIME_SECONDS + 1);
        h.reload().await;
        *h.backend.lookup.lock().unwrap() = stale.then(|| old.packet.clone());
        assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
        let again = last_sent(&h);
        assert!(again.seq > later.seq);
        assert_eq!(revoked(&h), ids([50, 51]), "the revokes stay");

        finds(&h, &later);
        assert_eq!(refresh(&mut h).await, Err(ErrorCode::RecordConflict), "{case}");
        only_shows(&mut h, &later, true).await;
        assert_eq!(revoked(&h), ids([50, 51]), "{case}");
        assert_eq!(confirm(&mut h, &later).await, Ok(()));
        assert_eq!(revoked(&h), ids([50, 51, 61]));
        let mine = last_sent(&h);
        is_good(&mut h, &mine).await;
    }
}

/// Nothing to ask when the replacement that was signed again is what the next lookup finds.
#[tokio::test]
async fn an_expired_replacement_goes_on_without_a_question_once_it_is_found() {
    for stale in [false, true] {
        let (local, [old, ..]) = recovery_fixture();
        let mut h = Harness::new(local, Some(old.packet.clone())).await;
        assert_eq!(refresh(&mut h).await, Ok(()));
        h.clock.set_unix_seconds(NOW + crate::account::RECORD_LIFETIME_SECONDS + 1);
        *h.backend.lookup.lock().unwrap() = stale.then(|| old.packet.clone());
        assert_eq!(refresh(&mut h).await, Ok(()));
        let mine = last_sent(&h);
        is_good(&mut h, &mine).await;
        assert_eq!(revoked(&h), ids([50, 51]));
    }
}

/// Two devices recover the account at once, neither finds the other's list at first, and the second
/// one has the higher seq. The network keeps that one.
async fn two_recoveries() -> (Harness, Harness, SignedRecord) {
    let (a, b) = (recovery_fixture().0, recovery_fixture().0);
    let (mut a, mut b) = (Harness::new(a, None).await, Harness::new(b, None).await);
    b.clock.set_unix_seconds(NOW + 1);
    assert_eq!(refresh(&mut a).await, Ok(()));
    assert_eq!(refresh(&mut b).await, Ok(()));
    let from_b = last_sent(&b);
    finds(&a, &from_b);
    assert_eq!(refresh(&mut a).await, Err(ErrorCode::RecordConflict));
    assert!(can_replace(&a));
    (a, b, from_b)
}
/// `h` meets `list` as a conflict, and by itself it sends nothing, however often it looks.
async fn only_shows(h: &mut Harness, list: &SignedRecord, button: bool) {
    let before = sent(h);
    finds(h, list);
    for _ in 0..3 {
        assert_eq!(refresh(h).await, Err(ErrorCode::RecordConflict));
    }
    assert_eq!(sent(h), before);
    assert_eq!(can_replace(h), button);
    assert_eq!(h.manager.view().publication.conflict_hash, Some(list.hash));
    assert!(!h.manager.local_authorized());
}
async fn is_good(h: &mut Harness, list: &SignedRecord) {
    finds(h, list);
    assert_eq!(refresh(h).await, Ok(()));
    assert!(h.manager.local_authorized());
}

/// The recovery that was good already is replaced: it sees the conflict, without the button.
#[tokio::test]
async fn a_finished_recovery_that_another_replaces_only_shows_it() {
    let (mut a, mut b, from_b) = two_recoveries().await;
    is_good(&mut b, &from_b).await;
    assert_eq!(confirm(&mut a, &from_b).await, Ok(()));
    let from_a = last_sent(&a);
    is_good(&mut a, &from_a).await;
    only_shows(&mut b, &from_a, false).await;
    assert_eq!(confirm(&mut b, &from_a).await, Err(ErrorCode::AccountRestricted));
}

/// Two unfinished recoveries: each can replace the other once, and every step needs a press. The
/// last press wins and the other device has no button any more.
#[tokio::test]
async fn two_recoveries_replace_each_other_only_by_a_press_and_not_for_ever() {
    let (mut a, mut b, from_b) = two_recoveries().await;
    assert_eq!(confirm(&mut a, &from_b).await, Ok(()));
    let from_a = last_sent(&a);
    only_shows(&mut b, &from_a, true).await;
    assert_eq!(confirm(&mut b, &from_a).await, Ok(()));
    let again = last_sent(&b);
    assert!(again.seq > from_a.seq && from_a.seq > from_b.seq);
    only_shows(&mut a, &again, false).await;
    assert_eq!(confirm(&mut a, &again).await, Err(ErrorCode::AccountRestricted));
    is_good(&mut b, &again).await;
}

/// Both press at the same time, each for the other's first list. The higher seq goes on, and the
/// other one shows it, without the button.
#[tokio::test]
async fn of_two_recoveries_that_press_at_once_one_goes_on() {
    let (mut a, mut b, from_b) = two_recoveries().await;
    let first_a = last_sent(&a);
    only_shows(&mut b, &first_a, true).await;
    assert_eq!(confirm(&mut a, &from_b).await, Ok(()));
    b.clock.set_unix_seconds(NOW + 2);
    assert_eq!(confirm(&mut b, &first_a).await, Ok(()));
    let (from_a, from_b) = (last_sent(&a), last_sent(&b));
    assert!(from_b.seq > from_a.seq);
    only_shows(&mut a, &from_b, false).await;
    finds(&b, &from_a);
    assert_eq!(refresh(&mut b).await, Ok(()));
    is_good(&mut b, &from_b).await;
}

#[path = "erase_tests.rs"]
mod erase_tests;
#[path = "gone_device_tests.rs"]
mod gone_device_tests;

/// Another device, whose clock is ahead, changed the list. This one takes device 41 out before its own clock is
/// that far. The other one did not see it and renews its list after `away`: that stays below the removal.
#[tokio::test]
async fn a_change_stays_above_the_list_of_a_device_whose_clock_was_ahead() {
    for ahead in [0, 200] {
        let fixture = || {
            let mut local = linked_fixture();
            let mut list = local.records.accepted.as_ref().unwrap().record.clone();
            (list.issued_at, list.expires_at) = (NOW + ahead, NOW + ahead + 600);
            let old = signed(&local.keys, &list, (NOW + ahead) * 1_000_000);
            local.records.accepted = Some(old.clone());
            (local.records.observed_seq, local.records.allocated_seq) = (old.seq, old.seq);
            (local, old)
        };
        let (local, old) = fixture();
        let mut other = Harness::new(fixture().0, None).await;
        let mut h = Harness::new(local, Some(old.packet.clone())).await;
        h.manager.publication(Action::Revoke(device(41).installation_id)).await.unwrap();
        let removal = last_sent(&h);
        assert_eq!(removal.record.devices.len(), 1);
        for away in [22 * 3600, 30 * 86_400] {
            other.clock.set_unix_seconds(NOW + away);
            assert_eq!(refresh(&mut other).await, Ok(()));
            let renewal = last_sent(&other);
            assert_eq!(renewal.record.issued_at, NOW + away);
            assert!(old.seq < renewal.seq && renewal.seq < removal.seq, "{ahead} s ahead, {away} s away");
            finds(&other, &renewal);
            assert_eq!(refresh(&mut other).await, Ok(()));
            *other.backend.lookup.lock().unwrap() = None;
        }
    }
}

/// The network refused my renewal, and an earlier version held that in Conflict. It is none: the accepted list
/// counts again, and the renewal is signed again.
#[tokio::test]
async fn a_refused_renewal_that_was_saved_as_a_conflict_is_none() {
    let mut local = linked_fixture();
    wait_for(&mut local, "renewal");
    local.records.pending[0].status = PacketStatus::Held;
    local.records.state = PublicationState::Conflict;
    let saved = local.records.pending[0].signed.hash;
    let mut h = Harness::new(local, None).await;
    assert!(!h.manager.local_authorized());
    assert_eq!(refresh(&mut h).await, Ok(()));
    assert!(h.manager.local_authorized());
    assert!(last_sent(&h).hash != saved);
}

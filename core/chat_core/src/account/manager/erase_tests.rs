//! When the account of this device may be erased (2026-12-31 spec 2).
use super::*;

/// The list of `linked_fixture` without this device, made after it.
fn without_me(local: &LocalAccount) -> SignedRecord {
    list_of(local, vec![device(41)], ACCEPTED_SEQ + 1)
}
fn list_of(local: &LocalAccount, devices: Vec<RecordDevice>, seq: u64) -> SignedRecord {
    let accepted = &local.records.accepted.as_ref().unwrap().record;
    signed(&local.keys, &listing(accepted, devices), seq)
}
fn me(local: &LocalAccount) -> RecordDevice {
    RecordDevice {
        installation_id: local.device.installation_id(),
        transport_public_key: local.device.transport_public_key(),
        kind: DeviceKind::Desktop,
    }
}
fn began(h: &Harness) -> bool {
    h._dir.path().join("account.erase").exists()
}
fn offers(h: &Harness) -> bool {
    h.manager.view().publication.left_out
}
async fn erase(h: &mut Harness) -> Result<(), ErrorCode> {
    h.manager.erase(None).await.map_err(|e| e.code)
}
/// A refusal changes nothing.
async fn refused(h: &mut Harness, code: ErrorCode, case: &str) {
    let before = h.bytes();
    assert_eq!(erase(h).await, Err(code), "{case}");
    assert!(!began(h), "{case}");
    assert_eq!(h.bytes(), before, "{case}");
    assert!(h.manager.store.load_account().await.unwrap().is_some(), "{case}");
}

#[tokio::test]
async fn a_current_list_without_this_device_lets_it_go() {
    for case in [
        "not_seen_yet",
        "held_as_a_conflict",
        "after_a_conflict_that_had_me",
        "as_old_as_a_conflict_that_had_me",
        "told_by_the_other_device",
        "another_recovery",
        "nobody_left_that_i_know",
        "a_renewal_of_mine_waits",
        "an_add_of_mine_waits",
    ] {
        let mut local = linked_fixture();
        let mut list = without_me(&local);
        match case {
            "not_seen_yet" => {}
            "held_as_a_conflict" => save_conflict(&mut local, &list),
            "after_a_conflict_that_had_me" | "as_old_as_a_conflict_that_had_me" => {
                let devices = vec![me(&local), device(41), device(44)];
                let held = list_of(&local, devices, ACCEPTED_SEQ + 1);
                save_conflict(&mut local, &held);
                if case.starts_with("after") {
                    list = list_of(&local, vec![device(41)], ACCEPTED_SEQ + 2);
                }
            }
            "told_by_the_other_device" => {
                let told = revoke(&local, &me(&local));
                local.records.tombstones.push(told);
            }
            "another_recovery" => {
                let mut record = list.record.clone();
                record.generation = Generation([9; 16]);
                record.devices = vec![device(45)];
                list = signed(&local.keys, &record, ACCEPTED_SEQ + 1);
            }
            "nobody_left_that_i_know" => {
                list = list_of(&local, vec![device(46)], ACCEPTED_SEQ + 1);
            }
            "a_renewal_of_mine_waits" => wait_for(&mut local, "renewal"),
            "an_add_of_mine_waits" => wait_for(&mut local, "add"),
            _ => unreachable!(),
        }
        let mut h = Harness::new(local, Some(list.packet.clone())).await;
        let _ = refresh(&mut h).await;
        assert!(offers(&h), "{case}");
        h.reload().await;
        assert!(offers(&h), "after a restart: {case}");
        assert_eq!(erase(&mut h).await, Ok(()), "{case}");
        assert!(began(&h), "{case}");
        // Nothing in this process opens the account over the mark.
        let locked = h.manager.store.load_account().await.err().map(|e| e.code);
        assert_eq!(locked, Some(ErrorCode::StorageLocked), "{case}");
    }
}

#[tokio::test]
async fn every_other_answer_keeps_the_account() {
    for case in [
        "my_accepted_list",
        "my_accepted_list_expired",
        "a_conflict_that_has_me",
        "my_installation_with_another_key",
        "my_key_under_another_installation",
        "before_i_was_linked",
        "older_than_one_i_saw",
        "as_old_as_my_accepted_list",
        "from_the_future",
        "issued_in_the_future",
        "expired",
        "names_a_device_that_i_revoked",
        "i_revoked_who_is_left",
        "nothing_found",
        "no_answer",
        "of_another_account",
    ] {
        let mut local = linked_fixture();
        let mut code = ErrorCode::AccountRestricted;
        let mut found = Some(without_me(&local).packet);
        let mut now = NOW;
        let mut put = |list: SignedRecord| found = Some(list.packet);
        match case {
            "my_accepted_list" => put(local.records.accepted.clone().unwrap()),
            "my_accepted_list_expired" => {
                put(local.records.accepted.clone().unwrap());
                now = 2001;
            }
            "a_conflict_that_has_me" => {
                let devices = vec![me(&local), device(41), device(44)];
                let list = list_of(&local, devices, ACCEPTED_SEQ + 1);
                save_conflict(&mut local, &list);
                put(list);
            }
            "my_installation_with_another_key" => {
                let mut other = me(&local);
                other.transport_public_key = device(47).transport_public_key;
                put(list_of(&local, vec![device(41), other], ACCEPTED_SEQ + 1));
            }
            "my_key_under_another_installation" => {
                let mut other = me(&local);
                other.installation_id = device(47).installation_id;
                put(list_of(&local, vec![device(41), other], ACCEPTED_SEQ + 1));
            }
            "before_i_was_linked" => put(list_of(&local, vec![device(41)], OLD_SEQ)),
            "older_than_one_i_saw" => {
                let devices = vec![me(&local), device(41), device(44)];
                let held = list_of(&local, devices, ACCEPTED_SEQ + 2);
                save_conflict(&mut local, &held);
            }
            "as_old_as_my_accepted_list" => put(list_of(&local, vec![device(41)], ACCEPTED_SEQ)),
            "from_the_future" => put(list_of(&local, vec![device(41)], (NOW + 301) * 1_000_000)),
            "issued_in_the_future" => {
                let mut record = without_me(&local).record;
                record.issued_at = NOW + 301;
                put(signed(&local.keys, &record, ACCEPTED_SEQ + 1));
            }
            "expired" => now = 2001,
            "names_a_device_that_i_revoked" => {
                put(list_of(&local, vec![device(41), device(43)], ACCEPTED_SEQ + 1));
            }
            "i_revoked_who_is_left" => wait_for(&mut local, "revoke"),
            "nothing_found" => (found, code) = (None, ErrorCode::RecordUnavailable),
            "no_answer" => code = ErrorCode::RecordUnavailable,
            "of_another_account" => {
                let other = local_fixture(2);
                put(signed(&other.keys, &without_me(&local).record, ACCEPTED_SEQ + 1));
                code = ErrorCode::AuthFailed;
            }
            _ => unreachable!(),
        }
        let mut h = Harness::new(local, found).await;
        h.clock.set_unix_seconds(now);
        h.backend.unavailable.store(case == "no_answer", Ordering::SeqCst);
        refused(&mut h, code, case).await;
        let _ = refresh(&mut h).await;
        assert!(!offers(&h), "{case}");
        refused(&mut h, code, case).await;
    }
}

/// The other device handed the list over, and the lookup finds nothing or an old list (2027-01-01).
#[tokio::test]
async fn a_list_that_was_handed_over_lets_it_go() {
    for case in ["nothing", "the_old_list", "told_twice", "after_a_restart"] {
        let mut local = linked_fixture();
        let (old, list) = (local.records.accepted.clone().unwrap(), without_me(&local));
        if case == "told_twice" {
            let told = revoke(&local, &me(&local));
            local.records.tombstones.push(told);
        }
        let mut h = Harness::new(local, (case == "the_old_list").then(|| old.packet.clone())).await;
        let request = h.manager.ready().unwrap();
        let _ = h.manager.apply_record_change(&list, request).await;
        if case == "after_a_restart" {
            h.reload().await;
        }
        assert!(offers(&h), "{case}");
        assert_eq!(erase(&mut h).await, Ok(()), "{case}");
        assert!(began(&h), "{case}");
    }
}

/// A list that was handed over counts for no more than one that a lookup found.
#[tokio::test]
async fn no_other_list_that_was_handed_over_lets_it_go() {
    for case in [
        "has_me",
        "has_my_key",
        "names_a_device_that_i_revoked",
        "as_old_as_my_accepted_list",
        "older",
        "expired",
        "not_the_newest",
        "no_answer",
        "linked_again_meanwhile",
        "told_without_a_list",
    ] {
        let mut local = linked_fixture();
        let mut list = without_me(&local);
        let mut code = ErrorCode::RecordUnavailable;
        match case {
            "has_me" => {
                let devices = vec![me(&local), device(41), device(44)];
                list = list_of(&local, devices, ACCEPTED_SEQ + 1);
            }
            "has_my_key" => {
                let mut other = me(&local);
                other.installation_id = device(47).installation_id;
                list = list_of(&local, vec![device(41), other], ACCEPTED_SEQ + 1);
            }
            "names_a_device_that_i_revoked" => {
                list = list_of(&local, vec![device(41), device(43)], ACCEPTED_SEQ + 1);
            }
            "as_old_as_my_accepted_list" => list = list_of(&local, vec![device(41)], ACCEPTED_SEQ),
            "older" => list = list_of(&local, vec![device(41)], OLD_SEQ),
            "told_without_a_list" => {
                let told = revoke(&local, &me(&local));
                local.records.tombstones.push(told);
            }
            _ => {}
        }
        let mut h = Harness::new(local, None).await;
        let request = h.manager.ready().unwrap();
        if case != "told_without_a_list" {
            let _ = h.manager.apply_record_change(&list, request).await;
        }
        let local = h.manager.local().unwrap();
        let again = list_of(local, vec![me(local), device(41)], ACCEPTED_SEQ + 2);
        match case {
            "expired" => h.clock.set_unix_seconds(2001),
            "not_the_newest" => {
                let _ = h.manager.apply_record_change(&again, request).await;
            }
            "no_answer" => h.backend.unavailable.store(true, Ordering::SeqCst),
            "linked_again_meanwhile" => {
                finds(&h, &again);
                code = ErrorCode::AccountRestricted;
            }
            _ => {}
        }
        refused(&mut h, code, case).await;
    }
}

/// What a lookup finds counts for more than what was seen before.
#[tokio::test]
async fn a_newer_list_keeps_the_account() {
    let mut local = linked_fixture();
    let list = without_me(&local);
    save_conflict(&mut local, &list);
    let mut h = Harness::new(local, None).await;
    assert!(offers(&h));
    h.backend.unavailable.store(true, Ordering::SeqCst);
    refused(&mut h, ErrorCode::RecordUnavailable, "no answer").await;
    h.backend.unavailable.store(false, Ordering::SeqCst);
    // Linked again meanwhile: the newest list has this device.
    let local = h.manager.local().unwrap();
    let again = list_of(local, vec![me(local), device(41)], ACCEPTED_SEQ + 2);
    finds(&h, &again);
    refused(&mut h, ErrorCode::AccountRestricted, "linked again").await;
    // The list expires while the lookup is out, whether that finds it or nothing.
    for (found, code) in [(true, ErrorCode::AccountRestricted), (false, ErrorCode::RecordUnavailable)] {
        h.clock.set_unix_seconds(NOW);
        *h.backend.lookup.lock().unwrap() = found.then(|| list.packet.clone());
        *h.backend.clock_after_lookup.lock().unwrap() = Some((h.clock.clone(), 2001));
        refused(&mut h, code, "expired by now").await;
    }
}

/// A recovery has the right to replace the list that leaves this device out.
#[tokio::test]
async fn a_waiting_recovery_keeps_the_account() {
    for case in [
        "not_looked_yet",
        "looked_and_signed_nothing",
        "found_the_list",
        "found_it_renewed",
        "found_it_with_a_new_device",
        "found_it_late",
    ] {
        let (mut local, [old, renewed, ..]) = recovery_fixture();
        let changed = signed(&local.keys, &listing(&old.record, vec![device(54)]), OLD_SEQ + 10);
        if case == "looked_and_signed_nothing" {
            local.records.observed_seq = old.seq;
            local.records.accepted = Some(old.clone());
        }
        let mut h = if case == "found_it_late" {
            late_find(local, &old).await
        } else {
            Harness::new(local, Some(old.packet.clone())).await
        };
        if ["found_the_list", "found_it_renewed", "found_it_with_a_new_device"].contains(&case) {
            assert_eq!(refresh(&mut h).await, Ok(()), "{case}");
        }
        match case {
            "found_it_renewed" => finds(&h, &renewed),
            "found_it_with_a_new_device" => finds(&h, &changed),
            _ => {}
        }
        assert!(!offers(&h), "{case}");
        refused(&mut h, ErrorCode::AccountRestricted, case).await;
    }
}

/// Somebody recovered the account once more. That list is not the one that this recovery replaces.
#[tokio::test]
async fn a_waiting_recovery_yields_to_another_one() {
    let (local, [old, ..]) = recovery_fixture();
    let mut record = listing(&old.record, vec![device(55)]);
    record.generation = Generation([9; 16]);
    let other = signed(&local.keys, &record, OLD_SEQ + 10);
    let mut h = Harness::new(local, Some(old.packet.clone())).await;
    assert_eq!(refresh(&mut h).await, Ok(()));
    refused(&mut h, ErrorCode::AccountRestricted, "the list it replaces").await;
    finds(&h, &other);
    assert_eq!(erase(&mut h).await, Ok(()));
    assert!(began(&h));
}

#[tokio::test]
async fn an_account_that_is_not_active_or_not_open_is_kept() {
    let local = linked_fixture();
    let list = without_me(&local);
    let mut h = Harness::new(local, Some(list.packet.clone())).await;
    h.manager.shared.requests.send_modify(|r| r.suspend = true);
    refused(&mut h, ErrorCode::StorageLocked, "suspended").await;
    h.manager.shared.requests.send_modify(|r| r.suspend = false);
    let device = crate::account::derive_device(Secret32::from([7; 32])).unwrap();
    for state in [None, Some(AccountState::Candidate(device))] {
        h.manager.state = state;
        assert_eq!(erase(&mut h).await, Err(ErrorCode::AccountRestricted));
        assert!(!began(&h));
    }
}

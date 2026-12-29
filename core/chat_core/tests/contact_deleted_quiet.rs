#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A deleted contact is not dialed and gets nothing for the 1:1 conversation until it is added again
//! (invite consent spec 13.4, 2026-12-29).
include!("support/queue_network.rs");

use queue_wire::ROTATE_MS;

type Installation = chat_core::account::InstallationId;

fn id_of(seed: u8) -> Installation {
    derive_device(Secret32::from([seed; 32])).unwrap().installation_id()
}

/// How many account dials `from` asked for to the installation derived from `seed`.
fn dials(from: &Fixture, seed: u8) -> usize {
    let key = derive_device(Secret32::from([seed; 32])).unwrap().transport_public_key();
    from.slot.network().unwrap().account_dials_for_test(key)
}

/// The account frames `from` sent to `to`: what goes over the 1:1 kinds, whatever it carries.
async fn frames_to(from: &Fixture, to: u8) -> Vec<String> {
    from.account.mls_test_sent_frames_to(id_of(to)).await.unwrap()
}

/// `seconds` pass on the devices.
async fn pass(devices: &[&Fixture], seconds: usize) {
    for _ in 0..seconds {
        for d in devices {
            d.clock.advance_monotonic_ms(1_000);
        }
        for d in devices {
            let _ = d.account.snapshot().await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `from` sends a text, and `to` and `seen_by` have it within 30 s.
async fn text(from: &Fixture, to: &Fixture, n: u8, seen_by: &[&Fixture]) {
    text_within(30, from, to, n, seen_by).await;
}

async fn text_within(seconds: u64, from: &Fixture, to: &Fixture, n: u8, seen_by: &[&Fixture]) {
    let key = send(from, to, n, &format!("text {n}")).await.key;
    let mut all = vec![from, to];
    all.extend_from_slice(seen_by);
    let start = from.clock.monotonic_ms();
    settle!(all.iter().copied(), {
        let mut ok = delivery(from, key).await == DeliveryState::Delivered;
        for f in &all[1..] {
            ok = ok && message(f, key).await.is_some();
        }
        ok
    });
    let took = from.clock.monotonic_ms() - start;
    assert!(took <= seconds * 1_000, "text {n} took {took} ms");
}

/// `revoked` opens none of the texts that `from` sent.
async fn cannot_open(revoked: &Fixture, from: &Fixture, conv: ConversationId) {
    let sealed = app_ciphertexts(from).await;
    assert!(!sealed.is_empty());
    for ciphertext in sealed {
        let (id, now) = (installation(from).await, NOW * 1000);
        let opened = store(revoked).await.mls_open_app(from.peer, id, conv, ciphertext, now).await;
        assert!(!opened.is_ok_and(|reply| acked(&reply)), "a revoked device opened a text");
    }
}

async fn store(f: &Fixture) -> chat_core::storage_fixture::Messages {
    f.account.storage_test_fixture().messages().await.unwrap()
}

/// `f` makes a Commit that adds B2, which never runs. Returns its epoch.
async fn adds_b2(f: &Fixture, peer: PeerId, conv: ConversationId) -> u64 {
    let b2 = vec![mls_detached_key_package(peer_of(B), [B2; 32])];
    let made = store(f).await.mls_commit(conv, peer, b2, vec![], NOW * 1000).await;
    made.unwrap().expect("an own Commit")
}

/// B makes seven Commits, more than a device can open texts across. A1 takes each.
async fn seven_commits(b1: &Fixture, a1: &Fixture, conv: ConversationId) {
    for _ in 0..7 {
        let made = store(b1).await.mls_update(conv, a1.peer, NOW * 1000).await;
        let epoch = made.unwrap().expect("an own Commit");
        settle!([a1, b1], state(a1, conv).await.group_epoch == Some(epoch));
        settle!([a1, b1], state(b1, conv).await.own_commit_unacked == Some(false));
    }
}

/// What `from` did towards B's devices until now: dials and frames.
async fn given(from: &Fixture) -> (usize, usize) {
    let mut done = (0, 0);
    for seed in [B1, B2] {
        done.0 += dials(from, seed);
        done.1 += frames_to(from, seed).await.len();
    }
    done
}

/// `f`'s network goes off, and `others` see it gone.
async fn off(f: &Fixture, others: &[&Fixture]) {
    f.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
    let id = installation(f).await;
    settle!(others.iter().copied(), {
        let mut gone = true;
        for other in others {
            let (_, sessions) = other.account.mls_test_sessions().await.unwrap();
            gone = gone && sessions.iter().all(|(i, _)| *i != id);
        }
        gone
    });
}

/// `f` has a session with the device derived from `seed`. How long a connection takes in real time says
/// nothing about the product while a test's clock runs ahead, so the tests that measure start here.
async fn reaches(f: &Fixture, seed: u8) -> bool {
    let (_, sessions) = f.account.mls_test_sessions().await.unwrap();
    sessions.contains(&(id_of(seed), true))
}

/// `f` starts again on its data and may dial `others`.
async fn restarted(account: u8, f: Fixture, net: &Arc<Backend>, others: &[&Fixture]) -> Fixture {
    let f = start_as(account, stop(f), net.clone()).await;
    for other in others {
        link(&f, other).await;
    }
    f
}

/// A Commit waits for B, who is off, when A1 deletes B. A1 then revokes A2. B comes back and dials A1.
/// Nothing goes to B, over a session or without one, until A1 adds it again. Then both are in one
/// group that A2 is not in, and texts go both ways. With `restart` A1's app starts again in between, as
/// after an update of the app that left such a Commit.
async fn waiting_commit(restart: bool) {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let (mut a1, a2) = (a.remove(0), a.remove(0));
    let b = stop(b1);
    a1.account.mls_test_close_session(id_of(B1)).await.unwrap();
    let epoch = adds_b2(&a1, peer_of(B), conv).await;
    settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
    a1.account.delete_contact(peer_of(B)).await.unwrap();
    let mut before = given(&a1).await;
    a1.account.revoke_device(id_of(A2)).await.unwrap();
    if restart {
        a1 = restarted(A, a1, &net, &[]).await;
        before = (0, 0);
    }
    pass(&[&a1], 300).await;
    assert_eq!(given(&a1).await, before, "dials, frames");
    assert_eq!(state(&a1, conv).await.group_epoch, Some(epoch), "a Commit B cannot get");

    let b1 = start_as(B, b, net.clone()).await;
    link(&a1, &b1).await;
    b1.account.connect_account(a1.peer).await.unwrap();
    pass(&[&a1, &b1], 60).await;
    assert_eq!(given(&a1).await, before, "dials, frames");

    befriend(&a1, &b1).await;
    text(&a1, &b1, 1, &[]).await;
    text(&b1, &a1, 2, &[]).await;
    settle!([&a1, &b1], agreed(&a1, &b1, conv).await);
    let members = state(&a1, conv).await.members;
    assert!(!members.contains(&id_of(A2)), "the revoked device is in the group");
    // Though it had every epoch before.
    cannot_open(&a2, &a1, conv).await;
}

#[tokio::test]
async fn waiting_commit_stays_until_the_contact_is_back() {
    waiting_commit(false).await;
}

#[tokio::test]
async fn waiting_commit_stays_after_a_restart() {
    waiting_commit(true).await;
}

/// While A1 has B deleted, B makes seven Commits. A1 follows them, and sends B nothing. Texts go at once
/// when A1 adds B again.
#[tokio::test]
async fn the_group_goes_on_without_this_device() {
    for restart in [false, true] {
        let (mut a, b1, net, conv) = accounts(&[A1], &[B1, B2]).await;
        let mut a1 = a.remove(0);
        a1.account.delete_contact(b1.peer).await.unwrap();
        let mut before = given(&a1).await;
        if restart {
            a1 = restarted(A, a1, &net, &[&b1]).await;
            b1.account.connect_account(a1.peer).await.unwrap();
            before = (0, 0);
        }
        seven_commits(&b1, &a1, conv).await;
        pass(&[&a1, &b1], 10).await;
        assert_eq!(given(&a1).await, before, "dials, frames");
        assert!(agreed(&a1, &b1, conv).await);
        befriend(&a1, &b1).await;
        text(&a1, &b1, 1, &[]).await;
        text(&b1, &a1, 2, &[]).await;
    }
}

/// A1 revokes A2 and links A3 while B is deleted, and A3 does not get into the group yet. A1's first
/// text after it added B again is nothing A2 can open.
#[tokio::test]
async fn a_revoked_device_is_out_before_the_first_text() {
    let (ra, rb) = (record(A, &[A1, A2, A3], 0), record(B, &[B1], 0));
    let (mut a, b1, net, conv) = accounts_with(&[A1, A2], ra.clone(), rb).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    a1.account.delete_contact(b1.peer).await.unwrap();
    let a3 = device(A, A3, &ra, &net).await;
    link(&a1, &a3).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a3], own_session(&a1, &a3).await);
    a1.account.revoke_device(id_of(A2)).await.unwrap();
    settle!([&a1, &a3], own_session(&a1, &a3).await);
    a1.account.mls_test_hold_answers(true).await.unwrap();
    befriend(&a1, &b1).await;
    text(&a1, &b1, 1, &[]).await;
    cannot_open(&a2, &a1, conv).await;
}

/// B is there when A1 revokes A2, with B deleted. B learns it from A's record and takes A2 out of the
/// group itself; A1 follows and gives B nothing.
#[tokio::test]
async fn the_peer_takes_a_revoked_device_out() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, _a2) = (a.remove(0), a.remove(0));
    a1.account.delete_contact(b1.peer).await.unwrap();
    let before = given(&a1).await;
    a1.account.revoke_device(id_of(A2)).await.unwrap();
    // As any text or new session makes it look.
    b1.account.refresh_record(a1.peer).await.unwrap();
    settle!([&a1, &b1], !state(&b1, conv).await.members.contains(&id_of(A2)));
    settle!([&a1, &b1], agreed(&a1, &b1, conv).await);
    assert_eq!(given(&a1).await, before, "dials, frames");
    befriend(&a1, &b1).await;
    text(&a1, &b1, 1, &[]).await;
    text(&b1, &a1, 2, &[]).await;
}

/// A2 is linked while A1 has B deleted. It joins the group once A1 adds B again.
#[tokio::test]
async fn a_device_linked_meanwhile_joins_afterwards() {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
    let (mut a, b1, net, conv) = accounts_with(&[A1], ra.clone(), rb).await;
    let a1 = a.remove(0);
    a1.account.delete_contact(b1.peer).await.unwrap();
    let before = given(&a1).await;
    let a2 = device(A, A2, &ra, &net).await;
    link(&a1, &a2).await;
    befriend(&a2, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2, &b1], own_session(&a1, &a2).await);
    pass(&[&a1, &a2, &b1], 30).await;
    assert_eq!(given(&a1).await, before, "dials, frames");
    assert_eq!(state(&a1, conv).await.group_epoch, Some(1));
    befriend(&a1, &b1).await;
    settle!([&a1, &a2, &b1], agreed(&a1, &b1, conv).await && agreed(&a2, &b1, conv).await);
    text(&b1, &a1, 1, &[&a2]).await;
    text(&a1, &b1, 2, &[&a2]).await;
}

/// A1's Commit reached A2 and not B, who is off, and A1 deletes B, or is off itself. A2 has B still:
/// when B is back, `days` later, texts go both ways between them. A1 gives B nothing.
async fn commit_held_back(deletes: bool, a1_off: bool, days: u64) {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let b = stop(b1);
    for f in [&a1, &a2] {
        f.account.mls_test_close_session(id_of(B1)).await.unwrap();
    }
    let epoch = adds_b2(&a1, peer_of(B), conv).await;
    settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
    if deletes {
        a1.account.delete_contact(peer_of(B)).await.unwrap();
    }
    if a1_off {
        off(&a1, &[&a2]).await;
    }
    let before = given(&a1).await;
    let later = NOW + days * 86_400;
    if days > 0 {
        for f in [&a1, &a2] {
            f.clock.set_unix_seconds(later);
            f.clock.advance_monotonic_ms(days * 86_400_000);
        }
        pass(&[&a1, &a2], 30).await;
    }
    let b1 = start_as_at(B, b, net.clone(), later).await;
    if !a1_off {
        link(&a1, &b1).await;
    }
    link(&a2, &b1).await;
    // After weeks each looks the other's record up first.
    settle!([&a1, &a2, &b1], {
        let _ = a2.account.connect_account(b1.peer).await;
        reaches(&a2, B1).await
    });
    text_within(90, &a2, &b1, 1, &[]).await;
    text(&b1, &a2, 2, &[]).await;
    text(&a2, &b1, 3, &[]).await;
    assert!(agreed(&a2, &b1, conv).await);
    assert_eq!(a2.account.mls_test_recovery_total().await.unwrap(), 1, "Commits for it");
    assert_eq!(given(&a1).await, before, "dials, frames");
    if a1_off {
        online(&a1).await;
        link(&a1, &a2).await;
        link(&a1, &b1).await;
    }
    if deletes {
        befriend(&a1, &b1).await;
    }
    settle!([&a1, &a2, &b1], agreed(&a1, &b1, conv).await);
    text(&a1, &b1, 4, &[&a2]).await;
    text(&b1, &a1, 5, &[&a2]).await;
}

#[tokio::test]
async fn my_other_device_reaches_a_contact_that_lacks_a_commit() {
    commit_held_back(true, false, 0).await;
}

#[tokio::test]
async fn my_other_device_reaches_it_after_40_days() {
    commit_held_back(true, false, 40).await;
}

#[tokio::test]
async fn my_other_device_reaches_it_with_the_first_one_off() {
    commit_held_back(true, true, 0).await;
}

/// The text was written long before B is back, so its next attempts are minutes apart.
#[tokio::test]
async fn an_old_text_to_a_contact_that_lacks_a_commit_is_as_soon() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&b1, &[&a1, &a2]).await;
    let epoch = adds_b2(&a1, b1.peer, conv).await;
    settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
    a1.account.delete_contact(b1.peer).await.unwrap();
    let key = send(&a2, &b1, 1, "1").await.key;
    pass(&[&a1, &a2], 900).await;
    online(&b1).await;
    link(&a2, &b1).await;
    settle!([&a1, &a2, &b1], reaches(&a2, B1).await);
    let start = a2.clock.monotonic_ms();
    settle!([&a1, &a2, &b1], message(&b1, key).await.is_some());
    let took = a2.clock.monotonic_ms() - start;
    assert!(took <= 80_000, "took {took} ms");
}

/// A2 cannot reach B, and hands its text to A3, a mailbox. A1, which deleted B, holds back the Commit
/// that B lacks. A3 makes up for it. The text, sealed again, reaches B with a later hand-over.
#[tokio::test]
async fn my_mailbox_reaches_a_contact_that_lacks_a_commit() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2, A3], &[B1, B2]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    a3.account.set_mailbox(true).await.unwrap();
    let marked = a2.account.storage_test_fixture();
    marked.mailbox_mark(id_of(A3), true, NOW * 1000).await.unwrap();
    let b = stop(b1);
    for f in [&a1, &a2, &a3] {
        f.account.mls_test_close_session(id_of(B1)).await.unwrap();
    }
    let epoch = adds_b2(&a1, peer_of(B), conv).await;
    settle!([&a1, &a2, &a3], {
        let (a2, a3) = (state(&a2, conv).await, state(&a3, conv).await);
        a2.group_epoch == Some(epoch) && a3.group_epoch == Some(epoch)
    });
    a1.account.delete_contact(peer_of(B)).await.unwrap();
    a2.account.message_test_hold_scheduler(true).await.unwrap();
    let texts = a2.account.messages();
    let sent = texts.send_text(peer_of(B), MessageId([1; 16]), "1".into()).await.unwrap().key;
    assert_eq!(a2.account.mailbox_background().await.unwrap(), 1);
    settle!([&a1, &a2, &a3], mailbox(&a3).await.handoff_rows.len() == 1);
    let b1 = start_as(B, b, net.clone()).await;
    link(&a3, &b1).await;
    settle!([&a1, &a2, &a3, &b1], {
        let _ = a2.account.mailbox_background().await;
        message(&b1, sent).await.is_some()
    });
}

/// Nobody deleted anybody.
#[tokio::test]
async fn a_commit_whose_maker_is_off_is_made_up_for() {
    commit_held_back(false, true, 0).await;
}

/// A1 holds a Commit back from B, which it deleted, and B made one for the same epoch while it was off.
/// Once A1's wins, once B's.
#[tokio::test]
async fn my_other_device_settles_two_commits_for_one_epoch() {
    for a1_wins in [true, false] {
        // Which hash is smaller is chance.
        let (a1, a2, b1, conv) = loop {
            let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
            let (a1, a2) = (a.remove(0), a.remove(0));
            off(&b1, &[&a1, &a2]).await;
            let epoch = adds_b2(&a1, b1.peer, conv).await;
            settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
            assert_eq!(adds_b2(&b1, a1.peer, conv).await, epoch);
            let hash = async |f| state(f, conv).await.last_commit_hash.unwrap();
            if (hash(&a1).await < hash(&b1).await) == a1_wins {
                break (a1, a2, b1, conv);
            }
        };
        a1.account.delete_contact(b1.peer).await.unwrap();
        let before = given(&a1).await;
        online(&b1).await;
        link(&a1, &b1).await;
        link(&a2, &b1).await;
        b1.account.connect_account(a1.peer).await.unwrap();
        // Written at once by both.
        let texts = [send(&a2, &b1, 1, "1").await.key, send(&b1, &a2, 2, "2").await.key];
        let start = a2.clock.monotonic_ms();
        settle!(
            [&a1, &a2, &b1],
            message(&b1, texts[0]).await.is_some() && message(&a2, texts[1]).await.is_some()
        );
        let took = a2.clock.monotonic_ms() - start;
        assert!(took <= 90_000, "took {took} ms");
        assert!(agreed(&a2, &b1, conv).await);
        text(&a2, &b1, 3, &[]).await;
        assert_eq!(given(&a1).await, before, "dials, frames");
        befriend(&a1, &b1).await;
        text(&a1, &b1, 4, &[&a2]).await;
        text(&b1, &a1, 5, &[&a2]).await;
    }
}

/// A1 did not delete B, and only takes 20 s to give it the Commit. A2 makes none for that.
#[tokio::test]
async fn a_slow_commit_brings_no_other_one() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    a1.account.mls_test_hold_delivery(true).await.unwrap();
    let epoch = adds_b2(&a1, b1.peer, conv).await;
    a1.account.mailbox_sync_now().await.unwrap();
    a2.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
    let key = send(&a2, &b1, 1, "1").await.key;
    pass(&[&a1, &a2, &b1], 20).await;
    assert_eq!(delivery(&a2, key).await, DeliveryState::Queued);
    a1.account.mls_test_hold_delivery(false).await.unwrap();
    settle!([&a1, &a2, &b1], delivery(&a2, key).await == DeliveryState::Delivered);
    pass(&[&a1, &a2, &b1], 60).await;
    assert_eq!(state(&a2, conv).await.group_epoch, Some(epoch));
    assert_eq!(b1.account.mls_test_rejoin_total().await.unwrap(), 0);
}

/// B1 has not read a text yet, which only B2 took, when A2 makes up for the Commit that B1 lacks. B1
/// joins the group anew for that, and gets the text from B2 later.
#[tokio::test]
async fn an_unread_text_outlives_the_joining_anew() {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1, B2], 0));
    let (mut a, b1, net, conv) = accounts_with(&[A1, A2], ra, rb.clone()).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let b2 = device(B, B2, &rb, &net).await;
    link(&b2, &b1).await;
    link(&b2, &a1).await;
    befriend(&b2, &a1).await;
    b1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2, &b1, &b2], own_session(&b1, &b2).await);
    settle!([&a1, &a2, &b1, &b2], agreed(&b2, &a1, conv).await && agreed(&b1, &a1, conv).await);
    settle!([&a1, &a2, &b1, &b2], state(&a1, conv).await.deliveries.is_empty());
    off(&b1, &[&a1, &a2, &b2]).await;
    let unread = send(&a1, &b2, 1, "unread").await.key;
    settle!([&a1, &b2], message(&b2, unread).await.is_some());
    off(&b2, &[&a1]).await;
    let made = store(&a1).await.mls_update(conv, b1.peer, NOW * 1000).await;
    let epoch = made.unwrap().expect("an own Commit");
    settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
    a1.account.delete_contact(b1.peer).await.unwrap();
    online(&b1).await;
    link(&a2, &b1).await;
    assert!(message(&b1, unread).await.is_none());
    text_within(90, &a2, &b1, 2, &[]).await;
    assert_eq!(b1.account.mls_test_rejoin_total().await.unwrap(), 1);
    online(&b2).await;
    link(&b1, &b2).await;
    b1.account.mailbox_sync_now().await.unwrap();
    settle!([&a2, &b1, &b2], message(&b1, unread).await.is_some());
}

/// A1 made a Commit that B1 and B2 lack, both off, and is off itself. A2 has it.
async fn both_lack_a_commit() -> ([Fixture; 4], Arc<Backend>, ConversationId) {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1, B2], 0));
    let (mut a, b1, net, conv) = accounts_with(&[A1, A2], ra, rb.clone()).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let b2 = device(B, B2, &rb, &net).await;
    link(&b2, &b1).await;
    link(&b2, &a1).await;
    befriend(&b2, &a1).await;
    settle!([&a1, &a2, &b1, &b2], agreed(&b2, &a1, conv).await && agreed(&b1, &a1, conv).await);
    settle!([&a1, &a2, &b1, &b2], state(&a1, conv).await.deliveries.is_empty());
    off(&b1, &[&a1, &a2, &b2]).await;
    off(&b2, &[&a1, &a2]).await;
    let made = store(&a1).await.mls_update(conv, b1.peer, NOW * 1000).await;
    let epoch = made.unwrap().expect("an own Commit");
    settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
    off(&a1, &[&a2]).await;
    ([a1, a2, b1, b2], net, conv)
}

/// Two devices of one account get a session.
async fn meet(one: &Fixture, other: &Fixture) {
    link(one, other).await;
    one.account.mailbox_sync_now().await.unwrap();
    settle!([one, other], own_session(one, other).await);
}

/// A2 makes up for the Commit, and each of the two joins A2's group once. Neither lets the other into the
/// group that lacks the Commit: B2 comes back with B1, or a little later and still has that one when B1
/// drops it.
#[tokio::test]
async fn two_devices_that_lack_a_commit_each_join_anew_once() {
    for later in [false, true] {
        let ([_a1, a2, b1, b2], _net, conv) = both_lack_a_commit().await;
        let all = [&a2, &b1, &b2];
        let connected = async |seed| {
            let _ = a2.account.connect_account(b1.peer).await;
            reaches(&a2, seed).await
        };
        online(&b1).await;
        online(&b2).await;
        meet(&b1, &b2).await;
        link(&a2, &b1).await;
        settle!(all, connected(B1).await);
        if !later {
            link(&a2, &b2).await;
            settle!(all, connected(B2).await);
        }
        let key = send(&a2, &b1, 1, "1").await.key;
        let start = a2.clock.monotonic_ms();
        if later {
            settle!(all, frames_to(&a2, B1).await.contains(&"commit:commit".into()));
            pass(&all, 10).await;
            link(&a2, &b2).await;
            settle!(all, connected(B2).await);
        }
        settle!(all, message(&b1, key).await.is_some() && message(&b2, key).await.is_some());
        let took = a2.clock.monotonic_ms() - start;
        assert!(took <= 150_000, "took {took} ms");
        settle!(all, agreed(&a2, &b1, conv).await && agreed(&a2, &b2, conv).await);
        text(&b1, &a2, 2, &[&b2]).await;
        text(&b2, &a2, 3, &[&b1]).await;
        let mut rejoins = Vec::new();
        for f in all {
            rejoins.push(f.account.mls_test_rejoin_total().await.unwrap());
        }
        assert_eq!(rejoins, [0, 1, 1]);
    }
}

/// B1 dropped its group for a Commit it lacks, and only B2 is left, which lacks it too. B2 lets B1 in all
/// the same, a little later, or at once after a restart.
#[tokio::test]
async fn the_last_device_left_lets_the_other_one_in() {
    for restart in [false, true] {
        let ([_a1, a2, b1, b2], net, conv) = both_lack_a_commit().await;
        // It is not answered, so A2 lets nobody in.
        let made = store(&a2).await.mls_update(conv, b1.peer, NOW * 1000).await;
        assert!(made.unwrap().is_some());
        online(&b1).await;
        link(&a2, &b1).await;
        settle!([&a2, &b1], state(&b1, conv).await.group_epoch.is_none());
        online(&b2).await;
        link(&a2, &b2).await;
        settle!([&a2, &b1, &b2], frames_to(&a2, B2).await.contains(&"commit:commit".into()));
        pass(&[&b2], 1).await;
        off(&a2, &[&b1, &b2]).await;
        let b2 = if restart { restarted(B, b2, &net, &[]).await } else { b2 };
        meet(&b1, &b2).await;
        let start = b1.clock.monotonic_ms();
        settle!([&b1, &b2], agreed(&b1, &b2, conv).await);
        let took = b1.clock.monotonic_ms() - start;
        assert!(took <= if restart { 30_000 } else { 120_000 }, "took {took} ms");
    }
}

/// A1 loses the group while B is deleted. It asks nobody for it until B is back, and then has it soon.
#[tokio::test]
async fn a_lost_group_is_asked_for_afterwards() {
    let (mut a, b1, _net, conv) = accounts(&[A1], &[B1]).await;
    let a1 = a.remove(0);
    a1.account.delete_contact(b1.peer).await.unwrap();
    let before = given(&a1).await;
    assert!(a1.account.mls_test_rejoin(b1.peer).await.unwrap());
    pass(&[&a1, &b1], 60).await;
    assert_eq!(given(&a1).await, before, "dials, frames");
    befriend(&a1, &b1).await;
    text(&a1, &b1, 1, &[]).await;
    text(&b1, &a1, 2, &[]).await;
    assert!(agreed(&a1, &b1, conv).await);
}

/// A1 gets a new queue and a push handle while B is deleted. Neither goes to B: not over the session
/// that is there, nor into B's queue when it is off, nor to A2, a mailbox, for it. B has both soon after
/// A1 adds it again, though the group is seven epochs on by then.
#[tokio::test]
async fn new_queue_and_push_handle_wait_for_the_contact() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let (server, _proxy) = (queue_server(&net), proxy(&net));
    a2.account.set_mailbox(true).await.unwrap();
    let all = [&a1, &a2, &b1];
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!(
        all,
        announced_by(&a1).await && announced_by(&b1).await
            && peer_queue(&a1, conv, &b1).await.flatten().is_some()
    );
    a1.account.delete_contact(b1.peer).await.unwrap();
    let before = given(&a1).await;
    // A queue is replaced each week. All clocks move: B would hold a record of A's from the future back,
    // and have no session with A until then.
    let old = active(&a1).await.remove(0);
    let week_later = (old.created_at_ms + ROTATE_MS) / 1_000 + 1;
    for f in all {
        f.clock.set_unix_seconds(week_later);
    }
    android(&a1, "token-a1").await;
    let to_b1 = async || {
        let sent = push_state(&a1).await.deliveries;
        let sent = sent.into_iter().filter(|d| d.recipient == id_of(B1));
        sent.map(|d| (d.kind, d.attempts)).collect::<Vec<_>>()
    };
    let waiting = [(1, 0), (2, 0)];
    settle!(all, to_b1().await == waiting);
    pass(&all, 30).await;
    // A text written all the same stays here too: A2 does not get it to pass on.
    let refused = send(&a1, &b1, 9, "refused").await.key;
    assert_eq!(a1.account.mailbox_background().await.unwrap(), 0);
    seven_commits(&b1, &a1, conv).await;
    off(&b1, &[&a1, &a2]).await;
    pass(&[&a1, &a2], 330).await;
    assert_eq!(to_b1().await, waiting);
    assert_eq!(given(&a1).await, before, "dials, frames");
    assert_eq!(peer_handle(&b1, conv, id_of(A1)).await, None);
    assert!(message(&b1, refused).await.is_none());
    // A1 knows B's queue of the week before.
    for queue in tables(&b1).await.own {
        assert_eq!(server.held(queue.queue_id), 0);
    }

    online(&b1).await;
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    text(&a1, &b1, 1, &[]).await;
    settle!(
        all,
        peer_handle(&b1, conv, id_of(A1)).await.flatten().is_some()
            && peer_queue(&b1, conv, &a1).await.flatten().is_some_and(|q| q.1 != old.queue_id)
    );
}

/// B has A1's push handle. A1 deletes B and turns push off, and the group goes seven epochs on. B learns
/// it when A1 has added B again.
#[tokio::test]
async fn push_turned_off_meanwhile_is_told_afterwards() {
    let (mut a, b1, net, conv) = accounts(&[A1], &[B1]).await;
    let a1 = a.remove(0);
    let _proxy = proxy(&net);
    android(&a1, "token-a1").await;
    settle!([&a1, &b1], peer_handle(&b1, conv, id_of(A1)).await.flatten().is_some());
    settle!([&a1, &b1], push_state(&a1).await.deliveries.is_empty());
    a1.account.delete_contact(b1.peer).await.unwrap();
    let before = given(&a1).await;
    a1.account.push_set_enabled(false).await.unwrap();
    pass(&[&a1, &b1], 10).await;
    seven_commits(&b1, &a1, conv).await;
    assert_eq!(given(&a1).await, before, "dials, frames");
    befriend(&a1, &b1).await;
    settle!([&a1, &b1], peer_handle(&b1, conv, id_of(A1)).await == Some(None));
}

/// The user deletes B while a connect to it is still going on. A1 dials no more of B's devices.
#[tokio::test]
async fn a_connect_ends_with_the_contact() {
    let (mut a, b1, _net, _conv) = accounts(&[A1], &[B1, B2]).await;
    let a1 = a.remove(0);
    let b = b1.peer;
    let _b1 = stop(b1);
    a1.account.mls_test_close_session(id_of(B1)).await.unwrap();
    a1.account.mls_test_hold_answers(true).await.unwrap();
    let before = given(&a1).await;
    let account = a1.account.clone();
    let connect = tokio::spawn(async move { account.connect_account(b).await });
    settle!([&a1], given(&a1).await.0 > before.0);
    a1.account.delete_contact(b).await.unwrap();
    let before = given(&a1).await;
    a1.account.mls_test_hold_answers(false).await.unwrap();
    pass(&[&a1], 60).await;
    assert_eq!(given(&a1).await, before, "dials, frames");
    assert!(connect.await.unwrap().is_err());
}

/// A1 is a mailbox and has a text that A2 handed over for B, who is off. Then A1 deletes B. A1 neither
/// dials B nor sends it the text when B is back, and does when it has added B again.
#[tokio::test]
async fn a_text_handed_over_waits_for_the_contact() {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    a1.account.set_mailbox(true).await.unwrap();
    let marked = a2.account.storage_test_fixture();
    marked.mailbox_mark(id_of(A1), true, NOW * 1000).await.unwrap();
    let b = stop(b1);
    a1.account.mls_test_close_session(id_of(B1)).await.unwrap();
    let texts = a2.account.messages();
    let sent = texts.send_text(peer_of(B), MessageId([1; 16]), "1".into());
    let sent = sent.await.unwrap().key;
    assert_eq!(a2.account.mailbox_background().await.unwrap(), 1);
    settle!([&a1, &a2], mailbox(&a1).await.handoff_rows.len() == 1);
    let _a2 = stop(a2);
    a1.account.delete_contact(peer_of(B)).await.unwrap();
    let before = given(&a1).await;
    let sends = a1.account.mailbox_test_handoff_sends().await.unwrap().len();
    pass(&[&a1], 120).await;
    let b1 = start_as(B, b, net.clone()).await;
    link(&a1, &b1).await;
    b1.account.connect_account(a1.peer).await.unwrap();
    pass(&[&a1, &b1], 60).await;
    assert_eq!(given(&a1).await, before, "dials, frames");
    assert_eq!(a1.account.mailbox_test_handoff_sends().await.unwrap().len(), sends);
    assert!(message(&b1, sent).await.is_none());

    befriend(&a1, &b1).await;
    settle!([&a1, &b1], message(&b1, sent).await.is_some());
}

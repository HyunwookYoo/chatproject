#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! After the user revokes a lost phone, 1:1 texts with every contact go on in both directions, and the
//! phone opens none that is written after that (M5 spec 4.5, 2026-12-29). A1 is the phone, A2 the PC.
include!("support/contact_network.rs");

/// `f` makes a Commit with nothing in it.
async fn commits_once(f: &Fixture, peer: PeerId, conv: ConversationId) -> u64 {
    let made = store(f).await.mls_update(conv, peer, NOW * 1000).await;
    made.unwrap().expect("an own Commit")
}

async fn epoch_of(f: &Fixture, conv: ConversationId) -> Option<u64> {
    state(f, conv).await.group_epoch
}

async fn is_in(f: &Fixture, conv: ConversationId, seed: u8) -> bool {
    state(f, conv).await.members.contains(&id_of(seed))
}

async fn asks_to_join(from: &Fixture, to: &Fixture, conv: ConversationId) -> MlsReply {
    let key_package = store(from).await.mls_key_package().await.unwrap();
    exchange(from, to, MlsFrame::JoinRequest { conversation: conv, key_package }).await
}

/// `to` answers `frame`, over a new connection if a revocation closed the last one. No clock moves.
async fn exchange(from: &Fixture, to: &Fixture, frame: MlsFrame) -> MlsReply {
    let id = installation(to).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(reply) = from.account.mls_test_exchange(id, frame.clone()).await {
            return reply;
        }
        assert!(tokio::time::Instant::now() < deadline, "no session");
        let _ = from.account.connect_account(to.peer).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Texts go both ways between A2 and B1, the first one within `seconds`. They are in one group, which
/// A1 is not in, and A1 opens no text that A2 sent.
async fn goes_on(seconds: u64, a1: &Fixture, a2: &Fixture, b1: &Fixture, conv: ConversationId) {
    text_within(seconds, a2, b1, 101, &[]).await;
    text(b1, a2, 102, &[]).await;
    text(a2, b1, 103, &[]).await;
    settle!([a2, b1], agreed(a2, b1, conv).await);
    assert!(!is_in(a2, conv, A1).await, "the revoked phone is in the group");
    cannot_open(a1, a2, conv).await;
}

/// The phone made a Commit that B, who is off, did not get, and is lost. The PC has it, and the user
/// revokes the phone there. B comes back `days` later, and with `restart` the PC's app started again.
async fn lost_after_a_commit(days: u64, restart: bool) {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, mut a2) = (a.remove(0), a.remove(0));
    let b = stop(b1);
    for f in [&a1, &a2] {
        f.account.mls_test_close_session(id_of(B1)).await.unwrap();
    }
    let epoch = commits_once(&a1, peer_of(B), conv).await;
    settle!([&a1, &a2], epoch_of(&a2, conv).await == Some(epoch));
    off(&a1, &[&a2]).await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    settle!([&a2], !is_in(&a2, conv, A1).await);
    if restart {
        a2 = restarted(A, a2, &net, &[]).await;
    }
    let later = NOW + days * 86_400;
    if days > 0 {
        a2.clock.set_unix_seconds(later);
        a2.clock.advance_monotonic_ms(days * 86_400_000);
        a2.account.refresh_record(a2.peer).await.unwrap();
        pass(&[&a2], 30).await;
    }
    let b1 = start_as_at(B, b, net.clone(), later).await;
    link(&a2, &b1).await;
    settle!([&a2, &b1], {
        let _ = a2.account.connect_account(b1.peer).await;
        reaches(&a2, B1).await
    });
    goes_on(90, &a1, &a2, &b1, conv).await;
    assert!(b1.account.mls_test_rejoin_total().await.unwrap() <= 1);
}

#[tokio::test]
async fn a_lost_phone_cuts_no_contact_off() {
    lost_after_a_commit(0, false).await;
}

#[tokio::test]
async fn a_lost_phone_cuts_no_contact_off_that_was_away_for_40_days() {
    lost_after_a_commit(40, false).await;
}

#[tokio::test]
async fn a_lost_phone_cuts_no_contact_off_when_the_pc_restarts() {
    lost_after_a_commit(0, true).await;
}

/// The PC's own last Commit is unanswered when the user revokes the phone, which has that Commit from the
/// PC's log. B comes back and gets a text at once.
#[tokio::test]
async fn a_revoked_phone_cannot_open_the_next_text() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&b1, &[&a1, &a2]).await;
    a2.account.mls_test_hold_delivery(true).await.unwrap();
    let epoch = commits_once(&a2, b1.peer, conv).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2], epoch_of(&a1, conv).await == Some(epoch));
    assert_eq!(state(&a2, conv).await.own_commit_unacked, Some(true));
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    a2.account.mls_test_hold_delivery(false).await.unwrap();
    online(&b1).await;
    link(&a2, &b1).await;
    goes_on(30, &a1, &a2, &b1, conv).await;
}

/// `to` takes the Commit for `epoch` that `from` has queued for it, and `from` hears nothing of that.
async fn takes_unheard(from: &Fixture, to: &Fixture, conv: ConversationId, epoch: u64) {
    let id = installation(to).await;
    let queued = from.account.storage_test_fixture();
    let wire = queued.mls_delivery_frame(conv, id, 1, epoch).await.unwrap().expect("a queued Commit");
    let (_, _, commit) = mls_commit_from_wire(&wire).unwrap();
    let other = if to.peer == peer_of(A) { peer_of(B) } else { peer_of(A) };
    let taken = store(to).await.mls_apply_commit(conv, other, from.peer, epoch, commit, NOW * 1000).await;
    assert!(matches!(taken.unwrap(), MlsCommitOutcome::Ack));
}

/// The contact lost a device: B1 revokes B2, which has A2's last Commit. Nobody answered that one.
#[tokio::test]
async fn a_contacts_revoked_device_cannot_open_the_next_text() {
    let ([a1, a2, b1, b2], _net, conv) = four().await;
    off(&a1, &[&a2, &b1, &b2]).await;
    off(&b1, &[&a2, &b2]).await;
    off(&b2, &[&a2]).await;
    let epoch = commits_once(&a2, b1.peer, conv).await;
    takes_unheard(&a2, &b2, conv, epoch).await;
    b1.account.revoke_device(id_of(B2)).await.unwrap();
    online(&b1).await;
    link(&a2, &b1).await;
    a2.account.refresh_record(b1.peer).await.unwrap();
    text(&a2, &b1, 1, &[]).await;
    text(&b1, &a2, 2, &[]).await;
    assert!(!is_in(&a2, conv, B2).await);
    cannot_open(&b2, &a2, conv).await;
}

/// B1 and B2 both lack the Commit of the phone.
#[tokio::test]
async fn both_devices_of_a_contact_go_on() {
    let ([a1, a2, b1, b2], _net, conv) = both_lack_a_commit().await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    online(&b1).await;
    online(&b2).await;
    meet(&b1, &b2).await;
    link(&a2, &b1).await;
    link(&a2, &b2).await;
    // Two rejoins, one after the other in the worst case.
    text_within(150, &a2, &b1, 1, &[&b2]).await;
    text(&b2, &a2, 2, &[&b1]).await;
    settle!([&a2, &b1, &b2], agreed(&a2, &b2, conv).await);
    goes_on(30, &a1, &a2, &b1, conv).await;
}

/// The same with B2 away for as long as the test goes on.
#[tokio::test]
async fn one_device_of_a_contact_goes_on_without_the_other() {
    let ([a1, a2, b1, _b2], _net, conv) = both_lack_a_commit().await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    online(&b1).await;
    link(&a2, &b1).await;
    goes_on(90, &a1, &a2, &b1, conv).await;
}

/// A3, a third device of the user, lacks the Commit of the phone too.
#[tokio::test]
async fn my_third_device_goes_on() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    off(&b1, &[&a1, &a2, &a3]).await;
    off(&a3, &[&a1, &a2]).await;
    let epoch = commits_once(&a1, b1.peer, conv).await;
    settle!([&a1, &a2], epoch_of(&a2, conv).await == Some(epoch));
    off(&a1, &[&a2]).await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    online(&b1).await;
    link(&a2, &b1).await;
    goes_on(90, &a1, &a2, &b1, conv).await;
    online(&a3).await;
    meet(&a2, &a3).await;
    link(&a3, &b1).await;
    text_within(150, &a3, &b1, 1, &[&a2]).await;
    text(&b1, &a2, 2, &[&a3]).await;
    settle!([&a2, &a3, &b1], agreed(&a2, &a3, conv).await);
}

/// The phone and B, who is off, each made a Commit for the same epoch. Once the phone's wins, once B's.
#[tokio::test]
async fn a_commit_of_the_contact_for_the_same_epoch() {
    for phone_wins in [true, false] {
        // Which hash is smaller is chance.
        let (a1, a2, b1, conv) = loop {
            let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
            let (a1, a2) = (a.remove(0), a.remove(0));
            off(&b1, &[&a1, &a2]).await;
            let epoch = commits_once(&a1, b1.peer, conv).await;
            settle!([&a1, &a2], epoch_of(&a2, conv).await == Some(epoch));
            assert_eq!(commits_once(&b1, a1.peer, conv).await, epoch);
            let hash = async |f| state(f, conv).await.last_commit_hash.unwrap();
            if (hash(&a1).await < hash(&b1).await) == phone_wins {
                break (a1, a2, b1, conv);
            }
        };
        off(&a1, &[&a2]).await;
        a2.account.revoke_device(id_of(A1)).await.unwrap();
        online(&b1).await;
        link(&a2, &b1).await;
        // The PC heard that B's Commit won and waits 90 s for it (`MISSING_BUSY_MS`), but B asks to join.
        goes_on(150, &a1, &a2, &b1, conv).await;
    }
}

/// B has the last Commit of the phone, and the PC does not.
#[tokio::test]
async fn a_commit_that_only_the_contact_has() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&a2, &[&a1, &b1]).await;
    let epoch = commits_once(&a1, b1.peer, conv).await;
    settle!([&a1, &b1], epoch_of(&b1, conv).await == Some(epoch));
    off(&a1, &[&b1]).await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    online(&a2).await;
    link(&a2, &b1).await;
    goes_on(90, &a1, &a2, &b1, conv).await;
}

/// The PC, A3 and B are all there. Each takes the phone out, or links a device first, before it has heard
/// of the others.
#[tokio::test]
async fn everybody_takes_the_phone_out_at_once() {
    // A3's Commit can reach A2 through the log of the account first. Then it is no fork.
    let mut tries = 0;
    let (a1, a2, a3, b1, conv) = loop {
        tries += 1;
        assert!(tries <= 20, "no fork");
        let (mut a, b1, _net, conv) = accounts(&[A1, A2, A3], &[B1, B2]).await;
        let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
        let all = [&a2, &a3, &b1];
        off(&a1, &all).await;
        for f in all {
            f.account.mls_test_hold_delivery(true).await.unwrap();
        }
        let epoch = adds_b2(&a3, b1.peer, conv).await;
        a2.account.revoke_device(id_of(A1)).await.unwrap();
        let _ = b1.account.refresh_record(a2.peer).await;
        settle!([&a2, &b1], !is_in(&a2, conv, A1).await && !is_in(&b1, conv, A1).await);
        let mut forked = true;
        for f in all {
            forked = forked && epoch_of(f, conv).await == Some(epoch);
            f.account.mls_test_hold_delivery(false).await.unwrap();
        }
        if forked {
            break (a1, a2, a3, b1, conv);
        }
    };
    let all = [&a2, &a3, &b1];
    // About one time in ten the fork takes two steps, and then one device has to rejoin.
    text_within(90, &a2, &b1, 1, &[&a3]).await;
    text_within(90, &a3, &b1, 2, &[&a2]).await;
    text(&b1, &a2, 3, &[&a3]).await;
    settle!(all, agreed(&a2, &b1, conv).await && agreed(&a3, &b1, conv).await);
    assert!(!is_in(&b1, conv, A1).await);
    cannot_open(&a1, &a2, conv).await;
}

/// B lost its only device and typed the phrase into B2. A2's last Commit is unanswered: B1 is gone and A3
/// is off.
#[tokio::test]
async fn a_contact_that_lost_its_only_device_is_let_in() {
    let (mut a, b1, net, conv) = accounts(&[A2, A3], &[B1]).await;
    let (a2, a3) = (a.remove(0), a.remove(0));
    off(&a3, &[&a2, &b1]).await;
    off(&b1, &[&a2]).await;
    commits_once(&a2, b1.peer, conv).await;
    let new = packet(B, &[B2], 77, NOW + 1, NOW + 601, (NOW + 1) * 1_000_000);
    publish(&net, B, &new);
    let b2 = device(B, B2, &new, &net).await;
    assert!(a2.account.refresh_record(b1.peer).await.is_err());
    let hash = chat_core::account::record_hash(&new);
    a2.account.confirm_remote_record(b1.peer, hash).await.unwrap();
    link(&a2, &b2).await;
    befriend(&b2, &a2).await;
    conversation(&b2, &a2).await;
    text_within(60, &a2, &b2, 1, &[]).await;
    text(&b2, &a2, 2, &[]).await;
    assert!(!is_in(&a2, conv, B1).await);
    cannot_open(&b1, &a2, conv).await;
}

/// The user revokes A3 and then at once the phone. B is off, and A3's removal is unanswered. A text that is
/// written now does not go into B's queue before the phone is out, and that takes 10 s at most.
#[tokio::test]
async fn a_text_waits_ten_seconds_at_most_for_a_removal() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    let _server = queue_server(&net);
    configure(&a2, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!([&a2, &b1], peer_queue(&a2, conv, &b1).await.flatten().is_some());
    off(&b1, &[&a1, &a2, &a3]).await;
    off(&a3, &[&a1, &a2]).await;
    off(&a1, &[&a2]).await;
    let before = epoch_of(&a2, conv).await.unwrap();
    a2.account.revoke_device(id_of(A3)).await.unwrap();
    settle!([&a2], !is_in(&a2, conv, A3).await);
    takes_unheard(&a2, &a1, conv, before + 1).await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    let start = a2.clock.monotonic_ms();
    let key = send(&a2, &b1, 1, "1").await.key;
    settle!([&a2], outbox(&a2, key).await.codec == Some(2));
    let took = a2.clock.monotonic_ms() - start;
    assert!(took <= 12_000, "took {took} ms");
    assert!(!is_in(&a2, conv, A1).await);
    let (_, ciphertext) = mls_app_from_wire(&outbox(&a2, key).await.wire).unwrap();
    let (id, now) = (installation(&a2).await, NOW * 1000);
    let opened = store(&a1).await.mls_open_app(a2.peer, id, conv, ciphertext, now).await;
    assert!(!opened.is_ok_and(|reply| acked(&reply)), "the phone opened the text");
    online(&b1).await;
    link(&a2, &b1).await;
    settle!([&a2, &b1], message(&b1, key).await.is_some());
    goes_on(90, &a1, &a2, &b1, conv).await;
}

/// The PC made two Commits that nobody answered. B comes back, knows that the phone is revoked, and writes.
/// The connection to the PC takes `seconds` from then on. B leaves the removal to the PC's Commits. One of its
/// own would be a fork of two steps and cost a rejoin.
async fn two_unanswered_commits(seconds: usize) {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&b1, &[&a1, &a2]).await;
    off(&a1, &[&a2]).await;
    let epoch = commits_once(&a2, b1.peer, conv).await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    settle!([&a2], epoch_of(&a2, conv).await == Some(epoch + 1));
    let bar = async |bar| {
        a2.account.mls_test_bar(id_of(B1), bar).await.unwrap();
        b1.account.mls_test_bar(id_of(A2), bar).await.unwrap();
    };
    bar(true).await;
    online(&b1).await;
    b1.account.refresh_record(a2.peer).await.unwrap();
    let key = send(&b1, &a2, 1, "1").await.key;
    pass(&[&a2, &b1], seconds).await;
    assert_eq!(epoch_of(&b1, conv).await, Some(epoch - 1), "B made a Commit");
    bar(false).await;
    link(&a2, &b1).await;
    // Slower than `settle!`: how long a connection takes counts here.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while message(&a2, key).await.is_none() {
        assert!(tokio::time::Instant::now() < deadline);
        let _ = a2.account.connect_account(b1.peer).await;
        for f in [&a2, &b1] {
            f.clock.advance_monotonic_ms(20);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    goes_on(30, &a1, &a2, &b1, conv).await;
    for f in [&a2, &b1] {
        assert_eq!(f.account.mls_test_rejoin_total().await.unwrap(), 0);
    }
}

#[tokio::test]
async fn a_contact_takes_two_unanswered_commits_without_a_rejoin() {
    two_unanswered_commits(0).await;
}

#[tokio::test]
async fn a_contact_takes_them_over_a_slow_connection_too() {
    for seconds in [2, 4] {
        two_unanswered_commits(seconds).await;
    }
}

/// B revoked B2 and is off, and A1 has a text for B, whose server queue has nothing of that yet. With
/// `unanswered`, B has not answered A1's last Commit.
async fn text_to_a_contact_who_is_off(unanswered: bool) -> (Fixture, ConversationId, MessageKey, impl Fn() -> usize) {
    let (mut a, b1, net, conv) = accounts(&[A1], &[B1, B2]).await;
    let a1 = a.remove(0);
    let server = queue_server(&net);
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!([&a1, &b1], peer_queue(&a1, conv, &b1).await.flatten().is_some());
    let epoch = adds_b2(&a1, b1.peer, conv).await;
    settle!([&a1, &b1], epoch_of(&b1, conv).await == Some(epoch));
    settle!([&a1, &b1], state(&a1, conv).await.own_commit_unacked == Some(false));
    let queue = peer_queue(&a1, conv, &b1).await.flatten().unwrap().1;
    off(&b1, &[&a1]).await;
    if unanswered {
        commits_once(&a1, b1.peer, conv).await;
    }
    publish(&net, B, &record(B, &[B1], 1));
    a1.account.refresh_record(b1.peer).await.unwrap();
    let held = server.held(queue);
    let key = send(&a1, &b1, 1, "1").await.key;
    (a1, conv, key, move || server.held(queue) - held)
}

/// A text does not wait for Commits of a contact who is off: it lies in B's server queue as soon as the
/// attempt to connect has failed. A1's clock hardly moves meanwhile.
#[tokio::test]
async fn a_text_to_a_contact_who_is_off_is_in_the_queue_without_a_wait() {
    let (a1, conv, _, queued) = text_to_a_contact_who_is_off(false).await;
    let start = a1.clock.monotonic_ms();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    // The Commit and the text.
    while queued() < 2 {
        assert!(tokio::time::Instant::now() < deadline, "not in the queue");
        tokio::time::sleep(Duration::from_millis(20)).await;
        a1.clock.advance_monotonic_ms(1);
    }
    assert!(a1.clock.monotonic_ms() - start < 5_000);
    assert!(!is_in(&a1, conv, B2).await);
}

/// B2 deleted the contact and revokes B3, and B1 is off. A text of A1 reaches none of them, as B2 refuses it.
/// But B2 is connected, and a Commit could come from it: the 2 s for that stay. A1's clock hardly moves.
#[tokio::test]
async fn a_failed_attempt_does_not_shorten_the_wait_for_a_connected_device() {
    const B3: u8 = 26;
    let rb = record(B, &[B1, B2, B3], 0);
    let (mut a, b1, net, conv) = accounts_with(&[A1], record(A, &[A1], 0), rb.clone()).await;
    let a1 = a.remove(0);
    let b2 = device(B, B2, &rb, &net).await;
    link(&b2, &b1).await;
    link(&b2, &a1).await;
    befriend(&b2, &a1).await;
    let all = [&a1, &b1, &b2];
    settle!(all, agreed(&b2, &a1, conv).await && agreed(&b1, &a1, conv).await);
    settle!(all, state(&a1, conv).await.own_commit_unacked != Some(true));
    let _server = queue_server(&net);
    configure(&a1, QUEUE_URL);
    let b3 = vec![mls_detached_key_package(peer_of(B), [B3; 32])];
    let made = store(&a1).await.mls_commit(conv, b1.peer, b3, vec![], NOW * 1000).await;
    let epoch = made.unwrap().expect("an own Commit");
    settle!(all, epoch_of(&b1, conv).await == Some(epoch) && epoch_of(&b2, conv).await == Some(epoch));
    settle!(all, state(&a1, conv).await.own_commit_unacked == Some(false));
    b2.account.delete_contact(a1.peer).await.unwrap();
    off(&b1, &[&a1, &b2]).await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let a_moment = async || {
        assert!(tokio::time::Instant::now() < deadline, "it takes too long");
        tokio::time::sleep(Duration::from_millis(20)).await;
        a1.clock.advance_monotonic_ms(1);
    };
    // B2 refuses the text, and then B1 cannot be reached. Once before the revocation, once after it.
    let key = send(&a1, &b1, 1, "1").await.key;
    while a1.account.message_test_outbox(key).await.unwrap().attempt != Some("deferred_proof") {
        a_moment().await;
    }
    a1.account.message_test_hold_scheduler(true).await.unwrap();
    let before = outbox(&a1, key).await.attempts;
    b2.account.revoke_device(id_of(B3)).await.unwrap();
    a1.account.refresh_record(b1.peer).await.unwrap();
    while !reaches(&a1, B2).await {
        let _ = a1.account.connect_account(b1.peer).await;
        a_moment().await;
    }
    a1.account.message_test_hold_scheduler(false).await.unwrap();
    while outbox(&a1, key).await.attempts < before + 2 {
        a_moment().await;
    }
    assert!(reaches(&a1, B2).await);
    assert!(is_in(&a1, conv, B3).await, "the wait was cut short");
    settle!([&a1, &b2], !is_in(&a1, conv, B3).await);
}

/// The 10 s for the answer to A1's own last Commit stay, also when the attempt to connect has failed.
#[tokio::test]
async fn a_failed_attempt_does_not_shorten_the_wait_for_an_answer() {
    let (a1, conv, key, _) = text_to_a_contact_who_is_off(true).await;
    let start = a1.clock.monotonic_ms();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while outbox(&a1, key).await.attempts == 0 {
        assert!(tokio::time::Instant::now() < deadline, "no attempt ended");
        tokio::time::sleep(Duration::from_millis(20)).await;
        a1.clock.advance_monotonic_ms(1);
    }
    pass(&[&a1], 5).await;
    assert!(a1.clock.monotonic_ms() - start < 10_000);
    assert!(is_in(&a1, conv, B2).await, "the wait was cut short");
    assert_ne!(outbox(&a1, key).await.codec, Some(2), "sealed for a revoked device");
    settle!([&a1], outbox(&a1, key).await.codec == Some(2));
    assert!(!is_in(&a1, conv, B2).await);
}

/// The PC made two Commits that nobody answered. B's attempt to reach it fails, B takes the phone out, and
/// the PC is back that moment. This is a fork of two steps: one device rejoins, and the texts go on.
#[tokio::test]
async fn the_pc_comes_back_right_after_a_failed_attempt() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let _server = queue_server(&net);
    configure(&b1, QUEUE_URL);
    off(&b1, &[&a1, &a2]).await;
    off(&a1, &[&a2]).await;
    let epoch = commits_once(&a2, b1.peer, conv).await;
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    settle!([&a2], epoch_of(&a2, conv).await == Some(epoch + 1));
    a2.account.mls_test_bar(id_of(B1), true).await.unwrap();
    b1.account.mls_test_bar(id_of(A2), true).await.unwrap();
    online(&b1).await;
    b1.account.refresh_record(a2.peer).await.unwrap();
    let key = send(&b1, &a2, 1, "1").await.key;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while is_in(&b1, conv, A1).await {
        assert!(tokio::time::Instant::now() < deadline, "the phone stays in");
        tokio::time::sleep(Duration::from_millis(20)).await;
        b1.clock.advance_monotonic_ms(1);
    }
    a2.account.mls_test_bar(id_of(B1), false).await.unwrap();
    b1.account.mls_test_bar(id_of(A2), false).await.unwrap();
    link(&a2, &b1).await;
    settle!([&a2, &b1], message(&a2, key).await.is_some());
    goes_on(90, &a1, &a2, &b1, conv).await;
    for f in [&a2, &b1] {
        assert!(f.account.mls_test_rejoin_total().await.unwrap() <= 1);
    }
}

/// The PC never delivers its Commit. B1 and B2 wait for it 2 s, then both take the phone out, and one of the
/// two Commits stays.
#[tokio::test]
async fn a_contact_takes_the_phone_out_if_the_pc_does_not() {
    let ([a1, a2, b1, b2], _net, conv) = four().await;
    link(&a2, &b2).await;
    settle!([&a1, &a2, &b1, &b2], { let _ = a2.account.connect_account(b2.peer).await; reaches(&a2, B2).await || reaches(&b2, A2).await });
    off(&a1, &[&a2, &b1, &b2]).await;
    a2.account.mls_test_hold_delivery(true).await.unwrap();
    let before = epoch_of(&b1, conv).await.unwrap();
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    for f in [&b1, &b2] {
        let _ = f.account.refresh_record(a2.peer).await;
    }
    let start = b1.clock.monotonic_ms();
    let key = send(&b1, &a2, 1, "1").await.key;
    settle!([&a2, &b1, &b2], !is_in(&b1, conv, A1).await);
    let took = b1.clock.monotonic_ms() - start;
    assert!(took <= 5_000, "took {took} ms");
    settle!([&a2, &b1, &b2], !is_in(&b2, conv, A1).await && agreed(&b1, &b2, conv).await);
    assert_eq!(epoch_of(&b1, conv).await, Some(before + 1));
    a2.account.mls_test_hold_delivery(false).await.unwrap();
    settle!([&a2, &b1, &b2], message(&a2, key).await.is_some() && message(&b2, key).await.is_some());
    text(&a2, &b1, 2, &[&b2]).await;
    cannot_open(&a1, &b1, conv).await;
    cannot_open(&a1, &a2, conv).await;
}

/// Both accounts lose a device at the same time. Each side takes its own one out at once and does not wait
/// for the other.
#[tokio::test]
async fn both_accounts_revoke_a_device_at_once() {
    let ([a1, a2, b1, b2], _net, conv) = four().await;
    off(&a1, &[&a2, &b1, &b2]).await;
    off(&b2, &[&a2, &b1]).await;
    let (one, other) = tokio::join!(
        a2.account.revoke_device(id_of(A1)),
        b1.account.revoke_device(id_of(B2))
    );
    one.unwrap();
    other.unwrap();
    text(&a2, &b1, 1, &[]).await;
    text(&b1, &a2, 2, &[]).await;
    settle!([&a2, &b1], {
        let mut gone = agreed(&a2, &b1, conv).await;
        for f in [&a2, &b1] {
            gone = gone && !is_in(f, conv, A1).await && !is_in(f, conv, B2).await;
        }
        gone
    });
    for f in [&a2, &b1] {
        assert_eq!(f.account.mls_test_rejoin_total().await.unwrap(), 0);
    }
}

/// B's sessions stay open while the phone is revoked, so B still has the old list. The PC lost the group and
/// asks to join. B's answer has the phone in it, and the PC refuses that.
#[tokio::test]
async fn a_contact_with_the_old_list_lets_the_pc_back_in() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&a1, &[&a2, &b1]).await;
    a2.account.mls_test_hold_delivery(true).await.unwrap();
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    store(&a2).await.mls_drop_group(conv).await.unwrap();
    a2.account.mls_test_hold_delivery(false).await.unwrap();
    assert!(is_in(&b1, conv, A1).await, "B knows of the revocation");
    goes_on(60, &a1, &a2, &b1, conv).await;
}

/// However often a device asks to join, its account is looked up once in 30 s.
#[tokio::test]
async fn many_join_requests_cause_few_lookups() {
    let (mut a, b1, net, conv) = accounts(&[A1], &[B1]).await;
    let a1 = a.remove(0);
    settle!([&a1, &b1], state(&a1, conv).await.deliveries.is_empty());
    let lookups = || net.looked_up.lock().unwrap().iter().filter(|peer| **peer == a1.peer).count();
    let before = lookups();
    for _ in 0..90 {
        let ask = MlsFrame::JoinRequest {
            conversation: conv,
            key_package: store(&a1).await.mls_key_package().await.unwrap(),
        };
        a1.account.mls_test_exchange(id_of(B1), ask).await.unwrap();
        pass(&[&a1, &b1], 1).await;
    }
    let caused = lookups() - before;
    assert!((1..=4).contains(&caused), "{caused} lookups in 90 s");
}

/// A1 and A2 each made a Commit for the same epoch. B took A1's, and A2 hears of neither for `seconds`. So
/// long B cannot open the text that A2 wrote.
async fn text_in_a_fork(seconds: u64) -> ([Fixture; 3], MessageKey) {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    settle!([&a1, &a2, &b1], state(&b1, conv).await.deliveries.is_empty());
    settle!([&a1, &a2, &b1], agreed(&a1, &a2, conv).await && agreed(&a2, &b1, conv).await);
    a1.account.mls_test_bar(id_of(A2), true).await.unwrap();
    a2.account.mls_test_bar(id_of(A1), true).await.unwrap();
    a2.account.mls_test_close_session(id_of(A1)).await.unwrap();
    settle!([&a1, &a2], !reaches(&a1, A2).await && !reaches(&a2, A1).await);
    a2.account.mls_test_hold_delivery(true).await.unwrap();
    let epoch = commits_once(&a2, b1.peer, conv).await;
    assert_eq!(commits_once(&a1, b1.peer, conv).await, epoch);
    settle!([&a1, &b1], epoch_of(&b1, conv).await == Some(epoch));
    let key = send(&a2, &b1, 1, "1").await.key;
    for _ in 0..seconds * 10 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        a2.clock.advance_monotonic_ms(100);
    }
    assert!(message(&b1, key).await.is_none());
    ([a1, a2, b1], key)
}

#[tokio::test]
async fn a_text_outlasts_a_fork_of_five_seconds() {
    let ([a1, a2, b1], key) = text_in_a_fork(5).await;
    assert_eq!(delivery(&a2, key).await, DeliveryState::Queued);
    a1.account.mls_test_bar(id_of(A2), false).await.unwrap();
    a2.account.mls_test_bar(id_of(A1), false).await.unwrap();
    a2.account.mls_test_hold_delivery(false).await.unwrap();
    meet(&a1, &a2).await;
    // The clocks run in real time here: `settle!` would use up the text's 10 s while the devices connect.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    while delivery(&a2, key).await != DeliveryState::Delivered {
        assert!(tokio::time::Instant::now() < deadline, "the text does not arrive");
        tokio::time::sleep(Duration::from_millis(20)).await;
        for f in [&a1, &a2, &b1] {
            f.clock.advance_monotonic_ms(20);
        }
    }
}

/// A text that B can never open does not stay `Queued`.
#[tokio::test]
async fn a_text_in_a_fork_that_stays_fails_after_ten_seconds() {
    let (devices, key) = text_in_a_fork(14).await;
    assert_eq!(delivery(&devices[1], key).await, DeliveryState::Failed);
}

/// B1 lost its group and asks to join while A1's last Commit is unanswered. B1 will never answer that. Only
/// somebody else who still could is waited for.
#[tokio::test]
async fn a_device_that_asks_to_join_is_not_waited_for() {
    for somebody_else in [false, true] {
        let (mut a, b1, _net, conv) = accounts(&[A1], &[B1, B2]).await;
        let a1 = a.remove(0);
        if somebody_else {
            let epoch = adds_b2(&a1, b1.peer, conv).await;
            settle!([&a1, &b1], epoch_of(&b1, conv).await == Some(epoch));
        }
        settle!([&a1, &b1], state(&a1, conv).await.own_commit_unacked != Some(true));
        a1.account.mls_test_hold_delivery(true).await.unwrap();
        commits_once(&a1, b1.peer, conv).await;
        let reply = asks_to_join(&b1, &a1, conv).await;
        assert!(reply == if somebody_else { MlsReply::Busy } else { MlsReply::Accepted });
    }
}

/// The PC asks B to let it in while B, who knows of the revocation, still has the phone in the group.
#[tokio::test]
async fn the_answer_to_a_join_request_takes_the_phone_out() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    settle!([&a1, &a2, &b1], state(&b1, conv).await.deliveries.is_empty());
    off(&a1, &[&a2, &b1]).await;
    a2.account.mls_test_hold_delivery(true).await.unwrap();
    a2.account.revoke_device(id_of(A1)).await.unwrap();
    b1.account.refresh_record(a2.peer).await.unwrap();
    assert!(is_in(&b1, conv, A1).await);
    assert!(asks_to_join(&a2, &b1, conv).await == MlsReply::Accepted);
    assert!(!is_in(&b1, conv, A1).await);
}

/// A text of the PC waits for the removal of the phone. A Commit of B for the same epoch wins and has the
/// removal in it. The text is sealed at once, while the PC's clock stands still.
#[tokio::test]
async fn a_text_goes_on_as_soon_as_a_won_fork_took_the_phone_out() {
    // Which hash is smaller is chance.
    let (a2, b1, conv, key, epoch) = loop {
        let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
        let (a1, a2) = (a.remove(0), a.remove(0));
        settle!([&a1, &a2, &b1], state(&b1, conv).await.deliveries.is_empty());
        off(&a1, &[&a2, &b1]).await;
        for f in [&a2, &b1] {
            f.account.mls_test_hold_delivery(true).await.unwrap();
        }
        let epoch = commits_once(&a2, b1.peer, conv).await;
        a2.account.revoke_device(id_of(A1)).await.unwrap();
        let key = send(&a2, &b1, 1, "1").await.key;
        b1.account.refresh_record(a2.peer).await.unwrap();
        settle!([&b1], !is_in(&b1, conv, A1).await);
        assert_eq!(epoch_of(&b1, conv).await, Some(epoch));
        let hash = async |f| state(f, conv).await.last_commit_hash.unwrap();
        if hash(&b1).await < hash(&a2).await {
            break (a2, b1, conv, key, epoch);
        }
    };
    assert_eq!(outbox(&a2, key).await.codec, Some(3), "sealed for the phone");
    let id = installation(&a2).await;
    let queued = b1.account.storage_test_fixture();
    let wire = queued.mls_delivery_frame(conv, id, 1, epoch).await.unwrap().expect("a queued Commit");
    let (_, _, commit) = mls_commit_from_wire(&wire).unwrap();
    let frame = MlsFrame::Commit { conversation: conv, epoch, commit };
    assert!(matches!(exchange(&b1, &a2, frame).await, MlsReply::Ack { .. }));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!is_in(&a2, conv, A1).await);
    // Sealed, or sent already.
    assert_ne!(outbox(&a2, key).await.codec, Some(3), "the text waits");
}

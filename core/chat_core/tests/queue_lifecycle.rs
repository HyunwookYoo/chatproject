#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Queue reconciliation on the receiving side (M8 spec 6.2, 6.3, 7): a device without a
//! qualified mailbox makes one queue per conversation at the queue server and announces it
//! over MLS (`QueueRef`); it rotates it after 7 days, withdraws and later deletes it when the
//! verdict says no, and takes the queues its peers announce on its own server only.
include!("support/queue_network.rs");

use queue_wire::{RETIRE_MS, ROTATE_MS};

/// The requests `f` sent that make or delete queues (not fetches).
fn changes(server: &FakeQueueServer, f: &Fixture) -> Vec<Call> {
    server
        .calls_from(f)
        .into_iter()
        .filter(|c| c.command == CommandName::Create || c.command == CommandName::Delete)
        .collect()
}

/// A2 becomes a qualified mailbox (uptime seeded over a week), and `a1` judges so.
async fn qualified_mailbox(a1: &Fixture, a2: &Fixture, others: &[&Fixture]) {
    a2.account.set_mailbox(true).await.unwrap();
    a2.account
        .mailbox_test_seed_uptime(950, 7 * DAY_MS)
        .await
        .unwrap();
    let a2_id = installation(a2).await;
    let mut all = vec![a1, a2];
    all.extend_from_slice(others);
    settle!(
        all.iter().copied(),
        verdict(a1).await
            == Verdict::HasMailbox {
                installation: a2_id
            }
    );
}

/// Spec 6.3: with no mailbox, a device makes one queue for its conversation (one `CREATE`, its
/// keys stored first), and the peer keeps its `QueueRef` with the server address, id and
/// sender key; the device says it uses a queue.
#[tokio::test]
async fn no_mailbox_creates_one_queue_per_conversation_and_announces() {
    let (a1, b1, _net, conv, server) = announced().await;
    assert_eq!(verdict(&a1).await, Verdict::NoMailbox);
    let mine = active(&a1).await;
    assert_eq!(mine.len(), 1);
    let queue = &mine[0];
    assert_eq!(queue.conversation, conv);
    assert!(queue.server_confirmed);
    assert_eq!(queue.last_seq, 0);
    assert!(retiring(&a1).await.is_empty());
    assert_eq!(
        peer_queue(&b1, conv, &a1).await,
        Some(Some((
            QUEUE_URL.to_owned(),
            queue.queue_id,
            queue.sender_secret
        )))
    );
    let b1_row = peer_row(&b1, conv, installation(&a1).await).await.unwrap();
    assert_eq!(b1_row.sent_at_ms, queue.created_at_ms);
    assert!(!b1_row.dead);
    let creates = server.sent(&a1, CommandName::Create);
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].queues, [queue.queue_id]);
    assert!(server.queues().contains(&queue.queue_id));
    // Nothing but the one `CREATE` and fetches: no sending here yet.
    assert!(
        server
            .calls_from(&a1)
            .iter()
            .all(|c| c.command == CommandName::Create || c.command == CommandName::Recv)
    );
    assert!(a1.account.queue_state().await.unwrap().using_queue);
    // Spec 4: the home card shows (a queue, no mailbox).
    settle!([&a1], connection(&a1).is_some_and(|s| s.using_queue && !s.has_mailbox));
    // And the other way: B1 has no mailbox either, and A1 keeps B1's queue.
    assert!(peer_queue(&a1, conv, &b1).await.flatten().is_some());
}

/// Spec 6.3: the account's mailbox becomes qualified: the queue is withdrawn at the peer and
/// goes `Retiring` (still at the server, fetched until then), and 48 hours later it is
/// deleted at the server and its row goes.
#[tokio::test]
async fn mailbox_recovery_withdraws_and_deletes_after_48h() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    for f in [&a1, &a2, &b1] {
        configure(f, QUEUE_URL);
    }
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && queue_ref_deliveries(&a1).await == 0
    );
    let queue = active(&a1).await.remove(0);
    let retired_from = a1.clock.unix_seconds() * 1_000;

    qualified_mailbox(&a1, &a2, &[&b1]).await;
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&b1, conv, &a1).await == Some(None) && active(&a1).await.is_empty()
    );
    let retired = retiring(&a1).await;
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].queue_id, queue.queue_id);
    let delete_at = retired[0].delete_at_ms.unwrap();
    assert!(delete_at >= retired_from + RETIRE_MS);
    assert!(!a1.account.queue_state().await.unwrap().using_queue);
    // Still at the server until then, and no `DELETE` yet.
    assert!(server.queues().contains(&queue.queue_id));
    assert!(server.sent(&a1, CommandName::Delete).is_empty());
    let b1_row = peer_row(&b1, conv, installation(&a1).await).await.unwrap();
    assert!(b1_row.sent_at_ms > queue.created_at_ms);

    a1.clock.set_unix_seconds(delete_at / 1_000 + 1);
    settle!(
        [&a1],
        tables(&a1).await.own.is_empty() && !server.queues().contains(&queue.queue_id)
    );
    let deletes = server.sent(&a1, CommandName::Delete);
    assert_eq!(deletes.len(), 1);
    assert_eq!(deletes[0].queues, [queue.queue_id]);
    // The tombstone at the peer stays.
    assert_eq!(peer_queue(&b1, conv, &a1).await, Some(None));
    // No queue left: the 5-minute fetch asks nothing (plan Task 9 "성능").
    let fetches = server.fetches(&a1).len();
    a1.clock.advance_monotonic_ms(301_000);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(server.fetches(&a1).len(), fetches);
}

/// Spec 6.3 rotation: a queue older than 7 days is replaced by a new one, announced to the
/// peer; the old one stays `Retiring` (at the server too) for 48 hours.
#[tokio::test]
async fn rotation_after_7_days_keeps_old_until_retired() {
    let (a1, b1, _net, conv, server) = announced().await;
    let old = active(&a1).await.remove(0);
    a1.clock
        .set_unix_seconds((old.created_at_ms + ROTATE_MS) / 1_000 + 1);
    settle!([&a1, &b1], {
        let now = active(&a1).await;
        now.len() == 1
            && now[0].queue_id != old.queue_id
            && now[0].server_confirmed
            && peer_queue(&b1, conv, &a1).await.flatten().map(|q| q.1) == Some(now[0].queue_id)
            && queue_ref_deliveries(&a1).await == 0
    });
    let new = active(&a1).await.remove(0);
    let retired = retiring(&a1).await;
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].queue_id, old.queue_id);
    assert!(retired[0].delete_at_ms.unwrap() >= old.created_at_ms + ROTATE_MS + RETIRE_MS);
    assert!(new.created_at_ms >= old.created_at_ms + ROTATE_MS);
    let queues = server.queues();
    assert!(queues.contains(&old.queue_id) && queues.contains(&new.queue_id));
    assert!(server.sent(&a1, CommandName::Delete).is_empty());
    assert_eq!(server.sent(&a1, CommandName::Create).len(), 2);
    let b1_row = peer_row(&b1, conv, installation(&a1).await).await.unwrap();
    assert_eq!(b1_row.sent_at_ms, new.created_at_ms);
}

/// `f`'s latest `ConnectionState`.
fn connection(f: &Fixture) -> Option<chat_core::ConnectionSnapshot> {
    f.events.0.lock().unwrap().iter().rev().find_map(|event| match event {
        CoreEvent::ConnectionState(snapshot) => Some(*snapshot),
        _ => None,
    })
}

/// The `using_queue` words of `f`'s `ConnectionState` events so far, changes only.
fn using_words(f: &Fixture) -> Vec<bool> {
    let mut words: Vec<bool> = Vec::new();
    for event in f.events.0.lock().unwrap().iter() {
        if let CoreEvent::ConnectionState(snapshot) = event
            && words.last() != Some(&snapshot.using_queue)
        {
            words.push(snapshot.using_queue);
        }
    }
    words
}

/// Spec 4, the home card (Task 11): while a rotation waits for the server to take the new
/// queue, the old one is still held and fetched, and peers still put into it, so the device
/// still uses a queue: no gap in `using_queue` that would hide the card for a moment. The
/// actor publishes it with the connection state, and the mode "never" takes it away.
#[tokio::test]
async fn rotation_keeps_using_queue_until_the_new_one_is_taken() {
    let (a1, b1, _net, _conv, server) = announced().await;
    assert!(a1.account.queue_state().await.unwrap().using_queue);
    settle!([&a1, &b1], using_words(&a1) == [false, true]);
    let old = active(&a1).await.remove(0);
    server.hold(true);
    a1.clock
        .set_unix_seconds((old.created_at_ms + ROTATE_MS) / 1_000 + 1);
    settle!([&a1, &b1], {
        let now = active(&a1).await;
        now.len() == 1
            && now[0].queue_id != old.queue_id
            && !now[0].server_confirmed
            && server.queues().contains(&now[0].queue_id)
    });
    assert!(a1.account.queue_state().await.unwrap().using_queue);
    server.hold(false);
    settle!([&a1, &b1], announced_by(&a1).await);
    assert!(a1.account.queue_state().await.unwrap().using_queue);
    assert_eq!(using_words(&a1), [false, true]);

    a1.account.set_queue_mode(QueueMode::Never).await.unwrap();
    settle!([&a1, &b1], using_words(&a1) == [false, true, false]);
    assert!(!a1.account.queue_state().await.unwrap().using_queue);
}

/// E2E m8 (run 45843490338): the address comes before the conversation has a group, as the
/// app and `chat_node --queue-url` set it at start, so the job already ran with nothing to do.
/// The group made (B1 creates it, A1 joins by Welcome), each device makes its queue for it
/// then, not at the hourly check.
#[tokio::test]
async fn group_made_after_configure_gets_its_queue_at_once() {
    let (ra, rb) = (week_record(A, &[A1]), week_record(B, &[B1]));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let server = queue_server(&net);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let conv = conversation(&b1, &a1).await;
    conversation(&a1, &b1).await;
    quiet(&[&a1, &b1]).await;
    assert!(server.queues().is_empty());

    ensure(&b1, a1.peer).await;
    settle!([&a1, &b1], announced_by(&a1).await && announced_by(&b1).await);
    for f in [&a1, &b1] {
        assert_eq!(active(f).await[0].conversation, conv);
    }
}

/// E2E m8 (run 45998761905): B1 makes the group and its queue, and its `QueueRef` reaches A1
/// before the `Welcome` does (a slow phone). A1 has no group to open it with yet and says so;
/// B1 sends it again once A1 has joined instead of dropping it, so A1 keeps B1's queue.
#[tokio::test]
async fn queue_ref_ahead_of_the_welcome_is_sent_again() {
    let (ra, rb) = (week_record(A, &[A1]), week_record(B, &[B1]));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let _server = queue_server(&net);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let conv = conversation(&b1, &a1).await;
    conversation(&a1, &b1).await;
    quiet(&[&a1, &b1]).await;

    // B1's `Welcome` waits; its queue is made and its `QueueRef` tried at A1 meanwhile.
    b1.account.mls_test_hold_delivery(true).await.unwrap();
    ensure(&b1, a1.peer).await;
    settle!(
        [&a1, &b1],
        active(&b1).await.first().is_some_and(|q| q.server_confirmed)
    );
    quiet(&[&a1, &b1]).await;
    assert_eq!(state(&a1, conv).await.group_epoch, None);

    b1.account.mls_test_hold_delivery(false).await.unwrap();
    settle!(
        [&a1, &b1],
        peer_queue(&a1, conv, &b1).await.flatten().is_some()
            && queue_ref_deliveries_to(&b1, &a1).await == 0
    );
}

/// How often `f` has tried its `QueueRef` at `to` without a result that ends the row.
async fn queue_ref_tries(f: &Fixture, to: &Fixture) -> u64 {
    let to = installation(to).await;
    push_state(f)
        .await
        .deliveries
        .iter()
        .find(|d| d.kind == 2 && d.recipient == to)
        .map_or(0, |d| d.attempts)
}

/// Post-final review m4: while A1 has no group, each "no group" answer doubles B1's wait before
/// it tries the `QueueRef` again, up to 5 minutes. A1 joining (B1's `Welcome` acknowledged)
/// makes it go at once, so a slow join does not add the grown wait on top (E2E m8 gives step 1
/// 60 s).
#[tokio::test]
async fn queue_ref_goes_once_its_recipient_joins_not_after_the_back_off() {
    let (ra, rb) = (week_record(A, &[A1]), week_record(B, &[B1]));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let _server = queue_server(&net);
    let a1 = device(A, A1, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let conv = conversation(&b1, &a1).await;
    conversation(&a1, &b1).await;
    quiet(&[&a1, &b1]).await;

    b1.account.mls_test_hold_delivery(true).await.unwrap();
    ensure(&b1, a1.peer).await;
    // Eight "no group" answers: 1 + 2 + ... + 64 s, and the next try 128 s after the last.
    settle!([&a1, &b1], queue_ref_tries(&b1, &a1).await >= 8);
    assert_eq!(state(&a1, conv).await.group_epoch, None);

    b1.account.mls_test_hold_delivery(false).await.unwrap();
    for _ in 0..20 {
        if peer_queue(&a1, conv, &b1).await.flatten().is_some() {
            break;
        }
        for d in [&a1, &b1] {
            d.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        peer_queue(&a1, conv, &b1).await.flatten().is_some(),
        "A1 holds no queue of B1's 20 s after the Welcome was let go (A1 at epoch {:?}, {} tries)",
        state(&a1, conv).await.group_epoch,
        queue_ref_tries(&b1, &a1).await
    );
}

/// The same race on my own devices: A2 makes the group and its queue while its `Welcome` for
/// A1 waits, and A1 reads A2's log (where the `QueueRef` is) before it has joined, so it cannot
/// open the frame there. A2 sends the `QueueRef` to A1 as it does to a peer, again once A1 has
/// joined, so A1 keeps A2's queue.
#[tokio::test]
async fn own_queue_ref_ahead_of_the_welcome_is_sent_again() {
    let (ra, rb) = (week_record(A, &[A1, A2]), week_record(B, &[B1]));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let _server = queue_server(&net);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    for f in [&a1, &a2, &b1] {
        configure(f, QUEUE_URL);
    }
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    link(&a2, &b1).await;
    for x in [&a1, &a2] {
        befriend(x, &b1).await;
    }
    befriend(&b1, &a1).await;
    for x in [&a1, &a2] {
        x.account.connect_account(b1.peer).await.unwrap();
    }
    let conv = conversation(&b1, &a1).await;
    conversation(&a1, &b1).await;
    conversation(&a2, &b1).await;
    a2.account.mailbox_sync_now().await.unwrap();
    settle!(
        [&a1, &a2, &b1],
        own_session(&a1, &a2).await && own_session(&a2, &a1).await
    );
    quiet(&[&a1, &a2, &b1]).await;

    // A2's `Welcome`s wait; its queue is made and its `QueueRef` sealed (and logged) meanwhile.
    a2.account.mls_test_hold_delivery(true).await.unwrap();
    ensure(&a2, b1.peer).await;
    settle!(
        [&a1, &a2, &b1],
        active(&a2).await.first().is_some_and(|q| q.server_confirmed)
    );
    a1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2, &b1], caught_up(&a1, &a2).await);
    assert_eq!(state(&a1, conv).await.group_epoch, None);

    a2.account.mls_test_hold_delivery(false).await.unwrap();
    settle!([&a1, &a2, &b1], agreed(&a1, &a2, conv).await);
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&a1, conv, &a2).await.flatten().is_some()
            && queue_ref_deliveries_to(&a2, &a1).await == 0
    );
}

/// M9 spec 16: A1 adds A2 long after everybody's `QueueRef` and `PushHandle` were sealed. Each
/// device, also one that only applied the Commit, seals its own once more for A2. B1 ends right
/// after it applied the Commit, before it has a session with A2.
#[tokio::test]
async fn a_device_added_later_learns_queue_and_handle_from_everyone() {
    let ra = week_record(A, &[A1, A2, A3]);
    let (mut a, b1, net, conv) =
        accounts_with(&[A1, A3], ra.clone(), week_record(B, &[B1])).await;
    let (a1, a3) = (a.remove(0), a.remove(0));
    let (_server, _proxy) = (queue_server(&net), proxy(&net));
    for f in [&a1, &a3, &b1] {
        configure(f, QUEUE_URL);
    }
    android(&b1, "token-b1").await;
    android(&a3, "token-a3").await;
    let (a3_id, b1_id) = (installation(&a3).await, installation(&b1).await);
    settle!(
        [&a1, &a3, &b1],
        peer_handle(&b1, conv, a3_id).await.flatten().is_some()
            && peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && peer_queue(&b1, conv, &a3).await.flatten().is_some()
            && peer_queue(&a1, conv, &b1).await.flatten().is_some()
            && peer_handle(&a1, conv, b1_id).await.flatten().is_some()
    );

    // What `f` sealed itself. Its log keeps what its other devices have not fetched.
    let sealed = async |f: &Fixture| {
        let id = installation(f).await;
        let log = f.account.storage_test_fixture().mailbox_state().await.unwrap().entries;
        log.iter().filter(|row| row.sender_install == id).count()
    };
    quiet(&[&a1, &a3, &b1]).await;
    let a3_before = sealed(&a3).await;
    let a2 = device(A, A2, &ra, &net).await;
    a2.account.intro_test_hold(true).await.unwrap();
    configure(&a2, QUEUE_URL);
    befriend(&a2, &b1).await;
    conversation(&a2, &b1).await;
    link(&a1, &a2).await;
    a2.account.mailbox_sync_now().await.unwrap();
    settle!(
        [&a1, &a2, &a3, &b1],
        agreed(&a1, &a2, conv).await
            && agreed(&a1, &a3, conv).await
            && agreed(&a1, &b1, conv).await
    );
    // A1's session with A2 is older than the Commit.
    settle!(
        [&a1, &a2, &a3, &b1],
        peer_queue(&a2, conv, &a1).await.flatten().is_some()
            && queue_ref_deliveries_to(&a1, &a2).await == 0
    );
    // A3 has no session with A2 yet. A2 gets the queue only: nobody pushes to an own device with
    // the handle of a conversation.
    let a2_id = installation(&a2).await;
    let waiting = push_state(&a3).await.deliveries;
    let waiting = waiting.iter().filter(|d| d.recipient == a2_id).map(|d| d.kind);
    assert_eq!(waiting.collect::<Vec<_>>(), [2]);
    // And nothing new for B1, which has all of it.
    assert_eq!(sealed(&a3).await, a3_before + 1);
    let queue = active(&b1).await.remove(0).queue_id;
    let handle = own_tag_handle(&b1, conv).await;
    let b1 = start_as(B, stop(b1), net.clone()).await;
    for f in [&a1, &a3] {
        f.account.mls_test_close_session(b1_id).await.unwrap();
    }
    configure(&b1, QUEUE_URL);

    link(&a1, &b1).await;
    link(&a2, &b1).await;
    link(&a2, &a3).await;
    a2.account.connect_account(b1.peer).await.unwrap();
    a2.account.mailbox_sync_now().await.unwrap();
    settle!(
        [&a1, &a2, &a3, &b1],
        peer_queue(&a2, conv, &a1).await.flatten().is_some()
            && peer_queue(&a2, conv, &a3).await.flatten().is_some()
            && peer_queue(&a2, conv, &b1).await.flatten().is_some_and(|q| q.1 == queue)
            && peer_handle(&a2, conv, b1_id).await == Some(handle.clone())
    );
    settle!(
        [&a1, &a2, &a3, &b1],
        queue_ref_deliveries_to(&a1, &a2).await == 0
            && queue_ref_deliveries_to(&a3, &a2).await == 0
            && queue_ref_deliveries_to(&b1, &a2).await == 0
    );

    // A2 gets a new leaf: what was sealed for the old one does not open there. B1's session with
    // A2 is older than this Commit, and nothing else makes B1 look at what it has to send.
    quiet(&[&a1, &a2, &a3, &b1]).await;
    let store = async |f: &Fixture| f.account.storage_test_fixture().messages().await.unwrap();
    let key_package = store(&a2).await.mls_key_package().await.unwrap();
    let again = store(&a1).await;
    let again = again.mls_commit(conv, b1.peer, vec![key_package], vec![a2_id], NOW * 1000).await;
    let epoch = again.unwrap().expect("an own Commit");
    settle!(
        [&a1, &a2, &a3, &b1],
        state(&b1, conv).await.group_epoch == Some(epoch)
            && agreed(&a2, &b1, conv).await
            && queue_ref_deliveries_to(&b1, &a2).await == 0
            && queue_ref_deliveries_to(&a3, &a2).await == 0
    );

    // A Commit that adds nobody: A1 seals nothing, not even for its own log.
    let _off = (stop(a2), stop(a3));
    for f in [&a1, &b1] {
        for gone in [a2_id, a3_id] {
            f.account.mls_test_close_session(gone).await.unwrap();
        }
    }
    let before = sealed(&a1).await;
    let update = store(&b1).await.mls_update(conv, a1.peer, NOW * 1000).await;
    let epoch = update.unwrap().expect("an own Commit");
    settle!(
        [&a1, &b1],
        state(&a1, conv).await.group_epoch == Some(epoch)
    );
    assert_eq!(sealed(&a1).await, before);
}

/// The job converges: run again (the mode set again, and after a restart) it adds no queue,
/// no `CREATE` or `DELETE` and no frame.
#[tokio::test]
async fn reconcile_twice_adds_nothing() {
    let (a1, b1, net, conv, server) = announced().await;
    let before = tables(&a1).await;
    let calls = changes(&server, &a1).len();
    a1.account.set_queue_mode(QueueMode::Auto).await.unwrap();
    quiet(&[&a1, &b1]).await;
    assert_eq!(tables(&a1).await, before);
    assert_eq!(changes(&server, &a1).len(), calls);
    assert_eq!(queue_ref_deliveries(&a1).await, 0);

    let dir = stop(a1);
    let a1 = on(dir, &net, &[&b1]).await;
    configure(&a1, QUEUE_URL);
    quiet(&[&a1, &b1]).await;
    assert_eq!(tables(&a1).await.own, before.own);
    assert!(changes(&server, &a1).is_empty());
    assert_eq!(queue_ref_deliveries(&a1).await, 0);
    let _ = conv;
}

/// Review Focus 2: the device dies after the server stored its `CREATE` and before it heard
/// back. Started again it sends the same queue id (its keys were stored first), and ends with
/// one queue, confirmed and announced.
#[tokio::test]
async fn crash_mid_create_converges_to_one_queue() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let server = queue_server(&net);
    server.hold(true);
    configure(&a1, QUEUE_URL);
    settle!([&a1], !server.sent(&a1, CommandName::Create).is_empty());
    let first = server.sent(&a1, CommandName::Create)[0].queues.clone();
    assert_eq!(first.len(), 1);
    let id = first[0];
    // The call is counted before the server has taken it.
    settle!([&a1], server.queues().contains(&id));
    // Stored first.
    let stored = active(&a1).await;
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].queue_id, id);
    assert!(!stored[0].server_confirmed);

    let dir = stop(a1);
    server.hold(false);
    let a1 = on(dir, &net, &[&b1]).await;
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    settle!(
        [&a1, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().map(|q| q.1) == Some(id)
    );
    let mine = active(&a1).await;
    assert_eq!(mine.len(), 1);
    assert_eq!(mine[0].queue_id, id);
    assert!(mine[0].server_confirmed);
    assert_eq!(tables(&a1).await.own.len(), 1);
    // Every `CREATE` A1 ever sent (before and after the restart) named that one queue.
    let b1_clock = Some(Arc::as_ptr(&b1.clock) as usize);
    let named: Vec<QueueId> = server
        .calls()
        .into_iter()
        .filter(|c| c.command == CommandName::Create && c.from.is_some() && c.from != b1_clock)
        .flat_map(|c| c.queues)
        .collect();
    assert!(named.len() >= 2);
    assert!(named.iter().all(|q| *q == id));
}

/// Review Focus 1: the verdict goes "has a mailbox" and back within 48 hours. The released
/// queue stays `Retiring` with what a peer put in it meanwhile (fetched until it is deleted,
/// Task 9), and a new queue is made; queues are made only when the verdict changed.
#[tokio::test]
async fn release_then_recreate_keeps_entries() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    for f in [&a1, &a2, &b1] {
        configure(f, QUEUE_URL);
    }
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && queue_ref_deliveries(&a1).await == 0
    );
    let first = active(&a1).await.remove(0);
    qualified_mailbox(&a1, &a2, &[&b1]).await;
    settle!([&a1, &a2, &b1], active(&a1).await.is_empty());
    // A peer that had not taken the withdrawal yet puts a ciphertext in the released queue.
    assert_eq!(
        server
            .send_as(first.queue_id, &first.sender_secret, b"sent while released")
            .await,
        ItemResult::Ok
    );

    a2.account.set_mailbox(false).await.unwrap();
    settle!([&a1, &a2, &b1], {
        let now = active(&a1).await;
        verdict(&a1).await == Verdict::NoMailbox
            && now.len() == 1
            && now[0].server_confirmed
            && peer_queue(&b1, conv, &a1).await.flatten().map(|q| q.1) == Some(now[0].queue_id)
    });
    let second = active(&a1).await.remove(0);
    assert_ne!(second.queue_id, first.queue_id);
    let retired = retiring(&a1).await;
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0].queue_id, first.queue_id);
    // Still held there, or taken by A1's fetch of its `Retiring` queue (Task 9).
    let held = server
        .entries(first.queue_id, &first.recipient_secret)
        .await;
    let fetched = server.fetches(&a1).iter().any(|c| {
        c.queues
            .iter()
            .zip(&c.got)
            .any(|(q, got)| *q == first.queue_id && matches!(got, Got::Entries(e) if !e.is_empty()))
    });
    assert!(held == Some(1) || (held == Some(0) && fetched));
    assert!(server.sent(&a1, CommandName::Delete).is_empty());
    let created: Vec<QueueId> = server
        .sent(&a1, CommandName::Create)
        .into_iter()
        .flat_map(|c| c.queues)
        .collect();
    assert_eq!(created, [first.queue_id, second.queue_id]);
}

/// Global Constraints: the mode "never" sends the queue server nothing: no queue made, and one
/// made before is withdrawn and, 48 hours later, dropped here without a `DELETE`.
#[tokio::test]
async fn never_mode_sends_nothing() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let server = queue_server(&net);
    a1.account.set_queue_mode(QueueMode::Never).await.unwrap();
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    // A1 runs its polls meanwhile: it takes B1's queue.
    settle!(
        [&a1, &b1],
        peer_queue(&a1, conv, &b1).await.flatten().is_some()
    );
    quiet(&[&a1, &b1]).await;
    assert!(server.calls_from(&a1).is_empty());
    assert!(tables(&a1).await.own.is_empty());
    assert!(!a1.account.queue_state().await.unwrap().using_queue);

    a1.account.set_queue_mode(QueueMode::Auto).await.unwrap();
    settle!(
        [&a1, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && queue_ref_deliveries(&a1).await == 0
    );
    // From the switch on, no `CREATE` or `DELETE` of any kind.
    let made = changes(&server, &a1).len();
    a1.account.set_queue_mode(QueueMode::Never).await.unwrap();
    settle!(
        [&a1, &b1],
        peer_queue(&b1, conv, &a1).await == Some(None) && active(&a1).await.is_empty()
    );
    // A fetch begun before "never" may still be on its way; none starts after.
    quiet(&[&a1]).await;
    let calls = server.calls_from(&a1).len();
    let delete_at = retiring(&a1).await[0].delete_at_ms.unwrap();
    a1.clock.set_unix_seconds(delete_at / 1_000 + 1);
    settle!([&a1], tables(&a1).await.own.is_empty());
    quiet(&[&a1]).await;
    assert_eq!(server.calls_from(&a1).len(), calls);
    assert_eq!(changes(&server, &a1).len(), made);
}

/// Review Focus 5: a peer announces a queue on another server. The device takes the frame
/// (acknowledged, nothing left to send it) and keeps nothing of it. (That nothing it sends
/// reaches that server is Task 10's to show, once it sends.)
#[tokio::test]
async fn foreign_queue_url_is_ignored() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let server = queue_server(&net);
    configure(&a1, "https://other.test");
    configure(&b1, QUEUE_URL);
    settle!([&a1, &b1], {
        let mine = active(&a1).await;
        mine.len() == 1 && mine[0].server_confirmed && queue_ref_deliveries(&a1).await == 0
    });
    // B1's own queue went the other way, on B1's server: A1 does not keep it either.
    settle!(
        [&a1, &b1],
        active(&b1)
            .await
            .first()
            .is_some_and(|q| q.server_confirmed)
            && queue_ref_deliveries(&b1).await == 0
    );
    assert_eq!(peer_queue(&b1, conv, &a1).await, None);
    assert_eq!(peer_queue(&a1, conv, &b1).await, None);
    let _ = server;
}

/// Spec 5.3: in the mode "always" the device keeps a queue even while its account has a
/// qualified mailbox (spec 2's exception): it creates one and announces it.
#[tokio::test]
async fn always_mode_makes_a_queue_beside_a_qualified_mailbox() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let server = queue_server(&net);
    a1.account.set_queue_mode(QueueMode::Always).await.unwrap();
    qualified_mailbox(&a1, &a2, &[&b1]).await;
    for f in [&a1, &a2, &b1] {
        configure(f, QUEUE_URL);
    }
    settle!(
        [&a1, &a2, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && queue_ref_deliveries(&a1).await == 0
    );
    let a2_id = installation(&a2).await;
    assert_eq!(
        verdict(&a1).await,
        Verdict::HasMailbox {
            installation: a2_id
        }
    );
    let mine = active(&a1).await;
    assert_eq!(mine.len(), 1);
    assert!(mine[0].server_confirmed);
    assert_eq!(
        peer_queue(&b1, conv, &a1).await.flatten().map(|q| q.1),
        Some(mine[0].queue_id)
    );
    assert_eq!(server.sent(&a1, CommandName::Create).len(), 1);
    assert!(a1.account.queue_state().await.unwrap().using_queue);
    // Spec 4: with a mailbox there is no home card, though this device uses a queue.
    settle!([&a1], connection(&a1).is_some_and(|s| s.using_queue && s.has_mailbox));
}

/// Review M1: the server refuses every `CREATE` item (`limited`) for good. The device asks
/// again at the hourly check, not at each step of the back-off, so a lasting refusal costs the
/// server's limit (500 items an hour) one item an hour for each queue.
#[tokio::test]
async fn refused_create_waits_for_the_hourly_check() {
    let (mut a, _b1, net, _conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let none = queue_server::Limits {
        create_per_hour: 0,
        create_burst: 0,
        ..Default::default()
    };
    let server = queue_server_with(&net, none);
    configure(&a1, QUEUE_URL);
    settle!([&a1], !server.sent(&a1, CommandName::Create).is_empty());
    // 50 minutes of scheduler time: the M4 back-off (1 s doubling to 5 min) would have asked
    // about 15 times by then.
    for _ in 0..100 {
        a1.clock.advance_monotonic_ms(30_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(server.sent(&a1, CommandName::Create).len(), 1);
    let mine = active(&a1).await;
    assert_eq!(mine.len(), 1);
    assert!(!mine[0].server_confirmed);
    for _ in 0..30 {
        a1.clock.advance_monotonic_ms(30_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settle!([&a1], server.sent(&a1, CommandName::Create).len() == 2);
    // The same queue, asked for again.
    let named: Vec<QueueId> = server
        .sent(&a1, CommandName::Create)
        .into_iter()
        .flat_map(|c| c.queues)
        .collect();
    assert_eq!(named, [mine[0].queue_id, mine[0].queue_id]);
}

/// Task 11 review Minor 1: the site answers every request 404 (`/q/*` not routed to a queue
/// server yet). The device asks again at the hourly check, not at each step of the back-off.
#[tokio::test]
async fn site_without_a_queue_server_is_asked_once_an_hour() {
    let (mut a, _b1, net, _conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let server = queue_server(&net);
    server.refuse(404);
    configure(&a1, QUEUE_URL);
    settle!([&a1], !server.sent(&a1, CommandName::Create).is_empty());
    // 50 minutes of scheduler time: the M4 back-off (1 s doubling to 5 min) would have asked
    // about 15 times by then.
    for _ in 0..100 {
        a1.clock.advance_monotonic_ms(30_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(server.calls_from(&a1).len(), 1);
    for _ in 0..30 {
        a1.clock.advance_monotonic_ms(30_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settle!([&a1], server.sent(&a1, CommandName::Create).len() == 2);
    // Once the site serves the queue, the next hourly check creates it.
    server.refuse(0);
    for _ in 0..130 {
        a1.clock.advance_monotonic_ms(30_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    settle!([&a1], active(&a1).await.first().is_some_and(|q| q.server_confirmed));
    assert_eq!(server.sent(&a1, CommandName::Create).len(), 3);
}

/// Review I1: a `QueueRef` that reaches the device right after `queue_configure`, before the
/// actor's next poll took the address (a frame pulled at start, or one in the same tick), is
/// kept, not acknowledged and lost until the peer rotates.
#[tokio::test]
async fn queue_ref_right_after_configure_is_kept() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let _server = queue_server(&net);
    let b1_id = installation(&b1).await;
    let body = chat_core::storage_fixture::QueueRefBody {
        server_url: QUEUE_URL.into(),
        queue_id: [7; 32],
        sender_secret: [8; 32].into(),
    };
    let ct = a1
        .account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_seal_queue_ref(conv, Some(body), NOW * 1_000)
        .await
        .unwrap();
    configure(&b1, QUEUE_URL);
    let frame = MlsFrame::App {
        conversation: conv,
        ciphertext: ct,
    };
    let reply = a1.account.mls_test_exchange(b1_id, frame).await.unwrap();
    assert!(acked(&reply));
    assert_eq!(
        peer_queue(&b1, conv, &a1).await,
        Some(Some((QUEUE_URL.to_owned(), [7; 32], [8; 32])))
    );
}

/// Ruling R10 for queues: a newer `QueueRef` replaces the stored one, a late older frame
/// (the device log, a hand-over) never brings back a replaced queue, and a withdrawal's
/// tombstone stays against an older frame too.
#[tokio::test]
async fn newer_queue_ref_frame_wins_and_tombstone_stays() {
    let (a1, b1, _net, conv, _server) = announced().await;
    let a1_id = installation(&a1).await;
    let first = active(&a1).await.remove(0);
    a1.clock
        .set_unix_seconds((first.created_at_ms + ROTATE_MS) / 1_000 + 1);
    settle!([&a1, &b1], {
        let now = active(&a1).await;
        now.len() == 1
            && now[0].queue_id != first.queue_id
            && peer_queue(&b1, conv, &a1).await.flatten().map(|q| q.1) == Some(now[0].queue_id)
    });
    let second = active(&a1).await.remove(0);
    let a_messages = a1.account.storage_test_fixture().messages().await.unwrap();
    let b_messages = b1.account.storage_test_fixture().messages().await.unwrap();
    let late = |queue: &QueueOwnRow| chat_core::storage_fixture::QueueRefBody {
        server_url: QUEUE_URL.into(),
        queue_id: queue.queue_id,
        sender_secret: queue.sender_secret.into(),
    };
    // The first queue's frame again, late: the second stays.
    let ct = a_messages
        .mls_seal_queue_ref(conv, Some(late(&first)), first.created_at_ms)
        .await
        .unwrap();
    b_messages
        .mls_open_app_queue(a1.peer, a1_id, conv, ct, NOW * 1_000, QUEUE_URL)
        .await
        .unwrap();
    let row = peer_row(&b1, conv, a1_id).await.unwrap();
    assert_eq!(row.queue.map(|q| q.1), Some(second.queue_id));
    assert_eq!(row.sent_at_ms, second.created_at_ms);

    a1.account.set_queue_mode(QueueMode::Never).await.unwrap();
    settle!([&a1, &b1], peer_queue(&b1, conv, &a1).await == Some(None));
    let tombstone = peer_row(&b1, conv, a1_id).await.unwrap();
    assert!(tombstone.sent_at_ms > second.created_at_ms);
    // The second queue's frame again, late: the withdrawal stays.
    let ct = a_messages
        .mls_seal_queue_ref(conv, Some(late(&second)), second.created_at_ms)
        .await
        .unwrap();
    b_messages
        .mls_open_app_queue(a1.peer, a1_id, conv, ct, NOW * 1_000, QUEUE_URL)
        .await
        .unwrap();
    assert_eq!(peer_row(&b1, conv, a1_id).await.unwrap(), tombstone);
}

/// Plan "성능": a device turning on makes every conversation's queue with one `CREATE`
/// request (up to `MAX_ITEMS` items; 100 conversations is `create_batches_100_conversations_in_
/// one_request` in `manager/queue/reconcile.rs`).
#[tokio::test]
async fn create_batches_every_conversation_in_one_request() {
    const C: u8 = 3;
    const D: u8 = 4;
    const C1: u8 = 16;
    const D1: u8 = 17;
    let ra = week_record(A, &[A1]);
    let others = [(B, B1), (C, C1), (D, D1)];
    let mut records = vec![(A, ra.clone())];
    records.extend(
        others
            .iter()
            .map(|(acct, seed)| (*acct, week_record(*acct, &[*seed]))),
    );
    let net = backend(&records);
    let a1 = device(A, A1, &ra, &net).await;
    let mut peers = Vec::new();
    for (acct, seed) in others {
        let x = device(acct, seed, &week_record(acct, &[seed]), &net).await;
        link(&a1, &x).await;
        befriend(&a1, &x).await;
        befriend(&x, &a1).await;
        a1.account.connect_account(x.peer).await.unwrap();
        let conv = conversation(&a1, &x).await;
        conversation(&x, &a1).await;
        grouped(&a1, &x, conv).await;
        configure(&x, QUEUE_URL);
        peers.push((x, conv));
    }
    let server = queue_server(&net);
    configure(&a1, QUEUE_URL);
    let mut all = vec![&a1];
    all.extend(peers.iter().map(|(x, _)| x));
    settle!(all.iter().copied(), {
        let mut ok = queue_ref_deliveries(&a1).await == 0;
        for (x, conv) in &peers {
            ok = ok && peer_queue(x, *conv, &a1).await.flatten().is_some();
        }
        ok
    });
    let creates = server.sent(&a1, CommandName::Create);
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0].queues.len(), 3);
    assert_eq!(active(&a1).await.len(), 3);
}

/// The push handle path is unchanged beside the queue: with push and the queue both on, the
/// peer keeps this device's handle and its queue, and both frames (kind 1 and kind 2) leave
/// the delivery table once taken.
#[tokio::test]
async fn push_handle_delivery_unchanged() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1]).await;
    let a1 = a.remove(0);
    let a1_id = installation(&a1).await;
    let proxy = proxy(&net);
    let _server = queue_server(&net);
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    android(&a1, "token-a1").await;
    settle!(
        [&a1, &b1],
        peer_handle(&b1, conv, a1_id).await.flatten().is_some()
            && peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && push_state(&a1).await.deliveries.is_empty()
    );
    assert_eq!(
        peer_handle(&b1, conv, a1_id).await.flatten(),
        own_tag_handle(&a1, conv).await
    );
    assert_eq!(proxy.handle_requests().len(), 1);
    assert!(push_state(&a1).await.tags[0].announced);
}

/// Kind 2 frames join the mailbox hand-off (M6 spec 7) as kind 1 frames do: A1's `QueueRef`,
/// queued while B1 is off, reaches B1 through A2 while A1 is off too (when B1 most needs it),
/// and A1's row goes once A1 is back.
#[tokio::test]
async fn queue_ref_rides_the_mailbox_handoff() {
    let (mut a, b1, net, conv) = queue_accounts(&[A1, A2]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let (a1_id, a2_id) = (installation(&a1).await, installation(&a2).await);
    let _server = queue_server(&net);
    a2.account.set_mailbox(true).await.unwrap();
    settle!(
        [&a1, &a2],
        mailbox(&a1)
            .await
            .device_rows
            .iter()
            .any(|(i, m)| *i == a2_id && *m)
    );
    let b_dir = stop(b1);
    configure(&a1, QUEUE_URL);
    settle!(
        [&a1, &a2],
        queue_ref_deliveries(&a1).await == 1
            && active(&a1)
                .await
                .first()
                .is_some_and(|q| q.server_confirmed)
    );
    let queue = active(&a1).await.remove(0);
    assert!(a1.account.mailbox_background().await.unwrap() >= 1);
    settle!([&a1, &a2], !mailbox(&a2).await.handoff_rows.is_empty());
    let a1_dir = stop(a1);

    let b1 = start_as(B, b_dir, net.clone()).await;
    configure(&b1, QUEUE_URL);
    link(&b1, &a2).await;
    settle!(
        [&a2, &b1],
        peer_row(&b1, conv, a1_id)
            .await
            .and_then(|r| r.queue)
            .map(|q| q.1)
            == Some(queue.queue_id)
    );
    let a1 = on(a1_dir, &net, &[&a2]).await;
    configure(&a1, QUEUE_URL);
    settle!([&a1, &a2, &b1], queue_ref_deliveries(&a1).await == 0);
}

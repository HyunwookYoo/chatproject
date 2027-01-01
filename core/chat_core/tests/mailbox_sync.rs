#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Own-device sync through the actors (M6, spec 6.1–6.2, 11): a device that was off gets, from
//! another device of its account, what that device received and sent meanwhile, in order and
//! once, with one notification per sync.
include!("support/mailbox_network.rs");

/// Spec 11 (actor path): A = [A1 phone, A2 PC], B = [B1]. A1 is off while B1 sends five texts,
/// which A2 takes. A1 comes back and gets them from A2: in order, once each, and one
/// notification for the conversation.
#[tokio::test]
async fn phone_gets_what_mailbox_kept_in_order_once() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    let mut keys = Vec::new();
    for n in 1..=5 {
        keys.push(delivered(&b1, &a2, &[], n).await);
    }
    let a1 = on(dir, &net, &[&a2, &b1]).await;
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 5 && caught_up(&a1, &a2).await
    );
    quiet(&[&a1, &a2, &b1]).await;
    let got: Vec<MessageKey> = texts_from(&a1, conv, b1.peer)
        .await
        .iter()
        .map(|m| m.key)
        .collect();
    assert_eq!(got, shown(&b1, conv).await, "B1's order, each once");
    let bodies: Vec<String> = texts_from(&a1, conv, b1.peer)
        .await
        .into_iter()
        .map(|m| m.body)
        .collect();
    assert_eq!(
        bodies,
        (1..=5).map(|n| format!("text {n}")).collect::<Vec<_>>()
    );
    assert_eq!(notify_count(&a1), 1, "one notification");
    assert_eq!(
        notify_events(&a1),
        vec![NotifyItem {
            conversation: conv,
            peer: Some(b1.peer),
            new_messages: 5,
            unread: 5,
            title: "remote".into(),
            preview: Some("text 5 외 4개".into()),
            silenced: false,
        }]
    );
}

/// A = [A1, A2, A3]: A2 and A3 both log the same ciphertext (one got it from B1, the other
/// pulled it). A1 pulls from both and stores it once.
#[tokio::test]
async fn two_mailboxes_same_ciphertext_store_once() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let a3 = a.pop().unwrap();
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    let key = delivered(&b1, &a2, &[&a3], 1).await;
    // The device that did not get it from B1 pulls it (after the other's `Notify`).
    settle!([&a2, &a3, &b1], {
        let (x, y) = (mailbox(&a2).await, mailbox(&a3).await);
        x.entries.iter().any(|e| e.msg_id == Some(key.id))
            && y.entries.iter().any(|e| e.msg_id == Some(key.id))
    });
    let a1 = on(dir, &net, &[&a2, &a3, &b1]).await;
    settle!(
        [&a1, &a2, &a3, &b1],
        !texts_from(&a1, conv, b1.peer).await.is_empty()
            && caught_up(&a1, &a2).await
            && caught_up(&a1, &a3).await
    );
    quiet(&[&a1, &a2, &a3, &b1]).await;
    let got = texts_from(&a1, conv, b1.peer).await;
    assert_eq!(got.len(), 1, "one row");
    assert_eq!(got[0].key, key);
    let new: u32 = notify_events(&a1).iter().map(|i| i.new_messages).sum();
    assert_eq!(new, 1, "notified once");
}

/// While A1 is off, B adds a device (a Commit) between B1's texts. A1 opens the texts of the
/// old epoch, applies the Commit, then opens those of the new one: nothing it could not open.
#[tokio::test]
async fn entries_are_processed_in_seq_order_across_a_commit() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    let mut keys = vec![
        delivered(&b1, &a2, &[], 1).await,
        delivered(&b1, &a2, &[], 2).await,
    ];
    let before = state(&a2, conv).await.group_epoch.unwrap();
    let epoch = b1
        .account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_commit(
            conv,
            a2.peer,
            vec![mls_detached_key_package(b1.peer, [B2; 32])],
            vec![],
            NOW * 1000,
        )
        .await
        .unwrap()
        .expect("an own Commit");
    assert_eq!(epoch, before + 1);
    settle!(
        [&a2, &b1],
        state(&a2, conv).await.group_epoch == Some(epoch)
    );
    // A1 gets the Commit only from A2's log.
    b1.account.mls_test_hold_delivery(true).await.unwrap();
    keys.push(delivered(&b1, &a2, &[], 3).await);
    keys.push(delivered(&b1, &a2, &[], 4).await);
    let a1 = on(dir, &net, &[&a2, &b1]).await;
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 4 && caught_up(&a1, &a2).await
    );
    assert_eq!(state(&a1, conv).await.group_epoch, Some(epoch));
    let got: Vec<MessageKey> = texts_from(&a1, conv, b1.peer)
        .await
        .iter()
        .map(|m| m.key)
        .collect();
    assert_eq!(got, keys);
    // Every page was processed whole (an entry it could not open would hold the cursor).
    let new: u32 = notify_events(&a1).iter().map(|i| i.new_messages).sum();
    assert_eq!(new, 4);
}

/// Review Focus 2: A1 dies right after storing the third entry of a page. Restarted, it pulls
/// the page again: every text once, and one notification in all.
#[tokio::test]
async fn restart_mid_page_resumes_without_duplicates_or_second_notification() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    for n in 1..=5 {
        delivered(&b1, &a2, &[], n).await;
    }
    let a1 = start(dir, net.clone()).await;
    a1.account.mailbox_test_halt_after(3).await.unwrap();
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 3
    );
    quiet(&[&a1, &a2, &b1]).await;
    assert_eq!(
        texts_from(&a1, conv, b1.peer).await.len(),
        3,
        "stopped there"
    );
    let first_run = notify_count(&a1);
    assert_eq!(first_run, 0, "a pull that did not end notifies nothing");
    let a1 = on(stop(a1), &net, &[&a2, &b1]).await;
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 5 && caught_up(&a1, &a2).await
    );
    quiet(&[&a1, &a2, &b1]).await;
    let got: Vec<MessageKey> = texts_from(&a1, conv, b1.peer)
        .await
        .iter()
        .map(|m| m.key)
        .collect();
    assert_eq!(got, shown(&b1, conv).await, "each once, in order");
    assert_eq!(first_run + notify_count(&a1), 1, "one notification in all");
    let new: u32 = notify_events(&a1).iter().map(|i| i.new_messages).sum();
    assert_eq!(new, 5, "the texts the run that died stored too (Ruling 35)");
}

/// A = [A1, A2], B = [B1]. While A1 is off, A2 logs B1's texts 1–3, then entries nothing is
/// taken from, then texts 4–5: A1's pull from A2 takes two pages, texts 1–3 on the first. A1
/// comes back, stores the first page (its cursor moves past it) and dies before the pull ends.
/// Returns A1's data directory, A2, B1 and the five texts.
async fn died_after_first_of_two_pages() -> (
    tempfile::TempDir,
    Fixture,
    Fixture,
    Arc<Backend>,
    ConversationId,
    Vec<MessageKey>,
) {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    let mut keys = Vec::new();
    for n in 1..=3 {
        keys.push(delivered(&b1, &a2, &[], n).await);
    }
    let b1_id = installation(&b1).await;
    let store = a2.account.storage_test_fixture();
    for n in 0..64u8 {
        store
            .mailbox_record_as(conv, b1.peer, b1_id, vec![0xff, n], NOW * 1000)
            .await
            .unwrap()
            .expect("recorded");
    }
    for n in 4..=5 {
        keys.push(delivered(&b1, &a2, &[], n).await);
    }
    let a1 = start(dir, net.clone()).await;
    a1.account.mailbox_test_halt_after_pages(1).await.unwrap();
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 3
    );
    quiet(&[&a1, &a2, &b1]).await;
    let got: Vec<MessageKey> = texts_from(&a1, conv, b1.peer)
        .await
        .iter()
        .map(|m| m.key)
        .collect();
    assert_eq!(got, keys[..3], "the first page");
    assert_eq!(notify_count(&a1), 0, "it died before the pull ended");
    (stop(a1), a2, b1, net, conv, keys)
}

/// Final review I4 (Ruling 35): A1 died after the first of two pages. Restarted, the user reads
/// text 1 before the sync resumes; the pull that resumes takes the second page. Then one
/// notification covers what both pages brought, except text 1: nothing is lost, nothing twice.
#[tokio::test]
async fn sync_killed_after_a_page_notifies_its_texts_after_restart() {
    let (dir, a2, b1, net, conv, keys) = died_after_first_of_two_pages().await;
    let a1 = start(dir, net.clone()).await;
    a1.account.mailbox_test_hold(true).await.unwrap();
    a1.account
        .messages()
        .mark_read(conv, vec![keys[0]])
        .await
        .unwrap();
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2, &b1], own_session(&a1, &a2).await);
    a1.account.mailbox_test_hold(false).await.unwrap();
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 5 && caught_up(&a1, &a2).await
    );
    quiet(&[&a1, &a2, &b1]).await;
    // The read first updated what is shown, without alerting (Ruling R21); one notification
    // alerts after.
    assert_eq!(notify_count(&a1), 2);
    let item = NotifyItem {
        conversation: conv,
        peer: Some(b1.peer),
        new_messages: 4,
        unread: 4,
        title: "remote".into(),
        preview: Some("text 5 외 3개".into()),
        silenced: false,
    };
    assert_eq!(
        notify_events(&a1),
        vec![
            NotifyItem {
                new_messages: 0,
                unread: 2,
                preview: Some("text 3 외 1개".into()),
                ..item.clone()
            },
            item
        ]
    );
}

/// Final review I4 (Ruling 35): A1 died after the first of two pages, and comes back where A2
/// cannot be reached. It is still notified, once, of the texts it stored before it died.
#[tokio::test]
async fn sync_killed_after_a_page_notifies_after_restart_without_its_holder() {
    let (dir, a2, b1, net, conv, keys) = died_after_first_of_two_pages().await;
    drop(stop(a2));
    let a1 = start(dir, net.clone()).await;
    for _ in 0..3 {
        quiet(&[&a1, &b1]).await;
    }
    assert_eq!(notify_count(&a1), 1, "one notification");
    assert_eq!(
        notify_events(&a1),
        vec![NotifyItem {
            conversation: conv,
            peer: Some(b1.peer),
            new_messages: 3,
            unread: 3,
            title: "remote".into(),
            preview: Some("text 3 외 2개".into()),
            silenced: false,
        }]
    );
    assert_eq!(texts_from(&a1, conv, b1.peer).await.len(), 3);
    assert!(message(&a1, keys[3]).await.is_none());
}

/// Final review I1: A1 comes back and its first exchange with A2 fails (as a timeout would),
/// then A2 is busy for a while and answers `Busy`. Nothing else happens (no new message, no
/// foreground, no new session), and A1 still gets what A2 kept: a failed pull is tried again.
#[tokio::test]
async fn failed_or_busy_pull_is_retried_without_a_new_trigger() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    for n in 1..=3 {
        delivered(&b1, &a2, &[], n).await;
    }
    a2.account.mailbox_test_hold(true).await.unwrap();
    let a1 = start(dir, net.clone()).await;
    a1.account.mailbox_test_fail_pulls(1).await.unwrap();
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    quiet(&[&a1, &a2, &b1]).await;
    assert!(
        texts_from(&a1, conv, b1.peer).await.is_empty(),
        "A2 was busy"
    );
    // The e2e m6 fact of why: the failed request first, then A2's `Busy`.
    let trace = a1.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!(trace.pull_failure, Some("busy"), "{trace:?}");
    a2.account.mailbox_test_hold(false).await.unwrap();
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 3 && caught_up(&a1, &a2).await
    );
}

/// Nightly m6/m7/m8 `first_text`: A1 comes back, its first pull from A2 fails (as a timeout
/// would), and their session closes before the back-off is over. Nothing else happens (no new
/// message, no foreground, no dial from A2), and A1 still gets what A2 kept: it dials A2 again.
/// Before, a device due for a pull that had no session was dropped and never dialed.
#[tokio::test]
async fn failed_pull_without_a_session_dials_again_without_a_new_trigger() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    for n in 1..=2 {
        delivered(&b1, &a2, &[], n).await;
    }
    let a1 = start(dir, net.clone()).await;
    a1.account.mailbox_test_fail_pulls(1).await.unwrap();
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    // No clock moves until the session is gone, so the failed pull's back-off is not over.
    tokio::time::timeout(Duration::from_secs(10), async {
        while a1.account.mailbox_test_sync_trace().await.unwrap().pulls_failed == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    a1.account
        .mls_test_close_session(installation(&a2).await)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while own_session(&a1, &a2).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 2 && caught_up(&a1, &a2).await
    );
}

/// Nightly m6/m7/m8 `first_text`: A1 comes back and the dial of A2 that `mailbox_sync_now`
/// starts fails (A2 is not reachable yet, as when both devices' dials time out). Then A2 is
/// reachable, nothing else happens (no new message, no foreground, no dial from A2), and A1
/// still gets what A2 kept: it dials A2 again. Before, nothing dialed it again.
#[tokio::test]
async fn failed_sync_dial_dials_again_without_a_new_trigger() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    for n in 1..=2 {
        delivered(&b1, &a2, &[], n).await;
    }
    let a1 = start(dir, net.clone()).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    assert_eq!(
        a1.account.mailbox_test_sync_dials().await.unwrap(),
        vec![installation(&a2).await]
    );
    tokio::time::timeout(Duration::from_secs(30), async {
        while a1
            .account
            .mailbox_test_sync_trace()
            .await
            .unwrap()
            .dials_failed
            == 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    link(&a1, &a2).await;
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 2 && caught_up(&a1, &a2).await
    );
}

/// A1's network is off (the app in the background) while A2 waits for a pull retry, longer
/// than the 30 s back-off cap, and A1 dials nothing meanwhile. Then the app comes to the
/// foreground as `mailbox_foreground` does: the network starts, and `mailbox_sync_now` runs
/// before it is up. A1 dials A2 as soon as the network is up, with no clock moving. Before,
/// each redial failed `NetworkNotStarted` and doubled the back-off, the foreground dial failed
/// the same way, and A2 was dialed only when the 30 s back-off ended.
#[tokio::test]
async fn own_device_is_dialed_once_the_network_is_up() {
    let (mut a, _b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    a1.account.mailbox_test_fail_pulls(1).await.unwrap();
    a1.account.mailbox_sync_now().await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while a1.account.mailbox_test_sync_trace().await.unwrap().pulls_failed == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let network = a1.slot.network().unwrap();
    network.execute(NetworkOp::Stop).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while own_session(&a1, &a2).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for _ in 0..8 {
        a1.clock.advance_monotonic_ms(30_000);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let off = a1.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!(off.dials_failed, 0, "{off:?}");
    let bind = network.hold_next_bind_for_test();
    network.execute(NetworkOp::Start).await.unwrap();
    a1.account.mailbox_sync_now().await.unwrap();
    bind.notify_one();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !own_session(&a1, &a2).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("A2 dialed once the network is up");
}

/// `mailbox_sync_now` does not dial an own device that a dial is already on its way to: the
/// later dial would replace the session the first one makes. Before, A1 dialed A2 twice.
#[tokio::test]
async fn sync_now_does_not_dial_beside_a_dial_on_its_way() {
    let (mut a, _b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let a2_id = installation(&a2).await;
    a1.account.mls_test_close_session(a2_id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while own_session(&a1, &a2).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let was = a1.account.mailbox_test_sync_trace().await.unwrap();
    a1.account.mls_test_hold_dials(true).await.unwrap();
    assert!(a1.account.mls_test_dial(a1.peer, a2_id).await.unwrap());
    a1.account.mailbox_sync_now().await.unwrap();
    a1.account.mls_test_hold_dials(false).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !own_session(&a1, &a2).await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let now = a1.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!(
        now.dials_ok + now.dials_failed,
        was.dials_ok + was.dials_failed + 1,
        "{now:?}"
    );
}

/// User decision 2026-11-16 (f): A2 answers A1's first pull `Refused` (as right after a join,
/// before it serves the new device). Over the same session, with nothing else happening, A1
/// pulls again after a back-off and gets what A2 kept; before, sync over that session ended for
/// good.
#[tokio::test]
async fn refused_pull_is_tried_again_over_the_same_session() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    for n in 1..=2 {
        delivered(&b1, &a2, &[], n).await;
    }
    a2.account.mailbox_test_refuse_pulls(1).await.unwrap();
    let a1 = start(dir, net.clone()).await;
    link(&a1, &a2).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!(
        [&a1, &a2],
        a1.account.mailbox_test_sync_trace().await.unwrap().pulls_stopped == 1
    );
    assert!(texts_from(&a1, conv, b1.peer).await.is_empty(), "the first pull was refused");
    let stopped = a1.account.mailbox_test_sync_trace().await.unwrap();
    let sessions_at_stop = (stopped.dials_ok, stopped.accepts_ok);
    settle!(
        [&a1, &a2],
        texts_from(&a1, conv, b1.peer).await.len() == 2 && caught_up(&a1, &a2).await
    );
    let trace = a1.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!(trace.pulls_stopped, 1, "{trace:?}");
    // The same session all along: no new dial or accept brought the texts.
    assert_eq!((trace.dials_ok, trace.accepts_ok), sessions_at_stop, "{trace:?}");
}

/// The dial back-off elapses while the session is stopped after Refused. Losing
/// that session must still lead to another dial without a new foreground sync.
#[tokio::test]
async fn a_session_lost_during_a_refused_pull_wait_is_dialed_again() {
    let (a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (x, y) = (&a[0], &a[1]);
    quiet(&[x, y, &b1]).await;
    // Only X can restore the session. Have its next dial meet a refusal.
    let id = installation(y).await;
    y.account.mls_test_hold_dials(true).await.unwrap();
    y.account.mailbox_test_refuse_pulls(1).await.unwrap();
    x.account.mls_test_close_session(id).await.unwrap();
    x.account.mailbox_sync_now().await.unwrap();
    settle!([y], x.account.mailbox_test_sync_trace().await.unwrap().pulls_stopped == 1);
    // Past the dial's 1 s back-off, inside the refusal's 5 s wait.
    x.clock.advance_monotonic_ms(2_000);
    quiet(&[y]).await;
    let before = x.account.mailbox_test_sync_trace().await.unwrap();
    x.account.mls_test_close_session(id).await.unwrap();
    settle!([x, y], {
        let now = x.account.mailbox_test_sync_trace().await.unwrap();
        now.dials_ok > before.dials_ok && now.pulls_done > before.pulls_done
    });
}

/// The reply has arrived, but the session disappears before the pull processes it.
async fn lose_session_with_pending_page(refuse: bool, restart: bool) {
    let (a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (x, y) = (&a[0], &a[1]);
    quiet(&[x, y, &b1]).await;
    y.account.mls_test_hold_dials(true).await.unwrap();
    if refuse {
        y.account.mailbox_test_refuse_pulls(1).await.unwrap();
    }
    let before = x.account.mailbox_test_sync_trace().await.unwrap();
    let waiting = x.account.mailbox_test_pause_page().await.unwrap();
    x.account.mailbox_sync_now().await.unwrap();
    let release = tokio::time::timeout(Duration::from_secs(10), waiting).await.unwrap().unwrap();
    x.account.mls_test_close_session(installation(y).await).await.unwrap();
    quiet(&[x, y]).await;
    assert_eq!(x.account.mailbox_test_sync_trace().await.unwrap().dials_ok, before.dials_ok);
    if restart {
        x.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
        online(x).await;
        drop(release);
        quiet(&[x, y]).await;
        let after = x.account.mailbox_test_sync_trace().await.unwrap();
        assert_eq!(after.pulls_done, before.pulls_done + 1);
        assert_eq!((after.dials_ok, after.dials_failed), (before.dials_ok, before.dials_failed));
        return;
    }
    drop(release);
    settle!([x, y], {
        let now = x.account.mailbox_test_sync_trace().await.unwrap();
        now.dials_ok > before.dials_ok && now.pulls_done > before.pulls_done + u64::from(!refuse)
    });
    let now = x.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!(now.pulls_stopped, before.pulls_stopped + u64::from(refuse));
}

#[tokio::test]
async fn lost_session_with_pending_page_is_dialed_again() {
    lose_session_with_pending_page(false, false).await;
}

#[tokio::test]
async fn lost_session_with_pending_page_refusal_is_dialed_again() {
    lose_session_with_pending_page(true, false).await;
}

#[tokio::test]
async fn restarting_while_a_pending_page_waits_cancels_the_redial() {
    lose_session_with_pending_page(false, true).await;
}

/// Spec 11 (both ways): A2 is off while A1 and B1 talk. A2 comes back and has the six texts in
/// their order; those A1 sent are A2's own sent messages.
#[tokio::test]
async fn pc_gets_what_phone_exchanged_while_pc_was_off() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let dir = stop(a.pop().unwrap());
    let a1 = a.pop().unwrap();
    for n in 1..=3 {
        delivered(&a1, &b1, &[], 2 * n).await;
        delivered(&b1, &a1, &[], 2 * n + 1).await;
    }
    let a2 = on(dir, &net, &[&a1, &b1]).await;
    settle!(
        [&a1, &a2, &b1],
        page(&a2, conv).await.len() == 6 && caught_up(&a2, &a1).await
    );
    assert_eq!(shown(&a2, conv).await, shown(&a1, conv).await, "same order");
    for m in page(&a2, conv).await {
        assert_eq!(m.outgoing, m.key.sender == a1.peer, "{:?}", m.key);
    }
}

/// Spec 11 (third device): A = [A1, A2, A3]. While A2 and A3 are off, A1 and B1 talk. A2 comes
/// back and pulls from A1; A1 goes off; A3 comes back and, from A2 alone, has everything.
#[tokio::test]
async fn third_device_gets_conversation_from_any_device() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let dir3 = stop(a.pop().unwrap());
    let dir2 = stop(a.pop().unwrap());
    let a1 = a.pop().unwrap();
    for n in 1..=2 {
        delivered(&a1, &b1, &[], 2 * n).await;
        delivered(&b1, &a1, &[], 2 * n + 1).await;
    }
    let a2 = on(dir2, &net, &[&a1, &b1]).await;
    settle!(
        [&a1, &a2, &b1],
        page(&a2, conv).await.len() == 4 && caught_up(&a2, &a1).await
    );
    let expected = shown(&a1, conv).await;
    drop(stop(a1));
    let a3 = on(dir3, &net, &[&a2, &b1]).await;
    settle!(
        [&a2, &a3, &b1],
        page(&a3, conv).await.len() == 4 && caught_up(&a3, &a2).await
    );
    assert_eq!(shown(&a3, conv).await, expected);
}

/// Another account's device asking for the log is refused, and nothing is read or written.
#[tokio::test]
async fn foreign_account_sync_request_is_refused() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a2_id = installation(&a2).await;
    let before = mailbox(&a2).await;
    for frame in [
        MailboxFrame::SyncReq { since_seq: 0 },
        MailboxFrame::Notify { head_seq: 1 },
    ] {
        let reply = b1
            .account
            .mailbox_test_exchange(a2_id, frame)
            .await
            .unwrap();
        assert!(reply == MailboxReply::Refused);
    }
    let after = mailbox(&a2).await;
    assert_eq!(after.cursors, before.cursors);
    assert_eq!(after.pulls, before.pulls);
    let b1_id = installation(&b1).await;
    assert!(!after.cursors.iter().any(|(i, _)| *i == b1_id));
}

/// A logged entry this device cannot open is never answered to its sender: B1 sends nothing
/// again and A1 sends B1 nothing. It goes to the plaintext hand-over instead, where the holder
/// has no record of it (it names no message): it is skipped and counted, and the cursor passes.
#[tokio::test]
async fn mailbox_entry_failure_sends_no_decrypt_failed_to_sender() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let dir = stop(a.pop().unwrap());
    let key = delivered(&b1, &a2, &[], 1).await;
    // A2's log gets B1's ciphertext with one byte changed after it: nothing can open it.
    let mut broken = app_ciphertexts(&b1).await.pop().unwrap();
    let last = broken.len() - 1;
    broken[last] ^= 0x55;
    let b1_id = installation(&b1).await;
    let body = MlsFrame::App {
        conversation: conv,
        ciphertext: broken,
    }
    .inner()
    .to_vec();
    let seq = a2
        .account
        .storage_test_fixture()
        .mailbox_record_as(conv, b1.peer, b1_id, body, NOW * 1000)
        .await
        .unwrap()
        .unwrap();
    let sent_before = b1.account.mls_test_sent_frames().await.unwrap();
    let a1 = on(dir, &net, &[&a2, &b1]).await;
    settle!(
        [&a1, &a2, &b1],
        texts_from(&a1, conv, b1.peer).await.len() == 1 && caught_up(&a1, &a2).await
    );
    quiet(&[&a1, &a2, &b1]).await;
    assert_eq!(texts_from(&a1, conv, b1.peer).await[0].key, key);
    assert_eq!(
        b1.account.mls_test_sent_frames().await.unwrap(),
        sent_before
    );
    assert_eq!(delivery(&b1, key).await, DeliveryState::Delivered);
    assert!(
        a1.account
            .mls_test_sent_frames_to(b1_id)
            .await
            .unwrap()
            .is_empty()
    );
    let a2_id = installation(&a2).await;
    let since = mailbox(&a1)
        .await
        .pulls
        .iter()
        .find(|(i, _)| *i == a2_id)
        .map_or(0, |(_, since)| *since);
    assert!(since > seq, "the unopened entry is passed");
    assert_eq!(a1.account.mailbox_test_counters().await.unwrap().missing, 1);
}

/// Final fix D (e2e m7 diagnostic run 43707727053): A1 renews the account record (same
/// generation and devices at a higher seq; the app does so after 23 h), and A2 finds that
/// renewal by its own lookup. A2 takes it, as it does when the renewal comes with A1's
/// authentication, stays Active, and accepts A1's sessions again. Before, A2 held it as a list
/// conflict and refused every own device with `AccountRestricted`.
#[tokio::test]
async fn own_device_renewal_found_by_lookup_keeps_the_account_active() {
    use chat_core::account::{AccountPhase, PublicationState};
    let (mut a, _b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    // A device renews its record on its own once 23 hours have passed. A2 stays a minute short
    // of that, so the only renewal is A1's; both at once would each renew.
    a2.clock.advance_seconds(23 * 3600 - 60);
    let published = net.publishes.lock().unwrap().len();
    a1.clock.advance_seconds(23 * 3600 + 60);
    a1.account.refresh_record(a1.peer).await.unwrap();
    assert_eq!(net.publishes.lock().unwrap().len(), published + 1, "A1 renewed");
    // A1 observes its own renewal; A2 finds the same one.
    a1.account.refresh_record(a1.peer).await.unwrap();
    a2.account.refresh_record(a2.peer).await.unwrap();
    let (v1, v2) = (a1.view().await, a2.view().await);
    assert_eq!(v2.phase, AccountPhase::Active);
    assert_eq!(v2.publication.state, PublicationState::Observed);
    assert!(v2.publication.conflict.is_none());
    assert_eq!(v2.publication.accepted_hash, v1.publication.accepted_hash);
    assert_eq!(v2.publication.accepted, v1.publication.accepted);

    // The sessions bound to the old record end; the next ones between A1 and A2 are made and
    // accepted, whichever side dials.
    let (was1, was2) = (
        a1.account.mailbox_test_sync_trace().await.unwrap(),
        a2.account.mailbox_test_sync_trace().await.unwrap(),
    );
    let before = attempts(&a1).await + attempts(&a2).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2], {
        let now = attempts(&a1).await + attempts(&a2).await;
        if now == before {
            let _ = a1.account.mailbox_sync_now().await;
        }
        now > before && own_session(&a1, &a2).await
    });
    let (t1, t2) = (
        a1.account.mailbox_test_sync_trace().await.unwrap(),
        a2.account.mailbox_test_sync_trace().await.unwrap(),
    );
    assert_eq!((t1.dials_failed, t1.accepts_failed), (was1.dials_failed, was1.accepts_failed), "{t1:?}");
    assert_eq!((t2.dials_failed, t2.accepts_failed), (was2.dials_failed, was2.accepts_failed), "{t2:?}");
    assert_eq!(a2.view().await.phase, AccountPhase::Active);

    // A newer record with other devices is still a list change for the user to confirm.
    let issued = NOW + 23 * 3600 + 120;
    publish(&net, A, &packet(A, &[A2, A3], A, issued, issued + 600, issued * 1_000_000));
    let changed = a2.account.refresh_record(a2.peer).await.unwrap_err();
    assert_eq!(changed.code, ErrorCode::RecordConflict);
}

/// A lookup of my record that gets no answer, then one that finds the record this device
/// accepted: the network holds it, so nothing is put and the record is observed again. Before,
/// the unanswered lookup left the record blocked and the next lookup renewed it at a new seq,
/// on every device of the account that had the same bad moment.
#[tokio::test]
async fn an_unanswered_lookup_does_not_renew_the_record() {
    use chat_core::account::{AccountPhase, PublicationState};
    let (mut a, _b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let _a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let accepted = a1.view().await.publication.accepted_hash;
    let published = net.publishes.lock().unwrap().len();
    net.offline.store(true, Ordering::SeqCst);
    let unanswered = a1.account.refresh_record(a1.peer).await.unwrap_err();
    assert_eq!(unanswered.code, ErrorCode::RecordUnavailable);
    net.offline.store(false, Ordering::SeqCst);
    a1.account.refresh_record(a1.peer).await.unwrap();
    assert_eq!(net.publishes.lock().unwrap().len(), published, "nothing was put");
    let view = a1.view().await;
    assert_eq!(view.phase, AccountPhase::Active);
    assert_eq!(view.publication.state, PublicationState::Observed);
    assert_eq!(view.publication.accepted_hash, accepted);
}

/// A lookup of my record that completes with nothing, while the record this device accepted is
/// current and not due for renewal: the accepted packet is put again, byte for byte, as the
/// hourly keep-alive puts it, and the record stays observed at its seq. On the real network a
/// first lookup came back empty for a record the DHT held in 8 of 31 tries; each such lookup
/// used to renew the record at a new seq, which ends every session bound to the old one. A put
/// the network refuses ends as an unanswered attempt, with no conflict held, and the next
/// lookup is the first fast delay away. A record due for renewal still renews.
#[tokio::test]
async fn a_lookup_that_finds_nothing_puts_the_accepted_record_again() {
    use chat_core::account::{AccountPhase, PublicationState, PublishStep, clock::Clock};
    let (mut a, _b1, net, _conv) =
        accounts_with(&[A1, A2], renewal_age_record(&[A1, A2]), record(B, &[B1], 0)).await;
    let _a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let before = a1.view().await.publication;
    let held = || net.packets.lock().unwrap()[&peer_of(A)].as_bytes().clone();
    let accepted = net.packets.lock().unwrap().remove(&peer_of(A)).unwrap().as_bytes().clone();
    a1.account.refresh_record(a1.peer).await.unwrap();
    assert_eq!(held(), accepted, "the accepted packet, again");
    let view = a1.view().await;
    assert_eq!(view.phase, AccountPhase::Active);
    assert_eq!(view.publication.state, PublicationState::Observed);
    assert_eq!(view.publication.accepted_hash, before.accepted_hash);
    assert_eq!(view.publication.allocated_seq, before.allocated_seq);
    assert_eq!(view.publication.pending_count, 0);

    net.packets.lock().unwrap().remove(&peer_of(A));
    *net.publish_error.lock().unwrap() = Some(ErrorCode::RecordConflict);
    let refused = a1.account.refresh_record(a1.peer).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::RecordUnavailable);
    let view = a1.view().await;
    assert_ne!(view.phase, AccountPhase::Conflict);
    assert!(view.publication.conflict.is_none());
    assert_eq!(view.publication.allocated_seq, before.allocated_seq);
    let progress = view.publication.progress.expect("a lookup is ahead");
    assert_eq!(progress.step, PublishStep::NoAnswer);
    assert_eq!(progress.next_at, a1.clock.unix_seconds() + 3);
    *net.publish_error.lock().unwrap() = None;
    a1.account.refresh_record(a1.peer).await.unwrap();
    assert_eq!(held(), accepted);
    assert_eq!(a1.view().await.phase, AccountPhase::Active);

    a1.clock.advance_seconds(120);
    net.packets.lock().unwrap().remove(&peer_of(A));
    a1.account.refresh_record(a1.peer).await.unwrap();
    let view = a1.view().await;
    assert_eq!(view.publication.state, PublicationState::Pending, "renewed");
    assert!(view.publication.allocated_seq > before.allocated_seq);
    assert_ne!(held(), accepted);
}

/// Both devices renew the record at once (it reached the renewal age on both before either saw
/// the other's put): two packets of the same generation and devices at two seqs. Each device then
/// finds the other's renewal while its own is still unobserved. Neither holds it as a list
/// conflict: both stay Active and end on one record, whichever renewal a lookup returns.
/// Before, the device that found the other's renewal went to Conflict until the user confirmed
/// a device list that had not changed.
#[tokio::test]
async fn two_devices_renewing_at_once_end_on_one_record() {
    use chat_core::account::{AccountPhase, PublicationState};
    for found_is_newer in [true, false] {
        let (mut a, _b1, net, _conv) =
            accounts_with(&[A1, A2], renewal_age_record(&[A1, A2]), record(B, &[B1], 0)).await;
        let a2 = a.pop().unwrap();
        let a1 = a.pop().unwrap();
        let old = a1.view().await.publication.accepted_hash;
        // Past the renewal age on both, a second later on A2, so its renewal is another packet
        // at a higher seq.
        a1.clock.advance_seconds(120);
        a2.clock.advance_seconds(121);
        a1.account.refresh_record(a1.peer).await.unwrap();
        let first = net.packets.lock().unwrap().remove(&peer_of(A)).unwrap();
        a2.account.refresh_record(a2.peer).await.unwrap();
        for device in [&a1, &a2] {
            let view = device.view().await;
            assert_eq!(view.publication.state, PublicationState::Pending, "renewed, unobserved");
            assert_eq!(view.publication.accepted_hash, old);
        }
        // The lookup returns A2's renewal (the newer one) to A1, or A1's (the older) to A2.
        let finder = if found_is_newer {
            &a1
        } else {
            net.packets.lock().unwrap().insert(peer_of(A), first);
            &a2
        };
        finder
            .account
            .refresh_record(finder.peer)
            .await
            .unwrap_or_else(|e| panic!("found is newer {found_is_newer}: {e:?}"));
        let found = net.packets.lock().unwrap()[&peer_of(A)].clone();
        a1.account.refresh_record(a1.peer).await.unwrap();
        a2.account.refresh_record(a2.peer).await.unwrap();
        assert_eq!(net.packets.lock().unwrap()[&peer_of(A)], found, "no further renewal");
        let (v1, v2) = (a1.view().await, a2.view().await);
        for view in [&v1, &v2] {
            assert_eq!(view.phase, AccountPhase::Active, "found is newer {found_is_newer}");
            assert_eq!(view.publication.state, PublicationState::Observed);
            assert!(view.publication.conflict.is_none());
            assert_eq!(view.publication.pending_count, 0);
        }
        assert_ne!(v1.publication.accepted_hash, old);
        assert_eq!(v1.publication.accepted_hash, v2.publication.accepted_hash);
    }
}

/// Both devices renew at once and both puts land. A2's lookup returns A1's renewal (the lower
/// seq) while A2's own waits, so A2 takes A1's and drops its own, though its own put had already
/// landed. The next lookup returns A2's former renewal (the higher seq, the one the network
/// keeps), no longer pending: A2 takes it, and so does A1. Both end on one record, with no
/// conflict and no further renewal.
#[tokio::test]
async fn a_dropped_renewal_of_mine_found_later_is_taken() {
    use chat_core::account::{AccountPhase, PublicationState, record_hash};
    let (mut a, _b1, net, _conv) =
        accounts_with(&[A1, A2], renewal_age_record(&[A1, A2]), record(B, &[B1], 0)).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    a1.clock.advance_seconds(120);
    a2.clock.advance_seconds(121);
    a1.account.refresh_record(a1.peer).await.unwrap();
    let first = net.packets.lock().unwrap().remove(&peer_of(A)).unwrap();
    a2.account.refresh_record(a2.peer).await.unwrap();
    let second = net.packets.lock().unwrap()[&peer_of(A)].clone();
    assert_ne!(first, second);
    assert_eq!(a2.view().await.publication.state, PublicationState::Pending, "A2 renewed");

    net.packets.lock().unwrap().insert(peer_of(A), first.clone());
    a2.account.refresh_record(a2.peer).await.unwrap();
    let v2 = a2.view().await.publication;
    assert_eq!(v2.accepted_hash, Some(record_hash(&first)), "A2 took A1's renewal");
    assert_eq!(v2.pending_count, 0, "and dropped its own");

    net.packets.lock().unwrap().insert(peer_of(A), second.clone());
    a2.account.refresh_record(a2.peer).await.unwrap();
    a1.account.refresh_record(a1.peer).await.unwrap();
    for device in [&a1, &a2] {
        let view = device.view().await;
        assert_eq!(view.phase, AccountPhase::Active);
        assert_eq!(view.publication.state, PublicationState::Observed);
        assert!(view.publication.conflict.is_none());
        assert_eq!(view.publication.pending_count, 0);
        assert_eq!(view.publication.accepted_hash, Some(record_hash(&second)));
    }
    assert_eq!(net.packets.lock().unwrap()[&peer_of(A)], second, "no further renewal");
}

/// Ruling R30 (re-review of final fix D): A1 renews (its record reached the renewal age) and has
/// not observed its renewal yet, so it still holds the old record; A2 takes the renewal by lookup
/// while they have no session. When they authenticate next, A1 shows the old record: same
/// generation and devices, lower seq. A2 ignores it as stale and stays Active (before: a list
/// conflict, and every own device refused), and a session comes up, whichever side dials.
#[tokio::test]
async fn older_own_record_shown_at_auth_after_a_renewal_is_ignored() {
    use chat_core::account::{AccountPhase, PublicationState};
    for a2_dials in [false, true] {
        let (mut a, _b1, _net, _conv) =
            accounts_with(&[A1, A2], renewal_age_record(&[A1, A2]), record(B, &[B1], 0)).await;
        let a2 = a.pop().unwrap();
        let a1 = a.pop().unwrap();
        let old = a1.view().await.publication.accepted_hash;
        // Past the renewal age on A1 only.
        a1.clock.advance_seconds(120);
        a1.account.refresh_record(a1.peer).await.unwrap();
        let v1 = a1.view().await;
        assert_eq!(v1.publication.state, PublicationState::Pending, "A1 renewed, unobserved");
        assert_eq!(v1.publication.accepted_hash, old);
        // A1's network is off (m7 step 3), so A2 cannot hand it the renewal it finds.
        a1.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
        settle!([&a1, &a2], !own_session(&a2, &a1).await);
        a2.account.refresh_record(a2.peer).await.unwrap();
        let renewed = a2.view().await.publication.accepted_hash;
        assert_ne!(renewed, old, "A2 took the renewal");
        assert_eq!(a1.view().await.publication.accepted_hash, old, "A1 still holds the old one");
        online(&a1).await;
        link(&a1, &a2).await;
        let (was1, was2) = (
            a1.account.mailbox_test_sync_trace().await.unwrap(),
            a2.account.mailbox_test_sync_trace().await.unwrap(),
        );

        let started = tokio::time::Instant::now();
        let dialer = if a2_dials { &a2 } else { &a1 };
        settle!([&a1, &a2], {
            let _ = dialer.account.mailbox_sync_now().await;
            let view = a2.view().await;
            assert_eq!(view.phase, AccountPhase::Active, "A2 dials {a2_dials}");
            assert!(view.publication.conflict.is_none(), "A2 dials {a2_dials}");
            own_session(&a1, &a2).await && own_session(&a2, &a1).await
        });
        assert!(started.elapsed() < Duration::from_secs(20), "A2 dials {a2_dials}: {:?}", started.elapsed());
        let (v1, v2) = (a1.view().await, a2.view().await);
        assert_eq!(v2.publication.accepted_hash, renewed);
        assert_eq!(v1.publication.accepted_hash, renewed, "A1 took its renewal back");
        // What A2 has is no sign that the network has it. A1 looks for itself.
        a1.account.refresh_record(a1.peer).await.unwrap();
        assert_eq!(a1.view().await.phase, AccountPhase::Active);
        // E2E 43728038578: the first authentication between them already succeeds, whichever
        // side holds the newer record; nothing waits for a refused attempt's aftermath.
        let (t1, t2) = (
            a1.account.mailbox_test_sync_trace().await.unwrap(),
            a2.account.mailbox_test_sync_trace().await.unwrap(),
        );
        assert_eq!(
            (t1.dials_failed, t1.accepts_failed, t2.dials_failed, t2.accepts_failed),
            (was1.dials_failed, was1.accepts_failed, was2.dials_failed, was2.accepts_failed),
            "A2 dials {a2_dials}: {t1:?} {t2:?}"
        );
    }
}

/// Re-review I1 of R35: my two devices hold two different packets of my record with the same
/// seq (an IdentityKey holder signed twice: equivocation, M3 5.2 same-seq conflict). Neither
/// direction authenticates: the dialer's handshake is refused on the record check.
#[tokio::test]
async fn own_records_with_equal_seq_and_another_hash_never_authenticate() {
    for a2_dials in [false, true] {
        let (mut a, _b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
        let a2 = a.pop().unwrap();
        let a1 = a.pop().unwrap();
        for f in [&a1, &a2] {
            f.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
        }
        settle!([&a1, &a2], !own_session(&a1, &a2).await && !own_session(&a2, &a1).await);
        let seq = (NOW + 1) * 1_000_000;
        publish(&net, A, &packet(A, &[A1, A2], A, NOW + 1, NOW + 601, seq));
        a1.account.refresh_record(a1.peer).await.unwrap();
        publish(&net, A, &packet(A, &[A1, A2], A, NOW + 2, NOW + 602, seq));
        a2.account.refresh_record(a2.peer).await.unwrap();
        let (h1, h2) = (
            a1.view().await.publication.accepted_hash,
            a2.view().await.publication.accepted_hash,
        );
        assert_ne!(h1, h2, "each holds its own packet");
        for f in [&a1, &a2] {
            online(f).await;
        }
        link(&a1, &a2).await;
        let (dialer, acceptor) = if a2_dials { (&a2, &a1) } else { (&a1, &a2) };
        // Counted from here: the sessions of the setup are gone with the records' divergence.
        let (was_d, was_a) = (
            dialer.account.mailbox_test_sync_trace().await.unwrap(),
            acceptor.account.mailbox_test_sync_trace().await.unwrap(),
        );
        settle!([&a1, &a2], {
            let _ = dialer.account.mailbox_sync_now().await;
            dialer.account.mailbox_test_sync_trace().await.unwrap().dials_failed > was_d.dials_failed
        });
        quiet(&[&a1, &a2]).await;
        let (d, acc) = (
            dialer.account.mailbox_test_sync_trace().await.unwrap(),
            acceptor.account.mailbox_test_sync_trace().await.unwrap(),
        );
        assert_eq!(
            (d.dials_ok, d.accepts_ok, acc.dials_ok, acc.accepts_ok),
            (was_d.dials_ok, was_d.accepts_ok, was_a.dials_ok, was_a.accepts_ok),
            "A2 dials {a2_dials}: no authentication succeeded: {d:?} {acc:?}"
        );
        assert!(
            !own_session(&a1, &a2).await && !own_session(&a2, &a1).await,
            "A2 dials {a2_dials}: a session came up"
        );
        // Whichever side read the other's record first refused it on the record check and closed
        // (the other then fails unnamed, CI 43742955782), and a side that took the equal-seq
        // packet as evidence holds it as a conflict (M3 5.2), refusing what follows early.
        let held = acceptor.view().await.publication.conflict.is_some()
            || dialer.view().await.publication.conflict.is_some();
        assert!(
            d.dial_check == Some("record") || acc.accept_check == Some("record") || held,
            "A2 dials {a2_dials}: {d:?} {acc:?}"
        );
    }
}

/// Ruling R35 with fix B (5c4b306): A2 renewed the record and took its renewal; A1 renewed too,
/// and its renewal waits, ready to put (its put did not land). A1 dials A2, which shows its
/// renewal: A1 takes it as the dialer (`take_own_renewal`) and drops its own renewal, with no
/// conflict. A lookup cannot do it for A1 here: the network shows A1 only the old record.
#[tokio::test]
async fn a_waiting_renewal_yields_to_the_renewal_shown_when_dialing() {
    use chat_core::account::{AccountPhase, PublicationState, record_hash};
    let (mut a, _b1, net, _conv) =
        accounts_with(&[A1, A2], renewal_age_record(&[A1, A2]), record(B, &[B1], 0)).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let old = net.packets.lock().unwrap()[&peer_of(A)].clone();
    // A2 dials nobody, and A1 is off while A2 renews: nothing hands A1 the renewal but its dial.
    a2.account.mls_test_hold_dials(true).await.unwrap();
    a1.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
    settle!([&a1, &a2], !own_session(&a2, &a1).await);
    a2.clock.advance_seconds(121);
    a2.account.refresh_record(a2.peer).await.unwrap();
    a2.account.refresh_record(a2.peer).await.unwrap();
    let shown = net.packets.lock().unwrap().insert(peer_of(A), old).unwrap();
    let v2 = a2.view().await.publication;
    assert_eq!(v2.state, PublicationState::Observed);
    assert_eq!(v2.accepted_hash, Some(record_hash(&shown)), "A2 took its renewal");

    *net.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
    a1.clock.advance_seconds(120);
    a1.account.refresh_record(a1.peer).await.unwrap_err();
    let v1 = a1.view().await.publication;
    assert_eq!((v1.state, v1.pending_count), (PublicationState::Pending, 1), "A1's renewal waits");

    online(&a1).await;
    link(&a1, &a2).await;
    let was = a1.account.mailbox_test_sync_trace().await.unwrap();
    settle!([&a1, &a2], {
        let _ = a1.account.mailbox_sync_now().await;
        own_session(&a1, &a2).await
    });
    let view = a1.view().await;
    assert_eq!(view.publication.accepted_hash, Some(record_hash(&shown)), "A1 took it");
    assert_eq!(view.publication.pending_count, 0, "and dropped its own");
    assert_eq!(view.publication.state, PublicationState::Observed);
    assert!(view.publication.conflict.is_none());
    assert_eq!(view.phase, AccountPhase::Active);
    let t = a1.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!(t.accepts_ok, was.accepts_ok, "A1 dialed, it accepted nothing");
    assert!(t.dials_ok > was.dials_ok);
    *net.publish_error.lock().unwrap() = None;
}

/// The e2e facts of nightly m6/m7/m8 `first_text` and m4 `retransmit_delivered` deadlines: a
/// text's latest try is named, and a session with my other device that ends is counted with how
/// its reader ended and how it left the registry. Before, a session `restrict_grants` took out
/// was never counted (`own_closes` stayed 0).
#[tokio::test]
async fn ended_own_session_and_text_attempt_are_named() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    let key = delivered(&a1, &b1, &[], 1).await;
    let outbox = a1.account.message_test_outbox(key).await.unwrap();
    assert_eq!(outbox.attempt, Some("acked"));
    assert_eq!(
        b1.account.message_test_outbox(key).await.unwrap().attempt,
        None
    );

    let was = a1.account.mailbox_test_sync_trace().await.unwrap().own;
    let was_other = outbox.other;
    a2.slot
        .network()
        .unwrap()
        .execute(NetworkOp::Stop)
        .await
        .unwrap();
    settle!([&a1, &a2], {
        let own = a1.account.mailbox_test_sync_trace().await.unwrap().own;
        own.removed > was.removed && own.reader_ends > was.reader_ends
    });
    let own = a1.account.mailbox_test_sync_trace().await.unwrap().own;
    assert!(own.removal.is_some() && own.reader_end.is_some(), "{own:?}");
    // A1's session with B1 stays: the ended own session is not counted as another account's.
    let other = a1.account.message_test_outbox(key).await.unwrap().other;
    assert_eq!(
        (other.removed, other.reader_ends),
        (was_other.removed, was_other.reader_ends),
        "{other:?}"
    );
}

/// A's record listing `seeds`, a minute short of the renewal age (`RENEW_AFTER_SECONDS`, 23 h):
/// two minutes on, a refresh renews it, unexpired, and no hourly keep-alive is due yet.
fn renewal_age_record(seeds: &[u8]) -> SignedPacket {
    let issued = NOW - 23 * 3600 + 60;
    packet(A, seeds, A, issued, NOW + 600, issued * 1_000_000)
}

/// Own-device dials and accepts `f` made so far, failed or not.
async fn attempts(f: &Fixture) -> u64 {
    let t = f.account.mailbox_test_sync_trace().await.unwrap();
    t.dials_ok + t.dials_failed + t.accepts_ok + t.accepts_failed
}

/// A = [A1 phone, A2 PC], B = [B1]; both of A's devices have a session with B1 and none with
/// each other, and there is no group yet.
async fn strangers_to_each_other() -> (Fixture, Fixture, Fixture) {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    for x in [&a1, &a2] {
        link(x, &b1).await;
        befriend(x, &b1).await;
    }
    befriend(&b1, &a1).await;
    for x in [&a1, &a2] {
        x.account.connect_account(b1.peer).await.unwrap();
    }
    for (x, y) in [(&b1, &a1), (&a1, &b1), (&a2, &b1)] {
        conversation(x, y).await;
    }
    (a1, a2, b1)
}

/// The first text makes the group. The second device of the contact gets it from B1 itself: no
/// session between A's devices could bring it.
#[tokio::test]
async fn first_text_reaches_the_contacts_second_device_directly() {
    let (a1, a2, b1) = strangers_to_each_other().await;
    let key = send(&b1, &a1, 1, "first").await.key;
    // The clocks stand still until the text and its copy went out: A2 answered its first Welcome
    // `Busy`, and B1 sends it again a second later.
    tokio::time::timeout(Duration::from_secs(30), async {
        while app_ciphertexts(&b1).await.len() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    settle!([&a1, &a2, &b1], {
        message(&a1, key).await.is_some() && message(&a2, key).await.is_some()
    });
    let own = a2.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!((own.dials_ok, own.accepts_ok), (0, 0), "{own:?}");
}

/// A1, A2 and B1, whose texts reach A2 only over the link between A1 and A2.
async fn only_the_own_link() -> (Fixture, Fixture, Fixture, ConversationId) {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a2, a1) = (a.pop().unwrap(), a.pop().unwrap());
    let (id, peer) = (installation(&a2).await, installation(&b1).await);
    b1.account.mls_test_bar(id, true).await.unwrap();
    a2.account.mls_test_bar(peer, true).await.unwrap();
    b1.account.mls_test_close_session(id).await.unwrap();
    settle!([&a1, &a2, &b1], !own_session(&a2, &b1).await && !own_session(&b1, &a2).await);
    (a1, a2, b1, conv)
}

/// The link with `y` stays open, and no answer comes to `x` over it.
async fn mute(x: &Fixture, y: &Fixture) {
    x.account.mailbox_test_mute(installation(y).await).await.unwrap();
}

/// Nothing `from` asks reaches `to` over the link there is, and no answer comes back. The link stays open.
async fn silence(from: &Fixture, to: &Fixture) {
    from.account.mailbox_test_lose(installation(to).await, u32::MAX).await.unwrap();
    mute(to, from).await;
}

/// For `settle!`, no clock moves.
const STILL: [&Fixture; 0] = [];

/// The open connections with own devices.
async fn own_sessions(f: &Fixture) -> usize {
    f.account.mailbox_test_own_connections().await.unwrap()
}

/// Nightly m6 `first_text`: A2's link to A1 stays open and brings no answer. A2 closes it after
/// two pulls and dials again. The clocks run as fast as the real one here. Before, A2 had nothing
/// after 90 s.
#[tokio::test]
async fn an_own_link_without_answers_is_dialed_again() {
    let (a1, a2, b1, conv) = only_the_own_link().await;
    mute(&a2, &a1).await;
    let key = delivered(&b1, &a1, &[], 1).await;
    let start = tokio::time::Instant::now();
    while message(&a2, key).await.is_none() {
        assert!(start.elapsed() < Duration::from_secs(90), "no text after 90 s");
        for d in [&a1, &a2, &b1] {
            d.clock.advance_monotonic_ms(100);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("the text came after {} ms", start.elapsed().as_millis());
    assert!(start.elapsed() < Duration::from_secs(30), "{:?}", start.elapsed());
    assert_eq!(texts_from(&a2, conv, b1.peer).await.len(), 1);
}

/// The link goes silent when nothing is pulled over it. A2 never hears of the text that comes to A1 then,
/// so it is A1 that closes the link, after two notices without an answer. The clocks run as fast as the
/// real one here.
#[tokio::test]
async fn an_own_link_that_goes_silent_at_rest_is_dialed_again() {
    let (a1, a2, b1, conv) = only_the_own_link().await;
    let first = delivered(&b1, &a1, &[], 1).await;
    settle!([&a1, &a2, &b1], message(&a2, first).await.is_some());
    quiet(&[&a1, &a2, &b1]).await;
    silence(&a1, &a2).await;
    let key = delivered(&b1, &a1, &[], 2).await;
    let start = tokio::time::Instant::now();
    while message(&a2, key).await.is_none() {
        assert!(start.elapsed() < Duration::from_secs(30), "no text after 30 s");
        for d in [&a1, &a2, &b1] {
            d.clock.advance_monotonic_ms(100);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("the text came after {} ms", start.elapsed().as_millis());
    assert_eq!((closed(&a1).await, closed(&a2).await), (1, 0));
    assert_eq!(texts_from(&a2, conv, b1.peer).await.len(), 2);
}

/// A notice and a pull that are out together are lost together. That is one lost request and not two: a
/// link that is gone for a moment stays.
#[tokio::test]
async fn a_notice_and_a_pull_lost_together_keep_the_link() {
    let (a1, a2, b1, conv) = only_the_own_link().await;
    quiet(&[&a1, &a2, &b1]).await;
    let (was, failed) = (attempts(&a1).await, pulls_failed(&a1).await);
    a1.account.mailbox_test_lose(installation(&a2).await, 2).await.unwrap();
    let key = delivered(&b1, &a1, &[], 1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    // The clocks stand still, so nothing goes again before both have timed out.
    settle!(STILL, pulls_failed(&a1).await > failed);
    settle!([&a1, &a2, &b1], message(&a2, key).await.is_some());
    quiet(&[&a1, &a2, &b1]).await;
    assert_eq!((attempts(&a1).await, closed(&a1).await), (was, 0));
    assert_eq!(texts_from(&a2, conv, b1.peer).await.len(), 1);
}

/// A1 answers no pull for 10 minutes, on any connection. A2 closes the link 4 times, at about 0, 1, 3 and
/// 7 minutes, and not at each second pull.
#[tokio::test]
async fn a_device_that_stays_slow_is_seldom_dialed_again() {
    let (a1, a2, b1, conv) = only_the_own_link().await;
    let was = attempts(&a2).await;
    a2.account.mailbox_test_fail_pulls(1000).await.unwrap();
    let key = delivered(&b1, &a1, &[], 1).await;
    for _ in 0..600 {
        for d in [&a1, &a2, &b1] {
            d.clock.advance_monotonic_ms(1_000);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // A1 may dial at the same moment: then there are two connections for one that was closed.
    let made = (attempts(&a2).await - was, closed(&a2).await);
    println!("in 10 minutes: {} new connections, {} closed", made.0, made.1);
    assert!((3..=4).contains(&made.1) && made.0 <= 2 * made.1, "{made:?}");
    a2.account.mailbox_test_fail_pulls(0).await.unwrap();
    settle!([&a1, &a2, &b1], message(&a2, key).await.is_some());
    assert_eq!(texts_from(&a2, conv, b1.peer).await.len(), 1);
}

/// Pulls without an answer that are not in a row do not cost the session.
#[tokio::test]
async fn an_answer_between_two_lost_ones_keeps_the_link() {
    let (a1, a2, _b1, _conv) = only_the_own_link().await;
    let was = attempts(&a2).await;
    for _ in 0..4 {
        let done = pulled(&a2).await;
        a2.account.mailbox_test_fail_pulls(1).await.unwrap();
        a2.account.mailbox_sync_now().await.unwrap();
        settle!([&a1, &a2], pulled(&a2).await > done);
    }
    assert!(a2.account.mailbox_test_sync_trace().await.unwrap().pulls_failed >= 4);
    assert_eq!((attempts(&a2).await, closed(&a2).await), (was, 0));
}

/// The answer to a revocation is an answer like any other. The network then refuses the new record, so the
/// devices keep the link they have.
#[tokio::test]
async fn an_answer_to_a_revocation_between_two_lost_pulls_keeps_the_link() {
    let ra = record(A, &[A1, A2, A3], 0);
    let net = backend(&[(A, ra.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    link(&a1, &a2).await;
    a2.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2], own_session(&a2, &a1).await && pulled(&a2).await > 0);
    quiet(&[&a1, &a2]).await;
    *net.publish_error.lock().unwrap() = Some(ErrorCode::RecordUnavailable);
    // The clocks stand still, so nothing else is asked over the link.
    for lost in 1..=2 {
        let failed = pulls_failed(&a2).await;
        a2.account.mailbox_test_fail_pulls(1).await.unwrap();
        a2.account.mailbox_sync_now().await.unwrap();
        settle!(STILL, pulls_failed(&a2).await > failed);
        if lost == 1 {
            let third = derive_device(Secret32::from([A3; 32])).unwrap().installation_id();
            a2.account.revoke_device(third).await.unwrap_err();
            assert_eq!(a1.view().await.publication.tombstones.len(), 1, "A1 was asked");
            assert!(a2.view().await.publication.pending_notifications.is_empty(), "A1 answered");
        }
    }
    assert_eq!(closed(&a2).await, 0);
    assert!(own_session(&a2, &a1).await);
}

/// Both devices close the link at the same moment, and both dial. One session is left on each side, and it
/// works both ways.
#[tokio::test]
async fn both_devices_close_a_link_without_answers() {
    let (a1, a2, b1, conv) = only_the_own_link().await;
    mute(&a1, &a2).await;
    mute(&a2, &a1).await;
    // The second lost pull of each is held until the other has lost its second one too.
    for _ in 0..2 {
        let mut one = a1.account.mailbox_test_pause_page().await.unwrap();
        let mut two = a2.account.mailbox_test_pause_page().await.unwrap();
        a1.account.mailbox_sync_now().await.unwrap();
        a2.account.mailbox_sync_now().await.unwrap();
        let mut at = Vec::new();
        settle!([&a1, &a2], {
            at.extend(one.try_recv());
            at.extend(two.try_recv());
            at.len() == 2
        });
        drop(at);
    }
    let key = delivered(&b1, &a1, &[], 1).await;
    settle!([&a1, &a2, &b1], {
        message(&a2, key).await.is_some()
            && (own_sessions(&a1).await, own_sessions(&a2).await) == (1, 1)
    });
    quiet(&[&a1, &a2, &b1]).await;
    assert_eq!((own_sessions(&a1).await, own_sessions(&a2).await), (1, 1));
    let was = [pulled(&a1).await, pulled(&a2).await];
    a1.account.mailbox_sync_now().await.unwrap();
    a2.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2, &b1], pulled(&a1).await > was[0] && pulled(&a2).await > was[1]);
    assert_eq!(texts_from(&a2, conv, b1.peer).await.len(), 1);
    // In about half of the runs the close of one comes to the other before it closes too.
    assert!((1..=2).contains(&(closed(&a1).await + closed(&a2).await)));
}

async fn pulled(f: &Fixture) -> u64 {
    f.account.mailbox_test_sync_trace().await.unwrap().pulls_done
}

async fn pulls_failed(f: &Fixture) -> u64 {
    f.account.mailbox_test_sync_trace().await.unwrap().pulls_failed
}

/// The links that `f` closed because they gave no answer.
async fn closed(f: &Fixture) -> u64 {
    f.account.mailbox_test_sync_trace().await.unwrap().silent
}

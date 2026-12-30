#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! M9b: past conversations go from one device of an account to another one, between real cores.
include!("support/mailbox_network.rs");
include!("support/history.rs");
include!("support/push_proxy.rs");
include!("support/queue_server.rs");

use chat_core::HistorySummary;
use chat_core::account::{HistoryPoint, InstallationId};
use chat_core::storage_fixture::{
    HistoryAt, HistoryEnd, HistoryFrame, HistoryId, HistoryReply,
};
use tokio::sync::oneshot;

/// A's devices `seeds`, each with a session with every other one, and nobody else.
async fn own(seeds: &[u8]) -> (Vec<Fixture>, Arc<Backend>) {
    let (a, net) = apart(seeds).await;
    for x in &a {
        x.account.mailbox_sync_now().await.unwrap();
        settle!(a.iter(), {
            let mut ok = true;
            for y in &a {
                ok = ok && (std::ptr::eq(x, y) || own_session(x, y).await);
            }
            ok
        });
    }
    (a, net)
}
/// The same before any of them looked for another one.
async fn apart(seeds: &[u8]) -> (Vec<Fixture>, Arc<Backend>) {
    let ra = record(A, seeds, 0);
    let net = backend(&[(A, ra.clone())]);
    let mut a = Vec::new();
    for seed in seeds {
        a.push(device(A, *seed, &ra, &net).await);
    }
    for (i, x) in a.iter().enumerate() {
        for y in &a[i + 1..] {
            link(x, y).await;
        }
    }
    (a, net)
}
async fn two() -> (Fixture, Fixture, Arc<Backend>) {
    let (mut a, net) = own(&[A1, A2]).await;
    let a2 = a.pop().unwrap();
    (a.pop().unwrap(), a2, net)
}
type Held = oneshot::Receiver<oneshot::Sender<()>>;
async fn pause(f: &Fixture, point: HistoryPoint) -> Held {
    f.account.history_test_pause(point).await.unwrap()
}
/// Waits until the hand-over is held there. It goes on when the sender is dropped.
async fn reached(mut held: Held, devices: &[&Fixture]) -> oneshot::Sender<()> {
    let mut at = Vec::new();
    settle!(devices.iter().copied(), {
        at.extend(held.try_recv());
        !at.is_empty()
    });
    at.remove(0)
}
/// Gives and holds the taker once it has `pages` pages.
async fn give_pages(from: &Fixture, to: &Fixture, pages: usize) -> oneshot::Sender<()> {
    let mut held = pause(to, HistoryPoint::AfterStore).await;
    give(from, to).await;
    for _ in 1..pages {
        let at = reached(held, &[from, to]).await;
        held = pause(to, HistoryPoint::AfterStore).await;
        drop(at);
    }
    reached(held, &[from, to]).await
}
async fn cut(x: &Fixture, y: &Fixture) {
    let y = installation(y).await;
    x.account.mls_test_close_session(y).await.unwrap();
}
async fn number(f: &Fixture, sql: &str) -> i64 {
    let rows = f.account.storage_test_fixture().sql(sql).await.unwrap();
    match rows[0][0] {
        rusqlite::types::Value::Integer(n) => n,
        _ => panic!("no number"),
    }
}
async fn texts(f: &Fixture) -> i64 {
    number(f, "SELECT count(*) FROM message").await
}
/// How many texts are here in the middle of a hand-over.
async fn some_texts(f: &Fixture) -> i64 {
    let texts = texts(f).await;
    assert!(texts > 0);
    texts
}
fn ask(id: HistoryId, at: HistoryAt) -> MailboxFrame {
    MailboxFrame::History(HistoryFrame::Req { id, at, got: 0 })
}
const START: HistoryAt = HistoryAt::Heads { after: None };
/// The id of the hand-over that `f` gives.
async fn id_of(f: &Fixture) -> HistoryId {
    let op = chat_core::storage_fixture::HistoryDbOp::Rows;
    match f.account.storage_test_fixture().history_op(op).await {
        Ok(chat_core::storage_fixture::HistoryDbReply::Rows { gives, .. }) => gives[0].id,
        _ => panic!("no rows"),
    }
}

#[tokio::test]
async fn all_of_it_comes_over() {
    let (a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..23, 500).await;
    let summary = a1.account.history().summary().await.unwrap();
    let texts = 2 * (500 - 71);
    assert_eq!(summary, HistorySummary { direct: 2, groups: 0, texts });
    give(a1, a2).await;
    settle!([a1, a2, &b1], both(a1, a2, HistoryState::Done).await);
    all_is_there(a1, a2).await;
    same_history(a1, a2).await;
    for f in [a1, a2] {
        let last = changes(f).pop().unwrap();
        assert_eq!(last, f.account.history().views().await.unwrap());
        assert_eq!(last[0].total, texts);
        assert_eq!(notify_count(f), 0);
    }
}

#[tokio::test]
async fn a_broken_link_goes_on_where_it_was() {
    use HistoryPoint::{AfterHeads, AfterStore, BeforeStore};
    for point in [AfterHeads, BeforeStore, AfterStore] {
        for restart in [false, true] {
            let (a1, mut a2, net) = two().await;
            past(&a1, 21..23, 400).await;
            let heads = pause(&a2, AfterHeads).await;
            give(&a1, &a2).await;
            let mut at = reached(heads, &[&a1, &a2]).await;
            if point != AfterHeads {
                let held = pause(&a2, point).await;
                drop(at);
                at = reached(held, &[&a1, &a2]).await;
            }
            assert_eq!(texts(&a2).await > 0, point != AfterHeads);
            if restart {
                a2 = on(stop(a2), &net, &[&a1]).await;
            } else {
                cut(&a2, &a1).await;
            }
            drop(at);
            settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
            all_is_there(&a1, &a2).await;
            same_history(&a1, &a2).await;
        }
    }
}

/// The link stays open but brings no answer any more while the history goes over. The taker closes
/// it and dials again. The hand-over goes on where it was, and a text that came meanwhile is there once.
#[tokio::test]
async fn a_link_that_goes_silent_goes_on_over_a_new_one() {
    let (a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..23, 400).await;
    let at = give_pages(a1, a2, 2).await;
    let had = some_texts(a2).await;
    cut(a2, &b1).await;
    a2.account.mailbox_test_mute(installation(a1).await).await.unwrap();
    drop(at);
    delivered(&b1, a1, &[], 1).await;
    settle!([a1, a2, &b1], both(a1, a2, HistoryState::Done).await);
    settle!([a1, a2, &b1], texts_from(a2, conv, b1.peer).await.len() == 1);
    assert!(had < texts(a2).await);
    assert_eq!(a2.account.mailbox_test_sync_trace().await.unwrap().silent, 1);
    quiet(&[a1, a2, &b1]).await;
    assert_eq!(texts_from(a2, conv, b1.peer).await.len(), 1);
    same_history(a1, a2).await;
}

#[tokio::test]
async fn the_giver_restarts_and_goes_on() {
    let (a1, a2, net) = two().await;
    past(&a1, 21..23, 400).await;
    let at = give_pages(&a1, &a2, 2).await;
    let a1 = on(stop(a1), &net, &[&a2]).await;
    at_once(async || is(&a1, HistoryRole::Give, &a2, HistoryState::Waiting).await).await;
    drop(at);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    all_is_there(&a1, &a2).await;
    same_history(&a1, &a2).await;
}

/// The person gives while the other device is off, and this one is started anew before it comes.
#[tokio::test]
async fn an_offer_waits_for_the_other_device() {
    let (a1, a2, net) = two().await;
    past(&a1, 21..22, 20).await;
    let to = installation(&a2).await;
    let off = stop(a2);
    a1.account.history().give(to).await.unwrap();
    let a1 = on(stop(a1), &net, &[]).await;
    assert_eq!(
        a1.account.history().views().await.unwrap()[0].state,
        HistoryState::Waiting
    );
    let a2 = on(off, &net, &[&a1]).await;
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    same_history(&a1, &a2).await;
}

/// Without a hand-over nothing looks for the other device but the app that comes to the front.
#[tokio::test]
async fn a_hand_over_looks_for_the_other_device_while_the_app_is_in_front() {
    let (a, _net) = apart(&[A1, A2]).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..22, 20).await;
    a1.account.mailbox_background().await.unwrap();
    give(a1, a2).await;
    quiet(&[a1, a2]).await;
    let trace = a1.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!((trace.dials_ok, trace.dials_failed), (0, 0));

    let (a, _net) = apart(&[A1, A2]).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..22, 20).await;
    give(a1, a2).await;
    settle!([a1, a2], both(a1, a2, HistoryState::Done).await);
    same_history(a1, a2).await;
}

#[tokio::test]
async fn asking_first_gets_nothing() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..22, 20).await;
    let (from, to) = (installation(&a1).await, installation(&a2).await);
    let gone = MailboxReply::History(HistoryReply::Gone);
    let asked = async |id| {
        let reply = a2.account.mailbox_test_exchange(from, ask(id, START)).await;
        reply.unwrap()
    };
    assert!(asked(HistoryId([1; 16])).await == gone);
    quiet(&[&a1, &a2]).await;
    for f in [&a1, &a2] {
        assert!(changes(f).is_empty());
        assert!(f.account.history().views().await.unwrap().is_empty());
    }
    // Nor with the id of a hand-over that ended.
    give(&a1, &a2).await;
    let id = id_of(&a1).await;
    a1.account.history().stop(to).await.unwrap();
    assert!(asked(id).await == gone);
    give(&a1, &a2).await;
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    assert!(asked(id_of(&a1).await).await == gone);
}

/// Only another device of the account can be given to.
#[tokio::test]
async fn a_strange_device_is_not_given_to() {
    let (a1, _a2, _net) = two().await;
    for to in [InstallationId([9; 32]), installation(&a1).await] {
        assert!(a1.account.history().give(to).await.is_err());
    }
    assert!(a1.account.history().views().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_revoked_device_gets_no_more() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..23, 601).await;
    let at = give_pages(&a1, &a2, 2).await;
    let some = some_texts(&a2).await;
    let id = id_of(&a1).await;
    // The permission is there until the next tick, so only the device is refused.
    a1.account.message_test_hold_tick(true).await.unwrap();
    a1.account
        .revoke_device(installation(&a2).await)
        .await
        .unwrap();
    assert_eq!(number(&a1, "SELECT state FROM history_give").await, 1);
    let again = a1.account.history_test_again().await.unwrap();
    assert!(again == MailboxReply::Refused);
    a1.account.message_test_hold_tick(false).await.unwrap();
    drop(at);
    settle!([&a1, &a2], changes(&a1).last().unwrap().is_empty());
    let from = installation(&a1).await;
    let reply = a2.account.mailbox_test_exchange(from, ask(id, START)).await;
    assert!(reply.is_err() || reply.unwrap() == MailboxReply::Refused);
    quiet(&[&a1, &a2]).await;
    assert_eq!(texts(&a2).await, some);
    assert_eq!(changes(&a1).last(), Some(&vec![]));
}

#[tokio::test]
async fn another_account_gets_nothing() {
    let (a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..22, 20).await;
    let at = give_pages(a1, a2, 1).await;
    let id = id_of(a1).await;
    let (texts, conversations) = (1, 1);
    let end = HistoryEnd::Done;
    let (got, skipped) = (0, 0);
    for frame in [
        HistoryFrame::Offer { id: HistoryId([1; 16]), texts, conversations },
        HistoryFrame::Req { id, at: START, got },
        HistoryFrame::Done { id, end, got, skipped },
        HistoryFrame::Stop { id },
    ] {
        for to in [a1, a2] {
            let to = installation(to).await;
            let frame = MailboxFrame::History(frame.clone());
            let reply = b1.account.mailbox_test_exchange(to, frame).await.unwrap();
            assert!(reply == MailboxReply::Refused);
        }
    }
    assert_eq!(number(a2, "SELECT count(*) FROM history_take").await, 1);
    assert_eq!(number(&b1, "SELECT count(*) FROM history_take").await, 0);
    drop(at);
    settle!([a1, a2, &b1], both(a1, a2, HistoryState::Done).await);
}

#[tokio::test]
async fn stop_works_on_either_side() {
    for giver_stops in [true, false] {
        let (a1, a2, _net) = two().await;
        past(&a1, 21..23, 400).await;
        let at = give_pages(&a1, &a2, 2).await;
        let some = some_texts(&a2).await;
        let (stops, other) = if giver_stops { (&a1, &a2) } else { (&a2, &a1) };
        let other = installation(other).await;
        stops.account.history().stop(other).await.unwrap();
        // The device that takes has a question on its way.
        drop(at);
        settle!([&a1, &a2], both(&a1, &a2, HistoryState::Partial).await);
        quiet(&[&a1, &a2]).await;
        assert!(both(&a1, &a2, HistoryState::Partial).await);
        assert_eq!(texts(&a2).await, some);
        let view = handover(&a2, HistoryRole::Take, &a1).await.unwrap();
        assert_eq!((view.count, view.total), (some as u64, 2 * (400 - 57)));

        give(&a1, &a2).await;
        settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
        all_is_there(&a1, &a2).await;
        same_history(&a1, &a2).await;
    }
}

#[tokio::test]
async fn both_stop_at_once() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..22, 20).await;
    let at = give_pages(&a1, &a2, 1).await;
    let (one, two) = (installation(&a1).await, installation(&a2).await);
    let (give, take) = (a1.account.history(), a2.account.history());
    let (x, y) = tokio::join!(give.stop(two), take.stop(one));
    x.and(y).unwrap();
    drop(at);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Partial).await);
    settle!(
        [&a1, &a2],
        number(&a2, "SELECT told FROM history_take").await == 1
    );
}

#[tokio::test]
async fn stop_while_apart_is_told_later() {
    for giver_stops in [true, false] {
        let (mut a1, mut a2, net) = two().await;
        past(&a1, 21..23, 400).await;
        let at = give_pages(&a1, &a2, 2).await;
        let some = some_texts(&a2).await;
        let (one, two) = (installation(&a1).await, installation(&a2).await);
        if giver_stops {
            let off = stop(a2);
            a1.account.history().stop(two).await.unwrap();
            a2 = on(off, &net, &[&a1]).await;
        } else {
            let off = stop(a1);
            a2.account.history().stop(one).await.unwrap();
            a1 = on(off, &net, &[&a2]).await;
        }
        drop(at);
        settle!([&a1, &a2], both(&a1, &a2, HistoryState::Partial).await);
        assert_eq!(texts(&a2).await, some);
    }
}

#[tokio::test]
async fn a_full_device_stops_and_goes_on() {
    for giver_retries in [false, true] {
        let (a1, a2, _net) = two().await;
        past(&a1, 21..23, 400).await;
        let at = give_pages(&a1, &a2, 2).await;
        let some = some_texts(&a2).await;
        let full = ErrorCode::StorageFull;
        a2.account.history_test_fail_store(full).await.unwrap();
        drop(at);
        settle!([&a1, &a2], both(&a1, &a2, HistoryState::Full).await);
        quiet(&[&a1, &a2]).await;
        assert!(both(&a1, &a2, HistoryState::Full).await);
        assert_eq!(texts(&a2).await, some);
        let (f, other) = if giver_retries { (&a1, &a2) } else { (&a2, &a1) };
        let other = installation(other).await;
        let held = pause(&a2, HistoryPoint::BeforeStore).await;
        f.account.history().retry(other).await.unwrap();
        // It runs once a page is here again.
        let at = reached(held, &[&a1, &a2]).await;
        assert!(is(&a2, HistoryRole::Take, &a1, HistoryState::Waiting).await, "{giver_retries}");
        drop(at);
        settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
        all_is_there(&a1, &a2).await;
        same_history(&a1, &a2).await;
    }
}

/// The person gives it up instead, on either device.
#[tokio::test]
async fn a_full_device_can_be_given_up() {
    for giver_stops in [false, true] {
        let (a1, a2, _net) = two().await;
        past(&a1, 21..22, 20).await;
        let full = ErrorCode::StorageFull;
        a2.account.history_test_fail_store(full).await.unwrap();
        give(&a1, &a2).await;
        settle!([&a1, &a2], both(&a1, &a2, HistoryState::Full).await);
        let (f, other) = if giver_stops { (&a1, &a2) } else { (&a2, &a1) };
        let other = installation(other).await;
        f.account.history().stop(other).await.unwrap();
        settle!([&a1, &a2], both(&a1, &a2, HistoryState::Partial).await);
    }
}

/// Not even that the device is full fits on the disk.
#[tokio::test]
async fn full_is_shown_when_it_cannot_be_stored() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..23, 400).await;
    let at = give_pages(&a1, &a2, 2).await;
    for _ in 0..3 {
        let full = ErrorCode::StorageFull;
        a2.account.history_test_fail_store(full).await.unwrap();
    }
    drop(at);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Full).await);
    settle!(
        [&a1, &a2],
        number(&a2, "SELECT state*10+told FROM history_take").await == 41
    );
    let one = installation(&a1).await;
    a2.account.history().retry(one).await.unwrap();
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    all_is_there(&a1, &a2).await;
}

/// A busy store delays a page. One that this device can never take ends the hand-over on both.
#[tokio::test]
async fn a_page_that_cannot_be_stored() {
    for (code, ends) in [
        (ErrorCode::Busy, HistoryState::Done),
        (ErrorCode::InvalidMessage, HistoryState::Partial),
    ] {
        let (a1, a2, _net) = two().await;
        past(&a1, 21..22, 20).await;
        a2.account.history_test_fail_store(code).await.unwrap();
        give(&a1, &a2).await;
        settle!([&a1, &a2], both(&a1, &a2, ends).await);
    }
}

#[tokio::test]
async fn answers_that_cannot_be_read_end_it() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..22, 20).await;
    a2.account.history_test_garble(2).await.unwrap();
    give(&a1, &a2).await;
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    a2.account.history_test_garble(3).await.unwrap();
    give(&a1, &a2).await;
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Partial).await);
}

#[tokio::test]
async fn an_older_device_is_waited_for() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..22, 20).await;
    a2.account.group_test_m8_peer(true).await.unwrap();
    give(&a1, &a2).await;
    settle!(
        [&a1, &a2],
        is(&a1, HistoryRole::Give, &a2, HistoryState::Outdated).await
    );
    a2.account.group_test_m8_peer(false).await.unwrap();
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    same_history(&a1, &a2).await;
}

#[tokio::test]
async fn done_is_shown_only_when_told() {
    let (a1, a2, net) = two().await;
    past(&a1, 21..22, 20).await;
    // Heads, texts, and nothing in the last step. The clocks stand still for that one: a giver that is
    // not asked for a minute shows `Waiting`.
    let at = give_pages(&a1, &a2, 2).await;
    let held = pause(&a2, HistoryPoint::AfterStore).await;
    drop(at);
    at_once(async || is(&a2, HistoryRole::Take, &a1, HistoryState::Done).await).await;
    at_once(async || is(&a1, HistoryRole::Give, &a2, HistoryState::Finishing).await).await;
    let at = held.await.unwrap();
    let off = stop(a2);
    drop(at);
    quiet(&[&a1]).await;
    let views = a1.account.history().views().await.unwrap();
    assert_ne!(views[0].state, HistoryState::Done);
    let a2 = on(off, &net, &[&a1]).await;
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    all_is_there(&a1, &a2).await;
}

#[tokio::test]
async fn two_receivers_and_two_givers() {
    let (a, _net) = own(&[A1, A2, A3]).await;
    let (a1, a2, a3) = (&a[0], &a[1], &a[2]);
    past(a1, 21..23, 400).await;
    give(a1, a2).await;
    give(a1, a3).await;
    settle!(
        &a,
        both(a1, a2, HistoryState::Done).await && both(a1, a3, HistoryState::Done).await
    );
    same_history(a1, a2).await;
    same_history(a1, a3).await;

    let (a, _net) = own(&[A1, A2, A3]).await;
    let (a1, a2, a3) = (&a[0], &a[1], &a[2]);
    past(a1, 21..23, 400).await;
    past(a2, 23..25, 400).await;
    give(a1, a3).await;
    give(a2, a3).await;
    settle!(
        &a,
        both(a1, a3, HistoryState::Done).await && both(a2, a3, HistoryState::Done).await
    );
    has_all(a1, a3).await;
    has_all(a2, a3).await;
    assert_eq!(texts(a3).await, 4 * (400 - 57));
    // One after the other.
    for views in changes(a3) {
        let runs = [HistoryState::Running, HistoryState::Finishing];
        let running = views.iter().filter(|v| runs.contains(&v.state));
        assert!(running.count() <= 1);
    }
}

#[tokio::test]
async fn both_ways_at_once_end_with_everything_on_both() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..23, 400).await;
    past(&a2, 22..24, 400).await;
    give(&a1, &a2).await;
    give(&a2, &a1).await;
    settle!(
        [&a1, &a2],
        both(&a1, &a2, HistoryState::Done).await && both(&a2, &a1, HistoryState::Done).await
    );
    assert_eq!(history(&a1).await.len(), 3);
    same_history(&a1, &a2).await;
}

/// Waits for this while the devices' clocks stand still, so nothing that is put off comes. Returns how
/// many milliseconds went by.
async fn at_once(mut done: impl AsyncFnMut() -> bool) -> u128 {
    let started = std::time::Instant::now();
    while !done().await {
        assert!(started.elapsed() < Duration::from_secs(60), "it is put off");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    started.elapsed().as_millis()
}
/// How many conversations `f` shows, and whether the person is out of one.
async fn listed(f: &Fixture) -> (i64, bool) {
    let all = number(f, "SELECT count(*) FROM conversation").await;
    let out = number(f, "SELECT count(*) FROM group_chat WHERE phase>1").await;
    (all, out > 0)
}

#[tokio::test]
async fn it_starts_at_once_without_groups() {
    let (a, _net) = apart(&[A1, A2]).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..121, 1).await;
    a2.account.mailbox_sync_now().await.unwrap();
    at_once(async || own_session(a1, a2).await).await;
    give(a1, a2).await;
    let took = at_once(async || listed(a2).await.0 == 100).await;
    println!("100 heads without a group: {took} ms");
    at_once(async || both(a1, a2, HistoryState::Done).await).await;
    same_history(a1, a2).await;
}

/// A1 with 99 friends and a group, A2 before it looks for A1, and B1. A2 was there when the group began
/// (`shared`), or it does not know of it yet.
async fn with_group(shared: bool) -> (Fixture, Fixture, Fixture) {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let mut a2 = a.pop().unwrap();
    let a1 = a.pop().unwrap();
    past(&a1, 21..120, 1).await;
    let make = async || {
        let groups = a1.account.groups();
        let (title, name) = ("group".into(), "a".into());
        let made = groups.create(title, name, vec![b1.peer]).await.unwrap();
        // Without a text it has no head.
        groups.send_text(made, MessageId([7; 16]), "in the group".into()).await.unwrap();
        made
    };
    if shared {
        let group = make().await;
        settle!([&a1, &a2, &b1], a2.account.groups().view(group).await.is_ok());
        quiet(&[&a1, &a2, &b1]).await;
        cut(&a2, &a1).await;
        at_once(async || !own_session(&a1, &a2).await && !own_session(&a2, &a1).await).await;
    } else {
        let off = stop(a2);
        make().await;
        quiet(&[&a1, &b1]).await;
        a2 = start(off, net.clone()).await;
    }
    link(&a2, &a1).await;
    assert_eq!(listed(&a2).await, (1 + i64::from(shared), false));
    (a1, a2, b1)
}

#[tokio::test]
async fn it_starts_at_once_with_a_group() {
    for shared in [true, false] {
        let (a1, a2, b1) = with_group(shared).await;
        a2.account.mailbox_sync_now().await.unwrap();
        at_once(async || own_session(&a1, &a2).await && own_session(&a2, &a1).await).await;
        give(&a1, &a2).await;
        let took = at_once(async || listed(&a2).await.0 == 1 + 1 + 99).await;
        println!("100 heads, shared group {shared}: {took} ms");
        settle!([&a1, &a2, &b1], both(&a1, &a2, HistoryState::Done).await);
        assert!(!listed(&a2).await.1);
        let sent = "SELECT count(*) FROM message WHERE body='in the group'";
        assert_eq!(number(&a2, sent).await, 1);
    }
}

/// A head that comes first would make the person out of the group.
#[tokio::test]
async fn heads_wait_for_the_list_of_groups() {
    let (a1, a2, _b1) = with_group(false).await;
    let slow = Duration::from_secs(1);
    a1.account.group_test_slow(slow).await.unwrap();
    give(&a1, &a2).await;
    a2.account.mailbox_sync_now().await.unwrap();
    at_once(async || listed(&a2).await.0 == 1 + 1 + 99).await;
    assert!(!listed(&a2).await.1);
}

/// The usual sync fails, so a text that came since the start reaches the other device with the last page.
#[tokio::test]
async fn a_new_text_that_comes_so_is_notified_once() {
    let (a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..22, 20).await;
    let at = give_pages(a1, a2, 1).await;
    a2.account.mailbox_test_fail_pulls(1000).await.unwrap();
    cut(a2, &b1).await;
    delivered(&b1, a1, &[], 1).await;
    assert!(texts_from(a2, conv, b1.peer).await.is_empty());
    let notified = notify_events(a2).len();
    drop(at);
    settle!([a1, a2, &b1], both(a1, a2, HistoryState::Done).await);
    same_history(a1, a2).await;
    // Without waiting for a pull.
    assert_eq!(notify_events(a2).len(), notified + 1);
    a2.account.mailbox_test_fail_pulls(0).await.unwrap();
    settle!([a1, a2, &b1], caught_up(a2, a1).await);
    quiet(&[a1, a2, &b1]).await;
    let items = notify_events(a2).split_off(notified);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].new_messages, 1);
}

/// The usual sync never gets to its end. If that is because the disk is full, the person is told so.
#[tokio::test]
async fn a_sync_that_fails_does_not_hold_it_up() {
    for (fails, state) in [
        (None, HistoryState::Done),
        (Some(ErrorCode::StorageFull), HistoryState::Full),
    ] {
        let (a, _net) = apart(&[A1, A2]).await;
        let (a1, a2) = (&a[0], &a[1]);
        past(a1, 21..22, 20).await;
        a2.account.mailbox_test_fail_pulls(1000).await.unwrap();
        if let Some(code) = fails {
            a2.account.history_test_fail_store(code).await.unwrap();
        }
        give(a1, a2).await;
        settle!([a1, a2], both(a1, a2, state).await);
    }
}

/// The disk of A2 takes everything but that the take is over.
#[tokio::test]
async fn a_quiet_take_that_cannot_be_ended_holds_up_nothing() {
    const WEEK: u64 = 604_800_000;
    let (a1, a2, _net) = two().await;
    past(&a1, 21..23, 400).await;
    past(&a2, 31..32, 20).await;
    let at = give_pages(&a1, &a2, 2).await;
    let tries = async |on| a2.account.history_test_no_end(on).await.unwrap();
    tries(true).await;
    let quiet = format!("UPDATE history_take SET heard_at_ms={}", NOW * 1000 - WEEK - 1);
    a2.account.storage_test_fixture().sql(&quiet).await.unwrap();
    a2.account.history().views().await.unwrap();
    give(&a2, &a1).await;
    settle!([&a1, &a2], both(&a2, &a1, HistoryState::Done).await);
    // Ten ticks, while the device's clock stands still.
    let before = tries(true).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(tries(true).await <= before + 1);
    drop(at);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Partial).await);
    assert_eq!(number(&a2, "SELECT state FROM history_take").await, 1);
    tries(false).await;
    settle!(
        [&a1, &a2],
        number(&a2, "SELECT state*10+told FROM history_take").await == 31
    );
}

/// A time from a clock that was a month ahead.
#[tokio::test]
async fn a_clock_set_back_does_not_make_it_last_longer() {
    const MONTH: u64 = 30 * 86_400_000;
    let (a1, a2, net) = two().await;
    past(&a1, 21..23, 400).await;
    let at = give_pages(&a1, &a2, 2).await;
    for (f, sql) in [(&a1, "give SET asked"), (&a2, "take SET heard")] {
        let sql = format!("UPDATE history_{sql}_at_ms={}", NOW * 1000 + MONTH);
        f.account.storage_test_fixture().sql(&sql).await.unwrap();
    }
    let (one, two) = (stop(a1), stop(a2));
    drop(at);
    for (dir, sql) in [(one, "asked_at_ms FROM history_give"), (two, "heard_at_ms FROM history_take")] {
        let f = start(dir, net.clone()).await;
        let sql = format!("SELECT {sql}");
        settle!([&f], number(&f, &sql).await <= (NOW * 1000) as i64);
    }
}

/// A1 gave first and was away. It comes back while A3 takes from A2.
#[tokio::test]
async fn the_take_that_runs_goes_on() {
    let (mut a, net) = own(&[A1, A2, A3]).await;
    let (a3, a2, a1) = (a.pop().unwrap(), a.pop().unwrap(), a.pop().unwrap());
    past(&a1, 21..23, 400).await;
    past(&a2, 23..25, 400).await;
    let at = give_pages(&a1, &a3, 2).await;
    let first = "UPDATE history_take SET started_at_ms=started_at_ms-1000";
    a3.account.storage_test_fixture().sql(first).await.unwrap();
    let off = stop(a1);
    drop(at);
    let at = give_pages(&a2, &a3, 2).await;
    let a1 = on(off, &net, &[&a3]).await;
    settle!([&a1, &a2, &a3], own_session(&a3, &a1).await && own_session(&a1, &a3).await);
    quiet(&[&a1, &a2, &a3]).await;
    let before = changes(&a3).len();
    drop(at);
    settle!(
        [&a1, &a2, &a3],
        both(&a1, &a3, HistoryState::Done).await && both(&a2, &a3, HistoryState::Done).await
    );
    has_all(&a1, &a3).await;
    has_all(&a2, &a3).await;
    let one = installation(&a1).await;
    for views in changes(&a3).split_off(before) {
        let state = |first: bool| {
            let view = views.iter().find(|view| (view.installation == one) == first);
            view.unwrap().state
        };
        if state(false) != HistoryState::Done {
            assert_eq!(state(true), HistoryState::Waiting);
        }
    }
}

/// A page of A1 fails, so A3 goes on with A2 first.
#[tokio::test]
async fn a_giver_that_is_put_aside_waits() {
    let (a, _net) = own(&[A1, A2, A3]).await;
    let (a1, a2, a3) = (&a[0], &a[1], &a[2]);
    past(a1, 21..23, 400).await;
    past(a2, 23..25, 400).await;
    let at = give_pages(a1, a3, 2).await;
    give(a2, a3).await;
    settle!(&a, is(a3, HistoryRole::Take, a2, HistoryState::Waiting).await);
    let busy = ErrorCode::Busy;
    a3.account.history_test_fail_store(busy).await.unwrap();
    let held = pause(a3, HistoryPoint::AfterStore).await;
    drop(at);
    let at = reached(held, &[a1, a2, a3]).await;
    assert!(is(a3, HistoryRole::Take, a1, HistoryState::Waiting).await);
    settle!(&a, is(a1, HistoryRole::Give, a3, HistoryState::Waiting).await);
    drop(at);
    settle!(
        &a,
        both(a1, a3, HistoryState::Done).await && both(a2, a3, HistoryState::Done).await
    );
    has_all(a1, a3).await;
    has_all(a2, a3).await;
}

/// The warning not to clear the old phone yet follows what is so, also when the hand-over is over.
#[tokio::test]
async fn unsent_texts_are_counted_after_the_end() {
    let (mut a, b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a2, a1) = (a.pop().unwrap(), a.pop().unwrap());
    let to = b1.peer;
    let send = async |n: u8| {
        let messages = a1.account.messages();
        messages.send_text(to, MessageId([n; 16]), "text".into()).await.unwrap();
    };
    let unsent = async || handover(&a1, HistoryRole::Give, &a2).await.unwrap().unsent;
    let off = stop(b1);
    send(1).await;
    give(&a1, &a2).await;
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    assert_eq!(unsent().await, 1);
    let b1 = start_as(B, off, net.clone()).await;
    link(&b1, &a1).await;
    link(&b1, &a2).await;
    settle!([&a1, &a2, &b1], unsent().await == 0);
    let _off = stop(b1);
    send(2).await;
    settle!([&a1, &a2], unsent().await == 1);
}

/// A giver that is back has given nothing yet over the new session, also if it offers the same once more.
#[tokio::test]
async fn a_giver_that_went_away_is_waited_for() {
    let (a1, a2, net) = two().await;
    past(&a1, 21..23, 400).await;
    let at = give_pages(&a1, &a2, 2).await;
    settle!([&a1, &a2], is(&a2, HistoryRole::Take, &a1, HistoryState::Running).await);
    let id = id_of(&a1).await;
    cut(&a1, &a2).await;
    at_once(async || is(&a2, HistoryRole::Take, &a1, HistoryState::Waiting).await).await;
    let off = stop(a1);
    let held = pause(&a2, HistoryPoint::BeforeStore).await;
    drop(at);
    let a1 = on(off, &net, &[&a2]).await;
    let at = reached(held, &[&a1, &a2]).await;
    let (texts, conversations) = (2 * (400 - 57), 2);
    let offer = MailboxFrame::History(HistoryFrame::Offer { id, texts, conversations });
    let reply = a1.account.mailbox_test_exchange(installation(&a2).await, offer).await;
    assert!(reply.unwrap() == MailboxReply::Ok);
    assert!(is(&a2, HistoryRole::Take, &a1, HistoryState::Waiting).await);
    drop(at);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    same_history(&a1, &a2).await;
}

/// It runs once its first page is here, not because an earlier one did.
#[tokio::test]
async fn a_new_one_waits_for_its_first_page() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..23, 400).await;
    let at = give_pages(&a1, &a2, 2).await;
    let to = installation(&a2).await;
    a1.account.history().stop(to).await.unwrap();
    drop(at);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Partial).await);
    let held = pause(&a2, HistoryPoint::BeforeStore).await;
    give(&a1, &a2).await;
    let at = reached(held, &[&a1, &a2]).await;
    assert!(is(&a2, HistoryRole::Take, &a1, HistoryState::Waiting).await);
    drop(at);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
}

/// A page takes 6 s on a slow link. The devices' clocks stand still, so a second try would not come.
#[tokio::test]
async fn a_slow_page_is_waited_for() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..22, 20).await;
    let held = pause(&a2, HistoryPoint::BeforeAnswer).await;
    give(&a1, &a2).await;
    let at = reached(held, &[&a1, &a2]).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    let other = MailboxFrame::Notify { head_seq: 0 };
    let reply = a2.account.mailbox_test_exchange(installation(&a1).await, other).await;
    assert!(reply.unwrap() == MailboxReply::Ok);
    drop(at);
    at_once(async || both(&a1, &a2, HistoryState::Done).await).await;
}

/// It cannot note that it was asked.
#[tokio::test]
async fn a_full_giver_shows_it() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..22, 20).await;
    let full = ErrorCode::StorageFull;
    a1.account.history_test_fail_store(full).await.unwrap();
    give(&a1, &a2).await;
    at_once(async || is(&a1, HistoryRole::Give, &a2, HistoryState::Full).await).await;
    assert!(is(&a2, HistoryRole::Take, &a1, HistoryState::Waiting).await);
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
}

/// How many rows each table has. What goes out to anybody is written into one first.
async fn sizes(f: &Fixture) -> BTreeMap<String, i64> {
    let store = f.account.storage_test_fixture();
    let sql = "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT LIKE 'sqlite_%'";
    let mut sizes = BTreeMap::new();
    for row in store.sql(sql).await.unwrap() {
        let rusqlite::types::Value::Text(table) = &row[0] else {
            panic!("no name")
        };
        let size = number(f, &format!("SELECT count(*) FROM {table}")).await;
        sizes.insert(table.clone(), size);
    }
    sizes
}
#[tokio::test]
async fn nothing_leaves_the_two_devices() {
    let (a, b1, net, _conv) = accounts_with(
        &[A1, A2, A3],
        week_record(A, &[A1, A2, A3]),
        week_record(B, &[B1]),
    )
    .await;
    let (proxy, server) = (proxy(&net), queue_server(&net));
    let all = [&a[0], &a[1], &a[2], &b1];
    for f in all {
        android(f, "token").await;
        configure(f, QUEUE_URL);
    }
    settle!(all, {
        let mut ok = true;
        for f in all {
            ok = ok && active(f).await.first().is_some_and(|q| q.server_confirmed);
            ok = ok && push_state(f).await.deliveries.is_empty();
        }
        ok
    });
    quiet(&all).await;
    let (a1, a2) = (&a[0], &a[1]);
    past(a1, 21..23, 400).await;
    let mut before = Vec::new();
    for f in all {
        before.push((sizes(f).await, frames(f).await.len(), notify_count(f)));
    }
    let sent = |server: &FakeQueueServer| {
        let calls = server.calls();
        let sends = calls.iter().filter(|call| call.command == CommandName::Send);
        sends.count()
    };
    let (sends, pushes) = (sent(&server), proxy.push_requests().len());
    give(a1, a2).await;
    settle!(all, both(a1, a2, HistoryState::Done).await);
    quiet(&all).await;
    same_history(a1, a2).await;
    assert_eq!((sent(&server), proxy.push_requests().len()), (sends, pushes));
    for (n, f) in all.into_iter().enumerate() {
        let (mut old, sent, notified) = before.remove(0);
        let mut new = sizes(f).await;
        assert_eq!(frames(f).await.len(), sent);
        assert_eq!(notify_count(f), notified);
        let changed: &[&str] = match n {
            0 => &["history_give", "history_skip"],
            1 => &["conversation", "message", "processed_ct", "history_take"],
            _ => &[],
        };
        for table in changed {
            assert_ne!(old.remove(*table), new.remove(*table), "{table}");
        }
        assert_eq!(new, old);
    }
}

#[tokio::test]
async fn seven_quiet_days_end_it() {
    const WEEK: u64 = 604_800_000;
    for (days, state) in [(WEEK - 60_000, HistoryState::Waiting), (WEEK + 1, HistoryState::Partial)] {
        let (a1, a2, net) = two().await;
        past(&a1, 21..23, 400).await;
        let at = give_pages(&a1, &a2, 2).await;
        for (f, sql) in [(&a1, "give SET asked"), (&a2, "take SET heard")] {
            let sql = format!("UPDATE history_{sql}_at_ms={}", NOW * 1000 - days);
            f.account.storage_test_fixture().sql(&sql).await.unwrap();
        }
        let (one, two) = (stop(a1), stop(a2));
        drop(at);
        // Apart, each sees it for itself.
        let a1 = start(one, net.clone()).await;
        let a2 = start(two, net.clone()).await;
        settle!([&a1, &a2], both(&a1, &a2, state).await);
        link(&a1, &a2).await;
        a1.account.mailbox_sync_now().await.unwrap();
        let ends = match state {
            HistoryState::Partial => state,
            _ => HistoryState::Done,
        };
        settle!([&a1, &a2], both(&a1, &a2, ends).await);
        settle!(
            [&a1, &a2],
            number(&a2, "SELECT told FROM history_take").await == 1
        );
    }
}

/// How far it is comes at most four times a second, a new state at once.
#[tokio::test]
async fn progress_is_told_at_most_four_times_a_second() {
    let (a1, a2, _net) = two().await;
    past(&a1, 21..25, 3000).await;
    let conversations = |f: &Fixture| {
        let events = f.events.0.lock().unwrap();
        let mut told = BTreeMap::<_, u64>::new();
        for event in events.iter() {
            if let CoreEvent::MessagesChanged { conversation, .. } = event {
                *told.entry(*conversation).or_default() += 1;
            }
        }
        told
    };
    let started = std::time::Instant::now();
    give(&a1, &a2).await;
    settle!([&a1, &a2], both(&a1, &a2, HistoryState::Done).await);
    settle!([&a1, &a2], conversations(&a2).len() == 4);
    let most = started.elapsed().as_millis() as u64 / 250 + 1;
    for f in [&a1, &a2] {
        let changes = changes(f);
        let states: Vec<_> = changes.iter().map(|views| views[0].state).collect();
        let turns = 1 + states.windows(2).filter(|w| w[0] != w[1]).count() as u64;
        assert!(changes.len() as u64 <= turns + most);
        assert!(changes.windows(2).all(|w| w[0] != w[1]));
    }
    for (_, told) in conversations(&a2) {
        assert!(told <= most, "{told} of {most}");
    }
}

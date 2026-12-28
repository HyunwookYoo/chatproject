#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! M9b: texts that come, go out or are read while past conversations go to another device.
include!("support/mailbox_network.rs");
include!("support/history.rs");

use chat_core::account::HistoryPoint;
use chat_core::{GroupPhase, MessageKind};
use tokio::sync::oneshot;

const DAY: u64 = 86_400;

/// A1 with a past, A2 and B1, whose lists are good for a week, and a group that all three are in.
async fn devices() -> (Fixture, Fixture, Fixture, Arc<Backend>, ConversationId, ConversationId) {
    let lasting = |account: u8, own: &[u8]| {
        let from = NOW + 300;
        packet(account, own, account, from, from + 7 * DAY, from * 1_000_000)
    };
    let (ra, rb) = (lasting(A, &[A1, A2]), lasting(B, &[B1]));
    let (mut a, b1, net, talk) = accounts_with(&[A1, A2], ra, rb).await;
    let (a2, a1) = (a.pop().unwrap(), a.pop().unwrap());
    past(&a1, 21..23, 400).await;
    let groups = a1.account.groups();
    let group = groups.create("group".into(), "a".into(), vec![b1.peer]).await.unwrap();
    let mut invite;
    settle!([&a1, &a2, &b1], {
        let mut shown = page(&b1, talk).await.into_iter();
        invite = shown.find(|m| m.kind == MessageKind::Invite).map(|m| m.key);
        invite.is_some()
    });
    b1.account.groups().join(invite.unwrap(), "b".into()).await.unwrap();
    settle!([&a1, &a2, &b1], {
        let mut all = true;
        for f in [&a1, &a2, &b1] {
            let view = f.account.groups().view(group).await;
            let is_in = |v: chat_core::GroupView| v.phase == GroupPhase::Member && !v.connecting;
            all &= view.is_ok_and(is_in);
        }
        all
    });
    quiet(&[&a1, &a2, &b1]).await;
    clocks(&[&a1, &a2, &b1], NOW + 1);
    (a1, a2, b1, net, talk, group)
}
/// The list of conversations goes by the times of the last texts.
fn clocks(devices: &[&Fixture], unix_seconds: u64) {
    for f in devices {
        f.clock.set_unix_seconds(unix_seconds);
    }
}
async fn write(f: &Fixture, group: ConversationId, n: u8) -> MessageKey {
    let groups = f.account.groups();
    let sent = groups.send_text(group, MessageId([n; 16]), format!("text {n}"));
    sent.await.unwrap().key
}
type Held = oneshot::Receiver<oneshot::Sender<()>>;
async fn reached(mut held: Held, devices: &[&Fixture]) -> oneshot::Sender<()> {
    let mut at = Vec::new();
    settle!(devices.iter().copied(), {
        at.extend(held.try_recv());
        !at.is_empty()
    });
    at.remove(0)
}
/// Gives, and holds the taker once it has all heads.
async fn give_heads(from: &Fixture, to: &Fixture) -> oneshot::Sender<()> {
    let point = HistoryPoint::AfterHeads;
    let held = to.account.history_test_pause(point).await.unwrap();
    give(from, to).await;
    reached(held, &[from, to]).await
}
/// How many new texts of the conversation `f` notified of.
fn alerts(f: &Fixture, conversation: ConversationId) -> u32 {
    let items = notify_events(f).into_iter();
    let of_it = items.filter(|item| item.conversation == conversation);
    of_it.map(|item| item.new_messages).sum()
}
/// The device was not linked yet when these texts came: its place in the log of `f` is after them.
async fn forget_log(f: &Fixture) {
    let store = f.account.storage_test_fixture();
    store.sql("DELETE FROM mailbox_store").await.unwrap();
}
async fn over(from: &Fixture, to: &Fixture, others: &[&Fixture]) {
    let all: Vec<_> = [from, to].into_iter().chain(others.iter().copied()).collect();
    settle!(all.iter().copied(), both(from, to, HistoryState::Done).await);
}

async fn here(f: &Fixture, keys: &[MessageKey]) -> bool {
    let mut all = true;
    for key in keys {
        all &= message(f, *key).await.is_some();
    }
    all
}

/// A2 is there and gets them by the usual sync too, or it is off when they come and gets both at once.
#[tokio::test]
async fn a_text_that_comes_meanwhile_alerts_once() {
    for off in [false, true] {
        let (a1, a2, b1, net, talk, group) = devices().await;
        let at = give_heads(&a1, &a2).await;
        let before = if off { [0, 0] } else { [talk, group].map(|c| alerts(&a2, c)) };
        let (there, dir) = if off { (None, Some(stop(a2))) } else { (Some(a2), None) };
        let direct = send(&b1, &a1, 1, "direct").await.key;
        clocks(&[&a1, &b1], NOW + 2);
        let grouped = write(&b1, group, 2).await;
        let running: Vec<_> = [&a1, &b1].into_iter().chain(&there).collect();
        settle!(running.iter().copied(), here(&a1, &[direct, grouped]).await);
        drop(at);
        let a2 = match (there, dir) {
            (Some(a2), _) => a2,
            (_, dir) => on(dir.unwrap(), &net, &[&a1, &b1]).await,
        };
        over(&a1, &a2, &[&b1]).await;
        settle!([&a1, &a2, &b1], here(&a2, &[direct, grouped]).await);
        quiet(&[&a1, &a2, &b1]).await;
        same_history(&a1, &a2).await;
        let now = [talk, group].map(|c| alerts(&a2, c));
        assert_eq!(now, before.map(|n| n + 1), "off: {off}");
    }
}

/// A2 stops in the middle of it for three days, and 200 texts come.
#[tokio::test]
async fn a_stop_of_days_loses_nothing_and_alerts_once() {
    let (a1, a2, b1, net, talk, group) = devices().await;
    let at = give_heads(&a1, &a2).await;
    let off = stop(a2);
    drop(at);
    for n in 1..=100 {
        clocks(&[&a1, &b1], NOW + 1 + u64::from(n));
        let grouped = write(&b1, group, n).await;
        clocks(&[&a1, &b1], NOW + 2 + u64::from(n));
        if n == 100 {
            // The list goes by what comes last.
            settle!([&a1, &b1], here(&a1, &[grouped]).await);
        }
        send(&b1, &a1, n, &format!("text {n}")).await;
    }
    let b: String = b1.peer.0.iter().map(|byte| format!("{byte:02x}")).collect();
    let texts = format!("SELECT count(*) FROM message WHERE kind=1 AND sender_peer=X'{b}'");
    let came = async |f: &Fixture| {
        let rows = f.account.storage_test_fixture().sql(&texts).await.unwrap();
        rows[0][0] == rusqlite::types::Value::Integer(200)
    };
    settle!([&a1, &b1], came(&a1).await);
    let later = NOW + 3 * DAY;
    clocks(&[&a1, &b1], later);
    for f in [&a1, &b1] {
        f.clock.advance_monotonic_ms(3 * DAY * 1000);
    }
    quiet(&[&a1, &b1]).await;
    let a2 = start_as_at(A, off, net.clone(), later).await;
    for peer in [&a1, &b1] {
        link(&a2, peer).await;
    }
    a2.account.mailbox_sync_now().await.unwrap();
    over(&a1, &a2, &[&b1]).await;
    settle!([&a1, &a2, &b1], came(&a2).await);
    quiet(&[&a1, &a2, &b1]).await;
    same_history(&a1, &a2).await;
    assert_eq!([talk, group].map(|c| alerts(&a2, c)), [100, 100]);
}

/// The log of A1 drops them before A2 comes, as it does after its time.
#[tokio::test]
async fn what_sync_could_not_bring_comes_last() {
    let (a1, a2, b1, net, talk, _group) = devices().await;
    let to = installation(&a2).await;
    let off = stop(a2);
    let key = send(&b1, &a1, 1, "direct").await.key;
    settle!([&a1, &b1], here(&a1, &[key]).await);
    a1.account.history().give(to).await.unwrap();
    forget_log(&a1).await;
    // B1 does not bring it either.
    let a2 = on(off, &net, &[&a1]).await;
    over(&a1, &a2, &[]).await;
    assert!(here(&a2, &[key]).await);
    same_history(&a1, &a2).await;
    assert_eq!(alerts(&a2, talk), 1);
}

/// A1 sealed a text for B1, who was off, and then A2 was linked.
#[tokio::test]
async fn a_text_sealed_before_the_link_ends_delivered() {
    let (a1, a2, b1, net, talk, _group) = devices().await;
    let (off, away) = (stop(a2), stop(b1));
    let to = peer_of(B);
    let messages = a1.account.messages();
    let sent = messages.send_text(to, MessageId([1; 16]), "sealed".into()).await.unwrap().key;
    let sealed = async || outbox(&a1, sent).await.codec == Some(2);
    settle!([&a1], sealed().await);
    quiet(&[&a1]).await;
    forget_log(&a1).await;
    let a2 = on(off, &net, &[&a1]).await;
    give(&a1, &a2).await;
    over(&a1, &a2, &[]).await;
    assert_eq!(delivery(&a2, sent).await, DeliveryState::SentDirect);
    let b1 = start_as(B, away, net.clone()).await;
    for f in [&a1, &a2] {
        link(&b1, f).await;
    }
    settle!([&a1, &a2, &b1], {
        here(&b1, &[sent]).await
            && delivery(&a1, sent).await == DeliveryState::Delivered
            && delivery(&a2, sent).await == DeliveryState::Delivered
    });
    let came = shown(&b1, talk).await.into_iter().filter(|key| *key == sent);
    assert_eq!(came.count(), 1);
}

#[tokio::test]
async fn reading_a_text_from_history_tells_its_sender() {
    let (a1, a2, b1, net, talk, _group) = devices().await;
    enable_read_sharing(&a2).await;
    let off = stop(a2);
    let key = send(&b1, &a1, 1, "direct").await.key;
    settle!([&a1, &b1], delivery(&b1, key).await == DeliveryState::Delivered);
    forget_log(&a1).await;
    let a2 = on(off, &net, &[&a1, &b1]).await;
    give(&a1, &a2).await;
    over(&a1, &a2, &[&b1]).await;
    let unread = async |f: &Fixture| {
        let page = f.account.messages().list_conversations(None, 50).await.unwrap();
        page.items.iter().find(|c| c.id == talk).unwrap().unread
    };
    assert_eq!(unread(&a2).await, 1);
    quiet(&[&a1, &a2, &b1]).await;
    assert_eq!(delivery(&b1, key).await, DeliveryState::Delivered);
    a2.account.messages().mark_read(talk, vec![key]).await.unwrap();
    settle!([&a1, &a2, &b1], delivery(&b1, key).await == DeliveryState::Read);
    assert_eq!(unread(&a2).await, 0);
}

/// A3 gives to A1, and in the middle of that A1 gives to A2.
#[tokio::test]
async fn history_that_the_giver_is_still_taking_comes_too() {
    for a2_waits in [false, true] {
        let seeds = [A1, A2, A3];
        let ra = record(A, &seeds, 0);
        let net = backend(&[(A, ra.clone())]);
        let mut a = Vec::new();
        for seed in seeds {
            a.push(device(A, seed, &ra, &net).await);
        }
        let (a1, a2, a3) = (&a[0], &a[1], &a[2]);
        link(a1, a2).await;
        link(a1, a3).await;
        a1.account.mailbox_sync_now().await.unwrap();
        settle!(&a, {
            own_session(a1, a2).await && own_session(a1, a3).await && own_session(a2, a1).await
        });
        past(a1, 21..22, 400).await;
        past(a3, 22..25, 400).await;
        let of_a3 = give_heads(a3, a1).await;
        let of_a1 = give_heads(a1, a2).await;
        drop(of_a3);
        if a2_waits {
            over(a3, a1, &[a2]).await;
        } else {
            // They come into A1 while it reads its pages for A2.
            settle!(&a, {
                let count = "SELECT count(*) FROM message";
                let rows = a1.account.storage_test_fixture().sql(count).await.unwrap();
                rows[0][0] != rusqlite::types::Value::Integer(400)
            });
        }
        let had = history(a1).await;
        drop(of_a1);
        over(a1, a2, &[a3]).await;
        has_these(had, a2).await;
        if a2_waits {
            same_history(a1, a2).await;
        }
        over(a3, a1, &[a2]).await;
        assert_eq!(history(a1).await.len(), 4);
        for f in &a {
            assert_eq!(notify_count(f), 0);
        }
    }
}

/// A2 has the head of the conversation and none of its texts yet.
#[tokio::test]
async fn a_text_written_meanwhile_is_at_the_bottom() {
    let (a1, a2, b1, net, talk, _group) = devices().await;
    let off = stop(a2);
    for n in 1..=6 {
        delivered(&b1, &a1, &[], n).await;
    }
    forget_log(&a1).await;
    let a2 = on(off, &net, &[&a1, &b1]).await;
    let at = give_heads(&a1, &a2).await;
    let key = send(&a2, &b1, 9, "written meanwhile").await.key;
    drop(at);
    over(&a1, &a2, &[&b1]).await;
    settle!([&a1, &a2, &b1], here(&a1, &[key]).await && here(&b1, &[key]).await);
    for f in [&a1, &a2, &b1] {
        assert_eq!(shown(f, talk).await.last(), Some(&key));
        assert_eq!(texts_from(f, talk, b1.peer).await.len(), 6);
    }
}

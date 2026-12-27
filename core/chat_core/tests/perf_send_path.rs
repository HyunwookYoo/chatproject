#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared MLS harness carries helpers this measurement does not use.
#![allow(dead_code, unused_imports)]
//! Measurements B and C of the send path, between two cores on the local network profile:
//! how long a sent text waits for its first attempt, and the path a user waits on. Run on an
//! optimised build with `--ignored --nocapture`. `PERF_CONTACTS` (default 1) is how many
//! contacts, each with a current record, both accounts hold; `PERF_SENDS` (default 200) is the
//! number of sends in each measurement. `PERF_CHANGES` (default 0) is how many more changes than
//! its members the group of the last measurement has.
include!("support/group_people.rs");

use chat_core::account::MessagePoint;
use std::time::Instant;

/// Every event a core published, stamped when the bus handed it over.
#[derive(Default)]
struct Timed {
    events: Mutex<Vec<(Instant, CoreEvent)>>,
    changed: tokio::sync::Notify,
}
impl EventSink for Timed {
    fn send(&self, event: CoreEvent) -> bool {
        self.events.lock().unwrap().push((Instant::now(), event));
        self.changed.notify_waiters();
        true
    }
}
impl Timed {
    /// When the first event at or after `since` that `matches` arrived; fails after 30 s.
    async fn first(&self, since: Instant, matches: impl Fn(&CoreEvent) -> bool) -> Instant {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let changed = self.changed.notified();
                let found = self
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(at, event)| *at >= since && matches(event))
                    .map(|(at, _)| *at);
                if let Some(at) = found {
                    return at;
                }
                changed.await;
            }
        })
        .await
        .expect("event did not arrive")
    }
}
fn delivered(event: &CoreEvent, key: MessageKey) -> bool {
    matches!(event, CoreEvent::MessageStateChanged { key: k, state: DeliveryState::Delivered, .. } if *k == key)
}
/// The peer stored its `count`th text of `conversation` (its unread count reached `count`).
fn stored(event: &CoreEvent, conversation: ConversationId, count: u64) -> bool {
    matches!(event, CoreEvent::Notify { items }
        if items.iter().any(|i| i.conversation == conversation && i.unread == count))
}
fn setting(name: &str, default: u32) -> u32 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}
/// Median, 95th percentile and range of `samples`, in microseconds.
fn spread(samples: &mut [Duration]) -> String {
    samples.sort();
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let at = |q: f64| us(samples[((samples.len() - 1) as f64 * q).round() as usize]);
    format!(
        "median={:.0} p95={:.0} min={:.0} max={:.0}",
        at(0.5),
        at(0.95),
        us(samples[0]),
        us(samples[samples.len() - 1])
    )
}
type Timing = std::collections::BTreeMap<&'static str, [u64; 3]>;
fn timing(f: &Fixture) -> Timing {
    f.account.storage_test_fixture().message_timing()
}
/// Per send, what a core's storage worker ran since `before`: message operations, their time
/// on the worker thread and the part spent validating the account, in all and by kind.
fn per_send(name: &str, f: &Fixture, before: &Timing, sends: u32) -> String {
    let mut kinds: Vec<(&str, [u64; 3])> = timing(f)
        .into_iter()
        .map(|(kind, now)| {
            let was = before.get(kind).copied().unwrap_or_default();
            (kind, std::array::from_fn(|i| now[i] - was[i]))
        })
        .filter(|(_, d)| d[0] > 0)
        .collect();
    kinds.sort_by_key(|(_, d)| std::cmp::Reverse(d[1]));
    let per = |n: u64| n as f64 / f64::from(sends);
    let total: [u64; 3] = std::array::from_fn(|i| kinds.iter().map(|(_, d)| d[i]).sum());
    let mut line = format!(
        "{name}: ops={:.1} worker_us={:.0} validate_us={:.0} |",
        per(total[0]),
        per(total[1]) / 1e3,
        per(total[2]) / 1e3
    );
    for (kind, d) in kinds {
        line += &format!(" {kind} {:.1}x {:.0}us", per(d[0]), per(d[1]) / 1e3);
    }
    line
}
/// A user's send has no phase with the actor's 100 ms tick: wait 0 to 99 ms (a fixed
/// pseudo-random sequence) before each one, so sends do not follow the tick that started the
/// last attempt.
async fn think(state: &mut u64) {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    tokio::time::sleep(Duration::from_millis(*state % 100)).await;
}

#[tokio::test]
#[ignore = "measurement"]
async fn measure_send_path() {
    let contacts = setting("PERF_CONTACTS", 1);
    let sends = setting("PERF_SENDS", 200);
    let (ra, rb) = (record(A, &[A1], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let protector = support::protector;
    let a1 = Fixture::seeded(A, A1, &ra, net.clone(), protector(), None, contacts - 1).await;
    let b1 = Fixture::seeded(B, B1, &rb, net.clone(), protector(), None, contacts - 1).await;
    let (a_events, b_events) = (Arc::new(Timed::default()), Arc::new(Timed::default()));
    a1.bus.subscribe(a_events.clone());
    b1.bus.subscribe(b_events.clone());
    link(&a1, &b1).await;
    befriend(&a1, &b1).await;
    befriend(&b1, &a1).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    let conv = conversation(&a1, &b1).await;
    conversation(&b1, &a1).await;
    assert_eq!(a1.account.contacts().await.unwrap().len(), contacts as usize);
    assert_eq!(b1.account.contacts().await.unwrap().len(), contacts as usize);

    let mut sent = 0u32;
    let mut send = async || {
        sent += 1;
        let mut id = [0; 16];
        id[..4].copy_from_slice(&sent.to_be_bytes());
        let view = a1
            .account
            .messages()
            .send_text(b1.peer, MessageId(id), format!("text {sent}"))
            .await
            .unwrap();
        assert_eq!(view.state, DeliveryState::Queued);
        (view.key, u64::from(sent))
    };
    // The first text makes the group; ten more go out before anything is timed.
    let (first, _) = send().await;
    settle!([&a1, &b1], delivery(&a1, first).await == DeliveryState::Delivered);
    for _ in 0..10 {
        let since = Instant::now();
        let (key, _) = send().await;
        a_events.first(since, |e| delivered(e, key)).await;
    }

    // B: from `send_text` returning to its first attempt reaching the network (the
    // `Prelaunch` checkpoint, after the attempt's storage work and before its first write).
    let (mut replies, mut pickups) = (Vec::new(), Vec::new());
    let mut phase = 0x2545_f491_4f6c_dd1d_u64;
    let (a_before, b_before) = (timing(&a1), timing(&b1));
    for _ in 0..sends {
        let mut pause = a1.account.message_test_pause(MessagePoint::Prelaunch).await.unwrap();
        think(&mut phase).await;
        let called = Instant::now();
        let (key, _) = send().await;
        let returned = Instant::now();
        tokio::time::timeout(Duration::from_secs(30), pause.wait_entered())
            .await
            .expect("no first attempt");
        let attempted = Instant::now();
        pause.release();
        a_events.first(returned, |e| delivered(e, key)).await;
        replies.push(returned - called);
        pickups.push(attempted - returned);
    }
    println!(
        "B contacts={contacts} sends={sends} reply_us {} | pickup_us {}",
        spread(&mut replies),
        spread(&mut pickups)
    );
    println!("B counters per send {}", per_send("A", &a1, &a_before, sends));
    println!("B counters per send {}", per_send("B", &b1, &b_before, sends));

    // C: the path a user waits on, with no hook armed.
    let (mut replies, mut stores, mut acks) = (Vec::new(), Vec::new(), Vec::new());
    let (a_before, b_before) = (timing(&a1), timing(&b1));
    for _ in 0..sends {
        think(&mut phase).await;
        let called = Instant::now();
        let (key, count) = send().await;
        let returned = Instant::now();
        let at_peer = b_events.first(called, |e| stored(e, conv, count)).await;
        let acked = a_events.first(called, |e| delivered(e, key)).await;
        replies.push(returned - called);
        stores.push(at_peer - called);
        acks.push(acked - called);
    }
    println!(
        "C contacts={contacts} sends={sends} reply_us {} | stored_at_peer_us {} | delivered_us {}",
        spread(&mut replies),
        spread(&mut stores),
        spread(&mut acks)
    );
    println!("C counters per send {}", per_send("A", &a1, &a_before, sends));
    println!("C counters per send {}", per_send("B", &b1, &b_before, sends));
}

/// A 1:1 text and a text in a group of five devices (one person has two), by turns, between the same
/// five cores, all linked. From the call to the notification on another person's device, and to the
/// last one of the three other people's.
#[tokio::test]
#[ignore = "measurement"]
async fn measure_group_text() {
    let (sends, changes) = (setting("PERF_SENDS", 200), setting("PERF_CHANGES", 0));
    let net = GroupNet::new(&[&[0, 1], &[2], &[3], &[4]]).await;
    let group = net.found(&[0, 1, 2, 3, 4]).await;
    net.link_all().await;
    net.meet(0, 2).await;
    let direct = net.direct(0, 2).await;
    let groups = net.core(0).account.groups();
    for change in 0..changes {
        groups.rename(group, format!("hiking {change}")).await.unwrap();
    }
    net.settle().await;
    let events: Vec<_> = (0..5)
        .map(|n| {
            let events = Arc::new(Timed::default());
            net.core(n).bus.subscribe(events.clone());
            events
        })
        .collect();
    let messages = net.core(0).account.messages();
    let to = net.id(2).peer;
    let mut phase = 0x2545_f491_4f6c_dd1d_u64;
    let mut times: [[Vec<Duration>; 3]; 2] = Default::default();
    let mut last = [None; 2];
    let mut counters = Vec::new();
    // The first ten of each are not counted.
    for sent in 1..=sends + 10 {
        if sent == 11 {
            times = Default::default();
            counters = (0..5).map(|n| timing(net.core(n))).collect();
        }
        for (of, conversation) in [direct, group].into_iter().enumerate() {
            think(&mut phase).await;
            let mut id = [of as u8; 16];
            id[..4].copy_from_slice(&sent.to_be_bytes());
            let (id, body) = (MessageId(id), format!("text {sent}"));
            let called = Instant::now();
            let view = if of == 0 {
                messages.send_text(to, id, body).await.unwrap()
            } else {
                groups.send_text(group, id, body).await.unwrap()
            };
            let replied = called.elapsed();
            let count = u64::from(sent);
            let came = async |n: usize| {
                let came = |e: &CoreEvent| stored(e, conversation, count);
                events[n].first(called, came).await - called
            };
            let first = came(2).await;
            let mut all = first;
            if of == 1 {
                all = all.max(came(3).await).max(came(4).await);
            }
            for (times, time) in times[of].iter_mut().zip([replied, first, all]) {
                times.push(time);
            }
            last[of] = Some(view.key);
        }
    }
    for (name, [replied, first, all]) in ["1:1", "group"].into_iter().zip(&mut times) {
        println!(
            "D {name} sends={sends} changes={changes} reply_us {} | notified_us {} | all_notified_us {}",
            spread(replied),
            spread(first),
            spread(all)
        );
    }
    for (n, before) in counters.iter().enumerate() {
        let name = format!("core {n}");
        println!("D per pair {}", per_send(&name, net.core(n), before, sends));
    }
    net.settle().await;
    assert_eq!(net.texts(4, group).await.len(), sends as usize + 10);
    assert_eq!(delivery(net.core(0), last[1].unwrap()).await, DeliveryState::SentDirect);
}

/// A group text over 0, 1 and 2 devices that pass it on: four people in a row, each linked to the next.
/// From the call to the notification. The number of texts is `PERF_SENDS`.
#[tokio::test]
#[ignore = "measurement"]
async fn measure_group_hops() {
    let sends = setting("PERF_SENDS", 200);
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    for n in 0..3 {
        net.link(n, n + 1).await;
    }
    net.settle().await;
    let events: Vec<_> = (0..4)
        .map(|n| {
            let events = Arc::new(Timed::default());
            net.core(n).bus.subscribe(events.clone());
            events
        })
        .collect();
    let groups = net.core(0).account.groups();
    let mut phase = 0x2545_f491_4f6c_dd1d_u64;
    let mut times: [Vec<Duration>; 3] = Default::default();
    // The first ten are not counted.
    for sent in 1..=sends + 10 {
        think(&mut phase).await;
        let mut id = [0; 16];
        id[..4].copy_from_slice(&sent.to_be_bytes());
        let called = Instant::now();
        let sending = groups.send_text(group, MessageId(id), format!("text {sent}"));
        sending.await.unwrap();
        for (events, times) in events[1..].iter().zip(&mut times) {
            let came = |e: &CoreEvent| stored(e, group, u64::from(sent));
            let came = events.first(called, came).await - called;
            if sent > 10 {
                times.push(came);
            }
        }
    }
    for (hops, times) in times.iter_mut().enumerate() {
        println!("E hops={hops} sends={sends} notified_us {}", spread(times));
    }
    // It went the long way, once.
    for (a, b) in [(0, 2), (0, 3), (1, 3)] {
        assert!(!net.linked(a, b).await);
    }
    assert_eq!(net.texts(3, group).await.len(), sends as usize + 10);
}

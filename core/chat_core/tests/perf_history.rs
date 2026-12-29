#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these measurements do not use.
#![allow(dead_code, unused_imports)]
//! Measurements of M9b: how long past conversations take from one device of a person to another one, and
//! what that does to a new text. Run them on an optimised build, one test at a time, with `--ignored
//! --nocapture`. The devices are cores of one process with real connections and encrypted databases.
//!
//! No clock of a device moves while something is measured. A hand-over that has to wait before it asks
//! again would never go on, and the test would fail, so no number holds such a wait. The actor's tick
//! (100 ms) and the least time between two reports to the app (250 ms) go by the real clock, as in the
//! app.
//!
//! SQLite is usually built with one page cache for a whole process (`SQLITE_ENABLE_MEMORY_MANAGEMENT`), so
//! the devices here would take pages of it from each other, which two real ones do not. Build with
//! `LIBSQLITE3_FLAGS=-USQLITE_ENABLE_MEMORY_MANAGEMENT` in a target folder of its own, and each has its
//! 2 MB for itself. The results say `cache=own` then, and else `cache=shared`.
//!
//! `PERF_RUNS` (5): how often each is measured, on new devices for a hand-over. `PERF_TEXTS`: how many
//! texts there are, a multiple of 100. `PERF_SENDS` (200): new texts of each kind in `live_text`.
include!("support/group_people.rs");
include!("support/history.rs");

use chat_core::storage_fixture::{
    GiveRow, HistoryAt, HistoryDbOp, HistoryDbReply, HistoryItem, HistoryPage, HistoryReply,
    MailboxReply,
};
use std::time::Instant;

const OLD: usize = 0;
const NEW: usize = 1;
const MINA: usize = 2;
/// The conversations with a past, and the friends they are with.
const FRIENDS: std::ops::Range<u8> = 21..121;

fn setting(name: &str, default: u32) -> u32 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}
fn runs() -> u32 {
    setting("PERF_RUNS", 5)
}
/// `chat_core` needs debug assertions for its test hooks, so those do not tell it.
fn build() -> &'static str {
    let exe = std::env::current_exe().unwrap();
    let release = exe.components().any(|part| part.as_os_str() == "release");
    let sqlite = rusqlite::Connection::open_in_memory().unwrap();
    let shared =
        "SELECT 1 FROM pragma_compile_options WHERE compile_options='ENABLE_MEMORY_MANAGEMENT'";
    let shared = sqlite.prepare(shared).unwrap().exists([]).unwrap();
    match (release, shared) {
        (true, false) => "release cache=own",
        (true, true) => "release cache=shared",
        (false, _) => "DEBUG",
    }
}
/// Median, 95th percentile and range, in ms.
fn spread(samples: &mut [Duration]) -> String {
    samples.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let at = |q: f64| ms(samples[((samples.len() - 1) as f64 * q).round() as usize]);
    format!(
        "median={:.1} p95={:.1} min={:.1} max={:.1}",
        at(0.5),
        at(0.95),
        at(0.0),
        at(1.0)
    )
}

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
    fn of(f: &Fixture) -> Arc<Self> {
        let events = Arc::new(Self::default());
        f.bus.subscribe(events.clone());
        events
    }
    /// When the event came with which `enough` was so, looking at each one from the first on.
    async fn when(&self, limit: u64, mut enough: impl FnMut(&CoreEvent) -> bool) -> Instant {
        let mut seen = 0;
        let work = async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                {
                    let events = self.events.lock().unwrap();
                    for (at, event) in &events[seen..] {
                        if enough(event) {
                            return *at;
                        }
                    }
                    seen = events.len();
                }
                changed.await;
            }
        };
        let limit = Duration::from_secs(limit);
        tokio::time::timeout(limit, work)
            .await
            .expect("it did not come")
    }
    fn forget(&self) {
        self.events.lock().unwrap().clear();
    }
}
fn stands(event: &CoreEvent, role: HistoryRole, state: HistoryState) -> bool {
    matches!(event, CoreEvent::HistoryChanged { views }
        if views.iter().any(|v| v.role == role && v.state == state))
}

type Timing = BTreeMap<&'static str, [u64; 3]>;
fn timing(f: &Fixture) -> Timing {
    f.account.storage_test_fixture().message_timing()
}
/// What the storage worker of a core ran since `before`, by kind, the longest first.
fn work(f: &Fixture, before: &Timing) -> String {
    let mut kinds: Vec<_> = timing(f)
        .into_iter()
        .map(|(kind, now)| {
            let was = before.get(kind).copied().unwrap_or_default();
            (kind, now[0] - was[0], (now[1] - was[1]) as f64 / 1e6)
        })
        .filter(|kind| kind.1 > 0)
        .collect();
    kinds.sort_by(|x, y| y.2.total_cmp(&x.2));
    let line = kinds.iter().take(4);
    let line = line.map(|(kind, count, ms)| format!("{kind} {count}x {ms:.0}ms"));
    line.collect::<Vec<_>>().join(", ")
}
async fn run(f: &Fixture, sql: &str) {
    f.account.storage_test_fixture().sql(sql).await.unwrap();
}
async fn count(f: &Fixture, what: &str) -> u64 {
    let sql = format!("SELECT count(*) FROM {what}");
    let rows = f.account.storage_test_fixture().sql(&sql).await.unwrap();
    match rows[0][0] {
        rusqlite::types::Value::Integer(n) => n as u64,
        _ => panic!("no number"),
    }
}

/// `texts` that a hand-over gives, in 100 conversations, of 20 Korean letters and a number each. One more
/// for each six of them failed and does not go.
async fn fill(f: &Fixture, texts: u32) {
    assert_eq!(texts % 100, 0);
    let given = texts / 100;
    let goes = |n: &u32| n - (n + 2) / 7 == given && n % 7 != 5;
    past(f, FRIENDS, (given..).find(goes).unwrap()).await;
    let line = "가".repeat(20);
    run(f, &format!("UPDATE message SET body='{line} '||body")).await;
}
/// The old device with a past, and the new one, with a session. The past is 1:1 texts, or all in groups that
/// the new device came into after those texts, so that they do not come by the group.
async fn two(texts: u32, in_groups: bool) -> GroupNet {
    let net = GroupNet::new(&[&[OLD, NEW]]).await;
    if in_groups {
        for group in fill_groups(&net, &[OLD], texts).await {
            net.admit(group, OLD, &[NEW]).await;
            net.reread(group, &[OLD, NEW]).await;
        }
    } else {
        fill(net.core(OLD), texts).await;
    }
    net.link(OLD, NEW).await;
    for n in [OLD, NEW] {
        net.core(n).account.mailbox_sync_now().await.unwrap();
    }
    net.settle().await;
    net
}
struct Took {
    /// Until the app can show all conversations: it was told of each, and got the list.
    list: Duration,
    /// Until the new device says that it has all, and until the old one does.
    here: Duration,
    told: Duration,
}
/// From the call that the button makes. What limits it: one page is out at a time, so the parts of a page
/// add up. The old device reads it, it goes over, the new one stores it, and each of the two databases
/// has one worker. The line of the workers shows how much of the time they had. The rest is the
/// connection, the coding of the page and the turns of the two actors. The more texts there are, the less
/// of a database fits into its cache of 2 MB, so a page takes longer.
async fn hand_over(texts: u32, in_groups: bool) -> Took {
    let net = two(texts, in_groups).await;
    let (old, new) = (net.core(OLD), net.core(NEW));
    let (at_old, at_new) = (Timed::of(old), Timed::of(new));
    let to = installation(new).await;
    let talks = if in_groups {
        GROUPS as usize
    } else {
        FRIENDS.len()
    };
    let had = count(new, "message").await;
    let before = [timing(old), timing(new)];
    let since = Instant::now();
    old.account.history().give(to).await.unwrap();
    let list = async {
        let mut named = BTreeSet::new();
        at_new
            .when(60, |event| {
                if let CoreEvent::MessagesChanged { conversation, .. } = event {
                    named.insert(*conversation);
                }
                named.len() == talks
            })
            .await;
        let messages = new.account.messages();
        let (mut shown, mut next) = (0, None);
        loop {
            let page = messages.list_conversations(next, 50).await.unwrap();
            shown += page.items.len();
            next = page.next;
            if next.is_none() {
                break;
            }
        }
        assert_eq!(shown, talks);
        since.elapsed()
    };
    let here = at_new.when(1_800, |e| stands(e, HistoryRole::Take, HistoryState::Done));
    let told = at_old.when(1_800, |e| stands(e, HistoryRole::Give, HistoryState::Done));
    let (list, here, told) = tokio::join!(list, here, told);
    let took = Took {
        list,
        here: here - since,
        told: told - since,
    };
    // Pages get slower when each quarter takes longer than the one before.
    let quarters = [1, 2, 3].map(|part| {
        let events = at_new.events.lock().unwrap();
        let there = |e: &CoreEvent| {
            matches!(e, CoreEvent::HistoryChanged { views }
                if views.iter().any(|v| v.role == HistoryRole::Take && v.count * 4 >= u64::from(texts) * part))
        };
        let at = events.iter().find(|(_, event)| there(event)).unwrap().0;
        (at - since).as_millis()
    });
    println!(
        "  list {:.0} ms, quarters {quarters:?} ms, all here {:.0} ms, old device told {:.0} ms | old: {} | new: {}",
        took.list.as_secs_f64() * 1e3,
        took.here.as_secs_f64() * 1e3,
        took.told.as_secs_f64() * 1e3,
        work(old, &before[0]),
        work(new, &before[1])
    );
    // The work was done.
    all_is_there(old, new).await;
    assert_eq!(count(new, "message").await - had, count(old, GIVEN).await);
    took
}
async fn hand_overs(name: &str, texts: u32, in_groups: bool) {
    let texts = setting("PERF_TEXTS", texts);
    let mut took: [Vec<Duration>; 3] = Default::default();
    for _ in 0..runs() {
        let one = hand_over(texts, in_groups).await;
        for (all, one) in took.iter_mut().zip([one.list, one.here, one.told]) {
            all.push(one);
        }
    }
    let [list, here, told] = &mut took;
    println!(
        "{name} build={} conversations={} texts={texts} runs={} list_ms {} | all_here_ms {} | old_told_ms {}",
        build(),
        if in_groups {
            GROUPS as usize
        } else {
            FRIENDS.len()
        },
        runs(),
        spread(list),
        spread(here),
        spread(told)
    );
}

/// The goal is 1 s for `list_ms`. One text in each conversation, so nothing but the heads takes time.
/// `ten_thousand` and `hundred_thousand` print the same number for a long past: `Give` then counts all
/// texts before the first page goes.
#[tokio::test]
#[ignore = "measurement"]
async fn heads() {
    hand_overs("heads", 100, false).await;
}

/// The goal is 15 s for `all_here_ms`.
#[tokio::test]
#[ignore = "measurement"]
async fn ten_thousand() {
    hand_overs("ten_thousand", 10_000, false).await;
}

/// As `ten_thousand`, but all texts are in 5 groups, whose texts the new device stores in another way.
#[tokio::test]
#[ignore = "measurement"]
async fn group_texts() {
    hand_overs("group_texts", 10_000, true).await;
}

/// No goal. Ten times `ten_thousand`, or a page gets slower the more there is.
#[tokio::test]
#[ignore = "measurement"]
async fn hundred_thousand() {
    hand_overs("hundred_thousand", 100_000, false).await;
}

/// The goal is 50 ms for the median. A text that the old device writes for a contact, one that the new
/// device writes, and one that the contact writes, by turns, from the call to the notification.
/// - `alone`: with no hand-over, which tells what the hand-over adds.
/// - `during`: while pages go over. A hand-over that stops for another reason than its end fails the test.
/// - `start`: called right after the button, so they wait for its whole turn and meet the first pages. There
///   are no group texts here; with long groups that turn is longer (`long_logs_hold_the_turn`).
///
/// What limits it: a text needs the actor and the storage worker of a device, and waits when they are at a
/// page. Up to 99 ms go by before each text, so that it does not follow the end of the last one. That wait
/// is not in the numbers.
#[tokio::test]
#[ignore = "measurement"]
async fn live_text() {
    let (texts, sends) = (setting("PERF_TEXTS", 100_000), setting("PERF_SENDS", 200));
    let net = GroupNet::new(&[&[OLD, NEW], &[MINA]]).await;
    fill(net.core(OLD), texts).await;
    net.link(OLD, NEW).await;
    net.meet(OLD, MINA).await;
    let mina = net.id(MINA).peer;
    net.core(NEW).account.connect_account(mina).await.unwrap();
    net.connected(NEW, MINA).await;
    let direct = net.direct(OLD, MINA).await;
    for n in [OLD, NEW] {
        net.core(n).account.mailbox_sync_now().await.unwrap();
    }
    net.settle().await;
    let events = [OLD, NEW, MINA].map(|n| Timed::of(net.core(n)));
    let (old, new) = (net.core(OLD), net.core(NEW));
    let to = installation(new).await;
    // How many texts of the others each device has.
    let mut unread = [0u64; 3];
    let mut sent = 0u32;
    let mut phase = 0x2545_f491_4f6c_dd1d_u64;
    let mut hand_overs = 0u64;
    let ways = [
        "old to contact",
        "new to contact",
        "contact to old",
        "contact to new",
    ];
    // What came by a hand-over goes, so that it is all new again.
    let clean = async || {
        let past = format!("conversation<>X'{}'", hex(&direct.0));
        run(new, &format!("DELETE FROM processed_ct WHERE hash IN (SELECT payload_hash FROM message WHERE {past})")).await;
        run(new, &format!("DELETE FROM message WHERE {past}")).await;
        events.iter().for_each(|events| events.forget());
    };
    for (name, during) in [("alone", false), ("during", true)] {
        let mut times: [Vec<Duration>; 4] = Default::default();
        let (mut late, mut before) = (0, [timing(old), timing(new)]);
        // The first ten of each make the sessions warm.
        let warm = if during { 0 } else { 10 };
        while times[0].len() < (sends + warm) as usize {
            if during && !is_running(new) {
                if hand_overs > 0 {
                    assert_eq!(stage(new, HistoryRole::Take), Some(HistoryState::Done));
                }
                clean().await;
                old.account.history().give(to).await.unwrap();
                let runs = |e: &CoreEvent| stands(e, HistoryRole::Take, HistoryState::Running);
                events[NEW].when(60, runs).await;
                hand_overs += 1;
            }
            let mut round = Vec::new();
            for from in [OLD, NEW, MINA] {
                think(&mut phase).await;
                sent += 1;
                for n in heard_by(from) {
                    unread[*n] += 1;
                }
                round.extend(text(&net, &events, direct, from, sent, unread).await);
            }
            if during && !is_running(new) {
                late += 1;
                continue;
            }
            for (times, time) in times.iter_mut().zip(round) {
                times.push(time);
            }
            if !during && times[0].len() == warm as usize {
                before = [timing(old), timing(new)];
            }
        }
        println!(
            "live_text {name} build={} texts={texts} sends={sends} hand_overs={hand_overs} texts_handed_over={} rounds_after_the_end={late} | old: {} | new: {}",
            build(),
            // Each but the last one got to its end.
            u64::from(texts) * hand_overs.max(1) - u64::from(texts) + last_count(new),
            work(old, &before[0]),
            work(new, &before[1])
        );
        let mut all = Vec::new();
        for (way, times) in ways.into_iter().zip(&mut times) {
            times.drain(..warm as usize);
            all.extend_from_slice(times);
            println!("live_text {name} {way}: ms {}", spread(times));
        }
        println!("live_text {name} all: ms {}", spread(&mut all));
    }
    // The last one gets to its end too.
    let done = |e: &CoreEvent| stands(e, HistoryRole::Take, HistoryState::Done);
    events[NEW].when(1_800, done).await;

    let mut times: [Vec<Duration>; 3] = Default::default();
    let rounds = (sends / 10).max(1);
    for _ in 0..rounds {
        net.until(async || is_over(old, new)).await;
        clean().await;
        forget_the_give(old).await;
        net.settle().await;
        sent += 2;
        unread.iter_mut().for_each(|count| *count += 1);
        let history = old.account.history();
        let (given, mine, theirs) = tokio::join!(
            history.give(to),
            text(&net, &events, direct, OLD, sent - 1, unread),
            text(&net, &events, direct, MINA, sent, unread),
        );
        given.unwrap();
        for (times, time) in times.iter_mut().zip(mine.into_iter().chain(theirs)) {
            times.push(time);
        }
        history.stop(to).await.unwrap();
    }
    for (way, times) in [ways[0], ways[2], ways[3]].into_iter().zip(&mut times) {
        println!(
            "live_text start {way}: texts={texts} runs={rounds} ms {}",
            spread(times)
        );
    }
}
/// The devices that a text of this one shows up on.
fn heard_by(from: usize) -> &'static [usize] {
    if from == MINA { &[OLD, NEW] } else { &[MINA] }
}
/// Writes a text, and returns how long it took to each device that hears of it. `unread`: how many the
/// devices have then.
async fn text(
    net: &GroupNet,
    events: &[Arc<Timed>; 3],
    direct: ConversationId,
    from: usize,
    number: u32,
    unread: [u64; 3],
) -> Vec<Duration> {
    let mut id = [0; 16];
    id[..4].copy_from_slice(&number.to_be_bytes());
    let peer = net.id(if from == MINA { OLD } else { MINA }).peer;
    let called = Instant::now();
    let messages = net.core(from).account.messages();
    let sending = messages.send_text(peer, MessageId(id), format!("text {number}"));
    sending.await.unwrap();
    let mut times = Vec::new();
    for n in heard_by(from) {
        let came = |e: &CoreEvent| stored(e, direct, unread[*n]);
        times.push(events[*n].when(30, came).await - called);
    }
    times
}
/// How a hand-over stands, as the app of a device was told last.
fn stage(f: &Fixture, role: HistoryRole) -> Option<HistoryState> {
    let views = changes(f).pop().unwrap_or_default();
    let view = views.into_iter().find(|v| v.role == role);
    view.map(|view| view.state)
}
/// How many texts the last hand-over brought so far.
fn last_count(new: &Fixture) -> u64 {
    let views = changes(new).pop().unwrap_or_default();
    let view = views.into_iter().find(|v| v.role == HistoryRole::Take);
    view.map_or(0, |view| view.count)
}
fn is_running(new: &Fixture) -> bool {
    use HistoryState::{Finishing, Running};
    matches!(stage(new, HistoryRole::Take), Some(Running | Finishing))
}
/// Neither device waits for the other one any more.
fn is_over(old: &Fixture, new: &Fixture) -> bool {
    use HistoryState::{Finishing, Running, Waiting};
    let stages = [stage(old, HistoryRole::Give), stage(new, HistoryRole::Take)];
    !stages
        .iter()
        .any(|stage| matches!(stage, Some(Running | Finishing | Waiting)))
}
/// The device has its `count`th unread text of the conversation.
fn stored(event: &CoreEvent, conversation: ConversationId, count: u64) -> bool {
    matches!(event, CoreEvent::Notify { items }
        if items.iter().any(|i| i.conversation == conversation && i.unread == count))
}
/// A pause of 0 to 99 ms in a fixed order.
async fn think(state: &mut u64) {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    tokio::time::sleep(Duration::from_millis(*state % 100)).await;
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The first start after the update builds three indexes on `message`, and the app shows nothing
/// before that. Beside it an open of the same database without an upgrade, as an app does each time.
///
/// What limits it: the storage worker reads and decrypts the whole table with a cache of 2 MB. The file
/// is in the cache of the system here, which it is not after a phone was restarted.
#[tokio::test]
#[ignore = "measurement"]
async fn first_open() {
    let texts = setting("PERF_TEXTS", 100_000);
    let mut net = GroupNet::new(&[&[OLD]]).await;
    fill(net.core(OLD), texts).await;
    let rows = count(net.core(OLD), "message").await;
    net.stop(OLD).await;
    let dir = net.cores[OLD].dir.take().unwrap();
    let open = async || {
        let since = Instant::now();
        let store = SqlFixture::open(dir.path(), support::protector())
            .await
            .unwrap();
        let took = since.elapsed();
        store.close().await;
        took
    };
    let (mut first, mut usual) = (Vec::new(), Vec::new());
    for _ in 0..runs() {
        SqlFixture::downgrade_to_v9(dir.path(), support::protector()).unwrap();
        first.push(open().await);
        usual.push(open().await);
    }
    let files = std::fs::read_dir(dir.path()).unwrap();
    let bytes: u64 = files
        .map(|file| file.unwrap().metadata().unwrap().len())
        .sum();
    println!(
        "first_open build={} messages={rows} files_mb={:.1} runs={} first_ms {} | usual_ms {}",
        build(),
        bytes as f64 / 1e6,
        runs(),
        spread(&mut first),
        spread(&mut usual)
    );
}

/// How many groups `fill_groups` makes.
const GROUPS: u32 = 5;
/// The texts that a hand-over gives. Those of a group's own log lines (kind 8) and failed ones do not go.
const GIVEN: &str = "message WHERE kind=1 AND outcome<>3";

/// A group that nobody else has been in, with `texts` texts of the old device. None of them ever counts as
/// sent.
async fn fill_alone(net: &GroupNet, texts: u32) -> GroupId {
    let (old, group) = (net.core(OLD), net.found(&[OLD]).await);
    let (me, device) = (hex(&net.id(OLD).peer.0), hex(&net.id(OLD).installation.0));
    let id = hex(&group.0);
    let numbers =
        format!("WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM t WHERE i<{texts})");
    let text = "CAST(printf('%016d',i) AS BLOB)";
    for sql in [
        format!(
            "{numbers} INSERT INTO message SELECT X'{id}',X'{me}',X'{device}',{text},i,zeroblob(32),zeroblob(32),{WALL}+i,{WALL}+i,'{} '||i,1,0,NULL,NULL,1,0,NULL,NULL,X'',1 FROM t",
            "가".repeat(20)
        ),
        format!(
            "{numbers} INSERT INTO group_text SELECT X'{id}',{text},CAST(printf('%032d',i) AS BLOB),zeroblob(32),1,1 FROM t"
        ),
    ] {
        run(old, &sql).await;
    }
    group
}

/// `GROUPS` groups of these devices with `texts` texts in all, all in the old device. One in five is its own.
/// They are from the same time as the 1:1 texts of `fill`. The rows are copies of a real one, so a real log
/// of that length is as long but has more states.
async fn fill_groups(net: &GroupNet, devices: &[usize], texts: u32) -> Vec<GroupId> {
    let old = net.core(OLD);
    let me = hex(&net.id(OLD).peer.0);
    let device = hex(&net.id(OLD).installation.0);
    let mut groups = Vec::new();
    for _ in 0..GROUPS {
        let group = net.found(devices).await;
        net.store(OLD)
            .group_seal(group, &"가".repeat(20))
            .await
            .unwrap();
        let id = hex(&group.0);
        // With the real one.
        let each = texts / GROUPS - 1;
        let own = "i%5=0";
        // Four other people, each with one device.
        let other = "CAST(printf('%032d',i%5) AS BLOB)";
        // Hashes and ids are random, so neither is in the order in which the rows came.
        let hash = format!("CAST(printf('%032d',i*7919%{each}) AS BLOB)");
        let text = format!("CAST(printf('%016d',i*7907%{each}) AS BLOB)");
        let at = format!("{WALL}-10000000+i*{}", 11 * GROUPS);
        let numbers =
            format!("WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM t WHERE i<{each})");
        for sql in [
            format!(
                "{numbers} INSERT INTO group_entry(conversation,hash,kind,epoch,commit_hash,parent,body,maker_peer,maker_install,msg_id,tag,state,recorded_at_ms)
                 SELECT conversation,{hash},kind,epoch,commit_hash,parent,body,iif({own},maker_peer,{other}),iif({own},maker_install,{other}),{text},{text},state,recorded_at_ms
                 FROM t,(SELECT * FROM group_entry WHERE conversation=X'{id}' AND kind=2 AND msg_id IS NOT NULL LIMIT 1)"
            ),
            format!(
                "{numbers} INSERT INTO message SELECT X'{id}',iif({own},X'{me}',{other}),iif({own},X'{device}',{other}),{text},i+100,zeroblob(32),{hash},
                 {at},{at},'{} '||i,{own},{own},{WALL},NULL,1,0,NULL,NULL,X'',1 FROM t",
                "가".repeat(20)
            ),
            format!(
                "{numbers} INSERT INTO group_text SELECT X'{id}',{text},{hash},zeroblob(32),1,1 FROM t WHERE {own}"
            ),
            format!("UPDATE conversation SET lamport_max={each}+100 WHERE id=X'{id}'"),
        ] {
            run(old, &sql).await;
        }
        groups.push(group);
    }
    groups
}
async fn page_of(store: &SqlFixture, give: &GiveRow, at: HistoryAt) -> HistoryPage {
    let op = HistoryDbOp::Page {
        to: give.to,
        id: give.id,
        at,
        got: 0,
        now: WALL,
    };
    match store.history_op(op).await.unwrap() {
        HistoryDbReply::Page(page) => page,
        _ => panic!("no page"),
    }
}
/// `runs` times this, as whoever asks for it sees it.
async fn timed<T>(name: &str, work: impl AsyncFnMut() -> T) -> T {
    timed_after(name, async || (), work).await
}
/// The same with something before each run that is not measured.
async fn timed_after<T>(
    name: &str,
    mut before: impl AsyncFnMut(),
    mut work: impl AsyncFnMut() -> T,
) -> T {
    let (mut times, mut last) = (Vec::new(), None);
    for _ in 0..runs() {
        before().await;
        let since = Instant::now();
        last = Some(work().await);
        times.push(since.elapsed());
    }
    println!("long_logs {name}: ms {}", spread(&mut times));
    last.unwrap()
}
/// No device has given anything yet.
async fn forget_the_give(f: &Fixture) {
    run(f, "DELETE FROM history_give").await;
    run(f, "DELETE FROM history_skip").await;
}

/// The steps that grow with what the old device has, each on its own, with as many 1:1 texts as group
/// texts (`PERF_TEXTS`, 100,000 each).
///
/// The actor waits for each of them in its turn, so for that long the device takes and sends no text. The
/// answering side also ends a session when a request takes 10 s. So both are the limits to hold these
/// against, and a phone is several times slower than this PC.
///
/// The new device was in the groups before all their texts. That is the worst case for `Give`, which puts
/// every text off that the new device can get from its group. A phone that was just linked can get none.
///
/// What limits them: one storage worker, which reads and decrypts all rows with a cache of 2 MB.
#[tokio::test]
#[ignore = "measurement"]
async fn long_logs_hold_the_turn() {
    let texts = setting("PERF_TEXTS", 100_000);
    let mut net = GroupNet::new(&[&[OLD, NEW]]).await;
    fill(net.core(OLD), texts).await;
    net.link(OLD, NEW).await;
    // After the devices told each other of their groups, so the new one does not ask for these rows.
    let groups = fill_groups(&net, &[OLD, NEW], texts).await;
    net.settle().await;
    let to = net.id(NEW).installation;
    println!(
        "long_logs build={} direct_texts={texts} groups={GROUPS} group_texts={texts} own_group_texts={} runs={}",
        build(),
        texts / 5,
        runs()
    );
    {
        // Through the actor. The first is what the person sees before the button, the second is the button.
        let (old, new) = (net.core(OLD), net.core(NEW));
        let summary = async || old.account.history().summary().await.unwrap().texts;
        let there = timed("summary", summary).await;
        assert_eq!(there, u64::from(texts) * 2);
        // The turn has `Give`, then the rows with the unsent count, and `Summary` for the offer. What the
        // new device asks for after that is stopped.
        let before = async || {
            old.account.history().stop(to).await.unwrap();
            net.until(async || is_over(old, new)).await;
            net.settle().await;
            forget_the_give(old).await;
        };
        let button = async || {
            let ops = timing(old)["History"][0];
            old.account.history().give(to).await.unwrap();
            assert!(
                timing(old)["History"][0] - ops >= 3,
                "no summary in the turn"
            );
        };
        timed_after("button, the first time", before, button).await;
        // Everything in the groups waits for the last step.
        let late = count(old, "history_skip WHERE late=1").await;
        assert!(late >= u64::from(texts), "{late}");
    }
    // Nobody asks for pages beside the ones that are measured.
    net.stop(NEW).await;
    let (old, store) = (net.core(OLD), net.store(OLD));
    forget_the_give(old).await;
    old.account.history().give(to).await.unwrap();
    let unsent = async || store.history_op(HistoryDbOp::Unsent).await.unwrap();
    timed("unsent count", unsent).await;
    let alone = fill_alone(&net, texts / 5).await;
    timed("unsent count, as many texts written alone", unsent).await;
    // Ten people came after that.
    let lines = format!(
        "WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM t WHERE i<10)
         INSERT INTO message SELECT X'{0}',CAST(printf('%032d',i) AS BLOB),zeroblob(32),CAST(printf('%016d',i) AS BLOB),{texts}+i,zeroblob(32),zeroblob(32),{WALL}*2,{WALL}*2,'x',0,0,NULL,NULL,1,0,NULL,NULL,X'',3 FROM t",
        hex(&alone.0)
    );
    run(old, &lines).await;
    timed("unsent count, and then ten people came", unsent).await;
    let forget = async |group: &GroupId| {
        for table in ["message", "group_text"] {
            let id = hex(&group.0);
            run(old, &format!("DELETE FROM {table} WHERE conversation=X'{id}'")).await;
        }
    };
    forget(&alone).await;
    // The count looks at each group on its own.
    let mut single = Vec::new();
    for _ in 0..100 {
        single.push(fill_alone(&net, 1).await);
    }
    timed("unsent count, 100 groups with one text written alone", unsent).await;
    for group in &single {
        forget(group).await;
    }

    // Read once and not with each page: this counts the unsent texts too.
    let rows = store.history_op(HistoryDbOp::Rows).await.unwrap();
    let HistoryDbReply::Rows { mut gives, .. } = rows else {
        panic!("no rows")
    };
    let given = gives.remove(0);
    let page = timed("page of heads", async || {
        page_of(&store, &given, HistoryAt::Heads { after: None }).await
    })
    .await;
    assert_eq!(page.items.len(), FRIENDS.len() + groups.len());
    let first = HistoryAt::Texts { before: None };
    let page = timed("page of texts, the first", async || {
        page_of(&store, &given, first).await
    })
    .await;
    // Each run takes the page after the last one, as one that was just read is in the cache.
    let mut next = HistoryAt::Texts {
        before: Some((WALL - 10_000_000 + u64::from(texts) * 5, 0)),
    };
    let mut further = async || {
        let page = page_of(&store, &given, next).await;
        next = page.next.unwrap();
        page
    };
    timed("page of texts, further on", &mut further).await;
    // The first one of these also passes the texts that failed, so it is not among them.
    let begin = page_of(&store, &given, HistoryAt::Last { after: 0 }).await;
    let mut next = begin.next.unwrap();
    let mut further = async || {
        let page = page_of(&store, &given, next).await;
        next = page.next.unwrap();
        page
    };
    let put_off = timed("last page, texts of one group", &mut further).await;
    assert!(put_off.items.len() > 100);
    the_slowest_link(&[page, put_off]);

    // All texts of the groups are newer than all others, and the first page has to pass them.
    let newer = "UPDATE message SET sent_at_ms=sent_at_ms+20000000 WHERE conversation IN (SELECT id FROM conversation WHERE kind=2)";
    run(old, newer).await;
    let passes = format!("page of texts that passes {texts} put-off ones first");
    timed(&passes, async || page_of(&store, &given, first).await).await;

    // One new text in each group, so one page has the heads of them all.
    let max = "UPDATE history_give SET max_row=(SELECT max(rowid) FROM message)";
    run(old, max).await;
    let rows = "SELECT max(rowid) FROM message";
    let rows = store.sql(rows).await.unwrap();
    let rusqlite::types::Value::Integer(row) = rows[0][0] else {
        panic!("no row")
    };
    let new = HistoryAt::Last { after: row as u64 };
    assert!(page_of(&store, &given, new).await.items.is_empty());
    for group in &groups {
        store.group_seal(*group, "new").await.unwrap();
    }
    let page = timed("last page, a new text in each group", async || {
        page_of(&store, &given, new).await
    })
    .await;
    let heads = page
        .items
        .iter()
        .filter(|item| matches!(item, HistoryItem::Head(_)));
    assert_eq!(heads.count(), groups.len());

    // The new device has got nothing yet of a long log of 1:1 texts.
    let device = hex(&to.0);
    for sql in [
        "INSERT INTO mailbox_store(conversation,sender_peer,sender_install,kind,msg_id,hash,body,recorded_at_ms)
         SELECT m.conversation,m.sender_peer,m.sender_install,1,m.msg_id,CAST(printf('%032d',m.rowid) AS BLOB),zeroblob(400),0
         FROM message m JOIN conversation c ON c.id=m.conversation WHERE c.kind=1 AND m.outcome<>3".to_owned(),
        format!("INSERT OR REPLACE INTO mailbox_cursor VALUES(X'{device}',1)"),
    ] {
        run(old, &sql).await;
    }
    let behind = count(old, "mailbox_store").await;
    assert!(behind >= u64::from(texts));
    let name = format!("last page, a new text in each group, {behind} log rows behind");
    timed(&name, async || page_of(&store, &given, new).await).await;
    // There is no session here, so `Summary` is asked for beside it.
    let button = async || {
        old.account.history().give(to).await.unwrap();
        store
            .history_op(HistoryDbOp::Summary { now: WALL })
            .await
            .unwrap();
    };
    let name = format!("button, the first time, {behind} log rows behind");
    timed_after(&name, async || forget_the_give(old).await, button).await;
}
/// No measurement: the network of the tests cannot be made slow. A page goes over once it is read, and the
/// new device waits 30 s for it (`PAGE_LIMIT`). The answering side has 10 s for a request, but not for the
/// way: its write ends when QUIC has taken the page into its send buffer, and that has room for 10 MB.
fn the_slowest_link(pages: &[HistoryPage]) {
    let bytes = pages.iter().map(|page| {
        let reply = MailboxReply::History(HistoryReply::Page(page.clone()));
        reply.inner().len()
    });
    let bytes = bytes.max().unwrap();
    let speed = |seconds: usize| bytes as f64 * 8.0 / 1000.0 / seconds as f64;
    println!(
        "long_logs page bytes={bytes} items={}: the 30 s of the new device end below {:.1} kbit/s. If the 10 s of the answering side counted for the way: {:.1} kbit/s",
        pages[0].items.len(),
        speed(30),
        speed(10)
    );
}

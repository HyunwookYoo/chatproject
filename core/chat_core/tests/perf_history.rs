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
//! SQLite is built with one page cache for a whole process (`SQLITE_ENABLE_MEMORY_MANAGEMENT`), so the
//! devices here take pages of it from each other. On devices of their own each has its 2 MB for itself. So
//! above about 5,000 texts a page costs the old device several times what it does alone, and a hand-over
//! looks slower here than between two devices as fast as this one.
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
    match exe.components().any(|part| part.as_os_str() == "release") {
        true => "release",
        false => "DEBUG",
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
/// The old device with a past, and the new one, with a session.
async fn two(texts: u32) -> GroupNet {
    let net = GroupNet::new(&[&[OLD, NEW]]).await;
    fill(net.core(OLD), texts).await;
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
async fn hand_over(texts: u32) -> Took {
    let net = two(texts).await;
    let (old, new) = (net.core(OLD), net.core(NEW));
    let (at_old, at_new) = (Timed::of(old), Timed::of(new));
    let to = installation(new).await;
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
                named.len() == FRIENDS.len()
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
        assert_eq!(shown, FRIENDS.len());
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
    assert_eq!(count(new, "message").await, u64::from(texts));
    took
}
async fn hand_overs(name: &str, texts: u32) {
    let texts = setting("PERF_TEXTS", texts);
    let mut took: [Vec<Duration>; 3] = Default::default();
    for _ in 0..runs() {
        let one = hand_over(texts).await;
        for (all, one) in took.iter_mut().zip([one.list, one.here, one.told]) {
            all.push(one);
        }
    }
    let [list, here, told] = &mut took;
    println!(
        "{name} build={} conversations=100 texts={texts} runs={} list_ms {} | all_here_ms {} | old_told_ms {}",
        build(),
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
    hand_overs("heads", 100).await;
}

/// The goal is 15 s for `all_here_ms`.
#[tokio::test]
#[ignore = "measurement"]
async fn ten_thousand() {
    hand_overs("ten_thousand", 10_000).await;
}

/// No goal. Ten times `ten_thousand`, or a page gets slower the more there is.
#[tokio::test]
#[ignore = "measurement"]
async fn hundred_thousand() {
    hand_overs("hundred_thousand", 100_000).await;
}

/// The goal is 50 ms for the median. A text that the old device writes for a contact, one that the new
/// device writes, and one that the contact writes, by turns, from the call to the notification. First with
/// no hand-over, which tells what the hand-over adds, and then only while one runs.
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
    let mut hand_overs = 0;
    for (name, during) in [("alone", false), ("during", true)] {
        let mut times: [Vec<Duration>; 4] = Default::default();
        let (mut late, mut before) = (0, [timing(old), timing(new)]);
        // The first ten of each make the sessions warm.
        let warm = if during { 0 } else { 10 };
        while times[0].len() < (sends + warm) as usize {
            if during && !is_running(new) {
                // What came the last time goes, so that it is all new again.
                let past = format!("conversation<>X'{}'", hex(&direct.0));
                run(new, &format!("DELETE FROM processed_ct WHERE hash IN (SELECT payload_hash FROM message WHERE {past})")).await;
                run(new, &format!("DELETE FROM message WHERE {past}")).await;
                events.iter().for_each(|events| events.forget());
                old.account.history().give(to).await.unwrap();
                let runs = |e: &CoreEvent| stands(e, HistoryRole::Take, HistoryState::Running);
                events[NEW].when(60, runs).await;
                hand_overs += 1;
            }
            let mut round = Vec::new();
            for from in [OLD, NEW, MINA] {
                think(&mut phase).await;
                sent += 1;
                let mut id = [0; 16];
                id[..4].copy_from_slice(&sent.to_be_bytes());
                let peer = net.id(if from == MINA { OLD } else { MINA }).peer;
                let at: &[usize] = if from == MINA { &[OLD, NEW] } else { &[MINA] };
                let called = Instant::now();
                let messages = net.core(from).account.messages();
                let sending = messages.send_text(peer, MessageId(id), format!("text {sent}"));
                sending.await.unwrap();
                for n in at {
                    unread[*n] += 1;
                    let came = |e: &CoreEvent| stored(e, direct, unread[*n]);
                    round.push(events[*n].when(30, came).await - called);
                }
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
            "live_text {name} build={} texts={texts} sends={sends} hand_overs={hand_overs} rounds_after_the_end={late} | old: {} | new: {}",
            build(),
            work(old, &before[0]),
            work(new, &before[1])
        );
        let mut all = Vec::new();
        let ways = [
            "old to contact",
            "new to contact",
            "contact to old",
            "contact to new",
        ];
        for (way, times) in ways.into_iter().zip(&mut times) {
            times.drain(..warm as usize);
            all.extend_from_slice(times);
            println!("live_text {name} {way}: ms {}", spread(times));
        }
        println!("live_text {name} all: ms {}", spread(&mut all));
    }
}
/// As the app of the new device was told last.
fn is_running(new: &Fixture) -> bool {
    let views = changes(new).pop().unwrap_or_default();
    views
        .iter()
        .any(|v| v.role == HistoryRole::Take && v.state == HistoryState::Running)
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

/// The first start after the update builds the index on `message(sent_at_ms)`, and the app shows nothing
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

/// How many groups `long_logs` has.
const GROUPS: u32 = 5;

/// The old device with `texts` 1:1 texts and as many in the logs of `GROUPS` groups, all of which the new
/// device may have. One in five is its own. It has no session. The rows are copies of a real one, so a
/// real log of that length is as long but has more states.
async fn long_logs(texts: u32) -> (GroupNet, Vec<GroupId>) {
    let net = GroupNet::new(&[&[OLD, NEW]]).await;
    let old = net.core(OLD);
    fill(old, texts).await;
    let me = hex(&net.id(OLD).peer.0);
    let device = hex(&net.id(OLD).installation.0);
    let mut groups = Vec::new();
    for _ in 0..GROUPS {
        let group = net.found(&[OLD, NEW]).await;
        net.store(OLD)
            .group_seal(group, &"가".repeat(20))
            .await
            .unwrap();
        let id = hex(&group.0);
        let each = texts / GROUPS;
        let own = "i%5=0";
        // Four other people, each with one device.
        let other = "CAST(printf('%032d',i%5) AS BLOB)";
        let text = "CAST(printf('%016d',i) AS BLOB)";
        let numbers =
            format!("WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM t WHERE i<{each})");
        for sql in [
            format!(
                "{numbers} INSERT INTO group_entry(conversation,hash,kind,epoch,commit_hash,parent,body,maker_peer,maker_install,msg_id,tag,state,recorded_at_ms)
                 SELECT conversation,CAST(printf('%032d',i) AS BLOB),kind,epoch,commit_hash,parent,body,iif({own},maker_peer,{other}),iif({own},maker_install,{other}),{text},{text},state,recorded_at_ms
                 FROM t,(SELECT * FROM group_entry WHERE conversation=X'{id}' AND kind=2 AND msg_id IS NOT NULL LIMIT 1)"
            ),
            format!(
                "{numbers} INSERT INTO message SELECT X'{id}',iif({own},X'{me}',{other}),iif({own},X'{device}',{other}),{text},i+100,zeroblob(32),CAST(printf('%032d',i) AS BLOB),
                 {WALL}+i,{WALL}+i,'{} '||i,{own},{own},{WALL},NULL,1,0,NULL,NULL,X'',1 FROM t",
                "가".repeat(20)
            ),
            format!(
                "{numbers} INSERT INTO group_text SELECT X'{id}',{text},CAST(printf('%032d',i) AS BLOB),zeroblob(32),1,1 FROM t WHERE {own}"
            ),
            format!("UPDATE conversation SET lamport_max={each}+100 WHERE id=X'{id}'"),
        ] {
            run(old, &sql).await;
        }
        groups.push(group);
    }
    (net, groups)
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
async fn timed<T>(name: &str, mut work: impl AsyncFnMut() -> T) -> T {
    let (mut times, mut last) = (Vec::new(), None);
    for _ in 0..runs() {
        let since = Instant::now();
        last = Some(work().await);
        times.push(since.elapsed());
    }
    println!("long_logs {name}: ms {}", spread(&mut times));
    last.unwrap()
}

/// The steps that grow with what the old device has, each on its own, with as many 1:1 texts as group
/// texts (`PERF_TEXTS`, 100,000 each).
///
/// The actor waits for each of them in its turn, so for that long the device takes and sends no text. The
/// answering side also ends a session when a request takes 10 s. So both are the limits to hold these
/// against, and a phone is several times slower than this PC.
///
/// What limits them: one storage worker, which reads and decrypts all rows with a cache of 2 MB.
#[tokio::test]
#[ignore = "measurement"]
async fn long_logs_hold_the_turn() {
    let texts = setting("PERF_TEXTS", 100_000);
    let (net, groups) = long_logs(texts).await;
    let (old, store, to) = (net.core(OLD), net.store(OLD), net.id(NEW).installation);
    println!(
        "long_logs build={} direct_texts={texts} groups={GROUPS} group_texts={texts} own_group_texts={} runs={}",
        build(),
        texts / 5,
        runs()
    );
    // Through the actor. The first is what the person sees before the button, the second is the button.
    let summary = async || old.account.history().summary().await.unwrap().texts;
    let there = timed("summary", summary).await;
    assert_eq!(there, u64::from(texts) * 2 + u64::from(GROUPS));
    let give = async || old.account.history().give(to).await.unwrap();
    timed("give, nothing new in the log of 1:1 texts", give).await;
    // Everything in the groups waits for the last step.
    let late = count(old, "history_skip WHERE late=1").await;
    assert!(late >= u64::from(texts), "{late}");
    let unsent = async || store.history_op(HistoryDbOp::Unsent).await.unwrap();
    timed("unsent count", unsent).await;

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
        before: Some((NOW * 1000 - 10_000_000 + u64::from(texts) * 5, 0)),
    };
    let mut further = async || {
        let page = page_of(&store, &given, next).await;
        next = page.next.unwrap();
        page
    };
    timed("page of texts, further on", &mut further).await;
    let mut next = HistoryAt::Last { after: 0 };
    let mut further = async || {
        let page = page_of(&store, &given, next).await;
        next = page.next.unwrap();
        page
    };
    let put_off = timed("last page, texts of one group", &mut further).await;
    assert!(put_off.items.len() > 100);
    the_slowest_link(&[page, put_off]);

    // One new text in each group, so one page has the heads of them all.
    let end = HistoryAt::Last {
        after: count(old, "message").await * 2,
    };
    let max = "UPDATE history_give SET max_row=(SELECT max(rowid) FROM message)";
    run(old, max).await;
    let rows = "SELECT max(rowid) FROM message";
    let rows = store.sql(rows).await.unwrap();
    let rusqlite::types::Value::Integer(row) = rows[0][0] else {
        panic!("no row")
    };
    assert!(page_of(&store, &given, end).await.items.is_empty());
    for group in &groups {
        store.group_seal(*group, "new").await.unwrap();
    }
    let new = HistoryAt::Last { after: row as u64 };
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
    timed(&format!("give, {behind} log rows behind"), give).await;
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

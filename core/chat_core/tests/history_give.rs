#![cfg(all(feature = "test-hooks", debug_assertions))]
//! M9b: what this device gives of its past conversations, in one store and without a network.
#[path = "support/m4_store.rs"]
#[allow(dead_code)]
mod support;

use std::collections::{BTreeMap, BTreeSet};

use chat_core::ErrorCode;
use chat_core::account::{InstallationId, PeerId};
use chat_core::group_fixture::{DeviceId, EntryHash, StayId};
use chat_core::storage_fixture::{
    ConversationId, Fixture, GiveRow, HeadOf, HistoryAt, HistoryDbOp, HistoryDbReply, HistoryEnd,
    HistoryHead, HistoryId, HistoryItem, HistoryPage, HistoryReply, HistorySummary, HistoryText,
    MailboxReply, MessageId, MessageKey, StartLine, TestPerson, carry,
};
use rusqlite::types::Value;

const NOW: u64 = 5_000;
const WEEK: u64 = 604_800_000;
const FRAME: usize = 61_434;
const ID: HistoryId = HistoryId([1; 16]);
const OTHER_ID: HistoryId = HistoryId([2; 16]);
const INVITE: u8 = 2;
const JOINED: u8 = 3;
const LEFT: u8 = 4;
const START: u8 = 8;
const ANSWER: u8 = 9;

fn hex(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("X'{digits}'")
}
fn or_null(value: Option<u64>) -> String {
    value.map_or("NULL".into(), |value| value.to_string())
}
/// The other person of a 1:1 conversation.
fn friend(n: u8) -> DeviceId {
    DeviceId {
        installation: InstallationId([n; 32]),
        peer: PeerId([n; 32]),
    }
}

/// A row of `message`. Its number is its id, its place and its time.
#[derive(Clone)]
struct Text {
    key: MessageKey,
    kind: u8,
    lamport: u64,
    sent_at: u64,
    body: String,
    outgoing: bool,
    outcome: u8,
    delivered: Option<u64>,
    read: Option<u64>,
    seen: bool,
    cancelled: bool,
}
impl Text {
    fn from(sender: DeviceId, conversation: ConversationId, n: u32) -> Self {
        let mut id = [0; 16];
        id[12..].copy_from_slice(&n.to_be_bytes());
        Self {
            key: MessageKey {
                conversation,
                sender: sender.peer,
                installation: sender.installation,
                id: MessageId(id),
            },
            kind: 1,
            lamport: n.into(),
            sent_at: n.into(),
            body: format!("text {n}"),
            outgoing: false,
            outcome: 0,
            delivered: Some(NOW),
            read: None,
            seen: false,
            cancelled: false,
        }
    }
    /// One that this account sent, `outcome` as in the table.
    fn sent(sender: DeviceId, conversation: ConversationId, n: u32, outcome: u8) -> Self {
        Self {
            outgoing: true,
            outcome,
            delivered: None,
            seen: true,
            ..Self::from(sender, conversation, n)
        }
    }
    fn hash(&self) -> [u8; 32] {
        let mut hash = [9; 32];
        hash[..16].copy_from_slice(&self.key.id.0);
        hash
    }
    /// How it goes, if nothing else is known of it.
    fn given(&self) -> HistoryText {
        HistoryText {
            key: self.key,
            kind: self.kind,
            lamport: self.lamport,
            prev_hash: [8; 32],
            payload_hash: self.hash(),
            sent_at_ms: self.sent_at,
            recv_at_ms: NOW,
            body: self.body.clone(),
            delivered_at_ms: self.delivered,
            read_at_ms: self.read,
            seen: self.seen,
            over_mls: false,
            late: false,
            invite: None,
        }
    }
}

/// Device 101 of person 1, whose other device, 102, gets the history.
struct Store {
    store: Option<Fixture>,
    me: DeviceId,
    to: DeviceId,
    _dir: tempfile::TempDir,
}
impl std::ops::Deref for Store {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        self.store.as_ref().unwrap()
    }
}
impl Drop for Store {
    /// Joins the storage writer before the folder goes, also after a panic.
    fn drop(&mut self) {
        let store = self.store.take().unwrap();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(store.close())
        })
        .join()
        .unwrap();
    }
}
async fn device(own: u8, other: u8) -> Store {
    let dir = tempfile::tempdir().unwrap();
    let store = Fixture::open(dir.path(), support::protector())
        .await
        .unwrap();
    let person = TestPerson::new(1);
    let account = person.account(own, &[101, 102]);
    store.handle.commit_account(account).await.unwrap();
    Store {
        store: Some(store),
        me: person.device(own),
        to: person.device(other),
        _dir: dir,
    }
}
async fn store() -> Store {
    device(101, 102).await
}
impl Store {
    async fn direct(&self, n: u8) -> ConversationId {
        let messages = self.messages().await.unwrap();
        let view = messages.open_dm(self.me.peer, friend(n).peer).await;
        view.unwrap().id
    }
    async fn run(&self, sql: &str) {
        self.sql(sql).await.unwrap();
    }
    async fn number(&self, sql: &str) -> i64 {
        match self.sql(sql).await.unwrap()[0][0] {
            rusqlite::types::Value::Integer(n) => n,
            _ => panic!("no number"),
        }
    }
    async fn put(&self, texts: &[Text]) {
        let rows: Vec<_> = texts
            .iter()
            .map(|text| {
                format!(
                    "({},{},{},{},{},{NOW},'{}',{},{},{},{},{},{},NULL,NULL,X'',{})",
                    key(text.key),
                    text.lamport,
                    hex(&[8; 32]),
                    hex(&text.hash()),
                    text.sent_at,
                    text.body,
                    text.outgoing,
                    text.outcome,
                    or_null(text.delivered),
                    or_null(text.read),
                    text.seen,
                    text.cancelled,
                    text.kind
                )
            })
            .collect();
        self.run(&format!("INSERT INTO message VALUES{}", rows.join(",")))
            .await;
    }
    /// The text waits in the outbox, sealed (codec 2) or not (3).
    async fn wait(&self, text: &Text, codec: u8) {
        self.run(&format!(
            "INSERT INTO outbox VALUES({},{codec},X'01',0,0,0,0,0,0,0,NULL)",
            key(text.key)
        ))
        .await;
    }
    /// The device log has the text.
    async fn log(&self, text: &Text) {
        self.run(&format!(
            "INSERT INTO mailbox_store(conversation,sender_peer,sender_install,kind,msg_id,hash,body,recorded_at_ms) VALUES({},{},{},1,{},{},X'01',0)",
            hex(&text.key.conversation.0),
            hex(&text.key.sender.0),
            hex(&text.key.installation.0),
            hex(&text.key.id.0),
            hex(&text.hash())
        ))
        .await;
    }
    /// The other device gets what the device log has from now on.
    async fn knows_the_other_device(&self) {
        let messages = self.messages().await.unwrap();
        let devices = vec![self.to.installation];
        messages.mailbox_devices(devices, 0).await.unwrap();
    }
    async fn invite(&self, text: &Text, n: u8, state: u8, expires_at: u64) {
        self.run(&format!(
            "INSERT INTO group_invite VALUES({},{},{},{},{},{},'hike',X'8261616162',2,X'0102',{expires_at},{state},{},0)",
            hex(&[n; 32]),
            hex(&text.key.conversation.0),
            hex(&text.key.installation.0),
            hex(&text.key.id.0),
            hex(&[7; 32]),
            hex(&text.key.sender.0),
            hex(&[n; 16]),
        ))
        .await;
    }

    async fn ask(&self, op: HistoryDbOp) -> HistoryDbReply {
        self.history_op(op).await.unwrap()
    }
    async fn give(&self) {
        self.give_as(ID).await;
    }
    async fn give_as(&self, id: HistoryId) {
        let to = self.to.installation;
        let op = HistoryDbOp::Give { to, id, now: NOW };
        assert_eq!(self.ask(op).await, HistoryDbReply::Given(id));
    }
    async fn page(&self, id: HistoryId, at: HistoryAt, now: u64) -> HistoryDbReply {
        let to = self.to.installation;
        let got = 0;
        let op = HistoryDbOp::Page {
            to,
            id,
            at,
            got,
            now,
        };
        self.ask(op).await
    }
    async fn first(&self, id: HistoryId, now: u64) -> HistoryDbReply {
        self.page(id, HistoryAt::Heads { after: None }, now).await
    }
    async fn ended(&self, id: HistoryId, end: HistoryEnd, now: u64) -> HistoryDbReply {
        let to = self.to.installation;
        let op = HistoryDbOp::GiveEnded {
            to,
            id,
            end,
            got: 3,
            skipped: 2,
            now,
        };
        self.ask(op).await
    }
    async fn stop(&self) {
        let to = self.to.installation;
        let op = HistoryDbOp::StopGive { to, now: NOW };
        assert_eq!(self.ask(op).await, HistoryDbReply::Done);
    }
    async fn row(&self) -> GiveRow {
        match self.ask(HistoryDbOp::Rows).await {
            HistoryDbReply::Rows { mut gives, .. } => gives.remove(0),
            _ => panic!("no rows"),
        }
    }
    async fn summary(&self) -> HistorySummary {
        match self.ask(HistoryDbOp::Summary { now: NOW }).await {
            HistoryDbReply::Summary(summary) => summary,
            _ => panic!("no summary"),
        }
    }
    /// The pages from `at` to the end. Each is what a frame can carry and reads back.
    async fn pages(&self, mut at: HistoryAt) -> Vec<HistoryPage> {
        let mut pages = Vec::new();
        loop {
            let HistoryDbReply::Page(page) = self.page(ID, at, NOW).await else {
                panic!("no page")
            };
            let reply = MailboxReply::History(HistoryReply::Page(page.clone()));
            assert!(reply.inner().len() <= FRAME);
            assert!(MailboxReply::decode(&reply.inner()).unwrap() == reply);
            let next = page.next;
            assert_ne!(next, Some(at), "the place moves");
            pages.push(page);
            match next {
                Some(next) => at = next,
                None => return pages,
            }
        }
    }
    /// Everything of the last step, as it goes at `now`.
    async fn last(&self, now: u64) -> Vec<HistoryText> {
        let page = self.page(ID, HistoryAt::Last { after: 0 }, now).await;
        let HistoryDbReply::Page(page) = page else {
            panic!("no page")
        };
        assert_eq!((page.next, page.failed), (None, 0));
        texts(page.items)
    }
    async fn all(&self) -> Vec<HistoryItem> {
        let pages = self.pages(HistoryAt::Heads { after: None }).await;
        pages.into_iter().flat_map(|page| page.items).collect()
    }
    async fn texts(&self) -> Vec<HistoryText> {
        texts(self.all().await)
    }
    /// The heads of the first step.
    async fn heads(&self) -> Vec<HistoryHead> {
        let pages = self.pages(HistoryAt::Heads { after: None }).await;
        let end = Some(HistoryAt::Texts { before: None });
        let step = 1 + pages.iter().position(|page| page.next == end).unwrap();
        let items = pages.into_iter().take(step).flat_map(|page| page.items);
        items
            .map(|item| match item {
                HistoryItem::Head(head) => head,
                HistoryItem::Text(_) => panic!("no head"),
            })
            .collect()
    }
}
fn texts(items: Vec<HistoryItem>) -> Vec<HistoryText> {
    items
        .into_iter()
        .filter_map(|item| match item {
            HistoryItem::Text(text) => Some(text),
            HistoryItem::Head(_) => None,
        })
        .collect()
}
fn key(key: MessageKey) -> String {
    [
        hex(&key.conversation.0),
        hex(&key.sender.0),
        hex(&key.installation.0),
        hex(&key.id.0),
    ]
    .join(",")
}
fn bodies(texts: &[HistoryText]) -> Vec<&str> {
    texts.iter().map(|text| &*text.body).collect()
}

#[tokio::test]
async fn a_new_store_has_no_hand_over() {
    let store = store().await;
    let none = HistoryDbReply::Rows {
        gives: Vec::new(),
        takes: Vec::new(),
    };
    assert_eq!(store.ask(HistoryDbOp::Rows).await, none);
}

#[tokio::test]
async fn nothing_goes_without_permission() {
    let store = store().await;
    let talk = store.direct(1).await;
    store.put(&[Text::from(friend(1), talk, 1)]).await;
    let gone = HistoryDbReply::Gone;
    assert_eq!(store.first(ID, NOW).await, gone);
    assert_eq!(store.ended(ID, HistoryEnd::Full, NOW).await, gone);

    store.give().await;
    assert_eq!(store.first(OTHER_ID, NOW).await, gone);
    let another = HistoryDbOp::Page {
        to: InstallationId([3; 32]),
        id: ID,
        at: HistoryAt::Heads { after: None },
        got: 0,
        now: NOW,
    };
    assert_eq!(store.ask(another).await, gone);
    assert_eq!(store.row().await.state, 0, "nobody was given anything");
    assert_eq!(store.ended(OTHER_ID, HistoryEnd::Done, NOW).await, gone);
    assert_ne!(store.first(ID, NOW).await, gone);

    store.stop().await;
    assert_eq!(store.first(ID, NOW).await, gone);
    let row = store.row().await;
    assert_eq!((row.state, row.ended_at_ms), (3, Some(NOW)));
    // A device that is full or has stopped late opens nothing again.
    for end in [HistoryEnd::Full, HistoryEnd::Stopped] {
        assert_eq!(store.ended(ID, end, NOW + 1).await, HistoryDbReply::Done);
        assert_eq!(store.row().await, row);
    }

    store.give_as(OTHER_ID).await;
    assert_eq!(store.first(ID, NOW).await, gone);
    // The other device made room and goes on.
    store.ended(OTHER_ID, HistoryEnd::Full, NOW).await;
    let row = store.row().await;
    assert_eq!((row.state, row.ended_at_ms), (4, None));
    assert_ne!(store.first(OTHER_ID, NOW).await, gone);
    assert_eq!(store.row().await.state, 1);
    store.ended(OTHER_ID, HistoryEnd::Done, NOW).await;
    let row = store.row().await;
    assert_eq!((row.state, row.ended_at_ms), (2, Some(NOW)));
    assert_eq!((row.total, row.given, row.lost), (1, 3, 2));
    assert_eq!(store.first(OTHER_ID, NOW).await, gone);
    store.stop().await;
    assert_eq!(store.row().await, row, "what is done stays done");
}

#[tokio::test]
async fn a_smaller_count_does_not_replace_a_larger_one() {
    let store = store().await;
    store.give().await;
    for (got, given) in [(5, 5), (3, 5), (6, 6)] {
        let page = HistoryDbOp::Page {
            to: store.to.installation,
            id: ID,
            at: HistoryAt::Heads { after: None },
            got,
            now: NOW,
        };
        store.ask(page).await;
        assert_eq!(store.row().await.given, given);
    }
}

#[tokio::test]
async fn a_permission_ends_after_seven_days() {
    let store = store().await;
    let expire = async |now| {
        let done = store.ask(HistoryDbOp::Expire { now }).await;
        assert_eq!(done, HistoryDbReply::Done);
    };
    store.give().await;
    let asked = NOW + 1_000;
    assert_ne!(store.first(ID, asked).await, HistoryDbReply::Gone);
    assert_eq!(store.row().await.asked_at_ms, asked);
    expire(asked + WEEK).await;
    assert_eq!(store.row().await.state, 1);
    expire(asked + WEEK + 1).await;
    let row = store.row().await;
    assert_eq!((row.state, row.ended_at_ms), (3, Some(asked + WEEK + 1)));
    assert_eq!(store.first(ID, asked).await, HistoryDbReply::Gone);

    // The two devices did not meet for a week after the last page. It is all there.
    store.ended(ID, HistoryEnd::Done, asked + 2 * WEEK).await;
    let row = store.row().await;
    assert_eq!((row.state, row.ended_at_ms), (2, Some(asked + 2 * WEEK)));

    // Nobody looked at the time before the request came.
    store.give().await;
    let late = store.first(ID, NOW + WEEK + 1).await;
    assert_eq!(late, HistoryDbReply::Gone);
    assert_eq!(store.row().await.state, 3);
}

#[tokio::test]
async fn a_number_that_the_store_cannot_hold_is_refused() {
    let store = store().await;
    store.give().await;
    let page = |at, got| HistoryDbOp::Page {
        to: store.to.installation,
        id: ID,
        at,
        got,
        now: NOW,
    };
    let texts = HistoryAt::Texts {
        before: Some((u64::MAX, 1)),
    };
    let heads = HistoryAt::Heads { after: None };
    for op in [page(heads, u64::MAX), page(texts, 1)] {
        let refused = store.history_op(op).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::InvalidMessage);
        assert_eq!(store.row().await.state, 0);
    }
}

#[tokio::test]
async fn every_text_goes_once_newest_first() {
    let store = store().await;
    let group = store.group_create("hike", "me", NOW).await.unwrap();
    let talks = [store.direct(1).await, store.direct(2).await, group];
    // The times are as mixed as the conversations, and some are the same.
    let put: Vec<_> = (0..1_000)
        .map(|n| {
            let sender = friend(1 + (n % 3) as u8);
            Text {
                sent_at: u64::from(n * 7_919 % 1_000 / 2),
                ..Text::from(sender, talks[n as usize % 3], n)
            }
        })
        .collect();
    store.put(&put).await;
    let summary = HistorySummary {
        direct: 2,
        groups: 1,
        texts: 1_000,
    };
    assert_eq!(store.summary().await, summary);
    store.give().await;
    assert_eq!(store.row().await.total, 1_000);

    let pages = store.pages(HistoryAt::Heads { after: None }).await;
    assert!(pages.iter().all(|page| page.failed == 0));
    let items: Vec<_> = pages.into_iter().flat_map(|page| page.items).collect();
    let heads = items
        .iter()
        .take_while(|item| matches!(item, HistoryItem::Head(_)));
    assert_eq!(heads.count(), 3, "the heads come first");
    let mut got = texts(items);
    let times: Vec<_> = got.iter().map(|text| text.sent_at_ms).collect();
    assert!(times.is_sorted_by(|a, b| a >= b));
    let mut expected: Vec<_> = put.iter().map(Text::given).collect();
    got.sort_by_key(|text| text.key);
    expected.sort_by_key(|text| text.key);
    assert!(got == expected);
}

#[tokio::test]
async fn own_texts_go_by_how_they_stand() {
    let store = store().await;
    let talk = store.direct(1).await;
    let group = store.group_create("hike", "me", NOW).await.unwrap();
    let mine = |n, outcome| Text::sent(store.me, talk, n, outcome);
    let named = |body: &str, text| Text {
        body: body.into(),
        ..text
    };
    let read = Text {
        delivered: Some(6),
        read: Some(7),
        ..mine(1, 1)
    };
    let delivered_then_cancelled = Text {
        delivered: Some(6),
        cancelled: true,
        ..mine(2, 1)
    };
    let cancelled = Text {
        cancelled: true,
        ..mine(3, 1)
    };
    let put = [
        named("read", read),
        named("delivered, then cancelled", delivered_then_cancelled),
        named("cancelled", cancelled),
        named("sent", mine(4, 1)),
        named("held", mine(5, 2)),
        named("failed", mine(6, 3)),
        named("sealed", mine(7, 0)),
        named("not sealed", mine(8, 0)),
        named("group sealed", Text::sent(store.me, group, 9, 0)),
        named("group not sealed", Text::sent(store.me, group, 10, 0)),
        named("group sent", Text::sent(store.me, group, 11, 1)),
        named("got over mls", Text::from(friend(1), talk, 12)),
        named("got before mls", Text::from(friend(1), talk, 13)),
        named("group for nobody", Text::sent(store.me, group, 14, 0)),
    ];
    store.put(&put).await;
    store.wait(&put[6], 2).await;
    store.wait(&put[7], 3).await;
    let none = || "NULL".to_string();
    for (n, hash, sealed) in [(8, hex(&[1; 32]), 1), (9, none(), 0), (13, none(), 2)] {
        let text = &put[n];
        store
            .run(&format!(
                "INSERT INTO group_text VALUES({},{},{hash},NULL,{sealed},0)",
                hex(&group.0),
                hex(&text.key.id.0)
            ))
            .await;
    }
    store
        .run(&format!(
            "INSERT INTO processed_ct VALUES(2,{},{},{},0)",
            hex(&friend(1).peer.0),
            hex(&friend(1).installation.0),
            hex(&put[11].hash())
        ))
        .await;
    store.give().await;
    let mut expected: Vec<_> = [0, 1, 3, 6, 8, 10, 11, 12, 13]
        .iter()
        .map(|n| put[*n].given())
        .collect();
    expected[6].over_mls = true;
    let mut got = store.texts().await;
    got.sort_by_key(|text| text.lamport);
    assert_eq!(bodies(&got), bodies(&expected));
    assert_eq!(got, expected);
    assert_eq!(store.row().await.total, 9);
}

#[tokio::test]
async fn invites_go_with_their_card() {
    let store = store().await;
    let talk = store.direct(1).await;
    let invite = |body: &str, text| Text {
        kind: INVITE,
        body: body.into(),
        ..text
    };
    let got = |n| Text::from(friend(1), talk, n);
    let tablet = DeviceId {
        installation: InstallationId([2; 32]),
        ..friend(1)
    };
    let put = [
        invite("joined", got(1)),
        invite("declined", got(2)),
        invite("expired", got(3)),
        invite("open", got(4)),
        invite("sent by me", Text::sent(store.me, talk, 5, 1)),
        Text {
            kind: ANSWER,
            ..got(6)
        },
        // Each of the last two pairs has one message id, from two devices.
        invite("the same id", Text::sent(store.me, talk, 4, 1)),
        invite("declined, the same id", got(7)),
        invite("open, the same id", Text::from(tablet, talk, 7)),
    ];
    store.put(&put).await;
    for (n, state, expires_at) in [
        (0, 1, NOW + 1),
        (1, 2, NOW + 1),
        (2, 0, NOW),
        (3, 0, NOW + 1),
        (4, 0, NOW + 1),
        (6, 0, NOW + 1),
        (7, 2, NOW + 1),
        (8, 0, NOW + 1),
    ] {
        store.invite(&put[n], n as u8, state, expires_at).await;
    }
    store.give().await;
    let texts = store.texts().await;
    let mut cards: Vec<_> = texts
        .iter()
        .map(|text| {
            let card = text.invite.as_ref().unwrap();
            assert_eq!((&*card.title, card.count), ("hike", 2));
            assert_eq!(card.names, ["a", "b"]);
            assert_eq!(card.invite, [1, 2]);
            (&*text.body, card.state, card.accepted_by.unwrap().0[0])
        })
        .collect();
    cards.sort_by_key(|card| card.2);
    let expected = [
        ("joined", 1, 0),
        ("declined", 2, 1),
        ("expired", 0, 2),
        ("sent by me", 0, 4),
        ("the same id", 0, 6),
        ("declined, the same id", 2, 7),
    ];
    assert_eq!(cards, expected);
    assert_eq!(store.summary().await.texts, 6);
}

#[tokio::test]
async fn texts_with_wrong_clocks_all_come_once() {
    let store = store().await;
    let talk = store.direct(1).await;
    let most = i64::MAX as u64;
    let put: Vec<_> = (0..604)
        .map(|n| Text {
            sent_at: match n {
                0 | 1 => 0,
                2 | 3 => most,
                _ => 1_000,
            },
            ..Text::from(friend(1), talk, n)
        })
        .collect();
    store.put(&put).await;
    store.give().await;
    let texts = store.texts().await;
    let keys: BTreeSet<_> = texts.iter().map(|text| text.key).collect();
    assert_eq!((texts.len(), keys.len()), (604, 604));
    let times: Vec<_> = texts.iter().map(|text| text.sent_at_ms).collect();
    assert_eq!((times[1], times[2], times[602]), (most, 1_000, 0));
}

#[tokio::test]
async fn the_longest_texts_go_a_few_to_a_page() {
    let store = store().await;
    let talk = store.direct(1).await;
    let put: Vec<_> = (0..20)
        .map(|n| Text {
            body: "a".repeat(16_384),
            ..Text::from(friend(1), talk, n)
        })
        .collect();
    store.put(&put).await;
    store.give().await;
    let pages = store.pages(HistoryAt::Texts { before: None }).await;
    let sizes: Vec<_> = pages.iter().map(|page| page.items.len()).collect();
    assert_eq!(sizes, [3, 3, 3, 3, 3, 3, 2, 0]);
}

#[tokio::test]
async fn what_sync_will_bring_goes_last() {
    let store = store().await;
    let talk = store.direct(1).await;
    let put: Vec<_> = (1..=6).map(|n| Text::from(friend(1), talk, n)).collect();
    store.put(&put).await;
    for text in &put[..3] {
        store.log(text).await;
    }
    store.knows_the_other_device().await;
    for text in &put[3..] {
        store.log(text).await;
    }
    store.give().await;
    let early = store.pages(HistoryAt::Texts { before: None }).await;
    let first = texts(early[0].items.clone());
    assert_eq!(bodies(&first), ["text 3", "text 2", "text 1"]);
    assert!(first.iter().all(|text| !text.late));
    let last = store.pages(HistoryAt::Last { after: 0 }).await;
    let last = texts(last.into_iter().flat_map(|page| page.items).collect());
    assert_eq!(bodies(&last), ["text 4", "text 5", "text 6"]);
    assert!(last.iter().all(|text| text.late));
    assert_eq!(store.texts().await.len(), 6);
    assert_eq!(store.row().await.total, 6);

    // A new permission starts from what is so now.
    let messages = store.messages().await.unwrap();
    messages
        .mailbox_page(store.to.installation, 6, 0)
        .await
        .unwrap();
    store.give().await;
    let texts = store.texts().await;
    let late: Vec<_> = texts.iter().filter(|text| text.late).collect();
    assert_eq!((texts.len(), late.len()), (6, 1));
    assert_eq!(late[0].body, "text 6");
}

/// The other device comes into the group between two texts.
#[tokio::test]
async fn what_the_group_will_bring_goes_last() {
    let (store, tablet) = (store().await, device(102, 101).await);
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    store.group_seal(group, "before").await.unwrap();
    let ask = tablet.group_ask(group, 2_000).await.unwrap();
    store
        .group_take(group, store.to, &ask, 2_000)
        .await
        .unwrap();
    store
        .group_commit(group, false, 2_000)
        .await
        .unwrap()
        .unwrap();
    store.group_seal(group, "after").await.unwrap();
    store.give().await;
    let texts = store.texts().await;
    let seen: Vec<_> = texts.iter().map(|text| (&*text.body, text.late)).collect();
    assert_eq!(seen, [("before", false), ("after", true)]);
}

/// What `Give` puts off for the end is what the group itself would give that device, asked entry by entry.
#[tokio::test]
async fn give_puts_off_just_what_the_groups_would_give() {
    let (store, tablet) = (store().await, device(102, 101).await);
    let mut expected = BTreeSet::new();
    // The other device came into two groups at epochs of their own, has no part in the third, and may
    // stay in the last one no longer.
    for (n, before) in [(0, Some(0)), (1, Some(1)), (2, None), (3, Some(0))] {
        let group = store.group_create("hike", "me", 1_000).await.unwrap();
        if let Some(before) = before {
            for _ in 0..before {
                store.group_renew(group, 2_000).await.unwrap().unwrap();
            }
            let ask = tablet.group_ask(group, 2_000).await.unwrap();
            let took = store.group_take(group, store.to, &ask, 2_000).await;
            took.unwrap();
            let made = store.group_commit(group, false, 2_000).await.unwrap();
            made.unwrap();
        }
        store.group_seal(group, "text").await.unwrap();
        if n == 3 {
            let revoke = TestPerson::new(1).revoke(102, 3).entry;
            let took = store.group_take(group, store.to, &revoke, 2_000).await;
            took.unwrap();
        }
        // A text of each of three devices for each epoch and state of an entry. One in five is
        // not here, but another device of its sender used its id. One entry in seven does not say which
        // text it is.
        let id = hex(&group.0);
        let [me, friend, other] = [store.me, friend(5), friend(6)]
            .map(|device| format!("{},{}", hex(&device.peer.0), hex(&device.installation.0)));
        let makers = format!("(VALUES(0,{me}),(1,{friend}),(2,{other}))");
        let all = format!(
            "WITH RECURSIVE e(epoch) AS (SELECT 0 UNION ALL SELECT epoch+1 FROM e WHERE epoch<4),
             t AS (SELECT row_number() OVER ()+1000*{n} i,epoch,state.value state,m.column2 peer,m.column3 install
                   FROM e,json_each('[0,1,2,3,4,5]') state,{makers} m)"
        );
        let blob = |size: usize| format!("CAST(printf('%0{size}d',i) AS BLOB)");
        let (hash, msg) = (blob(32), blob(16));
        store
            .run(&format!(
                "{all} INSERT INTO group_entry(conversation,hash,kind,epoch,body,maker_peer,maker_install,msg_id,state,recorded_at_ms)
                 SELECT {id},{hash},2,epoch,X'01',peer,install,iif(i%7=0,NULL,{msg}),state,1 FROM t"
            ))
            .await;
        store
            .run(&format!(
                "{all} INSERT INTO message SELECT {id},peer,iif(i%5=0,{},install),{msg},i+100,zeroblob(32),{hash},i,i,'text',0,1,NULL,NULL,1,0,NULL,NULL,X'',1 FROM t",
                hex(&[9; 32])
            ))
            .await;
        let rows = store
            .sql(&format!(
                "SELECT e.hash,m.rowid FROM group_entry e LEFT JOIN message m ON m.conversation=e.conversation AND m.sender_peer=e.maker_peer AND m.sender_install=e.maker_install AND m.msg_id=e.msg_id WHERE e.conversation={id} AND e.kind=2"
            ))
            .await
            .unwrap();
        let mut message = BTreeMap::new();
        for row in rows {
            let [Value::Blob(hash), row] = <[Value; 2]>::try_from(row).unwrap() else {
                panic!("no hash")
            };
            message.insert(EntryHash(hash.try_into().unwrap()), row);
        }
        let hashes: Vec<_> = message.keys().copied().collect();
        let shown = store
            .group_shown(group, &hashes, &[store.to])
            .await
            .unwrap();
        let shown = shown
            .iter()
            .flatten()
            .filter_map(|hash| match message[hash] {
                Value::Integer(row) => Some(row),
                _ => None,
            });
        let before = expected.len();
        expected.extend(shown);
        let texts = message.values().filter(|row| **row != Value::Null).count();
        let shown = expected.len() - before;
        assert!(shown < texts, "group {n}");
        assert_eq!(shown > 0, n != 2, "group {n}");
    }
    store.give().await;
    let late = "SELECT row FROM history_skip WHERE late=1 ORDER BY row";
    let late = store.sql(late).await.unwrap().into_iter().flatten();
    let expected = expected.into_iter().map(Value::Integer);
    assert_eq!(late.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
}

#[tokio::test]
async fn a_text_that_came_after_the_start_goes() {
    let store = store().await;
    let talk = store.direct(1).await;
    store.put(&[Text::from(friend(1), talk, 1)]).await;
    store.knows_the_other_device().await;
    store.give().await;
    // Newer than all others, and older.
    let new = Text::from(friend(1), talk, 9);
    let old = Text {
        sent_at: 0,
        body: "taken from another device".into(),
        ..Text::from(friend(1), talk, 5)
    };
    store.put(&[new.clone(), old]).await;
    store.log(&new).await;
    let group = store.group_create("hike", "me", NOW).await.unwrap();
    store.group_seal(group, "in the group").await.unwrap();
    let texts = store.texts().await;
    let seen: Vec<_> = texts.iter().map(|text| (&*text.body, text.late)).collect();
    let expected = [
        ("text 1", false),
        ("text 9", true),
        ("taken from another device", false),
        ("in the group", true),
    ];
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn a_text_that_is_sealed_between_two_pages_goes_last() {
    let store = store().await;
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    // Nobody has this one yet, so it can lose its branch and wait again.
    store.group_seal(group, "sealed").await.unwrap();
    store.group_write(group, 5, "waits").await.unwrap();
    store.give().await;
    assert_eq!(store.row().await.total, 1);
    assert_eq!(store.texts().await.len(), 1);
    let early = store.pages(HistoryAt::Texts { before: None }).await;
    assert_eq!(early[0].items, [], "both wait for the end");
    store.group_seal_next(group).await.unwrap().unwrap();
    let last = store.last(NOW).await;
    let seen: Vec<_> = last.iter().map(|text| (&*text.body, text.late)).collect();
    assert_eq!(seen, [("sealed", false), ("waits", false)]);
}

#[tokio::test]
async fn a_text_that_may_not_go_at_the_end_does_not() {
    let store = store().await;
    let talk = store.direct(1).await;
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    let direct = Text::sent(store.me, talk, 1, 1);
    store.put(&[direct]).await;
    store.group_seal(group, "sealed").await.unwrap();
    store.group_write(group, 5, "waits").await.unwrap();
    store.give().await;
    assert_ne!(store.first(ID, NOW).await, HistoryDbReply::Gone);
    let cancel = "UPDATE message SET cancel_requested=1 WHERE body<>'waits'";
    store.run(cancel).await;
    let pages = store.pages(HistoryAt::Texts { before: None }).await;
    assert!(pages.iter().all(|page| page.items.is_empty()));
}

/// It may go at the start, not when its place passes, and again from then on.
#[tokio::test]
async fn a_text_that_is_cancelled_and_yet_delivered_goes_last() {
    // Three of these fill a page, so each of its places has its turn.
    for n in 1..=6 {
        let store = store().await;
        let talk = store.direct(1).await;
        let put: Vec<_> = (1..=6)
            .map(|n| Text {
                body: "a".repeat(16_384),
                ..Text::sent(store.me, talk, n, 1)
            })
            .collect();
        store.put(&put).await;
        store.give().await;
        let id = hex(&put[n - 1].key.id.0);
        let cancel = format!("UPDATE message SET cancel_requested=1 WHERE msg_id={id}");
        store.run(&cancel).await;

        let mut got = Vec::new();
        let mut at = HistoryAt::Texts { before: None };
        while at != (HistoryAt::Last { after: 0 }) {
            let HistoryDbReply::Page(page) = store.page(ID, at, NOW).await else {
                panic!("no page")
            };
            let next = page.next.unwrap();
            if !matches!(next, HistoryAt::Texts { before: Some((sent_at, _)) } if sent_at > n as u64)
            {
                let found = format!("UPDATE message SET delivered_at_ms=9 WHERE msg_id={id}");
                store.run(&found).await;
            }
            let again = store.page(ID, at, NOW).await;
            assert_eq!(again, HistoryDbReply::Page(page.clone()), "text {n}");
            got.extend(texts(page.items));
            at = next;
        }
        assert_eq!(got.len(), 5, "text {n}");
        let last = store.last(NOW).await;
        let seen: Vec<_> = last.iter().map(|text| (text.key, text.late)).collect();
        assert_eq!(seen, [(put[n - 1].key, false)], "text {n}");
    }
}

/// An invite that can be answered goes with the usual sync, and in the end as what came of it.
#[tokio::test]
async fn an_invite_that_is_answered_or_expires_goes_without_an_alert() {
    let store = store().await;
    let talk = store.direct(1).await;
    let invite = |n| Text {
        kind: INVITE,
        ..Text::from(friend(1), talk, n)
    };
    let put = [invite(1), invite(2), invite(3), invite(4), invite(5)];
    store.put(&put[..4]).await;
    store.knows_the_other_device().await;
    // The log has the second one and the last one.
    store.log(&put[1]).await;
    for (n, expires_at) in [(0, NOW + 9), (1, NOW + 9), (2, NOW + 1), (3, NOW + 9)] {
        store.invite(&put[n], n as u8, 0, expires_at).await;
    }
    store.give().await;
    let early = store.pages(HistoryAt::Texts { before: None }).await;
    assert!(early.iter().all(|page| page.items.is_empty()));

    store.put(&put[4..]).await;
    store.log(&put[4]).await;
    store.invite(&put[4], 4, 0, NOW + 9).await;
    let answer = format!(
        "UPDATE group_invite SET state=1 WHERE msg_id IN ({},{},{})",
        hex(&put[0].key.id.0),
        hex(&put[1].key.id.0),
        hex(&put[4].key.id.0)
    );
    store.run(&answer).await;
    let last = store.last(NOW + 1).await;
    let seen: Vec<_> = last
        .iter()
        .map(|text| (&*text.body, text.invite.as_ref().unwrap().state, text.late))
        .collect();
    let expected = [
        ("text 1", 1, false),
        ("text 2", 1, false),
        ("text 3", 0, false),
        ("text 5", 1, false),
    ];
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn what_cannot_be_read_is_left_out_and_counted() {
    let store = store().await;
    let talk = store.direct(1).await;
    let whole = store.group_create("hike", "me", NOW).await.unwrap();
    let broken = store.group_create("climb", "me", NOW).await.unwrap();
    store.group_seal(broken, "sealed in it").await.unwrap();
    let invite = |n| Text {
        kind: INVITE,
        ..Text::from(friend(1), talk, n)
    };
    let put = [
        invite(1),
        Text::from(friend(1), talk, 2),
        invite(3),
        Text::from(friend(1), whole, 4),
        Text::from(friend(1), broken, 5),
        Text::sent(store.me, whole, 6, 0),
    ];
    store.put(&put).await;
    let waits = format!("{},{},NULL,NULL,0,0", hex(&whole.0), hex(&put[5].key.id.0));
    store
        .run(&format!("INSERT INTO group_text VALUES({waits})"))
        .await;
    store.invite(&put[0], 1, 1, NOW).await;
    store.invite(&put[2], 3, 1, NOW).await;
    store.run("UPDATE group_invite SET names=X'FF'").await;
    let spoil = format!(
        "UPDATE group_change SET body=X'FF' WHERE conversation={}",
        hex(&broken.0)
    );
    store.run(&spoil).await;
    store.give().await;
    // The one that waits in the other group. Without the rows no hand-over goes on.
    assert_eq!(store.row().await.unsent, 1);
    let unsent = store.ask(HistoryDbOp::Unsent).await;
    assert_eq!(unsent, HistoryDbReply::Unsent(1));

    let pages = store.pages(HistoryAt::Heads { after: None }).await;
    let failed: Vec<_> = pages.iter().map(|page| page.failed).collect();
    assert_eq!(failed, [1, 2, 0]);
    let heads: BTreeSet<_> = pages[0]
        .items
        .iter()
        .map(|item| match item {
            HistoryItem::Head(head) => head.conversation,
            HistoryItem::Text(_) => panic!("no head"),
        })
        .collect();
    assert_eq!(heads, BTreeSet::from([talk, whole]));
    let got = texts(pages.into_iter().flat_map(|page| page.items).collect());
    assert_eq!(bodies(&got), ["text 5", "text 4", "text 2", "sealed in it"]);

    // An error of the database itself is none of that.
    store.run("ALTER TABLE group_change RENAME TO gone").await;
    let unsent = store.history_op(HistoryDbOp::Unsent).await;
    assert_eq!(unsent.unwrap_err().code, ErrorCode::StorageUncertain);
}

fn starts(head: &HistoryHead) -> Vec<StartLine> {
    match &head.of {
        HeadOf::Group { starts, .. } => starts.clone(),
        HeadOf::Direct { .. } => panic!("no group"),
    }
}
/// The line over what this device sees of the group.
fn line(sender: DeviceId, group: ConversationId, id: MessageId, lamport: u64) -> Text {
    let mut line = Text::from(sender, group, 0);
    line.key.id = id;
    line.key.installation = InstallationId([0; 32]);
    Text {
        kind: START,
        lamport,
        ..line
    }
}

#[tokio::test]
async fn a_group_head_has_names_and_start_lines() {
    let (store, tablet) = (store().await, device(102, 101).await);
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    store.group_seal(group, "hello").await.unwrap();
    store.give().await;
    let heads = store.heads().await;
    let first = MessageId(*StayId(group.0).0.first_chunk().unwrap());
    let nowhere = StartLine {
        id: first,
        lamport: None,
    };
    let HeadOf::Group {
        title,
        members,
        left,
        names,
        starts: lines,
    } = &heads[0].of
    else {
        panic!("no group")
    };
    assert_eq!(
        (heads.len(), &**title, *members, *left),
        (1, "hike", 1, false)
    );
    assert_eq!(names, &[(store.me.peer, "me".to_owned())]);
    assert_eq!(lines, &[nowhere], "it founded the group");

    // The second device came in later, and somebody wrote since.
    let ask = tablet.group_ask(group, 2_000).await.unwrap();
    store
        .group_take(group, tablet.me, &ask, 2_000)
        .await
        .unwrap();
    tablet.put(&[Text::from(friend(1), group, 90)]).await;
    tablet.give().await;
    assert_eq!(starts(&tablet.heads().await[0]), [], "it is not in yet");
    store
        .group_commit(group, false, 2_000)
        .await
        .unwrap()
        .unwrap();
    carry(group, &store, &tablet, 2_000).await.unwrap();
    let said = "SELECT lamport FROM message WHERE kind=8";
    let lamport = Some(tablet.number(said).await as u64);
    let here = StartLine { id: first, lamport };
    assert_eq!(starts(&tablet.heads().await[0]), [here]);

    // It has taken the history of the founder, so it gives everything too.
    let line_id = hex(&first.0);
    let taken = format!(
        "INSERT INTO history_start VALUES({},{line_id},zeroblob(32),NULL)",
        hex(&group.0)
    );
    tablet.run(&taken).await;
    assert_eq!(starts(&tablet.heads().await[0]), [nowhere]);
}

#[tokio::test]
async fn a_group_that_was_left_keeps_its_names() {
    let store = store().await;
    let group = ConversationId([5; 32]);
    let id = hex(&group.0);
    store
        .run(&format!(
            "INSERT INTO conversation VALUES({id},NULL,900,zeroblob(32),1,0,2)"
        ))
        .await;
    store
        .run(&format!("INSERT INTO group_chat VALUES({id},{id},0,2,0,1,0,0,0,'old hike',3,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,0,0,0,0,0,0)"))
        .await;
    let person = |n: u32| {
        let mut peer = [6; 32];
        peer[..4].copy_from_slice(&n.to_be_bytes());
        DeviceId {
            installation: InstallationId([6; 32]),
            peer: PeerId(peer),
        }
    };
    let mut put: Vec<_> = (1..=450).map(|n| Text::from(person(n), group, n)).collect();
    let old_line = line(store.me, group, MessageId([3; 16]), 700);
    put.push(old_line);
    // The last text is the one at the end of the list, whatever its clock says.
    put[449].sent_at = 77;
    store.put(&put).await;
    // The last one has a name but wrote nothing.
    let names: Vec<_> = (1..=451)
        .map(|n| format!("({id},{},'person {n}')", hex(&person(n).peer.0)))
        .collect();
    store
        .run(&format!("INSERT INTO group_name VALUES{}", names.join(",")))
        .await;
    store.give().await;

    let heads = store.heads().await;
    let mut all = Vec::new();
    let mut sizes = Vec::new();
    for head in &heads {
        assert_eq!((head.lamport_max, head.last_at_ms), (900, 77));
        let HeadOf::Group {
            title,
            members,
            left,
            names,
            ..
        } = &head.of
        else {
            panic!("no group")
        };
        assert_eq!((&**title, *members, *left), ("old hike", 3, true));
        sizes.push(names.len());
        all.extend(names.clone());
    }
    assert_eq!(sizes, [200, 200, 50]);
    let expected: Vec<_> = (1..=450)
        .map(|n| (person(n).peer, format!("person {n}")))
        .collect();
    assert_eq!(all, expected);
    let lines: Vec<_> = heads.iter().flat_map(starts).collect();
    let line = StartLine {
        id: MessageId([3; 16]),
        lamport: Some(700),
    };
    assert_eq!(lines, [line], "in one part only");

    let after = Some((group, 1));
    let rest = store.page(ID, HistoryAt::Heads { after }, NOW).await;
    let HistoryDbReply::Page(rest) = rest else {
        panic!("no page")
    };
    assert_eq!(rest.items, [HistoryItem::Head(heads[2].clone())]);
    assert_eq!(rest.next, Some(HistoryAt::Texts { before: None }));
}

/// Without its head the other device could not tell whose conversation it is.
#[tokio::test]
async fn a_conversation_that_began_after_the_heads_comes_with_its_head() {
    let store = store().await;
    store.give().await;
    assert_eq!(store.heads().await, []);
    let talk = store.direct(1).await;
    store.put(&[Text::sent(store.me, talk, 1, 1)]).await;
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    store.group_seal(group, "hello").await.unwrap();
    // More people than one head names, and two texts of each.
    let person = |n: u32| {
        let mut peer = [6; 32];
        peer[..4].copy_from_slice(&n.to_be_bytes());
        DeviceId {
            installation: InstallationId([6; 32]),
            peer: PeerId(peer),
        }
    };
    let put: Vec<_> = (2..=901)
        .map(|n| Text::from(person(n % 450), group, n))
        .collect();
    store.put(&put).await;
    let names: Vec<_> = (0..450)
        .map(|n| {
            let peer = hex(&person(n).peer.0);
            format!("({},{peer},'person {n}')", hex(&group.0))
        })
        .collect();
    store
        .run(&format!("INSERT INTO group_name VALUES{}", names.join(",")))
        .await;

    let nowhere = StartLine {
        id: MessageId(*StayId(group.0).0.first_chunk().unwrap()),
        lamport: None,
    };
    let pages = store.pages(HistoryAt::Last { after: 0 }).await;
    assert!(pages.len() > 1);
    let mut got = Vec::new();
    let mut at = HistoryAt::Last { after: 0 };
    for page in pages {
        // It also holds for a page that is asked for again.
        let again = store.page(ID, at, NOW).await;
        assert_eq!(again, HistoryDbReply::Page(page.clone()));
        let mut named = BTreeSet::new();
        for item in page.items {
            match item {
                HistoryItem::Head(head) => match head.of {
                    HeadOf::Direct { peer } => {
                        assert_eq!((head.conversation, peer), (talk, friend(1).peer));
                        named.insert((talk, store.me.peer));
                    }
                    HeadOf::Group {
                        title,
                        members,
                        left,
                        names,
                        starts,
                    } => {
                        assert_eq!((head.conversation, &*title), (group, "hike"));
                        assert_eq!((members, left, starts), (1, false, vec![nowhere]));
                        named.extend(names.into_iter().map(|(peer, _)| (group, peer)));
                    }
                },
                HistoryItem::Text(text) => {
                    let key = text.key;
                    assert!(named.contains(&(key.conversation, key.sender)));
                    got.push(key);
                }
            }
        }
        if let Some(next) = page.next {
            at = next;
        }
    }
    let keys: BTreeSet<_> = got.iter().copied().collect();
    assert_eq!((got.len(), keys.len()), (902, 902));
}

#[tokio::test]
async fn a_revoked_device_loses_its_rows() {
    let store = store().await;
    let talk = store.direct(1).await;
    let text = Text::from(friend(1), talk, 1);
    store.put(std::slice::from_ref(&text)).await;
    let stays = InstallationId([3; 32]);
    let messages = store.messages().await.unwrap();
    let both = vec![store.to.installation, stays];
    messages.mailbox_devices(both, 0).await.unwrap();
    store.log(&text).await;
    // One that the device log never knew.
    let unknown = InstallationId([4; 32]);
    for to in [store.to.installation, stays, unknown] {
        let op = HistoryDbOp::Give {
            to,
            id: ID,
            now: NOW,
        };
        store.ask(op).await;
        let (to, id) = (hex(&to.0), hex(&ID.0));
        for row in [
            format!("history_take VALUES({to},{id},1,1,1,NULL,9,0,0,0,NULL)"),
            format!("history_head VALUES({to},{},1)", hex(&talk.0)),
            format!("history_start VALUES({},{id},{to},1)", hex(&talk.0)),
        ] {
            store.run(&format!("INSERT INTO {row}")).await;
        }
    }
    let end = format!(
        "INSERT INTO history_start VALUES({},{},zeroblob(32),1)",
        hex(&talk.0),
        hex(&ID.0)
    );
    store.run(&end).await;
    messages.mailbox_devices(vec![stays], 0).await.unwrap();
    assert_eq!(store.first(ID, NOW).await, HistoryDbReply::Gone);
    for (table, column, left) in [
        ("history_give", "installation", 1),
        ("history_skip", "installation", 1),
        ("history_take", "installation", 1),
        ("history_head", "installation", 1),
        // Also what holds of all takes together.
        ("history_start", "from_install", 2),
    ] {
        let rows = format!("SELECT count(*) FROM {table}");
        assert_eq!(store.number(&rows).await, left, "{table}");
        let kept = format!("{rows} WHERE {column}={}", hex(&stays.0));
        assert_eq!(store.number(&kept).await, 1, "{table}");
    }
}

#[tokio::test]
async fn unsent_counts_what_only_this_device_sends() {
    let store = store().await;
    let talk = store.direct(1).await;
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    let put = [
        Text::sent(store.me, talk, 1, 0),
        Text::sent(store.me, talk, 2, 1),
        Text::sent(store.me, talk, 3, 1),
        Text {
            kind: ANSWER,
            ..Text::sent(store.me, talk, 4, 0)
        },
    ];
    store.put(&put).await;
    store.wait(&put[0], 2).await;
    store.wait(&put[1], 2).await;
    // Nobody sees an answer to an invite.
    store.wait(&put[3], 2).await;
    store.group_write(group, 5, "waits").await.unwrap();
    store.group_seal(group, "sent").await.unwrap();
    store
        .run("UPDATE message SET outcome=1 WHERE body='sent'")
        .await;
    store.give().await;
    assert_eq!(store.row().await.unsent, 3);
}

/// The warning is about texts that somebody can still miss when the old device is cleared. One that was
/// written alone goes to nobody else, however long it stays without the mark "sent".
#[tokio::test]
async fn unsent_leaves_out_what_was_written_alone() {
    let store = store().await;
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    let mine = |n| Text::sent(store.me, group, n, 0);
    // The app's own lines about the person of friend(1).
    let line = |n, kind| {
        let from = DeviceId {
            installation: InstallationId([0; 32]),
            ..friend(1)
        };
        Text {
            kind,
            ..Text::from(from, group, n)
        }
    };
    let put = [
        mine(1),
        line(2, JOINED),
        mine(3),
        mine(4),
        Text::sent(store.me, group, 5, 1),
        line(6, LEFT),
        mine(7),
        mine(8),
        mine(9),
        mine(10),
    ];
    store.put(&put).await;
    // 5 is sent, but not final. The last four: for nobody, not sealed yet, cancelled, and one whose branch
    // lost.
    for (text, hash, sealed) in [
        (&put[0], Some([1; 32]), 1),
        (&put[2], Some([3; 32]), 1),
        (&put[3], Some([4; 32]), 2),
        (&put[4], Some([5; 32]), 1),
        (&put[6], None, 2),
        (&put[7], None, 0),
        (&put[8], Some([9; 32]), 1),
        (&put[9], None, 1),
    ] {
        let hash = hash.map_or("NULL".into(), |hash| hex(&hash));
        let row = format!(
            "{},{},{hash},NULL,{sealed},0",
            hex(&group.0),
            hex(&text.key.id.0)
        );
        store
            .run(&format!("INSERT INTO group_text VALUES({row})"))
            .await;
    }
    store
        .run("UPDATE message SET cancel_requested=1 WHERE body='text 9'")
        .await;
    store.give().await;
    // 3 and 4, which friend(1) was in for, 8 and 10.
    assert_eq!(store.row().await.unsent, 4);
}

/// Somebody came after the text, the clock was set back, and they left. So the times of the two lines are
/// not in the order in which it happened, and only the order of the rows tells that the text was written
/// alone.
#[tokio::test]
async fn unsent_goes_by_the_order_of_the_lines_and_not_by_their_times() {
    let store = store().await;
    let group = store.group_create("hike", "me", 1_000).await.unwrap();
    let line = |n, kind, sent_at| {
        let from = DeviceId {
            installation: InstallationId([0; 32]),
            ..friend(1)
        };
        Text {
            kind,
            sent_at,
            ..Text::from(from, group, n)
        }
    };
    let text = Text::sent(store.me, group, 1, 0);
    let put = [text, line(12, JOINED, 12), line(13, LEFT, 11)];
    store.put(&put).await;
    store.run("UPDATE message SET recv_at_ms=sent_at_ms").await;
    let (group, text) = (hex(&group.0), hex(&put[0].key.id.0));
    let row = format!(
        "INSERT INTO group_text VALUES({group},{text},{},NULL,1,0)",
        hex(&[1; 32])
    );
    store.run(&row).await;
    store.give().await;
    assert_eq!(store.row().await.unsent, 0);
}

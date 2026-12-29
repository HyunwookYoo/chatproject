#![cfg(all(feature = "test-hooks", debug_assertions))]
//! M9b: what this device takes of another one's past conversations, in one store and without a
//! network. The pages are made here, as the giving device would send them.
#[path = "support/m4_store.rs"]
#[allow(dead_code)]
mod support;

use chat_core::account::{InstallationId, PeerId};
use chat_core::storage_fixture::{
    CommitFault, ConversationId, Fixture, GroupPhase, HeadOf, HistoryAt, HistoryDbOp,
    HistoryDbReply, HistoryEnd, HistoryHead, HistoryId, HistoryInvite, HistoryItem, HistoryPage,
    HistoryText, MessageId, MessageKey, StartLine, TakeRow, TestPerson, change_bytes,
};
use chat_core::group_fixture::StayId;
use chat_core::{DeliveryState, ErrorCode, MessageKind, MessageView};
use sha2::{Digest, Sha256};

type Value = rusqlite::types::Value;

const NOW: u64 = 1_800_000_000_000;
const ID: HistoryId = HistoryId([7; 16]);
/// Own devices that give, and a device of somebody else.
const GIVER: InstallationId = InstallationId([0x91; 32]);
const OTHER: InstallationId = InstallationId([0x92; 32]);
const FAR: InstallationId = InstallationId([0x93; 32]);
const GROUP: ConversationId = ConversationId([0xEE; 32]);
const TEXTS: Option<HistoryAt> = Some(HistoryAt::Texts { before: None });
/// The place after the texts from `at_ms` on.
fn before(at_ms: u64) -> Option<HistoryAt> {
    let before = Some((at_ms, 1));
    Some(HistoryAt::Texts { before })
}

struct Taker {
    store: Option<Fixture>,
    person: TestPerson,
    me: PeerId,
    _dir: tempfile::TempDir,
}
impl std::ops::Deref for Taker {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        self.store.as_ref().unwrap()
    }
}
impl Drop for Taker {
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
impl Taker {
    /// A device without contacts and conversations.
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Fixture::open(dir.path(), support::protector())
            .await
            .unwrap();
        let person = TestPerson::new(41);
        let account = person.account(42, &[42, 43]);
        store.handle.commit_account(account).await.unwrap();
        Self {
            store: Some(store),
            me: person.peer(),
            person,
            _dir: dir,
        }
    }
    /// The same after `GIVER` has offered 100 texts.
    async fn offered() -> Self {
        let taker = Self::new().await;
        taker.offer(GIVER, ID).await;
        taker
    }
    async fn op(&self, op: HistoryDbOp) -> HistoryDbReply {
        self.history_op(op).await.unwrap()
    }
    async fn offer(&self, from: InstallationId, id: HistoryId) {
        let (texts, now) = (100, NOW);
        let op = HistoryDbOp::Offered {
            from,
            id,
            texts,
            now,
        };
        assert_eq!(self.op(op).await, HistoryDbReply::Done);
    }
    async fn take(&self, items: Vec<HistoryItem>, next: Option<HistoryAt>) -> Took {
        self.take_of(GIVER, items, next).await
    }
    async fn take_of(
        &self,
        from: InstallationId,
        items: Vec<HistoryItem>,
        next: Option<HistoryAt>,
    ) -> Took {
        match self.op(take(from, ID, items, next)).await {
            HistoryDbReply::Took {
                next: then,
                changed,
                alerts,
            } => {
                assert_eq!(then, next);
                Took { changed, alerts }
            }
            other => panic!("{other:?}"),
        }
    }
    async fn end(&self, from: InstallationId, end: HistoryEnd) -> HistoryDbReply {
        self.op(HistoryDbOp::EndTake {
            from,
            end,
            now: NOW + 5,
        })
        .await
    }
    async fn row(&self, from: InstallationId) -> TakeRow {
        match self.op(HistoryDbOp::Rows).await {
            HistoryDbReply::Rows { takes, .. } => {
                takes.into_iter().find(|row| row.from == from).unwrap()
            }
            other => panic!("{other:?}"),
        }
    }
    async fn rows(&self, sql: &str) -> Vec<Vec<Value>> {
        self.sql(sql).await.unwrap()
    }
    async fn count(&self, table: &str) -> i64 {
        match self.rows(&format!("SELECT count(*) FROM {table}")).await[0][0] {
            Value::Integer(count) => count,
            _ => unreachable!(),
        }
    }
    fn direct(&self, peer: PeerId) -> ConversationId {
        let mut both = [self.me, peer];
        both.sort();
        let mut hash = Sha256::new();
        hash.update(b"ChatProject/dm/v1");
        hash.update(both[0].0);
        hash.update(both[1].0);
        ConversationId(hash.finalize().into())
    }
    fn direct_head(&self, peer: PeerId, lamport_max: u64, last_at_ms: u64) -> HistoryItem {
        HistoryItem::Head(HistoryHead {
            conversation: self.direct(peer),
            lamport_max,
            last_at_ms,
            of: HeadOf::Direct { peer },
        })
    }
    /// Text `n` of the 1:1 conversation with `peer`, at the place and the time `n`.
    fn text(&self, peer: PeerId, sender: PeerId, n: u8) -> HistoryText {
        text(self.direct(peer), sender, n)
    }
    /// The conversation, newest first.
    async fn views(&self, id: ConversationId) -> Vec<MessageView> {
        let messages = self.messages().await.unwrap();
        messages.load_messages(id, None, 50).await.unwrap().items
    }
    async fn bodies(&self, id: ConversationId) -> Vec<String> {
        let views = self.views(id).await.into_iter();
        views.map(|view| view.body).collect()
    }
    async fn list(&self) -> Vec<chat_core::ConversationView> {
        let messages = self.messages().await.unwrap();
        messages.list_conversations(None, 50).await.unwrap().items
    }
    async fn order(&self) -> Vec<ConversationId> {
        self.list().await.into_iter().map(|c| c.id).collect()
    }
    async fn unread(&self, id: ConversationId) -> u64 {
        let list = self.list().await;
        list.iter().find(|c| c.id == id).unwrap().unread
    }
    async fn ahead(&self, key: MessageKey, kind: u8, at: u64) {
        let [c, p, m] = [
            blob(&key.conversation.0),
            blob(&key.sender.0),
            blob(&key.id.0),
        ];
        let sql = format!("INSERT INTO mailbox_status_ahead VALUES({c},{p},{m},{kind},{at})");
        self.rows(&sql).await;
    }
}
#[derive(Debug, PartialEq)]
struct Took {
    changed: Vec<ConversationId>,
    alerts: bool,
}

fn take(
    from: InstallationId,
    id: HistoryId,
    items: Vec<HistoryItem>,
    next: Option<HistoryAt>,
) -> HistoryDbOp {
    let page = HistoryPage {
        items,
        next,
        failed: 0,
    };
    HistoryDbOp::Take {
        from,
        id,
        page: Box::new(page),
        now: NOW + 1,
    }
}
fn blob(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("x'{hex}'")
}
fn peer(seed: u8) -> PeerId {
    TestPerson::new(seed).peer()
}
fn text(conversation: ConversationId, sender: PeerId, n: u8) -> HistoryText {
    HistoryText {
        key: MessageKey {
            conversation,
            sender,
            installation: FAR,
            id: MessageId([n; 16]),
        },
        kind: 1,
        lamport: n.into(),
        prev_hash: [1; 32],
        payload_hash: [n; 32],
        sent_at_ms: n.into(),
        recv_at_ms: u64::from(n) + 1,
        body: format!("text {n}"),
        delivered_at_ms: Some(u64::from(n) + 1),
        read_at_ms: None,
        seen: true,
        over_mls: true,
        late: false,
        invite: None,
    }
}
/// The hash that a text from before MLS has: of its frame.
fn before_mls_hash(text: &HistoryText) -> [u8; 32] {
    let key = &text.key;
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(10).unwrap().u8(1).unwrap().u8(0).unwrap();
    for id in [&key.conversation.0[..], &key.id.0, &key.sender.0] {
        e.bytes(id).unwrap();
    }
    e.bytes(&key.installation.0).unwrap();
    e.u64(text.lamport).unwrap();
    e.bytes(&text.prev_hash).unwrap();
    e.u64(text.sent_at_ms).unwrap();
    e.str(&text.body).unwrap();
    Sha256::digest(e.into_writer()).into()
}
fn items<const N: usize>(texts: [HistoryText; N]) -> Vec<HistoryItem> {
    texts.into_iter().map(HistoryItem::Text).collect()
}
fn group_head(title: &str, names: &[(PeerId, &str)], starts: Vec<StartLine>) -> HistoryItem {
    group_head_at(GROUP, 40, 40, title, names, starts)
}
fn group_head_at(
    conversation: ConversationId,
    lamport_max: u64,
    last_at_ms: u64,
    title: &str,
    names: &[(PeerId, &str)],
    starts: Vec<StartLine>,
) -> HistoryItem {
    let names = names.iter().map(|(peer, name)| (*peer, name.to_string()));
    HistoryItem::Head(HistoryHead {
        conversation,
        lamport_max,
        last_at_ms,
        of: HeadOf::Group {
            title: title.into(),
            members: 4,
            left: false,
            names: names.collect(),
            starts,
        },
    })
}
fn start(id: u8, lamport: Option<u64>) -> StartLine {
    let id = MessageId([id; 16]);
    StartLine { id, lamport }
}
const MESSAGES: &str = "SELECT * FROM message ORDER BY conversation,sender_peer,msg_id";
const UNREAD: &str = "SELECT id,unread FROM conversation ORDER BY id";
const STARTS: &str =
    "SELECT from_install,line,lamport FROM history_start ORDER BY from_install,line";

#[tokio::test]
async fn a_page_and_its_place_are_kept_together() {
    let taker = Taker::offered().await;
    let page = || {
        let text = taker.text(peer(1), peer(1), 5);
        let items = vec![taker.direct_head(peer(1), 9, 9), HistoryItem::Text(text)];
        take(GIVER, ID, items, TEXTS)
    };
    for fault in [CommitFault::WriteDenied, CommitFault::BeforeCommit] {
        taker.message_fault(fault).await;
        assert!(taker.history_op(page()).await.is_err());
        let row = taker.row(GIVER).await;
        assert_eq!(
            (row.state, row.at, row.got),
            (0, Some(HistoryAt::Heads { after: None }), 0)
        );
        assert_eq!(taker.count("message").await, 0);
        assert_eq!(taker.count("conversation").await, 0);
        assert_eq!(taker.count("history_head").await, 0);
    }
    taker.op(page()).await;
    let row = taker.row(GIVER).await;
    assert_eq!((row.state, row.at, row.got), (1, TEXTS, 1));
    assert_eq!(row.heard_at_ms, NOW + 1);
    assert_eq!(taker.bodies(taker.direct(peer(1))).await, ["text 5"]);
}

#[tokio::test]
async fn a_text_is_as_the_giver_had_it() {
    let taker = Taker::offered().await;
    let (them, id) = (peer(1), taker.direct(peer(1)));
    let sent = HistoryText {
        delivered_at_ms: None,
        ..taker.text(them, taker.me, 1)
    };
    let delivered = taker.text(them, taker.me, 2);
    let read = HistoryText {
        read_at_ms: Some(30),
        ..taker.text(them, taker.me, 3)
    };
    // Written before MLS.
    let got = HistoryText {
        over_mls: false,
        ..taker.text(them, them, 4)
    };
    let unread = HistoryText {
        seen: false,
        ..taker.text(them, them, 5)
    };
    let texts = items([sent, delivered, read, got, unread]);
    let head = taker.direct_head(them, 9, 5);
    let took = taker.take([vec![head], texts].concat(), TEXTS).await;
    assert_eq!((took.changed, took.alerts), (vec![id], false));

    let views = taker.views(id).await;
    let look = |view: &MessageView| (view.lamport, view.outgoing, view.state);
    assert_eq!(
        views.iter().map(look).collect::<Vec<_>>(),
        [
            (5, false, DeliveryState::Delivered),
            (4, false, DeliveryState::Delivered),
            (3, true, DeliveryState::Read),
            (2, true, DeliveryState::Delivered),
            (1, true, DeliveryState::SentDirect),
        ]
    );
    assert_eq!(taker.unread(id).await, 1);
    let kept = "SELECT sent_at_ms,recv_at_ms,delivered_at_ms,read_at_ms,seen_local,hex(payload_hash),hex(prev_hash) FROM message WHERE lamport=3";
    let (hash, prev) = ("03".repeat(32), "01".repeat(32));
    assert_eq!(
        taker.rows(kept).await,
        [[
            3.into(),
            4.into(),
            4.into(),
            30.into(),
            1.into(),
            hash.into(),
            prev.into()
        ]]
    );
    let over = "SELECT m.lamport FROM processed_ct p JOIN message m ON p.codec=2 AND p.hash=m.payload_hash AND p.sender_peer=m.sender_peer AND p.sender_install=m.sender_install ORDER BY 1";
    assert_eq!(
        taker.rows(over).await,
        [[Value::from(1)], [2.into()], [3.into()], [5.into()]]
    );
}

#[tokio::test]
async fn the_same_page_twice_changes_nothing() {
    let taker = Taker::offered().await;
    let page = |taker: &Taker| {
        let unread = HistoryText {
            seen: false,
            ..taker.text(peer(1), peer(1), 5)
        };
        let line = HistoryText {
            kind: 6,
            over_mls: false,
            ..text(GROUP, peer(1), 7)
        };
        let late = HistoryText {
            seen: false,
            late: true,
            ..text(GROUP, peer(1), 8)
        };
        let heads = vec![
            taker.direct_head(peer(1), 9, 9),
            taker.direct_head(peer(2), 9, 8),
            group_head("hiking", &[(peer(1), "Mina")], vec![start(1, Some(3))]),
        ];
        [heads, items([unread, line, late])].concat()
    };
    assert!(taker.take(page(&taker), TEXTS).await.alerts);
    let look = async || {
        let mut rows = taker.rows(MESSAGES).await;
        rows.extend(taker.rows(UNREAD).await);
        rows.extend(taker.rows("SELECT * FROM history_head ORDER BY 2").await);
        rows.extend(taker.rows(STARTS).await);
        rows.extend(taker.rows("SELECT * FROM mailbox_notify").await);
        rows
    };
    let (rows, order) = (look().await, taker.order().await);
    assert_eq!(order.len(), 3);
    let nothing = Took {
        changed: Vec::new(),
        alerts: false,
    };
    assert_eq!(taker.take(page(&taker), before(5)).await, nothing);
    assert_eq!(look().await, rows);
    assert_eq!(taker.order().await, order);
}

#[tokio::test]
async fn pages_in_any_order_end_the_same() {
    let mut ends = Vec::new();
    for order in [[0, 1, 2], [2, 0, 1], [1, 2, 0]] {
        let taker = Taker::offered().await;
        let heads = vec![
            taker.direct_head(peer(1), 30, 21),
            group_head("hiking", &[], Vec::new()),
        ];
        taker.take(heads, TEXTS).await;
        let page = |n: u8| {
            let unread = HistoryText {
                seen: n == 1,
                ..taker.text(peer(1), peer(1), 10 + n)
            };
            items([unread, text(GROUP, peer(2), 20 + n)])
        };
        for (n, at_ms) in order.into_iter().zip([12, 11, 10]) {
            taker.take(page(n), before(at_ms)).await;
        }
        taker.take(Vec::new(), None).await;
        let mut end = taker.rows(MESSAGES).await;
        end.extend(taker.rows(UNREAD).await);
        ends.push((end, taker.order().await));
    }
    assert_eq!(ends[0].0.len(), 6 + 2);
    assert_eq!(ends[0], ends[1]);
    assert_eq!(ends[0], ends[2]);
}

#[tokio::test]
async fn what_is_here_already_stays_as_it_is() {
    let taker = Taker::offered().await;
    let (them, id) = (peer(1), taker.direct(peer(1)));
    let unread = HistoryText {
        seen: false,
        ..taker.text(them, them, 1)
    };
    let sent = HistoryText {
        delivered_at_ms: None,
        ..taker.text(them, taker.me, 2)
    };
    let head = taker.direct_head(them, 9, 5);
    let first = [vec![head], items([unread.clone(), sent.clone()])].concat();
    taker.take(first, TEXTS).await;
    let rows = taker.rows(MESSAGES).await;

    let read = HistoryText {
        seen: true,
        late: true,
        ..unread
    };
    let delivered = HistoryText {
        delivered_at_ms: Some(50),
        read_at_ms: Some(60),
        body: "another".into(),
        ..sent
    };
    let took = taker.take(items([read, delivered]), before(1)).await;
    assert_eq!((took.changed, took.alerts), (vec![], false));
    assert_eq!(taker.rows(MESSAGES).await, rows);
    assert_eq!(taker.unread(id).await, 1);
    // They count as taken all the same.
    let row = taker.row(GIVER).await;
    assert_eq!((row.got, row.lost), (4, 0));
}

#[tokio::test]
async fn early_states_are_joined() {
    let taker = Taker::offered().await;
    let (them, id) = (peer(1), taker.direct(peer(1)));
    let own = |n| HistoryText {
        delivered_at_ms: None,
        ..taker.text(them, taker.me, n)
    };
    let theirs = |n| HistoryText {
        seen: false,
        late: true,
        ..taker.text(them, them, n)
    };
    let (read_here, delivered, read, both) = (theirs(1), own(2), own(3), own(4));
    let withdrawn = own(5);
    // The giver knew an earlier time.
    let earlier = taker.text(them, taker.me, 6);
    taker.ahead(read_here.key, 1, 70).await;
    taker.ahead(delivered.key, 2, 71).await;
    taker.ahead(read.key, 3, 72).await;
    taker.ahead(both.key, 2, 73).await;
    taker.ahead(both.key, 3, 74).await;
    taker.ahead(withdrawn.key, 4, 75).await;
    taker.ahead(earlier.key, 2, 76).await;
    let head = taker.direct_head(them, 9, 5);
    let texts = items([read_here, delivered, read, both, withdrawn, earlier]);
    let took = taker.take([vec![head], texts].concat(), TEXTS).await;

    // Read on another device already, so nobody hears of it.
    assert!(!took.alerts);
    assert_eq!(taker.unread(id).await, 0);
    let states = "SELECT lamport,delivered_at_ms,read_at_ms,seen_local FROM message ORDER BY 1";
    let none = Value::Null;
    assert_eq!(
        taker.rows(states).await,
        [
            [1.into(), 2.into(), none.clone(), 1.into()],
            [2.into(), 71.into(), none.clone(), 1.into()],
            [3.into(), 72.into(), 72.into(), 1.into()],
            [4.into(), 73.into(), 74.into(), 1.into()],
            [5.into(), none.clone(), none.clone(), 1.into()],
            [6.into(), 7.into(), none, 1.into()],
        ]
    );
    let left = taker.rows("SELECT kind FROM mailbox_status_ahead").await;
    assert_eq!(left, [[Value::from(4)]]);
}

#[tokio::test]
async fn nothing_goes_out_of_a_take() {
    let taker = Taker::offered().await;
    let unread = HistoryText {
        seen: false,
        ..taker.text(peer(1), peer(1), 1)
    };
    let own = taker.text(peer(1), taker.me, 2);
    let in_group = HistoryText {
        seen: false,
        ..text(GROUP, peer(1), 3)
    };
    let own_in_group = text(GROUP, taker.me, 4);
    let heads = vec![
        taker.direct_head(peer(1), 9, 9),
        group_head("hiking", &[], Vec::new()),
    ];
    let texts = items([unread, own, in_group, own_in_group]);
    let took = taker.take([heads, texts].concat(), None).await;
    assert!(!took.alerts);
    assert_eq!(taker.count("message").await, 4);
    for table in [
        "receipt_job",
        "mailbox_store",
        "outbox",
        "push_delivery",
        "group_queued",
        "group_entry",
        "group_change",
        "group_read",
        "mailbox_notify",
    ] {
        assert_eq!(taker.count(table).await, 0, "{table}");
    }
}

/// Design 8.4: the sender never tried this device with a text from before MLS, and refuses its
/// receipt. What is read here still counts as read here.
#[tokio::test]
async fn a_text_from_before_mls_is_read_without_a_receipt() {
    let taker = Taker::offered().await;
    let (them, id) = (peer(1), taker.direct(peer(1)));
    let unread = |n, over_mls| HistoryText {
        seen: false,
        over_mls,
        ..taker.text(them, them, n)
    };
    let (old, new) = (unread(1, false), unread(2, true));
    let keys = [old.key, new.key];
    let head = taker.direct_head(them, 9, 2);
    let took = [vec![head], items([old, new])].concat();
    taker.take(took, None).await;
    let messages = taker.messages().await.unwrap();
    messages.set_share_read(true).await.unwrap();
    assert_eq!(taker.unread(id).await, 2);

    messages.mark_read(id, vec![keys[0]], NOW).await.unwrap();
    assert_eq!(taker.unread(id).await, 1);
    let seen = "SELECT lamport FROM message WHERE seen_local=1";
    assert_eq!(taker.rows(seen).await, [[Value::from(1)]]);
    assert_eq!(taker.count("receipt_job").await, 0);

    messages.mark_read(id, vec![keys[1]], NOW).await.unwrap();
    assert_eq!(taker.unread(id).await, 0);
    let jobs = "SELECT hex(msg_id),kind FROM receipt_job";
    let second = Value::from("02".repeat(16));
    assert_eq!(taker.rows(jobs).await, [[second, 2.into()]]);

    // Nor does reading it again make one.
    messages.mark_read(id, keys.to_vec(), NOW).await.unwrap();
    assert_eq!(taker.count("receipt_job").await, 1);
}

/// Whether the read was stored is not known; the store finds the text as it should be and goes on.
#[tokio::test]
async fn an_uncertain_read_of_a_text_from_before_mls_is_settled() {
    for (fault, left) in [
        (CommitFault::BeforeCommit, 1),
        (CommitFault::AfterCommit, 0),
    ] {
        let taker = Taker::offered().await;
        let (them, id) = (peer(1), taker.direct(peer(1)));
        let mut old = HistoryText {
            seen: false,
            over_mls: false,
            ..taker.text(them, them, 1)
        };
        old.payload_hash = before_mls_hash(&old);
        let key = old.key;
        let head = taker.direct_head(them, 9, 1);
        taker.take([vec![head], items([old])].concat(), None).await;
        let messages = taker.messages().await.unwrap();
        taker.message_fault(fault).await;
        let read = messages.mark_read(id, vec![key], NOW).await;
        assert_eq!(read.unwrap_err().code, ErrorCode::StorageUncertain);
        assert_eq!(taker.unread(id).await, left);
        messages.mark_read(id, vec![key], NOW).await.unwrap();
        assert_eq!(taker.unread(id).await, 0);
    }
}

#[tokio::test]
async fn a_late_text_is_marked_once() {
    let taker = Taker::offered().await;
    let late = |text: HistoryText| HistoryText { late: true, ..text };
    let unread = HistoryText {
        seen: false,
        ..taker.text(peer(1), peer(1), 1)
    };
    // It waited for its contact, and would be asked for once more.
    let key = unread.key;
    let [c, p, i, m] = [
        &key.conversation.0[..],
        &key.sender.0,
        &key.installation.0,
        &key.id.0,
    ]
    .map(blob);
    let other = blob(&OTHER.0);
    let waits = format!("INSERT INTO mailbox_notify VALUES({c},{p},{i},{m},{other})");
    taker.rows(&waits).await;

    let read = late(taker.text(peer(1), peer(1), 2));
    let own = late(taker.text(peer(1), taker.me, 3));
    let texts = || items([late(unread.clone()), read.clone(), own.clone()]);
    let head = taker.direct_head(peer(1), 9, 9);
    let last = |after| Some(HistoryAt::Last { after });
    let took = taker.take([vec![head], texts()].concat(), last(3)).await;
    assert!(took.alerts);
    let marked = "SELECT msg_id,holder FROM mailbox_notify";
    let one = [[Value::Blob(vec![1; 16]), Value::Blob(GIVER.0.to_vec())]];
    assert_eq!(taker.rows(marked).await, one);
    assert!(!taker.take(texts(), last(4)).await.alerts);
    assert_eq!(taker.rows(marked).await, one);
}

#[tokio::test]
async fn a_wrong_item_does_not_stop_the_page() {
    let taker = Taker::offered().await;
    let (them, id) = (peer(1), taker.direct(peer(1)));
    let first = taker.text(them, them, 5);
    let empty = HistoryText {
        body: String::new(),
        ..taker.text(them, them, 6)
    };
    let same_place = taker.text(them, taker.me, 5);
    let page = vec![
        taker.direct_head(them, 9, 9),
        group_head_at(id, 9, 9, "false", &[], Vec::new()),
        HistoryItem::Text(text(ConversationId([9; 32]), them, 1)),
        HistoryItem::Text(taker.text(them, peer(3), 2)),
        HistoryItem::Text(empty),
        HistoryItem::Text(first),
        HistoryItem::Text(same_place),
        HistoryItem::Text(taker.text(them, them, 7)),
    ];
    taker.take(page, TEXTS).await;
    assert_eq!(taker.bodies(id).await, ["text 7", "text 5"]);
    assert_eq!(taker.order().await, [id]);
    let row = taker.row(GIVER).await;
    assert_eq!((row.got, row.lost), (6, 5));
}

#[tokio::test]
async fn what_the_database_cannot_hold_is_counted() {
    let taker = Taker::offered().await;
    let (them, big) = (peer(1), i64::MAX as u64 + 1);
    let with = |change: fn(&mut HistoryText, u64)| {
        let mut text = taker.text(them, them, 1);
        change(&mut text, big);
        HistoryItem::Text(text)
    };
    let wrong_start = vec![start(1, Some(big))];
    let own_head = taker.direct_head(taker.me, 1, 1);
    let page = vec![
        taker.direct_head(them, 9, 9),
        taker.direct_head(peer(2), big, 9),
        taker.direct_head(peer(2), 9, big),
        own_head,
        group_head("hiking", &[], wrong_start),
        with(|text, big| text.lamport = big),
        with(|text, big| text.sent_at_ms = big),
        with(|text, big| text.recv_at_ms = big),
        with(|text, big| text.delivered_at_ms = Some(big)),
        with(|text, big| text.read_at_ms = Some(big)),
        // A line of a group and an invite without its card, in a 1:1 conversation.
        with(|text, _| text.kind = 3),
        with(|text, _| text.kind = 2),
    ];
    let op = HistoryDbOp::Take {
        from: GIVER,
        id: ID,
        page: Box::new(HistoryPage {
            items: page,
            next: TEXTS,
            failed: 3,
        }),
        now: NOW,
    };
    taker.op(op).await;
    assert_eq!(taker.count("message").await, 0);
    let shown = [peer(2), them].map(|peer| taker.direct(peer));
    assert_eq!(taker.order().await, shown);
    assert_eq!(taker.row(GIVER).await.lost, 4 + 7 + 3);

    let op = HistoryDbOp::Take {
        from: GIVER,
        id: ID,
        page: Box::new(HistoryPage {
            items: Vec::new(),
            next: before(1),
            failed: u32::MAX,
        }),
        now: NOW,
    };
    taker.op(op).await;
    assert_eq!(taker.row(GIVER).await.lost, u32::MAX);
}

/// A device refuses what is 1,000,000 places further than what it has, and nobody can write above the
/// last place there is.
#[tokio::test]
async fn a_wrong_place_does_not_keep_the_person_from_writing() {
    const LEAD: u64 = 1_000_000;
    let taker = Taker::offered().await;
    let (them, most) = (peer(1), i64::MAX as u64);
    let far = |n, lamport| HistoryText {
        lamport,
        ..taker.text(them, them, n)
    };
    let texts = items([far(1, most), far(2, LEAD + 1), far(5, 5)]);
    let heads = vec![
        taker.direct_head(them, most, 9),
        group_head_at(GROUP, LEAD + 1, 9, "hiking", &[], Vec::new()),
    ];
    taker.take([heads, texts].concat(), TEXTS).await;
    let row = taker.row(GIVER).await;
    assert_eq!((row.at, row.got, row.lost), (TEXTS, 3, 2 + 2));
    assert_eq!(taker.bodies(taker.direct(them)).await, ["text 5"]);
    let messages = taker.messages().await.unwrap();
    let mine = messages.enqueue(them, MessageId([9; 16]), "mine".into(), NOW);
    assert_eq!(mine.await.unwrap().lamport, 6);
    let place = format!(
        "SELECT lamport_max FROM conversation WHERE id={}",
        blob(&GROUP.0)
    );
    assert_eq!(taker.rows(&place).await, [[Value::from(0)]]);

    // The head makes room for the texts of a long conversation.
    let them = peer(2);
    let far = |n, lamport| HistoryText {
        lamport,
        ..taker.text(them, them, n)
    };
    let texts = items([far(2, LEAD), far(1, 1)]);
    let head = taker.direct_head(them, LEAD, 9);
    taker.take([vec![head], texts].concat(), None).await;
    assert_eq!(taker.row(GIVER).await.lost, 2 + 2);
    let bodies = taker.bodies(taker.direct(them)).await;
    assert_eq!(bodies, ["text 2", "text 1"]);
}

/// Above the last place there is, a contact takes nothing from this device any more. Many steps of the
/// widest kind in one page would get there soon.
#[tokio::test]
async fn a_page_moves_a_place_once() {
    const LEAD: u64 = 1_000_000;
    let taker = Taker::offered().await;
    let them = peer(1);
    let head = |n| taker.direct_head(them, n * LEAD, 9);
    let far = HistoryText {
        lamport: 2 * LEAD,
        ..taker.text(them, them, 1)
    };
    taker.take([(1..=4).map(head).collect(), items([far])].concat(), TEXTS).await;
    assert_eq!(taker.row(GIVER).await.lost, 3 + 1);
    let place = "SELECT lamport_max FROM conversation";
    assert_eq!(taker.rows(place).await, [[Value::from(LEAD as i64)]]);
}

#[tokio::test]
async fn the_next_place_is_after_the_last_one() {
    let taker = Taker::offered().await;
    let head = |id, part| HistoryAt::Heads {
        after: Some((ConversationId([id; 32]), part)),
    };
    let texts = |at_ms, row| HistoryAt::Texts {
        before: Some((at_ms, row)),
    };
    let last = |after| HistoryAt::Last { after };
    let places = [
        HistoryAt::Heads { after: None },
        head(1, 0),
        head(1, 1),
        head(2, 0),
        HistoryAt::Texts { before: None },
        texts(50, 9),
        texts(50, 8),
        texts(40, 900),
        last(0),
        last(3),
        last(900),
    ];
    let big = i64::MAX as u64 + 1;
    let never = [texts(big, 1), texts(1, big), last(big)];
    let text = taker.text(peer(1), peer(1), 5);
    for (n, at) in places.into_iter().enumerate() {
        if n > 0 {
            taker.take(Vec::new(), Some(at)).await;
        }
        for wrong in places[..=n].iter().chain(&never) {
            let page = take(GIVER, ID, items([text.clone()]), Some(*wrong));
            let refused = taker.history_op(page).await.unwrap_err();
            assert_eq!(refused.code, ErrorCode::InvalidMessage);
            let row = taker.row(GIVER).await;
            assert_eq!((row.at, row.got), (Some(at), 0));
        }
    }
    assert_eq!(taker.count("message").await, 0);
    taker.take(items([text]), None).await;
    assert_eq!(taker.row(GIVER).await.state, 2);
}

#[tokio::test]
async fn a_taken_place_in_a_group_is_the_next() {
    let taker = Taker::offered().await;
    let head = group_head("hiking", &[], Vec::new());
    let both = items([text(GROUP, peer(1), 5), text(GROUP, peer(2), 5)]);
    taker.take([vec![head], both].concat(), TEXTS).await;
    let views = taker.views(GROUP).await;
    let look: Vec<_> = views.iter().map(|v| (v.lamport, v.key.sender)).collect();
    assert_eq!(look, [(6, peer(2)), (5, peer(1))]);
    assert_eq!(taker.row(GIVER).await.lost, 0);
}

#[tokio::test]
async fn a_deleted_contact_does_not_come_back() {
    let taker = Taker::offered().await;
    let head = taker.direct_head(peer(1), 9, 9);
    let text = taker.text(peer(1), peer(1), 5);
    taker.take(vec![head, HistoryItem::Text(text)], None).await;
    assert_eq!(taker.list().await[0].peer, Some(peer(1)));
    // The account has no contact, and the take did not touch it.
    let account = taker.handle.load_account().await.unwrap().unwrap();
    let expected = taker.person.account(42, &[42, 43]);
    assert!(*account.payload == *expected.payload);
}

#[tokio::test]
async fn the_list_follows_the_last_text() {
    let taker = Taker::offered().await;
    let messages = taker.messages().await.unwrap();
    // Used here before: a conversation, and a group that this device just came into.
    messages.open_dm(taker.me, peer(5)).await.unwrap();
    let mine = messages.enqueue(peer(5), MessageId([1; 16]), "here".into(), 350);
    let here = mine.await.unwrap().key.conversation;
    let joined = taker.group_create("new", "me", 1_000).await.unwrap();
    let (group, me, zero) = (blob(&joined.0), blob(&taker.me.0), blob(&[0; 32]));
    let line = format!(
        "INSERT INTO message VALUES({group},{me},{zero},zeroblob(16),1,{zero},{zero},9000,9000,'me',0,1,NULL,NULL,1,0,NULL,NULL,x'',8)"
    );
    taker.rows(&line).await;

    let [a, b] = [1, 2].map(|n| taker.direct(peer(n)));
    let heads = vec![
        taker.direct_head(peer(1), 9, 100),
        group_head_at(joined, 9, 200, "new", &[], Vec::new()),
        taker.direct_head(peer(2), 9, 500),
    ];
    let more = Some(HistoryAt::Heads {
        after: Some((b, 0)),
    });
    taker.take(heads, more).await;
    let head = group_head_at(GROUP, 9, 400, "hiking", &[], Vec::new());
    let took = taker.take(vec![head], TEXTS).await;
    let order = [b, GROUP, here, joined, a];
    assert_eq!(taker.order().await, order);
    // The places in the list are other ones now, also where nothing else changed.
    assert_eq!(took.changed.len(), 5);

    // The oldest conversation gets its texts last, and none of them moves one.
    let sent_at = |mut text: HistoryText, at| {
        text.sent_at_ms = at;
        text
    };
    let texts = [
        sent_at(taker.text(peer(2), peer(2), 9), 500),
        sent_at(text(GROUP, peer(2), 9), 400),
        sent_at(text(joined, peer(2), 9), 200),
        sent_at(taker.text(peer(1), peer(1), 9), 100),
        sent_at(taker.text(peer(1), peer(1), 8), 90),
    ];
    for text in texts {
        let at = before(text.sent_at_ms);
        taker.take(items([text]), at).await;
        assert_eq!(taker.order().await, order);
    }
    // One that came to the giver after the start is the newest of all.
    let new = sent_at(taker.text(peer(1), peer(1), 10), 600);
    taker.take(items([new]), None).await;
    assert_eq!(taker.order().await, [a, b, GROUP, here, joined]);
    assert_eq!(taker.count("history_head").await, 0);
}

#[tokio::test]
async fn a_group_this_device_lacks_is_left() {
    let taker = Taker::offered().await;
    let names = [(peer(1), "Mina"), (peer(2), "Jun")];
    let parts = vec![
        group_head("hiking", &names[..1], Vec::new()),
        group_head("hiking", &names[1..], Vec::new()),
    ];
    let took = taker.take(parts, TEXTS).await;
    assert_eq!(took.changed, [GROUP]);
    let list = taker.list().await;
    let summary = list[0].group.as_ref().unwrap();
    assert_eq!(
        (list.len(), summary.phase, &*summary.title, summary.members),
        (1, GroupPhase::Left, "hiking", 4)
    );
    let line = HistoryText {
        kind: 3,
        body: "Jun".into(),
        delivered_at_ms: None,
        ..text(GROUP, peer(2), 2)
    };
    let unread = HistoryText {
        seen: false,
        ..text(GROUP, peer(1), 3)
    };
    let own = HistoryText {
        delivered_at_ms: None,
        ..text(GROUP, taker.me, 4)
    };
    taker.take(items([line, unread, own]), None).await;
    let views = taker.views(GROUP).await;
    let look = |v: &MessageView| (v.kind, v.outgoing, v.state);
    assert_eq!(
        views.iter().map(look).collect::<Vec<_>>(),
        [
            (MessageKind::Text, true, DeliveryState::SentDirect),
            (MessageKind::Text, false, DeliveryState::Delivered),
            (MessageKind::Joined, false, DeliveryState::SentDirect),
        ]
    );
    assert_eq!(taker.unread(GROUP).await, 1);
    let mut former = taker.group_former(GROUP).await.unwrap();
    former.sort_by(|a, b| b.1.cmp(&a.1));
    assert_eq!(former, names.map(|(peer, name)| (peer, name.into())));
}

#[tokio::test]
async fn a_known_group_keeps_title_and_members() {
    let taker = Taker::offered().await;
    let known = taker.group_create("mine", "me", 1_000).await.unwrap();
    let id = blob(&known.0);
    let name = format!(
        "INSERT INTO group_name VALUES({id},{},'Mina')",
        blob(&peer(1).0)
    );
    taker.rows(&name).await;
    let head = || {
        let names = [(peer(1), "other"), (peer(2), "Jun")];
        group_head_at(known, 9, 9, "theirs", &names, Vec::new())
    };
    taker.take(vec![head()], before(3)).await;
    let summary = async || taker.list().await[0].group.clone().unwrap();
    let is = async |phase, title: &str, members| {
        let summary = summary().await;
        assert_eq!(
            (summary.phase, &*summary.title, summary.members),
            (phase, title, members)
        );
    };
    is(GroupPhase::Member, "mine", 1).await;
    let names = "SELECT name FROM group_name ORDER BY name";
    let kept = ["Jun", "Mina"].map(|name| [Value::from(name.to_string())]);
    assert_eq!(taker.rows(names).await, kept);

    let left = async |title: &str| {
        let sql = format!(
            "UPDATE group_chat SET phase=2,members=0,joined_at_ms=NULL,title='{title}' WHERE conversation={id}"
        );
        taker.rows(&sql).await;
    };
    left("before").await;
    taker.take(vec![head()], before(2)).await;
    let title = "SELECT title FROM group_chat";
    assert_eq!(
        taker.rows(title).await,
        [[Value::from("before".to_string())]]
    );
    // As the list of the own groups makes it: without a title, and not in the list yet.
    left("").await;
    assert!(taker.list().await.is_empty());
    assert_eq!(taker.take(vec![head()], before(1)).await.changed, [known]);
    is(GroupPhase::Left, "theirs", 0).await;
}

#[tokio::test]
async fn a_new_text_goes_below_what_comes() {
    let taker = Taker::offered().await;
    let messages = taker.messages().await.unwrap();
    let head = taker.direct_head(peer(1), 40, 9);
    taker.take(vec![head], TEXTS).await;
    let new = messages.enqueue(peer(1), MessageId([1; 16]), "new".into(), 50);
    assert_eq!(new.await.unwrap().lamport, 41);
    let old = taker.text(peer(1), peer(1), 40);
    taker.take(items([old]), None).await;
    let id = taker.direct(peer(1));
    assert_eq!(taker.bodies(id).await, ["new", "text 40"]);
}

#[tokio::test]
async fn an_invite_comes_with_its_card() {
    let taker = Taker::offered().await;
    let them = TestPerson::new(1);
    let mine = &taker.person;
    let invite = |from: &TestPerson, to, n: u8, state, accepted_by| {
        let signed = from.invite(ConversationId([n; 32]), to);
        HistoryText {
            kind: 2,
            body: "hiking".into(),
            invite: Some(HistoryInvite {
                invite: change_bytes(&signed),
                title: "hiking".into(),
                names: vec!["Jun".into(), "Mina".into()],
                count: 2,
                state,
                accepted_by,
            }),
            ..taker.text(them.peer(), from.peer(), n)
        }
    };
    let declined = invite(&them, taker.me, 1, 2, None);
    let sent = invite(mine, them.peer(), 2, 0, Some(MessageId([8; 16])));
    // Signed by somebody else than who sent it, and for somebody else.
    let forged = HistoryText {
        key: taker.text(them.peer(), them.peer(), 3).key,
        ..invite(mine, them.peer(), 3, 0, None)
    };
    let astray = invite(&them, peer(9), 4, 0, None);
    let head = taker.direct_head(them.peer(), 9, 9);
    let texts = items([declined, sent, forged, astray]);
    taker.take([vec![head], texts].concat(), TEXTS).await;
    assert_eq!(taker.row(GIVER).await.lost, 2);
    let cards = "SELECT i.title,i.count,i.state,i.accepted_by,i.accept_shown FROM group_invite i JOIN message m USING(conversation,sender_install,msg_id) WHERE m.sender_peer=i.inviter AND m.kind=2 ORDER BY m.lamport";
    let title = || Value::from("hiking".to_string());
    assert_eq!(
        taker.rows(cards).await,
        [
            [title(), 2.into(), 2.into(), Value::Null, 0.into()],
            [
                title(),
                2.into(),
                0.into(),
                Value::Blob(vec![8; 16]),
                0.into()
            ],
        ]
    );
    assert_eq!(taker.count("mailbox_notify").await, 0);
}

#[tokio::test]
async fn full_goes_on_where_it_stopped() {
    let taker = Taker::offered().await;
    let at = Some(HistoryAt::Texts {
        before: Some((77, 5)),
    });
    let text = taker.text(peer(1), peer(1), 5);
    let page = vec![
        taker.direct_head(peer(1), 9, 9),
        HistoryItem::Text(text.clone()),
    ];
    taker.take(page, at).await;
    assert_eq!(
        taker.end(GIVER, HistoryEnd::Full).await,
        HistoryDbReply::Done
    );
    let row = taker.row(GIVER).await;
    assert_eq!((row.state, row.at, row.told), (4, at, false));
    assert_eq!(row.ended_at_ms, None);
    // Nothing is taken until there is room.
    let page = take(GIVER, ID, items([text]), at);
    assert_eq!(taker.op(page).await, HistoryDbReply::Gone);

    let told = HistoryDbOp::TakeTold {
        from: GIVER,
        id: ID,
    };
    assert_eq!(taker.op(told).await, HistoryDbReply::Done);
    assert!(taker.row(GIVER).await.told);
    taker.offer(GIVER, ID).await;
    let row = taker.row(GIVER).await;
    assert_eq!((row.state, row.at, row.got, row.total), (1, at, 1, 100));
    assert_eq!(taker.count("history_head").await, 1);
}

#[tokio::test]
async fn an_end_is_said_until_it_is_heard() {
    let taker = Taker::offered().await;
    let row = taker.row(GIVER).await;
    assert_eq!((row.id, row.state, row.total), (ID, 0, 100));
    assert_eq!((row.started_at_ms, row.heard_at_ms), (NOW, NOW));
    // Nothing to be told yet.
    let told = || HistoryDbOp::TakeTold {
        from: GIVER,
        id: ID,
    };
    assert_eq!(taker.op(told()).await, HistoryDbReply::Gone);

    let head = group_head("hiking", &[], vec![start(1, None)]);
    taker.take(vec![head.clone()], None).await;
    let done = taker.row(GIVER).await;
    assert_eq!((done.state, done.at, done.told), (2, None, false));
    assert_eq!(done.ended_at_ms, Some(NOW + 1));
    // Over is over.
    let again = take(GIVER, ID, Vec::new(), TEXTS);
    assert_eq!(taker.op(again).await, HistoryDbReply::Gone);
    assert_eq!(
        taker.end(GIVER, HistoryEnd::Stopped).await,
        HistoryDbReply::Gone
    );
    assert_eq!(taker.op(told()).await, HistoryDbReply::Done);
    assert!(taker.row(GIVER).await.told);
    // The giver did not hear it after all.
    taker.offer(GIVER, ID).await;
    assert_eq!(taker.row(GIVER).await, done);

    // Another one begins at the beginning.
    let new = HistoryId([8; 16]);
    taker.offer(GIVER, new).await;
    let row = taker.row(GIVER).await;
    let begin = Some(HistoryAt::Heads { after: None });
    assert_eq!((row.id, row.state, row.at, row.got), (new, 0, begin, 0));
    let old = take(GIVER, ID, Vec::new(), TEXTS);
    assert_eq!(taker.op(old).await, HistoryDbReply::Gone);
    let unknown = take(OTHER, new, Vec::new(), TEXTS);
    assert_eq!(taker.op(unknown).await, HistoryDbReply::Gone);

    taker.op(take(GIVER, new, vec![head], TEXTS)).await;
    assert_eq!(
        taker.end(GIVER, HistoryEnd::Stopped).await,
        HistoryDbReply::Done
    );
    let row = taker.row(GIVER).await;
    assert_eq!(
        (row.state, row.told, row.ended_at_ms),
        (3, false, Some(NOW + 5))
    );
    // What the first one said of the line counts. A line that is written later goes by the second one if nothing counts.
    assert_eq!(taker.count("history_head").await, 0);
    let none = |from: [u8; 32]| {
        let line = Value::Blob(vec![1; 16]);
        [Value::Blob(from.to_vec()), line, Value::Null]
    };
    assert_eq!(taker.rows(STARTS).await, [none([0; 32]), none(GIVER.0)]);

    let much = HistoryDbOp::Offered {
        from: OTHER,
        id: ID,
        texts: u64::MAX,
        now: NOW,
    };
    let refused = taker.history_op(much).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::InvalidMessage);
}

#[tokio::test]
async fn what_two_givers_say_of_a_start_is_joined() {
    let taker = Taker::offered().await;
    taker.offer(OTHER, ID).await;
    let row = |from: InstallationId, line: u8, lamport: Option<i64>| {
        let lamport = lamport.map_or(Value::Null, Value::from);
        vec![
            Value::Blob(from.0.to_vec()),
            Value::Blob(vec![line; 16]),
            lamport,
        ]
    };
    let counts = InstallationId([0; 32]);
    let first = vec![
        start(1, Some(5)),
        start(2, Some(9)),
        start(3, None),
        start(4, Some(2)),
    ];
    let second = vec![
        start(1, Some(3)),
        start(2, None),
        start(3, Some(1)),
        start(4, Some(6)),
    ];
    taker
        .take_of(GIVER, vec![group_head("hiking", &[], first)], TEXTS)
        .await;
    taker
        .take_of(OTHER, vec![group_head("hiking", &[], second)], TEXTS)
        .await;
    assert_eq!(taker.count("history_start").await, 8);
    taker.take_of(GIVER, Vec::new(), None).await;
    let of_other = [
        row(OTHER, 1, Some(3)),
        row(OTHER, 2, None),
        row(OTHER, 3, Some(1)),
        row(OTHER, 4, Some(6)),
    ];
    let after_one = [
        row(counts, 1, Some(5)),
        row(counts, 2, Some(9)),
        row(counts, 3, None),
        row(counts, 4, Some(2)),
    ];
    assert_eq!(taker.rows(STARTS).await, [after_one, of_other].concat());
    // The other one still says when the last text was.
    assert_eq!(taker.count("history_head").await, 1);
    taker.take_of(OTHER, Vec::new(), None).await;
    assert_eq!(
        taker.rows(STARTS).await,
        [
            row(counts, 1, Some(3)),
            row(counts, 2, None),
            row(counts, 3, None),
            row(counts, 4, Some(2)),
        ]
    );
}

/// A group of `taker` with a line (kind 3) that its log brought, and the entry of it.
async fn with_line(taker: &Taker) -> (ConversationId, HistoryText, Vec<u8>) {
    let group = taker.group_create("hiking", "me", 1_000).await.unwrap();
    let guest = TestPerson::new(9);
    let accept = guest.accept(group, "Mina", &taker.person, StayId(group.0), &[]);
    let line = HistoryText {
        key: MessageKey {
            installation: InstallationId([0; 32]),
            id: MessageId(accept.id.0[..16].try_into().unwrap()),
            ..text(group, guest.peer(), 1).key
        },
        kind: 3,
        lamport: 35,
        body: "Mina".into(),
        delivered_at_ms: None,
        ..text(group, guest.peer(), 1)
    };
    (group, line, accept.entry)
}

/// The group's log and a giver both bring it, in either order.
#[tokio::test]
async fn a_line_goes_where_most_was_before_it() {
    for from_log_first in [true, false] {
        let taker = Taker::offered().await;
        let (group, line, entry) = with_line(&taker).await;
        let me = taker.group_device().await.unwrap();
        let from_log = async || taker.group_take(group, me, &entry, 2_000).await.unwrap();
        if from_log_first {
            from_log().await;
            assert_eq!(taker.views(group).await[0].lamport, 1);
        }
        let head = group_head_at(group, 40, 40, "hiking", &[], Vec::new());
        let old = text(group, peer(1), 30);
        let took = taker.take(vec![head, HistoryItem::Text(line.clone())], TEXTS).await;
        assert_eq!(took.changed, [group]);
        taker.take(items([old]), before(9)).await;
        from_log().await;
        assert_eq!(taker.bodies(group).await, ["Mina", "text 30"]);
        assert_eq!(taker.views(group).await[0].lamport, 35);
        // Another giver came into the group later, so the line is further up there.
        let lower = HistoryText { lamport: 2, ..line };
        assert!(taker.take(items([lower]), before(8)).await.changed.is_empty());
        assert_eq!(taker.views(group).await[0].lamport, 35);
        // The texts up to 40 are still to come.
        let new = taker.group_write(group, 7, "new").await.unwrap();
        let views = taker.views(group).await;
        assert_eq!((views[0].key, views[0].lamport), (new, 41));
    }
}

/// A group that this device was never in, which has no such line of its own.
#[tokio::test]
async fn a_start_line_is_put_moved_or_hidden() {
    let taker = Taker::offered().await;
    taker.offer(OTHER, ID).await;
    let head = |starts| group_head("hiking", &[(peer(1), "Mina")], starts);
    let first = vec![start(1, Some(5)), start(2, None), start(3, Some(i64::MAX as u64))];
    taker.take(vec![head(first)], TEXTS).await;
    let old = items([text(GROUP, peer(1), 6), text(GROUP, peer(1), 4)]);
    taker.take(old, None).await;
    let shown = async |group| {
        let views = taker.views(group).await.into_iter();
        views.map(|v| (v.kind, v.lamport)).collect::<Vec<_>>()
    };
    let (text, line) = (MessageKind::Text, MessageKind::Start);
    // A place that is too far away keeps nobody from writing.
    assert_eq!(shown(GROUP).await, [(line, 40), (text, 6), (line, 5), (text, 4)]);
    assert_eq!(taker.unread(GROUP).await, 0);
    assert_eq!(
        taker.rows("SELECT lamport_max FROM conversation").await,
        [[Value::from(40)]]
    );

    let second = vec![start(1, Some(3)), start(2, Some(1)), start(3, None)];
    taker.take_of(OTHER, vec![head(second)], TEXTS).await;
    let took = taker.take_of(OTHER, Vec::new(), None).await;
    assert_eq!(took.changed, [GROUP]);
    assert_eq!(shown(GROUP).await, [(text, 6), (text, 4), (line, 3)]);

    // This device founded this one, and the giver came into it later: it sees more than the giver.
    let founded = taker.group_create("mine", "me", 1_000).await.unwrap();
    taker.offer(GIVER, HistoryId([8; 16])).await;
    let line = StartLine {
        id: MessageId(founded.0[..16].try_into().unwrap()),
        lamport: Some(5),
    };
    let head = group_head_at(founded, 9, 9, "mine", &[], vec![line]);
    let op = take(GIVER, HistoryId([8; 16]), vec![head], None);
    taker.op(op).await;
    assert_eq!(shown(founded).await, []);
}

/// A line of somebody else with the id of this device's own start line has the place where that one is to
/// go. No honest device sends that, and what fails here would be asked for again without an end.
#[tokio::test]
async fn a_start_line_stays_if_its_place_is_taken() {
    let taker = Taker::offered().await;
    let head = |at| group_head("hiking", &[], vec![start(1, Some(at))]);
    taker.take(vec![head(5)], TEXTS).await;
    let mut forged = text(GROUP, peer(1), 1);
    forged.key.installation = InstallationId([0; 32]);
    (forged.kind, forged.lamport) = (3, 3);
    taker.take(vec![head(3), HistoryItem::Text(forged)], before(9)).await;
    taker.take(Vec::new(), None).await;
    assert_eq!(taker.row(GIVER).await.state, 2);
    let views = taker.views(GROUP).await.into_iter();
    let places: Vec<_> = views.map(|v| (v.kind, v.lamport)).collect();
    assert_eq!(places, [(MessageKind::Start, 5), (MessageKind::Joined, 3)]);
}

#[tokio::test]
async fn two_givers_give_each_text_once() {
    let taker = Taker::offered().await;
    taker.offer(OTHER, ID).await;
    let page = |seen| {
        let text = HistoryText {
            seen,
            late: true,
            ..taker.text(peer(1), peer(1), 5)
        };
        vec![taker.direct_head(peer(1), 9, 9), HistoryItem::Text(text)]
    };
    assert!(taker.take_of(GIVER, page(false), TEXTS).await.alerts);
    assert!(!taker.take_of(OTHER, page(false), TEXTS).await.alerts);
    taker.take_of(OTHER, page(true), None).await;
    assert_eq!(taker.count("message").await, 1);
    assert_eq!(taker.unread(taker.direct(peer(1))).await, 1);
    let rows = [taker.row(GIVER).await, taker.row(OTHER).await];
    assert_eq!(rows.map(|row| (row.state, row.got)), [(1, 1), (2, 2)]);
}

#[tokio::test]
async fn what_was_read_elsewhere_in_a_group_comes_in_read() {
    let taker = Taker::offered().await;
    let group = taker.group_create("hiking", "me", 1_000).await.unwrap();
    // Another own device said so before the texts came: up to 5, and 2 was here then.
    taker
        .rows("UPDATE group_chat SET ahead_from=2,ahead_to=5")
        .await;
    let unread = |n| HistoryText {
        seen: false,
        late: true,
        ..text(group, peer(1), n)
    };
    let texts = items([unread(2), unread(3), unread(5), unread(6)]);
    taker.take(texts, TEXTS).await;
    let seen = "SELECT lamport FROM message WHERE seen_local=1 ORDER BY 1";
    assert_eq!(taker.rows(seen).await, [[Value::from(3)], [5.into()]]);
    assert_eq!(taker.unread(group).await, 2);
    assert_eq!(taker.count("mailbox_notify").await, 2);
}

/// The giver says itself what was read. What an own device said before its first head does not count for
/// that, and what it says later does.
#[tokio::test]
async fn an_unread_text_of_the_history_stays_unread() {
    let taker = Taker::offered().await;
    let group = taker.group_create("hiking", "me", 1_000).await.unwrap();
    let said = async |from: u8, to: u8| {
        let sql = format!("UPDATE group_chat SET ahead_from={from},ahead_to={to}");
        taker.rows(&sql).await;
    };
    let head = || {
        let HistoryItem::Head(head) = group_head("hiking", &[], Vec::new()) else {
            unreachable!()
        };
        let conversation = group;
        HistoryItem::Head(HistoryHead {
            conversation,
            ..head
        })
    };
    let unread = |n| {
        HistoryItem::Text(HistoryText {
            seen: false,
            ..text(group, peer(1), n)
        })
    };
    said(1, 6).await;
    taker.take(vec![head(), unread(2)], TEXTS).await;
    assert_eq!(taker.unread(group).await, 1);
    said(6, 9).await;
    taker.take(vec![head(), unread(8), unread(3)], before(2)).await;
    assert_eq!(taker.unread(group).await, 2);
}

#[tokio::test]
async fn a_conversation_that_began_after_the_heads_comes_with_its_text() {
    let taker = Taker::offered().await;
    let text = taker.text(peer(1), peer(1), 5);
    let took = taker.take(items([text]), None).await;
    let id = taker.direct(peer(1));
    assert_eq!(took.changed, [id]);
    assert_eq!(taker.list().await[0].peer, Some(peer(1)));
    assert_eq!(taker.bodies(id).await, ["text 5"]);
}

#[tokio::test]
async fn a_new_offer_forgets_what_an_unfinished_one_said() {
    let taker = Taker::offered().await;
    let head = group_head("hiking", &[], vec![start(1, Some(5))]);
    taker.take(vec![head], TEXTS).await;
    let new = HistoryId([8; 16]);
    taker.offer(GIVER, new).await;
    assert_eq!(taker.count("history_head").await, 0);
    // The line is not moved by a giver that says nothing of it in the end.
    taker.op(take(GIVER, new, Vec::new(), None)).await;
    assert_eq!(taker.count("history_start").await, 0);
}

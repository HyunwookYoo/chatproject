#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A member's device that is off gets the group's entries through its own queue, though nobody who made
//! one is on when it comes back (M9 design 6.4, 9.3).
include!("support/group_people.rs");
use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use push_wire::BASE64URL_NOPAD;
use tower::ServiceExt;
include!("support/queue_server.rs");
use chat_core::storage_fixture::{QueueLook, QueueSaid, entry_hash};

/// `group_entry.kind`.
const FACT: u8 = 1;
const APP: u8 = 2;
const COMMIT: u8 = 3;
const WELCOME: u8 = 4;
const REFLECTED: u8 = 5;

impl GroupNet {
    /// These devices use the queue server.
    async fn use_queues(&self, cores: &[usize]) {
        for n in cores {
            let on = self.core(*n);
            configure(on, QUEUE_URL);
            on.account.set_queue_mode(QueueMode::Always).await.unwrap();
        }
    }
    /// The core starts again and goes on with the queue server.
    async fn open_queues(&mut self, n: usize) {
        self.open(n).await;
        configure(self.core(n), QUEUE_URL);
    }
    /// The queue that `n` has for the group now.
    async fn queue(&self, n: usize, group: GroupId) -> Option<QueueOwnRow> {
        let mut own = active(self.core(n)).await.into_iter();
        own.find(|queue| queue.conversation == group && queue.server_confirmed)
    }
    async fn look(&self, n: usize, group: GroupId) -> QueueLook {
        self.store(n).group_queues(group).await.unwrap()
    }
    /// The queue on the card that `n` has of `whom`.
    async fn card_queue(&self, n: usize, group: GroupId, whom: usize) -> Option<QueueId> {
        let look = self.look(n, group).await;
        let mut cards = look.cards.into_iter();
        cards.find(|card| card.device == self.id(whom))?.queue
    }
    /// Until each of them has the others' cards, those name the queues they have, and the others have its
    /// entries. What is left when a device goes off would go into its queue.
    async fn know_queues(&self, group: GroupId, cores: &[usize]) {
        self.pass_until(async || {
            for whom in cores {
                let Some(queue) = self.queue(*whom, group).await else {
                    return false;
                };
                let waiting = self.look(*whom, group).await.waiting;
                if let Some((to, hash, _)) = waiting.into_iter().next() {
                    // A change or a card stays here if the device took it by itself, or its answer was lost.
                    // That costs an item more, but not in these tests.
                    let n = cores.iter().find(|n| self.id(**n) == to).unwrap();
                    let look = self.store(*n).group_look(group).await.unwrap();
                    if look.entries.iter().any(|entry| entry.0 == hash) {
                        let store = self.store(*whom);
                        store.group_handed(group, &[hash], to).await.unwrap();
                    }
                    return false;
                }
                for n in cores {
                    if self.card_queue(*n, group, *whom).await != Some(queue.queue_id) {
                        return false;
                    }
                }
            }
            true
        })
        .await;
        self.settle_after(200).await;
    }
    /// A group of these devices, which are linked, know each other's queues and have nothing to do.
    async fn with_queues(&self, cores: &[usize]) -> (GroupId, Arc<FakeQueueServer>) {
        let server = queue_server(&self.backend);
        (self.with_server(cores).await, server)
    }
    async fn with_server(&self, cores: &[usize]) -> GroupId {
        let group = self.found(cores).await;
        self.use_queues(cores).await;
        self.link_all().await;
        self.know_queues(group, cores).await;
        group
    }
    /// The devices that are on read their queues to the end.
    async fn read_queues(&self) {
        self.advance(300_000);
        self.go_on(5).await;
    }
    /// `n` meets `whom` anew, now that it has a queue, and reads that to the end.
    async fn meet_again(&self, n: usize, whom: usize) {
        self.cut(n, whom).await;
        self.settle().await;
        self.link(n, whom).await;
        self.settle_after(100).await;
        self.read_queues().await;
    }
    async fn text(&self, n: usize, group: GroupId, id: u8, body: &str) -> MessageKey {
        let groups = self.core(n).account.groups();
        let view = groups.send_text(group, MessageId([id; 16]), body.into());
        view.await.unwrap().key
    }
    /// How many new texts it was notified of.
    fn alerts(&self, n: usize, group: GroupId) -> u32 {
        let events = self.core(n).events.0.lock().unwrap();
        let items = events.iter().filter_map(|event| match event {
            CoreEvent::Notify { items } => Some(items.clone()),
            _ => None,
        });
        let items = items.flatten().filter(|item| item.conversation == group);
        items.map(|item| item.new_messages).sum()
    }
    async fn newest_text(&self, n: usize, group: GroupId) -> EntryHash {
        let look = self.store(n).group_look(group).await.unwrap();
        look.newest_text.unwrap()
    }
    /// Until `n` shows these texts.
    async fn shows(&self, n: usize, group: GroupId, texts: &[&str]) {
        self.pass_until(async || self.texts(n, group).await == texts)
            .await;
    }
    async fn is_sent(&self, n: usize, key: MessageKey) -> bool {
        delivery(self.core(n), key).await == DeliveryState::SentDirect
    }
}

/// The groups' entries in each item that a queue holds now.
fn items(server: &FakeQueueServer, queue: &QueueOwnRow) -> Vec<Vec<Vec<u8>>> {
    items_after(server, queue, 0)
}
/// The same without this many items, which came first.
fn items_after(server: &FakeQueueServer, queue: &QueueOwnRow, first: usize) -> Vec<Vec<Vec<u8>>> {
    let held = server.stored(queue.queue_id).into_iter().skip(first);
    held.map(|ct| {
        let entry = QueueEntry::open(&ct, &queue.sender_secret).unwrap();
        let (kind, inner) = opened(&entry.frame);
        assert_eq!(kind, 19);
        match GroupFrame::decode(&inner).unwrap() {
            GroupFrame::Put { group, entries } if group == queue.conversation => entries,
            _ => panic!("not a put of the group"),
        }
    })
    .collect()
}
/// The kind of each entry in a queue, in order.
fn kinds(server: &FakeQueueServer, queue: &QueueOwnRow) -> Vec<u8> {
    let entries = items(server, queue).into_iter().flatten();
    entries.map(|entry| entry[2]).collect()
}
/// How often an entry is in a queue.
fn count(server: &FakeQueueServer, queue: &QueueOwnRow, hash: EntryHash) -> usize {
    let entries = items(server, queue).into_iter().flatten();
    entries.filter(|entry| entry_hash(entry) == hash).count()
}
/// How many items `from` has sent to a queue, taken or not.
fn sent_to(server: &FakeQueueServer, from: &Fixture, queue: &QueueOwnRow) -> usize {
    let sent = server.sends(from).into_iter().flat_map(|call| call.queues);
    sent.filter(|id| *id == queue.queue_id).count()
}

// Texts

#[tokio::test]
async fn an_offline_member_gets_the_text_from_its_queue() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let queue = net.queue(2, group).await.unwrap();
    net.stop(2).await;
    let key = net.text(0, group, 1, "9 am?").await;
    net.shows(1, group, &["9 am?"]).await;
    let hash = net.newest_text(0, group).await;
    net.pass_until(async || count(&server, &queue, hash) == 1)
        .await;
    assert!(net.is_sent(0, key).await);
    net.settle_after(500).await;
    net.stop(0).await;
    net.stop(1).await;

    net.open_queues(2).await;
    net.shows(2, group, &["9 am?"]).await;
    net.settle_after(500).await;
    assert_eq!(net.alerts(2, group), 1);
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    // It comes no second time over the sessions.
    net.open_queues(0).await;
    net.open_queues(1).await;
    net.link_all().await;
    net.settle_after(500).await;
    assert_eq!(net.texts(2, group).await, ["9 am?"]);
    assert_eq!(net.alerts(2, group), 1);
}

#[tokio::test]
async fn the_queue_taking_a_text_means_sent() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, server) = net.with_queues(&[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    server.hold_sends(true);
    let key = net.text(0, group, 1, "hi").await;
    net.pass_until(async || sent_to(&server, net.core(0), &queue) == 1)
        .await;
    assert_eq!(delivery(net.core(0), key).await, DeliveryState::Queued);
    server.hold_sends(false);
    net.pass_until(async || net.is_sent(0, key).await).await;
    assert_eq!(net.look(0, group).await.waiting.len(), 0);
}

/// The text is on its way over a session when the other device goes.
#[tokio::test]
async fn what_a_session_did_not_bring_goes_into_the_queue() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, server) = net.with_queues(&[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    let account = &net.core(0).account;
    account
        .group_test_slow(Duration::from_secs(60))
        .await
        .unwrap();
    let key = net.text(0, group, 1, "hi").await;
    for _ in 0..5 {
        net.advance(1_000);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let hash = net.newest_text(0, group).await;
    assert_eq!(count(&server, &queue, hash), 0);
    assert!(!net.is_sent(0, key).await);
    net.stop(1).await;
    net.pass_until(async || count(&server, &queue, hash) == 1)
        .await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    net.open_queues(1).await;
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    assert_eq!(net.texts(1, group).await, ["hi"]);
}

#[tokio::test]
async fn reads_are_never_queued() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let queue = net.queue(2, group).await.unwrap();
    net.stop(2).await;
    for n in [0, 1] {
        let account = &net.core(n).account;
        let mut settings = account.queue_state().await.unwrap().services;
        settings.share_read = true;
        account.set_service_settings(settings).await.unwrap();
    }
    let key = net.text(0, group, 1, "hi").await;
    net.shows(1, group, &["hi"]).await;
    let lamport = message(net.core(1), key).await.unwrap().lamport;
    let groups = net.core(1).account.groups();
    groups.mark_read(group, lamport).await.unwrap();
    net.pass_until(async || message(net.core(0), key).await.unwrap().read_by == 1)
        .await;
    net.settle_after(500).await;
    let look = net.store(1).group_look(group).await.unwrap();
    let text = net.newest_text(0, group).await;
    assert_eq!(count(&server, &queue, text), 1);
    assert_eq!(count(&server, &queue, look.newest_read.unwrap()), 0);
    assert_eq!(kinds(&server, &queue), [APP]);
}

#[tokio::test]
async fn an_entry_goes_once_per_device() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let queues = [
        net.queue(1, group).await.unwrap(),
        net.queue(2, group).await.unwrap(),
    ];
    net.stop(1).await;
    net.stop(2).await;
    let before = queues.each_ref().map(|q| sent_to(&server, net.core(0), q));
    let key = net.text(0, group, 1, "hi").await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    let hash = net.newest_text(0, group).await;
    net.go_on(5).await;
    for (queue, before) in queues.iter().zip(before) {
        assert_eq!(count(&server, queue, hash), 1);
        assert_eq!(sent_to(&server, net.core(0), queue), before + 1);
    }
    // It goes no second time after a start, nor when the server has dropped it.
    net.stop(0).await;
    server.sweep((NOW + 90_000) * 1000).await;
    for queue in &queues {
        assert_eq!(server.held(queue.queue_id), 0);
    }
    net.open_queues(0).await;
    net.pass_until(async || !server.calls_from(net.core(0)).is_empty())
        .await;
    net.go_on(30).await;
    for queue in &queues {
        assert_eq!(count(&server, queue, hash), 0);
    }
}

/// Nobody else is on, and the phone is only looked at for a moment, as it was a while ago. While it was off,
/// somebody went, and that is behind more than one answer of the server holds.
#[tokio::test]
async fn a_phone_that_is_open_for_8_s_sends_its_text() {
    let mut net = GroupNet::lasting(&[&[0], &[1], &[2], &[3]], 0, 7_200).await;
    let server = queue_server_with(&net.backend, no_limits());
    let group = net.with_server(&[0, 1, 2, 3]).await;
    let own = net.queue(1, group).await.unwrap();
    net.meet_again(1, 0).await;
    net.stop(1).await;
    for n in 0..120 {
        net.text(0, group, n, &"a".repeat(16_000)).await;
    }
    net.settle_after(500).await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(3).peer).await.unwrap();
    net.pass_until(async || kinds(&server, &own).contains(&COMMIT))
        .await;
    net.know_queues(group, &[0, 2]).await;
    let queues = [
        net.queue(0, group).await.unwrap(),
        net.queue(2, group).await.unwrap(),
    ];
    for n in [0, 2, 3] {
        net.stop(n).await;
    }

    server.hold_recv(true);
    net.open_queues(1).await;
    net.text(1, group, 1, "after").await;
    server.hold_recv(false);
    let sent = || {
        let mut queues = queues.iter();
        queues.all(|queue| kinds(&server, queue).contains(&APP))
    };
    for _ in 0..80 {
        if !sent() {
            tokio::time::sleep(Duration::from_millis(100)).await;
            net.advance(100);
        }
    }
    assert!(sent());
    // Whoever went is no reader of it.
    let look = net.store(1).group_look(group).await.unwrap();
    let text = look.newest_text.unwrap();
    let text = look.entries.iter().position(|entry| entry.0 == text);
    let mut behind = look.entries[text.unwrap()..].iter();
    assert!(behind.all(|entry| entry.1 != COMMIT));
    net.stop(1).await;
    for n in [0, 2] {
        net.open_queues(n).await;
        net.pass_until(async || {
            let texts = net.texts(n, group).await;
            texts.len() == 121 && texts.contains(&"after".into())
        })
        .await;
    }
}

/// The queues of the members when core 2 is removed.
struct Removed {
    net: GroupNet,
    group: GroupId,
    server: Arc<FakeQueueServer>,
    own: QueueOwnRow,
    /// Core 2's.
    out: QueueOwnRow,
    /// Core 0's, once core 2 is removed.
    left: Option<QueueOwnRow>,
}
impl Removed {
    /// Core 0 is on and the others are off. Core 1 has `met` core 0 since it has its queue, when its clock
    /// was off by this many seconds, or it only read that. Sessions need account records that are good by
    /// both clocks, and a device makes a new one after 23 hours.
    async fn before(met: Option<i64>) -> Self {
        let mut net = GroupNet::lasting(&[&[0], &[1], &[2]], 0, 86_400).await;
        let server = queue_server_with(&net.backend, no_limits());
        let group = net.found(&[0, 1, 2]).await;
        net.link_all().await;
        net.settle().await;
        // The queues are newer than what the members gave each other.
        net.clocks(&[0, 1, 2], 1);
        net.use_queues(&[0, 1, 2]).await;
        net.know_queues(group, &[0, 1, 2]).await;
        match met {
            Some(off) if off < 0 => {
                net.meet_again(1, 0).await;
                let ago = off.unsigned_abs() * 1_000;
                net.store(1).group_whole_ago(group, ago).await.unwrap();
            }
            Some(off) => {
                net.clocks(&[1], off + 1);
                net.meet_again(1, 0).await;
            }
            None => net.read_queues().await,
        }
        let own = net.queue(1, group).await.unwrap();
        let out = net.queue(2, group).await.unwrap();
        net.stop(1).await;
        net.stop(2).await;
        Self {
            net,
            group,
            server,
            own,
            out,
            left: None,
        }
    }
    /// Somebody puts this many items into core 1's queue that mean nothing.
    async fn junk(&self, items: u16) {
        let (server, own) = (&self.server, &self.own);
        for n in 0..items {
            let ct = [n.to_be_bytes(); 20].concat();
            let said = server.send_as(own.queue_id, &own.sender_secret, &ct);
            assert_eq!(said.await, ItemResult::Ok);
        }
    }
    /// Core 0 removes core 2, and puts what says so into core 1's queue if there is room.
    async fn remove(&mut self) {
        let groups = self.net.core(0).account.groups();
        let person = self.net.id(2).peer;
        groups.remove(self.group, person).await.unwrap();
        let (net, group) = (&self.net, self.group);
        net.pass_until(async || {
            net.leaves(0, group).await.len() == 2 && net.look(0, group).await.waiting.is_empty()
        })
        .await;
        net.settle_after(500).await;
        self.left = net.queue(0, group).await;
        self.net.stop(0).await;
    }
    /// Core 1 starts with its clock off by this many seconds. The server has dropped everything.
    async fn open_at(&mut self, off: u64) {
        self.server.sweep(WALL + 2 * DAY).await;
        assert_eq!(self.server.held(self.own.queue_id), 0);
        self.net.start_at(1, NOW + off).await;
        configure(self.net.core(1), QUEUE_URL);
    }
    /// Core 1, which is on, writes and meets core 0 only after 5 s.
    async fn text_waits(&mut self) {
        let (net, group) = (&mut self.net, self.group);
        net.text(1, group, 1, "after").await;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            net.advance(100);
        }
        assert!(!self.server.fetches(net.core(1)).is_empty());
        assert!(!kinds(&self.server, &self.out).contains(&APP));
        net.open_queues(0).await;
        net.link(0, 1).await;
        net.settle().await;
        net.shows(0, group, &["after"]).await;
        net.settle_after(500).await;
        assert!(!kinds(&self.server, &self.out).contains(&APP));
    }
    /// Core 1, which is on, writes, and that goes into the queue of core 0, which is off, before 8 s have
    /// passed.
    async fn text_goes(&self) {
        let (net, group) = (&self.net, self.group);
        let left = self.left.as_ref().unwrap();
        let sent = || kinds(&self.server, left).contains(&APP);
        net.text(1, group, 9, "alone").await;
        for _ in 0..80 {
            if !sent() {
                tokio::time::sleep(Duration::from_millis(50)).await;
                net.advance(100);
            }
        }
        assert!(sent());
        assert!(!kinds(&self.server, &self.out).contains(&APP));
    }
    /// Core 1, whose `ACK`s are held, ends when all that it took is gone from the server, and before it can
    /// ask again.
    async fn ends_after_ack(&mut self) {
        let (net, server) = (&mut self.net, &self.server);
        net.pass_until(async || !server.sent(net.core(1), CommandName::Ack).is_empty())
            .await;
        server.hold_recv(true);
        server.hold_acks(false);
        net.pass_until(async || {
            let asked = server.fetches(net.core(1)).len();
            asked == 2 && server.held(self.own.queue_id) == 0
        })
        .await;
        net.stop(1).await;
        server.hold_recv(false);
    }
    /// Core 1, which is on alone, writes. Whether it has sealed that after 5 s, so before it is clear that
    /// nobody is there.
    async fn seals(&self) -> bool {
        self.net.text(1, self.group, 1, "after").await;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.net.advance(100);
        }
        let look = self.net.store(1).group_look(self.group).await.unwrap();
        look.newest_text.is_some()
    }
    /// Core 1 has read its queue to the end, and nothing is missing from that up to this many seconds after
    /// `NOW`, or that is not known.
    async fn has_read(&self, whole_at: Option<u64>) {
        let (net, server) = (&self.net, &self.server);
        let whole_at = whole_at.map(|at| (NOW + at) * 1_000);
        net.until(async || {
            let asked = server.fetches(net.core(1)).len();
            let taken = server.sent(net.core(1), CommandName::Ack).len();
            let look = net.look(1, self.group).await;
            asked > taken && look.whole_at == whole_at
        })
        .await;
        net.settle_after(100).await;
    }
}

/// It met a member once. The second start finds that somebody is out, also if the first one ended before it
/// could know that it had read everything.
#[tokio::test]
async fn a_phone_that_is_opened_twice_a_day_sends_its_text() {
    for to_the_end in [true, false] {
        let mut all = Removed::before(Some(0)).await;
        all.junk(2).await;
        all.server.hold_acks(!to_the_end);
        all.net.start_at(1, NOW + 10 * 3_600).await;
        configure(all.net.core(1), QUEUE_URL);
        if to_the_end {
            all.has_read(Some(10 * 3_600)).await;
            all.net.stop(1).await;
        } else {
            all.ends_after_ack().await;
        }
        all.remove().await;
        all.net.start_at(1, NOW + 20 * 3_600).await;
        configure(all.net.core(1), QUEUE_URL);
        all.text_goes().await;
    }
}

/// After three days the queue has nothing of who is out. To read it once more brings nothing back, only a
/// member does.
#[tokio::test]
async fn a_quick_second_start_says_no_more_than_the_first() {
    let mut all = Removed::before(Some(-2 * 3_600)).await;
    all.remove().await;
    all.open_at(22 * 3_600).await;
    all.has_read(None).await;
    all.net.stop(1).await;
    all.net.start_at(1, NOW + 22 * 3_600).await;
    configure(all.net.core(1), QUEUE_URL);
    all.has_read(None).await;
    all.text_waits().await;
}

/// Nothing is missing any more once core 0 gave everything, and that is good for the next start.
#[tokio::test]
async fn a_member_makes_the_queue_whole_again() {
    let mut all = Removed::before(Some(-2 * 3_600)).await;
    all.open_at(22 * 3_600).await;
    all.has_read(None).await;
    // It does not wait for the next time to look.
    all.net.link(0, 1).await;
    all.has_read(Some(22 * 3_600)).await;
    all.net.stop(1).await;
    all.remove().await;
    all.net.start_at(1, NOW + 22 * 3_600 + 1_000).await;
    configure(all.net.core(1), QUEUE_URL);
    all.text_goes().await;
}

/// Core 0 gave everything, and then the queue had no room for what says that somebody is out.
#[tokio::test]
async fn a_queue_that_is_full_after_a_member_was_met_says_nothing() {
    let mut all = Removed::before(Some(0)).await;
    all.junk(256).await;
    all.server.hold_recv(true);
    all.net.open_queues(1).await;
    all.net.link(0, 1).await;
    all.net.settle().await;
    all.net.cut(0, 1).await;
    all.remove().await;
    all.server.hold_recv(false);
    all.has_read(None).await;
    let (net, server) = (&all.net, &all.server);
    let reads = server.fetches(net.core(1)).len();
    net.core(1).account.push_messages_deleted().await.unwrap();
    net.until(async || server.fetches(net.core(1)).len() > reads)
        .await;
    all.has_read(None).await;
    all.text_waits().await;
}

/// The server drops what is older than a day, so the queue is empty although somebody went.
#[tokio::test]
async fn a_phone_that_was_off_for_a_day_waits_for_a_member() {
    let mut all = Removed::before(Some(-2 * 3_600)).await;
    all.remove().await;
    all.open_at(22 * 3_600).await;
    // It reads the queue twice, and the second time says no more than the first.
    let (net, server) = (&all.net, &all.server);
    let reads = async |n| {
        net.until(async || server.fetches(net.core(1)).len() == n)
            .await;
        net.settle_after(100).await;
    };
    reads(1).await;
    net.core(1).account.push_messages_deleted().await.unwrap();
    reads(2).await;
    all.text_waits().await;
}

/// Whoever expects to be removed fills the queue before.
#[tokio::test]
async fn a_queue_that_was_full_says_nothing_of_who_is_out() {
    for twice in [false, true] {
        let mut all = Removed::before(Some(0)).await;
        all.junk(256).await;
        all.remove().await;
        assert_eq!(all.server.held(all.own.queue_id), 256);
        all.server.hold_acks(twice);
        all.net.open_queues(1).await;
        if twice {
            all.ends_after_ack().await;
            all.net.open_queues(1).await;
        }
        all.text_waits().await;
    }
}

/// Core 1 is on alone and has read its queue. Then more comes than one answer holds, and that somebody is
/// out is in the next one.
#[tokio::test]
async fn a_text_waits_while_there_is_more_in_the_queue() {
    let mut all = Removed::before(Some(0)).await;
    all.net.open_queues(1).await;
    all.net.go_on(5).await;
    all.junk(1).await;
    all.remove().await;
    let (net, server) = (&all.net, &all.server);
    server.put_aside(&all.own, server.held(all.own.queue_id) - 1);
    let acks = server.sent(net.core(1), CommandName::Ack).len();
    server.hold_acks(true);
    net.core(1).account.push_messages_deleted().await.unwrap();
    net.pass_until(async || server.sent(net.core(1), CommandName::Ack).len() > acks)
        .await;
    server.back(&all.own);
    let sealed = async || {
        let look = net.store(1).group_look(all.group).await.unwrap();
        look.newest_text.is_some()
    };
    net.text(1, all.group, 1, "after").await;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        net.advance(100);
    }
    assert!(!sealed().await);
    server.hold_acks(false);
    net.until(sealed).await;
    net.settle_after(500).await;
    assert!(!kinds(server, &all.out).contains(&APP));
}

/// Core 1 met a member only before it had the queue, and has read that to the end since.
#[tokio::test]
async fn a_new_queue_says_nothing_of_who_is_out() {
    let mut all = Removed::before(None).await;
    all.remove().await;
    let of = "DELETE FROM entry WHERE queue_id=?1";
    all.server.sql(of, &all.own);
    all.net.open_queues(1).await;
    all.text_waits().await;
}

#[tokio::test]
async fn a_queue_that_is_gone_says_nothing_of_who_is_out() {
    let mut all = Removed::before(Some(0)).await;
    all.remove().await;
    let own = &all.own;
    let said = all.server.delete_as(own.queue_id, &own.recipient_secret);
    assert_eq!(said.await, ItemResult::Ok);
    all.net.open_queues(1).await;
    all.text_waits().await;
}

/// The app stays on while the server is down. What comes into the queue meanwhile may be gone before the app
/// can read it.
#[tokio::test]
async fn an_app_that_stays_on_trusts_what_it_read_for_less_than_a_day() {
    let hours = |n: u32| n * 3_600;
    for (passed, clock, seals) in [
        (20, 20, true),
        (24, 0, false),
        // The scheduler's time may stand still while the device sleeps.
        (0, 24, false),
    ] {
        let mut all = Removed::before(Some(0)).await;
        all.net.start_at(1, NOW + 100).await;
        configure(all.net.core(1), QUEUE_URL);
        all.has_read(Some(100)).await;
        all.server.refuse(503);
        all.net.clocks(&[1], 100 + i64::from(hours(clock)));
        all.net.advance(u64::from(hours(passed)) * 1_000);
        assert_eq!(all.seals().await, seals, "{passed} {clock}");
    }
}

/// The server's answer took hours. It says what was in the queue when it was asked.
#[tokio::test]
async fn a_late_answer_is_as_old_as_its_question() {
    let mut all = Removed::before(Some(0)).await;
    all.net.start_at(1, NOW + 100).await;
    configure(all.net.core(1), QUEUE_URL);
    all.has_read(Some(100)).await;
    let (net, server) = (&all.net, &all.server);
    let account = &net.core(1).account;
    let reads = server.fetches(net.core(1)).len();
    server.hold_answers(true);
    account.push_messages_deleted().await.unwrap();
    net.until(async || server.fetches(net.core(1)).len() > reads)
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // The device slept meanwhile, so only the wall clock went on.
    net.clocks(&[1], 12 * 3_600);
    server.hold_answers(false);
    net.settle_after(100).await;
    server.refuse(503);
    net.clocks(&[1], 24 * 3_600 - 600);
    assert!(!all.seals().await);
}

/// Nobody puts anything into a queue that is off, so it says nothing more, also if the server's last answer
/// comes later. The same if this device has no server any more.
#[tokio::test]
async fn a_queue_that_is_turned_off_says_nothing_of_who_is_out() {
    for (late, mode) in [(false, true), (true, true), (false, false)] {
        let mut all = Removed::before(Some(0)).await;
        all.net.start_at(1, NOW + 100).await;
        configure(all.net.core(1), QUEUE_URL);
        all.has_read(Some(100)).await;
        let (net, server) = (&all.net, &all.server);
        let account = &net.core(1).account;
        if late {
            let reads = server.fetches(net.core(1)).len();
            server.hold_recv(true);
            account.push_messages_deleted().await.unwrap();
            net.until(async || server.fetches(net.core(1)).len() > reads)
                .await;
        }
        if mode {
            account.set_queue_mode(QueueMode::Never).await.unwrap();
            net.until(async || active(net.core(1)).await.is_empty())
                .await;
        } else {
            net.core(1).slot.queue_configure(None).unwrap();
        }
        server.hold_recv(false);
        net.settle_after(100).await;
        assert!(!all.seals().await, "{late} {mode}");
    }
}

/// The members do not know the new queue yet when they hear that somebody else is out.
#[tokio::test]
async fn a_queue_that_was_changed_says_nothing_of_who_is_out() {
    let mut all = Removed::before(Some(0)).await;
    all.net.start_at(1, NOW + 100).await;
    configure(all.net.core(1), QUEUE_URL);
    all.has_read(Some(100)).await;
    let (net, group) = (&all.net, all.group);
    net.link(0, 1).await;
    net.settle().await;
    let reads = all.server.fetches(net.core(1)).len();
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    net.pass_until(async || {
        let queue = net.queue(1, group).await;
        queue.is_some_and(|queue| queue.queue_id != all.own.queue_id)
    })
    .await;
    net.cut(0, 1).await;
    assert!(!all.seals().await);
    assert_eq!(all.server.fetches(net.core(1)).len(), reads);
}

/// The queue was read a day ago. The clock was set back since, or was far ahead then.
#[tokio::test]
async fn a_wrong_clock_does_not_make_a_day_shorter() {
    for (then, now) in [(7_200, 3_600), (22 * 3_600, 7_200)] {
        let mut all = Removed::before(Some(then)).await;
        all.remove().await;
        all.open_at(now).await;
        all.text_waits().await;
    }
}

// Coming in

#[tokio::test]
async fn a_newcomer_can_queue_for_an_offline_member() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let server = queue_server(&net.backend);
    net.use_queues(&[0, 1, 2]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.know_queues(group, &[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;

    let groups = net.core(0).account.groups();
    let invite = vec![net.id(2).peer];
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    net.pass_until(async || net.card_queue(2, group, 1).await == Some(queue.queue_id))
        .await;
    net.settle_after(500).await;
    net.stop(0).await;
    let key = net.text(2, group, 1, "hello").await;
    net.pass_until(async || net.is_sent(2, key).await).await;
    net.stop(2).await;

    // Who that is and the Commit that let it in are in the queue too, but not what is only for it.
    let kinds = kinds(&server, &queue);
    assert!([FACT, COMMIT, APP].iter().all(|kind| kinds.contains(kind)));
    assert!(!kinds.contains(&WELCOME) && !kinds.contains(&REFLECTED));
    net.open_queues(1).await;
    net.shows(1, group, &["hello"]).await;
    assert_eq!(net.members(1, group).await.len(), 3);
}

/// Three people. The guest is off when it is let in, and the member whose changes it needs is off too.
/// Then the one who let it in goes. What is left is in the guest's queue.
/// `smaller`: the member is out by then.
async fn let_in_while_off(smaller: bool) -> (GroupNet, GroupId, Arc<FakeQueueServer>, QueueOwnRow) {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let server = queue_server(&net.backend);
    net.use_queues(&[0, 1, 2]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.know_queues(group, &[0, 1]).await;
    net.stop(1).await;
    let key = net.text(0, group, 1, "from before").await;
    net.pass_until(async || net.is_sent(0, key).await).await;

    net.never_commit(0, true).await;
    // The guest takes part in no group while it is on, so it hears nothing over a session.
    let guest = &net.core(2).account;
    guest.group_test_m8_peer(true).await.unwrap();
    let groups = net.core(0).account.groups();
    let invite = vec![net.id(2).peer];
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || {
        net.asks(0, group, 2).await.is_some() && net.queue(2, group).await.is_some()
    })
    .await;
    assert!(!net.is_in(2, group).await);
    let queue = net.queue(2, group).await.unwrap();
    net.stop(2).await;
    if smaller {
        groups.remove(group, net.id(1).peer).await.unwrap();
    }
    let before = server.sends(net.core(0)).len();
    net.never_commit(0, false).await;
    net.pass_until(async || kinds(&server, &queue).contains(&REFLECTED))
        .await;
    net.settle_after(500).await;
    if !smaller {
        // What the others said goes in one item, and nothing from before is there.
        let held = items(&server, &queue);
        let held: Vec<_> = held.iter().map(|entries| entries.len()).collect();
        assert!(held[0] > 1 && held[1..] == [1, 1, 1], "{held:?}");
        let kinds = kinds(&server, &queue);
        let (facts, rest) = kinds.split_at(held[0]);
        assert!(facts.iter().all(|kind| *kind == FACT));
        assert_eq!(rest, [COMMIT, WELCOME, REFLECTED]);
        assert!(server.sends(net.core(0)).len() - before <= 2);
    }
    let key = net.text(0, group, 2, "welcome").await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    net.settle_after(500).await;
    net.stop(0).await;
    (net, group, server, queue)
}

#[tokio::test]
async fn the_offline_joiner_finds_its_welcome_in_the_queue() {
    let (mut net, group, server, queue) = let_in_while_off(false).await;
    // In any order: what the others said is behind what needs it.
    let disk = rusqlite::Connection::open(&server.db).unwrap();
    let ends = "SELECT min(seq),max(seq) FROM entry WHERE queue_id=?1";
    let id = [&queue.queue_id[..]];
    let ends = disk.query_row(ends, id, |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)));
    let (first, last) = ends.unwrap();
    let back = "UPDATE entry SET seq=?3 WHERE queue_id=?1 AND seq=?2";
    disk.execute(back, rusqlite::params![id[0], first, last + 1])
        .unwrap();
    net.open_queues(2).await;
    net.all_in(group, &[2]).await;
    net.shows(2, group, &["welcome"]).await;
    assert_eq!(net.members(2, group).await.len(), 3);
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
}

/// One of the items is lost: what the others said, the Commit, the Welcome or what the state reflects.
#[tokio::test]
async fn a_joiner_gets_what_its_queue_lacks_over_a_session() {
    for lost in 0..4 {
        let (mut net, group, server, queue) = let_in_while_off(false).await;
        let disk = rusqlite::Connection::open(&server.db).unwrap();
        let seqs = "SELECT seq FROM entry WHERE queue_id=?1 ORDER BY seq LIMIT 1 OFFSET ?2";
        let sql = format!("DELETE FROM entry WHERE queue_id=?1 AND seq=({seqs})");
        let gone = disk.execute(&sql, rusqlite::params![&queue.queue_id[..], lost]);
        assert_eq!(gone.unwrap(), 1);
        net.open_queues(2).await;
        net.pass_until(async || !server.fetches(net.core(2)).is_empty())
            .await;
        net.go_on(5).await;
        assert!(!net.is_in(2, group).await, "{lost}");
        net.open_queues(0).await;
        net.link(0, 2).await;
        net.all_in(group, &[2]).await;
        net.shows(2, group, &["welcome"]).await;
    }
}

/// 1 is off, and so is 2, who just came in and has no leaf yet. The queue of 1 takes the text, and that does
/// not make it sent. Once 2 has a leaf the text goes into both queues, once each.
#[tokio::test]
async fn a_text_for_whoever_just_came_in_goes_into_each_queue_once_more() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let server = queue_server(&net.backend);
    net.use_queues(&[0, 1, 2]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.know_queues(group, &[0, 1]).await;
    let member = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    net.never_commit(0, true).await;
    // The guest takes part in no group while it is on, so it hears nothing over a session.
    let guest = &net.core(2).account;
    guest.group_test_m8_peer(true).await.unwrap();
    let groups = net.core(0).account.groups();
    let invite = vec![net.id(2).peer];
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || {
        net.asks(0, group, 2).await.is_some() && net.queue(2, group).await.is_some()
    })
    .await;
    let newcomer = net.queue(2, group).await.unwrap();
    net.stop(2).await;

    let texts = |queue: &QueueOwnRow| {
        let kinds = kinds(&server, queue).into_iter();
        kinds.filter(|kind| *kind == APP).count()
    };
    let key = net.text(0, group, 1, "welcome").await;
    net.pass_until(async || texts(&member) == 1).await;
    net.go_on(60).await;
    assert!(!net.is_sent(0, key).await);
    assert_eq!((texts(&member), texts(&newcomer)), (1, 0));
    net.never_commit(0, false).await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    net.go_on(60).await;
    assert_eq!((texts(&member), texts(&newcomer)), (2, 1));
    net.stop(0).await;
    for n in [1, 2] {
        net.open_queues(n).await;
        net.shows(n, group, &["welcome"]).await;
        net.settle_after(500).await;
        assert_eq!(net.alerts(n, group), 1, "{n}");
    }
}

// Who sends nothing

#[tokio::test]
async fn no_queue_means_no_request() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let server = queue_server(&net.backend);
    net.use_queues(&[0, 1, 3]).await;
    configure(net.core(2), QUEUE_URL);
    let account = &net.core(2).account;
    account.set_queue_mode(QueueMode::Never).await.unwrap();
    net.meet(2, 0).await;
    net.meet(2, 1).await;
    net.meet(2, 3).await;
    let group = net.create(2, &[0, 1]).await;
    for n in [0, 1] {
        let key = net.invite_at(n, 2).await;
        net.accept(n, key).await;
    }
    net.all_in(group, &[0, 1]).await;
    net.link(0, 1).await;
    net.know_queues(group, &[0, 1]).await;
    net.pass_until(async || net.card_queue(2, group, 1).await.is_some())
        .await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;

    // It writes, lets somebody in and puts somebody out, all with a member that is off.
    net.text(2, group, 1, "hi").await;
    net.shows(0, group, &["hi"]).await;
    let groups = net.core(2).account.groups();
    let invite = vec![net.id(3).peer];
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(3, 2).await;
    net.accept(3, key).await;
    net.all_in(group, &[3]).await;
    let groups = net.core(2).account.groups();
    groups.remove(group, net.id(0).peer).await.unwrap();
    net.pass_until(async || net.leaves(3, group).await.len() == 3)
        .await;
    net.go_on(10).await;
    assert!(server.calls_from(net.core(2)).is_empty());
    assert_eq!(net.look(2, group).await.waiting.len(), 0);
    let text = net.newest_text(2, group).await;
    assert_eq!(count(&server, &queue, text), 0);
    // The one who is off gets it all over a session.
    net.open_queues(1).await;
    net.link(2, 1).await;
    net.shows(1, group, &["hi"]).await;
    net.pass_until(async || net.leaves(1, group).await.len() == 3)
        .await;
}

/// What waited for the server when the person turned the queue off never goes.
#[tokio::test]
async fn turning_the_queue_off_stops_what_waits() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, server) = net.with_queues(&[0, 1]).await;
    net.stop(1).await;
    server.refuse(503);
    net.text(0, group, 1, "hi").await;
    net.pass_until(async || !server.sends(net.core(0)).is_empty())
        .await;
    assert_eq!(net.look(0, group).await.waiting.len(), 1);
    let account = &net.core(0).account;
    account.set_queue_mode(QueueMode::Never).await.unwrap();
    let before = server.sends(net.core(0)).len();
    server.refuse(0);
    net.pass_until(async || net.look(0, group).await.waiting.is_empty())
        .await;
    net.go_on(60).await;
    assert_eq!(server.sends(net.core(0)).len(), before);
    // Its card says so.
    let own = net.look(0, group).await.cards.into_iter();
    let own = own.filter(|card| card.device == net.id(0));
    assert_eq!(own.map(|card| card.queue).collect::<Vec<_>>(), [None]);
}

// Limits

/// What groups may put into queues is used up, and a 1:1 text to the same device still goes.
#[tokio::test]
async fn a_group_leaves_half_the_budget() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let server = queue_server(&net.backend);
    net.use_queues(&[0, 1]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    let group = net.with_server(&[0, 1]).await;
    let ready = async |n: usize| {
        let own = active(net.core(n)).await.into_iter();
        let confirmed = own.filter(|queue| queue.server_confirmed).count();
        let keeps = tables(net.core(n)).await.peers.into_iter();
        confirmed == 2 && keeps.filter(|row| row.queue.is_some()).count() == 1
    };
    net.pass_until(async || ready(0).await && ready(1).await)
        .await;
    let queue = net.queue(1, group).await.unwrap();
    let own = active(net.core(1)).await.into_iter();
    let mut own = own.filter(|queue| queue.conversation == direct);
    let one_to_one = own.next_back().unwrap();
    net.stop(1).await;

    let now = NOW * 1000 + net.passed.get();
    net.store(0).group_set_budget(100, now).await.unwrap();
    // More than what comes back in the seconds until it is sealed.
    net.text(0, group, 1, &"a".repeat(12_000)).await;
    let one_to_one_goes = async |net: &GroupNet, n: u8| {
        let before = sent_to(&server, net.core(0), &one_to_one);
        let messages = net.core(0).account.messages();
        let id = MessageId([n; 16]);
        let sent = messages.send_text(net.id(1).peer, id, "one to one".into());
        sent.await.unwrap();
        net.pass_until(async || sent_to(&server, net.core(0), &one_to_one) > before)
            .await;
    };
    one_to_one_goes(&net, 9).await;
    net.pass_until(async || server.held(one_to_one.queue_id) == 1)
        .await;
    net.go_on(15).await;
    assert_eq!(server.held(queue.queue_id), 0);
    assert_eq!(net.look(0, group).await.waiting.len(), 0);

    // A start fills nothing up.
    let left = net.look(0, group).await.budget;
    assert!(left < 1_000_000, "{left}");
    net.stop(0).await;
    net.open_queues(0).await;
    net.go_on(5).await;
    let left = net.look(0, group).await.budget;
    assert!(left < 1_000_000, "{left}");
    // An hour gives as much as the server gives, or half of it.
    net.advance(3_600_000);
    let key = net.text(0, group, 2, "later").await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    let hash = net.newest_text(0, group).await;
    assert_eq!(count(&server, &queue, hash), 1);
    let left = net.look(0, group).await.budget;
    assert!((2_000_000..3_000_000).contains(&left), "{left}");
    // While the server takes its time with an item of the group, a 1:1 text goes all the same.
    server.hold_sends(true);
    let before = sent_to(&server, net.core(0), &queue);
    net.text(0, group, 3, "last").await;
    net.pass_until(async || sent_to(&server, net.core(0), &queue) > before)
        .await;
    one_to_one_goes(&net, 8).await;
    server.hold_sends(false);
}

/// The first 100 of them find no room in the budget. The others have their look too.
#[tokio::test]
async fn nothing_waits_behind_what_is_over_the_budget() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, server) = net.with_queues(&[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    server.hold_sends(true);
    net.text(0, group, 0, "first").await;
    net.pass_until(async || sent_to(&server, net.core(0), &queue) == 1)
        .await;
    for n in 1..=120 {
        net.text(0, group, n, &"a".repeat(12_000)).await;
    }
    net.pass_until(async || net.look(0, group).await.waiting.len() == 121)
        .await;
    let now = NOW * 1000 + net.passed.get();
    net.store(0).group_set_budget(0, now).await.unwrap();
    server.hold_sends(false);
    net.go_on(5).await;
    assert_eq!(net.look(0, group).await.waiting.len(), 0);
}

/// The server counts what it got, whether or not this device hears of it.
#[tokio::test]
async fn only_bytes_that_never_went_out_come_back() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, server) = net.with_queues(&[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    let mut left = Vec::new();
    for (id, error) in [(1, QueueError::Network), (2, QueueError::Broken)] {
        *server.fail_sends.lock().unwrap() = Some(error);
        let now = NOW * 1000 + net.passed.get();
        net.store(0).group_set_budget(1_000_000, now).await.unwrap();
        let before = sent_to(&server, net.core(0), &queue);
        net.text(0, group, id, &"a".repeat(12_000)).await;
        net.pass_until(async || sent_to(&server, net.core(0), &queue) > before)
            .await;
        net.settle_after(500).await;
        left.push(net.look(0, group).await.budget);
    }
    assert!(left[0] >= 1_000_000 && left[1] < 1_000_000, "{left:?}");
    // The same bytes go again, and are there once.
    *server.fail_sends.lock().unwrap() = None;
    net.pass_until(async || {
        net.look(0, group).await.waiting.is_empty() && kinds(&server, &queue) == [APP, APP]
    })
    .await;
}

/// A queue that is full, and one that takes no more for now, stop nothing: the text goes by a session.
#[tokio::test]
async fn a_full_or_limited_queue_is_no_failure() {
    let mut net = GroupNet::lasting(&[&[0], &[1], &[2]], 0, 7_200).await;
    let limits = queue_server::Limits {
        send_per_minute: 300,
        send_burst: 300,
        ..Default::default()
    };
    let server = queue_server_with(&net.backend, limits);
    let group = net.with_server(&[0, 1, 2]).await;
    let (full, other) = (
        net.queue(1, group).await.unwrap(),
        net.queue(2, group).await.unwrap(),
    );
    // A card made before the devices were linked may still be there.
    net.pass_until(async || server.held(full.queue_id) == 0)
        .await;
    net.stop(1).await;
    for n in 0..=256u16 {
        let ct = [n.to_be_bytes(); 20].concat();
        let said = server
            .send_as(full.queue_id, &full.sender_secret, &ct)
            .await;
        let room = if n < 256 {
            ItemResult::Ok
        } else {
            ItemResult::Full
        };
        assert_eq!(said, room);
    }
    let before = sent_to(&server, net.core(0), &full);
    let key = net.text(0, group, 1, "one").await;
    net.shows(2, group, &["one"]).await;
    net.settle_after(500).await;
    assert!(net.is_sent(0, key).await);
    assert_eq!(sent_to(&server, net.core(0), &full), before + 1);
    assert_eq!(net.look(0, group).await.waiting.len(), 0);

    // The server lets nobody write into a queue for a while. This device tries again, and not for ever.
    net.stop(2).await;
    let one_more = async || {
        let said = server.send_as(other.queue_id, &other.sender_secret, &[7; 40]);
        said.await == ItemResult::Ok
    };
    while one_more().await {}
    let left = net.look(0, group).await.budget;
    let before = sent_to(&server, net.core(0), &other);
    let key = net.text(0, group, 2, "two").await;
    net.go_on(15).await;
    assert_eq!(delivery(net.core(0), key).await, DeliveryState::Queued);
    let tries = sent_to(&server, net.core(0), &other) - before;
    assert!((2..=5).contains(&tries), "{tries}");
    assert!(net.look(0, group).await.budget >= left);
    net.go_on(600).await;
    assert_eq!(sent_to(&server, net.core(0), &other), before + 8);
    assert_eq!(net.look(0, group).await.waiting.len(), 0);
    assert_eq!(delivery(net.core(0), key).await, DeliveryState::Queued);
    net.open_queues(2).await;
    net.link(0, 2).await;
    net.shows(2, group, &["one", "two"]).await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    net.open_queues(1).await;
    net.link(0, 1).await;
    net.shows(1, group, &["one", "two"]).await;
}

/// No queue took the text, and nobody pushes it: core 1 asks for it once it is linked. That the writer gave it
/// is enough.
#[tokio::test]
async fn a_text_that_a_device_took_by_itself_is_sent() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, server) = net.with_queues(&[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.cut(0, 1).await;
    net.settle().await;
    let one_more = async || {
        let said = server.send_as(queue.queue_id, &queue.sender_secret, &[7; 40]);
        said.await == ItemResult::Ok
    };
    while one_more().await {}
    let key = net.text(0, group, 1, "hi").await;
    net.go_on(12).await;
    let sealed = net.newest_text(0, group).await;
    assert_eq!(
        net.look(0, group).await.waiting,
        [(net.id(1), sealed, false)]
    );
    assert!(!net.is_sent(0, key).await);

    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["hi"]);
    assert!(net.is_sent(0, key).await);
    assert!(net.look(0, group).await.waiting.is_empty());
}

/// A member writes into core 1's queue all the time, so that the server takes nothing else for it, and then
/// stops.
#[tokio::test]
async fn a_queue_at_its_limit_gets_the_removal_later_and_holds_up_nothing() {
    let mut net = GroupNet::lasting(&[&[0], &[1], &[2], &[3]], 0, 7_200).await;
    let server = queue_server(&net.backend);
    let (group, _, one_to_one) = beside_one_to_one(&net, &[0, 1, 2, 3]).await;
    let limited = net.queue(1, group).await.unwrap();
    let other = net.queue(2, group).await.unwrap();
    for n in [1, 2, 3] {
        net.stop(n).await;
    }
    let one_more = async || {
        let said = server.send_as(limited.queue_id, &limited.sender_secret, &[7; 40]);
        said.await == ItemResult::Ok
    };
    while one_more().await {}
    let junk = server.held(limited.queue_id);

    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(3).peer).await.unwrap();
    net.pass_until(async || kinds(&server, &other).contains(&COMMIT))
        .await;
    let before = sent_to(&server, net.core(0), &limited);
    for _ in 0..80 {
        net.turn(10_000).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let tries = sent_to(&server, net.core(0), &limited) - before;
    assert!((1..=60).contains(&tries), "{tries}");
    let waits = async || {
        let waiting = net.look(0, group).await.waiting;
        waiting.iter().any(|row| row.0 == net.id(1))
    };
    assert!(waits().await && server.held(limited.queue_id) == junk);
    net.text(0, group, 1, "to the others").await;
    net.write_to_queue(&server, &one_to_one, &[(2, "to one")])
        .await;
    net.pass_until(async || kinds(&server, &other).contains(&APP))
        .await;
    assert!(waits().await && server.held(limited.queue_id) == junk);

    net.clocks(&[0], 120);
    net.pass_until(async || !waits().await).await;
    // The removal and its Commit, together or one after the other. The text may have given up by now.
    let after = items_after(&server, &limited, junk).into_iter().flatten();
    let mut after: Vec<_> = after.map(|entry| entry[2]).collect();
    after.sort();
    assert!(
        after == [FACT, COMMIT] || after == [FACT, APP, COMMIT],
        "{after:?}"
    );
}

// This device's own queue and card

#[tokio::test]
async fn a_smaller_group_changes_queue_and_card_at_once() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let mut before = Vec::new();
    for n in [0, 1, 2] {
        before.push(net.queue(n, group).await.unwrap().queue_id);
    }
    let groups = net.core(2).account.groups();
    groups.leave(group).await.unwrap();
    net.pass_until(async || {
        let gone = server.queues().into_iter();
        !gone.into_iter().any(|queue| before.contains(&queue))
    })
    .await;
    net.know_queues(group, &[0, 1]).await;
    for n in [0, 1] {
        let new = net.queue(n, group).await.unwrap();
        assert!(!before.contains(&new.queue_id));
        assert_eq!(tables(net.core(n)).await.own.len(), 1);
    }
    // One card more each, and the one who is out has no part in it.
    assert_eq!(net.look(0, group).await.cards.len(), 2);
    assert_eq!(server.queues().len(), 2);
}

/// The app ends after the device gave up its queue and before the server heard of it.
#[tokio::test]
async fn an_old_queue_goes_at_the_server_after_a_start_too() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let old = net.queue(1, group).await.unwrap().queue_id;
    // It has read the queue.
    net.advance(300_000);
    net.go_on(5).await;
    server.refuse(500);
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    net.pass_until(async || {
        let own = active(net.core(1)).await.into_iter();
        !own.into_iter().any(|queue| queue.queue_id == old)
    })
    .await;
    net.stop(1).await;
    assert!(server.queues().contains(&old));
    server.refuse(0);
    net.open_queues(1).await;
    net.pass_until(async || !server.queues().contains(&old))
        .await;
}

/// The first thing that a device finds in its queue is that somebody is out, so that queue has to go. There
/// is more in it than one answer of the server holds.
#[tokio::test]
async fn the_old_queue_is_read_to_its_end_first() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let limits = queue_server::Limits {
        send_burst: 300,
        ..Default::default()
    };
    let server = queue_server_with(&net.backend, limits);
    let group = net.with_server(&[0, 1, 2]).await;
    let queue = net.queue(2, group).await.unwrap();
    net.stop(2).await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(1).peer).await.unwrap();
    net.pass_until(async || net.leaves(0, group).await.len() == 2)
        .await;
    net.stop(1).await;
    let texts: Vec<_> = (0..70)
        .map(|n| format!("{n:02}{}", "a".repeat(15_000)))
        .collect();
    for (n, text) in texts.iter().enumerate() {
        net.text(0, group, n as u8, text).await;
    }
    net.pass_until(async || server.held(queue.queue_id) > 70)
        .await;
    net.settle_after(500).await;
    net.stop(0).await;
    net.open_queues(2).await;
    net.pass_until(async || !server.queues().contains(&queue.queue_id))
        .await;
    net.go_on(5).await;
    assert_eq!(net.texts(2, group).await, texts);
}

/// A guest's request names its queue to everyone in the group, and one of them is out before the guest is
/// in. The guest was off meanwhile.
#[tokio::test]
async fn a_joiner_leaves_the_queue_that_somebody_knows_who_is_out() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let server = queue_server(&net.backend);
    net.use_queues(&[0, 1, 2]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.never_commit(0, true).await;
    net.never_commit(1, true).await;
    let groups = net.core(0).account.groups();
    let invite = vec![net.id(2).peer];
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || {
        net.asks(1, group, 2).await.is_some() && net.queue(2, group).await.is_some()
    })
    .await;
    let queue = net.queue(2, group).await.unwrap();
    let old = queue.queue_id;
    groups.remove(group, net.id(1).peer).await.unwrap();
    net.pass_until(async || {
        let status = net.store(2).group_status(group).await.unwrap();
        !status.roster.people.contains_key(&net.id(1).peer)
    })
    .await;
    net.settle_after(500).await;
    net.stop(2).await;
    net.open_queues(2).await;
    net.link(0, 2).await;
    net.go_on(5).await;
    // Its Welcome may come there.
    assert_eq!(net.queue(2, group).await.unwrap().queue_id, old);
    strangers(&server, &queue, &[0; 40], 1).await;
    let read = || {
        let calls = server.fetches(net.core(2)).into_iter();
        let mut got = calls.flat_map(|call| call.got);
        got.any(|got| got != Got::Entries(Vec::new()))
    };
    net.go_on(5).await;
    assert!(!read());
    net.never_commit(0, false).await;
    net.all_in(group, &[2]).await;
    net.go_on(5).await;
    let new = net.queue(2, group).await.unwrap().queue_id;
    assert_ne!(new, old);
    assert_eq!(net.card_queue(0, group, 2).await, Some(new));
    assert!(read() && !server.queues().contains(&old));
}
/// The same when it hears of that from the queue itself. It has what is behind that before the queue goes.
#[tokio::test]
async fn a_joiner_reads_its_queue_before_it_leaves_it() {
    let (mut net, group, server, queue) = let_in_while_off(true).await;
    net.open_queues(2).await;
    net.pass_until(async || !server.queues().contains(&queue.queue_id))
        .await;
    assert_eq!(net.texts(2, group).await, ["welcome"]);
    net.pass_until(async || net.queue(2, group).await.is_some())
        .await;
}

/// A member could add and remove devices all the time, and each other device has to make a queue then.
#[tokio::test]
async fn a_queue_changes_once_in_ten_minutes() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3], &[4]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2, 3, 4]).await;
    let own = async |net: &GroupNet| net.queue(1, group).await.map(|queue| queue.queue_id);
    let remove = async |net: &mut GroupNet, n: usize| {
        net.stop(n).await;
        net.go_on(5).await;
        let groups = net.core(0).account.groups();
        groups.remove(group, net.id(n).peer).await.unwrap();
        net.pass_until(async || !net.leaves(1, group).await.contains(&net.id(n)))
            .await;
        net.go_on(5).await;
    };
    let first = own(&net).await.unwrap();
    remove(&mut net, 4).await;
    let second = own(&net).await.unwrap();
    assert_ne!(second, first);
    remove(&mut net, 3).await;
    remove(&mut net, 2).await;
    assert_eq!(own(&net).await, Some(second));
    net.stop(1).await;
    net.open_queues(1).await;
    net.link(0, 1).await;
    net.advance(500_000);
    net.go_on(5).await;
    assert_eq!(own(&net).await, Some(second));
    net.advance(100_000);
    net.go_on(5).await;
    let third = own(&net).await.unwrap();
    assert_ne!(third, second);
    assert_eq!(net.card_queue(0, group, 1).await, Some(third));
    assert!(!server.queues().contains(&second));
    // Both of those were one reason.
    net.advance(600_000);
    net.go_on(5).await;
    assert_eq!(own(&net).await, Some(third));
}

/// Cards are the word of other people's devices.
#[tokio::test]
async fn an_old_card_never_wins() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let queue = net.queue(2, group).await.unwrap();
    let look = net.look(0, group).await;
    let card = look.cards.iter().find(|card| card.device == net.id(2));
    let serial = card.unwrap().serial;
    let store = net.store(2);
    let made = async |serial: u64, id: u8| {
        let key = public_key(&[id; 32]);
        let card = store.group_queue_card(group, serial, (QUEUE_URL.into(), key, [id; 32]));
        card.await.unwrap()
    };
    let take = async |entry: &[u8]| net.store(0).group_take(group, net.id(2), entry, WALL).await;
    let older = made(serial - 1, 1).await;
    assert!(take(&older).await.is_ok());
    // The bytes of its signature are the last ones.
    let mut forged = made(serial + 1, 2).await;
    *forged.last_mut().unwrap() ^= 1;
    take(&forged).await.unwrap();
    // Serials end where the database's numbers end, or no newer card could ever come.
    let last = made(i64::MAX as u64, 3).await;
    let number = |serial: u64| [&[0x1b][..], &serial.to_be_bytes()].concat();
    let at = last.windows(9).position(|at| at == number(i64::MAX as u64));
    let mut beyond = last;
    beyond[at.unwrap()..][..9].copy_from_slice(&number(u64::MAX));
    assert_eq!(
        take(&beyond).await.err().map(|error| error.code),
        Some(ErrorCode::InvalidMessage)
    );
    let now = net.card_queue(0, group, 2).await;
    assert_eq!(now, Some(queue.queue_id));
    net.stop(2).await;
    net.text(0, group, 1, "hi").await;
    let hash = async || net.store(0).group_look(group).await.unwrap().newest_text;
    net.pass_until(async || hash().await.is_some()).await;
    let hash = net.newest_text(0, group).await;
    net.pass_until(async || count(&server, &queue, hash) == 1)
        .await;
}

/// A card of a member names a queue on another server, one that is not there, or the queue of somebody
/// else. The others get theirs all the same, and no request goes elsewhere.
#[tokio::test]
async fn a_false_card_costs_only_its_own_device() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let (own, other) = (
        net.queue(1, group).await.unwrap(),
        net.queue(2, group).await.unwrap(),
    );
    let serial = net
        .look(0, group)
        .await
        .cards
        .iter()
        .map(|c| c.serial)
        .max();
    let mut serial = serial.unwrap();
    let store = net.store(1);
    let mut cards = Vec::new();
    for queue in [
        ("https://elsewhere.test", own.queue_id, own.sender_secret),
        (QUEUE_URL, public_key(&[9; 32]), [9; 32]),
        (QUEUE_URL, other.queue_id, other.sender_secret),
        // It names its queue with a key that is not that queue's.
        (QUEUE_URL, other.queue_id, [9; 32]),
    ] {
        serial += 1;
        let queue = (queue.0.into(), queue.1, queue.2);
        cards.push(store.group_queue_card(group, serial, queue).await.unwrap());
    }
    drop(store);
    // A card made before the devices were linked may still be there.
    net.pass_until(async || server.held(own.queue_id) == 0)
        .await;
    net.stop(1).await;
    net.stop(2).await;
    let mut texts = Vec::new();
    for (n, card) in cards.iter().enumerate() {
        let taken = net.store(0).group_take(group, net.id(1), card, WALL).await;
        taken.unwrap();
        net.reread(group, &[0]).await;
        let sends = server.sends(net.core(0)).len();
        let body = format!("text {n}");
        let key = net.text(0, group, n as u8, &body).await;
        net.pass_until(async || net.is_sent(0, key).await).await;
        net.go_on(20).await;
        texts.push(body);
        let hash = net.newest_text(0, group).await;
        assert!((1..=2).contains(&count(&server, &other, hash)), "{n}");
        assert!(server.sends(net.core(0)).len() - sends <= 4, "{n}");
        assert_eq!(net.look(0, group).await.waiting.len(), 0, "{n}");
    }
    assert_eq!(server.held(own.queue_id), 0);
    net.open_queues(2).await;
    let texts: Vec<_> = texts.iter().map(|text| &text[..]).collect();
    net.shows(2, group, &texts).await;
}

/// The fourth person's computer, 4, is revoked, and then the third person is put out.
#[tokio::test]
async fn whoever_is_out_gets_nothing_in_its_queue() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2], &[3, 4]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2, 3, 4]).await;
    let queues = [
        net.queue(2, group).await.unwrap(),
        net.queue(4, group).await.unwrap(),
    ];
    net.stop(2).await;
    net.stop(4).await;
    let key = net.text(0, group, 1, "before").await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    let hash = net.newest_text(0, group).await;
    net.pass_until(async || queues.iter().all(|queue| count(&server, queue, hash) == 1))
        .await;
    net.settle_after(500).await;
    let sent = |net: &GroupNet, queue: usize| {
        let from = [0, 1, 3].into_iter();
        let sent = from.map(|n| sent_to(&server, net.core(n), &queues[queue]));
        sent.sum::<usize>()
    };
    let computer = sent(&net, 1);
    let record = net.person(4).published(&recovered(4, &[103], 1)).entry;
    let record = net.change(0, group, &record).await;
    net.spread(0, group, &[record]).await;
    net.pass_until(async || net.leaves(1, group).await.len() == 4)
        .await;
    net.settle_after(500).await;
    let person = sent(&net, 0);
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(2).peer).await.unwrap();
    net.pass_until(async || net.leaves(1, group).await.len() == 3)
        .await;
    net.text(0, group, 2, "after").await;
    net.shows(1, group, &["before", "after"]).await;
    net.text(1, group, 3, "too").await;
    net.shows(0, group, &["before", "after", "too"]).await;
    net.go_on(20).await;
    assert_eq!((sent(&net, 0), sent(&net, 1)), (person, computer));
}

// What comes by a queue

/// Everybody whose card names the queue can put anything into it.
#[tokio::test]
async fn bad_items_do_not_block_what_is_behind_them() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (group, server) = net.with_queues(&[0, 1, 2]).await;
    let queue = net.queue(2, group).await.unwrap();
    net.stop(2).await;
    let put = async |group: GroupId, entries: Vec<Vec<u8>>| {
        let frame = GroupFrame::Put { group, entries }.encode();
        entry_from(&net, 1, frame.to_vec(), &queue)
    };
    let change = vec![0x83, 0x01, 0x01, 0x40];
    for ct in [
        vec![7; 100],
        entry_from(&net, 1, b"no frame".to_vec(), &queue),
        entry_from(&net, 1, envelope(17, b"a 1:1 frame"), &queue),
        entry_from(&net, 1, envelope(19, b"no inner frame"), &queue),
        put(ConversationId([3; 32]), vec![change.clone()]).await,
        put(group, vec![]).await,
        put(group, vec![change.clone(), b"nothing".to_vec()]).await,
        put(group, vec![change; 65]).await,
    ] {
        let taken = server.send_as(queue.queue_id, &queue.sender_secret, &ct);
        assert_eq!(taken.await, ItemResult::Ok);
    }
    let key = net.text(0, group, 1, "hi").await;
    net.pass_until(async || net.is_sent(0, key).await).await;
    net.settle_after(500).await;
    assert_eq!(server.held(queue.queue_id), 9);
    net.stop(0).await;
    net.stop(1).await;
    net.open_queues(2).await;
    net.shows(2, group, &["hi"]).await;
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
}
fn entry_from(net: &GroupNet, n: usize, frame: Vec<u8>, queue: &QueueOwnRow) -> Vec<u8> {
    let entry = QueueEntry {
        sender_peer: net.id(n).peer,
        sender_install: net.id(n).installation,
        frame,
    };
    entry.seal(&queue.sender_secret)
}

// The server

#[tokio::test]
async fn the_server_file_holds_no_group_or_account_bytes() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let (group, server) = net.with_queues(&[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    let key = net.text(0, group, 1, "into the queue").await;
    let groups = net.core(0).account.groups();
    groups.rename(group, "mountains".into()).await.unwrap();
    net.pass_until(async || net.is_sent(0, key).await && server.held(queue.queue_id) == 2)
        .await;
    let disk = server.disk();
    let named = |bytes: &[u8]| disk.windows(bytes.len()).any(|at| at == bytes);
    // What is there is found.
    assert!(named(&queue.queue_id));
    for (what, bytes) in [
        ("group", &group.0[..]),
        ("name", b"hiking"),
        ("new name", b"mountains"),
        ("text", b"into the queue"),
        ("writer", &net.id(0).peer.0),
        ("reader", &net.id(1).peer.0),
        ("writer's device", &net.id(0).installation.0),
        ("reader's device", &net.id(1).installation.0),
    ] {
        assert!(!named(bytes), "the server's disk holds the {what}");
    }
}

// A flood

impl GroupNet {
    /// A group of these devices whose id comes before `other`, so that its queue would have its turn first.
    /// `other` is no random id: before a small one, this would make groups without end.
    async fn found_before(&self, cores: &[usize], other: ConversationId) -> GroupId {
        loop {
            let group = self.found(cores).await;
            if group.0 < other.0 {
                return group;
            }
        }
    }
    /// How many entries `n` has taken from its queues since it started.
    fn taken(&self, n: usize) -> usize {
        self.core(n).account.queue_test_takes().iter().sum()
    }
}
fn no_limits() -> queue_server::Limits {
    queue_server::Limits {
        send_per_minute: 60_000,
        send_burst: 60_000,
        ..Default::default()
    }
}
/// Puts this many items into a queue as a member would, each with as many entries as one takes and no two
/// the same. `begin` tells one flood from the next.
async fn flood(
    net: &GroupNet,
    server: &FakeQueueServer,
    queue: &QueueOwnRow,
    (begin, items): (usize, usize),
) {
    let (group, person) = (queue.conversation, TestPerson::new(99));
    let entry = |name| {
        let founder = net.person(0);
        let accept = person.accept(group, name, &founder, StayId(group.0), &[]);
        accept.entry
    };
    let junk = [entry("nobody"), entry("no one")];
    for n in begin..begin + items {
        let entries = (0..64).map(|bit| junk[n >> bit & 1].clone()).collect();
        let frame = GroupFrame::Put { group, entries }.encode();
        let ct = entry_from(net, 0, frame.to_vec(), queue);
        let said = server.send_as(queue.queue_id, &queue.sender_secret, &ct);
        assert_eq!(said.await, ItemResult::Ok);
    }
}

impl FakeQueueServer {
    fn sql(&self, sql: &str, queue: &QueueOwnRow) {
        let disk = rusqlite::Connection::open(&self.db).unwrap();
        disk.execute(sql, [&queue.queue_id[..]]).unwrap();
    }
    /// The last `n` entries of a queue are not there until they are `back`.
    fn put_aside(&self, queue: &QueueOwnRow, n: usize) {
        let last = format!("SELECT seq FROM entry WHERE queue_id=?1 ORDER BY seq DESC LIMIT {n}");
        let of = format!("FROM entry WHERE queue_id=?1 AND seq IN ({last})");
        self.sql(&format!("CREATE TABLE aside AS SELECT * {of}"), queue);
        self.sql(&format!("DELETE {of}"), queue);
    }
    fn back(&self, queue: &QueueOwnRow) {
        self.sql(
            "INSERT INTO entry SELECT * FROM aside WHERE queue_id=?1",
            queue,
        );
    }
}

const JUNK: usize = 60 * 64;
/// A group of these cores whose queue comes before that of the 1:1 conversation of cores 0 and 1. Core 1's
/// queue of that conversation.
async fn beside_one_to_one(
    net: &GroupNet,
    cores: &[usize],
) -> (GroupId, ConversationId, QueueOwnRow) {
    net.use_queues(cores).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    let group = net.found_before(cores, direct).await;
    net.link_all().await;
    net.know_queues(group, cores).await;
    let own = async |net: &GroupNet| {
        let own = active(net.core(1)).await.into_iter();
        let mut own = own.filter(|queue| queue.conversation == direct && queue.server_confirmed);
        own.next()
    };
    net.pass_until(async || {
        let known = tables(net.core(0)).await.peers.into_iter();
        own(net).await.is_some() && known.filter(|row| row.queue.is_some()).count() == 1
    })
    .await;
    let one_to_one = own(net).await.unwrap();
    (group, direct, one_to_one)
}
/// Core 1 is off, and its queue of the group is full of a member's junk. Core 1's queue of the 1:1
/// conversation.
async fn flooded_beside_one_to_one() -> (GroupNet, ConversationId, Arc<FakeQueueServer>, QueueOwnRow)
{
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let server = queue_server_with(&net.backend, no_limits());
    let (group, direct, one_to_one) = beside_one_to_one(&net, &[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    flood(&net, &server, &queue, (0, 60)).await;
    (net, direct, server, one_to_one)
}
impl GroupNet {
    /// Core 0 writes these to core 1, and they are in its queue.
    async fn write_to_queue(
        &self,
        server: &FakeQueueServer,
        queue: &QueueOwnRow,
        texts: &[(u8, &str)],
    ) -> Vec<MessageKey> {
        let held = server.held(queue.queue_id);
        let mut keys = Vec::new();
        for (id, body) in texts {
            let messages = self.core(0).account.messages();
            let id = MessageId([*id; 16]);
            let sent = messages.send_text(self.id(1).peer, id, (*body).into());
            keys.push(sent.await.unwrap().key);
        }
        self.pass_until(async || server.held(queue.queue_id) >= held + texts.len())
            .await;
        keys
    }
}

#[tokio::test]
async fn a_flooded_group_holds_up_no_one_to_one_text() {
    let (mut net, direct, server, one_to_one) = flooded_beside_one_to_one().await;
    let texts = [(1, "one to one"), (2, "one to one")];
    let keys = net.write_to_queue(&server, &one_to_one, &texts).await;
    net.settle_after(500).await;
    net.stop(0).await;
    server.put_aside(&one_to_one, 1);

    net.open_queues(1).await;
    net.pass_until(async || message(net.core(1), keys[0]).await.is_some())
        .await;
    assert!(net.taken(1) < JUNK / 4, "{}", net.taken(1));
    // The person hears of it, and its queue is done with, while the group's is not.
    net.pass_until(async || server.held(one_to_one.queue_id) == 0)
        .await;
    assert_eq!(net.alerts(1, direct), 1);
    assert!(net.taken(1) < JUNK / 4, "{}", net.taken(1));
    // So it is with one that a push announces meanwhile.
    server.back(&one_to_one);
    net.core(1).account.push_messages_deleted().await.unwrap();
    net.pass_until(async || message(net.core(1), keys[1]).await.is_some())
        .await;
    assert!(net.taken(1) < JUNK, "{}", net.taken(1));
}

/// The second one comes only with the next answer of the server, and the person hears of both at once.
#[tokio::test]
async fn one_to_one_texts_of_one_fetch_alert_once() {
    let (mut net, direct, server, one_to_one) = flooded_beside_one_to_one().await;
    let texts = [(1, "one"), (2, "two")];
    net.write_to_queue(&server, &one_to_one, &texts).await;
    net.settle_after(500).await;
    net.stop(0).await;
    server.put_aside(&one_to_one, 1);
    server.hold_acks(true);

    net.open_queues(1).await;
    net.pass_until(async || !server.sent(net.core(1), CommandName::Ack).is_empty())
        .await;
    server.back(&one_to_one);
    server.hold_acks(false);
    // Without the clock: each step of it is a turn that comes before what the server said.
    net.until(async || net.alerts(1, direct) == 2).await;
    assert!(net.taken(1) < JUNK / 4, "{}", net.taken(1));
    let alerts = || {
        let events = net.core(1).events.0.lock().unwrap();
        let events = events.iter().filter_map(|event| match event {
            CoreEvent::Notify { items } => Some(items),
            _ => None,
        });
        let told = events.filter(|items| {
            let mut items = items.iter();
            items.any(|item| item.conversation == direct && item.new_messages > 0)
        });
        told.count()
    };
    assert_eq!(alerts(), 1);
}

/// Each time the phone is open for a few seconds, and each time a member has filled the queue of one group
/// again. The other group still hears its texts, and the flooded one comes to its own.
#[tokio::test]
async fn a_flooded_group_holds_up_no_other_group() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let server = queue_server_with(&net.backend, no_limits());
    let mut groups = [net.with_server(&[0, 1]).await, net.found(&[0, 1]).await];
    net.know_queues(groups[1], &[0, 1]).await;
    // The queue of the smaller id would have its turn first.
    groups.sort_by_key(|group| group.0);
    let [flooded, other] = groups;
    let queue = net.queue(1, flooded).await.unwrap();
    net.stop(1).await;
    let mut texts = Vec::new();
    for n in 1..=3u8 {
        let junk = 60 - server.held(queue.queue_id).min(60);
        flood(&net, &server, &queue, (n as usize * 100, junk)).await;
        let body = format!("text {n}");
        for group in [other, flooded] {
            let key = net.text(0, group, n, &body).await;
            net.pass_until(async || net.is_sent(0, key).await).await;
        }
        net.settle_after(500).await;
        texts.push(body);
        let texts: Vec<_> = texts.iter().map(|text| &text[..]).collect();
        let held = server.held(queue.queue_id);
        net.open_queues(1).await;
        net.shows(1, other, &texts).await;
        assert!(net.taken(1) < JUNK / 4, "{}", net.taken(1));
        // What was taken stays taken, though the phone goes before it has all.
        net.pass_until(async || server.held(queue.queue_id) < held)
            .await;
        assert!(net.taken(1) < JUNK, "{}", net.taken(1));
        net.stop(1).await;
    }
    net.open_queues(1).await;
    let texts: Vec<_> = texts.iter().map(|text| &text[..]).collect();
    net.shows(1, flooded, &texts).await;
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    net.stop(1).await;

    // One answer of the server holds all of these, and still what was taken stays taken.
    flood(&net, &server, &queue, (400, 16)).await;
    net.open_queues(1).await;
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    let answer = server.fetches(net.core(1)).swap_remove(0).got;
    let all = |got: &Got| matches!(got, Got::Entries(seqs) if seqs.len() == 16);
    assert!(answer.iter().any(all));
    assert_eq!(server.sent(net.core(1), CommandName::Ack).len(), 2);
}

/// Core 1 reads a full queue of a group, and core 0 has more for it than one turn takes. They go on side by
/// side, and a turn takes 16 entries at most of both, however many are in one item.
#[tokio::test]
async fn a_turn_takes_few_entries_of_groups_from_queues_too() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let server = queue_server_with(&net.backend, no_limits());
    let group = net.with_server(&[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    flood(&net, &server, &queue, (0, 60)).await;
    let texts: Vec<_> = (0..200).map(|n| format!("text {n}")).collect();
    for text in &texts {
        net.write(0, group, text).await;
    }
    net.open_queues(1).await;
    net.pass_until(async || net.taken(1) > 100).await;
    net.link(0, 1).await;
    net.pass_until(async || net.texts(1, group).await.len() == texts.len())
        .await;
    let queued = net.taken(1);
    assert!(queued < JUNK, "the queue came first");
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    assert!(net.taken(1) > queued);
    let takes = net.core(1).account.queue_test_takes();
    assert_eq!(takes.iter().max(), Some(&16));
    assert_eq!(net.trace(1).await.turns.iter().max(), Some(&16));
}

// What this device cannot judge yet

/// How often the server gave one of these entries of a queue to somebody.
fn given(server: &FakeQueueServer, queue: &QueueOwnRow, seq: u64) -> usize {
    let calls = server.calls().into_iter();
    let asked = calls.filter(|call| call.command == CommandName::Recv);
    let got = asked.flat_map(|call| call.queues.into_iter().zip(call.got));
    got.filter(|(id, got)| {
        *id == queue.queue_id && matches!(got, Got::Entries(seqs) if seqs.contains(&seq))
    })
    .count()
}
/// Core 1 is off, and core 2 comes in and writes. Both of its friends are off then. The text is the last
/// item in core 1's queue.
async fn newcomer_writes() -> (GroupNet, GroupId, Arc<FakeQueueServer>, QueueOwnRow) {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let server = queue_server_with(&net.backend, no_limits());
    net.use_queues(&[0, 1, 2]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.know_queues(group, &[0, 1]).await;
    let queue = net.queue(1, group).await.unwrap();
    net.stop(1).await;
    let groups = net.core(0).account.groups();
    let invite = vec![net.id(2).peer];
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    net.pass_until(async || net.card_queue(2, group, 1).await == Some(queue.queue_id))
        .await;
    net.settle_after(500).await;
    net.stop(0).await;
    let key = net.text(2, group, 1, "hello").await;
    net.pass_until(async || net.is_sent(2, key).await).await;
    net.settle_after(500).await;
    net.stop(2).await;
    assert_eq!(kinds(&server, &queue).last(), Some(&APP));
    (net, group, server, queue)
}

/// The text comes first, and what says who wrote it only after the phone was off again.
#[tokio::test]
async fn a_text_that_comes_before_its_writer_is_kept() {
    let (mut net, group, server, queue) = newcomer_writes().await;
    let all = server.held(queue.queue_id);
    // The text stays and the others are aside.
    server.sql("UPDATE entry SET seq=seq+1000 WHERE queue_id=?1", &queue);
    let first = "SELECT max(seq) FROM entry WHERE queue_id=?1";
    let first = format!("UPDATE entry SET seq=1000 WHERE queue_id=?1 AND seq=({first})");
    server.sql(&first, &queue);
    server.put_aside(&queue, all - 1);

    net.open_queues(1).await;
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    net.go_on(5).await;
    assert!(net.texts(1, group).await.is_empty());
    assert_eq!(given(&server, &queue, 1_000), 1);
    net.stop(1).await;
    server.back(&queue);
    net.open_queues(1).await;
    net.shows(1, group, &["hello"]).await;
    assert_eq!(net.members(1, group).await.len(), 3);
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    assert_eq!(given(&server, &queue, 1_000), 1);
}

/// Puts `count` entries into a queue that look like texts, each from a device that nobody knows.
async fn strangers(server: &FakeQueueServer, queue: &QueueOwnRow, text: &[u8], count: u8) {
    for n in 0..count {
        let mut text = text.to_vec();
        *text.last_mut().unwrap() ^= n;
        let (group, entries) = (queue.conversation, vec![text]);
        let entry = QueueEntry {
            sender_peer: PeerId([n; 32]),
            sender_install: chat_core::account::InstallationId([n; 32]),
            frame: GroupFrame::Put { group, entries }.encode().to_vec(),
        };
        let ct = entry.seal(&queue.sender_secret);
        let said = server.send_as(queue.queue_id, &queue.sender_secret, &ct);
        assert_eq!(said.await, ItemResult::Ok);
    }
}

/// A member fills the queue of a guest that is not in yet. There is room for the Welcome when it comes.
#[tokio::test]
async fn junk_from_strangers_keeps_no_queue_full() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let server = queue_server_with(&net.backend, no_limits());
    net.use_queues(&[0, 1, 2]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.text(0, group, 1, "from before").await;
    net.shows(1, group, &["from before"]).await;
    net.never_commit(0, true).await;
    net.never_commit(1, true).await;
    let groups = net.core(0).account.groups();
    let invite = vec![net.id(2).peer];
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || {
        net.asks(0, group, 2).await.is_some() && net.queue(2, group).await.is_some()
    })
    .await;
    net.settle_after(500).await;
    let queue = net.queue(2, group).await.unwrap();
    net.stop(2).await;
    let text = [net.newest_text(0, group).await];
    let text = net.store(0).group_bodies(group, net.id(1), &text).await;
    strangers(&server, &queue, &text.unwrap()[0], 200).await;

    // It is on, and nobody else.
    net.stop(1).await;
    net.stop(0).await;
    net.open_queues(2).await;
    net.pass_until(async || server.held(queue.queue_id) == 0)
        .await;
    net.go_on(5).await;
    assert!(!net.is_in(2, group).await);
    let held = net.look(2, group).await.held;
    assert!((1..=64).contains(&held), "{held}");
    // Nothing of that comes again after a start.
    net.stop(2).await;
    net.open_queues(2).await;
    net.pass_until(async || !server.fetches(net.core(2)).is_empty())
        .await;
    net.go_on(5).await;
    for call in server.fetches(net.core(2)) {
        assert!(call.got.iter().all(|got| *got == Got::Entries(vec![])));
    }
    // It comes in, and what nobody can vouch for goes with time.
    net.open_queues(0).await;
    net.link(0, 2).await;
    net.all_in(group, &[2]).await;
}

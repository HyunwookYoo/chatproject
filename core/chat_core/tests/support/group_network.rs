// Real cores whose people share groups: the MLS messaging harness plus groups that are put together
// in the databases, so a test starts where their devices only have to keep in step.
include!("mls_messaging.rs");

use chat_core::account::GroupTrace;
use chat_core::group_fixture::{
    CommitHash, DeviceId, EntryHash, GroupFrame, GroupHello, GroupId, GroupReply, StayId,
};
use chat_core::storage_fixture::{TestPerson, carry};

/// One device of a person, whose core can be off.
struct Core {
    /// The person's account seed.
    account: u8,
    seed: u8,
    id: DeviceId,
    on: Option<Fixture>,
    dir: Option<tempfile::TempDir>,
}
struct GroupNet {
    cores: Vec<Core>,
    backend: Arc<Backend>,
    /// The record of each person, by account seed.
    records: BTreeMap<u8, SignedPacket>,
    /// How far the schedulers' time went on.
    passed: std::cell::Cell<u64>,
}

/// A record of `account` with the devices of these seeds; `step` makes a newer one. Its generation is
/// not the one of `record`.
fn recovered(account: u8, devices: &[u8], step: u64) -> SignedPacket {
    let seq = (NOW + step) * 1_000_000;
    packet(account, devices, 77, NOW + step, NOW + 600 + step, seq)
}

impl GroupNet {
    /// `devices` has the core numbers of each person's devices. Nobody is anyone's contact.
    async fn new(devices: &[&[usize]]) -> Self {
        Self::lasting(devices, 0, 600).await
    }
    /// The account records are good from this many seconds before `NOW` to this many after it.
    async fn lasting(devices: &[&[usize]], before: u64, after: u64) -> Self {
        let mut net = Self {
            cores: Vec::new(),
            backend: Arc::new(Backend::default()),
            records: BTreeMap::new(),
            passed: Default::default(),
        };
        let mut seeds = Vec::new();
        for (account, cores) in (1u8..).zip(devices) {
            let own: Vec<u8> = cores.iter().map(|core| 100 + *core as u8).collect();
            let (from, to) = (NOW - before, NOW + after);
            let signed = packet(account, &own, account, from, to, from * 1_000_000);
            publish(&net.backend, account, &signed);
            net.records.insert(account, signed);
            seeds.extend(cores.iter().map(|core| (*core, account)));
        }
        seeds.sort();
        for (core, account) in seeds {
            assert_eq!(core, net.cores.len());
            let seed = 100 + core as u8;
            let signed = &net.records[&account];
            let on = Fixture::new(account, seed, signed, net.backend.clone()).await;
            net.cores.push(Core {
                account,
                seed,
                id: TestPerson::of_account(account).device(seed),
                on: Some(on),
                dir: None,
            });
        }
        net
    }
    fn core(&self, n: usize) -> &Fixture {
        self.cores[n].on.as_ref().unwrap()
    }
    fn store(&self, n: usize) -> SqlFixture {
        self.core(n).account.storage_test_fixture()
    }
    fn id(&self, n: usize) -> DeviceId {
        self.cores[n].id
    }
    fn person(&self, n: usize) -> TestPerson {
        TestPerson::of_account(self.cores[n].account)
    }

    /// A group with these devices. The first one founds it and one Commit takes the others in.
    async fn found(&self, devices: &[usize]) -> GroupId {
        let (first, wall) = (devices[0], NOW * 1000);
        let founder = self.store(first);
        let group = founder
            .group_create("hiking", "founder", wall)
            .await
            .unwrap();
        self.admit(group, first, &devices[1..]).await;
        self.reread(group, devices).await;
        group
    }
    /// `by` takes these devices into its group, in the databases only.
    async fn admit(&self, group: GroupId, by: usize, devices: &[usize]) {
        let (store, wall) = (self.store(by), NOW * 1000);
        let founder = self.person(by);
        let mut people = BTreeSet::from([self.cores[by].account]);
        let mut entries = Vec::new();
        for n in devices {
            let person = self.person(*n);
            if people.insert(self.cores[*n].account) {
                let first = StayId(group.0);
                let accept = person.accept(group, &format!("person {n}"), &founder, first, &[]);
                let record = person.published(&self.records[&self.cores[*n].account]);
                entries.extend([accept.entry, record.entry]);
            }
            entries.push(self.store(*n).group_ask(group, wall).await.unwrap());
        }
        for entry in &entries {
            store
                .group_take(group, self.id(by), entry, wall)
                .await
                .unwrap();
        }
        if let Some(made) = store.group_commit(group, false, wall).await.unwrap() {
            for n in devices {
                carry(group, &store, &self.store(*n), wall).await.unwrap();
                let hashes = &made.entries[..1];
                store
                    .group_handed(group, hashes, self.id(*n))
                    .await
                    .unwrap();
            }
        }
    }
    /// The databases changed beside the cores.
    async fn reread(&self, group: GroupId, devices: &[usize]) {
        for n in devices {
            let account = &self.core(*n).account;
            account.group_test_spread(group, vec![]).await.unwrap();
        }
    }

    /// The first device dials the second.
    async fn link(&self, a: usize, b: usize) {
        link(self.core(a), self.core(b)).await;
        let to = self.id(b);
        let dialed = self.core(a).account.mls_test_dial(to.peer, to.installation);
        assert!(dialed.await.unwrap(), "no record to dial under");
        self.until(async || self.linked(a, b).await).await;
    }
    async fn link_all(&self) {
        for a in 0..self.cores.len() {
            for b in a + 1..self.cores.len() {
                self.link(a, b).await;
            }
        }
    }
    /// Whether both hold a session with each other.
    async fn linked(&self, a: usize, b: usize) -> bool {
        self.sees(a, b).await && self.sees(b, a).await
    }
    async fn sees(&self, a: usize, b: usize) -> bool {
        let (_, sessions) = self.core(a).account.mls_test_sessions().await.unwrap();
        let to = self.id(b).installation;
        sessions.iter().any(|session| session.0 == to)
    }
    async fn cut(&self, a: usize, b: usize) {
        let to = self.id(b).installation;
        self.core(a)
            .account
            .mls_test_close_session(to)
            .await
            .unwrap();
        self.until(async || !self.sees(a, b).await && !self.sees(b, a).await)
            .await;
    }
    /// The core goes, and the others notice.
    async fn stop(&mut self, n: usize) {
        let core = &mut self.cores[n];
        core.dir = Some(stop(core.on.take().unwrap()));
        let gone = core.id.installation;
        for other in self.cores.iter().filter_map(|core| core.on.as_ref()) {
            other.account.mls_test_close_session(gone).await.unwrap();
        }
    }
    async fn start(&mut self, n: usize) {
        self.start_at(n, NOW).await;
    }
    /// The core starts at the time that it is for the others by now.
    async fn open(&mut self, n: usize) {
        self.start_at(n, NOW + self.passed.get() / 1000).await;
    }
    /// Opens the core again and again for this long, each time with sessions to these others, until
    /// this is so. That has to come within two minutes. Returns how often it was opened.
    async fn opened_until(
        &mut self,
        n: usize,
        others: &[usize],
        seconds: u64,
        done: impl AsyncFn(&Self) -> bool,
    ) -> u64 {
        for times in 1..=120 / seconds {
            self.open(n).await;
            for other in others {
                self.link(*other, n).await;
            }
            self.settle().await;
            for _ in 0..seconds / 5 {
                self.advance(5_000);
                self.settle().await;
            }
            if done(self).await {
                return times;
            }
            self.stop(n).await;
        }
        panic!("nothing came of it");
    }
    async fn start_at(&mut self, n: usize, unix_seconds: u64) {
        let backend = self.backend.clone();
        let core = &mut self.cores[n];
        let dir = core.dir.take().unwrap();
        core.on = Some(start_as_at(core.account, dir, backend, unix_seconds).await);
    }

    fn on(&self) -> impl Iterator<Item = &Fixture> {
        self.cores.iter().filter_map(|core| core.on.as_ref())
    }
    /// Moves the scheduler's time of every core.
    fn advance(&self, ms: u64) {
        self.passed.set(self.passed.get() + ms);
        for core in self.on() {
            core.clock.advance_monotonic_ms(ms);
        }
    }
    /// Until no core has group work left, without moving a clock.
    async fn settle(&self) {
        self.settle_after(0).await;
    }
    /// The same, with this much of the scheduler's time going by at each look.
    async fn settle_after(&self, ms: u64) {
        let mut quiet = 0;
        self.until(async || {
            self.advance(ms);
            let mut idle = true;
            for core in self.on() {
                idle &= core.account.group_test_idle().await.unwrap();
            }
            quiet = if idle { quiet + 1 } else { 0 };
            quiet == 4
        })
        .await;
    }
    async fn until(&self, mut done: impl AsyncFnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while !done().await {
            assert!(tokio::time::Instant::now() < deadline, "did not settle");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    /// A text that only this device has so far.
    async fn write(&self, n: usize, group: GroupId, body: &str) -> EntryHash {
        self.store(n).group_seal(group, body).await.unwrap()
    }
    /// A text that goes to everyone this device has a session with.
    async fn say(&self, n: usize, group: GroupId, body: &str) -> EntryHash {
        let hash = self.write(n, group, body).await;
        self.spread(n, group, &[hash]).await;
        hash
    }
    async fn spread(&self, n: usize, group: GroupId, hashes: &[EntryHash]) {
        let account = &self.core(n).account;
        account
            .group_test_spread(group, hashes.to_vec())
            .await
            .unwrap();
    }
    /// The entries of a change that this device made.
    async fn change(&self, n: usize, group: GroupId, entry: &[u8]) -> EntryHash {
        let store = self.store(n);
        store
            .group_take(group, self.id(n), entry, NOW * 1000)
            .await
            .unwrap();
        chat_core::storage_fixture::entry_hash(entry)
    }
    /// The texts a device shows, by lamport.
    async fn texts(&self, n: usize, group: GroupId) -> Vec<String> {
        let messages = self.store(n).group_look(group).await.unwrap().messages;
        let texts = messages.into_iter().filter(|message| message.0 == 1);
        texts.map(|message| message.1).collect()
    }
    async fn trace(&self, n: usize) -> GroupTrace {
        self.core(n).account.group_test_trace().await.unwrap()
    }
    /// The requests `from` sent to `to`.
    async fn asked(&self, from: usize, to: usize) -> Vec<GroupFrame> {
        let sent = self.trace(from).await.sent.into_iter();
        let sent = sent.filter(|frame| frame.0 == self.id(to));
        sent.map(|frame| GroupFrame::decode(&frame.1).unwrap())
            .collect()
    }
}
use std::collections::BTreeSet;

/// The account envelope of any frame.
fn envelope(kind: u8, inner: &[u8]) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(3).unwrap().u8(1).unwrap().u8(kind).unwrap();
    e.bytes(inner).unwrap();
    e.into_writer()
}
/// The kind of an envelope and what it holds.
fn opened(body: &[u8]) -> (u8, Vec<u8>) {
    let mut d = minicbor::Decoder::new(body);
    d.array().unwrap();
    d.u8().unwrap();
    (d.u8().unwrap(), d.bytes().unwrap().to_vec())
}

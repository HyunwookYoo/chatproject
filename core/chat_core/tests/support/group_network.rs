// Real cores whose people share groups: the MLS messaging harness plus groups that are put together
// in the databases, so a test starts where their devices only have to keep in step.
include!("mls_messaging.rs");

use chat_core::account::GroupTrace;
use chat_core::group_fixture::{
    CommitHash, DeviceId, EntryHash, GroupFrame, GroupHello, GroupId, GroupReply, StayId,
};
use chat_core::storage_fixture::{TestPerson, carry};

/// Only a test that hangs waits this long. On two busy CPUs some took more than 60 s.
const HANGS: Duration = Duration::from_secs(180);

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
    /// The pairs that `cut` keeps apart, the smaller one first.
    cuts: std::cell::RefCell<BTreeSet<(usize, usize)>>,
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
        // The tests say who has a session with whom.
        chat_core::account::group_dials_from_start(false);
        let mut net = Self {
            cores: Vec::new(),
            backend: Arc::new(Backend::default()),
            records: BTreeMap::new(),
            passed: Default::default(),
            cuts: Default::default(),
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
        self.mend(a, b).await;
        link(self.core(a), self.core(b)).await;
        self.dial(a, b).await;
        self.connected(a, b).await;
    }
    /// Until the two have the session that `a` dials for. On a slow machine a dial can be over with
    /// nothing to show, and then `a` tries again, as the app does. More than a few times is a fault.
    async fn connected(&self, a: usize, b: usize) {
        let mut again = 0;
        self.until(async || {
            // In this order: a dial that ends in between has its session by then.
            if !self.is_dialing(a, b).await && !self.sees(a, b).await {
                again += 1;
                assert!(again <= 5, "{a} dialed {b} again and again\n{}", waits());
                self.dial(a, b).await;
            }
            self.linked(a, b).await
        })
        .await;
    }
    async fn dial(&self, a: usize, b: usize) {
        let to = self.id(b);
        let dialed = self.core(a).account.mls_test_dial(to.peer, to.installation);
        assert!(dialed.await.unwrap(), "no record to dial under");
    }
    async fn is_dialing(&self, a: usize, b: usize) -> bool {
        let dialing = self.core(a).account.mls_test_is_dialing(self.id(b).installation);
        dialing.await.unwrap()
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
    /// The two have no session until the test links them again. Without that, whichever has 1:1 work
    /// for the other dials it, as it should.
    async fn cut(&self, a: usize, b: usize) {
        self.cuts.borrow_mut().insert((a.min(b), a.max(b)));
        self.bar(a, b, true).await;
        self.bar(b, a, true).await;
        self.lose(a, b).await;
        self.until(async || !self.sees(a, b).await && !self.sees(b, a).await)
            .await;
    }
    /// Their session ends, and either may dial the other at once.
    async fn lose(&self, a: usize, b: usize) {
        let (account, to) = (&self.core(a).account, self.id(b).installation);
        account.mls_test_close_session(to).await.unwrap();
    }
    /// The two may have a session again.
    async fn mend(&self, a: usize, b: usize) {
        if self.cuts.borrow_mut().remove(&(a.min(b), a.max(b))) {
            self.bar(a, b, false).await;
            self.bar(b, a, false).await;
        }
    }
    /// Whether `n` makes no session with `other`, if it is on.
    async fn bar(&self, n: usize, other: usize, bar: bool) {
        if let Some(core) = &self.cores[n].on {
            let other = self.id(other).installation;
            core.account.mls_test_bar(other, bar).await.unwrap();
        }
    }
    /// The core goes, and the others notice. A connection that it had nearly made is no session any
    /// more, which they would take for one until it times out.
    async fn stop(&mut self, n: usize) {
        let core = &mut self.cores[n];
        core.dir = Some(stop(core.on.take().unwrap()));
        for other in 0..self.cores.len() {
            self.bar(other, n, true).await;
            if self.cores[other].on.is_some() {
                self.lose(other, n).await;
            }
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
        for other in 0..self.cores.len() {
            let cut = self.cuts.borrow().contains(&(n.min(other), n.max(other)));
            self.bar(n, other, cut).await;
            self.bar(other, n, cut).await;
        }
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
    /// The same, and each core does what is due by then before this ends, so that the clocks do not run
    /// ahead of a slow machine. Returns whether none has work left.
    async fn turn(&self, ms: u64) -> bool {
        self.advance(ms);
        let mut idle = true;
        for (n, core) in self.cores.iter().enumerate() {
            let Some(core) = &core.on else { continue };
            // A core looks at a clock that moved before it takes a request. `until` cannot end this
            // wait, and a core that hangs has nothing to say in a dump.
            let answer = tokio::time::timeout(HANGS, core.account.group_test_idle()).await;
            let answer = answer.unwrap_or_else(|_| panic!("core {n} hangs\n{}", waits()));
            idle &= answer.unwrap();
        }
        idle
    }
    /// Until no core has group work left, without moving a clock.
    async fn settle(&self) {
        self.settle_after(0).await;
    }
    /// The same, with this much of the scheduler's time going by at each look.
    async fn settle_after(&self, ms: u64) {
        let mut quiet = 0;
        self.until(async || {
            quiet = if self.turn(ms).await { quiet + 1 } else { 0 };
            quiet == 4
        })
        .await;
    }
    async fn until(&self, mut done: impl AsyncFnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + HANGS;
        while !done().await {
            if tokio::time::Instant::now() > deadline {
                let (at, cores) = (waits(), self.dump().await);
                panic!("did not settle\n{at}\n{cores}");
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    /// Where each core stands, without any id, name or content: a core is its number, and a state or
    /// a group is a letter.
    async fn dump(&self) -> String {
        let mut groups = BTreeSet::new();
        for core in self.on() {
            let store = core.account.storage_test_fixture();
            groups.extend(store.group_list().await.unwrap_or_default());
            // Those that are over.
            if let Ok(page) = core.account.messages().list_conversations(None, 50).await {
                let shown = page.items.into_iter().filter(|c| c.group.is_some());
                groups.extend(shown.map(|c| c.id));
            }
        }
        let mut tips = Vec::new();
        let mut lines = Vec::new();
        for (n, core) in self.cores.iter().enumerate() {
            let Some(on) = &core.on else {
                lines.push(format!("core {n}: off"));
                continue;
            };
            let idle = on.account.group_test_idle().await.ok();
            let mut linked = Vec::new();
            for (other, to) in self.cores.iter().enumerate() {
                if let Ok((_, sessions)) = on.account.mls_test_sessions().await
                    && sessions.iter().any(|s| s.0 == to.id.installation)
                {
                    linked.push(other);
                }
            }
            let store = on.account.storage_test_fixture();
            let direct = match store.messages().await {
                Ok(messages) => messages.due_keys(u64::MAX / 4).await.ok().map(|k| k.len()),
                Err(_) => None,
            };
            lines.push(format!(
                "core {n}: linked {linked:?}, idle {idle:?}, 1:1 messages to send {direct:?}"
            ));
            for (letter, group) in ('A'..).zip(&groups) {
                let (status, look) = (store.group_status(*group).await, store.group_look(*group));
                let (Ok(status), Ok(look)) = (status, look.await) else {
                    lines.push(format!("  group {letter}: none"));
                    continue;
                };
                let tip = status.tip.commits.last().copied();
                let known = tips.iter().position(|known| *known == tip);
                let at = known.unwrap_or_else(|| {
                    tips.push(tip);
                    tips.len() - 1
                });
                // By kind (`group_entry.kind`).
                let mut waiting = BTreeMap::new();
                for entry in look.entries.iter().filter(|entry| entry.2 == 0) {
                    *waiting.entry(entry.1).or_insert(0) += 1;
                }
                lines.push(format!(
                    "  group {letter}: {:?}, state {}, tip {}, epoch {:?}, members {}, leaves {}, asking {}, lost {}, unproven {}, waiting entries {waiting:?}",
                    status.phase,
                    status.state,
                    ('a'..).nth(at).unwrap(),
                    tip.map(|tip| tip.0),
                    status.roster.people.len(),
                    status.tip.leaves.len(),
                    status.joins.len(),
                    status.lost,
                    status.unproven,
                ));
            }
        }
        lines.join("\n")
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

/// The waits that this is called in, innermost first.
fn waits() -> String {
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let lines = trace.lines().filter_map(|line| {
        let line = line.trim().strip_prefix("at ")?;
        // Without the folders before it, which may name the user.
        let from = line.find("tests\\").or_else(|| line.find("tests/"))?;
        Some(line[from..].to_owned())
    });
    let mut lines: Vec<_> = lines.collect();
    lines.dedup();
    lines.join("\n")
}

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

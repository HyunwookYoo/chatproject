// Groups that people make through the public API: they meet, invite, accept and get in.
include!("group_network.rs");

use chat_core::group_fixture::MyGroup;
use chat_core::storage_fixture::{
    CommitFault, TestChange, change_bytes, fact_id, is_found, reflected_entry,
};
use chat_core::{GroupPhase, GroupView, InviteCard, InviteState, MessageKind};
use sha2::Digest as _;

const DAY: u64 = 86_400_000;
const WALL: u64 = NOW * 1000;
/// The kind of an entry, its third byte.
const JOIN: u8 = 6;

impl GroupNet {
    /// The two people have each other as contacts on all their devices that are on, and the first
    /// devices hold a session.
    async fn meet(&self, a: usize, b: usize) {
        self.mend(a, b).await;
        let of = |n: usize| {
            let account = self.cores[n].account;
            let own = move |core: &&Core| core.account == account;
            self.cores
                .iter()
                .filter(own)
                .filter_map(|core| core.on.as_ref())
        };
        for x in of(a) {
            for y in of(b) {
                link(x, y).await;
            }
            befriend(x, self.core(b)).await;
        }
        for y in of(b) {
            befriend(y, self.core(a)).await;
        }
        let account = &self.core(a).account;
        account.connect_account(self.id(b).peer).await.unwrap();
        self.connected(a, b).await;
    }
    /// These cores know each other's addresses, and dial by themselves from now on.
    async fn dial_freely(&self, cores: &[usize]) {
        for a in cores {
            for b in cores.iter().filter(|b| *b != a) {
                self.core(*a).route(self.core(*b)).await;
            }
        }
        for n in cores {
            let account = &self.core(*n).account;
            account.group_test_dials(true).await.unwrap();
        }
    }
    /// Looks again and again while the clocks go on, one second at a time.
    async fn pass_until(&self, mut done: impl AsyncFnMut() -> bool) {
        self.until(async || {
            self.turn(1_000).await;
            done().await
        })
        .await;
    }
    /// Lets the clocks go on for this many seconds, and everything that comes of it happen.
    async fn go_on(&self, seconds: usize) {
        for _ in 0..seconds {
            self.turn(1_000).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.settle_after(1_000).await;
    }
    /// A new device of `account`, whose record is `signed` now.
    async fn add_core(&mut self, account: u8, signed: &SignedPacket) {
        publish(&self.backend, account, signed);
        let seed = 100 + self.cores.len() as u8;
        let on = Fixture::new(account, seed, signed, self.backend.clone()).await;
        self.records.insert(account, signed.clone());
        self.cores.push(Core {
            account,
            seed,
            id: TestPerson::of_account(account).device(seed),
            on: Some(on),
            dir: None,
        });
    }
    /// The device goes by the record that its account has in the network now. It asks only about a device
    /// that came.
    async fn renew(&self, n: usize) {
        let (account, own) = (&self.core(n).account, self.id(n).peer);
        if account.refresh_record(own).await.is_ok() {
            return;
        }
        let signed = self.backend.packets.lock().unwrap()[&own].clone();
        let hash = chat_core::account::record_hash(&signed);
        account.confirm_record_conflict(hash).await.unwrap();
        account.refresh_record(own).await.unwrap();
    }
    async fn create(&self, n: usize, invite: &[usize]) -> GroupId {
        let invite = invite.iter().map(|guest| self.id(*guest).peer).collect();
        let groups = self.core(n).account.groups();
        groups
            .create("hiking".into(), self.name(n), invite)
            .await
            .unwrap()
    }
    fn name(&self, n: usize) -> String {
        format!("person {}", self.cores[n].account)
    }
    /// The invites that `from` sent to `n`, newest first.
    async fn invites(&self, n: usize, from: usize) -> Vec<MessageKey> {
        let conversation = conversation(self.core(n), self.core(from)).await;
        let shown = page(self.core(n), conversation).await.into_iter();
        let invites = shown.filter(|m| m.kind == MessageKind::Invite);
        invites.map(|message| message.key).collect()
    }
    /// Waits for the first invite that `from` sent to `n`.
    async fn invite_at(&self, n: usize, from: usize) -> MessageKey {
        let mut found = None;
        self.pass_until(async || {
            found = self.invites(n, from).await.first().copied();
            found.is_some()
        })
        .await;
        found.unwrap()
    }
    async fn card(&self, n: usize, key: MessageKey) -> InviteCard {
        let groups = self.core(n).account.groups();
        groups.invite_card(key).await.unwrap()
    }
    async fn accept(&self, n: usize, key: MessageKey) -> GroupId {
        let groups = self.core(n).account.groups();
        groups.join(key, self.name(n)).await.unwrap()
    }
    async fn view(&self, n: usize, group: GroupId) -> Option<GroupView> {
        self.core(n).account.groups().view(group).await.ok()
    }
    async fn is_in(&self, n: usize, group: GroupId) -> bool {
        let view = self.view(n, group).await;
        view.is_some_and(|view| view.phase == GroupPhase::Member && !view.connecting)
    }
    /// These people accept an invite of `by`, whose group is as old as they know, and ask for a leaf.
    /// Whoever `by` is linked to hears of it.
    async fn come(&self, group: GroupId, by: usize, guests: &[usize]) {
        let mut asked = Vec::new();
        for n in guests {
            let (person, founder) = (self.person(*n), StayId(group.0));
            let accept = person.accept(group, &self.name(*n), &self.person(by), founder, &[]);
            let record = person.published(&self.records[&self.cores[*n].account]);
            let join = self.store(*n).group_ask(group, WALL).await.unwrap();
            for entry in [&accept.entry, &record.entry, &join] {
                asked.push(self.change(by, group, entry).await);
            }
        }
        self.spread(by, group, &asked).await;
        self.reread(group, guests).await;
        self.settle().await;
    }
    async fn all_in(&self, group: GroupId, cores: &[usize]) {
        self.pass_until(async || {
            let mut all = true;
            for n in cores {
                all &= self.is_in(*n, group).await;
            }
            all
        })
        .await;
    }
    /// Who is in the group as `n` sees it: the person, the name and whether it is the owner.
    async fn members(&self, n: usize, group: GroupId) -> Vec<(PeerId, String, bool)> {
        let members = self.view(n, group).await.unwrap().members.into_iter();
        members.map(|m| (m.peer, m.name, m.owner)).collect()
    }
    async fn leaves(&self, n: usize, group: GroupId) -> BTreeSet<DeviceId> {
        let status = self.store(n).group_status(group).await.unwrap();
        status.tip.leaves.into_iter().collect()
    }
    /// The `join_at` of the request of `guest` that `n` could still grant.
    async fn asks(&self, n: usize, group: GroupId, guest: usize) -> Option<u64> {
        let status = self.store(n).group_status(group).await.unwrap();
        status.joins.get(&self.id(guest)).copied()
    }
    async fn stays(&self, n: usize, group: GroupId, person: usize) -> Vec<StayId> {
        let status = self.store(n).group_status(group).await.unwrap();
        let person = &status.roster.people[&self.id(person).peer];
        person.stays.iter().copied().collect()
    }
    async fn never_commit(&self, n: usize, never: bool) {
        let account = &self.core(n).account;
        account.group_test_never_commit(never).await.unwrap();
    }
    /// `n` came in with an app that takes no place from the Welcome.
    async fn older_app(&self, n: usize, group: GroupId) {
        let id: String = group.0.iter().map(|byte| format!("{byte:02x}")).collect();
        let first = format!("UPDATE conversation SET lamport_max=1 WHERE id=X'{id}'");
        self.store(n).sql(&first).await.unwrap();
    }
    async fn phase(&self, n: usize, group: GroupId) -> Option<GroupPhase> {
        self.view(n, group).await.map(|view| view.phase)
    }
    /// A MLS group for the two people's 1:1 conversation, with all their devices that are on.
    async fn direct(&self, a: usize, b: usize) -> ConversationId {
        let id = conversation(self.core(a), self.core(b)).await;
        ensure(self.core(a), self.id(b).peer).await;
        let of = |n: usize| {
            let cores = self.cores.iter().enumerate();
            let own = cores.filter(move |(_, core)| core.account == self.cores[n].account);
            own.filter(|(_, core)| core.on.is_some()).map(|(n, _)| n)
        };
        self.pass_until(async || {
            let mut all = state(self.core(a), id).await.deliveries.is_empty();
            for n in of(a).chain(of(b)).filter(|n| *n != a) {
                all &= agreed(self.core(a), self.core(n), id).await;
            }
            all
        })
        .await;
        id
    }
    /// A 1:1 text goes from one to the other.
    async fn tell(&self, from: usize, to: usize, number: u8) {
        let key = send(self.core(from), self.core(to), number, "hi").await.key;
        self.pass_until(async || {
            let state = delivery(self.core(from), key).await;
            matches!(state, DeliveryState::Delivered | DeliveryState::Read)
        })
        .await;
    }
    /// The wall clocks of these devices are off by this many seconds. The account records are good
    /// for the ten minutes from `NOW`, so devices talk only within those.
    fn clocks(&self, cores: &[usize], seconds: i64) {
        for n in cores {
            let clock = &self.core(*n).clock;
            clock.set_unix_seconds(NOW.saturating_add_signed(seconds));
        }
    }
    /// An own device's word that this person is in a group. Whether it was taken.
    async fn told_of(&self, by: usize, to: usize, group: GroupId, accept: &TestChange) {
        let mine = MyGroup {
            group,
            phase: 0,
            accept: change_bytes(accept),
        };
        let frame = GroupFrame::MyGroups(vec![mine]).encode();
        let account = &self.core(by).account;
        let reply = account.group_test_exchange(self.id(to), frame.to_vec());
        let (kind, inner) = opened(&reply.await.unwrap());
        assert_eq!(kind, 19);
        assert!(GroupReply::decode(&inner).unwrap() == GroupReply::Ok);
    }
    /// Gives `to` a message of `from` with this invite, whatever it is. Whether it was taken.
    async fn invite_comes(
        &self,
        (from, to): (usize, usize),
        direct: ConversationId,
        invite: &TestChange,
        title: &str,
        at: u64,
    ) -> bool {
        let store = self.store(from);
        let sealed = store.group_seal_invite(direct, invite, title, at).await;
        self.hostile((from, to), direct, &sealed.unwrap()).await
    }
    /// Whether a message was taken. If not, it was refused and nothing broke.
    async fn hostile(
        &self,
        (from, to): (usize, usize),
        direct: ConversationId,
        sealed: &[u8],
    ) -> bool {
        match comes(self.core(to), self.core(from), direct, sealed).await {
            Ok(reply) => acked(&reply),
            Err(error) => {
                assert_eq!(error.code, ErrorCode::InvalidMessage);
                false
            }
        }
    }
    /// The 1:1 messages that `n` still has to send.
    async fn queued(&self, n: usize) -> Vec<MessageKey> {
        let messages = self.store(n).messages().await.unwrap();
        messages.due_keys(u64::MAX / 4).await.unwrap()
    }
    /// How the 1:1 conversation of `n` with `with` stands in the list.
    async fn place(&self, n: usize, with: usize) -> u64 {
        let messages = self.core(n).account.messages();
        let conversation = messages.open_dm(self.id(with).peer).await.unwrap();
        conversation.change_revision
    }
    /// The kinds of the lines that `n` shows in the group, oldest first.
    async fn lines(&self, n: usize, group: GroupId) -> Vec<MessageKind> {
        let mut shown = page(self.core(n), group).await;
        shown.sort_by_key(|message| message.lamport);
        shown.into_iter().map(|message| message.kind).collect()
    }
}

async fn comes(
    at: &Fixture,
    from: &Fixture,
    id: ConversationId,
    sealed: &[u8],
) -> Result<MlsReply, CoreError> {
    let messages = at.account.storage_test_fixture().messages().await.unwrap();
    let device = installation(from).await;
    let reply = messages.mls_open_app(from.peer, device, id, sealed.to_vec(), WALL);
    reply.await
}

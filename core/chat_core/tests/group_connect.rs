#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Which devices of a group's members a device connects to, and what becomes of those sessions (M9
//! design 9.2).
include!("support/group_people.rs");
include!("support/local_relay.rs");

use chat_core::storage_fixture::MlsFrame;

use chat_core::account::{GroupWant, InstallationId, group_targets};

fn numbered(n: u16) -> DeviceId {
    let mut id = [7; 32];
    id[..2].copy_from_slice(&n.to_be_bytes());
    DeviceId {
        installation: InstallationId(id),
        peer: PeerId(id),
    }
}
fn devices(numbers: impl IntoIterator<Item = u16>) -> Vec<DeviceId> {
    numbers.into_iter().map(numbered).collect()
}
fn want(
    members: impl IntoIterator<Item = u16>,
    online: impl IntoIterator<Item = u16>,
) -> GroupWant {
    GroupWant {
        members: devices(members),
        online: devices(online).into_iter().collect(),
    }
}
fn have(numbers: impl IntoIterator<Item = u16>) -> BTreeSet<DeviceId> {
    devices(numbers).into_iter().collect()
}

#[test]
fn existing_sessions_count_first() {
    let group = [want(0..20, 0..20)];
    let nobody = BTreeMap::new();
    assert!(group_targets(&group, &have(0..8), &nobody, 16).is_empty());
    // Sessions with devices that are not in the group do nothing for it, and one is dialed for each
    // that is missing.
    let dialed = group_targets(&group, &have(3..10), &nobody, 16);
    assert_eq!(dialed, devices([0]));
    assert_eq!(group_targets(&group, &have(30..60), &nobody, 16).len(), 8);
}

#[test]
fn order_is_online_then_recent_then_the_rest() {
    let seen = BTreeMap::from([(numbered(5), 100), (numbered(6), 300), (numbered(1), 50)]);
    // 9 is said to be on, and nobody has heard of such a member.
    let group = [want([4, 5, 3, 6, 1, 0], [0, 1, 9])];
    let dialed = group_targets(&group, &have([]), &seen, 16);
    assert_eq!(dialed, devices([1, 0, 6, 5, 4, 3]));
    let first = group_targets(&group, &have([]), &seen, 2);
    assert_eq!(first, devices([1, 0]));
}

#[test]
fn two_groups_share_a_session() {
    // 12 to 19 are in both.
    let groups = [want(0..20, []), want(12..40, [])];
    let dialed = group_targets(&groups, &have([]), &BTreeMap::new(), 16);
    assert_eq!(dialed, devices(12..20));
    // One of them has enough. The other one does not lose by it.
    let dialed = group_targets(&groups, &have(0..8), &BTreeMap::new(), 16);
    assert_eq!(dialed, devices(12..20));
    // Neither group is left without a session because the other one is first.
    let apart = [want(0..20, 0..20), want(20..40, [])];
    let dialed = group_targets(&apart, &have([]), &BTreeMap::new(), 4);
    assert_eq!(dialed.iter().filter(|d| **d < numbered(20)).count(), 2);
}

/// Whoever names one device many times, in one group or in several, gets one dial out of it.
#[test]
fn a_device_is_dialed_once() {
    let groups = [want([1, 1, 1, 2], [1, 1]), want([1, 1], [])];
    let dialed = group_targets(&groups, &have([]), &BTreeMap::new(), 16);
    assert_eq!(dialed, devices([1, 2]));
    // Nor does it count for more than one session.
    let named_often = [1; 9].into_iter().chain(2..20);
    let dialed = group_targets(&[want(named_often, [])], &have([1]), &BTreeMap::new(), 16);
    assert_eq!(dialed.len(), 7);
}

#[test]
fn groups_open_16_sessions_at_most() {
    let groups: Vec<_> = (0..5).map(|n| want(n * 40..(n + 1) * 40, [])).collect();
    let dialed = group_targets(&groups, &have([]), &BTreeMap::new(), 16);
    assert_eq!(dialed.len(), 16);
    // They are for all the groups.
    for n in 0..5 {
        let own = have(n * 40..(n + 1) * 40);
        assert!(dialed.iter().filter(|device| own.contains(device)).count() >= 3);
    }
    assert!(group_targets(&groups, &have([]), &BTreeMap::new(), 0).is_empty());
}

impl GroupNet {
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
    /// The cores that `n` has a session with for kind 19.
    async fn with(&self, n: usize) -> BTreeSet<usize> {
        let linked = self.core(n).account.group_test_linked().await.unwrap();
        let cores = 0..self.cores.len();
        cores.filter(|n| linked.contains(&self.id(*n))).collect()
    }
    /// The core starts over with a record network of its own, which has everybody's records and tells
    /// what this core looks up.
    async fn apart(&mut self, n: usize, relay: Option<&LocalRelay>) -> Arc<Backend> {
        let backend = Arc::new(Backend::default());
        for (account, record) in &self.records {
            publish(&backend, *account, record);
        }
        let core = &mut self.cores[n];
        let (account, seed) = (core.account, core.seed);
        let signed = &self.records[&account];
        core.on = Some(match relay {
            Some(relay) => {
                Fixture::on_relay(account, seed, signed, backend.clone(), &relay.url).await
            }
            None => Fixture::new(account, seed, signed, backend.clone()).await,
        });
        backend
    }
    /// How often `from` asked its network for this device.
    fn dials(&self, from: usize, seed: u8) -> usize {
        let to = derive_device(Secret32::from([seed; 32])).unwrap();
        let network = self.core(from).slot.network().unwrap();
        network.account_dials_for_test(to.transport_public_key())
    }
    /// People with five devices each that nobody can reach come into the group of the first core. They
    /// have the devices of these seeds.
    async fn phantoms(&self, group: GroupId, seeds: std::ops::Range<u8>) {
        let store = self.store(0);
        for (account, own) in (100..).zip(seeds.collect::<Vec<_>>().chunks(5)) {
            let person = TestPerson::of_account(account);
            let first = StayId(group.0);
            let accept = person.accept(group, "phantom", &self.person(0), first, &[]);
            let signed = packet(account, own, account, NOW, NOW + 600, NOW * 1_000_000);
            for entry in [accept, person.published(&signed)] {
                let taken = store.group_take(group, self.id(0), &entry.entry, WALL);
                taken.await.unwrap();
            }
        }
        self.reread(group, &[0]).await;
    }
    /// A group in which `n` has as many sessions as it opens for groups. The other devices are the
    /// ones after the first.
    async fn crowded(&self, others: std::ops::Range<usize>) -> GroupId {
        let all: Vec<_> = [0].into_iter().chain(others.clone()).collect();
        let group = self.found(&all).await;
        for n in others {
            self.link(n, 0).await;
        }
        group
    }
    /// `a` has the person of `b` as a contact.
    async fn befriended(&self, a: usize, b: usize) {
        let account = &self.core(a).account;
        account.contact_test_add(self.core(b).peer).await.unwrap();
        let record = self.records[&self.cores[b].account].clone();
        account.group_test_keep(vec![record]).await.unwrap();
    }
    /// Lets the clocks go on, also while a dial is out.
    async fn pass(&self, seconds: usize) {
        for _ in 0..seconds {
            self.advance(1_000);
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    /// How often a person was looked up there.
    fn lookups(&self, backend: &Backend, person: usize) -> usize {
        let looked_up = backend.looked_up.lock().unwrap();
        let person = self.id(person).peer;
        looked_up.iter().filter(|peer| **peer == person).count()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn twenty_devices_reach_each_other_through_eight() {
    let cores: Vec<usize> = (0..20).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let mut net = GroupNet::new(&people).await;
    let backend = net.apart(0, None).await;
    let group = net.found(&cores).await;
    net.dial_freely(&cores).await;
    net.pass_until(async || {
        let mut all = true;
        for n in &cores {
            all &= net.with(*n).await.len() >= 8;
        }
        all
    })
    .await;
    net.settle().await;
    for n in &cores {
        assert!(net.with(*n).await.len() <= 16);
    }
    // It asked the network about nobody.
    for n in &cores[1..] {
        assert_eq!(net.lookups(&backend, *n), 0);
    }

    net.say(0, group, "for everyone").await;
    let mut waiting = cores.clone();
    for _ in 0..10 {
        net.advance(100);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut lacking = Vec::new();
        for n in waiting {
            if net.texts(n, group).await.is_empty() {
                lacking.push(n);
            }
        }
        waiting = lacking;
    }
    assert!(waiting.is_empty(), "{waiting:?} do not have it");
}

/// Only the record that is no good any more is looked up, and only once if that helps. If it does not,
/// the next time is `LOOKUP_RETRY_MS` later.
#[tokio::test]
async fn an_expired_record_is_looked_up_once() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    // The group has an older record of the second person than that person's device.
    let seq = (NOW - 700) * 1_000_000;
    let current = net.records[&2].clone();
    let expired = packet(2, &[101, 150], 2, NOW - 700, NOW - 100, seq);
    net.records.insert(2, expired);
    let backend = net.apart(0, None).await;
    net.found(&[0, 1, 2]).await;
    backend.packets.lock().unwrap().remove(&net.id(1).peer);
    for n in 1..3 {
        net.core(0).route(net.core(n)).await;
    }
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.pass_until(async || net.with(0).await == BTreeSet::from([2]))
        .await;
    net.go_on(10).await;
    assert_eq!(net.lookups(&backend, 1), 1);
    publish(&backend, 2, &current);
    net.pass_until(async || net.with(0).await == BTreeSet::from([1, 2]))
        .await;
    net.go_on(90).await;
    let looked_up = (net.lookups(&backend, 1), net.lookups(&backend, 2));
    assert_eq!(looked_up, (2, 0));
}

/// The devices have no way to each other but the relay, and no address lookup.
#[tokio::test]
async fn a_member_is_dialed_by_its_cards_relay_without_a_dht_lookup() {
    let relay = local_relay().await;
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let backends = [
        net.apart(0, Some(&relay)).await,
        net.apart(1, Some(&relay)).await,
    ];
    let group = net.found(&[0, 1]).await;
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.go_on(35).await;
    assert!(net.with(0).await.is_empty(), "there is another way");

    let url = relay.url.as_str();
    let card = net.store(1).group_card(group, WALL + 1, url).await.unwrap();
    net.change(0, group, &card).await;
    let store = net.store(0);
    store
        .group_take(group, net.id(1), &card, WALL)
        .await
        .unwrap();
    net.pass_until(async || net.with(0).await == BTreeSet::from([1]))
        .await;
    // The first dial after the next start goes there too, whatever the card says then.
    let kept = net.store(0).device_relays().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].1, url);
    // Neither did the one that was dialed look the other one up.
    assert_eq!(net.lookups(&backends[0], 1), 0);
    assert_eq!(net.lookups(&backends[1], 0), 0);
}

/// 16 devices of two groups and 16 of contacts fill the 32 places.
#[tokio::test(flavor = "multi_thread")]
async fn a_contacts_session_is_never_pushed_out_by_a_group() {
    let cores: Vec<usize> = (0..34).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let net = GroupNet::new(&people).await;
    let contacts = 17..34;
    for n in contacts.clone() {
        net.befriended(0, n).await;
        net.befriended(n, 0).await;
    }
    net.crowded(1..9).await;
    net.crowded(9..17).await;
    for n in 17..33 {
        net.link(n, 0).await;
    }
    assert_eq!(net.with(0).await.len(), 32);

    net.link(33, 0).await;
    let left = net.with(0).await;
    assert_eq!(left.len(), 32);
    assert!(contacts.clone().all(|n| left.contains(&n)));
    let gone: Vec<_> = (1..17).filter(|n| !left.contains(n)).collect();
    let [gone] = gone[..] else {
        panic!("{gone:?} went")
    };

    // Its group has only 7 sessions now and there is a place again, but neither of the two calls the
    // other at once.
    link(net.core(0), net.core(gone)).await;
    net.cut(0, 17).await;
    let seed = 100 + gone as u8;
    let before = (net.dials(0, seed), net.dials(gone, 100));
    for n in [0, gone] {
        let account = &net.core(n).account;
        account.group_test_dials(true).await.unwrap();
    }
    net.pass(10).await;
    assert_eq!((net.dials(0, seed), net.dials(gone, 100)), before);
    net.pass_until(async || net.with(0).await.contains(&gone))
        .await;
}

impl GroupNet {
    /// Dials the first core. Whether both have a session some seconds later.
    async fn gets_in(&self, n: usize) -> bool {
        link(self.core(n), self.core(0)).await;
        let (to, account) = (self.id(0), &self.core(n).account);
        let dialed = account.mls_test_dial(to.peer, to.installation);
        assert!(dialed.await.unwrap());
        self.go_on(5).await;
        self.linked(n, 0).await
    }
}

/// The devices of 32 contacts fill the 32 places of a device of the user, who has another one (33).
/// 12 of them are in one group. There is one more contact (34), and the first one has a second device
/// (35).
#[tokio::test(flavor = "multi_thread")]
async fn a_surplus_contact_leaves_its_place_to_who_has_none() {
    let mut people: Vec<Vec<usize>> = (0..33).map(|n| vec![n]).collect();
    people[0].push(33);
    people[1].push(35);
    people.push(vec![34]);
    let people: Vec<_> = people.iter().map(Vec::as_slice).collect();
    let net = GroupNet::new(&people).await;
    let contacts = 1..33;
    for n in contacts.clone().chain([34]) {
        net.befriended(0, n).await;
        net.befriended(n, 0).await;
    }
    net.befriended(35, 0).await;
    net.crowded(1..13).await;
    for n in 13..33 {
        net.link(n, 0).await;
    }
    let sessions = async || {
        let (_, sessions) = net.core(0).account.mls_test_sessions().await.unwrap();
        sessions
    };
    assert_eq!(sessions().await.len(), 32);

    assert!(net.gets_in(33).await, "the user's own device has no place");
    assert!(net.gets_in(34).await, "a contact without a session has none");
    for n in 13..33 {
        assert!(net.sees(0, n).await, "a contact without a group lost its place");
    }
    let before = sessions().await;
    assert_eq!(before.len(), 32);
    assert!(net.sees(0, 1).await);
    assert!(!net.gets_in(35).await, "a contact took a second place");
    assert_eq!(sessions().await, before);
}

/// One contact's device (9) is in a group that has 9 sessions. The others are each in one that has no
/// more than 8.
#[tokio::test(flavor = "multi_thread")]
async fn a_contact_that_is_needed_or_busy_keeps_its_place() {
    let mut people: Vec<Vec<usize>> = (0..33).map(|n| vec![n]).collect();
    people[0].push(33);
    let people: Vec<_> = people.iter().map(Vec::as_slice).collect();
    let net = GroupNet::new(&people).await;
    for n in 1..33 {
        net.befriended(0, n).await;
        net.befriended(n, 0).await;
        net.link(n, 0).await;
    }
    for group in [1..10, 1..9, 10..18, 18..26, 26..33] {
        net.found(&Vec::from_iter([0].into_iter().chain(group))).await;
    }
    net.settle().await;
    // This device did not answer the text of 9 yet.
    let account = &net.core(0).account;
    let point = chat_core::account::MessagePoint::Response;
    let mut pause = account.message_test_pause(point).await.unwrap();
    send(net.core(9), net.core(0), 1, "hi").await;
    {
        let mut entered = std::pin::pin!(pause.wait_entered());
        net.until(async || {
            net.advance(100);
            let entered = tokio::time::timeout(Duration::from_millis(30), &mut entered);
            entered.await.is_ok()
        })
        .await;
    }
    assert!(!net.gets_in(33).await, "somebody lost a place");
    pause.release();
    net.settle().await;
    let (to, account) = (net.id(0), &net.core(33).account);
    let dialed = account.mls_test_dial(to.peer, to.installation);
    assert!(dialed.await.unwrap());
    net.until(async || net.linked(33, 0).await).await;
    let left = net.with(0).await;
    let gone: Vec<_> = (1..34).filter(|n| !left.contains(n)).collect();
    assert_eq!(gone, [9]);
}

/// A group without a session gets one also when others have all the places for groups.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_group_gets_a_place_from_one_with_many() {
    let cores: Vec<usize> = (0..19).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let net = GroupNet::new(&people).await;
    let first = net.crowded(1..17).await;
    // One more of the same group has no place.
    net.admit(first, 0, &[17]).await;
    net.reread(first, &[0, 17]).await;
    link(net.core(17), net.core(0)).await;
    let (to, account) = (net.id(0), &net.core(17).account);
    let dialed = account.mls_test_dial(to.peer, to.installation);
    assert!(dialed.await.unwrap());
    net.go_on(5).await;
    let full = net.with(0).await;
    assert_eq!(full, (1..17).collect());

    let second = net.found(&[0, 18]).await;
    net.core(0).route(net.core(18)).await;
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.pass_until(async || net.with(0).await.contains(&18))
        .await;
    net.go_on(40).await;
    let now = net.with(0).await;
    assert_eq!(now.len(), 16);
    assert!(now.contains(&18));
    net.say(18, second, "hello").await;
    net.settle().await;
    assert_eq!(net.texts(0, second).await, ["hello"]);
}

/// Between a contact's new account record and the user's confirmation a session carries the groups and
/// nothing else, whoever asks.
#[tokio::test]
async fn a_contact_with_an_unconfirmed_record_has_a_session_for_groups_only() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    net.tell(0, 1, 1).await;
    net.tell(1, 0, 2).await;
    net.dial_freely(&[0, 1]).await;

    let linked = record(2, &[101, 150], 1);
    publish(&net.backend, 2, &linked);
    net.renew(1).await;
    let person = net.id(1).peer;
    let account = &net.core(0).account;
    assert!(account.refresh_record(person).await.is_err());
    let linked = net.backend.packets.lock().unwrap()[&person].clone();
    net.pass_until(async || net.with(0).await.contains(&1) && net.with(1).await.contains(&0))
        .await;
    assert!(!net.sees(0, 1).await, "it carries 1:1");
    for (from, to) in [(0, 1), (1, 0)] {
        let body = format!("from {from}");
        net.say(from, group, &body).await;
        net.pass_until(async || net.texts(to, group).await.contains(&body))
            .await;
    }

    let keys = [
        send(net.core(0), net.core(1), 3, "to the contact")
            .await
            .key,
        send(net.core(1), net.core(0), 4, "from the contact")
            .await
            .key,
    ];
    let ask = async |body: Vec<u8>| {
        let account = &net.core(1).account;
        opened(&account.group_test_exchange(net.id(0), body).await.unwrap())
    };
    let query = MlsFrame::GroupQuery {
        conversation: direct,
    };
    for body in [envelope(16, &[0]), query.encode().to_vec()] {
        let (kind, inner) = ask(body).await;
        assert_eq!(kind, 17);
        assert!(MlsReply::decode(&inner).unwrap() == MlsReply::GroupsOnly);
    }
    net.go_on(60).await;
    for (n, key) in keys.into_iter().enumerate() {
        let state = delivery(net.core(n), key).await;
        assert!(!matches!(
            state,
            DeliveryState::Delivered | DeliveryState::Read
        ));
    }
    assert!(net.with(0).await.contains(&1));
    assert!(!net.sees(0, 1).await);

    let hash = chat_core::account::record_hash(&linked);
    account.confirm_remote_record(person, hash).await.unwrap();
    net.pass_until(async || {
        let mut all = net.linked(0, 1).await;
        for (n, key) in keys.into_iter().enumerate() {
            let state = delivery(net.core(n), key).await;
            all &= matches!(state, DeliveryState::Delivered | DeliveryState::Read);
        }
        all
    })
    .await;
}

/// The user of the phone (1) and the PC (2) has everybody else as a contact, and the account record
/// of these other devices changed. The user confirmed that on the phone, and not on the PC, which has
/// its sessions for the group alone. Theirs with the PC are older than the ones with the phone.
async fn confirmed_on_the_phone(contacts: &[usize], direct: bool) -> GroupNet {
    let people: [&[usize]; 2] = [contacts, &[1, 2]];
    let net = GroupNet::new(&people).await;
    let all: Vec<_> = (0..net.cores.len()).collect();
    net.found(&all).await;
    net.meet(0, 1).await;
    for n in contacts {
        net.link(*n, 2).await;
    }
    net.link(1, 2).await;
    if direct {
        net.direct(0, 1).await;
        net.tell(2, 0, 9).await;
    }
    let seeds: Vec<_> = contacts.iter().map(|n| net.cores[*n].seed).collect();
    let changed = record(1, &[&seeds[..], &[150]].concat(), 1);
    publish(&net.backend, 1, &changed);
    let person = net.id(0).peer;
    for n in contacts {
        net.renew(*n).await;
    }
    // Each of them made the record last longer. They all take the newest one.
    net.until(async || {
        let shown = net.backend.packets.lock().unwrap()[&person].clone();
        let shown = Some(chat_core::account::record_hash(&shown));
        let mut same = true;
        for n in contacts {
            let _ = net.core(*n).account.refresh_record(person).await;
            same &= net.core(*n).view().await.publication.accepted_hash == shown;
        }
        same
    })
    .await;
    let changed = net.backend.packets.lock().unwrap()[&person].clone();
    for n in [1, 2] {
        let account = &net.core(n).account;
        assert!(account.refresh_record(person).await.is_err());
    }
    for n in contacts {
        net.core(2).route(net.core(*n)).await;
    }
    let account = &net.core(2).account;
    account.group_test_dials(true).await.unwrap();
    let linked = BTreeSet::from_iter(contacts.iter().chain([&1]).copied());
    net.pass_until(async || net.with(2).await == linked).await;
    let hash = chat_core::account::record_hash(&changed);
    let account = &net.core(1).account;
    account.confirm_remote_record(person, hash).await.unwrap();
    net
}
async fn confirm(net: &GroupNet, n: usize, contact: usize) {
    let person = net.id(contact).peer;
    let signed = net.backend.packets.lock().unwrap()[&person].clone();
    let hash = chat_core::account::record_hash(&signed);
    let account = &net.core(n).account;
    account.confirm_remote_record(person, hash).await.unwrap();
}
fn arrived(state: DeliveryState) -> bool {
    matches!(state, DeliveryState::Delivered | DeliveryState::Read)
}

/// The user did not confirm a contact's new record on the PC. Whatever that contact sends goes to the
/// phone, whether that has a session already, and whether the two have a MLS group.
#[tokio::test]
async fn a_text_passes_over_a_device_that_waits_for_confirmation() {
    for (linked, direct) in [(true, true), (false, true), (true, false)] {
        let net = confirmed_on_the_phone(&[0], direct).await;
        if linked {
            net.link(0, 1).await;
        }
        let before = net.passed.get();
        let key = send(net.core(0), net.core(1), 1, "hi").await.key;
        net.pass_until(async || arrived(delivery(net.core(0), key).await))
            .await;
        let took = net.passed.get() - before;
        assert!(took <= 20_000, "{took} ms with {linked} and {direct}");
        assert!(message(net.core(1), key).await.is_some());
        assert!(net.with(2).await.contains(&0), "the PC has no session");
    }
}

/// A receipt is for the device that wrote the text, which is the PC. The phone takes it for that one.
#[tokio::test]
async fn a_receipt_passes_over_a_device_that_waits_for_confirmation() {
    let net = confirmed_on_the_phone(&[0], true).await;
    net.link(0, 1).await;
    let conversation = conversation(net.core(0), net.core(1)).await;
    let key = MessageKey {
        conversation,
        sender: net.id(2).peer,
        installation: net.id(2).installation,
        id: MessageId([9; 16]),
    };
    enable_read_sharing(net.core(0)).await;
    let messages = net.core(0).account.messages();
    messages.mark_read(conversation, vec![key]).await.unwrap();
    net.pass_until(async || {
        let read = delivery(net.core(2), key).await == DeliveryState::Read;
        read && receipt_jobs(net.core(0)).await == 0
    })
    .await;
}

/// The PC is the only device that is on. The text goes there soon after the user confirmed.
#[tokio::test]
async fn a_text_goes_to_the_only_device_when_that_confirms() {
    let mut net = confirmed_on_the_phone(&[0], true).await;
    net.stop(1).await;
    let key = send(net.core(0), net.core(2), 1, "hi").await.key;
    net.go_on(100).await;
    assert!(!arrived(delivery(net.core(0), key).await));
    assert!(net.with(2).await.contains(&0), "the PC has no session");
    let before = net.passed.get();
    confirm(&net, 2, 0).await;
    net.pass_until(async || arrived(delivery(net.core(0), key).await))
        .await;
    let took = net.passed.get() - before;
    assert!(took <= 10_000, "{took} ms");
}

/// The contact's mailbox (3) has a text that the contact's first device gave it.
#[tokio::test]
async fn a_mailbox_passes_over_a_device_that_waits_for_confirmation() {
    let mut net = confirmed_on_the_phone(&[0, 3], true).await;
    net.link(0, 3).await;
    net.stop(1).await;
    let mailbox = &net.core(3).account;
    mailbox.set_mailbox(true).await.unwrap();
    let store = net.store(0);
    store
        .mailbox_mark(net.id(3).installation, true, WALL)
        .await
        .unwrap();
    let person = net.core(2).peer;
    let messages = net.core(0).account.messages();
    let text = messages.send_text(person, MessageId([1; 16]), "hi".into());
    let key = text.await.unwrap().key;
    let given = net.core(0).account.mailbox_background().await.unwrap();
    assert_eq!(given, 1);
    let rows = async |net: &GroupNet| {
        let state = net.store(3).mailbox_state().await.unwrap();
        state.handoff_rows.len()
    };
    net.pass_until(async || rows(&net).await == 1).await;
    net.stop(0).await;
    net.start(1).await;
    net.link(3, 1).await;
    let before = net.passed.get();
    net.pass_until(async || rows(&net).await == 0).await;
    let took = net.passed.get() - before;
    assert!(took <= 40_000, "{took} ms");
    assert!(message(net.core(1), key).await.is_some());
}

/// The groups have a member's new record. What was proven under the old one ends.
#[tokio::test]
async fn a_changed_record_needs_a_new_proof() {
    for contact in [false, true] {
        let net = GroupNet::new(&[&[0], &[1, 2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        if contact {
            for (a, b) in [(0, 1), (1, 0), (2, 0)] {
                net.core(a)
                    .account
                    .contact_test_add(net.core(b).peer)
                    .await
                    .unwrap();
            }
        }
        for n in [1, 2] {
            net.link(0, n).await;
        }
        net.settle().await;
        assert_eq!(net.with(0).await, BTreeSet::from([1, 2]));

        // The second device is not that person's any more, and does not know it.
        let one = record(2, &[101], 1);
        let known = net.person(1).published(&one);
        net.change(0, group, &known.entry).await;
        net.reread(group, &[0]).await;
        net.pass_until(async || !net.with(0).await.contains(&2))
            .await;
        // For a contact the 1:1 session is as it was. The user hears of the record another way.
        assert_eq!(net.sees(0, 2).await, contact);
        assert_eq!(net.with(0).await.contains(&1), contact);
        if !contact {
            net.until(async || !net.sees(1, 0).await).await;
        }
        net.dial_freely(&[0, 1, 2]).await;
        net.go_on(40).await;
        assert!(!net.with(0).await.contains(&2));

        publish(&net.backend, 2, &one);
        net.renew(1).await;
        net.pass_until(async || net.with(0).await == BTreeSet::from([1]))
            .await;
        net.go_on(40).await;
        assert_eq!(net.with(0).await, BTreeSet::from([1]));
        if !contact {
            continue;
        }
        let person = net.id(1).peer;
        let signed = net.backend.packets.lock().unwrap()[&person].clone();
        let hash = chat_core::account::record_hash(&signed);
        let account = &net.core(0).account;
        account.confirm_remote_record(person, hash).await.unwrap();
        net.pass_until(async || net.sees(0, 1).await).await;
        // The revoked device goes on dialing, and its old record raises no doubt again.
        let dials = net.dials(2, 100);
        net.go_on(40).await;
        assert!(net.dials(2, 100) > dials);
        assert!(net.sees(0, 1).await);
    }
}

/// A member says all the time that 16 devices are on which nobody can reach. The honest member that
/// it does not name is dialed all the same, and the dials are no more than the network can take.
#[tokio::test]
async fn false_claims_do_not_keep_an_honest_member_out() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.phantoms(group, 160..200).await;
    net.link(0, 1).await;
    net.settle().await;
    let status = net.store(1).group_status(group).await.unwrap();
    let (epoch, tip) = *status.tip.commits.last().unwrap();
    let online = |from: u8| {
        let seeds = (from..from + 16).map(|seed| {
            let account = 100 + (seed - 160) / 5;
            TestPerson::of_account(account).device(seed)
        });
        seeds.collect::<Vec<_>>()
    };
    let claim = async |online| {
        let hello = GroupHello {
            group,
            tip,
            epoch,
            facts: status.facts,
            online,
        };
        let frame = GroupFrame::Hello(vec![hello]).encode();
        let account = &net.core(1).account;
        let reply = account.group_test_exchange(net.id(0), frame.to_vec()).await;
        assert_eq!(opened(&reply.unwrap()).0, 19);
    };
    claim(online(160)).await;
    net.core(0).route(net.core(2)).await;
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    let mut seconds = 0;
    while !net.with(0).await.contains(&2) {
        assert!(seconds < 120, "the honest member had no turn");
        net.go_on(1).await;
        seconds = net.passed.get() / 1_000;
        // Now it is these, now those.
        claim(online(160 + (seconds % 24) as u8)).await;
    }
    net.go_on(120).await;
    let dials: usize = (160..200).map(|seed| net.dials(0, seed)).sum();
    let most = 16 * (net.passed.get() / 30_000 + 1) as usize;
    assert!(dials <= most, "{dials} dials");
    assert_eq!(net.with(0).await, BTreeSet::from([1, 2]));
}

/// Both dial at the same time. One session stays, and nobody dials again.
#[tokio::test]
async fn dials_from_both_sides_leave_one_session() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    for n in [0, 1] {
        let account = &net.core(n).account;
        account.mls_test_hold_dials(true).await.unwrap();
    }
    net.dial_freely(&[0, 1]).await;
    net.pass(2).await;
    for n in [0, 1] {
        let account = &net.core(n).account;
        account.mls_test_hold_dials(false).await.unwrap();
    }
    net.pass_until(async || net.linked(0, 1).await).await;
    net.go_on(100).await;
    assert_eq!((net.dials(0, 101), net.dials(1, 100)), (1, 1));
    for n in [0, 1] {
        let (_, sessions) = net.core(n).account.mls_test_sessions().await.unwrap();
        assert_eq!(sessions.len(), 1);
    }
    net.say(0, group, "one way").await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["one way"]);
}

/// The group ends while a dial is out. No session comes of it, and nobody is dialed after that.
#[tokio::test]
async fn a_group_that_ends_during_a_dial_leaves_no_session() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let account = &net.core(0).account;
    account.mls_test_hold_dials(true).await.unwrap();
    net.core(0).route(net.core(1)).await;
    account.group_test_dials(true).await.unwrap();
    net.pass(1).await;

    let removal = net.person(0).remove(group, net.core(1).peer);
    net.change(0, group, &removal.entry).await;
    let made = net.store(0).group_commit(group, false, WALL).await;
    made.unwrap().unwrap();
    net.reread(group, &[0]).await;
    account.mls_test_hold_dials(false).await.unwrap();
    net.until(async || net.dials(0, 101) == 1).await;
    for _ in 0..60 {
        net.advance(1_000);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!net.sees(0, 1).await);
    }
    assert_eq!(net.dials(0, 101), 1);
}

/// After a start a phone dials first whom it had a session with before.
#[tokio::test]
async fn the_first_dial_after_a_start_goes_to_who_was_seen() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.phantoms(group, 160..200).await;
    let account = &net.core(0).account;
    net.link(0, 1).await;
    account.group_test_dials(true).await.unwrap();
    net.settle().await;
    net.stop(0).await;
    net.start(0).await;
    net.core(0).route(net.core(1)).await;
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    // No clock moves, so there is one round of dials.
    net.until(async || net.with(0).await.contains(&1)).await;
}

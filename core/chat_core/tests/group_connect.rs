#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Which devices of a group's members a device connects to, and what becomes of those sessions (M9
//! design 9.2).
include!("support/group_people.rs");
include!("support/local_relay.rs");

use chat_core::storage_fixture::MlsFrame;

use chat_core::account::{AccountPhase, GroupWant, InstallationId, group_targets};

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
        last: 0,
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

/// Each has one device of its own and one that is in all of them.
#[test]
fn the_group_that_waits_longest_is_first() {
    let waits = |last, own| GroupWant {
        last,
        ..want([own, 9], [])
    };
    let groups = [waits(300, 1), waits(100, 2), waits(200, 3)];
    // The one that two others share comes before those that only one has.
    let dialed = group_targets(&groups, &have([]), &BTreeMap::new(), 16);
    assert_eq!(dialed, devices([9, 1, 2, 3]));
    let alone = groups.iter().zip([1, 2, 3]).map(|(group, own)| GroupWant {
        members: devices([own]),
        online: BTreeSet::new(),
        last: group.last,
    });
    let alone = alone.collect::<Vec<_>>();
    let seen = BTreeMap::from([(numbered(1), 900)]);
    assert_eq!(group_targets(&alone, &have([]), &seen, 2), devices([2, 3]));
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
    /// The devices that `n` has a session with because it dialed them.
    async fn took(&self, n: usize) -> impl Iterator<Item = InstallationId> {
        let account = &self.core(n).account;
        let sessions = account.mls_test_sessions().await.unwrap().1;
        let dialed = sessions.into_iter().filter(|(_, dialed)| *dialed);
        dialed.map(|(device, _)| device)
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
        self.leap(seconds, 1).await;
    }
    /// The same, with this many seconds going by at once.
    async fn leap(&self, seconds: usize, step: usize) {
        for _ in 0..seconds / step {
            self.turn(step as u64 * 1_000).await;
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
    let mut took = vec![BTreeSet::new(); cores.len()];
    net.pass_until(async || {
        let mut all = true;
        for n in &cores {
            took[*n].extend(net.took(*n).await);
            all &= net.with(*n).await.len() >= 8;
        }
        all
    })
    .await;
    // A question that got no answer in 5 s of real time waits for the clock before it is asked again.
    net.settle_after(500).await;
    // Everybody dials only as long as its group lacks sessions. Only a dial that brought a session
    // counts. All twenty start in the same moment, and how many meet at one device depends on the
    // machine: it checks 4 strangers at once and closes the others as "account busy". Of two that dial
    // each other, one closes its dial.
    let mut all = 0;
    for n in &cores {
        took[*n].extend(net.took(*n).await);
        let dials = took[*n].len();
        assert!(dials <= 10, "{n} dialed {dials} that took it");
        all += dials;
    }
    assert!(all <= 8 * cores.len(), "{all} dials");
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

/// Only the record that is no good any more is looked up. If there is no better one, the next time is
/// 10 minutes later, and then each time twice as long up to a day.
#[tokio::test]
async fn a_record_without_a_good_successor_is_seldom_looked_up() {
    let mut net = GroupNet::new(&[&[0], &[1, 3], &[2]]).await;
    // The group has an older record of the second person than that person's devices.
    let seq = (NOW - 700) * 1_000_000;
    let current = net.records[&2].clone();
    let expired = packet(2, &[101, 103], 2, NOW - 700, NOW - 100, seq);
    net.records.insert(2, expired);
    let backend = net.apart(0, None).await;
    net.found(&[0, 1, 2, 3]).await;
    backend.packets.lock().unwrap().remove(&net.id(1).peer);
    for n in 1..4 {
        net.core(0).route(net.core(n)).await;
    }
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.pass_until(async || net.with(0).await == BTreeSet::from([2]))
        .await;
    net.leap(500, 5).await;
    assert_eq!(net.lookups(&backend, 1), 1);
    net.leap(3_000, 10).await;
    assert_eq!(net.lookups(&backend, 1), 3);
    net.leap(10 * 86_400, 1_800).await;
    let lookups = net.lookups(&backend, 1);
    assert!((12..=18).contains(&lookups), "{lookups} lookups");
    // The app goes to the background and comes back. That is no reason for another one.
    account.request_suspend();
    net.until(async || account.lifecycle_status() != 1).await;
    account.request_resume();
    net.until(async || account.lifecycle_status() != 1).await;
    net.starts_anew(0).await;
    net.leap(3_600, 60).await;
    assert_eq!(net.lookups(&backend, 1), lookups);

    publish(&backend, 2, &current);
    net.leap(86_400, 1_800).await;
    assert_eq!(net.lookups(&backend, 1), lookups + 1);
    assert_eq!(net.lookups(&backend, 2), 0);
    for n in 1..4 {
        net.core(0).route(net.core(n)).await;
    }
    net.pass_until(async || net.with(0).await == BTreeSet::from([1, 2, 3]))
        .await;
}

/// The last list of the contact (1) that the group has came from an app that renewed it by the clock, and is over.
/// The good renewal of another app has a lower number (M3 5.1). The group reaches the contact under that one.
#[tokio::test]
async fn a_group_goes_on_after_the_last_renewal_of_an_app_that_went_by_the_clock() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let good = net.records[&2].clone();
    let over = packet(2, &[101], 2, NOW - 700, NOW - 100, (NOW + 5) * 1_000_000);
    net.records.insert(2, over);
    net.befriended(0, 1).await;
    net.found(&[0, 1]).await;
    let account = &net.core(0).account;
    account.refresh_record(net.core(1).peer).await.unwrap();
    assert_eq!(accepted(&net, 0, 1).await, chat_core::account::record_hash(&good));
    net.core(0).route(net.core(1)).await;
    account.group_test_dials(true).await.unwrap();
    net.pass_until(async || net.with(0).await == BTreeSet::from([1])).await;
}

/// The record of another person (1) is no good any more. A lookup that fails says nothing about it,
/// so the next one is not later for that. Another network starts the waits over.
#[tokio::test]
async fn a_lookup_that_fails_does_not_make_the_next_one_later() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let seq = (NOW - 700) * 1_000_000;
    let expired = packet(2, &[101], 2, NOW - 700, NOW - 100, seq);
    net.records.insert(2, expired);
    let backend = net.apart(0, None).await;
    net.found(&[0, 1]).await;
    backend.packets.lock().unwrap().remove(&net.id(1).peer);
    backend.offline.store(true, Ordering::SeqCst);
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    // Every 10 minutes.
    net.leap(3_500, 10).await;
    assert_eq!(net.lookups(&backend, 1), 6);

    // The network answers now. The waits are 10, 20, 40 and 80 minutes.
    backend.offline.store(false, Ordering::SeqCst);
    net.leap(600 + 600 + 1_200 + 2_400, 10).await;
    assert_eq!(net.lookups(&backend, 1), 10);
    let network = net.core(0).slot.network().unwrap();
    network.simulate_address_change();
    net.leap(700, 10).await;
    assert_eq!(net.lookups(&backend, 1), 11);
}

/// A lookup brings no new record. The devices of that person rest as long as before.
#[tokio::test]
async fn a_lookup_without_a_new_record_ends_no_rest() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.found(&[0, 1]).await;
    let person = net.id(1).peer;
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    // After 0, 30, 90, 210, 450 and 930 seconds.
    net.leap(1_050, 10).await;
    let dials = net.dials(0, 101);
    let look_up = async || {
        let looked_up = || net.backend.looked_up.lock().unwrap().len();
        let before = looked_up();
        account.group_test_look_up(person).await.unwrap();
        net.until(async || looked_up() > before).await;
        net.leap(120, 5).await;
    };
    net.backend.offline.store(true, Ordering::SeqCst);
    look_up().await;
    net.backend.offline.store(false, Ordering::SeqCst);
    look_up().await;
    assert_eq!(net.dials(0, 101), dials);
    let newer = packet(2, &[101], 2, NOW + 1, NOW + 9_000, (NOW + 1) * 1_000_000);
    publish(&net.backend, 2, &newer);
    look_up().await;
    assert!(net.dials(0, 101) > dials);
}

/// A device that does not answer rests longer each time, up to 10 minutes. Another network and a good
/// session put an end to that.
#[tokio::test]
async fn a_device_that_does_not_answer_rests_longer() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.found(&[0, 1]).await;
    let dials = || net.dials(0, 101);
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    // After 0, 30 and 90 seconds.
    net.leap(120, 2).await;
    assert_eq!(dials(), 3);
    // After 210, 450 and 930, and then every 600.
    net.leap(3_600, 10).await;
    let before = dials();
    assert!((9..=11).contains(&before), "{before} dials");
    let network = net.core(0).slot.network().unwrap();
    network.simulate_address_change();
    // At once: the clock stands still, and by itself the next dial would come within 10 minutes.
    net.until(async || {
        net.turn(0).await;
        dials() > before
    })
    .await;
    net.leap(120, 2).await;
    assert!((3..=4).contains(&(dials() - before)));

    net.leap(1_200, 10).await;
    net.core(0).route(net.core(1)).await;
    net.pass_until(async || net.linked(0, 1).await).await;
    // A session is good once the groups have used it.
    net.settle().await;
    let before = dials();
    net.lose(0, 1).await;
    net.leap(40, 1).await;
    assert_eq!(dials(), before + 1);
}

/// A device with 8 sessions meets the one device that it has none with. That one stays, and the first
/// that came goes. Ten minutes later it has another turn.
#[tokio::test]
async fn a_new_device_replaces_the_first_that_came() {
    let cores: Vec<usize> = (0..10).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let net = GroupNet::new(&people).await;
    net.found(&cores).await;
    for n in 1..10 {
        net.core(0).route(net.core(n)).await;
    }
    for n in 1..9 {
        net.link(0, n).await;
    }
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.leap(570, 10).await;
    assert_eq!(net.with(0).await, (1..9).collect());
    net.leap(60, 5).await;
    net.settle().await;
    assert_eq!(net.with(0).await, (2..10).collect());
    net.leap(500, 10).await;
    assert_eq!(net.with(0).await, (2..10).collect());
    net.leap(120, 5).await;
    net.settle().await;
    let left = BTreeSet::from_iter([1].into_iter().chain(3..10));
    assert_eq!(net.with(0).await, left);
}

/// Two halves of a group have 9 devices each, and in a half everybody has a session with everybody. So
/// no device needs another session, and yet the halves find together.
#[tokio::test(flavor = "multi_thread")]
async fn two_halves_with_enough_sessions_each_find_together() {
    let cores: Vec<usize> = (0..18).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let net = GroupNet::new(&people).await;
    let group = net.found(&cores).await;
    for half in [0..9, 9..18] {
        for a in half.clone() {
            for b in a + 1..half.end {
                net.link(a, b).await;
            }
        }
    }
    net.dial_freely(&cores).await;
    let across = async || {
        let mut links = 0;
        for n in 0..9 {
            links += net.with(n).await.range(9..).count();
        }
        links
    };
    let dials = || {
        let all = cores
            .iter()
            .flat_map(|a| cores.iter().map(move |b| (*a, *b)));
        all.map(|(a, b)| net.dials(a, 100 + b as u8)).sum::<usize>()
    };
    let before = dials();
    net.leap(540, 10).await;
    assert_eq!((across().await, dials()), (0, before));
    net.leap(120, 5).await;
    assert!(across().await > 0, "the halves are still apart");
    // Each device dials one for that, and then those that lost their session by it.
    let most = before + 3 * cores.len();
    assert!(dials() <= most, "{} dials", dials() - before);
    net.go_on(60).await;
    for n in &cores {
        let links = net.with(*n).await.len();
        assert!((8..=16).contains(&links), "{n} has {links} sessions");
    }
    net.say(0, group, "for everyone").await;
    net.pass_until(async || {
        let mut all = true;
        for n in &cores {
            all &= net.texts(*n, group).await == ["for everyone"];
        }
        all
    })
    .await;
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
    net.names_relay(group, 1, 1, url).await;
    net.pass_until(async || net.with(0).await == BTreeSet::from([1]))
        .await;
    // The first dial after the next start goes there too, whatever the card says then.
    let kept = net.store(0).device_relays().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].1, url);
    // Neither did the one that was dialed look the other one up.
    assert_eq!(net.lookups(&backends[0], 1), 0);
    assert_eq!(net.lookups(&backends[1], 0), 0);

    // Now the card names one that is gone, and the one of the last session still does.
    net.names_relay(group, 1, 2, "https://localhost:1/").await;
    net.starts_anew(0).await;
    net.pass_until(async || net.with(0).await == BTreeSet::from([1]))
        .await;
}

impl GroupNet {
    /// The device of `n` made a card with this relay, and the first core has it.
    async fn names_relay(&self, group: GroupId, n: usize, step: u64, url: &str) {
        let (made, store) = (WALL + step, self.store(0));
        let card = self.store(n).group_card(group, made, url).await.unwrap();
        let taken = store.group_take(group, self.id(n), &card, made);
        taken.await.unwrap();
        self.reread(group, &[0]).await;
    }
    /// The core starts its network again, with an address lookup that knows nothing useful.
    async fn look_up_addresses(&self, n: usize, of: usize) {
        let network = self.core(n).slot.network().unwrap();
        let ticket = self.info(of).await.ticket.unwrap();
        network.address_lookup_for_test(&ticket).unwrap();
        self.starts_anew(n).await;
    }
    /// The core starts its network again, which remembers no address of anybody.
    async fn starts_anew(&self, n: usize) {
        let network = self.core(n).slot.network().unwrap();
        network.execute(NetworkOp::Stop).await.unwrap();
        network.execute(NetworkOp::Start).await.unwrap();
        self.is_online(n).await;
    }
    async fn is_online(&self, n: usize) {
        self.until(async || self.info(n).await.state == NetworkState::Online)
            .await;
    }
    async fn info(&self, n: usize) -> chat_core::NetworkInfo {
        let network = self.core(n).slot.network().unwrap();
        let NetworkReply::Info(info) = network.execute(NetworkOp::Info).await.unwrap() else {
            panic!()
        };
        info
    }
}

/// The card of a member names a relay. The network's address lookup, the DHT in the app, is asked for
/// a stranger's address only when nobody answers there.
#[tokio::test]
async fn the_first_dial_of_a_stranger_asks_nobody_for_the_address() {
    let relay = local_relay().await;
    for contact in [false, true] {
        let mut net = GroupNet::new(&[&[0], &[1]]).await;
        net.apart(0, Some(&relay)).await;
        if contact {
            net.befriended(0, 1).await;
        }
        let group = net.found(&[0, 1]).await;
        // The device is not at that relay.
        net.names_relay(group, 1, 1, relay.url.as_str()).await;
        net.look_up_addresses(0, 1).await;
        let asked = || {
            let network = net.core(0).slot.network().unwrap();
            let to = derive_device(Secret32::from([101; 32])).unwrap();
            network.address_lookups_for_test(to.transport_public_key())
        };
        let account = &net.core(0).account;
        account.group_test_dials(true).await.unwrap();
        net.pass_until(async || net.dials(0, 101) == 1).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(asked() > 0, contact);
        if !contact {
            net.pass_until(async || asked() > 0).await;
            assert_eq!(net.dials(0, 101), 2);
        }
    }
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

/// A member (1) opens connections that say nothing. They take no more places for incoming handshakes than
/// those of a stranger, so a contact (2) gets in. Another member (3) does not, and this device dials it.
#[tokio::test(flavor = "multi_thread")]
async fn silent_connections_of_a_member_leave_places_to_contacts() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    net.found(&[0, 1, 3]).await;
    net.befriended(0, 2).await;
    net.befriended(2, 0).await;
    let mut key = [0; 32];
    hkdf::Hkdf::<sha2::Sha256>::new(Some(b"ChatProject/device-keys/v1"), &[101; 32])
        .expand(b"transport-ed25519", &mut key)
        .unwrap();
    let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .secret_key(iroh::SecretKey::from_bytes(&key))
        .relay_mode(iroh::RelayMode::Disabled);
    let endpoint = endpoint.bind().await.unwrap();
    let ticket = net.info(0).await.ticket.unwrap();
    let ticket: iroh_tickets::endpoint::EndpointTicket = ticket.parse().unwrap();
    let mut silent = Vec::new();
    for _ in 0..8 {
        let to = ticket.endpoint_addr().clone();
        let conn = endpoint.connect(to, b"chatproject/account/1").await;
        silent.push(conn.unwrap());
    }
    assert!(net.gets_in(2).await, "a contact has no place");
    let refused = || silent.iter().filter(|c| c.close_reason().is_some()).count();
    net.until(async || refused() == 4).await;

    net.core(3).route(net.core(0)).await;
    let (to, account) = (net.id(0), &net.core(3).account);
    assert!(account.mls_test_dial(to.peer, to.installation).await.unwrap());
    net.until(async || !net.is_dialing(3, 0).await).await;
    assert!(!net.sees(0, 3).await);
    net.core(0).route(net.core(3)).await;
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.pass_until(async || net.linked(0, 3).await).await;
    assert_eq!(refused(), 4, "the others are still there");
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
    assert!(
        net.gets_in(34).await,
        "a contact without a session has none"
    );
    for n in 13..33 {
        assert!(
            net.sees(0, n).await,
            "a contact without a group lost its place"
        );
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
        net.found(&Vec::from_iter([0].into_iter().chain(group)))
            .await;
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

impl GroupNet {
    /// The first core dials by itself, and has a group with each of the others alone.
    async fn pairs(&self) -> BTreeMap<usize, GroupId> {
        let mut groups = BTreeMap::new();
        for n in 1..self.cores.len() {
            groups.insert(n, self.found(&[0, n]).await);
            self.core(0).route(self.core(n)).await;
        }
        let account = &self.core(0).account;
        account.group_test_dials(true).await.unwrap();
        groups
    }
    /// The cores that the first one has a session with at some time in so many seconds.
    async fn meets(&self, seconds: usize) -> BTreeSet<usize> {
        let mut met = BTreeSet::new();
        for _ in 0..seconds / 5 {
            self.leap(5, 5).await;
            met.extend(self.with(0).await);
        }
        met
    }
    fn dials_to_all(&self) -> Vec<usize> {
        let others = 1..self.cores.len();
        others.map(|n| self.dials(0, 100 + n as u8)).collect()
    }
}

/// A device has 18 groups, each with one other device, and 16 places for them. The first one to come
/// never ends what it gives.
#[tokio::test(flavor = "multi_thread")]
async fn groups_without_a_session_take_turns_with_those_that_have_one() {
    let cores: Vec<usize> = (0..19).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let net = GroupNet::new(&people).await;
    let account = &net.core(1).account;
    account.group_test_endless(true).await.unwrap();
    net.found(&[0, 1]).await;
    net.link(0, 1).await;
    let groups = net.pairs().await;
    net.pass_until(async || net.with(0).await.len() == 16).await;
    net.pass(5).await;
    let first = net.with(0).await;
    let without: Vec<_> = (1..19).filter(|n| !first.contains(n)).collect();
    // Not before the time.
    assert_eq!(net.meets(560).await, first);
    let met = net.meets(100).await;
    assert_eq!(met, (1..19).collect(), "{without:?} had none");
    for n in &without {
        net.say(*n, groups[n], "hello").await;
        net.pass_until(async || net.texts(0, groups[n]).await == ["hello"])
            .await;
    }
    // From now on two of them change every 10 minutes, and each of these is dialed.
    let before = net.dials_to_all();
    for _ in 0..24 {
        net.leap(100, 10).await;
        let now = net.with(0).await;
        assert!(now.contains(&1) && now.len() <= 16, "{now:?}");
    }
    let after = net.dials_to_all().into_iter().zip(before);
    let dials: usize = after.map(|(after, before)| after - before).sum();
    assert!((6..=12).contains(&dials), "{dials} dials");
}

/// The same when the other device dials: it gets the place of the one that came first, and has none
/// before the time.
#[tokio::test(flavor = "multi_thread")]
async fn whoever_waited_long_is_let_in() {
    let cores: Vec<usize> = (0..18).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let net = GroupNet::new(&people).await;
    for n in 1..18 {
        net.found(&[0, n]).await;
    }
    for n in 1..17 {
        net.link(n, 0).await;
    }
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.leap(300, 10).await;
    net.core(17).route(net.core(0)).await;
    let (to, account) = (net.id(0), &net.core(17).account);
    assert!(account.mls_test_dial(to.peer, to.installation).await.unwrap());
    net.go_on(5).await;
    assert_eq!(net.with(0).await, (1..17).collect());
    net.leap(300, 10).await;
    assert!(net.gets_in(17).await);
    assert_eq!(net.with(0).await, (2..18).collect());
}

/// Contacts have no places that are only for groups, and nobody loses one.
#[tokio::test(flavor = "multi_thread")]
async fn eighteen_groups_with_a_contact_each_all_have_a_session() {
    let cores: Vec<usize> = (0..19).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let net = GroupNet::new(&people).await;
    for n in 1..19 {
        net.befriended(0, n).await;
        net.befriended(n, 0).await;
    }
    net.pairs().await;
    net.leap(700, 10).await;
    assert_eq!(net.with(0).await, (1..19).collect());
}

/// The groups dialed contacts until no session was left, and each of these is the only one of its group.
/// The user's own second device (33) and one more contact (34) still have a place.
#[tokio::test(flavor = "multi_thread")]
async fn contacts_that_only_the_groups_dialed_make_room_for_1_to_1() {
    let mut people: Vec<Vec<usize>> = (0..35).filter(|n| *n != 33).map(|n| vec![n]).collect();
    people[0].push(33);
    let people: Vec<_> = people.iter().map(Vec::as_slice).collect();
    let net = GroupNet::new(&people).await;
    for n in (1..33).chain([34]) {
        net.befriended(0, n).await;
        net.befriended(n, 0).await;
    }
    for n in 1..33 {
        net.found(&[0, n]).await;
        net.core(0).route(net.core(n)).await;
    }
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.leap(1_500, 10).await;
    assert_eq!(net.with(0).await, (1..33).collect());
    assert!(net.gets_in(33).await, "the user's own device has no place");
    // All groups just told the others of that device, and nobody goes within 10 s of a word.
    net.leap(20, 10).await;
    assert!(net.gets_in(34).await, "a contact has no place");
    assert_eq!(net.with(0).await.intersection(&(1..33).collect()).count(), 30);
}

/// 16 of its 17 groups have a session. In the other one nobody can be reached.
#[tokio::test(flavor = "multi_thread")]
async fn a_group_that_nobody_answers_in_takes_no_place() {
    let cores: Vec<usize> = (0..18).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let mut net = GroupNet::new(&people).await;
    net.pairs().await;
    net.stop(17).await;
    net.pass_until(async || net.with(0).await.len() == 16).await;
    let before = net.dials_to_all();
    assert_eq!(net.meets(1_900).await, (1..17).collect());
    let after = net.dials_to_all();
    assert_eq!(after[..16], before[..16]);
    assert!(after[16] - before[16] <= 7, "{after:?}");
}

/// The app is never on for as long as a place is kept. Whoever had none is first the next time.
#[tokio::test(flavor = "multi_thread")]
async fn the_groups_that_had_no_session_are_first_after_a_start() {
    let cores: Vec<usize> = (0..25).collect();
    let people: Vec<_> = cores.chunks(1).collect();
    let mut net = GroupNet::new(&people).await;
    net.pairs().await;
    net.pass_until(async || net.with(0).await.len() == 16).await;
    let first = net.with(0).await;
    net.stop(0).await;
    net.open(0).await;
    for n in 1..25 {
        net.core(0).route(net.core(n)).await;
    }
    let account = &net.core(0).account;
    account.group_test_dials(true).await.unwrap();
    net.pass_until(async || net.with(0).await.len() == 16).await;
    let mut met = net.with(0).await;
    assert!((1..25).all(|n| first.contains(&n) || met.contains(&n)), "{first:?} {met:?}");
    met.extend(first);
    assert_eq!(met.len(), 24);
}

impl GroupNet {
    /// The user of `n` confirms a record of this contact with the same devices and another generation.
    /// So the one that the contact's devices go by is for that user to look at, once it is newer.
    async fn confirms_another_generation(&self, n: usize, contact: usize) {
        let account = self.cores[contact].account;
        let own = self.cores.iter().filter(|core| core.account == account);
        let own: Vec<_> = own.map(|core| core.seed).collect();
        publish(&self.backend, account, &recovered(account, &own, 1));
        self.confirm_shown(&self.backend, n, contact).await;
        publish(&self.backend, account, &self.records[&account]);
    }
    async fn confirm_shown(&self, network: &Backend, n: usize, contact: usize) {
        let (account, person) = (&self.core(n).account, self.id(contact).peer);
        assert!(account.refresh_record(person).await.is_err());
        let shown = network.packets.lock().unwrap()[&person].clone();
        let hash = chat_core::account::record_hash(&shown);
        account.confirm_remote_record(person, hash).await.unwrap();
    }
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

    net.confirms_another_generation(0, 1).await;
    let linked = record(2, &[101, 150], 2);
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

/// The user of the phone (1) and the PC (2) has everybody else as a contact, whose account has
/// another generation now. The user confirmed that on the phone, and not on the PC, which has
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
    for n in [1, 2] {
        net.confirms_another_generation(n, 0).await;
    }
    let changed = record(1, &[&seeds[..], &[150]].concat(), 2);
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

/// The tries of the text are minutes apart by now. It goes to the PC as soon as that is back, which is
/// first, and the phone gets it right after that.
#[tokio::test]
async fn a_refusal_costs_an_old_text_no_further_wait() {
    let mut net = confirmed_on_the_phone(&[0], true).await;
    for n in 0..3 {
        net.stop(n).await;
    }
    // It has no address to try, so each try ends at once.
    net.start(0).await;
    let person = net.id(1).peer;
    let messages = net.core(0).account.messages();
    let text = messages.send_text(person, MessageId([1; 16]), "hi".into());
    let key = text.await.unwrap().key;
    net.until(async || {
        net.advance(5_000);
        let row = net.store(0).message_facts(key).await.unwrap().retry;
        row.unwrap().1 >= 256_000
    })
    .await;
    let before = net.passed.get();
    for n in [2, 1] {
        net.start(n).await;
    }
    net.core(2).route(net.core(0)).await;
    let account = &net.core(2).account;
    account.group_test_dials(true).await.unwrap();
    net.until(async || net.with(2).await.contains(&0)).await;
    net.link(0, 1).await;
    net.pass_until(async || arrived(delivery(net.core(0), key).await))
        .await;
    let took = net.passed.get() - before;
    assert!(took <= 20_000, "{took} ms");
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
    net.go_on(5).await;
    let dials = net.dials(0, 102);
    net.go_on(100).await;
    assert_eq!(net.dials(0, 102), dials, "it dials a device that refuses");
    assert!(!arrived(delivery(net.core(0), key).await));
    assert!(net.with(2).await.contains(&0), "the PC has no session");
    let before = net.passed.get();
    confirm(&net, 2, 0).await;
    net.pass_until(async || arrived(delivery(net.core(0), key).await))
        .await;
    let took = net.passed.get() - before;
    assert!(took <= 10_000, "{took} ms");
}

/// The PC refuses 1:1, and then one of the two gives its place to another device. That is no reason to
/// dial at once.
#[tokio::test]
async fn a_refusing_device_that_gives_up_its_place_rests() {
    for (from, to) in [(0, 2), (2, 0)] {
        let mut net = confirmed_on_the_phone(&[0], true).await;
        net.stop(1).await;
        let account = &net.core(2).account;
        account.group_test_dials(false).await.unwrap();
        let key = send(net.core(0), net.core(2), 1, "hi").await.key;
        net.go_on(40).await;
        // The text's dial of the phone, which is off, ends after 8 s of real time, and then the text
        // dials the PC. It may not do so while the test counts.
        net.core(0).account.messages().cancel_send(key).await.unwrap();
        let dials = net.dials(0, 102);
        let account = &net.core(from).account;
        account.group_test_send_away(net.id(to)).await.unwrap();
        net.until(async || !net.with(0).await.contains(&2)).await;
        // Less than the 5 s after which the text has its next try.
        for _ in 0..3 {
            net.turn(1_000).await;
            net.settle().await;
        }
        assert_eq!(net.dials(0, 102), dials, "sent away by {from}");
        assert!(!net.with(0).await.contains(&2));
    }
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
        // A contact's newer list counts for 1:1 too, also if only the group has it.
        assert!(!net.sees(0, 2).await);
        assert!(!net.with(0).await.contains(&1));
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
        net.pass_until(async || net.sees(0, 1).await).await;
        // The removed device dials again, and its old record raises no doubt.
        let (dials, to) = (net.dials(2, 100), net.id(0));
        let dialed = net.core(2).account.mls_test_dial(to.peer, to.installation);
        assert!(dialed.await.unwrap());
        net.pass_until(async || net.dials(2, 100) > dials).await;
        net.go_on(5).await;
        assert!(!net.sees(0, 2).await);
        assert!(net.sees(0, 1).await);
    }
}

/// A contact's device shows a record of another generation that is newer than what the user confirmed,
/// and older than the one that the group has. The user hears of it.
#[tokio::test]
async fn a_change_is_told_also_when_the_group_knows_a_newer_one() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let backend = net.apart(0, None).await;
    let group = net.found(&[0, 1]).await;
    net.meet(0, 1).await;
    publish(&backend, 2, &recovered(2, &[101], 1));
    net.confirm_shown(&backend, 0, 1).await;
    // A lookup brings no record, so only the device itself can show the change.
    backend.packets.lock().unwrap().remove(&net.id(1).peer);
    let later = net.person(1).published(&record(2, &[101, 150, 151], 100));
    net.change(0, group, &later.entry).await;
    net.reread(group, &[0]).await;
    let conflict = async || {
        let view = net.core(0).view().await;
        view.remote_records[0].conflict.clone()
    };
    assert!(conflict().await.is_none());

    // From here on the device may show the change by itself.
    publish(&net.backend, 2, &record(2, &[101, 150], 2));
    net.renew(1).await;
    net.lose(0, 1).await;
    let to = net.id(0);
    let account = &net.core(1).account;
    let dialed = account.mls_test_dial(to.peer, to.installation);
    assert!(dialed.await.unwrap());
    net.pass_until(async || conflict().await.is_some()).await;
    assert_eq!(conflict().await.unwrap().devices.len(), 2);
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
        net.turn(1_000).await;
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

/// 0, a contact of the other two, founded a group with them. The two do not know each other, and every
/// device dials by itself all the time.
async fn three_that_dial() -> (GroupNet, GroupId) {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    net.dial_freely(&[0, 1, 2]).await;
    let group = net.create(0, &[1, 2]).await;
    for n in [1, 2] {
        let key = net.invite_at(n, 0).await;
        net.accept(n, key).await;
    }
    net.all_in(group, &[0, 1, 2]).await;
    (net, group)
}

#[tokio::test]
async fn whoever_joins_gets_sessions_with_strangers() {
    let (mut net, group) = three_that_dial().await;
    net.pass_until(async || net.with(1).await.contains(&2) && net.with(2).await.contains(&1))
        .await;
    net.settle_after(500).await;
    net.stop(0).await;
    net.say(1, group, "without the founder").await;
    net.pass_until(async || net.texts(2, group).await == ["without the founder"])
        .await;
}

#[tokio::test]
async fn whoever_left_is_not_dialed_any_more() {
    let (net, group) = three_that_dial().await;
    net.pass_until(async || net.with(1).await.contains(&2))
        .await;
    let groups = net.core(2).account.groups();
    groups.leave(group).await.unwrap();
    net.pass_until(async || {
        let left = net.phase(2, group).await == Some(GroupPhase::Left);
        left && net.leaves(1, group).await.len() == 2
    })
    .await;
    net.pass_until(async || !net.with(1).await.contains(&2) && !net.with(2).await.contains(&1))
        .await;
    let dials = || (net.dials(1, 102), net.dials(2, 101));
    let before = dials();
    net.leap(1_500, 5).await;
    assert_eq!(dials(), before);
    assert!(!net.with(1).await.contains(&2) && !net.with(2).await.contains(&1));
}

/// A device cannot read the state of its group any more, and nobody has a session with it.
#[tokio::test]
async fn whoever_lost_its_keys_comes_back_by_its_own_dials() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.settle().await;
    net.store(2).group_lose_keys(group).await.unwrap();
    let made = net.store(0).group_renew(group, WALL).await.unwrap();
    net.spread(0, group, &made.unwrap().entries).await;
    net.settle().await;
    net.dial_freely(&[0, 1, 2]).await;
    let tip = async |n: usize| {
        let status = net.store(n).group_status(group).await.unwrap();
        *status.tip.commits.last().unwrap()
    };
    let lost = tip(2).await;
    net.pass_until(async || {
        let now = [tip(0).await, tip(1).await, tip(2).await];
        now[2] != lost && now.iter().all(|tip| *tip == now[0])
    })
    .await;
    assert!(net.leaves(0, group).await.contains(&net.id(2)));
    net.say(0, group, "again").await;
    net.pass_until(async || net.texts(2, group).await == ["again"])
        .await;
}

/// The hash of the record that `n` goes by for the person of `other`.
async fn accepted(net: &GroupNet, n: usize, other: usize) -> [u8; 32] {
    let records = net.core(n).view().await.remote_records.into_iter();
    let mut of = records.filter(|record| record.peer == net.id(other).peer);
    of.next().unwrap().accepted_hash
}

/// The lost phone (2) signed its old list again before the contact (0) heard that it is revoked, so the
/// shorter list is the older one of the two. The 1:1 texts go to the PC (1) only.
#[tokio::test]
async fn a_contacts_revoked_phone_gets_no_text_under_a_newer_old_list() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    let group = net.found(&[0, 1, 2]).await;
    net.direct(0, 1).await;
    let person = net.id(1).peer;
    let old = record(2, &[101, 102], 5);
    publish(&net.backend, 2, &old);
    net.core(0).account.refresh_record(person).await.unwrap();
    net.link(0, 2).await;
    net.settle().await;
    net.stop(1).await;
    assert!(net.sees(0, 2).await);

    let shorter = record(2, &[101], 1);
    publish(&net.backend, 2, &shorter);
    let known = [net.person(1).revoke(102, NOW), net.person(1).published(&shorter)];
    for known in &known {
        net.change(0, group, &known.entry).await;
    }
    net.reread(group, &[0]).await;
    net.until(async || !net.sees(0, 2).await).await;
    net.core(0).account.refresh_record(person).await.unwrap();
    assert_eq!(accepted(&net, 0, 1).await, chat_core::account::record_hash(&old));
    // Both are devices of the same person.
    let key = send(net.core(0), net.core(2), 1, "secret after the revoke").await.key;
    for (from, to) in [(0, 2), (2, 0)] {
        let to = net.id(to);
        let _ = net.core(from).account.mls_test_dial(to.peer, to.installation).await.unwrap();
        net.go_on(10).await;
        assert!(!net.sees(0, 2).await);
    }
    assert!(message(net.core(2), key).await.is_none());
    let state = delivery(net.core(0), key).await;
    assert!(!matches!(state, DeliveryState::Delivered | DeliveryState::Blocked));

    // For the PC the list with both is only a renewal.
    publish(&net.backend, 2, &old);
    net.stop(2).await;
    net.start(1).await;
    net.link(0, 1).await;
    net.pass_until(async || message(net.core(1), key).await.is_some()).await;
}

/// The contact (1) revoked the phone (2), whose newer list still names it. This person (0) heard of that
/// in a group and left it since. The phone gets no 1:1 text all the same, also after a restart, until
/// this person lets it in again.
#[tokio::test]
async fn a_revoke_outlives_the_group_that_told_of_it() {
    let mut net = GroupNet::new(&[&[0], &[1, 2], &[3]]).await;
    net.meet(0, 1).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.direct(0, 1).await;
    let person = net.id(1).peer;
    let old = record(2, &[101, 102], 5);
    publish(&net.backend, 2, &old);
    net.core(0).account.refresh_record(person).await.unwrap();
    net.stop(1).await;
    let revoke = net.person(1).revoke(102, NOW);
    net.change(0, group, &revoke.entry).await;
    net.reread(group, &[0]).await;
    net.link(0, 3).await;
    net.core(0).account.groups().leave(group).await.unwrap();
    net.pass_until(async || net.phase(0, group).await == Some(GroupPhase::Left))
        .await;

    for restart in [false, true] {
        if restart {
            net.stop(0).await;
            net.start(0).await;
        }
        assert_eq!(
            accepted(&net, 0, 1).await,
            chat_core::account::record_hash(&old)
        );
        let key = send(net.core(0), net.core(2), u8::from(restart), "secret")
            .await
            .key;
        for (from, to) in [(0, 2), (2, 0)] {
            let to = net.id(to);
            let _ = net
                .core(from)
                .account
                .mls_test_dial(to.peer, to.installation)
                .await
                .unwrap();
            net.go_on(10).await;
            assert!(!net.sees(0, 2).await, "{restart}");
        }
        assert!(message(net.core(2), key).await.is_none(), "{restart}");
        let state = delivery(net.core(0), key).await;
        assert!(!matches!(
            state,
            DeliveryState::Delivered | DeliveryState::Blocked
        ));
    }

    // It signs its list again. Now that is for this person to look at.
    let again = record(2, &[101, 102], 6);
    publish(&net.backend, 2, &again);
    let account = &net.core(0).account;
    assert!(account.refresh_record(person).await.is_err());
    account
        .confirm_remote_record(person, chat_core::account::record_hash(&again))
        .await
        .unwrap();
    net.link(0, 2).await;
    let key = send(net.core(0), net.core(2), 9, "to a phone that is in again")
        .await
        .key;
    net.pass_until(async || message(net.core(2), key).await.is_some())
        .await;
}

/// The same if the person of the phone (2) became a contact only after the revoke, just before the
/// founder (0) took that person out of the group, which then knows none of the person's devices.
#[tokio::test]
async fn a_revoke_from_before_the_contact_outlives_the_group() {
    for revoked in [false, true] {
        let net = GroupNet::new(&[&[0], &[1, 2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        if revoked {
            let revoke = net.person(2).revoke(102, NOW);
            net.change(0, group, &revoke.entry).await;
            net.reread(group, &[0]).await;
        }
        let account = &net.core(0).account;
        net.core(2)
            .account
            .contact_test_add(net.id(0).peer)
            .await
            .unwrap();
        account.contact_test_add(net.id(2).peer).await.unwrap();
        account
            .groups()
            .remove(group, net.id(2).peer)
            .await
            .unwrap();
        net.settle().await;

        let key = send(net.core(0), net.core(2), 1, "secret").await.key;
        link(net.core(0), net.core(2)).await;
        let to = net.id(2);
        let _ = net
            .core(0)
            .account
            .mls_test_dial(to.peer, to.installation)
            .await
            .unwrap();
        net.go_on(10).await;
        assert_eq!(net.sees(0, 2).await, !revoked);
        assert_eq!(message(net.core(2), key).await.is_none(), revoked);
    }
}

/// One group knows that the contact (1) revoked the phone (2), and another one only has the list that the
/// phone signed later, without the PC. Whichever is read first at a start, that list does not count.
#[tokio::test]
async fn a_revoke_counts_at_the_start_whichever_group_has_it() {
    for first in [true, false] {
        let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
        net.meet(0, 1).await;
        let good = accepted(&net, 0, 1).await;
        let mut groups = [net.found(&[0, 1, 2]).await, net.found(&[0, 1, 2]).await];
        groups.sort_by_key(|group| group.0);
        if !first {
            groups.reverse();
        }
        net.settle().await;
        for n in [1, 2] {
            net.stop(n).await;
        }
        let (person, signed) = (net.person(1), record(2, &[102], 5));
        let revoke = person.revoke(102, NOW);
        net.change(0, groups[0], &revoke.entry).await;
        net.change(0, groups[1], &person.published(&signed).entry).await;
        net.stop(0).await;
        net.start(0).await;
        net.go_on(5).await;
        assert_eq!(accepted(&net, 0, 1).await, good, "{first}");
    }
}

const DAYS_8: u64 = 8 * 86_400;
impl GroupNet {
    /// Whether the record servers answer.
    fn servers(&self, answer: bool) {
        self.backend.offline.store(!answer, Ordering::SeqCst);
        let error = (!answer).then_some(ErrorCode::RecordUnavailable);
        *self.backend.publish_error.lock().unwrap() = error;
    }
    /// The servers answer, and `n` gets a good account record of its own.
    async fn gets_its_record(&self, n: usize) {
        self.servers(true);
        self.until(async || {
            let account = &self.core(n).account;
            account.refresh_record(self.id(n).peer).await.unwrap();
            self.core(n).view().await.phase == AccountPhase::Active
        })
        .await;
    }
    /// It is this late for `n`, whose account record from before is over, and it gets a new one.
    async fn days_later(&self, n: usize, late: u64) {
        self.core(n).clock.set_unix_seconds(late);
        self.gets_its_record(n).await;
    }
    /// The phone (1) shares a group with 0 and starts after 8 days. It dials by itself.
    async fn after_a_holiday(servers: bool) -> Self {
        let mut net = Self::new(&[&[0], &[1]]).await;
        net.found(&[0, 1]).await;
        net.link(1, 0).await;
        net.settle().await;
        net.stop(1).await;
        net.backend.packets.lock().unwrap().clear();
        net.days_later(0, NOW + DAYS_8).await;
        net.servers(servers);
        net.start_at(1, NOW + DAYS_8).await;
        let account = &net.core(1).account;
        account.group_test_dials(true).await.unwrap();
        net
    }
    async fn links_soon(&self) {
        let from = self.passed.get();
        self.until(async || {
            self.turn(10).await;
            assert!(self.passed.get() - from < 5_000, "no session");
            self.linked(0, 1).await
        })
        .await;
    }
}

/// Nobody lets the phone in before its own account record is good again. The time until then is not
/// the others' fault.
#[tokio::test]
async fn a_phone_dials_as_soon_as_its_own_record_is_good() {
    for seconds in [0, 20, 100] {
        let net = GroupNet::after_a_holiday(seconds == 0).await;
        net.core(1).route(net.core(0)).await;
        net.leap(seconds.max(1), 1).await;
        assert!(!net.sees(1, 0).await);
        net.gets_its_record(1).await;
        net.links_soon().await;
    }
}

/// No server answers for an hour. After that nobody is where the phone dials.
#[tokio::test]
async fn a_phone_without_a_good_record_asks_for_nobody() {
    let net = GroupNet::after_a_holiday(false).await;
    let asked = || (net.dials(1, 100), net.lookups(&net.backend, 0));
    let before = asked();
    net.leap(3_600, 10).await;
    assert_eq!(asked(), before);

    net.gets_its_record(1).await;
    // After 0, 30 and 90 seconds, and then after 210, 450 and 930.
    net.leap(120, 2).await;
    assert_eq!(net.dials(1, 100), 3);
    net.leap(900, 10).await;
    assert_eq!(net.dials(1, 100), 6);
}

/// The phone is on, and for more than a week no server has an answer about its own record.
#[tokio::test]
async fn a_phone_dials_at_once_when_its_record_is_good_again() {
    let net = GroupNet::after_a_holiday(true).await;
    net.core(1).route(net.core(0)).await;
    net.gets_its_record(1).await;
    net.pass_until(async || net.linked(0, 1).await).await;
    net.pass(40).await;

    let (late, hold) = (NOW + 2 * DAYS_8, Arc::new(tokio::sync::Notify::new()));
    let holds = &net.backend.lookup_holds;
    holds.lock().unwrap().insert(net.id(1).peer, hold.clone());
    // The phone's clock goes first. If the other one closed the session, the phone would dial in vain.
    net.core(1).clock.set_unix_seconds(late);
    net.until(async || !net.sees(1, 0).await).await;
    net.days_later(0, late).await;
    net.pass(10).await;
    assert!(!net.sees(1, 0).await);

    holds.lock().unwrap().clear();
    hold.notify_waiters();
    net.gets_its_record(1).await;
    net.links_soon().await;
}

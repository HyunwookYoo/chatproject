#![cfg(all(feature = "test-hooks", debug_assertions))]
//! Member devices that only pass entries to each other (M9 design 6.5, 7.2, 7.4, 9.1). There is no
//! network: `carry` is one sync between two databases.
#[path = "support/m4_store.rs"]
#[allow(dead_code)]
mod support;

use std::collections::{BTreeMap, BTreeSet};

use chat_core::account::PeerId;
use chat_core::group_fixture::{
    ChangeId, CommitHash, DeviceId, EntryHash, GroupFrame, GroupId, StayId, TIP_COMMITS, compare,
    work,
};
use chat_core::queue::QueueEntry;
use chat_core::storage_fixture::{
    CommitFault, Fixture, GroupPhase, MadeCommit, MessageId, OwnQueue, QueueSaid, QueuedLook,
    Rogue, Taken, TestChange, TestPerson, TestQueue, carry, entry_hash, reflected_by,
    reflected_entry, with_commits, with_ids, with_parent,
};
use chat_core::{CoreError, DeliveryState, ErrorCode, MessageKind};

const DAY: u64 = 86_400_000;
/// Entry kinds and states, as `group_entry` has them.
const FACT: u8 = 1;
const APP: u8 = 2;
const COMMIT: u8 = 3;
const WELCOME: u8 = 4;
const REFLECTED: u8 = 5;
const JOIN: u8 = 6;
const WAITING: u8 = 0;
const DONE: u8 = 1;
const NOT_OPENED: u8 = 2;
const DROPPED: u8 = 3;
/// `message.kind` of the lines a group writes itself.
const TEXT: u8 = 1;
const JOINED: u8 = 3;
const LEFT: u8 = 4;
const REMOVED: u8 = 5;
const RENAMED: u8 = 6;
const START: u8 = 8;

/// One device's database.
struct Phone {
    store: Option<Fixture>,
    id: DeviceId,
    _dir: tempfile::TempDir,
}
impl Phone {
    /// Closes the database and opens the file again, as a restart does.
    async fn restart(&mut self) {
        self.store.take().unwrap().close().await;
        let store = Fixture::open(self._dir.path(), support::protector())
            .await
            .unwrap();
        self.store = Some(store);
    }
}
impl std::ops::Deref for Phone {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        self.store.as_ref().unwrap()
    }
}
impl Drop for Phone {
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

async fn phone(person: &TestPerson, own: u8, devices: &[u8]) -> Phone {
    let dir = tempfile::tempdir().unwrap();
    let store = Fixture::open(dir.path(), support::protector())
        .await
        .unwrap();
    store
        .handle
        .commit_account(person.account(own, devices))
        .await
        .unwrap();
    Phone {
        store: Some(store),
        id: person.device(own),
        _dir: dir,
    }
}

/// A group of people with one device each: person `n` has device `n + 100`.
struct Team {
    group: GroupId,
    people: Vec<TestPerson>,
    phones: Vec<Phone>,
    /// How each person but the founder came in.
    accepts: Vec<TestChange>,
}
impl Team {
    fn person(&self, n: usize) -> &TestPerson {
        &self.people[n]
    }
    fn peer(&self, n: usize) -> PeerId {
        self.people[n].peer()
    }
    /// Someone the founder invited, who asks for a leaf. The change, the record and the request.
    async fn guest(&self, seed: u8) -> (TestPerson, Phone, Vec<Vec<u8>>, TestChange) {
        let person = TestPerson::new(seed);
        let phone = phone(&person, seed + 100, &[seed + 100]).await;
        let first = StayId(self.group.0);
        let accept = person.accept(
            self.group,
            &format!("guest {seed}"),
            &self.people[0],
            first,
            &[],
        );
        let record = person.record(&[seed + 100], 10);
        let join = phone.group_ask(self.group, 1_000).await.unwrap();
        let entries = vec![accept.entry.clone(), record.entry, join];
        (person, phone, entries, accept)
    }
}

/// The founder makes the group and one Commit takes everyone else in.
async fn team(size: u8) -> Team {
    let people: Vec<_> = (1..=size).map(TestPerson::new).collect();
    let mut phones = Vec::new();
    for (n, person) in (1..=size).zip(&people) {
        phones.push(phone(person, n + 100, &[n + 100]).await);
    }
    let founder = &phones[0];
    let group = founder
        .group_create("hiking", "person 1", 1_000)
        .await
        .unwrap();
    let mut accepts = Vec::new();
    for (n, person) in (1..=size).zip(&people).skip(1) {
        let name = format!("person {n}");
        let accept = person.accept(group, &name, &people[0], StayId(group.0), &[]);
        let record = person.record(&[n + 100], 10);
        let join = phones[usize::from(n) - 1]
            .group_ask(group, 1_000)
            .await
            .unwrap();
        for entry in [&accept.entry, &record.entry, &join] {
            founder
                .group_take(group, founder.id, entry, 1_000)
                .await
                .unwrap();
        }
        accepts.push(accept);
    }
    if size > 1 {
        let made = founder
            .group_commit(group, false, 1_000)
            .await
            .unwrap()
            .unwrap();
        for phone in &phones[1..] {
            carry(group, founder, phone, 1_000).await.unwrap();
        }
        founder
            .group_handed(group, &made.entries[..1], phones[1].id)
            .await
            .unwrap();
    }
    Team {
        group,
        people,
        phones,
        accepts,
    }
}

async fn tip(phone: &Phone, group: GroupId) -> (u64, CommitHash) {
    *phone
        .group_status(group)
        .await
        .unwrap()
        .tip
        .commits
        .last()
        .unwrap()
}
async fn members(phone: &Phone, group: GroupId) -> BTreeSet<DeviceId> {
    phone
        .group_status(group)
        .await
        .unwrap()
        .tip
        .leaves
        .into_iter()
        .collect()
}
/// The entry states of one kind, in the order they came.
async fn states_of(phone: &Phone, group: GroupId, kind: u8) -> Vec<u8> {
    let entries = phone.group_look(group).await.unwrap().entries;
    entries
        .into_iter()
        .filter(|entry| entry.1 == kind)
        .map(|entry| entry.2)
        .collect()
}
/// The entry with this hash, as its maker keeps it.
async fn body(phone: &Phone, group: GroupId, made: &MadeCommit) -> Vec<u8> {
    let bodies = phone
        .group_bodies(group, phone.id, &made.entries[..1])
        .await
        .unwrap();
    bodies.into_iter().next().unwrap()
}
fn sorted(mut ids: Vec<ChangeId>) -> Vec<ChangeId> {
    ids.sort();
    ids
}
/// An empty Commit on the maker's current state, as an entry.
async fn step(phone: &Phone, group: GroupId) -> (CommitHash, Vec<u8>) {
    let made = phone
        .group_make(group, None, &[], &[], &[], 2_000)
        .await
        .unwrap();
    (made.commit, body(phone, group, &made).await)
}
/// What `from` seals and says to `to`, as an entry.
async fn text(from: &Phone, group: GroupId, to: DeviceId, body: &str) -> Vec<u8> {
    let hash = from.group_seal(group, body).await.unwrap();
    let entry = from.group_bodies(group, to, &[hash]).await.unwrap();
    entry.into_iter().next().unwrap()
}
/// The texts in the conversation with their lamports, oldest first.
async fn texts(phone: &Phone, group: GroupId) -> Vec<(String, u64)> {
    let messages = phone.messages().await.unwrap();
    let page = messages.load_messages(group, None, 50).await.unwrap();
    let texts = page
        .items
        .into_iter()
        .filter(|view| view.kind == MessageKind::Text);
    let mut texts: Vec<_> = texts.map(|view| (view.body, view.lamport)).collect();
    texts.reverse();
    texts
}
/// The founder brings `rogue` in as a device of `person`, and the phones all follow.
async fn admit(team: &Team, person: &TestPerson, rogue: &Rogue) {
    let (group, founder) = (team.group, &team.phones[0]);
    let accept = person.accept(group, "rogue", &team.people[0], StayId(group.0), &[]);
    let record = person.record_with(&[], rogue, 10);
    for entry in [&accept.entry, &record.entry, &rogue.ask(1_000, 3_600)] {
        founder
            .group_take(group, founder.id, entry, 1_000)
            .await
            .unwrap();
    }
    let made = founder
        .group_commit(group, false, 1_000)
        .await
        .unwrap()
        .unwrap();
    let welcome = founder
        .group_bodies(group, rogue.id(), &made.entries[1..2])
        .await
        .unwrap();
    rogue.enter(&welcome[0]);
    for phone in &team.phones[1..] {
        carry(group, founder, phone, 1_000).await.unwrap();
        founder
            .group_handed(group, &made.entries[..1], phone.id)
            .await
            .unwrap();
    }
}
fn refused<T>(result: Result<T, CoreError>) -> ErrorCode {
    result.err().expect("refused").code
}

#[tokio::test]
async fn two_commits_at_once_end_in_one_state() {
    let team = team(4).await;
    let group = team.group;
    let [a, b, c, d] = &team.phones[..] else {
        panic!()
    };
    let mut made = Vec::new();
    let mut guests = Vec::new();
    for (maker, seed) in [(a, 10), (b, 11)] {
        let (_, guest, entries, _) = team.guest(seed).await;
        for entry in &entries {
            maker
                .group_take(group, maker.id, entry, 2_000)
                .await
                .unwrap();
        }
        made.push(
            maker
                .group_commit(group, false, 2_000)
                .await
                .unwrap()
                .unwrap(),
        );
        guests.push(guest.id);
    }
    for (taker, givers) in [(c, [a, b]), (d, [b, a])] {
        for giver in givers {
            carry(group, giver, taker, 3_000).await.unwrap();
        }
    }
    carry(group, a, b, 3_000).await.unwrap();
    carry(group, b, a, 3_000).await.unwrap();
    // The loser has a request again that its own Commit had granted.
    for (taker, giver) in [(a, b), (b, a), (c, a), (c, b), (d, a), (d, b)] {
        carry(group, giver, taker, 3_000).await.unwrap();
    }

    let winner = made[0].commit.min(made[1].commit);
    let lost = guests[usize::from(made[0].commit == winner)];
    for phone in &team.phones {
        assert_eq!(tip(phone, group).await, (2, winner));
        let status = phone.group_status(group).await.unwrap();
        let leaves: Vec<_> = status
            .leaves
            .iter()
            .map(|leaf| (leaf.device, leaf.join_at))
            .collect();
        let work = work(&status.roster, phone.id, &leaves, &status.joins);
        assert_eq!(work.add, [lost], "the loser's guest is work again");
        assert!(work.remove.is_empty());
    }
}

#[tokio::test]
async fn a_deep_branch_wins_in_one_transaction() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    for _ in 0..5 {
        step(b, group).await;
    }
    carry(group, b, c, 2_000).await.unwrap();
    assert_eq!(tip(c, group).await, tip(b, group).await);

    let mut branch = Vec::new();
    for _ in 0..6 {
        branch.push(step(a, group).await);
    }
    let (first, rest) = branch.split_first().unwrap();
    for (_, commit) in rest.iter().rev() {
        let taken = c.group_take(group, a.id, commit, 2_000).await.unwrap();
        assert!(!taken.moved);
        assert_eq!(tip(c, group).await.0, 6);
    }
    let taken = c.group_take(group, a.id, &first.1, 2_000).await.unwrap();
    assert!(taken.moved);
    assert_eq!(tip(c, group).await, (7, rest.last().unwrap().0));
    assert_eq!(tip(c, group).await, tip(a, group).await);
    // The state it moved to works.
    let text = a.group_seal(group, "on the long branch").await.unwrap();
    let entry = a
        .group_bodies(group, c.id, &[text])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        c.group_take(group, a.id, &entry, 2_000)
            .await
            .unwrap()
            .stored
            .len(),
        1
    );
}

#[tokio::test]
async fn coming_back_to_my_own_commit() {
    let team = team(3).await;
    let group = team.group;
    let c = &team.phones[2];
    let (one, two) = (
        step(&team.phones[0], group).await,
        step(&team.phones[1], group).await,
    );
    // The Commit with the greater hash loses, and its maker leaves it.
    let (loser, lost, won) = if one.0 > two.0 {
        (&team.phones[0], one, two)
    } else {
        (&team.phones[1], two, one)
    };
    let before = loser.group_seal(group, "before I left").await.unwrap();
    let taken = loser.group_take(group, c.id, &won.1, 2_000).await.unwrap();
    assert!(taken.moved);
    assert_eq!(taken.reseal.len(), 1, "the text on the branch it left");
    assert_eq!(tip(loser, group).await, (2, won.0));

    c.group_take(group, loser.id, &lost.1, 2_000).await.unwrap();
    let early = loser
        .group_bodies(group, c.id, &[before])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        c.group_take(group, loser.id, &early, 2_000)
            .await
            .unwrap()
            .stored
            .len(),
        1
    );
    let next = c
        .group_make(group, Some(lost.0), &[], &[], &[], 2_000)
        .await
        .unwrap();
    let text = c.group_seal(group, "on your branch").await.unwrap();
    let taken = loser
        .group_take(group, c.id, &body(c, group, &next).await, 2_000)
        .await
        .unwrap();
    assert!(taken.moved);
    assert_eq!(tip(loser, group).await, (3, next.commit));
    let entry = c
        .group_bodies(group, loser.id, &[text])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        loser
            .group_take(group, c.id, &entry, 2_000)
            .await
            .unwrap()
            .stored
            .len(),
        1
    );
}

#[tokio::test]
async fn a_commit_waits_for_its_changes_and_its_parent() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let (_, _guest, entries, accept) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let first = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let (last, second) = step(a, group).await;

    let taken = b.group_take(group, a.id, &second, 2_000).await.unwrap();
    assert_eq!(
        (taken.fresh, taken.parent, taken.moved),
        (true, Some(first.commit), false)
    );
    let commit = body(a, group, &first).await;
    let taken = b.group_take(group, a.id, &commit, 2_000).await.unwrap();
    assert_eq!(
        (taken.parent, taken.changes.len(), taken.moved),
        (None, 2, false)
    );
    assert!(taken.changes.contains(&accept.id));
    assert_eq!(states_of(b, group, COMMIT).await, [DONE, WAITING, WAITING]);
    // After a restart the waiting entries still say what they need.
    let settled = b.group_settle(group, 2_000).await.unwrap();
    assert_eq!((settled.fresh, settled.moved), (false, false));
    assert_eq!(settled.changes, taken.changes);

    let moved: Vec<_> = carry(group, a, b, 2_000)
        .await
        .unwrap()
        .iter()
        .map(|t| t.moved)
        .collect();
    assert_eq!(moved.iter().filter(|moved| **moved).count(), 1);
    assert_eq!(tip(b, group).await, (3, last));
    assert_eq!(states_of(b, group, COMMIT).await, [DONE, DONE, DONE]);
}

#[tokio::test]
async fn a_commit_entry_with_swapped_ids_is_dropped_and_the_real_one_applies() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let (person, _guest, entries, accept) = team.guest(10).await;
    for entry in &entries {
        for phone in [a, b] {
            phone
                .group_take(group, phone.id, entry, 2_000)
                .await
                .unwrap();
        }
    }
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let real = body(a, group, &made).await;
    let junk = team.person(1).leave(group, &[StayId([7; 32])]);
    b.group_take(group, a.id, &junk.entry, 2_000).await.unwrap();
    // Too few, one that the parent already reflects, and one more that counts for nothing.
    let known = team.accepts[0].id;
    let record = person.record(&[110], 10).id;
    let more = sorted(vec![accept.id, record, junk.id]);
    for ids in [vec![], vec![accept.id], vec![known], more] {
        let taken = b
            .group_take(group, a.id, &with_ids(group, &real, ids), 2_000)
            .await
            .unwrap();
        assert!(!taken.moved && !taken.cannot_follow);
    }
    let (last, next) = step(a, group).await;
    b.group_take(group, a.id, &next, 2_000).await.unwrap();
    assert_eq!(
        states_of(b, group, COMMIT).await,
        [DONE, DROPPED, DROPPED, DROPPED, DROPPED, WAITING],
        "nothing is held against the Commit itself"
    );
    assert!(b.group_take(group, a.id, &real, 2_000).await.unwrap().moved);
    assert_eq!(tip(b, group).await, (3, last));
}

/// Nothing signs the parent that an entry names, so a member can send Commits that name each other.
#[tokio::test]
async fn commits_that_name_each_other_as_parent_stop_nothing() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let real = body(a, group, &made).await;
    let (last, next) = step(a, group).await;
    let fake = with_parent(group, &real, last);

    let taken = b.group_take(group, a.id, &fake, 2_000).await.unwrap();
    assert_eq!(taken.parent, Some(last));
    let taken = b.group_take(group, a.id, &next, 2_000).await.unwrap();
    assert!(taken.fresh && !taken.moved);
    carry(group, a, b, 2_000).await.unwrap();
    assert_eq!(tip(b, group).await, (3, last));
    assert_eq!(
        states_of(b, group, COMMIT).await,
        [DONE, NOT_OPENED, DONE, DONE]
    );
    let heads = b.group_heads(group, guest.id).await.unwrap();
    let given = |entry: &[u8]| heads.iter().any(|head| head.1 == entry_hash(entry));
    assert!(given(&real) && given(&next));

    // A device that comes in has only the entry's word for the parent.
    for fact in a.group_facts(group, guest.id).await.unwrap() {
        let fact = a
            .group_bodies(group, guest.id, &[fact])
            .await
            .unwrap()
            .remove(0);
        guest.group_take(group, a.id, &fact, 2_000).await.unwrap();
    }
    guest.group_take(group, a.id, &fake, 2_000).await.unwrap();
    carry(group, a, &guest, 2_000).await.unwrap();
    assert_eq!(tip(&guest, group).await, (3, last));
    assert_eq!(
        states_of(&guest, group, COMMIT).await,
        [NOT_OPENED, DONE, DONE]
    );
    let text = a.group_seal(group, "hello").await.unwrap();
    let text = a
        .group_bodies(group, guest.id, &[text])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        guest
            .group_take(group, a.id, &text, 2_000)
            .await
            .unwrap()
            .stored
            .len(),
        1
    );
}

/// The one who sends a false entry is a member, and `bad` is an invalid Commit it made.
#[tokio::test]
async fn an_entry_with_a_false_parent_costs_nobody_the_real_commit() {
    for bad_first in [true, false] {
        let team = team(3).await;
        let group = team.group;
        let [a, b, rogue] = &team.phones[..] else {
            panic!()
        };
        let bad = rogue
            .group_make(group, None, &[], &[a.id], &[], 2_000)
            .await
            .unwrap();
        let bad_entry = body(rogue, group, &bad).await;
        let mut chain = Vec::new();
        for _ in 0..3 {
            chain.push(step(a, group).await);
        }
        let fake = with_parent(group, &chain[0].1, bad.commit);

        let (first, second) = if bad_first {
            (&bad_entry, &fake)
        } else {
            (&fake, &bad_entry)
        };
        for entry in [first, second, &chain[2].1, &chain[1].1] {
            let taken = b.group_take(group, rogue.id, entry, 2_000).await.unwrap();
            assert!(taken.fresh && !taken.moved);
        }
        let asked = b.group_settle(group, 2_000).await.unwrap().parent;
        assert_eq!(asked, Some(chain[0].0), "it still asks for the real one");
        let taken = b.group_take(group, a.id, &chain[0].1, 2_000).await.unwrap();
        assert!(taken.moved);
        assert_eq!(tip(b, group).await, tip(a, group).await);
        // The invalid Commit stays invalid, whatever else names it.
        let again = with_parent(group, &bad_entry, chain[2].0);
        assert!(
            !b.group_take(group, rogue.id, &again, 2_000)
                .await
                .unwrap()
                .moved
        );
        assert_eq!(tip(b, group).await, tip(a, group).await);
    }
}

#[tokio::test]
async fn false_entries_keep_nobody_from_its_welcome() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, rogue] = &team.phones[..] else {
        panic!()
    };
    let bad = rogue
        .group_make(group, None, &[], &[a.id], &[], 2_000)
        .await
        .unwrap();
    let bad_entry = body(rogue, group, &bad).await;
    let ask = b.group_ask(group, 5_000).await.unwrap();
    a.group_take(group, b.id, &ask, 5_000).await.unwrap();
    let rename = team.person(0).rename(group, 2, "climbing");
    b.group_take(group, a.id, &rename.entry, 5_000)
        .await
        .unwrap();
    let made = a.group_commit(group, false, 5_000).await.unwrap().unwrap();
    let mut real = Vec::new();
    for hash in &made.entries {
        real.push(
            a.group_bodies(group, b.id, &[*hash])
                .await
                .unwrap()
                .remove(0),
        );
    }
    let [commit, welcome, reflected] = &real[..] else {
        panic!()
    };
    // Every id it names is known, and one says that a part is still missing.
    let known = team.accepts[0].id;
    let false_entries = [
        bad_entry,
        with_parent(group, commit, bad.commit),
        reflected_entry(made.commit, 0, 1, vec![known]),
        reflected_entry(made.commit, 1, 2, vec![known]),
    ];
    for entry in false_entries.iter().chain([welcome, reflected]) {
        let taken = b.group_take(group, rogue.id, entry, 5_000).await.unwrap();
        assert!(taken.fresh && !taken.moved);
    }
    let taken = b.group_take(group, a.id, commit, 5_000).await.unwrap();
    assert!(taken.moved);
    assert_eq!(tip(b, group).await, (2, made.commit));

    // A device that comes in for the first time gets the false ones first too.
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 5_000).await.unwrap();
    }
    a.group_handed(group, &made.entries[..1], b.id)
        .await
        .unwrap();
    let made = a.group_commit(group, false, 5_000).await.unwrap().unwrap();
    for fact in a.group_facts(group, guest.id).await.unwrap() {
        let fact = a
            .group_bodies(group, guest.id, &[fact])
            .await
            .unwrap()
            .remove(0);
        guest.group_take(group, a.id, &fact, 5_000).await.unwrap();
    }
    for part in [
        reflected_entry(made.commit, 0, 1, vec![known]),
        reflected_entry(made.commit, 0, 2, vec![known]),
    ] {
        guest
            .group_take(group, rogue.id, &part, 5_000)
            .await
            .unwrap();
    }
    carry(group, a, &guest, 5_000).await.unwrap();
    assert_eq!(tip(&guest, group).await, (3, made.commit));
}

#[tokio::test]
async fn unfounded_adds_and_removals_are_invalid() {
    let team = team(4).await;
    let group = team.group;
    // `rogue` makes the Commits, `judge` is any member, and `victim` is whom they are about.
    let [_, rogue, judge, victim] = &team.phones[..] else {
        panic!()
    };
    let base = tip(rogue, group).await.1;
    let (stranger, _phone, entries, _) = team.guest(10).await;
    let ask = entries[2].clone();
    let record = stranger.record(&[110], 10);
    let removal = team.person(1).remove(group, team.peer(3));
    let second = team.person(3).record(&[104, 105], 20);
    let revoked = team.person(3).record(&[104], 30);
    let spare = phone(team.person(3), 105, &[104, 105]).await;
    let spare_ask = spare.group_ask(group, 1_000).await.unwrap();
    // The stranger is a member of another group of the same founder.
    let elsewhere = team.phones[0]
        .group_create("other", "person 1", 1_000)
        .await
        .unwrap();
    let foreign = stranger.accept(elsewhere, "x", team.person(0), StayId(elsewhere.0), &[]);
    for phone in [rogue, judge, victim] {
        let from = phone.id;
        for change in [&record, &removal, &second, &revoked] {
            phone
                .group_take(group, from, &change.entry, 2_000)
                .await
                .unwrap();
        }
        let take = phone.group_take(group, from, &foreign.entry, 2_000).await;
        assert_eq!(refused(take), ErrorCode::InvalidMessage);
        let invite = team.person(0).invite(group, stranger.peer());
        let take = phone.group_take(group, from, &invite.entry, 2_000).await;
        assert_eq!(
            refused(take),
            ErrorCode::InvalidMessage,
            "nobody accepted it"
        );
    }

    // Names that count, or an entry that is not the Commit's. That says nothing of the Commit, so the
    // next one waits for it.
    let named = |ids: &[ChangeId]| ids.iter().all(|id| *id == revoked.id);
    type Case<'a> = (&'a str, Vec<Vec<u8>>, Vec<DeviceId>, Vec<ChangeId>);
    let cases: [Case<'_>; 6] = [
        (
            "an add without any change",
            vec![ask.clone()],
            vec![],
            vec![],
        ),
        (
            "a removal without any change",
            vec![],
            vec![victim.id],
            vec![],
        ),
        (
            "a removal the owner did not sign",
            vec![],
            vec![victim.id],
            vec![removal.id],
        ),
        (
            "a device its person revoked",
            vec![spare_ask],
            vec![],
            vec![revoked.id],
        ),
        // Nobody can hold the other group's change, so the Commit cannot name it.
        (
            "an accept of another group",
            vec![ask.clone()],
            vec![],
            vec![record.id],
        ),
        (
            "an add nobody accepted",
            vec![ask],
            vec![],
            sorted(vec![record.id, removal.id]),
        ),
    ];
    let before = tip(judge, group).await;
    for (what, add, remove, ids) in cases {
        let next_is = if named(&ids) { DROPPED } else { WAITING };
        let made = rogue
            .group_make(group, Some(base), &add, &remove, &ids, 2_000)
            .await
            .unwrap();
        let commit = body(rogue, group, &made).await;
        let (_, next) = step(rogue, group).await;
        for phone in [judge, victim] {
            for entry in [&commit, &next] {
                let taken = phone
                    .group_take(group, rogue.id, entry, 2_000)
                    .await
                    .unwrap();
                assert_eq!(
                    (taken.fresh, taken.moved, taken.removed_me),
                    (true, false, false),
                    "{what}"
                );
            }
            let states = states_of(phone, group, COMMIT).await;
            assert_eq!(states[states.len() - 2..], [DROPPED, next_is], "{what}");
            assert_eq!(tip(phone, group).await, before, "{what}");
        }
    }
    // One that names it waits for a change that never comes, and goes after 30 days.
    let made = rogue
        .group_make(group, Some(base), &[], &[], &[foreign.id], 2_000)
        .await
        .unwrap();
    let commit = body(rogue, group, &made).await;
    let taken = judge
        .group_take(group, rogue.id, &commit, 2_000)
        .await
        .unwrap();
    assert_eq!((taken.changes, taken.moved), (vec![foreign.id], false));
}

#[tokio::test]
async fn a_welcome_from_an_unfounded_state_or_a_removed_member_is_refused() {
    let team = team(3).await;
    let group = team.group;
    let [a, rogue, _] = &team.phones[..] else {
        panic!()
    };
    let (person, guest, entries, accept) = team.guest(10).await;
    let (_, _stranger, unasked, _) = team.guest(11).await;
    for phone in [a, rogue] {
        for entry in &entries {
            phone
                .group_take(group, phone.id, entry, 2_000)
                .await
                .unwrap();
        }
    }
    let base = tip(rogue, group).await.1;
    let mut ids = [accept.id, person.record(&[110], 10).id];
    ids.sort();

    // With the guest comes someone who accepted nothing.
    let (ask, unasked) = (entries[2].clone(), unasked[2].clone());
    let add = [ask.clone(), unasked];
    rogue
        .group_make(group, Some(base), &add, &[], &ids, 2_000)
        .await
        .unwrap();
    let taken = carry(group, rogue, &guest, 2_000).await.unwrap();
    assert!(
        taken.iter().any(|taken| taken.cannot_follow) && taken.iter().all(|taken| !taken.moved)
    );
    assert_eq!(states_of(&guest, group, WELCOME).await, [DROPPED]);

    // A sound state, but its maker is no member any more.
    let removal = team.person(0).remove(group, team.peer(1));
    for phone in [a, &guest] {
        phone
            .group_take(group, a.id, &removal.entry, 2_000)
            .await
            .unwrap();
    }
    let made = rogue
        .group_make(group, Some(base), &[ask], &[], &ids, 2_000)
        .await
        .unwrap();
    for entry in rogue
        .group_bodies(group, guest.id, &made.entries)
        .await
        .unwrap()
    {
        guest.group_take(group, a.id, &entry, 2_000).await.unwrap();
    }
    assert_eq!(states_of(&guest, group, WELCOME).await, [DROPPED, DROPPED]);
    assert!(!guest.group_status(group).await.unwrap().state);

    a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    carry(group, a, &guest, 2_000).await.unwrap();
    assert_eq!(tip(&guest, group).await, tip(a, group).await);
}

#[tokio::test]
async fn a_removed_devices_longer_branch_loses() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, gone] = &team.phones[..] else {
        panic!()
    };
    let mut branch = Vec::new();
    for _ in 0..14 {
        branch.push(step(gone, group).await.1);
    }
    let removal = team.person(0).remove(group, team.peer(2));
    a.group_take(group, a.id, &removal.entry, 2_000)
        .await
        .unwrap();
    a.group_commit(group, true, 2_000).await.unwrap().unwrap();
    carry(group, a, b, 2_000).await.unwrap();
    let end = tip(a, group).await;
    for commit in &branch {
        let taken = b.group_take(group, a.id, commit, 2_000).await.unwrap();
        assert!(taken.fresh && !taken.moved && !taken.cannot_follow);
        assert_eq!(tip(b, group).await, end);
    }
    let states = b.group_look(group).await.unwrap().states;
    assert_eq!(states.len(), 12);
    assert!(
        states.iter().any(|state| state.epoch == 1),
        "the way back is not what goes first"
    );
}

#[tokio::test]
async fn an_entry_is_taken_once() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let text = a.group_seal(group, "hello").await.unwrap();
    let entry = a
        .group_bodies(group, b.id, &[text])
        .await
        .unwrap()
        .remove(0);
    let first = b.group_take(group, a.id, &entry, 2_000).await.unwrap();
    assert!(first.fresh);
    assert_eq!(
        (first.stored.len(), first.stored[0].sender),
        (1, team.peer(0))
    );
    let look = b.group_look(group).await.unwrap();
    let rename = team.person(0).rename(group, 2, "climbing");
    for (entry, fresh) in [
        (&entry, false),
        (&rename.entry, true),
        (&rename.entry, false),
    ] {
        let taken = b.group_take(group, a.id, entry, 2_000).await.unwrap();
        assert_eq!((taken.fresh, taken.stored.len()), (fresh, 0));
    }
    let after = b.group_look(group).await.unwrap();
    assert_eq!(
        after.entries.iter().filter(|entry| entry.0 == text).count(),
        1
    );
    assert_eq!(after.entries.len(), look.entries.len() + 1);
    assert_eq!(after.messages[1], (TEXT, "hello".into(), true));
    assert_eq!((after.unread, after.direct), (1, 0));

    // The cursor follows the giver's log, also past what came another way.
    assert!(carry(group, a, b, 2_000).await.unwrap().is_empty());
    let last = a.group_heads(group, b.id).await.unwrap().last().unwrap().0;
    assert_eq!(b.group_look(group).await.unwrap().cursors, [last]);
}

/// The lamport of a text is what its sender says. A huge one must not make the texts after it
/// too far ahead for a device that comes in later.
#[tokio::test]
async fn a_huge_lamport_costs_nobody_a_text() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let person = TestPerson::new(9);
    let rogue = person.rogue(group, 109, person.device(109).installation, 109);
    admit(&team, &person, &rogue).await;
    // The first two are as far ahead as a text may be.
    let huge = [999_000, 1_998_000, u64::MAX].map(|lamport| {
        let id = MessageId([lamport as u8; 16]);
        rogue.seal(id, lamport, &format!("said {lamport}"))
    });
    for phone in [a, b] {
        for entry in &huge {
            let taken = phone
                .group_take(group, rogue.id(), entry, 2_000)
                .await
                .unwrap();
            assert_eq!(taken.stored.len(), 1);
        }
    }
    assert_eq!(texts(a, group).await[2].1, 2_998_000);

    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    for body in ["one", "two", "three", "four"] {
        text(a, group, guest.id, body).await;
    }
    carry(group, a, &guest, 2_000).await.unwrap();
    let said: Vec<_> = texts(&guest, group).await;
    let bodies: Vec<_> = said.iter().map(|text| text.0.as_str()).collect();
    assert_eq!(bodies, ["one", "two", "three", "four"]);
    // It has caught up, so its own next text comes after them for everybody.
    assert_eq!(said[3].1, texts(a, group).await.last().unwrap().1);

    // Sealed again it is still one message, whatever lamport it has now.
    let again = rogue.seal(MessageId([u8::MAX; 16]), 7, "said again");
    let taken = a
        .group_take(group, rogue.id(), &again, 2_000)
        .await
        .unwrap();
    assert!(taken.fresh && taken.stored.is_empty());
    assert_eq!(texts(a, group).await.len(), 7);
}

/// An account may name any installation id as its own, also one that somebody else has.
#[tokio::test]
async fn two_people_with_one_installation_id_lose_no_text() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let person = TestPerson::new(9);
    let rogue = person.rogue(group, 109, b.id.installation, 109);
    admit(&team, &person, &rogue).await;
    assert_eq!(members(a, group).await.len(), 4);

    let real = text(b, group, c.id, "from me").await;
    let id = c
        .group_take(group, b.id, &real, 2_000)
        .await
        .unwrap()
        .stored[0]
        .id;
    let lamport = texts(c, group).await[0].1;
    let copy = rogue.seal(id, lamport, "not from you");
    a.group_take(group, c.id, &copy, 2_000).await.unwrap();
    for (phone, entry) in [(a, &real), (b, &copy), (c, &copy)] {
        let taken = phone.group_take(group, c.id, entry, 2_000).await.unwrap();
        assert_eq!(taken.stored.len(), 1);
    }
    for phone in [a, b, c] {
        let texts = texts(phone, group).await;
        assert_eq!(texts.len(), 2);
        assert!(
            texts[0].1 < texts[1].1,
            "each has its own place in the list"
        );
        assert!(texts.iter().any(|text| text.0 == "from me"));
    }
}

#[tokio::test]
async fn a_text_of_my_other_device_is_mine() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let person = team.person(1);
    let tablet = phone(person, 120, &[102, 120]).await;
    let record = person.record(&[102, 120], 20);
    let ask = tablet.group_ask(group, 2_000).await.unwrap();
    for entry in [&record.entry, &ask] {
        a.group_take(group, b.id, entry, 2_000).await.unwrap();
    }
    a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    for phone in [b, &tablet] {
        carry(group, a, phone, 2_000).await.unwrap();
    }
    let mine = text(b, group, tablet.id, "from my phone").await;
    let theirs = text(a, group, tablet.id, "from a").await;
    for (from, entry) in [(b, &mine), (a, &theirs)] {
        let taken = tablet
            .group_take(group, from.id, entry, 2_000)
            .await
            .unwrap();
        assert_eq!(taken.stored.len(), 1);
    }
    let look = tablet.group_look(group).await.unwrap();
    let mine = (TEXT, "from my phone".to_owned(), false);
    assert!(look.messages.contains(&mine));
    assert_eq!((look.messages.len(), look.unread), (3, 1));
    let messages = tablet.messages().await.unwrap();
    let page = messages.load_messages(group, None, 50).await.unwrap();
    let view = page.items.iter().find(|view| view.outgoing).unwrap();
    assert_eq!(
        (view.body.as_str(), view.state),
        ("from my phone", DeliveryState::SentDirect)
    );
}

/// Its device opens late, when the state it was sealed in is gone and its sender has left.
#[tokio::test]
async fn a_late_text_of_someone_who_left_still_opens() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let late = text(b, group, c.id, "goodbye").await;
    let leave = team.person(1).leave(group, &[team.accepts[0].stay]);
    a.group_take(group, a.id, &leave.entry, 2_000)
        .await
        .unwrap();
    a.group_commit(group, true, 2_000).await.unwrap().unwrap();
    carry(group, a, c, 2_000).await.unwrap();
    c.group_prune(group, 2_001 + 30 * DAY).await.unwrap();
    assert_eq!(c.group_look(group).await.unwrap().states.len(), 1);
    let taken = c.group_take(group, a.id, &late, 31 * DAY).await.unwrap();
    assert_eq!(taken.stored.len(), 1);
}

/// One of the two branches is the current state and the other one is only kept.
#[tokio::test]
async fn a_text_opens_once_in_the_state_it_was_sealed_in() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let mut sent = Vec::new();
    for maker in [a, b] {
        let (_, commit) = step(maker, group).await;
        let text = maker.group_seal(group, "hello").await.unwrap();
        let text = maker
            .group_bodies(group, c.id, &[text])
            .await
            .unwrap()
            .remove(0);
        sent.push((maker.id, commit, text));
    }
    let [(a, one, first), (b, two, second)] = &sent[..] else {
        panic!()
    };
    // The Commits stay in the log longer than the texts.
    let late = 20 * DAY;
    c.group_take(group, *a, one, late).await.unwrap();
    assert_eq!(
        c.group_take(group, *a, first, 2_000)
            .await
            .unwrap()
            .stored
            .len(),
        1
    );
    assert!(
        c.group_take(group, *b, second, 2_000)
            .await
            .unwrap()
            .stored
            .is_empty()
    );
    assert_eq!(states_of(c, group, APP).await, [DONE, NOT_OPENED]);
    assert_eq!(
        c.group_take(group, *b, two, late)
            .await
            .unwrap()
            .stored
            .len(),
        1
    );
    assert_eq!(states_of(c, group, APP).await, [DONE, DONE]);

    c.group_prune(group, 2_001 + 30 * DAY).await.unwrap();
    for (from, text) in [(a, first), (b, second)] {
        assert!(
            c.group_take(group, *from, text, late)
                .await
                .unwrap()
                .stored
                .is_empty()
        );
    }
    assert_eq!(
        states_of(c, group, APP).await,
        [NOT_OPENED, NOT_OPENED],
        "the keys are used up"
    );
}

/// Wherever they are in the log: a long run of others in front of them does not count.
#[tokio::test]
async fn any_unopened_entry_is_as_likely_as_the_others() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let give = async |hash| {
        let body = a
            .group_bodies(group, b.id, &[hash])
            .await
            .unwrap()
            .remove(0);
        b.group_take(group, a.id, &body, 2_000).await.unwrap();
        hash
    };
    for lamport in 0..40 {
        give(a.group_seal_read(group, lamport).await.unwrap()).await;
    }
    step(a, group).await;
    step(b, group).await;
    let mut found = BTreeMap::new();
    for n in 0..5 {
        let text = a.group_seal(group, &format!("text {n}")).await.unwrap();
        found.insert(give(text).await, 0);
    }
    for _ in 0..200 {
        let any = b.group_any_unopened(group).await.unwrap().unwrap();
        *found.get_mut(&any).unwrap() += 1;
    }
    assert!(
        found.values().all(|times| *times >= 10),
        "{:?}",
        found.values()
    );
}

#[tokio::test]
async fn states_are_pruned_to_5_back_12_total_30_days() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    for _ in 0..8 {
        step(a, group).await;
    }
    let epochs = |look: chat_core::storage_fixture::GroupLook| {
        look.states
            .iter()
            .map(|state| state.epoch)
            .collect::<Vec<_>>()
    };
    carry(group, a, b, 2_000).await.unwrap();
    for phone in [a, b] {
        assert_eq!(
            epochs(phone.group_look(group).await.unwrap()),
            [4, 5, 6, 7, 8, 9]
        );
    }
    // A losing branch from epoch 5 on takes the other places, and its newest states stay.
    let lost = c;
    carry(group, a, lost, 2_000).await.unwrap();
    let base = lost.group_look(group).await.unwrap().states[1].hash;
    let removed = team.person(0).remove(group, team.peer(2));
    b.group_take(group, a.id, &removed.entry, 2_000)
        .await
        .unwrap();
    b.group_commit(group, true, 2_000).await.unwrap().unwrap();
    let mut on = Some(base);
    for _ in 0..9 {
        let made = lost
            .group_make(group, on.take(), &[], &[], &[], 2_000)
            .await
            .unwrap();
        b.group_take(group, a.id, &body(lost, group, &made).await, 2_000)
            .await
            .unwrap();
    }
    let look = b.group_look(group).await.unwrap();
    assert_eq!(tip(b, group).await.0, 10);
    assert_eq!(epochs(look), [5, 6, 7, 8, 9, 9, 10, 10, 11, 12, 13, 14]);

    a.group_prune(group, 2_000 + 30 * DAY).await.unwrap();
    assert_eq!(epochs(a.group_look(group).await.unwrap()).len(), 6);
    a.group_prune(group, 2_001 + 30 * DAY).await.unwrap();
    assert_eq!(epochs(a.group_look(group).await.unwrap()), [9]);
}

#[tokio::test]
async fn every_state_keeps_its_last_32_commits() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    assert_eq!(
        b.group_status(group).await.unwrap().tip.commits.len(),
        2,
        "to the first state"
    );
    for _ in 0..36 {
        step(a, group).await;
    }
    carry(group, a, b, 2_000).await.unwrap();
    for phone in [a, b] {
        for state in phone.group_look(group).await.unwrap().states {
            let first = state.epoch + 1 - TIP_COMMITS as u64;
            assert_eq!(state.commits.len(), TIP_COMMITS);
            assert_eq!(
                (state.commits[0].0, state.commits[31]),
                (first, (state.epoch, state.hash))
            );
        }
    }
    let commits = b.group_status(group).await.unwrap().tip.commits;
    b.group_prune(group, 60 * DAY).await.unwrap();
    assert!(b.group_look(group).await.unwrap().entries.is_empty());
    assert_eq!(b.group_status(group).await.unwrap().tip.commits, commits);

    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 60 * DAY).await.unwrap();
    }
    // Nobody is known to have the last Commit, until something sealed after it comes.
    assert!(a.group_status(group).await.unwrap().unproven);
    assert!(
        a.group_commit(group, false, 60 * DAY)
            .await
            .unwrap()
            .is_none()
    );
    let text = b.group_seal(group, "I am here").await.unwrap();
    let text = b
        .group_bodies(group, a.id, &[text])
        .await
        .unwrap()
        .remove(0);
    a.group_take(group, b.id, &text, 60 * DAY).await.unwrap();
    a.group_commit(group, false, 60 * DAY)
        .await
        .unwrap()
        .unwrap();
    carry(group, a, &guest, 60 * DAY).await.unwrap();
    let commits = a.group_status(group).await.unwrap().tip.commits;
    assert_eq!(commits.len(), TIP_COMMITS);
    assert_eq!(
        guest.group_status(group).await.unwrap().tip.commits,
        commits
    );
}

#[tokio::test]
async fn entries_go_after_30_days_and_changes_stay() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    a.group_seal(group, "hello").await.unwrap();
    carry(group, a, b, 2_000).await.unwrap();
    let before = b.group_look(group).await.unwrap();
    let facts = b.group_status(group).await.unwrap().facts;
    b.group_prune(group, 1_000 + 30 * DAY).await.unwrap();
    assert_eq!(b.group_look(group).await.unwrap().entries, before.entries);
    b.group_prune(group, 2_001 + 30 * DAY).await.unwrap();
    let after = b.group_look(group).await.unwrap();
    assert!(after.entries.is_empty());
    assert_eq!(
        (after.changes, after.cards, after.joins),
        (before.changes, before.cards, before.joins)
    );
    assert_eq!((before.changes, before.cards, before.joins), (5, 1, 0));
    assert_eq!(after.messages, before.messages);
    assert_eq!(b.group_status(group).await.unwrap().facts, facts);
    // A device that has the changes is not given them as new.
    let again = carry(group, a, b, 31 * DAY).await.unwrap();
    assert!(again.iter().all(|taken| taken.changes.is_empty()));
    assert_eq!(b.group_look(group).await.unwrap().changes, 5);
}

/// One line stands for all that go at once, and none for a read position or for a text that is here.
#[tokio::test]
async fn a_text_that_never_opened_leaves_a_line_when_it_goes() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let lines = async || {
        let messages = b.group_look(group).await.unwrap().messages;
        messages.into_iter().filter(|line| line.0 == 7).count()
    };
    let known = text(a, group, b.id, "known").await;
    b.group_take(group, a.id, &known, 2_000).await.unwrap();
    // Another device had it for longer, and gives it once more when nothing here says any more that it came.
    b.group_prune(group, 2_001 + 30 * DAY).await.unwrap();
    step(a, group).await;
    step(b, group).await;
    let read = a.group_seal_read(group, 5).await.unwrap();
    let mut unopened = a.group_bodies(group, b.id, &[read]).await.unwrap();
    unopened.push(known);
    let later = 31 * DAY;
    for entry in &unopened {
        b.group_take(group, a.id, entry, later).await.unwrap();
    }
    assert_eq!(states_of(b, group, APP).await, [NOT_OPENED, NOT_OPENED]);
    b.group_prune(group, later + 30 * DAY + 1).await.unwrap();
    assert!(states_of(b, group, APP).await.is_empty());
    assert_eq!(lines().await, 0);

    let later = 70 * DAY;
    for body in ["one", "two"] {
        let lost = text(a, group, b.id, body).await;
        b.group_take(group, a.id, &lost, later).await.unwrap();
    }
    assert_eq!(states_of(b, group, APP).await, [NOT_OPENED, NOT_OPENED]);
    b.group_prune(group, later + 30 * DAY).await.unwrap();
    assert_eq!(lines().await, 0);
    for _ in 0..2 {
        b.group_prune(group, later + 30 * DAY + 1).await.unwrap();
        assert_eq!(lines().await, 1);
    }
}

#[tokio::test]
async fn an_old_account_record_does_not_come_back() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let start = b.group_look(group).await.unwrap().changes;
    for seq in [20, 30] {
        let record = team.person(1).record(&[102], seq);
        for phone in [a, b] {
            phone
                .group_take(group, phone.id, &record.entry, 2_000)
                .await
                .unwrap();
        }
    }
    b.group_prune(group, 2_000).await.unwrap();
    // The first one is named by the state, and the last one is the newest.
    assert_eq!(b.group_look(group).await.unwrap().changes, start + 1);
    carry(group, a, b, 2_000).await.unwrap();
    assert_eq!(b.group_look(group).await.unwrap().changes, start + 1);

    // A Commit that names it brings it back.
    let old = team.person(1).record(&[102], 20);
    let made = a
        .group_make(group, None, &[], &[], &[old.id], 2_000)
        .await
        .unwrap();
    let commit = body(a, group, &made).await;
    let taken = b.group_take(group, a.id, &commit, 2_000).await.unwrap();
    assert_eq!((taken.moved, taken.changes), (false, vec![old.id]));
    assert!(
        b.group_take(group, a.id, &old.entry, 2_000)
            .await
            .unwrap()
            .moved
    );
}

/// A phone was off while somebody's devices changed 20 times. Only the last of the records counts, and
/// each Commit that the phone has to follow names one. It hears of them before it has the Commits, and
/// cannot keep so many that count for nothing.
#[tokio::test]
async fn a_device_that_was_off_follows_a_commit_that_names_what_counts_no_more() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let mut first = None;
    for (seq, other) in (20..40).zip(113..) {
        let record = team.person(2).record(&[103, other], seq);
        a.group_take(group, a.id, &record.entry, 2_000)
            .await
            .unwrap();
        let made = a
            .group_make(group, None, &[], &[], &[record.id], 2_000)
            .await
            .unwrap();
        a.group_handed(group, &made.entries, c.id).await.unwrap();
        first.get_or_insert(entry_hash(&record.entry));
    }
    // Whoever has these Commits is not told of it.
    let facts = a.group_facts(group, b.id).await.unwrap();
    assert!(!facts.contains(&first.unwrap()));
    carry(group, a, b, 2_000).await.unwrap();
    assert_eq!(tip(b, group).await, tip(a, group).await);
    assert_eq!(tip(b, group).await.0, 21);
}

/// A Commit names 40 guests of somebody who is removed then. A phone hears of all that, but the session
/// ends before it can ask for those guests once more, and it comes back two days later.
#[tokio::test]
async fn a_commit_that_waited_for_days_still_gets_what_it_names() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let (removed, stay) = (team.person(2), team.accepts[1].stay);
    let mut ids = Vec::new();
    for seed in 40..80 {
        let accept = TestPerson::new(seed).accept(group, "guest", removed, stay, &[]);
        a.group_take(group, a.id, &accept.entry, 2_000).await.unwrap();
        ids.push(accept.id);
    }
    let guests = a.group_make(group, None, &[], &[], &sorted(ids), 2_000).await.unwrap();
    a.group_handed(group, &guests.entries, c.id).await.unwrap();
    let removal = team.person(0).remove(group, removed.peer());
    a.group_take(group, a.id, &removal.entry, 2_000).await.unwrap();
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    a.group_handed(group, &made.entries, c.id).await.unwrap();

    for hash in a.group_facts_since(group, b.id, 0).await.unwrap() {
        for entry in a.group_bodies(group, b.id, &[hash]).await.unwrap() {
            b.group_take(group, a.id, &entry, 2_000).await.unwrap();
        }
    }
    for made in [&guests, &made] {
        let commit = body(a, group, made).await;
        b.group_take(group, a.id, &commit, 2_000).await.unwrap();
    }
    assert_eq!(tip(b, group).await.0, 1);

    let later = 2_000 + 2 * DAY;
    b.group_prune(group, later).await.unwrap();
    carry(group, a, b, later).await.unwrap();
    assert_eq!(tip(b, group).await, (3, made.commit));
}

/// A sync gives the changes before the Commits, so what names an old account record comes last.
#[tokio::test]
async fn an_old_account_record_waits_for_the_commit_that_names_it() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let start = b.group_look(group).await.unwrap().changes;
    let record = |seq| team.person(1).record(&[102], seq);
    let take = async |phone: &Phone, seq| {
        let entry = record(seq).entry;
        phone.group_take(group, phone.id, &entry, 2_000).await
    };
    take(a, 20).await.unwrap();
    a.group_make(group, None, &[], &[], &[record(20).id], 2_000)
        .await
        .unwrap();
    take(b, 99).await.unwrap();
    carry(group, a, b, 2_000).await.unwrap();
    assert_eq!(tip(b, group).await, tip(a, group).await);

    // Any number of others stay no longer than until the next `Prune`, and nobody is given them.
    let facts = b.group_facts(group, a.id).await.unwrap();
    for seq in 21..60 {
        take(b, seq).await.unwrap();
    }
    assert_eq!(b.group_facts(group, a.id).await.unwrap(), facts);
    b.group_prune(group, 2_000).await.unwrap();
    // What it had, the one that the Commit names, and the newest.
    assert_eq!(b.group_look(group).await.unwrap().changes, start + 2);
}

#[tokio::test]
async fn heads_start_at_the_join_and_stop_at_the_removal() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    a.group_seal(group, "before").await.unwrap();
    let (person, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let added = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    carry(group, a, &guest, 2_000).await.unwrap();
    let during = a.group_seal(group, "during").await.unwrap();
    let removal = team.person(0).remove(group, person.peer());
    a.group_take(group, a.id, &removal.entry, 2_000)
        .await
        .unwrap();
    let removed = a.group_commit(group, true, 2_000).await.unwrap().unwrap();
    let after = a.group_seal(group, "after").await.unwrap();

    let given = |heads: Vec<(u64, _)>| heads.into_iter().map(|head| head.1).collect::<Vec<_>>();
    let mut expected = added.entries.clone();
    expected.push(during);
    expected.extend(&removed.entries);
    assert_eq!(
        given(a.group_heads(group, guest.id).await.unwrap()),
        expected
    );
    assert!(
        a.group_bodies(group, guest.id, &[after])
            .await
            .unwrap()
            .is_empty()
    );
    let everything = given(a.group_heads(group, b.id).await.unwrap());
    assert_eq!((everything.len(), everything.last()), (10, Some(&after)));

    // It gets every change that the Commit reflects, but nobody's queue or push handle. No Commit
    // reflects a title, so it does not get the one of the founder.
    let facts = a.group_facts(group, guest.id).await.unwrap();
    assert_eq!(facts.len(), a.group_look(group).await.unwrap().changes - 1);
    assert!(facts.contains(&entry_hash(&entries[0])));
    assert!(a.group_facts(group, b.id).await.unwrap().len() > facts.len());

    let taken = carry(group, a, &guest, 2_000).await.unwrap();
    assert!(taken.iter().any(|taken| taken.removed_me));
    let status = guest.group_status(group).await.unwrap();
    assert_eq!(status.phase, GroupPhase::Left);
}

/// The lost phone holds the keys of its account, so it can sign its old list again at any time. The
/// devices of the group may have heard of the revoke only, not of the shorter list.
#[tokio::test]
async fn a_revoked_device_does_not_come_back_by_its_old_list() {
    let mut team = team(3).await;
    let group = team.group;
    let owner = TestPerson::new(2);
    let lost = phone(&owner, 112, &[102, 112]).await;
    let list = |seq| owner.record(&[102, 112], seq).entry;
    let revoke = owner.revoke(112, 2).entry;
    let a = &team.phones[0];
    let take = async |entry: &[u8]| a.group_take(group, a.id, entry, 2_000).await;
    let ask = async |wall| {
        take(&lost.group_ask(group, wall).await.unwrap())
            .await
            .unwrap()
    };
    let handed = async |made: MadeCommit, to: &Phone| {
        carry(group, a, to, 2_000).await.unwrap();
        let hashes = &made.entries[..1];
        a.group_handed(group, hashes, to.id).await.unwrap();
    };
    take(&list(20)).await.unwrap();
    ask(2_000).await;
    let made = a.group_commit(group, false, 2_000).await.unwrap();
    handed(made.unwrap(), &team.phones[1]).await;
    carry(group, a, &lost, 2_000).await.unwrap();
    assert!(members(&lost, group).await.contains(&lost.id));

    // Nobody else can sign it, and what somebody else signs says nothing of this phone.
    let mut forged = revoke.clone();
    *forged.last_mut().unwrap() ^= 1;
    assert_eq!(refused(take(&forged).await), ErrorCode::InvalidMessage);
    take(&team.person(2).revoke(112, 2).entry).await.unwrap();
    assert!(a.group_commit(group, true, 2_000).await.unwrap().is_none());

    assert!(take(&revoke).await.unwrap().fresh);
    assert!(!take(&revoke).await.unwrap().fresh);
    let made = a.group_commit(group, true, 2_000).await.unwrap();
    handed(made.expect("a Commit takes the phone out"), &team.phones[1]).await;
    let taken = carry(group, a, &lost, 2_000).await.unwrap();
    assert!(taken.iter().any(|taken| taken.removed_me));

    for seq in [30, 40] {
        take(&list(seq)).await.unwrap();
        ask(seq * 100).await;
        let made = a.group_commit(group, false, 5_000).await.unwrap();
        assert!(made.is_none(), "there is nothing for a Commit to do");
        a.group_prune(group, 5_000).await.unwrap();
    }

    // Who comes later hears of the revoke with the rest.
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        take(entry).await.unwrap();
    }
    let made = a.group_commit(group, false, 5_000).await.unwrap();
    handed(made.unwrap(), &guest).await;
    team.phones.push(guest);
    for n in [0, 3] {
        team.phones[n].restart().await;
        let phone = &team.phones[n];
        for entry in [&list(50), &lost.group_ask(group, 6_000).await.unwrap()] {
            phone
                .group_take(group, phone.id, entry, 6_000)
                .await
                .unwrap();
        }
        phone.group_commit(group, false, 6_000).await.unwrap();
        let now = members(phone, group).await;
        assert!(now.contains(&team.phones[1].id) && !now.contains(&lost.id));
    }
}

/// It gets what the Commits up to its removal reflect, however long ago that was, and nothing that
/// was changed later. When it is invited again it gets everything.
#[tokio::test]
async fn a_removed_device_gets_no_change_from_after_its_time() {
    for later in [0, 8] {
        let team = team(3).await;
        let group = team.group;
        let [a, b, c] = &team.phones[..] else {
            panic!()
        };
        let take = async |entry: &[u8]| a.group_take(group, a.id, entry, 2_000).await.unwrap();
        let removal = team.person(0).remove(group, c.id.peer);
        take(&removal.entry).await;
        let handed = async |made: MadeCommit| {
            let hashes = &made.entries[..1];
            a.group_handed(group, hashes, b.id).await.unwrap();
        };
        handed(a.group_commit(group, true, 2_000).await.unwrap().unwrap()).await;
        let before = a.group_facts(group, c.id).await.unwrap();
        assert!(before.contains(&entry_hash(&removal.entry)));

        let rename = team.person(0).rename(group, 2, "climbing");
        let (_, guest, entries, _) = team.guest(10).await;
        take(&rename.entry).await;
        for entry in &entries {
            take(entry).await;
        }
        let secret = [&rename.entry, &entries[0], &entries[1]].map(|entry| entry_hash(entry));
        assert_eq!(a.group_facts(group, c.id).await.unwrap(), before);
        // Now a Commit reflects them, and the state of the removal is gone after some more.
        handed(a.group_commit(group, false, 2_000).await.unwrap().unwrap()).await;
        for _ in 0..later {
            let made = a.group_make(group, None, &[], &[], &[], 2_000).await;
            handed(made.unwrap()).await;
        }
        let states = a.group_look(group).await.unwrap().states;
        let held = states.iter().any(|state| state.epoch == 2);
        assert_eq!(held, later == 0);
        assert_eq!(a.group_facts(group, c.id).await.unwrap(), before);
        let bodies = a.group_bodies(group, c.id, &secret).await.unwrap();
        assert!(bodies.is_empty());
        let shown = a.group_shown(group, &secret, &[c.id, guest.id, b.id]).await;
        let shown: Vec<_> = shown.unwrap().iter().map(Vec::len).collect();
        assert_eq!(shown, [0, 3, 3]);

        let taken = carry(group, a, c, 2_000).await.unwrap();
        assert!(taken.iter().any(|taken| taken.removed_me));

        let (person, first) = (team.person(2), StayId(group.0));
        let accept = person.accept(group, "again", team.person(0), first, &[removal.id]);
        take(&accept.entry).await;
        let facts = a.group_facts(group, c.id).await.unwrap();
        assert!(secret.iter().all(|hash| facts.contains(hash)));
        // All but the title of before.
        assert_eq!(facts.len() + 1, a.group_look(group).await.unwrap().changes);
    }
}

#[tokio::test]
async fn a_device_without_a_leaf_gets_changes_and_its_welcome_only() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    a.group_seal(group, "before").await.unwrap();
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries[..2] {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let changes = a.group_look(group).await.unwrap().changes;
    assert_eq!(a.group_facts(group, guest.id).await.unwrap().len(), changes);
    assert!(a.group_heads(group, guest.id).await.unwrap().is_empty());

    let card = a.group_facts(group, b.id).await.unwrap();
    let cards = a.group_bodies(group, b.id, &card).await.unwrap();
    let card = cards.iter().find(|entry| entry[2] == 7).unwrap();
    let (_, commit) = step(b, group).await;
    let text = b.group_seal(group, "hello").await.unwrap();
    let text = b
        .group_bodies(group, b.id, &[text])
        .await
        .unwrap()
        .remove(0);
    for entry in [card, &commit, &text] {
        let take = a.group_take(group, guest.id, entry, 2_000).await;
        assert_eq!(refused(take), ErrorCode::AccountRestricted);
    }
    let rename = team.person(0).rename(group, 2, "climbing");
    carry(group, a, &guest, 2_000).await.unwrap();
    for entry in [&rename.entry, &entries[2]] {
        assert!(
            guest
                .group_take(group, guest.id, entry, 2_000)
                .await
                .unwrap()
                .fresh
        );
    }
    // It gives the change and what it asks with itself.
    let joins = a.group_look(group).await.unwrap().joins;
    assert_eq!(carry(group, &guest, a, 2_000).await.unwrap().len(), 2);
    let look = a.group_look(group).await.unwrap();
    assert_eq!((look.changes, look.joins), (changes + 1, joins + 1));
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let heads = a.group_heads(group, guest.id).await.unwrap();
    let heads: Vec<_> = heads.into_iter().map(|head| head.1).collect();
    assert_eq!(heads, made.entries);
    let look = a.group_look(group).await.unwrap();
    let kinds: Vec<_> = heads
        .iter()
        .map(|hash| {
            look.entries
                .iter()
                .find(|entry| entry.0 == *hash)
                .unwrap()
                .1
        })
        .collect();
    assert_eq!(kinds, [COMMIT, WELCOME, REFLECTED]);
    carry(group, a, &guest, 2_000).await.unwrap();
    assert_eq!(tip(&guest, group).await, tip(a, group).await);
    assert_eq!(
        guest.group_status(group).await.unwrap().phase,
        GroupPhase::Member
    );
}

#[tokio::test]
async fn a_stranger_gets_nothing() {
    let team = team(2).await;
    let group = team.group;
    let a = &team.phones[0];
    a.group_seal(group, "hello").await.unwrap();
    let person = TestPerson::new(10);
    let stranger = person.device(110);
    assert!(a.group_facts(group, stranger).await.unwrap().is_empty());
    assert!(a.group_heads(group, stranger).await.unwrap().is_empty());
    let all: Vec<_> = a
        .group_look(group)
        .await
        .unwrap()
        .entries
        .iter()
        .map(|entry| entry.0)
        .collect();
    assert!(
        a.group_bodies(group, stranger, &all)
            .await
            .unwrap()
            .is_empty()
    );
    let before = a.group_look(group).await.unwrap();
    let rename = team.person(0).rename(group, 2, "climbing");
    let take = a.group_take(group, stranger, &rename.entry, 2_000).await;
    assert_eq!(refused(take), ErrorCode::AccountRestricted);
    assert_eq!(a.group_look(group).await.unwrap(), before);
}

/// 2 is out. A device of it that no Commit here knows gives one `Leave` for each stay and nothing else, or
/// it could go on for ever: each newer record of its own counts. A device that a Commit took out may still
/// have a change of somebody else that nobody here has.
#[tokio::test]
async fn whoever_is_out_gives_one_leave_and_no_news_of_itself() {
    let team = team(3).await;
    let group = team.group;
    let [a, _, c] = &team.phones[..] else {
        panic!()
    };
    let (person, stay) = (team.person(2), team.accepts[1].stay);
    let removal = team.person(0).remove(group, person.peer());
    let taken = a.group_take(group, a.id, &removal.entry, 2_000).await;
    taken.unwrap();
    let made = a.group_commit(group, true, 2_000).await.unwrap().unwrap();
    let handed = a.group_handed(group, &made.entries[..1], team.phones[1].id);
    handed.await.unwrap();

    let stranger = person.device(113);
    let other = team.person(1).leave(group, &[team.accepts[0].stay]);
    let unknown = StayId([7; 32]);
    let refuses = async |change: &TestChange| {
        let before = a.group_look(group).await.unwrap();
        let take = a.group_take(group, stranger, &change.entry, 2_000).await;
        assert_eq!(refused(take), ErrorCode::AccountRestricted);
        assert_eq!(a.group_look(group).await.unwrap(), before);
    };
    refuses(&person.record(&[103], 20)).await;
    refuses(&person.leave(group, &[unknown])).await;
    refuses(&other).await;
    let leave = person.leave(group, &[stay]);
    let taken = a.group_take(group, stranger, &leave.entry, 2_000).await;
    assert!(taken.unwrap().fresh);
    refuses(&person.leave(group, &[stay, unknown])).await;

    let taken = a.group_take(group, c.id, &other.entry, 2_000).await;
    assert!(taken.unwrap().fresh);
}

/// Somebody is out who knows this device's queue.
#[tokio::test]
async fn a_queue_that_somebody_knows_goes_when_it_may() {
    let mut team = team(6).await;
    let group = team.group;
    let mut out = team.phones.split_off(2).into_iter();
    let (founder, a) = (team.person(0), team.phones[0].id);
    let person = |n: usize| team.peer(n);
    let b = &team.phones[1];
    let remove = async |n: usize| {
        let change = founder.remove(group, person(n));
        b.group_take(group, a, &change.entry, 2_000).await.unwrap();
    };
    let queue = async |read, now| b.group_own_queue(group, read, now).await.unwrap();
    let ms = 600_000;
    let first = 1_000 * ms;
    // It has none, and then one that nobody knows who is out.
    remove(5).await;
    assert_eq!(queue(true, first).await, OwnQueue::Stays);
    b.group_new_queue(group).await.unwrap();
    assert_eq!(queue(true, first).await, OwnQueue::Stays);

    remove(4).await;
    assert_eq!(queue(false, first).await, OwnQueue::Unread);
    // Another branch wins as far as this device knows, and only a Welcome brings it there.
    let c = out.next().unwrap();
    let commits = (69..=100).map(|epoch| (epoch, CommitHash([epoch as u8; 32])));
    let claim = c.group_claim(group, commits.collect()).await.unwrap();
    b.group_judge(group, c.id, &claim, first).await.unwrap();
    assert!(b.group_status(group).await.unwrap().lost);
    assert_eq!(queue(true, first).await, OwnQueue::Stays);
    // The one who said that is out too.
    remove(2).await;
    assert_eq!(queue(true, first).await, OwnQueue::Goes);
    assert_eq!(queue(true, first).await, OwnQueue::Stays);

    b.group_new_queue(group).await.unwrap();
    remove(3).await;
    let later = OwnQueue::Later(first + ms);
    assert_eq!(queue(true, first + ms - 1).await, later);
    // A clock that was set back a little, or much.
    assert_eq!(queue(true, first - ms + 1).await, later);
    assert_eq!(queue(true, first - ms).await, OwnQueue::Goes);

    // It is out itself.
    b.group_new_queue(group).await.unwrap();
    remove(1).await;
    assert_eq!(queue(true, 2 * first).await, OwnQueue::Stays);
}

/// A removed person still has the right to invite from before, and their other accounts say yes to that. It
/// looks like somebody who came and went while this device was off.
#[tokio::test]
async fn whoever_is_out_makes_no_member_change_its_queue_again() {
    let team = team(3).await;
    let (group, a, b) = (team.group, team.phones[0].id, &team.phones[1]);
    let (out, stay) = (team.person(2), team.accepts[1].stay);
    let mut now = 1_000_000_000;
    let mut after = async |change: TestChange| {
        let taken = b.group_take(group, a, &change.entry, 2_000);
        assert!(taken.await.unwrap().fresh);
        now += 600_000;
        b.group_own_queue(group, true, now).await.unwrap()
    };
    b.group_new_queue(group).await.unwrap();
    let removal = team.person(0).remove(group, out.peer());
    assert_eq!(after(removal).await, OwnQueue::Goes);
    b.group_new_queue(group).await.unwrap();
    for n in 60..65 {
        let accept = TestPerson::new(n).accept(group, "nobody", out, stay, &[]);
        assert_eq!(after(accept).await, OwnQueue::Stays);
    }
    let status = b.group_status(group).await.unwrap();
    assert_eq!(status.roster.people.len(), 2);
}

/// A device that nobody here knows yet put 65 entries into this device's queue. One more than wait.
#[tokio::test]
async fn what_waits_for_its_giver_has_a_limit_and_an_end() {
    let team = team(2).await;
    let (group, a, founder) = (team.group, &team.phones[0], team.person(0));
    let (guest, phone, entries, _) = team.guest(10).await;
    let mut put = Vec::new();
    for n in 0..65 {
        let change = guest.accept(group, &format!("{n}"), founder, StayId(group.0), &[]);
        let taken = a.group_take_queued(group, phone.id, &change.entry, 2_000 + n);
        assert!(!taken.await.unwrap().fresh);
        put.push((phone.id, change.entry));
    }
    // The same one again takes no place.
    let again = a.group_take_queued(group, phone.id, &put[64].1, 2_100);
    again.await.unwrap();
    assert!(a.group_held(group).await.unwrap().is_empty());
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_200).await.unwrap();
    }
    assert_eq!(a.group_held(group).await.unwrap(), put[1..]);

    // One that is taken, by whatever way, waits no longer.
    let taken = a.group_take_queued(group, phone.id, &put[1].1, 2_300);
    assert!(taken.await.unwrap().fresh);
    assert_eq!(a.group_held(group).await.unwrap(), put[2..]);
    // The others for as long as in the queue.
    a.group_prune(group, 2_010 + DAY).await.unwrap();
    assert_eq!(a.group_held(group).await.unwrap(), put[10..]);
}

/// Gives `entry` to `phone` again and again, each time with the next write of the transaction
/// failing, until none is left to fail. Then once more with each fault at the commit itself.
async fn dying(phone: &Phone, group: GroupId, from: DeviceId, entry: &[u8]) -> u32 {
    let before = phone.group_look(group).await.unwrap();
    let mut writes = 0;
    for fault in [CommitFault::WriteDenied, CommitFault::BeforeCommit] {
        phone.message_fault(fault).await;
        let take = phone.group_take(group, from, entry, 2_000).await;
        assert_eq!(refused(take), ErrorCode::StorageUncertain);
        assert_eq!(phone.group_look(group).await.unwrap(), before);
    }
    loop {
        phone.group_fail_in(Some(writes)).await.unwrap();
        // The last time every write is there and the answer is lost after the commit.
        let take = phone.group_take(group, from, entry, 2_000).await;
        if phone.group_fail_in(None).await.unwrap().is_some() {
            assert!(take.unwrap().fresh);
            return writes;
        }
        assert_eq!(refused(take), ErrorCode::StorageUncertain);
        assert_eq!(
            phone.group_look(group).await.unwrap(),
            before,
            "write {writes}"
        );
        writes += 1;
    }
}

#[tokio::test]
async fn a_death_at_any_write_ends_the_same() {
    let mut team = team(3).await;
    let group = team.group;
    let (_, mut guest, entries, _) = team.guest(10).await;
    let [a, dies, lives] = &mut team.phones[..] else {
        panic!()
    };
    let text = a.group_seal(group, "hello").await.unwrap();
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    a.group_commit(group, false, 2_000).await.unwrap();
    // A text, a change, a Commit that is followed, and a Welcome that is entered.
    let look = a.group_look(group).await.unwrap();
    let hash = |kind| {
        look.entries
            .iter()
            .rev()
            .find(|entry| entry.1 == kind)
            .unwrap()
            .0
    };
    let get = async |hash| {
        a.group_bodies(group, a.id, &[hash])
            .await
            .unwrap()
            .remove(0)
    };
    for entry in [
        &entries[0],
        &entries[1],
        &get(text).await,
        &get(hash(COMMIT)).await,
    ] {
        assert!(dying(dies, group, a.id, entry).await > 2);
        dies.restart().await;
        lives.group_take(group, a.id, entry, 2_000).await.unwrap();
        let mut looks = [
            dies.group_look(group).await.unwrap(),
            lives.group_look(group).await.unwrap(),
        ];
        for look in &mut looks {
            // The only line that is about the device's own person.
            assert_eq!(look.messages.remove(0).0, START);
        }
        assert_eq!(looks[0], looks[1]);
    }
    for fact in a.group_facts(group, guest.id).await.unwrap() {
        guest
            .group_take(group, a.id, &get(fact).await, 2_000)
            .await
            .unwrap();
    }
    for kind in [COMMIT, REFLECTED, WELCOME] {
        assert!(dying(&guest, group, a.id, &get(hash(kind)).await).await > 0);
        guest.restart().await;
    }
    assert_eq!(tip(&guest, group).await, tip(a, group).await);
    assert_eq!(tip(dies, group).await, tip(a, group).await);

    // The transaction is complete, and only its answer is lost.
    let (last, commit) = step(a, group).await;
    dies.message_fault(CommitFault::AfterCommit).await;
    let take = dies.group_take(group, a.id, &commit, 2_000).await;
    assert_eq!(refused(take), ErrorCode::StorageUncertain);
    dies.restart().await;
    assert_eq!(tip(dies, group).await, (3, last));
    assert!(
        !dies
            .group_take(group, a.id, &commit, 2_000)
            .await
            .unwrap()
            .fresh
    );
}

#[tokio::test]
async fn change_lines_appear_once() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, _] = &team.phones[..] else {
        panic!()
    };
    let (_, _guest, entries, _) = team.guest(10).await;
    let changes = [
        entries[0].clone(),
        team.person(0).rename(group, 2, "climbing").entry,
        team.person(2).leave(group, &[team.accepts[1].stay]).entry,
        team.person(0)
            .remove(group, TestPerson::new(10).peer())
            .entry,
        // Not the owner's to sign, so nothing changed.
        team.person(1).rename(group, 3, "mine").entry,
        team.person(1).remove(group, team.peer(0)).entry,
    ];
    let start = (START, "person 2".to_owned(), false);
    let look = b.group_look(group).await.unwrap();
    // What the group was when it came in is no news.
    assert_eq!(look.messages, std::slice::from_ref(&start));
    for change in changes.iter().chain(&changes) {
        for phone in [a, b] {
            phone.group_take(group, a.id, change, 2_000).await.unwrap();
        }
    }
    let lines = [
        start,
        (JOINED, "guest 10".to_owned(), false),
        (RENAMED, "climbing".to_owned(), false),
        (LEFT, "person 3".to_owned(), false),
        (REMOVED, "guest 10".to_owned(), false),
    ];
    let look = b.group_look(group).await.unwrap();
    assert_eq!((look.messages, look.unread), (lines.to_vec(), 0));
    let keys: Vec<_> = b
        .messages()
        .await
        .unwrap()
        .load_messages(group, None, 50)
        .await
        .unwrap()
        .items;
    assert!(keys.iter().all(|view| !view.outgoing && view.read_by == 0));
    let summary = b
        .messages()
        .await
        .unwrap()
        .list_conversations(None, 50)
        .await
        .unwrap()
        .items;
    let summary = summary[0].group.clone().unwrap();
    assert_eq!((summary.title.as_str(), summary.members), ("climbing", 2));
}

/// The first name of a group is no news either.
#[tokio::test]
async fn a_new_group_has_no_lines() {
    let team = team(1).await;
    let look = team.phones[0].group_look(team.group).await.unwrap();
    assert_eq!(look.messages, []);
}

/// The app reads a conversation again when its revision has changed.
#[tokio::test]
async fn a_change_of_what_is_shown_has_a_new_revision() {
    let team = team(2).await;
    let group = team.group;
    let a = &team.phones[0];
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let shown = async || {
        let messages = guest.messages().await.unwrap();
        let page = messages.list_conversations(None, 50).await.unwrap();
        let shown = page.items.into_iter().find(|shown| shown.id == group);
        let shown = shown.unwrap();
        let summary = shown.group.unwrap();
        let what = (summary.title, summary.members, summary.phase, shown.unread);
        (what, shown.change_revision)
    };
    let hashes = a.group_facts(group, guest.id).await.unwrap();
    let heads = a.group_heads(group, guest.id).await.unwrap();
    let heads = heads.into_iter().map(|(_, hash)| hash);
    let mut before = shown().await;
    assert_eq!(before.0.2, GroupPhase::Joining);
    for hash in hashes.into_iter().chain(heads) {
        for entry in a.group_bodies(group, guest.id, &[hash]).await.unwrap() {
            guest.group_take(group, a.id, &entry, 2_000).await.unwrap();
            let after = shown().await;
            assert!(before.0 == after.0 || before.1 != after.1);
            before = after;
        }
    }
    assert_eq!(before.0.2, GroupPhase::Member);
}

#[tokio::test]
async fn a_device_that_lost_its_state_comes_back_with_a_new_welcome() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let ask = b.group_ask(group, 5_000).await.unwrap();
    a.group_take(group, b.id, &ask, 5_000).await.unwrap();
    let made = a.group_commit(group, false, 5_000).await.unwrap().unwrap();
    let old = tip(b, group).await;
    let taken = carry(group, a, b, 5_000).await.unwrap();
    // The Commit that takes the old leaf out comes first. The old state stays until the Welcome.
    assert!(
        taken
            .iter()
            .any(|taken: &Taken| taken.cannot_follow && !taken.moved && !taken.removed_me)
    );
    assert_eq!(taken.iter().filter(|taken| taken.moved).count(), 1);
    assert_ne!(tip(b, group).await, old);
    assert_eq!(tip(b, group).await, (2, made.commit));
    carry(group, a, c, 5_000).await.unwrap();
    // A Welcome that this device did not ask for changes nothing.
    let text = c.group_seal(group, "welcome back").await.unwrap();
    let entry = c
        .group_bodies(group, b.id, &[text])
        .await
        .unwrap()
        .remove(0);
    assert_eq!(
        b.group_take(group, c.id, &entry, 5_000)
            .await
            .unwrap()
            .stored
            .len(),
        1
    );
    assert_eq!(members(c, group).await, members(b, group).await);
}

/// `b` went so far on a branch of its own that it has no state left to follow the others from. The
/// Commit that brings it back still tells it who else came and went.
#[tokio::test]
async fn a_device_that_came_back_serves_everyone_their_part() {
    let team = team(4).await;
    let group = team.group;
    let [a, b, gone, d] = &team.phones[..] else {
        panic!()
    };
    let before = text(a, group, b.id, "before").await;
    b.group_take(group, a.id, &before, 2_000).await.unwrap();
    for _ in 0..7 {
        step(b, group).await;
    }
    for _ in 0..8 {
        let (_, commit) = step(a, group).await;
        a.group_handed(group, &[entry_hash(&commit)], d.id)
            .await
            .unwrap();
    }
    let ask = b.group_ask(group, 5_000).await.unwrap();
    let (_, guest, entries, _) = team.guest(10).await;
    let removal = team.person(0).remove(group, team.peer(2));
    for entry in entries.iter().chain([&ask, &removal.entry]) {
        a.group_take(group, a.id, entry, 5_000).await.unwrap();
    }
    let made = a.group_commit(group, false, 5_000).await.unwrap().unwrap();
    let after = text(a, group, b.id, "after").await;
    let taken = carry(group, a, b, 5_000).await.unwrap();
    assert!(taken.iter().any(|taken| taken.cannot_follow));
    assert_eq!(tip(b, group).await, (10, made.commit));
    assert_eq!(states_of(b, group, COMMIT).await, [DONE; 17]);

    let given = async |to: DeviceId| {
        let heads = b.group_heads(group, to).await.unwrap();
        heads.into_iter().map(|head| head.1).collect::<Vec<_>>()
    };
    let (before, after) = (entry_hash(&before), entry_hash(&after));
    let to_guest = given(guest.id).await;
    assert!(!to_guest.contains(&before), "it is from before its time");
    assert!(to_guest.contains(&made.entries[0]) && to_guest.contains(&after));
    let to_gone = given(gone.id).await;
    assert_eq!(to_gone, [], "nothing tells which Commit took it out");
    let facts = b.group_facts(group, gone.id).await.unwrap();
    assert_eq!(facts, [entry_hash(&removal.entry)]);
    let to_member = given(d.id).await;
    assert!(
        [before, made.entries[0], after]
            .iter()
            .all(|hash| to_member.contains(hash))
    );
}

/// `c` goes, a guest comes in later, and then `b` comes back. It cannot tell which of the Commits it
/// missed took `c` out, so it gives `c` only what ended its time, whatever that was. The guest and
/// the log are not for `c`. `a`, which followed everything, gives what the removal reflects.
#[tokio::test]
async fn a_device_that_came_back_tells_who_left_only_that() {
    for how in ["removed", "left", "device revoked"] {
        let team = team(4).await;
        let group = team.group;
        let [a, b, c, d] = &team.phones[..] else {
            panic!()
        };
        let take = async |entry: &[u8]| a.group_take(group, a.id, entry, 5_000).await.unwrap();
        let commit = async || {
            let made = a.group_commit(group, false, 5_000).await.unwrap().unwrap();
            let hashes = &made.entries[..1];
            a.group_handed(group, hashes, d.id).await.unwrap();
            made
        };
        for _ in 0..7 {
            step(b, group).await;
        }
        for _ in 0..8 {
            let (_, commit) = step(a, group).await;
            let hashes = [entry_hash(&commit)];
            a.group_handed(group, &hashes, d.id).await.unwrap();
        }
        let end = match how {
            "removed" => team.person(0).remove(group, c.id.peer),
            "left" => team.person(2).leave(group, &[team.accepts[1].stay]),
            _ => team.person(2).record(&[99], 20),
        };
        take(&end.entry).await;
        let removal = commit().await;
        let (_, guest, entries, _) = team.guest(10).await;
        for entry in &entries {
            take(entry).await;
        }
        let added = commit().await;
        let text = a.group_seal(group, "after").await.unwrap();
        take(&b.group_ask(group, 5_000).await.unwrap()).await;
        let back = commit().await;
        carry(group, a, b, 5_000).await.unwrap();
        assert_eq!(tip(b, group).await, (12, back.commit), "{how}");

        let secret = [&entries[0], &entries[1]].map(|entry| entry_hash(entry));
        let mut later = vec![added.entries[0], text, back.entries[0]];
        later.extend(&secret);
        for giver in [a, b] {
            let facts = giver.group_facts(group, c.id).await.unwrap();
            assert!(facts.contains(&entry_hash(&end.entry)), "{how}");
            assert!(!secret.iter().any(|hash| facts.contains(hash)), "{how}");
            let heads = giver.group_heads(group, c.id).await.unwrap();
            assert!(!heads.iter().any(|head| later.contains(&head.1)), "{how}");
            let bodies = giver.group_bodies(group, c.id, &later).await.unwrap();
            assert!(bodies.is_empty(), "{how}");
            let shown = giver.group_shown(group, &later, &[c.id]).await.unwrap();
            assert!(shown[0].is_empty(), "{how}");
        }
        assert_eq!(b.group_facts(group, c.id).await.unwrap().len(), 1, "{how}");
        assert!(b.group_heads(group, c.id).await.unwrap().is_empty());
        assert!(!b.group_heads(group, guest.id).await.unwrap().is_empty());

        carry(group, b, c, 5_000).await.unwrap();
        let status = c.group_status(group).await.unwrap();
        assert!(!status.roster.allows(c.id), "{how}");
        carry(group, a, c, 5_000).await.unwrap();
        let status = c.group_status(group).await.unwrap();
        assert_eq!(status.phase, GroupPhase::Left, "{how}");
        let heads = a.group_heads(group, c.id).await.unwrap();
        assert_eq!(heads.last().unwrap().1, removal.entries[0]);
    }
}

/// `b` has heard of everything and could not follow yet, so `c` still has its leaf there. What the
/// others did since is not for `c`, and `b` cannot tell what of it is from before `c` went.
#[tokio::test]
async fn a_device_that_is_behind_gives_nothing_new_to_who_was_removed() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let take = async |entry: &[u8]| a.group_take(group, a.id, entry, 2_000).await.unwrap();
    let before = text(a, group, b.id, "before").await;
    let removal = team.person(0).remove(group, c.id.peer);
    take(&removal.entry).await;
    let removed = a.group_commit(group, true, 2_000).await.unwrap().unwrap();
    a.group_handed(group, &removed.entries, b.id).await.unwrap();
    let (_, _, entries, _) = team.guest(10).await;
    for entry in &entries {
        take(entry).await;
    }
    let added = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let after = text(a, group, b.id, "after").await;
    let added = body(a, group, &added).await;
    let all = [
        &before,
        &removal.entry,
        &entries[0],
        &entries[1],
        &added,
        &after,
    ];
    for entry in all {
        b.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    assert!(members(b, group).await.contains(&c.id));

    let facts = b.group_facts(group, c.id).await.unwrap();
    assert!(facts.contains(&entry_hash(&removal.entry)));
    let secret = [&entries[0], &entries[1], &added, &after].map(|entry| entry_hash(entry));
    assert!(!secret.iter().any(|hash| facts.contains(hash)));
    let heads = b.group_heads(group, c.id).await.unwrap();
    assert!(heads.iter().any(|head| head.1 == entry_hash(&before)));
    assert!(!heads.iter().any(|head| secret.contains(&head.1)));
    assert!(
        b.group_bodies(group, c.id, &secret)
            .await
            .unwrap()
            .is_empty()
    );

    let removed = body(a, group, &removed).await;
    b.group_take(group, a.id, &removed, 2_000).await.unwrap();
    assert_eq!(tip(b, group).await, tip(a, group).await);
    let taken = carry(group, b, c, 2_000).await.unwrap();
    assert!(taken.iter().any(|taken| taken.removed_me));
    let facts = b.group_facts(group, c.id).await.unwrap();
    assert!(!secret.iter().any(|hash| facts.contains(hash)));
}

/// `b` never has the state before the Commit that brings it back, so it cannot tell which entry of
/// that Commit is true. `d` has that state and hears of the Commit from `b` alone.
#[tokio::test]
async fn a_device_that_came_back_passes_on_the_real_commit() {
    for case in ["false first", "real last", "false last", "false list"] {
        let team = team(4).await;
        let group = team.group;
        let [a, b, gone, d] = &team.phones[..] else {
            panic!()
        };
        let before = text(a, group, b.id, "before").await;
        b.group_take(group, a.id, &before, 2_000).await.unwrap();
        for _ in 0..7 {
            step(b, group).await;
        }
        for _ in 0..8 {
            let (_, commit) = step(a, group).await;
            d.group_take(group, a.id, &commit, 2_000).await.unwrap();
            a.group_handed(group, &[entry_hash(&commit)], d.id)
                .await
                .unwrap();
        }
        let ask = b.group_ask(group, 5_000).await.unwrap();
        let (_, guest, entries, _) = team.guest(10).await;
        let removal = team.person(0).remove(group, team.peer(2));
        for entry in entries.iter().chain([&ask, &removal.entry]) {
            a.group_take(group, a.id, entry, 5_000).await.unwrap();
        }
        for phone in [b, d] {
            carry(group, a, phone, 5_000).await.unwrap();
        }
        let made = a.group_commit(group, false, 5_000).await.unwrap().unwrap();
        let mut entries = Vec::new();
        for hash in &made.entries {
            let entry = a.group_bodies(group, b.id, &[*hash]).await.unwrap();
            entries.extend(entry);
        }
        let [real, welcome, reflected] = &entries[..] else {
            panic!()
        };
        let mut commits = a.group_status(group).await.unwrap().tip.commits;
        commits[9].1 = CommitHash([7; 32]);
        let false_list = with_commits(group, welcome, commits);
        let fakes = [
            with_ids(group, real, Vec::new()),
            with_parent(group, real, tip(b, group).await.1),
        ];
        let [no_ids, other_parent] = &fakes;
        let order = match case {
            "false first" => vec![no_ids, other_parent, real, welcome, reflected],
            "real last" => vec![no_ids, other_parent, welcome, reflected, real],
            "false last" => vec![real, welcome, reflected, no_ids, other_parent],
            _ => vec![no_ids, real, &false_list, reflected],
        };
        for entry in order {
            b.group_take(group, d.id, entry, 5_000).await.unwrap();
        }
        assert_eq!(tip(b, group).await, (10, made.commit), "{case}");

        carry(group, b, d, 5_000).await.unwrap();
        assert_eq!(tip(d, group).await, (10, made.commit), "{case}");
        let given = async |to: DeviceId| {
            let heads = b.group_heads(group, to).await.unwrap();
            heads.into_iter().map(|head| head.1).collect::<Vec<_>>()
        };
        assert_eq!(given(gone.id).await, [], "{case}");
        assert!(given(guest.id).await.contains(&made.entries[0]), "{case}");
        assert!(
            !given(guest.id).await.contains(&entry_hash(&before)),
            "{case}"
        );
    }
}

/// A branch that lost took the guest in later than the one that won. An entry that names a Commit of
/// it as parent must not make `b` believe that the guest came then.
#[tokio::test]
async fn a_false_parent_takes_nothing_from_what_a_guest_gets() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        for phone in [a, b] {
            phone
                .group_take(group, phone.id, entry, 2_000)
                .await
                .unwrap();
        }
    }
    for _ in 0..2 {
        let (_, commit) = step(b, group).await;
        b.group_handed(group, &[entry_hash(&commit)], a.id)
            .await
            .unwrap();
    }
    let lost = b.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let mut chain = vec![body(a, group, &made).await];
    // Then the list of the current state starts at epoch 6, with a Commit whose parent it does not say.
    for _ in 3..=37 {
        chain.push(step(a, group).await.1);
    }
    for commit in &chain {
        b.group_take(group, a.id, commit, 2_000).await.unwrap();
    }
    assert_eq!(tip(b, group).await, tip(a, group).await);
    let commits = b.group_status(group).await.unwrap().tip.commits;
    assert_eq!((commits.len(), commits[0].0), (TIP_COMMITS, 6));

    for (epoch, real) in (2..).zip(&chain) {
        if [6, 7, 36, 37].contains(&epoch) {
            let fake = with_parent(group, real, lost.commit);
            b.group_take(group, a.id, &fake, 2_000).await.unwrap();
        }
    }
    let heads = b.group_heads(group, guest.id).await.unwrap();
    assert!(heads.iter().any(|head| head.1 == made.entries[0]));
}

/// `b` comes back by a Welcome, and what it has of the branch breaks off before the Commit that took
/// the guest in: the list is full, or one hash in it is false.
#[tokio::test]
async fn a_guest_gets_nothing_from_before_its_time_when_the_record_breaks_off() {
    for (epoch, false_list) in [(34, false), (35, false), (20, true)] {
        for stays in [true, false] {
            let team = team(2).await;
            let group = team.group;
            let [a, b] = &team.phones[..] else { panic!() };
            let before = text(a, group, b.id, "before").await;
            b.group_take(group, a.id, &before, 2_000).await.unwrap();
            let (person, guest, entries, _) = team.guest(10).await;
            for entry in &entries {
                a.group_take(group, a.id, entry, 2_000).await.unwrap();
            }
            a.group_commit(group, false, 2_000).await.unwrap().unwrap();
            carry(group, a, b, 2_000).await.unwrap();
            for _ in 0..7 {
                step(b, group).await;
            }
            for _ in 3..epoch {
                let (_, commit) = step(a, group).await;
                a.group_handed(group, &[entry_hash(&commit)], guest.id)
                    .await
                    .unwrap();
            }
            let ask = b.group_ask(group, 5_000).await.unwrap();
            a.group_take(group, b.id, &ask, 5_000).await.unwrap();
            if !stays {
                let removal = team.person(0).remove(group, person.peer());
                a.group_take(group, a.id, &removal.entry, 5_000)
                    .await
                    .unwrap();
            }
            let made = a.group_commit(group, false, 5_000).await.unwrap().unwrap();
            if false_list {
                let mut commits = a.group_status(group).await.unwrap().tip.commits;
                commits[10].1 = CommitHash([7; 32]);
                let bodies = a
                    .group_bodies(group, b.id, &made.entries[1..2])
                    .await
                    .unwrap();
                let welcome = with_commits(group, &bodies[0], commits);
                b.group_take(group, a.id, &welcome, 5_000).await.unwrap();
            }
            carry(group, a, b, 5_000).await.unwrap();
            assert_eq!(tip(b, group).await, (epoch, made.commit));

            let heads = b.group_heads(group, guest.id).await.unwrap();
            let given = |hash| heads.iter().any(|head| head.1 == hash);
            assert!(!given(entry_hash(&before)), "{epoch} {stays}");
            // By which Commit a guest left, `b` cannot tell, so then it gives it none.
            assert_eq!(given(made.entries[0]), stays, "{epoch}");
            let bodies = b
                .group_bodies(group, guest.id, &[entry_hash(&before)])
                .await
                .unwrap();
            assert!(bodies.is_empty());
        }
    }
}

/// A group that made no Commit for a month has texts whose own Commit the log has forgotten.
#[tokio::test]
async fn a_text_outlives_the_commit_before_it() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, d] = &team.phones[..] else {
        panic!()
    };
    let quiet = text(a, group, b.id, "quiet").await;
    b.group_take(group, a.id, &quiet, 20 * DAY).await.unwrap();
    b.group_prune(group, 32 * DAY).await.unwrap();
    let (_, commit) = step(a, group).await;
    b.group_take(group, a.id, &commit, 32 * DAY).await.unwrap();
    assert_eq!(states_of(b, group, COMMIT).await, [DONE]);
    let heads = b.group_heads(group, d.id).await.unwrap();
    assert!(heads.iter().any(|head| head.1 == entry_hash(&quiet)));
}

/// `b` still has the state, but no longer the one before it nor any entry of its Commit.
#[tokio::test]
async fn a_forgotten_commit_comes_back_with_its_real_entry() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, d] = &team.phones[..] else {
        panic!()
    };
    let (_, real) = step(a, group).await;
    b.group_take(group, a.id, &real, 2_000).await.unwrap();
    d.group_take(group, a.id, &real, 20 * DAY).await.unwrap();
    b.group_prune(group, 40 * DAY).await.unwrap();
    let look = b.group_look(group).await.unwrap();
    assert_eq!((look.entries.len(), look.states.len()), (0, 1));

    let fake = with_ids(group, &real, vec![team.accepts[0].id]);
    b.group_take(group, d.id, &fake, 40 * DAY).await.unwrap();
    carry(group, d, b, 40 * DAY).await.unwrap();
    let heads = b.group_heads(group, d.id).await.unwrap();
    assert!(heads.iter().any(|head| head.1 == entry_hash(&real)));
}

/// Nothing signs which Commit a Welcome is of. Here it gives `b`, which cannot follow the Commit
/// itself, the state of another one, on which the real next Commit cannot work, whatever it names.
#[tokio::test]
async fn a_welcome_with_another_commits_name_costs_nobody_the_next_one() {
    let team = team(4).await;
    let group = team.group;
    let [a, b, rogue, d] = &team.phones[..] else {
        panic!()
    };
    let useless = team.person(2).record(&[103], 20);
    let ask = b.group_ask(group, 5_000).await.unwrap();
    for phone in [a, b, rogue, d] {
        phone
            .group_take(group, phone.id, &useless.entry, 5_000)
            .await
            .unwrap();
    }
    let made = rogue
        .group_make(group, None, &[ask], &[b.id], &[useless.id], 5_000)
        .await
        .unwrap();
    let theirs = rogue
        .group_bodies(group, a.id, &made.entries[1..])
        .await
        .unwrap();

    let (named, first) = step(a, group).await;
    let commits = a.group_status(group).await.unwrap().tip.commits;
    let next = a
        .group_make(group, None, &[], &[], &[useless.id], 5_000)
        .await
        .unwrap();
    let next = body(a, group, &next).await;
    d.group_take(group, a.id, &first, 5_000).await.unwrap();
    b.group_lose_keys(group).await.unwrap();
    for entry in [
        &first,
        &with_commits(group, &theirs[0], commits),
        &reflected_by(group, &theirs[1], named),
        &next,
    ] {
        b.group_take(group, rogue.id, entry, 5_000).await.unwrap();
    }
    assert_eq!(tip(b, group).await, (2, named));
    assert_eq!(states_of(b, group, COMMIT).await[2], NOT_OPENED);

    let ask = b.group_ask(group, 6_000).await.unwrap();
    a.group_take(group, b.id, &ask, 6_000).await.unwrap();
    a.group_handed(group, &[entry_hash(&next)], d.id)
        .await
        .unwrap();
    let made = a.group_commit(group, false, 6_000).await.unwrap().unwrap();
    for (from, to) in [(a, b), (b, d)] {
        carry(group, from, to, 6_000).await.unwrap();
        assert_eq!(tip(to, group).await, (4, made.commit));
    }
}

/// The state in the Welcome wins, as the device that was removed has no leaf in it. By its name it is
/// one that `b` went through before, so `b` goes on to its own newest state from there.
#[tokio::test]
async fn a_welcome_with_the_name_of_an_earlier_state_breaks_nothing() {
    let team = team(4).await;
    let group = team.group;
    let [_, b, rogue, d] = &team.phones[..] else {
        panic!()
    };
    let removal = team.person(0).remove(group, d.id.peer);
    for phone in [b, rogue] {
        let taken = phone.group_take(group, phone.id, &removal.entry, 5_000);
        taken.await.unwrap();
    }
    step(b, group).await;
    step(b, group).await;
    let commits = b.group_status(group).await.unwrap().tip.commits;
    let (named, newest) = (commits[2], commits[3]);
    let ask = b.group_ask(group, 5_000).await.unwrap();
    let (add, old, ids) = ([ask], [b.id, d.id], [removal.id]);
    let made = rogue.group_make(group, None, &add, &old, &ids, 5_000);
    let made = made.await.unwrap();
    let theirs = rogue.group_bodies(group, b.id, &made.entries[1..]).await;
    let theirs = theirs.unwrap();
    for entry in [
        &with_commits(group, &theirs[0], commits[..3].to_vec()),
        &reflected_by(group, &theirs[1], named.1),
    ] {
        b.group_take(group, rogue.id, entry, 5_000).await.unwrap();
    }
    assert_eq!(tip(b, group).await, newest);
    step(b, group).await;
}

/// The log forgets a Commit after 30 days, and another device may still have it a bit longer.
#[tokio::test]
async fn old_commits_of_my_own_branch_are_done() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let mut old = Vec::new();
    for _ in 0..8 {
        old.push(step(a, group).await);
    }
    for (_, commit) in &old {
        b.group_take(group, a.id, commit, 20 * DAY).await.unwrap();
    }
    a.group_handed(group, &[entry_hash(&old[7].1)], b.id)
        .await
        .unwrap();
    a.group_prune(group, 40 * DAY).await.unwrap();
    assert!(a.group_look(group).await.unwrap().entries.is_empty());
    let fake = with_parent(group, &old[3].1, old[0].0);
    let taken = a.group_take(group, b.id, &fake, 40 * DAY).await.unwrap();
    assert!(!taken.cannot_follow);
    for taken in carry(group, b, a, 40 * DAY).await.unwrap() {
        assert!(!taken.cannot_follow && !taken.moved && taken.parent.is_none());
    }
    let states = states_of(a, group, COMMIT).await;
    assert_eq!((states[0], &states[1..]), (NOT_OPENED, &[DONE; 9][..]));
}

/// `Leave`s of a person, more than one Commit can name. One of them counts if they name a `real` stay,
/// and else none.
fn noise(person: &TestPerson, group: GroupId, real: &[StayId]) -> Vec<Vec<u8>> {
    let leave = |n: u16| {
        let mut stays = real.to_vec();
        stays.push(StayId(std::array::from_fn(|at| n.to_be_bytes()[at % 2])));
        person.leave(group, &stays).entry
    };
    (0..1_900).map(leave).collect()
}
/// Gives `to` what `from` has for it, all changes at once.
async fn carry_all(group: GroupId, from: &Phone, to: &Phone) {
    let facts = from.group_facts(group, to.id).await.unwrap();
    let mut entries = Vec::new();
    while entries.len() < facts.len() {
        let rest = &facts[entries.len()..];
        entries.extend(from.group_bodies(group, to.id, rest).await.unwrap());
    }
    let (changes, others): (Vec<_>, Vec<_>) =
        entries.into_iter().partition(|entry| entry[2] == FACT);
    to.group_know(group, &changes).await.unwrap();
    for entry in others {
        to.group_take(group, from.id, &entry, 2_000).await.unwrap();
    }
    for (_, hash) in from.group_heads(group, to.id).await.unwrap() {
        for entry in from.group_bodies(group, to.id, &[hash]).await.unwrap() {
            if entry[2] != FACT {
                to.group_take(group, from.id, &entry, 2_000).await.unwrap();
            }
        }
    }
}

#[tokio::test]
async fn nobody_stays_by_signing_more_than_a_commit_can_name() {
    for removed in [true, false] {
        let team = team(3).await;
        let group = team.group;
        let [a, b, gone] = &team.phones[..] else {
            panic!()
        };
        let (person, stay) = (team.person(2), team.accepts[1].stay);
        let mut changes = if removed {
            let mut noise = noise(person, group, &[]);
            noise.push(team.person(0).remove(group, person.peer()).entry);
            noise
        } else {
            noise(person, group, &[stay])
        };
        // It also leaves a stay that it began and ended since.
        let back = person.accept(group, "x", team.person(1), team.accepts[0].stay, &[]);
        changes.push(person.leave(group, &[back.stay]).entry);
        changes.push(back.entry);
        for phone in [a, b] {
            phone.group_know(group, &changes).await.unwrap();
        }
        let made = a.group_commit(group, true, 2_000).await.unwrap().unwrap();
        let commit = body(a, group, &made).await;
        assert!(
            b.group_take(group, a.id, &commit, 2_000)
                .await
                .unwrap()
                .moved
        );
        assert!(!members(b, group).await.contains(&gone.id), "{removed}");

        // The rest counts for nothing, so what somebody new gets is as short as ever.
        a.group_handed(group, &made.entries, b.id).await.unwrap();
        let (_, guest, entries, _) = team.guest(10).await;
        for entry in &entries {
            a.group_take(group, a.id, entry, 2_000).await.unwrap();
        }
        let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
        assert_eq!(made.entries.len(), 3);
        for phone in [b, &guest] {
            carry_all(group, a, phone).await;
            assert_eq!(tip(phone, group).await, (3, made.commit));
        }
        let look = guest.group_look(group).await.unwrap();
        assert!(look.changes < 20, "{}", look.changes);
        assert!(members(b, group).await.contains(&guest.id));
    }
}

/// The third person began 1,000 more stays, which a Commit has named. `knows` get to know that, and
/// not yet the `Leave`s that end them all, which are returned.
async fn too_many_stays(team: &Team, knows: &[&Phone]) -> Vec<Vec<u8>> {
    let (group, a) = (team.group, knows[0]);
    let (owner, person) = (team.person(0), team.person(2));
    let back = |_| person.accept(group, "x", owner, StayId(group.0), &[]);
    let backs: Vec<_> = (0..1_000).map(back).collect();
    let mut ids: Vec<_> = backs.iter().map(|back| back.id).collect();
    ids.sort();
    let mut stays: Vec<_> = backs.iter().map(|back| back.stay).collect();
    stays.push(team.accepts[1].stay);
    let leaves = stays.iter().map(|stay| person.leave(group, &[*stay]).entry);
    let leaves: Vec<_> = leaves.collect();
    let backs: Vec<_> = backs.into_iter().map(|back| back.entry).collect();
    for phone in knows {
        phone.group_know(group, &backs).await.unwrap();
    }
    let made = a.group_make(group, None, &[], &[], &ids, 2_000).await;
    let made = made.unwrap();
    let commit = body(a, group, &made).await;
    for phone in &knows[1..] {
        phone.group_take(group, a.id, &commit, 2_000).await.unwrap();
    }
    a.group_handed(group, &made.entries, team.phones[1].id)
        .await
        .unwrap();
    leaves
}

/// No Commit alone can name what ended them all, and one that takes the leaf too early is invalid.
#[tokio::test]
async fn whoever_left_too_many_stays_for_one_commit_goes_with_the_next() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, gone] = &team.phones[..] else {
        panic!()
    };
    let leaves = too_many_stays(&team, &[a, b]).await;
    for phone in [a, b] {
        phone.group_know(group, &leaves).await.unwrap();
    }
    for there in [true, false] {
        let made = a.group_commit(group, true, 2_000).await.unwrap().unwrap();
        let commit = body(a, group, &made).await;
        let taken = b.group_take(group, a.id, &commit, 2_000).await.unwrap();
        assert!(taken.moved);
        assert_eq!(members(b, group).await.contains(&gone.id), there);
        a.group_handed(group, &made.entries, b.id).await.unwrap();
    }
    assert!(a.group_commit(group, true, 2_000).await.unwrap().is_none());

    // All of these count, so the state reflects more than one `Reflected` holds.
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    assert_eq!(made.entries.len(), 4);
    for phone in [b, &guest] {
        carry_all(group, a, phone).await;
        assert_eq!(tip(phone, group).await.1, made.commit);
    }
}

/// `b` was removed and brought back since the last Commit. One that names only the removal would
/// have to take its leaf. The third person signed more than there is room for, all of which counts, and
/// much of it only with something else.
#[tokio::test]
async fn a_commit_that_cannot_name_all_changes_is_valid() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let (owner, person) = (team.person(0), team.person(1));
    let removal = owner.remove(group, person.peer());
    let first = StayId(group.0);
    let back = person.accept(group, "person 2", owner, first, &[removal.id]);
    let (inviter, stay) = (team.person(2), team.accepts[1].stay);
    let [x, y] = [40, 41].map(TestPerson::new);
    let mut changes = vec![removal.entry, back.entry];
    for _ in 0..600 {
        let ground = x.accept(group, "x", inviter, stay, &[]);
        let below = y.accept(group, "y", &x, ground.stay, &[]);
        changes.extend([ground.entry, below.entry]);
    }
    for phone in [a, c] {
        phone.group_know(group, &changes).await.unwrap();
    }
    let mut all = BTreeSet::from([a.id, b.id, c.id]);
    // The second one has room for the rest.
    for (epoch, seed) in [(2, 10), (3, 11)] {
        let (_, guest, entries, _) = team.guest(seed).await;
        for entry in &entries {
            a.group_take(group, a.id, entry, 2_000).await.unwrap();
        }
        let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
        let commit = body(a, group, &made).await;
        for entry in [&entries[0], &entries[1], &commit] {
            c.group_take(group, a.id, entry, 2_000).await.unwrap();
        }
        a.group_handed(group, &made.entries, c.id).await.unwrap();
        assert_eq!(tip(c, group).await, (epoch, made.commit));
        all.insert(guest.id);
        assert_eq!(members(c, group).await, all);
    }
}

/// The third person signs what counts for nothing, and brings in people that it made up, who sign too.
/// When it is removed all of that is over: no step reads it, nobody is given it, and it leaves the disk
/// with the Commits that name it.
#[tokio::test]
async fn a_removal_ends_what_a_flood_costs() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let start = b.group_look(group).await.unwrap().counts;
    let (hostile, stay) = (team.person(2), team.accepts[1].stay);
    let first = TestPerson::new(40);
    let accept = first.accept(group, "made up", hostile, stay, &[]);
    let (mut flood, mut accepts) = (vec![accept.entry], vec![accept.id]);
    let (mut by, mut from) = (first, accept.stay);
    for seed in 41..80 {
        let next = TestPerson::new(seed);
        let accept = next.accept(group, "made up", &by, from, &[]);
        let junk = |n| next.leave(group, &[StayId([n; 32])]).entry;
        flood.extend((0..5).map(junk));
        flood.push(next.rename(group, 9, "mine now").entry);
        flood.push(next.remove(group, team.peer(1)).entry);
        flood.push(next.record(&[seed], 10).entry);
        flood.push(accept.entry);
        accepts.push(accept.id);
        (by, from) = (next, accept.stay);
    }
    for phone in [a, b] {
        for entry in &flood {
            phone.group_take(group, c.id, entry, 2_000).await.unwrap();
        }
    }
    let during = b.group_look(group).await.unwrap();
    // The made-up people are in as far as anybody can tell. The rest never counts.
    assert_eq!(during.counts, start + 40 + 39);
    assert!(during.changes <= during.counts + 16);
    // Nor does what the third person names in a Commit that stands on nothing.
    let mut commit = Vec::new();
    for _ in 0..4 {
        commit = step(c, group).await.1;
    }
    let junk = |n: u16| {
        let mut stay = [9; 32];
        stay[..2].copy_from_slice(&n.to_be_bytes());
        hostile.leave(group, &[StayId(stay)])
    };
    let junk: Vec<_> = (0..300).map(junk).collect();
    let ids = sorted(junk.iter().map(|change| change.id).collect());
    let commit = with_parent(group, &with_ids(group, &commit, ids), CommitHash([9; 32]));
    let mut named = vec![entry_hash(&commit)];
    named.extend(junk.iter().map(|change| entry_hash(&change.entry)));
    for phone in [a, b] {
        for entry in std::iter::once(&commit).chain(junk.iter().map(|change| &change.entry)) {
            phone.group_take(group, c.id, entry, 2_000).await.unwrap();
        }
    }
    let made = a
        .group_make(group, None, &[], &[], &sorted(accepts), 2_000)
        .await
        .unwrap();
    carry(group, a, b, 2_000).await.unwrap();
    assert_eq!(tip(b, group).await.1, made.commit);
    a.group_handed(group, &made.entries, b.id).await.unwrap();

    let removal = team.person(0).remove(group, hostile.peer());
    for phone in [a, b] {
        phone
            .group_take(group, phone.id, &removal.entry, 3_000)
            .await
            .unwrap();
    }
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 3_000).await.unwrap();
    }
    let made = a.group_commit(group, false, 3_000).await.unwrap().unwrap();
    for phone in [b, &guest] {
        carry(group, a, phone, 3_000).await.unwrap();
        a.group_handed(group, &made.entries, phone.id)
            .await
            .unwrap();
        assert_eq!(tip(phone, group).await.1, made.commit);
    }
    // The removal and what the guest came with.
    let after = start + 1 + 2;
    for phone in [a, b, &guest] {
        assert_eq!(phone.group_look(group).await.unwrap().counts, after);
        assert_eq!(phone.group_facts(group, a.id).await.unwrap().len(), after + 2);
        assert_eq!(members(phone, group).await.len(), 3);
    }
    assert!(guest.group_look(group).await.unwrap().changes <= after + 1);
    for phone in [b, &guest] {
        let facts = a.group_facts_since(group, phone.id, 0).await.unwrap();
        assert!(facts.iter().all(|hash| !named.contains(hash)));
        let bodies = a.group_bodies(group, phone.id, &named[1..100]).await;
        assert!(bodies.unwrap().is_empty());
    }
    for phone in [a, b] {
        // The Commit that names the made-up people is still here, and the 16 newest others.
        phone.group_prune(group, 2_001 + DAY).await.unwrap();
        let look = phone.group_look(group).await.unwrap();
        assert_eq!((look.counts, look.changes), (after, after + 40 + 16));
        phone.group_prune(group, 3_001 + 30 * DAY).await.unwrap();
        let look = phone.group_look(group).await.unwrap();
        assert_eq!((look.counts, look.changes), (after, after + 16));
    }
}

/// An accept comes before the one it stands on. It counts for nothing until then, and nobody is given
/// it.
#[tokio::test]
async fn a_change_that_comes_before_its_ground_counts_later() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let start = b.group_look(group).await.unwrap().counts;
    let [x, y] = [10, 11].map(TestPerson::new);
    let ground = x.accept(group, "x", team.person(1), team.accepts[0].stay, &[]);
    let above = y.accept(group, "y", &x, ground.stay, &[]);
    let people = async || {
        let status = b.group_status(group).await.unwrap();
        status.roster.people.len()
    };
    b.group_take(group, a.id, &above.entry, 2_000).await.unwrap();
    let look = b.group_look(group).await.unwrap();
    assert_eq!((look.counts, look.changes), (start, start + 1));
    assert_eq!(people().await, 2);
    let facts = b.group_facts(group, a.id).await.unwrap();
    assert!(!facts.contains(&entry_hash(&above.entry)));

    b.group_take(group, a.id, &ground.entry, 2_000)
        .await
        .unwrap();
    assert_eq!(b.group_look(group).await.unwrap().counts, start + 2);
    assert_eq!(people().await, 4);
    // Each comes after what it stands on.
    let facts = b.group_facts(group, a.id).await.unwrap();
    let at = |change: &TestChange| {
        let hash = entry_hash(&change.entry);
        facts.iter().position(|one| *one == hash).unwrap()
    };
    assert!(at(&ground) < at(&above));
}

/// What counts for nothing goes, but for the 16 newest and what an entry names that may still apply: a
/// Commit that waits keeps it for a day. One that went is taken again when it can count.
#[tokio::test]
async fn what_counts_for_nothing_goes_but_for_the_newest_and_the_named() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let start = b.group_look(group).await.unwrap().changes;
    let [x, y] = [10, 11].map(TestPerson::new);
    let ground = x.accept(group, "x", team.person(1), team.accepts[0].stay, &[]);
    let above = y.accept(group, "y", &x, ground.stay, &[]);
    let junk = |n| team.person(0).leave(group, &[StayId([n; 32])]);
    for entry in [&above.entry, &junk(0).entry] {
        b.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    // It waits for one more that never comes.
    let ids = sorted(vec![junk(0).id, junk(99).id]);
    let commit = with_ids(group, &step(a, group).await.1, ids);
    b.group_take(group, a.id, &commit, 2_000).await.unwrap();
    for n in 1..40 {
        b.group_take(group, a.id, &junk(n).entry, 2_000)
            .await
            .unwrap();
        let left = b.group_look(group).await.unwrap().changes - start;
        assert_eq!(left, (usize::from(n) + 2).min(17));
    }
    let fresh = async |entry: &Vec<u8>| {
        let taken = b.group_take(group, a.id, entry, 2_000).await.unwrap();
        taken.fresh
    };
    assert!(!fresh(&junk(0).entry).await && !fresh(&junk(39).entry).await);
    assert!(fresh(&ground.entry).await && fresh(&above.entry).await);
    b.group_prune(group, 2_001 + DAY).await.unwrap();
    assert!(fresh(&junk(0).entry).await);
    let status = b.group_status(group).await.unwrap();
    assert!(status.roster.people.contains_key(&y.peer()));
}

/// A guest of somebody who is removed wrote something. Its accept goes, and what it wrote keeps its
/// name.
#[tokio::test]
async fn a_text_keeps_the_name_of_whoever_counts_no_more() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let person = TestPerson::new(10);
    let guest = phone(&person, 110, &[110]).await;
    let stay = team.accepts[0].stay;
    let accept = person.accept(group, "of the guest", team.person(1), stay, &[]);
    let ask = guest.group_ask(group, 1_000).await.unwrap();
    for entry in [&accept.entry, &person.record(&[110], 10).entry, &ask] {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    carry(group, a, &guest, 2_000).await.unwrap();
    a.group_handed(group, &made.entries, guest.id)
        .await
        .unwrap();
    let said = text(&guest, group, a.id, "hello").await;
    a.group_take(group, guest.id, &said, 2_000).await.unwrap();
    let removal = team.person(0).remove(group, b.id.peer);
    a.group_take(group, a.id, &removal.entry, 3_000)
        .await
        .unwrap();
    let made = a.group_commit(group, true, 3_000).await.unwrap().unwrap();
    a.group_handed(group, &made.entries, c.id).await.unwrap();
    let named = async || {
        let former = a.group_former(group).await.unwrap();
        former.contains(&(person.peer(), "of the guest".into()))
    };
    assert!(named().await);
    a.group_prune(group, 3_001 + 30 * DAY).await.unwrap();
    for n in 0..20 {
        let junk = team.person(1).rename(group, 0, &n.to_string());
        a.group_take(group, a.id, &junk.entry, 3_000).await.unwrap();
    }
    assert!(named().await);
    // The accept itself is gone.
    let taken = a.group_take(group, a.id, &accept.entry, 3_000);
    assert!(taken.await.unwrap().fresh);
}

/// MLS allows a signature key once in a group, and a KeyPackage alone does not show that.
#[tokio::test]
async fn a_request_that_mls_refuses_stops_nobody_else() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    // The second device of a member has the key of the first.
    let person = team.person(1);
    let bad = person.rogue(group, 120, person.device(120).installation, 102);
    let mut entries = vec![
        person.record_with(&[102], &bad, 20).entry,
        bad.ask(1_000, 3_600),
    ];
    // The two devices of someone new have one key.
    let twin = TestPerson::new(9);
    let twins = [109, 119].map(|seed| twin.rogue(group, seed, twin.device(seed).installation, 109));
    let first = StayId(group.0);
    entries.push(twin.accept(group, "twin", team.person(0), first, &[]).entry);
    entries.push(twin.record_of(&[&twins[0], &twins[1]], 10).entry);
    entries.extend(twins.iter().map(|twin| twin.ask(1_000, 3_600)));
    let old = TestPerson::new(8);
    let unable = old.rogue(group, 108, old.device(108).installation, 108);
    entries.push(old.accept(group, "old", team.person(0), first, &[]).entry);
    entries.push(old.record_of(&[&unable], 10).entry);
    entries.push(unable.ask_unable(1_000));
    let (_, guest, asks, _) = team.guest(10).await;
    entries.extend(asks);
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let after = members(a, group).await;
    assert!(after.contains(&guest.id) && !after.contains(&bad.id()));
    let one = twins.iter().filter(|twin| after.contains(&twin.id()));
    assert_eq!((one.count(), after.len()), (1, 4));

    carry(group, a, b, 2_000).await.unwrap();
    a.group_handed(group, &made.entries[..1], b.id)
        .await
        .unwrap();
    for entry in &entries {
        b.group_take(group, b.id, entry, 2_000).await.unwrap();
    }
    let mut facts = Vec::new();
    for phone in [a, b] {
        // `b` finds out by itself that nothing more can be done.
        let made = phone.group_commit(group, false, 2_000).await.unwrap();
        assert!(made.is_none());
        let status = phone.group_status(group).await.unwrap();
        assert!(status.joins.is_empty());
        facts.push(status.facts);
    }
    assert!(facts[0] == facts[1], "they agree on who still asks");
}

/// A guest with five devices that run other code. `a` knows who it is, and no device has asked yet.
async fn crowd(team: &Team, a: &Phone, seed: u8) -> Vec<Rogue> {
    let (group, person) = (team.group, TestPerson::new(seed));
    let devices: Vec<_> = (0..5)
        .map(|n| 5 * (seed - 19) + n)
        .map(|key| person.rogue(group, key, person.device(key).installation, key))
        .collect();
    let first = StayId(group.0);
    let accept = person.accept(group, "many", team.person(0), first, &[]);
    let record = person.record_of(&devices.iter().collect::<Vec<_>>(), 10);
    for entry in [accept.entry, record.entry] {
        a.group_take(group, a.id, &entry, 2_000).await.unwrap();
    }
    devices
}
/// Fills the group with leaves so wide that a Welcome for one more device has no more than `room`
/// bytes left. No request brings such leaves in, but a member could give its own leaf that size.
/// Returns the devices that have none.
async fn fill(team: &Team, a: &Phone, b: &Phone, room: usize) -> Vec<Rogue> {
    const LONGEST: usize = 61_391;
    let group = team.group;
    let mut wide = Vec::new();
    for seed in 30..34 {
        wide.extend(crowd(team, a, seed).await);
    }
    let mut left = LONGEST;
    for n in 0..wide.len() {
        // Without the names a leaf and what goes with it take about 600 B.
        let more = (left.saturating_sub(room + 600) / 2).min(1_750) as u16;
        let ask = wide[n].ask_wide(1_000, more);
        let made = a.group_make(group, None, &[ask], &[], &[], 2_000).await;
        let made = made.unwrap();
        a.group_handed(group, &made.entries, b.id).await.unwrap();
        let welcome = a.group_bodies(group, a.id, &made.entries[1..2]).await;
        left = LONGEST - welcome.unwrap()[0].len();
        if left <= room {
            return wide.split_off(n + 1);
        }
    }
    panic!("{left} B are left");
}

/// Ten ask, and the first Welcome has room for some of them.
#[tokio::test]
async fn requests_that_do_not_fit_into_one_commit_take_two() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    fill(&team, a, b, 3_000).await;
    let before = members(a, group).await.len();
    for seed in 20..22 {
        for device in crowd(&team, a, seed).await {
            let ask = device.ask(1_000, 3_600);
            a.group_take(group, a.id, &ask, 2_000).await.unwrap();
        }
    }
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let after = members(a, group).await.len();
    assert!((before + 1..before + 10).contains(&after), "{after}");
    a.group_handed(group, &made.entries[..1], b.id)
        .await
        .unwrap();
    a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    assert!(members(a, group).await.len() > after);
}

/// Somebody asks who does not fit in, and no Commit alone can name what ended the stays of `gone`.
/// The first one names what it can, or the leaf would stay for as long as somebody asks.
#[tokio::test]
async fn a_request_that_does_not_fit_keeps_nobody_in() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, gone] = &team.phones[..] else {
        panic!()
    };
    let leaves = too_many_stays(&team, &[a]).await;
    let out = fill(&team, a, b, 300).await;
    a.group_know(group, &leaves).await.unwrap();
    let ask = out.last().unwrap().ask(1_000, 3_600);
    a.group_take(group, a.id, &ask, 2_000).await.unwrap();
    for there in [true, false] {
        let made = a.group_commit(group, false, 2_000).await.unwrap();
        let made = made.expect("a Commit that names some of it");
        a.group_handed(group, &made.entries, b.id).await.unwrap();
        assert_eq!(members(a, group).await.contains(&gone.id), there);
    }
}

/// A leaf stays in every Welcome, so 120 wide ones would let nobody in any more.
#[tokio::test]
async fn a_request_with_a_large_key_package_is_dropped() {
    let team = team(2).await;
    let group = team.group;
    let a = &team.phones[0];
    let devices = crowd(&team, a, 20).await;
    for (device, unknown, state) in [(&devices[0], 0, DONE), (&devices[1], 200, DROPPED)] {
        let ask = device.ask_wide(1_000, unknown);
        a.group_take(group, a.id, &ask, 2_000).await.unwrap();
        assert_eq!(states_of(a, group, JOIN).await.last(), Some(&state));
        let asks = a.group_status(group).await.unwrap().joins;
        assert_eq!(asks.contains_key(&device.id()), state == DONE);
    }
}

/// Without the entries of its Commits nobody could follow a device that was alone for a month.
#[tokio::test]
async fn commits_that_nobody_has_outlive_30_days() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, ..] = &team.phones[..] else {
        panic!()
    };
    // The first one takes a guest in, the second one is there before a text.
    let (_, _, guest, _) = team.guest(20).await;
    let removal = team.people[0].remove(group, team.peer(2));
    let mut made = Vec::new();
    for (entries, removals_only) in [(guest, false), (vec![removal.entry], true)] {
        for entry in &entries {
            a.group_take(group, a.id, entry, 2_000).await.unwrap();
        }
        let commit = a.group_commit(group, removals_only, 2_000).await.unwrap();
        made.extend(commit.unwrap().entries);
    }
    let here = async || {
        let entries = a.group_look(group).await.unwrap().entries;
        let own = entries.iter().filter(|entry| made.contains(&entry.0));
        own.count()
    };
    let late = 2_000 + 31 * DAY;
    a.group_prune(group, late).await.unwrap();
    assert_eq!(here().await, 4);
    carry(group, a, b, late).await.unwrap();
    assert_eq!(tip(a, group).await, tip(b, group).await);

    a.group_handed(group, &made, b.id).await.unwrap();
    a.group_prune(group, late).await.unwrap();
    assert_eq!(here().await, 0);
}

/// A branch that this device goes to does not have its last Commit, so there its keys are old.
#[tokio::test]
async fn keys_are_as_old_as_the_branch_says() {
    let mut team = team(2).await;
    let group = team.group;
    let [a, b] = &mut team.phones[..] else {
        panic!()
    };
    let keys_at = async |phone: &Phone| phone.group_status(group).await.unwrap().keys_at_ms;
    assert_eq!((keys_at(a).await, keys_at(b).await), (1_000, 1_000));

    let renewed = a.group_renew(group, 40 * DAY).await.unwrap().unwrap();
    assert_eq!(keys_at(a).await, 40 * DAY);
    assert!(a.group_renew(group, 40 * DAY).await.unwrap().is_none());
    a.restart().await;
    assert_eq!(keys_at(a).await, 40 * DAY);

    // `b` did not hear of it and went on two states.
    for _ in 0..2 {
        let made = b.group_renew(group, 41 * DAY).await.unwrap().unwrap();
        b.group_handed(group, &made.entries, a.id).await.unwrap();
        let commit = body(b, group, &made).await;
        a.group_take(group, b.id, &commit, 41 * DAY).await.unwrap();
    }
    assert_eq!(tip(a, group).await, tip(b, group).await);
    assert_eq!(keys_at(a).await, 1_000);

    // Its new Commit there counts, and those of others change nothing.
    let made = a.group_renew(group, 42 * DAY).await.unwrap().unwrap();
    assert!(made.commit != renewed.commit);
    let commit = body(a, group, &made).await;
    b.group_take(group, a.id, &commit, 43 * DAY).await.unwrap();
    assert_eq!((keys_at(a).await, keys_at(b).await), (42 * DAY, 41 * DAY));
}

/// What `GroupHello.facts` says must not differ for good between devices that have synced.
#[tokio::test]
async fn devices_that_have_synced_say_the_same_of_their_facts() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let facts = async |phone: &Phone| phone.group_status(group).await.unwrap().facts;
    // Only one of them has forgotten an old account record.
    for seq in [20, 30] {
        let record = team.person(1).record(&[102], seq);
        for phone in [a, b] {
            phone
                .group_take(group, phone.id, &record.entry, 2_000)
                .await
                .unwrap();
        }
    }
    b.group_prune(group, 2_000).await.unwrap();
    assert!(facts(a).await == facts(b).await);

    // Two devices ask, one gets in, and then both KeyPackages expire.
    let (old, never) = (TestPerson::new(8), TestPerson::new(9));
    let [old_device, never_device] = [(&old, 108), (&never, 109)]
        .map(|(person, seed)| person.rogue(group, seed, person.device(seed).installation, seed));
    let first = StayId(group.0);
    for (person, device) in [(&old, &old_device), (&never, &never_device)] {
        let accept = person.accept(group, "x", team.person(0), first, &[]);
        let record = person.record_with(&[], device, 10);
        for entry in [&accept.entry, &record.entry, &device.ask(1_000, 4)] {
            a.group_take(group, a.id, entry, 2_000).await.unwrap();
        }
        if person.peer() == old.peer() {
            let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
            a.group_handed(group, &made.entries[..1], b.id)
                .await
                .unwrap();
            // At once, while the KeyPackage is good.
            carry(group, a, b, 2_000).await.unwrap();
        }
    }
    let status = a.group_status(group).await.unwrap();
    assert_eq!(
        status.joins.into_keys().collect::<Vec<_>>(),
        [never_device.id()]
    );
    carry(group, a, b, 2_000).await.unwrap();
    assert!(members(b, group).await.contains(&old_device.id()));
    assert!(facts(a).await == facts(b).await);
    while !a.group_status(group).await.unwrap().joins.is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // A device that comes in now can take neither request.
    let (_, guest, entries, _) = team.guest(10).await;
    for entry in &entries {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    for phone in [b, &guest] {
        carry(group, a, phone, 2_000).await.unwrap();
        assert_eq!(tip(phone, group).await, tip(a, group).await);
        assert!(facts(phone).await == facts(a).await);
    }
    assert_eq!(a.group_look(group).await.unwrap().joins, 4);
    a.group_prune(group, 2_000).await.unwrap();
    assert_eq!(a.group_look(group).await.unwrap().joins, 2);
    assert!(facts(&guest).await == facts(a).await);
}

/// Another device of the account may have missed any of the two entries.
#[tokio::test]
async fn a_text_sealed_twice_is_given_for_both_entries() {
    let team = team(2).await;
    let (group, a) = (team.group, &team.phones[0]);
    let person = TestPerson::new(9);
    let rogue = person.rogue(group, 109, person.device(109).installation, 109);
    admit(&team, &person, &rogue).await;
    for _ in 0..2 {
        let entry = rogue.seal(MessageId([7; 16]), 1, "once more");
        let taken = a.group_take(group, rogue.id(), &entry, 2_000).await;
        assert!(taken.unwrap().fresh);
        let given = a.group_plain(group, a.id, entry_hash(&entry)).await;
        assert_eq!(given.unwrap().map(|text| text.body).unwrap(), "once more");
    }
    assert_eq!(texts(a, group).await.len(), 1);
}

/// A device may sign two cards or two requests with one number.
#[tokio::test]
async fn of_two_with_one_number_all_keep_the_same() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let person = TestPerson::new(9);
    let rogue = person.rogue(group, 109, person.device(109).installation, 109);
    admit(&team, &person, &rogue).await;
    for pair in [
        [rogue.card(5_000, b"one"), rogue.card(5_000, b"two")],
        [rogue.ask(5_000, 3_600), rogue.ask(5_000, 3_600)],
    ] {
        for (phone, order) in [(a, [0, 1]), (b, [1, 0])] {
            for n in order {
                phone
                    .group_take(group, rogue.id(), &pair[n], 2_000)
                    .await
                    .unwrap();
            }
        }
        let status = [a, b].map(|phone| phone.group_status(group));
        let [first, second] = status;
        assert!(first.await.unwrap().facts == second.await.unwrap().facts);
    }
}

/// A small generator, so that a failure can be run again.
struct Dice(u64);
impl Dice {
    fn roll(&mut self, sides: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % sides
    }
}

/// What a sync does between two devices that may not know each other yet.
async fn meet(group: GroupId, from: &Phone, to: &Phone, wall: u64) {
    match carry(group, from, to, wall).await {
        Ok(_) => {
            let log = from.group_look(group).await.unwrap().entries;
            let hashes: Vec<_> = log.into_iter().map(|entry| entry.0).collect();
            from.group_handed(group, &hashes, to.id).await.unwrap();
        }
        Err(error) => assert_eq!(error.code, ErrorCode::AccountRestricted),
    }
}

/// A member whose devices send whatever could split the group, stop it or hide a text.
struct Hostile {
    person: TestPerson,
    /// Makes Commits.
    phone: Phone,
    /// Writes texts, with the installation id of the team's first device.
    rogue: Rogue,
    /// Ask for leaves that MLS does not give.
    others: [Rogue; 2],
}
impl Hostile {
    async fn enter(team: &Team) -> Self {
        let (group, founder) = (team.group, &team.phones[0]);
        let person = TestPerson::new(30);
        let own = |seed| person.device(seed).installation;
        let twin = person.rogue(group, 130, own(130), 130);
        let rogue = person.rogue(group, 131, founder.id.installation, 131);
        let others = [(132, 130), (133, 133)];
        let others = others.map(|(seed, mls)| person.rogue(group, seed, own(seed), mls));
        let phone = phone(&person, 130, &[130]).await;
        let first = StayId(group.0);
        let accept = person.accept(group, "hostile", team.person(0), first, &[]);
        let record = person.record_of(&[&twin, &rogue, &others[0], &others[1]], 20);
        let ask = phone.group_ask(group, 1_000).await.unwrap();
        for entry in [accept.entry, record.entry, ask, rogue.ask(1_000, 3_600)] {
            founder
                .group_take(group, founder.id, &entry, 1_000)
                .await
                .unwrap();
        }
        let made = founder.group_commit(group, false, 1_000).await;
        let made = made.unwrap().unwrap();
        let welcome = founder.group_bodies(group, rogue.id(), &made.entries[1..2]);
        rogue.enter(&welcome.await.unwrap()[0]);
        for to in team.phones[1..].iter().chain([&phone]) {
            meet(group, founder, to, 1_000).await;
        }
        Self {
            person,
            phone,
            rogue,
            others,
        }
    }

    /// Sends something to one of the team. `real` holds Commits of the others, `text` is one of the
    /// team's first device that has no copy yet.
    async fn attack(
        &self,
        team: &Team,
        dice: &mut Dice,
        real: &[(CommitHash, Vec<u8>)],
        text: &mut Option<(MessageId, u64)>,
        wall: u64,
    ) {
        let group = team.group;
        let to = &team.phones[dice.roll(team.phones.len())];
        let id = MessageId(std::array::from_fn(|_| dice.roll(256) as u8));
        let mut entries = Vec::new();
        match dice.roll(5) {
            0 => {
                meet(group, to, &self.phone, wall).await;
                let held = self.phone.group_look(group).await.unwrap().states;
                let status = to.group_status(group).await.unwrap();
                let theirs = status.tip.commits.last().map(|commit| commit.1);
                if let Some(on) = held.iter().find(|state| Some(state.hash) == theirs) {
                    let first = [team.phones[0].id];
                    let bad = self
                        .phone
                        .group_make(group, Some(on.hash), &[], &first, &[], wall)
                        .await
                        .unwrap();
                    entries.push(body(&self.phone, group, &bad).await);
                    let fakes = real
                        .iter()
                        .map(|one| with_parent(group, &one.1, bad.commit));
                    entries.extend(fakes);
                }
            }
            1 => {
                for (hash, commit) in real {
                    entries.push(with_ids(group, commit, Vec::new()));
                    let known = vec![team.accepts[0].id];
                    entries.push(reflected_entry(*hash, 0, 1, known.clone()));
                    entries.push(reflected_entry(*hash, 1, 2, known));
                }
            }
            2 => entries.push(self.rogue.seal(id, u64::MAX, "far ahead")),
            3 => {
                let (id, lamport) = text.take().unwrap_or((id, 1));
                entries.push(self.rogue.seal(id, lamport, "copy"));
            }
            _ => {
                let useless = |n| StayId([n; 32]);
                let leaves = (0..10).map(|n| self.person.leave(group, &[useless(n)]).entry);
                entries.extend(leaves);
                entries.push(self.others[0].ask(wall, 3_600));
                entries.push(self.others[1].ask_unable(wall));
            }
        }
        if dice.roll(2) == 0 {
            entries.reverse();
        }
        for entry in entries {
            // Someone who is still coming in may not know this member.
            if let Err(error) = to.group_take(group, self.phone.id, &entry, wall).await {
                assert_eq!(error.code, ErrorCode::AccountRestricted);
            }
        }
    }
}

/// Four members and two guests write, commit, meet and come in at random, one of them is removed,
/// and another member is hostile until it is removed too. Then everybody meets everybody. A device
/// whose branch lost asks for a new leaf, which Task 10 does by itself.
#[tokio::test]
async fn databases_that_only_pass_entries_reach_one_state() {
    for seed in 1..=3 {
        let mut team = team(4).await;
        let group = team.group;
        let mut dice = Dice(seed);
        let gone = 1 + dice.roll(3);
        let hostile = Hostile::enter(&team).await;
        let (mut real, mut text) = (Vec::new(), None);
        for round in 0..40_u64 {
            let wall = 2_000 + round;
            if round == 8 || round == 16 {
                let (person, phone, entries, _) = team.guest(10 + round as u8).await;
                // Not the one to be removed, whose word nobody takes later.
                let host = &team.phones[(gone + 1 + dice.roll(3)) % 4];
                for entry in &entries {
                    host.group_take(group, host.id, entry, wall).await.unwrap();
                    phone
                        .group_take(group, phone.id, entry, wall)
                        .await
                        .unwrap();
                }
                team.people.push(person);
                team.phones.push(phone);
            }
            if round == 12 {
                let removal = team.person(0).remove(group, team.peer(gone));
                let teller = &team.phones[0];
                teller
                    .group_take(group, teller.id, &removal.entry, wall)
                    .await
                    .unwrap();
            }
            let phone = &team.phones[dice.roll(team.phones.len())];
            let status = phone.group_status(group).await.unwrap();
            let works = status.state && status.phase == GroupPhase::Member;
            match dice.roll(8) {
                0 if works => real.push(step(phone, group).await),
                1 if works => {
                    let body = format!("text {round}");
                    phone.group_seal(group, &body).await.unwrap();
                    if phone.id == team.phones[0].id {
                        let messages = phone.messages().await.unwrap();
                        let page = messages.load_messages(group, None, 1).await.unwrap();
                        text = Some((page.items[0].key.id, page.items[0].lamport));
                    }
                }
                2 if works => {
                    if let Some(made) = phone.group_commit(group, false, wall).await.unwrap() {
                        real.push((made.commit, body(phone, group, &made).await));
                    }
                }
                3 if works => {
                    let title = format!("title {round}");
                    let rename = team.person(0).rename(group, round + 2, &title);
                    phone
                        .group_take(group, phone.id, &rename.entry, wall)
                        .await
                        .unwrap();
                }
                4 | 5 => {
                    let last = &real[real.len().saturating_sub(3)..];
                    hostile
                        .attack(&team, &mut dice, last, &mut text, wall)
                        .await;
                }
                _ => {
                    let other = &team.phones[dice.roll(team.phones.len())];
                    if other.id != phone.id {
                        meet(group, phone, other, wall).await;
                    }
                }
            }
        }

        let removal = team.person(0).remove(group, hostile.person.peer());
        team.phones[0]
            .group_take(group, team.phones[0].id, &removal.entry, 9_000)
            .await
            .unwrap();
        for round in 0.. {
            assert!(round < 8, "seed {seed}: no end");
            let wall = 10_000 + round;
            let members = team
                .phones
                .iter()
                .filter(|phone| phone.id != team.phones[gone].id);
            let members: Vec<_> = members.collect();
            for from in &members {
                for to in &members {
                    if from.id != to.id {
                        meet(group, from, to, wall).await;
                    }
                }
            }
            let mut all = Vec::new();
            for phone in &members {
                all.push(phone.group_status(group).await.unwrap());
            }
            let better = |a: &usize, b: &usize| compare(&all[*a].tip, &all[*b].tip, &all[0].roster);
            let best = (0..all.len())
                .filter(|n| all[*n].state)
                .min_by(better)
                .unwrap();
            let lost: Vec<_> = (0..all.len())
                .filter(|n| all[*n].tip != all[best].tip)
                .collect();
            for n in &lost {
                if all[*n].state {
                    let last = all[*n].tip.commits.last().unwrap();
                    assert!(
                        !all[best].tip.commits.contains(last),
                        "seed {seed}: whoever is on the same branch follows"
                    );
                    let ask = members[*n].group_ask(group, wall).await.unwrap();
                    members[best]
                        .group_take(group, members[*n].id, &ask, wall)
                        .await
                        .unwrap();
                }
            }
            let made = members[best]
                .group_commit(group, false, wall)
                .await
                .unwrap();
            if lost.is_empty() && made.is_none() {
                let leaves: BTreeSet<_> = all[0].tip.leaves.iter().copied().collect();
                assert_eq!(
                    leaves,
                    members.iter().map(|phone| phone.id).collect(),
                    "seed {seed}"
                );
                for status in &all {
                    assert!(status.facts == all[0].facts && status.roster == all[0].roster);
                }
                for phone in &members {
                    let look = phone.group_look(group).await.unwrap();
                    let opened = look.entries.iter().filter(|entry| entry.1 == APP);
                    let opened = opened.filter(|entry| entry.2 == DONE).count();
                    let texts = look.messages.iter().filter(|line| line.0 == TEXT).count();
                    assert_eq!(texts, opened, "seed {seed}: a text that opened is shown");
                    let dropped = look.entries.iter().filter(|entry| entry.2 == DROPPED);
                    let dropped: BTreeSet<_> = dropped.map(|entry| entry.0).collect();
                    let mut real = real.iter().map(|commit| entry_hash(&commit.1));
                    assert!(!real.any(|hash| dropped.contains(&hash)), "seed {seed}");
                }
                break;
            }
        }
        meet(group, &team.phones[0], &team.phones[gone], 20_000).await;
        let last = team.phones[gone].group_status(group).await.unwrap();
        assert_eq!(last.phase, GroupPhase::Left, "seed {seed}");
    }
}

// What one sync asks and says (M9 design 9.1).

/// A pull starts again where the first entry is missing, so an entry that was refused or could not
/// be read is asked for again and never passed over.
#[tokio::test]
async fn the_cursor_passes_only_what_is_here() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let mut entries = Vec::new();
    for n in 0..4 {
        entries.push(text(a, group, b.id, &format!("text {n}")).await);
    }
    let heads = a.group_heads(group, b.id).await.unwrap();
    let page: Vec<_> = heads
        .iter()
        .map(|(seq, hash)| (Some(*seq), *hash))
        .collect();
    let texts = &heads[heads.len() - 4..];
    for n in [0, 2] {
        b.group_take(group, a.id, &entries[n], 2_000).await.unwrap();
    }

    let missing = b.group_missing(group, a.id, &page).await.unwrap();
    assert_eq!(missing, [texts[1].1, texts[3].1]);
    assert_eq!(b.group_cursor(group, a.id).await.unwrap(), texts[0].0);

    b.group_take(group, a.id, &entries[1], 2_000).await.unwrap();
    let missing = b.group_missing(group, a.id, &page).await.unwrap();
    assert_eq!(missing, [texts[3].1]);
    assert_eq!(b.group_cursor(group, a.id).await.unwrap(), texts[2].0);

    // Without a place in the giver's log a hash says nothing of the cursor.
    let news = [(None, texts[3].1), (None, texts[0].1)];
    let missing = b.group_missing(group, a.id, &news).await.unwrap();
    assert_eq!(missing, [texts[3].1]);
    assert_eq!(b.group_cursor(group, a.id).await.unwrap(), texts[2].0);
}

/// The log forgets a change after 30 days, but the device still has it.
#[tokio::test]
async fn a_change_that_left_the_log_is_not_asked_for() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    b.group_prune(group, 40 * DAY).await.unwrap();
    assert!(b.group_look(group).await.unwrap().entries.is_empty());
    let facts = a.group_facts(group, b.id).await.unwrap();
    let page: Vec<_> = facts.into_iter().map(|hash| (None, hash)).collect();
    assert!(page.len() >= 3);
    let missing = b.group_missing(group, a.id, &page).await.unwrap();
    assert!(missing.is_empty());
}

/// Who asks for what comes after an entry has that entry.
#[tokio::test]
async fn a_device_that_asks_on_has_what_came_before() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let made = a
        .group_make(group, None, &[], &[], &[], 2_000)
        .await
        .unwrap();
    a.group_seal(group, "first").await.unwrap();
    a.group_seal(group, "second").await.unwrap();
    a.group_queue_texts(group).await.unwrap();
    assert!(a.group_status(group).await.unwrap().unproven);

    let heads = a.group_heads(group, b.id).await.unwrap();
    let [.., commit, first, second] = &heads[..] else {
        panic!()
    };
    assert_eq!(commit.1, made.entries[0]);
    assert!(
        a.group_fetched(group, b.id, commit.0 - 1)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(a.group_status(group).await.unwrap().unproven);

    // Someone who cannot have it says nothing by asking.
    let (person, stranger, ..) = team.guest(20).await;
    assert_ne!(person.peer(), team.peer(2));
    let said = a.group_fetched(group, stranger.id, second.0).await.unwrap();
    assert!(said.is_empty());

    assert_eq!(
        a.group_fetched(group, b.id, first.0).await.unwrap().len(),
        1
    );
    assert!(!a.group_status(group).await.unwrap().unproven);
    assert_eq!(
        a.group_fetched(group, c.id, second.0).await.unwrap().len(),
        1
    );
    assert!(
        a.group_fetched(group, b.id, second.0)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn news_names_only_what_a_device_may_have() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    let (_, guest, entries, _) = team.guest(10).await;
    let removal = team.person(0).remove(group, team.peer(2));
    let before = a.group_seal(group, "before").await.unwrap();
    for entry in entries.iter().chain([&removal.entry]) {
        a.group_take(group, a.id, entry, 2_000).await.unwrap();
    }
    let made = a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    let after = a.group_seal(group, "after").await.unwrap();
    let (_, stranger, ..) = team.guest(20).await;

    let change = entry_hash(&removal.entry);
    let all = [change, before, made.entries[0], after, entry_hash(b"none")];
    let to = [b.id, c.id, guest.id, stranger.id];
    let shown = a.group_shown(group, &all, &to).await.unwrap();
    assert_eq!(shown[0], [change, before, made.entries[0], after]);
    assert_eq!(shown[1], [change, before, made.entries[0]], "removed");
    assert_eq!(shown[2], [change, made.entries[0], after], "new");
    assert!(shown[3].is_empty(), "stranger");
}

/// A text from a later state is kept, and the taker learns that the Commit is missing.
#[tokio::test]
async fn a_text_ahead_of_its_state_says_so() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let now = text(a, group, b.id, "now").await;
    assert!(!b.group_take(group, a.id, &now, 2_000).await.unwrap().ahead);
    let (_, commit) = step(a, group).await;
    let later = text(a, group, b.id, "later").await;
    assert!(
        b.group_take(group, a.id, &later, 2_000)
            .await
            .unwrap()
            .ahead
    );
    assert!(
        !b.group_take(group, a.id, &commit, 2_000)
            .await
            .unwrap()
            .ahead
    );
    assert_eq!(texts(b, group).await.len(), 2);
}

#[tokio::test]
async fn a_group_that_ended_is_not_listed() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    let other = b.group_create("other", "person 2", 1_000).await.unwrap();
    let listed = async || BTreeSet::from_iter(b.group_list().await.unwrap());
    assert_eq!(listed().await, BTreeSet::from([group, other]));
    let removal = team.person(0).remove(group, team.peer(1));
    a.group_take(group, a.id, &removal.entry, 2_000)
        .await
        .unwrap();
    a.group_commit(group, false, 2_000).await.unwrap().unwrap();
    carry(group, a, b, 2_000).await.unwrap();
    assert_eq!(listed().await, BTreeSet::from([other]));
}

// What goes into other devices' queues

const SERVER: &str = "https://queue.test";
/// What groups may put into queues at once, and in an hour.
const BUDGET: u64 = 16 << 20;
const HOURLY: u64 = 2 << 20;
const HOUR: u64 = 3_600_000;

/// The queue of a device that has the sender's key `n`. Nothing here asks a server for it.
fn queue(n: u8) -> TestQueue {
    (SERVER.into(), [n; 32], [n; 32])
}
/// Everything that this device puts into queues, and in how many requests. The server takes it all.
async fn all_queued(phone: &Phone, group: GroupId) -> (Vec<QueuedLook>, usize) {
    let (mut all, mut requests) = (Vec::new(), 0);
    loop {
        let found = phone.group_to_queue(group, &[], SERVER, (1_000, false));
        let items = found.await.unwrap().0;
        if items.is_empty() {
            return (all, requests);
        }
        requests += 1;
        for item in items {
            let said = phone.group_queue_said(group, &item.rows, QueueSaid::Ok, 0, 1_000);
            said.await.unwrap();
            all.push(item);
        }
    }
}
/// The entries in an item for a queue of `queue`.
fn entries_in(item: &QueuedLook) -> Vec<Vec<u8>> {
    let entry = QueueEntry::open(&item.ct, &item.queue).unwrap();
    let mut d = minicbor::Decoder::new(&entry.frame);
    d.array().unwrap();
    assert_eq!((d.u8().unwrap(), d.u8().unwrap()), (1, 19));
    match GroupFrame::decode(d.bytes().unwrap()).unwrap() {
        GroupFrame::Put { entries, .. } => entries,
        _ => panic!("not a put"),
    }
}

/// The founder lets one more in, who is off, as everybody else but the founder is.
#[tokio::test]
async fn a_guest_of_a_large_group_costs_few_requests() {
    let team = team(1).await;
    let (group, founder) = (team.group, &team.phones[0]);
    let mut changes = Vec::new();
    for n in 2..=49 {
        let person = TestPerson::new(n);
        let name = "a name as long as people have".to_owned();
        let accept = person.accept(group, &name, team.person(0), StayId(group.0), &[]);
        changes.extend([accept.entry, person.record(&[n + 100], 10).entry]);
    }
    founder.group_know(group, &changes).await.unwrap();
    let person = TestPerson::new(50);
    let guest = phone(&person, 150, &[150]).await;
    let accept = person.accept(group, "guest", team.person(0), StayId(group.0), &[]);
    let join = guest.group_ask_with(group, 1_000, queue(9)).await.unwrap();
    for entry in [&accept.entry, &person.record(&[150], 10).entry, &join] {
        let taken = founder.group_take(group, founder.id, entry, 1_000).await;
        taken.unwrap();
    }
    let commit = founder.group_commit(group, false, 1_000).await.unwrap();
    let commit = commit.unwrap();
    let (items, requests) = all_queued(founder, group).await;
    // The server takes 20 at once for a queue.
    assert!(items.len() <= 6, "{} items", items.len());
    assert_eq!(requests, 1);
    let kinds = items.iter().map(entries_in);
    let kinds: Vec<Vec<u8>> = kinds
        .map(|entries| entries.iter().map(|entry| entry[2]).collect())
        .collect();
    let (facts, rest) = kinds.split_at(kinds.len() - 3);
    assert_eq!(rest, [[COMMIT], [WELCOME], [REFLECTED]]);
    assert!(facts.iter().flatten().all(|kind| *kind == FACT));
    // The founder's `Create` and record, and two of everybody else.
    assert_eq!(facts.iter().flatten().count(), 100);

    // Any order will do. What is refused while the guest does not know who gives it is tried again, and
    // what is missing comes with a session.
    let mut left = Vec::new();
    for item in items[1..].iter().chain(&items[..1]) {
        left.extend(entries_in(item));
        let mut refused = Vec::new();
        for entry in left {
            let taken = guest.group_take(group, founder.id, &entry, 2_000).await;
            if taken.is_err() {
                refused.push(entry);
            }
        }
        left = refused;
    }
    for entry in &left {
        let taken = guest.group_take(group, founder.id, entry, 2_000).await;
        taken.unwrap();
    }
    assert_eq!(tip(&guest, group).await, (1, commit.commit));
    assert_eq!(members(&guest, group).await.len(), 2);
}

/// The clock of the scheduler comes from the device's clock at each start.
#[tokio::test]
async fn no_clock_opens_or_locks_the_budget() {
    let team = team(1).await;
    let (group, founder) = (team.group, &team.phones[0]);
    let left = async |at: u64, first: bool| {
        let looked = founder.group_to_queue(group, &[], SERVER, (at, first));
        assert!(looked.await.unwrap().0.is_empty());
        founder.group_queues(group).await.unwrap().budget
    };
    let now = 1_000 * DAY;
    assert_eq!(left(now, true).await, BUDGET);
    // The device was off for a long time, or its clock went ahead: an hour's worth.
    founder.group_set_budget(0, 5).await.unwrap();
    assert_eq!(left(now, true).await, HOURLY);
    // It went back: nothing yet, and from now on as ever.
    founder.group_set_budget(7, now + 900 * DAY).await.unwrap();
    assert_eq!(left(now, true).await, 7);
    assert_eq!(left(now + HOUR, true).await, HOURLY + 7);
    // It never holds more than it began with.
    founder.group_set_budget(BUDGET - 1, now).await.unwrap();
    assert_eq!(left(now + HOUR, true).await, BUDGET);
}

/// What the server did not keep comes back to the budget.
#[tokio::test]
async fn the_budget_counts_what_the_server_keeps() {
    let team = team(1).await;
    let (group, founder) = (team.group, &team.phones[0]);
    let person = TestPerson::new(21);
    let other = phone(&person, 121, &[121]).await;
    let accept = person.accept(group, "other", team.person(0), StayId(group.0), &[]);
    let record = person.record(&[121], 10);
    let join = other.group_ask_with(group, 1_000, queue(9)).await.unwrap();
    for entry in [&accept.entry, &record.entry, &join] {
        let taken = founder.group_take(group, founder.id, entry, 1_000).await;
        taken.unwrap();
    }
    founder.group_commit(group, false, 1_000).await.unwrap();
    all_queued(founder, group).await;
    let budget = async || founder.group_queues(group).await.unwrap().budget;
    let look = async |now| {
        let found = founder.group_to_queue(group, &[], SERVER, (now, false));
        found.await.unwrap()
    };
    let hour = 10 * HOUR;
    founder.group_rename(group, "one", 2_000).await.unwrap();
    founder.group_set_budget(50_000, hour).await.unwrap();
    let (items, _) = look(hour).await;
    let size = items[0].ct.len() as u64;
    assert_eq!((items.len(), budget().await), (1, 50_000 - size));
    // Not kept: it comes back, and the item goes again after a while.
    let (rows, ct) = (&items[0].rows, &items[0].ct);
    let said = founder.group_queue_said(group, rows, QueueSaid::Limited, size, hour);
    said.await.unwrap();
    assert_eq!(budget().await, 50_000);
    let (none, next) = look(hour + 999).await;
    assert_eq!((none.len(), next), (0, Some(hour + 1_000)));
    let (items, _) = look(hour + 1_000).await;
    // The app may have ended before it stored that the server took it. The same bytes go again, and the
    // server keeps them once.
    assert_eq!((&items[0].rows, &items[0].ct), (rows, ct));
    founder
        .group_queue_said(group, rows, QueueSaid::Ok, 0, hour)
        .await
        .unwrap();
    // The device gets it over a session while it is on its way to the queue.
    founder
        .group_rename(group, "by a session", 2_000)
        .await
        .unwrap();
    let (items, _) = look(hour).await;
    let mut entries = entries_in(&items[0]);
    let hash = entry_hash(&entries.remove(0));
    founder
        .group_handed(group, &[hash], other.id)
        .await
        .unwrap();
    assert!(look(hour).await.0.is_empty());
    let said = founder.group_queue_said(group, &items[0].rows, QueueSaid::Ok, 0, hour);
    assert!(said.await.unwrap().is_empty());
}

/// A member may write into a queue all the time, so that the server takes nothing else for it. That keeps a
/// text out after a while, but not what says who is in the group.
#[tokio::test]
async fn a_commit_and_a_change_are_tried_for_a_day_at_a_limited_queue() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    has_queue(group, b, &[a]).await;
    a.group_write(group, 1, "hi").await.unwrap();
    a.group_seal_next(group).await.unwrap().unwrap();
    step(a, group).await;
    a.group_rename(group, "new", 2_000).await.unwrap();

    let begun = 1_000 * DAY;
    let (mut now, mut tries) = (begun, BTreeMap::<u8, Vec<u64>>::new());
    loop {
        let found = a.group_to_queue(group, &[], SERVER, (now, false));
        let (items, next) = found.await.unwrap();
        for item in &items {
            for entry in entries_in(item) {
                tries.entry(entry[2]).or_default().push(now - begun);
            }
            let size = item.ct.len() as u64;
            let said = a.group_queue_said(group, &item.rows, QueueSaid::Limited, size, now);
            said.await.unwrap();
        }
        match next {
            _ if !items.is_empty() => {}
            Some(at) => now = at,
            None => break,
        }
    }
    assert!(a.group_queues(group).await.unwrap().waiting.is_empty());
    let first = [0, 1, 3, 7, 15, 31, 63, 127, 255, 511].map(|at| at * 1_000);
    let (change, text) = (&tries[&1], &tries[&2]);
    assert_eq!(text[..], first[..8]);
    assert_eq!(&tries[&3], change);
    assert_eq!(change[..10], first);
    assert!(change[9..].windows(2).all(|two| two[1] - two[0] == 300_000));
    assert!((DAY - 300_000..=DAY).contains(change.last().unwrap()));
}

/// A text that finds no room in the budget goes into no queue. What says who is in the group waits for room,
/// for a day at most, and holds up nothing smaller.
#[tokio::test]
async fn a_commit_and_a_change_wait_for_room_in_the_budget() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    has_queue(group, b, &[a]).await;
    let mut now = 1_000 * DAY;
    let look = async |budget, now| {
        a.group_set_budget(budget, now).await.unwrap();
        let found = a.group_to_queue(group, &[], SERVER, (now, false));
        found.await.unwrap()
    };
    let kinds = |items: &[QueuedLook]| -> Vec<u8> {
        let entries = items.iter().flat_map(entries_in);
        entries.map(|entry| entry[2]).collect()
    };
    let rename = async |title| a.group_rename(group, title, 2_000).await.unwrap();
    let waits = async || a.group_queues(group).await.unwrap().waiting.len();

    step(a, group).await;
    rename("one").await;
    let (items, _) = look(1 << 20, now).await;
    assert_eq!(kinds(&items), [3, 1]);
    // Only the change, which comes last, has room.
    let (items, _) = look(items[1].ct.len() as u64, now).await;
    assert_eq!(kinds(&items), [1]);
    let said = a.group_queue_said(group, &items[0].rows, QueueSaid::Ok, 0, now);
    said.await.unwrap();

    now += 1_000;
    rename("two").await;
    a.group_write(group, 1, "hi").await.unwrap();
    a.group_seal_next(group).await.unwrap().unwrap();
    let (none, next) = look(0, now).await;
    assert_eq!((none.len(), next), (0, Some(now + 1_000)));
    assert_eq!(waits().await, 2);
    assert_eq!(kinds(&look(1 << 20, now + 2_000).await.0), [3, 1]);

    let begun = now;
    while let (_, Some(next)) = look(0, now).await {
        assert!(next > now && next <= begun + DAY);
        now = next;
    }
    assert_eq!(waits().await, 0);
    assert!((DAY - 300_000..=DAY).contains(&(now - begun)));
}

/// A newcomer cannot use a Commit without its Welcome and what that says is reflected, so those wait as
/// long as the Commit does, at a limited queue and for room in the budget.
#[tokio::test]
async fn a_welcome_waits_as_long_as_its_commit() {
    let team = team(1).await;
    let (group, founder) = (team.group, &team.phones[0]);
    let person = TestPerson::new(50);
    let guest = phone(&person, 150, &[150]).await;
    let accept = person.accept(group, "guest", team.person(0), StayId(group.0), &[]);
    let join = guest.group_ask_with(group, 1_000, queue(9)).await.unwrap();
    for entry in [&accept.entry, &person.record(&[150], 10).entry, &join] {
        let taken = founder.group_take(group, founder.id, entry, 1_000).await;
        taken.unwrap();
    }
    founder.group_commit(group, false, 1_000).await.unwrap();
    let look = async |budget, now| {
        founder.group_set_budget(budget, now).await.unwrap();
        let found = founder.group_to_queue(group, &[], SERVER, (now, false));
        found.await.unwrap()
    };
    let kinds = async || -> BTreeSet<u8> {
        let waiting = founder.group_queues(group).await.unwrap().waiting;
        let look = founder.group_look(group).await.unwrap();
        let kind = |hash| look.entries.iter().find(|entry| entry.0 == hash).unwrap().1;
        waiting.into_iter().map(|row| kind(row.1)).collect()
    };
    let begun = 1_000 * DAY;
    let (mut now, mut full) = (begun, true);
    // By turns there is no room and the queue is limited.
    while now < begun + 6 * HOUR {
        let (items, next) = look(if full { 0 } else { BUDGET }, now).await;
        for item in &items {
            let said = founder.group_queue_said(group, &item.rows, QueueSaid::Limited, 0, now);
            said.await.unwrap();
        }
        let all = BTreeSet::from([FACT, COMMIT, WELCOME, REFLECTED]);
        assert_eq!(kinds().await, all, "after {} s", (now - begun) / 1_000);
        now = next.unwrap_or(now + 300_000);
        full = !full;
    }
    // About a day, as the first pauses were longer here.
    while let (_, Some(next)) = look(0, now).await {
        assert!(next > now && next <= begun + DAY + HOUR);
        now = next;
    }
    assert!(kinds().await.is_empty());
}

/// The log keeps an entry for 30 days, and whoever comes in later needs the change as well.
#[tokio::test]
async fn an_old_change_is_tried_as_long_as_a_new_one() {
    let team = team(1).await;
    let (group, founder) = (team.group, &team.phones[0]);
    let wall = 31 * DAY;
    founder.group_prune(group, wall).await.unwrap();
    let person = TestPerson::new(50);
    let guest = phone(&person, 150, &[150]).await;
    let accept = person.accept(group, "guest", team.person(0), StayId(group.0), &[]);
    let join = guest.group_ask_with(group, wall, queue(9)).await.unwrap();
    for entry in [&accept.entry, &person.record(&[150], 10).entry, &join] {
        let taken = founder.group_take(group, founder.id, entry, wall).await;
        taken.unwrap();
    }
    founder.group_commit(group, false, wall).await.unwrap();
    let packed = async || {
        let waiting = founder.group_queues(group).await.unwrap().waiting;
        waiting.iter().filter(|row| row.2).count()
    };
    let before = packed().await;
    let (begun, mut now) = (1_000 * DAY, 1_000 * DAY);
    while now < begun + HOUR {
        let found = founder.group_to_queue(group, &[], SERVER, (now, false));
        let (items, next) = found.await.unwrap();
        for item in &items {
            let size = item.ct.len() as u64;
            let said = founder.group_queue_said(group, &item.rows, QueueSaid::Limited, size, now);
            said.await.unwrap();
        }
        now = if items.is_empty() { next.unwrap() } else { now };
    }
    assert!(before >= 4, "{before}");
    assert_eq!(packed().await, before);
}

/// `whom` has a queue, and these others know that.
async fn has_queue(group: GroupId, whom: &Phone, others: &[&Phone]) {
    let card = whom.group_queue_card(group, 5_000, queue(9)).await.unwrap();
    for other in others {
        let taken = other.group_take(group, whom.id, &card, 2_000).await;
        assert!(taken.unwrap().fresh);
    }
}

/// The text was sealed before this device heard of the removal, so the removed one may have it over a
/// session. Its queue gets nothing any more.
#[tokio::test]
async fn what_waits_for_a_queue_goes_when_its_device_is_out() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    has_queue(group, b, &[a]).await;
    a.group_write(group, 1, "hi").await.unwrap();
    let hash = a.group_seal_next(group).await.unwrap().unwrap();
    let waiting = async || a.group_queues(group).await.unwrap().waiting;
    assert_eq!(waiting().await, [(b.id, hash, false)]);
    let removal = team.person(0).remove(group, team.peer(1));
    let taken = a.group_take(group, a.id, &removal.entry, 2_000).await;
    taken.unwrap();
    let old = waiting().await;
    assert!(old.contains(&(b.id, hash, false)));
    assert!(all_queued(a, group).await.0.is_empty());
    assert!(waiting().await.is_empty());
    assert_eq!(
        a.group_shown(group, &[hash], &[b.id]).await.unwrap(),
        [[hash]]
    );
}

/// The yes is for an entry that nobody may be able to open any more.
#[tokio::test]
async fn a_late_yes_says_nothing_of_a_text_that_was_sealed_again() {
    let team = team(3).await;
    let group = team.group;
    let [a, b, c] = &team.phones[..] else {
        panic!()
    };
    has_queue(group, c, &[a, b]).await;
    let (one, two) = (step(a, group).await, step(b, group).await);
    let (loser, won) = if one.0 > two.0 { (a, two) } else { (b, one) };
    let key = loser.group_write(group, 1, "hi").await.unwrap();
    let old = loser.group_seal_next(group).await.unwrap().unwrap();
    let next = async || {
        let found = loser.group_to_queue(group, &[], SERVER, (1_000, false));
        found.await.unwrap().0
    };
    let first = next().await;
    let hashes = |items: &[QueuedLook]| -> Vec<EntryHash> {
        let entries = items.iter().flat_map(entries_in);
        entries.map(|entry| entry_hash(&entry)).collect()
    };
    assert!(hashes(&first).contains(&old));
    let taken = loser.group_take(group, c.id, &won.1, 2_000).await.unwrap();
    assert!(taken.moved);
    let new = loser.group_seal_next(group).await.unwrap().unwrap();
    assert_ne!(new, old);
    let said = async |items: &[QueuedLook]| {
        let rows: Vec<_> = items.iter().flat_map(|item| item.rows.clone()).collect();
        let said = loser.group_queue_said(group, &rows, QueueSaid::Ok, 0, 1_000);
        said.await.unwrap()
    };
    assert!(said(&first).await.is_empty());
    let second = next().await;
    assert_eq!(hashes(&second), [new]);
    assert_eq!(said(&second).await, [key]);
}

/// The server takes no request with a longer body.
#[tokio::test]
async fn one_request_holds_what_the_server_takes() {
    let team = team(2).await;
    let group = team.group;
    let [a, b] = &team.phones[..] else { panic!() };
    has_queue(group, b, &[a]).await;
    let mut sealed = Vec::new();
    for n in 0..100 {
        a.group_write(group, n, &"a".repeat(12_000)).await.unwrap();
        sealed.extend(a.group_seal_next(group).await.unwrap());
    }
    let (mut sent, mut requests) = (Vec::new(), 0);
    while sent.len() < sealed.len() {
        let found = a.group_to_queue(group, &[], SERVER, (1_000, false)).await;
        let items = found.unwrap().0;
        assert!(!items.is_empty());
        // In base64. The server takes 1 MiB with what is around it.
        let body: usize = items.iter().map(|item| item.ct.len().div_ceil(3) * 4).sum();
        assert!(body < 1 << 20, "{body}");
        for item in &items {
            let said = a.group_queue_said(group, &item.rows, QueueSaid::Ok, 0, 1_000);
            said.await.unwrap();
            sent.extend(entries_in(item).iter().map(|entry| entry_hash(entry)));
        }
        requests += 1;
    }
    assert!(sent == sealed && requests <= 3, "{requests}");
}

/// How long the database works on one entry for all others of a full group, none of whom is on:
/// `cargo test --locked -p chat_core --features test-hooks --test group_store one_entry_for_119 --
/// --ignored --nocapture`.
#[tokio::test]
#[ignore = "measurement"]
async fn one_entry_for_119_queues() {
    let team = team(1).await;
    let (group, founder) = (team.group, &team.phones[0]);
    let mut seeds = 102..=220u8;
    for n in 2..=41 {
        let person = TestPerson::new(n);
        let devices: Vec<u8> = seeds.by_ref().take(3).collect();
        let accept = person.accept(group, "somebody", team.person(0), StayId(group.0), &[]);
        let mut entries = vec![accept.entry, person.record(&devices, 10).entry];
        for seed in devices {
            let device = person.rogue(group, seed, person.device(seed).installation, seed);
            entries.push(device.ask_queue(1_000, queue(seed)));
        }
        for entry in &entries {
            let taken = founder.group_take(group, founder.id, entry, 1_000).await;
            taken.unwrap();
        }
    }
    while members(founder, group).await.len() < 120 {
        let made = founder.group_commit(group, false, 1_000).await.unwrap();
        let commit = &made.expect("somebody to let in").entries[..1];
        let other = TestPerson::new(2).device(102);
        founder.group_handed(group, commit, other).await.unwrap();
    }
    founder.group_set_budget(BUDGET, 1_000).await.unwrap();
    all_queued(founder, group).await;
    founder.group_set_budget(BUDGET, 1_000).await.unwrap();
    let begun = std::time::Instant::now();
    founder.group_rename(group, "new", 1_000).await.unwrap();
    let made = begun.elapsed();
    let begun = std::time::Instant::now();
    let first = founder.group_to_queue(group, &[], SERVER, (1_000, false));
    let first = first.await.unwrap().0.len();
    let read = begun.elapsed();
    println!("made in {made:?}, the first {first} items in {read:?}");
    let (items, requests) = all_queued(founder, group).await;
    assert_eq!((items.len(), requests), (119, 2));
}

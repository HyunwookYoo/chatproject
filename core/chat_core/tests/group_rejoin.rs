#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A device that cannot follow the winning branch by itself finds that out, asks to come in again,
//! and loses as little as possible (M9 design 7.4, 8.3, 8.4).
include!("support/group_network.rs");

use chat_core::storage_fixture::{entry_hash, with_join_at};

const DAY: u64 = 86_400_000;
const WALL: u64 = NOW * 1000;
const OWN_KEYS: ConversationId = ConversationId([0; 32]);

impl GroupNet {
    async fn tip(&self, n: usize, group: GroupId) -> (u64, CommitHash) {
        let status = self.store(n).group_status(group).await.unwrap();
        *status.tip.commits.last().unwrap()
    }
    /// `n` asks for a new leaf at this time of its clock, and nobody hears of it yet.
    async fn asks_again(&self, n: usize, group: GroupId, wall: u64) -> Vec<u8> {
        let store = self.store(n);
        let join = store.group_ask(group, wall).await.unwrap();
        let taken = store.group_take(group, self.id(n), &join, wall).await;
        assert!(taken.unwrap().fresh);
        join
    }
    /// `by` grants a request of `n`, which gets everything there is. Whether it is where `by` is.
    async fn granted(&self, by: usize, n: usize, group: GroupId, join: &[u8], wall: u64) -> bool {
        let (giver, store) = (self.store(by), self.store(n));
        let taken = giver.group_take(group, self.id(n), join, wall).await;
        assert!(taken.unwrap().fresh);
        let made = giver.group_commit(group, false, wall).await.unwrap();
        let made = made.expect("nothing to grant");
        carry(group, &giver, &store, wall).await.unwrap();
        let handed = giver.group_handed(group, &made.entries[..1], self.id(n));
        handed.await.unwrap();
        self.tip(n, group).await == self.tip(by, group).await
    }
    async fn own_keys(&self, n: usize) -> usize {
        self.store(n).mls_global_rows(None).await.unwrap().len()
    }
}

// The keys of a request

/// A guest may wait for longer than entries are kept, and a Welcome for the request before the
/// newest one may still be on its way.
#[tokio::test]
async fn the_key_of_a_request_stays_while_it_can_be_answered() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let (store, before) = (net.store(1), net.own_keys(1).await);
    let first = net.asks_again(1, group, WALL + DAY).await;
    store.group_prune(group, WALL + 40 * DAY).await.unwrap();
    let second = net.asks_again(1, group, WALL + 40 * DAY).await;
    store.group_prune(group, WALL + 69 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before + 2);
    assert!(net.granted(0, 1, group, &first, WALL + 69 * DAY).await);
    assert!(net.granted(0, 1, group, &second, WALL + 69 * DAY).await);

    // 30 days after the newer one was made nothing of the older one is on its way any more.
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let (store, before) = (net.store(1), net.own_keys(1).await);
    net.asks_again(1, group, WALL + DAY).await;
    let second = net.asks_again(1, group, WALL + 2 * DAY).await;
    store.group_prune(group, WALL + 33 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before + 1);
    assert!(net.granted(0, 1, group, &second, WALL + 33 * DAY).await);
}

/// The seven days count from the Welcome that used the key, not from the first one of all.
#[tokio::test]
async fn the_key_of_a_rejoin_stays_for_7_days_too() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let (store, back) = (net.store(1), WALL + 40 * DAY);
    store.group_prune(group, back).await.unwrap();
    let before = net.own_keys(1).await;
    let join = net.asks_again(1, group, back).await;
    assert!(net.granted(0, 1, group, &join, back).await);
    store.group_prune(group, back + 6 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before + 1);
    store.group_prune(group, back + 8 * DAY).await.unwrap();
    assert_eq!(net.own_keys(1).await, before);
}

/// Every new 1:1 conversation makes a KeyPackage, and of those only the newest 64 stay.
#[tokio::test]
async fn direct_key_packages_push_out_no_request() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let store = net.store(1);
    let join = net.asks_again(1, group, WALL).await;
    let messages = store.messages().await.unwrap();
    for _ in 0..70 {
        messages.mls_key_package().await.unwrap();
    }
    let kept = net.own_keys(1).await;
    messages.mls_key_package().await.unwrap();
    assert_eq!(net.own_keys(1).await, kept, "the limit still holds");
    assert!(net.granted(0, 1, group, &join, WALL).await);
}

/// Any member can put a copy of the KeyPackage into a request with another time.
#[tokio::test]
async fn a_forged_request_deletes_no_key() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    let (store, late) = (net.store(1), WALL + 31 * DAY);
    let join = net.asks_again(1, group, WALL).await;
    let forged = with_join_at(group, &join, WALL + DAY);
    let taken = store.group_take(group, net.id(2), &forged, WALL).await;
    assert!(taken.unwrap().fresh);
    store.group_prune(group, late).await.unwrap();
    // It stays for no longer than other entries.
    let entries = store.group_look(group).await.unwrap().entries;
    assert!(entries.iter().all(|entry| entry.0 != entry_hash(&forged)));
    assert!(net.granted(0, 1, group, &join, late).await);
}

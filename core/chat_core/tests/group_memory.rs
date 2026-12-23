#![cfg(all(feature = "test-hooks", debug_assertions))]
//! Entries that wait do not fill the memory, however many there are. This has its own binary, as it
//! counts what every test in it allocates.
#[path = "support/m4_store.rs"]
#[allow(dead_code)]
mod support;

use chat_core::storage_fixture::{Fixture, TestPerson};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), SeqCst) + layout.size();
        MOST.fetch_max(live, SeqCst);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), SeqCst);
        unsafe { System.dealloc(at, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// A text sealed in an epoch that is far away, as an entry of nearly 61 KB.
fn far_text(n: u8) -> Vec<u8> {
    let mut entry = minicbor::Encoder::new(Vec::new());
    let head = entry.array(4).unwrap().u8(1).unwrap().u8(2).unwrap();
    head.u64(100_000).unwrap().bytes(&vec![n; 61_000]).unwrap();
    entry.into_writer()
}

#[tokio::test]
async fn waiting_entries_are_read_one_at_a_time() {
    let (person, dir) = (TestPerson::new(1), tempfile::tempdir().unwrap());
    let store = Fixture::open(dir.path(), support::protector())
        .await
        .unwrap();
    let account = person.account(101, &[101]);
    store.handle.commit_account(account).await.unwrap();
    let group = store.group_create("hiking", "me", 1_000).await.unwrap();
    let mut most = Vec::new();
    for texts in [0..10, 10..200] {
        for n in texts {
            let planted = store.group_plant(group, &far_text(n), true).await;
            planted.unwrap();
        }
        let before = LIVE.load(SeqCst);
        MOST.store(before, SeqCst);
        store.group_settle(group, 2_000).await.unwrap();
        most.push(MOST.load(SeqCst) - before);
    }
    let waiting = store.group_look(group).await.unwrap().entries;
    assert_eq!(waiting.iter().filter(|entry| entry.2 == 0).count(), 200);
    assert!(most[1] < most[0] + 500_000, "{most:?}");
    store.close().await;
}

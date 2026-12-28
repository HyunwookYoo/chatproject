#![cfg(all(feature = "test-hooks", debug_assertions))]
//! Entries that wait do not fill the memory, however many there are. This has its own binary, as it
//! counts what every test in it allocates.
#[path = "support/m4_store.rs"]
#[allow(dead_code)]
mod support;

use chat_core::MessageId;
use chat_core::group_fixture::{DeviceId, EntryHash, StayId};
use chat_core::storage_fixture::{Fixture, Rogue, TestPerson, nse_preview, pushed_form};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Instant;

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

/// What the iOS extension has to read and to hold for a text in the largest group. Run with
/// `cargo test --release` as well: the time is for the phone's writer.
#[tokio::test]
#[ignore = "measurement"]
async fn the_state_file_of_120_devices() {
    let (owner, dir) = (TestPerson::new(1), tempfile::tempdir().unwrap());
    let store = Fixture::open(dir.path(), support::protector())
        .await
        .unwrap();
    let account = owner.account(101, &[101]);
    store.handle.commit_account(account).await.unwrap();
    let group = store.group_create(&"가".repeat(21), "me", 1_000).await.unwrap();
    let me = owner.device(101);
    let (mut seeds, mut waiting, mut inside) = (102..=220u8, VecDeque::new(), Vec::new());
    for n in 2..=41 {
        let person = TestPerson::new(n);
        let devices: Vec<u8> = seeds.by_ref().take(3).collect();
        let name = "가".repeat(21);
        let accept = person.accept(group, &name, &owner, StayId(group.0), &[]);
        let mut entries = vec![accept.entry, person.record(&devices, 10).entry];
        for seed in devices {
            let device = person.rogue(group, seed, person.device(seed).installation, seed);
            entries.push(device.ask(1_000, 86_400));
            waiting.push_back(device);
        }
        for entry in &entries {
            store.group_take(group, me, entry, 1_000).await.unwrap();
        }
    }
    let bodies = async |to: DeviceId, hashes: &[EntryHash]| {
        let given = store.group_bodies(group, to, hashes);
        given.await.unwrap()
    };
    while !waiting.is_empty() {
        let made = store.group_commit(group, false, 1_000).await.unwrap();
        let entries = made.expect("somebody to let in").entries;
        let other = waiting[0].id();
        store.group_handed(group, &entries, other).await.unwrap();
        let commit = bodies(me, &entries[..1]).await.remove(0);
        inside.iter().for_each(|device: &Rogue| device.follow(&commit));
        let leaves = store.group_status(group).await.unwrap().leaves;
        while let Some(at) = waiting.iter().position(|d| leaves.iter().any(|l| l.device == d.id())) {
            let device = waiting.remove(at).unwrap();
            device.enter(&bodies(device.id(), &entries[1..2]).await[0]);
            inside.push(device);
        }
    }
    assert_eq!(inside.len(), 119);
    let look = async |what: &str| {
        let pushed = pushed_form(group, &inside[0].seal(MessageId([255; 16]), 9_999, "hi"));
        let begun = Instant::now();
        let file = store.group_state_file(group).await.unwrap();
        let read = begun.elapsed();
        let (path, new) = (dir.path().join("state"), dir.path().join("new"));
        let begun = Instant::now();
        std::fs::write(&new, &file).unwrap();
        std::fs::rename(&new, &path).unwrap();
        let written = begun.elapsed();
        let size = file.len();
        drop(file);
        let before = LIVE.load(SeqCst);
        MOST.store(before, SeqCst);
        let begun = Instant::now();
        let file = std::fs::read(&path).unwrap();
        let shown = nse_preview(&file, &pushed).unwrap();
        let opened = begun.elapsed();
        assert!(shown.ends_with(": hi"), "{shown}");
        println!(
            "{what}: {} KiB, made in {read:?}, written in {written:?}, opened in {opened:?} with {} KiB",
            size / 1024,
            (MOST.load(SeqCst) - before) / 1024
        );
    };
    look("nobody wrote").await;
    for epoch in 1..=6u8 {
        for (n, device) in (0u8..).zip(&inside) {
            let mut id = [epoch; 16];
            id[0] = n;
            let text = device.seal(MessageId(id), u64::from(epoch) * 1_000, "hi");
            store.group_take(group, me, &text, 1_000).await.unwrap();
        }
        look(&format!("everybody wrote in {epoch} epochs")).await;
        let made = store.group_make(group, None, &[], &[], &[], 1_000).await.unwrap();
        let commit = bodies(me, &made.entries[..1]).await.remove(0);
        inside.iter().for_each(|device| device.follow(&commit));
    }
    store.close().await;
}

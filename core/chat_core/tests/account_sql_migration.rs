#![cfg(all(feature = "test-hooks", debug_assertions))]
//! The migration tests that kill a child process mid-migration live in
//! account_sql_migration_process.rs: a spawn here would let the child's copy
//! of a store's lock descriptor outlive that store's close (see there).
#[path = "support/m4_store.rs"]
mod support;
#[path = "support/sql_migration.rs"]
mod sql_migration;
use chat_core::{
    CoreError, ErrorCode,
    account::{Secret32, StoreId, storage::KeyProtector},
};
use chat_core::{
    account::storage::Store,
    storage_fixture::{DbProbe, Fixture, UpgradeProbe, assert_account_preserved, migration_states},
};
use sha2::{Digest, Sha256};
use sql_migration::{Resources, cleanup_fixture, legacy, resources};
use std::fs;
use std::path::Path;
#[cfg(windows)]
use std::process::Command;
use std::sync::{Arc, Mutex, atomic::Ordering};
use subtle::ConstantTimeEq;
use support::{protector, state};

#[derive(Clone, Copy)]
enum RecoveryFault {
    None,
    MissingKey,
    MissingSalt,
    WrongKey,
    WrongSalt,
}
struct PersistedProtector {
    resources: Arc<Resources>,
    legacy: StoreId,
    fault: RecoveryFault,
    slots: Mutex<Vec<StoreId>>,
    events: Mutex<Vec<&'static str>>,
}
impl KeyProtector for PersistedProtector {
    fn protect(&self, id: StoreId, secret: &Secret32) -> Result<Vec<u8>, CoreError> {
        let blob = self.resources.protect(id, secret)?;
        self.slots.lock().unwrap().push(id);
        Ok(blob)
    }
    fn unprotect(&self, id: StoreId, blob: &[u8]) -> Result<Secret32, CoreError> {
        if id == self.legacy {
            return self.resources.unprotect(id, blob);
        }
        let slot = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .position(|s| *s == id)
            .unwrap();
        self.events
            .lock()
            .unwrap()
            .push(if slot == 0 { "read-key" } else { "read-salt" });
        if matches!(
            (self.fault, slot),
            (RecoveryFault::MissingKey, 0) | (RecoveryFault::MissingSalt, 1)
        ) {
            return Err(CoreError::new(
                ErrorCode::StorageMissing,
                "fixture_saved_material_unreadable",
            ));
        }
        let secret = self.resources.unprotect(id, blob)?;
        if matches!(
            (self.fault, slot),
            (RecoveryFault::WrongKey, 0) | (RecoveryFault::WrongSalt, 1)
        ) {
            return Ok(Secret32::from(std::array::from_fn(|i| {
                secret.as_bytes()[i] ^ u8::from(i == 0)
            })));
        }
        Ok(secret)
    }
    fn delete(&self, id: StoreId) -> Result<(), CoreError> {
        if id == self.legacy {
            self.events.lock().unwrap().push("delete-legacy");
        }
        self.resources.delete(id)
    }
}
fn persisted_protector(root: &Path, fault: RecoveryFault) -> Arc<PersistedProtector> {
    legacy(root);
    Arc::new(PersistedProtector {
        resources: resources(root),
        legacy: StoreId(fs::read(root.join("store.id")).unwrap().try_into().unwrap()),
        fault,
        slots: Mutex::new(Vec::new()),
        events: Mutex::new(Vec::new()),
    })
}
async fn rejected_persisted_recovery(fault: RecoveryFault) {
    let dir = tempfile::tempdir().unwrap();
    let p = persisted_protector(dir.path(), fault);
    let snapshot = fs::read(dir.path().join("account.bin")).unwrap();
    let wrapping = fs::read(dir.path().join("key.wrap")).unwrap();
    let result = Fixture::open(dir.path(), p.clone()).await;
    if let Ok(f) = result {
        f.close().await;
        panic!("unrecoverable saved DB material accepted");
    }
    assert!(fs::read(dir.path().join("account.bin")).unwrap() == snapshot);
    assert!(fs::read(dir.path().join("key.wrap")).unwrap() == wrapping);
    assert_eq!(fs::read(dir.path().join("store.id")).unwrap(), p.legacy.0);
    assert!(p.resources.slot(p.legacy).is_file());
    assert!(!dir.path().join("storage.mode").exists());
    let events = p.events.lock().unwrap();
    assert!(events.contains(&"read-key"));
    assert!(!events.contains(&"delete-legacy"));
    drop(events);
    assert_eq!(p.slots.lock().unwrap().len(), 2);
    for slot in p.slots.lock().unwrap().iter() {
        assert!(p.resources.slot(*slot).is_file());
    }
    cleanup_fixture(dir, "unrecoverable-persisted-material");
}
#[tokio::test]
async fn persisted_db_material_missing_key_preserves_legacy() {
    rejected_persisted_recovery(RecoveryFault::MissingKey).await;
}
#[tokio::test]
async fn persisted_db_material_missing_salt_preserves_legacy() {
    rejected_persisted_recovery(RecoveryFault::MissingSalt).await;
}
#[tokio::test]
async fn persisted_db_material_wrong_key_preserves_legacy() {
    rejected_persisted_recovery(RecoveryFault::WrongKey).await;
}
#[tokio::test]
async fn persisted_db_material_wrong_salt_preserves_legacy() {
    rejected_persisted_recovery(RecoveryFault::WrongSalt).await;
}
#[tokio::test]
async fn persisted_db_material_is_recovered_before_legacy_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let p = persisted_protector(dir.path(), RecoveryFault::None);
    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    let loaded = f.handle.load_account().await.unwrap().unwrap();
    assert_eq!(loaded.installation, state(17).installation);
    assert!(bool::from(loaded.payload.ct_eq(&state(17).payload)));
    f.close().await;
    assert_eq!(
        *p.events.lock().unwrap(),
        vec!["read-key", "read-salt", "delete-legacy"]
    );
    assert!(!p.resources.slot(p.legacy).exists());
    assert_eq!(p.resources.count(), 2);
    assert!(dir.path().join("storage.mode").is_file());
    cleanup_fixture(dir, "verified-persisted-material");
}


#[tokio::test]
async fn partial_key_resources_and_cleanup_failure_resume_only_owned_work() {
    let dir = tempfile::tempdir().unwrap();
    let p = resources(dir.path());
    let mut old = Store::open(dir.path(), p.clone()).unwrap();
    old.commit(&state(17)).unwrap();
    drop(old);
    let original_id = StoreId(
        fs::read(dir.path().join("store.id"))
            .unwrap()
            .try_into()
            .unwrap(),
    );
    let foreign = p.root.join("foreign-resource");
    fs::write(&foreign, b"retain-unowned-resource").unwrap();
    p.fail_at.store(3, Ordering::SeqCst); // SQL key succeeded, SQL salt failed.
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    assert_eq!(p.count(), 3);
    assert!(dir.path().join("db.keys.pending").is_file());
    let pending = fs::read(dir.path().join("db.keys.pending")).unwrap();
    let mut d = minicbor::Decoder::new(&pending);
    d.array().unwrap();
    d.u8().unwrap();
    d.bytes().unwrap();
    let partial_id = StoreId(d.bytes().unwrap().try_into().unwrap());
    let absent_salt = StoreId(d.bytes().unwrap().try_into().unwrap());
    assert!(p.slot(original_id).is_file());
    assert!(p.slot(partial_id).is_file());
    assert!(!p.slot(absent_salt).exists());
    p.fail_at.store(0, Ordering::SeqCst);
    p.fail_delete.store(true, Ordering::SeqCst);
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err()); // Own pending resources cannot yet be removed.
    assert!(dir.path().join("account.bin").is_file());
    p.fail_delete.store(false, Ordering::SeqCst);
    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    f.close().await;
    assert_eq!(p.count(), 3); // Two NEW DB slots plus the unrelated external resource.
    assert!(!p.slot(original_id).exists());
    assert!(!p.slot(partial_id).exists());
    assert_eq!(fs::read(&foreign).unwrap(), b"retain-unowned-resource");
    let keys = fs::read(dir.path().join("db.keys")).unwrap();
    let mut d = minicbor::Decoder::new(&keys);
    d.array().unwrap();
    d.u8().unwrap();
    d.bytes().unwrap();
    for _ in 0..2 {
        assert!(
            p.slot(StoreId(d.bytes().unwrap().try_into().unwrap()))
                .is_file()
        );
    }
    fs::write(dir.path().join("unrelated"), b"keep").unwrap();
    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    f.close().await;
    assert_eq!(fs::read(dir.path().join("unrelated")).unwrap(), b"keep");
    assert_eq!(p.count(), 3);

    let dir = tempfile::tempdir().unwrap();
    legacy(dir.path());
    let p = resources(dir.path());
    p.fail_delete.store(true, Ordering::SeqCst);
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    assert!(dir.path().join("storage.mode").is_file());
    assert!(dir.path().join("store.id").is_file());
    assert!(!dir.path().join("account.bin").exists());
    p.fail_delete.store(false, Ordering::SeqCst);
    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    assert!(bool::from(
        f.handle
            .load_account()
            .await
            .unwrap()
            .unwrap()
            .payload
            .ct_eq(&state(17).payload)
    ));
    f.close().await;
    assert_eq!(p.count(), 2);
}

#[tokio::test]
async fn active_discard_is_rejected_and_never_active_phases_clear_transactionally() {
    for (index, state) in migration_states().into_iter().enumerate().skip(1) {
        let dir = tempfile::tempdir().unwrap();
        let p = resources(dir.path());
        let state = state.unwrap();
        let mut old = Store::open(dir.path(), p.clone()).unwrap();
        old.commit(&state).unwrap();
        drop(old);
        let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
        if index == 4 {
            assert_eq!(
                f.handle.discard_pending().await.unwrap_err().code,
                ErrorCode::AccountExists
            );
            assert_account_preserved(&state, &f.handle.load_account().await.unwrap().unwrap());
        } else {
            f.handle.discard_pending().await.unwrap();
            assert!(f.handle.load_account().await.unwrap().is_none());
        }
        f.close().await;
        let f = Fixture::open(dir.path(), p).await.unwrap();
        if index == 4 {
            assert_account_preserved(&state, &f.handle.load_account().await.unwrap().unwrap());
        } else {
            assert!(f.handle.load_account().await.unwrap().is_none());
        }
        f.close().await;
    }
}

#[tokio::test]
async fn unknown_schema_is_preserved_and_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let p = resources(dir.path());
    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    f.handle.commit_account(state(17)).await.unwrap();
    f.close().await;
    Fixture::set_unknown_schema(dir.path(), p.clone()).unwrap();
    let keys = fs::read(dir.path().join("db.keys")).unwrap();
    assert!(Fixture::open(dir.path(), p).await.is_err());
    assert!(fs::read(dir.path().join("db.keys")).unwrap() == keys);
}

#[tokio::test]
async fn canonical_and_symlink_aliases_share_writer_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir
        .path()
        .join("한글")
        .join("a".repeat(140))
        .join("b".repeat(140));
    fs::create_dir_all(&root).unwrap();
    legacy(&root);
    let alias = dir.path().join("alias");
    let target = dir.path().join("한글");
    assert!(!alias.starts_with(&target));
    let owned_parent = fs::canonicalize(dir.path()).unwrap();
    assert!(
        fs::canonicalize(&target)
            .unwrap()
            .starts_with(&owned_parent)
    );
    assert!(
        fs::canonicalize(alias.parent().unwrap())
            .unwrap()
            .starts_with(&owned_parent)
    );
    #[cfg(windows)]
    if let Err(error) = std::os::windows::fs::symlink_dir(&target, &alias) {
        assert_eq!(error.raw_os_error(), Some(1314));
        let output = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&target)
            .output()
            .unwrap();
        assert!(output.status.success(), "owned junction failed");
        println!(
            "native symlink privilege1314; owned directory junction exercises canonical alias instead"
        );
    }
    #[cfg(windows)]
    println!(
        "alias creation succeeded; directory reparse/symlink={}",
        fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &alias).unwrap();
    let alias_root = alias.join("a".repeat(140)).join("b".repeat(140));
    assert_eq!(
        fs::canonicalize(&alias_root).unwrap(),
        fs::canonicalize(&root).unwrap()
    );
    let p = resources(&root);
    let f = Fixture::open(&root.join("."), p.clone()).await.unwrap();
    assert_eq!(
        Fixture::open_blocking_error(&alias_root, p.clone()),
        ErrorCode::WriterBusy
    );
    f.close().await;
    let f = Fixture::open(&alias_root, p.clone()).await.unwrap();
    assert!(bool::from(
        f.handle
            .load_account()
            .await
            .unwrap()
            .unwrap()
            .payload
            .ct_eq(&state(17).payload)
    ));
    f.handle.suspend().await.unwrap();
    assert_eq!(
        Fixture::open_blocking_error(&root, p.clone()),
        ErrorCode::WriterBusy
    );
    f.handle.resume().await.unwrap();
    f.close().await;
    let preserved = fs::read(root.join("db.sqlite3")).unwrap();
    // Unlink only the exact owned alias, never recursively follow its target.
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    assert!(fs::symlink_metadata(&alias).is_err());
    assert!(target.is_dir());
    assert!(root.is_dir());
    assert_eq!(fs::read(root.join("db.sqlite3")).unwrap(), preserved);
}

#[tokio::test]
async fn pending_discard_keeps_sql_authority() {
    let dir = tempfile::tempdir().unwrap();
    legacy(dir.path());
    let f = Fixture::open(dir.path(), resources(dir.path()))
        .await
        .unwrap();
    let keys = fs::read(dir.path().join("db.keys")).unwrap();
    let mode = fs::read(dir.path().join("storage.mode")).unwrap();
    let guard = fs::read(dir.path().join("store.id")).unwrap();
    f.handle.discard_pending().await.unwrap();
    assert!(f.handle.load_account().await.unwrap().is_none());
    assert_eq!(f.account_rows().await, 0);
    f.close().await;
    let f = Fixture::open(dir.path(), resources(dir.path()))
        .await
        .unwrap();
    assert!(f.handle.load_account().await.unwrap().is_none());
    assert!(fs::read(dir.path().join("db.keys")).unwrap() == keys);
    assert_eq!(fs::read(dir.path().join("storage.mode")).unwrap(), mode);
    assert_eq!(fs::read(dir.path().join("store.id")).unwrap(), guard);
    f.handle.commit_account(state(18)).await.unwrap();
    f.close().await;
}

#[tokio::test]
async fn all_legacy_states_round_trip() {
    for expected in migration_states() {
        let dir = tempfile::tempdir().unwrap();
        let p = resources(dir.path());
        let mut old = Store::open(dir.path(), p.clone()).unwrap();
        if let Some(expected) = &expected {
            old.commit(expected).unwrap();
        }
        drop(old);
        let guard = fs::read(dir.path().join("store.id")).ok();
        let source_hash = expected.as_ref().map(|_| {
            let mut h = Sha256::new();
            for name in ["store.id", "key.wrap", "account.bin"] {
                let bytes = fs::read(dir.path().join(name)).unwrap();
                h.update((name.len() as u64).to_be_bytes());
                h.update(name.as_bytes());
                h.update((bytes.len() as u64).to_be_bytes());
                h.update(bytes);
            }
            <[u8; 32]>::from(h.finalize())
        });
        let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
        let loaded = f.handle.load_account().await.unwrap();
        match (&expected, &loaded) {
            (None, None) => {}
            (Some(expected), Some(loaded)) => assert_account_preserved(expected, loaded),
            _ => panic!("account phase lost"),
        }
        if let Some(guard) = &guard {
            assert_eq!(&fs::read(dir.path().join("store.id")).unwrap(), guard);
        }
        assert!(dir.path().join("storage.mode").is_file());
        let bytes = fs::read(dir.path().join("storage.mode")).unwrap();
        let mut d = minicbor::Decoder::new(&bytes);
        assert_eq!(d.array().unwrap(), Some(3));
        assert_eq!(d.u8().unwrap(), 1);
        let db = d.bytes().unwrap().to_vec();
        assert_eq!(db.len(), 16);
        if let Some(h) = source_hash {
            assert_eq!(d.bytes().unwrap(), h);
        } else {
            d.null().unwrap();
        }
        assert_eq!(d.position(), bytes.len());
        let keys = fs::read(dir.path().join("db.keys")).unwrap();
        let mut d = minicbor::Decoder::new(&keys);
        assert_eq!(d.array().unwrap(), Some(6));
        assert_eq!(d.u8().unwrap(), 1);
        assert_eq!(d.bytes().unwrap(), db);
        f.close().await;
        assert!(!dir.path().join("account.bin").exists());
        assert!(!dir.path().join("key.wrap").exists());
        assert!(Store::open(dir.path(), p.clone()).is_err());
        let f = Fixture::open(dir.path(), p).await.unwrap();
        let loaded = f.handle.load_account().await.unwrap();
        if let Some(expected) = &expected {
            assert_account_preserved(expected, loaded.as_ref().unwrap());
        } else {
            assert!(loaded.is_none());
        }
        f.close().await;
    }
}

#[tokio::test]
async fn old_binary_guard_survives_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let f = Fixture::open(dir.path(), resources(dir.path()))
        .await
        .unwrap();
    assert_eq!(fs::read(dir.path().join("store.id")).unwrap().len(), 16);
    assert!(dir.path().join("storage.mode").exists());
    f.close().await;
    assert!(Store::open(dir.path(), resources(dir.path())).is_err());
}

// ---- schema v1 -> v2 (M5) -------------------------------------------------------------

/// A real M4-shaped database: one conversation, three messages, two codec-1 outbox
/// rows (distinct retry facts) and one cancelled message. Built by the real message
/// repo on a fresh DB, then rewritten to the exact v1 shape by the narrow fixture.
async fn populated_database(root: &Path, p: Arc<dyn KeyProtector>) {
    use chat_core::account::PeerId;
    use chat_core::storage_fixture::MessageId;
    let f = Fixture::open(root, p.clone()).await.unwrap();
    f.handle
        .commit_account(migration_states().pop().unwrap().unwrap())
        .await
        .unwrap();
    let r = f.messages().await.unwrap();
    let peer = PeerId([2; 32]);
    let a = r
        .enqueue(peer, MessageId([1; 16]), "first".into(), 1)
        .await
        .unwrap();
    let b = r
        .enqueue(peer, MessageId([2; 16]), "second".into(), 2)
        .await
        .unwrap();
    let c = r
        .enqueue(peer, MessageId([3; 16]), "cancelled".into(), 3)
        .await
        .unwrap();
    r.cancel_send(c.key, 4).await.unwrap();
    f.saturate_message_attempts(a.key, false).await.unwrap();
    f.set_outbox_retry(b.key, 3, 4000, 123_456).await.unwrap();
    f.close().await;
}
async fn v1_database(root: &Path, p: Arc<dyn KeyProtector>) {
    populated_database(root, p.clone()).await;
    Fixture::downgrade_to_v1(root, p).unwrap();
}
/// A real M5-shaped database: the v1 content plus `mls_kv`/`mls_conversation` rows and one
/// sealed (codec 2) and one awaiting-encryption (codec 3) outbox row.
async fn v2_database(root: &Path, p: Arc<dyn KeyProtector>) {
    populated_database(root, p.clone()).await;
    Fixture::seed_v2_rows(root, p.clone()).unwrap();
    Fixture::downgrade_to_v2(root, p).unwrap();
}
const MAILBOX_TABLES: [&str; 9] = [
    "mailbox_store",
    "mailbox_cursor",
    "mailbox_pull",
    "mailbox_status_ahead",
    "mailbox_handoff",
    "mailbox_local",
    "mailbox_device",
    "mailbox_uptime",
    "mailbox_notify",
];

#[tokio::test]
async fn v1_db_upgrades_through_v2_to_v3() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v1_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((before.user_version, before.schema_version), (1, 1));
    assert!(!before.tables.iter().any(|t| t.starts_with("mls_")));
    assert_eq!(before.message_count, 3);
    assert_eq!(before.outbox.len(), 2);
    assert!(
        before
            .outbox
            .iter()
            .all(|o| o.codec == 1 && !o.wire.is_empty() && o.reencrypts.is_none())
    );

    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    let r = f.messages().await.unwrap();
    assert_eq!(r.list_conversations(None, 50).await.unwrap().items.len(), 1);
    f.close().await;
    let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    for table in [
        "mls_kv",
        "mls_conversation",
        "mls_delivery",
        "mls_hold",
        "mls_peer",
        "mls_receipt",
    ] {
        assert!(after.tables.iter().any(|t| t == table), "{table}");
    }
    for table in MAILBOX_TABLES {
        assert!(after.tables.iter().any(|t| t == table), "{table}");
    }
    assert_eq!(after.mailbox_local, vec![(1, 0, 0)]);
    // `message` rows (cancelled one included) are byte-for-byte unchanged.
    assert_eq!(after.message_rows, before.message_rows);
    assert_eq!(after.outbox.len(), 2);
    for (old, new) in before.outbox.iter().zip(&after.outbox) {
        assert_eq!(new.msg_id, old.msg_id);
        assert_eq!(new.codec, 3);
        assert!(new.wire.is_empty());
        assert_eq!(
            (new.attempts, new.retry_delay_ms, new.next_retry_at_ms),
            (old.attempts, old.retry_delay_ms, old.next_retry_at_ms)
        );
        assert_eq!(new.dispatch_state, old.dispatch_state);
        assert_eq!((new.reencrypts, new.waiting_peer_update), (Some(0), Some(0)));
    }
    assert_eq!(after.outbox[0].attempts, u32::MAX as i64);
    assert_eq!(after.outbox[1].next_retry_at_ms, 123_456);

    // A second open is a no-op on the upgraded database.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), after);
}

#[tokio::test]
async fn upgraded_schema_matches_a_fresh_v10_schema() {
    let upgraded = tempfile::tempdir().unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v1_database(upgraded.path(), p.clone()).await;
    Fixture::open(upgraded.path(), p.clone()).await.unwrap().close().await;
    Fixture::open(fresh.path(), p.clone()).await.unwrap().close().await;
    let a = Fixture::probe_database(upgraded.path(), p.clone()).unwrap();
    let b = Fixture::probe_database(fresh.path(), p).unwrap();
    assert!(a.schema.len() > 10);
    assert_eq!(a.schema, b.schema);
}

#[tokio::test]
async fn v2_db_rejected_by_v1_reader() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let error = Fixture::v1_reader_check(dir.path(), p.clone()).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageCorrupt);
    // The replica is a real v1 reader: it accepts a genuine v1 database.
    let v1 = tempfile::tempdir().unwrap();
    v1_database(v1.path(), p.clone()).await;
    Fixture::v1_reader_check(v1.path(), p).unwrap();
}

#[tokio::test]
async fn upgrade_interrupted_keeps_v1() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v1_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    Fixture::fail_next_upgrade(dir.path());
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    // Everything the failed transaction touched was rolled back.
    let interrupted = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!(interrupted, before);
    assert_eq!(interrupted.user_version, 1);
    // The next open migrates again and succeeds.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_eq!(after.message_rows, before.message_rows);
    assert!(after.outbox.iter().all(|o| o.codec == 3));
}

#[tokio::test]
async fn v2_db_upgrades_to_v3_preserving_everything() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v2_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((before.user_version, before.schema_version), (2, 2));
    assert!(!before.tables.iter().any(|t| t.starts_with("mailbox_")));
    assert_eq!(before.message_count, 3);
    let codecs: Vec<i64> = before.outbox.iter().map(|o| o.codec).collect();
    assert!(codecs.contains(&2) && codecs.contains(&3));
    let rows = |name: &str| {
        before.v2_rows.iter().find(|(t, _)| t == name).unwrap().1.len()
    };
    assert!(rows("mls_kv") > 0 && rows("mls_conversation") > 0);

    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    // Every v2 table is byte-identical; storage_meta is compared without its schema_version,
    // which is the one value the upgrade rebuilds (asserted above).
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.message_rows, before.message_rows);
    assert_eq!(after.outbox, pushed_zero(&before.outbox));
    for table in MAILBOX_TABLES {
        assert!(after.tables.iter().any(|t| t == table), "{table}");
    }
    assert_eq!(after.mailbox_local, vec![(1, 0, 0)]);
    // A second open is a no-op on the upgraded database.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), after);
}

#[tokio::test]
async fn v3_db_rejected_by_v2_reader() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let error = Fixture::v2_reader_check(dir.path(), p.clone()).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageCorrupt);
    // The replica is a real v2 reader: it accepts a genuine v2 database.
    let v2 = tempfile::tempdir().unwrap();
    v2_database(v2.path(), p.clone()).await;
    Fixture::v2_reader_check(v2.path(), p).unwrap();
}

#[tokio::test]
async fn upgrade_v2_interrupted_keeps_v2() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v2_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    Fixture::fail_next_upgrade(dir.path());
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    let interrupted = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!(interrupted, before);
    assert_eq!((interrupted.user_version, interrupted.schema_version), (2, 2));
    assert!(!interrupted.tables.iter().any(|t| t.starts_with("mailbox_")));
    // The next open migrates again and succeeds.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_eq!(after.v2_rows, before.v2_rows);
}

#[tokio::test]
async fn mailbox_seq_is_never_reused() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::mailbox_seq_after_clearing(dir.path(), p).unwrap(), 4);
}

// ---- schema v3 -> v4 (M7 push) -----------------------------------------------------------

const PUSH_TABLES: [&str; 5] = ["push_local", "push_tag", "push_peer", "push_own", "push_delivery"];

/// A real M6-shaped database: the v2 content (both outbox codecs, MLS rows) plus the mailbox
/// tables, rewritten to the exact v3 shape by the narrow fixture.
async fn v3_database(root: &Path, p: Arc<dyn KeyProtector>) {
    populated_database(root, p.clone()).await;
    Fixture::seed_v2_rows(root, p.clone()).unwrap();
    Fixture::downgrade_to_v3(root, p).unwrap();
}
/// `outbox` as a v4 database holds it after the upgrade: every row gains `pushed = 0`.
fn pushed_zero(rows: &[chat_core::storage_fixture::OutboxProbe]) -> Vec<chat_core::storage_fixture::OutboxProbe> {
    rows.iter().cloned().map(|o| chat_core::storage_fixture::OutboxProbe { pushed: Some(0), ..o }).collect()
}
/// The one `push_local` row a v4 database starts with: push on, nothing registered yet.
fn assert_push_seed(probe: &chat_core::storage_fixture::DbProbe) -> Vec<u8> {
    for table in PUSH_TABLES {
        assert!(probe.tables.iter().any(|t| t == table), "{table}");
    }
    assert_eq!(probe.push_local.len(), 1);
    let seed = &probe.push_local[0];
    assert_eq!((seed.id, seed.enabled, seed.platform), (1, 1, None));
    assert_eq!((&seed.token, &seed.own_handle, seed.own_issued_at_ms), (&None, &None, None));
    assert_eq!(seed.own_tag.len(), 16);
    assert_ne!(seed.own_tag, vec![0; 16]);
    seed.own_tag.clone()
}

#[tokio::test]
async fn fresh_database_is_v10_with_push_local_seed() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    populated_database(dir.path(), p.clone()).await;
    let probe = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((probe.user_version, probe.schema_version), (10, 10));
    let tag = assert_push_seed(&probe);
    assert_queue_seed(&probe);
    assert_eq!(probe.outbox.len(), 2);
    assert!(probe.outbox.iter().all(|o| o.pushed == Some(0)));
    // Reopening keeps the row (and its tag) as it is.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::probe_database(dir.path(), p.clone()).unwrap(), probe);
    // Every database draws its own tag.
    let other = tempfile::tempdir().unwrap();
    Fixture::open(other.path(), p.clone()).await.unwrap().close().await;
    assert_ne!(assert_push_seed(&Fixture::probe_database(other.path(), p).unwrap()), tag);
}

#[tokio::test]
async fn v3_upgrades_to_v4_keeping_rows() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v3_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((before.user_version, before.schema_version), (3, 3));
    assert!(!before.tables.iter().any(|t| t.starts_with("push_")));
    assert!(before.push_local.is_empty());
    assert_eq!(before.outbox.len(), 2);
    assert!(before.outbox.iter().all(|o| o.pushed.is_none()));
    let codecs: Vec<i64> = before.outbox.iter().map(|o| o.codec).collect();
    assert!(codecs.contains(&2) && codecs.contains(&3));
    assert_eq!(before.mailbox_local, vec![(1, 0, 0)]);

    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    // Every v3 row is byte-identical (storage_meta without schema_version, outbox without
    // pushed); queued outbox rows stay queued with pushed = 0.
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.message_rows, before.message_rows);
    assert_eq!(after.outbox, pushed_zero(&before.outbox));
    assert_eq!(after.mailbox_local, before.mailbox_local);
    assert_push_seed(&after);
    // A second open is a no-op on a v10 database.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), after);
}

#[tokio::test]
async fn v1_and_v2_chain_to_v10() {
    let p: Arc<dyn KeyProtector> = protector();
    for (version, dir) in [(1, tempfile::tempdir().unwrap()), (2, tempfile::tempdir().unwrap())] {
        if version == 1 {
            v1_database(dir.path(), p.clone()).await;
        } else {
            v2_database(dir.path(), p.clone()).await;
        }
        let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
        assert_eq!((before.user_version, before.schema_version), (version, version));
        Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
        let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
        assert_eq!((after.user_version, after.schema_version), (10, 10), "v{version}");
        assert_push_seed(&after);
        for table in MAILBOX_TABLES {
            assert!(after.tables.iter().any(|t| t == table), "v{version} {table}");
        }
        assert_eq!(after.message_rows, before.message_rows, "v{version}");
        assert_eq!(after.outbox.len(), before.outbox.len(), "v{version}");
        assert!(after.outbox.iter().all(|o| o.pushed == Some(0)), "v{version}");
    }
}

#[tokio::test]
async fn upgrade_fault_leaves_v3_intact() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v3_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    Fixture::fail_next_upgrade(dir.path());
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    // The push tables, the outbox column, the seed row and the storage_meta rebuild all rolled back.
    let interrupted = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!(interrupted, before);
    assert_eq!((interrupted.user_version, interrupted.schema_version), (3, 3));
    assert!(!interrupted.tables.iter().any(|t| t.starts_with("push_")));
    Fixture::v3_reader_check(dir.path(), p.clone()).unwrap();
    // The next open upgrades again and succeeds.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.outbox, pushed_zero(&before.outbox));
    assert_push_seed(&after);
}

#[tokio::test]
async fn v4_db_rejected_by_v3_reader() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let error = Fixture::v3_reader_check(dir.path(), p.clone()).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageCorrupt);
    // The replica is a real v3 reader: it accepts a genuine v3 database.
    let v3 = tempfile::tempdir().unwrap();
    v3_database(v3.path(), p.clone()).await;
    Fixture::v3_reader_check(v3.path(), p).unwrap();
}

// ---- schema v4 -> v5 (M8 queue) ----------------------------------------------------------

const QUEUE_TABLES: [&str; 4] = ["queue_local", "queue_own", "queue_peer", "queue_delivery"];

/// A real M7-shaped database: the v3 content plus queued `push_delivery` rows, a `push_peer`
/// row and a `mailbox_device` row, rewritten to the exact v4 shape by the narrow fixture.
async fn v4_database(root: &Path, p: Arc<dyn KeyProtector>) {
    populated_database(root, p.clone()).await;
    Fixture::seed_v2_rows(root, p.clone()).unwrap();
    Fixture::downgrade_to_v4(root, p.clone()).unwrap();
    Fixture::seed_v4_rows(root, p).unwrap();
}
/// The one `queue_local` row a v5 database starts with: mode auto, not qualified, nothing
/// computed yet; and the queue tables.
fn assert_queue_seed(probe: &chat_core::storage_fixture::DbProbe) {
    for table in QUEUE_TABLES {
        assert!(probe.tables.iter().any(|t| t == table), "{table}");
    }
    let seed = chat_core::storage_fixture::QueueLocalProbe {
        id: 1,
        mode: 0,
        qualified: 0,
        qualified_at_ms: None,
        verdict_at_ms: None,
    };
    assert_eq!(probe.queue_local, vec![seed]);
}

#[tokio::test]
async fn v4_upgrades_to_v5_keeping_rows() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v4_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((before.user_version, before.schema_version), (4, 4));
    assert!(!before.tables.iter().any(|t| t.starts_with("queue_")));
    assert!(before.push_delivery_kind.is_empty() && before.mailbox_device_v5.is_empty());
    let rows = |name: &str| before.v4_rows.iter().find(|(t, _)| t == name).unwrap().1.len();
    assert!(rows("push_delivery") > 0 && rows("push_peer") > 0 && rows("mailbox_device") > 0);

    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    // Every v4 row is byte-identical, the new columns aside: queued frames are PushHandle frames
    // (kind 1) and the recorded device is not qualified and not yet seen.
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.v4_rows, before.v4_rows);
    assert_eq!(after.message_rows, before.message_rows);
    assert_eq!(after.outbox, before.outbox);
    assert_eq!(after.push_local, before.push_local);
    assert_eq!(after.push_delivery_kind, vec![1, 1]);
    assert_eq!(after.mailbox_device_v5, vec![(0, None)]);
    assert_queue_seed(&after);
    // The push store still reads them as its queued deliveries.
    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    let deliveries = f.push_state().await.unwrap().deliveries;
    f.close().await;
    let seen: Vec<_> = deliveries.iter().map(|d| (d.recipient.0[0], d.msg_id.0[0], d.attempts, d.handed_off)).collect();
    assert_eq!(seen, vec![(3, 3, 0, false), (4, 4, 7, true)]);
    // A second open is a no-op on a v10 database.
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), after);
}

#[tokio::test]
async fn upgraded_v4_schema_matches_a_fresh_v10_schema() {
    let upgraded = tempfile::tempdir().unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v4_database(upgraded.path(), p.clone()).await;
    Fixture::open(upgraded.path(), p.clone()).await.unwrap().close().await;
    Fixture::open(fresh.path(), p.clone()).await.unwrap().close().await;
    let a = Fixture::probe_database(upgraded.path(), p.clone()).unwrap();
    let b = Fixture::probe_database(fresh.path(), p).unwrap();
    for name in ["queue_own_active", "queue_own_conversation", "queue_delivery_due", "push_delivery", "mailbox_device"] {
        assert!(a.schema.iter().any(|(n, _)| n == name), "{name}");
    }
    assert_eq!(a.schema, b.schema);
}

#[tokio::test]
async fn upgrade_fault_leaves_v4_intact() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v4_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    Fixture::fail_next_upgrade(dir.path());
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    // The queue tables, the mailbox_device columns, the push_delivery and storage_meta rebuilds
    // and the queue_local seed all rolled back.
    let interrupted = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!(interrupted, before);
    assert_eq!((interrupted.user_version, interrupted.schema_version), (4, 4));
    assert!(!interrupted.tables.iter().any(|t| t.starts_with("queue_")));
    Fixture::v4_reader_check(dir.path(), p.clone()).unwrap();
    // The next open upgrades again and succeeds.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.v4_rows, before.v4_rows);
    assert_eq!(after.push_delivery_kind, vec![1, 1]);
    assert_queue_seed(&after);
}

#[tokio::test]
async fn v5_db_rejected_by_v4_reader() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let error = Fixture::v4_reader_check(dir.path(), p.clone()).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageCorrupt);
    // The replica is a real v4 reader: it accepts a genuine v4 database.
    let v4 = tempfile::tempdir().unwrap();
    v4_database(v4.path(), p.clone()).await;
    Fixture::v4_reader_check(v4.path(), p).unwrap();
}

// ---- schema v5 -> v8 (relay memory and service settings) ------------------------------------------------------

/// A real M8-shaped database: the v4 content plus a `queue_own`, a `queue_peer` and a
/// `queue_delivery` row, rewritten to the exact v5 shape by the narrow fixture.
async fn v5_database(root: &Path, p: Arc<dyn KeyProtector>) {
    v4_database(root, p.clone()).await;
    Fixture::open(root, p.clone()).await.unwrap().close().await;
    Fixture::downgrade_to_v5(root, p.clone()).unwrap();
    Fixture::seed_v5_rows(root, p).unwrap();
}

#[tokio::test]
async fn v5_upgrades_to_v10_keeping_rows() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v5_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((before.user_version, before.schema_version), (5, 5));
    assert!(!before.tables.iter().any(|t| t == "device_relay"));
    let rows = |name: &str| before.v5_rows.iter().find(|(t, _)| t == name).unwrap().1.len();
    assert!(QUEUE_TABLES.iter().all(|table| rows(table) > 0));

    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert!(after.tables.iter().any(|t| t == "device_relay"));
    // Every v5 row is byte-identical; storage_meta is compared without its schema_version.
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.v4_rows, before.v4_rows);
    assert_eq!(after.v5_rows, before.v5_rows);
    assert_eq!(after.message_rows, before.message_rows);
    assert_eq!(after.outbox, before.outbox);
    assert_eq!(after.push_local, before.push_local);
    assert_eq!(after.push_delivery_kind, before.push_delivery_kind);
    assert_eq!(after.mailbox_device_v5, before.mailbox_device_v5);
    // A second open is a no-op on a v10 database.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), after);
}

#[tokio::test]
async fn upgraded_v5_schema_matches_a_fresh_v10_schema() {
    let upgraded = tempfile::tempdir().unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v5_database(upgraded.path(), p.clone()).await;
    Fixture::open(upgraded.path(), p.clone()).await.unwrap().close().await;
    Fixture::open(fresh.path(), p.clone()).await.unwrap().close().await;
    let a = Fixture::probe_database(upgraded.path(), p.clone()).unwrap();
    let b = Fixture::probe_database(fresh.path(), p).unwrap();
    for name in ["device_relay", "service_local", "storage_meta"] {
        assert!(a.schema.iter().any(|(n, _)| n == name), "{name}");
    }
    assert_eq!(a.schema, b.schema);
}

#[tokio::test]
async fn upgrade_fault_leaves_v5_intact() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v5_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    Fixture::fail_next_upgrade(dir.path());
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    // The relay table and the storage_meta rebuild rolled back.
    let interrupted = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!(interrupted, before);
    assert_eq!((interrupted.user_version, interrupted.schema_version), (5, 5));
    assert!(!interrupted.tables.iter().any(|t| t == "device_relay"));
    Fixture::v5_reader_check(dir.path(), p.clone()).unwrap();
    // The next open upgrades again and succeeds.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.v5_rows, before.v5_rows);
}

#[tokio::test]
async fn v10_db_rejected_by_v5_reader() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let error = Fixture::v5_reader_check(dir.path(), p.clone()).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageCorrupt);
    // The replica is a real v5 reader: it accepts a genuine v5 database.
    let v5 = tempfile::tempdir().unwrap();
    v5_database(v5.path(), p.clone()).await;
    Fixture::v5_reader_check(v5.path(), p).unwrap();
}

// ---- schema v8 -> v9 (M9 group conversations) ---------------------------------------------

/// A v8 database with rows in every table that existed then.
async fn v8_database(root: &Path, p: Arc<dyn KeyProtector>) {
    v5_database(root, p.clone()).await;
    Fixture::open(root, p.clone()).await.unwrap().close().await;
    Fixture::downgrade_to_v8(root, p.clone()).unwrap();
    Fixture::seed_v8_rows(root, p).unwrap();
}
/// Every dump of rows a v8 database has.
fn assert_v8_rows_kept(before: &DbProbe, after: &DbProbe) {
    assert_eq!(after.v2_rows, before.v2_rows);
    assert_eq!(after.v4_rows, before.v4_rows);
    assert_eq!(after.v5_rows, before.v5_rows);
    assert_eq!(after.v8_rows, before.v8_rows);
    assert_eq!(after.message_rows, before.message_rows);
    assert_eq!(after.outbox, before.outbox);
    assert_eq!(after.push_local, before.push_local);
    assert_eq!(after.push_delivery_kind, before.push_delivery_kind);
    assert_eq!(after.mailbox_device_v5, before.mailbox_device_v5);
}

#[tokio::test]
async fn v8_moves_to_v10_with_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v8_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((before.user_version, before.schema_version), (8, 8));
    assert!(!before.tables.iter().any(|t| t.starts_with("group_")));
    assert!(before.kinds.0.is_empty());
    assert_eq!((before.message_count, before.outbox.len()), (4, 2));
    let all = [&before.v2_rows, &before.v4_rows, &before.v5_rows, &before.v8_rows];
    for table in [
        "conversation", "message", "outbox", "receipt_job", "processed_ct", "account_state", "mls_kv",
        "mls_conversation", "mls_delivery", "mls_peer", "mls_receipt", "mailbox_store", "mailbox_notify",
        "push_local", "push_tag", "push_peer", "push_delivery", "queue_local", "queue_own", "queue_peer",
        "queue_delivery", "device_relay", "service_local",
    ] {
        let rows = all.iter().flat_map(|rows| rows.iter()).find(|(name, _)| name == table);
        assert!(!rows.unwrap().1.is_empty(), "{table}");
    }

    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    let listed = f.messages().await.unwrap().list_conversations(None, 50).await.unwrap().items;
    assert!(listed.len() == 2 && listed.iter().all(|c| c.peer.is_some() && c.group.is_none()));
    f.close().await;
    let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_v8_rows_kept(&before, &after);
    assert_eq!(after.kinds, (vec![1; 2], vec![1; 4]));
    assert_eq!(after.group_budget, [(1, 16 * 1024 * 1024, 0)]);
    // A second open is a no-op on a v10 database.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), after);
}

#[tokio::test]
async fn foreign_keys_are_on_and_clean_after_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v8_database(dir.path(), p.clone()).await;
    let upgrade = Fixture::upgrade_v8(dir.path(), p).unwrap();
    assert_eq!(upgrade, UpgradeProbe { result: Ok(()), foreign_keys: true, violations: 0 });
}

#[tokio::test]
async fn a_failed_upgrade_leaves_v8() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v8_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    Fixture::fail_next_upgrade(dir.path());
    let failed = Fixture::upgrade_v8(dir.path(), p.clone()).unwrap();
    assert_eq!(
        failed,
        UpgradeProbe { result: Err(ErrorCode::StorageCorrupt), foreign_keys: true, violations: 0 }
    );
    assert_eq!(Fixture::probe_database(dir.path(), p.clone()).unwrap(), before);
    Fixture::fail_next_upgrade(dir.path());
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    assert_eq!(Fixture::probe_database(dir.path(), p.clone()).unwrap(), before);
    // The next open upgrades again and succeeds.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_v8_rows_kept(&before, &after);
}

#[tokio::test]
async fn a_broken_reference_stops_the_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v8_database(dir.path(), p.clone()).await;
    Fixture::orphan_v8_row(dir.path(), p.clone()).unwrap();
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    let upgrade = Fixture::upgrade_v8(dir.path(), p.clone()).unwrap();
    assert_eq!(
        upgrade,
        UpgradeProbe { result: Err(ErrorCode::StorageCorrupt), foreign_keys: true, violations: 1 }
    );
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), before);
}

#[tokio::test]
async fn every_older_version_reaches_v10() {
    type Downgrade = fn(&Path, Arc<dyn KeyProtector>) -> Result<(), CoreError>;
    let versions: [Downgrade; 9] = [
        Fixture::downgrade_to_v1,
        Fixture::downgrade_to_v2,
        Fixture::downgrade_to_v3,
        Fixture::downgrade_to_v4,
        Fixture::downgrade_to_v5,
        Fixture::downgrade_to_v6,
        Fixture::downgrade_to_v7,
        Fixture::downgrade_to_v8,
        Fixture::downgrade_to_v9,
    ];
    let p: Arc<dyn KeyProtector> = protector();
    for (version, downgrade) in (1..).zip(versions) {
        let dir = tempfile::tempdir().unwrap();
        populated_database(dir.path(), p.clone()).await;
        downgrade(dir.path(), p.clone()).unwrap();
        let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
        assert_eq!((before.user_version, before.schema_version), (version, version));
        Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
        let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
        assert_eq!((after.user_version, after.schema_version), (10, 10), "v{version}");
        assert_eq!(after.message_rows, before.message_rows, "v{version}");
        assert_eq!(after.kinds, (vec![1], vec![1; 3]), "v{version}");
    }
}

#[tokio::test]
async fn fresh_and_upgraded_schemas_match() {
    let upgraded = tempfile::tempdir().unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v8_database(upgraded.path(), p.clone()).await;
    Fixture::open(upgraded.path(), p.clone()).await.unwrap().close().await;
    Fixture::open(fresh.path(), p.clone()).await.unwrap().close().await;
    let a = Fixture::probe_database(upgraded.path(), p.clone()).unwrap();
    let b = Fixture::probe_database(fresh.path(), p).unwrap();
    for name in ["conversation_recency", "group_state_current", "group_invite"] {
        assert!(a.schema.iter().any(|(n, _)| n == name), "{name}");
    }
    assert_eq!(a.schema, b.schema);
}

// ---- schema v9 -> v10 (M9b history hand-over) ---------------------------------------------

/// A v9 database with rows in every table that existed then.
async fn v9_database(root: &Path, p: Arc<dyn KeyProtector>) {
    v8_database(root, p.clone()).await;
    Fixture::open(root, p.clone()).await.unwrap().close().await;
    Fixture::downgrade_to_v9(root, p.clone()).unwrap();
    Fixture::seed_v9_rows(root, p).unwrap();
}

/// The v8 to v9 upgrade is what phones and PCs ran, so its result is the true v9.
#[tokio::test]
async fn the_v9_fixture_is_what_the_v9_upgrade_made() {
    let fixture = tempfile::tempdir().unwrap();
    let real = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v9_database(fixture.path(), p.clone()).await;
    v8_database(real.path(), p.clone()).await;
    assert_eq!(Fixture::upgrade_v8(real.path(), p.clone()).unwrap().result, Ok(()));
    let a = Fixture::probe_database(fixture.path(), p.clone()).unwrap();
    let b = Fixture::probe_database(real.path(), p).unwrap();
    assert_eq!((a.user_version, a.schema_version), (9, 9));
    assert_eq!((b.user_version, b.schema_version), (9, 9));
    assert_eq!(a.schema, b.schema);
}

#[tokio::test]
async fn v9_moves_to_v10_with_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v9_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((before.user_version, before.schema_version), (9, 9));
    assert_eq!(before.v9_rows.len(), before.tables.len());
    for (table, rows) in &before.v9_rows {
        assert!(!rows.is_empty(), "{table}");
    }

    let f = Fixture::open(dir.path(), p.clone()).await.unwrap();
    let listed = f.messages().await.unwrap().list_conversations(None, 50).await.unwrap().items;
    assert_eq!((listed.len(), listed.iter().filter(|c| c.group.is_some()).count()), (3, 1));
    f.close().await;
    let after = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_eq!(after.v9_rows, before.v9_rows);
    // A second open is a no-op on a v10 database.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    assert_eq!(Fixture::probe_database(dir.path(), p).unwrap(), after);
}

#[tokio::test]
async fn an_upgraded_v10_is_a_fresh_v10() {
    let upgraded = tempfile::tempdir().unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v9_database(upgraded.path(), p.clone()).await;
    Fixture::open(upgraded.path(), p.clone()).await.unwrap().close().await;
    Fixture::open(fresh.path(), p.clone()).await.unwrap().close().await;
    let a = Fixture::probe_database(upgraded.path(), p.clone()).unwrap();
    let b = Fixture::probe_database(fresh.path(), p).unwrap();
    for name in ["history_give", "history_skip", "history_take", "history_head", "history_start", "message_sent", "message_unsent", "message_line"] {
        assert!(a.schema.iter().any(|(n, _)| n == name), "{name}");
    }
    assert_eq!(a.schema, b.schema);
}

#[tokio::test]
async fn a_failed_upgrade_leaves_v9() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v9_database(dir.path(), p.clone()).await;
    let before = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    Fixture::fail_next_upgrade(dir.path());
    let failed = Fixture::upgrade_v9(dir.path(), p.clone()).unwrap();
    assert_eq!(
        failed,
        UpgradeProbe { result: Err(ErrorCode::StorageCorrupt), foreign_keys: true, violations: 0 }
    );
    assert_eq!(Fixture::probe_database(dir.path(), p.clone()).unwrap(), before);
    Fixture::fail_next_upgrade(dir.path());
    assert!(Fixture::open(dir.path(), p.clone()).await.is_err());
    let interrupted = Fixture::probe_database(dir.path(), p.clone()).unwrap();
    assert_eq!(interrupted, before);
    assert_eq!((interrupted.user_version, interrupted.schema_version), (9, 9));
    Fixture::v9_reader_check(dir.path(), p.clone()).unwrap();
    // The next open upgrades again and succeeds.
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let after = Fixture::probe_database(dir.path(), p).unwrap();
    assert_eq!((after.user_version, after.schema_version), (10, 10));
    assert_eq!(after.v9_rows, before.v9_rows);
}

#[tokio::test]
async fn a_v9_app_refuses_v10() {
    let dir = tempfile::tempdir().unwrap();
    let p: Arc<dyn KeyProtector> = protector();
    v9_database(dir.path(), p.clone()).await;
    // The replica is a real v9 reader: it accepts a genuine v9 database.
    Fixture::v9_reader_check(dir.path(), p.clone()).unwrap();
    Fixture::open(dir.path(), p.clone()).await.unwrap().close().await;
    let error = Fixture::v9_reader_check(dir.path(), p).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageCorrupt);
}

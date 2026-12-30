//! Locked, durable transition from the protected M3 envelope to SQL authority.
use super::{
    engine, erase,
    keys::{self, DbSecrets},
};
use crate::{
    CoreError, ErrorCode,
    account::{
        StoreId,
        storage::{
            KeyProtector, StoredPlaintext, atomic, load_for_migration, ownership::Ownership,
            schema::AccountState,
        },
    },
};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;
type R<T> = Result<T, CoreError>;
/// Versions 1 through 9 upgrade in order before the store is opened.
const SCHEMA_VERSION: i64 = 10;
const DB: &str = "db.sqlite3";
const PREP: &str = "migration.prep";
pub(crate) struct OpenedStore {
    pub connection: Option<Connection>,
    pub initial: Option<StoredPlaintext>,
    pub secrets: DbSecrets,
    pub ownership: Ownership,
}
fn corrupt() -> CoreError {
    CoreError::new(ErrorCode::StorageCorrupt, "migration_state_invalid")
}
fn exists(root: &Path, name: &str) -> R<bool> {
    root.join(name).try_exists().map_err(|_| corrupt())
}
fn remove(root: &Path, name: &str) -> R<()> {
    match fs::remove_file(root.join(name)) {
        Ok(()) => atomic::sync_directory(root),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(CoreError::new(
            ErrorCode::StorageLocked,
            "legacy_cleanup_incomplete",
        )),
    }
}
// Kept after cleanup: immutable provenance, including the ONLY legacy resource
// identifier cleanup is permitted to delete. No private material is stored here.
struct Preparation {
    source: Option<[u8; 32]>,
    legacy: Option<StoreId>,
    wrapped_hash: Option<[u8; 32]>,
    account_hash: Option<[u8; 32]>,
    started: Option<[u8; 16]>,
    importing: bool,
    cleaned: bool,
}
impl Preparation {
    fn encode(&self) -> Vec<u8> {
        let mut e = minicbor::Encoder::new(Vec::new());
        e.array(8).unwrap().u8(1).unwrap();
        if let Some(h) = self.source {
            e.bytes(&h).unwrap();
        } else {
            e.null().unwrap();
        }
        if let Some(id) = self.legacy {
            e.bytes(&id.0).unwrap();
        } else {
            e.null().unwrap();
        }
        for hash in [self.wrapped_hash, self.account_hash] {
            if let Some(h) = hash {
                e.bytes(&h).unwrap();
            } else {
                e.null().unwrap();
            }
        }
        if let Some(id) = self.started {
            e.bytes(&id).unwrap();
        } else {
            e.null().unwrap();
        }
        e.bool(self.importing).unwrap().bool(self.cleaned).unwrap();
        e.into_writer()
    }
    fn decode(bytes: &[u8]) -> R<Self> {
        let mut d = minicbor::Decoder::new(bytes);
        if d.array().map_err(|_| corrupt())? != Some(8) || d.u8().map_err(|_| corrupt())? != 1 {
            return Err(corrupt());
        }
        let source = if d.datatype().map_err(|_| corrupt())? == minicbor::data::Type::Null {
            d.null().map_err(|_| corrupt())?;
            None
        } else {
            Some(
                d.bytes()
                    .map_err(|_| corrupt())?
                    .try_into()
                    .map_err(|_| corrupt())?,
            )
        };
        let legacy = if d.datatype().map_err(|_| corrupt())? == minicbor::data::Type::Null {
            d.null().map_err(|_| corrupt())?;
            None
        } else {
            Some(StoreId(
                d.bytes()
                    .map_err(|_| corrupt())?
                    .try_into()
                    .map_err(|_| corrupt())?,
            ))
        };
        fn optional<const N: usize>(d: &mut minicbor::Decoder<'_>) -> R<Option<[u8; N]>> {
            if d.datatype().map_err(|_| corrupt())? == minicbor::data::Type::Null {
                d.null().map_err(|_| corrupt())?;
                Ok(None)
            } else {
                Ok(Some(
                    d.bytes()
                        .map_err(|_| corrupt())?
                        .try_into()
                        .map_err(|_| corrupt())?,
                ))
            }
        }
        let wrapped_hash = optional(&mut d)?;
        let account_hash = optional(&mut d)?;
        let started = optional(&mut d)?;
        let importing = d.bool().map_err(|_| corrupt())?;
        let cleaned = d.bool().map_err(|_| corrupt())?;
        let p = Self {
            source,
            legacy,
            wrapped_hash,
            account_hash,
            started,
            importing,
            cleaned,
        };
        if source.is_some() != legacy.is_some()
            || source.is_some() != wrapped_hash.is_some()
            || source.is_some() != account_hash.is_some()
            || ((cleaned || importing) && started.is_none())
            || p.encode() != bytes
        {
            return Err(corrupt());
        }
        Ok(p)
    }
}
/// The OS key of the store before SQL that `migration.prep` names.
pub(super) fn named_legacy(bytes: &[u8]) -> Option<StoreId> {
    Preparation::decode(bytes).ok()?.legacy
}
fn file_hash(root: &Path, name: &str) -> R<[u8; 32]> {
    Ok(Sha256::digest(atomic::read_with_limit(&root.join(name), 4 * 1024 * 1024)?).into())
}
fn fingerprint(root: &Path) -> R<[u8; 32]> {
    let mut hash = Sha256::new();
    for name in ["store.id", "key.wrap", "account.bin"] {
        let bytes = atomic::read_with_limit(&root.join(name), 4 * 1024 * 1024)?;
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    Ok(hash.finalize().into())
}
fn mode(id: &[u8; 16], source: Option<[u8; 32]>) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    e.array(3).unwrap().u8(1).unwrap().bytes(id).unwrap();
    if let Some(h) = source {
        e.bytes(&h).unwrap();
    } else {
        e.null().unwrap();
    }
    e.into_writer()
}
fn open(root: &Path, secrets: &DbSecrets) -> R<Connection> {
    engine::open(
        &root.join(DB),
        &secrets.key,
        &secrets.salt.as_bytes()[..16]
            .try_into()
            .map_err(|_| corrupt())?,
    )
}
fn ready(conn: &Connection, id: &[u8; 16], p: &Preparation) -> R<Option<StoredPlaintext>> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let (hash, complete): (Option<Vec<u8>>, i64) = conn
        .query_row(
            "SELECT legacy_hash,migration_ready FROM storage_meta WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| corrupt())?;
    if version != SCHEMA_VERSION || complete != 1 || hash.as_deref() != p.source.as_ref().map(|h| h.as_slice()) {
        return Err(corrupt());
    }
    load(conn, id)
}
fn same(a: Option<&StoredPlaintext>, b: Option<&StoredPlaintext>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.installation == b.installation
                && bool::from(a.payload.as_slice().ct_eq(b.payload.as_slice()))
        }
        _ => false,
    }
}
pub(crate) fn open_or_migrate(root: &Path, protector: &dyn KeyProtector) -> R<OpenedStore> {
    let mut ownership = Ownership::open(root)?;
    let (connection, secrets, initial) = ownership.with_lock(|root| {
        erase::finish(root, protector)?;
        let (connection, secrets) = open_locked(root, protector)?;
        let initial = load(&connection, &secrets.db_id)?;
        // iOS returns no live connection after releasing its operation lock.
        let connection = if cfg!(target_os = "ios") {
            drop(connection);
            None
        } else {
            Some(connection)
        };
        Ok((connection, secrets, initial))
    })?;
    Ok(OpenedStore {
        connection,
        secrets,
        ownership,
        initial,
    })
}
// Also used for resume/uncertain-result revalidation under the existing owner.
pub(crate) fn reopen(root: &Path, protector: &dyn KeyProtector, id: &[u8; 16]) -> R<Connection> {
    if erase::began(root)? {
        return Err(CoreError::new(ErrorCode::StorageLocked, "account_erase_began"));
    }
    if !exists(root, PREP)? || !exists(root, DB)? || !exists(root, "storage.mode")? {
        return Err(corrupt());
    }
    let (conn, secrets) = open_locked(root, protector)?;
    if &secrets.db_id != id {
        return Err(corrupt());
    }
    Ok(conn)
}
fn open_locked(root: &Path, protector: &dyn KeyProtector) -> R<(Connection, DbSecrets)> {
    let has_mode = exists(root, "storage.mode")?;
    let mut p = if exists(root, PREP)? {
        Preparation::decode(&atomic::read_with_limit(&root.join(PREP), 256)?)?
    } else {
        // An unrecorded SQL artifact is uncertain, never permission to initialize.
        for name in [
            DB,
            "db.sqlite3-wal",
            "db.sqlite3-shm",
            "db.keys",
            "db.keys.pending",
            ".db.keys.tmp",
            ".db.keys.pending.tmp",
            "storage.mode",
            ".storage.mode.tmp",
        ] {
            if exists(root, name)? {
                return Err(corrupt());
            }
        }
        let legacy = load_for_migration(root, protector)?;
        if let Some(s) = &legacy {
            AccountState::decode(s)?;
        }
        let p = if legacy.is_some() {
            Preparation {
                source: Some(fingerprint(root)?),
                legacy: Some(StoreId(
                    atomic::read_with_limit(&root.join("store.id"), 16)?
                        .try_into()
                        .map_err(|_| corrupt())?,
                )),
                wrapped_hash: Some(file_hash(root, "key.wrap")?),
                account_hash: Some(file_hash(root, "account.bin")?),
                started: None,
                importing: false,
                cleaned: false,
            }
        } else {
            Preparation {
                source: None,
                legacy: None,
                wrapped_hash: None,
                account_hash: None,
                started: None,
                importing: false,
                cleaned: false,
            }
        };
        if exists(root, ".migration.prep.tmp")?
            && Preparation::decode(&atomic::read_with_limit(
                &root.join(".migration.prep.tmp"),
                256,
            )?)?
            .encode()
                != p.encode()
        {
            return Err(corrupt());
        }
        atomic::replace(root, PREP, &p.encode())?;
        p
    };
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::Prepared);
    if p.cleaned && !has_mode {
        return Err(corrupt());
    }
    if has_mode {
        for (name, hash) in [
            ("key.wrap", p.wrapped_hash),
            ("account.bin", p.account_hash),
        ] {
            if exists(root, name)? && (p.cleaned || hash != Some(file_hash(root, name)?)) {
                return Err(corrupt());
            }
        }
    }
    let legacy = if !has_mode {
        if let Some(h) = p.source {
            if fingerprint(root)? != h {
                return Err(corrupt());
            }
            let state = load_for_migration(root, protector)?.ok_or_else(corrupt)?;
            AccountState::decode(&state)?;
            Some(state)
        } else {
            for name in [
                "account.bin",
                "key.wrap",
                ".account.bin.tmp",
                ".key.wrap.tmp",
                ".store.id.tmp",
            ] {
                if exists(root, name)? {
                    return Err(corrupt());
                }
            }
            None
        }
    } else {
        None
    };
    // Once SQL authority exists, missing material/DB must never call a create path.
    if p.started.is_none() {
        for name in [DB, "db.sqlite3-wal", "db.sqlite3-shm"] {
            if exists(root, name)? {
                return Err(corrupt());
            }
        }
    }
    if (has_mode || p.started.is_some()) && (!exists(root, "db.keys")? || !exists(root, DB)?) {
        return Err(corrupt());
    }
    // SQLite treats a zero-length file as a new database. After commit became
    // possible, reject it before engine journal setup can write a fresh header.
    if p.importing && fs::metadata(root.join(DB)).map_err(|_| corrupt())?.len() == 0 {
        return Err(corrupt());
    }
    let secrets = keys::load_or_prepare(root, protector, p.legacy)?;
    if p.started.is_some_and(|id| id != secrets.db_id) {
        return Err(corrupt());
    }
    let expected_mode = mode(&secrets.db_id, p.source);
    if has_mode && atomic::read_with_limit(&root.join("storage.mode"), 128)? != expected_mode {
        return Err(corrupt());
    }
    if exists(root, ".storage.mode.tmp")?
        && atomic::read_with_limit(&root.join(".storage.mode.tmp"), 128)? != expected_mode
    {
        return Err(corrupt());
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::KeysPrepared);
    if p.started.is_none() {
        p.started = Some(secrets.db_id);
        atomic::replace(root, PREP, &p.encode())?;
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::DatabaseStarted);
    let mut conn = open(root, &secrets)?;
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if tables == 0 {
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(|_| corrupt())?;
        if has_mode || p.importing || version != 0 {
            return Err(corrupt());
        }
        let tx = conn.transaction().map_err(|_| corrupt())?;
        tx.execute_batch(include_str!("schema.sql"))
            .map_err(|_| corrupt())?;
        tx.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|_| corrupt())?;
        tx.execute(
            "INSERT INTO storage_meta VALUES(1,?4,?1,?2,?3,1,0)",
            params![
                secrets.db_id.as_slice(),
                binding(legacy.as_ref())?,
                p.source.as_ref().map(|h| h.as_slice()),
                SCHEMA_VERSION
            ],
        )
        .map_err(|_| corrupt())?;
        seed_push_local(&tx)?;
        if let Some(s) = &legacy {
            tx.execute(
                "INSERT INTO account_state VALUES(1,?1,?2)",
                params![s.installation.as_slice(), s.payload.as_slice()],
            )
            .map_err(|_| corrupt())?;
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        checkpoint(root, MigrationStage::BeforeImport);
        // Persist the uncertainty boundary before commit can become durable.
        // An empty DB with this flag is never safe to reimport automatically.
        p.importing = true;
        atomic::replace(root, PREP, &p.encode())?;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        checkpoint(root, MigrationStage::CommitStarted);
        tx.commit().map_err(|_| {
            CoreError::new(ErrorCode::StorageUncertain, "migration_commit_uncertain")
        })?;
    }
    // A completed SQL DB is authoritative even without mode. Never overwrite it.
    if !p.importing {
        return Err(corrupt());
    }
    upgrade_if_old(&mut conn)?;
    ready(&conn, &secrets.db_id, &p)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::AfterImport);
    drop(conn);
    let db_id = secrets.db_id;
    drop(secrets);
    let secrets = keys::load_existing(root, protector, p.legacy)?;
    if secrets.db_id != db_id {
        return Err(corrupt());
    }
    let conn = open(root, &secrets)?;
    let loaded = ready(&conn, &secrets.db_id, &p)?;
    if !has_mode && !same(legacy.as_ref(), loaded.as_ref()) {
        return Err(corrupt());
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::Reopened);
    let guard = p.legacy.map(|s| s.0).unwrap_or(secrets.db_id);
    if exists(root, "store.id")? {
        if atomic::read_with_limit(&root.join("store.id"), 16)? != guard {
            return Err(corrupt());
        }
    } else if has_mode || p.legacy.is_some() {
        return Err(corrupt());
    } else {
        atomic::replace(root, "store.id", &guard)?;
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::BeforeMode);
    if !has_mode {
        atomic::replace(root, "storage.mode", &expected_mode)?;
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::AfterMode);
    if let Some(id) = p.legacy.filter(|_| !p.cleaned) {
        // The retained guard must match the recorded original; do not derive an
        // external deletion target from a new/unverified store.id read.
        for name in [
            "account.bin",
            ".account.bin.tmp",
            ".key.wrap.tmp",
            ".store.id.tmp",
        ] {
            remove(root, name)?;
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        checkpoint(root, MigrationStage::BeforeKeyDelete);
        protector.delete(id)?;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        checkpoint(root, MigrationStage::AfterKeyDelete);
        remove(root, "key.wrap")?;
    }
    if !p.cleaned {
        p.cleaned = true;
        atomic::replace(root, PREP, &p.encode())?;
    }
    remove(root, ".storage.mode.tmp")?;
    remove(root, ".migration.prep.tmp")?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    checkpoint(root, MigrationStage::CleanupComplete);
    Ok((conn, secrets))
}

fn upgrade_failed(e: rusqlite::Error) -> CoreError {
    if let rusqlite::Error::SqliteFailure(code, _) = e
        && code.code == rusqlite::ErrorCode::DiskFull
    {
        return CoreError::new(ErrorCode::StorageFull, "schema_upgrade_storage_full");
    }
    CoreError::new(ErrorCode::StorageCorrupt, "schema_upgrade_failed")
}
fn upgrade_if_old(conn: &mut Connection) -> R<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    if version == 1 {
        upgrade_v1_to_v2(conn)?;
    }
    if version == 1 || version == 2 {
        upgrade_v2_to_v3(conn)?;
    }
    if (1..=3).contains(&version) {
        upgrade_v3_to_v4(conn)?;
    }
    if (1..=4).contains(&version) {
        upgrade_v4_to_v5(conn)?;
    }
    if (1..=5).contains(&version) {
        upgrade_v5_to_v6(conn)?;
    }
    if (1..=6).contains(&version) {
        upgrade_service_settings(conn, 6, include_str!("upgrade_v6_to_v7.sql"))?;
    }
    if (1..=7).contains(&version) {
        upgrade_service_settings(conn, 7, include_str!("upgrade_v7_to_v8.sql"))?;
    }
    if (1..=8).contains(&version) {
        upgrade_v8_to_v9(conn)?;
    }
    if (1..=9).contains(&version) {
        upgrade_v9_to_v10(conn)?;
    }
    Ok(())
}
/// The one `push_local` row every v4 and later database starts with (fresh or upgraded): push on, no
/// platform, token or handle yet, and this database's own random 16-byte tag. Seeded here and
/// not in SQL so the tag comes from the OS CSPRNG rather than SQLite's `randomblob`.
fn seed_push_local(c: &Connection) -> R<()> {
    let mut own_tag = [0u8; 16];
    getrandom::fill(&mut own_tag).map_err(|_| {
        CoreError::new(ErrorCode::NotAvailable, "secure_randomness_unavailable")
    })?;
    c.execute(
        "INSERT INTO push_local VALUES(1,1,NULL,NULL,?1,NULL,NULL)",
        [own_tag.as_slice()],
    )
    .map_err(upgrade_failed)?;
    Ok(())
}
/// One transaction: new MLS tables, `storage_meta`/`outbox` rebuilt as v2, `user_version = 2`.
/// Any failure rolls the whole transaction back, leaving an intact v1 database that the next
/// open upgrades again. A v1 app opening the result rejects it as corrupt (version != 1).
pub(crate) fn upgrade_v1_to_v2(c: &mut Connection) -> R<()> {
    let tx = c.transaction().map_err(upgrade_failed)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = tx
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 1 || schema != 1 {
        return Err(corrupt());
    }
    tx.execute_batch(include_str!("upgrade_v1_to_v2.sql"))
        .map_err(upgrade_failed)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if take_upgrade_fault(&tx) {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_fixture_fault",
        ));
    }
    tx.pragma_update(None, "user_version", 2)
        .map_err(upgrade_failed)?;
    tx.commit().map_err(|_| {
        CoreError::new(ErrorCode::StorageUncertain, "schema_upgrade_commit_uncertain")
    })
}

/// One transaction: the mailbox tables, `storage_meta` rebuilt as v3, the `mailbox_local` row,
/// `user_version = 3`. Any failure rolls back to an intact v2 database. A v2 app opening the
/// result rejects it as corrupt (version != 2).
pub(crate) fn upgrade_v2_to_v3(c: &mut Connection) -> R<()> {
    let tx = c.transaction().map_err(upgrade_failed)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = tx
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 2 || schema != 2 {
        return Err(corrupt());
    }
    tx.execute_batch(include_str!("upgrade_v2_to_v3.sql"))
        .map_err(upgrade_failed)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if take_upgrade_fault(&tx) {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_fixture_fault",
        ));
    }
    tx.pragma_update(None, "user_version", 3)
        .map_err(upgrade_failed)?;
    tx.commit().map_err(|_| {
        CoreError::new(ErrorCode::StorageUncertain, "schema_upgrade_commit_uncertain")
    })
}

/// One transaction: the push tables, `outbox.pushed` (0 on every queued row), `storage_meta`
/// rebuilt as v4, the `push_local` row, `user_version = 4`. Any failure rolls back to an intact
/// v3 database. A v3 app opening the result rejects it as corrupt (version != 3).
pub(crate) fn upgrade_v3_to_v4(c: &mut Connection) -> R<()> {
    let tx = c.transaction().map_err(upgrade_failed)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = tx
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 3 || schema != 3 {
        return Err(corrupt());
    }
    tx.execute_batch(include_str!("upgrade_v3_to_v4.sql"))
        .map_err(upgrade_failed)?;
    seed_push_local(&tx)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if take_upgrade_fault(&tx) {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_fixture_fault",
        ));
    }
    tx.pragma_update(None, "user_version", 4)
        .map_err(upgrade_failed)?;
    tx.commit().map_err(|_| {
        CoreError::new(ErrorCode::StorageUncertain, "schema_upgrade_commit_uncertain")
    })
}

/// One transaction: the queue tables and the `queue_local` row, `mailbox_device.qualified` and
/// `last_seen_ms`, `push_delivery` rebuilt with `kind` in its key (every row kind 1),
/// `storage_meta` rebuilt as v5, `user_version = 5`. Any failure rolls back to an intact v4
/// database. A v4 app opening the result rejects it as corrupt (version != 4).
pub(crate) fn upgrade_v4_to_v5(c: &mut Connection) -> R<()> {
    let tx = c.transaction().map_err(upgrade_failed)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = tx
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 4 || schema != 4 {
        return Err(corrupt());
    }
    tx.execute_batch(include_str!("upgrade_v4_to_v5.sql"))
        .map_err(upgrade_failed)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if take_upgrade_fault(&tx) {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_fixture_fault",
        ));
    }
    tx.pragma_update(None, "user_version", 5)
        .map_err(upgrade_failed)?;
    tx.commit().map_err(|_| {
        CoreError::new(ErrorCode::StorageUncertain, "schema_upgrade_commit_uncertain")
    })
}

/// One transaction: the `device_relay` table, `storage_meta` rebuilt as v6, `user_version = 6`.
/// Any failure rolls back to an intact v5 database. A v5 app opening the result rejects it as
/// corrupt (version != 5).
pub(crate) fn upgrade_v5_to_v6(c: &mut Connection) -> R<()> {
    let tx = c.transaction().map_err(upgrade_failed)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = tx
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 5 || schema != 5 {
        return Err(corrupt());
    }
    tx.execute_batch(include_str!("upgrade_v5_to_v6.sql"))
        .map_err(upgrade_failed)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if take_upgrade_fault(&tx) {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_fixture_fault",
        ));
    }
    tx.pragma_update(None, "user_version", 6)
        .map_err(upgrade_failed)?;
    tx.commit().map_err(|_| {
        CoreError::new(ErrorCode::StorageUncertain, "schema_upgrade_commit_uncertain")
    })
}

fn upgrade_service_settings(c: &mut Connection, from: i64, sql: &str) -> R<()> {
    let tx = c.transaction().map_err(upgrade_failed)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = tx
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != from || schema != from {
        return Err(corrupt());
    }
    tx.execute_batch(sql)
        .map_err(upgrade_failed)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if take_upgrade_fault(&tx) {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_fixture_fault",
        ));
    }
    tx.pragma_update(None, "user_version", from + 1)
        .map_err(upgrade_failed)?;
    tx.commit().map_err(|_| {
        CoreError::new(ErrorCode::StorageUncertain, "schema_upgrade_commit_uncertain")
    })
}

/// The group tables, `kind` on `conversation` and `message`, `storage_meta` rebuilt as v9.
/// `conversation` is rebuilt, which SQLite refuses while foreign keys are enforced, and the
/// setting cannot change inside a transaction. So they are off around it, and every reference is
/// checked before the commit. A connection that cannot turn them on again is not used.
pub(crate) fn upgrade_v8_to_v9(c: &mut Connection) -> R<()> {
    c.pragma_update(None, "foreign_keys", false)
        .map_err(upgrade_failed)?;
    let upgraded = rebuild_as_v9(c);
    let enforced = c
        .pragma_update(None, "foreign_keys", true)
        .map_err(upgrade_failed);
    upgraded.and(enforced)
}
/// One transaction. Any failure rolls back to an intact v8 database. A v8 app opening the result
/// rejects it as corrupt (version != 8).
fn rebuild_as_v9(c: &mut Connection) -> R<()> {
    let tx = c.transaction().map_err(upgrade_failed)?;
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = tx
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 8 || schema != 8 {
        return Err(corrupt());
    }
    tx.execute_batch(include_str!("upgrade_v8_to_v9.sql"))
        .map_err(upgrade_failed)?;
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    if take_upgrade_fault(&tx) {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_fixture_fault",
        ));
    }
    let broken = tx
        .prepare("PRAGMA foreign_key_check")
        .and_then(|mut s| s.exists([]))
        .map_err(upgrade_failed)?;
    if broken {
        return Err(CoreError::new(
            ErrorCode::StorageCorrupt,
            "schema_upgrade_reference_broken",
        ));
    }
    tx.pragma_update(None, "user_version", 9)
        .map_err(upgrade_failed)?;
    tx.commit().map_err(|_| {
        CoreError::new(ErrorCode::StorageUncertain, "schema_upgrade_commit_uncertain")
    })
}

/// The history tables and three indexes on `message`, `storage_meta` rebuilt as v10. No other
/// table is rebuilt, so every `message.rowid` stays. Any failure rolls back to an intact v9 database.
/// A v9 app opening the result rejects it as corrupt (version != 9).
pub(crate) fn upgrade_v9_to_v10(c: &mut Connection) -> R<()> {
    upgrade_service_settings(c, 9, include_str!("upgrade_v9_to_v10.sql"))
}

// ---- debug fixtures: raw access that deliberately bypasses the upgrade -------------------

#[cfg(all(feature = "test-hooks", debug_assertions))]
static UPGRADE_FAULTS: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());
/// Make the next upgrade of the database under `root` fail after its DDL, before commit.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn fail_next_upgrade(root: &Path) {
    let db = fs::canonicalize(root.join(DB)).unwrap_or_else(|_| root.join(DB));
    UPGRADE_FAULTS.lock().unwrap().push(db);
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
fn take_upgrade_fault(conn: &Connection) -> bool {
    let Some(path) = conn.path().and_then(|p| fs::canonicalize(p).ok()) else {
        return false;
    };
    let mut faults = UPGRADE_FAULTS.lock().unwrap();
    let before = faults.len();
    faults.retain(|f| *f != path);
    faults.len() != before
}
/// Opens an existing, fully migrated store's database WITHOUT upgrading or validating it.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn with_raw_connection<T>(
    root: &Path,
    protector: &dyn KeyProtector,
    action: impl FnOnce(&mut Connection) -> R<T>,
) -> R<T> {
    let mut ownership = Ownership::open(root)?;
    ownership.with_lock(|root| {
        let secrets = keys::load_existing(root, protector, None)?;
        let mut conn = open(root, &secrets)?;
        action(&mut conn)
    })
}
/// Test-only copy of the M4 (v1) reader's version check, to prove v1 rejects a v2 database.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn ready_v1(conn: &Connection) -> R<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = conn
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 1 || schema != 1 {
        return Err(corrupt());
    }
    Ok(())
}

/// Test-only copy of the M5 (v2) reader's version check, to prove v2 rejects a v3 database.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn ready_v2(conn: &Connection) -> R<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = conn
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 2 || schema != 2 {
        return Err(corrupt());
    }
    Ok(())
}

/// Test-only copy of the M6 (v3) reader's version check, to prove v3 rejects a v4 database.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn ready_v3(conn: &Connection) -> R<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = conn
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 3 || schema != 3 {
        return Err(corrupt());
    }
    Ok(())
}

/// Test-only copy of the M7 (v4) reader's version check, to prove v4 rejects a v5 database.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn ready_v4(conn: &Connection) -> R<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = conn
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 4 || schema != 4 {
        return Err(corrupt());
    }
    Ok(())
}

/// Test-only copy of the M8 (v5) reader's version check, to prove v5 rejects the current database.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn ready_v5(conn: &Connection) -> R<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = conn
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 5 || schema != 5 {
        return Err(corrupt());
    }
    Ok(())
}

/// Test-only copy of the M9 (v9) reader's version check, to prove v9 rejects the current database.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn ready_v9(conn: &Connection) -> R<()> {
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|_| corrupt())?;
    let schema: i64 = conn
        .query_row(
            "SELECT schema_version FROM storage_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(|_| corrupt())?;
    if version != 9 || schema != 9 {
        return Err(corrupt());
    }
    Ok(())
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, Copy)]
pub enum MigrationStage {
    Prepared,
    KeyProtected,
    KeysPrepared,
    DatabaseStarted,
    BeforeImport,
    CommitStarted,
    AfterImport,
    Reopened,
    BeforeMode,
    AfterMode,
    BeforeKeyDelete,
    AfterKeyDelete,
    CleanupComplete,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) fn checkpoint(root: &Path, stage: MigrationStage) {
    let name = format!("{stage:?}");
    if std::env::var("CHAT_M4_MIGRATION_STAGE").as_deref() != Ok(&name) {
        return;
    }
    // Only debug fixture child processes opt into this. The parent really kills
    // the recorded child; normal return/Drop/rollback are intentionally bypassed.
    let marker = root.join("migration.checkpoint");
    use std::io::Write;
    let temporary = root.join(".migration.checkpoint.tmp");
    let mut file = fs::File::create(&temporary).unwrap();
    file.write_all(name.as_bytes()).unwrap();
    file.sync_all().unwrap();
    drop(file);
    fs::rename(temporary, marker).unwrap();
    loop {
        std::thread::park();
    }
}

pub(crate) fn binding(state: Option<&StoredPlaintext>) -> R<Vec<u8>> {
    let decoded = state.map(AccountState::decode).transpose()?;
    Ok(binding_decoded(state.zip(decoded.as_ref())))
}
pub(crate) fn binding_decoded(state: Option<(&StoredPlaintext, &AccountState)>) -> Vec<u8> {
    let mut e = minicbor::Encoder::new(Vec::new());
    match state {
        None => {
            e.array(2).unwrap().u8(1).unwrap().u8(0).unwrap();
        }
        Some((stored, decoded)) => match decoded {
            AccountState::Active(a) => {
                e.array(4)
                    .unwrap()
                    .u8(1)
                    .unwrap()
                    .u8(2)
                    .unwrap()
                    .bytes(&a.keys.peer_id().0)
                    .unwrap()
                    .bytes(&stored.installation)
                    .unwrap();
            }
            _ => {
                e.array(3)
                    .unwrap()
                    .u8(1)
                    .unwrap()
                    .u8(1)
                    .unwrap()
                    .bytes(&stored.installation)
                    .unwrap();
            }
        },
    }
    e.into_writer()
}
pub(crate) fn load(conn: &Connection, id: &[u8; 16]) -> R<Option<StoredPlaintext>> {
    Ok(load_validated(conn, id)?.map(|(stored, _)| stored))
}
// Ownership is returned only for immediate reuse within the same worker operation.
// Every call reads and fully validates the actual SQL snapshot and binding.
pub(crate) fn load_validated(
    conn: &Connection,
    id: &[u8; 16],
) -> R<Option<(StoredPlaintext, AccountState)>> {
    let (binding, state) = read(conn, id)?;
    validate(&binding, state)
}
/// An account `load_cached` validated, with the stored binding and row it was validated from.
pub(crate) struct Validated {
    binding: Vec<u8>,
    stored: StoredPlaintext,
    state: AccountState,
}
/// As `load_validated`, but the account is decoded and verified only when the stored binding
/// or account row differs, byte for byte, from the ones `cache` was validated from. Both are
/// read on every call, and validation depends on them alone (no clock, no other row), so a
/// reused account is what validating again would return, whoever wrote the row last.
pub(crate) fn load_cached<'a>(
    conn: &Connection,
    id: &[u8; 16],
    cache: &'a mut Option<Box<Validated>>,
) -> R<Option<&'a AccountState>> {
    let (binding, state) = read(conn, id)?;
    let unchanged = |v: &Validated| {
        state.as_ref().is_some_and(|s| {
            v.binding == binding
                && v.stored.installation == s.installation
                && *v.stored.payload == *s.payload
        })
    };
    if !cache.as_deref().is_some_and(unchanged) {
        *cache = None;
        *cache = validate(&binding, state)?
            .map(|(stored, account)| Box::new(Validated { binding, stored, state: account }));
    }
    Ok(cache.as_deref().map(|v| &v.state))
}
/// The stored binding and account row, after checking the schema version and database id.
fn read(conn: &Connection, id: &[u8; 16]) -> R<(Vec<u8>, Option<StoredPlaintext>)> {
    let (version, db, stored_binding): (i64, Vec<u8>, Vec<u8>) = conn
        .query_row(
            "SELECT schema_version,db_id,binding FROM storage_meta WHERE singleton=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(|_| corrupt())?;
    if version != SCHEMA_VERSION || db != id {
        return Err(corrupt());
    }
    let state = conn
        .query_row(
            "SELECT installation,payload FROM account_state WHERE singleton=1",
            [],
            |r| {
                Ok((
                    r.get::<_, Vec<u8>>(0)?,
                    Zeroizing::new(r.get::<_, Vec<u8>>(1)?),
                ))
            },
        )
        .optional()
        .map_err(|_| corrupt())?
        .map(|(installation, payload)| {
            Ok(StoredPlaintext {
                installation: installation.try_into().map_err(|_| corrupt())?,
                payload,
            })
        })
        .transpose()?;
    Ok((stored_binding, state))
}
/// `state` decoded, and checked against the stored `binding`.
fn validate(
    binding: &[u8],
    state: Option<StoredPlaintext>,
) -> R<Option<(StoredPlaintext, AccountState)>> {
    let decoded = state.as_ref().map(AccountState::decode).transpose()?;
    if binding_decoded(state.as_ref().zip(decoded.as_ref())) != binding {
        return Err(corrupt());
    }
    Ok(state.zip(decoded))
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    fn fresh() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("schema.sql")).unwrap();
        c
    }
    #[test]
    fn v6_upgrade_preserves_record_relay_permission_for_each_queue_mode() {
        for mode in 0..=2 {
            let mut c = Connection::open_in_memory().unwrap();
            c.execute_batch(
                "CREATE TABLE storage_meta(singleton,schema_version,db_id,binding,legacy_hash,migration_ready,message_revision);
                 INSERT INTO storage_meta VALUES(1,6,zeroblob(16),x'01',NULL,1,0);
                 CREATE TABLE queue_local(id,mode);
                 CREATE TABLE queue_own(queue_id);
                 CREATE TABLE conversation(id,peer,lamport_max,local_prev_hash,change_revision,unread);
                 CREATE TABLE message(id,conversation,sender_install,sent_at_ms,outgoing,outcome,cancel_requested);
                 CREATE TABLE outbox(msg_id);
                 PRAGMA user_version=6;",
            )
            .unwrap();
            c.execute("INSERT INTO queue_local VALUES(1,?1)", [mode]).unwrap();
            super::upgrade_if_old(&mut c).unwrap();
            let settings: (bool, bool, bool, bool) = c
                .query_row(
                    "SELECT record_relay,connection_relay,push_send,share_read FROM service_local WHERE id=1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .unwrap();
            assert_eq!(settings, (mode != 2, true, true, true));
        }
    }

    fn ok(c: &Connection, sql: &str) -> bool {
        c.execute_batch(sql).is_ok()
    }
    /// A 32-byte blob literal of byte `n`.
    fn blob(n: u8) -> String {
        format!("x'{}'", format!("{n:02x}").repeat(32))
    }
    fn plan(c: &Connection, sql: &str) -> String {
        let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let unbound = vec![rusqlite::types::Value::Null; q.parameter_count()];
        q.query_map(rusqlite::params_from_iter(unbound), |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("; ")
    }

    #[test]
    fn push_delivery_holds_one_frame_per_kind() {
        let c = fresh();
        let row = |kind: &str| {
            format!("INSERT INTO push_delivery VALUES(zeroblob(32),zeroblob(32),{kind},zeroblob(16),x'01',0,0,0)")
        };
        assert!(ok(&c, &row("1")));
        assert!(ok(&c, &row("2")));
        assert!(!ok(&c, &row("1")));
        assert!(!ok(&c, &row("3")));
        assert!(ok(&c, &format!("INSERT INTO push_delivery(conversation,recipient_install,msg_id,wire,attempts,next_retry_at_ms,handed_off) VALUES(zeroblob(32),{},zeroblob(16),x'01',0,0,0)", blob(1))));
        let kind: i64 = c
            .query_row(&format!("SELECT kind FROM push_delivery WHERE recipient_install={}", blob(1)), [], |r| r.get(0))
            .unwrap();
        assert_eq!(kind, 1);
    }

    #[test]
    fn queue_own_has_at_most_one_active_queue_per_conversation() {
        let c = fresh();
        let queue = |id: u8, state: u8, delete_at: &str| {
            format!("INSERT INTO queue_own VALUES({},zeroblob(32),zeroblob(32),zeroblob(32),0,{state},{delete_at},0,0,NULL,0)", blob(id))
        };
        assert!(ok(&c, &queue(1, 0, "NULL")));
        assert!(!ok(&c, &queue(2, 0, "NULL")));
        assert!(ok(&c, &queue(2, 1, "5")));
        assert!(ok(&c, &queue(3, 1, "6")));
        // Active has no delete time, Retiring always has one.
        assert!(!ok(&c, &queue(4, 1, "NULL")));
        assert!(!ok(&c, "UPDATE queue_own SET delete_at_ms=1 WHERE state=0"));
        assert!(ok(&c, "UPDATE queue_own SET state=1,delete_at_ms=7 WHERE state=0"));
        assert!(ok(&c, &queue(4, 0, "NULL")));
        assert!(!ok(&c, &queue(5, 2, "NULL")));
    }

    #[test]
    fn queue_peer_is_a_queue_or_a_tombstone() {
        let c = fresh();
        let peer = |n: u8, url: &str, id: &str, secret: &str| {
            format!("INSERT INTO queue_peer VALUES(zeroblob(32),{},{url},{id},{secret},1,2,0)", blob(n))
        };
        assert!(ok(&c, &peer(1, "'https://q.example'", "zeroblob(32)", "zeroblob(32)")));
        assert!(ok(&c, &peer(2, "NULL", "NULL", "NULL")));
        assert!(!ok(&c, &peer(3, "NULL", "zeroblob(32)", "zeroblob(32)")));
        assert!(!ok(&c, &peer(4, "'https://q.example'", "NULL", "zeroblob(32)")));
        assert!(!ok(&c, &peer(5, "'https://q.example'", "zeroblob(32)", "NULL")));
        assert!(!ok(&c, &peer(6, "''", "zeroblob(32)", "zeroblob(32)")));
        assert!(!ok(&c, &peer(7, "'https://q.example'", "zeroblob(31)", "zeroblob(32)")));
    }

    #[test]
    fn queue_local_starts_auto_and_mailbox_device_unqualified() {
        let c = fresh();
        let local: (i64, i64, i64, Option<i64>, Option<i64>) = c
            .query_row("SELECT * FROM queue_local", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .unwrap();
        assert_eq!(local, (1, 0, 0, None, None));
        assert!(!ok(&c, "UPDATE queue_local SET mode=3"));
        assert!(!ok(&c, "INSERT INTO queue_local VALUES(2,0,0,NULL,NULL)"));
        c.execute_batch("INSERT INTO mailbox_device(installation,mailbox,announced_at_ms) VALUES(zeroblob(32),1,0)")
            .unwrap();
        let device: (i64, Option<i64>) = c
            .query_row("SELECT qualified,last_seen_ms FROM mailbox_device", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!(device, (0, None));
        assert!(!ok(&c, "UPDATE mailbox_device SET qualified=2"));
        assert!(!ok(&c, "UPDATE mailbox_device SET last_seen_ms=-1"));
    }

    /// The lookups Tasks 8-10 make, and the existing kind 1 `push_delivery` key lookups, use an
    /// index rather than a scan.
    #[test]
    fn queue_lookups_use_indexes() {
        let c = fresh();
        for (sql, index) in [
            ("SELECT queue_id FROM queue_own WHERE conversation=?1 AND state=0", "queue_own_"),
            ("SELECT queue_id FROM queue_own WHERE conversation=?1 AND state=1", "queue_own_conversation"),
            ("SELECT queue_id FROM queue_peer WHERE conversation=?1 AND installation=?2", "sqlite_autoindex_queue_peer_1"),
            ("SELECT frame_hash FROM queue_delivery WHERE expires_at_ms<=?1", "queue_delivery_due"),
            (
                "SELECT attempts FROM push_delivery WHERE conversation=?1 AND recipient_install=?2 AND kind=1 AND wire=?3",
                "sqlite_autoindex_push_delivery_1",
            ),
        ] {
            let plan = plan(&c, sql);
            assert!(plan.contains(index) && !plan.starts_with("SCAN"), "{sql}: {plan}");
        }
    }

    #[test]
    fn device_relay_holds_one_https_url_per_device() {
        let c = fresh();
        let row = |n: u8, relay: &str| format!("INSERT INTO device_relay VALUES({},{relay})", blob(n));
        assert!(ok(&c, &row(1, "'https://aps1-1.relay.n0.iroh.link./'")));
        assert!(ok(&c, &row(2, "'https://localhost:4443/'")));
        assert!(!ok(&c, &row(1, "'https://other.example/'")));
        assert!(ok(&c, &row(3, &format!("'https://{}'", "a".repeat(248)))));
        for refused in ["'http://relay.example/'", "'https://'", "NULL", "x'01'", &format!("'https://{}'", "a".repeat(249))] {
            assert!(!ok(&c, &row(4, refused)), "{refused}");
        }
        assert!(!ok(&c, "INSERT INTO device_relay VALUES(zeroblob(31),'https://relay.example/')"));
        assert!(!ok(&c, "UPDATE device_relay SET relay='ftp://relay.example/'"));
    }

    /// Only states 2 and 3 are an end, and each of them says when.
    #[test]
    fn a_hand_over_has_an_end_time_only_when_it_ended() {
        let c = fresh();
        let rows = |state: u8, ended: &str| {
            [
                format!("INSERT INTO history_give VALUES(zeroblob(32),zeroblob(16),{state},1,1,9,9,0,0,{ended})"),
                format!("INSERT INTO history_take VALUES(zeroblob(32),zeroblob(16),{state},1,1,NULL,9,0,0,0,{ended})"),
            ]
        };
        for (state, ends) in [(0, false), (1, false), (2, true), (3, true), (4, false)] {
            for row in rows(state, if ends { "NULL" } else { "5" }) {
                assert!(!ok(&c, &row), "{row}");
            }
            for row in rows(state, if ends { "5" } else { "NULL" }) {
                assert!(ok(&c, &row), "{row}");
            }
            assert!(ok(&c, "DELETE FROM history_give; DELETE FROM history_take"));
        }
        for row in rows(5, "NULL").into_iter().chain(rows(5, "5")).chain(rows(2, "-1")) {
            assert!(!ok(&c, &row), "{row}");
        }
    }

    #[test]
    fn a_start_line_has_one_place_for_each_giver() {
        let c = fresh();
        let row = |giver: u8, lamport: &str| {
            format!("INSERT INTO history_start VALUES(zeroblob(32),zeroblob(16),{},{lamport})", blob(giver))
        };
        assert!(ok(&c, &row(0, "NULL")));
        assert!(ok(&c, &row(1, "7")));
        assert!(!ok(&c, &row(1, "8")));
        assert!(!ok(&c, &row(2, "-1")));
    }
}

use chat_core::account::Secret32;
use chat_core::{CoreError, ErrorCode};
use std::{fs, path::Path, process::Command};

mod account {
    pub use chat_core::account::Secret32;
}

#[path = "../src/storage/engine.rs"]
mod engine;

const SENTINEL: &[u8] = b"public-sqlcipher-encryption-fixture-2026";

fn assert_no_plaintext(path: &Path) {
    for suffix in ["", "-wal", "-journal"] {
        let file = path.with_file_name(format!("engine.db{suffix}"));
        if file.exists() {
            let bytes = fs::read(file).unwrap();
            assert!(!bytes.windows(SENTINEL.len()).any(|w| w == SENTINEL));
        }
    }
}

#[test]
fn real_cipher_reopens_and_plain_sqlite_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("engine.db");
    let key = Secret32::from([0x31; 32]);
    let salt = [0x42; 16];
    let conn = engine::open(&path, &key, &salt).unwrap();
    let info = engine::info(&conn).unwrap();
    assert_eq!(info.sqlite_version, 3_051_003);
    assert!(info.cipher_version.starts_with("4.14.0"));
    assert_eq!(
        info.provider,
        if cfg!(target_vendor = "apple") {
            "commoncrypto"
        } else {
            "openssl"
        }
    );
    let header: String = conn
        .query_row("PRAGMA cipher_plaintext_header_size", [], |r| r.get(0))
        .unwrap();
    assert_eq!(header, if cfg!(target_os = "ios") { "32" } else { "0" });
    for (pragma, expected) in [
        ("synchronous", 2),
        ("foreign_keys", 1),
        ("temp_store", 2),
        ("cache_size", -2048),
    ] {
        let value: i32 = conn
            .query_row(&format!("PRAGMA {pragma}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, expected, "{pragma}");
    }
    let journal: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journal, "wal");
    conn.execute_batch(include_str!("../src/storage/schema.sql"))
        .unwrap();
    conn.execute(
        "INSERT INTO account_state VALUES (1, ?1, ?2)",
        rusqlite::params![[9u8; 32].as_slice(), SENTINEL],
    )
    .unwrap();
    assert_no_plaintext(&path);
    drop(conn);
    let conn = engine::open(&path, &key, &salt).unwrap();
    let payload: Vec<u8> = conn
        .query_row("SELECT payload FROM account_state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(payload, SENTINEL);
    drop(conn);
    assert!(engine::open(&path, &Secret32::from([0x32; 32]), &salt).is_err());
    assert!(engine::open(&path, &key, &[0x43; 16]).is_err());
    assert_no_plaintext(&path);
    let status = Command::new("python").arg("-c").arg(
        "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]);\ntry: c.execute('SELECT * FROM sqlite_master').fetchall()\nexcept sqlite3.DatabaseError: sys.exit(0)\nsys.exit(1)"
    ).arg(&path).status().unwrap();
    assert!(
        status.success(),
        "ordinary SQLite must reject the encrypted database"
    );
}

// SQLite publishes "initialized" before it runs SQLCipher's init (`SQLITE_EXTRA_INIT`, outside its
// init lock). This wraps SQLite's mutexes so the thread doing the first init stops in that window.
mod paused_init {
    use rusqlite::ffi;
    use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering::SeqCst};
    use std::{cell::Cell, ffi::c_int, sync::OnceLock, time::Duration};

    static DEFAULT: OnceLock<ffi::sqlite3_mutex_methods> = OnceLock::new();
    static MAIN: AtomicPtr<ffi::sqlite3_mutex> = AtomicPtr::new(std::ptr::null_mut());
    pub static IN_WINDOW: AtomicBool = AtomicBool::new(false);
    thread_local! {
        pub static INITIALIZER: Cell<bool> = const { Cell::new(false) };
        static INIT_MUTEX_FREED: Cell<bool> = const { Cell::new(false) };
    }

    unsafe extern "C" fn alloc(id: c_int) -> *mut ffi::sqlite3_mutex {
        let m = unsafe { DEFAULT.get().unwrap().xMutexAlloc.unwrap()(id) };
        if id == ffi::SQLITE_MUTEX_STATIC_MAIN {
            MAIN.store(m, SeqCst);
        }
        m
    }

    // The initializer's first free is sqlite3_initialize freeing its init mutex after it set
    // isInit. Its next leave of the main mutex comes right before sqlcipher_extra_init.
    unsafe extern "C" fn free(m: *mut ffi::sqlite3_mutex) {
        unsafe { DEFAULT.get().unwrap().xMutexFree.unwrap()(m) };
        INIT_MUTEX_FREED.set(true);
    }

    unsafe extern "C" fn leave(m: *mut ffi::sqlite3_mutex) {
        unsafe { DEFAULT.get().unwrap().xMutexLeave.unwrap()(m) };
        if INITIALIZER.get()
            && INIT_MUTEX_FREED.get()
            && m == MAIN.load(SeqCst)
            && !IN_WINDOW.swap(true, SeqCst)
        {
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    pub fn install() {
        unsafe {
            // The default mutex methods are only filled in by an initialize, and are only
            // readable or replaceable while SQLite is shut down.
            assert_eq!(ffi::sqlite3_initialize(), ffi::SQLITE_OK);
            assert_eq!(ffi::sqlite3_shutdown(), ffi::SQLITE_OK);
            let mut default: ffi::sqlite3_mutex_methods = std::mem::zeroed();
            assert_eq!(
                ffi::sqlite3_config(ffi::SQLITE_CONFIG_GETMUTEX, &raw mut default),
                ffi::SQLITE_OK
            );
            let wrapped = ffi::sqlite3_mutex_methods {
                xMutexAlloc: Some(alloc),
                xMutexFree: Some(free),
                xMutexLeave: Some(leave),
                ..default
            };
            DEFAULT.set(default).unwrap();
            assert_eq!(
                ffi::sqlite3_config(ffi::SQLITE_CONFIG_MUTEX, &raw const wrapped),
                ffi::SQLITE_OK
            );
        }
    }
}

#[test]
fn open_during_another_threads_first_init_succeeds() {
    const CHILD: &str = "SQL_ENGINE_PAUSED_INIT_CHILD";
    let Some(initializer) = std::env::var_os(CHILD) else {
        // The first init may come from another engine open or from any other SQLite user.
        for initializer in ["engine", "plain"] {
            let out = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "open_during_another_threads_first_init_succeeds",
                    "--nocapture",
                ])
                .env(CHILD, initializer)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{initializer}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        return;
    };
    paused_init::install();
    let dir = tempfile::tempdir().unwrap();
    let open = |name: &str| {
        engine::open(&dir.path().join(name), &Secret32::from([1; 32]), &[2; 16]).is_ok()
    };
    std::thread::scope(|s| {
        let first = s.spawn(|| {
            paused_init::INITIALIZER.set(true);
            if initializer == "engine" {
                open("first.db")
            } else {
                rusqlite::Connection::open_in_memory().is_ok()
            }
        });
        while !paused_init::IN_WINDOW.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(
                !first.is_finished(),
                "first open never reached the init window"
            );
            std::thread::yield_now();
        }
        assert!(open("second.db"), "open during the first init failed");
        assert!(first.join().unwrap(), "first open failed");
    });
}

#[test]
fn plaintext_pragma_noop_is_not_encryption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.db");
    let status = Command::new("python").arg("-c").arg(
        "import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); c.execute(\"PRAGMA key='ignored'\"); assert c.execute('PRAGMA cipher_version').fetchone() is None; c.execute('CREATE TABLE public_fixture(value)'); c.commit()"
    ).arg(&path).status().unwrap();
    assert!(status.success());
    assert!(engine::open(&path, &Secret32::from([0x31; 32]), &[0x42; 16]).is_err());
}

#[test]
fn schema_enforces_version_one_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let conn = engine::open(
        &dir.path().join("engine.db"),
        &Secret32::from([1; 32]),
        &[2; 16],
    )
    .unwrap();
    conn.execute_batch(include_str!("../src/storage/schema.sql"))
        .unwrap();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        tables,
        [
            "account_state",
            "conversation",
            "device_relay",
            "group_budget",
            "group_card",
            "group_change",
            "group_chat",
            "group_cursor",
            "group_entry",
            "group_held",
            "group_invite",
            "group_join",
            "group_name",
            "group_queued",
            "group_read",
            "group_state",
            "group_text",
            "group_unpushed",
            "history_give",
            "history_head",
            "history_skip",
            "history_start",
            "history_take",
            "mailbox_cursor",
            "mailbox_device",
            "mailbox_handoff",
            "mailbox_local",
            "mailbox_notify",
            "mailbox_pull",
            "mailbox_status_ahead",
            "mailbox_store",
            "mailbox_uptime",
            "message",
            "mls_conversation",
            "mls_delivery",
            "mls_hold",
            "mls_kv",
            "mls_peer",
            "mls_receipt",
            "outbox",
            "processed_ct",
            "push_delivery",
            "push_local",
            "push_old_tag",
            "push_own",
            "push_peer",
            "push_tag",
            "queue_delivery",
            "queue_local",
            "queue_own",
            "queue_peer",
            "receipt_job",
            "service_local",
            "sqlite_sequence",
            "storage_meta"
        ]
    );
    let unconfigured: i64 = conn
        .query_row("SELECT count(*) FROM account_state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(unconfigured, 0);
    conn.execute_batch("INSERT INTO storage_meta VALUES (1,10,zeroblob(16),x'01',NULL,0,0)")
        .unwrap();
    for update in [
        "singleton=2",
        "singleton=NULL",
        "schema_version=NULL",
        "schema_version=1",
        "schema_version=2",
        "schema_version=3",
        "schema_version=4",
        "schema_version=5",
        "schema_version=6",
        "schema_version=7",
        "schema_version=8",
        "schema_version=9",
        "db_id=NULL",
        "db_id=zeroblob(15)",
        "binding=NULL",
        "legacy_hash=zeroblob(31)",
        "migration_ready=NULL",
        "migration_ready=2",
        "message_revision=NULL",
        "message_revision=-1",
        "message_revision=9223372036854775808",
    ] {
        assert!(
            conn.execute_batch(&format!("UPDATE storage_meta SET {update}"))
                .is_err(),
            "{update}"
        );
    }
    conn.execute_batch(
        "UPDATE storage_meta SET legacy_hash=zeroblob(32), migration_ready=1, \
         message_revision=9223372036854775807",
    )
    .unwrap();
    conn.execute_batch("INSERT INTO account_state VALUES (1,zeroblob(32),x'')")
        .unwrap();
    for update in [
        "singleton=2",
        "singleton=NULL",
        "installation=NULL",
        "installation=zeroblob(31)",
        "payload=NULL",
        "payload=zeroblob(4194305)",
    ] {
        assert!(
            conn.execute_batch(&format!("UPDATE account_state SET {update}"))
                .is_err(),
            "{update}"
        );
    }
    conn.execute_batch("UPDATE account_state SET payload=zeroblob(4194304)")
        .unwrap();
}

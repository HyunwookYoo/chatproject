//! Erases the account of a device that its account took out (2026-12-31 spec 4).
//!
//! A mark is stored before the first file goes. Every way into the account runs through
//! `migration::open_or_migrate`, which finishes an erase that began before it does anything else.
use super::{keys, migration};
use crate::{
    CoreError, ErrorCode,
    account::{
        StoreId,
        storage::{KeyProtector, atomic},
    },
    push::ios_state,
};
use std::{fs, io::ErrorKind, path::Path};
type R<T> = Result<T, CoreError>;
/// Holds `HEADER` and the path of the iOS push folder, or nothing after it. That folder has an
/// empty one too, for the notification extension.
pub(crate) const MARK: &str = ios_state::ERASE_MARK;
const HEADER: &[u8] = b"chatproject-erase-1\n";
/// What names the OS keys goes last, so a run after a stop still finds them.
const FILES: [&str; 20] = [
    "db.sqlite3",
    "db.sqlite3-wal",
    "db.sqlite3-shm",
    "db.sqlite3-journal",
    "account.bin",
    ".account.bin.tmp",
    "key.wrap",
    ".key.wrap.tmp",
    "storage.mode",
    ".storage.mode.tmp",
    "migration.checkpoint",
    ".migration.checkpoint.tmp",
    ".migration.prep.tmp",
    ".store.id.tmp",
    ".db.keys.tmp",
    ".db.keys.pending.tmp",
    "db.keys",
    "db.keys.pending",
    "migration.prep",
    "store.id",
];
fn incomplete() -> CoreError {
    CoreError::new(ErrorCode::StorageLocked, "account_erase_incomplete")
}
fn foreign() -> CoreError {
    CoreError::new(ErrorCode::StorageCorrupt, "account_erase_mark_foreign")
}
/// Removes the entry itself, so a link and never what it leads to.
fn remove(root: &Path, name: &str) -> R<()> {
    step()?;
    match fs::remove_file(root.join(name)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(incomplete()),
        _ => Ok(()),
    }
}
pub(crate) fn began(root: &Path) -> R<bool> {
    Ok(push_folder(root)?.is_some())
}
/// The path in the mark. Something else of that name is no order to erase, and nothing opens over it.
fn push_folder(root: &Path) -> R<Option<String>> {
    let path = root.join(MARK);
    match fs::symlink_metadata(&path) {
        Ok(file) if file.is_file() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(incomplete()),
        Ok(_) => return Err(foreign()),
    }
    let mark = match atomic::read_with_limit(&path, 4096) {
        Err(e) if e.code != ErrorCode::StorageFull => return Err(e),
        mark => mark.map_err(|_| foreign())?,
    };
    let folder = mark.strip_prefix(HEADER).ok_or_else(foreign)?;
    String::from_utf8(folder.to_vec()).map(Some).map_err(|_| foreign())
}
/// Stores the mark. The caller holds the account lock and has closed the database.
pub(crate) fn begin(root: &Path, push_dir: Option<&Path>) -> R<()> {
    if began(root)? {
        return Ok(());
    }
    let path = match push_dir {
        Some(dir) => dir.to_str().ok_or_else(incomplete)?,
        None => "",
    };
    let begun = push_dir
        .map_or(Ok(()), ios_state::mark_erase)
        .map_err(|_| incomplete())
        .and_then(|()| step())
        .and_then(|()| atomic::replace(root, MARK, &[HEADER, path.as_bytes()].concat()));
    if begun.is_err() && !began(root)?
        && let Some(dir) = push_dir
    {
        ios_state::unmark_erase(dir);
    }
    begun
}
/// Ends an erase that began. The caller holds the account lock, and no database is open. An error
/// leaves the mark, and the next call starts over.
pub(crate) fn finish(root: &Path, protector: &dyn KeyProtector) -> R<()> {
    let Some(push_dir) = push_folder(root)? else { return Ok(()) };
    // The power may have gone before the folder had the mark for good.
    atomic::sync_directory(root)?;
    if !push_dir.is_empty() {
        step()?;
        ios_state::clear(Path::new(&push_dir)).map_err(|_| incomplete())?;
    }
    for id in os_keys(root)? {
        step()?;
        protector.delete(id)?;
    }
    for name in FILES {
        remove(root, name)?;
    }
    atomic::sync_directory(root)?;
    remove(root, MARK)?;
    atomic::sync_directory(root)
}
/// The OS keys that the account's files name. A damaged file names none, and a link
/// may lead to another account.
fn os_keys(root: &Path) -> R<Vec<StoreId>> {
    let read = |name: &str| -> R<Option<Vec<u8>>> {
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Ok(file) if file.is_file() => {}
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(incomplete()),
            _ => return Ok(None),
        }
        match atomic::read_with_limit(&path, 65_536) {
            Err(e) if e.code != ErrorCode::StorageFull => Err(e),
            read => Ok(read.ok()),
        }
    };
    let mut ids = Vec::new();
    ids.extend(read("db.keys")?.map(|b| keys::named(&b)).unwrap_or_default());
    ids.extend(read("db.keys.pending")?.map(|b| keys::named_pending(&b)).unwrap_or_default());
    ids.extend(read("migration.prep")?.and_then(|b| migration::named_legacy(&b)));
    ids.extend(read("store.id")?.and_then(|b| b.try_into().ok()).map(StoreId));
    Ok(ids)
}
/// Between two steps of an erase, where the app may stop.
fn step() -> R<()> {
    #[cfg(test)]
    if tests::STEPS.with(|left| left.replace(left.get().saturating_sub(1))) == 0 {
        return Err(incomplete());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::Secret32;
    use crate::push::ios_state::{INBOX, INBOX_TAKEN, state_file_name};
    use std::{
        cell::Cell,
        collections::BTreeSet,
        sync::{Arc, Mutex},
    };

    thread_local! {
        /// How many more steps run on this thread before the app "stops".
        pub(super) static STEPS: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    /// The keys that the OS holds.
    #[derive(Default)]
    struct Os(Mutex<BTreeSet<[u8; 16]>>);
    impl Os {
        fn held(&self) -> BTreeSet<[u8; 16]> {
            self.0.lock().unwrap().clone()
        }
    }
    impl KeyProtector for Os {
        fn protect(&self, id: StoreId, secret: &Secret32) -> R<Vec<u8>> {
            self.0.lock().unwrap().insert(id.0);
            Ok(secret.as_bytes().to_vec())
        }
        fn unprotect(&self, id: StoreId, blob: &[u8]) -> R<Secret32> {
            assert!(self.held().contains(&id.0));
            Ok(Secret32::from(<[u8; 32]>::try_from(blob).unwrap()))
        }
        fn delete(&self, id: StoreId) -> R<()> {
            self.0.lock().unwrap().remove(&id.0);
            Ok(())
        }
    }

    /// The database id, which every new store has another of.
    fn open(root: &Path, os: &Os) -> R<[u8; 16]> {
        migration::open_or_migrate(root, os).map(|opened| opened.secrets.db_id)
    }
    fn names(dir: &Path) -> BTreeSet<String> {
        let entries = fs::read_dir(dir).unwrap();
        entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
    }
    fn set<const N: usize>(names: [&str; N]) -> BTreeSet<String> {
        names.map(String::from).into()
    }
    fn write(dir: &Path, names: &[&str]) {
        fs::create_dir_all(dir).unwrap();
        for name in names {
            fs::write(dir.join(name), b"x").unwrap();
        }
    }

    #[test]
    fn a_stop_at_any_step_is_finished_by_the_next_open() {
        for stop in 0.. {
            let dir = tempfile::tempdir().unwrap();
            let (root, push) = (dir.path().join("account"), dir.path().join("push"));
            let state = state_file_name(&[3; 16]);
            write(&push, &[&state, INBOX, INBOX_TAKEN, "theirs"]);
            let os = Os::default();
            let old = open(&root, &os).unwrap();
            let old_keys = os.held();
            assert_eq!(old_keys.len(), 2);

            STEPS.set(stop);
            let begun = begin(&root, Some(&push));
            if begun.is_err() {
                STEPS.set(usize::MAX);
                assert_eq!(open(&root, &os).unwrap(), old, "it had not begun: {stop}");
                assert_eq!(names(&push), set([&state, INBOX, INBOX_TAKEN, "theirs"]), "{stop}");
                continue;
            }
            assert!(push.join(MARK).exists(), "the extension is quiet: {stop}");
            // The app starts, stops again, and starts once more.
            let first = open(&root, &os);
            STEPS.set(stop / 2);
            let second = open(&root, &os);
            STEPS.set(usize::MAX);
            if let Err(error) = &first {
                assert_eq!(error.code, ErrorCode::StorageLocked, "{stop}");
                assert!(second.is_err(), "{stop}");
            }
            let new = open(&root, &os).unwrap();
            assert_ne!(new, old, "{stop}");
            assert!(os.held().is_disjoint(&old_keys), "{stop}");
            assert_eq!(os.held().len(), 2, "{stop}");
            assert!(!root.join(MARK).exists(), "{stop}");
            assert_eq!(names(&push), set(["theirs"]), "{stop}");
            assert_eq!(open(&root, &os).unwrap(), new, "erased once: {stop}");
            if first.is_ok() {
                assert!(stop > 20, "{stop}");
                return;
            }
        }
    }

    /// What the app writes goes, whichever version wrote it. What it did not write stays, and so
    /// does the account in the next folder.
    #[test]
    fn everything_of_the_account_goes_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let (root, other) = (dir.path().join("a"), dir.path().join("b"));
        let os = Os::default();
        let kept = open(&other, &os).unwrap();
        let others_keys = os.held();
        let opened = migration::open_or_migrate(&root, &os).unwrap();
        for name in names(&root) {
            assert!(FILES.contains(&&*name) || name == ".account.lock", "{name}");
        }
        drop(opened);
        for name in FILES {
            if !root.join(name).exists() {
                write(&root, &[name]);
            }
        }
        os.protect(StoreId([7; 16]), &Secret32::from([1; 32])).unwrap();
        fs::write(root.join("store.id"), [7; 16]).unwrap();
        write(&root, &["notes.txt", "db.sqlite3.bak"]);
        write(&root.join("push"), &["db.sqlite3"]);

        begin(&root, None).unwrap();
        finish(&root, &os).unwrap();

        assert_eq!(names(&root), set([".account.lock", "notes.txt", "db.sqlite3.bak", "push"]));
        assert_eq!(names(&root.join("push")), set(["db.sqlite3"]));
        assert_eq!(os.held(), others_keys);
        assert_eq!(open(&other, &os).unwrap(), kept);
    }

    /// The person keeps the database elsewhere, or somebody wants the app to delete a file for them.
    #[test]
    fn a_link_goes_and_what_it_leads_to_stays() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as symlink;
        let dir = tempfile::tempdir().unwrap();
        let (root, other) = (dir.path().join("a"), dir.path().join("b"));
        let os = Os::default();
        let kept = open(&other, &os).unwrap();
        let others_keys = os.held();
        fs::create_dir(&root).unwrap();
        for name in ["db.sqlite3", "db.keys"] {
            if symlink(other.join(name), root.join(name)).is_err() {
                eprintln!("no right to make links here");
                return;
            }
        }
        begin(&root, None).unwrap();
        finish(&root, &os).unwrap();
        assert_eq!(names(&root), set([]));
        assert_eq!(os.held(), others_keys);
        assert_eq!(open(&other, &os).unwrap(), kept);
    }

    #[test]
    fn a_folder_with_the_name_of_a_file_is_not_deleted() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("key.wrap"), &["theirs"]);
        begin(dir.path(), None).unwrap();
        let error = open(dir.path(), &Os::default()).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageLocked);
        assert_eq!(names(dir.path()), set([".account.lock", MARK, "key.wrap"]));
        assert_eq!(names(&dir.path().join("key.wrap")), set(["theirs"]));
    }

    /// Somebody else's file. The account can be opened again once it is away.
    #[test]
    fn a_file_with_the_name_of_the_mark_is_no_order() {
        for stray in [&b""[..], b"x", b"/private/group/push", b"chatproject-erase"] {
            let dir = tempfile::tempdir().unwrap();
            let (root, empty) = (dir.path().join("a"), dir.path().join("b"));
            let os = Os::default();
            let kept = open(&root, &os).unwrap();
            let (files, keys) = (names(&root), os.held());
            for root in [&root, &empty] {
                fs::create_dir_all(root).unwrap();
                fs::write(root.join(MARK), stray).unwrap();
                for error in [
                    open(root, &os).unwrap_err(),
                    begin(root, None).unwrap_err(),
                    migration::reopen(root, &os, &kept).err().unwrap(),
                ] {
                    assert_eq!(error.code, ErrorCode::StorageCorrupt, "{stray:?}");
                }
                assert_eq!(fs::read(root.join(MARK)).unwrap(), stray);
            }
            assert_eq!(names(&empty), set([".account.lock", MARK]), "no new keys");
            assert_eq!(os.held(), keys, "{stray:?}");
            fs::remove_file(root.join(MARK)).unwrap();
            assert_eq!(names(&root), files, "{stray:?}");
            assert_eq!(open(&root, &os).unwrap(), kept, "{stray:?}");
        }
    }

    #[tokio::test]
    async fn the_writer_lets_go_of_the_folder_once_the_erase_began() {
        use crate::storage::worker::StorageHandle;
        let dir = tempfile::tempdir().unwrap();
        let os = Arc::new(Os::default());
        let (store, _) = StorageHandle::open_blocking(dir.path().into(), os.clone()).unwrap();
        store.erase(None).await.unwrap();
        assert_eq!(store.load_account().await.err().unwrap().code, ErrorCode::StorageLocked);
        // The handle is still there, and every file is closed.
        let new = open(dir.path(), &os).unwrap();
        assert_eq!(open(dir.path(), &os).unwrap(), new);
        assert!(store.load_account().await.is_err());
    }
}

use crate::{CoreError, ErrorCode};
use std::{
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
};

pub(crate) struct Ownership {
    pub(crate) root: PathBuf,
    held: Option<File>,
    short_lived: bool,
    suspended: bool,
}

fn acquire(root: &Path) -> Result<File, CoreError> {
    #[cfg(test)]
    let _no_child_spawning = child::SPAWNING.read().unwrap_or_else(|e| e.into_inner());
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(".account.lock"))
        .map_err(|_| CoreError::new(ErrorCode::StorageLocked, "Cannot open account lock"))?;
    #[cfg(target_os = "android")]
    {
        use std::os::fd::AsRawFd;
        // Rust 1.92's File::try_lock is unsupported on Android. Bionic's flock
        // locks this borrowed descriptor; retaining File retains ownership.
        // SAFETY: file owns a valid open descriptor throughout this call.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let code = if std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock {
                ErrorCode::WriterBusy
            } else {
                ErrorCode::StorageLocked
            };
            return Err(CoreError::new(
                code,
                "Cannot acquire account writer ownership",
            ));
        }
    }
    #[cfg(not(target_os = "android"))]
    file.try_lock().map_err(|e| {
        let code = match e {
            std::fs::TryLockError::WouldBlock => ErrorCode::WriterBusy,
            std::fs::TryLockError::Error(_) => ErrorCode::StorageLocked,
        };
        CoreError::new(code, "Cannot acquire account writer ownership")
    })?;
    Ok(file)
}

impl Ownership {
    pub(crate) fn open(root: &Path) -> Result<Self, CoreError> {
        fs::create_dir_all(root).map_err(|_| {
            CoreError::new(ErrorCode::StorageMissing, "Cannot create account folder")
        })?;
        let root = fs::canonicalize(root).map_err(|_| {
            CoreError::new(ErrorCode::StorageMissing, "Cannot resolve account folder")
        })?;
        let lock = acquire(&root)?;
        let short_lived = cfg!(target_os = "ios");
        Ok(Self {
            root,
            held: if short_lived { None } else { Some(lock) },
            short_lived,
            suspended: false,
        })
    }

    pub(crate) fn with_lock<T>(
        &mut self,
        action: impl FnOnce(&Path) -> Result<T, CoreError>,
    ) -> Result<T, CoreError> {
        if self.suspended {
            return Err(CoreError::new(
                ErrorCode::StorageLocked,
                "Account storage suspended",
            ));
        }
        // Transient lock is held across all reads/writes and dropped on every return path.
        let _transient = if self.short_lived {
            Some(acquire(&self.root)?)
        } else {
            None
        };
        action(&self.root)
    }

    pub(crate) fn suspend(&mut self) {
        self.suspended = true;
        if self.short_lived {
            self.held.take();
        }
    }

    pub(crate) fn resume(&mut self) -> Result<(), CoreError> {
        if !self.suspended {
            return Ok(());
        }
        if self.short_lived {
            // Persistent owners keep their original lock through suspension and
            // failed validation; only the iOS policy needs to reacquire here.
            let _lock = acquire(&self.root)?;
        }
        self.suspended = false;
        Ok(())
    }
}

/// Unit tests spawn children only while holding `spawning()`.
///
/// A spawned child holds copies of this process's descriptors until its exec
/// closes them. On Linux such a copy keeps the flock of a lock this process
/// already released, so a concurrent test that reacquires its account lock
/// sees WriterBusy. `spawn()` returning does not end that window (the parent
/// resumes before exec has closed the copies), so the guard is held until the
/// child has run its own code, and `acquire` waits for it.
#[cfg(test)]
pub(crate) mod child {
    use std::io::Read;
    use std::process::{Command, Output, Stdio};
    use std::sync::{RwLock, RwLockWriteGuard};

    pub(super) static SPAWNING: RwLock<()> = RwLock::new(());

    /// Hold until every child spawned under it has started or been waited for.
    pub(crate) fn spawning() -> RwLockWriteGuard<'static, ()> {
        SPAWNING.write().unwrap_or_else(|e| e.into_inner())
    }

    /// `Command::output`, holding `spawning()` only until the child writes to stdout or exits.
    /// A child that writes has run its own code, so exec has closed the copies. Children are
    /// test binaries, which print before their test runs; a test may then run for seconds.
    pub(crate) fn output(command: &mut Command) -> Output {
        let spawning = spawning();
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let stderr = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).unwrap();
            bytes
        });
        let mut stdout = child.stdout.take().unwrap();
        let mut bytes = vec![0];
        let first = stdout.read(&mut bytes).unwrap();
        drop(spawning);
        bytes.truncate(first);
        stdout.read_to_end(&mut bytes).unwrap();
        Output {
            status: child.wait().unwrap(),
            stdout: bytes,
            stderr: stderr.join().unwrap(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        Store,
        test_support::{protector, state},
    };
    use super::*;

    #[test]
    #[cfg(unix)]
    fn reacquire_never_meets_a_child_holding_the_released_lock() {
        // One test spawns while another releases and retakes its lock.
        let dir = tempfile::tempdir().unwrap();
        std::thread::scope(|scope| {
            let spawner = scope.spawn(|| {
                for _ in 0..200 {
                    assert!(
                        child::output(&mut std::process::Command::new("true"))
                            .status
                            .success()
                    );
                }
            });
            while !spawner.is_finished() {
                drop(acquire(dir.path()).unwrap());
            }
        });
    }

    const WAIT_DIR: &str = "CHAT_CHILD_WAIT_DIR";

    /// A child test runs as long as it likes (the DHT one about 9 s) while other tests open
    /// accounts, so the spawn guard must not outlast the child's start.
    #[test]
    fn an_account_opens_while_a_spawned_child_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_owned();
        let spawner = std::thread::spawn(move || {
            child::output(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "account::storage::ownership::tests::child_waits_for_an_open",
                        "--nocapture",
                    ])
                    .env(WAIT_DIR, path),
            )
        });
        while !dir.path().join("started").exists() {
            assert!(!spawner.is_finished(), "the child ended before it started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        drop(Ownership::open(&dir.path().join("account")).unwrap());
        fs::write(dir.path().join("opened"), b"").unwrap();
        let output = spawner.join().unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Run by `an_account_opens_while_a_spawned_child_runs`; nothing on its own.
    #[test]
    fn child_waits_for_an_open() {
        let Some(dir) = std::env::var_os(WAIT_DIR).map(PathBuf::from) else {
            return;
        };
        fs::write(dir.join("started"), b"").unwrap();
        // Only bounds a parent that never opens; an open takes milliseconds.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !dir.join("opened").exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the parent did not open an account while this child ran"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn ios_policy_simulation_releases_between_operations_and_during_suspend() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path(), protector()).unwrap();
        // Exercise the iOS policy on the host's real File::try_lock, not native iOS evidence.
        store.ownership.short_lived = true;
        store.ownership.held.take();
        store.commit(&state(b"old")).unwrap();
        let other = acquire(dir.path()).unwrap();
        assert_eq!(store.load().err().unwrap().code, ErrorCode::WriterBusy);
        assert_eq!(
            store.commit(&state(b"blocked")).unwrap_err().code,
            ErrorCode::WriterBusy
        );
        store.suspend().unwrap();
        assert_eq!(store.load().err().unwrap().code, ErrorCode::StorageLocked);
        assert_eq!(store.resume().unwrap_err().code, ErrorCode::WriterBusy);
        drop(other);
        let lock_while_suspended = acquire(dir.path()).unwrap();
        assert_eq!(store.resume().unwrap_err().code, ErrorCode::WriterBusy);
        drop(lock_while_suspended);
        store.resume().unwrap();
        let lock_after_resume = acquire(dir.path()).unwrap();
        drop(lock_after_resume);
        assert_eq!(&*store.load().unwrap().unwrap().payload, b"old");
        let lock_after_read = acquire(dir.path()).unwrap();
        drop(lock_after_read);
        fs::write(dir.path().join("account.bin"), b"corrupt").unwrap();
        store.suspend().unwrap();
        assert_eq!(store.resume().unwrap_err().code, ErrorCode::StorageCorrupt);
        assert_eq!(store.load().err().unwrap().code, ErrorCode::StorageLocked);
        let lock_after_failed_validation = acquire(dir.path()).unwrap();
        drop(lock_after_failed_validation);
    }
}

//! One bounded, typed writer. SQL and OS protection run only on blocking threads.
use super::{erase, migration::{self, binding, load}};
use crate::message::push_store::IosStateSource;
use crate::message::store::{self as messages, Identity, MessageDbOp, MessageDbReply};
use crate::push::ios_state;
use crate::{
    CoreError, ErrorCode,
    account::storage::{KeyProtector, StoredPlaintext, ownership::Ownership, schema::AccountState},
};
use rusqlite::{Connection, params};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
type R<T> = Result<T, CoreError>;
#[cfg(all(feature = "test-hooks", debug_assertions))]
fn corrupt() -> CoreError {
    CoreError::new(ErrorCode::StorageCorrupt, "db_binding_invalid")
}
fn locked() -> CoreError {
    CoreError::new(ErrorCode::StorageLocked, "storage_suspended_or_stale")
}
fn uncertain() -> CoreError {
    CoreError::new(ErrorCode::StorageUncertain, "storage_commit_uncertain")
}
struct Fence {
    // Exact last accepted M3 network lifecycle ticket. Never minted here.
    ticket: u64,
    blocked: bool,
    stale_ticket: bool,
    // Local request cancellation has no network authority and cannot wrap.
    cancellation: CancellationToken,
}
#[derive(Default)]
pub(crate) struct Counts {
    pub live: std::sync::atomic::AtomicUsize,
    pub opens: std::sync::atomic::AtomicUsize,
    /// How many times the account was read for the account actor (`load_account`).
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub loads: std::sync::atomic::AtomicUsize,
    /// Per kind of message operation: how many ran on the writer thread, the nanoseconds they
    /// took there, and the part of those spent reading and validating the account.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub messages: Mutex<std::collections::BTreeMap<&'static str, [u64; 3]>>,
    /// How often the notification extension's files were brought up to date after an operation.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub push_files: std::sync::atomic::AtomicUsize,
}
impl Counts {
    fn opened(&self) {
        self.live.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    fn closed(&self) {
        self.live.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
enum State {
    Closed,
    Open(Connection),
    Uncertain,
}
struct Worker {
    ownership: Ownership,
    protector: Arc<dyn KeyProtector>,
    id: [u8; 16],
    state: State,
    /// The account message operations last validated, kept while its stored bytes stay the
    /// same (`migration::load_cached`). Dropped when the storage closes, is suspended, or is
    /// locked; kept across the connection iOS closes after every operation.
    validated: Option<Box<migration::Validated>>,
    pending_message: Option<messages::PendingMessage>,
    counts: Arc<Counts>,
    /// `<snapshot_dir>/push` while the device receives APNs pushes (`push_configure`): the
    /// notification extension's state files are kept there (`push::ios_state`).
    push_dir: Option<Arc<Path>>,
    /// What still has to go into those files.
    push_late: ios_state::Changes,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    hook: Option<(usize, CommitAction)>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    /// The next faultable message operation's fault; with a key, only an operation on that
    /// message takes it.
    message_fault: Option<(CommitFault, Option<crate::message::types::MessageKey>)>,
    /// A fault for the received ciphertext opened after this many others.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    open_fault: Option<(usize, CommitFault)>,
    #[cfg(all(feature="test-hooks",debug_assertions))]
    message_reply_pause: Option<(oneshot::Sender<()>,std::sync::mpsc::Receiver<()>)>,
    #[cfg(all(feature="test-hooks",debug_assertions))]
    message_clock: Option<(Arc<crate::account::clock::FakeClock>,u64)>,
}
impl Worker {
    fn due_hint(&mut self, now: u64) -> R<bool> {
        // A hint never settles uncertainty; only the next validated operation can.
        let pending = self.pending_message.is_some();
        self.operation(|c| messages::due_hint(c, now).map(|due| due || pending))
    }
    fn push_dir(&mut self, dir: Option<PathBuf>) -> R<()> {
        self.push_dir = dir.map(Arc::from);
        let Some(dir) = self.push_dir.clone() else {
            return Ok(());
        };
        let db_id = self.id;
        self.operation(|c| {
            // Without an active account there are no tags, and nothing to bring up to date.
            if let Some((_, AccountState::Active(local))) = migration::load_validated(c, &db_id)? {
                ios_state::sync_all(&IosStateSource { c, local: &local }, &dir);
            }
            Ok(())
        })
    }
    /// Writes the files that `message` left for later.
    fn write_push_late(&mut self) {
        let changes = std::mem::take(&mut self.push_late);
        let (Some(dir), id) = (self.push_dir.clone(), self.id) else {
            return;
        };
        if changes == ios_state::Changes::default() {
            return;
        }
        let _ = self.operation(|c| {
            if let Some((_, AccountState::Active(local))) = migration::load_validated(c, &id)? {
                ios_state::refresh(&IosStateSource { c, local: &local }, &dir, &changes);
            }
            Ok(())
        });
    }
    fn message(&mut self, identity: Identity, op: MessageDbOp) -> R<MessageDbReply> {
        let key = op.pending(identity)?;
        let db_id = self.id;
        let pending = self.pending_message.clone();
        let mut reconciled = false;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let fault = match self.message_fault {
            Some((_, only))
                if op.faultable(identity)? && (only.is_none() || op.key(identity)? == only) =>
            {
                self.message_fault.take().map(|(fault, _)| fault)
            }
            _ => None,
        };
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let fault = fault.or_else(|| match self.open_fault.as_mut() {
            Some((0, _)) if op.opens_app() => self.open_fault.take().map(|(_, f)| f),
            Some((skip, _)) if op.opens_app() => {
                *skip -= 1;
                None
            }
            _ => None,
        });
        // A received MLS ciphertext learns its message only once opened; it moves the clock too.
        #[cfg(all(feature="test-hooks",debug_assertions))]
        let clock=if key.is_some() || op.opens_app() {self.message_clock.take()} else {None};
        let push_dir = self.push_dir.clone();
        let (mut late, more) = (std::mem::take(&mut self.push_late), op.has_more());
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let counts = self.counts.clone();
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let (kind, started, mut validate_ns) = (op.kind(), std::time::Instant::now(), 0);
        let mut validated = self.validated.take();
        let result = self.operation(|c| {
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            let validating = std::time::Instant::now();
            let state = migration::load_cached(c, &db_id, &mut validated)?.ok_or_else(|| {
                CoreError::new(ErrorCode::AccountRestricted, "active_account_required")
            })?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            {
                validate_ns = validating.elapsed().as_nanos() as u64;
            }
            let AccountState::Active(local) = state else {
                return Err(CoreError::new(
                    ErrorCode::AccountRestricted,
                    "active_account_required",
                ));
            };
            if local.keys.peer_id() != identity.peer
                || local.device.installation_id() != identity.installation
            {
                return Err(CoreError::new(
                    ErrorCode::AccountRestricted,
                    "message_identity_mismatch",
                ));
            }
            let (result, changes) = ios_state::recording(|| {
                if let Some(key) = pending.clone() {
                    messages::reconcile(c, key)?;
                }
                reconciled = true;
                messages::authorize(c,local,&op)?;
                messages::execute(
                    c,
                    identity,
                    local,
                    op,
                    #[cfg(all(feature = "test-hooks", debug_assertions))]
                    fault,
                )
            });
            // What committed is read back; an uncertain connection is not read.
            if let Some(dir) = &push_dir {
                late.add(changes);
                if !more && !result.as_ref().is_err_and(|e| e.code == ErrorCode::StorageUncertain) {
                    let changes = std::mem::take(&mut late);
                    ios_state::refresh(&IosStateSource { c, local }, dir, &changes);
                    #[cfg(all(feature = "test-hooks", debug_assertions))]
                    if changes != ios_state::Changes::default() {
                        counts.push_files.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
            result
        });
        self.validated = validated;
        self.push_late = late;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if let Ok(mut kinds) = self.counts.messages.lock() {
            let entry = kinds.entry(kind).or_default();
            entry[0] += 1;
            entry[1] += started.elapsed().as_nanos() as u64;
            entry[2] += validate_ns;
        }
        #[cfg(all(feature="test-hooks",debug_assertions))]
        if key.is_some() && let Some((entered,release))=self.message_reply_pause.take() {let _=entered.send(());let _=release.recv();}
        #[cfg(all(feature="test-hooks",debug_assertions))]
        if result.is_ok() && let Some((clock,seconds))=clock {clock.set_unix_seconds(seconds);}
        if result
            .as_ref()
            .is_err_and(|e| e.code == ErrorCode::StorageUncertain)
        {
            self.pending_message = if reconciled { key } else { pending.or(key) };
            self.close(true);
        } else if result.is_ok() {
            self.pending_message = None;
        }
        result
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    fn next_commit_action(&mut self) -> Option<CommitAction> {
        match self.hook.as_mut() {
            Some((remaining, _)) if *remaining > 1 => {
                *remaining -= 1;
                None
            }
            Some(_) => self.hook.take().map(|(_, action)| action),
            None => None,
        }
    }
    fn discard_pending(&mut self) -> R<()> {
        let id = self.id;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let action = self.next_commit_action();
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let fault = match &action {
            Some(CommitAction::Fault(fault)) => Some(*fault),
            _ => None,
        };
        let result = self.operation(|conn| {
            if let Some(stored) = load(conn, &id)?
                && matches!(AccountState::decode(&stored)?, AccountState::Active(_)) {
                return Err(CoreError::new(
                    ErrorCode::AccountExists,
                    "active_binding_immutable",
                ));
            }
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(CommitFault::WriteDenied) {
                conn.pragma_update(None, "query_only", true)
                    .map_err(|_| uncertain())?;
            }
            let tx = conn.transaction().map_err(|_| uncertain())?;
            tx.execute("DELETE FROM account_state WHERE singleton=1", [])
                .map_err(|_| uncertain())?;
            tx.execute(
                "UPDATE storage_meta SET binding=?1 WHERE singleton=1",
                params![binding(None)?],
            )
            .map_err(|_| uncertain())?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(CommitFault::BeforeCommit) {
                return Err(uncertain());
            }
            tx.commit().map_err(|_| uncertain())?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(CommitFault::AfterCommit) {
                return Err(uncertain());
            }
            Ok(())
        });
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if result.is_ok()
            && let Some(CommitAction::Clock(clock, seconds)) = action
        {
            clock.set_unix_seconds(seconds);
        }
        if result
            .as_ref()
            .is_err_and(|e| e.code == ErrorCode::StorageUncertain)
        {
            self.close(true);
        }
        result
    }
    /// Closes the database and stores the mark of an erase; the next open of the folder does the rest.
    /// `push_dir`: the iOS folder, which this run may not have got before (`push_configure`).
    fn erase(&mut self, push_dir: Option<PathBuf>) -> R<()> {
        self.close(false);
        let push_dir = push_dir.map(Arc::from).or_else(|| self.push_dir.clone());
        self.ownership
            .with_lock(|root| erase::begin(root, push_dir.as_deref()))
    }
    fn close(&mut self, uncertain: bool) {
        self.validated = None;
        let previous = std::mem::replace(
            &mut self.state,
            if uncertain {
                State::Uncertain
            } else {
                State::Closed
            },
        );
        if let State::Open(c) = previous {
            drop(c);
            self.counts.closed();
        }
    }
    fn operation<T>(&mut self, action: impl FnOnce(&mut Connection) -> R<T>) -> R<T> {
        let Self {
            ownership,
            protector,
            id,
            state,
            counts,
            ..
        } = self;
        ownership.with_lock(|root| {
            if !matches!(state, State::Open(_)) {
                // Re-key, read binding and requery account after every uncertain result.
                let conn = migration::reopen(root, &**protector, id)?;
                counts.opened();
                *state = State::Open(conn);
            }
            let State::Open(conn) = state else {
                unreachable!()
            };
            let result = action(conn);
            // iOS never retains a connection after releasing its operation lock.
            if cfg!(target_os = "ios") {
                let old = std::mem::replace(state, State::Closed);
                drop(old);
                counts.closed();
            }
            result
        })
    }
    fn commit(&mut self, state: StoredPlaintext) -> R<()> {
        if state.payload.len() > 4 * 1024 * 1024 {
            return Err(CoreError::new(
                ErrorCode::StorageFull,
                "account_snapshot_too_large",
            ));
        }
        let decoded = AccountState::decode(&state)?;
        let new_binding = migration::binding_decoded(Some((&state, &decoded)));
        let local = match &decoded {
            AccountState::Active(local) => Some(&**local),
            _ => None,
        };
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let action = self.next_commit_action();
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let fault = match &action {
            Some(CommitAction::Fault(fault)) => Some(*fault),
            _ => None,
        };
        let id = self.id;
        let push_dir = self.push_dir.clone();
        let result = self.operation(|conn| {
            let before = migration::load_validated(conn, &id)?;
            if before.is_some() {
                // load just validated this binding against the full old snapshot.
                // Same owned connection: no await or intervening write/other writer.
                let previous: Vec<u8> = conn
                    .query_row(
                        "SELECT binding FROM storage_meta WHERE singleton=1",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(|_| CoreError::new(ErrorCode::StorageCorrupt, "db_binding_invalid"))?;
                // Active identity/installation cannot be replaced with Candidate or another account.
                if previous.get(2) == Some(&2) && previous != new_binding {
                    return Err(CoreError::new(
                        ErrorCode::AccountExists,
                        "active_binding_immutable",
                    ));
                }
            }
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(CommitFault::WriteDenied) {
                conn.pragma_update(None, "query_only", true)
                    .map_err(|_| uncertain())?;
            }
            let tx = conn.transaction().map_err(|_| uncertain())?;
            tx.execute(
                "INSERT INTO account_state VALUES(1,?1,?2) ON CONFLICT(singleton) \
                 DO UPDATE SET installation=excluded.installation,payload=excluded.payload",
                params![state.installation.as_slice(), state.payload.as_slice()],
            )
            .map_err(|_| uncertain())?;
            tx.execute(
                "UPDATE storage_meta SET binding=?1 WHERE singleton=1",
                params![new_binding],
            )
            .map_err(|_| uncertain())?;
            // The relays of devices this account no longer keeps go with the commit that drops them.
            crate::message::relay_store::prune(&tx, local).map_err(|_| uncertain())?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(CommitFault::BeforeCommit) {
                return Err(uncertain());
            }
            tx.commit().map_err(|_| uncertain())?;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            if fault == Some(CommitFault::AfterCommit) {
                return Err(uncertain());
            }
            if let (Some(dir), Some(local)) = (&push_dir, local) {
                let before = match &before {
                    Some((_, AccountState::Active(before))) => Some(&**before),
                    _ => None,
                };
                let source = IosStateSource { c: conn, local };
                ios_state::refresh(&source, dir, &source.after_account(before));
            }
            Ok(())
        });
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if result.is_ok()
            && let Some(CommitAction::Clock(clock, seconds)) = action
        {
            clock.set_unix_seconds(seconds);
        }
        if result
            .as_ref()
            .is_err_and(|e| e.code == ErrorCode::StorageUncertain)
        {
            self.close(true);
        }
        result
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.close(false);
    }
}
struct Request {
    ticket: u64,
    cancellation: CancellationToken,
    op: DbOp,
}
struct Pending<T> {
    reply: oneshot::Receiver<R<T>>,
    ticket: u64,
    cancellation: CancellationToken,
}
#[cfg_attr(not(all(feature = "test-hooks", debug_assertions)), expect(clippy::large_enum_variant, reason = "Bounded 32-slot worker queue keeps message operations inline without per-request allocation"))]
enum DbOp {
    DueHint(u64, oneshot::Sender<R<bool>>),
    Message(Identity, MessageDbOp, oneshot::Sender<R<MessageDbReply>>),
    PushDir(Option<PathBuf>, oneshot::Sender<R<()>>),
    Load(oneshot::Sender<R<Option<StoredPlaintext>>>),
    Commit(StoredPlaintext, oneshot::Sender<R<()>>),
    DiscardPending(oneshot::Sender<R<()>>),
    Erase(Option<PathBuf>, oneshot::Sender<R<()>>),
    Suspend(oneshot::Sender<R<()>>),
    Resume(oneshot::Sender<R<()>>),
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    Test(TestOp),
}
// Private persistence capability shared by the account actor and its lifecycle gate.
#[allow(dead_code)]
#[derive(Clone)]
pub(crate) struct StorageHandle {
    // Declared first so it drops before `writer` waits: the closed queue is
    // what ends the writer thread.
    sender: mpsc::Sender<Request>,
    fence: Arc<Mutex<Fence>>,
    pub(crate) counts: Arc<Counts>,
    writer: Arc<WriterExit>,
}
/// The last handle waits for the writer thread to finish its current
/// operation and exit. A process exit otherwise runs SQLCipher's atexit
/// teardown under an in-flight commit, which crashes on freed key memory.
struct WriterExit(Mutex<std::sync::mpsc::Receiver<()>>);
impl Drop for WriterExit {
    fn drop(&mut self) {
        if let Ok(done) = self.0.get_mut() {
            // Disconnected means the writer exited; a timeout bounds a stuck writer.
            let _ = done.recv_timeout(std::time::Duration::from_secs(5));
        }
    }
}
#[allow(dead_code)]
impl StorageHandle {
    pub(crate) async fn due_hint(&self, now: u64) -> R<bool> {
        self.receive(self.send(|reply| DbOp::DueHint(now, reply), false)?).await
    }
    pub(crate) async fn message(&self, identity: Identity, op: MessageDbOp) -> R<MessageDbReply> {
        self.receive(self.send(|reply| DbOp::Message(identity, op, reply), false)?)
            .await
    }
    /// Where the iOS notification extension's state files go from now on (`None`: nowhere); a
    /// folder is brought up to date at once (`push::ios_state::sync_all`).
    pub(crate) async fn push_dir(&self, dir: Option<PathBuf>) -> R<()> {
        self.receive(self.send(|reply| DbOp::PushDir(dir, reply), false)?)
            .await
    }
    /// Caller must use a blocking thread/pool; initialization does SQL, OS key work and fsync.
    pub(crate) fn open_blocking(
        root: PathBuf,
        protector: Arc<dyn KeyProtector>,
    ) -> R<(Self, Option<StoredPlaintext>)> {
        let migration::OpenedStore {
            connection: conn,
            secrets,
            ownership,
            initial,
        } = migration::open_or_migrate(&root, &*protector)?;
        let id = secrets.db_id;
        let counts = Arc::new(Counts::default());
        if conn.is_some() {
            counts.opened();
        }
        let worker = Worker {
            ownership,
            protector,
            id,
            state: conn.map(State::Open).unwrap_or(State::Closed),
            validated: None,
            pending_message: None,
            counts: counts.clone(),
            push_dir: None,
            push_late: ios_state::Changes::default(),
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            hook: None,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            message_fault: None,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            open_fault: None,
            #[cfg(all(feature="test-hooks",debug_assertions))]
            message_clock: None,
            #[cfg(all(feature="test-hooks",debug_assertions))]
            message_reply_pause: None,
        };
        let (sender, receiver) = mpsc::channel(32);
        let fence = Arc::new(Mutex::new(Fence {
            ticket: 0,
            blocked: false,
            stale_ticket: false,
            cancellation: CancellationToken::new(),
        }));
        let shared = fence.clone();
        let (exited, done) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("chat-storage-writer".into())
            .spawn(move || {
                // Dropped after run returns, once the worker and its connection are gone.
                let _exited = exited;
                run(worker, receiver, shared)
            })
            .map_err(|_| CoreError::new(ErrorCode::NotAvailable, "storage_worker_unavailable"))?;
        Ok((
            Self {
                sender,
                fence,
                counts,
                writer: Arc::new(WriterExit(Mutex::new(done))),
            },
            initial,
        ))
    }
    fn send<T>(
        &self,
        op: impl FnOnce(oneshot::Sender<R<T>>) -> DbOp,
        lifecycle: bool,
    ) -> R<Pending<T>> {
        let mut guard = self.fence.lock().map_err(|_| locked())?;
        if guard.blocked && !lifecycle {
            return Err(locked());
        }
        if lifecycle {
            // Both transitions supersede prior operations and pending completions.
            // Fence, capture and enqueue under one lock; never change network authority.
            guard.cancellation.cancel();
            guard.cancellation = CancellationToken::new();
            guard.blocked = true;
        }
        let (reply, rx) = oneshot::channel();
        self.sender
            .try_send(Request {
                ticket: guard.ticket,
                cancellation: guard.cancellation.clone(),
                op: op(reply),
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => {
                    CoreError::new(ErrorCode::Busy, "storage_queue_full")
                }
                mpsc::error::TrySendError::Closed(_) => locked(),
            })?;
        Ok(Pending {
            reply: rx,
            ticket: guard.ticket,
            cancellation: guard.cancellation.clone(),
        })
    }
    async fn receive<T>(&self, pending: Pending<T>) -> R<T> {
        let result = pending.reply.await.map_err(|_| locked())?;
        let f = self.fence.lock().map_err(|_| locked())?;
        if pending.cancellation.is_cancelled() || f.ticket != pending.ticket {
            return Err(locked());
        }
        result
    }
    pub(crate) async fn load_account(&self) -> R<Option<StoredPlaintext>> {
        self.receive(self.send(DbOp::Load, false)?).await
    }
    pub(crate) async fn commit_account(&self, state: StoredPlaintext) -> R<()> {
        self.receive(self.send(|reply| DbOp::Commit(state, reply), false)?)
            .await
    }
    /// Only never-active state may be cleared. SQL identity/keys/mode remain.
    pub(crate) async fn discard_pending(&self) -> R<()> {
        self.receive(self.send(DbOp::DiscardPending, false)?).await
    }
    /// Begins the erase of the account. Once it began, the writer has let go of the folder, and
    /// this handle does nothing more.
    pub(crate) async fn erase(&self, push_dir: Option<PathBuf>) -> R<()> {
        self.receive(self.send(|reply| DbOp::Erase(push_dir, reply), false)?).await
    }
    pub(crate) fn invalidate(&self, ticket: u64) {
        if let Ok(mut f) = self.fence.lock() {
            f.cancellation.cancel();
            f.cancellation = CancellationToken::new();
            f.blocked = true;
            f.stale_ticket = ticket < f.ticket;
            if !f.stale_ticket {
                f.ticket = ticket;
            }
        }
    }
    pub(crate) async fn suspend(&self) -> R<()> {
        self.receive(self.send(DbOp::Suspend, true)?).await
    }
    pub(crate) async fn resume(&self) -> R<()> {
        self.receive(self.send(DbOp::Resume, true)?).await
    }
}
fn run(mut w: Worker, mut rx: mpsc::Receiver<Request>, fence: Arc<Mutex<Fence>>) {
    while let Some(request) = rx.blocking_recv() {
        // Locked storage keeps no validated account in memory.
        if fence.lock().is_ok_and(|f| f.blocked) {
            w.validated = None;
        }
        let valid = || {
            !request.cancellation.is_cancelled()
                && fence.lock().is_ok_and(|f| f.ticket == request.ticket)
        };
        match request.op {
            DbOp::DueHint(now, reply) => {
                let result = if valid() && fence.lock().is_ok_and(|f| !f.blocked) {
                    w.due_hint(now)
                } else { Err(locked()) };
                let _ = reply.send(if valid() { result } else { Err(locked()) });
            }
            DbOp::Message(identity, op, reply) => {
                let result = if valid() && fence.lock().is_ok_and(|f| !f.blocked) {
                    w.message(identity, op)
                } else {
                    Err(locked())
                };
                let _ = reply.send(if valid() { result } else { Err(locked()) });
            }
            DbOp::PushDir(dir, reply) => {
                let result = if valid() && fence.lock().is_ok_and(|f| !f.blocked) {
                    w.push_dir(dir)
                } else {
                    Err(locked())
                };
                let _ = reply.send(if valid() { result } else { Err(locked()) });
            }
            DbOp::Load(reply) => {
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                w.counts.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let id = w.id;
                let result = if valid() {
                    w.operation(|c| load(c, &id))
                } else {
                    Err(locked())
                };
                let _ = reply.send(if valid() { result } else { Err(locked()) });
            }
            DbOp::Commit(state, reply) => {
                let allowed = fence.lock().is_ok_and(|f| {
                    f.ticket == request.ticket && !request.cancellation.is_cancelled() && !f.blocked
                });
                let result = if allowed {
                    w.commit(state)
                } else {
                    Err(locked())
                };
                let _ = reply.send(if valid() { result } else { Err(locked()) });
            }
            DbOp::DiscardPending(reply) => {
                let allowed = fence.lock().is_ok_and(|f| {
                    f.ticket == request.ticket && !request.cancellation.is_cancelled() && !f.blocked
                });
                let result = if allowed {
                    w.discard_pending()
                } else {
                    Err(locked())
                };
                let _ = reply.send(if valid() { result } else { Err(locked()) });
            }
            DbOp::Erase(push_dir, reply) => {
                let allowed = fence.lock().is_ok_and(|f| {
                    f.ticket == request.ticket && !request.cancellation.is_cancelled() && !f.blocked
                });
                let result = if allowed { w.erase(push_dir) } else { Err(locked()) };
                if result.is_ok() {
                    // The folder is free before the answer.
                    drop(w);
                    let _ = reply.send(result);
                    return;
                }
                let _ = reply.send(result);
            }
            DbOp::Suspend(reply) => {
                w.write_push_late();
                w.close(false);
                w.ownership.suspend();
                let _ = reply.send(if valid() { Ok(()) } else { Err(locked()) });
            }
            DbOp::Resume(reply) => {
                w.close(false);
                let result = if valid() && fence.lock().is_ok_and(|f| !f.stale_ticket) {
                    w.ownership.resume().and_then(|()| w.operation(|_| Ok(())))
                } else {
                    Err(locked())
                };
                let result = match fence.lock() {
                    Ok(mut f)
                        if f.ticket == request.ticket
                            && !request.cancellation.is_cancelled()
                            && !f.stale_ticket =>
                    {
                        if result.is_ok() {
                            f.blocked = false;
                        }
                        result
                    }
                    _ => Err(locked()),
                };
                if result.is_err() {
                    w.close(false);
                    w.ownership.suspend();
                }
                let _ = reply.send(result);
            }
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            DbOp::Test(op) => match op {
                #[cfg(test)]
                TestOp::MessageCounts(reply) => {
                    let result = w.operation(|c| {
                        c.query_row(
                            "SELECT (SELECT count(*) FROM conversation), \
                             (SELECT count(*) FROM message), (SELECT count(*) FROM outbox), \
                             message_revision FROM storage_meta WHERE singleton=1",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .map_err(|_| corrupt())
                    });
                    let _ = reply.send(result);
                }
                #[cfg(test)]
                TestOp::Decodes(reply) => {
                    let decodes = crate::account::storage::schema::DECODES.with(|n| n.get());
                    let _ = reply.send(decodes);
                }
                #[cfg(test)]
                TestOp::AccountPayload(stored, reply) => {
                    let result = w.operation(|c| {
                        c.execute(
                            "UPDATE account_state SET payload=?1 WHERE singleton=1",
                            params![stored.payload.as_slice()],
                        )
                        .map(|_| ())
                        .map_err(|_| corrupt())
                    });
                    let _ = reply.send(result);
                }
                TestOp::Message(op) => {
                    let _ = w.operation(|c| {
                        messages::fixture(c, op);
                        Ok(())
                    });
                }
                TestOp::MessageReplyPause(entered,release,reply)=>{w.message_reply_pause=Some((entered,release));let _=reply.send(());}
                TestOp::MessageClock(clock,seconds,reply)=>{w.message_clock=Some((clock,seconds));let _=reply.send(());}
                TestOp::MessageFault(fault, only, reply) => {
                    w.message_fault = Some((fault, only));
                    let _ = reply.send(());
                }
                TestOp::MessageOpenFault(skip, fault, reply) => {
                    w.open_fault = Some((skip, fault));
                    let _ = reply.send(());
                }
                TestOp::Pause(entered, release) => {
                    let _ = entered.send(());
                    let _ = release.recv();
                }
                TestOp::Fault(fault, reply) => {
                    w.hook = Some((1, CommitAction::Fault(fault)));
                    let _ = reply.send(());
                }
                TestOp::CommitAction(after, action, reply) => {
                    assert!(after > 0);
                    w.hook = Some((after, action));
                    let _ = reply.send(());
                }
                TestOp::Rows(reply) => {
                    let result = w.operation(|c| {
                        c.query_row("SELECT count(*) FROM account_state", [], |r| {
                            r.get::<_, i64>(0)
                        })
                        .map(|n| n as usize)
                        .map_err(|_| corrupt())
                    });
                    let _ = reply.send(result);
                }
                TestOp::Stop(reply) => {
                    w.close(false);
                    drop(w);
                    let _ = reply.send(());
                    return;
                }
            },
        }
    }
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CommitFault {
    WriteDenied,
    BeforeCommit,
    AfterCommit,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum CommitAction {
    Fault(CommitFault),
    Clock(Arc<crate::account::clock::FakeClock>, u64),
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum TestOp {
    #[cfg(test)]
    MessageCounts(oneshot::Sender<R<(i64, i64, i64, i64)>>),
    /// Accounts decoded on the writer thread so far.
    #[cfg(test)]
    Decodes(oneshot::Sender<u64>),
    /// Writes the account row's payload directly, as another process holding the lock may.
    #[cfg(test)]
    AccountPayload(StoredPlaintext, oneshot::Sender<R<()>>),
    Message(messages::FixtureOp),
    MessageFault(CommitFault, Option<crate::message::types::MessageKey>, oneshot::Sender<()>),
    MessageOpenFault(usize, CommitFault, oneshot::Sender<()>),
    MessageReplyPause(oneshot::Sender<()>,std::sync::mpsc::Receiver<()>,oneshot::Sender<()>),
    MessageClock(Arc<crate::account::clock::FakeClock>,u64,oneshot::Sender<()>),
    Pause(oneshot::Sender<()>, std::sync::mpsc::Receiver<()>),
    Fault(CommitFault, oneshot::Sender<()>),
    CommitAction(usize, CommitAction, oneshot::Sender<()>),
    Rows(oneshot::Sender<R<usize>>),
    Stop(oneshot::Sender<()>),
}

#[cfg(all(test, feature = "test-hooks", debug_assertions))]
mod tests {
    use super::*;
    use crate::account::{PeerId, Secret32, StoreId, derive_account, derive_device};
    use crate::message::types::MessageId;

    struct Protector;
    impl KeyProtector for Protector {
        fn protect(&self, id: StoreId, secret: &Secret32) -> R<Vec<u8>> {
            let mut blob = id.0.to_vec();
            blob.extend(secret.as_bytes().iter().map(|b| b ^ 0xa7));
            Ok(blob)
        }
        fn unprotect(&self, id: StoreId, blob: &[u8]) -> R<Secret32> {
            if blob.len() != 48 || blob[..16] != id.0 {
                return Err(CoreError::new(
                    ErrorCode::StorageMissing,
                    "fixture_key_missing",
                ));
            }
            Ok(Secret32::from(std::array::from_fn(|i| blob[16 + i] ^ 0xa7)))
        }
        fn delete(&self, _: StoreId) -> R<()> {
            Ok(())
        }
    }

    struct OwnedStore {
        handle: StorageHandle,
        _root: tempfile::TempDir,
    }
    impl Drop for OwnedStore {
        fn drop(&mut self) {
            let handle = self.handle.clone();
            // Join real worker teardown before the owned root, even on assertion unwind.
            std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async move {
                        let (tx, rx) = oneshot::channel();
                        handle.test(TestOp::Stop(tx)).await;
                        rx.await.unwrap();
                    });
            })
            .join()
            .unwrap();
        }
    }
    impl OwnedStore {
        async fn open() -> Self {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().to_owned();
            let (handle, initial) = tokio::task::spawn_blocking(move || {
                StorageHandle::open_blocking(path, Arc::new(Protector))
            })
            .await
            .unwrap()
            .unwrap();
            let owned = Self {
                handle,
                _root: root,
            };
            assert!(initial.is_none());
            owned
        }
        async fn counts(&self) -> (i64, i64, i64, i64) {
            let (tx, rx) = oneshot::channel();
            self.handle.test(TestOp::MessageCounts(tx)).await;
            rx.await.unwrap().unwrap()
        }
        async fn decodes(&self) -> u64 {
            let (tx, rx) = oneshot::channel();
            self.handle.test(TestOp::Decodes(tx)).await;
            rx.await.unwrap()
        }
        async fn write_payload(&self, stored: StoredPlaintext) {
            let (tx, rx) = oneshot::channel();
            self.handle.test(TestOp::AccountPayload(stored, tx)).await;
            rx.await.unwrap().unwrap();
        }
    }

    enum SqlBinding {
        Unconfigured,
        WrongPeer,
        WrongInstallation,
    }
    async fn check_restricted_binding(binding: SqlBinding) {
        let store = OwnedStore::open().await;
        let stored = crate::account::storage::migration_fixtures::migration_states()
            .pop()
            .unwrap()
            .unwrap();
        let AccountState::Active(local) = AccountState::decode(&stored).unwrap() else {
            unreachable!()
        };
        let mut captured = Identity {
            peer: local.keys.peer_id(),
            installation: local.device.installation_id(),
        };
        match binding {
            SqlBinding::Unconfigured => {}
            SqlBinding::WrongPeer => {
                store.handle.commit_account(stored).await.unwrap();
                captured.peer = derive_account(&Secret32::from([91; 32])).unwrap().peer_id();
                assert_ne!(captured.peer, local.keys.peer_id());
            }
            SqlBinding::WrongInstallation => {
                store.handle.commit_account(stored).await.unwrap();
                captured.installation = derive_device(Secret32::from([92; 32]))
                    .unwrap()
                    .installation_id();
                assert_ne!(captured.installation, local.device.installation_id());
            }
        }
        let before = store.counts().await;
        let result = store
            .handle
            .message(
                captured,
                MessageDbOp::Enqueue(
                    PeerId([2; 32]),
                    MessageId([1; 16]),
                    "unreturned fixture body".into(),
                    1,
                ),
            )
            .await;
        let private_result = result.is_ok();
        let code = result.err().map(|e| e.code);
        let after = store.counts().await;
        assert!(
            !private_result,
            "restricted worker returned a private message result"
        );
        assert_eq!(code, Some(ErrorCode::AccountRestricted));
        assert_eq!(before, (0, 0, 0, 0));
        assert_eq!(
            after, before,
            "restricted worker changed conversation/message/outbox/revision"
        );
    }
    #[tokio::test]
    async fn rejected_prepare_settles_provenance_across_worker_and_queue_fences() {
        let store = OwnedStore::open().await;
        let stored = crate::account::storage::migration_fixtures::migration_states()
            .pop()
            .unwrap()
            .unwrap();
        let AccountState::Active(local) = AccountState::decode(&stored).unwrap() else {
            unreachable!()
        };
        let identity = Identity {
            peer: local.keys.peer_id(),
            installation: local.device.installation_id(),
        };
        let key = crate::message::types::MessageKey {
            conversation: crate::message::types::ConversationId([3; 32]),
            sender: identity.peer,
            installation: identity.installation,
            id: MessageId([4; 16]),
        };
        let (token, transition) = messages::PrepareToken::new();
        let result = store
            .handle
            .message(
                identity,
                MessageDbOp::Prepare(key, identity.installation, false, 1, 1, transition),
            )
            .await;
        assert_eq!(result.err().unwrap().code, ErrorCode::AccountRestricted);
        store.handle.commit_account(stored).await.unwrap();
        // FIFO reset sees settled rejection, even though execute never received Prepare.
        assert!(
            store
                .handle
                .message(identity, MessageDbOp::ResetUnlaunched(key, token))
                .await
                .is_ok()
        );
        let (token, transition) = messages::PrepareToken::new();
        store.handle.invalidate(1);
        let result = store
            .handle
            .message(
                identity,
                MessageDbOp::Prepare(key, identity.installation, false, 1, 1, transition),
            )
            .await;
        assert_eq!(result.err().unwrap().code, ErrorCode::StorageLocked);
        store.handle.resume().await.unwrap();
        assert!(
            store
                .handle
                .message(identity, MessageDbOp::ResetUnlaunched(key, token))
                .await
                .is_ok()
        );
        let (entered, waiting) = oneshot::channel();
        let (release, hold) = std::sync::mpsc::channel();
        store.handle.test(TestOp::Pause(entered, hold)).await;
        waiting.await.unwrap();
        let (token, transition) = messages::PrepareToken::new();
        let queued = store
            .handle
            .send(
                |reply| {
                    DbOp::Message(
                        identity,
                        MessageDbOp::Prepare(key, identity.installation, false, 1, 1, transition),
                        reply,
                    )
                },
                false,
            )
            .unwrap();
        store.handle.invalidate(2);
        release.send(()).unwrap();
        assert_eq!(
            store.handle.receive(queued).await.err().unwrap().code,
            ErrorCode::StorageLocked
        );
        store.handle.resume().await.unwrap();
        assert!(
            store
                .handle
                .message(identity, MessageDbOp::ResetUnlaunched(key, token))
                .await
                .is_ok()
        );
        assert_eq!(store.counts().await, (0, 0, 0, 0));
    }
    #[tokio::test]
    async fn idle_scheduler_does_not_request_message_authority() {
        let store = OwnedStore::open().await;
        let stored = crate::account::storage::migration_fixtures::migration_states()
            .pop()
            .unwrap()
            .unwrap();
        let AccountState::Active(local) = AccountState::decode(&stored).unwrap() else {
            unreachable!()
        };
        let repo = messages::MessageRepo::new(store.handle.clone(), &local);
        let mut scheduler = crate::message::scheduler::Scheduler::new(
            repo,
            Arc::new(crate::account::clock::FakeClock::new(1, 0)),
        );
        // No actual message operation is needed to discover an empty queue.
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), scheduler.poll_due(0))
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.counts().await, (0, 0, 0, 0));
    }

    #[tokio::test]
    async fn positive_due_hint_still_requires_actual_sql_identity() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let store = OwnedStore::open().await;
            let stored = crate::account::storage::migration_fixtures::migration_states()
                .pop()
                .unwrap()
                .unwrap();
            let AccountState::Active(mut local) = AccountState::decode(&stored).unwrap() else {
                unreachable!()
            };
            let identity = Identity {
                peer: local.keys.peer_id(),
                installation: local.device.installation_id(),
            };
            store.handle.commit_account(stored).await.unwrap();
            store
                .handle
                .message(
                    identity,
                    MessageDbOp::Enqueue(PeerId([2; 32]), MessageId([1; 16]), "fixture".into(), 0),
                )
                .await
                .unwrap();
            assert!(store.handle.due_hint(0).await.unwrap());
            local.keys = derive_account(&Secret32::from([91; 32])).unwrap();
            let repo = messages::MessageRepo::new(store.handle.clone(), &local);
            let mut scheduler = crate::message::scheduler::Scheduler::new(
                repo,
                Arc::new(crate::account::clock::FakeClock::new(1, 0)),
            );
            let before = store.counts().await;
            assert_eq!(
                scheduler.poll_due(0).await.err().unwrap().code,
                ErrorCode::AccountRestricted
            );
            assert_eq!(store.counts().await, before);
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn due_hint_preserves_uncertain_owner_until_actual_operation() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let store = OwnedStore::open().await;
            let stored = crate::account::storage::migration_fixtures::migration_states()
                .pop()
                .unwrap()
                .unwrap();
            let AccountState::Active(local) = AccountState::decode(&stored).unwrap() else {
                unreachable!()
            };
            let identity = Identity {
                peer: local.keys.peer_id(),
                installation: local.device.installation_id(),
            };
            store.handle.commit_account(stored).await.unwrap();
            let (tx, rx) = oneshot::channel();
            store
                .handle
                .test(TestOp::MessageFault(CommitFault::BeforeCommit, None, tx))
                .await;
            rx.await.unwrap();
            assert_eq!(
                store
                    .handle
                    .message(
                        identity,
                        MessageDbOp::Enqueue(
                            PeerId([2; 32]),
                            MessageId([1; 16]),
                            "fixture".into(),
                            0
                        )
                    )
                    .await
                    .err()
                    .unwrap()
                    .code,
                ErrorCode::StorageUncertain
            );
            assert!(store.handle.due_hint(0).await.unwrap());
            assert_eq!(store.counts().await, (0, 0, 0, 0));
            assert!(store.handle.due_hint(0).await.unwrap());
            let wrong = Identity {
                peer: PeerId([9; 32]),
                ..identity
            };
            assert_eq!(
                store
                    .handle
                    .message(wrong, MessageDbOp::Due(0, vec![], [None, None]))
                    .await
                    .err()
                    .unwrap()
                    .code,
                ErrorCode::AccountRestricted
            );
            assert!(store.handle.due_hint(0).await.unwrap());
            store
                .handle
                .message(identity, MessageDbOp::Due(0, vec![], [None, None]))
                .await
                .unwrap();
            assert!(!store.handle.due_hint(0).await.unwrap());
            assert_eq!(store.counts().await, (0, 0, 0, 0));
        })
        .await
        .unwrap();
    }
    /// A fault armed for one message is left by upkeep writes and other messages' operations
    /// that come first (message_auth: a push prune after a device list changed).
    #[tokio::test]
    async fn keyed_fault_is_taken_only_by_its_message() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let store = OwnedStore::open().await;
            let stored = crate::account::storage::migration_fixtures::migration_states()
                .pop()
                .unwrap()
                .unwrap();
            let AccountState::Active(local) = AccountState::decode(&stored).unwrap() else {
                unreachable!()
            };
            let identity = Identity {
                peer: local.keys.peer_id(),
                installation: local.device.installation_id(),
            };
            store.handle.commit_account(stored).await.unwrap();
            let enqueue = |id: u8| {
                MessageDbOp::Enqueue(PeerId([2; 32]), MessageId([id; 16]), "fixture".into(), 0)
            };
            let key = enqueue(2).key(identity).unwrap();
            let (tx, rx) = oneshot::channel();
            store
                .handle
                .test(TestOp::MessageFault(CommitFault::BeforeCommit, key, tx))
                .await;
            rx.await.unwrap();
            let prune = MessageDbOp::Mailbox(crate::message::mailbox_store::MailboxDbOp::Prune(0));
            assert!(prune.faultable(identity).unwrap());
            store.handle.message(identity, prune).await.unwrap();
            store.handle.message(identity, enqueue(1)).await.unwrap();
            assert_eq!(
                store.handle.message(identity, enqueue(2)).await.err().unwrap().code,
                ErrorCode::StorageUncertain
            );
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn due_hint_fences_queued_and_already_sent_results() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let store = OwnedStore::open().await;
            let (entered, wait) = oneshot::channel();
            let (release, hold) = std::sync::mpsc::channel();
            store.handle.test(TestOp::Pause(entered, hold)).await;
            wait.await.unwrap();
            let queued = store
                .handle
                .send(|reply| DbOp::DueHint(0, reply), false)
                .unwrap();
            store.handle.invalidate(1);
            release.send(()).unwrap();
            assert_eq!(
                store.handle.receive(queued).await.err().unwrap().code,
                ErrorCode::StorageLocked
            );
            assert_eq!(
                store.handle.due_hint(0).await.err().unwrap().code,
                ErrorCode::StorageLocked
            );
            store.handle.resume().await.unwrap();
            let sent = store
                .handle
                .send(|reply| DbOp::DueHint(0, reply), false)
                .unwrap();
            // This FIFO barrier completes only after the hint reply was sent.
            let (tx, rx) = oneshot::channel();
            store.handle.test(TestOp::Rows(tx)).await;
            rx.await.unwrap().unwrap();
            store.handle.invalidate(2);
            assert_eq!(
                store.handle.receive(sent).await.err().unwrap().code,
                ErrorCode::StorageLocked
            );
        })
        .await
        .unwrap();
    }

    /// The account is decoded once while its stored bytes stay the same, and a row written
    /// underneath the worker (as another process, holding the lock in turn, writes it on iOS)
    /// is seen by the very next message operation: a device revoked, then a contact removed.
    #[tokio::test]
    async fn message_operations_decode_the_account_once_per_content() {
        use crate::account::storage::migration_fixtures::mls_account;
        let store = OwnedStore::open().await;
        let account = mls_account((40, 41), (42, 43));
        let identity = Identity {
            peer: account.peer,
            installation: account.installation,
        };
        let AccountState::Active(local) = AccountState::decode(&account.state).unwrap() else {
            unreachable!()
        };
        let peer = local.contacts[0].peer;
        let device = local.remote[0].accepted.record.devices[0].installation_id;
        store.handle.commit_account(account.state).await.unwrap();
        let enqueue = MessageDbOp::Enqueue(peer, MessageId([1; 16]), "text".into(), 1_000_000);
        let Ok(MessageDbReply::Message(text)) = store.handle.message(identity, enqueue).await else {
            panic!("not enqueued")
        };
        let code = async |op| store.handle.message(identity, op).await.err().map(|e| e.code);
        let prepare = || {
            let (_, transition) = messages::PrepareToken::new();
            let at = 1_000_000;
            MessageDbOp::Prepare(text.key, device, false, at, at, transition)
        };
        let release = || MessageDbOp::ReleasePeer(peer, 1_000_000);
        let decodes = store.decodes().await;
        for _ in 0..3 {
            // Authorized for the contact's device; the text is not sealed yet.
            assert_eq!(code(prepare()).await, Some(ErrorCode::NotAvailable));
        }
        assert_eq!(code(release()).await, None);
        assert_eq!(store.decodes().await, decodes, "an unchanged account was decoded again");

        // The contact revokes that device: its record now lists another one.
        let revoked = mls_account((40, 41), (42, 44)).state;
        let mut state = AccountState::decode(&revoked).unwrap();
        store.write_payload(revoked).await;
        assert_eq!(code(prepare()).await, Some(ErrorCode::AccountRestricted));
        assert_eq!(code(release()).await, None);
        assert_eq!(store.decodes().await, decodes + 1);

        // The contact is removed.
        let AccountState::Active(local) = &mut state else {
            unreachable!()
        };
        local.contacts.clear();
        store.write_payload(state.encode()).await;
        assert_eq!(code(release()).await, Some(ErrorCode::ContactRequired));
    }

    /// Median, 95th percentile and range of `samples`, in microseconds.
    fn spread(samples: &mut [std::time::Duration]) -> String {
        samples.sort();
        let us = |d: std::time::Duration| d.as_secs_f64() * 1e6;
        let at = |q: f64| us(samples[((samples.len() - 1) as f64 * q).round() as usize]);
        format!(
            "median={:.0} p95={:.0} min={:.0} max={:.0}",
            at(0.5),
            at(0.95),
            us(samples[0]),
            us(samples[samples.len() - 1])
        )
    }

    /// Measurement A: one 50-message page read and one send enqueue through the worker, with
    /// 1, 100 and 1000 contacts that each have an accepted record, and the part of each
    /// operation the worker spent reading and validating the account. Run on an optimised
    /// build with `--ignored --nocapture`.
    #[tokio::test]
    #[ignore = "measurement"]
    async fn measure_message_operations_by_contacts() {
        use crate::account::{AccountKeys, storage::migration_fixtures::{mls_account, with_contacts}};
        const ROUNDS: usize = 100;
        for contacts in [1u32, 100, 1000] {
            let store = OwnedStore::open().await;
            let account = mls_account((40, 41), (42, 43));
            let stored = with_contacts(&account.state, contacts - 1, 1000);
            let size = stored.payload.len();
            store.handle.commit_account(stored).await.unwrap();
            let identity = Identity {
                peer: account.peer,
                installation: account.installation,
            };
            let peer = AccountKeys::from_identity(Secret32::from([42; 32])).peer_id();
            let conversation = messages::conversation_id(identity.peer, peer).unwrap();
            let mut next_id = 0u32;
            let mut enqueue = || {
                next_id += 1;
                let mut id = [0; 16];
                id[..4].copy_from_slice(&next_id.to_be_bytes());
                MessageDbOp::Enqueue(peer, MessageId(id), format!("text {next_id}"), 1_000)
            };
            for _ in 0..100 {
                store.handle.message(identity, enqueue()).await.unwrap();
            }
            let counters = || -> [u64; 3] {
                let kinds = store.handle.counts.messages.lock().unwrap();
                std::array::from_fn(|i| kinds.values().map(|k| k[i]).sum())
            };
            for name in ["page", "enqueue"] {
                let (mut round_trips, mut ok) = (Vec::with_capacity(ROUNDS), 0);
                let mut before = counters();
                for round in 0..ROUNDS + 10 {
                    if round == 10 {
                        before = counters();
                    }
                    let (op, page) = if name == "page" {
                        (MessageDbOp::Messages(conversation, None, 50), true)
                    } else {
                        (enqueue(), false)
                    };
                    let started = std::time::Instant::now();
                    let reply = store.handle.message(identity, op).await.unwrap();
                    let took = started.elapsed();
                    ok += usize::from(match reply {
                        MessageDbReply::Messages(p) => page && p.items.len() == 50 && p.next.is_some(),
                        MessageDbReply::Message(v) => !page && v.key.sender == identity.peer,
                        _ => false,
                    });
                    if round >= 10 {
                        round_trips.push(took);
                    }
                }
                let after = counters();
                let [n, run, validate] = std::array::from_fn(|i| after[i] - before[i]);
                assert_eq!((n, ok), (ROUNDS as u64, ROUNDS + 10), "{name}: operations or results");
                println!(
                    "A contacts={contacts} account_bytes={size} op={name} n={ROUNDS} round_trip_us {} | worker_us mean={:.0} validate_us mean={:.0} validate_share={:.1}%",
                    spread(&mut round_trips),
                    run as f64 / n as f64 / 1e3,
                    validate as f64 / n as f64 / 1e3,
                    validate as f64 * 100.0 / run as f64
                );
            }
            // Every enqueue above stored its text.
            assert_eq!(store.counts().await.1, 100 + ROUNDS as i64 + 10);
        }
    }

    #[tokio::test]
    async fn message_identity_unconfigured_sql_rejects_without_mutation() {
        check_restricted_binding(SqlBinding::Unconfigured).await;
    }
    #[tokio::test]
    async fn message_identity_wrong_peer_rejects_without_mutation() {
        check_restricted_binding(SqlBinding::WrongPeer).await;
    }
    #[tokio::test]
    async fn message_identity_wrong_installation_rejects_without_mutation() {
        check_restricted_binding(SqlBinding::WrongInstallation).await;
    }
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl StorageHandle {
    pub(crate) async fn test(&self, op: TestOp) {
        let (ticket, cancellation) = {
            let f = self.fence.lock().unwrap();
            (f.ticket, f.cancellation.clone())
        };
        self.sender
            .send(Request {
                ticket,
                cancellation,
                op: DbOp::Test(op),
            })
            .await
            .unwrap_or_else(|_| panic!("fixture_worker_closed"));
    }
    pub(crate) fn accepted_ticket(&self) -> u64 {
        self.fence.lock().unwrap().ticket
    }
    pub(crate) fn capacity(&self) -> usize {
        self.sender.capacity()
    }
}

//! Single owner of protected account state. A5 extends commands and AccountState.
use super::storage::schema::LocalAccount;
use super::{
    AccountServices, ServiceSettings, FlowId, InstallationId, PeerId, PublicationState,
    PublicationView, RecoveryDisplay,
    creation::Creation,
    derive_device,
    publication::{Action, PacketStatus, RecordState},
    random_secret, recovery,
    storage::{KeyProtector, schema::AccountState},
};
use crate::mailbox::verdict::{QueueMode, Verdict};
use crate::{CoreError, ErrorCode, NetworkHandle, storage::worker::StorageHandle};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::{mpsc, oneshot, watch};
use zeroize::Zeroizing;

/// Incoming handshakes out at once (`Manager::incoming`): as many as the transport prepares
/// before it hands a connection over. One more is closed at once.
const INCOMING_HANDSHAKES: usize = 8;
/// Of them, those from no device of a known account (`Manager::known_device`): anyone can
/// open such a connection, so they leave the other half to this account's and contacts'
/// devices.
const STRANGER_HANDSHAKES: usize = INCOMING_HANDSHAKES / 2;
/// From a connection coming in to its session: the peer's preface, the lookup of its record
/// (10 s at most, as every lookup) and the exchange.
const INCOMING_LIMIT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum AccountPhase {
    Unconfigured,
    Candidate,
    PendingImport,
    LocalReady,
    PublishPending,
    Active,
    Conflict,
    Locked,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PublishIntent {
    LocalCreate,
    Replacement,
}
/// Public data only. No recovery display or private keys can enter this view.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AccountView {
    pub disclosure_possible: bool,
    pub pending_pair_transactions: Vec<super::TxId>,
    pub pair_resumes: Vec<super::PairResumeView>,
    pub pending_import_requires_remote_revoke: bool,
    pub revision: u64,
    pub phase: AccountPhase,
    pub lock_error: Option<ErrorCode>,
    pub public_peer_id: Option<PeerId>,
    pub installation: Option<InstallationId>,
    pub devices: Vec<super::RecordDevice>,
    pub contacts: Vec<super::ContactView>,
    pub remote_records: Vec<super::RemoteRecordView>,
    pub pair: Option<super::PairView>,
    pub publish_intents: Vec<PublishIntent>,
    pub publication: PublicationView,
}

/// This device's mailbox role (M6 spec 8.1, 8.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MailboxStateView {
    pub enabled: bool,
    pub first_link_shown: bool,
    /// Time up as a mailbox within the last 7 days, per mille of them.
    pub uptime_7d_permille: u32,
}

/// This device's server queue (M8 spec 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueStateView {
    pub services: ServiceSettings,
    pub queue_configured: bool,
    pub record_relay_configured: bool,
    pub push_configured: bool,
    pub mode: QueueMode,
    /// Whether the account has a qualified mailbox, as last worked out (hourly, and when what
    /// it is made of changes).
    pub verdict: Verdict,
    /// Whether this device uses a server queue: it has an `Active` queue the server took, or
    /// one it still fetches while the server has yet to take its replacement (the table of
    /// spec 5.3 says what is wanted; `manager/queue/` makes it so). Also published as
    /// `ConnectionSnapshot::using_queue`.
    pub using_queue: bool,
    /// Time up as a mailbox within the last 7 days, per mille of them.
    pub uptime_7d_permille: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateInfo {
    pub installation_id: InstallationId,
    pub endpoint_id: String,
}
enum Command {
    Message(crate::message::service::MessageRequest, oneshot::Sender<Result<crate::message::service::MessageReply, CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MessageProofWriteStarts(oneshot::Sender<Result<usize,CoreError>>),
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    MessageWriteStarts(oneshot::Sender<Result<(usize,usize),CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MessageOutbox(crate::MessageKey,oneshot::Sender<Result<messages::OutboxTrace,CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MessageHoldScheduler(bool,oneshot::Sender<Result<(),CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MessageHoldTick(bool,oneshot::Sender<Result<(),CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MessagePause(messages::MessagePoint,oneshot::Sender<Result<messages::MessagePause,CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MessageAckPause(crate::MessageKey,oneshot::Sender<Result<(messages::MessagePause,messages::MessagePause),CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MessageAttempt(crate::message::types::MessageKey,bool,MessageMutation,oneshot::Sender<Result<(),CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    Mls(mls::MlsTest,oneshot::Sender<Result<mls::MlsTestReply,CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    MailboxTest(mailbox::MailboxTest,oneshot::Sender<Result<mailbox::MailboxTestReply,CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    Group(group::GroupTest,oneshot::Sender<Result<group::GroupTestReply,CoreError>>),
    MailboxSyncNow(oneshot::Sender<Result<(),CoreError>>),
    MailboxBackground(oneshot::Sender<Result<u32,CoreError>>),
    MailboxState(oneshot::Sender<Result<MailboxStateView,CoreError>>),
    SetMailbox(bool,oneshot::Sender<Result<(),CoreError>>),
    MailboxFirstLinkShown(oneshot::Sender<Result<(),CoreError>>),
    QueueState(oneshot::Sender<Result<QueueStateView,CoreError>>),
    SetServiceSettings(ServiceSettings,oneshot::Sender<Result<(),CoreError>>),
    SetQueueMode(QueueMode,oneshot::Sender<Result<(),CoreError>>),
    PushSetToken(crate::push::Platform,String,oneshot::Sender<Result<(),CoreError>>),
    PushSetEnabled(bool,oneshot::Sender<Result<(),CoreError>>),
    PushStatus(oneshot::Sender<Result<crate::push::PushStatus,CoreError>>),
    PushRenewDue(u64,oneshot::Sender<Result<crate::push::RenewSummary,CoreError>>),
    /// A received push, and what processing one asks of the actor (M7).
    Push(push::PushCommand),
    Retry(oneshot::Sender<Result<u64, CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    PairTestStop(super::PairTestStop,oneshot::Sender<Result<(),CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    PairTestBytes(oneshot::Sender<Result<(usize,usize),CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    PairTestReached(oneshot::Sender<Result<Option<super::PairTestStop>,CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    PairTestList(Vec<u8>,oneshot::Sender<Result<(),CoreError>>),
    DiscardPending(oneshot::Sender<Result<(),CoreError>>),
    Erase(Option<PathBuf>,oneshot::Sender<Result<(),CoreError>>),
    UnsentTexts(oneshot::Sender<Result<u32,CoreError>>),
    PairBegin(super::PairDirection,Option<super::TxId>,oneshot::Sender<Result<super::PairDisplay,CoreError>>),
    PairScan(Zeroizing<String>,oneshot::Sender<Result<FlowId,CoreError>>),
    PairConfirm(FlowId,bool,oneshot::Sender<Result<(),CoreError>>),
    PairApprove(FlowId,oneshot::Sender<Result<(),CoreError>>),
    PairCancel(FlowId,oneshot::Sender<Result<(),CoreError>>),
    PairView(oneshot::Sender<Result<Option<super::PairView>,CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    PairFixtureSend(FlowId,Zeroizing<Vec<u8>>,oneshot::Sender<Result<usize,CoreError>>),
    #[cfg(all(feature="test-hooks",debug_assertions))]
    PairFixtureReceived(FlowId,oneshot::Sender<Result<Vec<u8>,CoreError>>),
    CreateInvite(Option<String>, bool, oneshot::Sender<Result<String, CoreError>>),
    AcceptInvite(
        String,
        String,
        Option<String>,
        oneshot::Sender<Result<super::ContactView, CoreError>>,
    ),
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    IntroTestIssued(oneshot::Sender<Result<usize, CoreError>>),
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    ContactTestAdd(PeerId, oneshot::Sender<Result<(), CoreError>>),
    Contacts(oneshot::Sender<Result<Vec<super::ContactView>, CoreError>>),
    ConfirmSafety(PeerId, [u8; 32], oneshot::Sender<Result<(), CoreError>>),
    DismissNewDevice(PeerId, [u8; 32], oneshot::Sender<Result<(), CoreError>>),
    DismissGoneDevices(Vec<super::GoneDevice>, oneshot::Sender<Result<(), CoreError>>),
    RenameContact(PeerId, String, oneshot::Sender<Result<(), CoreError>>),
    DeleteContact(PeerId, oneshot::Sender<Result<(), CoreError>>),
    Connect(PeerId, oneshot::Sender<Result<(), CoreError>>),
    Prepare(oneshot::Sender<Result<CandidateInfo, CoreError>>),
    Begin(oneshot::Sender<Result<RecoveryDisplay, CoreError>>),
    Confirm(
        FlowId,
        Zeroizing<[String; 3]>,
        oneshot::Sender<Result<(), CoreError>>,
    ),
    Cancel(FlowId, oneshot::Sender<Result<(), CoreError>>),
    Recover(
        Zeroizing<String>,
        bool,
        oneshot::Sender<Result<(), CoreError>>,
    ),
    Snapshot(oneshot::Sender<Result<AccountView, CoreError>>),
    Refresh(PeerId, oneshot::Sender<Result<(), CoreError>>),
    Nudge(oneshot::Sender<Result<(), CoreError>>),
    Revoke(InstallationId, oneshot::Sender<Result<(), CoreError>>),
    Resolve([u8; 32], oneshot::Sender<Result<(), CoreError>>),
    RepublishAccepted([u8; 32], oneshot::Sender<Result<(), CoreError>>),
    ResolveRemote(PeerId, [u8; 32], oneshot::Sender<Result<(), CoreError>>),
}
struct Queued {
    ticket: u64,
    command: Command,
}
/// A publication of my record whose lookup is out (`Input::PublicationLookup`).
struct Publishing {
    action: Action,
    request: Request,
    /// An attempt of the publish schedule: how it ends sets when the next one runs.
    attempt: bool,
    reply: Option<oneshot::Sender<Result<(), CoreError>>>,
}
impl Command {
    fn reject(self, error: CoreError) {
        match self {
            Self::Message(_, reply) => { let _ = reply.send(Err(error)); }
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MessageProofWriteStarts(reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Self::MessageWriteStarts(reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MessageOutbox(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MessageHoldScheduler(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MessageHoldTick(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MessagePause(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MessageAckPause(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MessageAttempt(_,_,_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::Mls(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::MailboxTest(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::Group(_,reply)=>{let _=reply.send(Err(error));}
            Self::MailboxSyncNow(reply)=>{let _=reply.send(Err(error));}
            Self::MailboxBackground(reply)=>{let _=reply.send(Err(error));}
            Self::MailboxState(reply)=>{let _=reply.send(Err(error));}
            Self::SetMailbox(_,reply)=>{let _=reply.send(Err(error));}
            Self::MailboxFirstLinkShown(reply)=>{let _=reply.send(Err(error));}
            Self::QueueState(reply)=>{let _=reply.send(Err(error));}
            Self::SetServiceSettings(_,reply)|Self::SetQueueMode(_,reply)=>{let _=reply.send(Err(error));}
            Self::PushSetToken(_,_,reply)|Self::PushSetEnabled(_,reply)=>{let _=reply.send(Err(error));}
            Self::PushStatus(reply)=>{let _=reply.send(Err(error));}
            Self::PushRenewDue(_,reply)=>{let _=reply.send(Err(error));}
            Self::Push(command)=>command.reject(error),
            Self::Retry(reply) => { let _ = reply.send(Err(error)); }
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::PairTestStop(_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::PairTestBytes(reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::PairTestReached(reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::PairTestList(_,reply)=>{let _=reply.send(Err(error));}
            Self::DiscardPending(reply)|Self::Erase(_,reply)=>{let _=reply.send(Err(error));}
            Self::UnsentTexts(reply)=>{let _=reply.send(Err(error));}
            Self::PairBegin(_,_,reply)=>{let _=reply.send(Err(error));}
            Self::PairView(reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::PairFixtureSend(_,_,reply)=>{let _=reply.send(Err(error));}
            #[cfg(all(feature="test-hooks",debug_assertions))]
            Self::PairFixtureReceived(_,reply)=>{let _=reply.send(Err(error));}
            Self::PairScan(_,reply)=>{let _=reply.send(Err(error));}
            Self::PairConfirm(_,_,reply)|Self::PairApprove(_,reply)|Self::PairCancel(_,reply)=>{let _=reply.send(Err(error));}
            Self::CreateInvite(_, _, reply) => {
                let _ = reply.send(Err(error));
            }
            Self::AcceptInvite(_, _, _, reply) => {
                let _ = reply.send(Err(error));
            }
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Self::IntroTestIssued(reply) => {
                let _ = reply.send(Err(error));
            }
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Self::ContactTestAdd(_, reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Contacts(reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Prepare(reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Begin(reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Confirm(_, _, reply)
            | Self::Cancel(_, reply)
            | Self::Recover(_, _, reply)
            | Self::Connect(_, reply)
            | Self::Refresh(_, reply)
            | Self::Nudge(reply)
            | Self::Revoke(_, reply)
            | Self::ResolveRemote(_, _, reply)
            | Self::Resolve(_, reply)
            | Self::RepublishAccepted(_, reply)
            | Self::ConfirmSafety(_, _, reply)
            | Self::DismissNewDevice(_, _, reply)
            | Self::DismissGoneDevices(_, reply)
            | Self::RenameContact(_, _, reply)
            | Self::DeleteContact(_, reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Snapshot(reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}
#[derive(Clone, Copy)]
struct Request {
    ticket: u64,
    suspend: bool,
}
struct Shared {
    network: NetworkHandle,
    store: StorageHandle,
    requests: watch::Sender<Request>,
    // ticket << 2 | 0 pending / 1 complete / 2 failed. Monotonic revisions
    // prevent an obsolete completion from reporting success for a newer request.
    status: AtomicU64,
    /// The latest `push_configure`, taken by the actor at its next poll, and the network a
    /// received push started (M7).
    push: push::Shared,
    /// The queue server address the account opened with, or the latest `queue_configure`,
    /// taken by the actor at its next poll (M8).
    queue: queue::Shared,
}
#[derive(Clone)]
pub struct AccountHandle {
    commands: mpsc::Sender<Queued>,
    shared: Arc<Shared>,
}
fn unavailable(code: ErrorCode) -> CoreError {
    CoreError::new(code, "Account operation unavailable")
}
/// Waits for `at`, or for ever without one.
async fn until(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl AccountHandle {
    pub(crate) async fn message(&self, request: crate::message::service::MessageRequest) -> Result<crate::message::service::MessageReply, CoreError> {
        let ticket = self.shared.requests.borrow().ticket;
        let value = self.send(|reply| Command::Message(request, reply)).await?;
        // A storage failure can lock this same request after its SQL reply was sent.
        if self.shared.status.load(Ordering::Acquire) != (ticket << 2) | 1 {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        Ok(value)
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub fn storage_test_fixture(&self) -> crate::storage_fixture::Fixture {
        crate::storage_fixture::Fixture::from_handle(self.shared.store.clone())
    }
    #[cfg(all(feature="test-hooks",debug_assertions))]
    pub async fn pair_test_stop(&self,stop:super::PairTestStop)->Result<(),CoreError>{self.send(|reply|Command::PairTestStop(stop,reply)).await}
    #[cfg(all(feature="test-hooks",debug_assertions))]
    pub async fn pair_test_bytes(&self)->Result<(usize,usize),CoreError>{self.send(Command::PairTestBytes).await}
    #[cfg(all(feature="test-hooks",debug_assertions))]
    pub async fn pair_test_reached(&self)->Result<Option<super::PairTestStop>,CoreError>{self.send(Command::PairTestReached).await}
    /// Hands `bytes` to the new device of a link in place of a list, or nothing if empty: an app
    /// from before 2027-01-01.
    #[cfg(all(feature="test-hooks",debug_assertions))]
    pub async fn pair_test_list(&self,bytes:Vec<u8>)->Result<(),CoreError>{self.send(|reply|Command::PairTestList(bytes,reply)).await}
    pub(crate) fn open(
        runtime: &tokio::runtime::Handle,
        root: &Path,
        protector: Arc<dyn KeyProtector>,
        network: NetworkHandle,
        mut services: AccountServices,
        bus: crate::EventBus,
        queue_url: Option<String>,
    ) -> Result<Self, CoreError> {
        network.begin_account();
        let ticket = network.block();
        let (store, initial) = StorageHandle::open_blocking(root.to_owned(), protector)?;
        store.invalidate(ticket);
        let state = initial
            .as_ref()
            .map(AccountState::decode)
            .transpose()?;
        let revision = match &state {
            Some(AccountState::Active(local)) => local.revision,
            Some(AccountState::Candidate(_)) => 1,
            Some(AccountState::CandidatePinned(p)) => p.revision,
            Some(AccountState::PendingImport(p)) => p.revision,
            None => 0,
        };
        let (requests, received) = watch::channel(Request {
            ticket,
            suspend: network.desired_suspend(),
        });
        let shared = Arc::new(Shared {
            store: store.clone(),
            network,
            requests,
            status: AtomicU64::new(ticket << 2),
            push: Default::default(),
            queue: queue::Shared::new(queue_url),
        });
        let (commands, input) = mpsc::channel(32);
        let auth = super::connection::Runtime::default();
        let pair=super::pair::session::Runtime::default();
        shared.network.register_pair(pair.send.clone())?;
        shared.network.register_account(auth.send.clone())?;
        if services.notifier.is_none() {
            services.notifier = Some(Arc::new(super::connection::Notifier {
                registry: auth.registry.clone(),
                clock: services.clock.clone(),
            }));
        }
        runtime.spawn(
            Manager {
                messages: Default::default(),
                pair,
                auth,
                bus,
                store,
                state,
                creation: None,
                cleanup_pending: false,
                revision,
                public_revision: 0,
                last_public_view: None,
                lock_error: None,
                shared: shared.clone(),
                services,
                publish_retry: Default::default(),
                next_publish: None,
                next_publish_at: 0,
                publishing: None,
                keeping: None,
                publish_queue: Default::default(),
            }
            .run(input, received),
        );
        Ok(Self { commands, shared })
    }
    /// Persists the inactive installation before binding its Endpoint. No account
    /// membership, identity, certificate, or QR authorization is implied.
    pub async fn prepare_candidate(&self) -> Result<CandidateInfo, CoreError> {
        self.send(Command::Prepare).await
    }
    /// Discard only a never-active candidate/import. Public membership requires
    /// separate revocation on an existing device; remote disclosure is retained.
    pub async fn discard_pending_import(&self) -> Result<(), CoreError> {
        self.send(Command::DiscardPending).await
    }
    /// Begins the erase of the account here, if a lookup finds a list of the account that leaves
    /// this device out. Opening the folder again ends it (`CoreSlot::erase_account`).
    pub(crate) async fn erase(&self, push_dir: Option<PathBuf>) -> Result<(), CoreError> {
        self.send(|reply| Command::Erase(push_dir, reply)).await
    }
    /// How many texts written here have not reached anyone.
    pub async fn unsent_texts(&self) -> Result<u32, CoreError> {
        self.send(Command::UnsentTexts).await
    }
    async fn send<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T, CoreError>>) -> Command,
    ) -> Result<T, CoreError> {
        let (reply, result) = oneshot::channel();
        let ticket = self.shared.requests.borrow().ticket;
        let command = command(reply);
        let snapshot = matches!(command, Command::Snapshot(_));
        self.commands
            .try_send(Queued {
                ticket,
                command,
            })
            .map_err(|_| unavailable(ErrorCode::Busy))?;
        let value = result
            .await
            .map_err(|_| unavailable(ErrorCode::NotAvailable))??;
        if self.shared.requests.borrow().ticket != ticket || (!snapshot && self.shared.network.desired_suspend()) {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        Ok(value)
    }
    pub async fn begin_create(&self) -> Result<RecoveryDisplay, CoreError> {
        self.send(Command::Begin).await
    }
    pub async fn confirm_create(
        &self,
        flow: FlowId,
        answers: [String; 3],
    ) -> Result<(), CoreError> {
        let answers = Zeroizing::new(answers);
        self.send(|reply| Command::Confirm(flow, answers, reply))
            .await
    }
    pub async fn cancel_create(&self, flow: FlowId) -> Result<(), CoreError> {
        self.send(|reply| Command::Cancel(flow, reply)).await
    }
    pub async fn recover(&self, words: String, confirm_replacement: bool) -> Result<(), CoreError> {
        let words = Zeroizing::new(words);
        self.send(|reply| Command::Recover(words, confirm_replacement, reply))
            .await
    }
    pub async fn retry_open(&self) -> Result<(), CoreError> {
        let (reply, result) = oneshot::channel();
        self.commands
            .try_send(Queued {
                ticket: self.shared.requests.borrow().ticket,
                command: Command::Retry(reply),
            })
            .map_err(|_| unavailable(ErrorCode::Busy))?;
        // Retry may advance the lifecycle ticket itself. Fence its acknowledgement
        // against that exact accepted ticket, including invalidation after send.
        let accepted = result.await.map_err(|_| unavailable(ErrorCode::NotAvailable))??;
        if self.shared.requests.borrow().ticket != accepted || self.shared.network.desired_suspend() {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        Ok(())
    }
    pub async fn snapshot(&self) -> Result<AccountView, CoreError> {
        self.send(Command::Snapshot).await
    }
    pub async fn create_invite(&self, name: Option<String>) -> Result<String, CoreError> {
        self.send(|reply| Command::CreateInvite(name, false, reply)).await
    }
    pub async fn create_single_use_invite(&self, name: Option<String>) -> Result<String, CoreError> {
        self.send(|reply| Command::CreateInvite(name, true, reply)).await
    }
    pub async fn accept_invite(
        &self,
        input: String,
        alias: String,
        my_name: Option<String>,
    ) -> Result<super::ContactView, CoreError> {
        self.send(|reply| Command::AcceptInvite(input, alias, my_name, reply))
            .await
    }
    /// Issued invites this installation still recognizes.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub async fn intro_test_issued(&self) -> Result<usize, CoreError> {
        self.send(Command::IntroTestIssued).await
    }
    /// Adds `peer` as a contact with no alias, device or introduction, for app tests that have no
    /// second account to take an invite from.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub async fn contact_test_add(&self, peer: PeerId) -> Result<(), CoreError> {
        self.send(|reply| Command::ContactTestAdd(peer, reply)).await
    }
    pub async fn contacts(&self) -> Result<Vec<super::ContactView>, CoreError> {
        self.send(Command::Contacts).await
    }
    pub async fn confirm_safety(&self, peer: PeerId, digest: [u8; 32]) -> Result<(), CoreError> {
        self.send(|reply| Command::ConfirmSafety(peer, digest, reply))
            .await
    }
    /// The user saw that `peer` has a new device, while `shown` was the hash of its accepted list:
    /// `ContactView::new_device` ends until the next one. With another list by now it stays, as that
    /// may have a device that nobody saw yet.
    pub async fn dismiss_new_device(&self, peer: PeerId, shown: [u8; 32]) -> Result<(), CoreError> {
        self.send(|reply| Command::DismissNewDevice(peer, shown, reply)).await
    }
    /// The person closed the marks `shown` of the devices that went out (`PublicationView::gone`). One
    /// that came since then stays.
    pub async fn dismiss_gone_devices(&self, shown: Vec<super::GoneDevice>) -> Result<(), CoreError> {
        self.send(|reply| Command::DismissGoneDevices(shown, reply)).await
    }
    /// The person calls `peer` `name` from now on, on this and every other device of the account
    /// (`manager/names.rs`). An empty name is refused.
    pub async fn rename_contact(&self, peer: PeerId, name: String) -> Result<(), CoreError> {
        self.send(|reply| Command::RenameContact(peer, name, reply)).await
    }
    /// Deletes `peer` as a contact on this device (invite consent spec 13); not a contact: done.
    pub async fn delete_contact(&self, peer: PeerId) -> Result<(), CoreError> {
        self.send(|reply| Command::DeleteContact(peer, reply)).await
    }
    pub async fn connect_account(&self, peer: PeerId) -> Result<(), CoreError> {
        self.send(|reply| Command::Connect(peer, reply)).await
    }
    /// The app came to the foreground (M6): dials this account's other devices that have no
    /// session, and pulls what every connected one logged since the last sync.
    pub async fn mailbox_sync_now(&self) -> Result<(), CoreError> {
        self.send(Command::MailboxSyncNow).await
    }
    /// The app goes to the background or exits (M6 spec 7): the sealed ciphertexts of this
    /// device's undelivered messages are handed to its mailbox devices that are connected, which
    /// retry them. Returns how many messages were handed over.
    pub async fn mailbox_background(&self) -> Result<u32, CoreError> {
        self.send(Command::MailboxBackground).await
    }
    /// This device's mailbox setting, whether the first-link screen was shown, and its uptime
    /// over the last 7 days (spec 8.4; M8 judges its qualification from it, `queue_state`).
    pub async fn mailbox_state(&self) -> Result<MailboxStateView, CoreError> {
        self.send(Command::MailboxState).await
    }
    /// Sets this device as a mailbox (or not) and tells my other connected devices
    /// (`Announce`; never a contact). While it is one, its outbox backs off at most 30 s and its
    /// uptime is recorded.
    pub async fn set_mailbox(&self, enabled: bool) -> Result<(), CoreError> {
        self.send(|reply| Command::SetMailbox(enabled, reply)).await
    }
    /// The first-link screen (spec 8.1) was shown; it is not shown again.
    pub async fn mark_first_link_shown(&self) -> Result<(), CoreError> {
        self.send(Command::MailboxFirstLinkShown).await
    }
    /// The server queue setting, whether the account has a qualified mailbox, whether this
    /// device uses a queue, and its uptime (M8 spec 5).
    pub async fn queue_state(&self) -> Result<QueueStateView, CoreError> {
        self.send(Command::QueueState).await
    }
    pub async fn set_service_settings(&self, settings: ServiceSettings) -> Result<(), CoreError> {
        self.send(|reply| Command::SetServiceSettings(settings, reply)).await
    }
    /// Sets the server queue setting (M8 spec 5.3).
    pub async fn set_queue_mode(&self, mode: QueueMode) -> Result<(), CoreError> {
        self.send(|reply| Command::SetQueueMode(mode, reply)).await
    }
    pub async fn refresh_record(&self, peer: PeerId) -> Result<(), CoreError> {
        self.send(|reply| Command::Refresh(peer, reply)).await
    }
    /// The app came back: tries my record now unless an attempt ended less than
    /// `NUDGE_MIN_GAP` ago, then no sooner than that. Does nothing for it once it is observed.
    /// Contacts that were not looked up for as long need no more rest.
    pub async fn nudge_record(&self) -> Result<(), CoreError> {
        self.send(Command::Nudge).await
    }
    pub async fn revoke_device(&self, target: InstallationId) -> Result<(), CoreError> {
        self.send(|reply| Command::Revoke(target, reply)).await
    }
    pub async fn confirm_record_conflict(&self, base_hash: [u8; 32]) -> Result<(), CoreError> {
        self.send(|reply| Command::Resolve(base_hash, reply)).await
    }
    /// Resend the exact accepted packet without observing or resolving a conflict.
    pub async fn republish_accepted_record(&self, accepted_hash: [u8; 32]) -> Result<(), CoreError> {
        self.send(|reply| Command::RepublishAccepted(accepted_hash, reply))
            .await
    }
    pub async fn confirm_remote_record(&self, peer: PeerId, hash: [u8; 32]) -> Result<(), CoreError> {
        self.send(|reply| Command::ResolveRemote(peer, hash, reply)).await
    }
    /// ABI status: 0 completed, 1 pending, 2 failed. Never waits for file IO.
    pub fn lifecycle_status(&self) -> i32 {
        match self.shared.status.load(Ordering::Acquire) & 3 {
            1 => 0,
            2 => 2,
            _ => 1,
        }
    }
    pub fn request_suspend(&self) -> i32 {
        self.request(true)
    }
    pub fn request_resume(&self) -> i32 {
        self.request(false)
    }
    fn request(&self, suspend: bool) -> i32 {
        self.shared.network.lifecycle_gate(suspend);
        let current = *self.shared.requests.borrow();
        if current.suspend == suspend {
            return self.lifecycle_status();
        }
        let ticket = self.shared.network.block();
        self.shared.store.invalidate(ticket);
        self.shared.status.fetch_max(ticket << 2, Ordering::AcqRel);
        // Bounded latest-request mailbox; concurrent/rapid scene callbacks cannot
        // overwrite a newer request with an older one or fill an IO work queue.
        self.shared.requests.send_if_modified(|request| {
            if request.ticket >= ticket {
                return false;
            }
            *request = Request { ticket, suspend };
            true
        });
        1
    }
}
struct Manager {
    messages: messages::Runtime,
    pair:super::pair::session::Runtime,
    auth: super::connection::Runtime,
    bus: crate::EventBus,
    store: StorageHandle,
    state: Option<AccountState>,
    creation: Option<Creation>,
    cleanup_pending: bool,
    revision: u64,
    public_revision: u64,
    last_public_view: Option<AccountView>,
    lock_error: Option<ErrorCode>,
    shared: Arc<Shared>,
    services: AccountServices,
    publish_retry: publish_retry::PublishRetry,
    /// When my record is next published or looked up; `None` while it is observed (`tend_record`).
    next_publish: Option<tokio::time::Instant>,
    /// `next_publish` in unix seconds, as the view shows it.
    next_publish_at: u64,
    /// The publication of my record that is out: one runs at a time.
    publishing: Option<Publishing>,
    /// The keep-alive put of my record that is out, by the ticket it runs under.
    keeping: Option<u64>,
    /// Publication commands that came while one was out, oldest first (`next_publication`).
    publish_queue: VecDeque<Queued>,
}
impl Manager {
    fn copy_state(&self) -> Option<AccountState> {
        self.state.as_ref().map(AccountState::copy_for_update)
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    fn pair_checkpoint(&mut self, at: super::PairTestStop) -> Result<(), CoreError> {
        if self.pair.stop == Some(at) {
            self.pair.stop = None;
            self.pair.reached = Some(at);
            self.pair.current = None;
            return Err(unavailable(ErrorCode::NotAvailable));
        }
        Ok(())
    }
    fn pending_pairs(&self) -> Vec<super::TxId> {
        use super::pair::transaction::Stage;
        match &self.state {
            Some(AccountState::CandidatePinned(p)) => vec![p.envelope.tx],
            Some(AccountState::PendingImport(p)) => vec![p.receipt.tx],
            Some(AccountState::Active(l)) => l
                .pairs
                .existing
                .iter()
                .filter(|t| t.stage != Stage::Observed)
                .map(|t| t.tx)
                .collect(),
            _ => vec![],
        }
    }
    fn pair_resumes(&self) -> Vec<super::PairResumeView> {
        use super::{PairResumeView, PairRole};
        let mut entries: Vec<_> = self.pending_pairs().into_iter().map(|transaction| PairResumeView {
            transaction,
            role: if matches!(self.state, Some(AccountState::Active(_))) { PairRole::Existing } else { PairRole::New },
        }).collect();
        if let Some(AccountState::Active(local)) = &self.state
            && let Some(origin) = &local.pairs.origin {
            entries.push(PairResumeView { transaction: origin.tx, role: PairRole::New });
        }
        entries
    }
    fn pair_view(&self) -> Option<super::PairView> {
        use super::pair::transaction::Stage;
        let mut view = self.pair.current.as_ref()?.view();
        // A later attempt publishes the list, not the session.
        if matches!(view.phase, super::PairPhase::ReceiptVerified | super::PairPhase::PublishPending)
            && self.local().is_ok_and(|l| {
                l.pairs.existing.iter().any(|t| Some(t.tx) == view.transaction && t.stage == Stage::Observed)
            })
        {
            view.phase = super::PairPhase::Observed;
        }
        Some(view)
    }
    fn validate_pair_role(
        &self,
        role: super::pair::wire::Role,
        tx: Option<super::TxId>,
    ) -> Result<(), CoreError> {
        use super::pair::wire::Role;
        if let Some(tx) = tx {
            if super::pair::resume::role(self.state.as_ref().ok_or_else(super::wire::invalid)?, tx)?
                != role
            {
                return Err(super::wire::invalid());
            }
        } else if match role {
            Role::Existing => !matches!(self.state, Some(AccountState::Active(_))),
            Role::New => !matches!(self.state, None | Some(AccountState::Candidate(_))),
        } {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        Ok(())
    }
    async fn commit_pair_state(
        &mut self,
        state: AccountState,
        request: Request,
    ) -> Result<(), CoreError> {
        let result = self.persist(&state, request).await;
        if result.is_ok() {
            self.state = Some(state);
            self.revision += 1;
        }
        result
    }
    async fn discard_pending(&mut self) -> Result<(), CoreError> {
        let request = if self.cleanup_pending {
            *self.shared.requests.borrow()
        } else {
            self.ready()?
        };
        if request.suspend || self.shared.network.desired_suspend() {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        if !matches!(
            self.state,
            Some(
                AccountState::Candidate(_)
                    | AccountState::CandidatePinned(_)
                    | AccountState::PendingImport(_)
            )
        ) {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        self.cleanup_pending = true;
        self.pair.current = None;
        self.creation = None;
        self.shared.network.forget_pending_key().await?;
        if !self.current(request) || self.shared.network.desired_suspend() {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        self.store.discard_pending().await?;
        if !self.current(request) || self.shared.network.desired_suspend() {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        // SQL clears only the never-active state/binding; DB identity and keys remain.
        self.state = None;
        self.cleanup_pending = false;
        self.revision += 1;
        // An explicit completed cleanup can resolve this actor's earlier failed
        // cleanup/lifecycle ticket. Transport stays blocked until new setup.
        self.shared
            .status
            .store((request.ticket << 2) | 1, Ordering::Release);
        Ok(())
    }
    async fn erase(&mut self, push_dir: Option<PathBuf>) -> Result<(), CoreError> {
        let request = self.ready()?;
        let peer = self.local()?.keys.peer_id();
        let backend = self.services.backend()?;
        let found = match self.service(request, backend.lookup(peer)).await? {
            super::Lookup::Found(packet) => {
                Some(super::publication::SignedRecord::new(packet, peer)?)
            }
            super::Lookup::CompletedAbsent => None,
        };
        let refusal = if found.is_some() {
            ErrorCode::AccountRestricted
        } else {
            ErrorCode::RecordUnavailable
        };
        let local = self.local()?;
        let held = local.records.conflict.as_ref().or(local.records.accepted.as_ref());
        // A lookup that finds nothing or an old list says nothing (M3 5.1). The newest list that this
        // device holds goes on counting, which another own device handed over or a lookup found.
        let list = found.as_ref().filter(|f| held.is_none_or(|h| f.seq >= h.seq)).or(held);
        let now = self.services.clock.unix_seconds();
        if !list.is_some_and(|list| local.records.leaves_out(list, local, now)) {
            return Err(unavailable(refusal));
        }
        self.store.erase(push_dir).await
    }
    async fn start_transfer(&mut self, flow: FlowId) -> Result<(), CoreError> {
        use super::pair::{
            transaction::{ExistingPin, PairTransaction, Stage},
            transfer::{self, Payload},
        };
        let request = self.ready()?;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.pair_checkpoint(super::PairTestStop::EBeforeDisclosure)?;
        let s = self
            .pair
            .current
            .as_ref()
            .ok_or_else(super::wire::invalid)?;
        if s.transaction.is_some() {
            return Ok(());
        }
        let channel = s.channel.as_ref().ok_or_else(super::wire::invalid)?;
        let resume = s.qr.resume;
        let handshake = channel.hash;
        let local = self.local()?;
        let base = local
            .records
            .accepted
            .as_ref()
            .ok_or_else(super::wire::invalid)?;
        let (tx, payload) = if let Some(tx) = resume {
            let t = local
                .pairs
                .existing
                .iter()
                .find(|t| t.envelope().is_ok_and(|e| e.tx == tx))
                .ok_or_else(super::wire::invalid)?;
            let p = Payload::decode(&t.payload)?;
            let included = base.record.devices.iter().any(|d| {
                d.installation_id == p.cert.installation_id
                    && d.transport_public_key == p.cert.transport_public_key
                    && d.kind == p.cert.kind
            });
            if base.record.generation != p.generation
                || (!included && (!t.approves(base) || base.record.devices.len() >= 5))
            {
                return Err(unavailable(ErrorCode::RecordConflict));
            }
            (tx, Zeroizing::new(t.payload.to_vec()))
        } else {
            if base.record.devices.len() >= 5 {
                return Err(unavailable(ErrorCode::DeviceLimit));
            }
            local.pairs.admit_new(local.records.pending.len())?;
            let mut tx = super::TxId([0; 16]);
            getrandom::fill(&mut tx.0).map_err(|_| super::wire::invalid())?;
            let cert = super::certificate::sign_cert_public(
                &local.keys,
                channel.remote.installation,
                channel.remote.transport,
                channel.candidate_kind.ok_or_else(super::wire::invalid)?,
                self.services.clock.unix_seconds(),
            )?;
            (
                tx,
                Payload::encode_parts(
                    tx,
                    &local.keys,
                    &cert,
                    base.record.generation,
                    base.hash,
                    &local.contacts,
                ),
            )
        };
        let list = base.hash;
        let mut state = self.copy_state().ok_or_else(super::wire::invalid)?;
        let AccountState::Active(local) = &mut state else {
            unreachable!()
        };
        if let Some(t) = local
            .pairs
            .existing
            .iter_mut()
            .find(|t| t.envelope().is_ok_and(|e| e.tx == tx))
        {
            t.approve(flow, handshake, list);
        } else {
            local.pairs.existing.push(PairTransaction {
                tx,
                pin: ExistingPin {
                    peer: local.keys.peer_id(),
                    installation: local.device.installation_id(),
                    transport: local.device.transport_public_key(),
                },
                payload: Zeroizing::new(payload.to_vec()),
                approved_flow: flow,
                approved_hash: handshake,
                stage: Stage::DisclosurePossible,
                receipt: None,
                publication: None,
            });
        }
        local.revision = self.revision + 1;
        // Any ambiguous Store error closes the actor; no permit or first frame exists yet.
        self.commit_pair_state(state, request).await?;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.pair_checkpoint(super::PairTestStop::EAfterDisclosure)?;
        if !self.local_authorized() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let t = self
            .local()?
            .pairs
            .existing
            .iter()
            .find(|t| t.envelope().is_ok_and(|e| e.tx == tx))
            .ok_or_else(super::wire::invalid)?;
        let permit = self
            .pair
            .current
            .as_ref()
            .ok_or_else(super::wire::invalid)?
            .committed_permit(
                t,
                self.local()?
                    .records
                    .accepted
                    .as_ref()
                    .ok_or_else(super::wire::invalid)?,
            )?;
        let envelope = t.envelope()?;
        let clock = self.services.clock.clone();
        let mut session = self.pair.current.take().ok_or_else(super::wire::invalid)?;
        session.transaction = Some(tx);
        session.disclosure_possible = true;
        session.phase = Some(super::PairPhase::DisclosurePossible);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let stop_first = self.pair.stop == Some(super::PairTestStop::EAfterFirstChunk);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if stop_first {
            self.pair.stop = None;
        }
        let mut sent = 0;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let mut reached_first = false;
        let result = self
            .service(
                request,
                Box::pin(async {
                    sent += session
                        .send_gated(&*clock, &permit, || Zeroizing::new(envelope.bytes()))
                        .await?;
                    for (index, bytes) in payload.chunks(transfer::CHUNK).enumerate() {
                        sent += session
                            .send_gated(&*clock, &permit, || {
                                transfer::chunk(tx, index as u64, bytes)
                            })
                            .await?;
                        #[cfg(all(feature = "test-hooks", debug_assertions))]
                        if stop_first {
                            reached_first = true;
                            return Err(unavailable(ErrorCode::NotAvailable));
                        }
                    }
                    Ok(())
                }),
            )
            .await;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.pair.bytes.0 += sent;
            if reached_first {
                self.pair.reached = Some(super::PairTestStop::EAfterFirstChunk);
            }
        }
        let _ = sent;
        if result.is_ok() && session.live(&*clock) {
            self.pair.current = Some(session);
        }
        result
    }
    async fn pair_plain(&mut self, flow: FlowId, plain: &[u8]) -> Result<(), CoreError> {
        use super::pair::{
            transaction::{CandidatePinned, PendingImport},
            transfer::{Envelope, Payload, Receipt, Receiving},
            wire::Role,
        };
        let request = self.ready()?;
        let s = self
            .pair
            .current
            .as_ref()
            .ok_or_else(super::wire::invalid)?;
        if s.role == Role::Existing {
            return self.accept_receipt(flow, plain).await;
        }
        let pin = super::pair::resume::existing(
            &s.channel.as_ref().ok_or_else(super::wire::invalid)?.remote,
        )?;
        if s.receiving.is_none() {
            let envelope = Envelope::decode(plain)?;
            super::pair::resume::envelope_matches(
                self.state.as_ref().ok_or_else(super::wire::invalid)?,
                pin,
                envelope,
            )?;
            if let Some(expected) = s.qr.resume
                && expected != envelope.tx
            {
                return Err(super::wire::invalid());
            }
            if matches!(self.state, Some(AccountState::Candidate(_))) {
                let Some(AccountState::Candidate(device)) = self.copy_state() else {
                    unreachable!()
                };
                self.commit_pair_state(
                    AccountState::CandidatePinned(Box::new(CandidatePinned {
                        device,
                        revision: self.revision + 1,
                        pin,
                        envelope,
                    })),
                    request,
                ).await?;
            }
            let s = self
                .pair
                .current
                .as_mut()
                .ok_or_else(super::wire::invalid)?;
            s.transaction = Some(envelope.tx);
            s.receiving = Some(Receiving::new(envelope));
            return Ok(());
        }
        let s = self
            .pair
            .current
            .as_mut()
            .ok_or_else(super::wire::invalid)?;
        let Some(payload) = s
            .receiving
            .as_mut()
            .ok_or_else(super::wire::invalid)?
            .push(plain)?
        else {
            return Ok(());
        };
        let parsed = Payload::decode(&payload)?;
        if Some(parsed.tx) != s.transaction {
            return Err(super::wire::invalid());
        }
        let device = self
            .state
            .as_ref()
            .ok_or_else(super::wire::invalid)?
            .device();
        let kind = if cfg!(any(target_os = "ios", target_os = "android")) {
            super::DeviceKind::Mobile
        } else {
            super::DeviceKind::Desktop
        };
        if parsed.keys.peer_id() != pin.peer
            || !parsed.matches_device(device)
            || parsed.cert.kind != kind
            || parsed.cert.created_at > self.services.clock.unix_seconds().saturating_add(300)
        {
            return Err(super::wire::invalid());
        }
        let channel = s.channel.as_ref().ok_or_else(super::wire::invalid)?;
        let receipt = Receipt::sign(
            parsed.tx,
            super::pair::transfer::hash(&payload),
            device,
            flow,
            channel.hash,
        );
        let accepted = channel
            .existing_record
            .clone()
            .ok_or_else(super::wire::invalid)?;
        if accepted.record.generation != parsed.generation {
            return Err(super::wire::invalid());
        }
        match self.state.as_ref().ok_or_else(super::wire::invalid)? {
            AccountState::PendingImport(p) if p.payload != payload => {
                return Err(super::wire::invalid());
            }
            AccountState::Active(l)
                if l.pairs
                    .origin
                    .as_ref()
                    .is_none_or(|o| o.hash != receipt.payload_hash || o.tx != receipt.tx) =>
            {
                return Err(super::wire::invalid());
            }
            _ => {}
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.pair_checkpoint(super::PairTestStop::NBeforeImport)?;
        let state = self.copy_state().ok_or_else(super::wire::invalid)?;
        let state = match state {
            AccountState::CandidatePinned(p) => {
                let records = RecordState {
                    generation: parsed.generation,
                    observed_seq: accepted.seq,
                    accepted: Some(accepted),
                    conflict: None,
                    allocated_seq: 0,
                    tombstones: vec![],
                    pending: vec![],
                    state: PublicationState::LocalBlocked,
                    gone: vec![],
                };
                AccountState::PendingImport(Box::new(PendingImport {
                    device: p.device,
                    revision: self.revision + 1,
                    pin,
                    payload,
                    receipt: receipt.clone(),
                    records,
                }))
            }
            AccountState::PendingImport(mut p) => {
                p.receipt = receipt.clone();
                p.revision = self.revision + 1;
                AccountState::PendingImport(p)
            }
            AccountState::Active(mut l) => {
                l.pairs.origin.as_mut().unwrap().receipt = receipt.clone();
                l.revision = self.revision + 1;
                AccountState::Active(l)
            }
            _ => return Err(super::wire::invalid()),
        };
        // The exact import and newly channel-bound receipt become durable together.
        self.commit_pair_state(state, request).await?;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.pair_checkpoint(super::PairTestStop::NAfterImport)?;
        let clock = self.services.clock.clone();
        let mut session = self.pair.current.take().ok_or_else(super::wire::invalid)?;
        session.receiving = None;
        session.phase = Some(if matches!(self.state, Some(AccountState::Active(_))) {
            super::PairPhase::Active
        } else {
            super::PairPhase::ReceiptReady
        });
        let result = self
            .service(request, Box::pin(session.send_receipt(&*clock, &receipt)))
            .await;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if let Ok(bytes) = result {
            self.pair.bytes.1 += bytes;
        }
        if session.live(&*clock) {
            self.pair.current = Some(session);
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.pair_checkpoint(super::PairTestStop::NAfterAck)?;
        if matches!(self.state, Some(AccountState::PendingImport(_))) {
            let delay = self.publish_retry.first_import_delay();
            self.schedule_publish(delay);
        }
        result.map(|_| ())
    }
    async fn accept_receipt(&mut self, flow: FlowId, plain: &[u8]) -> Result<(), CoreError> {
        use super::pair::{
            transaction::Stage,
            transfer::Receipt,
        };
        let request = self.ready()?;
        let r = Receipt::decode(plain)?;
        let s = self
            .pair
            .current
            .as_ref()
            .ok_or_else(super::wire::invalid)?;
        let c = s.channel.as_ref().ok_or_else(super::wire::invalid)?;
        if !s.approved
            || s.transaction != Some(r.tx)
            || r.flow != flow
            || r.handshake != c.hash
            || r.installation != c.remote.installation
        {
            return Err(super::wire::invalid());
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.pair_checkpoint(super::PairTestStop::EBeforeReceipt)?;
        let index = self
            .local()?
            .pairs
            .existing
            .iter()
            .position(|t| {
                t.envelope()
                    .is_ok_and(|e| e.tx == r.tx && e.hash == r.payload_hash)
            })
            .ok_or_else(super::wire::invalid)?;
        let mut state = self.copy_state().ok_or_else(super::wire::invalid)?;
        let AccountState::Active(l) = &mut state else {
            unreachable!()
        };
        let t = &mut l.pairs.existing[index];
        t.receipt = Some(r);
        if t.stage == Stage::DisclosurePossible {
            t.stage = Stage::ReceiptVerified;
        }
        l.revision = self.revision + 1;
        self.commit_pair_state(state, request).await?;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.pair_checkpoint(super::PairTestStop::EAfterReceipt)?;
        let local = self.local()?;
        let t = &local.pairs.existing[index];
        let goes_on = t.stage == Stage::Observed
            || local.records.pending.iter().any(|p| Some(p.signed.hash) == t.publication)
            || local.records.accepted.as_ref().is_some_and(|a| t.waits(a));
        if !goes_on {
            return Err(unavailable(ErrorCode::RecordConflict));
        }
        if let Some(s) = &mut self.pair.current {
            s.phase = Some(super::PairPhase::ReceiptVerified);
        }
        // A resumed link: the list can have the device already.
        if let Some(accepted) = &self.local()?.records.accepted {
            self.hand_over(accepted);
        }
        // The transfer is over. The schedule looks the list up, adds the device and publishes.
        self.publish_now();
        Ok(())
    }
    /// What a new device gets of my signed `list`.
    fn handed(&self, list: &super::SignedRecord) -> Option<Vec<u8>> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if let Some(list) = &self.pair.list {
            return (!list.is_empty()).then(|| list.clone());
        }
        Some(list.packet.as_bytes().to_vec())
    }
    /// Gives `list` to the new device that has just stored the keys, if the list has it: its own
    /// lookups can miss the list for minutes.
    fn hand_over(&self, list: &super::SignedRecord) {
        let session = self.pair.current.as_ref().filter(|s| s.transferred());
        if let Some(channel) = session.and_then(|s| s.channel.as_ref())
            && channel.remote.role == super::pair::wire::Role::New
            && list.record.devices.iter().any(|d| {
                d.installation_id == channel.remote.installation
                    && d.transport_public_key == channel.remote.transport
            })
            && let Some(list) = self.handed(list)
        {
            super::pair::channel::hand_list(&channel.conn, list);
        }
    }
    fn publish_now(&mut self) {
        self.publish_retry.reset();
        self.schedule_publish(Duration::ZERO);
    }
    /// A stored receipt waits for its device to be put in my list.
    fn receipt_waits(&self) -> bool {
        self.local().is_ok_and(|l| {
            let accepted = l.records.accepted.as_ref();
            accepted.is_some_and(|a| l.pairs.existing.iter().any(|t| t.waits(a)))
        })
    }
    /// After a lookup of my record that succeeded: puts the device of a stored receipt in my
    /// list. One that cannot be staged now does not hold up the others, and is tried again.
    /// True if there is a new list, which the next attempt puts.
    async fn stage_waiting(&mut self, request: Request) -> bool {
        let waiting: Vec<usize> = self.local().map_or_else(
            |_| vec![],
            |l| {
                let accepted = l.records.accepted.as_ref();
                (0..l.pairs.existing.len())
                    .filter(|i| accepted.is_some_and(|a| l.pairs.existing[*i].waits(a)))
                    .collect()
            },
        );
        for index in waiting {
            if self.stage_received(index, request).await.unwrap_or(false) {
                self.publish_now();
                self.publish_retry.confirm_at_once();
                return true;
            }
        }
        false
    }
    /// Stages the list with the device of `pairs.existing[index]`, whose receipt waits; false if
    /// the accepted list has the device already.
    async fn stage_received(&mut self, index: usize, request: Request) -> Result<bool, CoreError> {
        use super::pair::{transaction::Stage, transfer::Payload};
        if !self.local_authorized() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let local = self.local()?;
        let t = &local.pairs.existing[index];
        let tx = t.tx;
        let p = Payload::decode(&t.payload)?;
        let mut records = local.records.clone();
        let accepted = records.accepted.as_ref().ok_or_else(super::wire::invalid)?;
        let included = accepted.record.generation == p.generation
            && accepted.record.devices.iter().any(|d| {
                d.installation_id == p.cert.installation_id
                    && d.transport_public_key == p.cert.transport_public_key
                    && d.kind == p.cert.kind
            });
        let packet = if included {
            accepted.hash
        } else {
            let base = if t.approves(accepted) { accepted.hash } else { p.base };
            records.stage_add(
                local,
                &p.cert,
                base,
                p.generation,
                self.services.clock.unix_seconds(),
            )?
        };
        let mut state = self.copy_state().ok_or_else(super::wire::invalid)?;
        let AccountState::Active(l) = &mut state else {
            unreachable!()
        };
        l.records = records;
        l.pairs.existing[index].publication = Some(packet);
        l.pairs.existing[index].stage = if included {
            Stage::Observed
        } else {
            Stage::PublishPending
        };
        l.revision = self.revision + 1;
        self.commit_pair_state(state, request).await?;
        if let Some(s) = self.pair.current.as_mut().filter(|s| s.transferred() && s.transaction == Some(tx)) {
            s.phase = Some(super::PairPhase::PublishPending);
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if !included {
            self.pair_checkpoint(super::PairTestStop::EBeforePublish)?;
        }
        Ok(!included)
    }
    /// The lookup of the list a pending import waits for came back: active once the list has
    /// this device. An error otherwise; `AccountRestricted` is a list that does not have it yet.
    async fn refresh_import(
        &mut self,
        request: Request,
        lookup: Result<super::Lookup, CoreError>,
    ) -> Result<(), CoreError> {
        use super::pair::{transaction::PairState, transfer::Payload};
        self.ensure_ready(request)?;
        let Some(AccountState::PendingImport(p)) = &self.state else {
            return Err(unavailable(ErrorCode::AccountRestricted));
        };
        p.awaited()?;
        let pin = p.pin;
        let super::Lookup::Found(packet) = lookup? else {
            return Err(unavailable(ErrorCode::RecordUnavailable));
        };
        let found = super::publication::SignedRecord::new(packet, pin.peer)?;
        let now = self.services.clock.unix_seconds();
        let payload = Payload::decode(&p.payload)?;
        let newest = p.newest().cloned();
        let conflicting = p.contradicts(&found, newest.as_ref());
        // A list from before the newest one seen is history: this device may be in the list already.
        let older = found.seq < p.records.observed_seq;
        let same = newest.as_ref().is_some_and(|n| n.hash == found.hash);
        let current = found.current(now) && !found.record.is_expired(now);
        let included = found.record.devices.iter().any(|d| {
            d.installation_id == payload.cert.installation_id
                && d.transport_public_key == payload.cert.transport_public_key
                && d.kind == payload.cert.kind
        });
        let existing = found.record.devices.iter().any(|d| {
            d.installation_id == pin.installation && d.transport_public_key == pin.transport
        });
        let complete = !older && current && included && existing;
        let unchanged = (older || same) && p.records.conflict.is_none();
        let Some(AccountState::PendingImport(mut p)) = self.copy_state() else {
            unreachable!()
        };
        p.records.observed_seq = p.records.observed_seq.max(found.seq);
        p.records.accepted = newest;
        p.revision = self.revision + 1;
        if conflicting {
            p.records.conflict = Some(found);
            p.records.state = PublicationState::Conflict;
            self.commit_pair_state(AccountState::PendingImport(p), request).await?;
            return Err(unavailable(ErrorCode::RecordConflict));
        }
        if !older {
            p.records.accepted = Some(found);
        }
        p.records.conflict = None;
        p.records.state = PublicationState::LocalBlocked;
        if !complete {
            if !unchanged {
                self.commit_pair_state(AccountState::PendingImport(p), request).await?;
            }
            if let Some(s) = self.pair.current.as_mut().filter(|s| s.transferred()) {
                s.phase = Some(super::PairPhase::PublishPending);
            }
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let origin = p.origin()?;
        let mut payload = Payload::decode(&p.payload)?;
        let keys = super::AccountKeys::from_identity(super::Secret32::from(
            *payload.keys.identity().as_bytes(),
        ));
        p.records.state = PublicationState::Observed;
        let local = super::storage::schema::LocalAccount {
            keys,
            device: p.device,
            cert: payload.cert.clone(),
            revision: self.revision + 1,
            intent: PublishIntent::LocalCreate,
            records: p.records,
            remote: vec![],
            contacts: std::mem::take(&mut payload.contacts),
            pairs: PairState {
                existing: vec![],
                origin: Some(origin),
            },
            invites: Default::default(),
            removed: Default::default(),
        };
        self.commit_pair_state(AccountState::Active(Box::new(local)), request).await?;
        // Authority can expire while the SQL worker commits.
        // The committed Active snapshot is established/non-discardable, but
        // cannot be exposed as successful activation on stale authority.
        if !self.local_authorized() {
            self.pair.current = None;
            self.close_auth();
            self.shared.network.block();
            self.shared.status.fetch_max((request.ticket << 2) | 2, Ordering::AcqRel);
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        if let Some(s) = &mut self.pair.current {
            s.phase = Some(super::PairPhase::Active);
        }
        Ok(())
    }
    async fn run(
        mut self,
        mut commands: mpsc::Receiver<Queued>,
        mut requests: watch::Receiver<Request>,
    ) {
        let initial = *requests.borrow_and_update();
        // Where the store keeps its writer lock for its whole life, nothing wrote the account
        // since `open` read it. On iOS the lock is released between operations, so there the
        // first lifecycle reads the account again like every later one.
        let result = self.lifecycle_from(initial, !cfg!(target_os = "ios")).await;
        let loaded = result.is_ok();
        self.complete(initial, result);
        if loaded {
            self.prune_remote().await;
            self.relays_load();
        }
        self.publish_attempt(None);
        self.publish_view();
        let mut expiry = tokio::time::interval(Duration::from_millis(100));
        let message_wake = self.services.clock.wake().unwrap_or_default();
        let network = self.shared.network.clone();
        loop {
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            let ticking = !self.messages.tick_held;
            #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
            let ticking = true;
            tokio::select! { biased;
                changed = requests.changed() => {
                    if changed.is_err() { break; }
                    let request = *requests.borrow_and_update();
                    // A new ticket ends the publication and the connect that are out, as it ends a `service` call.
                    if let Some(p) = self.publishing.take() {
                        self.publication_ended(p.attempt, p.reply, Err(unavailable(ErrorCode::StorageLocked)));
                    }
                    if let Some(c) = self.auth.connecting.take() {
                        let _ = c.reply.send(Err(unavailable(ErrorCode::StorageLocked)));
                    }
                    self.keeping = None;
                    let result = self.lifecycle(request).await;
                    let loaded = result.is_ok();
                    self.complete(request, result);
                    if loaded {
                        self.prune_remote().await;
                        self.relays_load();
                    }
                    self.publish_retry.reset();
                    self.publish_attempt(None);
                }
                // Coalesce overdue maintenance: a slow SQL turn must leave commands a ready window.
                _ = expiry.tick(), if ticking => { self.restrict_grants(); self.expire_pair(); self.poll_messages().await; expiry.reset(); }
                _ = message_wake.notified() => { self.restrict_grants(); self.expire_pair(); self.poll_messages().await; }
                Some(input)=self.pair.input.recv()=>{self.pair_input(input).await;}
                Some(input) = self.auth.input.recv() => { self.auth_input(input).await; }
                _ = until(self.next_publish), if self.publishing.is_none() => { self.publish_attempt(None); }
                command = commands.recv() => {
                    let Some(queued) = command else { break; };
                    if !matches!(queued.command, Command::Snapshot(_)) && queued.ticket != self.shared.requests.borrow().ticket {
                        queued.command.reject(unavailable(ErrorCode::StorageLocked));
                        continue;
                    }
                    match queued.command {
                        Command::Message(operation, reply) => {
                            // A queued message goes out at the next turn, not at the next tick.
                            use crate::message::service::MessageRequest as Asked;
                            let queued = matches!(operation, Asked::Send(..) | Asked::Group(_));
                            let result = self.message_request(operation).await;
                            if queued && result.is_ok() { message_wake.notify_one(); }
                            let _ = reply.send(result);
                        }
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MessageProofWriteStarts(reply)=>{let _=reply.send(Ok(self.message_proof_write_starts()));}
                        #[cfg(all(feature = "test-hooks", debug_assertions))]
                        Command::MessageWriteStarts(reply)=>{let _=reply.send(Ok(self.message_write_starts()));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MessageOutbox(key,reply)=>{let _=reply.send(Ok(self.message_outbox(key)));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MessageHoldScheduler(hold,reply)=>{self.message_hold_scheduler(hold);let _=reply.send(Ok(()));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MessageHoldTick(hold,reply)=>{self.messages.tick_held=hold;let _=reply.send(Ok(()));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MessagePause(response,reply)=>{let _=reply.send(Ok(self.message_pause(response)));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MessageAckPause(key,reply)=>{let _=reply.send(self.message_ack_pause(key));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MessageAttempt(key,receipt,mutation,reply)=>{self.message_attempt(key,receipt,mutation,reply).await;}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::Mls(test,reply)=>{let result=self.mls_test(test).await;let _=reply.send(result);}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::MailboxTest(test,reply)=>{let result=self.mailbox_test(test).await;let _=reply.send(result);}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::Group(test,reply)=>{let result=self.group_test_op(test).await;let _=reply.send(result);}
                        Command::MailboxSyncNow(reply)=>{let result=self.mailbox_sync_now().await;let _=reply.send(result);}
                        Command::MailboxBackground(reply)=>{let result=self.mailbox_background().await;let _=reply.send(result);}
                        Command::MailboxState(reply)=>{let result=self.mailbox_state().await;let _=reply.send(result);}
                        Command::SetMailbox(enabled,reply)=>{let result=self.set_mailbox(enabled).await;let _=reply.send(result);}
                        Command::MailboxFirstLinkShown(reply)=>{let result=self.mark_first_link_shown().await;let _=reply.send(result);}
                        Command::QueueState(reply)=>{let result=self.queue_state().await;let _=reply.send(result);}
                        Command::SetServiceSettings(settings,reply)=>{let result=self.set_service_settings(settings).await;let _=reply.send(result);}
                        Command::SetQueueMode(mode,reply)=>{let result=self.set_queue_mode(mode).await;let _=reply.send(result);}
                        Command::PushSetToken(platform,token,reply)=>{let result=self.push_set_token(platform,token).await;let _=reply.send(result);}
                        Command::PushSetEnabled(enabled,reply)=>{let result=self.push_set_enabled(enabled).await;let _=reply.send(result);}
                        Command::PushStatus(reply)=>{let result=self.push_status().await;let _=reply.send(result);}
                        Command::PushRenewDue(now,reply)=>{self.push_renew_due(now,reply).await;}
                        Command::Push(command)=>{self.push_command(command).await;}
                        Command::Retry(reply) => { let result = self.retry_open(); let _ = reply.send(result); }
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::PairTestStop(stop,reply)=>{self.pair.stop=Some(stop);self.pair.reached=None;let _=reply.send(Ok(()));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::PairTestBytes(reply)=>{let _=reply.send(Ok(self.pair.bytes));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::PairTestReached(reply)=>{let _=reply.send(Ok(self.pair.reached));}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::PairTestList(list,reply)=>{self.pair.list=Some(list);let _=reply.send(Ok(()));}
                        Command::DiscardPending(reply)=>{let result=self.discard_pending().await;let _=reply.send(result);}
                        Command::Erase(push_dir,reply)=>{
                            let result=self.erase(push_dir).await;
                            let begun=result.is_ok();
                            let _=reply.send(result);
                            if begun {break;}
                        }
                        Command::UnsentTexts(reply)=>{let result=self.unsent_texts().await;let _=reply.send(result);}
                        Command::PairBegin(direction,resume,reply)=>{let result=self.pair_begin(direction,resume).await;let _=reply.send(result);}
                        Command::PairScan(qr,reply)=>{let result=self.pair_scan(&qr).await;let _=reply.send(result);}
                        Command::PairConfirm(flow,matches,reply)=>{let result=self.pair_confirm(flow,matches).await;let _=reply.send(result);}
                        Command::PairApprove(flow,reply)=>{let result=self.pair_approve(flow).await;let _=reply.send(result);}
                        Command::PairCancel(flow,reply)=>{let result=self.pair_cancel(flow);let _=reply.send(result);}
                        Command::PairView(reply)=>{self.expire_pair();let result=self.ready().map(|_|self.pair_view());let _=reply.send(result);}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::PairFixtureSend(flow,bytes,reply)=>{let result=self.pair_fixture_send(flow,bytes).await;let _=reply.send(result);}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::PairFixtureReceived(flow,reply)=>{let result=self.pair_session(flow).map(|s|s.received.to_vec());let _=reply.send(result);}

                        Command::CreateInvite(name,single,reply) => {let result=self.create_invite(name,single).await;let _=reply.send(result);}
                        Command::AcceptInvite(input,alias,my_name,reply) => {let result=self.accept_invite(&input,alias,my_name).await;let _=reply.send(result);}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::IntroTestIssued(reply) => {let result=self.ready().and_then(|_|self.local()).map(|l|l.invites.len());let _=reply.send(result);}
                        #[cfg(all(feature="test-hooks",debug_assertions))]
                        Command::ContactTestAdd(peer,reply) => {let result=self.contact_test_add(peer).await;let _=reply.send(result);}
                        Command::Contacts(reply) => {let result=self.contact_views();let _=reply.send(result);}
                        Command::ConfirmSafety(peer,digest,reply) => {let result=self.confirm_safety(peer,digest).await;let _=reply.send(result);}
                        Command::DismissNewDevice(peer,shown,reply) => {let result=self.dismiss_new_device(peer,shown).await;let _=reply.send(result);}
                        Command::DismissGoneDevices(shown,reply) => {let result=self.dismiss_gone_devices(shown).await;let _=reply.send(result);}
                        Command::RenameContact(peer,name,reply) => {let result=self.rename_contacts(vec![(peer,name)]).await;let _=reply.send(result);}
                        Command::DeleteContact(peer,reply) => {let result=self.delete_contact(peer).await;let _=reply.send(result);}
                        Command::Connect(peer,reply) => {self.auth.connects.push_back(super::connection::Connecting::new(peer,queued.ticket,reply));}
                        Command::Prepare(reply) => { let result = self.prepare().await; let _ = reply.send(result); }
                        Command::Begin(reply) => { let result = self.begin(); let _ = reply.send(result); }
                        Command::Confirm(flow, answers, reply) => { let result = self.confirm(flow, &answers).await; let _ = reply.send(result); }
                        Command::Cancel(flow, reply) => { let result = self.cancel(flow); let _ = reply.send(result); }
                        Command::Recover(words, confirmed, reply) => { let result = self.recover(&words, confirmed).await; let _ = reply.send(result); }
                        Command::Snapshot(reply) => { let _ = reply.send(Ok(self.snapshot_view())); }
                        command @ (Command::Refresh(..) | Command::Nudge(_) | Command::Revoke(..) | Command::Resolve(..)) => {
                            self.publish_queue.push_back(Queued { ticket: queued.ticket, command });
                        }
                        Command::ResolveRemote(peer, hash, reply) => { let result = self.confirm_remote(peer, hash).await; let _ = reply.send(result); }
                        Command::RepublishAccepted(hash, reply) => { let result = self.republish_accepted_record(hash).await; let _ = reply.send(result); }
                    }
                }
                // Below commands, so a stream of address changes cannot starve them. A new address may reach the record network that the old one did not.
                // Held while a publication is out, so the attempt it schedules follows that one.
                _ = network.address_changed(), if self.publishing.is_none() => {
                    self.messages.group.network_changed();
                    if !self.observed() {
                        self.publish_retry.reset();
                        self.schedule_publish(Duration::ZERO);
                    }
                }
                // Below everything else: a long catch-up is many short turns.
                _ = until(self.messages.group.turn_at) => { self.poll_group().await; }
            }
            self.next_publication().await;
            self.next_connect();
            self.tend_record();
            self.publish_view();
        }
        self.pair.current=None;
        self.auth.cancel.cancel();
        self.close_auth();
        let _ = self.store.suspend().await;
    }
    fn current(&self, request: Request) -> bool {
        self.shared.requests.borrow().ticket == request.ticket
    }
    fn complete(&mut self, request: Request, result: Result<(), CoreError>) {
        if self.current(request) {
            self.lock_error = result.as_ref().err().map(|error| error.code);
        }
        // Reopen the network gate before the status reads completed: a native caller may start
        // the network as soon as it reads 0.
        if result.is_ok()
            && !request.suspend
            && !self.shared.network.desired_suspend()
            && self.current(request)
        {
            self.shared.network.release(request.ticket);
        }
        let status = if result.is_ok() { 1 } else { 2 };
        self.shared
            .status
            .fetch_max((request.ticket << 2) | status, Ordering::AcqRel);
    }
    async fn restore(&mut self, request: Request) -> Result<(), CoreError> {
        if let Some(state) = &self.state {
            let key = iroh::SecretKey::from_bytes(state.device().transport().as_bytes());
            tokio::time::timeout(
                Duration::from_secs(2),
                self.shared.network.install_key(key, false, request.ticket),
            )
            .await
            .map_err(|_| unavailable(ErrorCode::NetworkTimeout))??;
        }
        Ok(())
    }
    async fn lifecycle(&mut self, request: Request) -> Result<(), CoreError> {
        self.lifecycle_from(request, false).await
    }
    /// `opened`: `self.state` is the account `open` read, and no write has reached the store
    /// since (this process's writes wait for this lifecycle, and the store's lock keeps other
    /// processes out), so it is not read again.
    async fn lifecycle_from(&mut self, request: Request, opened: bool) -> Result<(), CoreError> {
        self.pair.current=None;
        self.auth.cancel.cancel();
        self.close_auth();
        self.prune_strangers();
        self.auth.cancel = tokio_util::sync::CancellationToken::new();
        if self.creation.take().is_some() {
            self.revision += 1;
        }
        // The caller already gated all new operations. Drain only for a bounded
        // time; pending/failure stays closed. Store locks never cross an await.
        let stopped =
            tokio::time::timeout(Duration::from_secs(2), self.shared.network.quiesce()).await;
        if !self.current(request) { return Err(unavailable(ErrorCode::StorageLocked)); }
        self.store.suspend().await?;
        if !self.current(request) { return Err(unavailable(ErrorCode::StorageLocked)); }
        if request.suspend {
            return stopped.map_err(|_| unavailable(ErrorCode::NetworkTimeout))?;
        }
        stopped.map_err(|_| unavailable(ErrorCode::NetworkTimeout))??;
        if !self.current(request) {
            return Err(unavailable(ErrorCode::Busy));
        }
        self.store.resume().await?;
        if !self.current(request) { return Err(unavailable(ErrorCode::StorageLocked)); }
        if self.cleanup_pending{return Err(unavailable(ErrorCode::StorageLocked));}
        if !opened {
            let loaded = self
                .store
                .load_account().await
                .and_then(|state| state.as_ref().map(AccountState::decode).transpose());
            match loaded {
                Ok(state) => {
                    if !self.current(request) { return Err(unavailable(ErrorCode::StorageLocked)); }
                    if let Some(AccountState::Active(local)) = &state {
                        self.revision = self.revision.max(local.revision);
                    }
                    self.state = state;
                }
                Err(error) => {
                    if self.current(request) { self.store.suspend().await?; }
                    return Err(error);
                }
            }
        }
        self.reset_unlaunched(request).await?;
        self.restore_message_scheduler(request).await?;
        self.load_service_settings(request).await?;
        let result = self.restore(request).await;
        if result.is_err() && self.current(request) {
            self.store.suspend().await?;
        }
        result?;
        if !self.current(request) { return Err(unavailable(ErrorCode::StorageLocked)); }
        Ok(())
    }
    async fn prepare(&mut self) -> Result<CandidateInfo, CoreError> {
        let request = self.ready()?;
        self.allow_setup()?;
        if self.creation.is_some() {
            return Err(unavailable(ErrorCode::Busy));
        }
        if self.state.is_none() {
            let state = AccountState::Candidate(derive_device(random_secret()?)?);
            self.ensure_ready(request)?;
            self.persist(&state, request).await?;
            self.state = Some(state);
            self.revision += 1;
        }
        self.ensure_ready(request)?;
        let device = self.state.as_ref().unwrap().device();
        let candidate = CandidateInfo {
            installation_id: device.installation_id(),
            endpoint_id: iroh::SecretKey::from_bytes(device.transport().as_bytes())
                .public()
                .to_string(),
        };
        let key = iroh::SecretKey::from_bytes(device.transport().as_bytes());
        self.shared.network.install_key(key, true, self.shared.network.block()).await?;
        self.ensure_ready(request)?;
        Ok(candidate)
    }
    fn ready(&self) -> Result<Request, CoreError> {
        let request = *self.shared.requests.borrow();
        if self.cleanup_pending
            || request.suspend
            || self.shared.network.desired_suspend()
            || self.shared.status.load(Ordering::Acquire) != (request.ticket << 2) | 1
        {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        Ok(request)
    }
    fn ensure_ready(&self, request: Request) -> Result<(), CoreError> {
        if self.ready()?.ticket != request.ticket {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        Ok(())
    }
    fn allow_setup(&self) -> Result<(), CoreError> {
        if matches!(self.state, Some(AccountState::Active(_) | AccountState::CandidatePinned(_) | AccountState::PendingImport(_))) {
            return Err(CoreError::new(
                ErrorCode::AccountExists,
                "Account already exists; use a separate empty storage folder for recovery",
            ));
        }
        Ok(())
    }
    fn begin(&mut self) -> Result<RecoveryDisplay, CoreError> {
        let request = self.ready()?;
        self.allow_setup()?;
        let (creation, display) = Creation::begin()?;
        self.ensure_ready(request)?;
        self.creation = Some(creation);
        self.revision += 1;
        Ok(display)
    }
    fn cancel(&mut self, flow: FlowId) -> Result<(), CoreError> {
        self.ready()?;
        self.allow_setup()?;
        if self.creation.as_ref().map(|c| c.flow) != Some(flow) {
            return Err(unavailable(ErrorCode::InvalidRecovery));
        }
        self.creation = None;
        self.revision += 1;
        Ok(())
    }
    async fn confirm(&mut self, flow: FlowId, answers: &[String; 3]) -> Result<(), CoreError> {
        let request = self.ready()?;
        self.allow_setup()?;
        if !self
            .creation
            .as_ref()
            .is_some_and(|c| c.matches(flow, answers))
        {
            return Err(unavailable(ErrorCode::InvalidRecovery));
        }
        let creation = self.creation.take().unwrap();
        let local =
            recovery::local_account(creation.keys, PublishIntent::LocalCreate, self.revision + 1)?;
        self.establish(local, request).await
    }
    async fn recover(&mut self, words: &str, confirmed: bool) -> Result<(), CoreError> {
        let request = self.ready()?;
        self.allow_setup()?;
        if !confirmed {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let local = recovery::recover(words, self.revision + 1)?;
        self.establish(local, request).await
    }
    async fn establish(
        &mut self,
        local: super::storage::schema::LocalAccount,
        request: Request,
    ) -> Result<(), CoreError> {
        self.ensure_ready(request)?;
        let state = AccountState::Active(Box::new(local));
        self.persist(&state, request).await?;
        let AccountState::Active(local) = &state else {
            unreachable!()
        };
        self.revision = local.revision;
        self.state = Some(state);
        self.creation = None;
        self.ensure_ready(request)?;
        let device = self.state.as_ref().unwrap().device();
        self.shared
            .network
            .install_key(iroh::SecretKey::from_bytes(device.transport().as_bytes()), true, self.shared.network.block())
            .await?;
        self.ensure_ready(request)?;
        // The new account's first attempt runs before this command answers.
        self.publish_retry.start(self.services.clock.unix_seconds());
        let result = self.publication(Action::Refresh).await;
        self.attempt_ended(&result);
        Ok(())
    }
    async fn persist(&mut self, state: &AccountState, request: Request) -> Result<(), CoreError> {
        self.ensure_ready(request)?;
        // Observed/proposed authority changes invalidate off-actor proofs before
        // the SQL await, including record publication, revocation and pair state.
        self.restrict_message_acquisitions(match state {
            AccountState::Active(local) => Some(local),
            _ => None,
        });
        if let Err(error) = self.store.commit_account(state.encode()).await {
            // An error can follow atomic replacement. Do not trust the old
            // in-memory state or permit another setup to overwrite the new one.
            // A new suspend/resume cycle must reload and validate the actual disk.
            self.close_auth();
            if self.current(request) {
                let ticket = self.shared.network.block();
                self.store.invalidate(ticket);
                self.lock_error = Some(error.code);
                self.shared.status.fetch_max((request.ticket << 2) | 2, Ordering::AcqRel);
            }
            return Err(error);
        }
        self.relays_committed(state);
        self.ensure_ready(request)
    }
    fn local(&self) -> Result<&super::storage::schema::LocalAccount, CoreError> {
        match &self.state {
            Some(AccountState::Active(local)) => Ok(local),
            _ => Err(unavailable(ErrorCode::AccountRestricted)),
        }
    }
    /// Starts one publish-or-lookup of my record (`start_publication`), or a lookup of the list a
    /// pending import waits for; how it ends sets when the next attempt runs (`PublishRetry`) and
    /// goes to `reply`. Without either the next look is a steady delay away.
    fn publish_attempt(&mut self, reply: Option<oneshot::Sender<Result<(), CoreError>>>) {
        let open = self.ready().and_then(|_| match &self.state {
            Some(AccountState::PendingImport(p)) => p.awaited().map(|_| ()),
            _ => self.local().map(|_| ()),
        });
        if let Err(error) = open {
            self.schedule_publish(Duration::from_secs(publish_retry::STEADY_DELAY_S));
            return self.publication_ended(false, reply, Err(error));
        }
        self.publish_retry.start(self.services.clock.unix_seconds());
        self.start_publication(Action::Refresh, true, reply);
    }
    fn attempt_ended(&mut self, result: &Result<(), CoreError>) {
        let (state, pending) = self.local().map_or((PublicationState::LocalBlocked, 0), |l| {
            (l.records.state, l.records.pending.len())
        });
        let attempt = match (&self.state, result) {
            // The list was found without this device: look again soon, as after a put.
            (Some(AccountState::PendingImport(_)), Err(e)) if e.code == ErrorCode::AccountRestricted => {
                publish_retry::Attempt::Published
            }
            _ => match publish_retry::attempt_of(result, state, pending) {
                // My record is fine, but the lookup did not get a stored receipt into it.
                publish_retry::Attempt::Observed if self.receipt_waits() => {
                    if result.is_ok() {
                        publish_retry::Attempt::Published
                    } else {
                        publish_retry::Attempt::Unanswered
                    }
                }
                attempt => attempt,
            },
        };
        self.publish_retry.import = matches!(self.state, Some(AccountState::PendingImport(_)));
        match self.publish_retry.finish(
            attempt,
            self.services.clock.unix_seconds(),
            tokio::time::Instant::now(),
            publish_retry::keep_alive_delay(),
        ) {
            Some(delay) => self.schedule_publish(delay),
            None => self.next_publish = None,
        }
    }
    fn observed(&self) -> bool {
        self.local().is_ok_and(|l| {
            l.records.state == PublicationState::Observed && l.records.pending.is_empty()
        }) && !self.receipt_waits()
    }
    /// A resume: tries now, or once `NUDGE_MIN_GAP` after the last attempt ended, whichever is
    /// later; on an observed account only the lookup rests of contacts end. A desktop's focus churn
    /// adds no attempt.
    fn nudge(&mut self, reply: oneshot::Sender<Result<(), CoreError>>) {
        self.end_lookup_rests(publish_retry::NUDGE_MIN_GAP);
        if self.observed() {
            let _ = reply.send(Ok(()));
            return;
        }
        self.publish_retry.reset();
        let now = tokio::time::Instant::now();
        match self.publish_retry.nudge_not_before() {
            Some(at) if at > now => {
                if self.next_publish.is_none_or(|next| at < next) {
                    self.schedule_publish(at - now);
                }
                let _ = reply.send(Ok(()));
            }
            _ => self.publish_attempt(Some(reply)),
        }
    }
    fn schedule_publish(&mut self, delay: Duration) {
        self.next_publish = Some(tokio::time::Instant::now() + delay);
        self.next_publish_at = self
            .services
            .clock
            .unix_seconds()
            .saturating_add(delay.as_secs());
    }
    /// After every turn, from my record as it stands: an observed one has no attempt ahead and
    /// is put again when due (`keep_alive`). Any other has its next attempt at most a minute
    /// away, as the 60 s tick had it, or `KEEP_ALIVE_S` in conflict and after refused renewals.
    /// That covers a record a command took out of observed (a revoke, a resolve, a pair flow) whose
    /// confirming lookup no attempt has scheduled.
    fn tend_record(&mut self) {
        if self.publishing.is_some() {
            return;
        }
        if self.observed() {
            self.next_publish = None;
            return self.keep_alive();
        }
        let quiet = self.local().is_ok_and(|l| {
            l.records.state == PublicationState::Conflict
                || l.records.pending.is_empty() && self.publish_retry.is_quiet()
        });
        let longest = Duration::from_secs(if quiet {
            publish_retry::KEEP_ALIVE_S
        } else {
            publish_retry::STEADY_DELAY_S
        });
        if self
            .next_publish
            .is_none_or(|at| at > tokio::time::Instant::now() + longest)
        {
            self.schedule_publish(longest);
        }
    }
    /// Puts my accepted record again once it is due (`PublishRetry::keep_alive`), in a spawned
    /// task whose result comes back as `Input::KeepAlive`. A record due for renewal, or one this
    /// device may not put as it stands, gets an attempt that looks it up instead. Either way the
    /// next one is due about an hour on, so a put that keeps failing while lookups find the
    /// record cannot loop.
    fn keep_alive(&mut self) {
        if self.keeping.is_some() {
            return;
        }
        let Some(hash) = self.local().ok().and_then(|l| l.records.accepted.as_ref()).map(|a| a.hash)
        else {
            return;
        };
        let now = self.services.clock.unix_seconds();
        if !self
            .publish_retry
            .keep_alive(hash, now, publish_retry::keep_alive_delay)
        {
            return;
        }
        let (Ok(request), Ok(local)) = (self.ready(), self.local()) else {
            return;
        };
        let Some(accepted) = &local.records.accepted else {
            return;
        };
        let lookup = now
            >= accepted.record.issued_at.saturating_add(super::publication::RENEW_AFTER_SECONDS)
            || !Self::local_authorized_at(local, now)
            || !local.records.can_publish(&accepted.record, local);
        let packet = accepted.packet.clone();
        if lookup {
            return self.publish_attempt(None);
        }
        let Ok(backend) = self.services.backend() else {
            return;
        };
        let cancel = self.auth.cancel.child_token();
        let input = self.auth.send.clone();
        tokio::spawn(async move {
            let result = tokio::select! {biased;
                _ = cancel.cancelled() => Err(unavailable(ErrorCode::StorageLocked)),
                put = tokio::time::timeout(Duration::from_secs(10), backend.publish(&packet)) =>
                    put.unwrap_or_else(|_| Err(unavailable(ErrorCode::RecordUnavailable))),
            };
            let _ = input
                .send(super::connection::Input::KeepAlive(request.ticket, result))
                .await;
        });
        self.keeping = Some(request.ticket);
    }
    /// The keep-alive put of my record came back. Refused (the network holds a newer or another
    /// record) or unanswered: the attempt that looks my record up runs now, unless one is out.
    fn kept_alive(&mut self, ticket: u64, result: Result<(), CoreError>) {
        if self.keeping != Some(ticket) {
            return;
        }
        self.keeping = None;
        if result.is_err() && self.publishing.is_none() {
            self.publish_retry.reset();
            self.publish_attempt(None);
        }
    }
    async fn service<T>(
        &self,
        request: Request,
        future: super::RecordFuture<'_, T>,
    ) -> Result<T, CoreError> {
        let mut lifecycle = self.shared.requests.subscribe();
        self.ensure_ready(request)?;
        tokio::select! { biased;
            _ = lifecycle.changed() => Err(unavailable(ErrorCode::StorageLocked)),
            result = tokio::time::timeout(Duration::from_secs(10), future) => {
                self.ensure_ready(request)?;
                result.map_err(|_| unavailable(ErrorCode::RecordUnavailable))?
            }
        }
    }
    async fn commit_records(&mut self, mut records: RecordState, request: Request) -> Result<(), CoreError> {
        self.ensure_ready(request)?;
        let old = self.local()?;
        records.mark_left_out(&old.records, old, self.services.clock.unix_seconds());
        let old_accepted = old.records.accepted.as_ref().map(|r| r.hash);
        if self.local()?.records.encode() == records.encode() {
            // Nothing to store; only what is kept in memory may differ.
            if let Some(AccountState::Active(local)) = &mut self.state {
                local.records = records;
            }
            return Ok(());
        }
        let revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| unavailable(ErrorCode::StorageFull))?;
        let mut state = self.copy_state().unwrap();
        let AccountState::Active(local) = &mut state else {
            unreachable!()
        };
        if let (Some(old), Some(new)) = (&local.records.accepted, &records.accepted)
            && old.hash != new.hash
        {
            for t in &mut local.pairs.existing {
                t.carry(old, new);
            }
        }
        local.records = records;
        for t in &mut local.pairs.existing {
            if t.stage == super::pair::transaction::Stage::PublishPending
                && local.records.accepted.as_ref().is_some_and(|a|Some(a.hash)==t.publication)
            {t.stage=super::pair::transaction::Stage::Observed;}
        }
        local.revision = revision;
        let result = self.persist(&state, request).await;
        if result.is_ok() {
            self.state = Some(state);
            self.revision = revision;
        }
        self.restrict_grants();
        if result.is_ok() && old_accepted.is_none() && self.local()?.records.accepted.is_some() {
            // My record's first observation: introductions waiting to dial go now.
            let now = self.schedule_now();
            self.messages.intro.due_all(now);
        }
        if result.is_ok()
            && self.local()?.records.conflict.is_none()
            && self.local()?.records.state != PublicationState::Conflict
            && let Some(record) = &self.local()?.records.accepted
            && Some(record.hash) != old_accepted
        {
            self.auth
                .registry
                .sync_record(record, self.auth.cancel.child_token());
            self.hand_over(record);
        }
        result
    }
    async fn ensure_packet_time(
        &mut self,
        signed: &super::publication::SignedRecord,
        request: Request,
    ) -> Result<(), CoreError> {
        self.ensure_ready(request)?;
        let local = self.local()?;
        if !local.records.can_publish(&signed.record, local) {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let now = self.services.clock.unix_seconds();
        if !signed.current(now) || signed.record.is_expired(now) {
            let mut records = self.local()?.records.clone();
            records.state = PublicationState::LocalBlocked;
            self.commit_records(records, request).await?;
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        Ok(())
    }
    fn accepted_republish_packet(
        &self,
        accepted_hash: [u8; 32],
    ) -> Result<&pkarr::SignedPacket, CoreError> {
        self.ready()?;
        let local = self.local()?;
        let records = &local.records;
        let accepted = records.accepted.as_ref()
            .ok_or_else(|| unavailable(ErrorCode::AccountRestricted))?;
        if accepted.hash != accepted_hash {
            return Err(unavailable(ErrorCode::RecordConflict));
        }
        let now = self.services.clock.unix_seconds();
        if records.state != PublicationState::Conflict
            || !records.pending.is_empty()
            || accepted.seq < records.observed_seq
            || accepted.seq < records.allocated_seq
            || !accepted.current(now)
            || accepted.record.is_expired(now)
            || !records.can_publish(&accepted.record, local)
            || records.conflict.as_ref().is_none_or(|conflict| {
                conflict.seq >= accepted.seq
                    || conflict.record.generation != accepted.record.generation
                    || conflict.record.devices != accepted.record.devices
            })
            // Keep the stored expected-account signature/shape rules at this boundary.
            || !super::publication::SignedRecord::new(accepted.packet.clone(), local.keys.peer_id())
                .is_ok_and(|verified| {
                    verified.hash == accepted.hash
                        && verified.seq == accepted.seq
                        && verified.record == accepted.record
                })
        {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        Ok(&accepted.packet)
    }
    async fn republish_accepted_record(&mut self, accepted_hash: [u8; 32]) -> Result<(), CoreError> {
        let request = self.ready()?;
        let packet = self.accepted_republish_packet(accepted_hash)?.clone();
        let backend = self.services.backend()?;
        self.ensure_ready(request)?;
        self.accepted_republish_packet(accepted_hash)?;
        let result = self.service(request, backend.publish(&packet)).await;
        self.ensure_ready(request)?;
        let eligible = self.accepted_republish_packet(accepted_hash).map(|_| ());
        // Backend failures retain their codes; even a successful ACK grants no authority.
        result?;
        eligible
    }
    /// A publication of `action` that waits for its lookup here, for callers that go on from its
    /// result (`establish`, the pair flows). The rest start one (`start_publication`).
    async fn publication(&mut self, action: Action) -> Result<(), CoreError> {
        let request = self.ready()?;
        let peer = self.publishable(action)?.keys.peer_id();
        let backend = self.services.backend()?;
        let lookup = self.service(request, backend.lookup(peer)).await;
        let result = self.reconcile_publication(action, request, lookup).await;
        if result.is_ok() {
            self.stage_waiting(request).await;
        }
        result
    }
    /// Checks a publication of `action` against my records as they are now.
    fn publishable(&self, action: Action) -> Result<&LocalAccount, CoreError> {
        let local = self.local()?;
        if local.records.removed(local) {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        if matches!(action, Action::Revoke(target) if target == local.device.installation_id()) {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        if matches!(action, Action::Confirm(hash) if local.records.conflict.as_ref().map(|r| r.hash) != Some(hash))
        {
            return Err(unavailable(ErrorCode::RecordConflict));
        }
        Ok(local)
    }
    /// Starts a publication of `action`: checks it, looks my record up in a spawned task
    /// (Ruling 17) whose result comes back as `Input::PublicationLookup`, and leaves the rest to
    /// `publication_lookup`. `reply` gets how it ends.
    fn start_publication(
        &mut self,
        action: Action,
        attempt: bool,
        reply: Option<oneshot::Sender<Result<(), CoreError>>>,
    ) {
        let checked = self.ready().and_then(|request| {
            let peer = match &self.state {
                Some(AccountState::PendingImport(p)) if matches!(action, Action::Refresh) => p.awaited()?,
                _ => self.publishable(action)?.keys.peer_id(),
            };
            Ok((request, peer, self.services.backend()?))
        });
        let (request, peer, backend) = match checked {
            Ok(checked) => checked,
            Err(error) => return self.publication_ended(attempt, reply, Err(error)),
        };
        let cancel = self.auth.cancel.child_token();
        let input = self.auth.send.clone();
        tokio::spawn(async move {
            let lookup = tokio::select! {biased;
                _ = cancel.cancelled() => Err(unavailable(ErrorCode::StorageLocked)),
                lookup = tokio::time::timeout(Duration::from_secs(10), backend.lookup(peer)) =>
                    lookup.unwrap_or_else(|_| Err(unavailable(ErrorCode::RecordUnavailable))),
            };
            let _ = input
                .send(super::connection::Input::PublicationLookup(request.ticket, lookup))
                .await;
        });
        self.publishing = Some(Publishing { action, request, attempt, reply });
    }
    /// The lookup of the publication that is out came back. One a new ticket already ended
    /// (`run`) is dropped.
    async fn publication_lookup(&mut self, ticket: u64, lookup: Result<super::Lookup, CoreError>) {
        let Some(p) = self.publishing.take_if(|p| p.request.ticket == ticket) else {
            return;
        };
        let result = if matches!(self.state, Some(AccountState::PendingImport(_))) {
            self.refresh_import(p.request, lookup.clone()).await
        } else {
            self.reconcile_publication(p.action, p.request, lookup.clone()).await
        };
        let confirmed = result.is_ok();
        self.publication_ended(p.attempt, p.reply, result);
        if confirmed && self.stage_waiting(p.request).await {
            // A person waits for the new list, and the lookup it is made from has just come back.
            let put = self.reconcile_publication(Action::Refresh, p.request, lookup).await;
            self.attempt_ended(&put);
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.pair_view().is_some_and(|v| v.phase == super::PairPhase::Observed) {
            let _ = self.pair_checkpoint(super::PairTestStop::EAfterPublish);
        }
    }
    fn publication_ended(
        &mut self,
        attempt: bool,
        reply: Option<oneshot::Sender<Result<(), CoreError>>>,
        result: Result<(), CoreError>,
    ) {
        if attempt {
            self.attempt_ended(&result);
        }
        if let Some(reply) = reply {
            let _ = reply.send(result);
        }
    }
    /// Runs the publication commands that wait, oldest first, until one has its lookup out.
    async fn next_publication(&mut self) {
        while self.publishing.is_none()
            && let Some(queued) = self.publish_queue.pop_front()
        {
            if queued.ticket != self.shared.requests.borrow().ticket {
                queued.command.reject(unavailable(ErrorCode::StorageLocked));
                continue;
            }
            match queued.command {
                Command::Refresh(peer, reply) => {
                    if matches!(&self.state,Some(AccountState::PendingImport(p)) if p.pin.peer==peer)
                        || self.local().is_ok_and(|local| local.keys.peer_id() == peer)
                    {
                        self.publish_retry.reset();
                        self.publish_attempt(Some(reply));
                    } else {
                        // Another account's record, answered by `remote_lookup`.
                        let ticket = self.ready().and_then(|r| self.local().map(|_| r.ticket));
                        match ticket.and_then(|ticket| Ok((ticket, self.services.backend()?))) {
                            Ok((ticket, backend)) => self.start_remote_lookup(
                                ticket,
                                backend,
                                peer,
                                super::connection::LookupFor::Refresh(reply),
                            ),
                            Err(error) => {
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                }
                Command::Nudge(reply) => self.nudge(reply),
                Command::Revoke(target, reply) => {
                    self.start_publication(Action::Revoke(target), false, Some(reply))
                }
                Command::Resolve(hash, reply) => {
                    self.start_publication(Action::Confirm(hash), false, Some(reply))
                }
                _ => unreachable!("only publication commands wait"),
            }
        }
    }
    /// The rest of a publication of `action` once its lookup came back. Other commands may have
    /// run while the lookup was out, so `publishable` checks it again.
    async fn reconcile_publication(
        &mut self,
        action: Action,
        request: Request,
        lookup: Result<super::Lookup, CoreError>,
    ) -> Result<(), CoreError> {
        self.ensure_ready(request)?;
        let now = self.services.clock.unix_seconds();
        let mut records = self.local()?.records.clone();
        records.unconfirm();
        if matches!(action, Action::Refresh) {
            records.drop_old_conflict(self.local()?, now)?;
        }
        self.commit_records(records, request).await?;
        let local = self.publishable(action)?;
        let peer = local.keys.peer_id();
        let history = matches!(&lookup, Ok(super::Lookup::Found(packet))
            if super::publication::SignedRecord::new(packet.clone(), peer)
                .is_ok_and(|found| local.records.is_history(&found)));
        let lookup = match action {
            // History says no more than a lookup that finds nothing (M3 5.1).
            Action::Refresh if history => Ok(super::Lookup::CompletedAbsent),
            // It is no fresh base for a change to the list.
            Action::Revoke(_) if history && local.records.conflict.is_none() => {
                return Err(unavailable(ErrorCode::RecordUnavailable));
            }
            _ => lookup,
        };
        if matches!(action, Action::Refresh)
            && matches!(lookup, Ok(super::Lookup::CompletedAbsent))
            && local.records.pending.is_empty()
            && Self::local_authorized_at(local, now)
            && let Some(accepted) = &local.records.accepted
            && now < accepted.record.issued_at.saturating_add(super::publication::RENEW_AFTER_SECONDS)
            && local.records.can_publish(&accepted.record, local)
        {
            // A completed lookup that finds nothing is no proof the record is gone (M3 5.1): the
            // accepted packet is put again, as the keep-alive puts it, not renewed at a new seq.
            // A refused or unanswered put ends as an unanswered lookup does.
            let (packet, hash) = (accepted.packet.clone(), accepted.hash);
            let backend = self.services.backend()?;
            let put = self.service(request, backend.publish(&packet)).await;
            let mut records = self.local()?.records.clone();
            records.state = if put.is_ok() {
                PublicationState::Observed
            } else {
                PublicationState::LocalBlocked
            };
            self.commit_records(records, request).await?;
            if put.is_err() {
                return Err(unavailable(ErrorCode::RecordUnavailable));
            }
            self.publish_retry
                .kept(hash, now, publish_retry::keep_alive_delay());
            return Ok(());
        }
        // Before the new list may count as found: a device that has the notice has nothing to ask about it.
        // A new revoke does not wait for the notice of the last one.
        let revokes = matches!(action, Action::Revoke(_));
        if !revokes {
            self.notify_revoked(request).await?;
        }
        let mut records = self.local()?.records.clone();
        let result = match lookup {
            Ok(lookup) => records.reconcile(
                lookup,
                self.local()?,
                self.services.clock.unix_seconds(),
                action,
            ),
            Err(error) => {
                if records.conflict.is_none() && records.state != PublicationState::Conflict {
                    records.state = PublicationState::LocalBlocked;
                }
                Err(error)
            }
        };
        // Capture once, in the same durable transaction as the new tombstone.
        // Existing/uncaptured intents never resample the live registry on retry.
        for intent in &mut records.pending {
            if let Some(nonce) = intent.revoke_nonce
                && !self
                    .local()?
                    .records
                    .tombstones
                    .iter()
                    .any(|t| t.nonce == nonce)
            {
                let revoke = records
                    .tombstones
                    .iter()
                    .find(|t| t.nonce == nonce)
                    .unwrap();
                intent.recipients = Some(
                    self.auth
                        .registry
                        .capture(revoke, self.services.clock.unix_seconds())?,
                );
            }
        }
        // Only a device that is connected is told. A dial to one that is off reaches nobody, and would
        // hold up a suspend that follows. The commit closes its session and forgets its relay.
        let leaving = match action {
            Action::Revoke(target)
                if self.auth.registry.0.lock().unwrap().iter().any(|s| s.grant.installation == target) =>
            {
                Some((target, self.auth.relays.clone()))
            }
            _ => None,
        };
        // Includes observed floors and conflicting signed evidence on Err.
        self.commit_records(records, request).await?;
        result?;
        if let Some((target, relays)) = leaving {
            self.tell_revoked(target, &relays);
        }
        if revokes {
            self.notify_revoked(request).await?;
        }
        let backend = self.services.backend()?;
        let pending = self.local()?.records.pending.clone();
        for intent in pending {
            if intent.status == PacketStatus::Held {
                continue;
            }
            // Only the exact committed packet can be retried at its sequence.
            self.ensure_packet_time(&intent.signed, request).await?;
            if let Err(error) = self
                .service(request, backend.publish(&intent.signed.packet))
                .await
            {
                if error.code == ErrorCode::RecordConflict {
                    let mut records = self.local()?.records.clone();
                    for pending in &mut records.pending {
                        pending.status = PacketStatus::Held;
                    }
                    records.state = PublicationState::Conflict;
                    // Only renewals refused: the network has a newer list, or did until lately. Look
                    // again soon, once. Till a lookup finds it the accepted record counts.
                    let dropped = records.drop_refused_renewals();
                    self.commit_records(records, request).await?;
                    if dropped {
                        self.publish_retry.refused();
                        return Err(unavailable(ErrorCode::RecordUnavailable));
                    }
                }
                return Err(error);
            }
            self.hand_over(&intent.signed);
            let now = self.services.clock.unix_seconds();
            self.publish_retry
                .kept(intent.signed.hash, now, publish_retry::keep_alive_delay());
        }
        // A publish ACK is deliberately not an observation or completion.
        Ok(())
    }
    /// Tells the own devices that were connected at a revoke of it, before its list is put. One that does
    /// not answer holds nothing up: the list goes out, and the notice is tried again until a lookup finds
    /// that. After that the device learns of the revoke by the list, as one that was off does (M3 5.1).
    async fn notify_revoked(&mut self, request: Request) -> Result<(), CoreError> {
        let Some(notifier) = self.services.notifier.clone() else { return Ok(()) };
        for intent in self.local()?.records.pending.clone() {
            if intent.status != PacketStatus::AwaitingNotification {
                continue;
            }
            let mut tombstones = self.local()?.records.tombstones.iter();
            let revoke = tombstones
                .find(|t| Some(t.nonce) == intent.revoke_nonce)
                .cloned()
                .ok_or_else(|| unavailable(ErrorCode::StorageCorrupt))?;
            let recipients = intent.recipients.unwrap_or_default();
            self.auth.registry.1.lock().unwrap().insert(revoke.nonce, recipients);
            let told = self.service(request, notifier.notify(&revoke)).await;
            self.auth.registry.1.lock().unwrap().remove(&revoke.nonce);
            self.ensure_ready(request)?;
            if told.is_ok() {
                let mut records = self.local()?.records.clone();
                let mut pending = records.pending.iter_mut();
                pending.find(|p| p.signed.hash == intent.signed.hash).unwrap().status = PacketStatus::Ready;
                self.commit_records(records, request).await?;
            }
        }
        Ok(())
    }
    /// Shows `target`, which this device just revoked and blocked, the list without it, once and on a dial
    /// of its own. The notice and the put that follow may take 10 s each, and the actor takes no dial of
    /// that device meanwhile. Nothing waits for how this ends: the device asks by itself too.
    fn tell_revoked(
        &self,
        target: InstallationId,
        relays: &std::collections::BTreeMap<iroh::EndpointId, iroh::RelayUrl>,
    ) {
        let Some(AccountState::Active(local)) = self.copy_state() else { return };
        let transport = local.records.tombstones.iter().find(|t| t.target_installation == target);
        let id = transport.and_then(|t| iroh::EndpointId::from_bytes(&t.target_transport).ok());
        let (Some(id), Some(record)) = (id, local.records.accepted.clone()) else { return };
        let to = relays.get(&id).cloned().into_iter();
        let to = to.fold(iroh::EndpointAddr::from(id), iroh::EndpointAddr::with_relay_url);
        let network = self.shared.network.clone();
        let clock = self.services.clock.clone();
        let cancel = self.auth.cancel.child_token();
        tokio::spawn(async move {
            let work = async {
                let conn = network.dial_account(to).await?;
                let (own, mut shown) = (local.keys.peer_id(), None);
                // It never gives a grant to a device that is out.
                let refused =
                    super::auth::authenticate(conn.clone(), own, &local, &record, &*clock, &mut shown, None, None);
                let refused = refused.await.map(|_| ());
                conn.close(0u32.into(), b"account authentication failed");
                refused
            };
            tokio::select! {biased;
                _ = cancel.cancelled() => {},
                _ = tokio::time::timeout(Duration::from_secs(10), work) => {},
            }
        });
    }
    fn retry_open(&mut self) -> Result<u64, CoreError> {
        let previous = *self.shared.requests.borrow();
        if self.cleanup_pending || previous.suspend || self.shared.network.desired_suspend() {
            return Err(unavailable(ErrorCode::StorageLocked));
        }
        if self.ready().is_ok() { return Ok(previous.ticket); }
        let ticket = self.shared.network.block();
        let accepted = self.shared.requests.send_if_modified(|request| {
            if request.ticket != previous.ticket || request.suspend || self.shared.network.desired_suspend() { return false; }
            self.store.invalidate(ticket);
            *request = Request { ticket, suspend: false };
            self.shared.status.fetch_max(ticket << 2, Ordering::AcqRel);
            true
        });
        if accepted { Ok(ticket) } else { Err(unavailable(ErrorCode::StorageLocked)) }
    }
    fn snapshot_view(&mut self) -> AccountView {
        self.expire_pair();
        self.publish_view();
        // Native readiness, clocks, and connection grants may change after publication.
        // A revision always returns the exact projection cached for its event.
        self.last_public_view.as_ref().expect("published account projection").clone()
    }
    fn publish_view(&mut self) {
        let mut view = self.view();
        if self.last_public_view.as_ref() == Some(&view) { return; }
        // A process owns this ordering independently of durable transaction counters.
        self.public_revision = self.public_revision.checked_add(1).expect("public revision exhausted");
        view.revision = self.public_revision;
        self.last_public_view = Some(view.clone());
        self.bus.publish(crate::CoreEvent::AccountChanged { revision: view.revision, view: Box::new(view) });
    }
    fn view(&self) -> AccountView {
        let mut view = AccountView {
            disclosure_possible: self.state.as_ref().is_some_and(|s|matches!(s,AccountState::Active(l) if !l.pairs.existing.is_empty())),
            pending_pair_transactions: self.pending_pairs(),
            pair_resumes: self.pair_resumes(),
            pending_import_requires_remote_revoke: matches!(self.state,Some(AccountState::CandidatePinned(_) | AccountState::PendingImport(_))),
            revision: self.public_revision,
            lock_error: None,
            phase: AccountPhase::Unconfigured,
            public_peer_id: None,
            installation: None,
            devices: vec![],
            contacts: vec![],
            remote_records: vec![],
            pair: self.pair_view(),
            publish_intents: vec![],
            publication: PublicationView::default(),
        };
        if self.ready().is_err() {
            view.phase = AccountPhase::Locked;
            view.lock_error = Some(self.lock_error.unwrap_or(ErrorCode::StorageLocked));
            view.pair = None;
            return view;
        }
        match &self.state {
            Some(AccountState::CandidatePinned(p))=>{
                view.phase=AccountPhase::PendingImport;view.installation=Some(p.device.installation_id());view.public_peer_id=Some(p.pin.peer);
            },
            Some(AccountState::PendingImport(p))=>{
                view.phase=AccountPhase::PendingImport;view.installation=Some(p.device.installation_id());view.public_peer_id=Some(p.pin.peer);view.publication=p.records.view();
            },
            Some(AccountState::Candidate(device)) => {
                view.phase = AccountPhase::Candidate;
                view.installation = Some(device.installation_id());
            }
            Some(AccountState::Active(local)) => {
                view.phase = match local.intent {
                    PublishIntent::LocalCreate => AccountPhase::LocalReady,
                    PublishIntent::Replacement => AccountPhase::PublishPending,
                };
                view.public_peer_id = Some(local.keys.peer_id());
                view.installation = Some(local.device.installation_id());
                view.devices = local.records.accepted.as_ref().map(|r| r.record.devices.clone()).unwrap_or_else(|| vec![super::RecordDevice {
                    installation_id: local.cert.installation_id,
                    transport_public_key: local.cert.transport_public_key,
                    kind: local.cert.kind,
                }]);
                view.contacts = local.contacts.iter().map(|c| self.contact_view(c)).collect();
                view.remote_records = local.remote.iter().map(|r| super::RemoteRecordView {
                    peer: r.peer,
                    accepted_generation: r.accepted.record.generation,
                    accepted_hash: r.accepted.hash,
                    conflict_hash: r.conflict.as_ref().map(|c| c.hash),
                    conflict: r.conflict.as_ref().map(|c| c.record.clone()),
                    conflict_returns: r.conflict.as_ref().is_some_and(|c| {
                        c.record.devices.iter().any(|d| self.is_out(r.peer, d.installation_id))
                    }),
                    cached: self.auth.registry.0.lock().unwrap().iter().any(|s| s.grant.peer == r.peer && s.cached && s.ready && s.conn.close_reason().is_none() && self.grant_authorized(&s.grant)),
                }).collect();
                view.publish_intents.push(local.intent);
                view.publication = local.records.view();
                view.publication.can_republish_accepted = local.records.accepted.as_ref()
                    .is_some_and(|accepted| self.accepted_republish_packet(accepted.hash).is_ok());
                view.publication.can_replace_conflict = local.records.conflict.as_ref()
                    .is_some_and(|c| local.records.can_replace(c, self.services.clock.unix_seconds()));
                view.publication.left_out = local.records.removed(local)
                    || local.records.conflict.as_ref()
                        .is_some_and(|c| local.records.leaves_out(c, local, self.services.clock.unix_seconds()));
                match local.records.state {
                    PublicationState::Observed if self.local_authorized() => view.phase = AccountPhase::Active,
                    PublicationState::Observed => view.publication.state = PublicationState::LocalBlocked,
                    PublicationState::Conflict => view.phase = AccountPhase::Conflict,
                    PublicationState::Pending => view.phase = AccountPhase::PublishPending,
                    PublicationState::LocalBlocked => {}
                }
                if matches!(view.phase, AccountPhase::LocalReady | AccountPhase::PublishPending) {
                    view.publication.progress = self.publish_retry.progress(self.next_publish_at);
                }
            }
            None if self.creation.is_some() => view.phase = AccountPhase::Candidate,
            None => {}
        }
        view
    }
}

#[cfg(test)]
mod stale_lookup_tests;

#[cfg(all(test, feature = "test-hooks", debug_assertions))]
mod tests {
    use super::*;
    use crate::account::{Secret32, StoreId};
    use crate::{CoreConfig, CoreSlot, EventBus, NetworkOp, NetworkReply, NetworkState};

    struct Protector;
    impl KeyProtector for Protector {
        fn protect(&self, _: StoreId, secret: &Secret32) -> Result<Vec<u8>, CoreError> {
            Ok(secret.as_bytes().iter().map(|byte| byte ^ 0xa7).collect())
        }
        fn unprotect(&self, _: StoreId, blob: &[u8]) -> Result<Secret32, CoreError> {
            assert_eq!(blob.len(), 32);
            Ok(Secret32::from(std::array::from_fn(|i| blob[i] ^ 0xa7)))
        }
        fn delete(&self, _: StoreId) -> Result<(), CoreError> {
            Ok(())
        }
    }

    fn offline_services() -> AccountServices {
        struct Offline;
        impl crate::account::RecordBackend for Offline {
            fn lookup(
                &self,
                _: PeerId,
            ) -> crate::account::RecordFuture<'_, crate::account::Lookup> {
                Box::pin(async { Err(unavailable(ErrorCode::RecordUnavailable)) })
            }
            fn publish<'a>(
                &'a self,
                _: &'a pkarr::SignedPacket,
            ) -> crate::account::RecordFuture<'a, ()> {
                Box::pin(async { panic!("offline lookup must not publish") })
            }
        }
        AccountServices::new(
            Arc::new(Offline),
            Arc::new(crate::account::clock::SystemClock::default()),
        )
    }

    #[tokio::test(flavor = "current_thread")]
    async fn explicit_retry_reloads_failed_foreground_without_overriding_suspend() {
        use std::sync::atomic::AtomicU8;
        struct Flaky(AtomicU8);
        impl KeyProtector for Flaky {
            fn protect(&self, id: StoreId, key: &Secret32) -> Result<Vec<u8>, CoreError> { Protector.protect(id, key) }
            fn unprotect(&self, id: StoreId, blob: &[u8]) -> Result<Secret32, CoreError> {
                match self.0.load(Ordering::SeqCst) {
                    1 => Err(unavailable(ErrorCode::StorageMissing)),
                    2 => Err(unavailable(ErrorCode::StorageCorrupt)),
                    _ => Protector.unprotect(id, blob),
                }
            }
            fn delete(&self, _: StoreId) -> Result<(), CoreError> { Ok(()) }
        }
        let dir = tempfile::tempdir().unwrap(); let slot = CoreSlot::new(); let bus = EventBus::new();
        slot.start(CoreConfig { data_dir: dir.path().into() }, &bus).unwrap();
        slot.network().unwrap().configure_local(None).await.unwrap();
        let protector = Arc::new(Flaky(AtomicU8::new(0)));
        // The actor runs on this test's single thread, so it answers Retry only once the test
        // yields: the first poll below is pending however a loaded runner schedules threads.
        let runtime = tokio::runtime::Handle::current();
        let account = AccountHandle::open(&runtime, dir.path(), protector.clone(), slot.network().unwrap(), offline_services(), bus, None).unwrap();
        account.prepare_candidate().await.unwrap();
        account.request_suspend(); account.snapshot().await.unwrap();
        protector.0.store(1, Ordering::SeqCst);
        account.request_resume();
        let locked = account.snapshot().await.unwrap();
        assert_eq!(locked.lock_error, Some(ErrorCode::StorageMissing));
        protector.0.store(2, Ordering::SeqCst);
        let stale_ticket = account.shared.requests.borrow().ticket;
        account.retry_open().await.unwrap();
        let (reply, rejected) = oneshot::channel();
        account.commands.try_send(Queued { ticket: stale_ticket, command: Command::Begin(reply) }).ok().unwrap();
        assert!(matches!(rejected.await.unwrap(), Err(CoreError { code: ErrorCode::StorageLocked, .. })));
        assert_eq!(account.snapshot().await.unwrap().lock_error, Some(ErrorCode::StorageCorrupt));
        protector.0.store(0, Ordering::SeqCst);
        let retry = account.retry_open();
        tokio::pin!(retry);
        assert!(std::future::poll_fn(|cx| std::task::Poll::Ready(
            std::future::Future::poll(retry.as_mut(), cx).is_pending()
        )).await);
        // The actor barrier proves Retry's accepted-ticket reply was already sent.
        // Queue directly: a public Snapshot queued before Retry accepts its new
        // ticket is correctly rejected by its own response-consumption fence.
        let (barrier, completed) = oneshot::channel();
        account.commands.try_send(Queued {
            ticket: account.shared.requests.borrow().ticket,
            command: Command::Snapshot(barrier),
        }).ok().unwrap();
        assert_eq!(completed.await.unwrap().unwrap().phase, AccountPhase::Candidate);
        account.request_suspend();
        account.request_resume();
        assert_eq!(retry.await.unwrap_err().code, ErrorCode::StorageLocked);
        assert_eq!(account.snapshot().await.unwrap().phase, AccountPhase::Candidate);
        account.retry_open().await.unwrap(); // Already-ready acknowledgement keeps the same ticket.
        // Native intent can change before its lifecycle mailbox notification arrives.
        account.shared.network.lifecycle_gate(true);
        assert_eq!(account.retry_open().await.unwrap_err().code, ErrorCode::StorageLocked);
        account.request_suspend(); account.snapshot().await.unwrap();
        assert_eq!(account.retry_open().await.unwrap_err().code, ErrorCode::StorageLocked);
        assert_eq!(account.snapshot().await.unwrap().phase, AccountPhase::Locked);
    }

    #[tokio::test]
    async fn snapshot_reuses_published_projection_when_native_readiness_changes() {
        use std::sync::atomic::AtomicBool;
        struct BoundarySink {
            network: NetworkHandle,
            armed: AtomicBool,
            views: std::sync::Mutex<Vec<AccountView>>,
        }
        impl crate::EventSink for BoundarySink {
            fn send(&self, event: crate::CoreEvent) -> bool {
                if let crate::CoreEvent::AccountChanged { revision, view } = event {
                    assert_eq!(revision, view.revision);
                    self.views.lock().unwrap().push(*view);
                    if self.armed.swap(false, Ordering::SeqCst) {
                        // One nonblocking native change at publication/reply boundary.
                        // No actor timer, lifecycle mailbox, or event-bus/core-slot reentry.
                        self.network.lifecycle_gate(true);
                    }
                }
                true
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let bus = EventBus::new();
        let slot = CoreSlot::new();
        slot.start(CoreConfig { data_dir: dir.path().into() }, &bus).unwrap();
        let network = slot.network().unwrap();
        network.configure_local(None).await.unwrap();
        let ticket = network.begin_account();
        let (requests, _) = watch::channel(Request { ticket, suspend: false });
        let root = dir.path().to_owned();
        let (store, _) = tokio::task::spawn_blocking(move || StorageHandle::open_blocking(root, Arc::new(Protector))).await.unwrap().unwrap();
        store.invalidate(ticket);
        let shared = Arc::new(Shared {
            store: store.clone(),
            network: network.clone(),
            requests,
            status: AtomicU64::new((ticket << 2) | 1),
            push: Default::default(),
            queue: Default::default(),
        });
        let sink = Arc::new(BoundarySink {
            network,
            armed: AtomicBool::new(true),
            views: std::sync::Mutex::new(vec![]),
        });
        bus.subscribe(sink.clone());
        let mut manager = Manager {
            messages: Default::default(),
            pair: super::super::pair::session::Runtime::default(),
            auth: super::super::connection::Runtime::default(),
            bus,
            store: store.clone(),
            state: None,
            creation: None,
            cleanup_pending: false,
            revision: 0,
            public_revision: 0,
            last_public_view: None,
            lock_error: None,
            shared,
            services: offline_services(),
            publish_retry: Default::default(),
            next_publish: None,
            next_publish_at: 0,
            publishing: None,
            keeping: None,
            publish_queue: Default::default(),
        };
        // Exercise exactly the private path used by Command::Snapshot.
        let snapshots = [manager.snapshot_view(), manager.snapshot_view(), manager.snapshot_view()];
        assert!(!sink.armed.load(Ordering::SeqCst));
        assert!(manager.shared.network.desired_suspend());
        let views = sink.views.lock().unwrap();
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].phase, AccountPhase::Unconfigured);
        assert_eq!(views[1].phase, AccountPhase::Locked);
        for snapshot in snapshots {
            let equal_revision: Vec<_> = views.iter().filter(|v| v.revision == snapshot.revision).collect();
            assert!(!equal_revision.is_empty());
            for published in equal_revision {
                assert_eq!(&snapshot, published, "one revision must identify exactly one public projection");
            }
        }
    }

    /// M8: the account opens with the queue address given before it opened (the debug
    /// `--queue-url`), with no call after the open; one given later reaches the open account; a
    /// refused one changes nothing; `None` goes back to this build's.
    #[tokio::test]
    async fn the_account_opens_with_the_given_queue_url_and_takes_a_later_one() {
        let dir = tempfile::tempdir().unwrap();
        let slot = CoreSlot::new();
        slot.queue_configure(Some("http://127.0.0.1:8788".into())).unwrap();
        slot.start(CoreConfig { data_dir: dir.path().into() }, &EventBus::new()).unwrap();
        slot.network().unwrap().configure_local(None).await.unwrap();
        let account = slot.open_account_with_services(Arc::new(Protector), offline_services()).unwrap();
        let url = || account.shared.queue.url().map(|url| url.to_string());
        assert_eq!(url().as_deref(), Some("http://127.0.0.1:8788"));
        slot.queue_configure(Some("http://127.0.0.1:9".into())).unwrap();
        assert_eq!(url().as_deref(), Some("http://127.0.0.1:9"));
        assert_eq!(slot.queue_configure(Some("ftp://queue.example".into())).unwrap_err().code, ErrorCode::InvalidConfig);
        assert_eq!(url().as_deref(), Some("http://127.0.0.1:9"));
        slot.queue_configure(None).unwrap();
        assert_eq!(url(), crate::queue::queue_url(None).unwrap());
    }

    #[tokio::test]
    async fn public_projection_emits_ordered_changes_without_secret_replies() {
        struct Sink(std::sync::Mutex<Vec<String>>);
        impl crate::EventSink for Sink {
            fn send(&self, event: crate::CoreEvent) -> bool {
                self.0.lock().unwrap().push(serde_json::to_string(&event).unwrap()); true
            }
        }
        let dir = tempfile::tempdir().unwrap(); let bus = EventBus::new();
        let sink = Arc::new(Sink(std::sync::Mutex::new(vec![]))); bus.subscribe(sink.clone());
        let slot = CoreSlot::new(); slot.start(CoreConfig { data_dir: dir.path().into() }, &bus).unwrap();
        slot.network().unwrap().configure_local(None).await.unwrap();
        let account = slot.open_account_with_services(Arc::new(Protector), offline_services()).unwrap();
        let before = account.snapshot().await.unwrap();
        let display = account.begin_create().await.unwrap();
        let during = account.snapshot().await.unwrap();
        account.cancel_create(display.flow).await.unwrap();
        let after = account.snapshot().await.unwrap();
        account.prepare_candidate().await.unwrap();
        let qr = account.pair_begin(super::super::PairDirection::NewDisplays, None).await.unwrap();
        let paired = account.snapshot().await.unwrap();
        assert_eq!(paired.pair.as_ref().unwrap().flow, qr.flow);
        assert!(paired.revision > after.revision);
        assert!(during.revision > before.revision && after.revision > during.revision);
        let late = Arc::new(Sink(std::sync::Mutex::new(vec![])));
        bus.subscribe(late.clone());
        assert!(late.0.lock().unwrap().iter().any(|e| e.contains("account_changed")), "late registration must replay latest public projection");
        let events = sink.0.lock().unwrap();
        assert!(events.iter().any(|e| e.contains("account_changed")), "actor must publish public changes");
        let text = events.join("");
        assert!(!text.contains(&display.words.join(" ")));
        assert!(!text.contains(&qr.qr));
        let revisions: Vec<u64> = events.iter().filter_map(|e| {
            let value: serde_json::Value = serde_json::from_str(e).unwrap();
            if value["kind"] != "account_changed" { return None; }
            assert_eq!(value["revision"], value["view"]["revision"]);
            value["revision"].as_u64()
        }).collect();
        assert!(revisions.windows(2).all(|r| r[0] < r[1]));
        assert!(!text.contains("\"words\"") && !text.contains("\"qr\"") && !text.contains("psk"));
    }

    #[tokio::test]
    async fn completed_packet_replace_error_never_sends_and_reload_retries_exact_packet() {
        use crate::account::{Lookup, PeerId, RecordBackend, RecordFuture, clock::FakeClock};
        use std::sync::atomic::AtomicBool;
        struct Backend {
            absent: AtomicBool,
            sent: std::sync::Mutex<Vec<pkarr::SignedPacket>>,
        }
        impl RecordBackend for Backend {
            fn lookup(&self, _: PeerId) -> RecordFuture<'_, Lookup> {
                Box::pin(async {
                    if self.absent.load(Ordering::SeqCst) {
                        Ok(Lookup::CompletedAbsent)
                    } else {
                        Err(unavailable(ErrorCode::RecordUnavailable))
                    }
                })
            }
            fn publish<'a>(&'a self, packet: &'a pkarr::SignedPacket) -> RecordFuture<'a, ()> {
                Box::pin(async {
                    self.sent.lock().unwrap().push(packet.clone());
                    Ok(())
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let slot = CoreSlot::new();
        slot.start(
            CoreConfig {
                data_dir: dir.path().into(),
            },
            &EventBus::new(),
        )
        .unwrap();
        let network = slot.network().unwrap();
        network.configure_local(None).await.unwrap();
        let ticket = network.begin_account();
        let request = Request {
            ticket,
            suspend: false,
        };
        let (requests, _) = watch::channel(request);
        let root = dir.path().to_owned();
        let (store, _) = tokio::task::spawn_blocking(move || StorageHandle::open_blocking(root, Arc::new(Protector))).await.unwrap().unwrap();
        store.invalidate(ticket);
        let shared = Arc::new(Shared {
            store: store.clone(),
            network: network.clone(),
            requests,
            status: AtomicU64::new(ticket << 2),
            push: Default::default(),
            queue: Default::default(),
        });
        let backend = Arc::new(Backend {
            absent: AtomicBool::new(false),
            sent: std::sync::Mutex::new(vec![]),
        });
        let mut manager = Manager {
            messages: Default::default(),
            pair: super::super::pair::session::Runtime::default(),
            auth: super::super::connection::Runtime::default(),
            bus: EventBus::new(),
            store: store.clone(),
            state: None,
            creation: None,
                cleanup_pending: false,
            revision: 0,
            public_revision: 0,
            last_public_view: None,
            lock_error: None,
            shared,
            services: AccountServices::new(backend.clone(), Arc::new(FakeClock::new(1000, 0))),
            publish_retry: Default::default(),
            next_publish: None,
            next_publish_at: 0,
            publishing: None,
            keeping: None,
            publish_queue: Default::default(),
        };
        let restored = manager.lifecycle(request).await;
        manager.complete(request, restored);
        manager
            .recover(
                &super::super::encode_recovery(&Secret32::from([0; 32])).unwrap(),
                true,
            )
            .await
            .unwrap();
        backend.absent.store(true, Ordering::SeqCst);
        crate::storage_fixture::Fixture::from_handle(manager.store.clone()).fault(crate::storage_fixture::CommitFault::AfterCommit).await;
        let result = manager.publication(Action::Refresh).await;
        assert_eq!(result.unwrap_err().code, ErrorCode::StorageUncertain);
        assert_eq!(manager.view().phase, AccountPhase::Locked);
        assert!(backend.sent.lock().unwrap().is_empty());
        manager.store.resume().await.unwrap();
        let AccountState::Active(saved) =
            AccountState::decode(&manager.store.load_account().await.unwrap().unwrap()).unwrap()
        else {
            panic!()
        };
        assert_eq!(saved.records.allocated_seq, 1_000_000_000);
        assert_eq!(saved.records.pending.len(), 1);
        let packet = saved.records.pending[0].signed.packet.clone();
        assert_eq!(
            manager.publication(Action::Refresh).await.unwrap_err().code,
            ErrorCode::StorageLocked
        );
        for suspend in [true, false] {
            let ticket = network.block();
            let request = Request { ticket, suspend };
            manager.store.invalidate(ticket);
            manager.shared.requests.send_replace(request);
            manager.shared.status.store(ticket << 2, Ordering::Release);
            let result = manager.lifecycle(request).await;
            manager.complete(request, result);
        }
        manager.publication(Action::Refresh).await.unwrap();
        assert_eq!(
            backend.sent.lock().unwrap()[0].as_bytes(),
            packet.as_bytes()
        );
        network.execute(NetworkOp::Stop).await.unwrap();
    }

    #[tokio::test]
    async fn pair_disclosure_and_receipt_after_replace_error_are_durable_but_fail_closed() {
        use crate::account::pair::{
            transaction::{ExistingPin, PairTransaction, PendingImport, Stage},
            transfer::{Payload, Receipt, hash},
        };
        for existing in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let slot = CoreSlot::new();
            slot.start(
                CoreConfig {
                    data_dir: dir.path().into(),
                },
                &EventBus::new(),
            )
            .unwrap();
            let network = slot.network().unwrap();
            network.configure_local(None).await.unwrap();
            let ticket = network.begin_account();
            let request = Request {
                ticket,
                suspend: false,
            };
            let (requests, _) = watch::channel(request);
        let root = dir.path().to_owned();
        let (store, _) = tokio::task::spawn_blocking(move || StorageHandle::open_blocking(root, Arc::new(Protector))).await.unwrap().unwrap();
        store.invalidate(ticket);
            let mut manager = Manager {
            messages: Default::default(),
                pair: Default::default(),
                auth: Default::default(),
                bus: EventBus::new(),
                store: store.clone(),
                state: None,
                creation: None,
                cleanup_pending: false,
                revision: 0,
            public_revision: 0,
            last_public_view: None,
            lock_error: None,
                shared: Arc::new(Shared {
            store: store.clone(),
                    network: network.clone(),
                    requests,
                    status: AtomicU64::new(ticket << 2),
                    push: Default::default(),
                    queue: Default::default(),
                }),
                services: offline_services(),
                publish_retry: Default::default(),
                next_publish: None,
                next_publish_at: 0,
                publishing: None,
                keeping: None,
                publish_queue: Default::default(),
            };
            let result = manager.lifecycle(request).await;
            manager.complete(request, result);
            manager.prepare().await.unwrap();
            let mut local = recovery::local_account(
                super::super::derive_account(&Secret32::from([7; 32])).unwrap(),
                PublishIntent::LocalCreate,
                2,
            )
            .unwrap();
            let device = derive_device(Secret32::from([8; 32])).unwrap();
            let cert = super::super::sign_cert(
                &local.keys,
                &device,
                super::super::DeviceKind::Desktop,
                1000,
            )
            .unwrap();
            let tx = super::super::TxId([4; 16]);
            let flow = FlowId([5; 16]);
            let payload = Payload::encode_parts(
                tx,
                &local.keys,
                &cert,
                local.records.generation,
                [3; 32],
                &[],
            );
            let pin = ExistingPin {
                peer: local.keys.peer_id(),
                installation: local.device.installation_id(),
                transport: local.device.transport_public_key(),
            };
            let receipt = Receipt::sign(tx, hash(&payload), &device, flow, [6; 32]);
            let state = if existing {
                local.pairs.existing.push(PairTransaction {
                    tx,
                    pin,
                    payload,
                    approved_flow: flow,
                    approved_hash: [6; 32],
                    stage: Stage::DisclosurePossible,
                    receipt: None,
                    publication: None,
                });
                AccountState::Active(Box::new(local))
            } else {
                AccountState::PendingImport(Box::new(PendingImport {
                    device,
                    revision: 2,
                    pin,
                    payload,
                    receipt,
                    records: local.records.clone(),
                }))
            };
            crate::storage_fixture::Fixture::from_handle(manager.store.clone()).fault(crate::storage_fixture::CommitFault::AfterCommit).await;
            let error = manager.commit_pair_state(state, request).await.unwrap_err();
            assert_eq!(error.code, ErrorCode::StorageUncertain);
            assert_eq!(manager.view().phase, AccountPhase::Locked);
            assert_eq!(manager.pair.bytes, (0, 0));
            assert_eq!(
                manager.start_transfer(flow).await.unwrap_err().code,
                ErrorCode::StorageLocked
            );
            assert_eq!(
                manager.pair_plain(flow, &[]).await.unwrap_err().code,
                ErrorCode::StorageLocked
            );
            assert!(manager.begin().is_err());
            manager.store.resume().await.unwrap();
            let stored = manager.store.load_account().await.unwrap().unwrap();
            let saved = AccountState::decode(&stored).unwrap();
            match saved {
                AccountState::Active(l) => {
                    assert!(existing);
                    assert_eq!(l.pairs.existing[0].envelope().unwrap().tx, tx);
                    assert!(l.pairs.existing[0].receipt.is_none());
                }
                AccountState::PendingImport(p) => {
                    assert!(!existing);
                    assert_eq!(p.receipt.tx, tx);
                    assert_eq!(p.receipt.payload_hash, hash(&p.payload));
                }
                _ => panic!("complete new snapshot was not preserved"),
            }
            for suspend in [true, false] {
                let ticket = network.block();
                let request = Request { ticket, suspend };
                manager.store.invalidate(ticket);
            manager.shared.requests.send_replace(request);
                manager.shared.status.store(ticket << 2, Ordering::Release);
                let result = manager.lifecycle(request).await;
                manager.complete(request, result);
            }
            assert!(manager.ready().is_ok());
            assert_eq!(manager.pair.bytes, (0, 0));
            assert!(manager.pair.current.is_none());
            network.execute(NetworkOp::Stop).await.unwrap();
        }
    }

    #[tokio::test]
    async fn completed_replace_error_cannot_overwrite_established_account() {
        let dir = tempfile::tempdir().unwrap();
        let slot = CoreSlot::new();
        slot.start(
            CoreConfig {
                data_dir: dir.path().into(),
            },
            &EventBus::new(),
        )
        .unwrap();
        let network = slot.network().unwrap();
        network.configure_local(None).await.unwrap();
        let ticket = network.begin_account();
        let request = Request {
            ticket,
            suspend: false,
        };
        let (requests, _) = watch::channel(request);
        let root = dir.path().to_owned();
        let (store, _) = tokio::task::spawn_blocking(move || StorageHandle::open_blocking(root, Arc::new(Protector))).await.unwrap().unwrap();
        store.invalidate(ticket);
        let shared = Arc::new(Shared {
            store: store.clone(),
            network: network.clone(),
            requests,
            status: AtomicU64::new(ticket << 2),
            push: Default::default(),
            queue: Default::default(),
        });
        let mut manager = Manager {
            messages: Default::default(),
            pair: super::super::pair::session::Runtime::default(),
            auth: super::super::connection::Runtime::default(),
            bus: EventBus::new(),
            store: store.clone(),
            state: None,
            creation: None,
                cleanup_pending: false,
            revision: 0,
            public_revision: 0,
            last_public_view: None,
            lock_error: None,
            shared,
            services: offline_services(),
            publish_retry: Default::default(),
            next_publish: None,
            next_publish_at: 0,
            publishing: None,
            keeping: None,
            publish_queue: Default::default(),
        };
        let restored = manager.lifecycle(request).await;
        manager.complete(request, restored);
        manager.prepare().await.unwrap();
        let local = recovery::recover(
            &super::super::encode_recovery(&Secret32::from([0; 32])).unwrap(),
            2,
        )
        .unwrap();
        let peer = local.keys.peer_id();
        let state = AccountState::Active(Box::new(local));
        crate::storage_fixture::Fixture::from_handle(manager.store.clone()).fault(crate::storage_fixture::CommitFault::AfterCommit).await;
        let result = manager.persist(&state, request).await;
        assert_eq!(result.unwrap_err().code, ErrorCode::StorageUncertain);
        assert_eq!(manager.view().phase, AccountPhase::Locked);
        assert_eq!(
            manager.begin().err().unwrap().code,
            ErrorCode::StorageLocked
        );
        assert_eq!(
            manager.recover("invalid", true).await.unwrap_err().code,
            ErrorCode::StorageLocked
        );
        manager.store.resume().await.unwrap();
        let bytes = manager.store.load_account().await.unwrap().unwrap().payload;
        // The call returned Err, but atomic replacement really committed Active.
        manager.store.resume().await.unwrap();
        let AccountState::Active(saved) =
            AccountState::decode(&manager.store.load_account().await.unwrap().unwrap()).unwrap()
        else {
            panic!()
        };
        assert_eq!(saved.keys.peer_id(), peer);
        for suspend in [true, false] {
            let ticket = network.block();
            let request = Request { ticket, suspend };
            manager.store.invalidate(ticket);
            manager.shared.requests.send_replace(request);
            manager.shared.status.store(ticket << 2, Ordering::Release);
            let result = manager.lifecycle(request).await;
            manager.complete(request, result);
        }
        assert_eq!(
            manager.begin().err().unwrap().code,
            ErrorCode::AccountExists
        );
        assert_eq!(
            manager.recover("invalid", true).await.unwrap_err().code,
            ErrorCode::AccountExists
        );
        assert!(manager.store.load_account().await.unwrap().unwrap().payload == bytes);
        assert_eq!(manager.view().public_peer_id, Some(peer));
        network.execute(NetworkOp::Stop).await.unwrap();
    }

    #[tokio::test]
    async fn persisted_never_active_candidate_can_change_key_in_same_core() {
        let dir = tempfile::tempdir().unwrap();
        let slot = CoreSlot::new();
        slot.start(
            CoreConfig {
                data_dir: dir.path().into(),
            },
            &EventBus::new(),
        )
        .unwrap();
        let network = slot.network().unwrap();
        network.configure_local(None).await.unwrap();
        let ticket = network.begin_account();
        let request = Request {
            ticket,
            suspend: false,
        };
        let (requests, _) = watch::channel(request);
        let root = dir.path().to_owned();
        let (store, _) = tokio::task::spawn_blocking(move || StorageHandle::open_blocking(root, Arc::new(Protector))).await.unwrap().unwrap();
        store.invalidate(ticket);
        let shared = Arc::new(Shared {
            store: store.clone(),
            network: network.clone(),
            requests,
            status: AtomicU64::new(ticket << 2),
            push: Default::default(),
            queue: Default::default(),
        });
        let mut manager = Manager {
            messages: Default::default(),
            pair: super::super::pair::session::Runtime::default(),
            auth: super::super::connection::Runtime::default(),
            bus: EventBus::new(),
            store: store.clone(),
            state: None,
            creation: None,
                cleanup_pending: false,
            revision: 0,
            public_revision: 0,
            last_public_view: None,
            lock_error: None,
            shared,
            services: offline_services(),
            publish_retry: Default::default(),
            next_publish: None,
            next_publish_at: 0,
            publishing: None,
            keeping: None,
            publish_queue: Default::default(),
        };
        let restored = manager.lifecycle(request).await;
        manager.complete(request, restored);
        let first = manager.prepare().await.unwrap();
        let persisted = manager.store.load_account().await.unwrap().unwrap();
        assert_eq!(
            AccountState::decode(&persisted)
                .unwrap()
                .device()
                .installation_id(),
            first.installation_id
        );

        let remote = NetworkHandle::spawn(
            &tokio::runtime::Handle::current(),
            crate::transport::NetworkProfile::Local { relay: None },
            EventBus::new(),
        );
        remote.execute(NetworkOp::Start).await.unwrap();
        let remote_info = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let NetworkReply::Info(info) = remote.execute(NetworkOp::Info).await.unwrap()
                else {
                    panic!()
                };
                if info.state == NetworkState::Online {
                    break info;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        network
            .execute(NetworkOp::Connect {
                target: remote_info.ticket.unwrap(),
            })
            .await
            .unwrap();
        let instance = slot.info().unwrap().instance_id;

        // Fixture represents only the future actor's authorized never-active
        // decision. A5 must test actual recovery policy and fresh DeviceSeed.
        // Use the same real Store/handler/network; no second writer or public reset.
        let replacement = AccountState::Candidate(derive_device(random_secret().unwrap()).unwrap());
        manager.store.commit_account(replacement.encode()).await.unwrap();
        manager.state = Some(replacement);
        let second = manager.prepare().await.unwrap();
        assert_ne!(second.endpoint_id, first.endpoint_id);
        assert_ne!(second.installation_id, first.installation_id);
        assert_eq!(slot.info().unwrap().instance_id, instance);
        let persisted = manager.store.load_account().await.unwrap().unwrap();
        assert_eq!(
            AccountState::decode(&persisted)
                .unwrap()
                .device()
                .installation_id(),
            second.installation_id
        );
        let NetworkReply::Info(info) = network.execute(NetworkOp::Info).await.unwrap() else {
            panic!()
        };
        assert_eq!(info.state, NetworkState::Online);
        assert_eq!(info.endpoint_id, Some(second.endpoint_id));
        assert!(info.peers.is_empty());
        assert!(
            network
                .execute(NetworkOp::Send {
                    peer_id: remote_info.endpoint_id.unwrap(),
                    text: "old session".into()
                })
                .await
                .is_err()
        );
        network.execute(NetworkOp::Stop).await.unwrap();
        remote.execute(NetworkOp::Stop).await.unwrap();
    }
}

impl Manager {
    fn local_authorized(&self) -> bool {
        self.ready().is_ok() && self.local().is_ok_and(|local| Self::local_authorized_at(local,self.services.clock.unix_seconds()))
    }
    /// Whether this device only waits for a good record of its own: the last one is over, or too new
    /// for this clock, or none is published yet. A conflict and a removed device are no wait.
    fn own_record_over(&self) -> bool {
        let now = self.services.clock.unix_seconds();
        self.local().is_ok_and(|local| {
            let records = &local.records;
            records.conflict.is_none()
                && records.state != PublicationState::Conflict
                && !records.removed(local)
                && records.accepted.as_ref().is_none_or(|r| !r.current(now) || r.record.is_expired(now))
        })
    }
    /// The same for a record that a text to `peer` needs: the own one, or `peer`'s.
    fn record_over(&self, peer: PeerId) -> bool {
        let now = self.services.clock.unix_seconds();
        self.own_record_over()
            || self.local_authorized()
                && self.remote_entry(peer).is_some_and(|r| {
                    r.conflict.is_none()
                        && r.accepted.seq >= r.floor
                        && (!r.accepted.current(now) || r.accepted.record.is_expired(now))
                })
    }
    fn local_authorized_at(local: &LocalAccount, now:u64) -> bool {
        let Some(record)=&local.records.accepted else {return false;};
        local.records.conflict.is_none()
            && local.records.state != PublicationState::Conflict
            && record.seq >= local.records.observed_seq
            && record.record.generation == local.records.generation
            && record.current(now)
            && !record.record.is_expired(now)
            && record.record.devices.iter().any(|d| {
                d.installation_id == local.device.installation_id()
                    && d.transport_public_key == local.device.transport_public_key()
            })
            && !local.records.tombstones.iter().any(|t| {
                t.target_installation == local.device.installation_id()
                    || t.target_transport == local.device.transport_public_key()
            })
    }
    fn grant_authorized(&self, grant: &super::auth::AuthGrant) -> bool {
        if !self.local_authorized() {
            return false;
        }
        let local = self.local().unwrap();
        let now = self.services.clock.unix_seconds();
        if grant.peer == local.keys.peer_id() {
            return local
                .records
                .accepted
                .as_ref()
                .is_some_and(|r| grant.valid(r, &local.records.tombstones, now));
        }
        self.remote_entry(grant.peer).is_some_and(|r| {
            r.conflict.is_none() && r.accepted.seq >= r.floor && grant.valid(&r.accepted, &[], now)
        }) && !self.is_out(grant.peer, grant.installation)
    }
    /// `peer`'s record as this device holds it: in account state, or in memory while the
    /// account is not known (`strangers`).
    fn remote_entry(&self, peer: PeerId) -> Option<&super::connection::RemoteRecord> {
        let durable = self.local().ok()?.remote.iter().find(|r| r.peer == peer);
        durable.or_else(|| self.auth.strangers.iter().find(|r| r.peer == peer))
    }
    /// Whether `peer`'s record belongs in account state: this account, a contact, someone in a
    /// group with this account, or an account whose record is kept for a conversation with it
    /// (`delete_contact`, `prune_remote`).
    fn known(&self, peer: PeerId) -> bool {
        self.local().is_ok_and(|local| {
            peer == local.keys.peer_id()
                || local.contacts.binary_search_by_key(&peer, |c| c.peer).is_ok()
                || local.remote.binary_search_by_key(&peer, |r| r.peer).is_ok()
        }) || self.group_shared(peer)
    }
    /// Whether `conn` comes from a device of a known account, by the transport key the
    /// transport authenticated: one of this account's devices that is not revoked, or one the
    /// record of an account in account state lists. A member of a group who is no contact is nobody
    /// that the user chose, so its devices count as a stranger's. This device dials them by itself
    /// for the group (`choose`), which needs no place here, but it needs one there, where this device
    /// may count as a stranger too. While both are flooded, entries come through others or the queue.
    fn known_device(&self, conn: &iroh::endpoint::Connection) -> bool {
        let key = *conn.remote_id().as_bytes();
        let Ok(local) = self.local() else {
            return false;
        };
        let lists = |record: &super::publication::SignedRecord| {
            record.record.devices.iter().any(|d| d.transport_public_key == key)
        };
        let own = local.records.accepted.as_ref().is_some_and(lists)
            && !local.records.tombstones.iter().any(|t| t.target_transport == key);
        let mut remote = local.remote.iter();
        own || remote.any(|r| lists(&r.accepted) && !self.follows_group_record(r.peer))
    }
    /// Forgets the records of accounts that are not known once no handshake or session with
    /// them needs them.
    fn prune_strangers(&mut self) {
        let needed: Vec<PeerId> = (self.auth.registry.0.lock().unwrap().iter())
            .map(|s| s.grant.peer)
            .chain(self.auth.handshakes.iter().filter_map(|h| h.peer))
            .collect();
        let cached = &mut self.auth.cached_lookups;
        self.auth.strangers.retain(|r| {
            let keep = needed.contains(&r.peer);
            if !keep {
                cached.remove(&r.peer);
            }
            keep
        });
    }
    fn must_close(&self, grant: &super::auth::AuthGrant) -> bool {
        let Ok(local) = self.local() else { return true };
        let Some(own) = local.records.accepted.as_ref() else {
            return true;
        };
        if self.ready().is_err()
            || local.records.conflict.is_some()
            || local.records.state == PublicationState::Conflict
            || own.record.generation != local.records.generation
            || !own.record.devices.iter().any(|d| {
                d.installation_id == local.device.installation_id()
                    && d.transport_public_key == local.device.transport_public_key()
            })
            || local
                .records
                .tombstones
                .iter()
                .any(|t| t.target_installation == local.device.installation_id())
        {
            return true;
        }
        let record = if grant.peer == local.keys.peer_id() {
            if local.records.tombstones.iter().any(|t| {
                t.target_installation == grant.installation || t.target_transport == grant.transport
            }) {
                return true;
            }
            own
        } else {
            let Some(remote) = self.remote_entry(grant.peer) else {
                return true;
            };
            if remote.conflict.is_some()
                || remote.accepted.seq < remote.floor
                || self.is_out(grant.peer, grant.installation)
            {
                return true;
            }
            &remote.accepted
        };
        record.record.generation != grant.generation
            || !record.record.devices.iter().any(|d| {
                d.installation_id == grant.installation && d.transport_public_key == grant.transport
            })
    }
    fn close_auth(&self) {
        self.restrict_message_acquisitions(None);
        for session in self.auth.registry.0.lock().unwrap().drain(..) {
            session.conn.close(0u32.into(), b"account stopped");
            if session.ready {
                self.bus.publish(crate::CoreEvent::AccountAuthChanged {
                    peer_id: session.grant.peer.to_string(),
                    installation_id: session.grant.installation.to_string(),
                    ready: false,
                });
            }
        }
    }
    fn restrict_grants(&self) {
        self.restrict_message_acquisitions(self.local().ok());
        for grant in self.auth.registry.apply(
            |session| self.session_policy(session),
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            self.local().ok().map(|local| local.keys.peer_id()),
        ) {
            // As `Input::Closed`: another ready session with the device may be left (the
            // winner of a simultaneous dial, `install_grant`); it stays ready.
            if self.ready_session(grant.peer, grant.installation) {
                continue;
            }
            self.bus.publish(crate::CoreEvent::AccountAuthChanged {
                peer_id: grant.peer.to_string(),
                installation_id: grant.installation.to_string(),
                ready: false,
            });
        }
    }
    /// Drops the stored records of accounts that are not known: neither a contact nor the peer
    /// of a conversation with a group nor in a group with this account. Run when the account
    /// loads; a failure leaves them to the next load.
    async fn prune_remote(&mut self) {
        let Ok(request) = self.ready() else { return };
        if self.load_groups(request).await.is_err() {
            return;
        }
        let Ok(local) = self.local() else { return };
        // Both in peer order, as the account keeps its contacts.
        let contacts: Vec<PeerId> = local.contacts.iter().map(|c| c.peer).collect();
        if local.remote.iter().all(|r| contacts.binary_search(&r.peer).is_ok()) {
            return;
        }
        let Ok(mut grouped) = self.group_peers(request).await else {
            return;
        };
        grouped.sort();
        let Ok(local) = self.local() else { return };
        let known = |peer: &PeerId| {
            contacts.binary_search(peer).is_ok()
                || grouped.binary_search(peer).is_ok()
                || self.placed(*peer).is_some()
        };
        let remote = local.remote.iter().filter(|r| known(&r.peer)).cloned().collect();
        let _ = self.commit_remote(remote, request).await;
    }
    async fn commit_remote(
        &mut self,
        remote: Vec<super::connection::RemoteRecord>,
        request: Request,
    ) -> Result<(), CoreError> {
        if super::connection::encode_cache(&self.local()?.remote)
            == super::connection::encode_cache(&remote)
        {
            return Ok(());
        }
        self.ensure_ready(request)?;
        let revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| unavailable(ErrorCode::StorageFull))?;
        let mut state = self.copy_state().unwrap();
        let AccountState::Active(local) = &mut state else {
            unreachable!()
        };
        for contact in &mut local.contacts {
            let accepted = |records: &[super::connection::RemoteRecord]| {
                let at = records.binary_search_by_key(&contact.peer, |r| r.peer);
                at.ok().map(|at| records[at].accepted.clone())
            };
            // The first list of a contact is all news, so it shows nothing.
            if let (Some(before), Some(after)) = (accepted(&local.remote), accepted(&remote))
                && before.hash != after.hash
            {
                contact.list_changed(&before.record, &after.record);
            }
        }
        local.remote = remote;
        local.revision = revision;
        let result = self.persist(&state, request).await;
        if result.is_ok() {
            self.state = Some(state);
            self.revision = revision;
        }
        self.restrict_grants();
        result
    }
    /// The same after the records in `left` lost their places. A session with those people goes on under
    /// their records in memory, so these are there before the sessions are looked at.
    async fn commit_remote_without(
        &mut self,
        left: impl IntoIterator<Item = super::connection::RemoteRecord>,
        remote: Vec<super::connection::RemoteRecord>,
        request: Request,
    ) -> Result<(), CoreError> {
        let before = self.auth.strangers.len();
        self.auth.strangers.extend(left);
        let result = self.commit_remote(remote, request).await;
        if result.is_err() {
            self.auth.strangers.truncate(before);
        }
        result
    }
    /// Observes `signed` for `peer` (another account) in account state, or, unless `durable` or
    /// the account holds `peer`'s record already, in memory (`strangers`): what a connection
    /// that came in shows of an account that is not known is not written.
    async fn observe_remote(
        &mut self,
        peer: PeerId,
        signed: super::publication::SignedRecord,
        request: Request,
        durable: bool,
    ) -> Result<(), CoreError> {
        if self.follows_group_record(peer) {
            self.keep_member_records(vec![signed.clone()], request).await?;
            if self.local()?.remote.iter().any(|r| r.peer == peer) {
                return Ok(());
            }
            if self.placed(peer).is_some() {
                return Err(unavailable(ErrorCode::StorageFull));
            }
            // Its session goes on under the record in memory.
            let revoked = self.revoked_of(peer);
            match self.auth.strangers.iter_mut().find(|r| r.peer == peer) {
                Some(held) => drop(held.follow(signed, &revoked)),
                None => {
                    self.prune_strangers();
                    let held = super::connection::RemoteRecord::kept(peer, signed);
                    self.auth.strangers.push(held);
                }
            }
            self.restrict_grants();
            return Ok(());
        }
        let now = self.services.clock.unix_seconds();
        let out = self.out_of(peer);
        let mut remote = self.local()?.remote.clone();
        let stranger = self.auth.strangers.iter().position(|r| r.peer == peer);
        let mut left = None;
        let result = if let Some(existing) = remote.iter_mut().find(|r| r.peer == peer) {
            existing.observe(signed, now, &out)
        } else if !durable {
            let result = match stranger {
                Some(at) => self.auth.strangers[at].observe(signed, now, &out),
                None => {
                    self.prune_strangers();
                    let first = super::connection::RemoteRecord::first(peer, signed, now);
                    self.auth.strangers.push(first);
                    Ok(())
                }
            };
            self.restrict_grants();
            return result;
        } else {
            // What was seen of the account while it was held in memory carries over.
            let (entry, result) = match stranger {
                Some(at) => {
                    let mut entry = self.auth.strangers[at].clone();
                    let result = entry.observe(signed, now, &out);
                    (entry, result)
                }
                None => (super::connection::RemoteRecord::first(peer, signed, now), Ok(())),
            };
            let contact = self.is_contact(peer);
            left = self.give_place(&mut remote, entry, contact)?;
            result
        };
        self.commit_remote_without(left, remote, request).await?;
        self.auth.strangers.retain(|r| r.peer != peer);
        result
    }
    async fn confirm_remote(&mut self, peer: PeerId, hash: [u8; 32]) -> Result<(), CoreError> {
        let request = self.ready()?;
        if peer == self.local()?.keys.peer_id() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let reviewed = self.local()?.remote.iter().find(|r| r.peer == peer)
            .and_then(|r| r.conflict.as_ref()).is_some_and(|r| r.hash == hash);
        let backend = self.services.backend()?;
        let lookup = self.service(request, backend.lookup(peer)).await?;
        self.ensure_ready(request)?;
        let super::Lookup::Found(packet) = lookup else {
            return Err(unavailable(ErrorCode::RecordUnavailable));
        };
        let signed = super::publication::SignedRecord::new(packet, peer)?;
        // Retain newly observed evidence even when consent is stale.
        let observed = self.observe_remote(peer, signed.clone(), request, true).await;
        if let Err(error) = observed && error.code != ErrorCode::RecordConflict {
            return Err(error);
        }
        let mut remote = self.local()?.remote.clone();
        let entry = remote.iter_mut().find(|r| r.peer == peer)
            .ok_or_else(|| unavailable(ErrorCode::RecordUnavailable))?;
        if entry.conflict.is_none() && entry.accepted.hash == hash {
            // Taken without a question while the user looked at it.
            return Ok(());
        }
        let now = self.services.clock.unix_seconds();
        if !reviewed || signed.hash != hash || signed.seq < entry.floor
            || !signed.current(now) || signed.record.is_expired(now) {
            return Err(unavailable(ErrorCode::RecordConflict));
        }
        super::parse_record(&signed.packet, peer, self.services.clock.unix_seconds())?;
        entry.accepted = signed;
        entry.conflict = None;
        self.restrict_peer_grants(peer);
        self.commit_remote(remote, request).await?;
        self.member_confirmed(peer);
        Ok(())
    }
    /// Closes every session with `peer`'s devices.
    fn restrict_peer_grants(&self, peer: PeerId) {
        self.cancel_message_proofs(peer);
        for grant in self.auth.registry.apply(
            |session| (session.grant.peer != peer, session.grant.peer == peer),
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            self.local().ok().map(|local| local.keys.peer_id()),
        ) {
            self.bus.publish(crate::CoreEvent::AccountAuthChanged {
                peer_id: grant.peer.to_string(), installation_id: grant.installation.to_string(), ready: false,
            });
        }
    }
    /// Looks `peer`'s record up in a spawned task (Ruling 17), with the 10 s cap of every lookup;
    /// a lifecycle change ends it. `remote_lookup` takes the answer.
    fn start_remote_lookup(
        &self,
        ticket: u64,
        backend: Arc<dyn super::RecordBackend>,
        peer: PeerId,
        then: super::connection::LookupFor,
    ) {
        let cancel = self.auth.cancel.child_token();
        let input = self.auth.send.clone();
        tokio::spawn(async move {
            let lookup = tokio::select! {biased;
                _ = cancel.cancelled() => Err(unavailable(ErrorCode::StorageLocked)),
                lookup = tokio::time::timeout(Duration::from_secs(10), backend.lookup(peer)) =>
                    lookup.unwrap_or_else(|_| Err(unavailable(ErrorCode::RecordUnavailable))),
            };
            let _ = input
                .send(super::connection::Input::RemoteLookup(ticket, peer, then, lookup))
                .await;
        });
    }
    /// A lookup of another account's record that this device started came back: the record is
    /// taken as every lookup takes it, for a Refresh's answer or for the connect that is out.
    async fn remote_lookup(
        &mut self,
        ticket: u64,
        peer: PeerId,
        then: super::connection::LookupFor,
        lookup: Result<super::Lookup, CoreError>,
    ) {
        let record = async {
            let request = self.ready()?;
            if request.ticket != ticket {
                return Err(unavailable(ErrorCode::StorageLocked));
            }
            self.finish_remote_record(peer, lookup, request, true).await
        }
        .await;
        match then {
            super::connection::LookupFor::Refresh(reply) => {
                let _ = reply.send(record.map(|_| ()));
            }
            super::connection::LookupFor::Connect => self.connect_record(ticket, peer, record),
            super::connection::LookupFor::Alongside => {}
        }
    }
    /// `peer`'s record as this device holds it, when it is one a failed lookup would fall back
    /// to (`held_record`: no conflict, not below its floor, current and not expired): a dial
    /// goes ahead under it at once, with the lookup out beside it (spec 2.5, 14.1). The lookup
    /// is taken as every lookup is when it returns, so a record that ends a session made
    /// meanwhile ends it as any record change does. Until then the record counts as cached
    /// (M3 5.2): no lookup confirmed it.
    fn stored_record(
        &mut self,
        ticket: u64,
        peer: PeerId,
    ) -> Option<super::publication::SignedRecord> {
        let record = self.held_record(peer)?;
        let backend = self.services.backend().ok()?;
        self.auth.cached_lookups.insert(peer);
        self.start_remote_lookup(ticket, backend, peer, super::connection::LookupFor::Alongside);
        Some(record)
    }
    /// Drops a conflict held for `peer` that is only an old record, as earlier versions saved it.
    /// That gives no authority to an expired record.
    async fn drop_old_remote_conflict(
        &mut self,
        peer: PeerId,
        request: Request,
    ) -> Result<(), CoreError> {
        let out = self.out_of(peer);
        for held in self.auth.strangers.iter_mut().filter(|r| r.peer == peer) {
            held.drop_old(&out);
        }
        let mut remote = self.local()?.remote.clone();
        if remote.iter_mut().any(|r| r.peer == peer && r.drop_old(&out)) {
            self.commit_remote(remote, request).await?;
        }
        Ok(())
    }
    /// Takes the lookup of `peer`'s record, as `observe_remote` with `durable`.
    async fn finish_remote_record(
        &mut self, peer: PeerId, lookup: Result<super::Lookup, CoreError>, request: Request,
        durable: bool,
    ) -> Result<super::publication::SignedRecord, CoreError> {
        self.ensure_ready(request)?;
        self.auth.cached_lookups.remove(&peer);
        self.drop_old_remote_conflict(peer, request).await?;
        let cached;
        match lookup {
            Ok(super::Lookup::Found(packet)) => {
                let signed = super::publication::SignedRecord::new(packet, peer)?;
                let hash = signed.hash;
                let observed = self.observe_remote(peer, signed, request, durable).await;
                if let Err(error) = &observed && error.code == ErrorCode::RecordConflict {
                    use std::io::Write;
                    let _ = writeln!(std::io::stderr().lock(), "record_conflict remote_observation source=lookup");
                }
                observed?;
                // An old record is nothing new, as if the lookup had found nothing (M3 5.1).
                cached = self.remote_entry(peer).is_some_and(|r| r.accepted.hash != hash);
            }
            Ok(super::Lookup::CompletedAbsent) | Err(_) => {
                cached = true;
            }
        }
        let accepted = self
            .remote_entry(peer)
            .ok_or_else(|| unavailable(ErrorCode::RecordUnavailable))?;
        if accepted.conflict.is_some()
            || accepted.accepted.seq < accepted.floor
            || !accepted
                .accepted
                .current(self.services.clock.unix_seconds())
            || accepted
                .accepted
                .record
                .is_expired(self.services.clock.unix_seconds())
        {
            self.restrict_grants();
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        super::parse_record(
            &accepted.accepted.packet,
            peer,
            self.services.clock.unix_seconds(),
        )?;
        let record = accepted.accepted.clone();
        if cached {
            self.auth.cached_lookups.insert(peer);
            self.bus.publish(crate::CoreEvent::AccountCacheUsed {
                peer_id: peer.to_string(),
            });
        } else {
            for session in self.auth.registry.0.lock().unwrap().iter_mut().filter(|s| s.grant.peer == peer) {
                session.cached = false;
            }
        }
        Ok(record)
    }
    /// Starts the connect that came first, once none is out (`connect`).
    fn next_connect(&mut self) {
        while self.auth.connecting.is_none()
            && let Some(connect) = self.auth.connects.pop_front()
        {
            if connect.ticket != self.shared.requests.borrow().ticket {
                let _ = connect.reply.send(Err(unavailable(ErrorCode::StorageLocked)));
                continue;
            }
            self.connect(connect);
        }
    }
    /// Connects to every device in the record of the account `connect` names that has no ready
    /// session yet; the sessions already ready (with this or other devices of the account) stay
    /// as they are. The actor waits on none of it (Ruling 17): the devices are dialed one at a
    /// time (`connect_next`) under the record this device holds for another account when it is
    /// fit to authenticate with (`stored_record`, its lookup out beside them), else once a
    /// lookup in a spawned task found it (`remote_lookup`). Its reply gets `Ok` when at least
    /// one device of the account is connected afterwards.
    fn connect(&mut self, connect: super::connection::Connecting) {
        self.restrict_grants();
        let own = if self.local_authorized() {
            self.local().map(|local| local.keys.peer_id())
        } else {
            Err(unavailable(ErrorCode::AccountRestricted))
        };
        let own = match own {
            Ok(own) => own,
            Err(error) => {
                let _ = connect.reply.send(Err(error));
                return;
            }
        };
        let (peer, ticket) = (connect.peer, connect.ticket);
        self.auth.connecting = Some(connect);
        if peer == own {
            // This account's record is the one it holds.
            let record = self.local().map(|local| local.records.accepted.clone().unwrap());
            return self.connect_record(ticket, peer, record);
        }
        if let Some(record) = self.stored_record(ticket, peer) {
            return self.connect_record(ticket, peer, Ok(record));
        }
        match self.services.backend() {
            Ok(backend) => self.start_remote_lookup(
                ticket,
                backend,
                peer,
                super::connection::LookupFor::Connect,
            ),
            Err(error) => self.connect_record(ticket, peer, Err(error)),
        }
    }
    /// The record of the connect that is out, or why there is none: its devices go next.
    fn connect_record(
        &mut self,
        ticket: u64,
        peer: PeerId,
        record: Result<super::publication::SignedRecord, CoreError>,
    ) {
        if !self.auth.connecting.as_ref().is_some_and(|c| {
            c.ticket == ticket && c.peer == peer && c.tried == 0 && c.dialing.is_none()
        }) {
            return;
        }
        let devices = record.map(|record| {
            record
                .record
                .devices
                .iter()
                .map(|d| d.installation_id)
                .filter(|installation| self.dial_target(peer, &record, *installation).is_some())
                .collect()
        });
        let c = self.auth.connecting.as_mut().unwrap();
        match devices {
            Ok(devices) => c.devices = devices,
            Err(error) => c.last = error,
        }
        self.connect_next();
    }
    /// Dials the next device of the connect that is out without a ready session (`spawn_dial`;
    /// `connect_dialed` takes the answer), or ends the connect once each was tried. Decided then:
    /// a record one device showed may have taken every session with the account out of use,
    /// including ones that were ready before.
    fn connect_next(&mut self) {
        let Some(mut c) = self.auth.connecting.take() else {
            return;
        };
        while let Some(&installation) = c.devices.get(c.tried) {
            let ready = self.ready_session(c.peer, installation);
            c.met.extend(ready.then_some(installation));
            let lost = c.again && !c.met.contains(&installation);
            if ready || lost || self.is_refused_by(installation) {
                c.tried += 1;
                continue;
            }
            // Leave the cursor here until the background dial returns to mls_event.
            if self.messages.mls.dialing.contains(&(c.ticket, c.peer, installation)) {
                self.auth.connecting = Some(c);
                return;
            }
            c.tried += 1;
            let under = self.held_record(c.peer).map(|r| r.hash);
            if let Ok(request) = self.ready()
                && self.spawn_dial(c.peer, installation, request, mls::DialFor::Connect, None)
            {
                c.dialing = Some(installation);
                c.under = under.unwrap_or_default();
                self.auth.connecting = Some(c);
                return;
            }
            c.last = unavailable(ErrorCode::AccountRestricted);
        }
        let connected = c.devices.iter().any(|i| self.ready_session(c.peer, *i));
        // Two devices that dial each other at once keep one connection. The other one may be gone
        // before the one they keep is here.
        if !connected && !c.met.is_empty() && !c.again {
            (c.again, c.tried) = (true, 0);
            self.auth.connecting = Some(c);
            return self.connect_next();
        }
        let _ = c.reply.send(if connected { Ok(()) } else { Err(c.last) });
    }
    /// Whether a ready, currently authorized session with that device exists.
    fn ready_session(&self, peer: PeerId, installation: InstallationId) -> bool {
        self.auth.registry.0.lock().unwrap().iter().any(|s| {
            s.grant.peer == peer
                && s.grant.installation == installation
                && s.ready
                && s.conn.close_reason().is_none()
                && self.grant_authorized(&s.grant)
        })
    }
    /// Whether the session on `conn` was 1:1 and its proof does not count any more.
    fn is_stale(&self, conn: &iroh::endpoint::Connection) -> bool {
        self.auth.registry.0.lock().unwrap().iter().any(|s| {
            s.conn.stable_id() == conn.stable_id()
                && !s.group
                && !(s.ready && self.grant_authorized(&s.grant))
        })
    }
    /// The transport key of the device `installation` in `record` (`peer`'s), unless it is this
    /// device or a device that is revoked.
    fn dial_target(
        &self,
        peer: PeerId,
        record: &super::publication::SignedRecord,
        installation: InstallationId,
    ) -> Option<[u8; 32]> {
        let local = self.local().ok()?;
        let revoked = self.is_revoked(peer, installation)
            || peer == local.keys.peer_id()
                && local
                    .records
                    .tombstones
                    .iter()
                    .any(|t| t.target_installation == installation);
        record
            .record
            .devices
            .iter()
            .find(|d| d.installation_id == installation)
            .map(|d| d.transport_public_key)
            .filter(|key| *key != local.device.transport_public_key() && !revoked)
    }
    async fn install_grant(
        &mut self,
        conn: iroh::endpoint::Connection,
        grant: super::auth::AuthGrant,
        proof_owner: Option<(crate::message::types::MessageKey, u64, InstallationId)>,
    ) -> Result<(), CoreError> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mls.barred.contains(&grant.installation) {
            conn.close(0u32.into(), b"test close");
            return Err(unavailable(ErrorCode::TransportFailed));
        }
        if let Err(error) = self.check_message_proof(proof_owner) {
            conn.close(0u32.into(), b"stale message proof");
            return Err(error);
        }
        if self.grants_groups_only(&grant) {
            return self.install_session(conn, grant, true);
        }
        if !self.grant_authorized(&grant) {
            conn.close(0u32.into(), b"account restricted");
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        // Release only current authorized Blocked work before announcing a ready session.
        let device = Some(grant.installation);
        let for_text = proof_owner.is_some();
        if let Err(error) = self.release_message_peer(grant.peer, device, for_text).await {
            conn.close(0u32.into(), b"message release failed");
            return Err(error);
        }
        if let Err(error) = self.check_message_proof(proof_owner) {
            conn.close(0u32.into(), b"stale message proof");
            return Err(error);
        }
        if !self.grant_authorized(&grant) {
            conn.close(0u32.into(), b"account restricted");
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        self.install_session(conn, grant, false)
    }
    /// Puts an authenticated connection among the sessions. `group`: see `Session::group`.
    fn install_session(
        &mut self,
        conn: iroh::endpoint::Connection,
        grant: super::auth::AuthGrant,
        group: bool,
    ) -> Result<(), CoreError> {
        // Two devices that dialed each other at once each get both connections (Ruling 21):
        // the one dialed by the device with the smaller installation id wins on both sides,
        // and the other device closes its own dial, the loser. The smaller device cannot tell
        // that loser from a dial of a device that restarted (its own older connection to it is
        // dead then), so it keeps both, the newer first, until one closes. Any other older
        // connection with the device is replaced, as is one from the same dialer (reconnect).
        let dialed = conn.side().is_client();
        let smaller = self
            .local()
            .is_ok_and(|local| local.device.installation_id() < grant.installation);
        let same = |s: &super::connection::Session| {
            s.grant.peer == grant.peer && s.grant.installation == grant.installation
        };
        let wins = |s: &super::connection::Session| {
            let other = s.conn.side().is_client();
            same(s)
                && (s.ready || s.group)
                && s.conn.close_reason().is_none()
                && other != dialed
                && other == smaller
        };
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let own = self
            .local()
            .is_ok_and(|local| local.keys.peer_id() == grant.peer);
        let mut sessions = self.auth.registry.0.lock().unwrap();
        if dialed && sessions.iter().any(wins) {
            drop(sessions);
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            {
                self.auth.registry.2.lock().unwrap().side(own).simultaneous += 1;
            }
            conn.close(0u32.into(), b"simultaneous dial");
            return Ok(());
        }
        sessions.retain(|s| {
            if same(s) && !wins(s) {
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                self.auth
                    .registry
                    .2
                    .lock()
                    .unwrap()
                    .side(own)
                    .remove("replaced");
                s.conn.close(0u32.into(), b"new account proof");
                false
            } else {
                true
            }
        });
        drop(sessions);
        if !self.make_place(&grant, group) {
            conn.close(0u32.into(), super::connection::NO_PLACE);
            return Err(unavailable(ErrorCode::Busy));
        }
        let mut sessions = self.auth.registry.0.lock().unwrap();
        let at = sessions.iter().position(same).unwrap_or(sessions.len());
        sessions.insert(
            at,
            super::connection::Session {
                conn: conn.clone(),
                grant: grant.clone(),
                ready: !group,
                group,
                refused: Default::default(),
                unanswered: Default::default(),
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                muted: Default::default(),
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                lose: Default::default(),
                cached: self.auth.cached_lookups.contains(&grant.peer),
            },
        );
        drop(sessions);
        if !group {
            self.bus.publish(crate::CoreEvent::AccountAuthChanged {
                peer_id: grant.peer.to_string(),
                installation_id: grant.installation.to_string(),
                ready: true,
            });
        }
        if dialed {
            self.relay_seen(&conn);
        }
        super::connection::reader(
            conn,
            (grant.peer, grant.installation),
            self.auth.send.clone(),
            self.auth.cancel.child_token(),
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            self.auth.registry.2.clone(),
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            own,
        );
        if !group {
            // Either side of a session with another own device pulls the other's log (M6).
            self.mailbox_session_ready(&grant);
            self.intro_session_up(grant.peer, grant.installation);
            self.proven_again(grant.peer, grant.installation);
        }
        self.group_soon();
        Ok(())
    }
    async fn auth_input(&mut self, input: super::connection::Input) {
        use super::connection::Input;
        self.restrict_grants();
        match input {
            Input::MessageAttempt(result)=>self.message_attempt_result(result).await,
            Input::MessageLookup(key,ticket,result)=>self.message_lookup(key,ticket,result).await,
            Input::PublicationLookup(ticket, lookup) => self.publication_lookup(ticket, lookup).await,
            Input::KeepAlive(ticket, result) => self.kept_alive(ticket, result),
            Input::RemoteLookup(ticket, peer, then, lookup) => {
                self.remote_lookup(ticket, peer, then, lookup).await
            }
            Input::MessageProof(result)=>self.message_proof(result).await,
            Input::Mls(event)=>self.mls_event(event).await,
            Input::Mailbox(event)=>self.mailbox_event(event).await,
            Input::Push(event)=>self.push_event(event).await,
            Input::Group(event)=>self.group_event(event).await,
            Input::Queue(event)=>self.queue_event(event).await,
            Input::Relay(event) => self.relay_event(event),
            Input::Incoming(conn) => self.incoming(conn),
            Input::IncomingLookup(handshake, result) => {
                self.incoming_lookup(handshake, result).await
            }
            Input::IncomingProof(handshake, hello, evidence, grant) => {
                self.incoming_proof(handshake, hello, evidence, grant).await
            }
            Input::Control {
                connection,
                body,
                reply,
            } => {
                let result = self.receive_control(&connection, &body).await;
                if result.is_err() && self.is_stale(&connection) {
                    connection.close(0u32.into(), super::connection::STALE_PROOF);
                }
                let result=result.and_then(|body| {
                    let direct=super::auth::payload(&body,16).is_ok() || super::auth::payload(&body,17).is_ok();
                    let gate=if direct && !self.is_for_groups_only(&connection) {Some(self.message_response_gate(&connection, #[cfg(all(feature="test-hooks",debug_assertions))] &body)?)} else {None};
                    Ok(super::connection::Response {body,gate})
                });
                let _ = reply.send(result);
            }
            Input::StaleProof(peer, installation) => self.prove_again(peer, installation).await,
            Input::Closed(id) => {
                let mut sessions = self.auth.registry.0.lock().unwrap();
                if let Some(at) = sessions.iter().position(|s| s.conn.stable_id() == id) {
                    let removed = sessions.remove(at);
                    #[cfg(all(feature = "test-hooks", debug_assertions))]
                    self.auth
                        .registry
                        .2
                        .lock()
                        .unwrap()
                        .side(
                            self.local()
                                .is_ok_and(|local| local.keys.peer_id() == removed.grant.peer),
                        )
                        .remove(super::connection::close_name(&removed.conn));
                    let closed = removed.grant;
                    // After a simultaneous dial another session with the device may be left
                    // (`install_grant`): it stays ready.
                    if !sessions.iter().any(|s| {
                        s.grant.peer == closed.peer
                            && s.grant.installation == closed.installation
                            && s.ready
                            && s.conn.close_reason().is_none()
                    }) {
                        self.bus.publish(crate::CoreEvent::AccountAuthChanged {
                            peer_id: closed.peer.to_string(),
                            installation_id: closed.installation.to_string(),
                            ready: false,
                        });
                    }
                }
            }
        }
        self.prune_strangers();
    }
    /// A connection came in on the account ALPN. Its handshake runs in spawned steps (Ruling 17),
    /// so the actor never waits for the peer or the record network: the peer's preface and the
    /// lookup of its record (`incoming_lookup`), then the exchange (`incoming_proof`). The
    /// account is read and written here between them. At most `INCOMING_HANDSHAKES` are out,
    /// `STRANGER_HANDSHAKES` of them from no device of a known account, each ends within
    /// `INCOMING_LIMIT`, and a lifecycle change cancels them.
    fn incoming(&mut self, conn: iroh::endpoint::Connection) {
        let known = self.known_device(&conn);
        let strangers = self.auth.handshakes.iter().filter(|h| !h.known).count();
        if self.auth.handshakes.len() >= INCOMING_HANDSHAKES
            || !known && strangers >= STRANGER_HANDSHAKES
        {
            conn.close(0u32.into(), b"account busy");
            return;
        }
        self.auth.handshakes.push(super::connection::Slot {
            connection: conn.stable_id(),
            known,
            peer: None,
        });
        let checked = self.ready().and_then(|request| {
            if !self.local_authorized() {
                return Err(unavailable(ErrorCode::AccountRestricted));
            }
            Ok((request.ticket, self.local()?.keys.peer_id()))
        });
        let (ticket, own) = match checked {
            Ok(checked) => checked,
            Err(error) => return self.incoming_ended(&conn, Err(error)),
        };
        let handshake = super::connection::Handshake {
            conn,
            ticket,
            deadline: tokio::time::Instant::now() + INCOMING_LIMIT,
        };
        let backend = self.services.backend();
        let members = self.recorded_members();
        let cancel = self.auth.cancel.child_token();
        let input = self.auth.send.clone();
        tokio::spawn(async move {
            let work = async {
                let preface = super::auth::receive_preface(&handshake.conn).await?;
                let peer = preface.hello.peer;
                // The lookup of the peer's record, which `incoming_lookup` stores. This account's
                // own record is the one it holds, and so is a member's that groups gave.
                let lookup = if peer == own || members.contains(&peer) {
                    None
                } else {
                    let backend = backend?;
                    let lookup =
                        tokio::time::timeout(Duration::from_secs(10), backend.lookup(peer));
                    Some(
                        lookup
                            .await
                            .unwrap_or_else(|_| Err(unavailable(ErrorCode::RecordUnavailable))),
                    )
                };
                Ok((preface, lookup))
            };
            let result = tokio::select! {biased;
                _ = cancel.cancelled() => Err(unavailable(ErrorCode::StorageLocked)),
                result = tokio::time::timeout_at(handshake.deadline, work) =>
                    result.unwrap_or_else(|_| Err(unavailable(ErrorCode::NetworkTimeout))),
            };
            let _ = input
                .send(super::connection::Input::IncomingLookup(handshake, result))
                .await;
        });
    }
    /// An incoming handshake's preface and record lookup came back: the record is taken here as
    /// every lookup takes it (in memory for an account that is not known), and the exchange
    /// goes out under it.
    async fn incoming_lookup(
        &mut self,
        handshake: super::connection::Handshake,
        result: Result<
            (
                super::auth::Preface,
                Option<Result<super::Lookup, CoreError>>,
            ),
            CoreError,
        >,
    ) {
        let checked = async {
            let (preface, lookup) = result?;
            let peer = preface.hello.peer;
            let id = handshake.conn.stable_id();
            if let Some(slot) = self.auth.handshakes.iter_mut().find(|h| h.connection == id) {
                slot.peer = Some(peer);
            }
            let request = self.ready()?;
            if request.ticket != handshake.ticket {
                return Err(unavailable(ErrorCode::StorageLocked));
            }
            if !self.local_authorized() {
                return Err(unavailable(ErrorCode::AccountRestricted));
            }
            let record = match lookup {
                None if peer == self.local()?.keys.peer_id() => {
                    self.local()?.records.accepted.clone().unwrap()
                }
                None => self
                    .member_record(peer)
                    .ok_or_else(|| unavailable(ErrorCode::AccountRestricted))?,
                Some(lookup) => {
                    let durable = self.known(peer);
                    let found = self.finish_remote_record(peer, lookup, request, durable);
                    match found.await {
                        // The user did not confirm that contact's record. Groups go on under it.
                        Err(error) => self.unconfirmed_record(peer).ok_or(error)?,
                        Ok(record) => record,
                    }
                }
            };
            let Some(AccountState::Active(local)) = self.copy_state() else {
                return Err(unavailable(ErrorCode::AccountRestricted));
            };
            Ok((preface, record, local))
        }
        .await;
        let (preface, record, local) = match checked {
            Ok(checked) => checked,
            Err(error) => return self.incoming_ended(&handshake.conn, Err(error)),
        };
        let hello = (preface.hello.peer, preface.hello.cert.installation_id);
        let follow = hello.0 != local.keys.peer_id() && self.group_shared(hello.0);
        let follow = follow.then(|| self.revoked_of(hello.0));
        let clock = self.services.clock.clone();
        let cancel = self.auth.cancel.child_token();
        let input = self.auth.send.clone();
        tokio::spawn(async move {
            let mut evidence = None;
            let work = super::auth::authenticate_incoming(
                &handshake.conn,
                &local,
                &record,
                &*clock,
                preface,
                &mut evidence,
                follow.as_ref(),
            );
            let result = tokio::select! {biased;
                _ = cancel.cancelled() => Err(unavailable(ErrorCode::StorageLocked)),
                result = tokio::time::timeout_at(handshake.deadline, work) =>
                    result.unwrap_or_else(|_| Err(unavailable(ErrorCode::NetworkTimeout))),
            };
            let _ = input
                .send(super::connection::Input::IncomingProof(
                    handshake, hello, evidence, result,
                ))
                .await;
        });
    }
    /// An incoming handshake's exchange came back: the record the peer showed is observed and
    /// the session installed.
    async fn incoming_proof(
        &mut self,
        handshake: super::connection::Handshake,
        (peer, installation): (PeerId, InstallationId),
        evidence: Option<super::publication::SignedRecord>,
        grant: Result<super::auth::AuthGrant, CoreError>,
    ) {
        // My device that showed an older record of the accepted shape (Ruling R30), dialed
        // back if its authentication still fails (Ruling R31).
        let mut stale_own = None;
        let result = async {
            let request = self.ready()?;
            if request.ticket != handshake.ticket {
                return Err(unavailable(ErrorCode::StorageLocked));
            }
            if let Some(signed) = evidence {
                let local = self.local()?;
                if local.keys.peer_id() == peer && local.records.is_stale_renewal(&signed) {
                    stale_own = Some(request);
                }
                let durable = self.known(peer);
                let observed = self.observe_auth_record(peer, signed, request, durable).await;
                if self.unconfirmed_record(peer).is_none() {
                    observed?;
                }
            }
            self.install_grant(handshake.conn.clone(), grant?, None)
                .await
        }
        .await;
        let failed = result.is_err();
        self.incoming_ended(&handshake.conn, result);
        // The close loses the newer record this side sent; dialing that device hands it over in
        // the record exchange, and its next session is accepted.
        if failed && let Some(request) = stale_own {
            self.start_dial(peer, installation, request);
        }
    }
    /// An incoming handshake ended: its slot is free, and a failure closes the connection and
    /// forgets what it showed of an account that is not known.
    fn incoming_ended(&mut self, conn: &iroh::endpoint::Connection, result: Result<(), CoreError>) {
        self.auth.handshakes.retain(|h| h.connection != conn.stable_id());
        // Capture the peer's close reason before closing the failed handshake locally.
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.messages.mls.settled += 1;
            self.trace_own_accept(conn, &result);
        }
        if result.is_err() {
            conn.close(0u32.into(), b"account authentication failed");
        }
        self.prune_strangers();
    }
    async fn observe_auth_record(
        &mut self,
        peer: PeerId,
        signed: super::publication::SignedRecord,
        request: Request,
        durable: bool,
    ) -> Result<(), CoreError> {
        if peer == self.local()?.keys.peer_id() {
            self.apply_record_change(&signed, request).await
        } else {
            self.observe_remote(peer, signed, request, durable).await
        }
    }
    /// Takes what a device showed of this account's record. History (`is_history`) is no news. A
    /// list with a device that this account revoked is none either: the lost device can sign its
    /// old list again and dial with it at any time, and must not close this account's other
    /// sessions by that.
    async fn apply_record_change(
        &mut self,
        signed: &super::publication::SignedRecord,
        request: Request,
    ) -> Result<(), CoreError> {
        let mut records = self.local()?.records.clone();
        let previous = records
            .accepted
            .as_ref()
            .ok_or_else(|| unavailable(ErrorCode::AccountRestricted))?;
        let result = if records.conflict.is_none()
            && (signed.hash == previous.hash || records.is_history(signed))
            || records.accept_own(signed, self.services.clock.unix_seconds())
            || records.lists_revoked(&signed.record)
        {
            Ok(())
        } else if let Some(taken) =
            records.take_shorter(signed, self.local()?, self.services.clock.unix_seconds())
        {
            taken
        } else {
            // As in `hold`, an older record does not take the place of a held conflict.
            records.observed_seq = records.observed_seq.max(signed.seq);
            if records.conflict.as_ref().is_none_or(|c| signed.seq >= c.seq) {
                records.conflict = Some(signed.clone());
            }
            records.state = PublicationState::Conflict;
            for pending in &mut records.pending {
                pending.status = PacketStatus::Held;
            }
            Err(unavailable(ErrorCode::RecordConflict))
        };
        self.commit_records(records, request).await?;
        result
    }
    async fn receive_control(
        &mut self,
        conn: &iroh::endpoint::Connection,
        body: &[u8],
    ) -> Result<Vec<u8>, CoreError> {
        let request = self.ready()?;
        let (grant, ready, group) = self
            .auth
            .registry
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|s| s.conn.stable_id() == conn.stable_id())
            .map(|s| (s.grant.clone(), s.ready, s.group))
            .ok_or_else(|| unavailable(ErrorCode::AuthFailed))?;
        if group {
            return self.receive_for_groups(conn, grant.peer, body, request).await;
        }
        if let Ok(bytes) = super::auth::payload(body, 2) {
            if self.must_close(&grant) {
                return Err(unavailable(ErrorCode::AccountRestricted));
            }
            let signed = super::publication::SignedRecord::decode(&bytes, grant.peer)?;
            let current = super::parse_record(
                &signed.packet,
                grant.peer,
                self.services.clock.unix_seconds(),
            );
            if grant.peer == self.local()?.keys.peer_id() {
                current?;
                self.apply_record_change(&signed, request).await?;
            } else {
                // Verified future/rollback evidence must retain the same durable
                // floor/conflict policy as lookup, even when unusable right now.
                let durable = self.known(grant.peer);
                self.observe_remote(grant.peer, signed, request, durable).await?;
                current?;
            }
            return Ok(super::auth::envelope(
                2,
                self.local()?
                    .records
                    .accepted
                    .as_ref()
                    .unwrap()
                    .packet
                    .as_bytes(),
            ));
        }
        if body == [0x83, 1, 4, 0xf6] {
            conn.close(0u32.into(), super::connection::STALE_PROOF);
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        // Kind 18: own-device sync (manager/mailbox.rs). A session that is not with a current
        // device of this account is answered `Refused`, not closed.
        if let Ok(inner) = super::auth::payload(body, crate::mailbox::KIND) {
            return self.receive_mailbox(conn, &inner, request).await;
        }
        if !ready || !self.grant_authorized(&grant) {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        if let Ok(inner)=super::auth::payload(body,16) {
            if body.len()>61440 { return Ok(crate::message::wire::Frame::Reject(crate::message::wire::RejectReason::InvalidMessage).envelope().to_vec()); }
            return self.receive_message(conn,&inner,request).await;
        }
        // Kind 17: MLS group protocol (manager/mls.rs); the frame limit is checked before parsing.
        if let Ok(inner)=super::auth::payload(body,17) {
            return self.receive_mls(conn,&inner,request).await;
        }
        // Kind 19: entries of shared groups (manager/group/), also with someone who is no contact.
        if let Ok(inner)=super::auth::payload(body,crate::group::FRAME_KIND) {
            return self.receive_group(conn,&inner,request).await;
        }
        let mut frame = (body.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(body);
        let intent = super::RevokeIntent::from_frame(&frame)?;
        let local = self.local()?;
        let peer = local.keys.peer_id();
        if grant.peer != peer {
            return Err(unavailable(ErrorCode::AuthFailed));
        }
        intent.verify(peer)?;
        let record = local
            .records
            .accepted
            .as_ref()
            .ok_or_else(|| unavailable(ErrorCode::AccountRestricted))?;
        if intent.generation != record.record.generation
            || intent.base_hash != record.hash
            || intent.issued_at < record.record.issued_at
            || intent.issued_at > self.services.clock.unix_seconds().saturating_add(300)
            || !record.record.devices.iter().any(|d| {
                d.installation_id == intent.target_installation
                    && d.transport_public_key == intent.target_transport
            })
        {
            return Err(unavailable(ErrorCode::AuthFailed));
        }
        let mut records = local.records.clone();
        if !records.tombstones.iter().any(|t| t == &intent) {
            if records.tombstones.iter().any(|t| {
                t.nonce == intent.nonce || t.target_installation == intent.target_installation
            }) {
                return Err(unavailable(ErrorCode::AuthFailed));
            }
            if records.tombstones.len() >= 256 {
                return Err(unavailable(ErrorCode::StorageFull));
            }
            let (target, mut devices) = (intent.target_installation, record.record.devices.iter());
            if target != local.device.installation_id()
                && let Some(device) = devices.find(|d| d.installation_id == target)
            {
                records.mark_gone(device, self.services.clock.unix_seconds());
            }
            records.tombstones.push(intent);
            // Preserve exact signed packets and receipt obligations, but never
            // retry a queued membership that the new tombstone invalidates.
            records.restrict_pending(local);
            self.commit_records(records, request).await?;
        }
        self.restrict_grants();
        if !self.grant_authorized(&grant) || conn.close_reason().is_some() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        Ok(body.to_vec())
    }
}

impl Manager {
    /// Returns the invite only once its record is committed, so the
    /// introduction it later carries is recognized across restarts.
    async fn create_invite(&mut self, name: Option<String>, single: bool) -> Result<String, CoreError> {
        let request = self.ready()?;
        let local = self.local()?;
        let now = self.services.clock.unix_seconds();
        let relay = super::invite::relay_hint(self.shared.network.home_relay());
        let (text, mut invite) = super::invite::create(&local.keys, &local.cert, name, relay, now)?;
        if single {
            invite.usage = super::intro::InviteUse::Single;
        }
        self.commit_local(request, |l| l.invites.issue(invite, now))
            .await?;
        Ok(text)
    }
    fn contact_view(&self, c: &super::contacts::Contact) -> super::ContactView {
        let verified = self.auth.registry.0.lock().unwrap().iter().any(|s| {
            s.ready
                && s.conn.close_reason().is_none()
                && s.grant.peer == c.peer
                && self.grant_authorized(&s.grant)
        });
        c.view(verified)
    }
    fn contact_views(&self) -> Result<Vec<super::ContactView>, CoreError> {
        self.ready()?;
        Ok(self
            .local()?
            .contacts
            .iter()
            .map(|c| self.contact_view(c))
            .collect())
    }
    async fn commit_contacts(
        &mut self,
        contacts: Vec<super::contacts::Contact>,
        request: Request,
    ) -> Result<(), CoreError> {
        self.commit_local(request, |l| l.contacts = contacts).await
    }
    /// One account commit applying `edit` to a copy of the local account.
    async fn commit_local(
        &mut self,
        request: Request,
        edit: impl FnOnce(&mut super::storage::schema::LocalAccount),
    ) -> Result<(), CoreError> {
        self.ensure_ready(request)?;
        let revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| unavailable(ErrorCode::StorageFull))?;
        let mut state = self.copy_state().unwrap();
        let AccountState::Active(local) = &mut state else {
            unreachable!()
        };
        edit(local);
        local.revision = revision;
        let result = self.persist(&state, request).await;
        if result.is_ok() {
            self.state = Some(state);
            self.revision = revision;
        }
        result
    }
    /// The one place a contact is added (spec 10): `StorageFull` at the contact limit, else one
    /// commit keeping peer order, taking the account off the removed list and its record from
    /// memory into account state, then `release_contact`.
    async fn add_contact(
        &mut self,
        mut contact: super::contacts::Contact,
        claim: Option<[u8; 16]>,
        request: Request,
    ) -> Result<(), CoreError> {
        let local = self.local()?;
        let peer = contact.peer;
        let Err(at) = local.contacts.binary_search_by_key(&peer, |c| c.peer) else {
            return Err(unavailable(ErrorCode::AccountExists));
        };
        if local.contacts.len() >= super::contacts::MAX_CONTACTS {
            return Err(unavailable(ErrorCode::StorageFull));
        }
        let mut remote = local.remote.clone();
        let held = self.auth.strangers.iter().find(|r| r.peer == peer).cloned();
        let held = held.filter(|_| remote.iter().all(|r| r.peer != peer));
        let moved = held.is_some();
        let mut left = None;
        if let Some(record) = held {
            left = self.give_place(&mut remote, record, true)?;
        }
        let accepted = remote
            .iter()
            .find(|r| r.peer == peer)
            .map(|r| &r.accepted.record);
        contact.keep_out(self.revoked_of(peer), accepted);
        self.commit_local(request, |l| {
            if let Some(nonce) = claim {
                l.invites.bind(nonce, peer);
            }
            l.contacts.insert(at, contact);
            l.removed.remove(peer);
            l.remote = remote;
        })
        .await?;
        // As in `commit_remote_without`.
        self.auth.strangers.extend(left);
        if moved {
            self.auth.strangers.retain(|r| r.peer != peer);
        }
        self.resume_group(peer, request).await;
        self.release_contact(peer).await;
        self.mailbox_contact_added(request).await;
        // It may have a name on another device, or be called something else there.
        self.messages.names.tell(&[peer], None);
        Ok(())
    }
    /// `AccountHandle::contact_test_add`: a bare contact, through the one place contacts are added.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    async fn contact_test_add(&mut self, peer: PeerId) -> Result<(), CoreError> {
        let request = self.ready()?;
        let contact = super::contacts::Contact {
            peer,
            alias: String::new(),
            verified_digest: None,
            known_installation: None,
            new_device: false,
            intro: None,
            left: Vec::new(),
            named_at: 0,
        };
        self.add_contact(contact, None, request).await
    }
    /// The one place a contact is deleted (spec 13.2). Its texts still waiting are cancelled
    /// first, and a group none of its devices has taken goes (spec 13.4). Then one commit drops
    /// the contact (its pending introduction with it), and its record unless their conversation
    /// still has a group (its Commits are still taken, spec 13.4), and records the account as
    /// removed. Stopped in between, the contact stays and deleting again ends the same. Not a
    /// contact: nothing to do.
    async fn delete_contact(&mut self, peer: PeerId) -> Result<(), CoreError> {
        let request = self.ready()?;
        let local = self.local()?;
        if !local.contacts.iter().any(|c| c.peer == peer) {
            return Ok(());
        }
        let conversation = crate::message::store::conversation_id(local.keys.peer_id(), peer)?;
        let cancel =
            crate::message::store::MessageDbOp::CancelPeer(peer, self.services.clock.wall_ms());
        self.message_db(cancel, request).await?;
        // Kept, its Welcome would be resent to the removed account for ever.
        self.drop_unjoined_group(conversation, peer, request).await?;
        // When the groups cannot be read the account may be in one, so its record stays, as for one
        // that is. `prune_remote` drops it once they can be.
        let unread = self.load_groups(request).await.is_err();
        let grouped =
            unread || self.group_shared(peer) || self.group_peers(request).await?.contains(&peer);
        let record = (!grouped)
            .then(|| self.local().ok()?.remote.iter().find(|r| r.peer == peer).cloned())
            .flatten();
        let now = self.services.clock.unix_seconds();
        self.commit_local(request, |l| {
            l.contacts.retain(|c| c.peer != peer);
            l.removed.record(peer, now);
            if !grouped {
                l.remote.retain(|r| r.peer != peer);
            }
        })
        .await?;
        // A session with the account goes on under its record in memory, as with any account
        // that is not known.
        if let Some(record) = record {
            self.auth.strangers.push(record);
            self.prune_strangers();
        }
        self.intro_forget(peer);
        self.follow_group_record_of(peer);
        // Left going, the setup could make a group, or a Commit, for an account that is no contact.
        self.stop_group_setup(conversation);
        // A connect that goes on would dial the rest of its devices.
        let (gone, rest): (VecDeque<_>, VecDeque<_>) =
            std::mem::take(&mut self.auth.connects).into_iter().partition(|c| c.peer == peer);
        self.auth.connects = rest;
        for connect in self.auth.connecting.take_if(|c| c.peer == peer).into_iter().chain(gone) {
            let _ = connect.reply.send(Err(unavailable(ErrorCode::ContactRequired)));
        }
        Ok(())
    }
    /// Both accounts have each other now (spec 10): the texts `peer` refused may go again, what was
    /// handed over for it is due, and the conversation's group back-off ends. Without `peer`'s record
    /// the release fails here; the next session's `install_grant` does it.
    async fn release_contact(&mut self, peer: PeerId) {
        // The dial for a text goes to another device; the text goes to the one that is here.
        self.stop_acquiring(peer);
        let _ = self.release_message_peer(peer, None, false).await;
        self.mailbox_wake(peer);
        self.retry_group_with(peer);
    }
    /// The conversation with `peer` stops backing off its group setup.
    fn retry_group_with(&mut self, peer: PeerId) {
        if let Ok(own) = self.local().map(|l| l.keys.peer_id())
            && let Ok(conversation) = crate::message::store::conversation_id(own, peer)
        {
            self.retry_group_now(conversation);
        }
    }
    async fn accept_invite(
        &mut self,
        input: &str,
        alias: String,
        my_name: Option<String>,
    ) -> Result<super::ContactView, CoreError> {
        let request = self.ready()?;
        let (preview, nonce) =
            super::invite::parse_with_nonce(input, self.services.clock.unix_seconds())?;
        super::invite::validate_name(&alias)?;
        if let Some(name) = &my_name {
            super::invite::validate_name(name)?;
        }
        let intro = super::intro::PendingIntro {
            to: preview.issuing_cert.installation_id,
            nonce,
            expires_at: preview.expires_at,
            name: my_name.filter(|name| super::contacts::is_name(name)),
        };
        let local = self.local()?;
        if local.keys.peer_id() == preview.peer_id {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        // The introduction's dial goes to the inviting device's relay too, so it does not wait
        // on the address lookup to find it.
        let hint = &preview.endpoint_hint;
        if let (Some(Ok(relay)), Ok(id)) = (
            hint.relay_url.as_deref().map(str::parse),
            iroh::EndpointId::from_bytes(&hint.transport_public_key),
        ) {
            self.shared.network.hint_relay(id, relay);
        }
        let named = super::contacts::is_name(&alias);
        // An existing contact keeps its name, if it has one, and its safety state; the introduction
        // moves to the newer invite.
        if let Some(i) = local.contacts.iter().position(|c| c.peer == preview.peer_id) {
            let fills = named && !super::contacts::is_name(&local.contacts[i].alias);
            let renewed = local.contacts[i].intro.as_ref() != Some(&intro);
            if fills || renewed {
                let now = self.services.clock.wall_ms();
                self.commit_local(request, |l| {
                    l.contacts[i].intro = Some(intro);
                    if fills {
                        l.contacts[i].rename(alias, now);
                    }
                })
                .await?;
            }
            if renewed {
                // The old introduction's tries and silent sends are not the new one's.
                self.intro_forget(preview.peer_id);
            }
            if fills {
                self.messages.names.tell(&[preview.peer_id], None);
            }
            return Ok(self.contact_view(&self.local()?.contacts[i]));
        }
        let contact = super::contacts::Contact {
            peer: preview.peer_id,
            alias,
            verified_digest: None,
            known_installation: Some(preview.issuing_cert.installation_id),
            new_device: false,
            intro: Some(intro),
            left: Vec::new(),
            named_at: if named { self.services.clock.wall_ms() } else { 0 },
        };
        self.add_contact(contact.clone(), None, request).await?;
        Ok(self.contact_view(&contact))
    }
    async fn confirm_safety(&mut self, peer: PeerId, digest: [u8; 32]) -> Result<(), CoreError> {
        let request = self.ready()?;
        let local = self.local()?;
        if super::safety_digest(local.keys.peer_id(), peer) != digest {
            return Err(super::wire::invalid());
        }
        let mut contacts = local.contacts.clone();
        let contact = contacts
            .iter_mut()
            .find(|c| c.peer == peer)
            .ok_or_else(|| unavailable(ErrorCode::AccountRestricted))?;
        if contact.verified_digest == Some(digest) {
            return Ok(());
        }
        contact.verified_digest = Some(digest);
        self.commit_contacts(contacts, request).await
    }
    async fn dismiss_new_device(&mut self, peer: PeerId, shown: [u8; 32]) -> Result<(), CoreError> {
        let request = self.ready()?;
        if self.remote_entry(peer).is_none_or(|r| r.accepted.hash != shown) {
            return Ok(());
        }
        let mut contacts = self.local()?.contacts.clone();
        let Some(contact) = contacts.iter_mut().find(|c| c.peer == peer && c.new_device) else {
            return Ok(());
        };
        contact.new_device = false;
        self.commit_contacts(contacts, request).await
    }
    async fn dismiss_gone_devices(&mut self, shown: Vec<super::GoneDevice>) -> Result<(), CoreError> {
        let request = self.ready()?;
        let mut records = self.local()?.records.clone();
        records.gone.retain(|g| !shown.contains(g));
        self.commit_records(records, request).await
    }
}

impl AccountHandle {
    pub async fn pair_begin(
        &self,
        direction: super::PairDirection,
        resume: Option<super::TxId>,
    ) -> Result<super::PairDisplay, CoreError> {
        self.send(|reply| Command::PairBegin(direction, resume, reply))
            .await
    }
    pub async fn pair_scan(&self, qr: String) -> Result<FlowId, CoreError> {
        self.send(|reply| Command::PairScan(Zeroizing::new(qr), reply))
            .await
    }
    pub async fn pair_confirm_code(&self, flow: FlowId, matches: bool) -> Result<(), CoreError> {
        self.send(|reply| Command::PairConfirm(flow, matches, reply))
            .await
    }
    pub async fn pair_approve(&self, flow: FlowId) -> Result<(), CoreError> {
        self.send(|reply| Command::PairApprove(flow, reply)).await
    }
    pub async fn pair_cancel(&self, flow: FlowId) -> Result<(), CoreError> {
        self.send(|reply| Command::PairCancel(flow, reply)).await
    }
    pub async fn pair_view(&self) -> Result<Option<super::PairView>, CoreError> {
        self.send(Command::PairView).await
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub async fn pair_fixture_send(
        &self,
        flow: FlowId,
        bytes: Vec<u8>,
    ) -> Result<usize, CoreError> {
        if bytes.len() > super::pair::channel::MAX_PLAIN {
            return Err(super::wire::invalid());
        }
        self.send(|reply| Command::PairFixtureSend(flow, Zeroizing::new(bytes), reply))
            .await
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub async fn pair_fixture_received(&self, flow: FlowId) -> Result<Vec<u8>, CoreError> {
        self.send(|reply| Command::PairFixtureReceived(flow, reply))
            .await
    }
}
impl Manager {
    fn expire_pair(&mut self) {
        if self
            .pair
            .current
            .as_ref()
            .is_some_and(|s| !s.live(&*self.services.clock))
        {
            self.pair.current = None;
            self.revision += 1;
        }
    }
    fn pair_session(
        &mut self,
        flow: FlowId,
    ) -> Result<&mut super::pair::session::Session, CoreError> {
        self.ready()?;
        self.expire_pair();
        self.pair
            .current
            .as_mut()
            .filter(|s| s.qr.flow == flow)
            .ok_or_else(|| unavailable(ErrorCode::PairExpired))
    }
    async fn pair_prepare(&mut self, role: super::pair::wire::Role) -> Result<(), CoreError> {
        use super::pair::wire::Role;
        let request = self.ready()?;
        if role == Role::New {
            if matches!(self.state,Some(AccountState::CandidatePinned(_) | AccountState::PendingImport(_) | AccountState::Active(_))) {
                let device=self.state.as_ref().unwrap().device();
                let key=iroh::SecretKey::from_bytes(device.transport().as_bytes());
                let ticket=self.shared.network.block();
                self.service(request,Box::pin(self.shared.network.install_key(key,true,ticket))).await?;
                self.ensure_ready(request)?;
            }else{self.prepare().await?;}
        } else {
            self.publication(Action::Refresh).await?;
            if !self.local_authorized() {
                return Err(unavailable(ErrorCode::AccountRestricted));
            }
            let request = self.ready()?;
            self.shared.network.execute(crate::NetworkOp::Start).await?;
            self.service(
                request,
                Box::pin(async {
                    loop {
                        let crate::NetworkReply::Info(info) =
                            self.shared.network.execute(crate::NetworkOp::Info).await?
                        else {
                            return Err(unavailable(ErrorCode::TransportFailed));
                        };
                        match info.state {
                            crate::NetworkState::Online => return Ok(()),
                            crate::NetworkState::Starting => {
                                tokio::time::sleep(Duration::from_millis(10)).await
                            }
                            _ => return Err(unavailable(ErrorCode::TransportFailed)),
                        }
                    }
                }),
            )
            .await?;
        }
        Ok(())
    }
    async fn pair_begin(
        &mut self,
        direction: super::PairDirection,
        resume: Option<super::TxId>,
    ) -> Result<super::PairDisplay, CoreError> {
        use super::pair::{
            session::Session,
            wire::{Qr, Role},
        };
        self.expire_pair();
        if self.pair.current.as_ref().is_some_and(|s| !s.transferred()) {
            return Err(unavailable(ErrorCode::Busy));
        }
        let role = if direction == super::PairDirection::NewDisplays {
            Role::New
        } else {
            Role::Existing
        };
        let request=self.ready()?;
        self.validate_pair_role(role,resume)?;
        self.pair_prepare(role).await?;
        self.ensure_ready(request)?;
        let device = self
            .state
            .as_ref()
            .ok_or_else(super::wire::invalid)?
            .device();
        let mut flow = FlowId([0; 16]);
        getrandom::fill(&mut flow.0).map_err(|_| unavailable(ErrorCode::NotAvailable))?;
        let qr = Qr {
            direction,
            flow,
            transport: device.transport_public_key(),
            installation: device.installation_id(),
            existing: if role == Role::Existing {
                Some(self.local()?.keys.peer_id())
            } else {
                None
            },
            resume,
            relay: super::invite::relay_hint(self.shared.network.home_relay()),
            expires: self.services.clock.unix_seconds().saturating_add(300),
            psk: super::random_secret()?,
        };
        let display = super::PairDisplay {
            flow,
            qr: qr.display(),
            expires_at: qr.expires,
        };
        self.pair.current = Some(Session::new(qr, role, false, &*self.services.clock));
        self.revision += 1;
        Ok(display)
    }
    async fn pair_scan(&mut self, text: &str) -> Result<FlowId, CoreError> {
        use super::pair::{
            session::Session,
            wire::{Qr, Role},
        };
        self.ready()?;
        self.expire_pair();
        if self.pair.current.as_ref().is_some_and(|s| !s.transferred()) {
            return Err(unavailable(ErrorCode::Busy));
        }
        let qr = Qr::parse(text, self.services.clock.unix_seconds())?;
        let role = if qr.owner() == Role::Existing {
            Role::New
        } else {
            Role::Existing
        };
        // An unpinned durable candidate has received no transaction offer yet.
        // E's resume QR can be its first offer, with all fresh B5 gates intact.
        let first_offer = role == Role::New
            && qr.direction == super::PairDirection::ExistingDisplays
            && qr.resume.is_some()
            && matches!(self.state, Some(AccountState::Candidate(_)));
        let request=self.ready()?;
        if !first_offer { self.validate_pair_role(role,qr.resume)?; }
        self.pair_prepare(role).await?;
        self.ensure_ready(request)?;
        let mut target = iroh::EndpointAddr::from(
            iroh::EndpointId::from_bytes(&qr.transport).map_err(|_| super::wire::invalid())?,
        );
        if let Some(relay) = &qr.relay {
            target = target.with_relay_url(relay.parse().map_err(|_| super::wire::invalid())?);
        }
        let flow = qr.flow;
        let request = self.ready()?;
        self.pair.current = Some(Session::new(qr, role, true, &*self.services.clock));
        let connection = self
            .service(request, Box::pin(self.shared.network.dial_pair(target)))
            .await;
        match connection {
            Ok(conn) => {
                let result = self.pair_handshake(conn).await;
                if result.is_err() && self.pair.current.as_ref().is_some_and(|s| s.qr.flow == flow) {
                    // A failed initiator has no display/reply owner to cancel it.
                    // Session drop cancels its tasks; the owner keeps its retry budget.
                    self.pair.current = None;
                }
                result.map(|_| flow)
            },
            Err(e) => {
                self.pair.current = None;
                Err(e)
            }
        }
    }
    async fn pair_handshake(&mut self, conn: iroh::endpoint::Connection) -> Result<(), CoreError> {
        use super::pair::{
            channel,
            wire::{Preface, Role},
        };
        self.expire_pair();
        let result = async {
            let request = self.ready()?;
            let session = self
                .pair
                .current
                .as_mut()
                .ok_or_else(super::wire::invalid)?;
            session.bind(*conn.remote_id().as_bytes())?;
            let local_role = session.role;
            if local_role == Role::Existing {
                self.publication(Action::Refresh).await?;
                if !self.local_authorized() {
                    return Err(unavailable(ErrorCode::AccountRestricted));
                }
            }
            let backend = self.services.backend()?;
            let session = self
                .pair
                .current
                .as_ref()
                .ok_or_else(super::wire::invalid)?;
            let device = self
                .state
                .as_ref()
                .ok_or_else(super::wire::invalid)?
                .device();
            let cert = if local_role == Role::Existing {
                Some(&self.local()?.cert)
            } else {
                None
            };
            let local = Preface {
                flow: session.qr.flow,
                role: local_role,
                transport: device.transport_public_key(),
                installation: device.installation_id(),
                existing: cert.map(|c| c.peer_id),
                resume: session.qr.resume,
            };
            let prepared = self
                .service(
                    request,
                    Box::pin(channel::prepare(
                        &conn,
                        &session.qr,
                        local,
                        session.initiator,
                    )),
                )
                .await?;
            let session = self
                .pair
                .current
                .as_mut()
                .ok_or_else(super::wire::invalid)?;
            if session
                .candidate_installation
                .is_some_and(|id| id != prepared.remote.installation)
            {
                return Err(super::wire::invalid());
            }
            session.candidate_installation = Some(prepared.remote.installation);
            let session = self
                .pair
                .current
                .as_ref()
                .ok_or_else(super::wire::invalid)?;
            let device = self
                .state
                .as_ref()
                .ok_or_else(super::wire::invalid)?
                .device();
            let cert = if local_role == Role::Existing {
                Some(&self.local()?.cert)
            } else {
                None
            };
            let list = if local_role == Role::Existing {
                self.local()?.records.accepted.as_ref().and_then(|list| self.handed(list))
            } else {
                None
            };
            let (channel, recv) = self
                .service(
                    request,
                    Box::pin(channel::establish(channel::Establish {
                        conn: conn.clone(),
                        qr: &session.qr,
                        prepared,
                        device,
                        cert,
                        list,
                        backend,
                        clock: &*self.services.clock,
                    })),
                )
                .await?;
            self.ensure_ready(request)?;
            if let Some(tx)=session.qr.resume {
                super::pair::resume::validate(self.state.as_ref().ok_or_else(super::wire::invalid)?,tx,&channel.remote,channel.candidate_kind)?;
            }
            if local_role == Role::Existing && !self.local_authorized() {
                return Err(unavailable(ErrorCode::AccountRestricted));
            }
            let session = self
                .pair
                .current
                .as_mut()
                .ok_or_else(super::wire::invalid)?;
            if !session.live(&*self.services.clock) {
                return Err(super::wire::invalid());
            }
            channel::reader(
                recv,
                conn.clone(),
                session.qr.flow,
                self.pair.send.clone(),
                session.cancel.clone(),
            );
            if let Some(peer) = channel.remote.existing {
                channel::list_reader(
                    conn.clone(),
                    peer,
                    session.qr.flow,
                    self.pair.send.clone(),
                    session.cancel.clone(),
                );
            }
            session.channel = Some(channel);
            Ok(())
        }
        .await;
        if result.is_err() {
            conn.close(0u32.into(), b"pair handshake failed");
            if let Some(s) = &mut self.pair.current {
                s.failures += 1;
            }
            self.expire_pair();
        }
        result
    }
    async fn pair_input(&mut self, input: super::pair::session::Input) {
        use super::pair::session::Input;
        self.expire_pair();
        match input {
            Input::Incoming(conn) => {
                if self
                    .pair
                    .current
                    .as_ref()
                    .is_none_or(|s| s.initiator || s.channel.is_some())
                {
                    conn.close(0u32.into(), b"pair not accepting");
                    return;
                }
                let _ = self.pair_handshake(conn).await;
            }
            Input::Frame {
                flow,
                connection,
                body,
            } => {
                if self.pair.current.as_ref().is_some_and(|s| {
                    s.qr.flow == flow
                        && s.channel
                            .as_ref()
                            .is_some_and(|c| c.conn.stable_id() == connection)
                }) {
                    let result = match body.and_then(|b| self.pair_session(flow)?.receive(connection, &b)) {
                        Ok(Some(plain))=>self.pair_plain(flow,&plain).await,
                        Ok(None)=>Ok(()),
                        Err(error)=>Err(error),
                    };
                    if result.is_err() {
                        self.pair.current = None;
                    }
                }
            }
            // Counts like one that the lookup of a pending import found. One that does not finish
            // the link is dropped, and the lookups go on.
            Input::List {
                flow,
                connection,
                list,
            } => {
                let here = self.pair.current.as_ref().is_some_and(|s| {
                    s.qr.flow == flow
                        && s.transferred()
                        && s.channel
                            .as_ref()
                            .is_some_and(|c| {
                                // A newer list from the lookup of this device decides.
                                c.conn.stable_id() == connection
                                    && c.existing_record.as_ref().is_some_and(|r| r.seq <= list.seq)
                            })
                });
                if here && let Ok(request) = self.ready() {
                    let found = Ok(super::Lookup::Found(list.packet));
                    let result = self.refresh_import(request, found).await;
                    if result.is_ok() {
                        self.attempt_ended(&result);
                    }
                }
            }
        }
    }
    async fn pair_confirm(&mut self, flow: FlowId, matches: bool) -> Result<(), CoreError> {
        self.pair_session(flow)?;
        if !matches {
            self.pair.current = None;
            return Ok(());
        }
        let request = self.ready()?;
        let mut session = self.pair.current.take().ok_or_else(super::wire::invalid)?;
        let result = self.service(request, Box::pin(session.confirm())).await;
        if result.is_ok() && session.live(&*self.services.clock) {
            self.pair.current = Some(session);
        }
        result
    }
    async fn pair_approve(&mut self, flow: FlowId) -> Result<(), CoreError> {
        // Only a local command enters this method. Remote confirmation never calls it.
        self.pair_session(flow)?;
        self.publication(Action::Refresh).await?;
        if !self.local_authorized() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let clock = self.services.clock.clone();
        self.pair_session(flow)?.approve(&*clock)?;
        self.start_transfer(flow).await
    }
    fn pair_cancel(&mut self, flow: FlowId) -> Result<(), CoreError> {
        self.ready()?;
        self.expire_pair();
        // After the transfer a cancel can undo nothing. It would only cut the connection of the
        // other device, which may be an older version that needs it to finish.
        if self.pair.current.as_ref().is_some_and(|s| s.qr.flow == flow && !s.transferred()) {
            self.pair.current = None;
            self.revision += 1;
        }
        Ok(())
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    async fn pair_fixture_send(
        &mut self,
        flow: FlowId,
        bytes: Zeroizing<Vec<u8>>,
    ) -> Result<usize, CoreError> {
        if !self.local_authorized() {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        let clock = self.services.clock.clone();
        let request = self.ready()?;
        let session = self.pair_session(flow)?;
        let permit = session.fixture_permit()?;
        // Reject denied sends without discarding a still-valid comparison session.
        if !session.approved || !session.local_confirmed || !session.remote_confirmed {
            return Err(super::wire::invalid());
        }
        let mut session = self.pair.current.take().ok_or_else(super::wire::invalid)?;
        let result = self
            .service(
                request,
                Box::pin(session.send_gated(&*clock, &permit, || {let mut tagged=Zeroizing::new(Vec::with_capacity(bytes.len()+11));tagged.extend_from_slice(b"B5 fixture:");tagged.extend_from_slice(&bytes);tagged})),
            )
            .await;
        if result.is_ok() && session.live(&*clock) {
            self.pair.current = Some(session);
        }
        result
    }
}

pub(super) mod messages;
#[cfg(all(feature="test-hooks",debug_assertions))]
pub use messages::{MessageMutation,MessagePause,MessagePoint};
pub(super) mod mls;
pub use mls::GroupState;
pub(super) mod group;
#[cfg(all(feature="test-hooks",debug_assertions))]
pub use group::{GroupTrace,GroupWant,group_dials_from_start,group_targets};
mod intro;
mod publish_retry;
pub(super) mod mailbox;
pub(super) mod history;
mod names;
#[cfg(all(feature="test-hooks",debug_assertions))]
pub use history::HistoryPoint;
#[cfg(all(feature="test-hooks",debug_assertions))]
pub(crate) use history::HistoryTest;
pub(super) mod push;
pub(super) mod queue;
pub(super) mod relays;
#[cfg(all(feature="test-hooks",debug_assertions))]
pub use mailbox::MailboxCounters;

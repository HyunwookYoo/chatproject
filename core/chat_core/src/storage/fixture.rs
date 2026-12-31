//! Debug-only fixtures for the real private worker. No SQL/key controls reach FFI.
pub use crate::account::storage::migration_fixtures::{
    MlsAccount, assert_account_preserved, migration_states, mls_account, with_contacts,
};
pub use crate::message::group_store::{
    GroupStatus, Judged, MadeCommit, Taken, queue::OwnQueue,
    fixture::{
        CardLook, GroupLook, QueueLook, QueueSaid, QueuedLook, Rogue, StateLook, TestChange, TestPerson, TestQueue, carry, change_bytes, entry_hash, fact_id, is_found, reflected_by,
        devices_by, pushed_form, reflected_entry, with_commits, with_ids, with_join_at, with_parent,
    },
};
pub use crate::history::{
    HeadOf, HistoryAt, HistoryEnd, HistoryHead, HistoryId, HistoryInvite, HistoryItem, HistoryPage,
    HistoryText, StartLine, service::HistorySummary, wire::{HistoryFrame, HistoryReply},
};
pub use crate::message::history_store::{GiveRow, HistoryDbOp, HistoryDbReply, TakeRow};
pub use crate::message::mailbox_store::{HandoffRow, MailboxPage, MailboxRow, MailboxState};
use crate::message::mailbox_store::{MailboxDbOp, MailboxDbReply};
pub use crate::message::mls_store::{MlsOutbox, MlsState};
pub use crate::message::store::MessageFacts;
use crate::message::mls_group::{Committed, Giving, GroupOp, GroupReply, Outcome};
use crate::message::store::{FixtureOp, MessageDbOp, MessageDbReply, MessageRepo};
pub use crate::message::types::*;
pub use crate::storage::migration::MigrationStage;
pub use crate::storage::worker::CommitFault;
use crate::{
    CoreError, ErrorCode,
    account::storage::{KeyProtector, StoredPlaintext},
    storage::worker::{StorageHandle, TestOp},
};
use std::{
    path::Path,
    sync::{Arc, atomic::Ordering},
};
use tokio::sync::oneshot;
#[derive(Clone)]
pub struct Messages(MessageRepo);
pub struct RejectedPrepare {
    repo: MessageRepo,
    key: MessageKey,
    token: crate::message::store::PrepareToken,
    pub code: ErrorCode,
}
impl RejectedPrepare {
    pub async fn reset(self)->Result<(),CoreError> {
        self.repo.operation(crate::message::store::MessageDbOp::ResetUnlaunched(self.key,self.token)).await.map(|_|())
    }
}
impl Messages {
    // Finite negative probe: ordinary SQL Prepare authorization/transition path,
    // followed by exact provenance reset. It never launches a network operation.
    pub async fn rejected_prepare(&self,key:MessageKey,receiver:crate::account::InstallationId,now:u64)->Result<RejectedPrepare,CoreError> {
        let (token,transition)=crate::message::store::PrepareToken::new();
        let result=self.0.operation(crate::message::store::MessageDbOp::RejectedPrepare(key,receiver,now,transition)).await;
        let code=result.err().ok_or_else(||CoreError::new(ErrorCode::InvalidMessage,"fixture_expected_rejected_prepare"))?.code;
        Ok(RejectedPrepare{repo:self.0.clone(),key,token,code})
    }

    pub async fn retry_send(&self, key: MessageKey, now_ms: u64) -> Result<MessageView,CoreError> {
        self.0.retry_send(key,now_ms).await
    }
    pub async fn cancel_send(&self, key: MessageKey, now_ms: u64) -> Result<MessageView,CoreError> {
        self.0.cancel_send(key,now_ms).await
    }
    async fn mls(&self, op: MessageDbOp) -> Result<MessageDbReply, CoreError> {
        self.0.operation(op).await
    }
    /// A fresh KeyPackage for this installation (kept in the store's global scope).
    pub async fn mls_key_package(&self) -> Result<Vec<u8>, CoreError> {
        let op = MessageDbOp::MlsGroupOp(ConversationId([0; 32]), GroupOp::NewKeyPackage { replace: Vec::new() });
        match self.mls(op).await? {
            MessageDbReply::Group(GroupReply::KeyPackage(bytes)) => Ok(bytes),
            _ => unreachable!(),
        }
    }
    pub async fn mls_create_group(
        &self,
        conversation: ConversationId,
        peer: crate::account::PeerId,
        members: Vec<Vec<u8>>,
        now: u64,
    ) -> Result<MlsCreated, CoreError> {
        let op = MessageDbOp::MlsGroupOp(
            conversation,
            GroupOp::Create { peer, members, rejoin: None, now, giving: Giving { wall: now, ..Giving::default() } },
        );
        match self.mls(op).await? {
            MessageDbReply::Group(GroupReply::Created { group_id, first_commit_hash, commit, welcome }) => {
                Ok(MlsCreated { group_id, first_commit_hash, commit, welcome })
            }
            _ => unreachable!(),
        }
    }
    pub async fn mls_join_group(
        &self,
        conversation: ConversationId,
        peer: crate::account::PeerId,
        welcome: Vec<u8>,
        first_commit_hash: [u8; 32],
        now: u64,
    ) -> Result<u64, CoreError> {
        let nobody = crate::account::InstallationId([0; 32]);
        self.mls_join_group_from(conversation, peer, nobody, welcome, first_commit_hash, now)
            .await
    }
    /// `mls_join_group` with the Welcome sent by `sender_install` of `peer`.
    pub async fn mls_join_group_from(
        &self,
        conversation: ConversationId,
        peer: crate::account::PeerId,
        sender_install: crate::account::InstallationId,
        welcome: Vec<u8>,
        first_commit_hash: [u8; 32],
        now: u64,
    ) -> Result<u64, CoreError> {
        let op = MessageDbOp::MlsGroupOp(
            conversation,
            GroupOp::Join {
                peer,
                sender_peer: peer,
                sender_install,
                welcome,
                first_commit_hash,
                rejoin: None,
                joined_with: None,
                now,
                giving: Giving { wall: now, ..Giving::default() },
            },
        );
        match self.mls(op).await? {
            MessageDbReply::Group(GroupReply::Outcome(Outcome::Joined)) => {}
            MessageDbReply::Group(GroupReply::Outcome(_)) => {
                return Err(CoreError::new(ErrorCode::Busy, "fixture_not_joined"));
            }
            _ => unreachable!(),
        }
        match self.mls(MessageDbOp::MlsGroupOp(conversation, GroupOp::Info)).await? {
            MessageDbReply::Group(GroupReply::Info(Some(info))) => Ok(info.epoch),
            _ => unreachable!(),
        }
    }
    /// One own Commit (the group protocol's `sync_members` step) with the given KeyPackages and
    /// removals; `None` when the group refuses a new Commit (an own one is unacknowledged).
    pub async fn mls_commit(
        &self,
        conversation: ConversationId,
        peer: crate::account::PeerId,
        add: Vec<Vec<u8>>,
        remove: Vec<crate::account::InstallationId>,
        now: u64,
    ) -> Result<Option<u64>, CoreError> {
        let op = MessageDbOp::MlsGroupOp(conversation, GroupOp::Commit { peer, add, remove, waits: true, now, giving: Giving::default() });
        match self.mls(op).await? {
            MessageDbReply::Group(GroupReply::Committed(Committed::Done { epoch })) => Ok(Some(epoch)),
            MessageDbReply::Group(GroupReply::Committed(_)) => Ok(None),
            _ => unreachable!(),
        }
    }
    /// What this device does with a received Commit (the store half of a kind 17 `Commit`),
    /// as the group protocol would answer it.
    pub async fn mls_apply_commit(
        &self,
        conversation: ConversationId,
        peer: crate::account::PeerId,
        sender_peer: crate::account::PeerId,
        epoch: u64,
        commit: Vec<u8>,
        now: u64,
    ) -> Result<MlsCommitOutcome, CoreError> {
        let op = MessageDbOp::MlsGroupOp(
            conversation,
            GroupOp::ApplyCommit { peer, sender_peer, epoch, commit, now, giving: Giving::default() },
        );
        match self.mls(op).await? {
            MessageDbReply::Group(GroupReply::Outcome(outcome)) => Ok(MlsCommitOutcome::from(outcome)),
            _ => unreachable!(),
        }
    }
    /// The store half of a kind 17 `JoinRequest` from `sender_peer`'s installation named in the
    /// KeyPackage: `"done"`, `"busy"` or `"held"`.
    pub async fn mls_join_request(
        &self,
        conversation: ConversationId,
        peer: crate::account::PeerId,
        sender_peer: crate::account::PeerId,
        key_package: Vec<u8>,
        now: u64,
    ) -> Result<&'static str, CoreError> {
        let op = MessageDbOp::MlsGroupOp(
            conversation,
            GroupOp::JoinRequest { peer, sender_peer, key_package, waits: true, since: now, now, giving: Giving::default() },
        );
        match self.mls(op).await? {
            MessageDbReply::Group(GroupReply::Committed(Committed::Done { .. })) => Ok("done"),
            MessageDbReply::Group(GroupReply::Committed(Committed::Busy)) => Ok("busy"),
            MessageDbReply::Group(GroupReply::Committed(Committed::Held(_))) => Ok("held"),
            _ => unreachable!(),
        }
    }
    /// An empty own Commit (path update, C1); `None` while an own Commit is unacknowledged.
    pub async fn mls_update(&self, conversation: ConversationId, peer: crate::account::PeerId, now: u64) -> Result<Option<u64>, CoreError> {
        match self.mls(MessageDbOp::MlsGroupOp(conversation, GroupOp::Update { peer, confirmed: true, now })).await? {
            MessageDbReply::Group(GroupReply::Committed(Committed::Done { epoch })) => Ok(Some(epoch)),
            MessageDbReply::Group(GroupReply::Committed(_)) => Ok(None),
            _ => unreachable!(),
        }
    }
    /// The store half of a rejoin (spec 4.6): the group is dropped and unacknowledged sent
    /// messages wait to be sealed again; false when the rejoin limit refuses.
    pub async fn mls_rejoin_group(&self, conversation: ConversationId, now: u64) -> Result<bool, CoreError> {
        match self.mls(MessageDbOp::MlsGroupOp(conversation, GroupOp::Rejoin { now })).await? {
            MessageDbReply::Group(GroupReply::Rejoin(counters)) => Ok(counters.is_some()),
            _ => unreachable!(),
        }
    }
    pub async fn mls_drop_group(&self, conversation: ConversationId) -> Result<(), CoreError> {
        match self.mls(MessageDbOp::MlsGroupOp(conversation, GroupOp::Drop)).await? {
            MessageDbReply::Group(GroupReply::Done) => Ok(()),
            _ => unreachable!(),
        }
    }
    /// The ciphertext hash, or `None` when the conversation has no group yet.
    pub async fn mls_seal(&self, key: MessageKey, now: u64) -> Result<Option<[u8; 32]>, CoreError> {
        match self.mls(MessageDbOp::Seal(key, now)).await? {
            MessageDbReply::Sealed { ct_hash } => Ok(Some(ct_hash)),
            MessageDbReply::NeedGroup(_) => Ok(None),
            _ => unreachable!(),
        }
    }
    /// How many rows were sealed, or `None` when the conversation has no group yet.
    pub async fn mls_seal_pending(&self, conversation: ConversationId, now: u64) -> Result<Option<u64>, CoreError> {
        match self.mls(MessageDbOp::SealPending(conversation, now)).await? {
            MessageDbReply::Count(n) => Ok(Some(n)),
            MessageDbReply::NeedGroup(_) => Ok(None),
            _ => unreachable!(),
        }
    }
    pub async fn mls_reencrypt(&self, key: MessageKey, now: u64) -> Result<(), CoreError> {
        match self.mls(MessageDbOp::Reencrypt(key, now, true)).await? {
            MessageDbReply::Done => Ok(()),
            MessageDbReply::NeedGroup(_) => Err(CoreError::new(ErrorCode::NotAvailable, "fixture_no_group")),
            _ => unreachable!(),
        }
    }
    /// A ciphertext `installation` of `sender` carried itself, the one current device of its
    /// account here.
    pub async fn mls_open_app(
        &self,
        sender: crate::account::PeerId,
        installation: crate::account::InstallationId,
        conversation: ConversationId,
        ciphertext: Vec<u8>,
        now: u64,
    ) -> Result<crate::mls::wire::MlsReply, CoreError> {
        self.mls_open_app_from(sender, installation, vec![installation], conversation, ciphertext, now)
            .await
    }
    /// `mls_open_app` carried by `transport` of `sender`'s account, whose current devices are
    /// `allowed` (any of them may have sealed it, M6 spec 7).
    pub async fn mls_open_app_from(
        &self,
        sender: crate::account::PeerId,
        transport: crate::account::InstallationId,
        allowed: Vec<crate::account::InstallationId>,
        conversation: ConversationId,
        ciphertext: Vec<u8>,
        now: u64,
    ) -> Result<crate::mls::wire::MlsReply, CoreError> {
        self.mls_open_app_via(sender, transport, allowed, None, conversation, ciphertext, now)
            .await
    }
    /// `mls_open_app_from`, brought by a pull from mailbox `pull` when that is given.
    #[allow(clippy::too_many_arguments)]
    pub async fn mls_open_app_via(
        &self,
        sender: crate::account::PeerId,
        transport: crate::account::InstallationId,
        allowed: Vec<crate::account::InstallationId>,
        pull: Option<crate::account::InstallationId>,
        conversation: ConversationId,
        ciphertext: Vec<u8>,
        now: u64,
    ) -> Result<crate::mls::wire::MlsReply, CoreError> {
        let from = crate::message::store::OpenFrom { peer: sender, transport: Some(transport), allowed, pull, queue_url: None, delivered_receipt: false };
        self.mls_open(from, conversation, ciphertext, now).await
    }
    /// `mls_open_app` on a device whose queue server is `queue_url`: a `QueueRef` on it is
    /// taken (M8 spec 7.2).
    pub async fn mls_open_app_queue(
        &self,
        sender: crate::account::PeerId,
        installation: crate::account::InstallationId,
        conversation: ConversationId,
        ciphertext: Vec<u8>,
        now: u64,
        queue_url: &str,
    ) -> Result<crate::mls::wire::MlsReply, CoreError> {
        let from = crate::message::store::OpenFrom {
            peer: sender,
            transport: Some(installation),
            allowed: vec![installation],
            pull: None,
            queue_url: Some(queue_url.into()),
            delivered_receipt: false,
        };
        self.mls_open(from, conversation, ciphertext, now).await
    }
    async fn mls_open(
        &self,
        from: crate::message::store::OpenFrom,
        conversation: ConversationId,
        ciphertext: Vec<u8>,
        now: u64,
    ) -> Result<crate::mls::wire::MlsReply, CoreError> {
        let op = MessageDbOp::OpenApp(from, conversation, ciphertext, now);
        match self.mls(op).await? {
            MessageDbReply::Opened(reply)
            | MessageDbReply::OpenedText(reply, ..)
            | MessageDbReply::OpenedRead(reply, _)
            | MessageDbReply::OpenedPushHandle { reply, .. }
            | MessageDbReply::OpenedAnswer { reply, .. } => Ok(reply),
            // Without the actor no new epoch is made: the sender is told it is out of order.
            MessageDbReply::FarAhead { epoch } => Ok(crate::mls::wire::MlsReply::DecryptFailed {
                class: crate::mls::group::CLASS_OUT_OF_ORDER,
                epoch,
            }),
            // Answered with the M4 `Reject(InvalidMessage)` on the wire.
            MessageDbReply::Rejected => Err(CoreError::new(ErrorCode::InvalidMessage, "mls_text_rejected")),
            // Refused for its leaf, as the actor does on a direct session.
            MessageDbReply::NotCurrent => Err(CoreError::new(ErrorCode::InvalidMessage, "mls_leaf_not_current")),
            _ => unreachable!(),
        }
    }
    /// The MLS ciphertext of a `PushHandle` this device seals in the conversation's group for
    /// `handle` issued at `issued_at_ms` (nothing is queued or logged).
    pub async fn mls_seal_push_handle(
        &self,
        conversation: ConversationId,
        handle: Vec<u8>,
        issued_at_ms: u64,
    ) -> Result<Vec<u8>, CoreError> {
        let content = crate::mls::payload::Content::PushHandle { handle };
        match self.mls(MessageDbOp::SealRouting(conversation, content, issued_at_ms)).await? {
            MessageDbReply::Ciphertext(ciphertext) => Ok(ciphertext),
            _ => unreachable!(),
        }
    }
    /// The MLS ciphertext of a `QueueRef` this device seals in the conversation's group for
    /// `queue` (`None`: withdrawn) at `issued_at_ms` (nothing is queued or logged).
    pub async fn mls_seal_queue_ref(
        &self,
        conversation: ConversationId,
        queue: Option<QueueRefBody>,
        issued_at_ms: u64,
    ) -> Result<Vec<u8>, CoreError> {
        let content = crate::mls::payload::Content::QueueRef(queue);
        match self.mls(MessageDbOp::SealRouting(conversation, content, issued_at_ms)).await? {
            MessageDbReply::Ciphertext(ciphertext) => Ok(ciphertext),
            _ => unreachable!(),
        }
    }
    /// The MLS ciphertext of a `GroupRead` this device seals in the 1:1 conversation's group,
    /// where it has no meaning (nothing is queued or logged).
    pub async fn mls_seal_group_read(
        &self,
        conversation: ConversationId,
        lamport: u64,
    ) -> Result<Vec<u8>, CoreError> {
        let content = crate::mls::payload::Content::GroupRead { lamport };
        match self.mls(MessageDbOp::SealRouting(conversation, content, 1_000)).await? {
            MessageDbReply::Ciphertext(ciphertext) => Ok(ciphertext),
            _ => unreachable!(),
        }
    }
    /// The ordinary M4 `Prepare` of an attempt to `receiver` (marks it in flight).
    pub async fn prepare_attempt(
        &self,
        key: MessageKey,
        receiver: crate::account::InstallationId,
        now: u64,
    ) -> Result<(), CoreError> {
        let (_token, transition) = crate::message::store::PrepareToken::new();
        let op = MessageDbOp::Prepare(key, receiver, false, now, now, transition);
        match self.mls(op).await? {
            MessageDbReply::Prepared(..) => Ok(()),
            _ => unreachable!(),
        }
    }
    pub async fn set_share_read(&self, enabled: bool) -> Result<(), CoreError> {
        let MailboxDbReply::ServiceSettings(mut settings) = self.mailbox(MailboxDbOp::ServiceSettings).await? else {
            unreachable!()
        };
        settings.share_read = enabled;
        self.mailbox(MailboxDbOp::SetServiceSettings(settings)).await?;
        Ok(())
    }
    /// The user saw these received messages.
    pub async fn mark_read(&self, conversation: ConversationId, keys: Vec<MessageKey>, now: u64) -> Result<(), CoreError> {
        match self.mls(MessageDbOp::MarkRead(conversation, keys, now, now)).await? {
            MessageDbReply::Read(..) => Ok(()),
            _ => unreachable!(),
        }
    }
    /// The `Prepare` of the receipt job for received message `key`: the frame it would send.
    pub async fn prepare_receipt_attempt(
        &self,
        key: MessageKey,
        receiver: crate::account::InstallationId,
        now: u64,
    ) -> Result<Vec<u8>, CoreError> {
        let (_token, transition) = crate::message::store::PrepareToken::new();
        let op = MessageDbOp::Prepare(key, receiver, true, now, now, transition);
        match self.mls(op).await? {
            MessageDbReply::Prepared(wire, _) => Ok(wire.to_vec()),
            _ => unreachable!(),
        }
    }
    /// The recipient could not open the sealed receipt for `key`: its next attempt seals again.
    pub async fn reseal_receipt(&self, key: MessageKey) -> Result<(), CoreError> {
        match self.mls(MessageDbOp::ResealReceipt(key)).await? {
            MessageDbReply::Done => Ok(()),
            _ => unreachable!(),
        }
    }
    /// The recorded outcome of a prepared attempt: bytes written (`SentDirect`) or not.
    pub async fn settle_attempt(&self, key: MessageKey, written: bool) -> Result<(), CoreError> {
        match self.mls(MessageDbOp::AttemptOutcome(key, None, None, written)).await? {
            MessageDbReply::Done => Ok(()),
            _ => unreachable!(),
        }
    }
    /// The text is held for `reason`.
    pub async fn hold(&self, key: MessageKey, reason: crate::message::types::BlockReason) -> Result<(), CoreError> {
        self.mls(MessageDbOp::AttemptOutcome(key, Some(reason), None, false)).await.map(drop)
    }
    /// An M4 `Delivered` receipt from `recipient` for the canonical M4 text hash.
    pub async fn apply_delivered_receipt(
        &self,
        key: MessageKey,
        text_hash: [u8; 32],
        recipient: crate::account::InstallationId,
        peer: crate::account::PeerId,
        now: u64,
    ) -> Result<(), CoreError> {
        let receipt = crate::message::wire::ReceiptFrame {
            kind: crate::message::wire::ReceiptKind::Delivered,
            key,
            text_hash,
            recipient,
        };
        match self.mls(MessageDbOp::ApplyReceipt(receipt, peer, now)).await? {
            MessageDbReply::Receipt(_) => Ok(()),
            _ => unreachable!(),
        }
    }
    /// Keys of the outgoing messages the scheduler's `Due` would hand out now.
    pub async fn due_keys(&self, now: u64) -> Result<Vec<MessageKey>, CoreError> {
        match self.mls(MessageDbOp::Due(now, vec![], [None, None])).await? {
            MessageDbReply::Due(text, _, _) => Ok(text.into_iter().map(|d| d.key).collect()),
            _ => unreachable!(),
        }
    }
    /// Runs the queries that find work for 1:1 conversations, with push on.
    pub async fn direct_queries(&self, now: u64) -> Result<DirectQueries, CoreError> {
        use crate::message::{push_store::*, queue_store::*};
        let none = ConversationId([0; 32]);
        let groups = match self.mls(MessageDbOp::MlsGroupOp(none, GroupOp::Groups)).await? {
            MessageDbReply::Group(GroupReply::Groups(groups)) => groups.into_iter().map(|(id, _)| id).collect(),
            _ => unreachable!(),
        };
        let token = PushDbOp::SetToken { platform: push_wire::Platform::Fcm, token: "token".into() };
        self.mls(MessageDbOp::Push(token)).await?;
        let push = match self.mls(MessageDbOp::Push(PushDbOp::Renew { now, own: false })).await? {
            MessageDbReply::Push(PushDbReply::Plan(Some(plan))) => plan.due.into_iter().map(|(id, _)| id).collect(),
            _ => unreachable!(),
        };
        let queue = match self.mls(MessageDbOp::Queue(QueueDbOp::Load)).await? {
            MessageDbReply::Queue(QueueDbReply::Loaded(view)) => view.conversations,
            _ => unreachable!(),
        };
        let due = self.due_keys(now).await?.into_iter().map(|key| key.conversation).collect();
        Ok(DirectQueries { groups, push, queue, due })
    }
    /// The M4-peer fixture's plaintext frame for a row awaiting encryption (what a released M4
    /// app queued), so an M4-style `Prepare` can send it.
    pub async fn m4_encode(&self, key: MessageKey) -> Result<(), CoreError> {
        match self.mls(MessageDbOp::M4Encode(key)).await? {
            MessageDbReply::Done => Ok(()),
            _ => unreachable!(),
        }
    }
    pub async fn mls_mark_waiting(&self, key: MessageKey, waiting: bool) -> Result<(), CoreError> {
        match self.mls(MessageDbOp::MarkWaitingPeerUpdate(key, waiting)).await? {
            MessageDbReply::Done => Ok(()),
            _ => unreachable!(),
        }
    }
    async fn mailbox(&self, op: MailboxDbOp) -> Result<MailboxDbReply, CoreError> {
        match self.0.operation(MessageDbOp::Mailbox(op)).await? {
            MessageDbReply::Mailbox(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    /// The page served to own device `puller` for its `SyncReq { since_seq }`.
    pub async fn mailbox_page(&self, puller: crate::account::InstallationId, since_seq: u64, now: u64) -> Result<MailboxPage, CoreError> {
        match self.mailbox(MailboxDbOp::Page { puller, since_seq, now }).await? {
            MailboxDbReply::Page(page) => Ok(page),
            _ => unreachable!(),
        }
    }
    pub async fn mailbox_pulled(&self, holder: crate::account::InstallationId, next_seq: u64) -> Result<u64, CoreError> {
        match self.mailbox(MailboxDbOp::Pulled { holder, next_seq }).await? {
            MailboxDbReply::Since(since) => Ok(since),
            _ => unreachable!(),
        }
    }
    pub async fn mailbox_pull_from(&self, holder: crate::account::InstallationId) -> Result<u64, CoreError> {
        match self.mailbox(MailboxDbOp::PullFrom(holder)).await? {
            MailboxDbReply::Since(since) => Ok(since),
            _ => unreachable!(),
        }
    }
    /// The account's other devices that are not revoked; how many entries were pruned.
    pub async fn mailbox_devices(&self, others: Vec<crate::account::InstallationId>, now: u64) -> Result<u64, CoreError> {
        match self.mailbox(MailboxDbOp::Devices { others, now }).await? {
            MailboxDbReply::Count(n) => Ok(n),
            _ => unreachable!(),
        }
    }
    pub async fn mailbox_prune(&self, now: u64) -> Result<u64, CoreError> {
        match self.mailbox(MailboxDbOp::Prune(now)).await? {
            MailboxDbReply::Count(n) => Ok(n),
            _ => unreachable!(),
        }
    }
    /// Applies a note as if it was pulled from another own device's log; rows it changed.
    pub async fn mailbox_apply_note(&self, entry: LogEntry, now: u64) -> Result<u64, CoreError> {
        match self
            .mailbox(MailboxDbOp::ApplyNote {
                entry,
                own: Vec::new(),
                now,
            })
            .await?
        {
            MailboxDbReply::Count(n) => Ok(n),
            _ => unreachable!(),
        }
    }
    /// The plaintext record this device hands over for entry `seq` of its log.
    pub async fn mailbox_plain(&self, seq: u64) -> Result<Option<PlainRecord>, CoreError> {
        match self.mailbox(MailboxDbOp::Plain { seq }).await? {
            MailboxDbReply::Plain(record) => Ok(record),
            _ => unreachable!(),
        }
    }
    /// Stores a handed-over plaintext record (conversation peer, ciphertext hash); whether it
    /// was stored just now.
    pub async fn mailbox_store_plain(
        &self,
        record: PlainRecord,
        peer: crate::account::PeerId,
        ct_hash: [u8; 32],
        now: u64,
    ) -> Result<bool, CoreError> {
        let holder = crate::account::InstallationId([0; 32]);
        match self.mailbox(MailboxDbOp::StorePlain { record: Box::new(record), peer, ct_hash, seen: false, holder, now }).await? {
            MailboxDbReply::Stored(stored) => Ok(stored),
            _ => unreachable!(),
        }
    }
    pub fn local_peer(&self) -> crate::account::PeerId {
        self.0.local_peer()
    }
    pub async fn open_dm(
        &self,
        local: crate::account::PeerId,
        peer: crate::account::PeerId,
    ) -> Result<ConversationView, CoreError> {
        self.0.open_dm(local, peer).await
    }
    pub async fn enqueue(
        &self,
        peer: crate::account::PeerId,
        id: MessageId,
        body: String,
        now: u64,
    ) -> Result<MessageView, CoreError> {
        self.0.enqueue(peer, id, body, now).await
    }
    pub async fn load_messages(
        &self,
        id: ConversationId,
        before: Option<MessageCursor>,
        limit: u32,
    ) -> Result<MessagePage, CoreError> {
        self.0.load_messages(id, before, limit).await
    }
    pub async fn list_conversations(
        &self,
        before: Option<ConversationCursor>,
        limit: u32,
    ) -> Result<ConversationPage, CoreError> {
        self.0.list_conversations(before, limit).await
    }
}

/// Read-only snapshot of a closed store's SQL, taken WITHOUT upgrading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbProbe {
    pub user_version: i64,
    pub schema_version: i64,
    pub tables: Vec<String>,
    /// (name, whitespace/quote-normalised DDL) of every table and index.
    pub schema: Vec<(String, String)>,
    pub message_count: u64,
    /// Canonical, type-tagged dump of every `message` row (all columns but `kind`, primary-key
    /// order).
    pub message_rows: Vec<u8>,
    pub outbox: Vec<OutboxProbe>,
    /// Canonical dump of every table that exists in v2 (all columns, row order), keyed by name.
    /// Omits the columns a later upgrade rewrites or adds: `storage_meta.schema_version`,
    /// `outbox.pushed`, `outbox.payload`, `conversation.kind` and `message.kind`.
    pub v2_rows: Vec<(String, Vec<u8>)>,
    /// `mailbox_local` rows as (singleton, enabled, first_link_shown); empty before v3.
    pub mailbox_local: Vec<(i64, i64, i64)>,
    /// `push_local` rows; empty before v4.
    pub push_local: Vec<PushLocalProbe>,
    /// Canonical dump of every `mailbox_*` and `push_*` table (all columns, column order),
    /// keyed by name. Omits the columns v5 adds: `mailbox_device.qualified`,
    /// `mailbox_device.last_seen_ms` and `push_delivery.kind`.
    pub v4_rows: Vec<(String, Vec<u8>)>,
    /// `queue_local` rows; empty before v5.
    pub queue_local: Vec<QueueLocalProbe>,
    /// `push_delivery.kind` by conversation and recipient; empty before v5.
    pub push_delivery_kind: Vec<i64>,
    /// `mailbox_device` (qualified, last_seen_ms) by installation; empty before v5.
    pub mailbox_device_v5: Vec<(i64, Option<i64>)>,
    /// Canonical dump of every `queue_*` table (all columns, column order), keyed by name;
    /// empty before v5.
    pub v5_rows: Vec<(String, Vec<u8>)>,
    /// Canonical dump of `device_relay` and `service_local`, keyed by name; what exists of them.
    pub v8_rows: Vec<(String, Vec<u8>)>,
    /// `conversation.kind` and `message.kind` in row order; empty before v9.
    pub kinds: (Vec<i64>, Vec<i64>),
    /// `group_budget` rows as (id, tokens, at_ms); empty before v9.
    pub group_budget: Vec<(i64, i64, i64)>,
    /// Canonical dump of every table but the `history_*` ones (rowid and all columns, rowid order),
    /// keyed by name. Omits `storage_meta.schema_version`.
    pub v9_rows: Vec<(String, Vec<u8>)>,
}
/// What one upgrade returned, and the state of the connection it ran on.
#[derive(Debug, PartialEq, Eq)]
pub struct UpgradeProbe {
    pub result: Result<(), ErrorCode>,
    pub foreign_keys: bool,
    pub violations: u64,
}
/// The conversations that the queries of 1:1 work return.
#[derive(Debug, PartialEq, Eq)]
pub struct DirectQueries {
    pub groups: Vec<ConversationId>,
    pub push: Vec<ConversationId>,
    pub queue: Vec<ConversationId>,
    pub due: Vec<ConversationId>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushLocalProbe {
    pub id: i64,
    pub enabled: i64,
    pub platform: Option<i64>,
    pub token: Option<String>,
    pub own_tag: Vec<u8>,
    pub own_handle: Option<Vec<u8>>,
    pub own_issued_at_ms: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueLocalProbe {
    pub id: i64,
    pub mode: i64,
    pub qualified: i64,
    pub qualified_at_ms: Option<i64>,
    pub verdict_at_ms: Option<i64>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxProbe {
    pub msg_id: Vec<u8>,
    pub codec: i64,
    pub wire: Vec<u8>,
    pub attempts: i64,
    pub retry_delay_ms: i64,
    pub next_retry_at_ms: i64,
    pub dispatch_state: i64,
    /// `None` on a v1 table, which has no such column.
    pub reencrypts: Option<i64>,
    pub waiting_peer_update: Option<i64>,
    /// `None` before v4, which has no such column.
    pub pushed: Option<i64>,
}
const V1_DOWNGRADE: &str = "
DROP TABLE mls_kv;
DROP TABLE mls_conversation;
DROP TABLE mls_delivery;
DROP TABLE mls_hold;
DROP TABLE mls_peer;
DROP TABLE mls_receipt;
CREATE TABLE storage_meta_v1 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 1),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v1
    SELECT singleton,1,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v1 RENAME TO storage_meta;
CREATE TABLE outbox_v1 (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    codec INTEGER NOT NULL CHECK(codec=1),
    wire BLOB NOT NULL CHECK(length(wire) BETWEEN 1 AND 61440),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 0 AND 4294967295),
    retry_delay_ms INTEGER NOT NULL CHECK(retry_delay_ms BETWEEN 0 AND 300000),
    next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms>=0),
    dispatch_state INTEGER NOT NULL CHECK(dispatch_state IN (0,1,2)),
    PRIMARY KEY(conversation,sender_peer,sender_install,msg_id),
    FOREIGN KEY(conversation,sender_peer,sender_install,msg_id)
        REFERENCES message(conversation,sender_peer,sender_install,msg_id)
) STRICT;
INSERT INTO outbox_v1
    SELECT conversation,sender_peer,sender_install,msg_id,1,wire,attempts,
           retry_delay_ms,next_retry_at_ms,dispatch_state FROM outbox;
DROP TABLE outbox;
ALTER TABLE outbox_v1 RENAME TO outbox;
CREATE INDEX outbox_due ON outbox(dispatch_state,next_retry_at_ms,conversation);
";
const V2_DOWNGRADE: &str = "
DROP TABLE mailbox_store;
DROP TABLE mailbox_cursor;
DROP TABLE mailbox_pull;
DROP TABLE mailbox_status_ahead;
DROP TABLE mailbox_handoff;
DROP TABLE mailbox_local;
DROP TABLE mailbox_device;
DROP TABLE mailbox_uptime;
DROP TABLE mailbox_notify;
CREATE TABLE storage_meta_v2 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 2),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v2
    SELECT singleton,2,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v2 RENAME TO storage_meta;
";
const V4_DOWNGRADE: &str = "
DROP TABLE queue_local;
DROP TABLE queue_own;
DROP TABLE queue_peer;
DROP TABLE queue_delivery;
ALTER TABLE mailbox_device DROP COLUMN last_seen_ms;
ALTER TABLE mailbox_device DROP COLUMN qualified;
CREATE TABLE push_delivery_v4 (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    recipient_install BLOB NOT NULL CHECK(length(recipient_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    wire BLOB NOT NULL CHECK(length(wire) BETWEEN 1 AND 61440),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 0 AND 4294967295),
    next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms>=0),
    handed_off INTEGER NOT NULL CHECK(handed_off IN (0,1)),
    PRIMARY KEY(conversation, recipient_install)
) STRICT;
INSERT INTO push_delivery_v4
    SELECT conversation,recipient_install,msg_id,wire,attempts,next_retry_at_ms,handed_off
    FROM push_delivery WHERE kind=1;
DROP TABLE push_delivery;
ALTER TABLE push_delivery_v4 RENAME TO push_delivery;
CREATE TABLE storage_meta_v4 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 4),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v4
    SELECT singleton,4,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v4 RENAME TO storage_meta;
";
const V5_DOWNGRADE: &str = "
DROP TABLE service_local;
DROP TABLE device_relay;
CREATE TABLE storage_meta_v5 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 5),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v5
    SELECT singleton,5,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v5 RENAME TO storage_meta;
";
const V3_DOWNGRADE: &str = "
DROP TABLE push_local;
DROP TABLE push_tag;
DROP TABLE push_peer;
DROP TABLE push_own;
DROP TABLE push_delivery;
ALTER TABLE outbox DROP COLUMN pushed;
CREATE TABLE storage_meta_v3 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 3),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v3
    SELECT singleton,3,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v3 RENAME TO storage_meta;
";
const V6_DOWNGRADE: &str = "
DROP TABLE service_local;
";
const V7_DOWNGRADE: &str = "
ALTER TABLE service_local DROP COLUMN share_read;
";
const V9_DOWNGRADE: &str = "
DROP TABLE history_give;
DROP TABLE history_skip;
DROP TABLE history_take;
DROP TABLE history_head;
DROP TABLE history_start;
DROP INDEX message_sent;
DROP INDEX message_unsent;
DROP INDEX message_line;
";
const V8_DOWNGRADE: &str = "
DROP TABLE group_chat;
DROP TABLE group_change;
DROP TABLE group_state;
DROP TABLE group_entry;
DROP TABLE group_cursor;
DROP TABLE group_card;
DROP TABLE group_join;
DROP TABLE group_name;
DROP TABLE group_text;
DROP TABLE group_unpushed;
DROP TABLE group_read;
DROP TABLE group_queued;
DROP TABLE group_held;
DROP TABLE group_budget;
DROP TABLE group_invite;
DROP TABLE push_old_tag;
ALTER TABLE message DROP COLUMN kind;
ALTER TABLE outbox DROP COLUMN payload;
ALTER TABLE queue_own DROP COLUMN whole_at_ms;
ALTER TABLE queue_own DROP COLUMN taken_since;
CREATE TABLE conversation_v8 (
    id BLOB PRIMARY KEY NOT NULL CHECK(length(id)=32),
    peer BLOB UNIQUE NOT NULL CHECK(length(peer)=32),
    lamport_max INTEGER NOT NULL CHECK(lamport_max>=0),
    local_prev_hash BLOB NOT NULL CHECK(length(local_prev_hash)=32),
    change_revision INTEGER NOT NULL CHECK(change_revision>=0),
    unread INTEGER NOT NULL CHECK(unread>=0)
) STRICT;
INSERT INTO conversation_v8
    SELECT id,peer,lamport_max,local_prev_hash,change_revision,unread FROM conversation;
DROP TABLE conversation;
ALTER TABLE conversation_v8 RENAME TO conversation;
CREATE INDEX conversation_recency ON conversation(change_revision DESC,id DESC);
";
fn storage_meta_at(tx: &rusqlite::Transaction<'_>, version: i64) -> Result<(), CoreError> {
    tx.execute_batch(&format!(
        "CREATE TABLE storage_meta_old (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = {version}),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_old
    SELECT singleton,{version},db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_old RENAME TO storage_meta;"
    ))
    .map_err(probe_error)
}
/// Begins every downgrade: the transaction, with the tables already back at v8. `conversation` is
/// rebuilt, so foreign keys stay off on this connection.
fn begin_at_v8(c: &mut rusqlite::Connection) -> Result<rusqlite::Transaction<'_>, CoreError> {
    c.pragma_update(None, "foreign_keys", false).map_err(probe_error)?;
    let tx = c.transaction().map_err(probe_error)?;
    tx.execute_batch(V9_DOWNGRADE).map_err(probe_error)?;
    tx.execute_batch(V8_DOWNGRADE).map_err(probe_error)?;
    Ok(tx)
}
fn downgrade(root: &Path, p: Arc<dyn KeyProtector>, version: i64, steps: &[&str]) -> Result<(), CoreError> {
    crate::storage::migration::with_raw_connection(root, &*p, |c| {
        let tx = begin_at_v8(c)?;
        for step in steps {
            tx.execute_batch(step).map_err(probe_error)?;
        }
        storage_meta_at(&tx, version)?;
        tx.pragma_update(None, "user_version", version).map_err(probe_error)?;
        tx.commit().map_err(probe_error)
    })
}
/// Runs one upgrade on a closed store, and looks at the connection it ran on: a store that opens
/// normally has a new one by then.
fn upgrade_only(
    root: &Path,
    p: Arc<dyn KeyProtector>,
    upgrade: fn(&mut rusqlite::Connection) -> Result<(), CoreError>,
) -> Result<UpgradeProbe, CoreError> {
    crate::storage::migration::with_raw_connection(root, &*p, |c| {
        let result = upgrade(c).map_err(|e| e.code);
        Ok(UpgradeProbe {
            result,
            foreign_keys: c
                .pragma_query_value(None, "foreign_keys", |r| r.get(0))
                .map_err(probe_error)?,
            violations: dump_rows(c, "PRAGMA foreign_key_check")?.1,
        })
    })
}
/// `bytes` as an SQL blob literal.
fn blob(bytes: &[u8]) -> String {
    format!("x'{}'", data_encoding::HEXLOWER.encode(bytes))
}
fn probe_error(_: rusqlite::Error) -> CoreError {
    CoreError::new(ErrorCode::StorageCorrupt, "fixture_probe_failed")
}
fn probe(c: &rusqlite::Connection) -> Result<DbProbe, CoreError> {
    let user_version = c
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(probe_error)?;
    let schema_version = c
        .query_row("SELECT schema_version FROM storage_meta", [], |r| r.get(0))
        .map_err(probe_error)?;
    let names = |sql: &str| -> Result<Vec<String>, CoreError> {
        c.prepare(sql)
            .map_err(probe_error)?
            .query_map([], |r| r.get(0))
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)
    };
    let tables = names("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")?;
    let schema = c
        .prepare("SELECT name,sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY name")
        .map_err(probe_error)?
        .query_map([], |r| {
            let sql: String = r.get(1)?;
            // ADD COLUMN splices its text in before the closing paren, so space before `,` and
            // `)` is not compared.
            let sql = sql.replace('"', "").split_whitespace().collect::<Vec<_>>().join(" ");
            let sql = sql.replace(" ,", ",").replace(" )", ")");
            Ok((r.get(0)?, sql))
        })
        .map_err(probe_error)?
        .collect::<Result<_, _>>()
        .map_err(probe_error)?;
    let columns = names("SELECT name FROM pragma_table_info('message') WHERE name<>'kind' ORDER BY cid")?;
    let (message_rows, message_count) = dump_rows(
        c,
        &format!("SELECT {} FROM message ORDER BY conversation,sender_peer,sender_install,msg_id", columns.join(",")),
    )?;
    let mut v2_rows = Vec::new();
    for table in &tables {
        if table.starts_with("mailbox_")
            || table.starts_with("push_")
            || table.starts_with("queue_")
            || table.starts_with("group_")
            || table.starts_with("history_")
            || table == "device_relay"
            || table == "service_local"
            || table == "sqlite_sequence"
        {
            continue;
        }
        let later = |column: &String| {
            (table == "storage_meta" && column == "schema_version")
                || (table == "outbox" && (column == "pushed" || column == "payload"))
                || ((table == "conversation" || table == "message") && column == "kind")
        };
        let columns: Vec<String> = names(&format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid"))?
            .into_iter()
            .filter(|column| !later(column))
            .collect();
        let sql = format!("SELECT {} FROM {table} ORDER BY rowid", columns.join(","));
        v2_rows.push((table.clone(), dump_rows(c, &sql)?.0));
    }
    let mailbox_local = if tables.iter().any(|t| t == "mailbox_local") {
        c.prepare("SELECT singleton,enabled,first_link_shown FROM mailbox_local ORDER BY singleton")
            .map_err(probe_error)?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)?
    } else {
        Vec::new()
    };
    let has_v2_columns = c
        .query_row(
            "SELECT count(*) FROM pragma_table_info('outbox') WHERE name='reencrypts'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(probe_error)?
        == 1;
    let has_v4_columns = c
        .query_row(
            "SELECT count(*) FROM pragma_table_info('outbox') WHERE name='pushed'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(probe_error)?
        == 1;
    let columns = match (has_v2_columns, has_v4_columns) {
        (true, true) => "reencrypts,waiting_peer_update,pushed",
        (true, false) => "reencrypts,waiting_peer_update,NULL",
        _ => "NULL,NULL,NULL",
    };
    let push_local = if tables.iter().any(|t| t == "push_local") {
        c.prepare("SELECT id,enabled,platform,token,own_tag,own_handle,own_issued_at_ms FROM push_local ORDER BY id")
            .map_err(probe_error)?
            .query_map([], |r| {
                Ok(PushLocalProbe {
                    id: r.get(0)?,
                    enabled: r.get(1)?,
                    platform: r.get(2)?,
                    token: r.get(3)?,
                    own_tag: r.get(4)?,
                    own_handle: r.get(5)?,
                    own_issued_at_ms: r.get(6)?,
                })
            })
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)?
    } else {
        Vec::new()
    };
    let mut v4_rows = Vec::new();
    let since_v9 = |table: &str| table == "push_old_tag";
    for table in tables.iter().filter(|t| (t.starts_with("mailbox_") || t.starts_with("push_")) && !since_v9(t)) {
        let later = |column: &String| {
            (table == "mailbox_device" && (column == "qualified" || column == "last_seen_ms"))
                || (table == "push_delivery" && column == "kind")
        };
        let columns: Vec<String> = names(&format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid"))?
            .into_iter()
            .filter(|column| !later(column))
            .collect();
        let columns = columns.join(",");
        v4_rows.push((table.clone(), dump_rows(c, &format!("SELECT {columns} FROM {table} ORDER BY {columns}"))?.0));
    }
    let has_column = |table: &str, column: &str| -> Result<bool, CoreError> {
        c.query_row(
            &format!("SELECT count(*) FROM pragma_table_info('{table}') WHERE name='{column}'"),
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|n| n == 1)
        .map_err(probe_error)
    };
    let queue_local = if tables.iter().any(|t| t == "queue_local") {
        c.prepare("SELECT id,mode,qualified,qualified_at_ms,verdict_at_ms FROM queue_local ORDER BY id")
            .map_err(probe_error)?
            .query_map([], |r| {
                Ok(QueueLocalProbe {
                    id: r.get(0)?,
                    mode: r.get(1)?,
                    qualified: r.get(2)?,
                    qualified_at_ms: r.get(3)?,
                    verdict_at_ms: r.get(4)?,
                })
            })
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)?
    } else {
        Vec::new()
    };
    let push_delivery_kind = if has_column("push_delivery", "kind")? {
        c.prepare("SELECT kind FROM push_delivery ORDER BY conversation,recipient_install,kind")
            .map_err(probe_error)?
            .query_map([], |r| r.get(0))
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)?
    } else {
        Vec::new()
    };
    let mailbox_device_v5 = if has_column("mailbox_device", "qualified")? {
        c.prepare("SELECT qualified,last_seen_ms FROM mailbox_device ORDER BY installation")
            .map_err(probe_error)?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)?
    } else {
        Vec::new()
    };
    let mut v5_rows = Vec::new();
    for table in tables.iter().filter(|t| t.starts_with("queue_")) {
        let columns = names(&format!("SELECT name FROM pragma_table_info('{table}') WHERE name NOT IN ('whole_at_ms','taken_since') ORDER BY cid"))?.join(",");
        v5_rows.push((table.clone(), dump_rows(c, &format!("SELECT {columns} FROM {table} ORDER BY {columns}"))?.0));
    }
    let mut v8_rows = Vec::new();
    for table in tables.iter().filter(|t| *t == "device_relay" || *t == "service_local") {
        v8_rows.push((table.clone(), dump_rows(c, &format!("SELECT * FROM {table} ORDER BY rowid"))?.0));
    }
    let numbers = |sql: &str| -> Result<Vec<i64>, CoreError> {
        c.prepare(sql)
            .map_err(probe_error)?
            .query_map([], |r| r.get(0))
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)
    };
    let (kinds, group_budget) = if has_column("conversation", "kind")? {
        let kinds = (
            numbers("SELECT kind FROM conversation ORDER BY rowid")?,
            numbers("SELECT kind FROM message ORDER BY rowid")?,
        );
        let budget = c
            .prepare("SELECT id,tokens,at_ms FROM group_budget ORDER BY id")
            .map_err(probe_error)?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(probe_error)?
            .collect::<Result<_, _>>()
            .map_err(probe_error)?;
        (kinds, budget)
    } else {
        ((Vec::new(), Vec::new()), Vec::new())
    };
    let mut v9_rows = Vec::new();
    for table in tables.iter().filter(|t| !t.starts_with("history_")) {
        let columns = names(&format!("SELECT name FROM pragma_table_info('{table}') WHERE name<>'schema_version' ORDER BY cid"))?.join(",");
        v9_rows.push((table.clone(), dump_rows(c, &format!("SELECT rowid,{columns} FROM {table} ORDER BY rowid"))?.0));
    }
    let outbox = c
        .prepare(&format!(
            "SELECT msg_id,codec,wire,attempts,retry_delay_ms,next_retry_at_ms,dispatch_state,{columns} \
             FROM outbox ORDER BY msg_id"
        ))
        .map_err(probe_error)?
        .query_map([], |r| {
            Ok(OutboxProbe {
                msg_id: r.get(0)?,
                codec: r.get(1)?,
                wire: r.get(2)?,
                attempts: r.get(3)?,
                retry_delay_ms: r.get(4)?,
                next_retry_at_ms: r.get(5)?,
                dispatch_state: r.get(6)?,
                reencrypts: r.get(7)?,
                waiting_peer_update: r.get(8)?,
                pushed: r.get(9)?,
            })
        })
        .map_err(probe_error)?
        .collect::<Result<_, _>>()
        .map_err(probe_error)?;
    Ok(DbProbe {
        user_version,
        schema_version,
        tables,
        schema,
        message_count,
        message_rows,
        outbox,
        v2_rows,
        mailbox_local,
        push_local,
        v4_rows,
        queue_local,
        push_delivery_kind,
        mailbox_device_v5,
        v5_rows,
        v8_rows,
        kinds,
        group_budget,
        v9_rows,
    })
}
/// Canonical, type-tagged dump of every row `sql` returns, and the row count.
fn dump_rows(c: &rusqlite::Connection, sql: &str) -> Result<(Vec<u8>, u64), CoreError> {
    use rusqlite::types::ValueRef;
    let mut out = Vec::new();
    let mut count = 0;
    let mut stmt = c.prepare(sql).map_err(probe_error)?;
    let columns = stmt.column_count();
    let mut rows = stmt.query([]).map_err(probe_error)?;
    while let Some(row) = rows.next().map_err(probe_error)? {
        count += 1;
        for i in 0..columns {
            match row.get_ref(i).map_err(probe_error)? {
                ValueRef::Null => out.push(0),
                ValueRef::Integer(n) => {
                    out.push(1);
                    out.extend(n.to_be_bytes());
                }
                ValueRef::Real(f) => {
                    out.push(2);
                    out.extend(f.to_be_bytes());
                }
                ValueRef::Text(t) | ValueRef::Blob(t) => {
                    out.push(3);
                    out.extend((t.len() as u64).to_be_bytes());
                    out.extend(t);
                }
            }
        }
    }
    Ok((out, count))
}

/// What `Messages::mls_create_group` produced for the peer.
pub struct MlsCreated {
    pub group_id: Vec<u8>,
    pub first_commit_hash: [u8; 32],
    pub commit: Vec<u8>,
    pub welcome: Vec<u8>,
}
/// What became of a received Commit, as the group protocol reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlsCommitOutcome {
    Ack,
    Joined,
    Adopted,
    Held,
    Failed { class: u8, epoch: u64 },
    Rejoin,
    Later,
    Removed,
}
impl From<Outcome> for MlsCommitOutcome {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Ack => Self::Ack,
            Outcome::Joined => Self::Joined,
            Outcome::Adopted => Self::Adopted,
            Outcome::Held(_) => Self::Held,
            Outcome::Failed { class, epoch } => Self::Failed { class, epoch },
            Outcome::Rejoin { .. } => Self::Rejoin,
            Outcome::Later => Self::Later,
            Outcome::Removed => Self::Removed,
        }
    }
}
/// A valid KeyPackage of the installation derived from `device_seed` for account `peer`, whose
/// private keys are thrown away: it can be added to a group but that device never joins.
pub fn mls_detached_key_package(peer: crate::account::PeerId, device_seed: [u8; 32]) -> Vec<u8> {
    let device = crate::account::derive_device(crate::account::Secret32::from(device_seed)).unwrap();
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection.execute_batch(include_str!("schema.sql")).unwrap();
    let provider = crate::mls::MlsProvider::new(
        crate::mls::kv::KvStore::load(&connection, [0; 32]).unwrap(),
    );
    crate::mls::group::new_key_package(
        &provider,
        &crate::mls::identity::mls_signer(&device),
        &crate::mls::identity::MlsCredential::issue(peer, &device),
    )
    .unwrap()
}
/// The conversation, epoch and Commit inside a kind 17 `Commit` frame (the complete envelope).
pub fn mls_commit_from_wire(wire: &[u8]) -> Option<(ConversationId, u64, Vec<u8>)> {
    let inner = crate::account::auth::payload(wire, 17).ok()?;
    match crate::mls::wire::MlsFrame::decode(&inner).ok()? {
        crate::mls::wire::MlsFrame::Commit { conversation, epoch, commit } => Some((conversation, epoch, commit)),
        _ => None,
    }
}
/// The conversation and ciphertext inside a kind 17 `App` frame (the complete envelope).
pub fn mls_app_from_wire(wire: &[u8]) -> Option<(ConversationId, Vec<u8>)> {
    let inner = crate::account::auth::payload(wire, 17).ok()?;
    match crate::mls::wire::MlsFrame::decode(&inner).ok()? {
        crate::mls::wire::MlsFrame::App { conversation, ciphertext } => Some((conversation, ciphertext)),
        _ => None,
    }
}

pub struct Fixture {
    pub handle: Handle,
}
#[derive(Clone)]
pub struct Handle(StorageHandle);
impl Handle {
    pub async fn discard_pending(&self) -> Result<(), CoreError> {
        self.0.discard_pending().await
    }
    pub async fn load_account(&self) -> Result<Option<StoredPlaintext>, CoreError> {
        self.0.load_account().await
    }
    pub async fn commit_account(&self, state: StoredPlaintext) -> Result<(), CoreError> {
        self.0.commit_account(state).await
    }
    pub async fn suspend(&self) -> Result<(), CoreError> {
        self.0.suspend().await
    }
    pub async fn resume(&self) -> Result<(), CoreError> {
        self.0.resume().await
    }
    pub fn accepted_ticket(&self) -> u64 {
        self.0.accepted_ticket()
    }
    pub fn invalidate(&self, ticket: u64) {
        self.0.invalidate(ticket);
    }
}
pub struct Pause {
    entered: tokio::sync::Mutex<Option<oneshot::Receiver<()>>>,
    release: Option<std::sync::mpsc::Sender<()>>,
}
impl Pause {
    pub async fn wait_entered(&self) {
        self.entered.lock().await.take().unwrap().await.unwrap();
    }
    pub fn release(mut self) {
        let _ = self.release.take().unwrap().send(());
    }
}
impl Drop for Pause {
    fn drop(&mut self) {
        if let Some(tx) = self.release.take() {
            let _ = tx.send(());
        }
    }
}
impl Fixture {
    pub async fn saturate_message_attempts(&self,key:MessageKey,receipt:bool)->Result<(),CoreError> {
        let (tx,rx)=oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::SaturateAttempts(key,receipt,tx))).await;
        rx.await.unwrap()
    }
    pub async fn pause_message_reply(&self)->Pause {
        let (entered,rx)=oneshot::channel();let (release,wait)=std::sync::mpsc::channel();let (tx,done)=oneshot::channel();
        self.handle.0.test(TestOp::MessageReplyPause(entered,wait,tx)).await;done.await.unwrap();
        Pause {entered:tokio::sync::Mutex::new(Some(rx)),release:Some(release)}
    }

    pub async fn message_counts(&self)->Result<(u64,u64,u64,u64),CoreError> {
        let (tx,rx)=oneshot::channel();self.handle.0.test(TestOp::Message(FixtureOp::Counts(tx))).await;rx.await.unwrap()
    }
    pub async fn message_clock_after_operation(&self,clock:Arc<crate::account::clock::FakeClock>,seconds:u64) {
        let (tx,rx)=oneshot::channel();self.handle.0.test(TestOp::MessageClock(clock,seconds,tx)).await;rx.await.unwrap()
    }

    pub async fn message_fault(&self, fault: CommitFault) {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::MessageFault(fault, None, tx)).await;
        rx.await.unwrap();
    }
    /// `fault` for the next faultable operation on message `key`: upkeep that writes other rows
    /// meanwhile (a prune after a device list changed) does not take it.
    pub async fn message_key_fault(&self, key: MessageKey, fault: CommitFault) {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::MessageFault(fault, Some(key), tx)).await;
        rx.await.unwrap();
    }
    /// `fault` for the received ciphertext this store opens after `skip` others.
    pub async fn message_open_fault(&self, skip: usize, fault: CommitFault) {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::MessageOpenFault(skip, fault, tx)).await;
        rx.await.unwrap();
    }
    pub(crate) async fn message_op(&self, op: MessageDbOp) -> Result<MessageDbReply, CoreError> {
        self.messages().await?.mls(op).await
    }
    pub async fn history_op(&self, op: HistoryDbOp) -> Result<HistoryDbReply, CoreError> {
        match self.message_op(MessageDbOp::History(op)).await? {
            MessageDbReply::History(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    /// Runs one SQL statement and answers with its rows, for a state that no operation makes. The
    /// error says what SQLite said.
    pub async fn sql(&self, sql: &str) -> Result<Vec<Vec<rusqlite::types::Value>>, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::Sql(sql.into(), tx))).await;
        rx.await.unwrap()
    }
    pub async fn messages(&self) -> Result<Messages, CoreError> {
        use crate::account::storage::schema::AccountState;
        let stored = self.handle.load_account().await?.ok_or_else(|| {
            CoreError::new(ErrorCode::AccountRestricted, "active_account_required")
        })?;
        let AccountState::Active(local) = AccountState::decode(&stored)? else {
            return Err(CoreError::new(
                ErrorCode::AccountRestricted,
                "active_account_required",
            ));
        };
        Ok(Messages(MessageRepo::new(self.handle.0.clone(), &local)))
    }
    /// Turns an M4 plaintext job (codec 1) into the "awaiting encryption" row (codec 3, no
    /// wire) that the v1 -> v2 upgrade makes of it.
    pub async fn mls_promote_outbox(&self, key: MessageKey) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsPromote(key, tx))).await;
        rx.await.unwrap()
    }
    pub async fn mls_outbox(&self, key: MessageKey) -> Result<MlsOutbox, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsOutbox(key, tx))).await;
        rx.await.unwrap()
    }
    /// Lowers (or with `None` restores) the outbox byte cap that sealing enforces.
    pub async fn mls_outbox_cap(&self, cap: Option<u64>) {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsOutboxCap(cap, tx))).await;
        rx.await.unwrap();
    }
    /// Lets the next own Commit of the conversation be made before the last one is acknowledged.
    pub async fn mls_clear_commit_flag(&self, conversation: ConversationId) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsClearCommitFlag(conversation, tx))).await;
        rx.await.unwrap()
    }
    /// The kind 17 frame of one queued delivery (kind 1 Commit, 2 Welcome), if it is queued.
    pub async fn mls_delivery_frame(
        &self,
        conversation: ConversationId,
        recipient: crate::account::InstallationId,
        kind: u8,
        epoch: u64,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsDeliveryFrame(conversation, recipient, kind, epoch, tx))).await;
        rx.await.unwrap()
    }
    /// Queues a delivery row as is (`Some((body, next_retry_at_ms))`) or deletes one (`None`).
    pub async fn mls_set_delivery(
        &self,
        conversation: ConversationId,
        recipient: crate::account::InstallationId,
        kind: u8,
        epoch: u64,
        row: Option<(Vec<u8>, u64)>,
    ) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsSetDelivery(conversation, recipient, kind, epoch, row, tx))).await;
        rx.await.unwrap()
    }
    /// The labels of every global-scope `mls_kv` row (`KeyPackage`, ...), in insertion order,
    /// after writing `plant` (a raw key and value) there if given.
    pub async fn mls_global_rows(&self, plant: Option<(Vec<u8>, Vec<u8>)>) -> Result<Vec<String>, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsGlobalRows(plant, tx))).await;
        rx.await.unwrap()
    }
    /// Writes one raw `mls_kv` row (key, value as given) into `conversation`'s scope.
    pub async fn mls_plant_row(&self, conversation: ConversationId, key: Vec<u8>, value: Vec<u8>) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsPlantRow(conversation, key, value, tx))).await;
        rx.await.unwrap()
    }
    /// The `push_peer` rows and the `mailbox_notify` count.
    pub async fn push_peer_state(&self) -> Result<PushPeerState, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::PushPeerState(tx))).await;
        rx.await.unwrap()
    }
    /// This device's queues and the ones other devices announced (M8).
    pub async fn queue_tables(&self) -> Result<QueueTables, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::QueueTables(tx))).await;
        rx.await.unwrap()
    }
    /// The `device_relay` rows: each device's transport key and the relay stored for it, in key
    /// order.
    pub async fn device_relays(&self) -> Result<Vec<([u8; 32], String)>, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::DeviceRelays(tx))).await;
        rx.await.unwrap()
    }
    /// Deletes every `device_relay` row.
    pub async fn drop_device_relays(&self) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::DropDeviceRelays(tx))).await;
        rx.await.unwrap()
    }
    /// `true`: every row written to `device_relay` is refused, also after the database is
    /// reopened, until `false`. The deletes of an account commit (`relay_store::prune`) still run.
    pub async fn device_relay_write_fault(&self, on: bool) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::DeviceRelayWriteFault(on, tx))).await;
        rx.await.unwrap()
    }
    /// `true`: every read and write of `device_relay` fails, also after the database is reopened,
    /// until `false`. An account commit reads it too (`relay_store::prune`), so it fails as well.
    pub async fn device_relay_read_fault(&self, on: bool) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::DeviceRelayReadFault(on, tx))).await;
        rx.await.unwrap()
    }
    /// This device's push setting, handles and their queued deliveries.
    pub async fn push_state(&self) -> Result<PushState, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::PushState(tx))).await;
        rx.await.unwrap()
    }
    /// The device log, cursors and pulls, and counts of the other per-device tables.
    pub async fn mailbox_state(&self) -> Result<MailboxState, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MailboxState(tx))).await;
        rx.await.unwrap()
    }
    /// The database size in bytes, `page_count × page_size`.
    pub async fn db_bytes(&self) -> Result<u64, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::DbBytes(tx))).await;
        rx.await.unwrap()
    }
    /// Records a `Frame` entry (fixed ids) with `body` at `now`; its seq, or `None` if refused.
    pub async fn mailbox_record(&self, body: Vec<u8>, now: u64) -> Result<Option<u64>, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MailboxRecord(body, now, tx))).await;
        rx.await.unwrap()
    }
    /// Records a `Frame` entry with `body` as sent by `sender_install` of `sender_peer` in
    /// `conversation`; its seq, or `None` if refused.
    pub async fn mailbox_record_as(
        &self,
        conversation: ConversationId,
        sender_peer: crate::account::PeerId,
        sender_install: crate::account::InstallationId,
        body: Vec<u8>,
        now: u64,
    ) -> Result<Option<u64>, CoreError> {
        let (tx, rx) = oneshot::channel();
        let op = FixtureOp::MailboxRecordAs(conversation, sender_peer, sender_install, body, now, tx);
        self.handle.0.test(TestOp::Message(op)).await;
        rx.await.unwrap()
    }
    /// A `mailbox_device` and a `mailbox_handoff` row of `installation`, and a
    /// `mailbox_status_ahead` row, all at `at`.
    pub async fn mailbox_seed(&self, installation: crate::account::InstallationId, at: u64) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MailboxSeed(installation, at, tx))).await;
        rx.await.unwrap()
    }
    /// Records `installation` as a mailbox device of this account, or not, as its `Announce`
    /// does (for a test that needs it recorded at a precise moment).
    pub async fn mailbox_mark(&self, installation: crate::account::InstallationId, mailbox: bool, at: u64) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MailboxMark(installation, mailbox, at, tx))).await;
        rx.await.unwrap()
    }
    /// Deletes the message and what refers to it, as deleting its conversation would.
    pub async fn drop_message(&self, key: MessageKey) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::DropMessage(key, tx))).await;
        rx.await.unwrap()
    }
    pub async fn due_hint(&self, now: u64) -> Result<bool, CoreError> {
        self.handle.0.due_hint(now).await
    }
    pub async fn mls_state(&self, conversation: ConversationId) -> Result<MlsState, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Message(FixtureOp::MlsState(conversation, tx))).await;
        rx.await.unwrap()
    }
    pub async fn message_facts(&self, key: MessageKey) -> Result<MessageFacts, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .0
            .test(TestOp::Message(FixtureOp::Facts(key, tx)))
            .await;
        rx.await.unwrap()
    }
    pub async fn fill_message_quota(
        &self,
        key: MessageKey,
        count: u64,
        bytes: Option<u64>,
    ) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .0
            .test(TestOp::Message(FixtureOp::Fill(key, count, bytes, tx)))
            .await;
        rx.await.unwrap()
    }
    pub async fn deliver_message(&self, key: MessageKey) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .0
            .test(TestOp::Message(FixtureOp::Delivered(key, tx)))
            .await;
        rx.await.unwrap()
    }
    pub async fn set_message_lamport(
        &self,
        id: ConversationId,
        value: u64,
    ) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .0
            .test(TestOp::Message(FixtureOp::Lamport(id, value, tx)))
            .await;
        rx.await.unwrap()
    }
    pub(crate) fn from_handle(handle: StorageHandle) -> Self {
        Self {
            handle: Handle(handle),
        }
    }
    /// Narrow corruption fixture, never an arbitrary SQL/key interface.
    pub fn set_unknown_schema(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        let mut opened = crate::storage::migration::open_or_migrate(root, &*p)?;
        drop(opened.connection.take());
        opened.ownership.with_lock(|root| {
            let c = crate::storage::migration::reopen(root, &*p, &opened.secrets.db_id)?;
            c.pragma_update(None, "user_version", 99).map_err(|_| {
                CoreError::new(ErrorCode::StorageCorrupt, "fixture_schema_write_failed")
            })
        })
    }
    /// Rewrite a closed, migrated store into the exact M4 (schema v1) shape: the relay, queue, push, mailbox and MLS
    /// tables and the v2/v4 outbox columns go away, `user_version` and `schema_version` return to 1, and
    /// every queued row becomes the M4 plaintext job (codec 1) with the canonical text frame an
    /// M4 app would have queued for it. Only valid while no row is sealed (codec 2).
    pub fn downgrade_to_v1(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = begin_at_v8(c)?;
            let other: i64 = tx
                .query_row("SELECT count(*) FROM outbox WHERE codec<>3", [], |r| r.get(0))
                .map_err(probe_error)?;
            if other != 0 {
                return Err(CoreError::new(ErrorCode::InvalidMessage, "fixture_not_downgradable"));
            }
            type Row = (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, i64, Vec<u8>, i64, String);
            let rows: Vec<Row> = tx
                .prepare("SELECT m.conversation,m.sender_peer,m.sender_install,m.msg_id,m.lamport,m.prev_hash,m.sent_at_ms,m.body FROM outbox o JOIN message m USING(conversation,sender_peer,sender_install,msg_id)")
                .map_err(probe_error)?
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
                })
                .map_err(probe_error)?
                .collect::<Result<_, _>>()
                .map_err(probe_error)?;
            let bad = |_| CoreError::new(ErrorCode::InvalidMessage, "fixture_not_downgradable");
            for (conversation, sender, install, id, lamport, prev, sent_at, body) in rows {
                let frame = crate::message::wire::TextFrame {
                    key: MessageKey {
                        conversation: ConversationId(conversation.clone().try_into().map_err(bad)?),
                        sender: crate::account::PeerId(sender.clone().try_into().map_err(bad)?),
                        installation: crate::account::InstallationId(install.clone().try_into().map_err(bad)?),
                        id: MessageId(id.clone().try_into().map_err(bad)?),
                    },
                    lamport: lamport as u64,
                    prev_hash: prev.try_into().map_err(bad)?,
                    sent_at_ms: sent_at as u64,
                    body,
                };
                tx.execute(
                    "UPDATE outbox SET wire=?5 WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
                    rusqlite::params![conversation, sender, install, id, frame.encode().0.as_slice()],
                )
                .map_err(probe_error)?;
            }
            tx.execute_batch(V5_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V4_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V3_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V2_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V1_DOWNGRADE).map_err(probe_error)?;
            tx.pragma_update(None, "user_version", 1).map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Rewrite a closed, migrated store into the exact M5 (schema v2) shape: the relay, queue, push and mailbox
    /// tables and `outbox.pushed` go away and `user_version` and `schema_version` return to 2.
    pub fn downgrade_to_v2(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = begin_at_v8(c)?;
            tx.execute_batch(V5_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V4_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V3_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V2_DOWNGRADE).map_err(probe_error)?;
            tx.pragma_update(None, "user_version", 2).map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Rewrite a closed, migrated store into the exact M6 (schema v3) shape: the relay, queue and push tables and
    /// `outbox.pushed` go away and `user_version` and `schema_version` return to 3.
    pub fn downgrade_to_v3(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = begin_at_v8(c)?;
            tx.execute_batch(V5_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V4_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V3_DOWNGRADE).map_err(probe_error)?;
            tx.pragma_update(None, "user_version", 3).map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Rewrite a closed, migrated store into the exact M7 (schema v4) shape: the relay and queue
    /// tables and the v5 `mailbox_device` columns go away, `push_delivery` keeps its PushHandle
    /// (kind 1) rows without `kind`, and `user_version` and `schema_version` return to 4.
    pub fn downgrade_to_v4(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = begin_at_v8(c)?;
            tx.execute_batch(V5_DOWNGRADE).map_err(probe_error)?;
            tx.execute_batch(V4_DOWNGRADE).map_err(probe_error)?;
            tx.pragma_update(None, "user_version", 4).map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Rewrite a closed, migrated store into the exact M8 (schema v5) shape: the relay table goes
    /// away and `user_version` and `schema_version` return to 5.
    pub fn downgrade_to_v5(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = begin_at_v8(c)?;
            tx.execute_batch(V5_DOWNGRADE).map_err(probe_error)?;
            tx.pragma_update(None, "user_version", 5).map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Rewrite a closed, migrated store into the exact v6 shape: `service_local` goes away too.
    pub fn downgrade_to_v6(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        downgrade(root, p, 6, &[V6_DOWNGRADE])
    }
    /// Rewrite a closed, migrated store into the exact v7 shape: `share_read` goes away too.
    pub fn downgrade_to_v7(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        downgrade(root, p, 7, &[V7_DOWNGRADE])
    }
    /// Rewrite a closed, migrated store without group conversations into the exact v8 shape: the
    /// group tables, both `kind` columns and `outbox.payload` go away, and `conversation.peer` is required again.
    pub fn downgrade_to_v8(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        downgrade(root, p, 8, &[])
    }
    /// Give a closed v8 store a second conversation, and its first one a received text with a row
    /// in every table that refers to one, all in the exact v8 column shapes.
    pub fn seed_v8_rows(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = c.transaction().map_err(probe_error)?;
            let first: Vec<u8> = tx
                .query_row("SELECT id FROM conversation ORDER BY id LIMIT 1", [], |r| r.get(0))
                .map_err(probe_error)?;
            let first = blob(&first);
            let [peer, install, hash, other] = [2u8, 3, 5, 8].map(|n| blob(&[n; 32]));
            let id = blob(&[4; 16]);
            tx.execute_batch(&format!(
                "INSERT INTO message VALUES({first},{peer},{install},{id},40,{hash},{hash},50,51,'received',0,0,51,60,1,0,NULL,NULL,x'');
                 INSERT INTO receipt_job VALUES({first},{peer},{install},{id},{hash},2,70,3);
                 INSERT INTO mls_receipt VALUES({first},{peer},{install},{id},2,x'0c');
                 INSERT INTO processed_ct VALUES(2,{peer},{install},{hash},53);
                 INSERT INTO mailbox_notify VALUES({first},{peer},{install},{id},{hash});
                 INSERT INTO mailbox_store VALUES(9,{first},{peer},{install},1,{id},{hash},x'0d',52);
                 INSERT INTO conversation VALUES({other},{other},12,{hash},99,4);
                 INSERT INTO mls_peer VALUES({other},{install});
                 INSERT INTO mls_delivery VALUES({other},{install},1,5,x'0e',2,54);
                 INSERT INTO push_tag VALUES({other},{id},x'0f',55,1,0);
                 INSERT INTO device_relay VALUES({other},'https://relay.example/');
                 UPDATE service_local SET push_send=0,share_read=0;"
            ))
            .map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Give a closed v8 store an `mls_peer` row whose conversation does not exist.
    pub fn orphan_v8_row(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            c.execute_batch(
                "PRAGMA foreign_keys=OFF; INSERT INTO mls_peer VALUES(zeroblob(32),zeroblob(32));",
            )
            .map_err(probe_error)
        })
    }
    /// Run only the v8 to v9 upgrade on a closed v8 store.
    pub fn upgrade_v8(root: &Path, p: Arc<dyn KeyProtector>) -> Result<UpgradeProbe, CoreError> {
        upgrade_only(root, p, crate::storage::migration::upgrade_v8_to_v9)
    }
    /// Rewrite a closed, migrated store into the exact v9 shape: the history tables and the
    /// indexes on `message` that came with them go away. Every other row stays, groups included.
    pub fn downgrade_to_v9(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = c.transaction().map_err(probe_error)?;
            tx.execute_batch(V9_DOWNGRADE).map_err(probe_error)?;
            storage_meta_at(&tx, 9)?;
            tx.pragma_update(None, "user_version", 9).map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Give a closed v9 store that has the v8 rows a group, and a row in every table that is still
    /// empty, all in the exact v9 column shapes. The group's rowids in `message` start after a gap.
    pub fn seed_v9_rows(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = c.transaction().map_err(probe_error)?;
            let [group, peer, install, hash, other] = [0xEE, 2u8, 3, 5, 8].map(|n| blob(&[n; 32]));
            let [id, line] = [0xE1u8, 0xE2].map(|n| blob(&[n; 16]));
            tx.execute_batch(&format!(
                "INSERT INTO conversation VALUES({group},NULL,7,{hash},100,1,2);
                 INSERT INTO message VALUES({group},{peer},{install},{line},1,{hash},{hash},80,81,'start',0,0,NULL,NULL,1,0,NULL,NULL,x'',8);
                 INSERT INTO message VALUES({group},{peer},{install},{id},2,{hash},{hash},82,83,'to the group',0,0,83,NULL,0,0,NULL,NULL,x'',1);
                 UPDATE message SET rowid=rowid+100 WHERE conversation={group};
                 UPDATE outbox SET payload=x'10' WHERE msg_id=(SELECT min(msg_id) FROM outbox);
                 UPDATE queue_own SET whole_at_ms=84,taken_since=6;
                 INSERT INTO mls_hold VALUES({other},{peer},{hash},x'11',85);
                 INSERT INTO mailbox_cursor VALUES({install},10);
                 INSERT INTO mailbox_pull VALUES({install},11);
                 INSERT INTO mailbox_status_ahead VALUES({other},{peer},{id},3,86);
                 INSERT INTO mailbox_handoff VALUES({install},{other},{id},{peer},x'12',2,87,88);
                 INSERT INTO mailbox_uptime VALUES(89,90);
                 INSERT INTO push_own VALUES({install},x'13');
                 INSERT INTO push_old_tag VALUES({line},{group},91);
                 INSERT INTO group_chat VALUES({group},{hash},3,0,92,93,94,1,95,'hiking',4,x'14',96,97,1,2,{hash},98,1,{hash},99,1,2,1,100,1);
                 INSERT INTO group_change VALUES({group},{hash},1,{peer},1,x'15');
                 INSERT INTO group_state VALUES({group},{hash},NULL,3,{hash},x'16',NULL,NULL,1,101);
                 INSERT INTO group_state VALUES({group},{other},{hash},2,x'',x'17',x'18',102,0,103);
                 INSERT INTO group_entry VALUES(40,{group},{hash},4,3,{hash},NULL,x'19',{peer},{install},{id},{id},1,104,NULL,NULL);
                 INSERT INTO group_cursor VALUES({group},{peer},{install},12,105);
                 INSERT INTO group_card VALUES({group},{peer},{install},13,x'1a',1);
                 INSERT INTO group_join VALUES({group},{peer},{install},106,x'1b');
                 INSERT INTO group_name VALUES({group},{peer},'Mina');
                 INSERT INTO group_text VALUES({group},{id},{hash},{hash},1,107);
                 INSERT INTO group_unpushed VALUES({group},{id},{peer},{install},108);
                 INSERT INTO group_read VALUES({group},{peer},0,2);
                 INSERT INTO group_queued VALUES(41,{group},{peer},{install},{hash},1,2,109,110);
                 INSERT INTO group_held VALUES(42,{group},{peer},{install},{hash},x'1c',111);
                 UPDATE group_budget SET tokens=112,at_ms=113;
                 INSERT INTO group_invite VALUES({hash},{other},{install},{id},{group},{peer},'hiking',x'1d',4,x'1e',114,1,{id},1);"
            ))
            .map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Run only the v9 to v10 upgrade on a closed v9 store.
    pub fn upgrade_v9(root: &Path, p: Arc<dyn KeyProtector>) -> Result<UpgradeProbe, CoreError> {
        upgrade_only(root, p, crate::storage::migration::upgrade_v9_to_v10)
    }
    /// Give a closed store a group of 4 people with a text from one of them and then one from
    /// this device, which two of the others have read. Returns the key of the second text.
    pub fn seed_group(
        root: &Path,
        p: Arc<dyn KeyProtector>,
        me: crate::account::PeerId,
        installation: crate::account::InstallationId,
    ) -> Result<MessageKey, CoreError> {
        let key = MessageKey {
            conversation: ConversationId([0xEE; 32]),
            sender: me,
            installation,
            id: MessageId([0xE1; 16]),
        };
        let [group, person, reader, behind] = [0xEE, 0x21, 0x22, 0x23].map(|n| blob(&[n; 32]));
        let (own, install, id) = (blob(&me.0), blob(&installation.0), blob(&key.id.0));
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            c.execute_batch(&format!(
                "BEGIN;
                 UPDATE storage_meta SET message_revision=message_revision+1;
                 INSERT INTO conversation SELECT {group},NULL,5,{group},message_revision,1,2 FROM storage_meta;
                 INSERT INTO group_chat VALUES({group},{group},0,0,10,11,12,0,0,'hiking',4,NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL,0,0,0,0,0,0);
                 INSERT INTO push_tag VALUES({group},{id},NULL,NULL,1,0);
                 INSERT INTO message VALUES({group},{person},{install},{id},4,{group},{group},20,20,'9 am?',0,0,20,NULL,0,0,NULL,NULL,x'',1);
                 INSERT INTO message VALUES({group},{own},{install},{id},5,{group},{group},21,21,'9 am',1,0,NULL,NULL,1,0,NULL,NULL,x'',1);
                 INSERT INTO group_text VALUES({group},{id},NULL,NULL,0,21);
                 INSERT INTO group_read VALUES({group},{person},0,5),({group},{reader},0,7),({group},{behind},0,4),({group},{own},0,9);
                 COMMIT;"
            ))
            .map_err(probe_error)
        })?;
        Ok(key)
    }
    /// Give a closed v5 store's first conversation an `Active` `queue_own` row, a `queue_peer`
    /// row and a `queue_delivery` row, written in the exact v5 column shapes.
    pub fn seed_v5_rows(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = c.transaction().map_err(probe_error)?;
            let conversation: Vec<u8> = tx
                .query_row("SELECT id FROM conversation ORDER BY id LIMIT 1", [], |r| r.get(0))
                .map_err(probe_error)?;
            tx.execute(
                "INSERT INTO queue_own VALUES(?1,?2,?3,?4,11,0,NULL,12,1)",
                rusqlite::params![
                    [6u8; 32].as_slice(),
                    conversation,
                    [7u8; 32].as_slice(),
                    [8u8; 32].as_slice()
                ],
            )
            .map_err(probe_error)?;
            tx.execute(
                "INSERT INTO queue_peer VALUES(?1,?2,'https://q.example',?3,?4,13,14,0)",
                rusqlite::params![
                    conversation,
                    [3u8; 32].as_slice(),
                    [9u8; 32].as_slice(),
                    [10u8; 32].as_slice()
                ],
            )
            .map_err(probe_error)?;
            tx.execute(
                "INSERT INTO queue_delivery VALUES(?1,?2,?3,15)",
                rusqlite::params![[3u8; 32].as_slice(), [11u8; 32].as_slice(), [9u8; 32].as_slice()],
            )
            .map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Give a closed v4 store's first conversation two queued `push_delivery` rows (two
    /// recipients, distinct retry facts, one handed off), a `push_peer` row and a `mailbox_device`
    /// row, written in the exact v4 column shapes.
    pub fn seed_v4_rows(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = c.transaction().map_err(probe_error)?;
            let conversation: Vec<u8> = tx
                .query_row("SELECT id FROM conversation ORDER BY id LIMIT 1", [], |r| r.get(0))
                .map_err(probe_error)?;
            for (n, attempts, next, handed_off) in [(3u8, 0, 1_000, 0), (4u8, 7, 99_000, 1)] {
                tx.execute(
                    "INSERT INTO push_delivery VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    rusqlite::params![
                        conversation,
                        [n; 32].as_slice(),
                        [n; 16].as_slice(),
                        [n; 8].as_slice(),
                        attempts,
                        next,
                        handed_off
                    ],
                )
                .map_err(probe_error)?;
            }
            tx.execute(
                "INSERT INTO push_peer VALUES(?1,?2,x'0102',5,6)",
                rusqlite::params![conversation, [3u8; 32].as_slice()],
            )
            .map_err(probe_error)?;
            tx.execute("INSERT INTO mailbox_device VALUES(?1,1,42)", [[5u8; 32].as_slice()])
                .map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// Give a closed v2 store's first conversation two `mls_kv` rows and an `mls_conversation`
    /// row, and seal its first outbox row (codec 2) so both outbox codecs are present.
    pub fn seed_v2_rows(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = c.transaction().map_err(probe_error)?;
            let conversation: Vec<u8> = tx
                .query_row("SELECT id FROM conversation ORDER BY id LIMIT 1", [], |r| r.get(0))
                .map_err(probe_error)?;
            for (key, value) in [(b"k1", b"v1"), (b"k2", b"v2")] {
                tx.execute(
                    "INSERT INTO mls_kv VALUES(?1,?2,?3)",
                    rusqlite::params![[7u8; 32].as_slice(), key.as_slice(), value.as_slice()],
                )
                .map_err(probe_error)?;
            }
            tx.execute(
                "INSERT INTO mls_conversation VALUES(?1,?2,?3,5,NULL,0,0,0,1,NULL)",
                rusqlite::params![conversation, [9u8; 16].as_slice(), [8u8; 32].as_slice()],
            )
            .map_err(probe_error)?;
            tx.execute(
                "UPDATE outbox SET codec=2,wire=x'0a0b' WHERE msg_id=(SELECT min(msg_id) FROM outbox)",
                [],
            )
            .map_err(probe_error)?;
            tx.commit().map_err(probe_error)
        })
    }
    /// On a closed v3 store: insert three `mailbox_store` rows, delete them all, insert one more,
    /// and return that row's `seq`.
    pub fn mailbox_seq_after_clearing(root: &Path, p: Arc<dyn KeyProtector>) -> Result<i64, CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            let tx = c.transaction().map_err(probe_error)?;
            let insert = |n: u8| {
                tx.execute(
                    "INSERT INTO mailbox_store(conversation,sender_peer,sender_install,kind,msg_id,hash,body,recorded_at_ms) \
                     VALUES(?1,?1,?1,1,NULL,?2,x'01',0)",
                    rusqlite::params![[1u8; 32].as_slice(), [n; 32].as_slice()],
                )
            };
            for n in 0..3 {
                insert(n).map_err(probe_error)?;
            }
            tx.execute("DELETE FROM mailbox_store", []).map_err(probe_error)?;
            insert(3).map_err(probe_error)?;
            let seq = tx
                .query_row("SELECT seq FROM mailbox_store", [], |r| r.get(0))
                .map_err(probe_error)?;
            tx.commit().map_err(probe_error)?;
            Ok(seq)
        })
    }
    /// Inspect a closed store without upgrading it.
    pub fn probe_database(root: &Path, p: Arc<dyn KeyProtector>) -> Result<DbProbe, CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| probe(c))
    }
    /// Run the M4 (v1) reader's version check against a closed store.
    pub fn v1_reader_check(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            crate::storage::migration::ready_v1(c)
        })
    }
    /// Run the M5 (v2) reader's version check against a closed store.
    pub fn v2_reader_check(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            crate::storage::migration::ready_v2(c)
        })
    }
    /// Run the M6 (v3) reader's version check against a closed store.
    pub fn v3_reader_check(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            crate::storage::migration::ready_v3(c)
        })
    }
    /// Run the M7 (v4) reader's version check against a closed store.
    pub fn v4_reader_check(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            crate::storage::migration::ready_v4(c)
        })
    }
    /// Run the M8 (v5) reader's version check against a closed store.
    pub fn v5_reader_check(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            crate::storage::migration::ready_v5(c)
        })
    }
    /// Run the M9 (v9) reader's version check against a closed store.
    pub fn v9_reader_check(root: &Path, p: Arc<dyn KeyProtector>) -> Result<(), CoreError> {
        crate::storage::migration::with_raw_connection(root, &*p, |c| {
            crate::storage::migration::ready_v9(c)
        })
    }
    /// The next schema upgrade of the store under `root` fails after its DDL, before commit.
    pub fn fail_next_upgrade(root: &Path) {
        crate::storage::migration::fail_next_upgrade(root);
    }
    pub async fn set_outbox_retry(
        &self,
        key: MessageKey,
        attempts: u64,
        retry_delay_ms: u64,
        next_retry_at_ms: u64,
    ) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.handle
            .0
            .test(TestOp::Message(FixtureOp::OutboxRetry(
                key,
                attempts,
                retry_delay_ms,
                next_retry_at_ms,
                tx,
            )))
            .await;
        rx.await.unwrap()
    }
    pub async fn open(root: &Path, p: Arc<dyn KeyProtector>) -> Result<Self, CoreError> {
        let root = root.to_owned();
        tokio::task::spawn_blocking(move || {
            StorageHandle::open_blocking(root, p).map(|(h, _)| Self { handle: Handle(h) })
        })
        .await
        .unwrap()
    }
    pub fn open_blocking_error(root: &Path, p: Arc<dyn KeyProtector>) -> ErrorCode {
        StorageHandle::open_blocking(root.to_owned(), p)
            .err()
            .expect("fixture unexpectedly opened")
            .code
    }
    pub async fn close(self) {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Stop(tx)).await;
        rx.await.unwrap();
    }
    pub fn live_connections(&self) -> usize {
        self.handle.0.counts.live.load(Ordering::SeqCst)
    }
    pub fn opens(&self) -> usize {
        self.handle.0.counts.opens.load(Ordering::SeqCst)
    }
    pub fn loads(&self) -> usize {
        self.handle.0.counts.loads.load(Ordering::SeqCst)
    }
    /// Per kind of message operation this worker ran: how many, the nanoseconds they took on
    /// its thread, and the part of those spent reading and validating the account.
    pub fn message_timing(&self) -> std::collections::BTreeMap<&'static str, [u64; 3]> {
        self.handle.0.counts.messages.lock().unwrap().clone()
    }
    /// How often an operation wrote the files of the notification extension.
    pub fn push_files(&self) -> usize {
        self.handle.0.counts.push_files.load(Ordering::SeqCst)
    }
    pub fn remaining_capacity(&self) -> usize {
        self.handle.0.capacity()
    }
    pub async fn pause(&self) -> Pause {
        let (entered, rx) = oneshot::channel();
        let (tx, release) = std::sync::mpsc::channel();
        self.handle.0.test(TestOp::Pause(entered, release)).await;
        Pause {
            entered: tokio::sync::Mutex::new(Some(rx)),
            release: Some(tx),
        }
    }
    pub async fn fault(&self, fault: CommitFault) {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Fault(fault, tx)).await;
        rx.await.unwrap();
    }
    pub async fn fault_after_commits(&self, after: usize, fault: CommitFault) {
        let (tx, rx) = oneshot::channel();
        self.handle
            .0
            .test(TestOp::CommitAction(
                after,
                crate::storage::worker::CommitAction::Fault(fault),
                tx,
            ))
            .await;
        rx.await.unwrap();
    }
    pub async fn clock_after_commits(
        &self,
        after: usize,
        clock: Arc<crate::account::clock::FakeClock>,
        seconds: u64,
    ) {
        let (tx, rx) = oneshot::channel();
        self.handle
            .0
            .test(TestOp::CommitAction(
                after,
                crate::storage::worker::CommitAction::Clock(clock, seconds),
                tx,
            ))
            .await;
        rx.await.unwrap();
    }
    pub async fn account_rows(&self) -> usize {
        let (tx, rx) = oneshot::channel();
        self.handle.0.test(TestOp::Rows(tx)).await;
        rx.await.unwrap().unwrap()
    }
}

// Codec fixtures expose the real decoder only in debug test-hook builds.
pub use crate::message::wire::{decode as decode_message, Frame as MessageFrame};
pub use crate::account::MessageMutation;
pub use crate::mls::wire::{IntroResult, MlsFrame, MlsReply};
pub use crate::mls::push_ct::{PushCtError, restore_group_id, strip_group_id};
pub use crate::mls::payload::QueueRefBody;
pub use crate::message::queue_store::{QueueDeliveryRow, QueueOwnRow, QueuePeerRow, QueueTables};
pub use crate::message::push_store::{
    PushDeliveryRow, PushPeerRow, PushPeerState, PushState, PushTagRow,
};
pub use crate::mailbox::wire::{
    ContactName, EntryBody, HandoffEntry, LogEntry, MailboxFrame, MailboxReply, PlainRecord,
};
/// The notification extension's decrypt of one pushed ciphertext against an iOS state file
/// (`push::ios_state`): the text the notification shows, or `None` for what the extension cannot show.
pub fn nse_preview(state_file: &[u8], ciphertext: &[u8]) -> Option<String> {
    let state = crate::push::ios_state::decode_state(state_file)?;
    crate::mls::nse::decrypt_state(&state, ciphertext)
        .ok()
        .map(|preview| preview.body())
}
pub const MAILBOX_MAX_ENTRY_BODY: usize = crate::mailbox::wire::MAX_ENTRY_BODY;
pub fn mailbox_page(entries: impl Iterator<Item = LogEntry>) -> (Vec<LogEntry>, bool) {
    crate::mailbox::wire::page(entries)
}

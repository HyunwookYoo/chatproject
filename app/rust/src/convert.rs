//! Conversions between chat_core types and the types Dart sees.

use crate::api::chat::{
    ChatEvent, CoreError, CoreInfo, ErrorCode, NetworkInfo, NetworkState, NotifyItem, PeerInfo, PeerPath,
    PeerPhase,
};
use crate::frb_generated::StreamSink;

impl From<chat_core::CoreInfo> for CoreInfo {
    fn from(info: chat_core::CoreInfo) -> Self {
        Self { version: info.version, instance_id: info.instance_id }
    }
}

impl From<chat_core::ErrorCode> for ErrorCode {
    fn from(code: chat_core::ErrorCode) -> Self {
        match code {
            chat_core::ErrorCode::InvalidConfig => Self::InvalidConfig,
            chat_core::ErrorCode::AlreadyStartedDifferentConfig => Self::AlreadyStartedDifferentConfig,
            chat_core::ErrorCode::CoreNotStarted => Self::CoreNotStarted,
            chat_core::ErrorCode::NetworkNotStarted => Self::NetworkNotStarted,
            chat_core::ErrorCode::InvalidPeerAddress => Self::InvalidPeerAddress,
            chat_core::ErrorCode::SelfConnection => Self::SelfConnection,
            chat_core::ErrorCode::PeerNotConnected => Self::PeerNotConnected,
            chat_core::ErrorCode::MessageTooLarge => Self::MessageTooLarge,
            chat_core::ErrorCode::Busy => Self::Busy,
            chat_core::ErrorCode::NetworkTimeout => Self::NetworkTimeout,
            chat_core::ErrorCode::TransportFailed => Self::TransportFailed,
            chat_core::ErrorCode::NotAvailable => Self::NotAvailable,
            chat_core::ErrorCode::InvalidRecovery => Self::InvalidRecovery,
            chat_core::ErrorCode::StorageLocked => Self::StorageLocked,
            chat_core::ErrorCode::StorageMissing => Self::StorageMissing,
            chat_core::ErrorCode::StorageCorrupt => Self::StorageCorrupt,
            chat_core::ErrorCode::StorageFull => Self::StorageFull,
            chat_core::ErrorCode::PairHistoryFull => Self::PairHistoryFull,
            chat_core::ErrorCode::InvalidMessage => Self::InvalidMessage,
            chat_core::ErrorCode::MessageConflict => Self::MessageConflict,
            chat_core::ErrorCode::MessageNotFound => Self::MessageNotFound,
            chat_core::ErrorCode::ContactRequired => Self::ContactRequired,
            chat_core::ErrorCode::UnsupportedMessageVersion => Self::UnsupportedMessageVersion,
            chat_core::ErrorCode::StorageUncertain => Self::StorageUncertain,
            chat_core::ErrorCode::EraseIncomplete => Self::EraseIncomplete,
            chat_core::ErrorCode::AccountExists => Self::AccountExists,
            chat_core::ErrorCode::WriterBusy => Self::WriterBusy,
            chat_core::ErrorCode::InvalidInvite => Self::InvalidInvite,
            chat_core::ErrorCode::InviteExpired => Self::InviteExpired,
            chat_core::ErrorCode::DeviceLimit => Self::DeviceLimit,
            chat_core::ErrorCode::PairMismatch => Self::PairMismatch,
            chat_core::ErrorCode::PairExpired => Self::PairExpired,
            chat_core::ErrorCode::RecordConflict => Self::RecordConflict,
            chat_core::ErrorCode::RecordUnavailable => Self::RecordUnavailable,
            chat_core::ErrorCode::AuthFailed => Self::AuthFailed,
            chat_core::ErrorCode::AccountRestricted => Self::AccountRestricted,
        }
    }
}

impl From<chat_core::CoreError> for CoreError {
    fn from(err: chat_core::CoreError) -> Self {
        Self { code: err.code.into(), detail: err.detail }
    }
}

impl From<chat_core::NetworkState> for NetworkState {
    fn from(value: chat_core::NetworkState) -> Self {
        match value {
            chat_core::NetworkState::Stopped => Self::Stopped,
            chat_core::NetworkState::Starting => Self::Starting,
            chat_core::NetworkState::Online => Self::Online,
            chat_core::NetworkState::Failed => Self::Failed,
        }
    }
}

impl From<chat_core::PeerPhase> for PeerPhase {
    fn from(value: chat_core::PeerPhase) -> Self {
        match value {
            chat_core::PeerPhase::Connecting => Self::Connecting,
            chat_core::PeerPhase::Connected => Self::Connected,
            chat_core::PeerPhase::Reconnecting => Self::Reconnecting,
            chat_core::PeerPhase::Disconnected => Self::Disconnected,
        }
    }
}

impl From<chat_core::PeerPath> for PeerPath {
    fn from(value: chat_core::PeerPath) -> Self {
        match value {
            chat_core::PeerPath::Unknown => Self::Unknown,
            chat_core::PeerPath::Relay => Self::Relay,
            chat_core::PeerPath::Direct => Self::Direct,
        }
    }
}

impl From<chat_core::PeerInfo> for PeerInfo {
    fn from(peer: chat_core::PeerInfo) -> Self {
        Self {
            peer_id: peer.peer_id,
            phase: peer.phase.into(),
            path: peer.path.into(),
            connect_ms: peer.connect_ms,
            direct_ms: peer.direct_ms,
        }
    }
}

impl From<chat_core::NetworkInfo> for NetworkInfo {
    fn from(info: chat_core::NetworkInfo) -> Self {
        Self {
            revision: info.revision,
            state: info.state.into(),
            endpoint_id: info.endpoint_id,
            ticket: info.ticket,
            peers: info.peers.into_iter().map(PeerInfo::from).collect(),
        }
    }
}

impl From<chat_core::CoreEvent> for ChatEvent {
    fn from(event: chat_core::CoreEvent) -> Self {
        match event {
            chat_core::CoreEvent::MessagesChanged { revision, conversation } => Self::MessagesChanged { revision, conversation: conversation.0.to_vec() },
            chat_core::CoreEvent::MessageStateChanged { revision, key, state, cancel_requested } => Self::MessageStateChanged { revision, key: key.into(), state: state.into(), cancel_requested },
            chat_core::CoreEvent::AccountChanged { revision, view } => Self::AccountChanged { revision, view: Box::new((*view).into()) },
            chat_core::CoreEvent::AccountAuthChanged {peer_id,installation_id,ready} => Self::AccountAuthChanged {peer_id,installation_id,ready},
            chat_core::CoreEvent::AccountCacheUsed {peer_id} => Self::AccountCacheUsed {peer_id},
            chat_core::CoreEvent::ConnectionState(s) => Self::ConnectionState {
                direct_peers: s.direct_peers,
                mailbox_ok: s.mailbox_ok,
                using_queue: s.using_queue,
                has_mailbox: s.has_mailbox,
            },
            chat_core::CoreEvent::Error { code, detail } => Self::Error { code: code.into(), detail },
            chat_core::CoreEvent::NetworkChanged(info) => Self::NetworkChanged { info: info.into() },
            chat_core::CoreEvent::PeerChanged { revision, peer } => {
                Self::PeerChanged { revision, peer: peer.into() }
            }
            chat_core::CoreEvent::ProbeTextReceived { peer_id, text } => {
                Self::ProbeTextReceived { peer_id, text }
            }
            chat_core::CoreEvent::Notify { items } => {
                Self::Notify { items: items.into_iter().map(NotifyItem::from).collect() }
            }
            chat_core::CoreEvent::ContactIntroduced { peer, conversation, alias } => Self::ContactIntroduced {
                peer: peer.0.to_vec(),
                conversation: conversation.0.to_vec(),
                alias,
            },
            chat_core::CoreEvent::HistoryChanged { views } => {
                Self::HistoryChanged { views: views.into_iter().map(Into::into).collect() }
            }
        }
    }
}

impl From<chat_core::NotifyItem> for NotifyItem {
    fn from(item: chat_core::NotifyItem) -> Self {
        Self {
            conversation: item.conversation.0.to_vec(),
            peer: item.peer.map(|p| p.0.to_vec()),
            new_messages: item.new_messages,
            unread: item.unread,
            title: item.title,
            preview: item.preview,
            silenced: item.silenced,
        }
    }
}

/// Forwards core events into a Dart stream. A closed Dart stream ends the subscription.
pub(crate) struct FrbSink(pub(crate) StreamSink<ChatEvent>);

impl chat_core::EventSink for FrbSink {
    fn send(&self, event: chat_core::CoreEvent) -> bool {
        self.0.add(event.into()).is_ok()
    }
}

// Public account DTO conversion; private storage owners never cross this boundary.
impl From<chat_core::account::AccountPhase> for crate::api::account::AccountPhase {
    fn from(v: chat_core::account::AccountPhase) -> Self {
        match v {
            chat_core::account::AccountPhase::Unconfigured => Self::Unconfigured,
            chat_core::account::AccountPhase::Candidate => Self::Candidate,
            chat_core::account::AccountPhase::PendingImport => Self::PendingImport,
            chat_core::account::AccountPhase::LocalReady => Self::LocalReady,
            chat_core::account::AccountPhase::PublishPending => Self::PublishPending,
            chat_core::account::AccountPhase::Active => Self::Active,
            chat_core::account::AccountPhase::Conflict => Self::Conflict,
            chat_core::account::AccountPhase::Locked => Self::Locked,
        }
    }
}
impl From<chat_core::account::PublishIntent> for crate::api::account::PublishIntent {
    fn from(v: chat_core::account::PublishIntent) -> Self {
        match v {
            chat_core::account::PublishIntent::LocalCreate => Self::LocalCreate,
            chat_core::account::PublishIntent::Replacement => Self::Replacement,
        }
    }
}
impl From<chat_core::account::PublicationState> for crate::api::account::PublicationState {
    fn from(v: chat_core::account::PublicationState) -> Self {
        match v {
            chat_core::account::PublicationState::LocalBlocked => Self::LocalBlocked,
            chat_core::account::PublicationState::Pending => Self::Pending,
            chat_core::account::PublicationState::Observed => Self::Observed,
            chat_core::account::PublicationState::Conflict => Self::Conflict,
        }
    }
}
impl From<chat_core::account::DeviceKind> for crate::api::account::DeviceKind {
    fn from(v: chat_core::account::DeviceKind) -> Self {
        match v {
            chat_core::account::DeviceKind::Desktop => Self::Desktop,
            chat_core::account::DeviceKind::Mobile => Self::Mobile,
        }
    }
}
impl From<chat_core::account::PairDirection> for crate::api::account::PairDirection {
    fn from(v: chat_core::account::PairDirection) -> Self {
        match v {
            chat_core::account::PairDirection::NewDisplays => Self::NewDisplays,
            chat_core::account::PairDirection::ExistingDisplays => Self::ExistingDisplays,
        }
    }
}
impl From<chat_core::account::PairPhase> for crate::api::account::PairPhase {
    fn from(v: chat_core::account::PairPhase) -> Self {
        match v {
            chat_core::account::PairPhase::WaitingQr => Self::WaitingQr,
            chat_core::account::PairPhase::Comparing => Self::Comparing,
            chat_core::account::PairPhase::Approved => Self::Approved,
            chat_core::account::PairPhase::AwaitingApproval => Self::AwaitingApproval,
            chat_core::account::PairPhase::DisclosurePossible => Self::DisclosurePossible,
            chat_core::account::PairPhase::ReceiptReady => Self::ReceiptReady,
            chat_core::account::PairPhase::ReceiptVerified => Self::ReceiptVerified,
            chat_core::account::PairPhase::PublishPending => Self::PublishPending,
            chat_core::account::PairPhase::Active => Self::Active,
            chat_core::account::PairPhase::Observed => Self::Observed,
        }
    }
}
impl From<crate::api::account::PairDirection> for chat_core::account::PairDirection {
    fn from(v: crate::api::account::PairDirection) -> Self {
        match v {
            crate::api::account::PairDirection::NewDisplays => Self::NewDisplays,
            crate::api::account::PairDirection::ExistingDisplays => Self::ExistingDisplays,
        }
    }
}
impl From<chat_core::account::AccountView> for crate::api::account::AccountView {
    fn from(v: chat_core::account::AccountView) -> Self {
        Self {
            revision: v.revision,
            phase: v.phase.into(),
            lock_error: v.lock_error.map(Into::into),
            public_peer_id: v.public_peer_id.map(|p| p.0.to_vec()),
            installation: v.installation.map(|p| p.0.to_vec()),
            devices: v.devices.into_iter().map(Into::into).collect(),
            contacts: v.contacts.into_iter().map(Into::into).collect(),
            remote_records: v.remote_records.into_iter().map(|r| crate::api::account::RemoteRecordView {
                peer: r.peer.0.to_vec(), accepted_generation: r.accepted_generation.0.to_vec(),
                accepted_hash: r.accepted_hash.to_vec(),
                conflict_hash: r.conflict_hash.map(|h| h.to_vec()), conflict: r.conflict.map(Into::into),
                conflict_returns: r.conflict_returns, cached: r.cached,
            }).collect(),
            pair: v.pair.map(Into::into),
            publish_intents: v.publish_intents.into_iter().map(Into::into).collect(),
            publication: v.publication.into(),
            disclosure_possible: v.disclosure_possible,
            pending_pair_transactions: v
                .pending_pair_transactions
                .into_iter()
                .map(|p| p.0.to_vec())
                .collect(),
            pending_import_requires_remote_revoke: v.pending_import_requires_remote_revoke,
            pair_resumes: v.pair_resumes.into_iter().map(|r| crate::api::account::PairResumeView { transaction: r.transaction.0.to_vec(), role: r.role.into() }).collect(),
        }
    }
}
impl From<chat_core::account::RecordDevice> for crate::api::account::DeviceView {
    fn from(v: chat_core::account::RecordDevice) -> Self {
        Self {
            installation_id: v.installation_id.0.to_vec(),
            transport_public_key: v.transport_public_key.to_vec(),
            kind: v.kind.into(),
        }
    }
}
impl From<chat_core::account::IdentityRecord> for crate::api::account::RecordView {
    fn from(v: chat_core::account::IdentityRecord) -> Self {
        Self {
            generation: v.generation.0.to_vec(),
            issued_at: v.issued_at,
            expires_at: v.expires_at,
            devices: v.devices.into_iter().map(Into::into).collect(),
        }
    }
}
impl From<chat_core::account::ContactView> for crate::api::account::ContactView {
    fn from(v: chat_core::account::ContactView) -> Self {
        Self {
            peer_id: v.peer_id.0.to_vec(),
            alias: v.alias,
            verified: v.verified,
            new_device: v.new_device,
            device_unverified: v.device_unverified,
            introducing: v.introducing,
        }
    }
}
impl From<chat_core::account::PairView> for crate::api::account::PairView {
    fn from(v: chat_core::account::PairView) -> Self {
        Self {
            flow: v.flow.0.to_vec(),
            direction: v.direction.into(),
            local_role: v.local_role.into(),
            remote_installation: v.remote_installation.map(|id| id.0.to_vec()),
            remote_kind: v.remote_kind.map(Into::into),
            phase: v.phase.into(),
            sas: v.sas,
            expires_at: v.expires_at,
            disclosure_possible: v.disclosure_possible,
            transaction: v.transaction.map(|t| t.0.to_vec()),
        }
    }
}
impl From<chat_core::account::RevokeIntent> for crate::api::account::RevocationView {
    fn from(v: chat_core::account::RevokeIntent) -> Self {
        Self {
            peer_id: v.peer_id.0.to_vec(),
            generation: v.generation.0.to_vec(),
            base_hash: v.base_hash.to_vec(),
            target_installation: v.target_installation.0.to_vec(),
            target_transport: v.target_transport.to_vec(),
            nonce: v.nonce.to_vec(),
            issued_at: v.issued_at,
        }
    }
}
impl From<chat_core::account::PublicationView> for crate::api::account::PublicationView {
    fn from(v: chat_core::account::PublicationView) -> Self {
        Self {
            can_republish_accepted: v.can_republish_accepted,
            can_replace_conflict: v.can_replace_conflict,
            left_out: v.left_out,
            state: v.state.into(),
            generation: v.generation.map(|g| g.0.to_vec()),
            observed_seq: v.observed_seq,
            allocated_seq: v.allocated_seq,
            accepted_hash: v.accepted_hash.map(|h| h.to_vec()),
            accepted: v.accepted.map(Into::into),
            conflict_hash: v.conflict_hash.map(|h| h.to_vec()),
            conflict: v.conflict.map(Into::into),
            tombstones: v.tombstones.into_iter().map(Into::into).collect(),
            pending_count: v.pending_count as u32,
            pending_notifications: v
                .pending_notifications
                .into_iter()
                .map(Into::into)
                .collect(),
            gone: v.gone.into_iter().map(Into::into).collect(),
            progress: v.progress.map(Into::into),
        }
    }
}
impl From<chat_core::account::GoneDevice> for crate::api::account::GoneDevice {
    fn from(v: chat_core::account::GoneDevice) -> Self {
        Self { installation_id: v.installation_id.0.to_vec(), kind: v.kind.into(), at: v.at }
    }
}
impl TryFrom<crate::api::account::GoneDevice> for chat_core::account::GoneDevice {
    type Error = CoreError;
    fn try_from(v: crate::api::account::GoneDevice) -> Result<Self, Self::Error> {
        use crate::api::account::DeviceKind as K;
        let kind = match v.kind {
            K::Desktop => chat_core::account::DeviceKind::Desktop,
            K::Mobile => chat_core::account::DeviceKind::Mobile,
        };
        Ok(Self { installation_id: chat_core::account::InstallationId(crate::api::message::id(v.installation_id)?), kind, at: v.at })
    }
}
impl From<chat_core::account::PublishProgress> for crate::api::account::PublishProgress {
    fn from(v: chat_core::account::PublishProgress) -> Self {
        use chat_core::account::PublishStep as S;
        let step = match v.step {
            S::Trying => crate::api::account::PublishStep::Trying,
            S::Checking => crate::api::account::PublishStep::Checking,
            S::NoAnswer => crate::api::account::PublishStep::NoAnswer,
        };
        Self { step, since: v.since, attempts: v.attempts, next_at: v.next_at }
    }
}

impl From<chat_core::account::PairRole> for crate::api::account::PairRole {
    fn from(v: chat_core::account::PairRole) -> Self {
        match v { chat_core::account::PairRole::Existing => Self::Existing, chat_core::account::PairRole::New => Self::New }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_pair_metadata_keeps_verified_binding_and_absence() {
        use chat_core::account as c;
        use crate::api::account as f;
        let core = c::PairView {
            flow: c::FlowId([1; 16]), local_role: c::PairRole::New,
            direction: c::PairDirection::ExistingDisplays, phase: c::PairPhase::Comparing,
            remote_installation: Some(c::InstallationId([2; 32])), remote_kind: Some(c::DeviceKind::Mobile),
            sas: Some("PUBLIC-SAS".into()), expires_at: 123, disclosure_possible: false,
            transaction: Some(c::TxId([3; 16])),
        };
        let converted = f::PairView::from(core.clone());
        assert_eq!(converted.local_role, f::PairRole::New);
        assert_eq!(converted.remote_installation, Some(vec![2; 32]));
        assert_eq!(converted.remote_kind, Some(f::DeviceKind::Mobile));
        assert_eq!(converted.transaction, Some(vec![3; 16]));
        let absent = f::PairView::from(c::PairView { remote_installation: None, remote_kind: None, sas: None, ..core });
        assert_eq!(absent.remote_installation, None);
        assert_eq!(absent.remote_kind, None);
        assert_eq!(absent.sas, None);
    }

    #[test]
    fn a_gone_device_crosses_the_bridge_and_back() {
        use crate::api::account as f;
        use chat_core::account as c;
        for (kind, shown) in [(c::DeviceKind::Desktop, f::DeviceKind::Desktop), (c::DeviceKind::Mobile, f::DeviceKind::Mobile)] {
            let gone = c::GoneDevice { installation_id: c::InstallationId([7; 32]), kind, at: 1000 };
            let view = f::PublicationView::from(c::PublicationView { gone: vec![gone], ..Default::default() });
            assert_eq!(view.gone, [f::GoneDevice { installation_id: vec![7; 32], kind: shown, at: 1000 }]);
            assert_eq!(c::GoneDevice::try_from(view.gone[0].clone()).unwrap(), gone);
        }
        let short = f::GoneDevice { installation_id: vec![7; 31], kind: f::DeviceKind::Mobile, at: 1000 };
        assert!(c::GoneDevice::try_from(short).is_err());
    }
    #[test]
    fn publish_progress_crosses_the_bridge() {
        use chat_core::account as c;
        use crate::api::account as f;
        let core = c::PublicationView {
            progress: Some(c::PublishProgress { step: c::PublishStep::NoAnswer, since: 1000, attempts: 3, next_at: 1010 }),
            ..Default::default()
        };
        assert_eq!(
            f::PublicationView::from(core.clone()).progress,
            Some(f::PublishProgress { step: f::PublishStep::NoAnswer, since: 1000, attempts: 3, next_at: 1010 })
        );
        for (step, expected) in [(c::PublishStep::Trying, f::PublishStep::Trying), (c::PublishStep::Checking, f::PublishStep::Checking)] {
            let progress = Some(c::PublishProgress { step, since: 1, attempts: 0, next_at: 2 });
            let converted = f::PublicationView::from(c::PublicationView { progress, ..core.clone() });
            assert_eq!(converted.progress.map(|p| p.step), Some(expected));
        }
        assert_eq!(f::PublicationView::from(c::PublicationView { progress: None, ..core }).progress, None);
    }
    #[test]
    fn account_status_and_cache_are_distinct_public_events() {
        assert_eq!(ChatEvent::from(chat_core::CoreEvent::AccountAuthChanged{peer_id:"account".into(),installation_id:"installation".into(),ready:false}),ChatEvent::AccountAuthChanged{peer_id:"account".into(),installation_id:"installation".into(),ready:false});
        assert_eq!(ChatEvent::from(chat_core::CoreEvent::AccountCacheUsed{peer_id:"account".into()}),ChatEvent::AccountCacheUsed{peer_id:"account".into()});
    }
    #[test]
    fn contact_introduced_and_introducing_cross_the_bridge() {
        use chat_core::account::PeerId;
        use chat_core::message::ConversationId;
        let event = chat_core::CoreEvent::ContactIntroduced {
            peer: PeerId([1; 32]),
            conversation: ConversationId([2; 32]),
            alias: "에이".into(),
        };
        assert_eq!(
            ChatEvent::from(event),
            ChatEvent::ContactIntroduced { peer: vec![1; 32], conversation: vec![2; 32], alias: "에이".into() }
        );
        let contact = chat_core::account::ContactView {
            peer_id: PeerId([3; 32]),
            alias: "비".into(),
            verified: false,
            new_device: false,
            device_unverified: true,
            introducing: true,
        };
        assert!(crate::api::account::ContactView::from(contact).introducing);
    }
    #[test]
    fn connection_state_keeps_every_field() {
        let event = chat_core::CoreEvent::ConnectionState(chat_core::ConnectionSnapshot {
            direct_peers: 2,
            mailbox_ok: true,
            using_queue: true,
            has_mailbox: false,
        });
        assert_eq!(
            ChatEvent::from(event),
            ChatEvent::ConnectionState { direct_peers: 2, mailbox_ok: true, using_queue: true, has_mailbox: false }
        );
        let event = chat_core::CoreEvent::ConnectionState(chat_core::ConnectionSnapshot {
            direct_peers: 0,
            mailbox_ok: false,
            using_queue: false,
            has_mailbox: true,
        });
        assert_eq!(
            ChatEvent::from(event),
            ChatEvent::ConnectionState { direct_peers: 0, mailbox_ok: false, using_queue: false, has_mailbox: true }
        );
    }

    #[test]
    fn network_snapshot_keeps_revision_and_peer() {
        let peer = chat_core::PeerInfo {
            peer_id: "a".repeat(64),
            phase: chat_core::PeerPhase::Connected,
            path: chat_core::PeerPath::Relay,
            connect_ms: Some(12),
            direct_ms: None,
        };
        let info = chat_core::NetworkInfo {
            revision: 7,
            state: chat_core::NetworkState::Online,
            endpoint_id: None,
            ticket: None,
            peers: vec![peer],
        };
        let ChatEvent::NetworkChanged { info } =
            ChatEvent::from(chat_core::CoreEvent::NetworkChanged(info)) else {
                panic!("wrong event")
            };
        assert_eq!(info.revision, 7);
        assert_eq!(info.state, NetworkState::Online);
        assert_eq!(info.endpoint_id, None);
        assert_eq!(info.ticket, None);
        assert_eq!(info.peers, vec![PeerInfo {
            peer_id: "a".repeat(64),
            phase: PeerPhase::Connected,
            path: PeerPath::Relay,
            connect_ms: Some(12),
            direct_ms: None,
        }]);
        let identified = NetworkInfo::from(chat_core::NetworkInfo {
            revision: 8,
            state: chat_core::NetworkState::Starting,
            endpoint_id: Some("b".repeat(64)),
            ticket: Some("ticket".into()),
            peers: vec![],
        });
        assert_eq!(identified.endpoint_id, Some("b".repeat(64)));
        assert_eq!(identified.ticket.as_deref(), Some("ticket"));
        assert!(identified.peers.is_empty());
    }

    #[test]
    fn peer_changed_keeps_revision_and_every_field() {
        let peer = chat_core::PeerInfo {
            peer_id: "c".repeat(64),
            phase: chat_core::PeerPhase::Reconnecting,
            path: chat_core::PeerPath::Direct,
            connect_ms: None,
            direct_ms: Some(25),
        };
        assert_eq!(
            ChatEvent::from(chat_core::CoreEvent::PeerChanged { revision: u64::MAX, peer }),
            ChatEvent::PeerChanged {
                revision: u64::MAX,
                peer: PeerInfo {
                    peer_id: "c".repeat(64),
                    phase: PeerPhase::Reconnecting,
                    path: PeerPath::Direct,
                    connect_ms: None,
                    direct_ms: Some(25),
                },
            }
        );
    }

    #[test]
    fn probe_text_keeps_peer_and_unicode_body() {
        assert_eq!(
            ChatEvent::from(chat_core::CoreEvent::ProbeTextReceived {
                peer_id: "d".repeat(64),
                text: "\u{c548}\u{b155} \u{1f30f}".into(),
            }),
            ChatEvent::ProbeTextReceived {
                peer_id: "d".repeat(64),
                text: "\u{c548}\u{b155} \u{1f30f}".into(),
            }
        );
    }

    #[test]
    fn debug_output_has_no_conversation_id_or_name() {
        let conversation = chat_core::ConversationId([0xEE; 32]);
        let peer = chat_core::account::PeerId([0xEE; 32]);
        let key = chat_core::MessageKey {
            conversation,
            sender: peer,
            installation: chat_core::account::InstallationId([3; 32]),
            id: chat_core::MessageId([4; 16]),
        };
        let item = chat_core::NotifyItem {
            conversation,
            peer: Some(peer),
            new_messages: 1,
            unread: 1,
            title: "hiking".into(),
            preview: Some("9 am".into()),
            silenced: false,
        };
        let cursor = chat_core::ConversationCursor { change_revision: 1, id: conversation };
        let event = |event: chat_core::CoreEvent| format!("{:?}", ChatEvent::from(event));
        for printed in [
            format!("{:?}", crate::api::chat::MessageKey::from(key)),
            format!("{:?}", NotifyItem::from(item.clone())),
            format!("{:?}", crate::api::message::ConversationCursor::from(cursor)),
            event(chat_core::CoreEvent::MessagesChanged { revision: 1, conversation }),
            event(chat_core::CoreEvent::MessageStateChanged {
                revision: 1,
                key,
                state: chat_core::DeliveryState::Read,
                cancel_requested: false,
            }),
            event(chat_core::CoreEvent::Notify { items: vec![item] }),
            event(chat_core::CoreEvent::ContactIntroduced { peer, conversation, alias: "hiking".into() }),
            event(chat_core::CoreEvent::HistoryChanged {
                views: vec![chat_core::HistoryView {
                    installation: chat_core::account::InstallationId([0xEE; 32]),
                    role: chat_core::HistoryRole::Give,
                    state: chat_core::HistoryState::Running,
                    count: 1,
                    total: 2,
                    lost: 0,
                    ended_at_ms: None,
                    unsent: 0,
                }],
            }),
        ] {
            let hidden = ["hiking", "9 am", "238"];
            assert!(!hidden.iter().any(|text| printed.contains(text)), "{printed}");
        }
    }

    #[test]
    fn notify_keeps_every_conversation_item() {
        let item = |n: u8, new_messages, unread, title: &str, preview: Option<&str>| chat_core::NotifyItem {
            conversation: chat_core::ConversationId([n; 32]),
            peer: Some(chat_core::account::PeerId([n + 1; 32])),
            new_messages,
            unread,
            title: title.into(),
            preview: preview.map(str::to_owned),
            silenced: n == 3,
        };
        assert_eq!(
            ChatEvent::from(chat_core::CoreEvent::Notify {
                items: vec![item(1, 5, 7, "Alice", Some("hi 외 6개")), item(3, 0, 0, "", None)],
            }),
            ChatEvent::Notify {
                items: vec![
                    NotifyItem {
                        conversation: vec![1; 32],
                        peer: Some(vec![2; 32]),
                        new_messages: 5,
                        unread: 7,
                        title: "Alice".into(),
                        preview: Some("hi 외 6개".into()),
                        silenced: false,
                    },
                    NotifyItem {
                        conversation: vec![3; 32],
                        peer: Some(vec![4; 32]),
                        new_messages: 0,
                        unread: 0,
                        title: String::new(),
                        preview: None,
                        silenced: true,
                    },
                ],
            }
        );
    }

    /// `history_changed.hex` holds the bytes of the event as Dart gets them. The test
    /// `history events keep every field` of `message_bridge_test.dart` reads the same file.
    /// When the event changes, the `left` side of the last failure is the new content.
    #[test]
    fn history_events_keep_every_field() {
        use crate::api::history as f;
        use crate::frb_generated::SseEncode;
        use chat_core::{HistoryRole as R, HistoryState as S};
        let states = [
            (S::Waiting, f::HistoryState::Waiting),
            (S::Running, f::HistoryState::Running),
            (S::Finishing, f::HistoryState::Finishing),
            (S::Partial, f::HistoryState::Partial),
            (S::Done, f::HistoryState::Done),
            (S::Full, f::HistoryState::Full),
            (S::Outdated, f::HistoryState::Outdated),
        ];
        let (mut core, mut expected) = (Vec::new(), Vec::new());
        for (n, (state, shown)) in (0u8..).zip(states) {
            let take = n % 2 == 1;
            let (count, total) = ((1 << 40) + u64::from(n), (1 << 41) + u64::from(n));
            let (lost, unsent) = (10 + u32::from(n), 20 + u32::from(n));
            let ended_at_ms = take.then_some((1 << 42) + u64::from(n));
            core.push(chat_core::HistoryView {
                installation: chat_core::account::InstallationId([n + 1; 32]),
                role: if take { R::Take } else { R::Give },
                state, count, total, lost, ended_at_ms, unsent,
            });
            expected.push(f::HistoryView {
                installation: vec![n + 1; 32],
                role: if take { f::HistoryRole::Take } else { f::HistoryRole::Give },
                state: shown, count, total, lost, ended_at_ms, unsent,
            });
        }
        let event = ChatEvent::from(chat_core::CoreEvent::HistoryChanged { views: core });
        assert_eq!(event, ChatEvent::HistoryChanged { views: expected });
        let mut serializer = flutter_rust_bridge::for_generated::SseSerializer::new();
        event.sse_encode(&mut serializer);
        let bytes: String = serializer.cursor.into_inner().iter().map(|b| format!("{b:02x}")).collect();
        let fixture: String = include_str!("../../test/support/history_changed.hex").split_whitespace().collect();
        assert_eq!(bytes, fixture);
    }

    /// Nothing listens here, so an event that is passed on fails. One held back would not.
    #[test]
    fn the_sink_passes_history_events_on() {
        let sink = FrbSink(StreamSink::deserialize("1".into()));
        let event = chat_core::CoreEvent::HistoryChanged { views: Vec::new() };
        assert!(!chat_core::EventSink::send(&sink, event));
    }

    #[test]
    fn history_summary_keeps_every_field() {
        use crate::api::history::HistorySummary;
        assert_eq!(
            HistorySummary::from(chat_core::HistorySummary { direct: 1, groups: 2, texts: 1 << 40 }),
            HistorySummary { direct: 1, groups: 2, texts: 1 << 40 }
        );
    }

    #[test]
    fn mailbox_state_keeps_every_field() {
        use crate::api::mailbox::MailboxStateView;
        for (enabled, first_link_shown, uptime_7d_permille) in [(true, false, 1000), (false, true, 0)] {
            assert_eq!(
                MailboxStateView::from(chat_core::account::MailboxStateView {
                    enabled,
                    first_link_shown,
                    uptime_7d_permille,
                }),
                MailboxStateView { enabled, first_link_shown, uptime_7d_permille }
            );
        }
    }

    #[test]
    fn queue_state_keeps_every_field_and_mode_both_ways() {
        use crate::api::queue::{QueueMode, QueueStateView, Verdict};
        use chat_core::account::{QueueMode as M, Verdict as V};
        let installation = chat_core::account::InstallationId([7; 32]);
        for (core, ffi) in [(M::Auto, QueueMode::Auto), (M::Always, QueueMode::Always), (M::Never, QueueMode::Never)] {
            assert_eq!(M::from(ffi), core);
            for (verdict, shown) in [(V::HasMailbox { installation }, Verdict::HasMailbox), (V::NoMailbox, Verdict::NoMailbox)] {
                for (using_queue, uptime_7d_permille) in [(true, 960), (false, 0)] {
                    assert_eq!(
                        QueueStateView::from(chat_core::account::QueueStateView {
                            mode: core, verdict, using_queue, uptime_7d_permille,
                            services: chat_core::account::ServiceSettings {
                                record_relay: false, connection_relay: true, push_send: using_queue, share_read: !using_queue,
                            },
                            queue_configured: true, record_relay_configured: false, push_configured: !using_queue,
                        }),
                        QueueStateView {
                            mode: ffi, verdict: shown, using_queue, uptime_7d_permille,
                            record_relay: false, connection_relay: true, push_send: using_queue, share_read: !using_queue,
                            queue_configured: true, record_relay_configured: false, push_configured: !using_queue,
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn every_network_enum_keeps_its_variant() {
        for (core, ffi) in [
            (chat_core::NetworkState::Stopped, NetworkState::Stopped),
            (chat_core::NetworkState::Starting, NetworkState::Starting),
            (chat_core::NetworkState::Online, NetworkState::Online),
            (chat_core::NetworkState::Failed, NetworkState::Failed),
        ] {
            assert_eq!(NetworkState::from(core), ffi);
        }
        for (core, ffi) in [
            (chat_core::PeerPhase::Connecting, PeerPhase::Connecting),
            (chat_core::PeerPhase::Connected, PeerPhase::Connected),
            (chat_core::PeerPhase::Reconnecting, PeerPhase::Reconnecting),
            (chat_core::PeerPhase::Disconnected, PeerPhase::Disconnected),
        ] {
            assert_eq!(PeerPhase::from(core), ffi);
        }
        for (core, ffi) in [
            (chat_core::PeerPath::Unknown, PeerPath::Unknown),
            (chat_core::PeerPath::Relay, PeerPath::Relay),
            (chat_core::PeerPath::Direct, PeerPath::Direct),
        ] {
            assert_eq!(PeerPath::from(core), ffi);
        }
    }

    #[test]
    fn every_error_code_keeps_its_variant() {
        use chat_core::ErrorCode as C;
        use crate::api::chat::ErrorCode as F;
        let pairs = [
            (C::InvalidConfig, F::InvalidConfig),
            (C::AlreadyStartedDifferentConfig, F::AlreadyStartedDifferentConfig),
            (C::CoreNotStarted, F::CoreNotStarted),
            (C::NetworkNotStarted, F::NetworkNotStarted),
            (C::InvalidPeerAddress, F::InvalidPeerAddress),
            (C::SelfConnection, F::SelfConnection),
            (C::PeerNotConnected, F::PeerNotConnected),
            (C::MessageTooLarge, F::MessageTooLarge),
            (C::Busy, F::Busy), (C::NetworkTimeout, F::NetworkTimeout),
            (C::TransportFailed, F::TransportFailed),
            (C::NotAvailable, F::NotAvailable),
            (C::InvalidRecovery, F::InvalidRecovery),
            (C::StorageLocked, F::StorageLocked),
            (C::StorageMissing, F::StorageMissing),
            (C::StorageCorrupt, F::StorageCorrupt),
            (C::StorageFull, F::StorageFull),
            (C::AccountExists, F::AccountExists),
            (C::WriterBusy, F::WriterBusy),
            (C::InvalidInvite, F::InvalidInvite),
            (C::InviteExpired, F::InviteExpired),
            (C::DeviceLimit, F::DeviceLimit),
            (C::PairMismatch, F::PairMismatch),
            (C::PairExpired, F::PairExpired),
            (C::PairHistoryFull, F::PairHistoryFull),
            (C::InvalidMessage, F::InvalidMessage),
            (C::MessageConflict, F::MessageConflict),
            (C::MessageNotFound, F::MessageNotFound),
            (C::ContactRequired, F::ContactRequired),
            (C::UnsupportedMessageVersion, F::UnsupportedMessageVersion),
            (C::StorageUncertain, F::StorageUncertain),
            (C::EraseIncomplete, F::EraseIncomplete),
            (C::RecordConflict, F::RecordConflict),
            (C::RecordUnavailable, F::RecordUnavailable),
            (C::AuthFailed, F::AuthFailed),
            (C::AccountRestricted, F::AccountRestricted),
        ];
        for (core, ffi) in pairs {
            assert_eq!(F::from(core), ffi);
            let converted = CoreError::from(chat_core::CoreError::new(core, "safe detail"));
            assert_eq!(converted.code, ffi);
            assert_eq!(converted.detail, "safe detail");
            assert_eq!(
                ChatEvent::from(chat_core::CoreEvent::Error {
                    code: core, detail: "safe detail".into(),
                }),
                ChatEvent::Error { code: ffi, detail: "safe detail".into() }
            );
        }
    }
}

impl From<chat_core::MessageKey> for crate::api::chat::MessageKey {
    fn from(k: chat_core::MessageKey) -> Self {
        Self { conversation: k.conversation.0.to_vec(), sender: k.sender.0.to_vec(), installation: k.installation.0.to_vec(), id: k.id.0.to_vec() }
    }
}
impl From<chat_core::DeliveryState> for crate::api::chat::DeliveryState {
    fn from(s: chat_core::DeliveryState) -> Self {
        use chat_core::DeliveryState as C;
        match s { C::Queued => Self::Queued, C::SentDirect => Self::SentDirect, C::Delivered => Self::Delivered, C::Read => Self::Read, C::Blocked => Self::Blocked, C::Failed => Self::Failed, C::Cancelled => Self::Cancelled }
    }
}

impl TryFrom<crate::api::chat::MessageKey> for chat_core::MessageKey {
    type Error = CoreError;
    fn try_from(k: crate::api::chat::MessageKey) -> Result<Self, Self::Error> {
        use crate::api::message::id;
        Ok(Self { conversation: chat_core::ConversationId(id(k.conversation)?), sender: chat_core::account::PeerId(id(k.sender)?), installation: chat_core::account::InstallationId(id(k.installation)?), id: chat_core::MessageId(id(k.id)?) })
    }
}
impl TryFrom<crate::api::message::MessageCursor> for chat_core::MessageCursor {
    type Error = CoreError;
    fn try_from(v: crate::api::message::MessageCursor) -> Result<Self, Self::Error> {
        use crate::api::message::id;
        Ok(Self { lamport: crate::api::message::integer(v.lamport)?, installation: chat_core::account::InstallationId(id(v.installation)?), id: chat_core::MessageId(id(v.id)?) })
    }
}
impl TryFrom<crate::api::message::ConversationCursor> for chat_core::ConversationCursor {
    type Error = CoreError;
    fn try_from(v: crate::api::message::ConversationCursor) -> Result<Self, Self::Error> {
        Ok(Self { change_revision: crate::api::message::integer(v.change_revision)?, id: chat_core::ConversationId(crate::api::message::id(v.id)?) })
    }
}
impl From<chat_core::MessageCursor> for crate::api::message::MessageCursor {
    fn from(v: chat_core::MessageCursor) -> Self {
        Self { lamport: v.lamport, installation: v.installation.0.to_vec(), id: v.id.0.to_vec() }
    }
}
impl From<chat_core::ConversationCursor> for crate::api::message::ConversationCursor {
    fn from(v: chat_core::ConversationCursor) -> Self {
        Self { change_revision: v.change_revision, id: v.id.0.to_vec() }
    }
}
impl From<chat_core::BlockReason> for crate::api::message::BlockReason {
    fn from(v: chat_core::BlockReason) -> Self {
        match v { chat_core::BlockReason::Account => Self::Account, chat_core::BlockReason::ContactRequired => Self::ContactRequired, chat_core::BlockReason::Storage => Self::Storage }
    }
}
impl From<chat_core::MessageKind> for crate::api::message::MessageKind {
    fn from(v: chat_core::MessageKind) -> Self {
        use chat_core::MessageKind as K;
        match v { K::Text => Self::Text, K::Invite => Self::Invite, K::Joined => Self::Joined, K::Left => Self::Left, K::Removed => Self::Removed, K::Renamed => Self::Renamed, K::Gap => Self::Gap, K::Start => Self::Start }
    }
}
impl From<chat_core::GroupPhase> for crate::api::message::GroupPhase {
    fn from(v: chat_core::GroupPhase) -> Self {
        use chat_core::GroupPhase as P;
        match v { P::Joining => Self::Joining, P::Member => Self::Member, P::Leaving => Self::Leaving, P::Left => Self::Left }
    }
}
impl From<chat_core::InviteState> for crate::api::group::InviteState {
    fn from(v: chat_core::InviteState) -> Self {
        use chat_core::InviteState as S;
        match v { S::Open => Self::Open, S::Expired => Self::Expired, S::Joined => Self::Joined, S::Declined => Self::Declined }
    }
}
impl From<chat_core::InviteCard> for crate::api::group::InviteCard {
    fn from(v: chat_core::InviteCard) -> Self {
        Self { group: v.group.0.to_vec(), inviter: v.inviter.0.to_vec(), title: v.title, names: v.names, count: v.count, expires_at_ms: v.expires_at_ms, state: v.state.into() }
    }
}
impl From<chat_core::GroupView> for crate::api::group::GroupView {
    fn from(v: chat_core::GroupView) -> Self {
        use crate::api::group::{FormerMember, GroupMember};
        let member = |m: chat_core::GroupMember| GroupMember { peer: m.peer.0.to_vec(), name: m.name, owner: m.owner, me: m.me, contact: m.contact };
        let former = |m: chat_core::FormerMember| FormerMember { peer: m.peer.0.to_vec(), name: m.name };
        Self {
            id: v.id.0.to_vec(),
            title: v.title,
            phase: v.phase.into(),
            connecting: v.connecting,
            i_am_owner: v.i_am_owner,
            members: v.members.into_iter().map(member).collect(),
            former: v.former.into_iter().map(former).collect(),
            invited: v.invited.into_iter().map(|p| p.0.to_vec()).collect(),
            full: v.full,
        }
    }
}
impl From<chat_core::GroupSummary> for crate::api::message::GroupSummary {
    fn from(v: chat_core::GroupSummary) -> Self {
        Self { title: v.title, members: v.members, phase: v.phase.into() }
    }
}
impl From<chat_core::MessageView> for crate::api::message::MessageView {
    fn from(v: chat_core::MessageView) -> Self {
        // The app words an invite without a title itself.
        let body = if v.is_untitled_invite() { String::new() } else { v.body };
        Self { key: v.key.into(), lamport: v.lamport, sent_at_ms: v.sent_at_ms, body, outgoing: v.outgoing, state: v.state.into(), cancel_requested: v.cancel_requested, block: v.block.map(Into::into), kind: v.kind.into(), read_by: v.read_by }
    }
}
impl From<chat_core::MessagePage> for crate::api::message::MessagePage {
    fn from(v: chat_core::MessagePage) -> Self {
        Self { revision: v.revision, items: v.items.into_iter().map(Into::into).collect(), next: v.next.map(Into::into) }
    }
}
impl From<chat_core::ConversationView> for crate::api::message::ConversationView {
    fn from(v: chat_core::ConversationView) -> Self {
        Self { id: v.id.0.to_vec(), peer: v.peer.map(|p| p.0.to_vec()), group: v.group.map(Into::into), last: v.last.map(Into::into), unread: v.unread, change_revision: v.change_revision }
    }
}
impl From<chat_core::ConversationPage> for crate::api::message::ConversationPage {
    fn from(v: chat_core::ConversationPage) -> Self {
        Self { revision: v.revision, items: v.items.into_iter().map(Into::into).collect(), next: v.next.map(Into::into) }
    }
}

#[cfg(test)]
mod message_event_tests {
    use super::*;
    #[test]
    fn message_events_preserve_exact_ids_revision_and_all_states() {
        let key = chat_core::MessageKey { conversation: chat_core::ConversationId([1; 32]), sender: chat_core::account::PeerId([2; 32]), installation: chat_core::account::InstallationId([3; 32]), id: chat_core::MessageId([4; 16]) };
        assert_eq!(ChatEvent::from(chat_core::CoreEvent::MessagesChanged { revision: u64::MAX, conversation: key.conversation }), ChatEvent::MessagesChanged { revision: u64::MAX, conversation: vec![1; 32] });
        use chat_core::DeliveryState as C;
        use crate::api::chat::DeliveryState as D;
        for (from, to) in [(C::Queued,D::Queued),(C::SentDirect,D::SentDirect),(C::Delivered,D::Delivered),(C::Read,D::Read),(C::Blocked,D::Blocked),(C::Failed,D::Failed),(C::Cancelled,D::Cancelled)] {
            assert_eq!(ChatEvent::from(chat_core::CoreEvent::MessageStateChanged { revision: u64::MAX, key, state: from, cancel_requested: true }), ChatEvent::MessageStateChanged { revision: u64::MAX, key: crate::api::chat::MessageKey { conversation: vec![1; 32], sender: vec![2; 32], installation: vec![3; 32], id: vec![4; 16] }, state: to, cancel_requested: true });
        }
    }
}

impl From<chat_core::account::MailboxStateView> for crate::api::mailbox::MailboxStateView {
    fn from(v: chat_core::account::MailboxStateView) -> Self {
        Self { enabled: v.enabled, first_link_shown: v.first_link_shown, uptime_7d_permille: v.uptime_7d_permille }
    }
}

impl From<chat_core::HistorySummary> for crate::api::history::HistorySummary {
    fn from(v: chat_core::HistorySummary) -> Self {
        Self { direct: v.direct, groups: v.groups, texts: v.texts }
    }
}
impl From<chat_core::HistoryView> for crate::api::history::HistoryView {
    fn from(v: chat_core::HistoryView) -> Self {
        use crate::api::history::{HistoryRole, HistoryState};
        use chat_core::{HistoryRole as R, HistoryState as S};
        Self {
            installation: v.installation.0.to_vec(),
            role: match v.role {
                R::Give => HistoryRole::Give,
                R::Take => HistoryRole::Take,
            },
            state: match v.state {
                S::Waiting => HistoryState::Waiting,
                S::Running => HistoryState::Running,
                S::Finishing => HistoryState::Finishing,
                S::Partial => HistoryState::Partial,
                S::Done => HistoryState::Done,
                S::Full => HistoryState::Full,
                S::Outdated => HistoryState::Outdated,
            },
            count: v.count,
            total: v.total,
            lost: v.lost,
            ended_at_ms: v.ended_at_ms,
            unsent: v.unsent,
        }
    }
}

impl From<chat_core::account::QueueStateView> for crate::api::queue::QueueStateView {
    fn from(v: chat_core::account::QueueStateView) -> Self {
        use crate::api::queue::{QueueMode, Verdict};
        use chat_core::account::{QueueMode as M, Verdict as V};
        Self {
            mode: match v.mode {
                M::Auto => QueueMode::Auto,
                M::Always => QueueMode::Always,
                M::Never => QueueMode::Never,
            },
            verdict: match v.verdict {
                V::HasMailbox { .. } => Verdict::HasMailbox,
                V::NoMailbox => Verdict::NoMailbox,
            },
            record_relay: v.services.record_relay,
            connection_relay: v.services.connection_relay,
            push_send: v.services.push_send,
            share_read: v.services.share_read,
            queue_configured: v.queue_configured,
            record_relay_configured: v.record_relay_configured,
            push_configured: v.push_configured,
            using_queue: v.using_queue,
            uptime_7d_permille: v.uptime_7d_permille,
        }
    }
}

impl From<crate::api::queue::QueueMode> for chat_core::account::QueueMode {
    fn from(mode: crate::api::queue::QueueMode) -> Self {
        use crate::api::queue::QueueMode;
        match mode {
            QueueMode::Auto => Self::Auto,
            QueueMode::Always => Self::Always,
            QueueMode::Never => Self::Never,
        }
    }
}

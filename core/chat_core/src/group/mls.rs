//! A group's MLS state, which follows the roster and only keeps the keys in step with it.
//!
//! Every function works on one `MlsProvider`, whose store the caller loads for the group and
//! flushes in its SQL transaction. `KvStore::snapshot` is the state a device leaves behind and
//! `KvStore::restore` is how it comes back.
use std::fmt;

use openmls::framing::errors::MessageDecryptionError;
use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls::prelude::*;
use openmls::treesync::errors::{ApplyUpdatePathError, LeafNodeValidationError};
use openmls_basic_credential::SignatureKeyPair;
use openmls_traits::storage::StorageProvider as _;
use sha2::{Digest, Sha256};

use super::{
    ASK_EARLY_S, CONTEXT_EXTENSION, ChangeId, DeviceId, GroupId, LEAF_EXTENSION, R, invalid,
};
use crate::message::{ConversationId, MessageId};
use crate::mls::MlsProvider;
use crate::mls::group::{
    CIPHERSUITE, MAX_KEY_PACKAGE_BYTES, MAX_MLS_MESSAGE_BYTES, credential_with_key, group_config,
    group_config_builder, group_id_of, parse_key_package, place_of,
};
use crate::mls::identity::MlsCredential;
use crate::mls::kv::KvStore;
use crate::mls::membership::{build_commit, load_group, protocol_message};

/// First byte of our GroupContext extension; the group id and the ids' hash follow it.
const FORMAT: u8 = 1;

/// One member device as a state names it. Nothing here proves that the key is the device's: whoever
/// allows the device runs `verify_leaf` on `credential()` with the person's account record.
#[derive(Clone, PartialEq, Eq)]
pub struct Leaf {
    pub device: DeviceId,
    pub mls_public: [u8; 32],
    pub binding: [u8; 64],
    pub join_at: u64,
}
impl Leaf {
    pub(crate) fn credential(&self) -> MlsCredential {
        MlsCredential {
            peer: self.device.peer,
            installation: self.device.installation,
            mls_public: self.mls_public,
            binding: self.binding,
        }
    }
}
impl fmt::Debug for Leaf {
    /// Never prints the ids or the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Leaf")
    }
}

/// What one state says about its members.
#[derive(Clone, PartialEq, Eq)]
pub struct Seen {
    pub group: GroupId,
    pub ids_hash: [u8; 32],
    pub epoch: u64,
    pub leaves: Vec<Leaf>,
}
impl fmt::Debug for Seen {
    /// Never prints the group id.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Seen")
            .field("epoch", &self.epoch)
            .field("leaves", &self.leaves.len())
            .finish()
    }
}

pub struct Made {
    pub commit: Vec<u8>,
    pub welcome: Option<Vec<u8>>,
    pub epoch: u64,
}

/// Why the caller's check turns a state down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Invalid,
    WrongIds,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Moved {
        epoch: u64,
        by: DeviceId,
        removed_me: bool,
    },
    /// No member can take this Commit.
    Invalid,
    /// The ids that came with the Commit are not the ones it reflects. The Commit may be fine.
    WrongIds,
    /// This device cannot take the Commit; others may.
    CannotFollow,
}

/// The hash a state carries of the changes it reflects. The ids must be in ascending order.
pub fn ids_hash(sorted: &[ChangeId]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for id in sorted {
        hash.update(id.0);
    }
    hash.finalize().into()
}

fn context(group: GroupId, ids_hash: [u8; 32]) -> R<Extensions<GroupContext>> {
    let mut ours = vec![FORMAT];
    ours.extend_from_slice(&group.0);
    ours.extend_from_slice(&ids_hash);
    Extensions::from_vec(vec![
        Extension::RequiredCapabilities(RequiredCapabilitiesExtension::new(
            &[ExtensionType::Unknown(CONTEXT_EXTENSION)],
            &[],
            &[],
        )),
        Extension::Unknown(CONTEXT_EXTENSION, UnknownExtension(ours)),
    ])
    .map_err(|_| invalid())
}

fn join_at_extension(join_at: u64) -> R<Extensions<LeafNode>> {
    Extensions::single(Extension::Unknown(
        LEAF_EXTENSION,
        UnknownExtension(join_at.to_be_bytes().to_vec()),
    ))
    .map_err(|_| invalid())
}

pub(crate) fn capabilities() -> Capabilities {
    Capabilities::new(
        None,
        None,
        Some(&[
            ExtensionType::Unknown(CONTEXT_EXTENSION),
            ExtensionType::Unknown(LEAF_EXTENSION),
            ExtensionType::LastResort,
        ]),
        None,
        None,
    )
}

fn credential_of(credential: &Credential) -> R<MlsCredential> {
    let basic = BasicCredential::try_from(credential.clone()).map_err(|_| invalid())?;
    MlsCredential::decode(basic.identity())
}

fn device_of(credential: &Credential) -> R<DeviceId> {
    let credential = credential_of(credential)?;
    Ok(DeviceId {
        installation: credential.installation,
        peer: credential.peer,
    })
}

fn leaf_of(node: &LeafNode) -> R<Leaf> {
    let credential = credential_of(node.credential())?;
    if credential.mls_public.as_slice() != node.signature_key().as_slice() {
        return Err(invalid());
    }
    let join_at = node
        .extensions()
        .unknown(LEAF_EXTENSION)
        .and_then(|join_at| join_at.0.as_slice().try_into().ok())
        .ok_or_else(invalid)?;
    Ok(Leaf {
        device: device_of(node.credential())?,
        mls_public: credential.mls_public,
        binding: credential.binding,
        join_at: u64::from_be_bytes(join_at),
    })
}

fn seen_of(mls: &MlsGroup) -> R<Seen> {
    let group = mls.group_id().as_slice().try_into();
    let group = ConversationId(group.map_err(|_| invalid())?);
    let ids_hash = mls
        .extensions()
        .unknown(CONTEXT_EXTENSION)
        .and_then(|ours| ours.0.last_chunk().copied())
        .ok_or_else(invalid)?;
    // One comparison covers the format, the group id and that there is no other extension.
    if *mls.extensions() != context(group, ids_hash)? {
        return Err(invalid());
    }
    let leaves = mls
        .members()
        .map(|member| leaf_of(mls.public_group().leaf(member.index).ok_or_else(invalid)?))
        .collect::<R<_>>()?;
    Ok(Seen {
        group,
        ids_hash,
        epoch: mls.epoch().as_u64(),
        leaves,
    })
}

pub fn seen(p: &MlsProvider, group: GroupId) -> R<Seen> {
    seen_of(&load_group(p, &group.0)?)
}

/// Whether this device still has a leaf's keys in the state. It has none after a Commit that took
/// its leaf out or replaced it.
pub fn is_in(p: &MlsProvider, group: GroupId) -> R<bool> {
    Ok(load_group(p, &group.0)?.is_active())
}

/// The epoch in which a member sealed this Commit, read without opening it. `None` for anything else.
pub fn sealed_in(group: GroupId, commit: &[u8]) -> Option<u64> {
    sealed(group, commit, ContentType::Commit).map(|sealed| sealed.0)
}
/// The same of an application message, and what it says of itself.
pub fn marked(group: GroupId, message: &[u8]) -> Option<(u64, Option<Mark>)> {
    let (epoch, aad) = sealed(group, message, ContentType::Application)?;
    Some((epoch, Mark::decode(&aad)))
}
fn sealed(group: GroupId, message: &[u8], kind: ContentType) -> Option<(u64, Vec<u8>)> {
    let message = protocol_message(message)?;
    let ProtocolMessage::PrivateMessage(private) = &message else {
        return None;
    };
    (message.content_type() == kind && *message.group_id() == group_id_of(&group.0))
        .then(|| (message.epoch().as_u64(), private.aad().to_vec()))
}

/// What an application message says of itself to a member that cannot open it: such a device has to
/// know whether it lacks a text, and whether that is one it got sealed another time. Whoever passes
/// the message on could change this, but then nobody can open it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    /// A read position. Nobody misses one.
    Read,
    /// Stands for one text, each time it is sealed, without telling whose it is.
    Text([u8; 16]),
}
impl Mark {
    pub fn text(maker: DeviceId, id: MessageId) -> Self {
        let mut hash = Sha256::new();
        hash.update(b"ChatProject/group/text/v1");
        hash.update(maker.peer.0);
        hash.update(maker.installation.0);
        hash.update(id.0);
        let mut tag = [0; 16];
        tag.copy_from_slice(&hash.finalize()[..16]);
        Self::Text(tag)
    }
    /// Empty for a read position.
    pub fn tag(&self) -> &[u8] {
        match self {
            Self::Read => &[],
            Self::Text(tag) => tag,
        }
    }
    fn encode(&self) -> Vec<u8> {
        let kind = match self {
            Self::Read => 1,
            Self::Text(_) => 2,
        };
        [&[kind], self.tag()].concat()
    }
    fn decode(bytes: &[u8]) -> Option<Self> {
        match bytes.split_first()? {
            (1, []) => Some(Self::Read),
            (2, tag) => tag.try_into().ok().map(Self::Text),
            _ => None,
        }
    }
}

/// Seals an application message in the state.
pub fn seal(
    p: &MlsProvider,
    signer: &SignatureKeyPair,
    group: GroupId,
    mark: Mark,
    plaintext: &[u8],
) -> R<Vec<u8>> {
    let mut mls = load_group(p, &group.0)?;
    mls.set_aad(mark.encode());
    let sealed = mls.create_message(p, signer, plaintext);
    let sealed = sealed.map_err(|_| invalid())?.tls_serialize_detached();
    sealed.map_err(|_| invalid())
}

/// The leaf that a KeyPackage asks for. An expired KeyPackage is an error.
pub fn asked_leaf(key_package: &[u8]) -> R<Leaf> {
    let crypto = openmls_rust_crypto::RustCrypto::default();
    leaf_of(parse_key_package(&crypto, key_package)?.leaf_node())
}

/// Makes the group's first state, epoch 0 with this device alone.
pub fn create(
    p: &MlsProvider,
    signer: &SignatureKeyPair,
    me: &MlsCredential,
    group: GroupId,
    ids: &[ChangeId],
    join_at: u64,
) -> R<()> {
    let config = group_config_builder()
        .capabilities(capabilities())
        .with_group_context_extensions(context(group, ids_hash(ids))?)
        .with_leaf_node_extensions(join_at_extension(join_at)?)
        .map_err(|_| invalid())?
        .build();
    MlsGroup::new_with_group_id(
        p,
        signer,
        &config,
        group_id_of(&group.0),
        credential_with_key(me, signer)?,
    )
    .map_err(|_| invalid())?;
    Ok(())
}

/// A KeyPackage that asks for a leaf. It is marked last-resort, so its private keys stay after a
/// Welcome and open the Welcome of another branch too; the caller deletes them later. MLS has each
/// device judge its lifetime by the device's own clock, so it begins early.
pub fn key_package(
    p: &MlsProvider,
    signer: &SignatureKeyPair,
    me: &MlsCredential,
    join_at: u64,
) -> R<Vec<u8>> {
    let usual = Lifetime::default();
    let early = |time: u64| time.saturating_sub(ASK_EARLY_S);
    let lifetime = Lifetime::init(early(usual.not_before()), early(usual.not_after()));
    let builder = KeyPackage::builder()
        .leaf_node_capabilities(capabilities())
        .key_package_lifetime(lifetime);
    key_package_from(builder, p, signer, me, join_at)
}

pub(crate) fn key_package_from(
    builder: KeyPackageBuilder,
    p: &MlsProvider,
    signer: &SignatureKeyPair,
    me: &MlsCredential,
    join_at: u64,
) -> R<Vec<u8>> {
    let bundle = builder
        .leaf_node_extensions(join_at_extension(join_at)?)
        .mark_as_last_resort()
        .build(CIPHERSUITE, p, signer, credential_with_key(me, signer)?)
        .map_err(|_| invalid())?;
    bundle
        .key_package()
        .tls_serialize_detached()
        .ok()
        .filter(|bytes| bytes.len() <= MAX_KEY_PACKAGE_BYTES)
        .ok_or_else(invalid)
}

/// Deletes the private keys of a KeyPackage of this device, also of one that expired.
pub fn forget_key_package(p: &MlsProvider, bytes: &[u8]) -> R<()> {
    for (row, key_package) in p.storage().last_resorts()? {
        let own = key_package.tls_serialize_detached();
        if own.is_ok_and(|own| own == bytes) {
            p.storage().drop_row(&row)?;
        }
    }
    Ok(())
}

/// Makes one Commit that adds, removes and sets the reflected ids together, and moves to the
/// state it leads to. The new devices are told `place`. On an error the state is as it was.
pub fn commit(
    p: &MlsProvider,
    signer: &SignatureKeyPair,
    group: GroupId,
    add: &[Vec<u8>],
    remove: &[DeviceId],
    ids_after: &[ChangeId],
    place: u64,
) -> R<Made> {
    let mut joiners = Vec::with_capacity(add.len());
    for bytes in add {
        let joiner = parse_key_package(p.crypto(), bytes)?;
        leaf_of(joiner.leaf_node())?;
        joiners.push(joiner);
    }
    let mut mls = load_group(p, &group.0)?;
    let removed = remove
        .iter()
        .map(|device| {
            mls.members()
                .find(|member| device_of(&member.credential).is_ok_and(|id| id == *device))
                .map(|member| member.index)
                .ok_or_else(invalid)
        })
        .collect::<R<Vec<_>>>()?;
    let context = context(group, ids_hash(ids_after))?;
    let before = p.storage().snapshot()?;
    match build_commit(p, signer, &mut mls, joiners, removed, Some(context), place) {
        Ok((commit, welcome, epoch)) => Ok(Made {
            commit,
            welcome,
            epoch,
        }),
        Err(error) => {
            p.storage().restore(&before)?;
            Err(error)
        }
    }
}

/// Moves the state along another device's Commit. `check` gets the state before and after it.
/// Anything but `Moved` leaves the state as it was.
pub fn apply(
    p: &MlsProvider,
    group: GroupId,
    commit: &[u8],
    check: &dyn Fn(&Seen, &Seen) -> Result<(), Refusal>,
) -> Applied {
    let Ok(before) = p.storage().snapshot() else {
        return Applied::CannotFollow;
    };
    let applied = step(p, group, commit, check);
    if !matches!(applied, Applied::Moved { .. }) {
        // Cannot fail: `snapshot` wrote these bytes, from rows within the table's limits.
        let _ = p.storage().restore(&before);
    }
    applied
}

fn step(
    p: &MlsProvider,
    group: GroupId,
    commit: &[u8],
    check: &dyn Fn(&Seen, &Seen) -> Result<(), Refusal>,
) -> Applied {
    // Members only ever send a Commit encrypted, so a public one is not from a member.
    let (Some(_), Some(message)) = (sealed_in(group, commit), protocol_message(commit)) else {
        return Applied::Invalid;
    };
    let Ok(mut mls) = load_group(p, &group.0) else {
        return Applied::CannotFollow;
    };
    let Ok(before) = seen_of(&mls) else {
        return Applied::CannotFollow;
    };
    let processed = match mls.process_message(p, message) {
        Ok(processed) => processed,
        Err(error) if wrong_for_all(&error) => return Applied::Invalid,
        Err(_) => return Applied::CannotFollow,
    };
    let by = device_of(processed.credential());
    let ProcessedMessageContent::StagedCommitMessage(staged) = processed.into_content() else {
        return Applied::CannotFollow;
    };
    let allowed = staged.queued_proposals().all(|p| allowed(p.proposal()));
    let (Ok(by), true) = (by, allowed) else {
        return Applied::Invalid;
    };
    let removed_me = staged.self_removed();
    if mls.merge_staged_commit(p, *staged).is_err() {
        return Applied::CannotFollow;
    }
    let Ok(after) = seen_of(&mls) else {
        return Applied::Invalid;
    };
    match check(&before, &after) {
        Ok(()) => Applied::Moved {
            epoch: after.epoch,
            by,
            removed_me,
        },
        Err(Refusal::Invalid) => Applied::Invalid,
        Err(Refusal::WrongIds) => Applied::WrongIds,
    }
}

fn allowed(proposal: &Proposal) -> bool {
    matches!(
        proposal,
        Proposal::Add(_) | Proposal::Remove(_) | Proposal::GroupContextExtensions(_)
    )
}

/// Whether every member that has the state before the Commit gets this same error. `false` when in
/// doubt: a wrong `true` makes this device drop a branch that the others keep.
fn wrong_for_all<E>(error: &ProcessMessageError<E>) -> bool {
    use LeafNodeValidationError::Lifetime;
    match error {
        ProcessMessageError::ValidationError(error) => match error {
            ValidationError::InvalidSignature
            | ValidationError::InvalidLeafNodeSignature
            | ValidationError::InvalidLeafNodeSourceType
            | ValidationError::MissingConfirmationTag
            | ValidationError::CommitterIncludedOwnUpdate
            | ValidationError::InvalidAddProposalCiphersuite
            | ValidationError::InvalidExtension(_)
            | ValidationError::UpdatePathError(_)
            | ValidationError::UnableToDecrypt(MessageDecryptionError::MalformedContent) => true,
            ValidationError::KeyPackageVerifyError(error) => !matches!(
                error,
                KeyPackageVerifyError::LibraryError(_) | KeyPackageVerifyError::LifetimeError(_)
            ),
            _ => false,
        },
        ProcessMessageError::InvalidCommit(error) => match error {
            StageCommitError::PathLeafNodeVerificationFailure
            | StageCommitError::RequiredPathNotFound
            | StageCommitError::ConfirmationTagMissing
            | StageCommitError::AttemptedSelfRemoval
            | StageCommitError::MissingProposal
            | StageCommitError::PskError(_)
            | StageCommitError::DuplicatePskId(_)
            | StageCommitError::VerifiedUpdatePathError(_)
            | StageCommitError::UpdatePathError(
                ApplyUpdatePathError::PathLengthMismatch
                | ApplyUpdatePathError::ParentHashMismatch
                | ApplyUpdatePathError::MissingParentHash,
            ) => true,
            StageCommitError::ProposalValidationError(error) => !matches!(
                error,
                ProposalValidationError::LibraryError(_)
                    | ProposalValidationError::LeafNodeValidation(Lifetime(_))
            ),
            StageCommitError::GroupContextExtensionsProposalValidationError(error) => !matches!(
                error,
                GroupContextExtensionsProposalValidationError::LibraryError(_)
            ),
            StageCommitError::LeafNodeValidation(error) => !matches!(error, Lifetime(_)),
            _ => false,
        },
        _ => false,
    }
}

/// Takes the state a Welcome gives, in place of any state this device has. `check` gets it and
/// the device that made it. Returns it with the `place` of that device's `commit`, 0 if it told none. On
/// an error the state is as it was.
pub fn join(
    p: &MlsProvider,
    welcome: &[u8],
    check: &dyn Fn(&Seen, DeviceId) -> R<()>,
) -> R<(Seen, u64)> {
    let before = p.storage().snapshot()?;
    let joined = enter(p, welcome, check);
    if joined.is_err() {
        p.storage().restore(&before)?;
    }
    joined
}

fn enter(
    p: &MlsProvider,
    welcome: &[u8],
    check: &dyn Fn(&Seen, DeviceId) -> R<()>,
) -> R<(Seen, u64)> {
    if welcome.len() > MAX_MLS_MESSAGE_BYTES {
        return Err(invalid());
    }
    let MlsMessageBodyIn::Welcome(welcome) = MlsMessageIn::tls_deserialize_exact(welcome)
        .map_err(|_| invalid())?
        .extract()
    else {
        return Err(invalid());
    };
    // OpenMLS deletes a KeyPackage that is not last-resort before it decrypts the Welcome, and
    // `restore` leaves KeyPackages alone. Anyone who has seen a direct one could use it up.
    for secrets in welcome.secrets() {
        let ours: Option<KeyPackageBundle> = p
            .storage()
            .key_package(&secrets.new_member())
            .map_err(|_| invalid())?;
        if ours.is_some_and(|ours| !ours.key_package().last_resort()) {
            return Err(invalid());
        }
    }
    // OpenMLS writes over a state it already has row by row and would leave some of the old keys.
    p.storage().restore(&KvStore::from_rows([])?.snapshot()?)?;
    let welcome = StagedWelcome::build_from_welcome(p, group_config().join_config(), welcome)
        .map_err(|_| invalid())?;
    let place = place_of(welcome.processed_welcome());
    let staged = welcome.skip_lifetime_validation().build();
    let staged = staged.map_err(|_| invalid())?;
    let maker = staged.welcome_sender().map_err(|_| invalid())?;
    let maker = device_of(maker.credential())?;
    let seen = seen_of(&staged.into_group(p).map_err(|_| invalid())?)?;
    check(&seen, maker)?;
    Ok((seen, place))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{
        DeviceKind, Generation, IdentityRecord, InstallationId, PeerId, RecordDevice, Secret32,
        derive_device,
    };
    use crate::group::wire::MAX_ENTRY;
    use crate::group::{MAX_DEVICES, MAX_JOIN_PACKAGE};
    use crate::message::types::MessageId;
    use crate::mls::group::{
        CLASS_OUT_OF_ORDER, OpenFailure, Opened, create_group, new_key_package, open, seal,
    };
    use crate::mls::identity::{mls_signer, verify_leaf};
    use crate::mls::payload::{ChatMessage, Content};
    use crate::mls::{MAX_PAST_EPOCHS, OUT_OF_ORDER};
    use openmls::schedule::PreSharedKeyId;
    use rusqlite::{Connection, params};
    use std::time::{Duration, Instant};

    const GROUP: GroupId = ConversationId([5; 32]);
    const PLACE: u64 = 41;

    /// One device with its own database. Every call loads its state from there and writes it back,
    /// as one unit of work of the app does.
    struct Dev {
        conn: Connection,
        signer: SignatureKeyPair,
        me: MlsCredential,
        record: IdentityRecord,
    }
    impl Dev {
        fn new(account: u8, seed: u8) -> Self {
            let keys = derive_device(Secret32::from([seed; 32])).unwrap();
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(include_str!("../storage/schema.sql"))
                .unwrap();
            Self {
                conn,
                signer: mls_signer(&keys),
                me: MlsCredential::issue(PeerId([account; 32]), &keys),
                record: IdentityRecord {
                    generation: Generation([1; 16]),
                    issued_at: 10,
                    expires_at: 20,
                    devices: vec![RecordDevice {
                        installation_id: keys.installation_id(),
                        transport_public_key: keys.transport_public_key(),
                        kind: DeviceKind::Mobile,
                    }],
                },
            }
        }
        fn id(&self) -> DeviceId {
            DeviceId {
                installation: self.me.installation,
                peer: self.me.peer,
            }
        }
        fn load(&self) -> MlsProvider {
            MlsProvider::new(KvStore::load(&self.conn, GROUP.0).unwrap())
        }
        fn with<T>(&self, work: impl FnOnce(&MlsProvider) -> T) -> T {
            let p = self.load();
            let done = work(&p);
            let tx = self.conn.unchecked_transaction().unwrap();
            p.storage().flush(&tx, GROUP.0).unwrap();
            tx.commit().unwrap();
            done
        }
        fn leave(&self) -> Vec<u8> {
            self.load().storage().snapshot().unwrap()
        }
        fn come_back(&self, state: &[u8]) {
            self.with(|p| p.storage().restore(state).unwrap());
        }
        fn create(&self, ids: &[ChangeId], join_at: u64) {
            self.with(|p| create(p, &self.signer, &self.me, GROUP, ids, join_at).unwrap());
        }
        fn key_package(&self, join_at: u64) -> Vec<u8> {
            self.with(|p| key_package(p, &self.signer, &self.me, join_at).unwrap())
        }
        fn commit(&self, add: &[Vec<u8>], remove: &[DeviceId], ids: &[ChangeId]) -> R<Made> {
            self.with(|p| commit(p, &self.signer, GROUP, add, remove, ids, PLACE))
        }
        /// A Commit on this device's state by a member that runs other code. The state stays.
        fn rogue(
            &self,
            signer: &SignatureKeyPair,
            change: impl for<'a> FnOnce(CommitBuilder<'a, Initial>) -> CommitBuilder<'a, Initial>,
        ) -> Made {
            let p = self.load();
            let mut mls = load_group(&p, &GROUP.0).unwrap();
            let epoch = mls.epoch().as_u64() + 1;
            let bundle = change(mls.commit_builder().force_self_update(true))
                .load_psks(p.storage())
                .unwrap()
                .build(p.rand(), p.crypto(), signer, |_| true)
                .unwrap()
                .stage_commit(&p)
                .unwrap();
            Made {
                commit: bundle.commit().tls_serialize_detached().unwrap(),
                welcome: bundle
                    .to_welcome_msg()
                    .map(|welcome| welcome.tls_serialize_detached().unwrap()),
                epoch,
            }
        }
        fn apply(&self, made: &Made) -> Applied {
            self.with(|p| apply(p, GROUP, &made.commit, &|_, _| Ok(())))
        }
        /// The Commit is refused with `answer` and every row stays as it was, down to the byte.
        #[track_caller]
        fn refuses(&self, commit: &[u8], answer: Applied) {
            let before = self.rows();
            assert_eq!(
                self.with(|p| apply(p, GROUP, commit, &|_, _| Ok(()))),
                answer
            );
            assert!(self.rows() == before, "a refused commit changed a row");
        }
        fn join(&self, made: &Made) -> R<Seen> {
            self.enter(made).map(|(seen, _)| seen)
        }
        fn enter(&self, made: &Made) -> R<(Seen, u64)> {
            self.with(|p| join(p, made.welcome.as_ref().unwrap(), &|_, _| Ok(())))
        }
        fn seen(&self) -> Seen {
            seen(&self.load(), GROUP).unwrap()
        }
        fn seal(&self, n: u8) -> Vec<u8> {
            self.with(|p| seal(p, &self.signer, &GROUP.0, &text(n)).unwrap())
        }
        fn open(&self, sealed: &[u8]) -> Result<ChatMessage, OpenFailure> {
            match self.with(|p| open(p, &GROUP.0, sealed))? {
                Opened::Application { message, .. } => Ok(message),
                other => panic!("not a text: {other:?}"),
            }
        }
        /// Every stored row, the KeyPackages too, which `leave` does not hold.
        fn rows(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
            let mut rows = self
                .conn
                .prepare("SELECT key,value FROM mls_kv ORDER BY key")
                .unwrap();
            let rows = rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
            rows.unwrap().collect::<Result<_, _>>().unwrap()
        }
        fn keys(&self) -> Vec<Vec<u8>> {
            let mut rows = self
                .conn
                .prepare("SELECT key FROM mls_kv WHERE scope=?1 ORDER BY key")
                .unwrap();
            let keys = rows.query_map([GROUP.0], |row| row.get(0)).unwrap();
            keys.collect::<Result<_, _>>().unwrap()
        }
        /// The one stored row OpenMLS keeps under `label`.
        fn row(&self, label: &str) -> Vec<u8> {
            self.conn
                .query_row(
                    "SELECT value FROM mls_kv WHERE substr(key,1,length(?1))=?1",
                    params![row_key(label)],
                    |row| row.get(0),
                )
                .unwrap()
        }
        fn set_row(&self, label: &str, value: &[u8]) {
            let changed = self
                .conn
                .execute(
                    "UPDATE mls_kv SET value=?2 WHERE substr(key,1,length(?1))=?1 AND value<>?2",
                    params![row_key(label), value],
                )
                .unwrap();
            assert_eq!(changed, 1);
        }
    }
    fn row_key(label: &str) -> Vec<u8> {
        [&[label.len() as u8], label.as_bytes()].concat()
    }

    fn text(n: u8) -> ChatMessage {
        ChatMessage {
            msg_id: MessageId([n; 16]),
            lamport: u64::from(n),
            prev_hash: [n; 32],
            sent_at_ms: 1_700_000_000_000,
            content: Content::Text {
                body: format!("text {n}"),
            },
        }
    }
    fn ids(upto: u8) -> Vec<ChangeId> {
        (0..upto).map(|n| ChangeId([n; 32])).collect()
    }
    fn moved(epoch: u64, by: &Dev) -> Applied {
        Applied::Moved {
            epoch,
            by: by.id(),
            removed_me: false,
        }
    }
    /// A group of these devices, made by the first, all at epoch 1.
    fn group_of(devs: &[&Dev]) {
        devs[0].create(&ids(1), 1);
        let joiners: Vec<_> = devs[1..].iter().map(|dev| dev.key_package(1)).collect();
        let made = devs[0].commit(&joiners, &[], &ids(2)).unwrap();
        for dev in &devs[1..] {
            dev.join(&made).unwrap();
        }
    }
    /// Every device sends a text that every other device opens.
    #[track_caller]
    fn all_talk(devs: &[&Dev], n: u8) {
        for from in devs {
            let sealed = from.seal(n);
            for to in devs.iter().filter(|to| to.id() != from.id()) {
                assert_eq!(to.open(&sealed), Ok(text(n)));
            }
        }
    }
    fn device_ids(seen: &Seen) -> Vec<DeviceId> {
        seen.leaves.iter().map(|leaf| leaf.device).collect()
    }
    fn join_at(dev: &Dev, of: &Dev) -> u64 {
        let seen = dev.seen();
        let leaf = seen.leaves.iter().find(|leaf| leaf.device == of.id());
        leaf.unwrap().join_at
    }

    /// Every version has to give a text the same mark.
    #[test]
    fn the_mark_of_a_text_is_fixed() {
        let maker = DeviceId {
            peer: PeerId([1; 32]),
            installation: InstallationId([2; 32]),
        };
        let mark = Mark::text(maker, MessageId([3; 16]));
        let fixed = [
            42, 43, 218, 25, 48, 10, 44, 62, 72, 84, 189, 13, 237, 49, 120, 104,
        ];
        assert_eq!(mark.tag(), fixed);
    }

    #[test]
    fn leaving_a_branch_and_coming_back_opens_later_texts() {
        let (a, b, c) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(3, 13));
        let all = [&a, &b, &c];
        group_of(&all);
        all_talk(&all, 1);
        let before_the_fork = c.seal(8);

        // A and B commit on the same state. A and C are on A's branch, B on its own.
        let fork: Vec<_> = all.iter().map(|dev| dev.leave()).collect();
        let by_a = a.commit(&[], &[], &ids(3)).unwrap();
        let by_b = b.commit(&[], &[], &ids(4)).unwrap();
        let unused = a.leave();
        assert_eq!(c.apply(&by_a), moved(2, &a));
        let early = [a.seal(2), a.seal(3)];
        assert_eq!(c.open(&early[0]), Ok(text(2)));
        assert_eq!(c.open(&early[1]), Ok(text(3)));

        // A and C go over to B's branch.
        let (a_left, c_left) = (a.leave(), c.leave());
        a.come_back(&fork[0]);
        c.come_back(&fork[2]);
        assert_eq!(a.apply(&by_b), moved(2, &b));
        assert_eq!(c.apply(&by_b), moved(2, &b));
        all_talk(&all, 4);

        // A's branch wins after all. A and C had it, B applies A's Commit for the first time.
        a.come_back(&a_left);
        c.come_back(&c_left);
        b.come_back(&fork[1]);
        assert_eq!(b.apply(&by_a), moved(2, &a));
        all_talk(&all, 5);
        assert_eq!(b.open(&early[0]), Ok(text(2)));
        assert_eq!(b.open(&early[1]), Ok(text(3)));
        assert_eq!(a.open(&before_the_fork), Ok(text(8)));
        assert_eq!(b.open(&before_the_fork), Ok(text(8)));

        // The branch goes on, by the device that came back to its own Commit and by another.
        let next = a.commit(&[], &[], &ids(5)).unwrap();
        assert_eq!(b.apply(&next), moved(3, &a));
        assert_eq!(c.apply(&next), moved(3, &a));
        let next = c.commit(&[], &[], &ids(6)).unwrap();
        assert_eq!(a.apply(&next), moved(4, &c));
        assert_eq!(b.apply(&next), moved(4, &c));
        all_talk(&all, 6);

        // Why the state is kept as it was left: made again from A's Commit it would use the keys
        // of A's first two texts once more, and nobody who has them opens those.
        a.come_back(&unused);
        c.come_back(&c_left);
        assert_eq!(c.open(&a.seal(7)).unwrap_err().class, CLASS_OUT_OF_ORDER);
        a.come_back(&a_left);
        assert_eq!(c.open(&a.seal(7)), Ok(text(7)));
    }

    #[test]
    fn a_commit_moves_ids_and_members_together() {
        let (a, b, c, d) = (
            Dev::new(1, 11),
            Dev::new(2, 12),
            Dev::new(3, 13),
            Dev::new(4, 14),
        );
        group_of(&[&a, &b, &c]);
        let old = a.seen();
        assert_eq!(device_ids(&old), [a.id(), b.id(), c.id()]);
        assert_eq!((old.epoch, old.ids_hash), (1, ids_hash(&ids(2))));

        let made = a.commit(&[d.key_package(9)], &[b.id()], &ids(4)).unwrap();
        let new = a.seen();
        assert_eq!(made.epoch, 2);
        assert_eq!((new.epoch, new.ids_hash), (2, ids_hash(&ids(4))));
        assert_eq!(new.group, GROUP);
        let mut now = device_ids(&new);
        now.sort();
        let mut expected = [a.id(), c.id(), d.id()];
        expected.sort();
        assert_eq!(now, expected);
        assert_eq!(join_at(&a, &d), 9);

        let applied = c.with(|p| {
            apply(p, GROUP, &made.commit, &|before, after| {
                assert_eq!((before, after), (&old, &new));
                Ok(())
            })
        });
        assert_eq!(applied, moved(2, &a));
        let joined = d.with(|p| {
            join(p, made.welcome.as_ref().unwrap(), &|state, maker| {
                assert_eq!((state, maker), (&new, a.id()));
                Ok(())
            })
        });
        assert_eq!(joined.unwrap(), (new.clone(), PLACE));
        assert_eq!((c.seen(), d.seen()), (new.clone(), new));
        all_talk(&[&a, &c, &d], 1);

        let applied = b.apply(&made);
        let removed = Applied::Moved {
            epoch: 2,
            by: a.id(),
            removed_me: true,
        };
        assert_eq!(applied, removed);
        assert!(b.open(&a.seal(2)).is_err());
    }

    /// An app before the place, on either side. It built and took a Welcome as `old` does here.
    #[test]
    fn a_welcome_tells_the_place_and_an_older_app_does_not_mind() {
        let (a, b, c, old) = (
            Dev::new(1, 11),
            Dev::new(2, 12),
            Dev::new(3, 13),
            Dev::new(4, 14),
        );
        a.create(&ids(1), 1);
        let made = a.commit(&[b.key_package(1), old.key_package(1)], &[], &ids(2));
        let made = made.unwrap();
        assert_eq!(b.enter(&made).unwrap().1, PLACE);
        old.with(|p| {
            let welcome = MlsMessageIn::tls_deserialize_exact(made.welcome.unwrap()).unwrap();
            let MlsMessageBodyIn::Welcome(welcome) = welcome.extract() else {
                panic!("not a welcome")
            };
            StagedWelcome::build_from_welcome(p, group_config().join_config(), welcome)
                .and_then(|welcome| welcome.skip_lifetime_validation().build())
                .unwrap()
                .into_group(p)
                .unwrap();
        });
        assert_eq!(old.seen(), a.seen());
        assert_eq!(old.open(&a.seal(1)).unwrap(), text(1));
        assert_eq!(a.open(&old.seal(2)).unwrap(), text(2));

        let asks = parse_key_package(a.load().crypto(), &c.key_package(1)).unwrap();
        let made = old.rogue(&old.signer, |commit| commit.propose_adds([asks]));
        assert_eq!(c.enter(&made).unwrap().1, 0);
    }

    #[test]
    fn a_leaf_can_be_checked_against_the_account_record() {
        let (a, b) = (Dev::new(1, 11), Dev::new(2, 12));
        group_of(&[&a, &b]);
        let seen = a.seen();
        for (leaf, dev) in seen.leaves.iter().zip([&a, &b]) {
            let checked = verify_leaf(
                &leaf.credential().encode(),
                &leaf.mls_public,
                leaf.device.peer,
                &dev.record,
            );
            assert_eq!(checked.unwrap(), dev.id().installation);
        }
    }

    #[test]
    fn join_at_survives_a_key_update() {
        let (a, b) = (Dev::new(1, 11), Dev::new(2, 12));
        a.create(&ids(1), 7);
        let made = a.commit(&[b.key_package(8)], &[], &ids(1)).unwrap();
        b.join(&made).unwrap();
        assert_eq!(b.apply(&a.commit(&[], &[], &ids(1)).unwrap()), moved(2, &a));
        assert_eq!(a.apply(&b.commit(&[], &[], &ids(1)).unwrap()), moved(3, &b));
        for dev in [&a, &b] {
            assert_eq!((join_at(dev, &a), join_at(dev, &b)), (7, 8));
        }
    }

    #[test]
    fn a_device_that_asks_again_gets_a_new_leaf_in_one_commit() {
        let (a, b, c) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(3, 13));
        group_of(&[&a, &b, &c]);
        let made = a.commit(&[c.key_package(2)], &[c.id()], &ids(2)).unwrap();
        assert_eq!(b.apply(&made), moved(2, &a));
        assert_eq!(c.join(&made).unwrap(), b.seen());
        assert_eq!(device_ids(&b.seen()), [a.id(), b.id(), c.id()]);
        assert_eq!(join_at(&b, &c), 2);
        all_talk(&[&a, &b, &c], 1);
    }

    #[test]
    fn one_key_package_opens_two_welcomes() {
        let (a, b, d) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(4, 14));
        group_of(&[&a, &b]);
        let nothing = d.leave();
        let asks = d.key_package(1);
        let by_a = a.commit(std::slice::from_ref(&asks), &[], &ids(3)).unwrap();
        b.commit(&[], &[], &ids(4)).unwrap();
        let by_b = b.commit(&[asks], &[], &ids(5)).unwrap();

        d.join(&by_a).unwrap();
        all_talk(&[&a, &d], 1);
        let left = d.leave();
        d.join(&by_b).unwrap();
        let second = d.keys();
        all_talk(&[&b, &d], 2);
        d.come_back(&left);
        all_talk(&[&a, &d], 3);

        // Nothing of the first state is left in the second.
        d.come_back(&nothing);
        d.join(&by_b).unwrap();
        assert!(d.keys() == second);
    }

    #[test]
    fn a_device_without_our_extension_or_with_another_key_is_refused() {
        let (a, b, d) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(4, 14));
        group_of(&[&a, &b]);
        let before = a.leave();
        let direct = d.with(|p| new_key_package(p, &d.signer, &d.me).unwrap());
        assert!(a.commit(&[direct], &[], &ids(3)).is_err());

        let build = |signer, name, extensions| {
            KeyPackage::builder()
                .leaf_node_capabilities(capabilities())
                .leaf_node_extensions(extensions)
                .mark_as_last_resort()
                .build(CIPHERSUITE, &d.load(), signer, name)
                .unwrap()
                .into_key_package()
        };
        let name = credential_with_key(&d.me, &d.signer).unwrap();
        let undated = build(&d.signer, name.clone(), Extensions::empty());
        let another = Dev::new(4, 15).signer;
        let not_its_key = CredentialWithKey {
            signature_key: another.public().into(),
            ..name
        };
        let not_its_key = build(&another, not_its_key, join_at_extension(1).unwrap());
        for refused in [undated, not_its_key] {
            let bytes = refused.tls_serialize_detached().unwrap();
            assert!(a.commit(&[bytes], &[], &ids(3)).is_err());
            assert!(a.leave() == before);
            let made = a.rogue(&a.signer, |commit| commit.propose_adds([refused]));
            b.refuses(&made.commit, Applied::Invalid);
        }
        assert!(a.commit(&[d.key_package(1)], &[], &ids(3)).is_ok());
    }

    #[test]
    fn only_by_value_add_remove_and_our_context_pass() {
        let (a, b, c) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(3, 13));
        group_of(&[&a, &b, &c]);

        let psk = PreSharedKeyId::external(vec![1; 16], vec![2; 32]);
        a.with(|p| psk.store(p, &[3; 32]).unwrap());
        let with_psk = a.rogue(&a.signer, |commit| {
            commit.add_proposal(Proposal::PreSharedKey(Box::new(PreSharedKeyProposal::new(
                psk.clone(),
            ))))
        });
        c.refuses(&with_psk.commit, Applied::Invalid);
        c.with(|p| psk.store(p, &[3; 32]).unwrap());
        c.refuses(&with_psk.commit, Applied::Invalid);

        let mut re_init = group_id_of(&[6; 32]).tls_serialize_detached().unwrap();
        re_init.extend(ProtocolVersion::Mls10.tls_serialize_detached().unwrap());
        re_init.extend(CIPHERSUITE.tls_serialize_detached().unwrap());
        re_init.push(0);
        let re_init = ReInitProposal::tls_deserialize_exact(&re_init).unwrap();
        // OpenMLS leaves a ReInit out of the Commits it builds, so only the rule can be asked.
        assert!(!allowed(&Proposal::ReInit(Box::new(re_init))));

        // B proposes to remove C and A commits to the proposal by its hash.
        let p = b.load();
        let mut mls = load_group(&p, &GROUP.0).unwrap();
        let (proposal, _) = mls
            .propose_remove_member(&p, &b.signer, LeafNodeIndex::new(2))
            .unwrap();
        let proposal = proposal.tls_serialize_detached().unwrap();
        b.refuses(&proposal, Applied::Invalid);
        let p = a.load();
        let mut mls = load_group(&p, &GROUP.0).unwrap();
        let message = protocol_message(&proposal).unwrap();
        let ProcessedMessageContent::ProposalMessage(proposal) =
            mls.process_message(&p, message).unwrap().into_content()
        else {
            panic!("not a proposal");
        };
        mls.store_pending_proposal(p.storage(), *proposal).unwrap();
        let (by_hash, _, _) = mls.commit_to_pending_proposals(&p, &a.signer).unwrap();
        c.refuses(&by_hash.tls_serialize_detached().unwrap(), Applied::Invalid);

        // D lets itself in with an external Commit.
        let d = Dev::new(4, 14);
        let p = a.load();
        let info = load_group(&p, &GROUP.0)
            .unwrap()
            .export_group_info(p.crypto(), &a.signer, true)
            .unwrap()
            .tls_serialize_detached()
            .unwrap();
        let MlsMessageBodyIn::GroupInfo(info) = MlsMessageIn::tls_deserialize_exact(&info)
            .unwrap()
            .extract()
        else {
            panic!("not a group info");
        };
        let p = d.load();
        let leaf = LeafNodeParameters::builder()
            .with_capabilities(capabilities())
            .with_extensions(join_at_extension(1).unwrap())
            .build();
        let (_, external) = MlsGroup::external_commit_builder()
            .build_group(&p, info, credential_with_key(&d.me, &d.signer).unwrap())
            .unwrap()
            .leaf_node_parameters(leaf)
            .load_psks(p.storage())
            .unwrap()
            .build(p.rand(), p.crypto(), &d.signer, |_| true)
            .unwrap()
            .finalize(&p)
            .unwrap();
        c.refuses(
            &external.commit().tls_serialize_detached().unwrap(),
            Applied::Invalid,
        );

        assert_eq!(c.apply(&a.rogue(&a.signer, |commit| commit)), moved(2, &a));
    }

    #[test]
    fn another_format_or_group_id_is_invalid() {
        let (a, b, d) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(4, 14));
        group_of(&[&a, &b]);
        let right = context(GROUP, ids_hash(&ids(3))).unwrap();
        let ours = right.unknown(CONTEXT_EXTENSION).unwrap().0.clone();
        let with = |change: &dyn Fn(&mut Vec<u8>)| {
            let (mut context, mut ours) = (right.clone(), ours.clone());
            change(&mut ours);
            context
                .add_or_replace(Extension::Unknown(
                    CONTEXT_EXTENSION,
                    UnknownExtension(ours),
                ))
                .unwrap();
            context
        };
        let mut without = right.clone();
        without.remove(ExtensionType::Unknown(CONTEXT_EXTENSION));
        let mut one_more = right.clone();
        one_more.add(Extension::ExternalSenders(vec![])).unwrap();
        let made = |context: Extensions<GroupContext>| {
            a.rogue(&a.signer, |commit| {
                commit
                    .propose_adds(
                        [parse_key_package(d.load().crypto(), &d.key_package(1)).unwrap()],
                    )
                    .propose_group_context_extensions(context)
                    .unwrap()
            })
        };
        for wrong in [
            with(&|ours| ours[0] = 2),
            with(&|ours| ours[1] ^= 1),
            with(&|ours| ours.push(0)),
            with(&|ours| ours.clear()),
            without,
            one_more,
        ] {
            let made = made(wrong);
            b.refuses(&made.commit, Applied::Invalid);
            assert!(d.join(&made).is_err());
        }
        let made = made(right);
        assert_eq!(b.apply(&made), moved(2, &a));
        assert_eq!(d.join(&made).unwrap(), b.seen());

        // A Commit of another group.
        let elsewhere = a.load();
        let other = ConversationId([6; 32]);
        create(&elsewhere, &a.signer, &a.me, other, &ids(1), 1).unwrap();
        let made = commit(&elsewhere, &a.signer, other, &[], &[], &ids(1), PLACE).unwrap();
        b.refuses(&made.commit, Applied::Invalid);
    }

    #[test]
    fn wrong_ids_are_not_the_commits_fault() {
        let (a, b) = (Dev::new(1, 11), Dev::new(2, 12));
        group_of(&[&a, &b]);
        let made = a.commit(&[], &[], &ids(3)).unwrap();
        let before = b.leave();
        let listed = |ids: Vec<ChangeId>| {
            b.with(|p| {
                apply(p, GROUP, &made.commit, &|_, after| {
                    if after.ids_hash == ids_hash(&ids) {
                        Ok(())
                    } else {
                        Err(Refusal::WrongIds)
                    }
                })
            })
        };
        assert_eq!(listed(ids(4)), Applied::WrongIds);
        assert!(b.leave() == before);
        assert_eq!(listed(ids(3)), moved(2, &a));
    }

    #[test]
    fn same_installation_id_under_two_people_is_two_devices() {
        let (a, b, mut m) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(3, 13));
        m.me.installation = b.me.installation;
        group_of(&[&a, &b, &m]);
        assert_eq!(device_ids(&a.seen()), [a.id(), b.id(), m.id()]);
        let made = a.commit(&[], &[m.id()], &ids(3)).unwrap();
        assert_eq!(b.apply(&made), moved(2, &a));
        assert_eq!(device_ids(&a.seen()), [a.id(), b.id()]);
        all_talk(&[&a, &b], 1);
    }

    #[test]
    fn every_failure_leaves_the_state_untouched() {
        let (a, b, d) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(4, 14));
        group_of(&[&a, &b]);
        let asks = d.key_package(1);
        let made = a.commit(std::slice::from_ref(&asks), &[], &ids(3)).unwrap();
        let before = b.rows();

        for (refusal, answer) in [
            (Refusal::Invalid, Applied::Invalid),
            (Refusal::WrongIds, Applied::WrongIds),
        ] {
            let applied = b.with(|p| apply(p, GROUP, &made.commit, &|_, _| Err(refusal)));
            assert_eq!(applied, answer);
            assert!(b.rows() == before);
        }
        b.refuses(b"not mls", Applied::Invalid);
        b.refuses(
            &a.rogue(&a.signer, |commit| commit).commit,
            Applied::CannotFollow,
        );

        let (member, twice) = (a.key_package(2), d.key_package(2));
        // OpenMLS has staged this one by the time its size shows.
        let too_many = (100..=255).map(|seed| Dev::new(9, seed).key_package(1));
        for (add, remove) in [
            (vec![b"not mls".to_vec()], vec![]),
            (vec![asks.clone(), member], vec![]),
            (vec![asks.clone(), twice], vec![]),
            (too_many.collect(), vec![]),
            (vec![asks.clone()], vec![d.id()]),
            (vec![asks], vec![b.id()]),
        ] {
            assert!(b.commit(&add, &remove, &ids(3)).is_err());
            assert!(b.rows() == before);
        }

        let welcome = made.welcome.as_ref().unwrap();
        assert!(b.join(&made).is_err());
        let refused = b.with(|p| join(p, b"not mls", &|_, _| Ok(())));
        assert!(refused.is_err());
        assert!(b.rows() == before);
        assert_eq!(b.apply(&made), moved(2, &a));

        let nothing = d.rows();
        assert!(
            d.with(|p| join(p, welcome, &|_, _| Err(invalid())))
                .is_err()
        );
        assert!(d.rows() == nothing);
        d.join(&made).unwrap();
        all_talk(&[&a, &b, &d], 1);
        let before = d.rows();
        assert!(
            d.with(|p| join(p, welcome, &|_, _| Err(invalid())))
                .is_err()
        );
        assert!(d.rows() == before);
    }

    /// The others judge a request by their own clocks.
    #[test]
    fn a_request_is_good_where_the_clock_is_a_day_off() {
        let (a, now) = (Dev::new(1, 11), std::time::SystemTime::now());
        let asks = parse_key_package(a.load().crypto(), &a.key_package(1)).unwrap();
        let day = Duration::from_secs(86_400);
        for there in [now - day, now, now + day] {
            assert!(asks.life_time().validate_with_time(there).is_ok());
        }
    }

    #[test]
    fn a_refused_welcome_does_not_use_up_a_direct_key_package() {
        let (a, d) = (Dev::new(1, 11), Dev::new(4, 14));
        let asks = d.with(|p| new_key_package(p, &d.signer, &d.me).unwrap());
        let direct = ConversationId([6; 32]);
        let made = create_group(&a.load(), &a.signer, &a.me, direct, &[asks], &|_, _| Ok(()));
        let welcome = made.unwrap().welcome;
        let mut garbage = welcome.clone();
        *garbage.last_mut().unwrap() ^= 1;

        let before = d.rows();
        for welcome in [&garbage, &welcome] {
            let refused = d.with(|p| join(p, welcome, &|_, _| Ok(())));
            assert!(refused.is_err());
            assert!(d.rows() == before);
        }
        let joined = d.with(|p| crate::mls::group::join(p, &welcome, &|_, _| Ok(())));
        assert_eq!(joined.unwrap().epoch, 1);
    }

    #[test]
    fn an_expired_key_package_stops_its_commit_and_no_later_joiner() {
        let (a, b, d, e) = (
            Dev::new(1, 11),
            Dev::new(2, 12),
            Dev::new(4, 14),
            Dev::new(5, 15),
        );
        group_of(&[&a, &b]);
        // Real time has to pass, so a machine too slow for a short lifetime gets a longer one.
        let (lifetime, made) = [2, 8, 32, 128]
            .into_iter()
            .find_map(|seconds| {
                let now = Lifetime::new(0).not_after();
                let lifetime = Lifetime::init(now - 1, now + seconds);
                let asks = KeyPackage::builder()
                    .key_package_lifetime(lifetime)
                    .leaf_node_capabilities(capabilities())
                    .leaf_node_extensions(join_at_extension(1).unwrap())
                    .mark_as_last_resort()
                    .build(
                        CIPHERSUITE,
                        &d.load(),
                        &d.signer,
                        credential_with_key(&d.me, &d.signer).unwrap(),
                    )
                    .unwrap();
                let asks = asks.key_package().tls_serialize_detached().unwrap();
                Some((lifetime, a.commit(&[asks], &[], &ids(3)).ok()?))
            })
            .unwrap();
        while lifetime.validate().is_ok() {
            std::thread::sleep(Duration::from_millis(100));
        }
        b.refuses(&made.commit, Applied::CannotFollow);

        // The leaf stays as old as its KeyPackage until the device commits, which may be never.
        let made = a.commit(&[e.key_package(1)], &[], &ids(4)).unwrap();
        assert_eq!(e.join(&made).unwrap(), a.seen());
        all_talk(&[&a, &e], 1);
    }

    #[test]
    fn errors_split_as_the_table_says() {
        let (a, b, c) = (Dev::new(1, 11), Dev::new(2, 12), Dev::new(3, 13));
        a.create(&ids(1), 1);
        let joiners = [b.key_package(1), c.key_package(1)];
        let made = a.commit(&joiners, &[], &ids(2)).unwrap();
        b.join(&made).unwrap();
        c.join(&made).unwrap();
        let (a_at_1, c_at_1) = (a.leave(), c.leave());
        let update = |dev: &Dev| dev.rogue(&dev.signer, |commit| commit).commit;
        // A Commit by A with one row of its state taken from another state of A.
        let grafted = |label: &str, make: &dyn Fn()| {
            make();
            let row = a.row(label);
            a.come_back(&a_at_1);
            a.set_row(label, &row);
            let commit = update(&a);
            a.come_back(&a_at_1);
            commit
        };

        // Every member sees these the same way.
        let forged = a.rogue(&b.signer, |commit| commit).commit;
        c.refuses(&forged, Applied::Invalid);
        let good = update(&a);
        c.refuses(&good[..good.len() - 1], Applied::Invalid);
        c.refuses(&[good.as_slice(), &[0]].concat(), Applied::Invalid);
        c.refuses(&a.seal(1), Applied::Invalid);
        c.refuses(made.welcome.as_ref().unwrap(), Applied::Invalid);
        let longer_path = grafted("Tree", &|| {
            let more = [
                Dev::new(4, 14).key_package(1),
                Dev::new(5, 15).key_package(1),
            ];
            a.commit(&more, &[], &ids(2)).unwrap();
        });
        c.refuses(&longer_path, Applied::Invalid);
        let by_b = Made {
            commit: update(&b),
            welcome: None,
            epoch: 2,
        };
        let other_parents = grafted("Tree", &|| assert_eq!(a.apply(&by_b), moved(2, &b)));
        c.refuses(&other_parents, Applied::Invalid);

        // These hang on the keys or the place of the one device.
        c.commit(&[], &[], &ids(2)).unwrap();
        let (keys, secrets) = (c.row("EpochKeyPairs"), c.row("EpochSecrets"));
        for (label, row) in [("EpochKeyPairs", keys), ("EpochSecrets", secrets)] {
            c.come_back(&c_at_1);
            c.set_row(label, &row);
            c.refuses(&good, Applied::CannotFollow);
        }
        c.come_back(&c_at_1);

        assert_eq!(b.apply(&a.commit(&[], &[], &ids(2)).unwrap()), moved(2, &a));
        c.refuses(&update(&b), Applied::CannotFollow);
        b.refuses(&good, Applied::CannotFollow);
        a.come_back(&a_at_1);
        a.refuses(&good, Applied::CannotFollow);
        Dev::new(6, 16).refuses(&good, Applied::CannotFollow);
        assert!(c.leave() == c_at_1);
        assert_eq!(
            c.with(|p| apply(p, GROUP, &good, &|_, _| Ok(()))),
            moved(2, &a)
        );
    }

    /// 20 devices all over the tree of 120 went, everyone else made a Commit, and the 20 come back.
    const LARGEST_WELCOME: usize = 55_185;

    #[test]
    fn a_request_has_room_to_grow_and_120_still_fit_into_a_welcome() {
        let package = Dev::new(1, 11).key_package(u64::MAX).len();
        assert_eq!(package, 463);
        // Its entry names 32 Commits at up to 44 B, and someone who leaves out the mark for a last
        // resort has 3 B more for the leaf.
        let entry = LARGEST_WELCOME + 32 * 44 + 16;
        assert!(entry + MAX_DEVICES * (MAX_JOIN_PACKAGE - package + 3) <= MAX_ENTRY);
    }

    /// Takes minutes in a debug build: `cargo test --release --locked -p chat_core --lib
    /// the_largest_welcome -- --ignored`.
    #[test]
    #[ignore = "measurement"]
    fn the_largest_welcome_is_as_large_as_the_cap_was_worked_out_for() {
        let devs: Vec<_> = (0..MAX_DEVICES)
            .map(|n| Dev::new(n as u8 % 50, n as u8 + 1))
            .collect();
        let at: Vec<_> = devs.iter().map(Dev::load).collect();
        let asks = |who: &[usize]| -> Vec<_> {
            let ask = |n: &usize| key_package(&at[*n], &devs[*n].signer, &devs[*n].me, u64::MAX);
            who.iter().map(|n| ask(n).unwrap()).collect()
        };
        let commit = |n: usize, add: &[Vec<u8>], remove: &[DeviceId]| {
            commit(&at[n], &devs[n].signer, GROUP, add, remove, &ids(2), PLACE).unwrap()
        };
        let apply = |n: usize, made: &Made| {
            let applied = apply(&at[n], GROUP, &made.commit, &|_, _| Ok(()));
            assert!(matches!(applied, Applied::Moved { .. }));
        };
        create(&at[0], &devs[0].signer, &devs[0].me, GROUP, &ids(1), 1).unwrap();
        let everyone: Vec<_> = (1..MAX_DEVICES).collect();
        for joiners in everyone.chunks(20) {
            let made = commit(0, &asks(joiners), &[]);
            (1..joiners[0]).for_each(|n| apply(n, &made));
            for n in joiners {
                join(&at[*n], made.welcome.as_ref().unwrap(), &|_, _| Ok(())).unwrap();
            }
        }
        let (gone, stay): (Vec<_>, Vec<_>) = everyone.into_iter().partition(|n| n % 6 == 5);
        let ids_gone: Vec<_> = gone.iter().map(|n| devs[*n].id()).collect();
        let made = commit(0, &[], &ids_gone);
        stay.iter().for_each(|n| apply(*n, &made));
        for (place, n) in stay.iter().enumerate() {
            let made = commit(*n, &[], &[]);
            // Who had its turn needs no later state.
            for later in stay[place + 1..].iter().chain(&[0]) {
                apply(*later, &made);
            }
        }
        let welcome = commit(0, &asks(&gone), &[]).welcome.unwrap().len();
        assert_eq!(welcome, LARGEST_WELCOME);
    }

    /// Release-only measurement: `cargo test --release --locked -p chat_core --lib
    /// state_size_at_120 -- --ignored --nocapture`.
    #[test]
    #[ignore = "measurement"]
    fn state_size_at_120() {
        const DEVICES: usize = 120;
        let kib = |bytes: usize| bytes as f64 / 1024.0;
        let time = |label: &str, runs: &mut dyn FnMut() -> Duration| {
            let mut took: Vec<_> = (0..101).map(|_| runs()).collect();
            took.sort();
            eprintln!(
                "{label}: median {:?}, {:?} to {:?}",
                took[50], took[0], took[100]
            );
        };

        let devs: Vec<_> = (0..DEVICES)
            .map(|n| Dev::new(n as u8 % 50, n as u8 + 1))
            .collect();
        // Kept in memory, so that the numbers are those of the state and not of SQLite.
        let at: Vec<_> = devs.iter().map(Dev::load).collect();
        let commit_by = |n: usize, joiners: std::ops::Range<usize>| {
            let asks: Vec<_> = joiners
                .clone()
                .map(|n| key_package(&at[n], &devs[n].signer, &devs[n].me, 1).unwrap())
                .collect();
            let made = commit(&at[n], &devs[n].signer, GROUP, &asks, &[], &ids(2), PLACE).unwrap();
            let members = if joiners.is_empty() {
                DEVICES
            } else {
                joiners.start
            };
            for other in (0..members).filter(|other| *other != n) {
                let applied = apply(&at[other], GROUP, &made.commit, &|_, _| Ok(()));
                assert!(matches!(applied, Applied::Moved { .. }));
            }
            for joiner in joiners {
                join(&at[joiner], made.welcome.as_ref().unwrap(), &|_, _| Ok(())).unwrap();
            }
            made
        };
        create(&at[0], &devs[0].signer, &devs[0].me, GROUP, &ids(1), 1).unwrap();
        for joiners in [1..20, 20..40, 40..60, 60..80, 80..100, 100..DEVICES] {
            let made = commit_by(0, joiners);
            eprintln!(
                "adding up to 20: commit {} B, welcome {} B",
                made.commit.len(),
                made.welcome.unwrap().len()
            );
        }
        for n in 0..DEVICES {
            commit_by(n, 0..0);
        }
        let state = |n: usize| at[n].storage().snapshot().unwrap();
        let sizes: Vec<_> = (0..DEVICES).map(|n| state(n).len()).collect();
        eprintln!(
            "nobody wrote: {:.0} to {:.0} KiB",
            kib(*sizes.iter().min().unwrap()),
            kib(*sizes.iter().max().unwrap())
        );

        // The largest messages there are: 20 devices get new leaves in a tree that is full.
        let before = state(0);
        let asks: Vec<_> = (DEVICES - 20..DEVICES)
            .map(|n| key_package(&at[n], &devs[n].signer, &devs[n].me, 2).unwrap())
            .collect();
        let old: Vec<_> = devs[DEVICES - 20..].iter().map(Dev::id).collect();
        let made = commit(&at[0], &devs[0].signer, GROUP, &asks, &old, &ids(2), PLACE).unwrap();
        at[0].storage().restore(&before).unwrap();
        eprintln!(
            "20 out and in: commit {} B, welcome {} B",
            made.commit.len(),
            made.welcome.unwrap().len()
        );

        // The last device reads. Every other one writes one text in each epoch it keeps.
        let me = DEVICES - 1;
        let write = |n: usize| seal(&at[n], &devs[n].signer, &GROUP.0, &text(1)).unwrap();
        let read = |sealed: &[u8]| {
            let start = Instant::now();
            assert!(matches!(
                open(&at[me], &GROUP.0, sealed),
                Ok(Opened::Application { .. })
            ));
            start.elapsed()
        };
        for epoch in 0..=MAX_PAST_EPOCHS {
            if epoch > 0 {
                commit_by(epoch, 0..0);
            }
            for n in 0..me {
                read(&write(n));
            }
            write(me);
        }
        let busy = state(me);
        eprintln!("everybody wrote in 6 epochs: {:.0} KiB", kib(busy.len()));
        devs[me].come_back(&busy);
        let mut rows = devs[me]
            .conn
            .prepare("SELECT key,length(value) FROM mls_kv ORDER BY 2 DESC LIMIT 4")
            .unwrap();
        let mut rows = rows.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let (key, bytes): (Vec<u8>, usize) =
                (row.get(0).unwrap(), row.get::<_, i64>(1).unwrap() as usize);
            let label = String::from_utf8_lossy(&key[1..=key[0].into()]);
            eprintln!("  {label}: {:.1} KiB", kib(bytes));
        }

        time("snapshot", &mut || {
            let start = Instant::now();
            state(me);
            start.elapsed()
        });
        time("seal", &mut || {
            let start = Instant::now();
            write(me);
            start.elapsed()
        });
        time("open", &mut || read(&write(0)));
        let before = state(0);
        let next = commit(&at[0], &devs[0].signer, GROUP, &[], &[], &ids(2), PLACE).unwrap();
        at[0].storage().restore(&before).unwrap();
        let busy = state(me);
        time("apply", &mut || {
            at[me].storage().restore(&busy).unwrap();
            let start = Instant::now();
            let applied = apply(&at[me], GROUP, &next.commit, &|_, _| Ok(()));
            assert!(matches!(applied, Applied::Moved { .. }));
            start.elapsed()
        });
        at[me].storage().restore(&busy).unwrap();

        // Only the last of many texts arrives, so the keys of the ones before it are kept.
        let before = state(me).len();
        for n in [1, 2] {
            for _ in 0..OUT_OF_ORDER {
                write(n);
            }
            read(&write(n));
            eprintln!(
                "senders with {OUT_OF_ORDER} texts missing in one epoch, {n}: {:.1} KiB more",
                kib(state(me).len() - before)
            );
        }
    }
}

//! Test hooks of the group store: what a member device can do that no operation of the app does,
//! and a look at the rows.
use super::super::store::{MessageDbReply, bytes, integer, uint};
use super::super::types::{ConversationId, MessageId, MessageKey};
use super::*;
use crate::ErrorCode;
use crate::account::storage::StoredPlaintext;
use crate::account::storage::migration_fixtures::group_account;
use crate::account::{
    AccountKeys, DeviceKeys, DeviceKind, Generation, IdentityRecord, InstallationId, PeerId,
    RecordDevice, RevokeIntent, Secret32, SignedRecord, derive_device, record_packet,
};
use crate::group::KEEP_BACK;
use crate::group::card::{DeviceCard, DeviceJoin};
use crate::group::change::{Change, ChangeBody};
use crate::group::mls::Mark;
use crate::group::roster::Listing;
use crate::group::wire::Entry;
use crate::group::{CONTEXT_EXTENSION, LEAF_EXTENSION, StayId, mls};
use crate::mls::identity::{MlsCredential, binding_message, mls_signer};
use crate::mls::kv::KvStore;
use crate::mls::payload::{ChatMessage, Content, QueueRefBody};
use crate::push::ios_state::StateSource;
use crate::storage_fixture::Fixture;
use ed25519_dalek::{Signer, SigningKey};
use openmls::prelude::{Capabilities, ExtensionType, KeyPackage, KeyPackageBuilder, Lifetime};
use openmls_basic_credential::SignatureKeyPair;
use sha2::{Digest, Sha256};
use std::cell::Cell;

/// Rows of no group.
const GLOBAL: [u8; 32] = [0; 32];

thread_local! {
    /// Writes left before one fails, and how, on the storage writer's thread.
    static FAIL_IN: Cell<Option<(u32, ErrorCode)>> = const { Cell::new(None) };
}
pub(super) fn count_write() -> R<()> {
    match FAIL_IN.get() {
        Some((0, code)) => {
            FAIL_IN.set(None);
            Err(CoreError::new(code, "fixture_write_failed"))
        }
        left => {
            FAIL_IN.set(left.map(|(left, code)| (left - 1, code)));
            Ok(())
        }
    }
}

/// A queue as a card names it: the server, the id and the sender's key.
pub type TestQueue = (String, [u8; 32], [u8; 32]);
fn named((server_url, queue_id, key): TestQueue) -> QueueRefBody {
    QueueRefBody {
        server_url,
        queue_id,
        sender_secret: key.into(),
    }
}
pub(crate) enum GroupTestOp {
    /// Asks for a leaf with a new KeyPackage, in a group this device may not have yet.
    Ask {
        wall: u64,
        queue: Option<TestQueue>,
    },
    /// A new card of this device with this home relay.
    Card {
        serial: u64,
        relay: Option<String>,
        queue: Option<TestQueue>,
        push: Option<Vec<u8>>,
    },
    Seal {
        content: Content,
    },
    /// Seals bytes that are no message.
    SealBytes(Vec<u8>),
    QueueTexts,
    /// The branch of its own texts lost, and the version of the app before noted that: they wait to be
    /// sealed again, and still count as sent to whoever could open them.
    LostBefore,
    /// Puts bytes into the log as an `App` of the current epoch, also ones that nobody can read.
    Plant {
        body: Vec<u8>,
        waits: bool,
    },
    /// No change of the group can be read any more.
    Spoil,
    /// Has these changes and records, as if it took them one by one, but in little time. No lines.
    Know(Vec<Vec<u8>>),
    /// Commits on the kept state `on`, or on the current one, without planning or checking it.
    /// `add` holds `DeviceJoin` entries.
    Make {
        on: Option<CommitHash>,
        add: Vec<Vec<u8>>,
        remove: Vec<DeviceId>,
        ids: Vec<ChangeId>,
        wall: u64,
    },
    /// Drops a device's request, as when MLS refuses it.
    Forget(DeviceId),
    /// This device cannot open what the others' next Commits have for it.
    LoseKeys,
    /// What this device would say if its state were at the end of these Commits.
    Claim(Vec<(u64, CommitHash)>),
    Look,
    Queues,
    /// What the notification extension has of the group.
    StateFile,
    /// Makes a queue of this device.
    NewQueue,
    /// This much time has gone by since the queue was whole.
    WholeAgo(u64),
    /// What is left of what groups may put into queues, and when that was so (scheduler time).
    Budget(u64, u64),
    Phase(u8),
    /// This device does not ask again before this.
    WaitUntil(u64),
    /// This device heard of its loss this much earlier.
    AgeLoss(u64),
    /// Stands for all MLS rows of this scope, the group's or with a zero id the device's own keys.
    Keys,
    /// The write after this many others fails like this, once.
    FailIn(Option<(u32, ErrorCode)>),
}
pub(crate) enum GroupTestReply {
    Entry(Vec<u8>),
    Made(MadeCommit),
    Look(Box<GroupLook>),
    Queues(QueueLook),
    Known,
    /// Writes that were left before the failure, if it has not happened.
    Left(Option<u32>),
    Keys([u8; 32]),
}

/// The cards of the devices in a group, this one's too, and what this one still has to put into queues.
pub struct QueueLook {
    pub cards: Vec<CardLook>,
    /// For whom and which entry, and whether it goes with others.
    pub waiting: Vec<(DeviceId, EntryHash, bool)>,
    /// How many entries wait for this device to know who gave them.
    pub held: usize,
    pub budget: u64,
    /// Until when nothing is missing from this device's queue (wall time).
    pub whole_at: Option<u64>,
}
pub struct QueuedLook {
    pub rows: Vec<u64>,
    pub queue: [u8; 32],
    pub ct: Vec<u8>,
}
#[derive(Clone, Copy)]
pub enum QueueSaid {
    Ok,
    Limited,
    Gone,
    Full,
}
pub struct CardLook {
    pub device: DeviceId,
    pub serial: u64,
    pub queue: Option<[u8; 32]>,
    pub push: Option<Vec<u8>>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateLook {
    pub hash: CommitHash,
    pub epoch: u64,
    pub commits: Vec<(u64, CommitHash)>,
    pub current: bool,
}
/// The rows of a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupLook {
    /// Hash, kind and state, in the order they were taken.
    pub entries: Vec<(EntryHash, u8, u8)>,
    pub states: Vec<StateLook>,
    /// The Commits that this device made, on whichever branch: epoch, hash and parent, in order.
    pub made: Vec<(u64, CommitHash, Option<CommitHash>)>,
    /// Kind (as in `message.kind`), body and whether it counts as unread, by lamport.
    pub messages: Vec<(u8, String, bool)>,
    pub unread: u64,
    pub changes: usize,
    /// Of these the ones that every step reads.
    pub counts: usize,
    pub cards: usize,
    pub joins: usize,
    /// How far this device has taken each other device's entries.
    pub cursors: Vec<u64>,
    /// Rows of 1:1 work, which a group never makes.
    pub direct: usize,
    /// Entries of this device that carry a text, and that carry a read position.
    pub own_texts: usize,
    pub own_reads: usize,
    /// The one that carries this device's newest text.
    pub newest_text: Option<EntryHash>,
    /// The one with its newest read position.
    pub newest_read: Option<EntryHash>,
}

pub(super) fn test_op(
    tx: &Transaction<'_>,
    group: GroupId,
    local: &LocalAccount,
    me: DeviceId,
    op: GroupTestOp,
) -> R<GroupDbReply> {
    let id = params![group.0.as_slice()];
    Ok(GroupDbReply::Test(match op {
        GroupTestOp::Card {
            serial,
            relay,
            queue,
            push,
        } => {
            let signer = super::super::mls_group::signer_of(local).0;
            let queue = queue.map(named);
            let card = DeviceCard::sign(group, me, serial, queue, push, relay, &signer)?;
            GroupTestReply::Entry(Entry::Card(card).encode())
        }
        GroupTestOp::Ask { wall, queue } => {
            let old = one(
                tx,
                "SELECT join_at FROM group_chat WHERE conversation=?1",
                id,
                |r| uint(r, 0),
            )?;
            let join_at = old.map_or(wall, |old| wall.max(old + 1));
            if old.is_none() {
                states::begin(tx, group, GroupPhase::Joining, join_at, wall)?;
            }
            write(
                tx,
                "UPDATE group_chat SET join_at=?2 WHERE conversation=?1",
                params![group.0.as_slice(), integer(join_at)?],
            )?;
            let (signer, credential) = super::super::mls_group::signer_of(local);
            let provider = MlsProvider::new(KvStore::load(tx, GLOBAL)?);
            let key_package = mls::key_package(&provider, &signer, &credential, join_at)?;
            provider.storage().flush(tx, GLOBAL)?;
            let queue = queue.map(named);
            let card = DeviceCard::sign(group, me, join_at, queue, None, None, &signer)?;
            let join = DeviceJoin::sign(key_package, join_at, card, &signer)?;
            GroupTestReply::Entry(Entry::Join(join).encode())
        }
        GroupTestOp::Seal { content } => {
            let g = Group::load(tx, group, local, me)?;
            GroupTestReply::Entry(seal(&g, content)?)
        }
        GroupTestOp::SealBytes(bytes) => {
            let g = Group::load(tx, group, local, me)?;
            GroupTestReply::Entry(seal_bytes(&g, &bytes)?)
        }
        GroupTestOp::QueueTexts => {
            write(
                tx,
                "UPDATE message SET outcome=0 WHERE conversation=?1 AND kind=1 AND outgoing=1",
                id,
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::LostBefore => {
            write(
                tx,
                "UPDATE group_text SET hash=NULL,commit_hash=NULL,sealed=2 WHERE conversation=?1",
                id,
            )?;
            write(
                tx,
                "UPDATE message SET outcome=1 WHERE conversation=?1 AND kind=1 AND outgoing=1",
                id,
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::Plant { body, waits } => {
            write(
                tx,
                "INSERT INTO group_entry(conversation,hash,kind,epoch,body,state,recorded_at_ms) SELECT ?1,?2,2,epoch,?3,?5,?4 FROM group_chat WHERE conversation=?1",
                params![
                    group.0.as_slice(),
                    Entry::hash(&body).0.as_slice(),
                    body,
                    integer(newest(tx, group)?)?,
                    !waits
                ],
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::Spoil => {
            write(
                tx,
                "UPDATE group_change SET body=X'00' WHERE conversation=?1",
                id,
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::Know(changes) => {
            let mut g = Group::load(tx, group, local, me)?;
            for body in changes {
                let fact = Entry::stored_fact(&body)?;
                if !g.has(fact.id())? {
                    entries::keep(&g, &body, entries::DONE, None, 1)?;
                    entries::store_fact(&g, &fact, &body)?;
                }
            }
            let all = g.everything()?;
            entries::count(&mut g, &all)?;
            GroupTestReply::Known
        }
        GroupTestOp::Make {
            on,
            add,
            remove,
            ids,
            wall,
        } => {
            let g = Group::load(tx, group, local, me)?;
            if let Some(on) = on {
                states::enter(&g, on, wall)?;
            }
            let add = add
                .iter()
                .map(|entry| match Entry::decode(group, entry)? {
                    Entry::Join(join) => Ok((join.device, join.key_package)),
                    _ => Err(corrupt()),
                })
                .collect::<R<Vec<_>>>()?;
            GroupTestReply::Made(states::make(&g, &add, &remove, &ids, wall)?)
        }
        GroupTestOp::Forget(device) => {
            entries::forget_join(&Group::load(tx, group, local, me)?, device)?;
            GroupTestReply::Known
        }
        GroupTestOp::Claim(commits) => {
            let g = Group::load(tx, group, local, me)?;
            let leaves = entries::leaves(&g)?;
            let leaves = leaves.iter().map(|leaf| leaf.device).collect();
            let (signer, credential) = super::super::mls_group::signer_of(local);
            let info = StateInfo::sign(group, &credential, Tip { commits, leaves }, &signer)?;
            GroupTestReply::Entry(info.encode())
        }
        GroupTestOp::LoseKeys => {
            let lost = write(
                tx,
                "DELETE FROM mls_kv WHERE scope=?1 AND substr(key,2,13)=CAST('EpochKeyPairs' AS BLOB)",
                id,
            )?;
            assert!(lost > 0);
            GroupTestReply::Known
        }
        GroupTestOp::Look => GroupTestReply::Look(Box::new(look(tx, group, me)?)),
        GroupTestOp::StateFile => {
            let source = super::super::push_store::IosStateSource { c: tx, local };
            let file = StateSource::contents(&source, group.0).ok_or_else(corrupt)?;
            GroupTestReply::Entry(file)
        }
        GroupTestOp::Queues => {
            let g = Group::load(tx, group, local, me)?;
            let own = queue::own_card(&g)?;
            let cards = queue::cards(&g)?.into_iter().chain(own);
            GroupTestReply::Queues(QueueLook {
                cards: cards
                    .map(|card| CardLook {
                        device: card.device,
                        serial: card.serial,
                        queue: card.queue.map(|queue| queue.queue_id),
                        push: card.push,
                    })
                    .collect(),
                waiting: rows(
                    tx,
                    "SELECT peer,installation,hash,packed FROM group_queued WHERE conversation=?1 ORDER BY n",
                    id,
                    |r| Ok((entries::device(r)?, EntryHash(bytes(r, 2)?), r.get(3)?)),
                )?,
                held: rows(
                    tx,
                    "SELECT 1 FROM group_held WHERE conversation=?1",
                    id,
                    |_| Ok(()),
                )?
                .len(),
                budget: one(tx, "SELECT tokens FROM group_budget", [], |r| uint(r, 0))?
                    .ok_or_else(corrupt)?,
                whole_at: one(
                    tx,
                    "SELECT whole_at_ms FROM queue_own WHERE conversation=?1 AND state=0 AND whole_at_ms IS NOT NULL",
                    id,
                    |r| uint(r, 0),
                )?,
            })
        }
        GroupTestOp::NewQueue => {
            let reach = Reach {
                server: Some("https://queue".into()),
                wanted: true,
                ..Reach::default()
            };
            let made = queue::for_request(&Group::load(tx, group, local, me)?, &reach, 0)?;
            assert!(made.is_some());
            GroupTestReply::Known
        }
        GroupTestOp::WholeAgo(ms) => {
            write(
                tx,
                "UPDATE queue_own SET whole_at_ms=whole_at_ms-?2 WHERE conversation=?1",
                params![group.0.as_slice(), integer(ms)?],
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::Budget(tokens, at) => {
            write(
                tx,
                "UPDATE group_budget SET tokens=?1,at_ms=?2",
                params![integer(tokens)?, integer(at)?],
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::Phase(phase) => {
            write(
                tx,
                "UPDATE group_chat SET phase=?2 WHERE conversation=?1",
                params![group.0.as_slice(), phase],
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::WaitUntil(at) => {
            write(
                tx,
                "UPDATE group_chat SET rejoin_after_ms=?2 WHERE conversation=?1",
                params![group.0.as_slice(), integer(at)?],
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::AgeLoss(ms) => {
            write(
                tx,
                "UPDATE group_chat SET lost_at_ms=lost_at_ms-?2,waits_since_ms=waits_since_ms-?2 WHERE conversation=?1",
                params![group.0.as_slice(), integer(ms)?],
            )?;
            GroupTestReply::Known
        }
        GroupTestOp::Keys => {
            let mut keys = Sha256::new();
            let found = rows(
                tx,
                "SELECT key,value FROM mls_kv WHERE scope=?1 ORDER BY key",
                id,
                |r| Ok([r.get::<_, Vec<u8>>(0)?, r.get(1)?].map(Sha256::digest)),
            )?;
            for hash in found.iter().flatten() {
                keys.update(hash);
            }
            GroupTestReply::Keys(keys.finalize().into())
        }
        GroupTestOp::FailIn(writes) => {
            GroupTestReply::Left(FAIL_IN.replace(writes).map(|(left, _)| left))
        }
    }))
}

/// When the newest entry came. One that a test adds is no older, or `prune` would drop it.
fn newest(tx: &Transaction<'_>, group: GroupId) -> R<u64> {
    let newest = one(
        tx,
        "SELECT max(recorded_at_ms) FROM group_entry WHERE conversation=?1",
        params![group.0.as_slice()],
        |r| r.get::<_, Option<i64>>(0),
    )?;
    Ok(newest.flatten().unwrap_or(1) as u64)
}
fn seal_bytes(g: &Group<'_>, bytes: &[u8]) -> R<Vec<u8>> {
    let state = states::current(g)?.ok_or_else(corrupt)?;
    let mark = Mark::text(g.me, MessageId([0; 16]));
    texts::seal_app(g, &state, mark, bytes, newest(g.tx, g.id)?)
}
/// Seals this in the current state as an entry. A text is a sent message too.
fn seal(g: &Group<'_>, content: Content) -> R<Vec<u8>> {
    let state = states::held(g)?
        .into_iter()
        .find(|state| state.current)
        .ok_or_else(corrupt)?;
    let mut random = [0; 32];
    random.copy_from_slice(crate::account::random_secret()?.as_bytes());
    let msg_id = MessageId(std::array::from_fn(|n| random[n]));
    let lamport = one(
        g.tx,
        "SELECT lamport_max+1 FROM conversation WHERE id=?1",
        params![g.id.0.as_slice()],
        |r| uint(r, 0),
    )?
    .ok_or_else(corrupt)?;
    let message = ChatMessage {
        msg_id,
        lamport,
        prev_hash: [0; 32],
        sent_at_ms: 1,
        content,
    };
    let mark = match &message.content {
        Content::GroupRead { .. } => Mark::Read,
        _ => Mark::text(g.me, msg_id),
    };
    let plaintext = message.encode_padded()?;
    let entry = texts::seal_app(g, &state, mark, &plaintext, newest(g.tx, g.id)?)?;
    let hash = Entry::hash(&entry);
    let Content::Text { body } = message.content else {
        return Ok(entry);
    };
    entries::carries(g, hash, g.me, msg_id)?;
    write(
        g.tx,
        "INSERT INTO message VALUES(?1,?2,?3,?4,?5,?6,?6,1,1,?7,1,0,NULL,NULL,1,0,NULL,NULL,X'',1)",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            msg_id.0.as_slice(),
            integer(lamport)?,
            hash.0.as_slice(),
            body
        ],
    )?;
    write(
        g.tx,
        "UPDATE conversation SET lamport_max=?2 WHERE id=?1",
        params![g.id.0.as_slice(), integer(lamport)?],
    )?;
    write(
        g.tx,
        "INSERT INTO group_text VALUES(?1,?2,?3,?4,1,1)",
        params![
            g.id.0.as_slice(),
            msg_id.0.as_slice(),
            hash.0.as_slice(),
            state.hash.0.as_slice()
        ],
    )?;
    Ok(entry)
}

fn look(tx: &Transaction<'_>, group: GroupId, me: DeviceId) -> R<GroupLook> {
    let id = params![group.0.as_slice()];
    let count = |table: &str| -> R<usize> {
        let sql = format!("SELECT count(*) FROM {table} WHERE conversation=?1");
        Ok(one(tx, &sql, params![group.0.as_slice()], |r| uint(r, 0))?.unwrap_or(0) as usize)
    };
    let own = |tag: i64| -> R<usize> {
        let sql = "SELECT count(*) FROM group_entry WHERE conversation=?1 AND maker_peer=?2 AND maker_install=?3 AND length(tag)=?4";
        let of = params![
            group.0.as_slice(),
            me.peer.0.as_slice(),
            me.installation.0.as_slice(),
            tag
        ];
        Ok(one(tx, sql, of, |r| uint(r, 0))?.unwrap_or(0) as usize)
    };
    Ok(GroupLook {
        entries: rows(
            tx,
            "SELECT hash,kind,state FROM group_entry WHERE conversation=?1 ORDER BY seq",
            id,
            |r| {
                Ok((
                    EntryHash(super::super::store::bytes(r, 0)?),
                    r.get(1)?,
                    r.get(2)?,
                ))
            },
        )?,
        states: states::all(tx, group)?
            .into_iter()
            .map(|state| StateLook {
                hash: state.hash,
                epoch: state.epoch,
                commits: state.commits,
                current: state.current,
            })
            .collect(),
        made: rows(
            tx,
            "SELECT epoch,commit_hash,parent FROM group_entry WHERE conversation=?1 AND kind=3 AND maker_peer=?2 AND maker_install=?3 AND commit_hash IS NOT NULL ORDER BY seq",
            params![
                group.0.as_slice(),
                me.peer.0.as_slice(),
                me.installation.0.as_slice()
            ],
            |r| {
                Ok((
                    uint(r, 0)?,
                    CommitHash(bytes(r, 1)?),
                    states::hash_or_null(r, 2)?,
                ))
            },
        )?,
        messages: rows(
            tx,
            "SELECT kind,body,outgoing=0 AND seen_local=0 FROM message WHERE conversation=?1 ORDER BY lamport,sender_install,msg_id",
            id,
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?,
        unread: one(tx, "SELECT unread FROM conversation WHERE id=?1", id, |r| {
            uint(r, 0)
        })?
        .unwrap_or(0),
        changes: count("group_change")?,
        counts: one(
            tx,
            "SELECT count(*) FROM group_change WHERE conversation=?1 AND counts=1",
            id,
            |r| uint(r, 0),
        )?
        .unwrap_or(0) as usize,
        cards: count("group_card")?,
        joins: count("group_join")?,
        cursors: rows(
            tx,
            "SELECT after_seq FROM group_cursor WHERE conversation=?1 ORDER BY peer,installation",
            id,
            |r| uint(r, 0),
        )?,
        direct: count("outbox")? + count("receipt_job")?,
        own_texts: own(16)?,
        own_reads: own(0)?,
        newest_read: one(
            tx,
            "SELECT hash FROM group_entry WHERE conversation=?1 AND maker_peer=?2 AND maker_install=?3 AND tag=X'' ORDER BY seq DESC LIMIT 1",
            params![
                group.0.as_slice(),
                me.peer.0.as_slice(),
                me.installation.0.as_slice()
            ],
            |r| super::super::store::bytes(r, 0).map(EntryHash),
        )?,
        newest_text: one(
            tx,
            "SELECT t.hash FROM group_text t JOIN message m USING(conversation,msg_id) WHERE conversation=?1 AND t.hash IS NOT NULL AND m.outgoing=1 ORDER BY m.lamport DESC LIMIT 1",
            id,
            |r| super::super::store::bytes(r, 0).map(EntryHash),
        )?,
    })
}
/// A person whose keys come from a seed, like those of `group_account`.
pub struct TestPerson {
    seed: u8,
    keys: AccountKeys,
}
/// A change as an entry.
#[derive(Clone)]
pub struct TestChange {
    pub entry: Vec<u8>,
    pub id: ChangeId,
    /// What an accepted invite began.
    pub stay: StayId,
}
impl TestPerson {
    pub fn new(seed: u8) -> Self {
        Self {
            seed,
            keys: AccountKeys::from_identity(Secret32::from([seed; 32])),
        }
    }
    /// The person whose account the network fixtures derive from the seed.
    pub fn of_account(seed: u8) -> Self {
        let keys = crate::account::derive_account(&Secret32::from([seed; 32])).unwrap();
        Self { seed, keys }
    }
    /// An account record that is out in the network, as a change.
    pub fn published(&self, record: &pkarr::SignedPacket) -> TestChange {
        let record = SignedRecord::new(record.clone(), self.peer()).unwrap();
        Self::fact(Fact::Record(record), StayId([0; 32]))
    }
    pub fn peer(&self) -> PeerId {
        self.keys.peer_id()
    }
    pub fn device(&self, seed: u8) -> DeviceId {
        let device = derive_device(Secret32::from([seed; 32])).unwrap();
        DeviceId {
            installation: device.installation_id(),
            peer: self.peer(),
        }
    }
    /// The account on device `own`, whose record names `devices`.
    pub fn account(&self, own: u8, devices: &[u8]) -> StoredPlaintext {
        group_account(self.seed, own, devices, 10).0
    }
    pub fn record(&self, devices: &[u8], seq: u64) -> TestChange {
        let record = group_account(self.seed, devices[0], devices, seq).1;
        Self::fact(Fact::Record(record), StayId([0; 32]))
    }
    /// Signs that the device made from `device` is out, in seconds.
    pub fn revoke(&self, device: u8, issued_at: u64) -> TestChange {
        let device = derive_device(Secret32::from([device; 32])).unwrap();
        let device = RecordDevice {
            installation_id: device.installation_id(),
            transport_public_key: device.transport_public_key(),
            kind: DeviceKind::Desktop,
        };
        let generation = Generation([20; 16]);
        let revoke = RevokeIntent::sign(&self.keys, generation, [0; 32], &device, issued_at);
        Self::fact(Fact::Revoke(revoke.unwrap()), StayId([0; 32]))
    }
    /// Accepts an invite that `by` made in its stay `from`.
    pub fn accept(
        &self,
        group: GroupId,
        name: &str,
        by: &Self,
        from: StayId,
        lifts: &[ChangeId],
    ) -> TestChange {
        let mut random = [0; 16];
        random.copy_from_slice(&crate::account::random_secret().unwrap().as_bytes()[..16]);
        let invite = ChangeBody::Invite {
            by: from,
            to: self.peer(),
            random,
            lifts: lifts.to_vec(),
            expires_at_ms: 1,
        };
        let invite = Box::new(Change::sign(group, &by.keys, invite).unwrap());
        let stay = StayId(invite.id().0);
        TestChange {
            stay,
            ..self.sign(
                group,
                ChangeBody::Accept {
                    invite,
                    name: name.into(),
                },
            )
        }
    }
    /// Accepts an invite that is here as a change.
    pub fn take_up(&self, group: GroupId, name: &str, invite: &TestChange) -> TestChange {
        let invite = Box::new(Change::decode(&change_bytes(invite)).unwrap());
        let name = name.into();
        self.sign(group, ChangeBody::Accept { invite, name })
    }
    /// An invite that nobody accepted. It is good for a week from the clock tests start at.
    pub fn invite(&self, group: GroupId, to: PeerId) -> TestChange {
        self.invite_until(group, to, 1_800_604_800_000)
    }
    pub fn invite_until(&self, group: GroupId, to: PeerId, expires_at_ms: u64) -> TestChange {
        let invite = ChangeBody::Invite {
            by: StayId(group.0),
            to,
            random: [1; 16],
            lifts: Vec::new(),
            expires_at_ms,
        };
        self.sign(group, invite)
    }
    pub fn remove(&self, group: GroupId, target: PeerId) -> TestChange {
        self.sign(
            group,
            ChangeBody::Remove {
                target,
                keep: Vec::new(),
                random: [2; 16],
            },
        )
    }
    pub fn leave(&self, group: GroupId, stays: &[StayId]) -> TestChange {
        let stays = stays.to_vec();
        self.sign(group, ChangeBody::Leave { stays })
    }
    pub fn rename(&self, group: GroupId, number: u64, title: &str) -> TestChange {
        self.sign(
            group,
            ChangeBody::Rename {
                number,
                title: title.into(),
            },
        )
    }
    fn sign(&self, group: GroupId, body: ChangeBody) -> TestChange {
        Self::fact(
            Fact::Change(Change::sign(group, &self.keys, body).unwrap()),
            StayId([0; 32]),
        )
    }
    fn fact(fact: Fact, stay: StayId) -> TestChange {
        TestChange {
            id: fact.id(),
            entry: Entry::Fact(fact).encode(),
            stay,
        }
    }
}

/// A member's device that runs other code. Its store is only in memory.
pub struct Rogue {
    group: GroupId,
    transport: DeviceKeys,
    signer: SignatureKeyPair,
    credential: MlsCredential,
    provider: MlsProvider,
}
impl TestPerson {
    /// A device with the transport key of `seed`. The installation id and the MLS key are what it
    /// says they are: `installation`, and the key of the device made from `mls`.
    pub fn rogue(&self, group: GroupId, seed: u8, installation: InstallationId, mls: u8) -> Rogue {
        let device = |seed| derive_device(Secret32::from([seed; 32])).unwrap();
        let (transport, signer) = (device(seed), mls_signer(&device(mls)));
        let (peer, mls_public) = (self.peer(), signer.public().try_into().unwrap());
        let binding = SigningKey::from_bytes(transport.transport().as_bytes())
            .sign(&binding_message(&peer, &installation, &mls_public));
        Rogue {
            group,
            transport,
            signer,
            credential: MlsCredential {
                peer,
                installation,
                mls_public,
                binding: binding.to_bytes(),
            },
            provider: MlsProvider::new(KvStore::from_rows([]).unwrap()),
        }
    }
    /// A record that names the devices made from `devices` and then `rogue`.
    pub fn record_with(&self, devices: &[u8], rogue: &Rogue, seq: u64) -> TestChange {
        let device = |seed: &u8| derive_device(Secret32::from([*seed; 32])).unwrap();
        let devices: Vec<_> = devices.iter().map(device).collect();
        let mut named: Vec<_> = devices
            .iter()
            .map(|keys| (keys.installation_id(), keys))
            .collect();
        named.push((rogue.id().installation, &rogue.transport));
        self.record_naming(&named, seq)
    }
    /// A record that names only these.
    pub fn record_of(&self, rogues: &[&Rogue], seq: u64) -> TestChange {
        let named: Vec<_> = rogues
            .iter()
            .map(|rogue| (rogue.id().installation, &rogue.transport))
            .collect();
        self.record_naming(&named, seq)
    }
    fn record_naming(&self, devices: &[(InstallationId, &DeviceKeys)], seq: u64) -> TestChange {
        let named = |(installation_id, keys): &(InstallationId, &DeviceKeys)| RecordDevice {
            installation_id: *installation_id,
            transport_public_key: keys.transport_public_key(),
            kind: DeviceKind::Desktop,
        };
        let mut devices: Vec<_> = devices.iter().map(named).collect();
        devices.sort_by_key(|device| device.installation_id);
        let record = IdentityRecord {
            generation: Generation([20; 16]),
            issued_at: 1_000,
            expires_at: 87_400,
            devices,
        };
        let packet = record_packet(&self.keys, &record, seq).unwrap();
        let record = SignedRecord::new(packet, self.peer()).unwrap();
        Self::fact(Fact::Record(record), StayId([0; 32]))
    }
}
fn honest() -> KeyPackageBuilder {
    KeyPackage::builder().leaf_node_capabilities(mls::capabilities())
}
impl Rogue {
    pub fn id(&self) -> DeviceId {
        DeviceId {
            installation: self.credential.installation,
            peer: self.credential.peer,
        }
    }
    /// A `DeviceJoin` entry whose KeyPackage is good for this many seconds.
    pub fn ask(&self, join_at: u64, seconds: u64) -> Vec<u8> {
        let now = Lifetime::new(0).not_after();
        let lifetime = Lifetime::init(now - 60, now + seconds);
        self.ask_with(join_at, honest().key_package_lifetime(lifetime))
    }
    /// One that has this queue.
    pub fn ask_queue(&self, join_at: u64, queue: TestQueue) -> Vec<u8> {
        self.ask_by(join_at, honest(), Some(named(queue)))
    }
    /// One whose leaf names this many extensions that nobody knows, at 2 B each. They are in every
    /// Welcome from then on.
    pub fn ask_wide(&self, join_at: u64, unknown: u16) -> Vec<u8> {
        let mut known = vec![
            ExtensionType::Unknown(CONTEXT_EXTENSION),
            ExtensionType::Unknown(LEAF_EXTENSION),
            ExtensionType::LastResort,
        ];
        known.extend((0..unknown).map(|n| ExtensionType::Unknown(0x1000 + n)));
        let wide = Capabilities::new(None, None, Some(&known), None, None);
        self.ask_with(join_at, KeyPackage::builder().leaf_node_capabilities(wide))
    }
    /// One from an app that does not know what a group's state carries.
    pub fn ask_unable(&self, join_at: u64) -> Vec<u8> {
        let known = [
            ExtensionType::Unknown(LEAF_EXTENSION),
            ExtensionType::LastResort,
        ];
        let few = Capabilities::new(None, None, Some(&known), None, None);
        self.ask_with(join_at, KeyPackage::builder().leaf_node_capabilities(few))
    }
    fn ask_with(&self, join_at: u64, builder: KeyPackageBuilder) -> Vec<u8> {
        self.ask_by(join_at, builder, None)
    }
    fn ask_by(
        &self,
        join_at: u64,
        builder: KeyPackageBuilder,
        queue: Option<QueueRefBody>,
    ) -> Vec<u8> {
        let (signer, me) = (&self.signer, &self.credential);
        let key_package =
            mls::key_package_from(builder, &self.provider, signer, me, join_at).unwrap();
        let card =
            DeviceCard::sign(self.group, self.id(), join_at, queue, None, None, signer).unwrap();
        Entry::Join(DeviceJoin::sign(key_package, join_at, card, signer).unwrap()).encode()
    }
    /// A `Card` entry. Two with one `serial` differ in `push`.
    pub fn card(&self, serial: u64, push: &[u8]) -> Vec<u8> {
        let (id, push) = (self.id(), Some(push.to_vec()));
        let card = DeviceCard::sign(self.group, id, serial, None, push, None, &self.signer);
        Entry::Card(card.unwrap()).encode()
    }
    /// Makes a first state with the group's id and takes the device of a `DeviceJoin` entry in with
    /// a Commit: that one, its Welcome and what it says the state reflects.
    pub fn found(&self, join: &[u8], ids: &[ChangeId]) -> Vec<Vec<u8>> {
        let Entry::Join(join) = Entry::decode(self.group, join).unwrap() else {
            panic!("not a join")
        };
        let (group, signer) = (self.group, &self.signer);
        mls::create(&self.provider, signer, &self.credential, group, &[], 1).unwrap();
        let add = [join.key_package];
        let made = mls::commit(&self.provider, signer, group, &add, &[], ids, 0).unwrap();
        let hash = CommitHash(Sha256::digest(&made.commit).into());
        let first = CommitHash(group.0);
        let commit = Entry::Commit {
            parent: first,
            commit: made.commit,
            ids: ids.to_vec(),
        };
        let welcome = Entry::Welcome {
            commits: vec![(0, first), (made.epoch, hash)],
            welcome: made.welcome.unwrap(),
        };
        let reflected = reflected_entry(hash, 0, 1, ids.to_vec());
        vec![commit.encode(), welcome.encode(), reflected]
    }
    pub fn enter(&self, welcome: &[u8]) {
        let Entry::Welcome { welcome, .. } = Entry::decode(self.group, welcome).unwrap() else {
            panic!("not a welcome")
        };
        mls::join(&self.provider, &welcome, &|_, _| Ok(())).unwrap();
    }
    /// Goes along with a `Commit` entry.
    pub fn follow(&self, commit: &[u8]) {
        let Entry::Commit { commit, .. } = Entry::decode(self.group, commit).unwrap() else {
            panic!("not a commit")
        };
        let applied = mls::apply(&self.provider, self.group, &commit, &|_, _| Ok(()));
        assert!(matches!(applied, mls::Applied::Moved { .. }));
    }
    /// An `App` entry with a text that says of itself what it likes.
    pub fn seal(&self, id: MessageId, lamport: u64, body: &str) -> Vec<u8> {
        let message = ChatMessage {
            msg_id: id,
            lamport,
            prev_hash: [0; 32],
            sent_at_ms: 1,
            content: Content::Text { body: body.into() },
        };
        let group = self.group;
        Entry::App {
            epoch: mls::seen(&self.provider, group).unwrap().epoch,
            ciphertext: crate::mls::group::seal(&self.provider, &self.signer, &group.0, &message)
                .unwrap(),
        }
        .encode()
    }
}

/// The signed bytes of a change, without the entry around them.
pub fn change_bytes(change: &TestChange) -> Vec<u8> {
    match Entry::stored_fact(&change.entry).unwrap() {
        Fact::Change(change) => change.encode(),
        Fact::Record(_) | Fact::Revoke(_) => panic!("not a change"),
    }
}
/// The devices of the one person that signed these account records and revokes, and which of them count.
pub fn devices_by(facts: &[&TestChange]) -> (BTreeSet<InstallationId>, BTreeSet<ChangeId>) {
    let mut set = ChangeSet::new(ConversationId([0; 32]));
    for fact in facts {
        set.insert(Entry::stored_fact(&fact.entry).unwrap())
            .unwrap();
    }
    let listings = set.listings();
    let devices = listings.values().filter_map(|listing| listing.devices());
    let devices = devices.flatten().map(|d| d.installation_id).collect();
    (devices, listings.values().flat_map(Listing::ids).collect())
}
/// A Commit's entry with other ids in place of its own.
pub fn with_ids(group: GroupId, commit: &[u8], ids: Vec<ChangeId>) -> Vec<u8> {
    match Entry::decode(group, commit).unwrap() {
        Entry::Commit { parent, commit, .. } => Entry::Commit {
            parent,
            commit,
            ids,
        }
        .encode(),
        _ => panic!("not a commit"),
    }
}
/// A Commit's entry that names another parent.
pub fn with_parent(group: GroupId, commit: &[u8], parent: CommitHash) -> Vec<u8> {
    match Entry::decode(group, commit).unwrap() {
        Entry::Commit { commit, ids, .. } => Entry::Commit {
            parent,
            commit,
            ids,
        }
        .encode(),
        _ => panic!("not a commit"),
    }
}
/// A request that gives another time for itself, which its device did not sign.
pub fn with_join_at(group: GroupId, join: &[u8], join_at: u64) -> Vec<u8> {
    let Entry::Join(join) = Entry::decode(group, join).unwrap() else {
        panic!("not a join")
    };
    let signer = mls_signer(&derive_device(Secret32::from([1; 32])).unwrap());
    let join = DeviceJoin::sign(join.key_package, join_at, join.card, &signer);
    Entry::Join(join.unwrap()).encode()
}
/// A Welcome's entry with another list.
pub fn with_commits(group: GroupId, welcome: &[u8], commits: Vec<(u64, CommitHash)>) -> Vec<u8> {
    match Entry::decode(group, welcome).unwrap() {
        Entry::Welcome { welcome, .. } => Entry::Welcome { commits, welcome }.encode(),
        _ => panic!("not a welcome"),
    }
}
/// A `Reflected` that says it is another Commit's.
pub fn reflected_by(group: GroupId, reflected: &[u8], commit: CommitHash) -> Vec<u8> {
    match Entry::decode(group, reflected).unwrap() {
        Entry::Reflected {
            part, parts, ids, ..
        } => reflected_entry(commit, part, parts, ids),
        _ => panic!("not a reflected"),
    }
}
/// One part of what the state after `commit` is said to reflect.
pub fn reflected_entry(commit: CommitHash, part: u8, parts: u8, ids: Vec<ChangeId>) -> Vec<u8> {
    Entry::Reflected {
        commit,
        part,
        parts,
        ids,
    }
    .encode()
}
/// What Commits name a change or a record by. `None` for another entry.
pub fn fact_id(group: GroupId, entry: &[u8]) -> Option<ChangeId> {
    match Entry::decode(group, entry).unwrap() {
        Entry::Fact(fact) => Some(fact.id()),
        _ => None,
    }
}
/// Whether an entry is the change that founded a group.
pub fn is_found(group: GroupId, entry: &[u8]) -> bool {
    matches!(
        Entry::decode(group, entry).unwrap(),
        Entry::Fact(Fact::Change(change)) if matches!(change.body, ChangeBody::Found { .. })
    )
}
pub fn entry_hash(entry: &[u8]) -> EntryHash {
    Entry::hash(entry)
}
/// The MLS message of a text, a read position or a Commit, as a push carries it.
pub fn pushed_form(group: GroupId, entry: &[u8]) -> Vec<u8> {
    let (Entry::App { ciphertext, .. }
    | Entry::Commit {
        commit: ciphertext, ..
    }) = Entry::decode(group, entry).unwrap()
    else {
        panic!("no MLS message")
    };
    crate::mls::push_ct::strip_group_id(&ciphertext).unwrap()
}

macro_rules! answer {
    ($reply:expr, $kind:pat => $value:expr) => {
        match $reply {
            $kind => Ok($value),
            _ => unreachable!(),
        }
    };
}
impl Fixture {
    async fn group(&self, group: GroupId, op: GroupDbOp) -> R<GroupDbReply> {
        match self
            .message_op(super::super::store::MessageDbOp::Group(group, op))
            .await?
        {
            MessageDbReply::GroupDb(reply) => Ok(reply),
            _ => unreachable!(),
        }
    }
    async fn group_test(&self, group: GroupId, op: GroupTestOp) -> R<GroupTestReply> {
        answer!(self.group(group, GroupDbOp::Test(op)).await?, GroupDbReply::Test(reply) => reply)
    }
    pub async fn group_create(&self, title: &str, name: &str, wall: u64) -> R<GroupId> {
        let op = GroupDbOp::Create {
            title: title.into(),
            name: name.into(),
            invite: Vec::new(),
            wall,
        };
        answer!(self.group(ConversationId([0; 32]), op).await?, GroupDbReply::Created { group, .. } => group)
    }
    pub async fn group_take(
        &self,
        group: GroupId,
        from: DeviceId,
        entry: &[u8],
        wall: u64,
    ) -> R<Taken> {
        let op = GroupDbOp::Take {
            from,
            seq: None,
            entry: entry.to_vec(),
            wall,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Taken(taken) => taken)
    }
    /// Takes an entry that came by a queue, put in under the name of `from`.
    pub async fn group_take_queued(
        &self,
        group: GroupId,
        from: DeviceId,
        entry: &[u8],
        wall: u64,
    ) -> R<Taken> {
        let entry = entry.to_vec();
        let op = GroupDbOp::TakeQueued { from, entry, wall };
        answer!(self.group(group, op).await?, GroupDbReply::Taken(taken) => taken)
    }
    /// The entries that had to wait and can be taken now, with those names.
    pub async fn group_held(&self, group: GroupId) -> R<Vec<(DeviceId, Vec<u8>)>> {
        answer!(self.group(group, GroupDbOp::Held).await?, GroupDbReply::Held(held) => held)
    }
    /// Accepts an invite at any time, while the clock of the device stays right.
    pub async fn group_accept(&self, key: MessageKey, name: &str, now: u64, wall: u64) -> R<()> {
        let at = super::join::Times { now, wall };
        let name = name.into();
        let reach = Reach::default();
        let op = GroupDbOp::Accept {
            key,
            name,
            at,
            reach,
        };
        self.group(key.conversation, op).await.map(|_| ())
    }
    pub async fn group_settle(&self, group: GroupId, wall: u64) -> R<Taken> {
        answer!(self.group(group, GroupDbOp::Settle { wall }).await?, GroupDbReply::Taken(taken) => taken)
    }
    pub async fn group_commit(
        &self,
        group: GroupId,
        removals_only: bool,
        wall: u64,
    ) -> R<Option<MadeCommit>> {
        let why = if removals_only {
            CommitWhy::Removals
        } else {
            CommitWhy::Work
        };
        self.group_commit_for(group, why, wall).await
    }
    /// A Commit that gives this device's leaf new keys.
    pub async fn group_renew(&self, group: GroupId, wall: u64) -> R<Option<MadeCommit>> {
        self.group_commit_for(group, CommitWhy::Keys, wall).await
    }
    async fn group_commit_for(
        &self,
        group: GroupId,
        why: CommitWhy,
        wall: u64,
    ) -> R<Option<MadeCommit>> {
        let op = GroupDbOp::Commit {
            why,
            winner_here: false,
            wall,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Committed(made) => made)
    }
    pub async fn group_handed(
        &self,
        group: GroupId,
        hashes: &[EntryHash],
        by: DeviceId,
    ) -> R<Vec<MessageKey>> {
        let op = GroupDbOp::Handed {
            hashes: hashes.to_vec(),
            by,
            met: Met::Yes,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Handed(keys) => keys)
    }
    pub async fn group_status(&self, group: GroupId) -> R<GroupStatus> {
        answer!(self.group(group, GroupDbOp::Status).await?, GroupDbReply::Status(status) => *status)
    }
    pub async fn group_prune(&self, group: GroupId, wall: u64) -> R<()> {
        let op = GroupDbOp::Prune { last: true, wall };
        answer!(self.group(group, op).await?, GroupDbReply::Done | GroupDbReply::Stopped(_) => ())
    }
    /// All pages, for a device that follows every Commit.
    pub async fn group_facts(&self, group: GroupId, to: DeviceId) -> R<Vec<EntryHash>> {
        self.group_facts_since(group, to, i64::MAX as u64).await
    }
    pub async fn group_facts_since(
        &self,
        group: GroupId,
        to: DeviceId,
        epoch: u64,
    ) -> R<Vec<EntryHash>> {
        let mut all = Vec::new();
        loop {
            let op = GroupDbOp::Facts {
                to,
                skip: all.len() as u32,
                epoch,
            };
            let GroupDbReply::Facts { hashes, more } = self.group(group, op).await? else {
                unreachable!()
            };
            all.extend(hashes);
            if !more {
                return Ok(all);
            }
        }
    }
    /// The names of those who are out and of whom something is shown.
    pub async fn group_former(&self, group: GroupId) -> R<Vec<(PeerId, String)>> {
        let view = answer!(self.group(group, GroupDbOp::View { wall: 0 }).await?, GroupDbReply::View(view) => view)?;
        let former = view.former.into_iter();
        Ok(former.map(|person| (person.peer, person.name)).collect())
    }
    /// All pages.
    pub async fn group_heads(&self, group: GroupId, to: DeviceId) -> R<Vec<(u64, EntryHash)>> {
        let (mut all, mut after) = (Vec::new(), 0);
        loop {
            let op = GroupDbOp::Heads { to, after };
            let GroupDbReply::Heads { heads, next, more } = self.group(group, op).await? else {
                unreachable!()
            };
            all.extend(heads);
            after = next;
            if !more {
                return Ok(all);
            }
        }
    }
    pub async fn group_bodies(
        &self,
        group: GroupId,
        to: DeviceId,
        hashes: &[EntryHash],
    ) -> R<Vec<Vec<u8>>> {
        let op = GroupDbOp::Bodies {
            to,
            hashes: hashes.to_vec(),
        };
        answer!(self.group(group, op).await?, GroupDbReply::Bodies(bodies) => bodies)
    }
    pub async fn group_list(&self) -> R<Vec<GroupId>> {
        answer!(self.group(ConversationId([0; 32]), GroupDbOp::List { wall: 0 }).await?, GroupDbReply::Groups(groups, ..) => groups)
    }
    /// What another own device is told of the invites that are open.
    pub async fn group_offers(&self, wall: u64) -> R<Vec<OpenInvite>> {
        let told = BTreeSet::new();
        let op = GroupDbOp::Offers { told, wall };
        answer!(self.group(ConversationId(GLOBAL), op).await?, GroupDbReply::Offers(offers) => offers)
    }
    /// Whether an open invite of another own device was stored.
    pub async fn group_take_offer(&self, offer: OpenInvite, wall: u64) -> R<bool> {
        let offer = Box::new(offer);
        let op = GroupDbOp::TakeOffer { offer, wall };
        answer!(self.group(ConversationId(GLOBAL), op).await?, GroupDbReply::Offered(offered) => matches!(offered, Offered::Stored(_)))
    }
    pub async fn group_cursor(&self, group: GroupId, from: DeviceId) -> R<u64> {
        answer!(self.group(group, GroupDbOp::Cursor { from }).await?, GroupDbReply::Cursor(after) => after)
    }
    pub async fn group_missing(
        &self,
        group: GroupId,
        from: DeviceId,
        heads: &[(Option<u64>, EntryHash)],
    ) -> R<Vec<EntryHash>> {
        let heads = heads.to_vec();
        answer!(self.group(group, GroupDbOp::Missing { from, heads }).await?, GroupDbReply::Missing(hashes) => hashes)
    }
    pub async fn group_fetched(
        &self,
        group: GroupId,
        by: DeviceId,
        after: u64,
    ) -> R<Vec<MessageKey>> {
        answer!(self.group(group, GroupDbOp::Fetched { by, after, met: Met::Unknown }).await?, GroupDbReply::Handed(keys) => keys)
    }
    pub async fn group_shown(
        &self,
        group: GroupId,
        hashes: &[EntryHash],
        to: &[DeviceId],
    ) -> R<Vec<Vec<EntryHash>>> {
        let op = GroupDbOp::Shown {
            hashes: hashes.to_vec(),
            to: to.to_vec(),
        };
        answer!(self.group(group, op).await?, GroupDbReply::Shown(shown) => shown)
    }
    /// Its own texts wait again until another device has them.
    pub async fn group_queue_texts(&self, group: GroupId) -> R<()> {
        answer!(self.group_test(group, GroupTestOp::QueueTexts).await?, GroupTestReply::Known => ())
    }
    /// The version before left its own texts so when their branch lost.
    pub async fn group_lost_before(&self, group: GroupId) -> R<()> {
        answer!(self.group_test(group, GroupTestOp::LostBefore).await?, GroupTestReply::Known => ())
    }
    pub async fn group_plant(&self, group: GroupId, body: &[u8], waits: bool) -> R<EntryHash> {
        let body = body.to_vec();
        let hash = entry_hash(&body);
        let op = GroupTestOp::Plant { body, waits };
        answer!(self.group_test(group, op).await?, GroupTestReply::Known => hash)
    }
    pub async fn group_spoil(&self, group: GroupId) -> R<()> {
        answer!(self.group_test(group, GroupTestOp::Spoil).await?, GroupTestReply::Known => ())
    }
    /// Seals a text in the current state and stores it as an entry and a sent message.
    pub async fn group_seal(&self, group: GroupId, body: &str) -> R<EntryHash> {
        let content = Content::Text { body: body.into() };
        self.group_seal_content(group, content).await
    }
    /// The person writes this, and it waits to be sealed.
    pub async fn group_write(&self, group: GroupId, id: u8, body: &str) -> R<MessageKey> {
        let (id, body) = (MessageId([id; 16]), body.into());
        let (now, wall) = (2_000, 2_000);
        let op = GroupDbOp::Write {
            id,
            body,
            now,
            wall,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Written(view) => view.key)
    }
    /// Seals the first text that waits.
    pub async fn group_seal_next(&self, group: GroupId) -> R<Option<EntryHash>> {
        let op = GroupDbOp::Seal {
            due: super::texts::Due::Text,
            push: true,
            met: false,
            now: 2_000,
            wall: 2_000,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Sealed { entry, .. } => entry)
    }
    /// Seals that everything up to `lamport` was read here.
    pub async fn group_seal_read(&self, group: GroupId, lamport: u64) -> R<EntryHash> {
        let content = Content::GroupRead { lamport };
        self.group_seal_content(group, content).await
    }
    /// Seals a message of a kind that only a later version knows.
    pub async fn group_seal_unknown(&self, group: GroupId) -> R<EntryHash> {
        let (kind, data) = (99, vec![1]);
        let content = Content::Custom { kind, data };
        self.group_seal_content(group, content).await
    }
    /// Seals what no version can read.
    pub async fn group_seal_bytes(&self, group: GroupId) -> R<EntryHash> {
        let op = GroupTestOp::SealBytes(vec![0; 100]);
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry_hash(&entry))
    }
    /// Seals a read position that says it is a text.
    pub async fn group_seal_misnamed_read(&self, group: GroupId, lamport: u64) -> R<EntryHash> {
        let content = Content::GroupRead { lamport };
        self.group_seal_as_text(group, content).await
    }
    /// Seals a text that not even its sender keeps.
    pub async fn group_seal_only(&self, group: GroupId, body: &str) -> R<EntryHash> {
        let content = Content::Text { body: body.into() };
        self.group_seal_as_text(group, content).await
    }
    async fn group_seal_as_text(&self, group: GroupId, content: Content) -> R<EntryHash> {
        let message = ChatMessage {
            msg_id: MessageId([9; 16]),
            lamport: 1,
            prev_hash: [0; 32],
            sent_at_ms: 1,
            content,
        };
        let op = GroupTestOp::SealBytes(message.encode_padded().unwrap().to_vec());
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry_hash(&entry))
    }
    async fn group_seal_content(&self, group: GroupId, content: Content) -> R<EntryHash> {
        let op = GroupTestOp::Seal { content };
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry_hash(&entry))
    }
    pub async fn group_know(&self, group: GroupId, changes: &[Vec<u8>]) -> R<()> {
        let op = GroupTestOp::Know(changes.to_vec());
        answer!(self.group_test(group, op).await?, GroupTestReply::Known => ())
    }
    /// A `DeviceJoin` entry with a newer `join_at` than any before.
    pub async fn group_ask(&self, group: GroupId, wall: u64) -> R<Vec<u8>> {
        let op = GroupTestOp::Ask { wall, queue: None };
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry)
    }
    /// The same by a device that has this queue.
    pub async fn group_ask_with(&self, group: GroupId, wall: u64, queue: TestQueue) -> R<Vec<u8>> {
        let queue = Some(queue);
        let op = GroupTestOp::Ask { wall, queue };
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry)
    }
    /// A `Card` entry of this device that names its home relay.
    pub async fn group_card(&self, group: GroupId, serial: u64, relay: &str) -> R<Vec<u8>> {
        let op = GroupTestOp::Card {
            serial,
            relay: Some(relay.into()),
            queue: None,
            push: None,
        };
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry)
    }
    /// The same with this queue.
    pub async fn group_queue_card(
        &self,
        group: GroupId,
        serial: u64,
        queue: TestQueue,
    ) -> R<Vec<u8>> {
        let op = GroupTestOp::Card {
            serial,
            relay: None,
            queue: Some(queue),
            push: None,
        };
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry)
    }
    /// The same with any bytes as this device's push handle.
    pub async fn group_push_card(&self, group: GroupId, serial: u64, push: &[u8]) -> R<Vec<u8>> {
        let op = GroupTestOp::Card {
            serial,
            relay: None,
            queue: None,
            push: Some(push.into()),
        };
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry)
    }
    pub async fn group_queues(&self, group: GroupId) -> R<QueueLook> {
        answer!(self.group_test(group, GroupTestOp::Queues).await?, GroupTestReply::Queues(look) => look)
    }
    pub async fn group_state_file(&self, group: GroupId) -> R<Vec<u8>> {
        answer!(self.group_test(group, GroupTestOp::StateFile).await?, GroupTestReply::Entry(file) => file)
    }
    /// Makes a queue of this device for the group, if it has none.
    pub async fn group_new_queue(&self, group: GroupId) -> R<()> {
        answer!(self.group_test(group, GroupTestOp::NewQueue).await?, GroupTestReply::Known => ())
    }
    /// The queue is whole since longer than this device believes.
    pub async fn group_whole_ago(&self, group: GroupId, ms: u64) -> R<()> {
        answer!(self.group_test(group, GroupTestOp::WholeAgo(ms)).await?, GroupTestReply::Known => ())
    }
    /// What becomes of that queue now.
    pub async fn group_own_queue(&self, group: GroupId, read: bool, now: u64) -> R<OwnQueue> {
        let op = GroupDbOp::OwnCard {
            reach: Reach::default(),
            read,
            now,
            wall: now,
        };
        answer!(self.group(group, op).await?, GroupDbReply::OwnCard { queue, .. } => queue)
    }
    /// Sets the budget as it was at `at`, in the scheduler's time.
    pub async fn group_set_budget(&self, tokens: u64, at: u64) -> R<()> {
        let op = GroupTestOp::Budget(tokens, at);
        answer!(self.group_test(ConversationId(GLOBAL), op).await?, GroupTestReply::Known => ())
    }
    /// The next items for a queue server: how many entries each stands for, its bytes and its queue; and
    /// when to look for more.
    pub async fn group_to_queue(
        &self,
        group: GroupId,
        near: &[DeviceId],
        server: &str,
        (now, first): (u64, bool),
    ) -> R<(Vec<QueuedLook>, Option<u64>)> {
        let op = GroupDbOp::ToQueue {
            near: near.to_vec(),
            server: server.into(),
            now,
            first,
        };
        let found = answer!(self.group(group, op).await?, GroupDbReply::ToQueue(found) => found)?;
        let items = found.items.into_iter().map(|item| QueuedLook {
            rows: item.rows,
            queue: item.queue_id,
            ct: item.ct,
        });
        Ok((items.collect(), found.next))
    }
    pub async fn group_rename(&self, group: GroupId, title: &str, wall: u64) -> R<()> {
        let title = title.into();
        self.group(group, GroupDbOp::Rename { title, wall }).await?;
        Ok(())
    }
    /// The queue server took these rows of `group_to_queue`, or its queues were `limited`, `gone` or full.
    pub async fn group_queue_said(
        &self,
        group: GroupId,
        rows: &[u64],
        said: QueueSaid,
        back: u64,
        now: u64,
    ) -> R<Vec<MessageKey>> {
        let why = match said {
            QueueSaid::Ok => None,
            QueueSaid::Limited => Some(NotTaken::Limited),
            QueueSaid::Gone => Some(NotTaken::Gone),
            QueueSaid::Full => Some(NotTaken::Refused),
        };
        let not = why
            .into_iter()
            .flat_map(|why| rows.iter().map(move |n| (*n, why)));
        let op = GroupDbOp::Queued {
            taken: if why.is_none() {
                rows.to_vec()
            } else {
                Vec::new()
            },
            not: not.collect(),
            back,
            met: Met::Unknown,
            now,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Handed(sent) => sent)
    }
    /// Commits what it is told, valid or not. `add` holds `DeviceJoin` entries.
    pub async fn group_make(
        &self,
        group: GroupId,
        on: Option<CommitHash>,
        add: &[Vec<u8>],
        remove: &[DeviceId],
        ids: &[ChangeId],
        wall: u64,
    ) -> R<MadeCommit> {
        let op = GroupTestOp::Make {
            on,
            add: add.to_vec(),
            remove: remove.to_vec(),
            ids: ids.to_vec(),
            wall,
        };
        answer!(self.group_test(group, op).await?, GroupTestReply::Made(made) => made)
    }
    pub async fn group_forget(&self, group: GroupId, device: DeviceId) -> R<()> {
        let op = GroupTestOp::Forget(device);
        answer!(self.group_test(group, op).await?, GroupTestReply::Known => ())
    }
    /// The bytes of a `StateInfo` that this device signed, true or not.
    pub async fn group_claim(&self, group: GroupId, commits: Vec<(u64, CommitHash)>) -> R<Vec<u8>> {
        let op = GroupTestOp::Claim(commits);
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(info) => info)
    }
    pub async fn group_info(&self, group: GroupId, to: DeviceId) -> R<Option<Vec<u8>>> {
        answer!(self.group(group, GroupDbOp::Info { to }).await?, GroupDbReply::Info(info) => info.map(|info| info.encode()))
    }
    /// `now` is the scheduler's time.
    pub async fn group_judge(
        &self,
        group: GroupId,
        from: DeviceId,
        info: &[u8],
        now: u64,
    ) -> R<Judged> {
        let info = Box::new(StateInfo::decode(info)?);
        let op = GroupDbOp::Judge { from, info, now };
        answer!(self.group(group, op).await?, GroupDbReply::Judged(judged) => judged)
    }
    /// The requests that it made.
    pub async fn group_ask_in(&self, group: GroupId, now: u64, wall: u64) -> R<Vec<EntryHash>> {
        let at = super::join::Times { now, wall };
        let op = GroupDbOp::AskIn {
            linked: true,
            at,
            reach: Reach::default(),
        };
        match self.group(group, op).await? {
            GroupDbReply::Mended(news) => Ok(news.entries),
            GroupDbReply::Later(_) => Ok(Vec::new()),
            _ => unreachable!(),
        }
    }
    pub async fn group_lose_keys(&self, group: GroupId) -> R<()> {
        answer!(self.group_test(group, GroupTestOp::LoseKeys).await?, GroupTestReply::Known => ())
    }
    /// Any of the entries that this device cannot open.
    pub async fn group_any_unopened(&self, group: GroupId) -> R<Option<EntryHash>> {
        let op = GroupDbOp::Unopened {
            from: self.group_device().await?,
            after: 0,
            to: i64::MAX as u64,
            any: true,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Missed(entry) => entry.map(|entry| entry.1))
    }
    /// What this device gives `to` as the text of an entry.
    pub async fn group_plain(
        &self,
        group: GroupId,
        to: DeviceId,
        hash: EntryHash,
    ) -> R<Option<PlainRecord>> {
        let op = GroupDbOp::Plain { to, hash };
        answer!(self.group(group, op).await?, GroupDbReply::Plain(carried) => match carried {
            Carried::Text(record) => Some(record),
            Carried::NoText | Carried::Unknown => None,
        })
    }
    pub async fn group_take_plain(
        &self,
        group: GroupId,
        from: DeviceId,
        hash: EntryHash,
        record: PlainRecord,
        wall: u64,
    ) -> R<()> {
        let op = GroupDbOp::TakePlain {
            from,
            hash,
            record: Some(Box::new(record)),
            wall,
        };
        self.group(group, op).await.map(|_| ())
    }
    pub async fn group_look(&self, group: GroupId) -> R<GroupLook> {
        answer!(self.group_test(group, GroupTestOp::Look).await?, GroupTestReply::Look(look) => *look)
    }
    /// Writes the phase as it is in the row: 1 leaving, 2 out.
    pub async fn group_phase(&self, group: GroupId, phase: u8) -> R<()> {
        let op = GroupTestOp::Phase(phase);
        answer!(self.group_test(group, op).await?, GroupTestReply::Known => ())
    }
    pub async fn group_wait_until(&self, group: GroupId, at: u64) -> R<()> {
        let op = GroupTestOp::WaitUntil(at);
        answer!(self.group_test(group, op).await?, GroupTestReply::Known => ())
    }
    pub async fn group_age_loss(&self, group: GroupId, ms: u64) -> R<()> {
        let op = GroupTestOp::AgeLoss(ms);
        answer!(self.group_test(group, op).await?, GroupTestReply::Known => ())
    }
    /// Stands for all MLS rows of this conversation, or with a zero id of the device's own keys.
    pub async fn group_keys(&self, scope: ConversationId) -> R<[u8; 32]> {
        answer!(self.group_test(scope, GroupTestOp::Keys).await?, GroupTestReply::Keys(keys) => keys)
    }
    /// The ciphertext of an invite's message in the 1:1 conversation `direct`, whatever `invite`
    /// is. The message's id comes from `at` alone.
    pub async fn group_seal_invite(
        &self,
        direct: ConversationId,
        invite: &TestChange,
        title: &str,
        at: u64,
    ) -> R<Vec<u8>> {
        let content = Content::GroupInvite {
            invite: change_bytes(invite),
            title: title.into(),
            names: Vec::new(),
            count: 1,
        };
        self.seal_content(direct, content, at).await
    }
    /// The same of an answer. `join` is a `DeviceJoin` entry.
    pub async fn group_seal_answer(
        &self,
        direct: ConversationId,
        group: GroupId,
        changes: &[&TestChange],
        record: &TestChange,
        join: Option<&[u8]>,
        at: u64,
    ) -> R<Vec<u8>> {
        let fact = |change: &TestChange| Entry::stored_fact(&change.entry).unwrap().encode();
        // The third field of the entry. `Entry::decode` would not read one of another group.
        let inner = |join| {
            let mut d = minicbor::Decoder::new(join);
            d.array().unwrap();
            d.u8().unwrap();
            d.u8().unwrap();
            d.bytes().unwrap().to_vec()
        };
        let content = Content::GroupAnswer {
            group,
            changes: changes.iter().map(|change| fact(change)).collect(),
            record: fact(record),
            join: join.map(inner),
        };
        self.seal_content(direct, content, at).await
    }
    async fn seal_content(&self, direct: ConversationId, content: Content, at: u64) -> R<Vec<u8>> {
        let op = super::super::store::MessageDbOp::SealRouting(direct, content, at);
        answer!(self.message_op(op).await?, MessageDbReply::Ciphertext(sealed) => sealed)
    }
    /// The group write after this many others fails, once. Returns what was left of the last such
    /// order, `None` when its failure happened.
    pub async fn group_fail_in(&self, writes: Option<u32>) -> R<Option<u32>> {
        let writes = writes.map(|writes| (writes, ErrorCode::StorageUncertain));
        self.fail_in(writes).await
    }
    /// The next group write finds the disk full, once.
    pub async fn group_full_once(&self) -> R<()> {
        self.fail_in(Some((0, ErrorCode::StorageFull))).await?;
        Ok(())
    }
    async fn fail_in(&self, writes: Option<(u32, ErrorCode)>) -> R<Option<u32>> {
        let op = GroupTestOp::FailIn(writes);
        answer!(self.group_test(ConversationId([0; 32]), op).await?, GroupTestReply::Left(left) => left)
    }
}

/// Gives `to` everything of the group that `from` has for it, as one sync does: the facts, then the
/// other entries in the giver's order, and once more the facts if something waits. Returns what each new
/// entry changed.
pub async fn carry(group: GroupId, from: &Fixture, to: &Fixture, wall: u64) -> R<Vec<Taken>> {
    let mut all = carry_once(group, from, to, wall).await?;
    if all.iter().any(|taken| !taken.changes.is_empty()) {
        all.extend(carry_once(group, from, to, wall).await?);
    }
    Ok(all)
}
async fn carry_once(group: GroupId, from: &Fixture, to: &Fixture, wall: u64) -> R<Vec<Taken>> {
    let (giver, taker) = (from.group_device().await?, to.group_device().await?);
    let commits = to.group_status(group).await?.tip.commits;
    let at = commits.last().map_or(0, |commit| commit.0);
    let facts = from
        .group_facts_since(group, taker, at.saturating_sub(KEEP_BACK))
        .await?;
    let mut hashes: Vec<_> = facts.into_iter().map(|hash| (None, hash)).collect();
    let heads = from.group_heads(group, taker).await?;
    hashes.extend(heads.into_iter().map(|(seq, hash)| (Some(seq), hash)));
    let mut all = Vec::new();
    for (seq, hash) in hashes {
        for entry in from.group_bodies(group, taker, &[hash]).await? {
            let op = GroupDbOp::Take {
                from: giver,
                seq,
                entry,
                wall,
            };
            let GroupDbReply::Taken(taken) = to.group(group, op).await? else {
                unreachable!()
            };
            if taken.fresh {
                all.push(taken);
            }
        }
    }
    Ok(all)
}

impl Fixture {
    pub async fn group_device(&self) -> R<DeviceId> {
        let stored = self.handle.load_account().await?.ok_or_else(corrupt)?;
        let peer = self.messages().await?.local_peer();
        Ok(DeviceId {
            installation: InstallationId(stored.installation),
            peer,
        })
    }
}

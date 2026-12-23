//! Test hooks of the group store: what a member device can do that no operation of the app does,
//! and a look at the rows.
use super::super::store::{MessageDbReply, integer, uint};
use super::super::types::{ConversationId, MessageId, MessageKey};
use super::*;
use crate::ErrorCode;
use crate::account::storage::StoredPlaintext;
use crate::account::storage::migration_fixtures::group_account;
use crate::account::{AccountKeys, InstallationId, PeerId, Secret32, derive_device};
use crate::group::card::{DeviceCard, DeviceJoin};
use crate::group::change::{Change, ChangeBody};
use crate::group::wire::Entry;
use crate::group::{StayId, mls};
use crate::mls::kv::KvStore;
use crate::mls::payload::{ChatMessage, Content};
use crate::storage_fixture::Fixture;
use std::cell::Cell;

/// Rows of no group.
const GLOBAL: [u8; 32] = [0; 32];

thread_local! {
    /// Writes left before one fails, on the storage writer's thread.
    static FAIL_IN: Cell<Option<u32>> = const { Cell::new(None) };
}
pub(super) fn count_write() -> R<()> {
    match FAIL_IN.get() {
        Some(0) => {
            FAIL_IN.set(None);
            Err(CoreError::new(
                ErrorCode::StorageUncertain,
                "fixture_write_failed",
            ))
        }
        left => {
            FAIL_IN.set(left.map(|left| left - 1));
            Ok(())
        }
    }
}

pub(crate) enum GroupTestOp {
    /// Asks for a leaf with a new KeyPackage, in a group this device may not have yet.
    Ask {
        wall: u64,
    },
    Seal {
        body: String,
    },
    /// Commits on the kept state `on`, or on the current one, without planning or checking it.
    /// `add` holds `DeviceJoin` entries.
    Make {
        on: Option<CommitHash>,
        add: Vec<Vec<u8>>,
        remove: Vec<DeviceId>,
        ids: Vec<ChangeId>,
        wall: u64,
    },
    Look,
    /// The write after this many others fails, once.
    FailIn(Option<u32>),
}
pub(crate) enum GroupTestReply {
    Entry(Vec<u8>),
    Made(MadeCommit),
    Look(Box<GroupLook>),
    /// Writes that were left before the failure, if it has not happened.
    Left(Option<u32>),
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
    /// Kind (as in `message.kind`), body and whether it counts as unread, by lamport.
    pub messages: Vec<(u8, String, bool)>,
    pub unread: u64,
    pub changes: usize,
    pub cards: usize,
    pub joins: usize,
    /// How far this device has taken each other device's entries.
    pub cursors: Vec<u64>,
    /// Rows of 1:1 work, which a group never makes.
    pub direct: usize,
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
        GroupTestOp::Ask { wall } => {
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
            let card = DeviceCard::sign(group, me, join_at, None, None, None, &signer)?;
            let join = DeviceJoin::sign(key_package, join_at, card, &signer)?;
            GroupTestReply::Entry(Entry::Join(join).encode())
        }
        GroupTestOp::Seal { body } => {
            let g = Group::load(tx, group, local, me)?;
            GroupTestReply::Entry(seal(&g, body)?)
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
        GroupTestOp::Look => GroupTestReply::Look(Box::new(look(tx, group)?)),
        GroupTestOp::FailIn(writes) => GroupTestReply::Left(FAIL_IN.replace(writes)),
    }))
}

/// Seals a text in the current state, as an entry and a sent message.
fn seal(g: &Group<'_>, body: String) -> R<Vec<u8>> {
    let state = states::held(g)?
        .into_iter()
        .find(|state| state.current)
        .ok_or_else(corrupt)?;
    let (signer, _) = super::super::mls_group::signer_of(g.local);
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
        content: Content::Text { body: body.clone() },
    };
    let provider = states::open(g, &state)?;
    let ciphertext = crate::mls::group::seal(&provider, &signer, &g.id.0, &message)?;
    g.flush(&provider)?;
    let entry = Entry::App {
        epoch: state.epoch,
        ciphertext,
    }
    .encode();
    let hash = entries::keep(g, &entry, 1, Some(g.me), 1)?;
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
        "INSERT INTO group_text VALUES(?1,?2,?3,?4,0)",
        params![
            g.id.0.as_slice(),
            msg_id.0.as_slice(),
            hash.0.as_slice(),
            state.hash.0.as_slice()
        ],
    )?;
    Ok(entry)
}

fn look(tx: &Transaction<'_>, group: GroupId) -> R<GroupLook> {
    let id = params![group.0.as_slice()];
    let count = |table: &str| -> R<usize> {
        let sql = format!("SELECT count(*) FROM {table} WHERE conversation=?1");
        Ok(one(tx, &sql, params![group.0.as_slice()], |r| uint(r, 0))?.unwrap_or(0) as usize)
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
        messages: rows(
            tx,
            "SELECT kind,body,outgoing=0 AND seen_local=0 FROM message WHERE conversation=?1 ORDER BY lamport,msg_id",
            id,
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?,
        unread: one(tx, "SELECT unread FROM conversation WHERE id=?1", id, |r| {
            uint(r, 0)
        })?
        .unwrap_or(0),
        changes: count("group_change")?,
        cards: count("group_card")?,
        joins: count("group_join")?,
        cursors: rows(
            tx,
            "SELECT after_seq FROM group_cursor WHERE conversation=?1 ORDER BY peer,installation",
            id,
            |r| uint(r, 0),
        )?,
        direct: count("outbox")? + count("receipt_job")?,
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
    /// An invite that nobody accepted.
    pub fn invite(&self, group: GroupId, to: PeerId) -> TestChange {
        let invite = ChangeBody::Invite {
            by: StayId(group.0),
            to,
            random: [1; 16],
            lifts: Vec::new(),
            expires_at_ms: 1,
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
    pub fn leave(&self, group: GroupId, stay: StayId) -> TestChange {
        self.sign(group, ChangeBody::Leave { stays: vec![stay] })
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
pub fn entry_hash(entry: &[u8]) -> EntryHash {
    Entry::hash(entry)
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
            wall,
        };
        answer!(self.group(ConversationId([0; 32]), op).await?, GroupDbReply::Created(group) => group)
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
    pub async fn group_settle(&self, group: GroupId, wall: u64) -> R<Taken> {
        answer!(self.group(group, GroupDbOp::Settle { wall }).await?, GroupDbReply::Taken(taken) => taken)
    }
    pub async fn group_commit(
        &self,
        group: GroupId,
        removals_only: bool,
        wall: u64,
    ) -> R<Option<MadeCommit>> {
        let op = GroupDbOp::Commit {
            removals_only,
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
            wall: 0,
        };
        answer!(self.group(group, op).await?, GroupDbReply::Handed(keys) => keys)
    }
    pub async fn group_status(&self, group: GroupId) -> R<GroupStatus> {
        answer!(self.group(group, GroupDbOp::Status).await?, GroupDbReply::Status(status) => *status)
    }
    pub async fn group_prune(&self, group: GroupId, wall: u64) -> R<()> {
        answer!(self.group(group, GroupDbOp::Prune { wall }).await?, GroupDbReply::Done => ())
    }
    /// All pages.
    pub async fn group_facts(&self, group: GroupId, to: DeviceId) -> R<Vec<EntryHash>> {
        let mut all = Vec::new();
        loop {
            let op = GroupDbOp::Facts {
                to,
                skip: all.len() as u32,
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
    /// Seals a text in the current state and stores it as an entry and a sent message.
    pub async fn group_seal(&self, group: GroupId, body: &str) -> R<EntryHash> {
        let op = GroupTestOp::Seal { body: body.into() };
        answer!(self.group_test(group, op).await?, GroupTestReply::Entry(entry) => entry_hash(&entry))
    }
    /// A `DeviceJoin` entry with a newer `join_at` than any before.
    pub async fn group_ask(&self, group: GroupId, wall: u64) -> R<Vec<u8>> {
        answer!(self.group_test(group, GroupTestOp::Ask { wall }).await?, GroupTestReply::Entry(entry) => entry)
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
    pub async fn group_look(&self, group: GroupId) -> R<GroupLook> {
        answer!(self.group_test(group, GroupTestOp::Look).await?, GroupTestReply::Look(look) => *look)
    }
    /// The group write after this many others fails, once. Returns what was left of the last such
    /// order, `None` when its failure happened.
    pub async fn group_fail_in(&self, writes: Option<u32>) -> R<Option<u32>> {
        let op = GroupTestOp::FailIn(writes);
        answer!(self.group_test(ConversationId([0; 32]), op).await?, GroupTestReply::Left(left) => left)
    }
}

/// Gives `to` everything of the group that `from` has for it, as one sync does: the facts, then the
/// other entries in the giver's order. Returns what each new entry changed.
pub async fn carry(group: GroupId, from: &Fixture, to: &Fixture, wall: u64) -> R<Vec<Taken>> {
    let (giver, taker) = (from.group_device().await?, to.group_device().await?);
    let facts = from.group_facts(group, taker).await?;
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

//! What the devices of a group exchange: the entries they all keep, and frame kind 19, which
//! brings them to each other.
//!
//! An entry is the canonical CBOR `[1, kind, ...]`, known by the SHA-256 of these bytes. It fits
//! one frame together with that frame's head.
//!
//! A frame's inner body is `[1, op, ...]`, decoded by the rules of `mailbox::wire` and within the
//! same limit. Requests use ops 0-9 and replies ops 16-25, so a request can never be read as a
//! reply. A frame carries entries as bytes: a bad one does not spoil the others.
use std::fmt;

use minicbor::{Decoder, Encoder};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::card::{
    DeviceCard, DeviceJoin, StateInfo, list, put_commits, put_device, put_devices, take_commits,
    take_device, take_devices,
};
use super::change::{Fact, put_ids};
use super::{
    ChangeId, CommitHash, DeviceId, EntryHash, FRAME_KIND, GroupId, MAX_CHANGE_BYTES, MAX_HELLOS,
    MAX_OFFERS, MAX_ONLINE, MAX_PAGE, MAX_PEOPLE, MAX_REFLECTED, R, invalid,
};
use crate::mailbox::wire::{
    PlainRecord, array, blob, conversation, finish, fixed, int, open, put_record, start,
    take_record,
};
use crate::message::types::MessageId;
use crate::mls::payload::invite_fits;
use crate::mls::wire::MAX_INNER;

/// Longest head of the byte string that holds an entry in a frame.
pub(crate) const ENTRY_HEAD: usize = 3;
/// What is left for entries in a `Put`, `[1, op, group, [entry, ...]]`. A `Bodies` answer has
/// more room.
pub(crate) const ROOM: usize = MAX_INNER - (3 + 34 + 3);
/// Longest entry.
pub(crate) const MAX_ENTRY: usize = ROOM - ENTRY_HEAD;
/// `MyGroup.phase`: 0 a member, 1 leaving, 2 left.
const MAX_PHASE: u8 = 2;

const FACT: u64 = 1;
const APP: u64 = 2;
const COMMIT: u64 = 3;
const WELCOME: u64 = 4;
const REFLECTED: u64 = 5;
const JOIN: u64 = 6;
const CARD: u64 = 7;

const OP_HELLO: u64 = 0;
const OP_MY_GROUPS: u64 = 1;
const OP_FACTS: u64 = 2;
const OP_HEADS: u64 = 3;
const OP_BODIES: u64 = 4;
const OP_PUT: u64 = 5;
const OP_NEWS: u64 = 6;
const OP_STATE_INFO: u64 = 7;
const OP_PLAIN: u64 = 8;
const OP_OFFERS: u64 = 9;
const RE_OK: u64 = 16;
const RE_HELLO: u64 = 17;
const RE_FACTS: u64 = 19;
const RE_HEADS: u64 = 20;
const RE_BODIES: u64 = 21;
const RE_STATE_INFO: u64 = 22;
const RE_PLAIN: u64 = 23;
const RE_BUSY: u64 = 24;
const RE_REFUSED: u64 = 25;

#[derive(Clone)]
pub enum Entry {
    Fact(Fact),
    /// An MLS application message.
    App {
        epoch: u64,
        ciphertext: Vec<u8>,
    },
    Commit {
        parent: CommitHash,
        commit: Vec<u8>,
        /// What the new state reflects and its parent does not.
        ids: Vec<ChangeId>,
    },
    Welcome {
        /// `Tip.commits` of the state it leads to. The last one is the Commit that made this
        /// Welcome, which the reader checks.
        commits: Vec<(u64, CommitHash)>,
        welcome: Vec<u8>,
    },
    /// Everything the state after `commit` reflects, in `parts` entries counted from 0.
    Reflected {
        commit: CommitHash,
        part: u8,
        parts: u8,
        ids: Vec<ChangeId>,
    },
    /// Not verified yet, and neither is a `Card`: see `card`.
    Join(DeviceJoin),
    Card(DeviceCard),
}

fn ids(d: &mut Decoder<'_>) -> R<Vec<ChangeId>> {
    list(d, MAX_REFLECTED, |d| Ok(ChangeId(fixed(d)?)))
}
fn put_hashes(e: &mut Encoder<Vec<u8>>, hashes: &[EntryHash]) {
    put_ids(e, hashes.iter().map(|hash| &hash.0));
}
fn hashes(d: &mut Decoder<'_>) -> R<Vec<EntryHash>> {
    list(d, MAX_PAGE, |d| Ok(EntryHash(fixed(d)?)))
}
fn put_bodies(e: &mut Encoder<Vec<u8>>, entries: &[Vec<u8>]) {
    e.array(entries.len() as u64).unwrap();
    for entry in entries {
        e.bytes(entry).unwrap();
    }
}
fn bodies(d: &mut Decoder<'_>) -> R<Vec<Vec<u8>>> {
    list(d, MAX_PAGE, |d| blob(d, MAX_ENTRY))
}
fn small(d: &mut Decoder<'_>) -> R<u8> {
    int(d)?.try_into().map_err(|_| invalid())
}
fn flag(d: &mut Decoder<'_>) -> R<bool> {
    d.bool().map_err(|_| invalid())
}
fn nested<'b>(d: &mut Decoder<'b>) -> R<&'b [u8]> {
    d.bytes().map_err(|_| invalid())
}

impl Entry {
    /// The `Reflected` entries of the state after `commit`, which reflects `ids`.
    pub fn reflected(commit: CommitHash, ids: &[ChangeId]) -> R<Vec<Entry>> {
        let chunks = ids.chunks(MAX_REFLECTED);
        let parts = u8::try_from(chunks.len()).map_err(|_| invalid())?;
        let entry = |(part, ids): (u8, &[ChangeId])| Self::Reflected {
            commit,
            part,
            parts,
            ids: ids.to_vec(),
        };
        Ok((0..parts).zip(chunks).map(entry).collect())
    }

    pub fn hash(bytes: &[u8]) -> EntryHash {
        EntryHash(Sha256::digest(bytes).into())
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut e;
        match self {
            Self::Fact(fact) => {
                e = start(3, FACT);
                e.bytes(&fact.encode()).unwrap();
            }
            Self::App { epoch, ciphertext } => {
                e = start(4, APP);
                e.u64(*epoch).unwrap().bytes(ciphertext).unwrap();
            }
            Self::Commit {
                parent,
                commit,
                ids,
            } => {
                e = start(5, COMMIT);
                e.bytes(&parent.0).unwrap().bytes(commit).unwrap();
                put_ids(&mut e, ids.iter().map(|id| &id.0));
            }
            Self::Welcome { commits, welcome } => {
                e = start(4, WELCOME);
                put_commits(&mut e, commits);
                e.bytes(welcome).unwrap();
            }
            Self::Reflected {
                commit,
                part,
                parts,
                ids,
            } => {
                e = start(6, REFLECTED);
                e.bytes(&commit.0).unwrap();
                e.u8(*part).unwrap().u8(*parts).unwrap();
                put_ids(&mut e, ids.iter().map(|id| &id.0));
            }
            Self::Join(join) => {
                e = start(3, JOIN);
                e.bytes(&join.encode()).unwrap();
            }
            Self::Card(card) => {
                e = start(3, CARD);
                e.bytes(&card.encode()).unwrap();
            }
        }
        e.into_writer()
    }

    /// Reads a `Fact` entry that this device stored (see `Fact::stored`).
    pub fn stored_fact(bytes: &[u8]) -> R<Fact> {
        let (mut d, _, _) = open(bytes)?;
        Fact::stored(nested(&mut d)?)
    }

    /// Reads an entry of `group`. One that names another group is refused. An `App`, a `Commit`
    /// and a `Reflected` do not name theirs.
    pub fn decode(group: GroupId, bytes: &[u8]) -> R<Entry> {
        if bytes.len() > MAX_ENTRY {
            return Err(invalid());
        }
        let (mut d, fields, kind) = open(bytes)?;
        let mut theirs = group;
        let entry = match (kind, fields) {
            (FACT, 3) => {
                let fact = Fact::decode(nested(&mut d)?)?;
                if let Fact::Change(change) = &fact {
                    theirs = change.group;
                }
                Self::Fact(fact)
            }
            (APP, 4) => Self::App {
                epoch: int(&mut d)?,
                ciphertext: blob(&mut d, MAX_ENTRY)?,
            },
            (COMMIT, 5) => Self::Commit {
                parent: CommitHash(fixed(&mut d)?),
                commit: blob(&mut d, MAX_ENTRY)?,
                ids: ids(&mut d)?,
            },
            (WELCOME, 4) => Self::Welcome {
                commits: take_commits(&mut d, group)?,
                welcome: blob(&mut d, MAX_ENTRY)?,
            },
            (REFLECTED, 6) => {
                let commit = CommitHash(fixed(&mut d)?);
                let (part, parts) = (small(&mut d)?, small(&mut d)?);
                let ids = ids(&mut d)?;
                if part >= parts || ids.is_empty() {
                    return Err(invalid());
                }
                Self::Reflected {
                    commit,
                    part,
                    parts,
                    ids,
                }
            }
            (JOIN, 3) => {
                let join = DeviceJoin::decode(nested(&mut d)?)?;
                theirs = join.card.group;
                Self::Join(join)
            }
            (CARD, 3) => {
                let card = DeviceCard::decode(nested(&mut d)?)?;
                theirs = card.group;
                Self::Card(card)
            }
            _ => return Err(invalid()),
        };
        if theirs != group || entry.encode() != bytes {
            return Err(invalid());
        }
        Ok(entry)
    }
}

impl fmt::Debug for Entry {
    /// Never prints ids, names or bodies.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Fact(_) => "Fact",
            Self::App { .. } => "App",
            Self::Commit { .. } => "Commit",
            Self::Welcome { .. } => "Welcome",
            Self::Reflected { .. } => "Reflected",
            Self::Join(_) => "Join",
            Self::Card(_) => "Card",
        })
    }
}

/// The first of `entries`, as many as one `Put` or one `Bodies` answer carries.
pub fn one_frame(entries: impl IntoIterator<Item = Vec<u8>>) -> Vec<Vec<u8>> {
    let mut used = 0;
    let fits = |entry: &Vec<u8>| {
        used += ENTRY_HEAD + entry.len();
        used <= ROOM
    };
    entries
        .into_iter()
        .take(MAX_PAGE)
        .take_while(fits)
        .collect()
}

/// Where the sender stands in one group that both devices share.
#[derive(Clone, PartialEq, Eq)]
pub struct GroupHello {
    pub group: GroupId,
    pub tip: CommitHash,
    pub epoch: u64,
    /// SHA-256 of the sorted entry hashes of the changes, records, cards and joins it has. Equal
    /// ones need no further comparison.
    pub facts: [u8; 32],
    /// Up to `MAX_ONLINE` member devices it has a session with.
    pub online: Vec<DeviceId>,
}

/// One of this account's groups, told only to its own devices.
#[derive(Clone, PartialEq, Eq)]
pub struct MyGroup {
    pub group: GroupId,
    /// 0 a member, 1 leaving, 2 left.
    pub phase: u8,
    /// The account's signed `Accept`. Empty for the founder, who has none.
    pub accept: Vec<u8>,
}

/// An invite that nobody answered yet, told only to this account's own devices: its message in the
/// 1:1 conversation, and what `Content::GroupInvite` says.
#[derive(Clone, PartialEq, Eq)]
pub struct OpenInvite {
    /// This account itself, for an invite that it sent.
    pub sender: DeviceId,
    pub msg_id: MessageId,
    pub lamport: u64,
    pub prev_hash: [u8; 32],
    pub payload_hash: [u8; 32],
    pub sent_at_ms: u64,
    pub seen: bool,
    /// A signed `Invite` change.
    pub invite: Vec<u8>,
    pub title: String,
    pub names: Vec<String>,
    pub count: u32,
}
impl OpenInvite {
    pub(crate) fn id(&self) -> ChangeId {
        ChangeId(Sha256::digest(&self.invite).into())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum GroupFrame {
    /// Up to `MAX_HELLOS`.
    Hello(Vec<GroupHello>),
    MyGroups(Vec<MyGroup>),
    /// Up to `MAX_OFFERS`, see `offers_in_frame`.
    Offers(Vec<OpenInvite>),
    /// Asks for the hashes of the changes and records that count, each after what it needs to count,
    /// then of the current cards and joins, and then of what else the Commits since `epoch` name.
    Facts {
        group: GroupId,
        skip: u32,
        epoch: u64,
    },
    /// Asks for the other entries in the order the asked device recorded them.
    Heads {
        group: GroupId,
        after: u64,
    },
    Bodies {
        group: GroupId,
        hashes: Vec<EntryHash>,
    },
    Put {
        group: GroupId,
        entries: Vec<Vec<u8>>,
    },
    News {
        group: GroupId,
        hashes: Vec<EntryHash>,
    },
    StateInfo {
        group: GroupId,
    },
    /// Asks for the text of an `App`. Another device of the account gives any, and says `Ok` if it
    /// opened the entry and there is no text in it. A device of somebody else gives only what its own
    /// account wrote. Otherwise the answer is `Plain(None)`, whatever the reason.
    Plain {
        group: GroupId,
        hash: EntryHash,
    },
}

/// The answer to a [`GroupFrame`].
#[derive(Clone, PartialEq, Eq)]
pub enum GroupReply {
    Ok,
    Hello(Vec<GroupHello>),
    Facts {
        hashes: Vec<EntryHash>,
        more: bool,
    },
    Heads {
        heads: Vec<(u64, EntryHash)>,
        next: u64,
        more: bool,
    },
    /// Those of the asked entries that this device has and `one_frame` takes.
    Bodies(Vec<Vec<u8>>),
    /// Not verified yet.
    StateInfo(Box<StateInfo>),
    Plain(Option<PlainRecord>),
    Busy,
    Refused,
}

fn put_hellos(e: &mut Encoder<Vec<u8>>, hellos: &[GroupHello]) {
    e.array(hellos.len() as u64).unwrap();
    for hello in hellos {
        e.array(5).unwrap().bytes(&hello.group.0).unwrap();
        e.bytes(&hello.tip.0).unwrap().u64(hello.epoch).unwrap();
        e.bytes(&hello.facts).unwrap();
        put_devices(e, &hello.online);
    }
}
fn hellos(d: &mut Decoder<'_>) -> R<Vec<GroupHello>> {
    list(d, MAX_HELLOS, |d| {
        if array(d, 5)? != 5 {
            return Err(invalid());
        }
        Ok(GroupHello {
            group: conversation(d)?,
            tip: CommitHash(fixed(d)?),
            epoch: int(d)?,
            facts: fixed(d)?,
            online: take_devices(d, MAX_ONLINE)?,
        })
    })
}

fn put_my_groups(e: &mut Encoder<Vec<u8>>, groups: &[MyGroup]) {
    e.array(groups.len() as u64).unwrap();
    for mine in groups {
        e.array(3).unwrap().bytes(&mine.group.0).unwrap();
        e.u8(mine.phase).unwrap().bytes(&mine.accept).unwrap();
    }
}
fn my_groups(d: &mut Decoder<'_>) -> R<Vec<MyGroup>> {
    list(d, MAX_PAGE, |d| {
        if array(d, 3)? != 3 {
            return Err(invalid());
        }
        let group = conversation(d)?;
        let phase = small(d)?;
        let accept = nested(d)?;
        if phase > MAX_PHASE || accept.len() > MAX_CHANGE_BYTES {
            return Err(invalid());
        }
        Ok(MyGroup {
            group,
            phase,
            accept: accept.to_vec(),
        })
    })
}

fn put_offer(e: &mut Encoder<Vec<u8>>, offer: &OpenInvite) {
    e.array(12).unwrap();
    put_device(e, &offer.sender);
    e.bytes(&offer.msg_id.0).unwrap();
    e.u64(offer.lamport).unwrap();
    e.bytes(&offer.prev_hash).unwrap();
    e.bytes(&offer.payload_hash).unwrap();
    e.u64(offer.sent_at_ms).unwrap();
    e.bool(offer.seen).unwrap();
    e.bytes(&offer.invite).unwrap();
    e.str(&offer.title).unwrap();
    e.array(offer.names.len() as u64).unwrap();
    for name in &offer.names {
        e.str(name).unwrap();
    }
    e.u32(offer.count).unwrap();
}
fn offer(d: &mut Decoder<'_>) -> R<OpenInvite> {
    if array(d, 12)? != 12 {
        return Err(invalid());
    }
    let text = |d: &mut Decoder<'_>| Ok(d.str().map_err(|_| invalid())?.to_owned());
    let offer = OpenInvite {
        sender: take_device(d)?,
        msg_id: MessageId(fixed(d)?),
        lamport: int(d)?,
        prev_hash: fixed(d)?,
        payload_hash: fixed(d)?,
        sent_at_ms: int(d)?,
        seen: flag(d)?,
        invite: blob(d, MAX_CHANGE_BYTES)?,
        title: text(d)?,
        names: list(d, MAX_PEOPLE, text)?,
        count: int(d)?.try_into().map_err(|_| invalid())?,
    };
    match invite_fits(&offer.title, &offer.names) {
        true => Ok(offer),
        false => Err(invalid()),
    }
}
/// The first of `offers`, as many as one `Offers` carries.
pub(crate) fn offers_in_frame(offers: impl IntoIterator<Item = OpenInvite>) -> Vec<OpenInvite> {
    let mut used = 0;
    let fits = |offer: &OpenInvite| {
        let mut e = Encoder::new(Vec::new());
        put_offer(&mut e, offer);
        used += e.into_writer().len();
        used <= ROOM
    };
    let offers = offers.into_iter().take(MAX_OFFERS);
    offers.take_while(fits).collect()
}

impl GroupHello {
    /// For a device that is no member any more. It says nothing else of the group.
    pub fn out(group: GroupId) -> Self {
        Self {
            group,
            tip: CommitHash(group.0),
            epoch: 0,
            facts: [0; 32],
            online: Vec::new(),
        }
    }
    pub fn says_out(&self) -> bool {
        *self == Self::out(self.group)
    }
}
impl GroupFrame {
    /// The canonical CBOR body, without the account envelope.
    pub fn inner(&self) -> Zeroizing<Vec<u8>> {
        let of = |fields, op, group: &GroupId| {
            let mut e = start(fields, op);
            e.bytes(&group.0).unwrap();
            e
        };
        let mut e;
        match self {
            Self::Hello(hellos) => {
                e = start(3, OP_HELLO);
                put_hellos(&mut e, hellos);
            }
            Self::MyGroups(groups) => {
                e = start(3, OP_MY_GROUPS);
                put_my_groups(&mut e, groups);
            }
            Self::Offers(offers) => {
                e = start(3, OP_OFFERS);
                e.array(offers.len() as u64).unwrap();
                offers.iter().for_each(|offer| put_offer(&mut e, offer));
            }
            Self::Facts { group, skip, epoch } => {
                e = of(5, OP_FACTS, group);
                e.u32(*skip).unwrap().u64(*epoch).unwrap();
            }
            Self::Heads { group, after } => {
                e = of(4, OP_HEADS, group);
                e.u64(*after).unwrap();
            }
            Self::Bodies { group, hashes } => {
                e = of(4, OP_BODIES, group);
                put_hashes(&mut e, hashes);
            }
            Self::Put { group, entries } => {
                e = of(4, OP_PUT, group);
                put_bodies(&mut e, entries);
            }
            Self::News { group, hashes } => {
                e = of(4, OP_NEWS, group);
                put_hashes(&mut e, hashes);
            }
            Self::StateInfo { group } => e = of(3, OP_STATE_INFO, group),
            Self::Plain { group, hash } => {
                e = of(4, OP_PLAIN, group);
                e.bytes(&hash.0).unwrap();
            }
        }
        finish(e)
    }

    /// The complete kind 19 account envelope.
    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(crate::account::auth::envelope(FRAME_KIND, &self.inner()))
    }

    pub fn decode(inner: &[u8]) -> R<Self> {
        let (mut d, fields, op) = open(inner)?;
        let d = &mut d;
        let frame = match (op, fields) {
            (OP_HELLO, 3) => Self::Hello(hellos(d)?),
            (OP_MY_GROUPS, 3) => Self::MyGroups(my_groups(d)?),
            (OP_OFFERS, 3) => Self::Offers(list(d, MAX_OFFERS, offer)?),
            (OP_FACTS, 5) => Self::Facts {
                group: conversation(d)?,
                skip: int(d)?.try_into().map_err(|_| invalid())?,
                epoch: int(d)?,
            },
            (OP_HEADS, 4) => Self::Heads {
                group: conversation(d)?,
                after: int(d)?,
            },
            (OP_BODIES, 4) => Self::Bodies {
                group: conversation(d)?,
                hashes: hashes(d)?,
            },
            (OP_PUT, 4) => Self::Put {
                group: conversation(d)?,
                entries: bodies(d)?,
            },
            (OP_NEWS, 4) => Self::News {
                group: conversation(d)?,
                hashes: hashes(d)?,
            },
            (OP_STATE_INFO, 3) => Self::StateInfo {
                group: conversation(d)?,
            },
            (OP_PLAIN, 4) => Self::Plain {
                group: conversation(d)?,
                hash: EntryHash(fixed(d)?),
            },
            _ => return Err(invalid()),
        };
        if *frame.inner() != *inner {
            return Err(invalid());
        }
        Ok(frame)
    }
}

impl GroupReply {
    /// The canonical CBOR body, without the account envelope.
    pub fn inner(&self) -> Zeroizing<Vec<u8>> {
        let mut e;
        match self {
            Self::Ok => e = start(2, RE_OK),
            Self::Hello(hellos) => {
                e = start(3, RE_HELLO);
                put_hellos(&mut e, hellos);
            }
            Self::Facts { hashes, more } => {
                e = start(4, RE_FACTS);
                put_hashes(&mut e, hashes);
                e.bool(*more).unwrap();
            }
            Self::Heads { heads, next, more } => {
                e = start(5, RE_HEADS);
                e.array(heads.len() as u64).unwrap();
                for (seq, hash) in heads {
                    e.array(2).unwrap().u64(*seq).unwrap();
                    e.bytes(&hash.0).unwrap();
                }
                e.u64(*next).unwrap().bool(*more).unwrap();
            }
            Self::Bodies(entries) => {
                e = start(3, RE_BODIES);
                put_bodies(&mut e, entries);
            }
            Self::StateInfo(info) => {
                e = start(3, RE_STATE_INFO);
                e.bytes(&info.encode()).unwrap();
            }
            Self::Plain(None) => e = start(2, RE_PLAIN),
            Self::Plain(Some(record)) => {
                e = start(11, RE_PLAIN);
                put_record(&mut e, record);
            }
            Self::Busy => e = start(2, RE_BUSY),
            Self::Refused => e = start(2, RE_REFUSED),
        }
        finish(e)
    }

    /// The complete kind 19 account envelope.
    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(crate::account::auth::envelope(FRAME_KIND, &self.inner()))
    }

    pub fn decode(inner: &[u8]) -> R<Self> {
        let (mut d, fields, op) = open(inner)?;
        let d = &mut d;
        let reply = match (op, fields) {
            (RE_OK, 2) => Self::Ok,
            (RE_HELLO, 3) => Self::Hello(hellos(d)?),
            (RE_FACTS, 4) => Self::Facts {
                hashes: hashes(d)?,
                more: flag(d)?,
            },
            (RE_HEADS, 5) => Self::Heads {
                heads: list(d, MAX_PAGE, |d| match array(d, 2)? {
                    2 => Ok((int(d)?, EntryHash(fixed(d)?))),
                    _ => Err(invalid()),
                })?,
                next: int(d)?,
                more: flag(d)?,
            },
            (RE_BODIES, 3) => Self::Bodies(bodies(d)?),
            (RE_STATE_INFO, 3) => Self::StateInfo(Box::new(StateInfo::decode(nested(d)?)?)),
            (RE_PLAIN, 2) => Self::Plain(None),
            (RE_PLAIN, 11) => Self::Plain(Some(take_record(d)?)),
            (RE_BUSY, 2) => Self::Busy,
            (RE_REFUSED, 2) => Self::Refused,
            _ => return Err(invalid()),
        };
        if *reply.inner() != *inner {
            return Err(invalid());
        }
        Ok(reply)
    }
}

impl fmt::Debug for GroupFrame {
    /// Never prints ids or bodies.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Hello(_) => "Hello",
            Self::MyGroups(_) => "MyGroups",
            Self::Offers(_) => "Offers",
            Self::Facts { .. } => "Facts",
            Self::Heads { .. } => "Heads",
            Self::Bodies { .. } => "Bodies",
            Self::Put { .. } => "Put",
            Self::News { .. } => "News",
            Self::StateInfo { .. } => "StateInfo",
            Self::Plain { .. } => "Plain",
        })
    }
}
impl fmt::Debug for GroupReply {
    /// Never prints ids, texts or bodies.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ok => "Ok",
            Self::Hello(_) => "Hello",
            Self::Facts { .. } => "Facts",
            Self::Heads { .. } => "Heads",
            Self::Bodies(_) => "Bodies",
            Self::StateInfo(_) => "StateInfo",
            Self::Plain(_) => "Plain",
            Self::Busy => "Busy",
            Self::Refused => "Refused",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{
        AccountKeys, DeviceKind, Generation, IdentityRecord, InstallationId, PeerId, RecordDevice,
        Secret32, SignedRecord, derive_account, record_packet,
    };
    use crate::group::card::tests::{commits, device, full_card, info, join};
    use crate::group::change::found_group;
    use crate::message::{ConversationId, MessageId};

    const ELSEWHERE: GroupId = ConversationId([0xbb; 32]);
    /// Largest Welcome measured, at 120 devices (`group::mls`).
    const LARGEST_WELCOME: usize = 54_786;

    fn founder() -> AccountKeys {
        derive_account(&Secret32::from([1; 32])).unwrap()
    }
    fn record() -> SignedRecord {
        let record = IdentityRecord {
            generation: Generation([1; 16]),
            issued_at: 1_800_000_000,
            expires_at: 1_800_000_100,
            devices: vec![RecordDevice {
                installation_id: InstallationId([5; 32]),
                transport_public_key: [6; 32],
                kind: DeviceKind::Mobile,
            }],
        };
        let packet = record_packet(&founder(), &record, 1).unwrap();
        SignedRecord::new(packet, founder().peer_id()).unwrap()
    }
    fn ids(count: usize) -> Vec<ChangeId> {
        let id = |n: usize| {
            let mut id = [0xaa; 32];
            id[..8].copy_from_slice(&(n as u64).to_be_bytes());
            ChangeId(id)
        };
        (0..count).map(id).collect()
    }
    fn hashes(count: usize) -> Vec<EntryHash> {
        ids(count).iter().map(|id| EntryHash(id.0)).collect()
    }

    /// A group, and its entries: both kinds of `Fact`, then one of each other kind.
    fn entries() -> (GroupId, Vec<Entry>) {
        let (group, found) = found_group(&founder(), "hidden Olive".into()).unwrap();
        let commit = CommitHash([0xdd; 32]);
        let entries = vec![
            Entry::Fact(Fact::Change(found)),
            Entry::Fact(Fact::Record(record())),
            Entry::App {
                epoch: 9,
                ciphertext: b"hidden text".to_vec(),
            },
            Entry::Commit {
                parent: commit,
                commit: vec![3; 40],
                ids: ids(2),
            },
            Entry::Welcome {
                commits: commits(group, 3, 4),
                welcome: vec![4; 40],
            },
            Entry::Reflected {
                commit,
                part: 0,
                parts: 1,
                ids: ids(2),
            },
            Entry::Join(join(group)),
            Entry::Card(full_card(group)),
        ];
        (group, entries)
    }

    fn hello(group: GroupId, online: usize) -> GroupHello {
        GroupHello {
            group,
            tip: CommitHash([0xdd; 32]),
            epoch: i64::MAX as u64,
            facts: [0xee; 32],
            online: vec![device(0xab); online],
        }
    }
    fn my_group(phase: u8, accept: usize) -> MyGroup {
        MyGroup {
            group: ELSEWHERE,
            phase,
            accept: vec![0xaa; accept],
        }
    }
    fn open_invite(invite: usize, names: usize) -> OpenInvite {
        OpenInvite {
            sender: device(0xab),
            msg_id: MessageId([5; 16]),
            lamport: 6,
            prev_hash: [7; 32],
            payload_hash: [8; 32],
            sent_at_ms: 9,
            seen: true,
            invite: vec![0xaa; invite],
            title: "hidden title".into(),
            names: vec!["n".repeat(64); names],
            count: 50,
        }
    }
    fn frames() -> Vec<GroupFrame> {
        let (group, hash) = (ELSEWHERE, EntryHash([0xdd; 32]));
        let entries = vec![b"hidden entry".to_vec(), vec![2; 300]];
        vec![
            GroupFrame::Hello(vec![hello(group, 2), hello(group, 0)]),
            GroupFrame::MyGroups(vec![my_group(0, 300), my_group(2, 0)]),
            GroupFrame::Facts {
                group,
                skip: 512,
                epoch: 7,
            },
            GroupFrame::Heads { group, after: 9 },
            GroupFrame::Bodies {
                group,
                hashes: hashes(2),
            },
            GroupFrame::Put { group, entries },
            GroupFrame::News {
                group,
                hashes: hashes(1),
            },
            GroupFrame::StateInfo { group },
            GroupFrame::Plain { group, hash },
            GroupFrame::Offers(vec![open_invite(200, 1), open_invite(300, 0)]),
        ]
    }
    fn replies() -> Vec<GroupReply> {
        let record = PlainRecord {
            conversation: ELSEWHERE,
            sender_peer: PeerId([0xcd; 32]),
            sender_install: InstallationId([0xab; 32]),
            msg_id: MessageId([5; 16]),
            lamport: 6,
            prev_hash: [7; 32],
            sent_at_ms: 8,
            kind: 1,
            body: "hidden text".into(),
        };
        vec![
            GroupReply::Ok,
            GroupReply::Hello(vec![hello(ELSEWHERE, 1)]),
            GroupReply::Facts {
                hashes: hashes(2),
                more: true,
            },
            GroupReply::Heads {
                heads: vec![(4, EntryHash([0xdd; 32])), (9, EntryHash([0xde; 32]))],
                next: 9,
                more: false,
            },
            GroupReply::Bodies(vec![b"hidden entry".to_vec()]),
            GroupReply::StateInfo(Box::new(info(ELSEWHERE))),
            GroupReply::Plain(None),
            GroupReply::Plain(Some(record)),
            GroupReply::Busy,
            GroupReply::Refused,
        ]
    }

    #[test]
    fn entries_round_trip_and_hash_their_bytes() {
        let (group, entries) = entries();
        for (entry, kind) in entries.iter().zip([1, 1, 2, 3, 4, 5, 6, 7]) {
            let bytes = entry.encode();
            assert_eq!(bytes[1..3], [1, kind]);
            assert!(Entry::decode(group, &bytes).unwrap().encode() == bytes);
            let hash: [u8; 32] = Sha256::digest(&bytes).into();
            assert_eq!(Entry::hash(&bytes).0, hash);
        }
        // Written out by hand: every device must get the same hash.
        let app = Entry::App {
            epoch: 300,
            ciphertext: vec![7, 8],
        };
        assert_eq!(app.encode(), [0x84, 1, 2, 0x19, 1, 44, 0x42, 7, 8]);
    }

    #[test]
    fn an_entry_of_another_group_is_refused() {
        let (group, entries) = entries();
        for entry in entries {
            let named = matches!(
                entry,
                Entry::Fact(Fact::Change(_))
                    | Entry::Join(_)
                    | Entry::Card(_)
                    // Its list goes back to the first state, whose hash is the group id.
                    | Entry::Welcome { .. }
            );
            let bytes = entry.encode();
            assert!(Entry::decode(group, &bytes).is_ok());
            assert_eq!(Entry::decode(ELSEWHERE, &bytes).is_err(), named);
        }
    }

    #[test]
    fn frames_round_trip_and_requests_are_no_replies() {
        for (frame, op) in frames().into_iter().zip(0..) {
            let inner = frame.inner();
            assert_eq!(inner[1..3], [1, op]);
            assert!(GroupFrame::decode(&inner).unwrap() == frame);
            assert!(GroupReply::decode(&inner).is_err());
            let envelope = frame.encode();
            assert_eq!(envelope[..3], [0x83, 1, 19]);
            assert!(crate::account::auth::payload(&envelope, 19).unwrap() == *inner);
        }
        for reply in replies() {
            let inner = reply.inner();
            assert!(GroupReply::decode(&inner).unwrap() == reply);
            assert!(GroupFrame::decode(&inner).is_err());
            assert_eq!(reply.encode()[..3], [0x83, 1, 19]);
        }
    }

    /// Each kind of outside bytes with its decoder, which gives back what it read, encoded.
    type Decode = Box<dyn Fn(&[u8]) -> Option<Vec<u8>>>;
    fn decoders() -> Vec<(Vec<u8>, Decode)> {
        let (group, entries) = entries();
        let entry = |entry: Entry| -> (Vec<u8>, Decode) {
            let decode = move |b: &[u8]| Entry::decode(group, b).ok().map(|e| e.encode());
            (entry.encode(), Box::new(decode))
        };
        let frame = |frame: GroupFrame| -> (Vec<u8>, Decode) {
            let decode = |b: &[u8]| GroupFrame::decode(b).ok().map(|f| f.inner().to_vec());
            (frame.inner().to_vec(), Box::new(decode))
        };
        let reply = |reply: GroupReply| -> (Vec<u8>, Decode) {
            let decode = |b: &[u8]| GroupReply::decode(b).ok().map(|r| r.inner().to_vec());
            (reply.inner().to_vec(), Box::new(decode))
        };
        entries
            .into_iter()
            .map(entry)
            .chain(frames().into_iter().map(frame))
            .chain(replies().into_iter().map(reply))
            .collect()
    }

    #[test]
    fn non_canonical_bytes_are_refused() {
        for (bytes, decode) in decoders() {
            assert!(decode(&bytes).is_some());
            let kind = bytes[2];
            assert!(decode(&[&bytes[..], &[0]].concat()).is_none(), "trailing");
            // The kind or op, and the array, with a longer head than they need.
            if kind < 24 {
                let long = [&bytes[..2], &[0x18, kind], &bytes[3..]].concat();
                assert!(decode(&long).is_none(), "long head of {kind}");
            }
            let long = [&[0x98, bytes[0] & 0x1f], &bytes[1..]].concat();
            assert!(decode(&long).is_none(), "long array head of {kind}");
            let endless = [&[0x9f], &bytes[1..], &[0xff]].concat();
            assert!(decode(&endless).is_none(), "endless array of {kind}");
            for unknown in [10, 11, 15] {
                let other = [&bytes[..2], &[unknown], &bytes[3..]].concat();
                assert!(decode(&other).is_none(), "unknown kind {unknown}");
            }
            let version = [&bytes[..1], &[2], &bytes[2..]].concat();
            assert!(decode(&version).is_none(), "version 2");
        }
        // Heads inside: an epoch, and the length of a byte string.
        let (group, _) = entries();
        for bad in [
            &[0x84, 1, 2, 0x18, 9, 0x41, 7][..],
            &[0x84, 1, 2, 9, 0x58, 1, 7],
            &[0x84, 1, 2, 9, 0x5f, 0x41, 7, 0xff],
        ] {
            assert!(Entry::decode(group, bad).is_err());
        }
        assert!(Entry::decode(group, &[0x84, 1, 2, 9, 0x41, 7]).is_ok());
    }

    #[test]
    fn damaged_bytes_never_panic_and_never_read_as_something_else() {
        for (bytes, decode) in decoders() {
            // Every byte of the shorter ones, and a spread of the state info.
            for at in (0..bytes.len()).step_by(1 + bytes.len() / 700) {
                assert!(decode(&bytes[..at]).is_none(), "cut at {at}");
                for value in [bytes[at] ^ (1 << (at % 8)), 0xff, 0x9b, 0x5b] {
                    let mut bad = bytes.clone();
                    bad[at] = value;
                    // What still decodes is another value, in its own canonical form.
                    assert!(decode(&bad).is_none_or(|read| read == bad), "byte {at}");
                }
            }
        }
        // Length claims with nothing behind them.
        for op in 0..=25 {
            for claim in [0x5b, 0x9b, 0x7b] {
                let mut bytes = vec![0x84, 1];
                bytes.extend(if op < 24 { vec![op] } else { vec![0x18, op] });
                bytes.push(claim);
                bytes.extend([0xff; 8]);
                assert!(Entry::decode(ELSEWHERE, &bytes).is_err());
                assert!(GroupFrame::decode(&bytes).is_err());
                assert!(GroupReply::decode(&bytes).is_err());
            }
        }
    }

    #[test]
    fn values_out_of_range_are_refused() {
        let reads = |entry: Entry| Entry::decode(ELSEWHERE, &entry.encode()).is_ok();
        let app = |epoch, len| Entry::App {
            epoch,
            ciphertext: vec![1; len],
        };
        assert!(reads(app(i64::MAX as u64, 1)));
        assert!(!reads(app(i64::MAX as u64 + 1, 1)));
        assert!(!reads(app(1, 0)));
        let reflected = |part, parts, count| Entry::Reflected {
            commit: CommitHash([1; 32]),
            part,
            parts,
            ids: ids(count),
        };
        assert!(reads(reflected(254, 255, 1_800)));
        assert!(!reads(reflected(0, 1, 1_801)));
        assert!(!reads(reflected(0, 1, 0)));
        assert!(!reads(reflected(1, 1, 1)));
        assert!(!reads(reflected(0, 0, 1)));
        // The list a state is compared by, as in a `StateInfo`.
        let welcome = |commits| Entry::Welcome {
            commits,
            welcome: vec![1],
        };
        assert!(reads(welcome(commits(ELSEWHERE, 90, 32))));
        assert!(!reads(welcome(commits(ELSEWHERE, 90, 31))));
        assert!(!reads(welcome(vec![])));
        let mut gap = commits(ELSEWHERE, 90, 32);
        gap[31].0 += 1;
        assert!(!reads(welcome(gap)));

        let reads = |frame: GroupFrame| GroupFrame::decode(&frame.inner()).is_ok();
        let group = ELSEWHERE;
        assert!(reads(GroupFrame::Hello(vec![hello(group, 16)])));
        assert!(!reads(GroupFrame::Hello(vec![hello(group, 17)])));
        assert!(!reads(GroupFrame::Hello(vec![hello(group, 0); 41])));
        assert!(reads(GroupFrame::MyGroups(vec![my_group(2, 16_384)])));
        assert!(!reads(GroupFrame::MyGroups(vec![my_group(2, 16_385)])));
        assert!(!reads(GroupFrame::MyGroups(vec![my_group(3, 1)])));
        let offers = |count, invite, names| GroupFrame::Offers(vec![open_invite(invite, names); count]);
        assert!(reads(offers(64, 1, 0)));
        assert!(!reads(offers(65, 1, 0)));
        assert!(reads(offers(1, 16_384, 50)));
        assert!(!reads(offers(1, 16_385, 0)));
        assert!(!reads(offers(1, 1, 51)));
        let mut long = open_invite(1, 0);
        long.title = "t".repeat(129);
        assert!(!reads(GroupFrame::Offers(vec![long])));
        for (all, sent) in [(offers(4, 16_384, 50), 3), (offers(100, 300, 1), 64)] {
            let GroupFrame::Offers(all) = all else { unreachable!() };
            let part = offers_in_frame(all);
            assert_eq!(part.len(), sent);
            assert!(reads(GroupFrame::Offers(part)));
        }
        let bodies = |count| GroupFrame::Bodies {
            group,
            hashes: hashes(count),
        };
        assert!(reads(bodies(512)));
        assert!(!reads(bodies(513)));
        let put = |entry| GroupFrame::Put {
            group,
            entries: vec![entry],
        };
        assert!(!reads(put(vec![])));
        let after = |after| GroupFrame::Heads { group, after };
        assert!(reads(after(i64::MAX as u64)));
        assert!(!reads(after(i64::MAX as u64 + 1)));
    }

    #[test]
    fn the_largest_welcome_fits_one_put() {
        let last = i64::MAX as u64;
        let welcome = Entry::Welcome {
            commits: commits(ELSEWHERE, last, 32),
            welcome: vec![9; LARGEST_WELCOME],
        };
        let bytes = welcome.encode();
        assert!(Entry::decode(ELSEWHERE, &bytes).is_ok());
        let put = GroupFrame::Put {
            group: ELSEWHERE,
            entries: vec![bytes],
        };
        assert!(put.encode().len() <= 61_440, "{} B", put.encode().len());
        assert!(GroupFrame::decode(&put.inner()).unwrap() == put);
    }

    #[test]
    fn reflected_splits_at_1800() {
        let commit = CommitHash([1; 32]);
        for (count, sizes) in [(1, vec![1]), (1_800, vec![1_800]), (1_801, vec![1_800, 1])] {
            let all = ids(count);
            let entries = Entry::reflected(commit, &all).unwrap();
            let (mut joined, mut got) = (Vec::new(), Vec::new());
            for (at, entry) in entries.iter().enumerate() {
                let bytes = entry.encode();
                let Entry::Reflected {
                    commit: of,
                    part,
                    parts,
                    ids,
                } = Entry::decode(ELSEWHERE, &bytes).unwrap()
                else {
                    panic!("not a Reflected");
                };
                assert_eq!(of, commit);
                assert_eq!((part as usize, parts as usize), (at, sizes.len()));
                got.push(ids.len());
                joined.extend(ids);
            }
            assert_eq!(got, sizes);
            assert_eq!(joined, all);
        }
        assert!(Entry::reflected(commit, &ids(1_800 * 255 + 1)).is_err());
    }

    #[test]
    fn frames_stay_under_the_cap() {
        let fits = |frame: &[u8]| assert!(frame.len() <= 61_440, "{} B", frame.len());
        let both = |entries: Vec<Vec<u8>>| {
            let answer = GroupReply::Bodies(entries.clone());
            fits(&answer.encode());
            assert!(GroupReply::decode(&answer.inner()).unwrap() == answer);
            let put = GroupFrame::Put {
                group: ELSEWHERE,
                entries,
            };
            fits(&put.encode());
            assert!(GroupFrame::decode(&put.inner()).unwrap() == put);
        };
        for (size, taken) in [(20_000, 3), (100, 512), (1_000, 61), (MAX_ENTRY, 1)] {
            let page = one_frame((0..600).map(|_| vec![7; size]));
            assert_eq!(page.len(), taken, "entries of {size} B");
            both(page);
        }
        // Whatever is left out comes after everything that is taken.
        let page = one_frame([vec![1; 40_000], vec![2; 30_000], vec![3; 10]]);
        assert_eq!(page.len(), 1);

        // The longest entry there is, and one byte more.
        let app = |len| Entry::App {
            epoch: 1,
            ciphertext: vec![1; len],
        };
        let head = app(60_000).encode().len() - 60_000;
        let longest = app(MAX_ENTRY - head).encode();
        assert_eq!(longest.len(), MAX_ENTRY);
        assert!(Entry::decode(ELSEWHERE, &longest).is_ok());
        assert_eq!(one_frame([longest]).len(), 1);
        let longer = app(MAX_ENTRY - head + 1).encode();
        assert!(Entry::decode(ELSEWHERE, &longer).is_err());

        let heads = GroupReply::Heads {
            heads: hashes(512)
                .into_iter()
                .map(|h| (i64::MAX as u64, h))
                .collect(),
            next: i64::MAX as u64,
            more: true,
        };
        fits(&heads.encode());
        assert!(GroupReply::decode(&heads.inner()).unwrap() == heads);
        let hellos = GroupFrame::Hello(vec![hello(ELSEWHERE, 16); 40]);
        fits(&hellos.encode());
        assert!(GroupFrame::decode(&hellos.inner()).unwrap() == hellos);
        let info = GroupReply::StateInfo(Box::new(info(ELSEWHERE)));
        fits(&info.encode());
    }

    #[test]
    fn debug_output_hides_ids_and_bodies() {
        let mut printed = String::new();
        for entry in entries().1 {
            printed += &format!("{entry:?} {entry:#?} ");
        }
        for frame in frames() {
            printed += &format!("{frame:?} ");
        }
        for reply in replies() {
            printed += &format!("{reply:?} ");
        }
        let (card, join, info) = (full_card(ELSEWHERE), join(ELSEWHERE), info(ELSEWHERE));
        printed += &format!("{card:?} {join:?} {info:?} {:?}", hashes(1));
        // The ids, keys and texts of these fixtures, as numbers and as text.
        let bytes = [0xaa, 0xab, 0xba, 0xbb, 0xcd, 0xdd, 0xee, 0xef];
        let numbers = bytes.iter().map(|b: &u8| b.to_string());
        for leak in numbers.chain(["hidden".into(), "relay.example".into()]) {
            assert!(!printed.contains(&leak), "{leak} in {printed}");
        }
        assert!(printed.contains("Welcome") && printed.contains("serial: 7"));
    }
}

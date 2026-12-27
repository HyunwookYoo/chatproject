//! Signed membership changes. Any member device may pass them on, so each one proves by itself
//! who made it and for which group.
//!
//! A change is the canonical CBOR array `[1, kind, group, signer, body, signature]`. The signature
//! covers `"ChatProject/group/<kind>/v1" ‖ 0x00 ‖` the same array without the signature. A
//! [`Change`] comes only from `sign` or `decode`, so the rest of the group code never checks a
//! signature or a size again.
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use minicbor::{Decoder, Encoder};
use sha2::{Digest, Sha256};

use super::{
    ChangeId, GroupId, MAX_CHANGE_BYTES, MAX_LEFT_STAYS, MAX_NAME_BYTES, MAX_TITLE_BYTES, R, StayId,
    invalid,
};
use crate::account::{AccountKeys, PeerId, RevokeIntent, SignedRecord, random_secret};
use crate::message::ConversationId;

const VERSION: u64 = 1;
const GROUP_DOMAIN: &[u8] = b"ChatProject/group/v1";

const FOUND: u64 = 1;
const INVITE: u64 = 2;
const ACCEPT: u64 = 3;
const REMOVE: u64 = 4;
const LEAVE: u64 = 5;
const RENAME: u64 = 6;

const FACT_CHANGE: u64 = 1;
const FACT_RECORD: u64 = 2;
const FACT_REVOKE: u64 = 3;

#[derive(Clone, PartialEq, Eq)]
pub enum ChangeBody {
    /// `name` is the founder's own name. The group's name is a `Rename`.
    Found {
        random: [u8; 32],
        name: String,
    },
    Invite {
        /// The signer's stay that invites.
        by: StayId,
        to: PeerId,
        random: [u8; 16],
        /// The `Remove`s that do not end the new stay. Counts only from the founder's first stay.
        lifts: Vec<ChangeId>,
        /// For display. Membership never depends on a clock.
        expires_at_ms: u64,
    },
    Accept {
        /// Always an `Invite` of the same group.
        invite: Box<Change>,
        name: String,
    },
    Remove {
        target: PeerId,
        /// The target's invites that stay valid.
        keep: Vec<StayId>,
        /// Keeps a second removal of the same person from being the first one again, which a
        /// re-invite may already have lifted.
        random: [u8; 16],
    },
    Leave {
        stays: Vec<StayId>,
    },
    Rename {
        number: u64,
        title: String,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub struct Change {
    pub group: GroupId,
    pub signer: PeerId,
    pub body: ChangeBody,
    signature: [u8; 64],
}

fn uint(d: &mut Decoder<'_>) -> R<u64> {
    d.u64().map_err(|_| invalid())
}
fn array(d: &mut Decoder<'_>) -> R<u64> {
    d.array().map_err(|_| invalid())?.ok_or_else(invalid)
}
fn fixed<const N: usize>(d: &mut Decoder<'_>) -> R<[u8; N]> {
    d.bytes()
        .map_err(|_| invalid())?
        .try_into()
        .map_err(|_| invalid())
}
fn text(d: &mut Decoder<'_>) -> R<String> {
    Ok(d.str().map_err(|_| invalid())?.to_owned())
}
fn ids<T>(d: &mut Decoder<'_>, id: fn([u8; 32]) -> T) -> R<Vec<T>> {
    (0..array(d)?).map(|_| Ok(id(fixed(d)?))).collect()
}
pub(super) fn put_ids<'a>(
    e: &mut Encoder<Vec<u8>>,
    ids: impl ExactSizeIterator<Item = &'a [u8; 32]>,
) {
    e.array(ids.len() as u64).unwrap();
    for id in ids {
        e.bytes(id).unwrap();
    }
}

/// Whether a name or a title may be shown to others. The direction controls are out, as they turn the
/// text after them. U+200E and U+200F turn nothing and right-to-left names need them.
pub(crate) fn shown(text: &str, max: usize) -> bool {
    let breaks =
        |c: char| c.is_control() || matches!(c, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.len() <= max && !text.trim().is_empty() && !text.chars().any(breaks)
}

fn group_id(founder: PeerId, random: &[u8; 32]) -> GroupId {
    let hash = Sha256::new()
        .chain_update(GROUP_DOMAIN)
        .chain_update(founder.0)
        .chain_update(random);
    ConversationId(hash.finalize().into())
}

/// A new group's id and the change that founds it. `name` is the founder's own name.
pub fn found_group(keys: &AccountKeys, name: String) -> R<(GroupId, Change)> {
    let random = *random_secret()?.as_bytes();
    let group = group_id(keys.peer_id(), &random);
    let found = Change::sign(group, keys, ChangeBody::Found { random, name })?;
    Ok((group, found))
}

impl ChangeBody {
    fn kind(&self) -> (u64, &'static str) {
        match self {
            Self::Found { .. } => (FOUND, "found"),
            Self::Invite { .. } => (INVITE, "invite"),
            Self::Accept { .. } => (ACCEPT, "accept"),
            Self::Remove { .. } => (REMOVE, "remove"),
            Self::Leave { .. } => (LEAVE, "leave"),
            Self::Rename { .. } => (RENAME, "rename"),
        }
    }

    fn write(&self, e: &mut Encoder<Vec<u8>>) {
        match self {
            Self::Found { random, name } => {
                e.array(2).unwrap().bytes(random).unwrap();
                e.str(name).unwrap();
            }
            Self::Invite {
                by,
                to,
                random,
                lifts,
                expires_at_ms,
            } => {
                e.array(5).unwrap().bytes(&by.0).unwrap();
                e.bytes(&to.0).unwrap().bytes(random).unwrap();
                put_ids(e, lifts.iter().map(|id| &id.0));
                e.u64(*expires_at_ms).unwrap();
            }
            Self::Accept { invite, name } => {
                e.array(2).unwrap().bytes(&invite.encode()).unwrap();
                e.str(name).unwrap();
            }
            Self::Remove {
                target,
                keep,
                random,
            } => {
                e.array(3).unwrap().bytes(&target.0).unwrap();
                put_ids(e, keep.iter().map(|id| &id.0));
                e.bytes(random).unwrap();
            }
            Self::Leave { stays } => {
                e.array(1).unwrap();
                put_ids(e, stays.iter().map(|id| &id.0));
            }
            Self::Rename { number, title } => {
                e.array(2).unwrap().u64(*number).unwrap();
                e.str(title).unwrap();
            }
        }
    }

    fn read(d: &mut Decoder<'_>, kind: u64, invite: fn(&[u8]) -> R<Change>) -> R<Self> {
        Ok(match (kind, array(d)?) {
            (FOUND, 2) => Self::Found {
                random: fixed(d)?,
                name: text(d)?,
            },
            (INVITE, 5) => Self::Invite {
                by: StayId(fixed(d)?),
                to: PeerId(fixed(d)?),
                random: fixed(d)?,
                lifts: ids(d, ChangeId)?,
                expires_at_ms: uint(d)?,
            },
            (ACCEPT, 2) => Self::Accept {
                invite: Box::new(invite(d.bytes().map_err(|_| invalid())?)?),
                name: text(d)?,
            },
            (REMOVE, 3) => Self::Remove {
                target: PeerId(fixed(d)?),
                keep: ids(d, StayId)?,
                random: fixed(d)?,
            },
            (LEAVE, 1) => Self::Leave {
                stays: ids(d, StayId)?,
            },
            (RENAME, 2) => Self::Rename {
                number: uint(d)?,
                title: text(d)?,
            },
            _ => return Err(invalid()),
        })
    }
}

impl Change {
    pub fn sign(group: GroupId, keys: &AccountKeys, body: ChangeBody) -> R<Self> {
        let change = Self::seal(group, keys, body);
        change.check()?;
        Ok(change)
    }

    fn seal(group: GroupId, keys: &AccountKeys, body: ChangeBody) -> Self {
        let mut change = Self {
            group,
            signer: keys.peer_id(),
            body,
            signature: [0; 64],
        };
        change.signature = SigningKey::from_bytes(keys.identity().as_bytes())
            .sign(&change.message())
            .to_bytes();
        change
    }

    pub fn id(&self) -> ChangeId {
        ChangeId(Sha256::digest(self.encode()).into())
    }

    pub fn encode(&self) -> Vec<u8> {
        self.array(true)
    }

    pub fn decode(bytes: &[u8]) -> R<Self> {
        Self::parse(bytes, false)
    }

    fn stored(bytes: &[u8]) -> R<Self> {
        Self::read(bytes, false, Self::stored)
    }

    /// `inside` an `Accept` only an `Invite` is read, so nesting ends at one level.
    fn parse(bytes: &[u8], inside: bool) -> R<Self> {
        if bytes.len() > MAX_CHANGE_BYTES {
            return Err(invalid());
        }
        let change = Self::read(bytes, inside, |bytes| Self::parse(bytes, true))?;
        if change.encode() != bytes {
            return Err(invalid());
        }
        change.check()?;
        VerifyingKey::from_bytes(&change.signer.0)
            .map_err(|_| invalid())?
            .verify_strict(&change.message(), &Signature::from_bytes(&change.signature))
            .map_err(|_| invalid())?;
        Ok(change)
    }

    fn read(bytes: &[u8], inside: bool, invite: fn(&[u8]) -> R<Self>) -> R<Self> {
        let mut d = Decoder::new(bytes);
        if array(&mut d)? != 6 || uint(&mut d)? != VERSION {
            return Err(invalid());
        }
        let kind = uint(&mut d)?;
        if inside && kind != INVITE {
            return Err(invalid());
        }
        Ok(Self {
            group: ConversationId(fixed(&mut d)?),
            signer: PeerId(fixed(&mut d)?),
            body: ChangeBody::read(&mut d, kind, invite)?,
            signature: fixed(&mut d)?,
        })
    }

    /// What must hold besides the signature.
    fn check(&self) -> R<()> {
        let fine = match &self.body {
            ChangeBody::Found { random, name } => {
                self.group == group_id(self.signer, random) && shown(name, MAX_NAME_BYTES)
            }
            ChangeBody::Accept { invite, name } => {
                matches!(invite.body, ChangeBody::Invite { .. })
                    && invite.group == self.group
                    && shown(name, MAX_NAME_BYTES)
            }
            ChangeBody::Rename { title, .. } => shown(title, MAX_TITLE_BYTES),
            // Only the founder's first stay can bring back somebody the founder removed.
            ChangeBody::Invite { by, lifts, .. } => lifts.is_empty() || by.0 == self.group.0,
            ChangeBody::Leave { stays } => stays.len() <= MAX_LEFT_STAYS,
            ChangeBody::Remove { .. } => true,
        };
        if !fine || self.encode().len() > MAX_CHANGE_BYTES {
            return Err(invalid());
        }
        Ok(())
    }

    fn array(&self, signed: bool) -> Vec<u8> {
        let mut e = Encoder::new(Vec::new());
        e.array(if signed { 6 } else { 5 }).unwrap();
        e.u64(VERSION).unwrap().u64(self.body.kind().0).unwrap();
        e.bytes(&self.group.0)
            .unwrap()
            .bytes(&self.signer.0)
            .unwrap();
        self.body.write(&mut e);
        if signed {
            e.bytes(&self.signature).unwrap();
        }
        e.into_writer()
    }

    fn message(&self) -> Vec<u8> {
        signed_bytes(self.body.kind().1, &self.array(false))
    }
}

/// What a group signature covers: the domain of its kind, then the array without the signature.
pub(super) fn signed_bytes(kind: &str, array: &[u8]) -> Vec<u8> {
    let mut message = format!("ChatProject/group/{kind}/v1\0").into_bytes();
    message.extend(array);
    message
}

/// What a group's members collect: changes, and what says which devices they have: account records,
/// and the revokes of devices, as the account key signed them for the person's own ones.
#[derive(Clone)]
pub enum Fact {
    Change(Change),
    Record(SignedRecord),
    Revoke(RevokeIntent),
}

pub fn revoke_id(revoke: &RevokeIntent) -> ChangeId {
    ChangeId(Sha256::digest(revoke.to_bytes()).into())
}

impl Fact {
    pub fn id(&self) -> ChangeId {
        match self {
            Self::Change(change) => change.id(),
            Self::Record(record) => ChangeId(record.hash),
            Self::Revoke(revoke) => revoke_id(revoke),
        }
    }

    /// Reads what `decode` took before and this device stored. The signature of a change or a revoke
    /// is not checked again: every entry needs the whole set, and hundreds of signatures take longer
    /// than the rest of the work.
    pub fn stored(bytes: &[u8]) -> R<Self> {
        let mut d = Decoder::new(bytes);
        let (fields, kind) = (array(&mut d)?, uint(&mut d)?);
        let mut body = || d.bytes().map_err(|_| invalid());
        match (fields, kind) {
            (2, FACT_CHANGE) => Change::stored(body()?).map(Self::Change),
            (2, FACT_REVOKE) => read_revoke(body()?).map(Self::Revoke),
            _ => Self::decode(bytes),
        }
    }

    /// Canonical CBOR `[kind, bytes]`.
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new(Vec::new());
        e.array(2).unwrap();
        match self {
            Self::Change(change) => e.u64(FACT_CHANGE).unwrap().bytes(&change.encode()).unwrap(),
            Self::Record(record) => {
                let packet = record.packet.as_bytes();
                e.u64(FACT_RECORD).unwrap().bytes(packet).unwrap()
            }
            Self::Revoke(revoke) => e
                .u64(FACT_REVOKE)
                .unwrap()
                .bytes(&revoke.to_bytes())
                .unwrap(),
        };
        e.into_writer()
    }

    pub fn decode(bytes: &[u8]) -> R<Self> {
        let mut d = Decoder::new(bytes);
        if array(&mut d)? != 2 {
            return Err(invalid());
        }
        let kind = uint(&mut d)?;
        let body = d.bytes().map_err(|_| invalid())?;
        let fact = match kind {
            FACT_CHANGE => Self::Change(Change::decode(body)?),
            FACT_RECORD => {
                // A record names its own signer: the packet starts with the account's key.
                let signer = body.first_chunk().ok_or_else(invalid)?;
                Self::Record(SignedRecord::decode(body, PeerId(*signer)).map_err(|_| invalid())?)
            }
            FACT_REVOKE => {
                // Like a record it names its own signer.
                let revoke = read_revoke(body)?;
                revoke.verify(revoke.peer_id).map_err(|_| invalid())?;
                Self::Revoke(revoke)
            }
            _ => return Err(invalid()),
        };
        if fact.encode() != bytes {
            return Err(invalid());
        }
        Ok(fact)
    }
}

fn read_revoke(bytes: &[u8]) -> R<RevokeIntent> {
    RevokeIntent::from_bytes(bytes).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{
        DeviceKind, Generation, IdentityRecord, InstallationId, RecordDevice, Secret32,
        derive_account, record_packet,
    };
    use crate::group::roster::ChangeSet;
    use crate::group::{ChangeId, StayId};
    use crate::message::ConversationId;

    fn keys(seed: u8) -> AccountKeys {
        derive_account(&Secret32::from([seed; 32])).unwrap()
    }

    fn invite(group: GroupId, from: &AccountKeys, to: PeerId, lifts: usize) -> Change {
        let body = ChangeBody::Invite {
            by: StayId(group.0),
            to,
            random: [7; 16],
            lifts: vec![ChangeId([8; 32]); lifts],
            expires_at_ms: 1_800_000_000_000,
        };
        Change::sign(group, from, body).unwrap()
    }

    fn accept(invite: &Change, name: &str) -> ChangeBody {
        ChangeBody::Accept {
            invite: Box::new(invite.clone()),
            name: name.into(),
        }
    }

    fn one_of_each() -> Vec<Change> {
        let (o, m) = (keys(1), keys(2));
        let (group, found) = found_group(&o, "Olive".into()).unwrap();
        let invite = invite(group, &o, m.peer_id(), 2);
        let stay = StayId(invite.id().0);
        let accept = Change::sign(group, &m, accept(&invite, "민준")).unwrap();
        let sign = |keys, body| Change::sign(group, keys, body).unwrap();
        let remove = ChangeBody::Remove {
            target: m.peer_id(),
            keep: vec![stay],
            random: [9; 16],
        };
        let rename = ChangeBody::Rename {
            number: 3,
            title: "Trip".into(),
        };
        vec![
            found,
            invite,
            accept,
            sign(&o, remove),
            sign(&m, ChangeBody::Leave { stays: vec![stay] }),
            sign(&o, rename),
        ]
    }

    #[test]
    fn every_change_round_trips_and_keeps_its_id() {
        for change in one_of_each() {
            let bytes = change.encode();
            let back = Change::decode(&bytes).unwrap();
            assert!(back == change);
            assert_eq!(back.id().0, change.id().0);
            assert_eq!(change.id().0, <[u8; 32]>::from(Sha256::digest(&bytes)));
        }
    }

    #[test]
    fn one_flipped_byte_is_refused() {
        for change in one_of_each() {
            let bytes = change.encode();
            for at in 0..bytes.len() {
                let mut bad = bytes.clone();
                bad[at] ^= 1 << (at % 8);
                assert!(Change::decode(&bad).is_err(), "byte {at}");
            }
            assert!(Change::decode(&bytes[..bytes.len() - 1]).is_err());
            assert!(Change::decode(&[&bytes[..], &[0]].concat()).is_err());
        }
    }

    // Written out by hand: another implementation must be able to make the same signature.
    #[test]
    fn the_signature_covers_the_kind_the_group_and_the_body() {
        use ed25519_dalek::Verifier;
        let m = keys(2);
        let group = ConversationId([3; 32]);
        let stays = vec![StayId([4; 32])];
        let bytes = Change::sign(group, &m, ChangeBody::Leave { stays })
            .unwrap()
            .encode();
        let mut array = vec![0x85, 1, 5, 0x58, 32];
        array.extend([3; 32]);
        array.extend([0x58, 32]);
        array.extend(m.peer_id().0);
        array.extend([0x81, 0x81, 0x58, 32]);
        array.extend([4; 32]);
        let (body, signature) = bytes.split_at(bytes.len() - 66);
        assert_eq!(body[0], 0x86);
        assert_eq!(body[1..], array[1..]);
        assert_eq!(signature[..2], [0x58, 64]);
        let message = [b"ChatProject/group/leave/v1\0".as_slice(), &array].concat();
        VerifyingKey::from_bytes(&m.peer_id().0)
            .unwrap()
            .verify(&message, &Signature::from_slice(&signature[2..]).unwrap())
            .unwrap();
    }

    #[test]
    fn group_id_comes_from_the_founder() {
        let (o, m) = (keys(1), keys(2));
        let (group, found) = found_group(&o, "Olive".into()).unwrap();
        let ChangeBody::Found { random, .. } = found.body.clone() else {
            panic!("not a Found");
        };
        let mut input = b"ChatProject/group/v1".to_vec();
        input.extend(o.peer_id().0);
        input.extend(random);
        assert_eq!(group.0, <[u8; 32]>::from(Sha256::digest(&input)));

        // M signs a Found for O's group, with its own key and O's random bytes.
        assert!(Change::sign(group, &m, found.body.clone()).is_err());
        let forged = Change::seal(group, &m, found.body.clone());
        assert!(Change::decode(&forged.encode()).is_err());
        // M's honest Found belongs to another group.
        let (_, other) = found_group(&m, "Mina".into()).unwrap();
        let mut set = ChangeSet::new(group);
        assert!(set.insert(Fact::Change(other)).is_err());
        assert!(set.insert(Fact::Change(found)).unwrap());
    }

    #[test]
    fn a_change_of_another_group_is_refused() {
        let (o, m) = (keys(1), keys(2));
        let (group, _) = found_group(&o, "Olive".into()).unwrap();
        let (other, _) = found_group(&o, "Olive".into()).unwrap();
        let theirs = invite(other, &o, m.peer_id(), 0);
        let mut set = ChangeSet::new(group);
        for body in [ChangeBody::Leave { stays: vec![] }, accept(&theirs, "Mina")] {
            let change = Change::sign(other, &m, body).unwrap();
            assert!(set.insert(Fact::Change(change)).is_err());
        }
        // An Accept of this group around an Invite of the other one.
        let mixed = Change::seal(group, &m, accept(&theirs, "Mina"));
        assert!(Change::decode(&mixed.encode()).is_err());
    }

    #[test]
    fn an_accept_holds_a_genuine_invite() {
        let (o, m) = (keys(1), keys(2));
        let (group, _) = found_group(&o, "Olive".into()).unwrap();
        let genuine = invite(group, &o, m.peer_id(), 0);
        // M names O as the signer of an Invite that M signed itself.
        let mut forged = invite(group, &m, m.peer_id(), 0);
        forged.signer = o.peer_id();
        let nested = Change::sign(group, &m, accept(&genuine, "Mina")).unwrap();
        for inside in [forged, nested] {
            let bytes = Change::seal(group, &m, accept(&inside, "Mina")).encode();
            assert!(Change::decode(&bytes).is_err());
        }
    }

    /// Whether both sides, the signer and the receiver, take `body`.
    fn both_take(group: GroupId, keys: &AccountKeys, body: ChangeBody) -> bool {
        let signs = Change::sign(group, keys, body.clone()).is_ok();
        let reads = Change::decode(&Change::seal(group, keys, body).encode()).is_ok();
        assert_eq!(signs, reads);
        signs
    }

    #[test]
    fn sizes_are_checked() {
        let (o, m) = (keys(1), keys(2));
        let (group, found) = found_group(&o, "Olive".into()).unwrap();
        let ChangeBody::Found { random, .. } = found.body else {
            panic!("not a Found");
        };
        let small = invite(group, &o, m.peer_id(), 0);
        let names = [
            (" Olive ".to_string(), true),
            ("n".repeat(64), true),
            ("n".repeat(65), false),
            ("민".repeat(22), false),
            (String::new(), false),
            (" \u{3000}\t".into(), false),
            ("  ".into(), false),
            ("Ol\nive".into(), false),
            ("Ol\u{2028}ive".into(), false),
        ];
        for (name, fine) in names {
            assert_eq!(both_take(group, &m, accept(&small, &name)), fine);
            let found = ChangeBody::Found { random, name };
            assert_eq!(both_take(group, &o, found), fine);
        }
        for (title, fine) in [
            ("t".repeat(128), true),
            ("t".repeat(129), false),
            ("  ".into(), false),
            ("Tr\u{7f}ip".into(), false),
        ] {
            let rename = ChangeBody::Rename { number: 1, title };
            assert_eq!(both_take(group, &o, rename), fine);
        }
        // Whoever reads a name must see it where it stands, so nothing in it may turn what follows.
        // The two marks that right-to-left names need turn nothing.
        for (text, fine) in ('\u{202a}'..='\u{202e}')
            .chain('\u{2066}'..='\u{2069}')
            .map(|c| (format!("a{c}b"), false))
            .chain(
                ["\u{200e}".to_owned(), "שלום\u{200f}!".into()]
                    .map(|text| (format!("a{text}"), true)),
            )
        {
            assert_eq!(
                both_take(group, &m, accept(&small, &text)),
                fine,
                "{text:?}"
            );
            let found = ChangeBody::Found {
                random,
                name: text.clone(),
            };
            assert_eq!(both_take(group, &o, found), fine, "{text:?}");
            let rename = ChangeBody::Rename {
                number: 1,
                title: text.clone(),
            };
            assert_eq!(both_take(group, &o, rename), fine, "{text:?}");
        }

        // The Invite fills most of the change and the name makes up the rest to the byte.
        let large = invite(group, &o, m.peer_id(), 469);
        let used = Change::seal(group, &m, accept(&large, &"n".repeat(30)))
            .encode()
            .len();
        let name = |bytes: usize| "n".repeat(30 + bytes - used);
        assert!(both_take(group, &m, accept(&large, &name(16_384))));
        assert!(!both_take(group, &m, accept(&large, &name(16_385))));
    }

    /// Whoever names more signs several. Only what the founder signs lifts a removal.
    #[test]
    fn a_change_names_no_more_than_it_needs() {
        let (o, m) = (keys(1), keys(2));
        let (group, _) = found_group(&o, "Olive".into()).unwrap();
        for (stays, fine) in [(32, true), (33, false)] {
            let stays = vec![StayId([4; 32]); stays];
            assert_eq!(both_take(group, &m, ChangeBody::Leave { stays }), fine);
        }
        let other = StayId([4; 32]);
        for (by, lifts, fine) in [
            (StayId(group.0), 1, true),
            (other, 0, true),
            (other, 1, false),
        ] {
            let mut body = invite(group, &m, o.peer_id(), lifts).body;
            if let ChangeBody::Invite { by: from, .. } = &mut body {
                *from = by;
            }
            assert_eq!(both_take(group, &m, body.clone()), fine);
            // Also inside of what accepts it.
            let accept = accept(&Change::seal(group, &m, body), "Olive");
            let accept = Change::seal(group, &o, accept).encode();
            assert_eq!(Change::decode(&accept).is_ok(), fine);
        }
    }

    /// Every change, then a record and a revoke.
    fn one_fact_of_each() -> Vec<Fact> {
        let m = keys(2);
        let phone = RecordDevice {
            installation_id: InstallationId([5; 32]),
            transport_public_key: [6; 32],
            kind: DeviceKind::Mobile,
        };
        let generation = Generation([1; 16]);
        let revoke = RevokeIntent::sign(&m, generation, [4; 32], &phone, 1_800_000_000).unwrap();
        let record = IdentityRecord {
            generation,
            issued_at: 1_800_000_000,
            expires_at: 1_800_000_100,
            devices: vec![phone],
        };
        let packet = record_packet(&m, &record, 1).unwrap();
        let record = SignedRecord::new(packet, m.peer_id()).unwrap();
        let changes = one_of_each().into_iter().map(Fact::Change);
        let signed = [Fact::Record(record), Fact::Revoke(revoke)];
        changes.chain(signed).collect()
    }

    #[test]
    fn facts_round_trip() {
        for fact in one_fact_of_each() {
            let signed = match &fact {
                Fact::Change(_) => None,
                Fact::Record(record) => Some(record.packet.as_bytes().to_vec()),
                Fact::Revoke(revoke) => Some(revoke.to_bytes()),
            };
            if let Some(signed) = signed {
                assert_eq!(fact.id().0, <[u8; 32]>::from(Sha256::digest(signed)));
            }
            let bytes = fact.encode();
            let back = Fact::decode(&bytes).unwrap();
            assert_eq!(back.id().0, fact.id().0);
            assert!(back.encode() == bytes);
            assert!(Fact::stored(&bytes).unwrap().encode() == bytes);
            for at in 0..bytes.len() {
                let mut bad = bytes.clone();
                bad[at] ^= 1;
                assert!(Fact::decode(&bad).is_err(), "byte {at}");
            }
        }
    }

    /// The account key of another person signs that this one's device is out.
    #[test]
    fn a_revoke_is_its_signers_own() {
        let (o, m) = (keys(1), keys(2));
        let phone = RecordDevice {
            installation_id: InstallationId([5; 32]),
            transport_public_key: [6; 32],
            kind: DeviceKind::Mobile,
        };
        let revoke = RevokeIntent::sign(&o, Generation([1; 16]), [4; 32], &phone, 100).unwrap();
        assert!(Fact::decode(&Fact::Revoke(revoke.clone()).encode()).is_ok());
        let forged = RevokeIntent {
            peer_id: m.peer_id(),
            ..revoke
        };
        assert!(Fact::decode(&Fact::Revoke(forged).encode()).is_err());
    }

    /// Design 11: only M9 apps talk of groups, so nobody makes a kind that this one does not know.
    #[test]
    fn a_fact_of_an_unknown_kind_is_refused() {
        for fact in one_fact_of_each() {
            let mut bytes = fact.encode();
            for kind in [0, 4, 23] {
                bytes[1] = kind;
                assert!(Fact::decode(&bytes).is_err());
                assert!(Fact::stored(&bytes).is_err());
            }
        }
    }
}

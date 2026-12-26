//! What a device signs with its MLS leaf key: its card, its request for a leaf, and what it says
//! about its state.
//!
//! The signature covers `"ChatProject/group/<kind>/v1" ‖ 0x00 ‖` the CBOR array without the
//! signature, as in a [`super::change::Change`]. `decode` cannot check it, because the key is in
//! the device's KeyPackage or leaf, and only the person's account record says whose key that is. The
//! reader finds it and calls `verify`.
use std::fmt;

use ed25519_dalek::{Signature, VerifyingKey};
use minicbor::{Decoder, Encoder};
use openmls_basic_credential::SignatureKeyPair;
use openmls_traits::signatures::Signer as _;

use super::change::signed_bytes;
use super::choose::Tip;
use super::{CommitHash, DeviceId, GroupId, MAX_DEVICES, R, TIP_COMMITS, invalid};
use crate::account::IdentityRecord;
use crate::account::invite::relay_hint;
use crate::mailbox::wire::{array, blob, conversation, fixed, install, int, peer};
use crate::message::push_store::MAX_HANDLE;
use crate::mls::group::MAX_KEY_PACKAGE_BYTES;
use crate::mls::identity::{MlsCredential, verify_leaf};
use crate::mls::payload::{QueueRefBody, put_queue, take_queue};

const VERSION: u64 = 1;

const CARD: &str = "card";
const JOIN: &str = "join";
const STATE: &str = "state";

/// How the group's members reach a device. Only the card with the largest serial counts.
///
/// `[1, group, installation, peer, serial, queue or null, push or null, relay or null, signature]`
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceCard {
    pub group: GroupId,
    pub device: DeviceId,
    pub serial: u64,
    pub queue: Option<QueueRefBody>,
    pub push: Option<Vec<u8>>,
    /// The device's home relay, in the form `relay_hint` gives it.
    pub relay: Option<String>,
    signature: [u8; 64],
}

/// A device's request for a leaf.
///
/// `[1, key_package, join_at, card, signature]`: the card names the group and the device. The
/// reader checks that `key_package` is the device's and carries the same `join_at`.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceJoin {
    /// Always the card's device.
    pub device: DeviceId,
    pub key_package: Vec<u8>,
    pub join_at: u64,
    pub card: DeviceCard,
    signature: [u8; 64],
}

/// What a device says about its state to one that cannot follow it there. That one may never have
/// seen a leaf of the device, so the key of the leaf and what binds it to the device come along.
///
/// `[1, group, installation, peer, mls_public, binding, [[epoch, commit], ...],
/// [[installation, peer], ...], signature]`
#[derive(Clone, PartialEq, Eq)]
pub struct StateInfo {
    pub group: GroupId,
    pub from: DeviceId,
    mls_public: [u8; 32],
    binding: [u8; 64],
    pub tip: Tip,
    signature: [u8; 64],
}

fn sign(kind: &str, array: &[u8], signer: &SignatureKeyPair) -> R<[u8; 64]> {
    let signature = signer.sign(&signed_bytes(kind, array));
    let signature = signature.map_err(|_| invalid())?;
    signature.try_into().map_err(|_| invalid())
}

fn verify(kind: &str, array: &[u8], signature: &[u8; 64], mls_public: &[u8]) -> R<()> {
    let key = mls_public.try_into().map_err(|_| invalid())?;
    VerifyingKey::from_bytes(key)
        .map_err(|_| invalid())?
        .verify_strict(
            &signed_bytes(kind, array),
            &Signature::from_bytes(signature),
        )
        .map_err(|_| invalid())
}

/// Starts `[1, ...]` with `fields` items, and the signature as one more when there is one.
fn start(fields: u64, signature: Option<&[u8; 64]>) -> Encoder<Vec<u8>> {
    let mut e = Encoder::new(Vec::new());
    e.array(fields + u64::from(signature.is_some())).unwrap();
    e.u64(VERSION).unwrap();
    e
}
fn finish(mut e: Encoder<Vec<u8>>, signature: Option<&[u8; 64]>) -> Vec<u8> {
    if let Some(signature) = signature {
        e.bytes(signature).unwrap();
    }
    e.into_writer()
}
fn open(bytes: &[u8], fields: usize) -> R<Decoder<'_>> {
    let mut d = Decoder::new(bytes);
    if array(&mut d, fields)? != fields || int(&mut d)? != VERSION {
        return Err(invalid());
    }
    Ok(d)
}

/// An array of at most `max` items.
pub(super) fn list<T>(
    d: &mut Decoder<'_>,
    max: usize,
    mut item: impl FnMut(&mut Decoder<'_>) -> R<T>,
) -> R<Vec<T>> {
    (0..array(d, max)?).map(|_| item(d)).collect()
}

pub(super) fn put_device(e: &mut Encoder<Vec<u8>>, device: &DeviceId) {
    e.bytes(&device.installation.0).unwrap();
    e.bytes(&device.peer.0).unwrap();
}
pub(super) fn take_device(d: &mut Decoder<'_>) -> R<DeviceId> {
    Ok(DeviceId {
        installation: install(d)?,
        peer: peer(d)?,
    })
}

pub(super) fn put_devices(e: &mut Encoder<Vec<u8>>, devices: &[DeviceId]) {
    e.array(devices.len() as u64).unwrap();
    for device in devices {
        e.array(2).unwrap();
        put_device(e, device);
    }
}
pub(super) fn take_devices(d: &mut Decoder<'_>, max: usize) -> R<Vec<DeviceId>> {
    list(d, max, |d| match array(d, 2)? {
        2 => take_device(d),
        _ => Err(invalid()),
    })
}

pub(crate) fn put_commits(e: &mut Encoder<Vec<u8>>, commits: &[(u64, CommitHash)]) {
    e.array(commits.len() as u64).unwrap();
    for (epoch, hash) in commits {
        e.array(2).unwrap().u64(*epoch).unwrap();
        e.bytes(&hash.0).unwrap();
    }
}
/// Reads `Tip.commits` and refuses a list that `choose::compare` must not get: out of order, with
/// a gap, or cut short.
pub(crate) fn take_commits(d: &mut Decoder<'_>, group: GroupId) -> R<Vec<(u64, CommitHash)>> {
    let commits = list(d, TIP_COMMITS, |d| match array(d, 2)? {
        2 => Ok((int(d)?, CommitHash(fixed(d)?))),
        _ => Err(invalid()),
    })?;
    let whole = match commits.first() {
        Some((0, first)) => first.0 == group.0,
        Some(_) => commits.len() == TIP_COMMITS,
        None => false,
    };
    if !whole || commits.windows(2).any(|pair| pair[0].0 + 1 != pair[1].0) {
        return Err(invalid());
    }
    Ok(commits)
}

/// `null`, or what `some` reads.
fn optional<T>(d: &mut Decoder<'_>, some: impl FnOnce(&mut Decoder<'_>) -> R<T>) -> R<Option<T>> {
    if d.datatype().map_err(|_| invalid())? == minicbor::data::Type::Null {
        d.null().map_err(|_| invalid())?;
        return Ok(None);
    }
    some(d).map(Some)
}

/// The address in the form `relay_hint` gives it. If it came in another form, the comparison at the
/// end of `DeviceCard::decode` fails.
fn relay(d: &mut Decoder<'_>) -> R<String> {
    let text = d.str().map_err(|_| invalid())?;
    relay_hint(text.parse().ok()).ok_or_else(invalid)
}

impl DeviceCard {
    pub fn sign(
        group: GroupId,
        device: DeviceId,
        serial: u64,
        queue: Option<QueueRefBody>,
        push: Option<Vec<u8>>,
        relay: Option<String>,
        signer: &SignatureKeyPair,
    ) -> R<Self> {
        let mut card = Self {
            group,
            device,
            serial,
            queue,
            push,
            relay,
            signature: [0; 64],
        };
        card.signature = sign(CARD, &card.array(None), signer)?;
        // So this device never makes a card that the others refuse.
        Self::decode(&card.encode())
    }

    pub fn verify(&self, mls_public: &[u8]) -> R<()> {
        verify(CARD, &self.array(None), &self.signature, mls_public)
    }

    pub fn encode(&self) -> Vec<u8> {
        self.array(Some(&self.signature))
    }

    pub fn decode(bytes: &[u8]) -> R<Self> {
        let mut d = open(bytes, 9)?;
        let card = Self {
            group: conversation(&mut d)?,
            device: take_device(&mut d)?,
            serial: int(&mut d)?,
            queue: take_queue(&mut d).map_err(|_| invalid())?,
            push: optional(&mut d, |d| blob(d, MAX_HANDLE))?,
            relay: optional(&mut d, relay)?,
            signature: fixed(&mut d)?,
        };
        if card.encode() != bytes {
            return Err(invalid());
        }
        Ok(card)
    }

    fn array(&self, signature: Option<&[u8; 64]>) -> Vec<u8> {
        let mut e = start(8, signature);
        e.bytes(&self.group.0).unwrap();
        put_device(&mut e, &self.device);
        e.u64(self.serial).unwrap();
        put_queue(&mut e, self.queue.as_ref()).unwrap();
        match &self.push {
            Some(push) => e.bytes(push).unwrap(),
            None => e.null().unwrap(),
        };
        match &self.relay {
            Some(relay) => e.str(relay).unwrap(),
            None => e.null().unwrap(),
        };
        finish(e, signature)
    }
}

impl DeviceJoin {
    /// For the device and the group of `card`.
    pub fn sign(
        key_package: Vec<u8>,
        join_at: u64,
        card: DeviceCard,
        signer: &SignatureKeyPair,
    ) -> R<Self> {
        let mut join = Self {
            device: card.device,
            key_package,
            join_at,
            card,
            signature: [0; 64],
        };
        join.signature = sign(JOIN, &join.array(None), signer)?;
        Self::decode(&join.encode())
    }

    /// Checks the card too.
    pub fn verify(&self, mls_public: &[u8]) -> R<()> {
        if self.device != self.card.device {
            return Err(invalid());
        }
        self.card.verify(mls_public)?;
        verify(JOIN, &self.array(None), &self.signature, mls_public)
    }

    pub fn encode(&self) -> Vec<u8> {
        self.array(Some(&self.signature))
    }

    pub fn decode(bytes: &[u8]) -> R<Self> {
        let mut d = open(bytes, 5)?;
        let key_package = blob(&mut d, MAX_KEY_PACKAGE_BYTES)?;
        let join_at = int(&mut d)?;
        let card = DeviceCard::decode(d.bytes().map_err(|_| invalid())?)?;
        let join = Self {
            device: card.device,
            key_package,
            join_at,
            card,
            signature: fixed(&mut d)?,
        };
        if join.encode() != bytes {
            return Err(invalid());
        }
        Ok(join)
    }

    fn array(&self, signature: Option<&[u8; 64]>) -> Vec<u8> {
        let mut e = start(4, signature);
        e.bytes(&self.key_package).unwrap();
        e.u64(self.join_at).unwrap();
        e.bytes(&self.card.encode()).unwrap();
        finish(e, signature)
    }
}

impl StateInfo {
    pub(crate) fn sign(
        group: GroupId,
        from: &MlsCredential,
        tip: Tip,
        signer: &SignatureKeyPair,
    ) -> R<Self> {
        let mut info = Self {
            group,
            from: DeviceId {
                installation: from.installation,
                peer: from.peer,
            },
            mls_public: from.mls_public,
            binding: from.binding,
            tip,
            signature: [0; 64],
        };
        info.signature = sign(STATE, &info.array(None), signer)?;
        Self::decode(&info.encode())
    }

    /// Whether the device said this. `record` is its person's.
    pub(crate) fn verify(&self, record: &IdentityRecord) -> R<()> {
        let (peer, key) = (self.from.peer, &self.mls_public);
        let leaf = MlsCredential {
            peer,
            installation: self.from.installation,
            mls_public: *key,
            binding: self.binding,
        };
        verify_leaf(&leaf.encode(), key, peer, record)?;
        verify(STATE, &self.array(None), &self.signature, key)
    }

    pub fn encode(&self) -> Vec<u8> {
        self.array(Some(&self.signature))
    }

    pub fn decode(bytes: &[u8]) -> R<Self> {
        let mut d = open(bytes, 9)?;
        let group = conversation(&mut d)?;
        let info = Self {
            group,
            from: take_device(&mut d)?,
            mls_public: fixed(&mut d)?,
            binding: fixed(&mut d)?,
            tip: Tip {
                commits: take_commits(&mut d, group)?,
                leaves: take_devices(&mut d, MAX_DEVICES)?,
            },
            signature: fixed(&mut d)?,
        };
        if info.encode() != bytes {
            return Err(invalid());
        }
        Ok(info)
    }

    fn array(&self, signature: Option<&[u8; 64]>) -> Vec<u8> {
        let mut e = start(8, signature);
        e.bytes(&self.group.0).unwrap();
        put_device(&mut e, &self.from);
        e.bytes(&self.mls_public).unwrap();
        e.bytes(&self.binding).unwrap();
        put_commits(&mut e, &self.tip.commits);
        put_devices(&mut e, &self.tip.leaves);
        finish(e, signature)
    }
}

impl fmt::Debug for DeviceCard {
    /// Never prints the ids, the queue, the handle or the relay.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCard")
            .field("serial", &self.serial)
            .field("queue", &self.queue.is_some())
            .field("push", &self.push.is_some())
            .field("relay", &self.relay.is_some())
            .finish()
    }
}
impl fmt::Debug for DeviceJoin {
    /// Never prints the ids or the KeyPackage.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceJoin")
            .field("join_at", &self.join_at)
            .field("card", &self.card)
            .finish()
    }
}
impl fmt::Debug for StateInfo {
    /// Never prints the ids.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateInfo")
            .field("commits", &self.tip.commits.len())
            .field("leaves", &self.tip.leaves.len())
            .finish()
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::account::{
        DeviceKind, Generation, InstallationId, PeerId, RecordDevice, Secret32, derive_device,
    };
    use crate::message::ConversationId;
    use crate::mls::identity::mls_signer;

    pub(in crate::group) const RELAY: &str = "https://relay.example/";

    pub(in crate::group) fn signer(seed: u8) -> SignatureKeyPair {
        mls_signer(&derive_device(Secret32::from([seed; 32])).unwrap())
    }
    pub(in crate::group) fn device(d: u8) -> DeviceId {
        DeviceId {
            installation: InstallationId([d; 32]),
            peer: PeerId([0xcd; 32]),
        }
    }
    pub(in crate::group) fn queue(url: &str) -> QueueRefBody {
        QueueRefBody {
            server_url: url.into(),
            queue_id: [0xee; 32],
            sender_secret: [0xef; 32].into(),
        }
    }
    pub(in crate::group) fn full_card(group: GroupId) -> DeviceCard {
        let (queue, push) = (queue("https://hidden.example"), b"hidden handle".to_vec());
        let relay = Some(RELAY.into());
        DeviceCard::sign(
            group,
            device(0xab),
            7,
            Some(queue),
            Some(push),
            relay,
            &signer(1),
        )
        .unwrap()
    }
    pub(in crate::group) fn join(group: GroupId) -> DeviceJoin {
        DeviceJoin::sign(vec![0xaa; 450], 1_800, full_card(group), &signer(1)).unwrap()
    }
    /// `count` Commits up to epoch `last`. The one of epoch 0 is the first state of `group`.
    pub(in crate::group) fn commits(
        group: GroupId,
        last: u64,
        count: u64,
    ) -> Vec<(u64, CommitHash)> {
        let hash = |epoch| match epoch {
            0 => CommitHash(group.0),
            _ => CommitHash([0xdd; 32]),
        };
        (last + 1 - count..=last).map(|e| (e, hash(e))).collect()
    }
    pub(in crate::group) fn info(group: GroupId) -> StateInfo {
        let tip = Tip {
            commits: commits(group, 40, 32),
            leaves: (0..120).map(device).collect(),
        };
        StateInfo::sign(group, &credential(1), tip, &signer(1)).unwrap()
    }
    /// The leaf credential of the device of `seed`, whose key is `signer(seed)`.
    pub(crate) fn credential(seed: u8) -> MlsCredential {
        let keys = derive_device(Secret32::from([seed; 32])).unwrap();
        MlsCredential::issue(PeerId([0xcd; 32]), &keys)
    }
    /// The account record of a person with these devices.
    fn record(seeds: &[u8]) -> IdentityRecord {
        let keys = seeds
            .iter()
            .map(|seed| derive_device(Secret32::from([*seed; 32])).unwrap());
        IdentityRecord {
            generation: Generation([1; 16]),
            issued_at: 10,
            expires_at: 20,
            devices: keys
                .map(|keys| RecordDevice {
                    installation_id: keys.installation_id(),
                    transport_public_key: keys.transport_public_key(),
                    kind: DeviceKind::Mobile,
                })
                .collect(),
        }
    }

    const GROUP: GroupId = ConversationId([0xba; 32]);

    #[test]
    fn cards_joins_and_infos_round_trip() {
        let plain = DeviceCard::sign(GROUP, device(1), 0, None, None, None, &signer(1)).unwrap();
        for card in [plain, full_card(GROUP)] {
            assert!(DeviceCard::decode(&card.encode()).unwrap() == card);
        }
        let join = join(GROUP);
        assert!(DeviceJoin::decode(&join.encode()).unwrap() == join);
        assert!(join.device == join.card.device);
        let info = info(GROUP);
        assert!(StateInfo::decode(&info.encode()).unwrap() == info);
    }

    // Written out by hand: another implementation must be able to make the same signatures.
    #[test]
    fn the_signature_covers_the_kind_the_group_and_the_device() {
        let id = |b: u8| [&[0x58, 32][..], &[b; 32]].concat();
        let ours = [id(0xba), id(1), id(0xcd)].concat();
        let public = signer(1).public().to_vec();
        let check = |bytes: Vec<u8>, domain: &[u8], fields: u8, rest: &[u8]| {
            let (body, signature) = bytes.split_at(bytes.len() - 66);
            assert_eq!(body[0], 0x80 | (fields + 1));
            assert_eq!(&body[1..], [&[1], rest].concat());
            assert_eq!(signature[..2], [0x58, 64]);
            let message = [domain, &[0x80 | fields, 1], rest].concat();
            VerifyingKey::from_bytes(public.as_slice().try_into().unwrap())
                .unwrap()
                .verify_strict(&message, &Signature::from_slice(&signature[2..]).unwrap())
                .unwrap();
        };
        let card = DeviceCard::sign(GROUP, device(1), 5, None, None, None, &signer(1)).unwrap();
        let rest = [&ours[..], &[5, 0xf6, 0xf6, 0xf6]].concat();
        check(card.encode(), b"ChatProject/group/card/v1\0", 8, &rest);

        let card_bytes = card.encode();
        let join = DeviceJoin::sign(vec![9], 6, card, &signer(1)).unwrap();
        let rest = [&[0x41, 9, 6, 0x58, card_bytes.len() as u8][..], &card_bytes].concat();
        check(join.encode(), b"ChatProject/group/join/v1\0", 4, &rest);

        let tip = Tip {
            commits: commits(GROUP, 0, 1),
            leaves: vec![device(1)],
        };
        let me = credential(1);
        let info = StateInfo::sign(GROUP, &me, tip, &signer(1)).unwrap();
        let rest = [
            &id(0xba)[..],
            &[0x58, 32],
            &me.installation.0,
            &id(0xcd),
            &[0x58, 32],
            &me.mls_public,
            &[0x58, 64],
            &me.binding,
            &[0x81, 0x82, 0],
            &id(0xba),
            &[0x81, 0x82],
            &id(1),
            &id(0xcd),
        ];
        let domain = b"ChatProject/group/state/v1\0";
        check(info.encode(), domain, 8, &rest.concat());
    }

    #[test]
    fn cards_and_infos_verify_only_under_the_leaf_key() {
        let (public, other) = (signer(1).public().to_vec(), signer(2).public().to_vec());
        let (card, join, info) = (full_card(GROUP), join(GROUP), info(GROUP));
        card.verify(&public).unwrap();
        join.verify(&public).unwrap();
        for key in [&other[..], &public[..31], &[]] {
            assert!(card.verify(key).is_err());
            assert!(join.verify(key).is_err());
        }
        // An info brings its key along, and the account record says whose that is.
        info.verify(&record(&[1, 2])).unwrap();
        assert!(info.verify(&record(&[2])).is_err());
        let mut taken = record(&[1]);
        taken.devices[0].transport_public_key = record(&[2]).devices[0].transport_public_key;
        assert!(info.verify(&taken).is_err());
        let posing = MlsCredential {
            mls_public: credential(2).mls_public,
            ..credential(1)
        };
        let posing = StateInfo::sign(GROUP, &posing, info.tip.clone(), &signer(2)).unwrap();
        assert!(posing.verify(&record(&[1, 2])).is_err());

        let elsewhere = ConversationId([0xbb; 32]);
        let changes: [fn(&mut DeviceCard); 6] = [
            |c| c.device.installation.0[0] ^= 1,
            |c| c.device.peer.0[0] ^= 1,
            |c| c.serial += 1,
            |c| c.queue = None,
            |c| c.push = None,
            |c| c.relay = None,
        ];
        for change in changes {
            let mut bad = card.clone();
            change(&mut bad);
            assert!(bad.verify(&public).is_err());
        }
        let mut bad = card.clone();
        bad.group = elsewhere;
        assert!(bad.verify(&public).is_err());

        // The last one: a card that another device signed, in a join signed by this one.
        let stolen = DeviceCard::sign(GROUP, device(0xab), 9, None, None, None, &signer(2));
        let stolen = DeviceJoin::sign(vec![1], 1, stolen.unwrap(), &signer(1)).unwrap();
        let changes: [fn(&mut DeviceJoin); 4] = [
            |j| j.device.peer.0[0] ^= 1,
            |j| j.key_package[0] ^= 1,
            |j| j.join_at += 1,
            |j| j.card.group.0[0] ^= 1,
        ];
        let changed = changes.map(|change| {
            let mut bad = join.clone();
            change(&mut bad);
            bad
        });
        for bad in changed.into_iter().chain([stolen]) {
            assert!(bad.verify(&public).is_err());
        }

        let changes: [fn(&mut StateInfo); 4] = [
            |i| i.group.0[0] ^= 1,
            |i| i.from.installation.0[0] ^= 1,
            |i| i.tip.commits[3].1.0[0] ^= 1,
            |i| i.tip.leaves.truncate(1),
        ];
        for change in changes {
            let mut bad = info.clone();
            change(&mut bad);
            assert!(bad.verify(&record(&[1])).is_err());
        }
    }

    #[test]
    fn a_changed_byte_is_refused_or_breaks_the_signature() {
        let public = signer(1).public().to_vec();
        let genuine = |kind: usize, bytes: &[u8]| match kind {
            0 => DeviceCard::decode(bytes).and_then(|card| card.verify(&public)),
            1 => DeviceJoin::decode(bytes).and_then(|join| join.verify(&public)),
            _ => StateInfo::decode(bytes).and_then(|info| info.verify(&record(&[1]))),
        };
        let tip = Tip {
            commits: commits(GROUP, 1, 2),
            leaves: vec![device(1)],
        };
        let small = StateInfo::sign(GROUP, &credential(1), tip, &signer(1)).unwrap();
        let all = [
            full_card(GROUP).encode(),
            join(GROUP).encode(),
            small.encode(),
        ];
        for (kind, bytes) in all.iter().enumerate() {
            genuine(kind, bytes).unwrap();
            for at in 0..bytes.len() {
                let mut bad = bytes.clone();
                bad[at] ^= 1 << (at % 8);
                assert!(genuine(kind, &bad).is_err(), "kind {kind} byte {at}");
                assert!(genuine(kind, &bytes[..at]).is_err());
            }
            assert!(genuine(kind, &[&bytes[..], &[0]].concat()).is_err());
        }
    }

    #[test]
    fn a_card_holds_only_what_the_app_can_use() {
        let sign = |queue: Option<QueueRefBody>, push: Option<Vec<u8>>, relay: Option<&str>| {
            let relay = relay.map(Into::into);
            DeviceCard::sign(GROUP, device(1), 1, queue, push, relay, &signer(1)).is_ok()
        };
        let relay = |bytes: usize| {
            let (a, b) = ("r".repeat(60), "r".repeat(bytes - 200));
            format!("https://{a}.{a}.{a}.{b}.example/")
        };
        let url = "u".repeat(2_048);
        assert_eq!(relay(256).len(), 256);
        assert!(sign(
            Some(queue(&url)),
            Some(vec![1; 1_024]),
            Some(&relay(256))
        ));
        assert!(!sign(None, None, Some(&relay(257))));
        assert!(!sign(Some(queue(&"u".repeat(2_049))), None, None));
        assert!(!sign(Some(queue("")), None, None));
        assert!(!sign(None, Some(vec![1; 1_025]), None));
        assert!(!sign(None, Some(vec![]), None));
        for relay in [
            "",
            "relay",
            "http://relay.example/",
            "https://10.0.0.1/",
            "https://a@relay.example/",
            // Not as a relay address is written.
            "https://relay.example",
            "HTTPS://relay.example/",
        ] {
            assert!(!sign(None, None, Some(relay)), "{relay}");
        }
        let serial = |serial| {
            DeviceCard::sign(GROUP, device(1), serial, None, None, None, &signer(1)).is_ok()
        };
        assert!(serial(i64::MAX as u64));
        assert!(!serial(i64::MAX as u64 + 1));
    }

    #[test]
    fn a_tip_with_a_gap_or_cut_short_is_refused() {
        let fine = |commits: Vec<(u64, CommitHash)>, leaves: usize| {
            let leaves = vec![device(1); leaves];
            StateInfo::sign(GROUP, &credential(1), Tip { commits, leaves }, &signer(1)).is_ok()
        };
        for (last, count) in [(0, 1), (30, 31), (31, 32), (32, 32), (5_000, 32)] {
            assert!(fine(commits(GROUP, last, count), 1), "{count} to {last}");
        }
        // Cut short, longer than 32, and none.
        for (last, count) in [(1, 1), (31, 31), (5_000, 31), (32, 33), (5_000, 33), (9, 0)] {
            assert!(!fine(commits(GROUP, last, count), 1), "{count} to {last}");
        }
        // The first state is the group's.
        assert!(!fine(vec![(0, CommitHash([1; 32]))], 1));
        type Change = fn(&mut Vec<(u64, CommitHash)>);
        let changes: [Change; 3] = [|c| c[31].0 += 1, |c| c.swap(4, 5), |c| c[7].0 = c[6].0];
        for change in changes {
            let mut bad = commits(GROUP, 100, 32);
            change(&mut bad);
            assert!(!fine(bad, 1));
        }
        assert!(fine(commits(GROUP, 1, 2), 120));
        assert!(!fine(commits(GROUP, 1, 2), 121));
    }
}

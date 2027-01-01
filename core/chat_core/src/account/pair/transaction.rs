//! Durable transaction records; no QR secret or reusable approval is stored.
use super::transfer::{self, Envelope, Payload, Receipt};
use crate::{
    CoreError,
    account::{
        DeviceKeys, FlowId, Generation, InstallationCert, InstallationId, PeerId, TxId,
        publication::{RecordState, SignedRecord},
        wire::{self, invalid},
    },
};
use minicbor::{Decoder, Encoder, data::Type};
use zeroize::Zeroizing;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExistingPin {
    pub peer: PeerId,
    pub installation: InstallationId,
    pub transport: [u8; 32],
}
impl ExistingPin {
    pub(crate) fn encode(&self, e: &mut Encoder<Vec<u8>>) {
        e.array(3)
            .unwrap()
            .bytes(&self.peer.0)
            .unwrap()
            .bytes(&self.installation.0)
            .unwrap()
            .bytes(&self.transport)
            .unwrap();
    }
    pub(crate) fn decode(d: &mut Decoder<'_>) -> Result<Self, CoreError> {
        wire::array(d, 3)?;
        Ok(Self {
            peer: PeerId(wire::bytes(d)?),
            installation: InstallationId(wire::bytes(d)?),
            transport: wire::bytes(d)?,
        })
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    DisclosurePossible,
    ReceiptVerified,
    PublishPending,
    Observed,
}
pub(crate) struct PairTransaction {
    pub tx: TxId,
    pub pin: ExistingPin,
    pub payload: Zeroizing<Vec<u8>>,
    pub approved_flow: FlowId,
    /// The handshake that was approved, for a new device added to the list `Payload::base`.
    /// Once that list was renewed, the mark of the list the approval was carried to (`carry`).
    pub approved_hash: [u8; 32],
    pub stage: Stage,
    pub receipt: Option<Receipt>,
    pub publication: Option<[u8; 32]>,
}
impl PairTransaction {
    fn copy_for_update(&self) -> Self {
        Self {
            tx: self.tx,
            pin: self.pin,
            payload: self.payload.clone(),
            approved_flow: self.approved_flow,
            approved_hash: self.approved_hash,
            stage: self.stage,
            receipt: self.receipt.clone(),
            publication: self.publication,
        }
    }
    /// A new approval, for adding the device to `list`.
    pub(crate) fn approve(&mut self, flow: FlowId, handshake: [u8; 32], list: [u8; 32]) {
        let carried = self.carried_to(list);
        self.approved_flow = flow;
        self.approved_hash = if carried { self.mark(list) } else { handshake };
    }
    /// The device may be added to `accepted`: it is the list the payload names, or a renewal of
    /// that list with the same devices.
    pub(crate) fn approves(&self, accepted: &SignedRecord) -> bool {
        Payload::base_of(&self.payload) == Some(accepted.hash) || self.carried_to(accepted.hash)
    }
    pub(crate) fn carried_to(&self, list: [u8; 32]) -> bool {
        self.approved_hash == self.mark(list)
    }
    fn mark(&self, list: [u8; 32]) -> [u8; 32] {
        let label = b"ChatProject/pair-base-renewed/v1".as_slice();
        transfer::hash(&[label, &self.tx.0, &self.approved_flow.0, &list].concat())
    }
    /// My accepted list went from `old` to `new`. Only the hash of the approved list is stored,
    /// so this moment is when a renewal can be told from a change. The approval goes along if it
    /// held for `old` and nothing but the times differs. No other list gets a mark, and one with
    /// other devices in between ends the chain.
    pub(crate) fn carry(&mut self, old: &SignedRecord, new: &SignedRecord) {
        let unmatched = self.receipt.as_ref().is_some_and(|r| {
            r.flow == self.approved_flow
                && r.handshake != self.approved_hash
                && !self.carried_to(old.hash)
        });
        if matches!(self.stage, Stage::DisclosurePossible | Stage::ReceiptVerified)
            && old.record.generation == new.record.generation
            && old.record.devices == new.record.devices
            && self.approves(old)
            && !unmatched
        {
            self.approved_hash = self.mark(new.hash);
        }
    }
    /// The receipt of the current approval is stored and `accepted` can take the device, or has
    /// it already: work for the next lookup that confirms `accepted`.
    pub(crate) fn waits(&self, accepted: &SignedRecord) -> bool {
        let Some(r) = self.receipt.as_ref().filter(|r| r.flow == self.approved_flow) else {
            return false;
        };
        let devices = &accepted.record.devices;
        match self.stage {
            Stage::DisclosurePossible | Stage::Observed => false,
            _ if devices.iter().any(|d| d.installation_id == r.installation) => true,
            Stage::PublishPending => false,
            Stage::ReceiptVerified => {
                devices.len() < 5
                    && self.approves(accepted)
                    && (r.handshake == self.approved_hash || self.carried_to(accepted.hash))
            }
        }
    }
    pub(crate) fn envelope(&self) -> Result<Envelope, CoreError> {
        Ok(Envelope {
            tx: self.tx,
            total: self.payload.len(),
            hash: transfer::hash(&self.payload),
        })
    }
    fn bytes(&self) -> Zeroizing<Vec<u8>> {
        let mut e = Encoder::new(Vec::with_capacity(self.payload.len() + 512));
        e.array(11)
            .unwrap()
            .u8(1)
            .unwrap()
            .bytes(&self.tx.0)
            .unwrap()
            .bytes(&self.pin.peer.0)
            .unwrap()
            .bytes(&self.pin.installation.0)
            .unwrap()
            .bytes(&self.pin.transport)
            .unwrap()
            .bytes(&self.payload)
            .unwrap()
            .bytes(&self.approved_flow.0)
            .unwrap()
            .bytes(&self.approved_hash)
            .unwrap()
            .u8(self.stage as u8)
            .unwrap();
        if let Some(r) = &self.receipt {
            e.bytes(&r.bytes()).unwrap();
        } else {
            e.null().unwrap();
        }
        if let Some(h) = self.publication {
            e.bytes(&h).unwrap();
        } else {
            e.null().unwrap();
        }
        Zeroizing::new(e.into_writer())
    }
    fn decode(input: &[u8]) -> Result<Self, CoreError> {
        let mut d = Decoder::new(input);
        wire::array(&mut d, 11)?;
        if wire::uint(&mut d)? != 1 {
            return Err(invalid());
        }
        let tx = TxId(wire::bytes(&mut d)?);
        let pin = ExistingPin {
            peer: PeerId(wire::bytes(&mut d)?),
            installation: InstallationId(wire::bytes(&mut d)?),
            transport: wire::bytes(&mut d)?,
        };
        let payload = Zeroizing::new(d.bytes().map_err(|_| invalid())?.to_vec());
        let p = Payload::decode(&payload)?;
        let approved_flow = FlowId(wire::bytes(&mut d)?);
        let approved_hash = wire::bytes(&mut d)?;
        let stage = match wire::uint(&mut d)? {
            0 => Stage::DisclosurePossible,
            1 => Stage::ReceiptVerified,
            2 => Stage::PublishPending,
            3 => Stage::Observed,
            _ => return Err(invalid()),
        };
        let receipt = if d.datatype().map_err(|_| invalid())? == Type::Null {
            d.null().map_err(|_| invalid())?;
            None
        } else {
            Some(Receipt::decode(d.bytes().map_err(|_| invalid())?)?)
        };
        let publication = transfer::optional(&mut d)?;
        if p.tx != tx
            || p.keys.peer_id() != pin.peer
            || receipt.as_ref().is_some_and(|r| {
                r.tx != tx
                    || r.payload_hash != transfer::hash(&payload)
                    || r.installation != p.cert.installation_id
            })
            || (stage != Stage::DisclosurePossible && receipt.is_none())
            || matches!(stage, Stage::PublishPending | Stage::Observed) != publication.is_some()
        {
            return Err(invalid());
        }
        let s = Self {
            tx,
            pin,
            payload,
            approved_flow,
            approved_hash,
            stage,
            receipt,
            publication,
        };
        wire::canonical(input, &s.bytes())?;
        Ok(s)
    }
}
#[derive(Clone)]
pub(crate) struct Origin {
    pub tx: TxId,
    pub pin: ExistingPin,
    pub cert: InstallationCert,
    pub generation: Generation,
    pub base: [u8; 32],
    pub hash: [u8; 32],
    pub receipt: Receipt,
}
impl Origin {
    pub(crate) fn bytes(&self) -> Vec<u8> {
        let mut e = Encoder::new(Vec::new());
        e.array(8)
            .unwrap()
            .u8(1)
            .unwrap()
            .bytes(&self.tx.0)
            .unwrap();
        self.pin.encode(&mut e);
        e.bytes(&self.cert.to_bytes())
            .unwrap()
            .bytes(&self.generation.0)
            .unwrap()
            .bytes(&self.base)
            .unwrap()
            .bytes(&self.hash)
            .unwrap()
            .bytes(&self.receipt.bytes())
            .unwrap();
        e.into_writer()
    }
    pub(crate) fn decode(input: &[u8]) -> Result<Self, CoreError> {
        let mut d = Decoder::new(input);
        wire::array(&mut d, 8)?;
        if wire::uint(&mut d)? != 1 {
            return Err(invalid());
        }
        let s = Self {
            tx: TxId(wire::bytes(&mut d)?),
            pin: ExistingPin::decode(&mut d)?,
            cert: InstallationCert::from_bytes(d.bytes().map_err(|_| invalid())?)?,
            generation: Generation(wire::bytes(&mut d)?),
            base: wire::bytes(&mut d)?,
            hash: wire::bytes(&mut d)?,
            receipt: Receipt::decode(d.bytes().map_err(|_| invalid())?)?,
        };
        crate::account::verify_cert(&s.cert, s.pin.peer)?;
        if s.receipt.tx != s.tx
            || s.receipt.payload_hash != s.hash
            || s.receipt.installation != s.cert.installation_id
        {
            return Err(invalid());
        }
        wire::canonical(input, &s.bytes())?;
        Ok(s)
    }
}
#[derive(Default)]
pub(crate) struct PairState {
    pub existing: Vec<PairTransaction>,
    pub origin: Option<Origin>,
}
impl PairState {
    pub(crate) fn copy_for_update(&self) -> Self {
        Self {
            existing: self
                .existing
                .iter()
                .map(PairTransaction::copy_for_update)
                .collect(),
            origin: self.origin.clone(),
        }
    }
    pub(crate) fn unfinished(&self) -> usize {
        self.existing.iter().filter(|t| t.stage != Stage::Observed).count()
    }
    pub(crate) fn admit_new(&self, pending: usize) -> Result<(), CoreError> {
        if self.existing.len() >= 256 {
            return Err(CoreError::new(crate::ErrorCode::PairHistoryFull, "Retained pairing history capacity reached"));
        }
        // Reserve one additional intent for publishing the newly received device.
        if pending != 0 || self.unfinished() + pending >= 31 {
            return Err(CoreError::new(crate::ErrorCode::StorageFull, "Pending account operation capacity reached"));
        }
        Ok(())
    }
    pub(crate) fn encode(&self) -> Zeroizing<Vec<u8>> {
        let capacity = 64
            + self
                .existing
                .iter()
                .map(|t| t.payload.len() + 512)
                .sum::<usize>()
            + 1024;
        let mut e = Encoder::new(Vec::with_capacity(capacity));
        e.array(3)
            .unwrap()
            .u8(1)
            .unwrap()
            .array(self.existing.len() as u64)
            .unwrap();
        for t in &self.existing {
            e.bytes(&t.bytes()).unwrap();
        }
        if let Some(o) = &self.origin {
            e.bytes(&o.bytes()).unwrap();
        } else {
            e.null().unwrap();
        }
        Zeroizing::new(e.into_writer())
    }
    pub(crate) fn decode(
        input: &[u8],
        peer: PeerId,
        device: &DeviceKeys,
        pending: usize,
    ) -> Result<Self, CoreError> {
        let mut d = Decoder::new(input);
        wire::array(&mut d, 3)?;
        if wire::uint(&mut d)? != 1 {
            return Err(invalid());
        }
        let n = d.array().map_err(|_| invalid())?.ok_or_else(invalid)? as usize;
        if n > 256 {
            return Err(invalid());
        }
        let mut s = Self::default();
        for _ in 0..n {
            let t = PairTransaction::decode(d.bytes().map_err(|_| invalid())?)?;
            if t.pin
                != (ExistingPin {
                    peer,
                    installation: device.installation_id(),
                    transport: device.transport_public_key(),
                })
                || s.existing
                    .iter()
                    .any(|old| old.tx == t.tx)
            {
                return Err(invalid());
            }
            s.existing.push(t);
        }
        if s.unfinished() + pending > 32 { return Err(invalid()); }
        s.origin = if d.datatype().map_err(|_| invalid())? == Type::Null {
            d.null().map_err(|_| invalid())?;
            None
        } else {
            Some(Origin::decode(d.bytes().map_err(|_| invalid())?)?)
        };
        if s.origin.as_ref().is_some_and(|o| {
            o.pin.peer != peer
                || o.cert.installation_id != device.installation_id()
                || o.cert.transport_public_key != device.transport_public_key()
        }) {
            return Err(invalid());
        }
        wire::canonical(input, &s.encode())?;
        Ok(s)
    }
}

pub(crate) struct CandidatePinned {
    pub device: DeviceKeys,
    pub revision: u64,
    pub pin: ExistingPin,
    pub envelope: Envelope,
}
pub(crate) struct PendingImport {
    pub device: DeviceKeys,
    pub revision: u64,
    pub pin: ExistingPin,
    pub payload: Zeroizing<Vec<u8>>,
    pub receipt: Receipt,
    pub records: RecordState,
}
impl PendingImport {
    /// The newest list of this generation that is kept. Earlier versions kept every list after an
    /// older one as the conflict, so it can be there.
    pub(crate) fn newest(&self) -> Option<&SignedRecord> {
        let held = self.records.conflict.iter();
        held.filter(|c| c.record.generation == self.records.generation)
            .chain(&self.records.accepted)
            .max_by_key(|r| r.seq)
    }
    /// `found` cannot follow the lists seen: another generation, or another list at the seq of
    /// `kept`.
    pub(crate) fn contradicts(&self, found: &SignedRecord, kept: Option<&SignedRecord>) -> bool {
        found.record.generation != self.records.generation
            || kept.is_some_and(|k| k.seq == found.seq && k.hash != found.hash)
    }
    /// The account whose list makes this device active. An error once no later list can: a real
    /// conflict (another generation, or another list at the same seq), or the existing device is
    /// no longer in the list.
    pub(crate) fn awaited(&self) -> Result<PeerId, CoreError> {
        let accepted = self.records.accepted.as_ref();
        if self.records.conflict.as_ref().is_some_and(|c| self.contradicts(c, accepted)) {
            return Err(CoreError::new(crate::ErrorCode::RecordConflict, "The account list changed"));
        }
        if self.newest().is_some_and(|a| {
            !a.record.devices.iter().any(|d| {
                d.installation_id == self.pin.installation
                    && d.transport_public_key == self.pin.transport
            })
        }) {
            return Err(CoreError::new(
                crate::ErrorCode::AccountRestricted,
                "The existing device is no longer in the list",
            ));
        }
        Ok(self.pin.peer)
    }
    pub(crate) fn origin(&self) -> Result<Origin, CoreError> {
        let p = Payload::decode(&self.payload)?;
        Ok(Origin {
            tx: p.tx,
            pin: self.pin,
            cert: p.cert.clone(),
            generation: p.generation,
            base: p.base,
            hash: transfer::hash(&self.payload),
            receipt: self.receipt.clone(),
        })
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;
    use crate::account::{Secret32, derive_account, derive_device, sign_cert, DeviceKind};

    #[test]
    fn retained_history_and_unfinished_intents_have_separate_bounded_budgets() {
        let keys = derive_account(&Secret32::from([7; 32])).unwrap();
        let device = derive_device(Secret32::from([8; 32])).unwrap();
        let cert = sign_cert(&keys, &device, DeviceKind::Desktop, 1000).unwrap();
        let mut state = PairState::default();
        for i in 0..256u16 {
            let mut tx = TxId([0; 16]);
            tx.0[..2].copy_from_slice(&i.to_be_bytes());
            let payload = Payload::encode_parts(tx, &keys, &cert, Generation([3; 16]), [4; 32], &[]);
            let receipt = Receipt::sign(tx, transfer::hash(&payload), &device, FlowId([5; 16]), [6; 32]);
            state.existing.push(PairTransaction {
                tx, pin: ExistingPin { peer: keys.peer_id(), installation: device.installation_id(), transport: device.transport_public_key() },
                payload, approved_flow: FlowId([5; 16]), approved_hash: [6; 32], stage: Stage::Observed,
                receipt: Some(receipt), publication: Some([9; 32]),
            });
            if i == 31 {
                assert!(state.admit_new(0).is_ok());
                assert!(PairState::decode(&state.encode(), keys.peer_id(), &device, 32).is_ok());
            }
        }
        assert_eq!(state.admit_new(0).unwrap_err().code, crate::ErrorCode::PairHistoryFull);
        let decoded = PairState::decode(&state.encode(), keys.peer_id(), &device, 32).unwrap();
        assert_eq!(decoded.existing.len(), 256);
        assert_eq!(decoded.existing[0].payload, state.existing[0].payload);
        assert_eq!(decoded.existing[0].envelope().unwrap().tx, state.existing[0].tx);
        let original_tx = state.existing[0].tx;
        state.existing[0].tx = TxId([99; 16]);
        assert!(PairState::decode(&state.encode(), keys.peer_id(), &device, 0).is_err());
        state.existing[0].tx = original_tx;
        let mut duplicate = Encoder::new(Vec::new());
        duplicate.array(3).unwrap().u8(1).unwrap().array(2).unwrap()
            .bytes(&state.existing[0].bytes()).unwrap()
            .bytes(&state.existing[0].bytes()).unwrap().null().unwrap();
        assert!(PairState::decode(&duplicate.into_writer(), keys.peer_id(), &device, 0).is_err());
        let mut oversized = Encoder::new(Vec::new());
        oversized.array(3).unwrap().u8(1).unwrap().array(257).unwrap();
        assert!(PairState::decode(&oversized.into_writer(), keys.peer_id(), &device, 0).is_err());
        state.existing.truncate(32);
        for entry in &mut state.existing {
            entry.stage = Stage::DisclosurePossible;
            entry.receipt = None;
            entry.publication = None;
        }
        assert_eq!(state.admit_new(0).unwrap_err().code, crate::ErrorCode::StorageFull);
        assert!(PairState::decode(&state.encode(), keys.peer_id(), &device, 0).is_ok());
        assert!(PairState::decode(&state.encode(), keys.peer_id(), &device, 1).is_err());
    }
}

#[cfg(test)]
mod awaited_tests {
    use super::*;
    use crate::account::{
        DeviceKind, IdentityRecord, PublicationState, RecordDevice, Secret32, derive_account,
        derive_device, record_packet,
    };

    /// Which saved conflicts end the wait for the list, by generation, seq and devices.
    #[test]
    fn only_a_contradicting_list_ends_the_wait() {
        let keys = derive_account(&Secret32::from([7; 32])).unwrap();
        let (existing, new) = ([1u8; 32], [2u8; 32]);
        let device = |id: [u8; 32]| RecordDevice {
            installation_id: InstallationId(id),
            transport_public_key: id,
            kind: DeviceKind::Desktop,
        };
        let list = |generation: u8, seq: u64, devices: &[[u8; 32]]| {
            let record = IdentityRecord {
                generation: Generation([generation; 16]),
                issued_at: 1000,
                expires_at: 2000,
                devices: devices.iter().copied().map(device).collect(),
            };
            SignedRecord::new(record_packet(&keys, &record, seq).unwrap(), keys.peer_id()).unwrap()
        };
        let candidate = Secret32::from([8; 32]);
        for (name, conflict, ends) in [
            ("none", None, None),
            ("older", Some(list(3, 10, &[existing])), None),
            ("newer with the new device", Some(list(3, 30, &[existing, new])), None),
            (
                "newer without the existing device",
                Some(list(3, 30, &[new])),
                Some(crate::ErrorCode::AccountRestricted),
            ),
            (
                "same seq, another list",
                Some(list(3, 20, &[existing, new])),
                Some(crate::ErrorCode::RecordConflict),
            ),
            (
                "older, another generation",
                Some(list(4, 10, &[existing])),
                Some(crate::ErrorCode::RecordConflict),
            ),
            (
                "newer, another generation",
                Some(list(4, 30, &[existing, new])),
                Some(crate::ErrorCode::RecordConflict),
            ),
        ] {
            let import = PendingImport {
                device: derive_device(Secret32::from(*candidate.as_bytes())).unwrap(),
                revision: 1,
                pin: ExistingPin {
                    peer: keys.peer_id(),
                    installation: InstallationId(existing),
                    transport: existing,
                },
                payload: Zeroizing::new(vec![]),
                receipt: Receipt::sign(
                    TxId([4; 16]),
                    [5; 32],
                    &derive_device(Secret32::from(*candidate.as_bytes())).unwrap(),
                    FlowId([6; 16]),
                    [9; 32],
                ),
                records: RecordState {
                    generation: Generation([3; 16]),
                    observed_seq: 30,
                    accepted: Some(list(3, 20, &[existing])),
                    conflict,
                    allocated_seq: 0,
                    tombstones: vec![],
                    pending: vec![],
                    state: PublicationState::Conflict,
                    gone: vec![],
                    brings_back: false,
                },
            };
            assert_eq!(import.awaited().err().map(|e| e.code), ends, "{name}");
        }
    }
}

#[cfg(test)]
mod carry_tests {
    use super::*;
    use crate::account::{
        AccountKeys, DeviceKind, IdentityRecord, RecordDevice, Secret32, derive_account,
        derive_device, record_packet, sign_cert,
    };

    const FLOW: FlowId = FlowId([5; 16]);
    const HANDSHAKE: [u8; 32] = [6; 32];

    fn keys() -> AccountKeys {
        derive_account(&Secret32::from([7; 32])).unwrap()
    }
    fn list(generation: u8, seq: u64, devices: &[[u8; 32]]) -> SignedRecord {
        let device = |id: &[u8; 32]| RecordDevice {
            installation_id: InstallationId(*id),
            transport_public_key: *id,
            kind: DeviceKind::Desktop,
        };
        let record = IdentityRecord {
            generation: Generation([generation; 16]),
            issued_at: 1000 + seq,
            expires_at: 9000 + seq,
            devices: devices.iter().map(device).collect(),
        };
        let packet = record_packet(&keys(), &record, seq).unwrap();
        SignedRecord::new(packet, keys().peer_id()).unwrap()
    }
    fn receipt(t: &PairTransaction, flow: FlowId, handshake: [u8; 32]) -> Receipt {
        let device = derive_device(Secret32::from([8; 32])).unwrap();
        Receipt::sign(t.tx, transfer::hash(&t.payload), &device, flow, handshake)
    }
    /// A link approved for `base`, whose receipt is stored.
    fn received(base: &SignedRecord) -> PairTransaction {
        let keys = keys();
        let device = derive_device(Secret32::from([8; 32])).unwrap();
        let cert = sign_cert(&keys, &device, DeviceKind::Desktop, 1000).unwrap();
        let tx = TxId([4; 16]);
        let generation = base.record.generation;
        let mut t = PairTransaction {
            tx,
            pin: ExistingPin {
                peer: keys.peer_id(),
                installation: InstallationId([1; 32]),
                transport: [1; 32],
            },
            payload: Payload::encode_parts(tx, &keys, &cert, generation, base.hash, &[]),
            approved_flow: FLOW,
            approved_hash: HANDSHAKE,
            stage: Stage::ReceiptVerified,
            receipt: None,
            publication: None,
        };
        t.receipt = Some(receipt(&t, FLOW, HANDSHAKE));
        t
    }

    #[test]
    fn an_approval_follows_renewals_of_its_list_and_no_other_list() {
        let (e, other) = ([1; 32], [2; 32]);
        let approved = list(3, 10, &[e]);
        for (name, lists, holds) in [
            ("renewed", vec![list(3, 20, &[e])], true),
            ("renewed twice", vec![list(3, 20, &[e]), list(3, 30, &[e])], true),
            ("a device added", vec![list(3, 20, &[e, other])], false),
            ("another device", vec![list(3, 20, &[other])], false),
            ("another generation", vec![list(4, 20, &[e])], false),
            (
                "a device added and removed again",
                vec![list(3, 20, &[e, other]), list(3, 30, &[e])],
                false,
            ),
        ] {
            let mut t = received(&approved);
            assert!(t.waits(&approved), "{name}");
            let mut old = &approved;
            for new in &lists {
                t.carry(old, new);
                old = new;
            }
            assert_eq!(t.waits(old), holds, "{name}");
            assert_eq!(t.approves(old), holds, "{name}");
            // The same device list that this device did not see follow the approved one.
            assert!(!t.waits(&list(3, 40, &[e])), "{name}");
            // It is stored in the same form as before.
            assert_eq!(PairTransaction::decode(&t.bytes()).unwrap().waits(old), holds, "{name}");
        }
    }

    #[test]
    fn only_the_receipt_of_the_latest_approval_waits() {
        let approved = list(3, 10, &[[1; 32]]);
        let renewed = list(3, 20, &[[1; 32]]);
        let mut t = received(&approved);
        t.carry(&approved, &renewed);
        // A resume that is approved again: the approval is for the renewed list as well.
        let flow = FlowId([9; 16]);
        t.approve(flow, [10; 32], renewed.hash);
        assert!(t.approves(&renewed));
        assert!(!t.waits(&renewed), "the first receipt no longer counts");
        t.receipt = Some(receipt(&t, flow, [10; 32]));
        assert!(t.waits(&renewed));

        let mut t = received(&approved);
        t.receipt = Some(receipt(&t, FLOW, [11; 32]));
        assert!(!t.waits(&approved), "a receipt over another handshake");
        t.carry(&approved, &renewed);
        assert!(!t.waits(&renewed), "a renewal does not make it count");
    }
}

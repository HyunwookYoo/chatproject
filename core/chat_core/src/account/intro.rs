//! Invite-consent state: the inviter's issued invites, the invitee's pending
//! introduction, and the accounts this device deleted as contacts. Rules are pure;
//! the account actor applies results.
use super::{InstallationId, PeerId, wire};
use crate::{CoreError, mls::wire::IntroResult};
use minicbor::{Decoder, Encoder};
use zeroize::{Zeroize, Zeroizing};
pub(crate) const INVITE_SKEW_S: u64 = 300;
pub(crate) const MAX_ISSUED_INVITES: usize = 32;
/// The invitee tries a pending introduction (dial, lookup or send) again after this long.
pub(crate) const INTRO_RETRY_MS: u64 = 30_000;
/// When an introduction's own lookup finds the inviting device, its dial waits this long
/// instead of the rest of the retry window. A session made meanwhile (the other side dialing
/// at the same moment) carries the introduction instead: two dials that cross replace each
/// other's sessions.
pub(crate) const INTRO_DIAL_GRACE_MS: u64 = 3_000;
/// A group setup the peer refused while an introduction to it is pending waits this long.
pub(crate) const INTRO_WAIT_MS: u64 = 30_000;
/// Sends in a row that got no answer end an introduction.
pub(crate) const INTRO_SILENT_LIMIT: u8 = 3;
/// Deleted contacts remembered; past this the earliest deleted is forgotten.
pub(crate) const MAX_REMOVED_PEERS: usize = 64;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InviteUse {
    Reusable,
    Single,
    Bound(PeerId),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct IssuedInvite {
    pub usage: InviteUse,
    pub nonce: [u8; 16],
    pub issued_at: u64,
    pub expires_at: u64,
}
fn ended(expires_at: u64, now: u64) -> bool {
    now >= expires_at.saturating_add(INVITE_SKEW_S)
}
/// In creation order, no duplicate nonce, at most `MAX_ISSUED_INVITES`.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct IssuedInvites(Vec<IssuedInvite>);
impl IssuedInvites {
    /// Drops ended entries and any entry with the same nonce, then the oldest when full, then
    /// appends.
    pub(crate) fn issue(&mut self, invite: IssuedInvite, now: u64) {
        debug_assert!(invite.issued_at < invite.expires_at);
        self.0
            .retain(|i| i.nonce != invite.nonce && !ended(i.expires_at, now));
        if self.0.len() >= MAX_ISSUED_INVITES {
            self.0.remove(0);
        }
        self.0.push(invite);
    }
    pub(crate) fn check(&self, nonce: &[u8; 16], now: u64) -> Result<IssuedInvite, IntroResult> {
        let invite = *self
            .0
            .iter()
            .find(|i| i.nonce == *nonce)
            .ok_or(IntroResult::Unknown)?;
        if ended(invite.expires_at, now) {
            return Err(IntroResult::Expired);
        }
        Ok(invite)
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    #[allow(dead_code)] // Read only by tests and the `intro_test_issued` hook.
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
    pub(crate) fn bind(&mut self, nonce: [u8; 16], peer: PeerId) {
        let entry = self.0.iter_mut().find(|i| i.nonce == nonce).expect("checked invite");
        debug_assert_eq!(entry.usage, InviteUse::Single);
        entry.usage = InviteUse::Bound(peer);
    }
    /// Reusable entries retain their three fields. A fourth field is null until
    /// this installation accepts the first new contact, then its account ID.
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new(Vec::with_capacity(9 + self.0.len() * 70));
        e.array(self.0.len() as u64).unwrap();
        for i in &self.0 {
            e.array(if i.usage == InviteUse::Reusable { 3 } else { 4 })
                .unwrap()
                .bytes(&i.nonce)
                .unwrap()
                .u64(i.issued_at)
                .unwrap()
                .u64(i.expires_at)
                .unwrap();
            match i.usage {
                InviteUse::Reusable => continue,
                InviteUse::Single => e.null().unwrap(),
                InviteUse::Bound(peer) => e.bytes(&peer.0).unwrap(),
            };
        }
        e.into_writer()
    }
    pub(crate) fn decode(input: &[u8]) -> Result<Self, CoreError> {
        let mut d = Decoder::new(input);
        let n = d
            .array()
            .map_err(|_| wire::invalid())?
            .ok_or_else(wire::invalid)?;
        if n == 0 || n > MAX_ISSUED_INVITES as u64 {
            return Err(wire::invalid());
        }
        let mut list = Self(Vec::with_capacity(n as usize));
        for _ in 0..n {
            let fields = d.array().map_err(|_| wire::invalid())?;
            let invite = IssuedInvite {
                nonce: wire::bytes(&mut d)?,
                issued_at: wire::uint(&mut d)?,
                expires_at: wire::uint(&mut d)?,
                usage: match fields {
                    Some(3) => InviteUse::Reusable,
                    Some(4) if d.datatype().map_err(|_| wire::invalid())? == minicbor::data::Type::Null => {
                        d.null().map_err(|_| wire::invalid())?;
                        InviteUse::Single
                    }
                    Some(4) => InviteUse::Bound(PeerId(wire::bytes(&mut d)?)),
                    _ => return Err(wire::invalid()),
                },
            };
            if invite.issued_at >= invite.expires_at
                || list.0.iter().any(|i| i.nonce == invite.nonce)
            {
                return Err(wire::invalid());
            }
            list.0.push(invite);
        }
        wire::canonical(input, &list.encode())?;
        Ok(list)
    }
}
/// The invitee's introduction to the inviting installation, kept until it ends.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct PendingIntro {
    pub to: InstallationId,
    pub nonce: [u8; 16],
    pub expires_at: u64,
    pub name: Option<String>,
}
impl PendingIntro {
    pub(crate) fn ended(&self, now: u64) -> bool {
        ended(self.expires_at, now)
    }
}
impl Zeroize for PendingIntro {
    fn zeroize(&mut self) {
        self.to.0.zeroize();
        self.nonce.zeroize();
        self.expires_at.zeroize();
        self.name.zeroize();
    }
}
/// An account deleted as a contact, and when (unix seconds).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RemovedPeer {
    pub peer: PeerId,
    pub removed_at: u64,
}
impl Zeroize for RemovedPeer {
    fn zeroize(&mut self) {
        self.peer.0.zeroize();
        self.removed_at.zeroize();
    }
}
/// In the order recorded, no duplicate peer, at most `MAX_REMOVED_PEERS`. Whom this device
/// deleted is as private as its contacts: cleared on drop.
#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct RemovedPeers(Vec<RemovedPeer>);
impl Drop for RemovedPeers {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}
impl RemovedPeers {
    /// Drops any entry of `peer`, then the earliest when full, then appends `(peer, now)`.
    pub(crate) fn record(&mut self, peer: PeerId, now: u64) {
        self.remove(peer);
        if self.0.len() >= MAX_REMOVED_PEERS {
            self.0.remove(0);
        }
        self.0.push(RemovedPeer {
            peer,
            removed_at: now,
        });
    }
    /// Whether `peer` was in the list.
    pub(crate) fn remove(&mut self, peer: PeerId) -> bool {
        let before = self.0.len();
        self.0.retain(|r| r.peer != peer);
        self.0.len() != before
    }
    pub(crate) fn contains(&self, peer: PeerId) -> bool {
        self.peers().any(|p| p == peer)
    }
    pub(crate) fn peers(&self) -> impl Iterator<Item = PeerId> + '_ {
        self.0.iter().map(|r| r.peer)
    }
    /// Whether an invite issued at `issued_at` may not add `peer` again: it was made by the time
    /// `peer` was deleted.
    pub(crate) fn blocks(&self, peer: PeerId, issued_at: u64) -> bool {
        self.0
            .iter()
            .any(|r| r.peer == peer && issued_at <= r.removed_at)
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }
    /// `[[peer, removed_at], ...]`
    pub(crate) fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(9 + self.0.len() * 44));
        let mut e = Encoder::new(&mut *bytes);
        e.array(self.0.len() as u64).unwrap();
        for r in &self.0 {
            e.array(2)
                .unwrap()
                .bytes(&r.peer.0)
                .unwrap()
                .u64(r.removed_at)
                .unwrap();
        }
        bytes
    }
    pub(crate) fn decode(input: &[u8]) -> Result<Self, CoreError> {
        let mut d = Decoder::new(input);
        let n = d
            .array()
            .map_err(|_| wire::invalid())?
            .ok_or_else(wire::invalid)?;
        if n == 0 || n > MAX_REMOVED_PEERS as u64 {
            return Err(wire::invalid());
        }
        let mut list = Self(Vec::with_capacity(n as usize));
        for _ in 0..n {
            wire::array(&mut d, 2)?;
            let peer = PeerId(wire::bytes(&mut d)?);
            let removed_at = wire::uint(&mut d)?;
            if list.contains(peer) {
                return Err(wire::invalid());
            }
            list.0.push(RemovedPeer { peer, removed_at });
        }
        wire::canonical(input, &list.encode())?;
        Ok(list)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn inv(n: u8, expires_at: u64) -> IssuedInvite {
        IssuedInvite { usage: InviteUse::Reusable, nonce: [n; 16], issued_at: 0, expires_at }
    }
    #[test]
    fn issue_prunes_expired_then_evicts_oldest_at_32() {
        let mut l = IssuedInvites::default();
        l.issue(inv(0, 100), 0);
        l.issue(inv(1, 1000), 400); // 100+300 <= 400: [0;16] is pruned.
        assert_eq!(
            (l.len(), l.check(&[0; 16], 400).map(|i| i.nonce)),
            (1, Err(IntroResult::Unknown))
        );
        for n in 2..=32u8 {
            l.issue(inv(n, 2000 + u64::from(n)), 400);
        }
        assert_eq!(l.len(), 32);
        l.issue(inv(99, 5000), 400);
        // The first one made, [1;16], is evicted.
        assert_eq!(
            (l.len(), l.check(&[1; 16], 400).map(|i| i.nonce)),
            (32, Err(IntroResult::Unknown))
        );
        assert_eq!(l.check(&[2; 16], 400).map(|i| i.nonce), Ok([2; 16]));
        assert_eq!(l.check(&[99; 16], 400).map(|i| i.nonce), Ok([99; 16]));
    }
    #[test]
    fn check_accepts_until_expiry_plus_300_and_returns_the_entry() {
        let mut l = IssuedInvites::default();
        l.issue(IssuedInvite { usage: InviteUse::Reusable, nonce: [5; 16], issued_at: 7, expires_at: 1000 }, 0);
        assert_eq!(l.check(&[5; 16], 1299).map(|i| i.issued_at), Ok(7));
        assert_eq!(l.check(&[5; 16], 1300).map(|i| i.issued_at), Err(IntroResult::Expired));
        assert_eq!(l.check(&[6; 16], 10).map(|i| i.issued_at), Err(IntroResult::Unknown));
    }
    #[test]
    fn issued_list_preserves_single_and_bound_entries_alongside_legacy_invites() {
        let mut list = IssuedInvites::default();
        list.issue(inv(1, 100), 0);
        for n in [2, 3] {
            list.issue(IssuedInvite { usage: InviteUse::Single, ..inv(n, 100) }, 0);
        }
        list.bind([2; 16], PeerId([4; 32]));
        let mut bytes = list.encode();
        let decoded = IssuedInvites::decode(&bytes).unwrap();
        assert_eq!(decoded.check(&[1; 16], 0).unwrap().usage, InviteUse::Reusable);
        assert_eq!(decoded.check(&[2; 16], 0).unwrap().usage, InviteUse::Bound(PeerId([4; 32])));
        assert_eq!(decoded.check(&[3; 16], 0).unwrap().usage, InviteUse::Single);
        *bytes.last_mut().unwrap() = 0;
        assert!(IssuedInvites::decode(&bytes).is_err());
    }
    #[test]
    fn issued_list_codec_rejects_empty_duplicate_33_and_bad_times() {
        let one = IssuedInvites(vec![inv(1, 100)]).encode();
        let mut expected = vec![0x81, 0x83, 0x50];
        expected.extend([1; 16]);
        expected.extend([0x00, 0x18, 100]);
        assert_eq!(one, expected);
        // Reverse nonce order: decode keeps the creation order, it does not sort.
        let list = IssuedInvites((0..32u8).rev().map(|n| inv(n, 100 + u64::from(n))).collect());
        let bytes = list.encode();
        let decoded = IssuedInvites::decode(&bytes).unwrap();
        assert!(decoded == list);
        assert_eq!(decoded.encode(), bytes);
        let rejects = |v: Vec<IssuedInvite>| IssuedInvites::decode(&IssuedInvites(v).encode()).is_err();
        assert!(rejects(vec![]));
        assert!(rejects(vec![inv(1, 10), inv(1, 20)]));
        assert!(rejects((0..33).map(|n| inv(n, 10)).collect()));
        assert!(rejects(vec![IssuedInvite { usage: InviteUse::Reusable, nonce: [1; 16], issued_at: 10, expires_at: 10 }]));
        assert!(rejects(vec![IssuedInvite { usage: InviteUse::Reusable, nonce: [1; 16], issued_at: 11, expires_at: 10 }]));
        let mut trailing = one.clone();
        trailing.push(0);
        assert!(IssuedInvites::decode(&trailing).is_err());
        let mut nonminimal = one;
        nonminimal.splice(0..1, [0x98, 1]);
        assert!(IssuedInvites::decode(&nonminimal).is_err());
    }
    #[test]
    fn pending_intro_ends_at_expiry_plus_300() {
        let intro = PendingIntro { to: InstallationId([1; 32]), nonce: [2; 16], expires_at: 1000, name: None };
        assert!(!intro.ended(1299));
        assert!(intro.ended(1300));
    }
    fn p(n: u8) -> PeerId {
        PeerId([n; 32])
    }
    #[test]
    fn removed_record_moves_to_end_and_evicts_oldest_at_64() {
        let mut r = RemovedPeers::default();
        for n in 0..64u8 {
            r.record(p(n), 100 + u64::from(n));
        }
        // Recording one again moves it to the end; the count stays.
        r.record(p(0), 500);
        assert_eq!(r.len(), 64);
        // Full: p(1), now first, is evicted.
        r.record(p(99), 600);
        assert!(!r.contains(p(1)) && r.contains(p(0)) && r.contains(p(99)));
        assert!(r.remove(p(99)) && !r.remove(p(99)));
    }
    #[test]
    fn removed_blocks_only_invites_issued_by_removal_time() {
        let mut r = RemovedPeers::default();
        r.record(p(1), 1000);
        assert!(r.blocks(p(1), 999) && r.blocks(p(1), 1000));
        assert!(!r.blocks(p(1), 1001));
        assert!(!r.blocks(p(2), 0));
    }
    #[test]
    fn removed_list_codec_rejects_empty_duplicate_and_65() {
        let entry = |n: u8, at: u64| RemovedPeer {
            peer: p(n),
            removed_at: at,
        };
        let one = RemovedPeers(vec![entry(1, 100)]).encode();
        let mut expected = vec![0x81, 0x82, 0x58, 32];
        expected.extend([1; 32]);
        expected.extend([0x18, 100]);
        assert_eq!(*one, expected);
        // Reverse peer order: decode keeps the order recorded, it does not sort.
        let list = RemovedPeers((0..64u8).rev().map(|n| entry(n, u64::from(n))).collect());
        let bytes = list.encode();
        let decoded = RemovedPeers::decode(&bytes).unwrap();
        assert!(decoded == list);
        assert_eq!(decoded.encode(), bytes);
        let rejects =
            |v: Vec<RemovedPeer>| RemovedPeers::decode(&RemovedPeers(v).encode()).is_err();
        assert!(rejects(vec![]));
        assert!(rejects(vec![entry(1, 10), entry(1, 20)]));
        assert!(rejects((0..65).map(|n| entry(n, 10)).collect()));
        let mut trailing = one.clone();
        trailing.push(0);
        assert!(RemovedPeers::decode(&trailing).is_err());
    }
}

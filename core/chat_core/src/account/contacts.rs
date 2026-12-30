//! Canonical durable local contacts. Invite hints do not authorize devices.
use super::{
    ContactView, IdentityRecord, InstallationId, PeerId, intro::PendingIntro, invite::validate_name,
    safety_digest, wire,
};
use crate::CoreError;
use minicbor::{Decoder, Encoder, data::Type};
use zeroize::{Zeroize, Zeroizing};
pub(crate) const MAX_CONTACTS: usize = 1000;
/// Of a contact, the devices that are out since last. A list has at most 5.
const MAX_LEFT: usize = 16;
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Contact {
    pub peer: PeerId,
    pub alias: String,
    pub verified_digest: Option<[u8; 32]>,
    pub known_installation: Option<InstallationId>,
    pub new_device: bool,
    pub intro: Option<PendingIntro>,
    /// The devices that this app knows are out, the last one last: it saw them leave the accepted list,
    /// or a group said that the contact revoked them (`keep_out`). The accepted list may still name one
    /// of those. Only the user lets one in again. The groups do not go by this: they agree on what
    /// everybody there can see.
    pub left: Vec<InstallationId>,
    /// When the person chose `alias` (ms). 0: not known, or the name was not theirs (`outranks`).
    pub named_at: u64,
}
impl Zeroize for Contact {
    fn zeroize(&mut self) {
        self.peer.0.zeroize();
        self.alias.zeroize();
        self.verified_digest.zeroize();
        if let Some(id) = &mut self.known_installation {
            id.0.zeroize();
        }
        self.new_device.zeroize();
        self.intro.zeroize();
        for id in &mut self.left {
            id.0.zeroize();
        }
        self.named_at.zeroize();
    }
}
impl Drop for Contact {
    fn drop(&mut self) {
        self.zeroize();
    }
}
impl Contact {
    /// Shows that there is a new device if `after`, the list that is accepted now, names one that
    /// `before` did not and that was not out (`left`), and keeps which ones leave with it. Only the user
    /// takes a list that names one that is out (`RemoteRecord::weigh`), so that it is in from now on.
    pub(crate) fn list_changed(&mut self, before: &IdentityRecord, after: &IdentityRecord) {
        let lists = |list: &IdentityRecord, id| list.devices.iter().any(|d| d.installation_id == id);
        let known = |id| lists(before, id) || self.left.contains(&id);
        let added = after.devices.iter().find(|d| !known(d.installation_id));
        self.left.retain(|id| !lists(after, *id));
        let gone = before.devices.iter().map(|d| d.installation_id);
        self.keep_out(gone.filter(|id| !lists(after, *id)), Some(after));
        let Some(added) = added else {
            return;
        };
        self.new_device = true;
        // Stored together (`decode`).
        let known = before.devices.first().unwrap_or(added);
        self.known_installation.get_or_insert(known.installation_id);
    }
    /// The person chose this name at `now` (ms).
    pub(crate) fn rename(&mut self, name: String, now: u64) {
        self.alias = name;
        // Later than the name it replaces, also when the clock that one is from was ahead.
        self.named_at = now.max(self.named_at.saturating_add(1));
    }
    /// These devices are out. If there are too many, the first one gives way that `accepted` does not
    /// name: it is in no list that counts.
    pub(crate) fn keep_out(
        &mut self,
        devices: impl IntoIterator<Item = InstallationId>,
        accepted: Option<&IdentityRecord>,
    ) {
        for id in devices {
            if !self.left.contains(&id) {
                self.left.push(id);
            }
        }
        let named =
            |id| accepted.is_some_and(|list| list.devices.iter().any(|d| d.installation_id == id));
        while self.left.len() > MAX_LEFT {
            let first = self.left.iter().position(|id| !named(*id));
            self.left.remove(first.unwrap_or(0));
        }
    }
    pub(crate) fn view(&self, device_verified: bool) -> ContactView {
        ContactView {
            peer_id: self.peer,
            alias: self.alias.clone(),
            verified: self.verified_digest.is_some(),
            new_device: self.new_device,
            device_unverified: !device_verified,
            introducing: self.intro.is_some(),
        }
    }
}
/// Whether this is a name that can be seen.
pub(crate) fn is_name(name: &str) -> bool {
    !name.trim().is_empty()
}
/// Whether the name `a`, with the time it was chosen, takes the place of `b`. Each own device goes by
/// this, so that they end with the same name: the one chosen last, and at the same time the greater.
/// Of two names without a time nobody knows which is the last one, and each device keeps its own.
pub(crate) fn outranks(a: (&str, u64), b: (&str, u64)) -> bool {
    if !is_name(a.0) || !is_name(b.0) {
        return is_name(a.0) && !is_name(b.0);
    }
    a.1 > b.1 || a.1 == b.1 && a.1 > 0 && a.0 > b.0
}
fn encoded_capacity(contacts: &[Contact]) -> usize {
    // Nine bytes covers any definite array/text length prefix. All other
    // fields have fixed maximum widths; reserve before copying private data.
    9 + contacts
        .iter()
        .map(|c| {
            1 + 34 + 9 + c.alias.len() + 1 + 34 + 34 + 1
                + c.intro.as_ref().map_or(0, |i| {
                    1 + 34 + 17 + 9 + 9 + i.name.as_ref().map_or(0, String::len)
                })
                + 1 + 9 + 34 * c.left.len() + 9
        })
        .sum::<usize>()
}
pub(crate) fn encode(contacts: &[Contact]) -> Zeroizing<Vec<u8>> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(encoded_capacity(contacts)));
    let mut e = Encoder::new(&mut *bytes);
    e.array(contacts.len() as u64).unwrap();
    for c in contacts {
        let fields = match (&c.intro, c.left.is_empty()) {
            _ if c.named_at > 0 => 9,
            (None, true) => 6,
            (Some(_), true) => 7,
            _ => 8,
        };
        e.array(fields)
            .unwrap()
            .bytes(&c.peer.0)
            .unwrap()
            .str(&c.alias)
            .unwrap()
            .u8(u8::from(c.verified_digest.is_some()))
            .unwrap();
        if let Some(d) = c.verified_digest {
            e.bytes(&d).unwrap();
        } else {
            e.null().unwrap();
        }
        if let Some(i) = c.known_installation {
            e.bytes(&i.0).unwrap();
        } else {
            e.null().unwrap();
        }
        e.u8(u8::from(c.new_device)).unwrap();
        if let Some(i) = &c.intro {
            e.array(4)
                .unwrap()
                .bytes(&i.to.0)
                .unwrap()
                .bytes(&i.nonce)
                .unwrap()
                .u64(i.expires_at)
                .unwrap();
            if let Some(name) = &i.name {
                e.str(name).unwrap();
            } else {
                e.null().unwrap();
            }
        } else if fields >= 8 {
            e.null().unwrap();
        }
        if fields >= 8 {
            e.array(c.left.len() as u64).unwrap();
            for id in &c.left {
                e.bytes(&id.0).unwrap();
            }
        }
        if fields == 9 {
            e.u64(c.named_at).unwrap();
        }
    }
    bytes
}
pub(crate) fn decode(input: &[u8], own: PeerId) -> Result<Vec<Contact>, CoreError> {
    let mut d = Decoder::new(input);
    let n = d
        .array()
        .map_err(|_| wire::invalid())?
        .ok_or_else(wire::invalid)?;
    if n > MAX_CONTACTS as u64 {
        return Err(wire::invalid());
    }
    let mut contacts = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let fields = d.array().map_err(|_| wire::invalid())?;
        if !matches!(fields, Some(6..=9)) {
            return Err(wire::invalid());
        }
        let mut contact = Contact {
            peer: PeerId(wire::bytes(&mut d)?),
            alias: String::new(),
            verified_digest: None,
            known_installation: None,
            new_device: false,
            intro: None,
            left: Vec::new(),
            named_at: 0,
        };
        let alias = d.str().map_err(|_| wire::invalid())?;
        validate_name(alias)?;
        contact.alias = alias.into();
        let verified = wire::uint(&mut d)?;
        contact.verified_digest = if d.datatype().map_err(|_| wire::invalid())? == Type::Null {
            d.null().map_err(|_| wire::invalid())?;
            None
        } else {
            Some(wire::bytes(&mut d)?)
        };
        contact.known_installation = if d.datatype().map_err(|_| wire::invalid())? == Type::Null {
            d.null().map_err(|_| wire::invalid())?;
            None
        } else {
            Some(InstallationId(wire::bytes(&mut d)?))
        };
        contact.new_device = match wire::uint(&mut d)? {
            0 => false,
            1 => true,
            _ => return Err(wire::invalid()),
        };
        if fields >= Some(8) && d.datatype().map_err(|_| wire::invalid())? == Type::Null {
            d.null().map_err(|_| wire::invalid())?;
        } else if fields >= Some(7) {
            wire::array(&mut d, 4)?;
            let intro = contact.intro.insert(PendingIntro {
                to: InstallationId(wire::bytes(&mut d)?),
                nonce: wire::bytes(&mut d)?,
                expires_at: wire::uint(&mut d)?,
                name: None,
            });
            if d.datatype().map_err(|_| wire::invalid())? == Type::Null {
                d.null().map_err(|_| wire::invalid())?;
            } else {
                let name = d.str().map_err(|_| wire::invalid())?;
                validate_name(name)?;
                // An empty name is stored as `None`.
                if name.is_empty() {
                    return Err(wire::invalid());
                }
                intro.name = Some(name.into());
            }
        }
        if fields >= Some(8) {
            let left = d.array().map_err(|_| wire::invalid())?;
            let left = left.filter(|n| *n <= MAX_LEFT as u64);
            for _ in 0..left.ok_or_else(wire::invalid)? {
                contact.left.push(InstallationId(wire::bytes(&mut d)?));
            }
        }
        if fields == Some(9) {
            contact.named_at = wire::uint(&mut d)?;
        }
        if contact.peer == own
            || contacts
                .last()
                .is_some_and(|c: &Contact| c.peer >= contact.peer)
            || verified != u64::from(contact.verified_digest.is_some())
            || contact
                .verified_digest
                .is_some_and(|v| v != safety_digest(own, contact.peer))
            || (contact.new_device && contact.known_installation.is_none())
            || (contact.named_at > 0 && !is_name(&contact.alias))
        {
            return Err(wire::invalid());
        }
        contacts.push(contact);
    }
    wire::canonical(input, &encode(&contacts))?;
    Ok(contacts)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn contact(n: u16) -> Contact {
        let mut peer = [0; 32];
        peer[..2].copy_from_slice(&n.to_be_bytes());
        Contact {
            peer: PeerId(peer),
            alias: "local".into(),
            verified_digest: None,
            known_installation: None,
            new_device: false,
            intro: None,
            left: Vec::new(),
            named_at: 0,
        }
    }
    fn intro(name: Option<&str>) -> PendingIntro {
        PendingIntro {
            to: InstallationId([4; 32]),
            nonce: [5; 16],
            expires_at: u64::MAX,
            name: name.map(Into::into),
        }
    }
    #[test]
    fn contact_without_intro_is_6_fields_with_intro_7() {
        let own = PeerId([255; 32]);
        let plain = contact(1);
        let mut named = contact(2);
        named.intro = Some(intro(Some("나")));
        let mut unnamed = contact(3);
        unnamed.intro = Some(intro(None));
        assert_eq!(encode(std::slice::from_ref(&plain))[1], 0x86);
        assert_eq!(encode(std::slice::from_ref(&named))[1], 0x87);
        let all = vec![plain.clone(), named.clone(), unnamed.clone()];
        let bytes = encode(&all);
        let decoded = decode(&bytes, own).unwrap();
        assert!(decoded == all);
        assert_eq!(*encode(&decoded), *bytes);
        assert!(!decoded[0].view(false).introducing);
        assert!(decoded[1].view(false).introducing && decoded[2].view(false).introducing);
        named.intro = Some(intro(Some(&"x".repeat(64))));
        assert!(decode(&encode(std::slice::from_ref(&named)), own).is_ok());
        // The only writer stores an empty name as `None`.
        named.intro = Some(intro(Some("")));
        assert!(decode(&encode(std::slice::from_ref(&named)), own).is_err());
        named.intro = Some(intro(Some(&"x".repeat(65))));
        assert!(decode(&encode(&[named]), own).is_err());
    }
    #[test]
    fn devices_that_left_are_an_8th_field() {
        let own = PeerId([255; 32]);
        let mut all: Vec<_> = (1..=2).map(contact).collect();
        all[1].intro = Some(intro(None));
        for n in 1..=16 {
            for c in &mut all {
                c.left.push(InstallationId([n; 32]));
            }
            let bytes = encode(&all);
            assert_eq!(bytes[1], 0x88);
            let decoded = decode(&bytes, own).unwrap();
            assert!(decoded == all);
            assert!(!decoded[0].view(false).introducing && decoded[1].view(false).introducing);
        }
        all[0].left.push(InstallationId([17; 32]));
        assert!(decode(&encode(&all), own).is_err());
    }
    #[test]
    fn the_time_of_the_name_is_a_9th_field() {
        let own = PeerId([255; 32]);
        let old: Vec<_> = (1..=4).map(contact).collect();
        let mut all = old.clone();
        all[1].intro = Some(intro(None));
        all[2].left = vec![InstallationId([7; 32])];
        for (c, at) in all.iter_mut().zip([1, 2, u64::MAX, 0]) {
            c.named_at = at;
        }
        let bytes = encode(&all);
        assert_eq!(bytes[1], 0x89);
        assert!(decode(&bytes, own).unwrap() == all);
        // Without a time a contact is what it always was, and what an old app wrote is read.
        assert_eq!(encode(&all[3..]), encode(&old[3..]));
        let mut written = vec![0x81, 0x86, 0x58, 32];
        written.extend(old[0].peer.0);
        written.extend(b"\x65local\x00\xf6\xf6\x00");
        assert!(decode(&written, own).unwrap() == old[..1]);
        // No name has no time, and 0 is not written.
        all[0].alias = " ".into();
        assert!(decode(&encode(&all[..1]), own).is_err());
        written[1] = 0x89;
        written.extend([0xf6, 0x80, 0x00]);
        assert!(decode(&written, own).is_err());
        *written.last_mut().unwrap() = 0x01;
        assert_eq!(decode(&written, own).unwrap()[0].named_at, 1);
    }
    #[test]
    fn the_name_that_was_chosen_last_counts_on_every_device() {
        for (a, b) in [
            (("new", 2), ("old", 1)),
            (("chosen", 1), ("from before", 0)),
            (("from before", 0), ("", 0)),
            (("a", 1), (" ", 0)),
            (("나", 5), ("가", 5)),
        ] {
            assert!(outranks(a, b) && !outranks(b, a), "{a:?} {b:?}");
        }
        for (a, b) in [
            (("one", 0), ("other", 0)),
            (("same", 3), ("same", 3)),
            (("", 9), (" ", 0)),
        ] {
            assert!(!outranks(a, b) && !outranks(b, a), "{a:?} {b:?}");
        }
        // An empty name from the wire may come with a time.
        assert!(!outranks(("", 9), ("name", 1)));
        // Whoever talks to whom, and in which order, three devices end alike.
        let names = [("a", 4), ("b", 4), ("", 0), ("c", 3), ("d", 0)];
        let n = names.len();
        for i in 0..n * n * n {
            let [x, y, z] = [i, i / n, i / n / n].map(|i| names[i % n]);
            let without_time = |n: &&(&str, u64)| is_name(n.0) && n.1 == 0;
            if [x, y, z].iter().filter(without_time).count() > 1 {
                continue;
            }
            let ends = [[(0, 1), (1, 2), (0, 1)], [(1, 2), (0, 2), (1, 2)]].map(|talks| {
                let mut has = [x, y, z];
                for (i, k) in talks {
                    let best = if outranks(has[i], has[k]) { has[i] } else { has[k] };
                    (has[i], has[k]) = (best, best);
                }
                assert!(has[0] == has[1] && has[1] == has[2], "{x:?} {y:?} {z:?}");
                has[0]
            });
            assert_eq!(ends[0], ends[1]);
        }
    }
    #[test]
    fn the_devices_that_left_last_are_kept() {
        let device = |n| super::super::RecordDevice {
            installation_id: InstallationId([n; 32]),
            transport_public_key: [n; 32],
            kind: super::super::DeviceKind::Mobile,
        };
        let list = |ids: &[u8]| IdentityRecord {
            generation: super::super::Generation([1; 16]),
            issued_at: 1,
            expires_at: 2,
            devices: ids.iter().map(|n| device(*n)).collect(),
        };
        let mut c = contact(1);
        for n in 1..=20 {
            c.list_changed(&list(&[n, 100]), &list(&[n + 1, 100]));
        }
        let left: Vec<_> = c.left.iter().map(|id| id.0[0]).collect();
        assert_eq!(left, Vec::from_iter(5..=20));
        assert!(c.new_device);
        // One that the user let in again is in, and no new device.
        c.new_device = false;
        c.list_changed(&list(&[100]), &list(&[7, 100]));
        assert!(!c.new_device && !c.left.contains(&InstallationId([7; 32])));

        // Whoever has the account key can revoke as many as it likes. The one in the list stays out.
        let mut c = contact(1);
        for n in 1..=40 {
            c.keep_out(
                [n, n].map(|n| InstallationId([n; 32])),
                Some(&list(&[3, 100])),
            );
        }
        let left: Vec<_> = c.left.iter().map(|id| id.0[0]).collect();
        assert_eq!(left, Vec::from_iter([3].into_iter().chain(26..=40)));
        c.list_changed(&list(&[3, 100]), &list(&[100]));
        assert_eq!(c.left.len(), 16, "3 twice");
    }
    #[test]
    fn private_contact_owner_and_complete_encoding_reserve() {
        assert!(std::mem::needs_drop::<Contact>());
        let mut contacts: Vec<_> = (0..1000).map(contact).collect();
        for c in &mut contacts {
            c.alias = "x".repeat(64);
            c.verified_digest = Some([7; 32]);
            c.known_installation = Some(InstallationId([8; 32]));
            c.intro = Some(intro(Some(&"y".repeat(64))));
            c.left = vec![InstallationId([9; 32]); 16];
            c.named_at = u64::MAX;
        }
        let encoded: Zeroizing<Vec<u8>> = encode(&contacts);
        assert_eq!(encoded.capacity(), encoded_capacity(&contacts));
        assert!(encoded.len() <= encoded_capacity(&contacts));
        contacts[0].zeroize();
        assert!(contacts[0].alias.is_empty());
        assert_eq!(contacts[0].peer.0, [0; 32]);
        assert!(contacts[0].verified_digest.is_none_or(|d| d == [0; 32]));
        assert!(
            contacts[0]
                .known_installation
                .is_none_or(|d| d.0 == [0; 32])
        );
        assert!(contacts[0].intro.is_none());
        assert!(contacts[0].left.iter().all(|d| d.0 == [0; 32]));
        // A valid first entry followed by a malformed entry exercises partial
        // decode: every constructed Contact owns its own zeroizing Drop.
        let mut partial = encode(&[contact(1), contact(2)]);
        partial.pop();
        assert!(decode(&partial, PeerId([255; 32])).is_err());
    }
    #[test]
    fn canonical_contact_bounds_order_and_verification() {
        let own = PeerId([255; 32]);
        let contacts: Vec<_> = (0..1000).map(contact).collect();
        assert!(decode(&encode(&contacts), own).is_ok());
        let too_many: Vec<_> = (0..1001).map(contact).collect();
        assert!(decode(&encode(&too_many), own).is_err());
        let c = contact(1);
        assert!(decode(&encode(&[c.clone(), c.clone()]), own).is_err());
        assert!(decode(&encode(&[contact(2), c.clone()]), own).is_err());
        assert!(decode(&encode(std::slice::from_ref(&c)), c.peer).is_err());
        let mut bad = c.clone();
        bad.alias = "a\nb".into();
        assert!(decode(&encode(&[bad]), own).is_err());
        let mut bad = c.clone();
        bad.verified_digest = Some([0; 32]);
        assert!(decode(&encode(&[bad]), own).is_err());
        let mut bad = c.clone();
        bad.new_device = true;
        assert!(decode(&encode(&[bad]), own).is_err());
        let mut valid = c;
        valid.verified_digest = Some(safety_digest(own, valid.peer));
        valid.known_installation = Some(InstallationId([1; 32]));
        valid.new_device = true;
        let bytes = encode(&[valid.clone()]);
        let decoded = decode(&bytes, own).unwrap();
        assert_eq!(decoded[0].verified_digest, valid.verified_digest);
        assert!(decoded[0].new_device);
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode(&trailing, own).is_err());
        let mut nonminimal = bytes;
        nonminimal.splice(0..1, [0x98, 1]);
        assert!(decode(&nonminimal, own).is_err());
    }
}

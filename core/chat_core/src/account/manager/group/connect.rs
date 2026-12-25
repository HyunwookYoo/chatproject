//! Which devices of members this one connects to (M9 design 9.2).
//!
//! What cards, `Hello`s and account records say comes from other people's devices. It only decides
//! where a dial goes and when, and the handshake proves who is there.
//!
//! A contact's account record may change before the user confirms it. The 1:1 sessions with that
//! contact end then (M3), and what is here lets a session for kind 19 go on under the new record.
use super::*;
use crate::account::auth;
use crate::account::connection::NO_PLACE;
use crate::account::manager::mls::{DIAL_RETRY_MS, DialFor, LOOKUP_RETRY_MS};
use crate::group::{GROUP_LINKS, MAX_GROUP_LINKS};
use crate::mls::wire::{MlsFrame, MlsReply};
use iroh::endpoint::Connection;
use sha2::{Digest, Sha256};
use std::cmp::Reverse;

/// How many sessions a device has at most, with whomever.
const MAX_SESSIONS: usize = 32;
/// How often the choice is made again when nothing changes.
const CHOOSE_MS: u64 = 30_000;
/// The network takes this many dials at once. The next ones go at the next tick.
const BURST: usize = 8;
const NEXT_BURST_MS: u64 = 100;
/// For this long after a dial that came to nothing a device waits for its turn, whoever says that it
/// is on. All the devices of a full group have had a turn by then.
const DOUBT_MS: u64 = 300_000;
/// How old the time gets that the database has for a device with a session.
const KEEP_SEEN_MS: u64 = 600_000;

/// A group, as far as it matters for who is dialed.
pub struct GroupWant {
    /// The other devices of its members, first the ones to dial first among equals.
    pub members: Vec<DeviceId>,
    /// Those that somebody says are on.
    pub online: BTreeSet<DeviceId>,
}

/// Up to `limit` devices to dial, first the most useful one, so that each group has sessions with
/// `GROUP_LINKS` members' devices. `have` are the devices that have one or are being dialed, and
/// `seen` says when one had a session last.
pub fn targets(
    want: &[GroupWant],
    have: &BTreeSet<DeviceId>,
    seen: &BTreeMap<DeviceId, u64>,
    limit: usize,
) -> Vec<DeviceId> {
    let mut linked = have.clone();
    let mut chosen = Vec::new();
    let groups = want.iter().map(|group| BTreeSet::from_iter(&group.members));
    let groups: Vec<_> = want.iter().zip(groups).collect();
    while chosen.len() < limit {
        // By device: the fewest sessions that a group has which it would help, whether nobody says
        // that it is on, how many groups it helps, and its place in the first of them.
        let mut best: BTreeMap<DeviceId, (usize, bool, Reverse<usize>, usize)> = BTreeMap::new();
        for (group, members) in &groups {
            let links = members.iter().filter(|member| linked.contains(member));
            let links = links.count();
            if links >= GROUP_LINKS {
                continue;
            }
            let mut counted = BTreeSet::new();
            for (place, member) in group.members.iter().enumerate() {
                if linked.contains(member) || !counted.insert(member) {
                    continue;
                }
                let rank = (links, true, Reverse(0), place);
                let rank = best.entry(*member).or_insert(rank);
                rank.0 = rank.0.min(links);
                rank.1 &= !group.online.contains(member);
                rank.2.0 += 1;
            }
        }
        let next = best.into_iter().min_by_key(|(device, rank)| {
            let (links, silent, helps, place) = *rank;
            let seen = seen.get(device);
            let unseen = silent && seen.is_none();
            (links, silent, unseen, helps, Reverse(seen), place)
        });
        let Some((device, _)) = next else { break };
        linked.insert(device);
        chosen.push(device);
    }
    chosen
}

/// What this device knows of the devices it may dial.
#[derive(Default)]
pub(super) struct Dialing {
    /// The next choice is made then (scheduler time).
    pub(super) at: u64,
    /// The time that the network has been up. What did not work in another one may work now.
    epoch: Option<u64>,
    /// When a device was dialed, or its account's record looked up for that. One whose session has
    /// lasted since is not here any more.
    tries: BTreeMap<DeviceId, u64>,
    /// Dials that are out.
    out: BTreeSet<DeviceId>,
    /// Devices of contacts that have their session because of a group.
    opened: BTreeSet<DeviceId>,
    /// When a device had a session last, and what of that the database has (wall time).
    seen: BTreeMap<DeviceId, u64>,
    kept: BTreeMap<DeviceId, u64>,
}
impl Dialing {
    pub(super) fn read(&mut self, seen: &[(DeviceId, u64)]) {
        for (device, at) in seen {
            for seen in [&mut self.seen, &mut self.kept] {
                let known = seen.entry(*device).or_default();
                *known = (*known).max(*at);
            }
        }
    }
    /// It has no place for this device, or gave its place to another one.
    pub(super) fn leave_alone(&mut self, device: DeviceId, now: u64) {
        self.tries.insert(device, now);
    }
    fn rests(&self, device: &DeviceId, now: u64) -> bool {
        let tried = self.tries.get(device);
        tried.is_some_and(|at| now < at.saturating_add(DIAL_RETRY_MS))
    }
    fn is_doubted(&self, device: &DeviceId, now: u64) -> bool {
        let tried = self.tries.get(device);
        tried.is_some_and(|at| now < at.saturating_add(DOUBT_MS))
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn is_quiet(&self) -> bool {
        self.out.is_empty()
    }
}

impl Manager {
    /// Dials devices of members where a group has too few sessions.
    pub(super) async fn choose(&mut self, request: Request) -> Result<(), CoreError> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if !self.messages.group.dials.0 {
            return Ok(());
        }
        let Some(epoch) = self.shared.network.online_epoch() else {
            return Ok(());
        };
        let now = self.schedule_now();
        let dialing = &mut self.messages.group.dialing;
        let before = dialing.epoch.replace(epoch);
        if before.is_some_and(|before| before != epoch) {
            dialing.tries.clear();
        } else if now < dialing.at {
            return Ok(());
        }
        dialing.at = now.saturating_add(CHOOSE_MS);
        let linked: BTreeSet<_> = self.group_sessions().into_keys().collect();
        self.keep_seen(&linked, now, request).await?;
        let chosen = self.chosen(linked, now, request)?;
        if chosen.len() == BURST {
            self.messages.group.dialing.at = now.saturating_add(NEXT_BURST_MS);
        }
        for device in chosen {
            self.dial_member(device, now, request).await?;
        }
        Ok(())
    }
    /// Keeps when members' devices had a session, for the first dials after the next start.
    async fn keep_seen(
        &mut self,
        linked: &BTreeSet<DeviceId>,
        now: u64,
        request: Request,
    ) -> Result<(), CoreError> {
        let wall = self.services.clock.wall_ms();
        let runtime = &mut self.messages.group;
        let dialing = &mut runtime.dialing;
        dialing.opened.retain(|device| linked.contains(device));
        let mut due = BTreeSet::new();
        for device in linked {
            dialing.seen.insert(*device, wall);
            if !dialing.rests(device, now) {
                dialing.tries.remove(device);
            }
            let kept = dialing.kept.get(device);
            if kept.is_none_or(|kept| wall.abs_diff(*kept) >= KEEP_SEEN_MS) {
                due.insert(*device);
            }
        }
        let mut saw = Vec::new();
        for (group, known) in runtime.groups.iter().flatten() {
            let devices: Vec<_> = due.intersection(&known.allowed).copied().collect();
            if !devices.is_empty() {
                saw.push((*group, devices));
            }
        }
        for (group, devices) in saw {
            for device in &devices {
                self.messages.group.dialing.kept.insert(*device, wall);
            }
            let op = GroupDbOp::Saw { devices, wall };
            self.groups_db(group, op, request).await?;
        }
        Ok(())
    }
    fn chosen(
        &self,
        linked: BTreeSet<DeviceId>,
        now: u64,
        request: Request,
    ) -> Result<Vec<DeviceId>, CoreError> {
        let me = self.group_me()?;
        let runtime = &self.messages.group;
        let dialing = &runtime.dialing;
        let sessions = self.auth.registry.0.lock().unwrap().clone();
        let out = dialing.out.len();
        let used = self.guests(&sessions).len() + dialing.opened.len() + out;
        let mut have = linked;
        have.extend(&dialing.out);
        let others = self.messages.mls.dialing.iter();
        have.extend(
            others
                .filter(|dial| dial.0 == request.ticket)
                .map(|dial| DeviceId {
                    installation: dial.2,
                    peer: dial.1,
                }),
        );
        let want = runtime.groups.iter().flat_map(BTreeMap::values);
        let mut want: Vec<_> = want
            .map(|known| {
                let may = |device: &&DeviceId| {
                    !matches!(runtime.versions.get(device), Some(Version::Older { .. }))
                        && (have.contains(device)
                            || device.peer != me.peer && !dialing.rests(device, now))
                };
                let mut members: Vec<_> = known.allowed.iter().filter(may).copied().collect();
                // Each device has its own order, so they do not all dial the same few.
                members.sort_by_cached_key(|device| {
                    let mut order = Sha256::new();
                    order.update(me.installation.0);
                    order.update(device.installation.0);
                    (dialing.tries.get(device), order.finalize())
                });
                let online = known.stands.values().flat_map(|stand| &stand.online);
                let online = online.filter(|device| !dialing.is_doubted(device, now));
                GroupWant {
                    online: online.copied().collect(),
                    members,
                }
            })
            .collect();
        let mut seen = dialing.seen.clone();
        seen.retain(|device, _| !dialing.is_doubted(device, now));
        let recent = dialing.tries.keys();
        let recent = recent.filter(|device| dialing.rests(device, now)).count();
        let mut limit = MAX_GROUP_LINKS.saturating_sub(used);
        limit = limit.min(MAX_SESSIONS.saturating_sub(sessions.len() + out));
        // Without a place left, only a group that has much fewer sessions than another one gets one.
        if limit == 0 {
            want.retain(|group| {
                let links = group.members.iter().filter(|device| have.contains(device));
                self.gives_way(Some(links.count()), &sessions).is_some()
            });
            limit = 1;
        }
        limit = limit.min(MAX_GROUP_LINKS.saturating_sub(recent)).min(BURST);
        Ok(targets(&want, &have, &seen, limit))
    }
    /// Dials a device, or looks its account's record up if the one here is no good any more.
    async fn dial_member(
        &mut self,
        device: DeviceId,
        now: u64,
        request: Request,
    ) -> Result<(), CoreError> {
        self.messages.group.dialing.tries.insert(device, now);
        if self.newest_record(device.peer).is_none() {
            let lookups = &mut self.messages.mls.lookups;
            if lookups.get(&device.peer).is_none_or(|at| *at <= now) {
                lookups.insert(device.peer, now.saturating_add(LOOKUP_RETRY_MS));
                self.start_lookup(device.peer, request);
            }
            return Ok(());
        }
        let op = GroupDbOp::Relay { of: device };
        let GroupDbReply::Relay(relay) = self.groups_db(NO_GROUP, op, request).await? else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        let relay = relay.and_then(|relay| relay.parse().ok());
        let (peer, installation) = (device.peer, device.installation);
        if self.spawn_dial(peer, installation, request, DialFor::Group, relay) {
            self.messages.group.dialing.out.insert(device);
        }
        Ok(())
    }
    /// The user confirmed the record of `peer`, so its sessions ended. Its devices need no rest.
    pub(in crate::account::manager) fn member_confirmed(&mut self, peer: PeerId) {
        let dialing = &mut self.messages.group.dialing;
        dialing.tries.retain(|device, _| device.peer != peer);
        dialing.at = 0;
    }
    /// The lookup of an account's record came back.
    pub(in crate::account::manager) fn member_looked_up(&mut self, peer: PeerId) {
        if self.newest_record(peer).is_some() {
            self.member_confirmed(peer);
        }
    }
    /// A dial for groups came back. The last group with that device may have ended meanwhile, and
    /// then no session comes of it.
    pub(in crate::account::manager) async fn member_dialed(
        &mut self,
        peer: PeerId,
        installation: InstallationId,
        evidence: Option<Box<SignedRecord>>,
        dialed: Result<(Connection, AuthGrant), CoreError>,
        request: Request,
    ) {
        let device = DeviceId { installation, peer };
        let runtime = &mut self.messages.group;
        runtime.dialing.out.remove(&device);
        runtime.dialing.at = 0;
        let mut groups = runtime.groups.iter().flat_map(BTreeMap::values);
        let shared = groups.any(|known| known.allowed.contains(&device));
        if !shared {
            if let Ok((conn, _)) = dialed {
                conn.close(0u32.into(), b"account restricted");
            }
            return;
        }
        if let Some(record) = evidence
            && !self.is_outdated(peer, &record)
        {
            // A contact's user has to look at some of these. The groups do not wait for that.
            let _ = self.observe_remote(peer, *record, request, true).await;
        }
        if let Ok((conn, grant)) = dialed
            && self.install_grant(conn, grant, None).await.is_ok()
            && self.is_contact(peer)
        {
            let opened = &mut self.messages.group.dialing.opened;
            opened.insert(device);
            let opened = opened.len();
            let sessions = self.auth.registry.0.lock().unwrap().clone();
            if self.guests(&sessions).len() + opened > MAX_GROUP_LINKS
                && let Some(out) = self.gives_way(None, &sessions)
            {
                self.send_away(out);
            }
        }
    }

    /// Whether a device proved itself under a contact's record that the user did not confirm, and
    /// shares a group.
    pub(in crate::account::manager) fn grants_groups_only(&self, grant: &AuthGrant) -> bool {
        let now = self.services.clock.unix_seconds();
        !self.grant_authorized(grant)
            && self
                .unconfirmed_record(grant.peer)
                .is_some_and(|r| grant.valid(&r, &[], now))
    }
    /// The newest record of a contact who shares a group, whether the user confirmed it or not.
    pub(in crate::account::manager) fn unconfirmed_record(
        &self,
        peer: PeerId,
    ) -> Option<SignedRecord> {
        let shares = self.is_contact(peer) && self.group_shared(peer) && self.local_authorized();
        self.newest_record(peer).filter(|_| shares).cloned()
    }
    /// Whether a session stays `ready`, and whether it ends (`Registry::apply`). One that is only for
    /// groups is no use without its record, and ends when a full one can take its place. So does a
    /// member's whose record is another one now: it has to prove itself again.
    pub(in crate::account::manager) fn session_policy(&self, session: &Session) -> (bool, bool) {
        let grant = &session.grant;
        if session.group {
            let refused = session.refuses() && !self.must_close(grant);
            return (false, !refused && !self.grants_groups_only(grant));
        }
        let ready = self.grant_authorized(grant);
        let ends = self.must_close(grant) || !ready && self.is_guest(grant.peer);
        (ready, ends)
    }
    pub(in crate::account::manager) fn is_for_groups_only(&self, conn: &Connection) -> bool {
        let sessions = self.auth.registry.0.lock().unwrap();
        let mut sessions = sessions.iter();
        sessions.any(|s| s.group && s.conn.stable_id() == conn.stable_id())
    }
    /// Whether a session may carry kind 19. One with a contact's device that the contact revoked may
    /// not, also before this user confirms that.
    pub(super) fn serves_groups(&self, session: &Session) -> bool {
        let grant = &session.grant;
        let full = (session.ready || session.refuses()) && self.grant_authorized(grant);
        let lists = |record: SignedRecord| {
            let mut devices = record.record.devices.iter();
            devices.any(|d| {
                (d.installation_id, d.transport_public_key) == (grant.installation, grant.transport)
            })
        };
        session.conn.close_reason().is_none()
            && (session.group && self.grants_groups_only(grant)
                || full && self.unconfirmed_record(grant.peer).is_none_or(lists))
    }
    /// A request on a session that is only for groups. The answer to everything that is 1:1 says so,
    /// and the other device passes this one over until the user confirmed the record.
    pub(in crate::account::manager) async fn receive_for_groups(
        &mut self,
        conn: &Connection,
        peer: PeerId,
        body: &[u8],
        request: Request,
    ) -> Result<Vec<u8>, CoreError> {
        if let Ok(inner) = auth::payload(body, crate::group::FRAME_KIND) {
            return self.receive_group(conn, &inner, request).await;
        }
        if let Ok(inner) = auth::payload(body, 17) {
            let reply = match MlsFrame::decode(&inner) {
                Ok(MlsFrame::GroupsQuery) => MlsReply::GroupsSpoken,
                _ => MlsReply::GroupsOnly,
            };
            return Ok(reply.encode().to_vec());
        }
        if auth::payload(body, 16).is_ok() {
            return Ok(MlsReply::GroupsOnly.encode().to_vec());
        }
        let record =
            auth::payload(body, 2).map_err(|_| unavailable(ErrorCode::AccountRestricted))?;
        let record = SignedRecord::decode(&record, peer)?;
        if !self.is_outdated(peer, &record)
            && let Err(error) = self.observe_remote(peer, record, request, true).await
            && error.code != ErrorCode::RecordConflict
        {
            return Err(error);
        }
        let own = self.local()?.records.accepted.as_ref();
        let own = own.ok_or_else(|| unavailable(ErrorCode::AccountRestricted))?;
        Ok(auth::envelope(2, own.packet.as_bytes()))
    }
    /// `group_shared`, or the groups were not read yet.
    pub(in crate::account::manager) fn may_share_group(&self, peer: PeerId) -> bool {
        self.messages.group.groups.is_none() || self.group_shared(peer)
    }
    /// The members who are no contacts and whose records are here, so nobody has to look them up.
    pub(in crate::account::manager) fn recorded_members(&self) -> BTreeSet<PeerId> {
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        let people: BTreeSet<_> = groups.flat_map(|known| &known.people).copied().collect();
        let recorded = |peer: &PeerId| self.is_guest(*peer) && self.held_record(*peer).is_some();
        people.into_iter().filter(recorded).collect()
    }

    /// Whether there is a place for a session with this device, which may take one from a device that
    /// is here only for groups (`gives_way`). An own device, or a contact who has no session, also
    /// takes that of a contact who can go without (`surplus`).
    pub(in crate::account::manager) fn make_place(
        &mut self,
        grant: &AuthGrant,
        group: bool,
    ) -> bool {
        let device = DeviceId {
            installation: grant.installation,
            peer: grant.peer,
        };
        let (sessions, busy) = {
            let sessions = self.auth.registry.0.lock().unwrap();
            let busy = sessions.iter().filter(|session| !session.is_idle());
            let busy: BTreeSet<_> = busy.map(Session::device).collect();
            (sessions.clone(), busy)
        };
        let guest = group || self.is_guest(grant.peer);
        let linked: BTreeSet<_> = sessions.iter().map(Session::device).collect();
        let full = guest && self.guests(&sessions).len() >= MAX_GROUP_LINKS;
        // When both dial, a device has two sessions for a moment. They have one place.
        if linked.contains(&device) || linked.len() < MAX_SESSIONS && !full {
            return true;
        }
        let needs = guest.then(|| self.links_of(device, &sessions));
        let mut out = self.gives_way(needs, &sessions);
        if out.is_none() && !guest {
            let mut others = sessions.iter().filter(|s| s.ready);
            let own = self.group_me().is_ok_and(|me| me.peer == grant.peer);
            if own || !others.any(|s| s.grant.peer == grant.peer) {
                out = self.surplus(&busy, &sessions);
            }
        }
        let Some(out) = out else {
            return false;
        };
        self.send_away(out);
        true
    }
    /// Ends the sessions with a device whose place another one gets.
    fn send_away(&mut self, out: DeviceId) {
        let now = self.schedule_now();
        self.messages.group.dialing.leave_alone(out, now);
        let mut sessions = self.auth.registry.0.lock().unwrap();
        for session in sessions.extract_if(.., |s| s.device() == out) {
            session.conn.close(0u32.into(), NO_PLACE);
            if session.ready {
                self.bus.publish(crate::CoreEvent::AccountAuthChanged {
                    peer_id: out.peer.to_string(),
                    installation_id: out.installation.to_string(),
                    ready: false,
                });
            }
        }
    }
    /// The devices that are here only for groups.
    fn guests(&self, sessions: &[Session]) -> BTreeSet<DeviceId> {
        let guests = sessions
            .iter()
            .filter(|s| s.group || self.is_guest(s.grant.peer));
        guests.map(Session::device).collect()
    }
    /// How many sessions the group of `device` has that has the fewest.
    fn links_of(&self, device: DeviceId, sessions: &[Session]) -> usize {
        let linked: BTreeSet<_> = sessions.iter().map(Session::device).collect();
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        let groups = groups.filter(|known| known.allowed.contains(&device));
        let links = groups.map(|known| known.allowed.intersection(&linked).count());
        links.min().unwrap_or(usize::MAX)
    }
    /// Which of the devices that are here only for groups leaves its place: the one that is missed
    /// least, and among those the last that came. For a device that is only for groups too, whose
    /// group has this many sessions, only one whose groups all have at least two more, so the places
    /// do not go back and forth.
    fn gives_way(&self, needs: Option<usize>, sessions: &[Session]) -> Option<DeviceId> {
        let guests = self.guests(sessions);
        let guests = sessions
            .iter()
            .map(Session::device)
            .filter(|d| guests.contains(d));
        let guests = guests.map(|device| (self.links_of(device, sessions), device));
        let (links, device) = guests.max_by_key(|guest| guest.0)?;
        needs
            .is_none_or(|needs| links >= needs.saturating_add(2))
            .then_some(device)
    }
    /// The contact's device that is missed least. Nothing is under way with it, and each group that it
    /// is in has enough sessions without it.
    fn surplus(&self, busy: &BTreeSet<DeviceId>, sessions: &[Session]) -> Option<DeviceId> {
        let idle = sessions.iter().map(Session::device);
        let idle = idle.filter(|d| self.is_contact(d.peer) && !busy.contains(d));
        let links = idle.map(|device| (self.links_of(device, sessions), device));
        // No group at all is the most.
        let links = links.filter(|(links, _)| (GROUP_LINKS + 1..usize::MAX).contains(links));
        links.max_by_key(|(links, _)| *links).map(|found| found.1)
    }
    /// Whether `peer`'s sessions are only for groups, so that they leave their place to an own
    /// device or a contact.
    fn is_guest(&self, peer: PeerId) -> bool {
        self.follows_group_record(peer) && self.group_me().is_ok_and(|me| me.peer != peer)
    }
    /// The newest account record of `peer` that this device has, if it is good now. For a contact it
    /// may be one that the user did not confirm yet.
    fn newest_record(&self, peer: PeerId) -> Option<&SignedRecord> {
        let remote = self.local().ok()?.remote.iter().find(|r| r.peer == peer);
        let held = remote
            .into_iter()
            .flat_map(|r| r.conflict.iter().chain([&r.accepted]));
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        let given = groups.filter_map(|known| known.records.get(&peer));
        let newest = held.chain(given);
        let newest = newest.max_by_key(|record| (record.seq, Reverse(record.hash)))?;
        let now = self.services.clock.unix_seconds();
        (newest.current(now) && !newest.record.is_expired(now)).then_some(newest)
    }
    /// Whether a device of a contact who shares a group showed an older account record than the one
    /// here. A device that lags behind or was revoked does that, and it dials for the group again and
    /// again. It says nothing new about the account, so it must not raise a conflict or take the
    /// place of the record that waits for the user.
    pub(in crate::account::manager) fn is_outdated(
        &self,
        peer: PeerId,
        shown: &SignedRecord,
    ) -> bool {
        let newest = self.newest_record(peer).filter(|_| self.is_contact(peer));
        self.group_shared(peer) && newest.is_some_and(|newest| shown.seq < newest.seq)
    }
    /// The record that a device of `peer` is dialed under for a group.
    pub(in crate::account::manager) fn member_record(&self, peer: PeerId) -> Option<SignedRecord> {
        if self.is_contact(peer) {
            self.newest_record(peer).cloned()
        } else {
            self.held_record(peer)
        }
    }
}

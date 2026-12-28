//! Which devices of members this one connects to (M9 design 9.2).
//!
//! What cards, `Hello`s and account records say comes from other people's devices. It only decides
//! where a dial goes and when, and the handshake proves who is there.
//!
//! A contact's account record may change before the user confirms it. The 1:1 sessions with that
//! contact end then (M3), and what is here lets a session for kind 19 go on under the new record.
use super::*;
use crate::account::auth;
use crate::account::connection::{NO_PLACE, RemoteRecord};
use crate::account::manager::mls::{CardRelay, DIAL_RETRY_MS, DialFor, LOOKUP_RETRY_MS};
use crate::group::{GROUP_LINKS, MAX_GROUP_LINKS};
use crate::mls::wire::{MlsFrame, MlsReply};
use iroh::endpoint::Connection;
use sha2::{Digest, Sha256};
use std::cmp::Reverse;

/// How many sessions a device has at most, with whomever.
const MAX_SESSIONS: usize = 32;
/// How often the choice is made again when nothing changes.
const CHOOSE_MS: u64 = 30_000;
/// The network has room for 8 requests that wait. Dials for groups leave half of it to the others, and
/// the next ones go at the next tick.
const BURST: usize = 4;
const NEXT_BURST_MS: u64 = 100;
/// A device that does not answer rests longer each time, from `DIAL_RETRY_MS` up to this.
const MAX_REST_MS: u64 = 600_000;
/// So does the lookup of an account's record that brings no good one.
const LOOKUP_REST_MS: u64 = 600_000;
const MAX_LOOKUP_REST_MS: u64 = 86_400_000;
/// How often a group that has enough sessions gets one with yet another device, so that no part of it
/// stays by itself. A group without any may take a place after this long (`Manager::quiet_guest`).
const MEET_MS: u64 = 600_000;
/// Nothing is under way with a device after so long without a word about groups.
pub(super) const QUIET_MS: u64 = 10_000;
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
    /// When it had a session last, or one of them was dialed since. It counts while it has none.
    pub last: u64,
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
        // that it is on, since when the first of them that has no session waits, how many groups it
        // helps, and its place in the first of them.
        type Rank = (usize, bool, u64, Reverse<usize>, usize);
        let mut best: BTreeMap<DeviceId, Rank> = BTreeMap::new();
        for (group, members) in &groups {
            let links = members.iter().filter(|member| linked.contains(member));
            let links = links.count();
            if links >= GROUP_LINKS {
                continue;
            }
            let last = if links == 0 { group.last } else { 0 };
            let mut counted = BTreeSet::new();
            for (place, member) in group.members.iter().enumerate() {
                if linked.contains(member) || !counted.insert(member) {
                    continue;
                }
                let rank = (links, true, last, Reverse(0), place);
                let rank = best.entry(*member).or_insert(rank);
                (rank.0, rank.2) = (rank.0, rank.2).min((links, last));
                rank.1 &= !group.online.contains(member);
                rank.3.0 += 1;
            }
        }
        let next = best.into_iter().min_by_key(|(device, rank)| {
            let (links, silent, last, helps, place) = *rank;
            let seen = seen.get(device);
            let unseen = silent && seen.is_none();
            (links, silent, last, unseen, helps, Reverse(seen), place)
        });
        let Some((device, _)) = next else { break };
        linked.insert(device);
        chosen.push(device);
    }
    chosen
}

/// The last try of something, and how often it failed since it went well last.
#[derive(Clone, Copy, Default)]
pub struct Try {
    at: u64,
    pub misses: u32,
    /// The other device or this one had no place for a session since then.
    left: bool,
}
impl Try {
    /// Tries again. Nobody knows yet whether that is a miss, so it counts as one.
    pub fn again(&mut self, now: u64) {
        self.at = now;
        self.misses = self.misses.saturating_add(1);
        self.left = false;
    }
    /// Whether the next one waits. The time doubles with each miss after the first one.
    pub fn rests(&self, now: u64, first: u64, most: u64) -> bool {
        let times = 1u64.checked_shl(self.misses.saturating_sub(1));
        let rest = first.saturating_mul(times.unwrap_or(u64::MAX)).min(most);
        now < self.at.saturating_add(rest)
    }
}

/// What this device knows of the devices it may dial.
#[derive(Default)]
pub(super) struct Dialing {
    /// The next choice is made then (scheduler time).
    pub(super) at: u64,
    /// The time that the network has been up. What did not work in another one may work now.
    epoch: Option<u64>,
    /// The dials of a device. One whose session has lasted since is not here any more.
    tries: BTreeMap<DeviceId, Try>,
    /// The lookups of an account's record that brought no good one yet.
    lookups: BTreeMap<PeerId, Try>,
    /// When a group meets another device next.
    meets: BTreeMap<GroupId, u64>,
    /// When a group had a session last, or since when this device knows it.
    alone: BTreeMap<GroupId, u64>,
    /// Dials that are out, and for which group if that is to meet the device.
    out: BTreeMap<DeviceId, Option<GroupId>>,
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
    /// The account starts anew in this process. How long lookups, meetings and groups without a session
    /// wait does not depend on that, or an app that goes to the background often would make many of the
    /// first two and never come to the last.
    pub(super) fn start_over(&mut self) {
        *self = Self {
            lookups: std::mem::take(&mut self.lookups),
            meets: std::mem::take(&mut self.meets),
            alone: std::mem::take(&mut self.alone),
            ..Self::default()
        };
    }
    /// It has no place for this device, or gave its place to another one.
    pub(super) fn leave_alone(&mut self, device: DeviceId, now: u64) {
        let tried = self.tries.entry(device).or_default();
        (tried.at, tried.left) = (now, true);
    }
    /// Whether that was not long ago.
    pub(super) fn is_left_alone(&self, device: &DeviceId, now: u64) -> bool {
        self.rests(device, now) && self.tries[device].left
    }
    /// A session with this device was good, and broke.
    pub(super) fn broke(&mut self, device: &DeviceId) {
        if let Some(tried) = self.tries.get_mut(device) {
            tried.misses = 0;
        }
    }
    /// What did not answer before may do so from here.
    pub(super) fn network_changed(&mut self) {
        let tries = self.tries.values_mut();
        for tried in tries.chain(self.lookups.values_mut()) {
            tried.misses = 0;
        }
        self.at = 0;
    }
    fn rests(&self, device: &DeviceId, now: u64) -> bool {
        let tried = self.tries.get(device);
        tried.is_some_and(|tried| tried.rests(now, DIAL_RETRY_MS, MAX_REST_MS))
    }
    /// Whether the last dial of this device was less than so long ago.
    fn tried_within(&self, device: &DeviceId, time: u64, now: u64) -> bool {
        let tried = self.tries.get(device);
        tried.is_some_and(|tried| now < tried.at.saturating_add(time))
    }
    fn is_doubted(&self, device: &DeviceId, now: u64) -> bool {
        self.tried_within(device, DOUBT_MS, now)
    }
    /// Whether this group, which has no session now, has had none for long.
    fn is_overdue(&self, group: &GroupId, now: u64) -> bool {
        let alone = self.alone.get(group);
        alone.is_some_and(|since| now >= since.saturating_add(MEET_MS))
    }
    /// When a group had a session last, or a dial since. 0: neither.
    fn last(&self, known: &Known) -> u64 {
        let seen = known.allowed.iter().filter_map(|d| self.seen.get(d));
        let tried = known.allowed.iter().filter_map(|d| self.tries.get(d));
        seen.copied().chain(tried.map(|t| t.at)).max().unwrap_or(0)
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
        // Without a good record of its own this device can dial nobody, and perhaps no server answers. That
        // is no try of anybody.
        if !self.local_authorized() {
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
        self.keep_alone(&linked, now);
        let mut have = linked.clone();
        have.extend(self.messages.group.dialing.out.keys());
        let others = self.messages.mls.dialing.iter();
        let others = others.filter(|dial| dial.0 == request.ticket);
        have.extend(others.map(|dial| DeviceId {
            installation: dial.2,
            peer: dial.1,
        }));
        let resting = self.unknown_people(now);
        let chosen = self.chosen(&have, &resting, now)?;
        if chosen.len() == BURST {
            self.messages.group.dialing.at = now.saturating_add(NEXT_BURST_MS);
        }
        have.extend(&chosen);
        for device in chosen {
            self.dial_member(device, None, now, request).await?;
        }
        if let Some((device, group)) = self.newcomer(&linked, &have, &resting, now) {
            self.dial_member(device, Some(group), now, request).await?;
        }
        Ok(())
    }
    /// The people whose record is not good and was looked up in vain. Their devices are not dialed
    /// before the next lookup.
    fn unknown_people(&self, now: u64) -> BTreeSet<PeerId> {
        let lookups = self.messages.group.dialing.lookups.iter();
        let resting =
            lookups.filter(|(_, tried)| tried.rests(now, LOOKUP_REST_MS, MAX_LOOKUP_REST_MS));
        let people = resting.map(|(peer, _)| *peer);
        people
            .filter(|peer| self.newest_record(*peer).is_none())
            .collect()
    }
    /// Whether a member's device may be dialed now.
    fn is_free(&self, device: &DeviceId, resting: &BTreeSet<PeerId>, now: u64) -> bool {
        let runtime = &self.messages.group;
        !matches!(runtime.versions.get(device), Some(Version::Older { .. }))
            && self.group_me().is_ok_and(|me| me.peer != device.peer)
            && !resting.contains(&device.peer)
            && !runtime.dialing.rests(device, now)
    }
    /// A random device without a session, for a group that has enough of them and met nobody new for
    /// a while.
    fn newcomer(
        &mut self,
        linked: &BTreeSet<DeviceId>,
        have: &BTreeSet<DeviceId>,
        resting: &BTreeSet<PeerId>,
        now: u64,
    ) -> Option<(DeviceId, GroupId)> {
        let mut meets = self.messages.group.dialing.meets.clone();
        let groups = self.messages.group.groups.as_ref()?;
        meets.retain(|group, _| groups.contains_key(group));
        let mut found = None;
        for (group, known) in groups {
            let at = meets.entry(*group).or_insert(now.saturating_add(MEET_MS));
            let links = known.allowed.intersection(linked).count();
            if now < *at || links < GROUP_LINKS || found.is_some() {
                continue;
            }
            *at = now.saturating_add(MEET_MS);
            let free = known.allowed.difference(have);
            let free: Vec<_> = free.filter(|d| self.is_free(d, resting, now)).collect();
            if !free.is_empty() {
                let any = getrandom::u64().unwrap_or(0) % free.len() as u64;
                found = Some((*free[any as usize], *group));
            }
        }
        self.messages.group.dialing.meets = meets;
        found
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
            if !dialing.tried_within(device, DIAL_RETRY_MS, now) {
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
    /// Which groups have no session, and since when.
    fn keep_alone(&mut self, linked: &BTreeSet<DeviceId>, now: u64) {
        let runtime = &mut self.messages.group;
        let (seen, alone) = (&runtime.dialing.seen, &mut runtime.dialing.alone);
        let Some(groups) = &runtime.groups else {
            return;
        };
        alone.retain(|group, _| groups.contains_key(group));
        for (group, known) in groups {
            if !known.allowed.is_disjoint(linked) {
                alone.insert(*group, now);
            } else {
                let seen = known.allowed.iter().filter_map(|device| seen.get(device));
                let last = seen.max().map_or(now, |last| now.min(*last));
                alone.entry(*group).or_insert(last);
            }
        }
    }
    fn chosen(
        &self,
        have: &BTreeSet<DeviceId>,
        resting: &BTreeSet<PeerId>,
        now: u64,
    ) -> Result<Vec<DeviceId>, CoreError> {
        let me = self.group_me()?;
        let runtime = &self.messages.group;
        let dialing = &runtime.dialing;
        let busy = self.busy_devices();
        let sessions = self.auth.registry.0.lock().unwrap().clone();
        let out = dialing.out.len();
        let used = self.guests(&sessions).len() + dialing.opened.len() + out;
        let want = runtime.groups.iter().flatten();
        let mut want: Vec<_> = want
            .map(|(group, known)| {
                let may = |device: &&DeviceId| {
                    have.contains(device) || self.is_free(device, resting, now)
                };
                let mut members: Vec<_> = known.allowed.iter().filter(may).copied().collect();
                // Each device has its own order, so they do not all dial the same few.
                members.sort_by_cached_key(|device| {
                    let mut order = Sha256::new();
                    order.update(me.installation.0);
                    order.update(device.installation.0);
                    (
                        dialing.tries.get(device).map(|tried| tried.at),
                        order.finalize(),
                    )
                });
                let online = known.stands.values().flat_map(|stand| &stand.online);
                let online = online.filter(|device| !dialing.is_doubted(device, now));
                let want = GroupWant {
                    online: online.copied().collect(),
                    members,
                    last: dialing.last(known),
                };
                (group, want)
            })
            .collect();
        let mut seen = dialing.seen.clone();
        seen.retain(|device, _| !dialing.is_doubted(device, now));
        let recent = dialing.tries.keys();
        let recent = recent.filter(|device| dialing.tried_within(device, DIAL_RETRY_MS, now));
        let recent = recent.count();
        let mut limit = MAX_GROUP_LINKS.saturating_sub(used);
        limit = limit.min(MAX_SESSIONS.saturating_sub(sessions.len() + out));
        // Without a place left, only a group that has much fewer sessions than another one gets one, or
        // that had none for long. A contact needs no guest's place: it could come by itself, too.
        if limit == 0 {
            let quiet = self.quiet_guest(&busy, &sessions).is_some();
            let room = sessions.len() + out < MAX_SESSIONS;
            want.retain_mut(|(group, want)| {
                let links = want.members.iter().filter(|device| have.contains(device));
                let links = links.count();
                if self.gives_way(Some(links), &sessions).is_some() {
                    return true;
                }
                let may = |device: &DeviceId| quiet || room && self.is_contact(device.peer);
                want.members.retain(may);
                links == 0 && dialing.is_overdue(group, now)
            });
            limit = 1;
        }
        limit = limit.min(MAX_GROUP_LINKS.saturating_sub(recent)).min(BURST);
        let want: Vec<_> = want.into_iter().map(|want| want.1).collect();
        Ok(targets(&want, have, &seen, limit))
    }
    /// Dials a device, or looks its account's record up if the one here is no good any more.
    async fn dial_member(
        &mut self,
        device: DeviceId,
        to_meet: Option<GroupId>,
        now: u64,
        request: Request,
    ) -> Result<(), CoreError> {
        if self.newest_record(device.peer).is_none() {
            // Another device of that person may have been chosen with this one.
            if self.unknown_people(now).contains(&device.peer) {
                return Ok(());
            }
            let dialing = &mut self.messages.group.dialing;
            dialing.lookups.entry(device.peer).or_default().again(now);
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
        let contact = self.is_contact(device.peer);
        let dialing = &mut self.messages.group.dialing;
        dialing.lookups.remove(&device.peer);
        let tried = dialing.tries.entry(device).or_default();
        // The DHT nodes should not see that this device looks for a stranger if the card says enough.
        let only = tried.misses == 0 && !contact;
        tried.again(now);
        let relay = relay.and_then(|relay| relay.parse().ok());
        let relay = relay.map(|url| CardRelay { url, only });
        let (peer, installation) = (device.peer, device.installation);
        if self.spawn_dial(peer, installation, request, DialFor::Group, relay) {
            self.messages.group.dialing.out.insert(device, to_meet);
        }
        Ok(())
    }
    /// The user confirmed the record of `peer`, so its sessions ended, or there is a new one. Its
    /// devices need no rest.
    pub(in crate::account::manager) fn member_confirmed(&mut self, peer: PeerId) {
        let dialing = &mut self.messages.group.dialing;
        dialing.tries.retain(|device, _| device.peer != peer);
        dialing.at = 0;
    }
    pub(in crate::account::manager) fn good_record(&self, peer: PeerId) -> Option<[u8; 32]> {
        self.newest_record(peer).map(|record| record.hash)
    }
    /// The lookup of an account's record came back. `before` was the good one until then. Without an
    /// answer nobody knows more than before, so the next one is not later for that.
    pub(in crate::account::manager) fn member_looked_up(
        &mut self,
        peer: PeerId,
        answered: bool,
        before: Option<[u8; 32]>,
    ) {
        let good = self.good_record(peer);
        if good.is_some() && good != before {
            self.member_confirmed(peer);
        }
        let lookups = &mut self.messages.group.dialing.lookups;
        if let Some(tried) = lookups.get_mut(&peer).filter(|_| !answered) {
            tried.misses = tried.misses.saturating_sub(1);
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
        let to_meet = runtime.dialing.out.remove(&device).flatten();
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
        if dialed.is_ok()
            && let Some(group) = to_meet
        {
            self.make_room(group, device);
        }
        if let Ok((conn, grant)) = dialed
            && self.install_grant(conn, grant, None).await.is_ok()
            && self.is_contact(peer)
        {
            let opened = &mut self.messages.group.dialing.opened;
            opened.insert(device);
            let (opened, busy) = (opened.len(), self.busy_devices());
            let sessions = self.auth.registry.0.lock().unwrap().clone();
            if self.guests(&sessions).len() + opened > MAX_GROUP_LINKS {
                let out = self.gives_way(Some(0), &sessions);
                let out = out.or_else(|| self.quiet_guest(&busy, &sessions));
                out.into_iter().for_each(|out| self.send_away(out));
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
        let recorded = |peer: &PeerId| self.is_guest(*peer) && self.newest_record(*peer).is_some();
        people.into_iter().filter(recorded).collect()
    }

    /// Whether there is a place for a session with this device, which may take one from a device that
    /// is here only for groups (`gives_way`). An own device, or a contact who has no session, also
    /// takes that of a contact who can go without (`surplus`), or whom only the groups dialed: these may
    /// have more places than their own, as long as nobody else needs them (`chosen`).
    pub(in crate::account::manager) fn make_place(
        &mut self,
        grant: &AuthGrant,
        group: bool,
    ) -> bool {
        let device = DeviceId {
            installation: grant.installation,
            peer: grant.peer,
        };
        let busy = self.busy_devices();
        let sessions = self.auth.registry.0.lock().unwrap().clone();
        let guest = group || self.is_guest(grant.peer);
        let linked: BTreeSet<_> = sessions.iter().map(Session::device).collect();
        let full = guest && self.guests(&sessions).len() >= MAX_GROUP_LINKS;
        // When both dial, a device has two sessions for a moment. They have one place.
        if linked.contains(&device) || linked.len() < MAX_SESSIONS && !full {
            return true;
        }
        let needs = guest.then(|| self.links_of(device, &linked));
        let mut out = self.gives_way(needs, &sessions);
        if out.is_none() && guest && self.is_waited_for(device, &linked) {
            out = self.quiet_guest(&busy, &sessions);
        }
        if out.is_none() && !guest {
            let mut others = sessions.iter().filter(|s| s.ready);
            let own = self.group_me().is_ok_and(|me| me.peer == grant.peer);
            if own || !others.any(|s| s.grant.peer == grant.peer) {
                let opened = &self.messages.group.dialing.opened;
                out = self.surplus(&busy, &sessions);
                out = out.or_else(|| self.quiet(opened, &busy, &sessions));
            }
        }
        let Some(out) = out else {
            return false;
        };
        self.send_away(out);
        true
    }
    /// The group meets the device `comes`, so the one goes that came first of those that are here only
    /// for groups, if all its groups keep enough sessions.
    fn make_room(&mut self, group: GroupId, comes: DeviceId) {
        let sessions = self.auth.registry.0.lock().unwrap().clone();
        let guests = self.guests(&sessions);
        let mut linked: BTreeSet<_> = sessions.iter().map(Session::device).collect();
        linked.insert(comes);
        let mut groups = self.messages.group.groups.iter().flatten();
        let Some((_, known)) = groups.find(|known| *known.0 == group) else {
            return;
        };
        let surplus = |device: &DeviceId| {
            guests.contains(device)
                && known.allowed.contains(device)
                && self.links_of(*device, &linked) > GROUP_LINKS
        };
        if let Some(out) = sessions.iter().map(Session::device).find(surplus) {
            self.send_away(out);
        }
    }
    /// Ends the sessions with a device whose place another one gets.
    pub(super) fn send_away(&mut self, out: DeviceId) {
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
    fn links_of(&self, device: DeviceId, linked: &BTreeSet<DeviceId>) -> usize {
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        let groups = groups.filter(|known| known.allowed.contains(&device));
        let links = groups.map(|known| known.allowed.intersection(linked).count());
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
        let linked = sessions.iter().map(Session::device).collect();
        let guests = guests.map(|device| (self.links_of(device, &linked), device));
        let (links, device) = guests.max_by_key(|guest| guest.0)?;
        needs
            .is_none_or(|needs| links >= needs.saturating_add(2))
            .then_some(device)
    }
    /// The devices with a session on which something is under way. Whoever holds a copy of the sessions
    /// makes them look so.
    fn busy_devices(&self) -> BTreeSet<DeviceId> {
        let sessions = self.auth.registry.0.lock().unwrap();
        let busy = sessions.iter().filter(|session| !session.is_idle());
        busy.map(Session::device).collect()
    }
    /// Whether a group of `device` has had no session for long.
    fn is_waited_for(&self, device: DeviceId, linked: &BTreeSet<DeviceId>) -> bool {
        let (runtime, now) = (&self.messages.group, self.schedule_now());
        let mut groups = runtime.groups.iter().flatten();
        groups.any(|(group, known)| {
            known.allowed.contains(&device)
                && known.allowed.is_disjoint(linked)
                && runtime.dialing.is_overdue(group, now)
        })
    }
    /// The device that goes for a group without a session: of those that are here only for groups the one
    /// that came first, once it gave everything and wants nothing more (`is_done_with`). Its own groups
    /// may have no other session. They are the ones that wait then, and take a place in the same way.
    fn quiet_guest(&self, busy: &BTreeSet<DeviceId>, sessions: &[Session]) -> Option<DeviceId> {
        self.quiet(&self.guests(sessions), busy, sessions)
    }
    fn quiet(
        &self,
        of: &BTreeSet<DeviceId>,
        busy: &BTreeSet<DeviceId>,
        sessions: &[Session],
    ) -> Option<DeviceId> {
        let now = self.schedule_now();
        let mut devices = sessions.iter().map(Session::device);
        devices.find(|device| {
            of.contains(device) && !busy.contains(device) && self.is_done_with(device, now)
        })
    }
    /// The contact's device that is missed least. Nothing is under way with it, and each group that it
    /// is in has enough sessions without it.
    fn surplus(&self, busy: &BTreeSet<DeviceId>, sessions: &[Session]) -> Option<DeviceId> {
        let idle = sessions.iter().map(Session::device);
        let idle = idle.filter(|d| self.is_contact(d.peer) && !busy.contains(d));
        let linked = sessions.iter().map(Session::device).collect();
        let links = idle.map(|device| (self.links_of(device, &linked), device));
        // No group at all is the most.
        let links = links.filter(|(links, _)| (GROUP_LINKS + 1..usize::MAX).contains(links));
        links.max_by_key(|(links, _)| *links).map(|found| found.1)
    }
    /// Whether `peer`'s sessions are only for groups, so that they leave their place to an own
    /// device or a contact.
    fn is_guest(&self, peer: PeerId) -> bool {
        self.follows_group_record(peer) && self.group_me().is_ok_and(|me| me.peer != peer)
    }
    /// The account record of `peer` that counts, of those this device has, if it is good now. For a
    /// contact it may be one that the user did not confirm yet.
    fn newest_record(&self, peer: PeerId) -> Option<&SignedRecord> {
        let remote = self.local().ok()?.remote.iter().find(|r| r.peer == peer);
        let held = remote
            .into_iter()
            .flat_map(|r| r.conflict.iter().chain([&r.accepted]));
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        let given = groups.filter_map(|known| known.records.get(&peer));
        let revoked = self.revoked_of(peer);
        let newest = held.chain(given);
        let newest = newest.max_by_key(|record| rank(record, &revoked))?;
        let now = self.services.clock.unix_seconds();
        (newest.current(now) && !newest.record.is_expired(now)).then_some(newest)
    }
    /// Whether a device of a contact who shares a group showed an account record older than what this
    /// account has of that contact. A device that lags behind or was revoked does that, and it dials
    /// for the group again and again. It says nothing new, so it must not raise a conflict or take the
    /// place of the record that waits for the user. What only the group has does not count: the user
    /// did not hear of that, and has to hear of a change.
    pub(in crate::account::manager) fn is_outdated(
        &self,
        peer: PeerId,
        shown: &SignedRecord,
    ) -> bool {
        let remote = self.local().ok().map(|local| local.remote.iter());
        let known = remote.into_iter().flatten().find(|r| r.peer == peer);
        let newer = |r: &RemoteRecord| {
            let mut held = r.conflict.iter().chain([&r.accepted]);
            held.any(|held| shown.seq < held.seq)
        };
        self.is_contact(peer) && self.group_shared(peer) && known.is_some_and(newer)
    }
    /// The record that a device of `peer` is dialed under for a group. That of somebody who has no leaf
    /// here, perhaps because another branch gave it, may be only in the group.
    pub(in crate::account::manager) fn member_record(&self, peer: PeerId) -> Option<SignedRecord> {
        self.newest_record(peer).cloned()
    }
}

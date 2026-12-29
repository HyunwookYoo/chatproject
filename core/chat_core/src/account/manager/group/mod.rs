//! The group conversations of the account actor (frame kind 19): which groups there are, who
//! shares them, `sync`, which brings the entries of member devices to each other (M9 design 9.1),
//! and `commit`, which keeps the MLS state in step with the members (7.1). The rules are in
//! `crate::group`, the rows in `message::group_store`.
//!
//! What this keeps is only about sessions that are up. How far a pull came is in the database, so a
//! link that drops, a group that ends or a peer that restarts loses nothing by forgetting it here.
use super::*;
use crate::account::InstallationId;
use crate::account::auth::AuthGrant;
use crate::account::connection::{Input, MAX_REMOTE, Out, RemoteRecord, Session};
use crate::account::contacts::Contact;
use crate::account::publication::SignedRecord;
use crate::group::roster::{Revoked, Roster, newest_revokes, rank, revoked};
use crate::group::wire::{Entry, GroupFrame, GroupHello, GroupReply};
use crate::group::{
    ASK_AGAIN_MS, CommitHash, DeviceId, EntryHash, GroupId, LINK_MS, MAX_HELLOS, MAX_ONLINE,
    MAX_PAGE, MAX_PEOPLE, UNHEARD_MS,
};
use crate::message::group_store::texts::Waiting;
use crate::message::group_store::{
    GroupDbOp, GroupDbReply, GroupStatus, NOT_FOUND, Taken, Unpushed,
};
use crate::message::store::{MessageDbOp, MessageDbReply};
use crate::message::types::GroupPhase;
use std::collections::{BTreeMap, BTreeSet};
use tokio::time::Instant;

mod commit;
mod connect;
mod join;
mod missed;
mod offer;
mod push;
pub(super) mod queue;
mod refusal;
mod send;
pub(super) mod sync;
use commit::Plan;
pub(super) use connect::Try;
use connect::{Dialing, QUIET_MS};
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub use connect::{GroupWant, targets as group_targets};
use missed::Missed;
use offer::Offered;
use queue::Queues;
use refusal::Refusals;
use send::Notices;
pub(crate) use sync::GroupEvent;
use sync::{Link, Pull, Want};

/// Work that is not about one group.
const NO_GROUP: GroupId = crate::message::ConversationId([0; 32]);
/// How long a person who shares no group any more may still fetch the Commit that says so.
const END_MS: u64 = 10_000;
/// Between two looks at what a group may forget.
const UPKEEP_MS: u64 = 86_400_000;

#[derive(Default)]
pub(crate) struct Runtime {
    /// The lifecycle that everything here belongs to: a new one starts over.
    ticket: u64,
    /// `None` until they are read.
    groups: Option<BTreeMap<GroupId, Known>>,
    /// They are being read one by one, so somebody may have a leaf in one that is not there yet.
    loading: bool,
    /// The groups that are over, each with what this account's other devices are told of it
    /// (`GroupStatus::named`).
    over: BTreeMap<GroupId, [u8; 32]>,
    /// Until then the devices that are on may still come (scheduler time).
    linked_by: u64,
    /// What `group_unpushed` had of the last minute at the start. Until `linked_by` a session may still
    /// bring it.
    leftover: Unpushed,
    /// One for each session with a device that shares a group.
    links: BTreeMap<DeviceId, Link>,
    /// Which devices take frame kind 19. A dropped link does not change that.
    versions: BTreeMap<DeviceId, Version>,
    /// People who share no group any more, and when their sessions end (scheduler time).
    ends: BTreeMap<PeerId, u64>,
    /// How many pulls there were.
    pulls: u64,
    /// Stands for the account records that the groups were read with.
    records: [u8; 32],
    notices: Option<Notices>,
    offered: Offered,
    dialing: Dialing,
    refusals: Refusals,
    queues: Queues,
    /// When there is work again before the next tick.
    pub(super) turn_at: Option<Instant>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    trace: GroupTrace,
    /// This core behaves like a released M8 app.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    m8: bool,
    /// How many requests are answered before one that gets `Busy`.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    busy_after: Option<usize>,
    /// Nothing comes of this core's Commits.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    never_commit: bool,
    /// This core always says that there is more in its log.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    endless: bool,
    /// What this core answers, true or not, whoever asks it for a text in plain.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    plain: Option<GroupReply>,
    /// The answers to this core's questions take this long.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    slow: std::time::Duration,
    /// What this core says about its state in that group, true or not.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    claim: Option<crate::group::card::StateInfo>,
    /// This core dials members' devices by itself.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    dials: Dials,
}

/// What a device's app understands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Version {
    M9,
    /// It did not know the question. It is asked again when its account's record is another one.
    Older {
        record: Option<[u8; 32]>,
    },
}

/// A group as this device has it, without its content.
struct Known {
    tip: CommitHash,
    epoch: u64,
    /// The newest Commits of this device's branch. None while it has no state.
    commits: BTreeSet<CommitHash>,
    facts: [u8; 32],
    /// `GroupStatus::named`.
    named: Option<[u8; 32]>,
    people: BTreeSet<PeerId>,
    /// Whose account records this device keeps for the group (`placed`), and whether they have a leaf.
    placed: BTreeMap<PeerId, bool>,
    me: PeerId,
    /// The other devices of the members, with or without a leaf.
    members: BTreeSet<DeviceId>,
    /// Those of them that belong to a member now.
    allowed: BTreeSet<DeviceId>,
    /// This device belongs to a member now, in the group or not yet. While it is `Joining` that counts as so:
    /// it may not have the changes yet that say who is in.
    belongs: bool,
    /// The members' account records as the group has them.
    records: BTreeMap<PeerId, SignedRecord>,
    revoked: Revoked,
    /// See `GroupStatus`.
    waits: u64,
    /// What this was when a device was asked for all its changes, which it gave: more of them do not help.
    compared: BTreeMap<DeviceId, u64>,
    /// Who was in `members` since the start. The database decides what one of them still gets.
    seen: BTreeSet<DeviceId>,
    /// An entry came since this was read.
    stale: bool,
    upkeep_at: u64,
    /// The last upkeep found that nobody has heard for too long that the person left. The next one ends
    /// that.
    unheard: bool,
    /// This device is in.
    state: bool,
    /// The person left, and this device passes that on.
    leaving: bool,
    /// When it asks the members again where they stand, if no Commit took it out by then.
    leave_at: Option<u64>,
    /// Another branch wins and only a Welcome brings this device there. It asks for one like a device
    /// that is not in.
    lost: bool,
    /// When a device that needs a Welcome looks whether to ask for one: from time to time, and as soon
    /// as a device turns out to be `ahead`.
    look_at: u64,
    missed: Missed,
    waiting: Waiting,
    /// Nothing is sealed before (scheduler time).
    seal_after: u64,
    /// The texts that devices do not have yet and that were not pushed to them. `None`: only the database
    /// knows, as at the start and after a text was sealed.
    unpushed: Option<Unpushed>,
    /// When to look for what goes into queues, and whether this device's card is still right (scheduler
    /// time).
    queue_at: u64,
    card_at: u64,
    /// This device has read its queue of the group to the end since the start, or since it came in.
    queue_read: bool,
    /// When nothing was missing from it (scheduler and wall time). It says who is in until something that
    /// came since may be gone (`end_old_reads`).
    queue_whole: Option<(u64, u64)>,
    /// When a device of another member gave everything it has (wall time), if that queue was not read to its
    /// end since. Together that makes the queue whole again.
    queue_met: Option<u64>,
    /// Something of the group is another one since the entries that wait (`group_held`) were looked at.
    held: bool,
    /// The devices with a session that said where they stand.
    stands: BTreeMap<DeviceId, Stand>,
    /// Entries come from one device at a time, or two would give the same ones.
    pull: Option<Pull>,
    /// Who has something for this device, in turn. At most one item for each device.
    due: VecDeque<(DeviceId, Want)>,
    /// Who gave something that is not theirs to give as far as this device knows. A change of the
    /// group may tell otherwise, so they are asked again then and not before.
    refused: BTreeSet<DeviceId>,
    /// New entries that the others have not heard of.
    news: BTreeMap<EntryHash, Heard>,
    /// When the others were told last.
    told: Option<Instant>,
    plan: Option<Plan>,
}
impl Known {
    fn new(group: GroupId, status: &GroupStatus, me: DeviceId) -> Self {
        let mut known = Self {
            tip: CommitHash(group.0),
            epoch: 0,
            commits: BTreeSet::new(),
            facts: [0; 32],
            named: None,
            people: BTreeSet::new(),
            placed: BTreeMap::new(),
            me: me.peer,
            members: BTreeSet::new(),
            allowed: BTreeSet::new(),
            belongs: false,
            records: BTreeMap::new(),
            revoked: BTreeMap::new(),
            waits: 0,
            compared: BTreeMap::new(),
            seen: BTreeSet::new(),
            stale: false,
            upkeep_at: 0,
            unheard: false,
            state: false,
            leaving: false,
            leave_at: None,
            lost: false,
            look_at: 0,
            missed: Missed::new(status),
            waiting: Waiting::default(),
            seal_after: 0,
            unpushed: None,
            queue_at: 0,
            card_at: 0,
            queue_read: false,
            queue_whole: None,
            queue_met: None,
            held: true,
            stands: BTreeMap::new(),
            pull: None,
            due: VecDeque::new(),
            refused: BTreeSet::new(),
            news: BTreeMap::new(),
            told: None,
            plan: None,
        };
        known.read(status, me);
        known
    }
    fn read(&mut self, status: &GroupStatus, me: DeviceId) {
        self.waiting = status.waiting.clone();
        self.queue_at = 0;
        if let Some((epoch, tip)) = status.tip.commits.last() {
            (self.epoch, self.tip) = (*epoch, *tip);
        }
        self.commits = status.tip.commits.iter().map(|commit| commit.1).collect();
        self.facts = status.facts;
        self.named = status.named;
        self.waits = status.waits;
        if status.state && !self.state {
            self.card_at = 0;
            self.queue_read = false;
        }
        self.state = status.state;
        self.leaving = status.phase == GroupPhase::Leaving;
        self.lost = status.lost;
        self.people = people(&status.roster, status);
        self.placed = placed(&self.people, status);
        self.allowed = status.roster.devices().into_iter().collect();
        self.belongs = self.allowed.remove(&me) || status.phase == GroupPhase::Joining;
        self.members = self.allowed.clone();
        self.members.extend(status.tip.leaves.iter().copied());
        self.members.remove(&me);
        let records = status.records.iter();
        self.records = records.map(|r| (signer(r), r.clone())).collect();
        self.revoked = revoked(&status.revokes);
        self.seen.extend(self.members.iter().copied());
        self.missed.read(status);
        self.plan = Plan::read(status, me, self.winner_here(), self.plan.take());
        self.stale = false;
    }
    /// Whether it is time to see if this device has to ask for a Welcome.
    fn has_to_look(&self, now: u64) -> bool {
        (self.lost || !self.state) && self.look_at <= now
    }
    /// Whether a device is linked to whose state only a Welcome brings this one.
    fn is_behind(&self) -> bool {
        let mut stands = self.stands.iter();
        stands.any(|(device, stand)| {
            stand.ahead && self.members.contains(device) && (!self.state || self.is_apart(*device))
        })
    }
    /// See `grant`.
    fn winner_here(&self) -> bool {
        self.lost && self.is_behind()
    }
    /// This device took everything that `device` gives, and still only a Welcome brings it there
    /// (`ahead`), or not. Returns whether to read the own queue now: another member that gives everything
    /// makes it whole again. An own device may have been away as long as this one.
    #[must_use]
    fn took_all(&mut self, device: DeviceId, ahead: bool, wall: u64) -> bool {
        let had_met = self.has_met_others();
        let stand = self.stands.entry(device).or_default();
        let first = !stand.gave;
        self.stale |= stand.ahead != ahead;
        (stand.ahead, stand.gave) = (ahead, true);
        if ahead {
            self.look_at = 0;
        }
        let met = !ahead && device.peer != self.me && self.members.contains(&device);
        if met {
            self.queue_met = Some(wall);
        }
        self.has_met_since(had_met);
        met && first && self.queue_read && self.queue_whole.is_none()
    }
}
/// Where another device and this one stand in a group, as each told the other last.
#[derive(Default)]
struct Stand {
    /// `None`: it has only the first state, or none.
    tip: Option<CommitHash>,
    told: Option<CommitHash>,
    /// It gave a Commit since then that this device cannot follow, so `tip` may be an old one.
    strayed: bool,
    /// See `took_all`.
    ahead: bool,
    /// This device took everything it gives, once on this session.
    gave: bool,
    /// It says that this device, which is `leaving`, is no member (`Manager::greet`).
    out: bool,
    /// Which devices it says are on.
    online: Vec<DeviceId>,
}
struct Heard {
    /// Not earlier, so that its maker can give it to everyone first. What came together has the
    /// same.
    tell_at: Instant,
    /// Who has it already.
    by: BTreeSet<DeviceId>,
}
fn signer(record: &SignedRecord) -> PeerId {
    PeerId(record.packet.public_key().to_bytes())
}
/// Whose account records are kept for a group: of everybody with a leaf, and of those who ask for one as
/// long as there is room in the group. A device without a state cannot tell who is in.
fn placed(people: &BTreeSet<PeerId>, status: &GroupStatus) -> BTreeMap<PeerId, bool> {
    let leaves = status.tip.leaves.iter();
    let mut placed: BTreeMap<_, _> = leaves.map(|device| (device.peer, true)).collect();
    let asking = status.joins.keys().map(|device| device.peer);
    let others = people.iter().copied().filter(|_| !status.state);
    for peer in asking.chain(others) {
        if placed.len() < MAX_PEOPLE {
            placed.entry(peer).or_insert(false);
        }
    }
    placed
}
/// The members, and whoever still has a leaf.
fn people(roster: &Roster, status: &GroupStatus) -> BTreeSet<PeerId> {
    let leaves = status.tip.leaves.iter().map(|device| device.peer);
    roster.people.keys().copied().chain(leaves).collect()
}

impl Manager {
    /// `group_db` is the name of the same step for 1:1 conversations (`manager/mls.rs`).
    pub(super) async fn groups_db(
        &mut self,
        group: GroupId,
        op: GroupDbOp,
        request: Request,
    ) -> Result<GroupDbReply, CoreError> {
        let reply = self.message_db(MessageDbOp::Group(group, op), request);
        match reply.await {
            Ok(MessageDbReply::GroupDb(reply)) => {
                if let GroupDbReply::Taken(taken) = &reply
                    && (taken.read || !taken.stored.is_empty())
                {
                    self.has_notices(taken.read.then_some(group));
                }
                Ok(reply)
            }
            Ok(_) => Err(unavailable(ErrorCode::InvalidMessage)),
            Err(error) => {
                // A 1:1 conversation took its id back from a false group (`join::drop_false`).
                if error.detail == NOT_FOUND {
                    let groups = self.messages.group.groups.iter_mut();
                    groups.for_each(|groups| drop(groups.remove(&group)));
                }
                Err(error)
            }
        }
    }

    /// Whether `peer` is in a group with this account.
    pub(super) fn group_shared(&self, peer: PeerId) -> bool {
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        groups.into_iter().any(|known| known.people.contains(&peer))
    }
    /// The devices that `peer` revoked, as the groups that this account shares with it know.
    pub(super) fn revoked_of(&self, peer: PeerId) -> BTreeSet<InstallationId> {
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        let revoked = groups.filter_map(|known| known.revoked.get(&peer));
        revoked.flatten().copied().collect()
    }
    /// Whether `peer`, a contact, revoked that device, as the groups know.
    pub(super) fn is_revoked(&self, peer: PeerId, installation: InstallationId) -> bool {
        self.is_contact(peer) && self.revoked_of(peer).contains(&installation)
    }
    /// Whether this app knows that a device of `peer`, a contact, is out. The accepted list may still
    /// name it, as the device can sign a newer one. It gets nothing 1:1 all the same.
    pub(super) fn is_out(&self, peer: PeerId, installation: InstallationId) -> bool {
        let contacts = self.local().map_or(&[][..], |local| &local.contacts);
        let mut contacts = contacts.iter().filter(|c| c.peer == peer);
        contacts.any(|c| c.left.contains(&installation)) || self.is_revoked(peer, installation)
    }
    /// Keeps in the contacts which of their devices a group says are revoked, as that has to outlive
    /// the group.
    async fn keep_revoked(&mut self, revoked: &Revoked, request: Request) -> Result<(), CoreError> {
        let local = self.local()?;
        let news = |c: &Contact| {
            revoked
                .get(&c.peer)
                .is_some_and(|devices| devices.iter().any(|d| !c.left.contains(d)))
        };
        if !local.contacts.iter().any(news) {
            return Ok(());
        }
        let mut contacts = local.contacts.clone();
        for contact in contacts.iter_mut().filter(|c| news(c)) {
            let held = local.remote.iter().find(|r| r.peer == contact.peer);
            let revoked = revoked[&contact.peer].iter().copied();
            contact.keep_out(revoked, held.map(|r| &r.accepted.record));
        }
        self.commit_contacts(contacts, request).await
    }
    /// Which devices no list of `peer` brings back by itself. The groups do not go by `left`: all
    /// members agree on who is in, and only this app saw that.
    pub(super) fn out_of(&self, peer: PeerId) -> Out {
        let contacts = self.local().map_or(&[][..], |local| &local.contacts);
        let contact = contacts.iter().find(|c| c.peer == peer);
        Out {
            revoked: self.revoked_of(peer),
            left: contact.into_iter().flat_map(|c| &c.left).copied().collect(),
        }
    }
    /// Whether the account record of `peer` is kept for a group, and whether for a leaf there.
    pub(super) fn placed(&self, peer: PeerId) -> Option<bool> {
        let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        groups.filter_map(|known| known.placed.get(&peer).copied()).max()
    }
    /// Puts a new record into `remote`. If all places are taken somebody gives way, who is returned: for
    /// a `contact` always one who is none, best a member, whose record the group still has. For a member
    /// with a leaf one who only asked for one.
    pub(super) fn give_place(
        &self,
        remote: &mut Vec<RemoteRecord>,
        record: RemoteRecord,
        contact: bool,
    ) -> Result<Option<RemoteRecord>, CoreError> {
        let mut left = None;
        if remote.len() >= MAX_REMOTE {
            let leaf = |peer| self.placed(peer) == Some(true);
            let others = remote.iter().enumerate();
            let others = others.filter(|(_, other)| !self.is_contact(other.peer));
            let first = others
                .map(|(at, other)| ((!self.group_shared(other.peer), leaf(other.peer)), at))
                .filter(|(rank, _)| contact || leaf(record.peer) && *rank == (false, false))
                .min();
            let (_, at) = first.ok_or_else(|| unavailable(ErrorCode::StorageFull))?;
            left = Some(remote.remove(at));
        }
        let at = remote.partition_point(|other| other.peer < record.peer);
        remote.insert(at, record);
        Ok(left)
    }
    pub(super) fn is_contact(&self, peer: PeerId) -> bool {
        self.local()
            .is_ok_and(|local| local.contacts.iter().any(|c| c.peer == peer))
    }
    /// Whether `peer`'s record goes by the groups' rule (`RemoteRecord::follow`) and not by the
    /// one for contacts.
    pub(super) fn follows_group_record(&self, peer: PeerId) -> bool {
        self.group_shared(peer) && !self.is_contact(peer)
    }

    fn group_me(&self) -> Result<DeviceId, CoreError> {
        let local = self.local()?;
        Ok(DeviceId {
            installation: local.device.installation_id(),
            peer: local.keys.peer_id(),
        })
    }

    /// Reads the groups, once for each lifecycle.
    pub(super) async fn load_groups(&mut self, request: Request) -> Result<(), CoreError> {
        self.group_me()?;
        let (now, wall) = (self.schedule_now(), self.services.clock.wall_ms());
        let runtime = &mut self.messages.group;
        if runtime.ticket != request.ticket {
            runtime.ticket = request.ticket;
            runtime.linked_by = now.saturating_add(LINK_MS);
            runtime.groups = None;
            runtime.over.clear();
            runtime.links.clear();
            runtime.offered = Offered::default();
            runtime.ends.clear();
            runtime.dialing.start_over();
            runtime.queues = Queues::default();
        }
        if runtime.groups.is_some() {
            return Ok(());
        }
        let reply = self.groups_db(NO_GROUP, GroupDbOp::List { wall }, request).await?;
        let GroupDbReply::Groups(open, over, leftover) = reply else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        self.messages.group.leftover = leftover;
        self.messages.group.groups = Some(BTreeMap::new());
        // The app may have ended before it notified what came.
        if !open.is_empty() {
            self.has_notices(None);
        }
        self.messages.group.loading = true;
        let mut read = Ok(());
        for id in open.into_iter().chain(over) {
            read = self.refresh_group(id, request).await;
            if read.is_err() {
                self.messages.group.groups = None;
                break;
            }
        }
        self.messages.group.loading = false;
        if read.is_ok() {
            let groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
            let records = groups.flat_map(|known| known.records.values());
            let contacts = records.filter(|record| self.is_contact(signer(record)));
            let contacts = contacts.cloned().collect();
            read = self.keep_member_records(contacts, request).await;
            if read.is_err() {
                self.messages.group.groups = None;
            }
        }
        read
    }

    /// Reads one group again after it changed, and lets that take effect: who is told of it, whose
    /// account record is kept, whose sessions end.
    async fn refresh_group(&mut self, group: GroupId, request: Request) -> Result<(), CoreError> {
        let me = self.group_me()?;
        let GroupDbReply::Status(status) =
            self.groups_db(group, GroupDbOp::Status, request).await?
        else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        let runtime = &mut self.messages.group;
        let Some(groups) = &mut runtime.groups else {
            return Ok(());
        };
        let named = groups.get(&group).map(|known| known.named);
        let named = named.unwrap_or_else(|| runtime.over.get(&group).copied());
        if named != status.named {
            let links = runtime.links.iter_mut();
            for (_, link) in links.filter(|link| link.0.peer == me.peer) {
                link.lists = true;
            }
        }
        runtime.over.remove(&group);
        runtime.dialing.read(&status.seen);
        // The members or their records may be other ones.
        runtime.dialing.at = 0;
        let before;
        // Its queue goes with the group and comes with it.
        let queues_change;
        if status.phase == GroupPhase::Left {
            let known = groups.remove(&group);
            queues_change = known.is_some();
            before = known.map_or_else(BTreeSet::new, |known| known.people);
            runtime
                .over
                .extend(status.named.map(|named| (group, named)));
        } else {
            // A device with a leaf, or one that asked for it, runs this version.
            let proven = status.tip.leaves.iter().chain(status.joins.keys());
            for device in proven {
                runtime.versions.insert(*device, Version::M9);
            }
            let known = match groups.entry(group) {
                std::collections::btree_map::Entry::Occupied(known) => {
                    let known = known.into_mut();
                    before = std::mem::take(&mut known.people);
                    let (members, allowed) = (known.members.clone(), known.allowed.clone());
                    let (stood, lost) = ((known.tip, known.facts), known.lost);
                    known.read(&status, me);
                    queues_change = false;
                    // Its queue may be one that somebody knows who is out.
                    if !allowed.is_subset(&known.allowed) {
                        known.card_at = 0;
                    }
                    // Whoever said so may have been wrong, and another branch may still win.
                    if lost && !known.lost {
                        known
                            .stands
                            .values_mut()
                            .for_each(|stand| stand.told = None);
                    }
                    // It named no group to the others in which it did not see its person yet.
                    if !before.contains(&me.peer) && known.people.contains(&me.peer) {
                        let links = runtime.links.iter_mut();
                        for (_, link) in links.filter(|link| link.0.peer == me.peer) {
                            link.lists = true;
                        }
                    }
                    if (stood, lost) != ((known.tip, known.facts), known.lost) {
                        known.seal_after = 0;
                        known.held = true;
                        for device in std::mem::take(&mut known.refused) {
                            known.want(device, Want::All { facts: true });
                        }
                    }
                    for device in known.members.difference(&members) {
                        if let Some(link) = runtime.links.get_mut(device) {
                            link.say(group);
                        }
                    }
                    known
                }
                std::collections::btree_map::Entry::Vacant(place) => {
                    (before, queues_change) = (BTreeSet::new(), true);
                    let known = place.insert(Known::new(group, &status, me));
                    known.look_at = runtime.linked_by;
                    for (device, link) in &mut runtime.links {
                        if known.members.contains(device) {
                            link.say(group);
                        }
                    }
                    known
                }
            };
            for person in &known.people {
                runtime.ends.remove(person);
            }
        }
        for person in before {
            self.end_later(person);
        }
        if queues_change {
            self.queue_changed();
        }
        // As soon as they are read: the store keeps nothing of a group that is over.
        let mut kept = self.keep_revoked(&revoked(&status.revokes), request).await;
        if kept.is_ok() {
            kept = self.mend_records(group, &status, request).await;
        }
        if kept.is_ok() {
            kept = self.keep_member_records(status.records, request).await;
        }
        // Tried again at the next tick.
        if kept.is_err()
            && let Some(known) = self.known_group(group)
        {
            known.stale = true;
        }
        kept
    }
    /// The sessions with someone who shares no group any more end soon. This account's own devices
    /// keep theirs, which carry more than groups.
    fn end_later(&mut self, person: PeerId) {
        let own = self.group_me().is_ok_and(|me| me.peer == person);
        if !own && !self.group_shared(person) {
            let ends_at = self.schedule_now().saturating_add(END_MS);
            let ends = &mut self.messages.group.ends;
            ends.entry(person).or_insert(ends_at);
        }
    }

    /// Keeps the account records of members in the account state, so that this device can reach
    /// people it does not have as contacts, and takes a contact's newer list. Anybody can make up
    /// people, so only those have a place who have a leaf or ask for one (`placed`). Whoever does not
    /// any more loses it, or others would take all places in turns; at a start `prune_remote` sees to
    /// that. When that is full, a new one has none: the group goes on, and that member is heard through
    /// the others.
    pub(super) async fn keep_member_records(
        &mut self,
        records: Vec<SignedRecord>,
        request: Request,
    ) -> Result<(), CoreError> {
        let mut remote = self.local()?.remote.clone();
        let all = !self.messages.group.loading;
        let over = |peer| all && self.follows_group_record(peer) && self.placed(peer).is_none();
        let mut left: Vec<_> = remote.iter().filter(|r| over(r.peer)).cloned().collect();
        if !left.is_empty() {
            // A 1:1 conversation keeps the record, as in `end_sessions`.
            let talks = self.group_peers(request).await?;
            left.retain(|r| !talks.contains(&r.peer));
            remote.retain(|r| left.iter().all(|gone| gone.peer != r.peer));
        }
        let now = self.services.clock.unix_seconds();
        let (mut met, mut changed) = (Vec::new(), !left.is_empty());
        for record in records {
            let peer = signer(&record);
            if peer == self.local()?.keys.peer_id() || !self.group_shared(peer) {
                continue;
            }
            let held = remote.binary_search_by_key(&peer, |r| r.peer);
            if self.is_contact(peer) {
                // By the rule for contacts. What the user has to look at comes from a lookup or from
                // that person's devices. At a start a group that is not read yet may know that a
                // device in the list is revoked, so that `load_groups` gives these again after it.
                let out = self.out_of(peer);
                if let Ok(at) = held
                    && all
                    && !record.record.is_expired(now)
                    && remote[at].takes(&record, now, &out)
                {
                    let _ = remote[at].observe(record, now, &out);
                    changed = true;
                }
                continue;
            }
            match held {
                Ok(at) => changed |= remote[at].follow(record, &self.revoked_of(peer)),
                Err(_) if self.placed(peer).is_none() => {}
                Err(_) => {
                    let record = RemoteRecord::kept(peer, record);
                    if let Ok(gone) = self.give_place(&mut remote, record, false) {
                        left.extend(gone);
                        met.push(peer);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.commit_remote_without(left, remote, request).await?;
            self.auth.strangers.retain(|r| !met.contains(&r.peer));
        }
        Ok(())
    }
    /// `peer` is no contact any more: its record goes by the groups they share from now on.
    pub(super) fn follow_group_record_of(&mut self, peer: PeerId) {
        let groups = self.messages.group.groups.iter_mut();
        for known in groups.flat_map(BTreeMap::values_mut) {
            known.stale |= known.people.contains(&peer);
        }
        self.group_soon();
    }

    /// The last group with these people ended a while ago.
    async fn end_sessions(&mut self, request: Request) -> Result<(), CoreError> {
        let now = self.schedule_now();
        let ends = self.messages.group.ends.iter();
        let due: Vec<_> = ends.filter(|end| *end.1 <= now).map(|end| *end.0).collect();
        for peer in due {
            if !self.group_shared(peer) && !self.is_contact(peer) {
                // A 1:1 conversation keeps the record and the session, as it does for a contact
                // that was deleted.
                if !self.group_peers(request).await?.contains(&peer) {
                    self.restrict_peer_grants(peer);
                    let mut remote = self.local()?.remote.clone();
                    remote.retain(|r| r.peer != peer);
                    self.commit_remote(remote, request).await?;
                }
            }
            self.messages.group.ends.remove(&peer);
        }
        Ok(())
    }

    /// One turn of the group work, also between two ticks: a long catch-up is many short turns, and
    /// everything else goes between them.
    pub(super) async fn poll_group(&mut self) {
        self.messages.group.turn_at = None;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.mls.m4_peer || self.messages.group.m8 {
            return;
        }
        let Ok(request) = self.ready() else { return };
        // A failure leaves the rest to the next tick.
        if self.group_turn(request).await.is_err() {
            return;
        }
        let now = self.schedule_now();
        let runtime = &mut self.messages.group;
        let groups = || runtime.groups.iter().flat_map(BTreeMap::values);
        let seals = |known: &Known| known.to_seal(now, runtime.linked_by).is_some();
        let queued = self.messages.queue.has_group_entries(request.ticket);
        runtime.turn_at = if queued || groups().any(|known| known.can_go_on() || seals(known)) {
            Some(Instant::now())
        } else {
            groups().filter_map(Known::news_at).min()
        };
    }
    async fn group_turn(&mut self, request: Request) -> Result<(), CoreError> {
        self.load_groups(request).await?;
        self.end_old_reads();
        self.end_sessions(request).await?;
        self.keep_up(request).await?;
        self.follow_records()?;
        self.link_sessions();
        self.offer_invites(request).await?;
        self.choose(request).await?;
        self.take_entries(request).await?;
        self.start_pulls(request).await?;
        self.refresh_stale(request).await?;
        self.take_held(request).await?;
        self.end_leaves(request).await?;
        self.seal_texts(request).await;
        self.notify_group(request).await?;
        self.tell_apart();
        self.ask_to_get_in(request).await?;
        self.tell_missed(request).await?;
        self.take_turns(request).await?;
        self.make_cards(request).await;
        self.fill_queues(request).await;
        self.spread_news(request).await?;
        self.ask(request).await?;
        // It writes, and whoever is on does not wait for that.
        self.push_unreached(request).await;
        Ok(())
    }
    /// There is work now.
    pub(super) fn group_soon(&mut self) {
        self.messages.group.turn_at = Some(Instant::now());
    }

    /// This device waits for the Commit that takes it out, and a member says that it is out, which gave
    /// everything and was given all changes, also a leave that it did not know. No Commit may come then: it
    /// went to a branch on which this device never had a leaf. A session may be older than what the member
    /// knows now, so it is asked again.
    async fn end_leaves(&mut self, request: Request) -> Result<(), CoreError> {
        let (mut over, now) = (Vec::new(), self.schedule_now());
        let runtime = &mut self.messages.group;
        for (group, known) in runtime.groups.iter_mut().flatten() {
            if !known.leaving {
                known.leave_at = None;
                known.stands.values_mut().for_each(|stand| stand.out = false);
            }
            if !known.leaving || !known.state || known.stale {
                continue;
            }
            let mut stands = known.stands.iter();
            let says = stands.find(|(device, stand)| {
                let link = runtime.links.get(device);
                let told = link.is_some_and(|link| link.has_given(*group));
                stand.out && stand.gave && told && !known.pulls_all(**device)
            });
            over.extend(says.map(|(device, _)| (*group, *device)));
            let at = known.leave_at.get_or_insert(now.saturating_add(UNHEARD_MS));
            if *at <= now {
                *at = now.saturating_add(UNHEARD_MS);
                for device in &known.members {
                    if let Some(link) = runtime.links.get_mut(device) {
                        link.say(*group);
                    }
                }
            }
        }
        for (group, from) in over {
            let wall = self.services.clock.wall_ms();
            let op = GroupDbOp::SaidOut { from, wall };
            if let GroupDbReply::Stopped(_) = self.groups_db(group, op, request).await? {
                self.refresh_group(group, request).await?;
            } else if let Some(known) = self.known_group(group) {
                known.stands.entry(from).or_default().out = false;
            }
        }
        Ok(())
    }
    async fn refresh_stale(&mut self, request: Request) -> Result<(), CoreError> {
        let groups = self.messages.group.groups.iter().flatten();
        let stale: Vec<_> = groups.filter(|g| g.1.stale).map(|g| *g.0).collect();
        for group in stale {
            self.refresh_group(group, request).await?;
        }
        Ok(())
    }
    /// At the start and once a day: applies what waited when the app ended, and forgets what is old.
    /// One group a turn.
    async fn keep_up(&mut self, request: Request) -> Result<(), CoreError> {
        let (now, wall) = (self.schedule_now(), self.services.clock.wall_ms());
        let groups = self.messages.group.groups.iter_mut().flatten();
        let mut due = groups.filter(|g| g.1.upkeep_at <= now);
        let Some((group, known)) = due.next() else {
            return Ok(());
        };
        let group = *group;
        known.upkeep_at = now.saturating_add(UPKEEP_MS);
        known.stale = true;
        let last = std::mem::take(&mut known.unheard);
        self.groups_db(group, GroupDbOp::Settle { wall }, request)
            .await?;
        let op = GroupDbOp::Prune { last, wall };
        if let GroupDbReply::Unheard = self.groups_db(group, op, request).await?
            && let Some(known) = self.known_group(group)
        {
            known.upkeep_at = now.saturating_add(UNHEARD_MS);
            known.unheard = true;
        }
        Ok(())
    }
}

impl Runtime {
    /// This device's address changed.
    pub(in crate::account::manager) fn network_changed(&mut self) {
        self.dialing.network_changed();
        self.queues.network_changed();
    }
}

/// What `group_test_dials` says at the start.
#[cfg(all(feature = "test-hooks", debug_assertions))]
static DIALS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// Cores that start from now on dial members' devices by themselves, as the app does, or not.
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub fn group_dials_from_start(dials: bool) {
    DIALS.store(dials, std::sync::atomic::Ordering::SeqCst);
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
struct Dials(bool);
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl Default for Dials {
    fn default() -> Self {
        Self(DIALS.load(std::sync::atomic::Ordering::SeqCst))
    }
}

/// What the group work of a core did (`group_test_trace`).
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Clone, Default)]
pub struct GroupTrace {
    /// Every kind 19 request it sent, as the frame's inner body, and to whom.
    pub sent: Vec<(DeviceId, Vec<u8>)>,
    /// Whom it asked whether they know kind 19.
    pub queries: Vec<DeviceId>,
    /// Every entry body that came, by whichever way.
    pub came: Vec<EntryHash>,
    /// Every entry given to the store, in order.
    pub taken: Vec<EntryHash>,
    /// How many entries of pulls each turn took, without the turns that took none.
    pub turns: Vec<usize>,
    /// How often its turn to commit came.
    pub tries: usize,
    /// How many requests it had sent when it decided about pushes, each time.
    pub pushes: Vec<usize>,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum GroupTest {
    /// `group_spread`, also of nothing: reads the group again.
    Spread(GroupId, Vec<EntryHash>),
    Trace,
    M8(bool),
    BusyAfter(usize),
    NeverCommit(bool),
    Endless(bool),
    /// The bytes of a `GroupReply`.
    Plain(Vec<u8>),
    Slow(std::time::Duration),
    /// The bytes of a `StateInfo`.
    Claim(Vec<u8>),
    CommitRemovals(GroupId),
    Dials(bool),
    Linked,
    Keep(Vec<pkarr::SignedPacket>),
    SendAway(DeviceId),
    LookUp(PeerId),
    /// An entry comes by this device's queue, from this device as it says.
    Queued(GroupId, DeviceId, Vec<u8>),
    /// Sends an account envelope of any kind.
    Exchange(DeviceId, Vec<u8>),
    Idle,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum GroupTestReply {
    Done,
    Trace(GroupTrace),
    Answer(Vec<u8>),
    Idle(bool),
    Linked(Vec<DeviceId>),
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl AccountHandle {
    async fn group_test(&self, test: GroupTest) -> Result<GroupTestReply, CoreError> {
        self.send(|reply| Command::Group(test, reply)).await
    }
    /// The store got these new entries of its own from the test: reads the group again and gives
    /// them to the members with a session.
    pub async fn group_test_spread(
        &self,
        group: GroupId,
        hashes: Vec<EntryHash>,
    ) -> Result<(), CoreError> {
        self.group_test(GroupTest::Spread(group, hashes)).await?;
        Ok(())
    }
    pub async fn group_test_trace(&self) -> Result<GroupTrace, CoreError> {
        match self.group_test(GroupTest::Trace).await? {
            GroupTestReply::Trace(trace) => Ok(trace),
            _ => unreachable!(),
        }
    }
    /// From now on this core behaves like a released M8 app: it does not know the question for
    /// groups, and a kind 19 frame ends the session.
    pub async fn group_test_m8_peer(&self, m8: bool) -> Result<(), CoreError> {
        self.group_test(GroupTest::M8(m8)).await.map(|_| ())
    }
    /// Answers `Busy` once, to the request after this many others.
    pub async fn group_test_busy_after(&self, requests: usize) -> Result<(), CoreError> {
        let test = GroupTest::BusyAfter(requests);
        self.group_test(test).await.map(|_| ())
    }
    /// From now on nothing comes of this core's turns to commit, or it does again.
    pub async fn group_test_never_commit(&self, never: bool) -> Result<(), CoreError> {
        let test = GroupTest::NeverCommit(never);
        self.group_test(test).await.map(|_| ())
    }
    /// From now on this core names the first entry of its log again to whoever asks for more, and never
    /// comes to an end.
    pub async fn group_test_endless(&self, endless: bool) -> Result<(), CoreError> {
        let test = GroupTest::Endless(endless);
        self.group_test(test).await.map(|_| ())
    }
    /// From now on this core gives this answer to whoever asks it for a text in plain.
    pub async fn group_test_plain(&self, reply: &GroupReply) -> Result<(), CoreError> {
        let test = GroupTest::Plain(reply.inner().to_vec());
        self.group_test(test).await.map(|_| ())
    }
    /// From now on the answers to this core take this long.
    pub async fn group_test_slow(&self, slow: std::time::Duration) -> Result<(), CoreError> {
        self.group_test(GroupTest::Slow(slow)).await.map(|_| ())
    }
    /// From now on this core says that it is in this state.
    pub async fn group_test_claim(&self, info: Vec<u8>) -> Result<(), CoreError> {
        self.group_test(GroupTest::Claim(info)).await.map(|_| ())
    }
    /// From now on this core dials members' devices by itself, or it does not any more.
    pub async fn group_test_dials(&self, dials: bool) -> Result<(), CoreError> {
        self.group_test(GroupTest::Dials(dials)).await.map(|_| ())
    }
    /// The devices with a session that takes kind 19.
    pub async fn group_test_linked(&self) -> Result<Vec<DeviceId>, CoreError> {
        match self.group_test(GroupTest::Linked).await? {
            GroupTestReply::Linked(devices) => Ok(devices),
            _ => unreachable!(),
        }
    }
    /// What comes before a text is sealed.
    pub async fn group_test_commit_removals(&self, group: GroupId) -> Result<(), CoreError> {
        let test = GroupTest::CommitRemovals(group);
        self.group_test(test).await.map(|_| ())
    }
    /// Keeps these records of other accounts, as if this device had looked them up.
    pub async fn group_test_keep(
        &self,
        records: Vec<pkarr::SignedPacket>,
    ) -> Result<(), CoreError> {
        let test = GroupTest::Keep(records);
        self.group_test(test).await.map(|_| ())
    }
    /// Gives the place of this device to another one.
    pub async fn group_test_send_away(&self, device: DeviceId) -> Result<(), CoreError> {
        let test = GroupTest::SendAway(device);
        self.group_test(test).await.map(|_| ())
    }
    /// Looks an account's record up, as 1:1 does for its own reasons.
    pub async fn group_test_look_up(&self, peer: PeerId) -> Result<(), CoreError> {
        self.group_test(GroupTest::LookUp(peer)).await.map(|_| ())
    }
    /// This core reads an entry from its queue of the group, which `from` put in.
    pub async fn group_test_queued(
        &self,
        group: GroupId,
        from: DeviceId,
        entry: Vec<u8>,
    ) -> Result<(), CoreError> {
        let test = GroupTest::Queued(group, from, entry);
        self.group_test(test).await.map(|_| ())
    }
    /// The answer to any account envelope, as it came.
    pub async fn group_test_exchange(
        &self,
        device: DeviceId,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, CoreError> {
        match self.group_test(GroupTest::Exchange(device, body)).await? {
            GroupTestReply::Answer(body) => Ok(body),
            _ => unreachable!(),
        }
    }
    /// Whether the group work waits for nothing but the clock.
    pub async fn group_test_idle(&self) -> Result<bool, CoreError> {
        match self.group_test(GroupTest::Idle).await? {
            GroupTestReply::Idle(idle) => Ok(idle),
            _ => unreachable!(),
        }
    }
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl Manager {
    pub(super) async fn group_test_op(
        &mut self,
        test: GroupTest,
    ) -> Result<GroupTestReply, CoreError> {
        let request = self.ready()?;
        Ok(match test {
            GroupTest::Spread(group, hashes) => {
                self.group_spread(group, hashes, request).await;
                GroupTestReply::Done
            }
            GroupTest::Trace => GroupTestReply::Trace(self.messages.group.trace.clone()),
            GroupTest::M8(m8) => {
                self.messages.group.m8 = m8;
                GroupTestReply::Done
            }
            GroupTest::BusyAfter(requests) => {
                self.messages.group.busy_after = Some(requests);
                GroupTestReply::Done
            }
            GroupTest::NeverCommit(never) => {
                self.messages.group.never_commit = never;
                GroupTestReply::Done
            }
            GroupTest::Endless(endless) => {
                self.messages.group.endless = endless;
                GroupTestReply::Done
            }
            GroupTest::Plain(reply) => {
                self.messages.group.plain = Some(GroupReply::decode(&reply)?);
                GroupTestReply::Done
            }
            GroupTest::Slow(slow) => {
                self.messages.group.slow = slow;
                GroupTestReply::Done
            }
            GroupTest::Claim(info) => {
                let info = crate::group::card::StateInfo::decode(&info)?;
                self.messages.group.claim = Some(info);
                GroupTestReply::Done
            }
            GroupTest::CommitRemovals(group) => {
                self.group_commit_removals(group, request).await?;
                GroupTestReply::Done
            }
            GroupTest::Dials(dials) => {
                self.messages.group.dials = Dials(dials);
                self.messages.group.dialing.at = 0;
                GroupTestReply::Done
            }
            GroupTest::Linked => {
                GroupTestReply::Linked(self.group_sessions().into_keys().collect())
            }
            GroupTest::Keep(records) => {
                let mut remote = self.local()?.remote.clone();
                for packet in records {
                    let peer = PeerId(packet.public_key().to_bytes());
                    let record = crate::account::publication::SignedRecord::new(packet, peer)?;
                    remote.push(RemoteRecord::kept(peer, record));
                }
                remote.sort_by_key(|record| record.peer);
                self.commit_remote(remote, request).await?;
                GroupTestReply::Done
            }
            GroupTest::SendAway(device) => {
                self.send_away(device);
                GroupTestReply::Done
            }
            GroupTest::LookUp(peer) => {
                self.start_lookup(peer, request);
                GroupTestReply::Done
            }
            GroupTest::Queued(group, from, entry) => {
                assert!(self.group_from_queue(group, from, entry, request).await);
                GroupTestReply::Done
            }
            GroupTest::Exchange(device, body) => {
                let session = self.group_session(device);
                let session = session.ok_or_else(|| unavailable(ErrorCode::PeerNotConnected))?;
                let reply = sync::exchange_raw(&session, &body)
                    .await
                    .map_err(unavailable)?;
                GroupTestReply::Answer(reply)
            }
            GroupTest::Idle => GroupTestReply::Idle(self.group_idle()),
        })
    }
    pub(super) fn is_m8_peer(&self) -> bool {
        self.messages.group.m8
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::InstallationId;
    use crate::group::choose::Tip;

    const MINE: CommitHash = CommitHash([1; 32]);
    const OTHER: CommitHash = CommitHash([2; 32]);

    fn device(n: u8) -> DeviceId {
        DeviceId {
            peer: PeerId([n; 32]),
            installation: InstallationId([n; 32]),
        }
    }

    /// What a device said once does not count for ever: it may stay silent about what changed.
    /// Of device 1 in a group with device 2.
    pub(super) fn member_status() -> GroupStatus {
        GroupStatus {
            tip: Tip {
                commits: vec![(1, MINE)],
                leaves: vec![device(1), device(2)],
            },
            leaves: Vec::new(),
            roster: Roster::default(),
            joins: BTreeMap::new(),
            phase: GroupPhase::Member,
            state: true,
            lost: true,
            missed: 0,
            untold: false,
            waiting: Default::default(),
            back_at_ms: None,
            unproven: false,
            keys_at_ms: 0,
            waits: 0,
            facts: [0; 32],
            named: None,
            seen: Vec::new(),
            records: Vec::new(),
            revokes: Vec::new(),
        }
    }

    #[test]
    fn only_a_member_on_another_branch_is_the_winner() {
        let status = member_status();
        let winner_here = |from: DeviceId, tip: CommitHash, ahead: bool| {
            let mut known = Known::new(crate::message::ConversationId([3; 32]), &status, device(1));
            known.stands.entry(from).or_default().tip = Some(tip);
            let _ = known.took_all(from, ahead, 0);
            known.winner_here()
        };
        assert!(winner_here(device(2), OTHER, true));
        // It did not win, this device has its Commits by now, or it is not in the group any more.
        assert!(!winner_here(device(2), OTHER, false));
        assert!(!winner_here(device(2), MINE, true));
        assert!(!winner_here(device(4), OTHER, true));
    }

    #[test]
    fn a_whole_queue_says_nothing_on_a_branch_that_lost() {
        for lost in [true, false] {
            let status = GroupStatus {
                lost,
                ..member_status()
            };
            let mut known = Known::new(crate::message::ConversationId([3; 32]), &status, device(1));
            (known.queue_read, known.queue_whole) = (true, Some((0, 0)));
            assert_eq!(known.has_met_others(), !lost);
        }
    }

    /// What others took before that is final now, or has to be sealed again. Only the store knows.
    #[test]
    fn a_group_is_read_again_once_this_device_is_where_the_others_are() {
        let status = GroupStatus {
            lost: false,
            ..member_status()
        };
        let group = crate::message::ConversationId([3; 32]);
        let mut known = Known::new(group, &status, device(1));
        let mut reads = |step: &dyn Fn(&mut Known)| {
            known.stale = false;
            step(&mut known);
            known.stale
        };
        let gives = |known: &mut Known, from| {
            let _ = known.took_all(device(from), false, 7);
        };
        // It is in no group with this one.
        assert!(!reads(&|known| gives(known, 4)));
        assert!(reads(&|known| gives(known, 2)));
        assert!(!reads(&|known| gives(known, 2)));
        assert!(!reads(&|known| known.queue_ended(Some((0, 0)))));
        // The session ended, and the queue was started again.
        let alone = |known: &mut Known| {
            known.stands.clear();
            known.queue_read = false;
        };
        assert!(!reads(&alone));
        assert!(!reads(&|known| known.queue_ended(None)));
        assert!(reads(&|known| known.queue_ended(Some((0, 0)))));
        assert!(!reads(&|known| gives(known, 2)));
    }

    #[test]
    fn a_member_that_gives_everything_makes_the_queue_whole_once_it_is_read() {
        let mut status = member_status();
        let own = DeviceId {
            installation: InstallationId([9; 32]),
            ..device(1)
        };
        status.tip.leaves.push(own);
        let met = |from, ahead, read: Option<bool>| {
            let mut known = Known::new(crate::message::ConversationId([3; 32]), &status, device(1));
            known.queue_read = read.is_some();
            known.queue_whole = (read == Some(true)).then_some((0, 0));
            let reads = known.took_all(from, ahead, 7);
            // The same session says it once.
            assert!(!known.took_all(from, ahead, 7));
            (known.queue_met, reads)
        };
        assert_eq!(met(device(2), false, Some(false)), (Some(7), true));
        // Nothing has to be read, or that is still to come.
        assert_eq!(met(device(2), false, Some(true)), (Some(7), false));
        assert_eq!(met(device(2), false, None), (Some(7), false));
        // It has what this device cannot take, or it is not in the group.
        assert_eq!(met(device(2), true, Some(false)), (None, false));
        assert_eq!(met(device(4), false, Some(false)), (None, false));
        // It is an own one.
        assert_eq!(met(own, false, Some(false)), (None, false));
    }
}

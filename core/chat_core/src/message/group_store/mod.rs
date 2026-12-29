//! The group tables of a group conversation. One entry is one transaction: the group's state, its
//! messages and its roster change together or not at all.
//!
//! `entries` takes entries, `serve` gives them to others, `states` follows the group's MLS states.
//! `missed` keeps track of the texts that went by while this device was out of the group's branch.
//! `invite` has the invites and answers, which go from person to person, and `join` brings this
//! device into a group and `leave` out of it. `texts` has what the people write and have read, `queue`
//! what goes into other devices' queues, `push` what goes to their phones.
//! The rules they apply are in `crate::group`.
pub(crate) mod entries;
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) mod fixture;
mod held;
pub(super) mod invite;
pub(crate) mod join;
mod leave;
mod missed;
pub(crate) mod offer;
pub(crate) mod push;
pub(crate) mod queue;
pub(super) mod serve;
mod states;
pub(crate) mod texts;
pub(super) mod view;

use super::mls_store::{Fault, finish};
use super::store::{Identity, MessageDbReply, bump, integer, sql_error};
use super::types::{ConversationId, GroupPhase, MessageId, MessageKey, MessageView};
use crate::account::storage::schema::LocalAccount;
use crate::account::{PeerId, RevokeIntent, SignedRecord};
use crate::group::card::StateInfo;
use crate::group::change::Fact;
use crate::group::choose::Tip;
use crate::group::mls::Leaf;
use crate::group::roster::{ChangeSet, Roster};
use crate::group::service::{GroupView, InviteCard};
use crate::group::wire::{Entry, MyGroup, OpenInvite};
use crate::group::{ChangeId, CommitHash, DeviceId, EntryHash, GroupId};
use crate::mailbox::wire::PlainRecord;
use crate::mls::MlsProvider;
use crate::{CoreError, ErrorCode};
use join::Times;
pub(crate) use missed::Carried;
use offer::Offered;
use openmls_traits::OpenMlsProvider as _;
use push::Pushed;
pub(crate) use push::Unpushed;
use queue::{NotTaken, OwnQueue, Reach, ToQueue};
use rusqlite::{Connection, OptionalExtension, Params, Transaction, params};
pub use states::Judged;
use std::collections::{BTreeMap, BTreeSet};
use texts::{Due, Waiting};

type R<T> = Result<T, CoreError>;

/// The detail of the error for a group that this device does not have.
pub(crate) const NOT_FOUND: &str = "group_not_found";

/// Whether this device is where the others are (`Known::met`), so that they can open what it seals.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Met {
    Yes,
    /// It hears from none of them where they are.
    Unknown,
    /// One of them is where this device has not been, or has yet to say where it is, or this device is on a
    /// branch that lost.
    Behind,
}
pub(crate) enum GroupDbOp {
    /// Founds a group and invites these contacts. It has no id yet, so the operation's is zero.
    Create {
        title: String,
        name: String,
        invite: Vec<PeerId>,
        wall: u64,
    },
    Invite {
        peers: Vec<PeerId>,
        wall: u64,
    },
    /// This and the next two are of an invite's message, so the operation's id is that of its
    /// conversation.
    Card {
        key: MessageKey,
        wall: u64,
    },
    Accept {
        key: MessageKey,
        name: String,
        at: Times,
        reach: Reach,
    },
    Decline {
        key: MessageKey,
        wall: u64,
    },
    View {
        wall: u64,
    },
    /// This person goes. `linked`: a member's device is there that hears of it at once.
    Leave {
        linked: bool,
        wall: u64,
    },
    Remove {
        peer: PeerId,
        wall: u64,
    },
    Rename {
        title: String,
        wall: u64,
    },
    /// The groups of this person, for the person's other devices. The operation's id is zero.
    Mine {
        wall: u64,
    },
    /// One of the groups that another device of this account named.
    Learn {
        mine: MyGroup,
        at: Times,
        reach: Reach,
    },
    /// The open invites for another device of this account, without those it was `told` of. The
    /// operation's id is zero, as is that of the next one.
    Offers {
        told: BTreeSet<ChangeId>,
        wall: u64,
    },
    /// An open invite that another device of this account has.
    TakeOffer {
        offer: Box<OpenInvite>,
        wall: u64,
    },
    /// Account records of members that count for more and name other devices, and what this
    /// person's own devices revoked.
    Records {
        records: Vec<SignedRecord>,
        revokes: Vec<RevokeIntent>,
        wall: u64,
    },
    /// Asks for a leaf again: this device has no state, or has lost to a branch it cannot go to.
    /// `linked`: a member's device is there that gave everything it has, and this one is still out.
    AskIn {
        linked: bool,
        at: Times,
        reach: Reach,
    },
    /// What this device says about its state to one that cannot follow it there.
    Info {
        to: DeviceId,
    },
    /// What `from` said about its own. This device has everything it gives. `now` is the scheduler's.
    Judge {
        from: DeviceId,
        info: Box<StateInfo>,
        now: u64,
    },
    /// Takes one entry. `seq` is its place in the giver's log, and the cursor for the giver moves
    /// in the same transaction. A change this device made itself comes `from` this device.
    Take {
        from: DeviceId,
        seq: Option<u64>,
        entry: Vec<u8>,
        wall: u64,
    },
    /// Takes one that came by this device's queue. `from` is who put it in, as it says. If that device may
    /// not give it as far as this one knows, it waits.
    TakeQueued {
        from: DeviceId,
        entry: Vec<u8>,
        wall: u64,
    },
    /// Which of those that wait can be taken now.
    Held,
    /// Looks at the waiting entries again: at the start, and when what they wait for may be here.
    Settle {
        wall: u64,
    },
    /// Makes one Commit.
    Commit {
        why: CommitWhy,
        /// See `grant`.
        winner_here: bool,
        wall: u64,
    },
    /// Writes a text of this device. It waits to be sealed. `now` is the scheduler's.
    Write {
        id: MessageId,
        body: String,
        now: u64,
        wall: u64,
    },
    /// `push`: this device pushes its texts. `met`: see `Known::has_met_others`.
    Seal {
        due: Due,
        push: bool,
        met: bool,
        now: u64,
        wall: u64,
    },
    /// The first entry after one place in the log and up to another that this device cannot open, or
    /// `any` of them, whose text `from` is to be asked for.
    Unopened {
        from: DeviceId,
        after: u64,
        to: u64,
        any: bool,
    },
    /// The person has seen everything up to here on this device.
    Read {
        lamport: u64,
    },
    /// Another device has these entries.
    Handed {
        hashes: Vec<EntryHash>,
        by: DeviceId,
        met: Met,
    },
    /// A device gave everything it has.
    GaveAll,
    Status,
    Facts {
        to: DeviceId,
        skip: u32,
        /// Also what the Commits since this one name.
        epoch: u64,
    },
    Heads {
        to: DeviceId,
        after: u64,
    },
    Bodies {
        to: DeviceId,
        hashes: Vec<EntryHash>,
    },
    /// `from`, which gave this device everything it may give and has its changes, says that it is out.
    SaidOut {
        from: DeviceId,
        wall: u64,
    },
    /// `last`: this device already looked a while ago whether it has waited for long enough to be out
    /// (`UNHEARD_MS`).
    Prune {
        last: bool,
        wall: u64,
    },
    /// The groups this device is in or comes into. Of all groups, so the operation's id is zero.
    List {
        wall: u64,
    },
    /// How far this device has taken `from`'s log.
    Cursor {
        from: DeviceId,
    },
    /// This device has a session with these.
    Saw {
        devices: Vec<DeviceId>,
        wall: u64,
    },
    /// The home relay that a device names on its card, in any group. The operation's id is zero.
    Relay {
        of: DeviceId,
    },
    /// Which of these are not here. The cursor for `from` moves up to the first of them.
    Missing {
        from: DeviceId,
        heads: Vec<(Option<u64>, EntryHash)>,
    },
    /// `by` asked for what comes after this place in this device's log, so it has what is before.
    Fetched {
        by: DeviceId,
        after: u64,
        met: Met,
    },
    /// Which of these each of the devices may have.
    Shown {
        hashes: Vec<EntryHash>,
        to: Vec<DeviceId>,
    },
    /// The first text after this place in the log that this device missed.
    Missed {
        after: u64,
    },
    /// The text that an entry carries, if `to` may have it from this device.
    Plain {
        to: DeviceId,
        hash: EntryHash,
    },
    /// What `from` gave as the text of an entry that this device cannot open, or `None` if it says that
    /// there is none.
    TakePlain {
        from: DeviceId,
        hash: EntryHash,
        record: Option<Box<PlainRecord>>,
        wall: u64,
    },
    /// Texts are missing since this device came back, or none are any more: keeps the scheduler's time
    /// of that, or forgets it.
    WaitForMissed {
        now: u64,
    },
    /// Gives up this device's queue if somebody knows it who is out, and makes a new card if the last one
    /// does not say any more how to reach it. `read`: this device has read that queue. `now` is the
    /// scheduler's.
    OwnCard {
        reach: Reach,
        read: bool,
        now: u64,
        wall: u64,
    },
    /// Decides about this device's texts that devices do not have. Those that are `coming` to them over
    /// sessions wait.
    Push {
        coming: Unpushed,
        wall: u64,
    },
    /// The proxy does not take these handles any more.
    PushGone {
        handles: Vec<Vec<u8>>,
    },
    /// Takes a ciphertext that came by push, as it came.
    TakePushed {
        ciphertext: Vec<u8>,
        wall: u64,
    },
    /// What goes into queues now. The devices that are `near` have a session. `now` is the scheduler's,
    /// and `first` says that this is the first look since the app started.
    ToQueue {
        near: Vec<DeviceId>,
        server: String,
        now: u64,
        first: bool,
    },
    /// What the queue server said to that, by the rows that the items stood for. `back`: the bytes that
    /// it did not keep.
    Queued {
        taken: Vec<u64>,
        not: Vec<(u64, NotTaken)>,
        back: u64,
        met: Met,
        now: u64,
    },
    /// Nobody has the missed texts, so a line says that they are missing.
    TellMissed {
        wall: u64,
    },
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    Test(fixture::GroupTestOp),
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitWhy {
    /// There is work.
    Work,
    /// A text is about to be sealed, and nobody who has to go may read it. This does not wait until
    /// others have this device's last Commit.
    Removals,
    /// This device's leaf keys are old, also when there is no work.
    Keys,
}
impl GroupDbOp {
    pub(crate) fn writes(&self) -> bool {
        match self {
            Self::Status | Self::Facts { .. } | Self::Heads { .. } | Self::Bodies { .. } => false,
            Self::List { .. } | Self::Cursor { .. } | Self::Shown { .. } | Self::Info { .. } => false,
            Self::Card { .. } | Self::View { .. } | Self::Mine { .. } | Self::Relay { .. } => false,
            Self::Missed { .. } | Self::Plain { .. } | Self::Held | Self::Offers { .. } => false,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            Self::Test(_) => false,
            _ => true,
        }
    }
}

pub(crate) enum GroupDbReply {
    Created {
        group: GroupId,
        /// The conversations that the invites went into.
        invites: Vec<ConversationId>,
    },
    Invited(Vec<ConversationId>),
    Card(InviteCard),
    Accepted {
        group: GroupId,
        news: News,
    },
    View(Box<GroupView>),
    Mine(Vec<MyGroup>),
    Offers(Vec<OpenInvite>),
    Offered(Offered),
    /// After `Learn`, `Records` and `AskIn`, and what this person changed.
    Mended(News),
    /// `handle`: this device needs a push handle for the group.
    OwnCard {
        news: News,
        queue: OwnQueue,
        handle: bool,
    },
    /// After `AskIn`: it is too early, and then (scheduler time) it is not.
    Later(u64),
    /// After `AskIn`: nobody let this person in, and no answer counts any more. After `Prune`: this
    /// device has waited for long enough to be out. After `SaidOut`: it is out. The conversations whose
    /// cards show that now.
    Stopped(Vec<ConversationId>),
    /// After `Prune`: this device has waited for long enough to be out, and this was not the `last`
    /// look.
    Unheard,
    /// `Take`, `TakeQueued` and `Settle`.
    Taken(Taken),
    Held(Vec<(DeviceId, Vec<u8>)>),
    /// `None`: there is no work, or this device may not do it now.
    Committed(Option<MadeCommit>),
    Written(MessageView),
    /// `None`: nothing is due, or this device cannot seal. `more`: another text waits.
    Sealed {
        entry: Option<EntryHash>,
        more: bool,
    },
    /// After `Seal`: the state still has a leaf that has to go.
    Busy,
    /// The notification that `Read` changed.
    Read(Vec<crate::event::NotifyItem>),
    /// The pushes, and what still waits for a session's answer.
    Push(Vec<super::push_store::PushBatch>, Unpushed),
    /// After `TakePushed`. `None`: it does not open, and nothing of it was kept.
    Pushed(Option<Box<Pushed>>),
    ToQueue(ToQueue),
    /// The texts that went from queued to sent, also after `Fetched` and `Queued`.
    Handed(Vec<MessageKey>),
    Status(Box<GroupStatus>),
    Facts {
        hashes: Vec<EntryHash>,
        more: bool,
    },
    Heads {
        heads: Vec<(u64, EntryHash)>,
        next: u64,
        more: bool,
    },
    Bodies(Vec<Vec<u8>>),
    /// The second ones are over, and the person's other devices are told so.
    /// Then what `push::leftover` says of all groups.
    Groups(Vec<GroupId>, Vec<GroupId>, Unpushed),
    Cursor(u64),
    Relay(Option<String>),
    Missing(Vec<EntryHash>),
    /// For each device in the order asked.
    Shown(Vec<Vec<EntryHash>>),
    /// `None`: this device has no state, or the other one is no member's.
    Info(Option<Box<StateInfo>>),
    Judged(Judged),
    /// Its place in the log.
    Missed(Option<(u64, EntryHash)>),
    Plain(Carried),
    Done,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    Test(fixture::GroupTestReply),
}

impl GroupDbReply {
    /// The conversations that changed besides the operation's own.
    pub(crate) fn others(&self) -> Vec<ConversationId> {
        match self {
            Self::Created { group, invites } => [&[*group], &invites[..]].concat(),
            Self::Invited(invites) => invites.clone(),
            Self::Accepted { group, news } => [&[*group], &news.cards[..]].concat(),
            Self::Mended(news) => news.cards.clone(),
            Self::Stopped(invites) => invites.clone(),
            Self::Offered(Offered::Stored(conversation)) => vec![*conversation],
            Self::Taken(taken) => taken.cards.clone(),
            Self::Pushed(Some(pushed)) => pushed.taken.cards.clone(),
            _ => Vec::new(),
        }
    }
}

/// What came of an operation on this device's side.
#[derive(Default)]
pub(crate) struct News {
    /// What the group's other devices do not have yet.
    pub entries: Vec<EntryHash>,
    /// The conversations with an invite whose card shows something else now.
    pub cards: Vec<ConversationId>,
}

/// What one entry changed. `Settle` answers with it too, for all waiting entries together.
#[derive(Default)]
pub struct Taken {
    /// This device did not have the entry. Never after a `Settle`.
    pub fresh: bool,
    /// The entry waits for this Commit, or for what belongs to it.
    pub parent: Option<CommitHash>,
    /// The entry waits for these changes.
    pub changes: Vec<ChangeId>,
    /// A text waits for the state it was sealed in, or this person read texts that are not here.
    pub ahead: bool,
    pub moved: bool,
    /// Own texts that only a branch this device left has. They wait to be sealed again.
    pub reseal: Vec<MessageId>,
    pub stored: Vec<MessageKey>,
    /// Another device of this account read something here.
    pub read: bool,
    /// There is a branch that this device cannot enter by itself. Its `StateInfo` tells whether it
    /// wins; a branch that took this device's leaf out and waits for its Welcome does.
    pub cannot_follow: bool,
    pub removed_me: bool,
    /// After a move to another branch: the requests that no Commit of it granted. Perhaps nobody
    /// else in it has them.
    pub asking: Vec<EntryHash>,
    /// The conversations with an invite whose card shows something else now.
    pub cards: Vec<ConversationId>,
    /// What this device made because of the entry, and what counts now that it is here and did not before.
    pub made: Vec<EntryHash>,
}

pub struct MadeCommit {
    pub commit: CommitHash,
    pub epoch: u64,
    /// The Commit, then its Welcome and `Reflected` when it adds a device.
    pub entries: Vec<EntryHash>,
}

pub struct GroupStatus {
    /// Of the current state. Without one, no Commits and no leaves.
    pub tip: Tip,
    pub leaves: Vec<Leaf>,
    pub roster: Roster,
    /// The `join_at` of each device whose request a Commit can grant.
    pub joins: BTreeMap<DeviceId, u64>,
    pub phase: GroupPhase,
    pub state: bool,
    pub waiting: Waiting,
    /// Another branch wins, and this device cannot go there by itself.
    pub lost: bool,
    /// The place in the log of the newest text that this device missed, 0 if there is none.
    pub missed: u64,
    /// Texts are missing since this device came back, and no line in the conversation says so.
    pub untold: bool,
    /// Since when (scheduler time), as far as `WaitForMissed` kept it.
    pub back_at_ms: Option<u64>,
    /// Another member could have this device's last Commit, and none is known to.
    pub unproven: bool,
    /// Since when this device's leaf in this state has its keys.
    pub keys_at_ms: u64,
    /// The place in the log of the newest Commit or Welcome that waits for something, 0 if none does.
    pub waits: u64,
    /// What `GroupHello.facts` carries.
    pub facts: [u8; 32],
    /// Stands for what the person's other devices are told of the group. `None` if that is nothing.
    pub named: Option<[u8; 32]>,
    /// When this device had a session with another one last, as far as `Saw` kept it.
    pub seen: Vec<(DeviceId, u64)>,
    /// The account record of each member that counts, and the members' revokes that do.
    pub(crate) records: Vec<SignedRecord>,
    pub(crate) revokes: Vec<RevokeIntent>,
}

/// One group in one transaction.
pub(super) struct Group<'a> {
    tx: &'a Transaction<'a>,
    id: GroupId,
    local: &'a LocalAccount,
    pub(super) me: DeviceId,
    phase: GroupPhase,
    /// The newest `join_at` this device asked with.
    join_at: u64,
    /// The facts that count, and those that this person's devices keep (`ChangeSet::kept_by`).
    pub(super) facts: ChangeSet,
    pub(super) now: Roster,
}
impl<'a> Group<'a> {
    pub(super) fn load(
        tx: &'a Transaction<'a>,
        id: GroupId,
        local: &'a LocalAccount,
        me: DeviceId,
    ) -> R<Self> {
        let phase = view::phase(tx, id)?
            .ok_or_else(|| CoreError::new(ErrorCode::NotAvailable, NOT_FOUND))?;
        let join_at = tx
            .query_row(
                "SELECT join_at FROM group_chat WHERE conversation=?1",
                params![id.0.as_slice()],
                |r| super::store::uint(r, 0),
            )
            .map_err(sql_error)?;
        let facts = facts(tx, id)?;
        let now = facts.roster();
        Ok(Self {
            tx,
            id,
            local,
            me,
            phase,
            join_at,
            facts,
            now,
        })
    }

    fn has(&self, id: ChangeId) -> R<bool> {
        Ok(self.facts.contains(id) || self.body(id)?.is_some())
    }
    fn body(&self, id: ChangeId) -> R<Option<Vec<u8>>> {
        one(
            self.tx,
            "SELECT body FROM group_change WHERE conversation=?1 AND id=?2",
            params![self.id.0.as_slice(), id.0.as_slice()],
            |r| r.get(0),
        )
    }
    /// `facts` and also those of `ids` that do not count, which changes nothing of what the set says.
    /// `None` if one of them is not here.
    fn with(&self, ids: &[ChangeId]) -> R<Option<ChangeSet>> {
        let mut all = self.facts.clone();
        for id in ids.iter().filter(|id| !self.facts.contains(**id)) {
            let Some(body) = self.body(*id)? else {
                return Ok(None);
            };
            all.insert(Entry::stored_fact(&body)?)?;
        }
        Ok(Some(all))
    }
    /// Every fact that is here.
    fn everything(&self) -> R<ChangeSet> {
        let mut all = self.facts.clone();
        add_facts(self.tx, &mut all, self.id, false)?;
        Ok(all)
    }

    /// Writes the state that `provider` holds into the group's scope.
    fn flush(&self, provider: &MlsProvider) -> R<()> {
        count_write()?;
        provider.storage().flush(self.tx, self.id.0)?;
        Ok(())
    }

    /// The conversation list shows the group as it is now.
    fn shown(&self) -> R<()> {
        write(
            self.tx,
            "UPDATE group_chat SET title=?2,members=?3 WHERE conversation=?1",
            params![
                self.id.0.as_slice(),
                self.now.title,
                self.now.people.len() as i64
            ],
        )?;
        // The names in the extension's file may be other ones.
        crate::push::ios_state::changed(self.id.0);
        self.changed()
    }
    fn changed(&self) -> R<()> {
        let revision = integer(bump(self.tx)?)?;
        write(
            self.tx,
            "UPDATE conversation SET change_revision=?2 WHERE id=?1",
            params![self.id.0.as_slice(), revision],
        )?;
        Ok(())
    }
}

fn facts(c: &Connection, group: GroupId) -> R<ChangeSet> {
    let mut facts = ChangeSet::new(group);
    add_facts(c, &mut facts, group, true)?;
    Ok(facts)
}
fn add_facts(c: &Connection, to: &mut ChangeSet, group: GroupId, counts: bool) -> R<()> {
    for body in rows(
        c,
        "SELECT body FROM group_change WHERE conversation=?1 AND counts=?2",
        params![group.0.as_slice(), counts],
        |r| r.get::<_, Vec<u8>>(0),
    )? {
        to.insert(Entry::stored_fact(&body)?)?;
    }
    Ok(())
}

impl From<Identity> for DeviceId {
    fn from(identity: Identity) -> Self {
        Self {
            installation: identity.installation,
            peer: identity.peer,
        }
    }
}

fn corrupt() -> CoreError {
    CoreError::new(ErrorCode::StorageCorrupt, "group_storage_invalid")
}

/// Lets a test make any one write of a transaction fail.
fn count_write() -> R<()> {
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    fixture::count_write()?;
    Ok(())
}
pub(super) fn write(tx: &Transaction<'_>, sql: &str, values: impl Params) -> R<usize> {
    count_write()?;
    tx.prepare_cached(sql)
        .and_then(|mut statement| statement.execute(values))
        .map_err(sql_error)
}
pub(super) fn rows<T>(
    c: &Connection,
    sql: &str,
    values: impl Params,
    row: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> R<Vec<T>> {
    let mut statement = c.prepare_cached(sql).map_err(sql_error)?;
    let rows = statement.query_map(values, row).map_err(sql_error)?;
    rows.collect::<rusqlite::Result<_>>().map_err(sql_error)
}
pub(super) fn one<T>(
    c: &Connection,
    sql: &str,
    values: impl Params,
    row: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> R<Option<T>> {
    c.prepare_cached(sql)
        .and_then(|mut statement| statement.query_row(values, row).optional())
        .map_err(sql_error)
}

pub(super) fn group_op(
    c: &mut Connection,
    identity: Identity,
    local: &LocalAccount,
    group: GroupId,
    op: GroupDbOp,
    fault: Fault,
) -> R<MessageDbReply> {
    let me = DeviceId::from(identity);
    let tx = c.transaction().map_err(sql_error)?;
    let load = || Group::load(&tx, group, local, me);
    let reply = match op {
        GroupDbOp::Create {
            title,
            name,
            invite,
            wall,
        } => {
            let group = states::create(&tx, local, me, title, name, wall)?;
            let invites = invite::send(&Group::load(&tx, group, local, me)?, &invite, wall)?;
            GroupDbReply::Created { group, invites }
        }
        GroupDbOp::Invite { peers, wall } => {
            GroupDbReply::Invited(invite::send(&load()?, &peers, wall)?)
        }
        GroupDbOp::Card { key, wall } => GroupDbReply::Card(invite::card(&tx, key, wall)?),
        GroupDbOp::Accept {
            key,
            name,
            at,
            reach,
        } => {
            let (group, news) = join::accept(&tx, local, me, key, name, at, &reach)?;
            GroupDbReply::Accepted { group, news }
        }
        GroupDbOp::Decline { key, wall } => {
            invite::decline(&tx, me.peer, key, wall)?;
            GroupDbReply::Done
        }
        GroupDbOp::View { wall } => GroupDbReply::View(Box::new(view::view(&load()?, wall)?)),
        GroupDbOp::Leave { linked, wall } => {
            GroupDbReply::Mended(leave::leave(&mut load()?, linked, wall)?)
        }
        GroupDbOp::Remove { peer, wall } => {
            GroupDbReply::Mended(leave::remove(&mut load()?, peer, wall)?)
        }
        GroupDbOp::Rename { title, wall } => {
            GroupDbReply::Mended(leave::rename(&mut load()?, title, wall)?)
        }
        GroupDbOp::Mine { wall } => GroupDbReply::Mine(join::mine(&tx, local, me, wall)?),
        GroupDbOp::Offers { told, wall } => GroupDbReply::Offers(offer::open(&tx, &told, wall)?),
        GroupDbOp::TakeOffer { offer, wall } => {
            GroupDbReply::Offered(offer::take(&tx, local, identity, *offer, wall)?)
        }
        GroupDbOp::Learn { mine, at, reach } => {
            GroupDbReply::Mended(join::learn(&tx, local, me, mine, at, &reach)?)
        }
        GroupDbOp::Records {
            records,
            revokes,
            wall,
        } => {
            let (mut g, mut news) = (load()?, News::default());
            let revokes = revokes.into_iter().map(Fact::Revoke);
            for fact in records.into_iter().map(Fact::Record).chain(revokes) {
                // What a person's devices are is for that person's devices to say.
                let own = entries::person(&fact) == me.peer;
                let entry = Entry::Fact(fact);
                if own {
                    entries::make(&mut g, &entry, wall, &mut news)?;
                } else {
                    entries::take_own(&mut g, &entry, wall, &mut news)?;
                }
            }
            GroupDbReply::Mended(news)
        }
        GroupDbOp::AskIn { linked, at, reach } => join::ask_in(&mut load()?, linked, at, &reach)?,
        GroupDbOp::Info { to } => GroupDbReply::Info(states::info(&load()?, to)?.map(Box::new)),
        GroupDbOp::Judge { from, info, now } => {
            GroupDbReply::Judged(states::judge(&load()?, from, &info, now)?)
        }
        GroupDbOp::Take {
            from,
            seq,
            entry,
            wall,
        } => GroupDbReply::Taken(entries::take(&mut load()?, from, seq, &entry, wall)?),
        GroupDbOp::TakeQueued { from, entry, wall } => {
            GroupDbReply::Taken(held::take(&mut load()?, from, &entry, wall)?)
        }
        GroupDbOp::Held => GroupDbReply::Held(held::ready(&load()?)?),
        GroupDbOp::Settle { wall } => {
            GroupDbReply::Taken(entries::settle(&mut load()?, None, wall)?)
        }
        GroupDbOp::Commit {
            why,
            winner_here,
            wall,
        } => GroupDbReply::Committed(states::commit(&load()?, why, winner_here, wall)?),
        GroupDbOp::Write {
            id,
            body,
            now,
            wall,
        } => GroupDbReply::Written(texts::write_text(&load()?, id, body, now, wall)?),
        GroupDbOp::Seal {
            due,
            push,
            met,
            now,
            wall,
        } => texts::seal(&load()?, due, (push, met), (now, wall))?,
        GroupDbOp::Unopened {
            from,
            after,
            to,
            any,
        } => GroupDbReply::Missed(texts::next_unopened(&load()?, from, after, to, any)?),
        GroupDbOp::Read { lamport } => GroupDbReply::Read(texts::read(&load()?, lamport)?),
        GroupDbOp::Handed { hashes, by, met } => {
            GroupDbReply::Handed(entries::handed(&load()?, &hashes, by, met)?)
        }
        GroupDbOp::GaveAll => {
            texts::end_read_ahead(&tx, group)?;
            GroupDbReply::Done
        }
        GroupDbOp::Status => GroupDbReply::Status(Box::new(serve::status(&load()?)?)),
        GroupDbOp::Facts { to, skip, epoch } => serve::facts(&load()?, to, skip, epoch)?,
        GroupDbOp::Heads { to, after } => serve::heads(&load()?, to, after)?,
        GroupDbOp::Bodies { to, hashes } => {
            GroupDbReply::Bodies(serve::bodies(&load()?, to, &hashes)?)
        }
        GroupDbOp::SaidOut { from, wall } => leave::said_out(&mut load()?, from, wall)?,
        GroupDbOp::Prune { last, wall } => entries::prune(&mut load()?, last, wall)?,
        GroupDbOp::List { wall } => {
            let (open, over) = serve::list(&tx)?;
            GroupDbReply::Groups(open, over, push::leftover(&tx, wall)?)
        }
        GroupDbOp::Cursor { from } => GroupDbReply::Cursor(entries::cursor(&tx, group, from)?),
        GroupDbOp::Saw { devices, wall } => {
            entries::saw(&tx, group, &devices, wall)?;
            GroupDbReply::Done
        }
        GroupDbOp::Relay { of } => GroupDbReply::Relay(entries::relay(&tx, of)?),
        GroupDbOp::Missing { from, heads } => {
            GroupDbReply::Missing(entries::not_here(&load()?, from, &heads)?)
        }
        GroupDbOp::Fetched { by, after, met } => {
            GroupDbReply::Handed(serve::fetched(&load()?, by, after, met)?)
        }
        GroupDbOp::Shown { hashes, to } => {
            GroupDbReply::Shown(serve::shown(&load()?, &hashes, &to)?)
        }
        GroupDbOp::Missed { after } => GroupDbReply::Missed(missed::next(&load()?, after)?),
        GroupDbOp::Plain { to, hash } => GroupDbReply::Plain(missed::plain(&load()?, to, hash)?),
        GroupDbOp::TakePlain {
            from,
            hash,
            record,
            wall,
        } => {
            let stored = missed::take(&load()?, from, hash, record.map(|record| *record), wall)?;
            GroupDbReply::Taken(Taken {
                stored: Vec::from_iter(stored),
                ..Taken::default()
            })
        }
        GroupDbOp::WaitForMissed { now } => {
            missed::wait(&load()?, now)?;
            GroupDbReply::Done
        }
        GroupDbOp::OwnCard {
            reach,
            read,
            now,
            wall,
        } => {
            let mut g = load()?;
            let queue = queue::leave_known(&g, read, (now, wall))?;
            let (news, handle) = queue::renew_card(&mut g, reach, wall)?;
            GroupDbReply::OwnCard {
                news,
                queue,
                handle,
            }
        }
        GroupDbOp::Push { coming, wall } => {
            let (batches, left) = push::decide(&load()?, &coming, wall)?;
            GroupDbReply::Push(batches, left)
        }
        GroupDbOp::PushGone { handles } => {
            push::gone(&load()?, &handles)?;
            GroupDbReply::Done
        }
        GroupDbOp::TakePushed { ciphertext, wall } => {
            match push::take(&mut load()?, &ciphertext, wall)? {
                // The transaction ends here, and with it what the entry changed.
                None => return Ok(MessageDbReply::GroupDb(GroupDbReply::Pushed(None))),
                pushed => GroupDbReply::Pushed(pushed.map(Box::new)),
            }
        }
        GroupDbOp::ToQueue {
            near,
            server,
            now,
            first,
        } => GroupDbReply::ToQueue(queue::to_queue(&load()?, &near, &server, (now, first))?),
        GroupDbOp::Queued {
            taken,
            not,
            back,
            met,
            now,
        } => GroupDbReply::Handed(queue::queued(&load()?, (&taken, met), &not, back, now)?),
        GroupDbOp::TellMissed { wall } => {
            missed::tell(&load()?, wall)?;
            GroupDbReply::Done
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        GroupDbOp::Test(op) => fixture::test_op(&tx, group, local, me, op)?,
    };
    finish(tx, fault)?;
    Ok(MessageDbReply::GroupDb(reply))
}

//! How two member devices bring each other up to date (M9 design 9.1).
//!
//! Both say `Hello` when their session is up. Each then pulls from the other: first the changes, if
//! they differ, then the log after its cursor, first the hashes and then the bodies it lacks. A new
//! entry goes the other way: its maker sends the body (`Put`) to everyone it has a session with,
//! and who gets it names it to the others (`News`).
//!
//! The cursor passes only what is here. An entry that is refused ends the pull, and one that cannot
//! be read is left out for this session, so neither is lost unseen and neither is asked for again
//! and again: the next session, or a change of the group, asks once more.
//!
//! A device that has everything another one gives, and still has not been where that one stands, asks
//! for its `StateInfo`. The better of the two states stays, and whoever is in the other one asks to
//! come in again (7.4, `ask_to_get_in`).
use super::send::Asking;
use super::*;
use crate::account::auth;
use crate::account::connection::NO_PLACE;
use crate::account::manager::mls;
use crate::group::KEEP_BACK;
use crate::group::card::StateInfo;
use crate::group::wire::{MyGroup, OpenInvite};
use crate::message::group_store::{Carried, Judged, Met};
use crate::mls::wire::{MlsFrame, MlsReply};
use iroh::endpoint::{Connection, ConnectionError};

/// Entries that one turn of the actor takes, from devices and from this device's queues, and that one
/// `Put` carries.
pub(super) const TURN_ENTRIES: usize = 16;
/// How long a new hash is held back before it is named to the others, with those that came with it.
const NEWS_GATHER: Duration = Duration::from_millis(50);
/// A device that has given for this long lets the next one give.
const PULL_TURN_MS: u64 = 5_000;
/// How long a device that did not answer is left alone, doubling up to `REST_MAX_MS`.
const REST_MS: u64 = 5_000;
const REST_MAX_MS: u64 = 300_000;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How many kinds of questions there are. After one of a kind the others have their turn first, so
/// none keeps another from going, however much there is of it and however slow the answers are.
const KINDS: usize = 6;
/// What one `MyGroups` carries: each group's `Accept`, with this much for the rest of it.
const MINE_BYTES: usize = 55_000;
const MINE_HEAD: usize = 48;
/// Longest frame, with its account envelope.
const MAX_FRAME: usize = 61_440;

/// One session with a device that shares a group. It ends with the session, and what was not done
/// starts again with the `Hello` of the next one.
pub(super) struct Link {
    conn: usize,
    connection: Connection,
    /// What is asked now. One question at a time, or a slow device would fill its streams.
    pub(super) out: Option<Out>,
    /// New entries for it, oldest first.
    pub(super) pushes: VecDeque<Push>,
    /// Groups to say `Hello` for.
    say: BTreeSet<GroupId>,
    /// What it gave and this device cannot read, and what it named and did not give. It is not asked
    /// for that again.
    left_out: BTreeSet<EntryHash>,
    /// It did not answer: nothing is asked before `rest_until` (scheduler time).
    pub(super) rest_until: u64,
    rest: u64,
    /// When one of the two said something about groups to the other last (scheduler time).
    spoke_at: u64,
    /// It is a device of this account that is still to be told this account's groups.
    pub(super) lists: bool,
    /// How far it was asked, as a place in this device's log, for the texts of a group that this
    /// device missed. Only a device of this account is.
    pub(super) missed: BTreeMap<GroupId, u64>,
    /// The group that it was asked about last for that. The others have their turn before that one.
    pub(super) missed_in: Option<GroupId>,
    pub(super) asking: Asking,
    /// Which kind of question is next (`next_question`).
    turn: usize,
    /// The group whose pull asked last. The others have their turn before that one.
    pulled: Option<GroupId>,
    /// Groups whose changes it was given without asking, as it does not know the group yet.
    given: BTreeSet<GroupId>,
}
impl Link {
    pub(super) fn new(connection: Connection, say: BTreeSet<GroupId>, lists: bool) -> Self {
        Self {
            conn: connection.stable_id(),
            connection,
            out: None,
            pushes: VecDeque::new(),
            say,
            left_out: BTreeSet::new(),
            rest_until: 0,
            rest: 0,
            spoke_at: 0,
            lists,
            missed: BTreeMap::new(),
            missed_in: None,
            asking: Asking::default(),
            turn: 0,
            pulled: None,
            given: BTreeSet::new(),
        }
    }
    /// A link for the open invites alone, or with them.
    pub(super) fn offer(&mut self, offers: Vec<OpenInvite>) {
        self.pushes.push_back(Push::Offers(offers));
    }
    /// Whether open invites are still on their way to it.
    pub(super) fn is_offered(&self) -> bool {
        let out = matches!(self.out, Some(Out::Push(Push::Offers(_))));
        out || self.pushes.iter().any(|push| matches!(push, Push::Offers(_)))
    }
    /// Whether there is still room for more.
    fn leave_out(&mut self, hashes: impl IntoIterator<Item = EntryHash>) -> bool {
        self.left_out.extend(hashes);
        self.left_out.len() < MAX_PAGE
    }
    pub(super) fn say(&mut self, group: GroupId) {
        self.say.insert(group);
    }
    /// Whether it took all the changes of the group that it was given without asking.
    pub(super) fn has_given(&self, group: GroupId) -> bool {
        let of = |push: &Push| matches!(push, Push::Put(of, _) if *of == group);
        let on_its_way = matches!(&self.out, Some(Out::Push(push)) if of(push));
        self.given.contains(&group) && !on_its_way && !self.pushes.iter().any(of)
    }
    /// It knows the group now, or did not take what it was given.
    pub(super) fn tell_again(&mut self, group: GroupId) {
        self.given.remove(&group);
        self.say(group);
    }
}
/// The other device ended the session because it needed the place.
pub(super) fn is_crowded_out(conn: &Connection) -> bool {
    matches!(
        conn.close_reason(),
        Some(ConnectionError::ApplicationClosed(close)) if close.reason == NO_PLACE
    )
}
pub(super) enum Out {
    /// Whether it knows frame kind 19.
    Version,
    Hello(Vec<GroupId>),
    Push(Push),
    /// The next step of the group's pull with this number.
    Pull(GroupId, u64),
    /// The text of an entry that did not open.
    Plain {
        group: GroupId,
        /// The place of the entry in this device's log.
        seq: u64,
        hash: EntryHash,
        /// It is asked for by `next_missed`, so the line waits for the answer.
        missed: bool,
    },
}
pub(super) enum Push {
    Put(GroupId, Vec<EntryHash>),
    News(GroupId, Vec<EntryHash>),
    /// This and the next one go to a device of this account only.
    Mine(Vec<MyGroup>),
    Offers(Vec<OpenInvite>),
}

/// What a device has for this one.
pub(super) enum Want {
    /// Its log after the cursor, and before that its changes if they may differ.
    All {
        facts: bool,
    },
    News(Vec<EntryHash>),
}

/// Taking entries from one device.
pub(super) struct Pull {
    /// Tells its answers from those to an earlier pull, which may have asked for another place.
    number: u64,
    from: DeviceId,
    since: u64,
    /// The changes were compared, or are being compared.
    facts: bool,
    /// Since which epoch it was asked for what the Commits name. Each page has to be one of the same list.
    epoch: u64,
    /// What `Known.waits` was when the changes were asked for.
    asked: u64,
    /// Everything the device has for this one, not only what it named.
    whole: bool,
    /// Something it gave waits for something else.
    waits: bool,
    /// The changes are compared once more after the log.
    again: bool,
    /// An entry of the log was left out, so the cursor stays before it.
    held: bool,
    step: Step,
}
enum Step {
    Ask(Ask),
    Page(Page),
}
#[derive(Clone, Copy)]
enum Ask {
    Facts {
        skip: u32,
    },
    /// `None` is the cursor.
    Heads {
        after: Option<u64>,
    },
    /// Its state, last of all, when the changes that a state is judged by are the same here and
    /// there.
    State,
}
/// A list of entries that are not here.
struct Page {
    /// Still to take, in the giver's order, with the place in its log.
    left: VecDeque<(Option<u64>, EntryHash)>,
    bodies: BTreeMap<EntryHash, Vec<u8>>,
    /// What comes after these. `None`: that was all.
    then: Option<Ask>,
}
impl Page {
    /// Its first entry can be taken or left out now.
    fn has_next(&self) -> bool {
        self.left.is_empty() || !self.bodies.is_empty()
    }
}

impl Known {
    pub(super) fn want(&mut self, from: DeviceId, want: Want) {
        let Some((_, held)) = self.due.iter_mut().find(|due| due.0 == from) else {
            self.due.push_back((from, want));
            return;
        };
        match (held, want) {
            (Want::All { facts }, Want::All { facts: more }) => *facts |= more,
            (Want::All { .. }, Want::News(_)) => {}
            (Want::News(hashes), Want::News(more)) if hashes.len() < MAX_PAGE => {
                hashes.extend(more)
            }
            // So many are had for less by going through the log.
            (held @ Want::News(_), _) => *held = Want::All { facts: true },
        }
    }
    /// Whether this group has work that waits for no answer.
    pub(super) fn can_go_on(&self) -> bool {
        self.stale
            || match &self.pull {
                None => !self.due.is_empty(),
                Some(pull) => matches!(&pull.step, Step::Page(page) if page.has_next()),
            }
    }
    /// An entry came at `now` that others may lack. `by` has it.
    fn heard(&mut self, hash: EntryHash, by: DeviceId, now: Instant) {
        let heard = self.news.entry(hash).or_insert_with(|| Heard {
            tell_at: now + NEWS_GATHER,
            by: BTreeSet::new(),
        });
        heard.by.insert(by);
    }
    /// The others are told at most once in `NEWS_GATHER`.
    pub(super) fn news_at(&self) -> Option<Instant> {
        let first = self.news.values().map(|heard| heard.tell_at).min()?;
        Some(
            self.told
                .map_or(first, |told| first.max(told + NEWS_GATHER)),
        )
    }
    /// There are no more entries. What the pull left waiting may be among the changes, if those were
    /// not compared, or if so many came that count for nothing that some went before the Commits came
    /// that name them. Otherwise only the giver's state is left to ask about.
    fn end_pull(&mut self, refused: bool) {
        let Some(mut pull) = self.pull.take() else {
            return;
        };
        if refused {
            self.refused.insert(pull.from);
        } else if pull.waits && !pull.facts {
            self.want(pull.from, Want::All { facts: true });
            return;
        } else if pull.waits && !pull.again {
            pull.again = true;
            pull.step = Step::Ask(Ask::Facts { skip: 0 });
            self.pull = Some(pull);
            return;
        } else if pull.facts {
            self.compared.insert(pull.from, pull.asked);
        }
        if pull.whole {
            pull.step = Step::Ask(Ask::State);
            self.pull = Some(pull);
        }
    }
    /// Whether `device` stands where this one has not been.
    pub(super) fn is_apart(&self, device: DeviceId) -> bool {
        let apart = |stand: &Stand| {
            stand.strayed || stand.tip.is_some_and(|tip| !self.commits.contains(&tip))
        };
        self.state && self.stands.get(&device).is_some_and(apart)
    }
    /// Whether everything that `device` has is being asked for, or will be.
    pub(super) fn pulls_all(&self, device: DeviceId) -> bool {
        let pull = self.pull.as_ref();
        let mut due = self.due.iter();
        pull.is_some_and(|pull| pull.from == device && pull.whole)
            || due.any(|due| due.0 == device && matches!(due.1, Want::All { .. }))
    }
    /// The page is done.
    fn turn_page(&mut self, then: Option<Ask>) {
        match (then, &mut self.pull) {
            (Some(ask), Some(pull)) => pull.step = Step::Ask(ask),
            _ => self.end_pull(false),
        }
    }
    /// Lets the next device give if one waits and this one gave for long. It goes on from the
    /// cursor when its turn comes again.
    fn change_turns(&mut self, now: u64) {
        let Some(pull) = &self.pull else { return };
        if self.due.is_empty() || now.saturating_sub(pull.since) <= PULL_TURN_MS {
            return;
        }
        let ask = match &pull.step {
            Step::Page(page) if page.has_next() => return,
            Step::Page(page) => page.then,
            Step::Ask(ask) => Some(*ask),
        };
        let compared = pull.whole && matches!(ask, Some(Ask::Heads { .. } | Ask::State));
        let facts = pull.waits || !compared;
        let from = pull.from;
        self.pull = None;
        self.want(from, Want::All { facts });
    }
}
/// The groups in order, but first those after the `last` one.
pub(super) fn in_turn<T>(groups: &BTreeMap<GroupId, T>, last: Option<GroupId>) -> Vec<GroupId> {
    let (before, after): (Vec<_>, Vec<_>) = groups.keys().partition(|group| Some(**group) <= last);
    [after, before].concat()
}
/// This account's groups in as many frames as they need, at least one.
fn in_frames(mine: Vec<MyGroup>) -> Vec<Vec<MyGroup>> {
    let (mut frames, mut room) = (vec![Vec::new()], 0);
    for mine in mine {
        let size = mine.accept.len() + MINE_HEAD;
        if size > room || frames[frames.len() - 1].len() == MAX_PAGE {
            if !frames[0].is_empty() {
                frames.push(Vec::new());
            }
            room = MINE_BYTES;
        }
        room = room.saturating_sub(size);
        let last = frames.len() - 1;
        frames[last].push(mine);
    }
    frames
}
/// Whether an entry waits for something another device can give.
fn waits(taken: &Taken) -> bool {
    taken.parent.is_some() || !taken.changes.is_empty() || taken.ahead
}
/// What went wrong with an entry that was not taken.
pub(super) enum Fault {
    /// It is not the giver's to give.
    Refused,
    /// The entry itself.
    Unreadable,
    /// This device: it is not the entry's fault.
    Mine(CoreError),
}
fn fault(error: CoreError) -> Fault {
    match error.code {
        ErrorCode::AccountRestricted => Fault::Refused,
        ErrorCode::StorageLocked
        | ErrorCode::StorageUncertain
        | ErrorCode::StorageFull
        | ErrorCode::StorageCorrupt
        | ErrorCode::WriterBusy
        | ErrorCode::NotAvailable => Fault::Mine(error),
        _ => Fault::Unreadable,
    }
}

/// The answer to a question of a [`Link`].
pub(crate) struct GroupEvent {
    ticket: u64,
    device: DeviceId,
    conn: usize,
    answer: Answer,
}
enum Answer {
    Version(Result<MlsReply, ErrorCode>),
    Group(Result<GroupReply, ErrorCode>),
}
pub(super) enum Question {
    Version,
    Group(GroupFrame),
}

/// One request envelope and its answer on an authenticated session.
pub(super) async fn exchange_raw(session: &Session, body: &[u8]) -> Result<Vec<u8>, ErrorCode> {
    let failed = |_| ErrorCode::TransportFailed;
    let work = async {
        let (mut send, mut recv) =
            (session.conn.open_bi().await).map_err(|_| ErrorCode::TransportFailed)?;
        auth::write_frame(&mut send, body).await.map_err(failed)?;
        send.finish().map_err(|_| ErrorCode::TransportFailed)?;
        auth::read_frame(&mut recv, MAX_FRAME).await.map_err(failed)
    };
    tokio::time::timeout(REQUEST_TIMEOUT, work)
        .await
        .unwrap_or(Err(ErrorCode::NetworkTimeout))
}
async fn exchange(session: &Session, frame: &GroupFrame) -> Result<GroupReply, ErrorCode> {
    let invalid = |_| ErrorCode::InvalidMessage;
    let reply = exchange_raw(session, &frame.encode()).await?;
    let inner = auth::payload(&reply, crate::group::FRAME_KIND).map_err(invalid)?;
    let reply = GroupReply::decode(&inner).map_err(invalid)?;
    if answers(frame, &reply) {
        Ok(reply)
    } else {
        Err(ErrorCode::InvalidMessage)
    }
}
/// Whether a reply is one to this question, and about the group that was asked about.
fn answers(frame: &GroupFrame, reply: &GroupReply) -> bool {
    match (frame, reply) {
        (_, GroupReply::Busy | GroupReply::Refused) => true,
        (GroupFrame::Hello(_), GroupReply::Hello(_)) => true,
        (GroupFrame::Facts { .. }, GroupReply::Facts { .. }) => true,
        (GroupFrame::Heads { .. }, GroupReply::Heads { .. }) => true,
        (GroupFrame::Bodies { .. }, GroupReply::Bodies(_)) => true,
        (GroupFrame::Put { .. } | GroupFrame::News { .. }, GroupReply::Ok) => true,
        (GroupFrame::MyGroups(_) | GroupFrame::Offers(_), GroupReply::Ok) => true,
        (GroupFrame::StateInfo { group }, GroupReply::StateInfo(info)) => info.group == *group,
        (GroupFrame::Plain { group, .. }, GroupReply::Plain(plain)) => plain
            .as_ref()
            .is_none_or(|plain| plain.conversation == *group),
        (GroupFrame::Plain { .. }, GroupReply::Ok) => true,
        _ => false,
    }
}

// Asking

impl Manager {
    /// The sessions with other devices, one each. Two people may have one installation id.
    pub(super) fn group_sessions(&self) -> BTreeMap<DeviceId, Session> {
        let Ok(me) = self.group_me() else {
            return BTreeMap::new();
        };
        let sessions = self.auth.registry.0.lock().unwrap().clone();
        let mut found = BTreeMap::new();
        for session in sessions {
            let device = session.device();
            if device != me && self.serves_groups(&session) {
                found.entry(device).or_insert(session);
            }
        }
        found
    }
    pub(super) fn group_session(&self, device: DeviceId) -> Option<Session> {
        self.group_sessions().remove(&device)
    }

    /// Follows the sessions that came and went since the last turn.
    pub(super) fn link_sessions(&mut self) {
        let (sessions, now) = (self.group_sessions(), self.schedule_now());
        let Ok(me) = self.group_me() else { return };
        let runtime = &mut self.messages.group;
        let Some(groups) = &mut runtime.groups else {
            return;
        };
        let up = |device: &DeviceId, conn: usize| {
            (sessions.get(device)).is_some_and(|session| session.conn.stable_id() == conn)
        };
        let mut gone = BTreeSet::new();
        runtime.links.retain(|device, link| {
            let stays = up(device, link.conn);
            if !stays {
                gone.insert(*device);
                if is_crowded_out(&link.connection) {
                    runtime.dialing.leave_alone(*device, now);
                } else {
                    runtime.dialing.broke(device);
                }
            }
            stays
        });
        let mut changed = !gone.is_empty();
        for (device, session) in &sessions {
            let shared = groups.iter().filter(|g| g.1.members.contains(device));
            let shared: BTreeSet<_> = shared.map(|g| *g.0).collect();
            // An own device may lack a group, and only this account's devices can tell it.
            let has_one = !groups.is_empty() || !runtime.over.is_empty();
            let own = device.peer == me.peer && has_one;
            if (own || !shared.is_empty()) && !runtime.links.contains_key(device) {
                let link = Link::new(session.conn.clone(), shared, own);
                runtime.links.insert(*device, link);
                changed = true;
            }
        }
        if changed {
            runtime.dialing.at = 0;
        }
        if !gone.is_empty() {
            // What waits for them goes into their queues now.
            groups.values_mut().for_each(|known| known.queue_at = 0);
        }
        for known in groups.values_mut() {
            if known.pull.as_ref().is_some_and(|p| gone.contains(&p.from)) {
                known.pull = None;
            }
            known.due.retain(|due| runtime.links.contains_key(&due.0));
            let stands = &mut known.stands;
            stands.retain(|device, stand| {
                let stays = runtime.links.contains_key(device);
                known.stale |= stand.ahead && !stays;
                stays
            });
        }
    }

    pub(super) async fn start_pulls(&mut self, request: Request) -> Result<(), CoreError> {
        let now = self.schedule_now();
        let mut news = Vec::new();
        let runtime = &mut self.messages.group;
        for (group, known) in runtime.groups.iter_mut().flatten() {
            let asks = |pull: &Pull| {
                let link = runtime.links.get(&pull.from);
                let out = link.and_then(|link| link.out.as_ref());
                matches!(out, Some(Out::Pull(_, number)) if *number == pull.number)
            };
            if known.pull.as_ref().is_some_and(|pull| !asks(pull)) {
                known.change_turns(now);
            }
            if known.pull.is_some() {
                continue;
            }
            let Some((from, want)) = known.due.pop_front() else {
                continue;
            };
            let whole = matches!(want, Want::All { .. });
            let (facts, ask) = match want {
                Want::All { facts: true } => (true, Ask::Facts { skip: 0 }),
                Want::All { facts: false } => (false, Ask::Heads { after: None }),
                Want::News(hashes) => {
                    news.push((*group, hashes));
                    (false, Ask::Heads { after: None })
                }
            };
            runtime.pulls += 1;
            known.pull = Some(Pull {
                number: runtime.pulls,
                from,
                since: now,
                facts,
                epoch: 0,
                asked: 0,
                whole,
                waits: false,
                again: false,
                held: false,
                step: Step::Ask(ask),
            });
        }
        for (group, hashes) in news {
            let heads = hashes.into_iter().map(|hash| (None, hash)).collect();
            self.open_page(group, heads, None, request).await?;
        }
        Ok(())
    }

    /// Goes on with those of the giver's entries that are not here. After one was left out, no place
    /// in its log counts, or the cursor would pass that one with what is here.
    async fn open_page(
        &mut self,
        group: GroupId,
        mut heads: Vec<(Option<u64>, EntryHash)>,
        then: Option<Ask>,
        request: Request,
    ) -> Result<(), CoreError> {
        let Some((from, held)) = self.pulling(group).map(|pull| (pull.from, pull.held)) else {
            return Ok(());
        };
        if held {
            heads.iter_mut().for_each(|head| head.0 = None);
        }
        let op = GroupDbOp::Missing {
            from,
            heads: heads.clone(),
        };
        let missing = match self.groups_db(group, op, request).await {
            Ok(GroupDbReply::Missing(missing)) => BTreeSet::from_iter(missing),
            other => {
                // The next `Hello` starts it again.
                self.rest(from, [group]);
                return other.map(|_| ());
            }
        };
        if let Some(pull) = self.pulling(group) {
            let mut left: VecDeque<_> = heads.into();
            left.retain(|head| missing.contains(&head.1));
            pull.step = Step::Page(Page {
                left,
                bodies: BTreeMap::new(),
                then,
            });
        }
        Ok(())
    }
    pub(super) fn known_group(&mut self, group: GroupId) -> Option<&mut Known> {
        self.messages.group.groups.as_mut()?.get_mut(&group)
    }
    fn pulling(&mut self, group: GroupId) -> Option<&mut Pull> {
        self.known_group(group)?.pull.as_mut()
    }

    /// Takes entries that are here, one of each group in turn, up to `TURN_ENTRIES`. If queues brought some
    /// too, each side has half of them.
    pub(super) async fn take_entries(&mut self, request: Request) -> Result<(), CoreError> {
        let mut groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        let both = groups.any(|known| known.pull.is_some() && known.can_go_on());
        let most = if both { TURN_ENTRIES / 2 } else { TURN_ENTRIES };
        let queued = self.queue_take_groups(most, request).await;
        let (mut left, now) = (TURN_ENTRIES - queued, Instant::now());
        while left > 0 {
            let groups = self.messages.group.groups.iter().flatten();
            let ready = groups.filter(|g| g.1.pull.is_some() && g.1.can_go_on());
            let ready: Vec<_> = ready.map(|g| *g.0).take(left).collect();
            let before = left;
            for group in ready {
                left -= usize::from(self.pull_one(group, now, request).await?);
            }
            if left == before {
                break;
            }
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if left < TURN_ENTRIES {
            self.messages.group.trace.turns.push(TURN_ENTRIES - left);
        }
        Ok(())
    }
    /// The next entry of a group's page, or the end of that page. Whether an entry was looked at.
    async fn pull_one(
        &mut self,
        group: GroupId,
        now: Instant,
        request: Request,
    ) -> Result<bool, CoreError> {
        let Some(known) = self.known_group(group) else {
            return Ok(false);
        };
        let Some(pull) = &mut known.pull else {
            return Ok(false);
        };
        let from = pull.from;
        let Step::Page(page) = &mut pull.step else {
            return Ok(false);
        };
        if !page.has_next() {
            return Ok(false);
        }
        let Some((seq, hash)) = page.left.pop_front() else {
            let then = page.then;
            known.turn_page(then);
            return Ok(false);
        };
        let Some(entry) = page.bodies.remove(&hash) else {
            // It named this one and then did not give it.
            pull.held |= seq.is_some();
            self.left_out(group, from, [hash]);
            return Ok(true);
        };
        let logged = seq.is_some();
        let seq = seq.filter(|_| !pull.held);
        match self
            .take_entry(group, (from, now), seq, entry, request)
            .await
        {
            Ok(waits) => {
                if let Some(pull) = self.pulling(group) {
                    pull.waits |= waits;
                }
            }
            Err(Fault::Refused) => {
                if let Some(known) = self.known_group(group) {
                    known.end_pull(true);
                }
            }
            Err(Fault::Unreadable) => {
                if let Some(pull) = self.pulling(group) {
                    pull.held |= logged;
                }
                self.left_out(group, from, [hash]);
            }
            Err(Fault::Mine(error)) => {
                self.rest(from, [group]);
                return Err(error);
            }
        }
        Ok(true)
    }
    /// Does not ask `from` for these again on this link. One that has too many of them has given
    /// enough for now.
    fn left_out(
        &mut self,
        group: GroupId,
        from: DeviceId,
        hashes: impl IntoIterator<Item = EntryHash>,
    ) {
        let link = self.link_of(from);
        if link.is_some_and(|link| !link.leave_out(hashes))
            && let Some(known) = self.known_group(group)
        {
            known.end_pull(true);
        }
    }
    /// Takes an entry that came from a device at a time. Whether it is new and waits for something.
    pub(super) async fn take_entry(
        &mut self,
        group: GroupId,
        (from, now): (DeviceId, Instant),
        seq: Option<u64>,
        entry: Vec<u8>,
        request: Request,
    ) -> Result<bool, Fault> {
        let (hash, wall) = (Entry::hash(&entry), self.services.clock.wall_ms());
        let op = GroupDbOp::Take {
            from,
            seq,
            entry,
            wall,
        };
        self.take_with(group, (from, now), hash, op, request).await
    }
    /// The same with the operation that takes it.
    pub(super) async fn take_with(
        &mut self,
        group: GroupId,
        (from, now): (DeviceId, Instant),
        hash: EntryHash,
        op: GroupDbOp,
        request: Request,
    ) -> Result<bool, Fault> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.messages.group.trace.taken.push(hash);
        let reply = self.groups_db(group, op, request).await.map_err(fault)?;
        let GroupDbReply::Taken(taken) = reply else {
            return Err(Fault::Mine(unavailable(ErrorCode::InvalidMessage)));
        };
        self.took(group, (from, now), hash, &taken);
        Ok(taken.fresh && waits(&taken))
    }
    /// The store took an entry that came from a device at a time.
    pub(super) fn took(
        &mut self,
        group: GroupId,
        (from, now): (DeviceId, Instant),
        hash: EntryHash,
        taken: &Taken,
    ) {
        let me = self.group_me().ok();
        let Some(known) = self.known_group(group) else {
            return;
        };
        if taken.fresh {
            known.stale = true;
            known.heard(hash, from, now);
        } else if let Some(heard) = known.news.get_mut(&hash) {
            heard.by.insert(from);
        }
        for own in taken.asking.iter().chain(&taken.made) {
            me.iter().for_each(|me| known.heard(*own, *me, now));
        }
        // The pull that this starts brings the Commit before it, unless that one took this device out
        // and its giver does not show it. Then only the giver's state tells where it stands.
        if taken.fresh && taken.parent.is_some() && known.state {
            known.stands.entry(from).or_default().strayed = true;
        }
        // Where that Commit leads may be better than where this device is. A `Hello` asks where its
        // giver stands now, and so does the end of a pull.
        if taken.cannot_follow {
            if known.pulls_all(from) {
                known.stands.entry(from).or_default().strayed = true;
            } else if let Some(link) = self.link_of(from) {
                link.say(group);
            }
        }
    }

    /// Tells the devices that stand apart where this one stands now. They cannot follow its Commits,
    /// so they would not see that their branch has lost.
    pub(super) fn tell_apart(&mut self) {
        let runtime = &mut self.messages.group;
        for (group, known) in runtime.groups.iter().flatten() {
            for (device, stand) in &known.stands {
                if stand.told != Some(known.tip)
                    && known.is_apart(*device)
                    && !known.pulls_all(*device)
                    && let Some(link) = runtime.links.get_mut(device)
                {
                    link.say(*group);
                }
            }
        }
    }
    /// `from` said in what state it is. This device has everything that `from` gives.
    async fn judge_state(
        &mut self,
        group: GroupId,
        from: DeviceId,
        info: Box<StateInfo>,
        request: Request,
    ) -> Result<(), CoreError> {
        let (now, tip) = (self.schedule_now(), info.tip.commits.last());
        if let Some(known) = self.known_group(group) {
            let stand = known.stands.entry(from).or_default();
            (stand.tip, stand.strayed) = (tip.map(|commit| commit.1), false);
        }
        let op = GroupDbOp::Judge { from, info, now };
        let judged = self.groups_db(group, op, request).await?;
        let ahead = matches!(judged, GroupDbReply::Judged(Judged::Theirs));
        let wall = self.services.clock.wall_ms();
        let known = self.known_group(group);
        if known.is_some_and(|known| known.took_all(from, ahead, wall)) {
            self.queue_fetch_soon();
        }
        if !ahead {
            return Ok(());
        }
        // A Welcome to that branch may be here already.
        let op = GroupDbOp::Settle { wall };
        let GroupDbReply::Taken(taken) = self.groups_db(group, op, request).await? else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        let me = self.group_me()?;
        if let Some(known) = self.known_group(group) {
            known.stale = true;
            for join in &taken.asking {
                known.heard(*join, me, Instant::now());
            }
        }
        Ok(())
    }

    /// Names the new entries to the members with a session that do not have them yet.
    pub(super) async fn spread_news(&mut self, request: Request) -> Result<(), CoreError> {
        let now = Instant::now();
        let groups = self.messages.group.groups.iter_mut().flatten();
        let mut ready = Vec::new();
        for (group, known) in groups {
            if known.news_at().is_none_or(|at| at > now) {
                continue;
            }
            known.told = Some(now);
            let (news, later) = std::mem::take(&mut known.news)
                .into_iter()
                .partition::<BTreeMap<_, _>, _>(|heard| heard.1.tell_at <= now);
            known.news = later;
            ready.push((*group, news));
        }
        for (group, news) in ready {
            let to = self.listeners(group);
            if to.is_empty() {
                continue;
            }
            let op = GroupDbOp::Shown {
                hashes: news.keys().copied().collect(),
                to: to.clone(),
            };
            let GroupDbReply::Shown(shown) = self.groups_db(group, op, request).await? else {
                return Err(unavailable(ErrorCode::InvalidMessage));
            };
            for (device, mut hashes) in to.into_iter().zip(shown) {
                hashes.retain(|hash| !news[hash].by.contains(&device));
                let Some(link) = self.messages.group.links.get_mut(&device) else {
                    continue;
                };
                for hash in hashes {
                    match link.pushes.back_mut() {
                        Some(Push::News(of, more)) if *of == group && more.len() < MAX_PAGE => {
                            more.push(hash);
                        }
                        _ => link.pushes.push_back(Push::News(group, vec![hash])),
                    }
                }
            }
        }
        Ok(())
    }
    /// Devices with a session that hear of new entries: also one that was just removed, for the
    /// Commit that says so. The others get everything after their first `Hello`.
    pub(super) fn listeners(&self, group: GroupId) -> Vec<DeviceId> {
        let runtime = &self.messages.group;
        let known = runtime.groups.as_ref().and_then(|g| g.get(&group));
        let seen = known.into_iter().flat_map(|known| &known.seen);
        seen.filter(|device| {
            runtime.links.contains_key(device) && runtime.versions.get(device) == Some(&Version::M9)
        })
        .copied()
        .collect()
    }

    /// This device made these entries: every member with a session gets them now.
    pub(super) async fn group_spread(
        &mut self,
        group: GroupId,
        hashes: Vec<EntryHash>,
        request: Request,
    ) {
        // Without the group nobody is told. The next `Hello` brings it to them.
        let _ = self.load_groups(request).await;
        let _ = self.refresh_group(group, request).await;
        for device in self.listeners(group) {
            if let Some(link) = self.messages.group.links.get_mut(&device) {
                for some in hashes.chunks(TURN_ENTRIES) {
                    link.pushes.push_back(Push::Put(group, some.to_vec()));
                }
            }
        }
        self.group_soon();
    }

    /// The device did not answer, or this one could not go on: it is left alone for a while, and
    /// then everything that was not done starts again with a `Hello`.
    pub(super) fn rest(&mut self, device: DeviceId, about: impl IntoIterator<Item = GroupId>) {
        let now = self.schedule_now();
        let runtime = &mut self.messages.group;
        let mut stopped = Vec::new();
        for (group, known) in runtime.groups.iter_mut().flatten() {
            if known.pull.as_ref().is_some_and(|pull| pull.from == device) {
                known.pull = None;
                stopped.push(*group);
            }
        }
        let Some(link) = runtime.links.get_mut(&device) else {
            return;
        };
        link.say.extend(stopped);
        link.rest = (link.rest * 2).clamp(REST_MS, REST_MAX_MS);
        link.rest_until = now.saturating_add(link.rest);
        link.say.extend(about);
        link.given.clear();
        for push in std::mem::take(&mut link.pushes) {
            match push {
                Push::Put(group, _) | Push::News(group, _) => link.say(group),
                Push::Mine(_) => link.lists = true,
                // `offer_invites` makes it anew.
                Push::Offers(_) => {}
            }
        }
    }

    /// Asks every device that has nothing to answer its next question.
    pub(super) async fn ask(&mut self, request: Request) -> Result<(), CoreError> {
        let now = self.schedule_now();
        let links = self.messages.group.links.iter();
        let free = links.filter(|(_, link)| link.out.is_none() && link.rest_until <= now);
        let free: Vec<_> = free.map(|link| *link.0).collect();
        for device in free {
            if let Some((out, question)) = self.next_question(device, request).await? {
                self.put_question(device, out, question, request);
            }
        }
        Ok(())
    }
    async fn next_question(
        &mut self,
        device: DeviceId,
        request: Request,
    ) -> Result<Option<(Out, Question)>, CoreError> {
        match self.messages.group.versions.get(&device) {
            Some(Version::M9) => {}
            Some(Version::Older { record }) if *record == self.record_hash(device.peer) => {
                return Ok(None);
            }
            // An app that refuses kind 17 as a whole is not asked either.
            _ if self.outdated_now(device.installation) => return Ok(None),
            _ => return Ok(Some((Out::Version, Question::Version))),
        }
        // Before anything else, or it would not know the groups that the rest is about.
        if self.link_of(device).is_some_and(|link| link.lists) {
            let wall = self.services.clock.wall_ms();
            let op = GroupDbOp::Mine { wall };
            let reply = self.groups_db(NO_GROUP, op, request).await;
            let Ok(GroupDbReply::Mine(mine)) = reply else {
                self.rest(device, []);
                return reply.map(|_| None);
            };
            if let Some(link) = self.link_of(device) {
                link.lists = false;
                for mine in in_frames(mine).into_iter().rev() {
                    link.pushes.push_front(Push::Mine(mine));
                }
            }
        }
        for n in 0..KINDS {
            let Some(link) = self.link_of(device) else {
                return Ok(None);
            };
            if matches!(link.pushes.front(), Some(Push::Mine(_))) {
                link.turn = 0;
            }
            let kind = (link.turn + n) % KINDS;
            let next = match kind {
                0 => self.next_push(device, false, request).await?,
                1 => self.next_hello(device),
                2 => self.next_pull(device, request).await?,
                3 => self.next_push(device, true, request).await?,
                4 => self.next_missed(device, request).await?,
                _ => self.next_unopened(device, request).await?,
            };
            if next.is_some() {
                if let Some(link) = self.link_of(device) {
                    link.turn = kind + 1;
                }
                return Ok(next);
            }
        }
        Ok(None)
    }
    /// The oldest of the pushes that are `news`, or of the others.
    async fn next_push(
        &mut self,
        device: DeviceId,
        news: bool,
        request: Request,
    ) -> Result<Option<(Out, Question)>, CoreError> {
        while let Some(push) = self.link_of(device).and_then(|link| {
            let mut pushes = link.pushes.iter();
            let at = pushes.position(|push| matches!(push, Push::News(..)) == news)?;
            link.pushes.remove(at)
        }) {
            let (group, frame) = match &push {
                Push::Mine(mine) => (NO_GROUP, GroupFrame::MyGroups(mine.clone())),
                Push::Offers(offers) => (NO_GROUP, GroupFrame::Offers(offers.clone())),
                Push::News(group, hashes) => (
                    *group,
                    GroupFrame::News {
                        group: *group,
                        hashes: hashes.clone(),
                    },
                ),
                Push::Put(group, hashes) => {
                    let (group, hashes) = (*group, hashes.clone());
                    let op = GroupDbOp::Bodies { to: device, hashes };
                    let reply = self.groups_db(group, op, request).await;
                    let Ok(GroupDbReply::Bodies(entries)) = reply else {
                        self.rest(device, [group]);
                        return reply.map(|_| None);
                    };
                    (group, GroupFrame::Put { group, entries })
                }
            };
            let push = match (push, &frame) {
                (Push::Put(_, mut hashes), GroupFrame::Put { entries, .. }) => {
                    let Some(last) = entries.last().map(|entry| Entry::hash(entry)) else {
                        continue;
                    };
                    // What did not fit into this frame goes with the next one.
                    let sent = hashes.iter().position(|hash| *hash == last);
                    let rest = hashes.split_off(sent.map_or(hashes.len(), |at| at + 1));
                    // The device may not have what is not in the frame, so it does not get that.
                    let sent: BTreeSet<_> =
                        entries.iter().map(|entry| Entry::hash(entry)).collect();
                    hashes.retain(|hash| sent.contains(hash));
                    if !rest.is_empty()
                        && let Some(link) = self.link_of(device)
                    {
                        link.pushes.push_front(Push::Put(group, rest));
                    }
                    Push::Put(group, hashes)
                }
                (push, _) => push,
            };
            return Ok(Some((Out::Push(push), Question::Group(frame))));
        }
        Ok(None)
    }
    pub(super) fn link_of(&mut self, device: DeviceId) -> Option<&mut Link> {
        self.messages.group.links.get_mut(&device)
    }
    async fn next_pull(
        &mut self,
        device: DeviceId,
        request: Request,
    ) -> Result<Option<(Out, Question)>, CoreError> {
        let wall = self.services.clock.wall_ms();
        let runtime = &mut self.messages.group;
        let Some(link) = runtime.links.get(&device) else {
            return Ok(None);
        };
        let Some(groups) = &mut runtime.groups else {
            return Ok(None);
        };
        let mut at_cursor = None;
        for group in in_turn(groups, link.pulled) {
            let Some(known) = groups.get_mut(&group) else {
                continue;
            };
            let apart = known.is_apart(device);
            // The Commits that lead away from any state this device still has.
            let epoch = known.epoch.saturating_sub(KEEP_BACK);
            let waits = known.waits;
            let Some(pull) = known.pull.as_mut().filter(|pull| pull.from == device) else {
                continue;
            };
            let number = pull.number;
            let out = |frame| Ok(Some((Out::Pull(group, number), Question::Group(frame))));
            match &mut pull.step {
                Step::Ask(Ask::Facts { skip }) => {
                    if *skip == 0 {
                        (pull.epoch, pull.asked) = (epoch, waits);
                    }
                    return out(GroupFrame::Facts {
                        group,
                        skip: *skip,
                        epoch: pull.epoch,
                    });
                }
                Step::Ask(Ask::Heads { after: Some(after) }) => {
                    let after = *after;
                    return out(GroupFrame::Heads { group, after });
                }
                Step::Ask(Ask::Heads { after: None }) => {
                    at_cursor = Some((group, number));
                    break;
                }
                Step::Ask(Ask::State) if apart => return out(GroupFrame::StateInfo { group }),
                Step::Ask(Ask::State) => {
                    known.pull = None;
                    if known.took_all(device, !known.state, wall) {
                        self.messages.queue.fetch_soon();
                    }
                }
                Step::Page(page) if !page.has_next() => {
                    page.left.retain(|(seq, hash)| {
                        let fine = !link.left_out.contains(hash);
                        pull.held |= !fine && seq.is_some();
                        fine
                    });
                    let hashes: Vec<_> = page.left.iter().map(|head| head.1).collect();
                    let hashes = hashes.into_iter().take(MAX_PAGE).collect::<Vec<_>>();
                    if !hashes.is_empty() {
                        return out(GroupFrame::Bodies { group, hashes });
                    }
                    // Nothing is left of the page. The next turn goes on.
                }
                Step::Page(_) => {}
            }
        }
        let Some((group, number)) = at_cursor else {
            return Ok(None);
        };
        let op = GroupDbOp::Cursor { from: device };
        let reply = self.groups_db(group, op, request).await;
        let Ok(GroupDbReply::Cursor(after)) = reply else {
            self.rest(device, [group]);
            return reply.map(|_| None);
        };
        if let Some(pull) = self.pulling(group) {
            pull.step = Step::Ask(Ask::Heads { after: Some(after) });
        }
        let frame = GroupFrame::Heads { group, after };
        Ok(Some((Out::Pull(group, number), Question::Group(frame))))
    }

    /// The account record that `peer`'s devices go by now.
    fn record_hash(&self, peer: PeerId) -> Option<[u8; 32]> {
        let local = self.local().ok()?;
        if peer == local.keys.peer_id() {
            return local.records.accepted.as_ref().map(|record| record.hash);
        }
        self.remote_entry(peer).map(|entry| entry.accepted.hash)
    }

    /// Names groups to `device`, and how this device stands in them.
    fn next_hello(&mut self, device: DeviceId) -> Option<(Out, Question)> {
        let mut say = std::mem::take(&mut self.link_of(device)?.say);
        let mut hellos = Vec::new();
        while hellos.len() < MAX_HELLOS
            && let Some(group) = say.pop_first()
        {
            if let Some(hello) = self.hello(group, device) {
                self.told(group, device);
                hellos.push(hello);
            }
        }
        self.link_of(device)?.say = say;
        let groups: Vec<_> = hellos.iter().map(|hello| hello.group).collect();
        let question = Question::Group(GroupFrame::Hello(hellos));
        (!groups.is_empty()).then_some((Out::Hello(groups), question))
    }
    /// `device` hears where this one stands.
    fn told(&mut self, group: GroupId, device: DeviceId) {
        if let Some(known) = self.known_group(group) {
            known.stands.entry(device).or_default().told = Some(known.tip);
        }
    }
    /// `None` when they do not share the group: it is not named then.
    fn hello(&self, group: GroupId, to: DeviceId) -> Option<GroupHello> {
        let runtime = &self.messages.group;
        let known = runtime.groups.as_ref()?.get(&group)?;
        if !known.members.contains(&to) {
            return None;
        }
        let online = runtime.links.keys().copied();
        let online = online.filter(|device| *device != to && known.members.contains(device));
        let (epoch, tip) = (known.epoch, known.tip);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let (epoch, tip) = match &runtime.claim {
            Some(info) if info.group == group => info.tip.commits[info.tip.commits.len() - 1],
            _ => (epoch, tip),
        };
        Some(GroupHello {
            group,
            tip,
            epoch,
            facts: known.facts,
            online: online.take(MAX_ONLINE).collect(),
        })
    }

    fn put_question(&mut self, device: DeviceId, out: Out, question: Question, request: Request) {
        let Some(session) = self.group_session(device) else {
            return;
        };
        let (conn, now) = (session.conn.stable_id(), self.schedule_now());
        let Some(link) = self.link_of(device).filter(|link| link.conn == conn) else {
            return;
        };
        if let Out::Pull(group, _) = &out {
            link.pulled = Some(*group);
        }
        link.out = Some(out);
        link.spoke_at = now;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        match &question {
            Question::Version => self.messages.group.trace.queries.push(device),
            Question::Group(frame) => {
                let sent = (device, frame.inner().to_vec());
                self.messages.group.trace.sent.push(sent);
            }
        }
        let (mailbox, ticket) = (self.auth.send.clone(), request.ticket);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let slow = self.messages.group.slow;
        tokio::spawn(async move {
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            tokio::time::sleep(slow).await;
            let answer = match question {
                Question::Version => {
                    let body = MlsFrame::GroupsQuery.encode();
                    Answer::Version(mls::exchange(&session, &body).await)
                }
                Question::Group(frame) => Answer::Group(exchange(&session, &frame).await),
            };
            let event = GroupEvent {
                ticket,
                device,
                conn,
                answer,
            };
            let _ = mailbox.send(Input::Group(event)).await;
        });
    }

    pub(in crate::account::manager) async fn group_event(&mut self, event: GroupEvent) {
        let device = event.device;
        let Ok(request) = self.ready() else { return };
        if request.ticket != event.ticket {
            return;
        }
        let now = self.schedule_now();
        let link = self.link_of(device).filter(|link| link.conn == event.conn);
        let Some(link) = link else { return };
        let Some(out) = link.out.take() else { return };
        link.spoke_at = now;
        self.group_soon();
        match (event.answer, out) {
            (Answer::Version(reply), _) => self.version_told(device, reply),
            (Answer::Group(Err(_) | Ok(GroupReply::Busy)), out) => {
                let about = match out {
                    Out::Hello(groups) => groups,
                    Out::Push(Push::Put(group, _) | Push::News(group, _)) => vec![group],
                    Out::Push(Push::Mine(_)) => {
                        if let Some(link) = self.link_of(device) {
                            link.lists = true;
                        }
                        Vec::new()
                    }
                    Out::Pull(group, _) => vec![group],
                    Out::Plain {
                        group, seq, missed, ..
                    } => return self.plain_again(device, group, seq, missed),
                    Out::Version | Out::Push(Push::Offers(_)) => Vec::new(),
                };
                self.rest(device, about);
            }
            (Answer::Group(Ok(reply)), out) => {
                if let Some(link) = self.link_of(device) {
                    link.rest = 0;
                }
                // A failure here is this device's own. It set the group aside already.
                let _ = self.answered(device, out, reply, request).await;
            }
        }
    }
    fn version_told(&mut self, device: DeviceId, reply: Result<MlsReply, ErrorCode>) {
        let spoke = &self.messages.mls.spoke;
        let version = match reply {
            Ok(MlsReply::GroupsSpoken) => Version::M9,
            // It is up to date but could not say, or nothing came back.
            Ok(MlsReply::Busy) | Err(ErrorCode::NetworkTimeout | ErrorCode::TransportFailed) => {
                return self.rest(device, []);
            }
            // The session broke before the answer. An app that has never spoken kind 17 may have
            // ended it because of the question.
            Err(ErrorCode::PeerNotConnected) if spoke.contains(&device.installation) => {
                return self.rest(device, []);
            }
            _ => Version::Older {
                record: self.record_hash(device.peer),
            },
        };
        self.messages.group.versions.insert(device, version);
    }
    async fn answered(
        &mut self,
        device: DeviceId,
        out: Out,
        reply: GroupReply,
        request: Request,
    ) -> Result<(), CoreError> {
        match (out, reply) {
            (Out::Hello(named), GroupReply::Hello(hellos)) => {
                let mut silent = BTreeSet::from_iter(named);
                for hello in hellos {
                    if silent.remove(&hello.group) {
                        self.greeted(device, &hello);
                        let known = self.known_group(hello.group);
                        if let Some(known) = known.filter(|known| known.leaving) {
                            let stand = known.stands.entry(device).or_default();
                            stand.out = hello.says_out();
                            if stand.out {
                                // It asks for nothing, and may not know of the last stay or its end.
                                self.give_facts(device, hello.group, request).await?;
                            }
                        }
                    }
                }
                for group in silent {
                    self.give_facts(device, group, request).await?;
                }
            }
            (Out::Push(Push::Put(group, hashes)), GroupReply::Ok) => {
                if let Some(open) = self.known_group(group).and_then(|k| k.unpushed.as_mut()) {
                    open.retain(|(hash, by)| *by != device || !hashes.contains(hash));
                }
                let op = GroupDbOp::Handed {
                    hashes,
                    by: device,
                    met: self
                        .known_group(group)
                        .map_or(Met::Unknown, |known| known.met(Some(device))),
                };
                self.groups_db(group, op, request).await?;
                self.group_has_witness(group);
            }
            // It knows them now, and can be told what is in them.
            (Out::Push(Push::Mine(mine)), GroupReply::Ok) => {
                if let Some(link) = self.link_of(device) {
                    mine.iter().for_each(|mine| link.tell_again(mine.group));
                }
            }
            (Out::Push(Push::Offers(offers)), _) => self.messages.group.offered.told(device, &offers),
            // It lacks something of the group, which it can pull after a `Hello`.
            (Out::Push(Push::Put(group, _)), GroupReply::Refused) => {
                if let Some(link) = self.link_of(device) {
                    link.say(group);
                }
            }
            (
                Out::Plain {
                    group,
                    seq,
                    hash,
                    missed,
                },
                reply,
            ) => {
                let record = match reply {
                    GroupReply::Plain(Some(record)) => Some(Box::new(record)),
                    GroupReply::Ok => None,
                    // It does not know the text either.
                    _ => return Ok(()),
                };
                let wall = self.services.clock.wall_ms();
                let op = GroupDbOp::TakePlain {
                    from: device,
                    hash,
                    record,
                    wall,
                };
                if let Err(error) = self.groups_db(group, op, request).await {
                    self.plain_again(device, group, seq, missed);
                    return Err(error);
                }
            }
            (Out::Pull(group, number), reply) => {
                if self.pulling(group).is_some_and(|p| p.number == number) {
                    self.pulled(group, reply, request).await?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    /// A member's device did not say where it stands. It may have asked to get in and not know the
    /// members yet, so it cannot tell that it may ask this one: it gets all the changes, once.
    async fn give_facts(
        &mut self,
        device: DeviceId,
        group: GroupId,
        request: Request,
    ) -> Result<(), CoreError> {
        let known = self.known_group(group);
        let member = known.is_some_and(|known| known.members.contains(&device));
        let link = self.link_of(device).filter(|_| member);
        if !link.is_some_and(|link| link.given.insert(group)) {
            return Ok(());
        }
        let mut all: Vec<EntryHash> = Vec::new();
        loop {
            let (to, skip) = (device, all.len() as u32);
            // A device that follows Commits asks for itself.
            let epoch = i64::MAX as u64;
            let op = GroupDbOp::Facts { to, skip, epoch };
            let GroupDbReply::Facts { hashes, more } = self.groups_db(group, op, request).await?
            else {
                return Err(unavailable(ErrorCode::InvalidMessage));
            };
            all.extend(hashes);
            if !more {
                break;
            }
        }
        if let Some(link) = self.link_of(device) {
            for some in all.chunks(TURN_ENTRIES) {
                link.pushes.push_back(Push::Put(group, some.to_vec()));
            }
        }
        Ok(())
    }
    /// `device` said where it stands: this device pulls from it.
    fn greeted(&mut self, device: DeviceId, hello: &GroupHello) {
        let Some(known) = self.known_group(hello.group) else {
            return;
        };
        if known.members.contains(&device) {
            let tip = (hello.epoch > 0).then_some(hello.tip);
            let stand = known.stands.entry(device).or_default();
            (stand.tip, stand.strayed) = (tip, false);
            stand.online.clone_from(&hello.online);
            // A session may have ended before this device had the changes that a Commit waits for.
            let lacks = known.waits > known.compared.get(&device).copied().unwrap_or(0);
            let facts = known.facts != hello.facts || lacks;
            known.want(device, Want::All { facts });
            self.messages.group.dialing.at = 0;
        }
    }
    async fn pulled(
        &mut self,
        group: GroupId,
        reply: GroupReply,
        request: Request,
    ) -> Result<(), CoreError> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if let GroupReply::Bodies(bodies) = &reply {
            let came = bodies.iter().map(|body| Entry::hash(body));
            self.messages.group.trace.came.extend(came);
        }
        let Some(known) = self.known_group(group) else {
            return Ok(());
        };
        let Some(pull) = &mut known.pull else {
            return Ok(());
        };
        if let Step::Ask(Ask::State) = pull.step {
            let from = pull.from;
            known.pull = None;
            return match reply {
                GroupReply::StateInfo(info) => self.judge_state(group, from, info, request).await,
                _ => {
                    // Whoever is out is told nothing of the state. The rest it has.
                    let stand = known.stands.entry(from).or_default();
                    stand.gave |= stand.out;
                    Ok(())
                }
            };
        }
        match (&mut pull.step, reply) {
            (Step::Ask(Ask::Facts { skip }), GroupReply::Facts { hashes, more }) => {
                let next = skip.checked_add(hashes.len() as u32);
                let then = match next.filter(|_| more && !hashes.is_empty()) {
                    Some(skip) => Ask::Facts { skip },
                    None => Ask::Heads { after: None },
                };
                let heads = hashes.into_iter().map(|hash| (None, hash)).collect();
                self.open_page(group, heads, Some(then), request).await?;
            }
            (Step::Ask(Ask::Heads { after }), GroupReply::Heads { heads, next, .. }) => {
                // An empty page ends it. To ask for one also tells the giver that all before it
                // came.
                if heads.is_empty() || Some(next) <= *after {
                    known.end_pull(false);
                    let op = GroupDbOp::GaveAll;
                    return self.groups_db(group, op, request).await.map(|_| ());
                }
                let heads = heads.into_iter().map(|(seq, hash)| (Some(seq), hash));
                let then = Some(Ask::Heads { after: Some(next) });
                self.open_page(group, heads.collect(), then, request)
                    .await?;
            }
            (Step::Page(page), GroupReply::Bodies(bodies)) => {
                let asked: BTreeSet<_> = page.left.iter().map(|head| head.1).collect();
                let bodies = bodies.into_iter().map(|body| (Entry::hash(&body), body));
                page.bodies = bodies.filter(|body| asked.contains(&body.0)).collect();
                if page.bodies.is_empty() {
                    // It has none of them any more.
                    pull.held |= page.left.iter().any(|head| head.0.is_some());
                    let left = std::mem::take(&mut page.left);
                    let from = pull.from;
                    self.left_out(group, from, left.into_iter().map(|head| head.1));
                }
            }
            (_, GroupReply::Refused) => known.end_pull(true),
            _ => known.end_pull(false),
        }
        Ok(())
    }

    /// Whether `device` gave this one everything and nothing more goes on between the two, or it has not
    /// answered for minutes.
    pub(super) fn is_done_with(&self, device: &DeviceId, now: u64) -> bool {
        let runtime = &self.messages.group;
        let Some(link) = runtime.links.get(device) else {
            return false;
        };
        if link.rest == REST_MAX_MS {
            return true;
        }
        let quiet = link.out.is_none() && link.pushes.is_empty() && link.say.is_empty();
        let quiet = quiet && !link.lists && now >= link.spoke_at.saturating_add(QUIET_MS);
        quiet && self.gave_all(device)
    }
    /// Whether `device` gave this one everything it has of each group that both know.
    fn gave_all(&self, device: &DeviceId) -> bool {
        let mut groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        !self.asks_for_missed(*device)
            && groups.all(|known| {
                let gave = known.stands.get(device).is_some_and(|stand| stand.gave);
                let gives = known.pull.as_ref().is_some_and(|pull| pull.from == *device);
                let gives = gives || known.due.iter().any(|due| due.0 == *device);
                !known.allowed.contains(device) || gave && !gives
            })
    }
    /// Whether `device` of this account took the list of all groups that this one knows, if there are any.
    pub(in crate::account::manager) fn told_groups(&self, device: &DeviceId) -> bool {
        let runtime = &self.messages.group;
        let Some(groups) = &runtime.groups else {
            return false;
        };
        let mine = |push: &Push| matches!(push, Push::Mine(_));
        let told = |link: &Link| {
            let on_its_way = matches!(&link.out, Some(Out::Push(push)) if mine(push));
            !link.lists && !on_its_way && !link.pushes.iter().any(mine)
        };
        groups.is_empty() && runtime.over.is_empty() || runtime.links.get(device).is_some_and(told)
    }
    /// Whether nothing of a group is still to come from `device` of this account, which told its groups.
    pub(in crate::account::manager) fn has_groups_of(&self, device: &DeviceId) -> bool {
        let runtime = &self.messages.group;
        let Some(groups) = &runtime.groups else {
            return false;
        };
        groups.is_empty() || runtime.links.contains_key(device) && self.gave_all(device)
    }
    /// Whether this device can open what is written from now on, in each group that it belongs to.
    pub(in crate::account::manager) fn is_in_its_groups(&self) -> bool {
        let mut groups = self.messages.group.groups.iter().flat_map(BTreeMap::values);
        groups.all(|known| !known.belongs || known.state && !known.lost)
    }

    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn group_idle(&self) -> bool {
        let runtime = &self.messages.group;
        let quiet = |(device, link): (&DeviceId, &Link)| {
            let older = matches!(runtime.versions.get(device), Some(Version::Older { .. }));
            let quiet = link.pushes.is_empty() && link.say.is_empty() && !link.lists;
            let quiet = quiet && !self.asks_for_missed(*device);
            link.out.is_none() && (older || quiet)
        };
        let told = runtime.offered.is_idle();
        let now = self.schedule_now();
        let settled = |known: &Known| {
            let done = !known.stale && !known.has_to_look(now) && known.pull.is_none();
            done && known.due.is_empty() && known.news.is_empty()
        };
        let sessions = self.group_sessions();
        let linked = sessions.iter().all(|(device, session)| {
            let mut groups = runtime.groups.iter().flat_map(BTreeMap::values);
            let conn = session.conn.stable_id();
            groups.all(|known| !known.members.contains(device))
                || runtime.links.get(device).is_some_and(|l| l.conn == conn)
        });
        linked
            && told
            && runtime.dialing.is_quiet()
            && !self.is_sending()
            && self.queues_are_quiet()
            && runtime.links.iter().all(quiet)
            && runtime
                .groups
                .iter()
                .flat_map(BTreeMap::values)
                .all(settled)
    }
}

// Answering

impl Manager {
    /// A kind 19 request (spec 9.1). Whoever has a session may ask; each answer is only what the
    /// asking device may have. A frame that is too long or not understood is refused, and the
    /// session stays.
    pub(in crate::account::manager) async fn receive_group(
        &mut self,
        conn: &Connection,
        inner: &[u8],
        request: Request,
    ) -> Result<Vec<u8>, CoreError> {
        let (from, now) = (self.group_peer(conn, request)?, self.schedule_now());
        if let Some(link) = self.link_of(from) {
            link.spoke_at = now;
        }
        // A released M8 app takes kind 19 for no account frame it knows, which ends the session.
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if self.messages.group.m8 || self.messages.mls.m4_peer {
            return Err(unavailable(ErrorCode::InvalidMessage));
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if let Some(left) = self.messages.group.busy_after {
            self.messages.group.busy_after = left.checked_sub(1);
            if left == 0 {
                return Ok(GroupReply::Busy.encode().to_vec());
            }
        }
        if self.group_shared(from.peer) {
            self.messages.group.versions.insert(from, Version::M9);
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if let Some(reply) = &self.messages.group.plain
            && let Ok(GroupFrame::Plain { .. }) = GroupFrame::decode(inner)
        {
            return Ok(reply.encode().to_vec());
        }
        let reply = match GroupFrame::decode(inner) {
            Ok(frame) => match self.group_request(from, frame, request).await {
                Ok(reply) => reply,
                Err(error) if error.code == ErrorCode::StorageLocked => return Err(error),
                Err(_) => GroupReply::Busy,
            },
            Err(_) => GroupReply::Refused,
        };
        self.group_peer(conn, request)?;
        Ok(reply.encode().to_vec())
    }
    /// Who asks on this connection.
    fn group_peer(&self, conn: &Connection, request: Request) -> Result<DeviceId, CoreError> {
        self.ensure_ready(request)?;
        let sessions = self.auth.registry.0.lock().unwrap().clone();
        let mut sessions = sessions.iter();
        let session = sessions.find(|s| s.conn.stable_id() == conn.stable_id());
        let session = session.ok_or_else(|| unavailable(ErrorCode::AuthFailed))?;
        if !self.serves_groups(session) {
            return Err(unavailable(ErrorCode::AccountRestricted));
        }
        Ok(session.device())
    }
    async fn group_request(
        &mut self,
        from: DeviceId,
        frame: GroupFrame,
        request: Request,
    ) -> Result<GroupReply, CoreError> {
        self.load_groups(request).await?;
        Ok(match frame {
            GroupFrame::Hello(hellos) => {
                let mut mine = Vec::new();
                for hello in hellos {
                    mine.extend(self.greet(from, hello, request).await?);
                }
                self.group_soon();
                GroupReply::Hello(mine)
            }
            GroupFrame::Facts { group, skip, epoch } => {
                if !self.serves(group, from, request).await || i64::try_from(epoch).is_err() {
                    return Ok(GroupReply::Refused);
                }
                let to = from;
                let op = GroupDbOp::Facts { to, skip, epoch };
                match self.groups_db(group, op, request).await? {
                    GroupDbReply::Facts { hashes, more } => GroupReply::Facts { hashes, more },
                    _ => GroupReply::Busy,
                }
            }
            GroupFrame::Heads { group, after } => {
                if !self.serves(group, from, request).await || i64::try_from(after).is_err() {
                    return Ok(GroupReply::Refused);
                }
                let met = self
                    .known_group(group)
                    .map_or(Met::Unknown, |known| known.met(Some(from)));
                let op = GroupDbOp::Fetched { by: from, after, met };
                self.groups_db(group, op, request).await?;
                self.group_has_witness(group);
                let op = GroupDbOp::Heads { to: from, after };
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                if self.messages.group.endless {
                    let op = GroupDbOp::Heads { to: from, after: 0 };
                    if let GroupDbReply::Heads { mut heads, .. } =
                        self.groups_db(group, op, request).await?
                    {
                        let next = after + 1;
                        heads.truncate(1);
                        heads.iter_mut().for_each(|head| head.0 = next);
                        let more = true;
                        return Ok(GroupReply::Heads { heads, next, more });
                    }
                }
                match self.groups_db(group, op, request).await? {
                    GroupDbReply::Heads { heads, next, more } => {
                        GroupReply::Heads { heads, next, more }
                    }
                    _ => GroupReply::Busy,
                }
            }
            GroupFrame::Bodies { group, hashes } => {
                if !self.serves(group, from, request).await {
                    return Ok(GroupReply::Refused);
                }
                let op = GroupDbOp::Bodies { to: from, hashes };
                match self.groups_db(group, op, request).await? {
                    GroupDbReply::Bodies(bodies) => GroupReply::Bodies(bodies),
                    _ => GroupReply::Busy,
                }
            }
            GroupFrame::Put { group, entries } => {
                self.receive_put(from, group, entries, request).await?
            }
            GroupFrame::News { group, hashes } => {
                let Some(known) = self.known_group(group) else {
                    return Ok(GroupReply::Refused);
                };
                if !known.members.contains(&from) {
                    return Ok(GroupReply::Refused);
                }
                for hash in &hashes {
                    if let Some(heard) = known.news.get_mut(hash) {
                        heard.by.insert(from);
                    }
                }
                self.want_from(from, group, Want::News(hashes));
                GroupReply::Ok
            }
            // Nobody else may know which groups there are, nor say so.
            GroupFrame::MyGroups(groups) if from.peer == self.group_me()?.peer => {
                self.learn_groups(groups, request).await?;
                GroupReply::Ok
            }
            GroupFrame::Offers(offers) if from.peer == self.group_me()?.peer => {
                self.take_offers(offers, request).await?;
                GroupReply::Ok
            }
            GroupFrame::StateInfo { group } => {
                if self.known_group(group).is_none() {
                    return Ok(GroupReply::Refused);
                }
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                if let Some(info) = &self.messages.group.claim
                    && info.group == group
                {
                    return Ok(GroupReply::StateInfo(Box::new(info.clone())));
                }
                let op = GroupDbOp::Info { to: from };
                match self.groups_db(group, op, request).await? {
                    GroupDbReply::Info(Some(info)) => GroupReply::StateInfo(info),
                    _ => GroupReply::Refused,
                }
            }
            GroupFrame::Plain { group, hash } => {
                // Nobody else hears whether the group is here.
                let known = self.known_group(group);
                if known.is_none_or(|known| !known.members.contains(&from)) {
                    return Ok(GroupReply::Plain(None));
                }
                let op = GroupDbOp::Plain { to: from, hash };
                match self.groups_db(group, op, request).await? {
                    GroupDbReply::Plain(Carried::Text(text)) => GroupReply::Plain(Some(text)),
                    GroupDbReply::Plain(Carried::NoText) => GroupReply::Ok,
                    GroupDbReply::Plain(Carried::Unknown) => GroupReply::Plain(None),
                    _ => GroupReply::Busy,
                }
            }
            GroupFrame::MyGroups(_) | GroupFrame::Offers(_) => GroupReply::Refused,
        })
    }
    /// Pulls from a device that asked something itself, if this one asks it too.
    fn want_from(&mut self, from: DeviceId, group: GroupId, want: Want) {
        if self.messages.group.links.contains_key(&from)
            && let Some(known) = self.known_group(group)
        {
            known.want(from, want);
            self.group_soon();
        }
    }
    /// Whether the group is here and `device` is or was in it. A failure looks like a group that is
    /// not here, or a stranger could tell the two apart.
    async fn serves(&mut self, group: GroupId, device: DeviceId, request: Request) -> bool {
        let Some(known) = self.known_group(group) else {
            return false;
        };
        if known.seen.contains(&device) {
            return true;
        }
        // Someone who left before this app started still gets the way to the Commit that says so.
        let op = GroupDbOp::Facts {
            to: device,
            skip: 0,
            epoch: 0,
        };
        let reply = self.groups_db(group, op, request).await;
        matches!(reply, Ok(GroupDbReply::Facts { hashes, .. }) if !hashes.is_empty())
    }
    async fn greet(
        &mut self,
        from: DeviceId,
        hello: GroupHello,
        request: Request,
    ) -> Result<Option<GroupHello>, CoreError> {
        // The session may have come up since the last turn.
        self.link_sessions();
        if let Some(mine) = self.hello(hello.group, from) {
            self.told(hello.group, from);
            self.greeted(from, &hello);
            // The answer says what a `Hello` of this device would.
            if let Some(link) = self.link_of(from) {
                link.say.remove(&hello.group);
            }
            return Ok(Some(mine));
        }
        if !self.serves(hello.group, from, request).await {
            return Ok(None);
        }
        // It is no member any more and may not know. The answer says nothing of the group, and
        // makes it pull what it may still have.
        self.end_later(from.peer);
        Ok(Some(GroupHello::out(hello.group)))
    }
    async fn receive_put(
        &mut self,
        from: DeviceId,
        group: GroupId,
        entries: Vec<Vec<u8>>,
        request: Request,
    ) -> Result<GroupReply, CoreError> {
        if self.known_group(group).is_none() || entries.len() > TURN_ENTRIES {
            return Ok(GroupReply::Refused);
        }
        // While this device comes in it takes changes from anyone, as they prove themselves. A
        // stranger is told the same as for a group that is not here.
        let stranger = !self.serves(group, from, request).await;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            let came = entries.iter().map(|entry| Entry::hash(entry));
            self.messages.group.trace.came.extend(came);
        }
        let (mut reply, mut lacks, now) = (GroupReply::Ok, false, Instant::now());
        for entry in entries {
            match self
                .take_entry(group, (from, now), None, entry, request)
                .await
            {
                Ok(waits) => lacks |= waits,
                Err(Fault::Refused) => (reply, lacks) = (GroupReply::Refused, true),
                Err(Fault::Unreadable) => reply = GroupReply::Refused,
                Err(Fault::Mine(_)) if stranger => break,
                Err(Fault::Mine(error)) => return Err(error),
            }
        }
        if lacks {
            self.want_from(from, group, Want::All { facts: true });
        }
        self.group_soon();
        Ok(if stranger { GroupReply::Refused } else { reply })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::account::{InstallationId, Secret32, derive_device};
    use crate::group::card::StateInfo;
    use crate::group::choose::Tip;
    use crate::mailbox::wire::PlainRecord;
    use crate::message::MessageId;
    use crate::mls::identity::{MlsCredential, mls_signer};

    const ASKED: GroupId = crate::message::ConversationId([1; 32]);
    const OTHER: GroupId = crate::message::ConversationId([2; 32]);

    #[test]
    fn many_groups_go_in_several_frames() {
        let mine = |n: u16, accept: usize| {
            let mut group = [0; 32];
            group[..2].copy_from_slice(&n.to_be_bytes());
            MyGroup {
                group: crate::message::ConversationId(group),
                phase: 0,
                accept: vec![1; accept],
            }
        };
        for (groups, accept, frames) in [(300, 560, 4), (600, 0, 2), (90, 560, 1)] {
            let all: Vec<_> = (0..groups).map(|n| mine(n, accept)).collect();
            let sent = in_frames(all.clone());
            assert_eq!(sent.len(), frames, "{groups} of {accept} B");
            for part in &sent {
                let inner = GroupFrame::MyGroups(part.clone()).inner();
                assert!(inner.len() < MAX_FRAME - 1_000, "{}", inner.len());
            }
            assert!(sent.concat() == all);
        }
        // A device that has none says so too: the other one may have some.
        assert!(in_frames(Vec::new()) == [Vec::new()]);
    }

    /// A Commit that another device put in while this one pulled was not asked about.
    #[test]
    fn a_giver_was_asked_only_for_what_waited_then() {
        let (me, from) = (InstallationId([1; 32]), InstallationId([2; 32]));
        let [me, from] = [me, from].map(|installation| DeviceId {
            installation,
            peer: PeerId(installation.0),
        });
        let mut known = Known::new(ASKED, &super::super::tests::member_status(), me);
        known.waits = 7;
        known.pull = Some(Pull {
            number: 1,
            from,
            since: 0,
            facts: true,
            epoch: 0,
            asked: 3,
            whole: false,
            waits: false,
            again: false,
            held: false,
            step: Step::Ask(Ask::Heads { after: None }),
        });
        known.end_pull(false);
        assert_eq!(known.compared[&from], 3);
    }
    #[test]
    fn a_reply_about_another_group_is_no_answer() {
        let device = derive_device(Secret32::from([3; 32])).unwrap();
        let from = MlsCredential::issue(PeerId([4; 32]), &device);
        let state = |group: GroupId| {
            let tip = Tip {
                commits: vec![(0, CommitHash(group.0))],
                leaves: Vec::new(),
            };
            let info = StateInfo::sign(group, &from, tip, &mls_signer(&device));
            GroupReply::StateInfo(Box::new(info.unwrap()))
        };
        let text = |conversation| {
            GroupReply::Plain(Some(PlainRecord {
                conversation,
                sender_peer: PeerId([4; 32]),
                sender_install: InstallationId([3; 32]),
                msg_id: MessageId([5; 16]),
                lamport: 6,
                prev_hash: [7; 32],
                sent_at_ms: 8,
                kind: 1,
                body: "hidden text".into(),
            }))
        };
        let hash = EntryHash([9; 32]);
        let plain = GroupFrame::Plain { group: ASKED, hash };
        let info = GroupFrame::StateInfo { group: ASKED };
        assert!(answers(&info, &state(ASKED)));
        assert!(!answers(&info, &state(OTHER)));
        assert!(answers(&plain, &text(ASKED)));
        assert!(!answers(&plain, &text(OTHER)));
        assert!(answers(&plain, &GroupReply::Plain(None)));
        // Nor is a reply to another question, but anything may be refused.
        assert!(!answers(&info, &GroupReply::Ok));
        assert!(!answers(&info, &text(ASKED)));
        assert!(answers(&info, &GroupReply::Refused));
    }
}

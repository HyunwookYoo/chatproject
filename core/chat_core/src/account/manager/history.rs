//! Handing past conversations to another own device, and taking those of one (M9b).
//!
//! The device that gives offers until it is asked. The one that takes asks for one page at a time, stores
//! it with the place after it, and asks for the next. The rows of `message/history_store` say how far
//! that is. What is kept here holds for a session or for this run, and nothing is lost with it.
//!
//! The requests run in spawned tasks and come back as `Input::Mailbox`, as those of `manager/mailbox.rs`.
//! `poll_history` sends whatever is due. It runs with each poll, and whenever something was said.
use super::mailbox::{MailboxEvent, REQUEST_TIMEOUT, exchange_open, fatal, other_devices};
use super::*;
use crate::account::connection::{Input, Session};
use crate::group::DeviceId;
use crate::history::service::{
    HistoryRequest, HistoryResponse, HistoryRole, HistoryState, HistoryView,
};
use crate::history::wire::{HistoryFrame, HistoryReply};
use crate::history::{
    ASKS_MS, GIVE_DAYS_MS, HistoryAt, HistoryEnd, HistoryId, HistoryPage, OLD_AFTER, OLD_MAX_MS,
    PAGE_LIMIT, PROGRESS_GAP_MS, RETRY_MAX_MS, RETRY_MIN_MS, SYNC_WAIT_MS, UNSENT_GAP_MS,
};
use crate::mailbox::wire::{MailboxFrame, MailboxReply};
use crate::message::ConversationId;
use crate::message::history_store::{
    DONE, FULL, GiveRow, HistoryDbOp, HistoryDbReply, OFFERED, RUNNING, STOPPED, TakeRow,
};
use crate::message::mailbox_store::{MailboxDbOp, MailboxDbReply};
use crate::message::store::{MessageDbOp, MessageDbReply};
use std::collections::{BTreeMap, BTreeSet};
use tokio::time::Instant;

/// So many answers in a row that cannot be read end a take.
const UNREADABLE: u32 = 3;

/// Something that is asked until there is an answer, one question at a time.
#[derive(Default)]
struct Ask {
    out: bool,
    at: u64,
    delay: u64,
}
impl Ask {
    fn is_due(&self, now: u64) -> bool {
        !self.out && now >= self.at
    }
    fn back_off(&mut self, now: u64, most: u64) {
        self.delay = self.delay.saturating_mul(2).clamp(RETRY_MIN_MS, most);
        self.at = now.saturating_add(self.delay);
    }
    fn hurry(&mut self) {
        (self.at, self.delay) = (0, 0);
    }
}

/// A session with another own device.
struct Link {
    conn: usize,
    /// Since when it does not know of all groups of this device.
    untold_since: Option<u64>,
    /// Since when it has something of a group that this device lacks.
    lacking_since: Option<u64>,
    /// Since when the usual pull over this session is not at its end.
    pulling_since: Option<u64>,
    /// Since when the last step waits for this device to be in its groups.
    out_since: Option<u64>,
    /// What this device gives, and what it takes.
    give: Ask,
    take: Ask,
    /// When it last got a page of what this device gives, unless that is `ASKS_MS` ago.
    asked_at: Option<u64>,
    /// That page was the last one before the last step, or one of that step.
    finishes: bool,
    /// Its last answer was a page of what this device takes.
    answers: bool,
    unreadable: u32,
}
impl Link {
    fn new(conn: usize, now: u64) -> Self {
        Self {
            conn,
            untold_since: Some(now),
            lacking_since: Some(now),
            pulling_since: Some(now),
            out_since: None,
            give: Ask::default(),
            take: Ask::default(),
            asked_at: None,
            finishes: false,
            answers: false,
            unreadable: 0,
        }
    }
}

/// Whether something still holds up a hand-over that waits for it `since` then.
fn holds_up(since: Option<u64>, now: u64) -> bool {
    since.is_some_and(|since| now < since.saturating_add(SYNC_WAIT_MS))
}

#[derive(Clone, Default)]
struct Rows {
    gives: Vec<GiveRow>,
    takes: Vec<TakeRow>,
    /// The store is still to be told what `end_quiet` did.
    unwritten: bool,
}
impl Rows {
    /// Ends those that nobody spoke of for `GIVE_DAYS_MS`, whether or not the disk has room for that. A
    /// time ahead of now comes from a clock that was wrong, and would make them last longer.
    fn end_quiet(&mut self, now: u64) {
        let gives = self.gives.iter_mut();
        let gives = gives.map(|g| (&mut g.state, &mut g.asked_at_ms, &mut g.ended_at_ms));
        let takes = self.takes.iter_mut();
        let takes = takes.map(|t| (&mut t.state, &mut t.heard_at_ms, &mut t.ended_at_ms));
        for (state, at_ms, ended_at_ms) in gives.chain(takes) {
            if !is_open(*state) {
                continue;
            }
            if *at_ms > now {
                *at_ms = now;
                self.unwritten = true;
            }
            if at_ms.saturating_add(GIVE_DAYS_MS) < now {
                (*state, *ended_at_ms) = (STOPPED, Some(now));
                self.unwritten = true;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Runtime {
    /// `None`: to be read.
    rows: Option<Rows>,
    /// The lifecycle ticket and the own devices that `rows` is for. The rows of a revoked one go.
    of: (u64, Option<Vec<InstallationId>>),
    links: BTreeMap<InstallationId, Link>,
    /// Answers of `Busy` in a row to an offer.
    busy: BTreeMap<InstallationId, u32>,
    /// How many conversations an offer names.
    conversations: BTreeMap<InstallationId, (HistoryId, u32)>,
    /// The person wants to go on giving to these devices, which were full.
    again: BTreeSet<InstallationId>,
    /// The disk is so full that this cannot be stored of the take from these devices.
    full: BTreeSet<InstallationId>,
    /// The disk of this device, which gives, is too full to answer these devices.
    no_room: BTreeSet<InstallationId>,
    /// When the store is told next what `Rows::end_quiet` did.
    quiet: Ask,
    /// Texts changed since `GiveRow::unsent` was counted.
    pub(super) recount: bool,
    counted_at: Option<Instant>,
    /// The app is in the background.
    pub(super) back: bool,
    shown: Vec<HistoryView>,
    shown_at: Option<Instant>,
    /// Conversations that show something else now, and the revision since which they do.
    changed: BTreeMap<ConversationId, u64>,
    changed_at: Option<Instant>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pauses: BTreeMap<HistoryPoint, oneshot::Sender<oneshot::Sender<()>>>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    fail_store: std::collections::VecDeque<ErrorCode>,
    /// How often an end could not be written, while that is so.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    no_end: Option<u32>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    garble: u32,
    /// The last request of another device.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    last: Option<(iroh::endpoint::Connection, InstallationId, HistoryFrame)>,
}

fn is_due(last: Option<Instant>, gap_ms: u64) -> bool {
    last.is_none_or(|last| last.elapsed() >= Duration::from_millis(gap_ms))
}
fn is_open(state: u8) -> bool {
    matches!(state, OFFERED | RUNNING | FULL)
}
fn going(finishes: bool) -> HistoryState {
    if finishes {
        HistoryState::Finishing
    } else {
        HistoryState::Running
    }
}

impl Runtime {
    /// `None`: there is another session by now.
    fn link(&mut self, device: InstallationId, conn: usize, now: u64) -> Option<&mut Link> {
        let new = || Link::new(conn, now);
        let link = self.links.entry(device).or_insert_with(new);
        (link.conn == conn).then_some(link)
    }
    fn meet(&mut self, sessions: &[Session], now: u64) {
        let of = |s: &Session| (s.grant.installation, s.conn.stable_id());
        self.links
            .retain(|device, link| sessions.iter().any(|s| of(s) == (*device, link.conn)));
        for (device, conn) in sessions.iter().map(of) {
            if let Some(link) = self.link(device, conn, now) {
                let asks = |at: &u64| now < at.saturating_add(ASKS_MS);
                link.asked_at = link.asked_at.filter(asks);
            }
        }
    }
    fn offers(&self, give: &GiveRow) -> bool {
        give.state == OFFERED || give.state == FULL && self.again.contains(&give.to)
    }
    /// Whether it goes on from here as soon as the other device answers.
    fn takes(&self, take: &TakeRow) -> bool {
        matches!(take.state, OFFERED | RUNNING) && !self.full.contains(&take.from)
    }

    fn views(&self, rows: &Rows) -> Vec<HistoryView> {
        let gives = rows.gives.iter().map(|give| HistoryView {
            installation: give.to,
            role: HistoryRole::Give,
            state: match give.state {
                DONE => HistoryState::Done,
                STOPPED => HistoryState::Partial,
                _ if self.no_room.contains(&give.to) => HistoryState::Full,
                RUNNING => match self.links.get(&give.to) {
                    Some(link) if link.asked_at.is_some() => going(link.finishes),
                    _ => HistoryState::Waiting,
                },
                _ if !self.offers(give) => HistoryState::Full,
                _ if self.busy.get(&give.to).is_some_and(|n| *n >= OLD_AFTER) => {
                    HistoryState::Outdated
                }
                _ => HistoryState::Waiting,
            },
            count: give.given,
            total: give.total,
            lost: give.lost,
            ended_at_ms: give.ended_at_ms,
            unsent: give.unsent,
        });
        let takes = rows.takes.iter().map(|take| HistoryView {
            installation: take.from,
            role: HistoryRole::Take,
            state: match take.state {
                DONE => HistoryState::Done,
                STOPPED => HistoryState::Partial,
                _ if !self.takes(take) => HistoryState::Full,
                _ if self.links.get(&take.from).is_some_and(|link| link.answers) => {
                    going(matches!(take.at, Some(HistoryAt::Last { .. })))
                }
                _ => HistoryState::Waiting,
            },
            count: take.got,
            total: take.total,
            lost: take.lost,
            ended_at_ms: take.ended_at_ms,
            unsent: 0,
        });
        gives.chain(takes).collect()
    }
}

// What the app asks

impl Manager {
    pub(super) async fn history_asked(
        &mut self,
        asked: HistoryRequest,
        request: Request,
    ) -> Result<HistoryResponse, CoreError> {
        match asked {
            HistoryRequest::Summary => {
                let now = self.services.clock.wall_ms();
                return match self
                    .history_db(HistoryDbOp::Summary { now }, request)
                    .await?
                {
                    HistoryDbReply::Summary(summary) => Ok(HistoryResponse::Summary(summary)),
                    _ => Err(unavailable(ErrorCode::InvalidMessage)),
                };
            }
            HistoryRequest::Views => {
                self.messages.history.rows = None;
                self.load_history(request).await?;
                let history = &self.messages.history;
                let views = history.rows.as_ref().map(|rows| history.views(rows));
                return Ok(HistoryResponse::Views(views.unwrap_or_default()));
            }
            HistoryRequest::Give(to) => self.give_history(to, request).await?,
            HistoryRequest::Stop(other) => self.stop_history(other, request).await?,
            HistoryRequest::Retry(other) => self.retry_history(other, request).await?,
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            HistoryRequest::Test(test) => {
                let history = &mut self.messages.history;
                match test {
                    HistoryTest::Pause(point, entered) => drop(history.pauses.insert(point, entered)),
                    HistoryTest::FailStore(code) => history.fail_store.push_back(code),
                    HistoryTest::NoEnd(on, answer) => {
                        let tries = history.no_end.unwrap_or_default();
                        history.no_end = on.then_some(tries);
                        let _ = answer.send(tries);
                    }
                    HistoryTest::Garble(pages) => history.garble = pages,
                    HistoryTest::Again(answer) => {
                        let (conn, _, frame) = history.last.clone().expect("a request");
                        let body = MailboxFrame::History(frame).encode();
                        let inner = crate::account::auth::payload(&body, crate::mailbox::KIND)?;
                        let reply = self.receive_mailbox(&conn, &inner, request).await?;
                        let reply = crate::account::auth::payload(&reply, crate::mailbox::KIND)?;
                        let _ = answer.send(MailboxReply::decode(&reply)?);
                    }
                }
                return Ok(HistoryResponse::Done);
            }
        }
        self.poll_history().await;
        Ok(HistoryResponse::Done)
    }

    async fn give_history(&mut self, to: InstallationId, request: Request) -> Result<(), CoreError> {
        if !other_devices(self.local()?).is_some_and(|devices| devices.contains(&to)) {
            return Err(unavailable(ErrorCode::NotAvailable));
        }
        let mut id = HistoryId([0; 16]);
        getrandom::fill(&mut id.0).map_err(|_| unavailable(ErrorCode::NotAvailable))?;
        let now = self.services.clock.wall_ms();
        self.history_db(HistoryDbOp::Give { to, id, now }, request)
            .await?;
        let history = &mut self.messages.history;
        history.busy.remove(&to);
        history.again.remove(&to);
        history.no_room.remove(&to);
        if let Some(link) = history.links.get_mut(&to) {
            link.give.hurry();
            link.asked_at = None;
        }
        Ok(())
    }

    async fn stop_history(
        &mut self,
        other: InstallationId,
        request: Request,
    ) -> Result<(), CoreError> {
        let rows = self.load_history(request).await?.clone();
        let give = rows.gives.iter().find(|give| give.to == other);
        if let Some(give) = give.filter(|give| is_open(give.state)) {
            let now = self.services.clock.wall_ms();
            self.history_db(HistoryDbOp::StopGive { to: other, now }, request)
                .await?;
            self.messages.history.again.remove(&other);
            let sessions = self.own_sessions();
            if let Some(session) = sessions.iter().find(|s| s.grant.installation == other) {
                // If it is lost the next question of the other device gets `Gone`.
                self.ask_history(session, HistoryFrame::Stop { id: give.id }, request);
            }
        }
        let take = rows.takes.iter().find(|take| take.from == other);
        if take.is_some_and(|take| is_open(take.state)) {
            self.end_take(other, HistoryEnd::Stopped, request).await?;
        }
        Ok(())
    }

    async fn retry_history(
        &mut self,
        other: InstallationId,
        request: Request,
    ) -> Result<(), CoreError> {
        let rows = self.load_history(request).await?.clone();
        // The other device asks again by itself.
        self.messages.history.no_room.remove(&other);
        let gives = |give: &GiveRow| give.to == other && give.state == FULL;
        if rows.gives.iter().any(gives) {
            let history = &mut self.messages.history;
            history.again.insert(other);
            if let Some(link) = history.links.get_mut(&other) {
                link.give.hurry();
            }
        }
        let full = self.messages.history.full.contains(&other);
        let takes = |take: &&TakeRow| take.from == other && (take.state == FULL || full);
        if let Some(take) = rows.takes.iter().find(takes) {
            self.offered(other, take.id, take.total, request).await?;
        }
        Ok(())
    }

    /// The app sees all of it in one event, at most every `PROGRESS_GAP_MS` as long as only numbers
    /// change.
    fn show_history(&mut self) {
        let now = Instant::now();
        let history = &mut self.messages.history;
        let Some(rows) = &history.rows else { return };
        let views = history.views(rows);
        let states = |views: &[HistoryView]| -> Vec<_> {
            let states = views.iter().map(|v| (v.installation, v.role, v.state));
            states.collect()
        };
        if views != history.shown
            && (is_due(history.shown_at, PROGRESS_GAP_MS) || states(&views) != states(&history.shown))
        {
            history.shown = views.clone();
            history.shown_at = Some(now);
            self.bus.publish(crate::CoreEvent::HistoryChanged { views });
        }
        if !history.changed.is_empty() && is_due(history.changed_at, PROGRESS_GAP_MS) {
            history.changed_at = Some(now);
            for (conversation, revision) in std::mem::take(&mut history.changed) {
                self.bus.publish(crate::CoreEvent::MessagesChanged {
                    revision,
                    conversation,
                });
            }
        }
    }
}

// The store

impl Manager {
    pub(super) async fn unsent_texts(&mut self) -> Result<u32, CoreError> {
        let request = self.ready()?;
        match self.history_db(HistoryDbOp::Unsent, request).await? {
            HistoryDbReply::Unsent(unsent) => Ok(unsent),
            _ => Err(unavailable(ErrorCode::NotAvailable)),
        }
    }
    /// What changed in the conversations is published by `show_history`.
    async fn history_db(
        &mut self,
        op: HistoryDbOp,
        request: Request,
    ) -> Result<HistoryDbReply, CoreError> {
        let history = &mut self.messages.history;
        if op.writes() {
            // Also after an error: it may have been stored all the same.
            history.rows = None;
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if matches!(
            op,
            HistoryDbOp::Take { .. }
                | HistoryDbOp::EndTake { .. }
                | HistoryDbOp::Page { .. }
        ) && let Some(code) = history.fail_store.pop_front()
        {
            return Err(unavailable(code));
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if matches!(op, HistoryDbOp::Expire { .. } | HistoryDbOp::EndTake { .. })
            && let Some(tries) = &mut history.no_end
        {
            *tries += 1;
            return Err(unavailable(ErrorCode::StorageFull));
        }
        let (reply, events) = self
            .observed_db(MessageDbOp::History(op), request)
            .await?;
        for event in events {
            if let crate::CoreEvent::MessagesChanged {
                revision,
                conversation,
            } = event
            {
                self.messages.history.changed.insert(conversation, revision);
            }
        }
        match reply {
            MessageDbReply::History(reply) => Ok(reply),
            _ => Err(unavailable(ErrorCode::InvalidMessage)),
        }
    }

    /// The rows, without those that are over by now.
    async fn load_history(&mut self, request: Request) -> Result<&Rows, CoreError> {
        if self.messages.history.rows.is_none() {
            let HistoryDbReply::Rows { gives, takes } =
                self.history_db(HistoryDbOp::Rows, request).await?
            else {
                return Err(unavailable(ErrorCode::InvalidMessage));
            };
            let unwritten = false;
            self.messages.history.rows = Some(Rows {
                gives,
                takes,
                unwritten,
            });
        }
        let now = self.services.clock.wall_ms();
        let rows = self.messages.history.rows.get_or_insert_default();
        rows.end_quiet(now);
        Ok(rows)
    }

    async fn offered(
        &mut self,
        from: InstallationId,
        id: HistoryId,
        texts: u64,
        request: Request,
    ) -> Result<(), CoreError> {
        let op = HistoryDbOp::Offered {
            from,
            id,
            texts,
            now: self.services.clock.wall_ms(),
        };
        // The other device offers until it is asked for a page, so the same offer may come after that.
        let takes = self.load_history(request).await?.takes.clone();
        let mut known = takes.iter().filter(|take| (take.from, take.id) == (from, id));
        let goes_on = known.any(|take| self.messages.history.takes(take));
        self.history_db(op, request).await?;
        self.take_changed(from);
        if let Some(link) = self.messages.history.links.get_mut(&from) {
            link.answers &= goes_on;
        }
        Ok(())
    }
    async fn end_take(
        &mut self,
        from: InstallationId,
        end: HistoryEnd,
        request: Request,
    ) -> Result<(), CoreError> {
        let now = self.services.clock.wall_ms();
        self.history_db(HistoryDbOp::EndTake { from, end, now }, request)
            .await?;
        self.take_changed(from);
        Ok(())
    }
    fn take_changed(&mut self, from: InstallationId) {
        let history = &mut self.messages.history;
        history.full.remove(&from);
        if let Some(link) = history.links.get_mut(&from) {
            link.take.hurry();
            link.unreadable = 0;
        }
    }
}

// What is due

impl Manager {
    pub(super) async fn poll_history(&mut self) {
        let Ok(request) = self.ready() else { return };
        let mailbox = &self.messages.mailbox;
        if mailbox.halted() || mailbox.held() {
            return;
        }
        let of = (request.ticket, mailbox.devices.clone());
        let now = self.schedule_now();
        let sessions = self.own_sessions();
        let history = &mut self.messages.history;
        if history.of != of {
            history.of = of;
            history.rows = None;
        }
        history.meet(&sessions, now);
        for session in &sessions {
            self.look_at_groups(session.grant.installation, now);
        }
        let Ok(rows) = self.write_quiet(now, request).await else {
            return;
        };
        for give in &rows.gives {
            self.offer_history(give, &sessions, now, request).await;
        }
        // One take after the other: the one that gets pages, or else the one that began first of those
        // that can go on now.
        let history = &self.messages.history;
        let mut asks = history.links.values().any(|link| link.take.out);
        let gets = |from| history.links.get(from).is_some_and(|link| link.answers);
        let mut takes = rows.takes.iter();
        let runs = takes.find(|take| history.takes(take) && gets(&take.from));
        for take in &rows.takes {
            let waits = asks || runs.is_some_and(|runs| runs.from != take.from);
            asks |= self.go_on(take, waits, &sessions, now, request).await;
        }
        let history = &mut self.messages.history;
        if !history.back {
            let gives = rows.gives.iter();
            let gives = gives.filter(|give| give.state == RUNNING || history.offers(give));
            let takes = rows.takes.iter().filter(|take| history.takes(take));
            for device in gives.map(|give| give.to).chain(takes.map(|take| take.from)) {
                if !history.links.contains_key(&device) {
                    self.messages.mailbox.look_for(device);
                }
            }
        }
        self.count_unsent(request).await;
        self.show_history();
    }

    /// The rows. If what is over cannot be written, the others go on all the same.
    async fn write_quiet(&mut self, now: u64, request: Request) -> Result<Rows, CoreError> {
        let unwritten = self.load_history(request).await?.unwritten;
        if unwritten && self.messages.history.quiet.is_due(now) {
            let op = HistoryDbOp::Expire {
                now: self.services.clock.wall_ms(),
            };
            let written = self.history_db(op, request).await;
            let quiet = &mut self.messages.history.quiet;
            match written {
                Ok(_) => quiet.hurry(),
                Err(_) => quiet.back_off(now, RETRY_MAX_MS),
            }
        }
        Ok(self.load_history(request).await?.clone())
    }

    /// The person may clear this device by `GiveRow::unsent`, so it follows what they write and what
    /// arrives, also when the hand-over is over.
    async fn count_unsent(&mut self, request: Request) {
        let history = &self.messages.history;
        let gives = history.rows.as_ref().is_some_and(|rows| !rows.gives.is_empty());
        if !gives || !history.recount || !is_due(history.counted_at, UNSENT_GAP_MS) {
            return;
        }
        let Ok(HistoryDbReply::Unsent(unsent)) =
            self.history_db(HistoryDbOp::Unsent, request).await
        else {
            return;
        };
        let history = &mut self.messages.history;
        (history.recount, history.counted_at) = (false, Some(Instant::now()));
        for give in history.rows.iter_mut().flat_map(|rows| &mut rows.gives) {
            give.unsent = unsent;
        }
    }

    async fn offer_history(
        &mut self,
        give: &GiveRow,
        sessions: &[Session],
        now: u64,
        request: Request,
    ) {
        let (to, id) = (give.to, give.id);
        let history = &self.messages.history;
        let is_due = |link: &Link| link.give.is_due(now) && !holds_up(link.untold_since, now);
        if !history.offers(give) || !history.links.get(&to).is_some_and(is_due) {
            return;
        }
        let known = history.conversations.get(&to).filter(|known| known.0 == id);
        let conversations = match known {
            Some((_, conversations)) => *conversations,
            None => {
                let now = self.services.clock.wall_ms();
                let summary = self.history_db(HistoryDbOp::Summary { now }, request);
                let Ok(HistoryDbReply::Summary(summary)) = summary.await else {
                    return;
                };
                summary.direct.saturating_add(summary.groups)
            }
        };
        let history = &mut self.messages.history;
        history.conversations.insert(to, (id, conversations));
        if let Some(session) = sessions.iter().find(|s| s.grant.installation == to)
            && let Some(link) = history.links.get_mut(&to)
        {
            link.give.out = true;
            let offer = HistoryFrame::Offer {
                id,
                texts: give.total,
                conversations,
            };
            self.ask_history(session, offer, request);
        }
    }

    /// A group that a device hears of from a page first counts as one that the person is out of, so it is
    /// told the groups before it gets a page, and has what the other one knows of them before it asks.
    fn look_at_groups(&mut self, with: InstallationId, now: u64) {
        let Ok(peer) = self.local().map(|local| local.keys.peer_id()) else {
            return;
        };
        let device = DeviceId {
            installation: with,
            peer,
        };
        let (told, has) = (self.told_groups(&device), self.has_groups_of(&device));
        if let Some(link) = self.messages.history.links.get_mut(&with) {
            let since = |before: Option<u64>| before.or(Some(now));
            link.untold_since = since(link.untold_since).filter(|_| !told);
            link.lacking_since = since(link.lacking_since).filter(|_| !has);
        }
    }

    /// Asks for the next page, unless this one waits for another device, or says how it ended. Returns
    /// whether it asked.
    async fn go_on(
        &mut self,
        take: &TakeRow,
        waits: bool,
        sessions: &[Session],
        now: u64,
        request: Request,
    ) -> bool {
        let (from, id, got) = (take.from, take.id, take.got);
        // What somebody writes before this device is in the group does not come to it. The pages that are
        // asked for after that have it.
        let is_out =
            take.at == Some(HistoryAt::Last { after: 0 }) && !self.is_in_its_groups();
        let history = &mut self.messages.history;
        let link = history.links.get_mut(&from);
        let Some(link) = link.filter(|link| link.take.is_due(now)) else {
            return false;
        };
        link.out_since = is_out.then(|| link.out_since.unwrap_or(now));
        let holds_up = [link.pulling_since, link.lacking_since, link.out_since]
            .into_iter()
            .any(|since| holds_up(since, now));
        let goes_on = history.takes(take);
        let frame = match take.at {
            Some(at) if goes_on => {
                if waits || holds_up {
                    return false;
                }
                HistoryFrame::Req { id, at, got }
            }
            _ => {
                if history.full.contains(&from) {
                    self.take_is_full(from, request).await;
                } else if take.told {
                    return false;
                }
                HistoryFrame::Done {
                    id,
                    end: match take.state {
                        DONE => HistoryEnd::Done,
                        STOPPED => HistoryEnd::Stopped,
                        _ => HistoryEnd::Full,
                    },
                    got,
                    skipped: take.lost,
                }
            }
        };
        let link = self.messages.history.links.get_mut(&from);
        if let Some(session) = sessions.iter().find(|s| s.grant.installation == from)
            && let Some(link) = link
        {
            link.take.out = true;
            self.ask_history(session, frame, request);
        }
        goes_on
    }

    /// Keeps in mind what the disk has no room for.
    async fn take_is_full(&mut self, from: InstallationId, request: Request) {
        if self
            .end_take(from, HistoryEnd::Full, request)
            .await
            .is_err()
        {
            self.messages.history.full.insert(from);
        }
    }

    fn ask_history(&mut self, session: &Session, frame: HistoryFrame, request: Request) {
        let (session, ticket) = (session.clone(), request.ticket);
        let send = self.auth.send.clone();
        let body = MailboxFrame::History(frame.clone()).encode();
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let (stored, sent, came, garbled) = {
            let history = &mut self.messages.history;
            let asks = matches!(frame, HistoryFrame::Req { .. });
            let stored = match &frame {
                HistoryFrame::Req { at, .. } if *at == (HistoryAt::Heads { after: None }) => None,
                HistoryFrame::Req { at, .. } => {
                    let texts = *at == (HistoryAt::Texts { before: None });
                    let heads = texts.then(|| history.pauses.remove(&HistoryPoint::AfterHeads));
                    let heads = heads.flatten();
                    heads.or_else(|| history.pauses.remove(&HistoryPoint::AfterStore))
                }
                HistoryFrame::Done { .. } => history.pauses.remove(&HistoryPoint::AfterStore),
                _ => None,
            };
            let sent = asks.then(|| history.pauses.remove(&HistoryPoint::BeforeAnswer));
            let came = asks.then(|| history.pauses.remove(&HistoryPoint::BeforeStore));
            let garbled = asks && history.garble > 0;
            history.garble -= u32::from(garbled);
            (stored, sent.flatten(), came.flatten(), garbled)
        };
        tokio::spawn(async move {
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            held(stored).await;
            let limit = match frame {
                HistoryFrame::Req { .. } => PAGE_LIMIT,
                _ => REQUEST_TIMEOUT,
            };
            let work = async {
                #[cfg(all(feature = "test-hooks", debug_assertions))]
                held(sent).await;
                exchange_open(&session, &body).await
            };
            let answer = tokio::time::timeout(limit, work).await;
            let answer = answer.unwrap_or(Err(ErrorCode::NetworkTimeout));
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            held(came).await;
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            let answer = answer.and_then(|answer| match garbled {
                true => Err(ErrorCode::InvalidMessage),
                false => Ok(answer),
            });
            let event = MailboxEvent::history(ticket, &session, frame, answer);
            let _ = send.send(Input::Mailbox(event)).await;
        });
    }
}

// What the other device says

impl Manager {
    /// The usual pull from `from` got to the end of its log.
    pub(super) fn history_pulled(&mut self, from: InstallationId, conn: usize) {
        let now = self.schedule_now();
        if let Some(link) = self.messages.history.link(from, conn, now) {
            link.pulling_since = None;
        }
    }

    /// A request of another own device (`mailbox_peer`).
    pub(super) async fn history_frame(
        &mut self,
        conn: &iroh::endpoint::Connection,
        from: InstallationId,
        frame: HistoryFrame,
        request: Request,
    ) -> Result<MailboxReply, CoreError> {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.messages.history.last = Some((conn.clone(), from, frame.clone()));
        }
        let reply = match self.history_reply(conn, from, frame, request).await {
            Err(error) if fatal(&error) => return Err(error),
            Err(_) => MailboxReply::History(HistoryReply::Later),
            Ok(reply) => reply,
        };
        self.poll_history().await;
        Ok(reply)
    }

    async fn history_reply(
        &mut self,
        conn: &iroh::endpoint::Connection,
        from: InstallationId,
        frame: HistoryFrame,
        request: Request,
    ) -> Result<MailboxReply, CoreError> {
        let gone = Ok(MailboxReply::History(HistoryReply::Gone));
        let now = self.services.clock.wall_ms();
        // Again right before anything is read or written for it.
        if self.mailbox_peer(conn) != Some(from) {
            return Ok(MailboxReply::Refused);
        }
        match frame {
            HistoryFrame::Offer { id, texts, .. } => {
                self.offered(from, id, texts, request).await?;
            }
            HistoryFrame::Req { id, at, got } => {
                let rows = self.messages.history.rows.take();
                let to = from;
                let op = HistoryDbOp::Page {
                    to,
                    id,
                    at,
                    got,
                    now,
                };
                let reply = self.history_db(op, request).await;
                if reply.as_ref().is_err_and(|e| e.code == ErrorCode::StorageFull) {
                    self.messages.history.no_room.insert(to);
                }
                let HistoryDbReply::Page(page) = reply? else {
                    return gone;
                };
                let (at_ms, id) = (self.schedule_now(), conn.stable_id());
                let history = &mut self.messages.history;
                // As the store has it now, so that not each page reads the rows again.
                history.rows = rows;
                let gives = history.rows.iter_mut().flat_map(|rows| &mut rows.gives);
                for give in gives.filter(|give| give.to == to) {
                    (give.state, give.asked_at_ms) = (RUNNING, now);
                    give.given = give.given.max(got);
                }
                history.again.remove(&to);
                history.busy.remove(&to);
                history.no_room.remove(&to);
                history.link(to, id, at_ms);
                self.look_at_groups(to, at_ms);
                let link = self.messages.history.link(to, id, at_ms);
                let Some(link) = link.filter(|link| !holds_up(link.untold_since, at_ms)) else {
                    return Ok(MailboxReply::History(HistoryReply::Later));
                };
                link.asked_at = Some(at_ms);
                let last = |at: &HistoryAt| matches!(at, HistoryAt::Last { .. });
                link.finishes = last(&at) || page.next.as_ref().is_some_and(last);
                return Ok(MailboxReply::History(HistoryReply::Page(page)));
            }
            HistoryFrame::Done {
                id,
                end,
                got,
                skipped,
            } => {
                let op = HistoryDbOp::GiveEnded {
                    to: from,
                    id,
                    end,
                    got,
                    skipped,
                    now,
                };
                if self.history_db(op, request).await? == HistoryDbReply::Gone {
                    return gone;
                }
                self.messages.history.again.remove(&from);
            }
            HistoryFrame::Stop { id } => {
                let takes = &self.load_history(request).await?.takes;
                let is_it = |take: &TakeRow| take.from == from && take.id == id;
                if takes.iter().any(|take| is_it(take) && is_open(take.state)) {
                    self.end_take(from, HistoryEnd::Stopped, request).await?;
                    self.history_db(HistoryDbOp::TakeTold { from, id }, request)
                        .await?;
                }
            }
        }
        Ok(MailboxReply::Ok)
    }

    /// `answer` is what `from` says to `asked`.
    pub(super) async fn history_answered(
        &mut self,
        ticket: u64,
        (from, conn): (InstallationId, usize),
        asked: HistoryFrame,
        answer: Result<MailboxReply, ErrorCode>,
    ) {
        let links = &mut self.messages.history.links;
        let Some(link) = links.get_mut(&from).filter(|link| link.conn == conn) else {
            return;
        };
        match asked {
            HistoryFrame::Offer { .. } => link.give.out = false,
            HistoryFrame::Stop { .. } => return,
            _ => link.take.out = false,
        }
        // It may have been revoked while the answer was on its way.
        let mut sessions = self.own_sessions().into_iter();
        if !sessions.any(|session| session.conn.stable_id() == conn) {
            return;
        }
        let Some(request) = self.ready().ok().filter(|r| r.ticket == ticket) else {
            return;
        };
        match asked {
            HistoryFrame::Offer { .. } => self.offer_answered(from, answer),
            HistoryFrame::Req { id, at, .. } => {
                self.page_answered(from, (id, at), answer, request).await;
            }
            HistoryFrame::Done { id, .. } => self.done_answered(from, id, answer, request).await,
            HistoryFrame::Stop { .. } => {}
        }
        self.poll_history().await;
    }

    /// Offered again in any case, until the other device asks for a page.
    fn offer_answered(&mut self, to: InstallationId, answer: Result<MailboxReply, ErrorCode>) {
        let now = self.schedule_now();
        let history = &mut self.messages.history;
        let busy = history.busy.entry(to).or_default();
        match answer {
            Ok(MailboxReply::Busy) => *busy = busy.saturating_add(1),
            Ok(MailboxReply::Ok | MailboxReply::History(HistoryReply::Later)) => *busy = 0,
            _ => {}
        }
        let most = match *busy {
            OLD_AFTER.. => OLD_MAX_MS,
            _ => RETRY_MAX_MS,
        };
        if let Some(link) = history.links.get_mut(&to) {
            link.give.back_off(now, most);
        }
    }

    async fn page_answered(
        &mut self,
        from: InstallationId,
        (id, at): (HistoryId, HistoryAt),
        answer: Result<MailboxReply, ErrorCode>,
        request: Request,
    ) {
        let now = self.schedule_now();
        if self.load_history(request).await.is_err() {
            return;
        }
        // The store cannot tell for which place a page is.
        let is_open = |take: &TakeRow| {
            let is_it = (take.from, take.id, take.at) == (from, id, Some(at));
            is_it && self.messages.history.takes(take)
        };
        let rows = self.messages.history.rows.as_ref();
        if !rows.is_some_and(|rows| rows.takes.iter().any(is_open)) {
            return;
        }
        let Some(link) = self.messages.history.links.get_mut(&from) else {
            return;
        };
        let result = match answer {
            Ok(MailboxReply::History(HistoryReply::Page(page))) => {
                link.unreadable = 0;
                self.take_page(from, id, page, request).await
            }
            Ok(MailboxReply::History(HistoryReply::Gone)) => {
                match self.end_take(from, HistoryEnd::Stopped, request).await {
                    // Whoever says so knows it.
                    Ok(()) => self
                        .history_db(HistoryDbOp::TakeTold { from, id }, request)
                        .await
                        .map(|_| ()),
                    failed => failed,
                }
            }
            Ok(
                MailboxReply::Busy
                | MailboxReply::Refused
                | MailboxReply::History(HistoryReply::Later),
            ) => Err(unavailable(ErrorCode::Busy)),
            Ok(_) | Err(ErrorCode::InvalidMessage) => {
                link.unreadable += 1;
                match link.unreadable {
                    UNREADABLE.. => self.end_take(from, HistoryEnd::Stopped, request).await,
                    _ => Err(unavailable(ErrorCode::InvalidMessage)),
                }
            }
            Err(code) => Err(unavailable(code)),
        };
        if let Some(link) = self.messages.history.links.get_mut(&from) {
            link.answers = result.is_ok();
            if result.is_err() {
                link.take.back_off(now, RETRY_MAX_MS);
            }
        }
    }

    async fn take_page(
        &mut self,
        from: InstallationId,
        id: HistoryId,
        page: HistoryPage,
        request: Request,
    ) -> Result<(), CoreError> {
        let op = HistoryDbOp::Take {
            from,
            id,
            page: Box::new(page),
            now: self.services.clock.wall_ms(),
        };
        let alerts = match self.history_db(op, request).await {
            Ok(HistoryDbReply::Took { alerts, .. }) => alerts,
            Ok(_) => false,
            Err(error) if error.code == ErrorCode::StorageFull => {
                self.take_is_full(from, request).await;
                return Ok(());
            }
            // The same page would come again.
            Err(error) if error.code == ErrorCode::InvalidMessage => {
                return self.end_take(from, HistoryEnd::Stopped, request).await;
            }
            Err(error) => return Err(error),
        };
        self.take_changed(from);
        if alerts {
            let op = MailboxDbOp::TakeNotify {
                holder: Some(from),
                running: Vec::new(),
                read: Vec::new(),
            };
            // After a failure the next pull from that device tells, or the next start.
            if let Ok(MailboxDbReply::Notify(items)) = self.mailbox_db(op, request).await {
                self.publish_notify(items);
            }
        }
        Ok(())
    }

    async fn done_answered(
        &mut self,
        from: InstallationId,
        id: HistoryId,
        answer: Result<MailboxReply, ErrorCode>,
        request: Request,
    ) {
        let heard = match answer {
            // It does not know of it any more.
            Ok(MailboxReply::Ok | MailboxReply::History(HistoryReply::Gone)) => {
                let told = self.history_db(HistoryDbOp::TakeTold { from, id }, request);
                matches!(told.await, Ok(HistoryDbReply::Done))
            }
            _ => false,
        };
        let now = self.schedule_now();
        if let Some(link) = self.messages.history.links.get_mut(&from)
            && !heard
        {
            link.take.back_off(now, RETRY_MAX_MS);
        }
    }
}

#[cfg(all(feature = "test-hooks", debug_assertions))]
async fn held(at: Option<oneshot::Sender<oneshot::Sender<()>>>) {
    if let Some(entered) = at {
        let (release, wait) = oneshot::channel();
        let _ = entered.send(release);
        let _ = wait.await;
    }
}

/// Where a hand-over can be held on the device that takes.
#[cfg(all(feature = "test-hooks", debug_assertions))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HistoryPoint {
    /// It asked for a page, and the answer takes long.
    BeforeAnswer,
    /// A page came.
    BeforeStore,
    /// A page is stored, and what follows is not sent yet.
    AfterStore,
    /// The same, once all heads are here.
    AfterHeads,
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
pub(crate) enum HistoryTest {
    Pause(HistoryPoint, oneshot::Sender<oneshot::Sender<()>>),
    FailStore(ErrorCode),
    NoEnd(bool, oneshot::Sender<u32>),
    Garble(u32),
    Again(oneshot::Sender<MailboxReply>),
}
#[cfg(all(feature = "test-hooks", debug_assertions))]
impl AccountHandle {
    async fn history_test(&self, test: HistoryTest) -> Result<(), CoreError> {
        use crate::message::service::MessageRequest;
        let request = MessageRequest::History(HistoryRequest::Test(test));
        self.message(request).await.map(|_| ())
    }
    /// Holds the hand-over that this core takes when it is there next, until the sender that the
    /// receiver gets is dropped.
    pub async fn history_test_pause(
        &self,
        point: HistoryPoint,
    ) -> Result<oneshot::Receiver<oneshot::Sender<()>>, CoreError> {
        let (entered, waiting) = oneshot::channel();
        self.history_test(HistoryTest::Pause(point, entered))
            .await?;
        Ok(waiting)
    }
    /// The next write about a page or an end fails so. Each call is for one more.
    pub async fn history_test_fail_store(&self, code: ErrorCode) -> Result<(), CoreError> {
        self.history_test(HistoryTest::FailStore(code)).await
    }
    /// What this core answers if the last request of another device comes once more, over the same
    /// connection.
    pub async fn history_test_again(&self) -> Result<MailboxReply, CoreError> {
        let (answer, reply) = oneshot::channel();
        self.history_test(HistoryTest::Again(answer)).await?;
        Ok(reply.await.expect("a reply"))
    }
    /// While `on`, the disk has no room for the end of a hand-over. Returns how often it was tried.
    pub async fn history_test_no_end(&self, on: bool) -> Result<u32, CoreError> {
        let (answer, tries) = oneshot::channel();
        self.history_test(HistoryTest::NoEnd(on, answer)).await?;
        Ok(tries.await.expect("a number"))
    }
    /// The next answers that bring pages cannot be read.
    pub async fn history_test_garble(&self, pages: u32) -> Result<(), CoreError> {
        self.history_test(HistoryTest::Garble(pages)).await
    }
}

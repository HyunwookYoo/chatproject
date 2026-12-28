//! Fetching from this device's queues (spec 6.4), never two runs at once:
//!
//! * A run starts at a network start, when a push's fetch or a full sync asks, at a new address,
//!   and every `FETCH_EVERY_MS` (the M4 back-off after a failed request), but not while the
//!   server refuses requests (`Runtime::quiet_until`); its first step looks whether the network
//!   is on and asks nothing while it is off.
//! * Each round is one `RECV` (at most `MAX_ITEMS` items a request) for every `Active` queue the
//!   server took and every `Retiring` one, after what the run read of each (its `last_seq` at
//!   first); queues the last answer had no room for (`limited`) come first. The run keeps the
//!   server it began with, so its `ACK`s go where its `RECV`s went.
//! * An entry is a frame as its sender writes it to a device directly, with that sender named
//!   (`queue::QueueEntry`), sealed with the queue's sender key (one that does not open with it
//!   never will, and is taken as nothing), and is taken as that frame is taken directly or from
//!   an own device's log: an application message opened (from the peer account or another device of
//!   mine), a `Commit` or `Welcome` applied (`Via::Queue`), one transaction each, `processed_ct`
//!   dropping what came another way. At most `PAGE_MAX_ENTRIES` of 1:1 conversations are taken a
//!   turn; the rest at the next polls, with nothing downloaded again.
//! * An application message of an epoch or group this device does not have yet, or a `Commit`
//!   ahead of one it lacks, is held: tried again in the run once a `Commit` or `Welcome` of its
//!   conversation is taken, and never acknowledged by this device, so the next run reads it
//!   again. The server drops it when it expires (`ENTRY_TTL_MS`); a direct sender keeps such a
//!   frame the same way. What comes after it is still taken.
//! * An `ACK` goes for each queue's entries up to the first held one, or one that could not be
//!   stored. Only once the server took it does `last_seq` move, so what was stored and not
//!   acknowledged (a lost `ACK`, a crash) comes again and is taken once. A queue that gave
//!   entries past what was read, or `limited`, is asked again in the next round; a run ends
//!   when none did. Entries that hold no frame of the queue's conversation are taken as
//!   nothing, so they never hold a queue up.
//! * Groups never hold up a 1:1 conversation. Their queues are asked last, and their entries are
//!   taken when no 1:1 entry is left, one item of each queue in turn. That is work of the groups'
//!   turns (`Manager::take_entries`), which are short and come after everything else, so an item with
//!   many entries takes several of them. Meanwhile what is done with is
//!   acknowledged, and the queues with nothing left here are asked again when there may be more
//!   or a fetch is asked for. Which group comes first is another one in each run.
//! * A group's queue that was read to its end says who is in the group only if nothing can be missing
//!   (`Read::is_whole`, M9 spec 9.1). That is stored for each such queue.
//! * `gone`: an `Active` queue goes `Retiring` with no withdrawal and the reconcile makes a
//!   fresh one; a `Retiring` one is dropped.
//! * The texts a run stored are notified when it ends, every end, in one event (marked when
//!   stored, so a run that dies first is notified by the next one, or after a start, as a
//!   pull's are). If there are entries of groups left when the 1:1 queues have no more, those of
//!   1:1 conversations are notified then, in one event, and what a fetch that is asked for
//!   meanwhile brings in one of its own.

use super::*;
use std::hash::{BuildHasher, RandomState};
use crate::group::DeviceId;
use crate::group::wire::GroupFrame;
use crate::message::group_store::queue::MAX_PARCEL;

/// How often this device fetches from its queues while its network is on (spec 6.4).
const FETCH_EVERY_MS: u64 = 300_000;

/// Fetching from this device's queues (spec 6.4).
#[derive(Default)]
pub(super) struct Fetch {
    /// A fetch was asked for (a new address, a push's fetch, a full sync): the next poll starts
    /// one, or the next after the run on its way.
    asked: bool,
    /// The network starts seen: a new one asks for a fetch.
    starts: u64,
    /// The run on its way.
    run: Option<FetchRun>,
    /// The next fetch while nothing asks for one: `FETCH_EVERY_MS`, or the back-off.
    next: Backoff,
    /// Queues an answer had no room for (`limited`): asked first in the next `RECV`.
    first: Vec<QueueId>,
}

/// The request of a run that is on its way: a round is a `RECV`, its entries taken (so many each
/// poll, so other work goes on between), then an `ACK` for what was taken.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Asking,
    Acking,
}
/// After this many turns with entries of groups, what was taken is acknowledged although there is
/// more, so an app that is open for seconds gets on.
const ACK_TURNS: usize = 32;

/// One fetch, from its first `RECV` until it ends.
struct FetchRun {
    /// The account's request it runs under: a lock in between ends it.
    ticket: u64,
    /// The server it asks, kept for the whole run: its `ACK`s go where its `RECV`s went.
    server: Server,
    /// `None`: it takes entries.
    step: Option<Step>,
    /// This round's queues, as the store had them when it began.
    queues: Vec<Fetchable>,
    /// What this run read of each queue.
    read: Vec<(QueueId, Read)>,
    /// Entries of 1:1 conversations not taken yet, in order.
    untaken: VecDeque<Untaken>,
    /// Those of groups, for each queue. The first one has its turn.
    groups: VecDeque<(QueueId, VecDeque<Entry>)>,
    /// The item of one of them that is being taken.
    parcel: Option<Parcel>,
    /// Turns that took some of them since the last `ACK`.
    turns: usize,
    /// Orders the queues of groups.
    order: RandomState,
    /// Something of a 1:1 conversation was taken since the last notification.
    told: bool,
    /// Conversations where a `Commit` or `Welcome` was taken since their held entries were
    /// last tried.
    moved: Vec<ConversationId>,
    /// Asked again next round: it gave entries past what was read (there may be more), or
    /// `limited`.
    more: Vec<QueueId>,
    /// The last answer had nothing new, and whether nothing can be missing from such a queue.
    ended: Vec<(QueueId, bool)>,
    /// When the last `RECV` was signed (wall time).
    asked_at: u64,
    /// Unknown at the server.
    gone: Vec<QueueId>,
    /// A request failed, or an entry or the cursors could not be stored: no next round, and
    /// the next run after the back-off.
    failed: bool,
}

/// One entry to take, from queue `queue`; `again`: a held one, tried once more.
struct Untaken {
    queue: QueueId,
    entry: Entry,
    again: bool,
}

/// What is left of an item of a group's queue, and who put it in.
struct Parcel {
    queue: QueueId,
    seq: u64,
    group: ConversationId,
    from: DeviceId,
    left: VecDeque<Vec<u8>>,
}

/// What a run read of one queue.
struct Read {
    /// The seq read up to: the next round asks after it.
    since: u64,
    /// The cursor the server took an `ACK` for, and the last one it was sent.
    acked: u64,
    tried: u64,
    /// Each entry read, in seq order, and whether it is held (not taken yet).
    seqs: Vec<(u64, bool)>,
    /// The held entries: tried again once a `Commit` or `Welcome` of their conversation is
    /// taken. Never acknowledged by this device: the next run reads them again, and the
    /// server drops them when they expire (`ENTRY_TTL_MS`).
    held: Vec<Entry>,
    /// An entry could not be stored: nothing after it is read in this run.
    stopped: bool,
    /// What was read of the queue before this run and in it.
    whole: Whole,
}

impl Read {
    fn new(last_seq: u64, whole: Whole) -> Self {
        Self {
            since: last_seq,
            acked: last_seq,
            tried: last_seq,
            seqs: Vec::new(),
            held: Vec::new(),
            stopped: false,
            whole,
        }
    }

    /// The seq every entry up to which is taken: what an `ACK` may cover.
    fn upto(&self) -> u64 {
        self.seqs
            .iter()
            .take_while(|(_, held)| !held)
            .last()
            .map_or(self.acked, |(seq, _)| *seq)
    }

    /// Whether the queue holds nothing any more that this run has read.
    fn is_empty(&self) -> bool {
        self.acked == self.since
    }
    /// Whether this device has everything that was put into the queue, if that ends at `now`. It had
    /// everything the last time, or a member's device gave all it has since (`met`), and nothing was refused
    /// because the queue was full.
    fn is_whole(&self, now: u64, met: bool) -> bool {
        (met || self.whole.at.is_some_and(|at| holds_all(at, now)))
            && self.is_empty()
            && self.whole.taken < MAX_UNACKED as u64
    }

    /// Notes what entry `seq` came to: read now, or a held one tried again.
    fn record(&mut self, seq: u64, held: bool) {
        match self.seqs.binary_search_by_key(&seq, |(s, _)| *s) {
            Ok(at) => self.seqs[at].1 = held,
            Err(at) => {
                self.seqs.insert(at, (seq, held));
                self.whole.taken += 1;
            }
        }
        self.since = self.since.max(seq);
    }
}

impl FetchRun {
    fn has_untaken(&self) -> bool {
        !self.untaken.is_empty() || self.has_groups()
    }
    /// Whether entries of groups' queues are left.
    fn has_groups(&self) -> bool {
        !self.groups.is_empty() || self.parcel.is_some()
    }
    /// Whether entries of this group's queue are left.
    fn has(&self, queue: &QueueId) -> bool {
        let parcel = self.parcel.as_ref().map(|parcel| &parcel.queue);
        parcel == Some(queue) || self.groups.iter().any(|(id, _)| id == queue)
    }
    /// The next entry of a 1:1 conversation.
    fn next(&mut self) -> Option<Untaken> {
        if self.untaken.is_empty() {
            let moved = std::mem::take(&mut self.moved);
            for (id, read) in &mut self.read {
                let of = self.queues.iter().find(|q| q.id == *id);
                if read.stopped || !of.is_some_and(|q| moved.contains(&q.conversation)) {
                    continue;
                }
                self.untaken.extend(read.held.drain(..).map(|entry| Untaken {
                    queue: *id,
                    entry,
                    again: true,
                }));
            }
        }
        self.untaken.pop_front()
    }
    /// The next item of a group's queue, and that queue.
    fn next_of_groups(&mut self) -> Option<(QueueId, Entry)> {
        let (queue, mut entries) = self.groups.pop_front()?;
        let entry = entries.pop_front()?;
        if !entries.is_empty() {
            self.groups.push_back((queue, entries));
        }
        Some((queue, entry))
    }
    /// What was read of a queue. An item that could not be stored ends that queue in this run.
    fn took(&mut self, queue: &QueueId, seq: u64, took: bool) {
        if let Some((_, read)) = self.read.iter_mut().find(|(id, _)| id == queue) {
            if took {
                read.record(seq, false);
            } else {
                read.stopped = true;
                self.failed = true;
            }
        }
    }
}

/// What one entry came to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Took {
    /// Done with: stored, applied, already here, or nothing this device can ever use.
    Taken,
    /// A `Commit` or `Welcome`, done with: entries it may let open are tried again.
    Moved,
    /// Not yet: an application message of an epoch or group this device does not have, or a
    /// `Commit` ahead of one it lacks. A direct sender keeps such a frame and sends it again
    /// later; here it stays in the queue.
    Held,
    /// It could not be stored now: the run stops reading that queue, and tries again later.
    Failed,
}

/// Whether the server still has at `now` what came at `at`. It drops what is older than `ENTRY_TTL_MS`. It
/// answers only a `RECV` whose time is right to `TS_SKEW_MS`, so the time of an end is wrong by no more.
pub(in crate::account::manager) fn holds_all(at: u64, now: u64) -> bool {
    let passed = now.checked_sub(at);
    passed.is_some_and(|passed| passed < ENTRY_TTL_MS - 2 * TS_SKEW_MS)
}

/// Whether all queues of a group ended, the old one and the new one, and nothing can be missing from any.
/// That says something only while others put entries into one of them.
fn all_ended(
    queues: &[Fetchable],
    ended: &[(QueueId, bool)],
    group: ConversationId,
) -> Option<bool> {
    let mut of = queues.iter().filter(|q| q.conversation == group);
    let active = of.clone().any(|queue| queue.active);
    of.try_fold(active, |whole, queue| {
        let ended = ended.iter().find(|(id, _)| *id == queue.id)?;
        Some(whole && ended.1)
    })
}

/// Where a queue stands in a round. One answer holds only so much, so groups come last, and each of them
/// is the first one in some runs.
fn turn(queue: &Fetchable, limited: &[QueueId], order: &RandomState) -> (bool, bool, Option<u64>) {
    let order = queue.group.then(|| order.hash_one(queue.id));
    (queue.group, !limited.contains(&queue.id), order)
}

/// A `RECV` of `queue` after `since_seq`, signed by its recipient key at `ts`.
fn recv_item(queue: &Fetchable, since_seq: u64, ts: u64) -> RecvItem {
    let signed = Signed::Recv { since_seq };
    RecvItem {
        queue_id: b64(&queue.id),
        since_seq,
        ts,
        sig: b64(&sign(
            &queue.recipient_secret,
            &signing_bytes(&signed, &queue.id, ts),
        )),
    }
}

/// An `ACK` of `queue`'s entries up to `upto_seq`.
fn ack_item(queue: &Fetchable, upto_seq: u64, ts: u64) -> AckItem {
    let signed = Signed::Ack { upto_seq };
    AckItem {
        queue_id: b64(&queue.id),
        upto_seq,
        ts,
        sig: b64(&sign(
            &queue.recipient_secret,
            &signing_bytes(&signed, &queue.id, ts),
        )),
    }
}

/// What a queue entry holds, if it was sealed for the queue whose sender key is `sender_secret`.
fn open_entry(entry: &Entry, sender_secret: &[u8; 32]) -> Option<QueueEntry> {
    let bytes = queue_wire::decode_ct(&entry.ct).ok()?;
    QueueEntry::open(&bytes, sender_secret).ok()
}

/// The kind 17 frame an opened entry holds (the frame as its sender writes it to a device
/// directly), and the device it names as its sender, if the frame is one of the queue's
/// `conversation`. Anything else is no frame for it.
fn entry_frame(held: QueueEntry, conversation: ConversationId) -> Option<(Origin, MlsFrame)> {
    let frame = MlsFrame::decode(&auth::payload(&held.frame, 17).ok()?).ok()?;
    let id = match &frame {
        MlsFrame::App { conversation, .. }
        | MlsFrame::GroupQuery { conversation }
        | MlsFrame::JoinRequest { conversation, .. }
        | MlsFrame::Commit { conversation, .. }
        | MlsFrame::Welcome { conversation, .. } => *conversation,
        MlsFrame::KeyPackageRequest | MlsFrame::ContactIntro { .. } | MlsFrame::GroupsQuery => {
            return None;
        }
    };
    let from = Origin {
        peer: held.sender_peer,
        installation: held.sender_install,
    };
    (id == conversation).then_some((from, frame))
}

/// The entries of the kind 19 frame that an opened entry holds, if it is a `Put` of `group` and no
/// longer than this app makes one for a queue.
fn group_entries(held: QueueEntry, group: ConversationId) -> Option<Vec<Vec<u8>>> {
    match GroupFrame::decode(&auth::payload(&held.frame, 19).ok()?).ok()? {
        GroupFrame::Put { group: of, entries } if of == group && entries.len() <= MAX_PARCEL => {
            Some(entries)
        }
        _ => None,
    }
}

impl Runtime {
    /// See `queue_fetch_soon`.
    pub(in crate::account::manager) fn fetch_soon(&mut self) {
        self.fetch.asked = true;
    }
    /// Whether the groups' turns have entries to take. Those of 1:1 conversations come first.
    pub(in crate::account::manager) fn has_group_entries(&self, ticket: u64) -> bool {
        let run = self.fetch.run.as_ref().filter(|run| run.ticket == ticket);
        run.is_some_and(|run| run.untaken.is_empty() && run.has_groups())
    }
    /// See `group_queue_gone`.
    pub(in crate::account::manager) fn queue_gone(&mut self, group: ConversationId) {
        let queues = self.fetch.run.iter_mut().flat_map(|run| &mut run.queues);
        for queue in queues.filter(|queue| queue.conversation == group) {
            queue.active = false;
        }
    }
}
impl Manager {
    /// A push's fetch, a full sync or a member that gave everything asks for a fetch: the next poll starts
    /// one.
    pub(in crate::account::manager) fn queue_fetch_soon(&mut self) {
        self.messages.queue.fetch_soon();
    }

    /// Whether a fetch run is on its way: the texts it stores are notified when it ends.
    pub(in crate::account::manager) fn queue_fetching(&self) -> bool {
        self.messages.queue.fetch.run.is_some()
    }

    /// Takes the next entries of the run on its way; or starts a fetch when one was asked for,
    /// the network started again, or it is time.
    pub(super) async fn queue_fetch_poll(&mut self, request: Request) {
        let starts = self.shared.network.starts();
        if self.messages.queue.fetch.starts != starts {
            self.messages.queue.fetch.starts = starts;
            self.messages.queue.fetch.asked = true;
            self.group_queues_unread();
        }
        let now = self.schedule_now();
        let quiet = self.queue_quiet();
        let queue = &mut self.messages.queue;
        let fetch = &mut queue.fetch;
        match fetch.run.as_ref().map(|run| (run.ticket == request.ticket, run.has_untaken())) {
            Some((true, true)) => return self.queue_take_some(request).await,
            Some((true, false)) => return,
            // The account was locked meanwhile: fetched again from the start.
            Some((false, _)) => {
                fetch.run = None;
                fetch.asked = true;
            }
            None => {}
        }
        let Some(server) = queue.server.clone() else {
            return;
        };
        if quiet || !(fetch.asked || now >= fetch.next.at) {
            return;
        }
        fetch.asked = false;
        fetch.run = Some(FetchRun {
            ticket: request.ticket,
            server,
            step: None,
            queues: Vec::new(),
            read: Vec::new(),
            untaken: VecDeque::new(),
            groups: VecDeque::new(),
            parcel: None,
            turns: 0,
            order: RandomState::new(),
            told: false,
            moved: Vec::new(),
            more: Vec::new(),
            ended: Vec::new(),
            asked_at: 0,
            gone: Vec::new(),
            failed: false,
        });
        self.queue_fetch_round(true, request).await;
    }

    /// A round of the run: one `RECV` for every queue to ask (after the `first` round only
    /// those in `more`, or all if a fetch was asked for meanwhile), but none that has entries left
    /// here; those of groups last, `limited` ones first, each after what this run read of it, sent
    /// in a spawned task. With nothing to ask (no queue, or the mode "never") the run ends with no
    /// request. The first round looks whether the network is on first.
    async fn queue_fetch_round(&mut self, first: bool, request: Request) {
        let (mode, queues) = match self.queue_db(QueueDbOp::Fetchable, request).await {
            Ok(QueueDbReply::Fetchable { mode, queues }) => (mode, queues),
            _ => return self.queue_fetch_end(true, request).await,
        };
        let wall = self.services.clock.wall_ms();
        let fetch = &mut self.messages.queue.fetch;
        let Some(run) = fetch.run.as_mut() else {
            return;
        };
        let all = first || run.has_untaken() && std::mem::take(&mut fetch.asked);
        let mut ask: Vec<&Fetchable> = queues
            .iter()
            .filter(|q| (all || run.more.contains(&q.id)) && !run.has(&q.id))
            .collect();
        let mut more = std::mem::take(&mut run.more);
        more.retain(|id| run.has(id));
        run.more = more;
        if mode == QueueMode::Never || ask.is_empty() && !run.has_untaken() {
            return self.queue_fetch_end(false, request).await;
        }
        if ask.is_empty() {
            return;
        }
        ask.sort_by_key(|q| turn(q, &fetch.first, &run.order));
        let items: Vec<(QueueId, RecvItem)> = ask
            .iter()
            .map(|q| {
                let since = run
                    .read
                    .iter()
                    .find(|(id, _)| *id == q.id)
                    .map_or(q.last_seq, |(_, read)| read.since);
                (q.id, recv_item(q, since, wall))
            })
            .collect();
        run.queues = queues;
        run.asked_at = wall;
        run.step = Some(Step::Asking);
        let server = run.server.clone();
        let network = first.then(|| self.shared.network.clone());
        let mailbox = self.auth.send.clone();
        let ticket = request.ticket;
        tokio::spawn(async move {
            if let Some(network) = network {
                let on = matches!(
                    network.execute(NetworkOp::Info).await,
                    Ok(NetworkReply::Info(info))
                        if matches!(info.state, NetworkState::Online | NetworkState::Starting)
                );
                if !on {
                    let _ = mailbox
                        .send(Input::Queue(QueueEvent::Received {
                            ticket,
                            answers: Vec::new(),
                            failed: false,
                            refused: false,
                            offline: true,
                        }))
                        .await;
                    return;
                }
            }
            let client = server.client.clone();
            let (answers, failure) = run_batches(batches(items), |items| client.recv(items)).await;
            let _ = mailbox
                .send(Input::Queue(QueueEvent::Received {
                    ticket,
                    answers,
                    failed: failure.is_some(),
                    refused: failure.is_some_and(|f| f.refused()),
                    offline: false,
                }))
                .await;
        });
    }

    /// The server of the run on its way refused a request.
    pub(super) fn queue_fetch_refused(&mut self) {
        let url = self.messages.queue.fetch.run.as_ref().map(|run| run.server.url.clone());
        if let Some(url) = url {
            self.queue_refused(&url);
        }
    }

    /// The request of the run on its way, when `ticket` and `step` are its own (an answer of
    /// a run that is no more is dropped) and the account is still that request's: the account
    /// was locked meanwhile otherwise, and it is fetched again once it is not.
    fn queue_fetch_resume(&mut self, ticket: u64, step: Step) -> Option<Request> {
        let fetch = &mut self.messages.queue.fetch;
        if !fetch
            .run
            .as_ref()
            .is_some_and(|run| run.ticket == ticket && run.step == Some(step))
        {
            return None;
        }
        let request = self.ready().ok().filter(|r| r.ticket == ticket);
        if request.is_none() {
            let fetch = &mut self.messages.queue.fetch;
            fetch.run = None;
            fetch.asked = true;
        }
        request
    }

    /// A round's `RECV` answers: the entries past what was read are kept to be taken.
    pub(super) async fn queue_received(
        &mut self,
        ticket: u64,
        answers: Vec<(QueueId, ItemResult)>,
        failed: bool,
        offline: bool,
    ) {
        let Some(request) = self.queue_fetch_resume(ticket, Step::Asking) else {
            return;
        };
        if offline {
            return self.queue_fetch_end(false, request).await;
        }
        let (met, wall) = (self.group_queues_met(), self.services.clock.wall_ms());
        let fetch = &mut self.messages.queue.fetch;
        let Some(run) = fetch.run.as_mut() else {
            return;
        };
        run.failed |= failed;
        let answered: Vec<QueueId> = answers.iter().map(|(id, _)| *id).collect();
        let mut limited = Vec::new();
        let mut read_any = false;
        run.ended.retain(|(id, _)| !answered.contains(id));
        for (id, result) in answers {
            match result {
                ItemResult::Entries { entries } => {
                    let Some(queue) = run.queues.iter().find(|q| q.id == id) else {
                        continue;
                    };
                    let at = match run.read.iter().position(|(q, _)| *q == id) {
                        Some(at) => at,
                        None => {
                            run.read.push((id, Read::new(queue.last_seq, queue.whole)));
                            run.read.len() - 1
                        }
                    };
                    let since = run.read[at].1.since;
                    // What is at or below what was read is not followed back.
                    let mut new = entries.into_iter().filter(|e| e.seq > since).peekable();
                    if new.peek().is_some() {
                        read_any = true;
                        run.more.push(id);
                    } else {
                        let met = met.get(&queue.conversation).is_some_and(|met| {
                            // It may have been after this was asked.
                            *met >= queue.created_at_ms && holds_all(*met, wall)
                        });
                        run.ended.push((id, run.read[at].1.is_whole(run.asked_at, met)));
                    }
                    if queue.group {
                        let new: VecDeque<_> = new.collect();
                        run.groups.extend((!new.is_empty()).then_some((id, new)));
                        continue;
                    }
                    run.untaken.extend(new.map(|entry| Untaken {
                        queue: id,
                        entry,
                        again: false,
                    }));
                }
                ItemResult::Limited => {
                    limited.push(id);
                    run.more.push(id);
                }
                ItemResult::Gone => {
                    run.ended.push((id, false));
                    run.gone.push(id);
                }
                // `bad`: asked again at the next fetch.
                _ => {}
            }
        }
        // A round that read nothing new asks nothing more (`limited` for every queue it asked
        // is no answer the server gives: the first item of a request always has room).
        if !read_any {
            run.more.retain(|id| !answered.contains(id));
        }
        run.step = None;
        fetch.first.retain(|id| !answered.contains(id));
        fetch.first.extend(limited);
        let now = run.asked_at;
        let asked = run.queues.iter().filter(|q| q.group && answered.contains(&q.id));
        let (mut read, mut unread) = (Vec::new(), Vec::new());
        let (mut wholes, mut ended) = (Vec::new(), Vec::new());
        for queue in asked {
            if let Some(whole) = all_ended(&run.queues, &run.ended, queue.conversation) {
                read.push((queue.conversation, whole));
            }
            if run.has(&queue.id) {
                unread.push(queue.conversation);
            } else if let Some((_, read)) = run.read.iter_mut().find(|(id, _)| *id == queue.id)
                && let Some((_, whole)) = run.ended.iter().find(|(id, _)| *id == queue.id)
                && read.is_empty()
            {
                let at = whole.then_some(now);
                read.whole = Whole { at, taken: 0 };
                wholes.push((queue.id, read.whole));
                ended.push(queue.conversation);
            }
        }
        self.queue_store_whole(wholes, request).await;
        for group in ended {
            self.group_queue_ended(group);
        }
        for group in unread {
            self.group_queue_unread(group);
        }
        for (group, whole) in read {
            self.group_queue_read(group, whole.then_some(now), request).await;
        }
        self.queue_take_some(request).await;
        self.group_soon();
    }

    /// Stores what is known of these queues of groups.
    async fn queue_store_whole(&mut self, queues: Vec<(QueueId, Whole)>, request: Request) {
        if queues.is_empty() {
            return;
        }
        let stored = self.queue_db(QueueDbOp::Whole(queues), request).await;
        if let Some(run) = self.messages.queue.fetch.run.as_mut() {
            run.failed |= stored.is_err();
        }
    }

    /// Takes at most `PAGE_MAX_ENTRIES` entries, one transaction each, so the actor does other work
    /// between (the next ones at the next poll): those of 1:1 conversations, then the held ones of a
    /// conversation a `Commit` or `Welcome` was taken in. Then it goes on with a request, if one is due.
    async fn queue_take_some(&mut self, request: Request) {
        let mut taken = 0;
        while taken < PAGE_MAX_ENTRIES {
            let Some(run) = self.messages.queue.fetch.run.as_mut() else {
                return;
            };
            let Some(Untaken {
                queue: id,
                entry,
                again,
            }) = run.next()
            else {
                break;
            };
            let Some((conversation, sender_secret)) = run
                .queues
                .iter()
                .find(|q| q.id == id)
                .map(|q| (q.conversation, q.sender_secret.clone()))
            else {
                continue;
            };
            let Some((_, read)) = run.read.iter().find(|(q, _)| *q == id) else {
                continue;
            };
            if read.stopped || (!again && entry.seq <= read.since) {
                continue;
            }
            run.told = true;
            taken += 1;
            let took = self
                .queue_entry(conversation, &sender_secret, &entry, request)
                .await;
            let Some(run) = self.messages.queue.fetch.run.as_mut() else {
                return;
            };
            let Some((_, read)) = run.read.iter_mut().find(|(q, _)| *q == id) else {
                continue;
            };
            match took {
                Took::Failed => {
                    read.stopped = true;
                    run.failed = true;
                }
                Took::Held => {
                    read.record(entry.seq, true);
                    read.held.push(entry);
                }
                Took::Taken => read.record(entry.seq, false),
                Took::Moved => {
                    read.record(entry.seq, false);
                    if !run.moved.contains(&conversation) {
                        run.moved.push(conversation);
                    }
                }
            }
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if taken > 0 {
            self.shared.queue.took(taken);
        }
        self.queue_fetch_next(request).await;
    }
    /// Takes at most so many entries of groups, one transaction each, also from the middle of an item.
    /// Says how many. Then it goes on with a request, if one is due.
    pub(in crate::account::manager) async fn queue_take_groups(
        &mut self,
        most: usize,
        request: Request,
    ) -> usize {
        let mut taken = 0;
        while taken < most && self.messages.queue.has_group_entries(request.ticket) {
            let Some(run) = self.messages.queue.fetch.run.as_mut() else {
                break;
            };
            let Some(mut parcel) = run.parcel.take() else {
                taken += usize::from(self.queue_open_parcel());
                continue;
            };
            let entry = parcel.left.pop_front();
            let stored = match entry {
                Some(entry) => {
                    taken += 1;
                    self.group_from_queue(parcel.group, parcel.from, entry, request)
                        .await
                }
                None => true,
            };
            let Some(run) = self.messages.queue.fetch.run.as_mut() else {
                break;
            };
            if stored && !parcel.left.is_empty() {
                run.parcel = Some(parcel);
            } else {
                run.took(&parcel.queue, parcel.seq, stored);
            }
        }
        if taken == 0 {
            return 0;
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        self.shared.queue.took(taken);
        if let Some(run) = self.messages.queue.fetch.run.as_mut() {
            run.turns += 1;
        }
        self.queue_fetch_next(request).await;
        taken
    }
    /// Opens the next item of a group's queue: a `Put` of that group, as over a session (M9 spec 9.3). Says
    /// whether it held nothing to take, which is work as well.
    fn queue_open_parcel(&mut self) -> bool {
        let me = self.local().ok().map(|local| local.device.installation_id());
        let Some(run) = self.messages.queue.fetch.run.as_mut() else {
            return false;
        };
        let Some((id, entry)) = run.next_of_groups() else {
            return false;
        };
        let Some(queue) = run.queues.iter().find(|q| q.id == id) else {
            return false;
        };
        let read = run.read.iter().find(|(q, _)| *q == id);
        if read.is_none_or(|(_, read)| read.stopped || entry.seq <= read.since) {
            return false;
        }
        let held = open_entry(&entry, &queue.sender_secret);
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if held.is_none() {
            self.shared.queue.unopened();
        }
        let parcel = held.and_then(|held| {
            let from = DeviceId {
                peer: held.sender_peer,
                installation: held.sender_install,
            };
            Some(Parcel {
                queue: id,
                seq: entry.seq,
                group: queue.conversation,
                from,
                left: group_entries(held, queue.conversation)?.into(),
            })
        });
        run.parcel = parcel.filter(|p| !p.left.is_empty() && Some(p.from.installation) != me);
        if run.parcel.is_none() {
            run.took(&id, entry.seq, true);
        }
        run.parcel.is_none()
    }

    /// The next request of the run, if none is on its way: once no 1:1 entry is left the `ACK` for
    /// what was taken, then a round for the queues with nothing left here. While there are entries of
    /// groups the `ACK` goes when a queue is done with or after some turns, and the person hears of
    /// the 1:1 texts once those queues have no more.
    async fn queue_fetch_next(&mut self, request: Request) {
        let Some(run) = self.messages.queue.fetch.run.as_mut() else {
            return;
        };
        if run.step.is_some() || !run.untaken.is_empty() {
            return;
        }
        let left = run.has_untaken();
        let mut grown = run.read.iter().filter(|(_, read)| read.upto() > read.tried);
        let ack = if left && run.turns < ACK_TURNS {
            grown.any(|(id, _)| !run.has(id))
        } else {
            grown.next().is_some()
        };
        let mut one_to_one = run.queues.iter().filter(|q| !q.group);
        let more = !run.failed && one_to_one.any(|q| run.more.contains(&q.id));
        if left && !more && std::mem::take(&mut run.told) {
            self.notify_fetched(request).await;
        }
        if ack {
            return self.queue_fetch_ack(request).await;
        }
        self.queue_fetch_settle(Vec::new(), request).await;
        let Some(run) = self.messages.queue.fetch.run.as_ref() else {
            return;
        };
        let more = run.more.iter().any(|id| !run.has(id)) || left && self.messages.queue.fetch.asked;
        if !run.failed && more {
            self.queue_fetch_round(false, request).await;
        } else if !left {
            self.queue_fetch_end(run.failed, request).await;
        }
    }

    /// Takes one entry as the frame it holds is taken when its sender sends it directly
    /// (`receive_mls`) or it comes from an own device's log (`pull_entry`): an application
    /// message is opened (from the conversation's peer account, or another device of mine), a
    /// `Commit` or `Welcome` applied; what needs an answer over a session is no frame for a
    /// queue. What it came to decides whether the entry may be acknowledged (`Took`).
    async fn queue_entry(
        &mut self,
        conversation: ConversationId,
        sender_secret: &[u8; 32],
        entry: &Entry,
        request: Request,
    ) -> Took {
        // Not sealed for this queue: it never opens, so it holds nothing up.
        let Some(held) = open_entry(entry, sender_secret) else {
            #[cfg(all(feature = "test-hooks", debug_assertions))]
            self.shared.queue.unopened();
            return Took::Taken;
        };
        let Some((from, frame)) = entry_frame(held, conversation) else {
            return Took::Taken;
        };
        let Ok(local) = self.local() else {
            return Took::Failed;
        };
        // Ruling 1: a frame this device sent is in its own state already.
        if from.installation == local.device.installation_id() {
            return Took::Taken;
        }
        let result = match frame {
            MlsFrame::App { ciphertext, .. } => self
                .open_received(
                    from.peer,
                    None,
                    conversation,
                    ciphertext,
                    &Via::Queue,
                    request,
                )
                .await
                .map(|received| match received.reply {
                    // Of an epoch or a group a Commit or Welcome still has to bring. This device
                    // has no group then (epoch 0): with one, the other group may never come.
                    Some(
                        MlsReply::DecryptFailed { class: CLASS_FUTURE_EPOCH, .. }
                        | MlsReply::DecryptFailed { class: CLASS_NO_GROUP, epoch: 0 },
                    ) => Took::Held,
                    _ => Took::Taken,
                }),
            frame @ MlsFrame::Commit { .. } => self
                .mls_request(from, frame, &Via::Queue, request)
                .await
                .map(|reply| match reply {
                    // A Commit before it is missing here, or it cannot be applied now: a
                    // direct sender sends it again (`delivery_outcome`).
                    MlsReply::DecryptFailed {
                        class: CLASS_FUTURE_EPOCH,
                        ..
                    }
                    | MlsReply::Busy => Took::Held,
                    _ => Took::Moved,
                }),
            // Not joined now (`Busy`) when no first-Commit hash was learned from its sender,
            // which only a session can ask: as from a log, the sender's own delivery of it is
            // joined instead.
            frame @ MlsFrame::Welcome { .. } => self
                .mls_request(from, frame, &Via::Queue, request)
                .await
                .map(|_| Took::Moved),
            _ => Ok(Took::Taken),
        };
        match result {
            Ok(took) => took,
            // An entry that can never be taken does not hold the queue up.
            Err(error) if error.code == ErrorCode::InvalidMessage => Took::Taken,
            Err(_) => Took::Failed,
        }
    }

    /// An `ACK`, in a spawned task, for each queue whose taken prefix grew.
    async fn queue_fetch_ack(&mut self, request: Request) {
        let wall = self.services.clock.wall_ms();
        let Some(run) = self.messages.queue.fetch.run.as_mut() else {
            return;
        };
        let items: Vec<(QueueId, AckItem)> = run
            .read
            .iter_mut()
            .filter_map(|(id, read)| {
                let upto = read.upto();
                let queue = run.queues.iter().find(|q| q.id == *id)?;
                let grown = upto > read.tried;
                read.tried = upto;
                grown.then(|| (*id, ack_item(queue, upto, wall)))
            })
            .collect();
        run.turns = 0;
        run.step = Some(Step::Acking);
        let server = run.server.clone();
        // Before the server drops them, so that it is known how many there were if the app ends then.
        let of_groups = run.queues.iter().filter(|q| q.group);
        let of_groups = of_groups.filter(|q| items.iter().any(|(id, _)| *id == q.id));
        let wholes = of_groups.filter_map(|q| {
            let (_, read) = run.read.iter().find(|(id, _)| *id == q.id)?;
            Some((q.id, read.whole))
        });
        let wholes = wholes.collect();
        self.queue_store_whole(wholes, request).await;
        let mailbox = self.auth.send.clone();
        let ticket = request.ticket;
        tokio::spawn(async move {
            let client = server.client.clone();
            let (answers, failure) = run_batches(batches(items), |items| client.ack(items)).await;
            let _ = mailbox
                .send(Input::Queue(QueueEvent::Acked {
                    ticket,
                    answers,
                    failed: failure.is_some(),
                    refused: failure.is_some_and(|f| f.refused()),
                }))
                .await;
        });
    }

    /// A round's `ACK` answers: the cursors of what the server took move.
    pub(super) async fn queue_acked(
        &mut self,
        ticket: u64,
        answers: Vec<(QueueId, ItemResult)>,
        failed: bool,
    ) {
        let Some(request) = self.queue_fetch_resume(ticket, Step::Acking) else {
            return;
        };
        let Some(run) = self.messages.queue.fetch.run.as_mut() else {
            return;
        };
        run.failed |= failed;
        run.step = None;
        let mut acked = Vec::new();
        for (id, result) in answers {
            let read = run.read.iter_mut().find(|(q, _)| *q == id);
            match (result, read) {
                (ItemResult::Ok, Some((_, read))) => {
                    read.acked = read.tried;
                    acked.push((id, read.acked));
                }
                (ItemResult::Gone, _) => run.gone.push(id),
                // Not taken (`bad`): its entries come again at the next fetch, not now.
                _ => run.more.retain(|q| *q != id),
            }
        }
        self.queue_fetch_settle(acked, request).await;
        self.queue_fetch_next(request).await;
    }

    /// Stores what the answers said: the cursors the server took, the queues it lost.
    async fn queue_fetch_settle(&mut self, acked: Vec<(QueueId, u64)>, request: Request) {
        let Some(run) = self.messages.queue.fetch.run.as_mut() else {
            return;
        };
        let gone = std::mem::take(&mut run.gone);
        run.more.retain(|id| !gone.contains(id));
        let stored = if acked.is_empty() && gone.is_empty() {
            true
        } else {
            let op = QueueDbOp::Fetched {
                acked,
                gone,
                wall: self.services.clock.wall_ms(),
            };
            match self.queue_db(op, request).await {
                // Their conversations get fresh queues from the reconcile.
                Ok(QueueDbReply::Fetched { replaced }) => {
                    self.messages.queue.due |= replaced > 0;
                    true
                }
                _ => false,
            }
        };
        let Some(run) = self.messages.queue.fetch.run.as_mut() else {
            return;
        };
        run.failed |= !stored;
    }

    /// The run is over: the next one in `FETCH_EVERY_MS`, or after the back-off when it
    /// `failed`. What a run stored is notified at its end, every end: marks a run that died
    /// after its `ACK` left (a lock) go out with the next one.
    async fn queue_fetch_end(&mut self, failed: bool, request: Request) {
        let now = self.schedule_now();
        let fetch = &mut self.messages.queue.fetch;
        fetch.run = None;
        if failed {
            fetch.next.fail(now);
        } else {
            fetch.next.ok(now, FETCH_EVERY_MS);
        }
        self.notify_fetched(request).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 1_800_000_000_000;

    fn conv(n: u8) -> ConversationId {
        ConversationId([n; 32])
    }

    #[test]
    fn recv_and_ack_items_verify_under_the_recipient_key() {
        let queue = Fetchable {
            id: [4; 32],
            conversation: conv(1),
            recipient_secret: Zeroizing::new([5; 32]),
            sender_secret: Zeroizing::new([2; 32]),
            last_seq: 77,
            created_at_ms: 0,
            active: true,
            whole: Whole::default(),
            group: false,
        };
        let sig = |s: &str| -> [u8; 64] {
            BASE64URL_NOPAD
                .decode(s.as_bytes())
                .unwrap()
                .try_into()
                .unwrap()
        };
        let public = public_key(&[5; 32]);
        let recv = recv_item(&queue, 77, T);
        assert_eq!(recv.since_seq, 77);
        let signed = Signed::Recv { since_seq: 77 };
        assert!(queue_wire::verify(
            &public,
            &signing_bytes(&signed, &queue.id, T),
            &sig(&recv.sig)
        ));
        let ack = ack_item(&queue, 90, T);
        assert_eq!(ack.upto_seq, 90);
        let signed = Signed::Ack { upto_seq: 90 };
        assert!(queue_wire::verify(
            &public,
            &signing_bytes(&signed, &queue.id, T),
            &sig(&ack.sig)
        ));
    }

    /// The queue of a group says who is in only if everything that was put into it since the last end was
    /// read now, or a member's device gave everything it has.
    #[test]
    fn nothing_is_missing_from_a_queue_that_was_read_a_day_ago_and_had_room() {
        const DAY: u64 = ENTRY_TTL_MS;
        let read = |at, taken, entries| {
            let mut read = Read::new(9, Whole { at, taken });
            (0..entries).for_each(|n| read.record(10 + n, false));
            read.acked = read.since;
            read
        };
        assert!(read(Some(T), 0, 255).is_whole(T + DAY / 2, false));
        assert!(!read(None, 0, 0).is_whole(T, false));
        // Some of them were taken before the app ended the last time.
        assert!(!read(Some(T), 0, 256).is_whole(T, false));
        assert!(read(Some(T), 200, 55).is_whole(T, false));
        assert!(!read(Some(T), 200, 56).is_whole(T, false));
        // The server did not take the last `ACK`, so these still take up room.
        let mut left = read(Some(T), 0, 2);
        left.acked = 10;
        assert!(!left.is_whole(T, true));
        for at in [None, Some(T - DAY), Some(T + 1)] {
            assert!(!read(at, 0, 3).is_whole(T, false));
            assert!(read(at, 0, 3).is_whole(T, true));
            assert!(!read(at, 0, 256).is_whole(T, true));
        }

        // The clock may have been wrong by ten minutes both times, and still be good for the server.
        assert!(holds_all(T, T) && holds_all(T, T + DAY - 1_200_001));
        assert!(!holds_all(T, T + DAY - 1_200_000));
        assert!(!holds_all(T, T - 1) && !holds_all(T, 0) && !holds_all(0, u64::MAX));
    }

    #[test]
    fn a_group_is_read_when_its_old_queue_and_its_new_one_are() {
        let queue = |n: u8, of| Fetchable {
            id: [n; 32],
            conversation: conv(of),
            recipient_secret: Zeroizing::new([5; 32]),
            sender_secret: Zeroizing::new([2; 32]),
            last_seq: 0,
            created_at_ms: 0,
            active: true,
            whole: Whole::default(),
            group: true,
        };
        let mut queues = [queue(1, 1), queue(2, 1), queue(3, 2)];
        let ended = |queues: &[Fetchable], ended: &[(u8, bool)]| {
            let ended: Vec<_> = ended.iter().map(|(n, whole)| ([*n; 32], *whole)).collect();
            all_ended(queues, &ended, conv(1))
        };
        // The old one goes.
        queues[0].active = false;
        assert_eq!(ended(&queues, &[(1, true), (3, true)]), None);
        assert_eq!(ended(&queues, &[(1, true), (2, true), (3, false)]), Some(true));
        assert_eq!(ended(&queues, &[(1, true), (2, false)]), Some(false));
        assert_eq!(ended(&queues, &[(1, false), (2, true)]), Some(false));
        // Nobody writes into either of them.
        queues[1].active = false;
        assert_eq!(ended(&queues, &[(1, true), (2, true)]), Some(false));
    }

    #[test]
    fn each_group_is_asked_first_in_some_runs_and_never_before_a_one_to_one_conversation() {
        let queue = |n: u8, group| Fetchable {
            id: [n; 32],
            conversation: conv(n),
            recipient_secret: Zeroizing::new([5; 32]),
            sender_secret: Zeroizing::new([2; 32]),
            last_seq: 0,
            created_at_ms: 0,
            active: true,
            whole: Whole::default(),
            group,
        };
        let mut queues = [queue(1, true), queue(2, true), queue(3, true), queue(9, false)];
        let mut firsts = BTreeSet::new();
        for _ in 0..200 {
            let order = RandomState::new();
            queues.sort_by_key(|q| turn(q, &[], &order));
            assert_eq!(queues[0].id, [9; 32]);
            firsts.insert(queues[1].id);
            // One that the last answer had no room for is before the others of its kind.
            queues.sort_by_key(|q| turn(q, &[[2; 32]], &order));
            assert_eq!((queues[0].id, queues[1].id), ([9; 32], [2; 32]));
        }
        assert_eq!(firsts.len(), 3);
    }

    /// An entry holds a kind 17 frame of the queue's conversation, as its sender writes it to a
    /// device, and the sender it names, sealed with the queue's sender key; anything else is no
    /// frame.
    #[test]
    fn an_entry_holds_a_sealed_frame_of_its_conversation_or_nothing() {
        const SECRET: [u8; 32] = [6; 32];
        let entry = |body: &[u8]| Entry {
            seq: 1,
            ct: b64(body),
            ts: T,
        };
        let held = |frame: Vec<u8>| QueueEntry {
            sender_peer: PeerId([7; 32]),
            sender_install: InstallationId([8; 32]),
            frame,
        };
        let frame_of =
            |sealed: &[u8]| entry_frame(open_entry(&entry(sealed), &SECRET).unwrap(), conv(1));
        let app = |conversation| MlsFrame::App {
            conversation,
            ciphertext: vec![9; 40],
        };
        let commit = MlsFrame::Commit {
            conversation: conv(1),
            epoch: 3,
            commit: vec![5; 40],
        };
        for frame in [app(conv(1)), commit] {
            let (from, got) = frame_of(&held(frame.encode().to_vec()).seal(&SECRET)).unwrap();
            assert!(got == frame);
            assert_eq!((from.peer, from.installation), (PeerId([7; 32]), InstallationId([8; 32])));
        }
        // Another conversation's, no conversation, the bare inner body: opened, no frame.
        assert!(frame_of(&held(app(conv(2)).encode().to_vec()).seal(&SECRET)).is_none());
        let request = held(MlsFrame::KeyPackageRequest.encode().to_vec());
        assert!(frame_of(&request.seal(&SECRET)).is_none());
        assert!(frame_of(&held(app(conv(1)).inner().to_vec()).seal(&SECRET)).is_none());
        // Sealed for another queue, not sealed, not base64: never opens.
        let other = held(app(conv(1)).encode().to_vec()).seal(&[7; 32]);
        assert!(open_entry(&entry(&other), &SECRET).is_none());
        assert!(open_entry(&entry(&app(conv(1)).encode()), &SECRET).is_none());
        assert!(open_entry(&entry(b"not a frame"), &SECRET).is_none());
        let bad = Entry {
            seq: 1,
            ct: "*".into(),
            ts: T,
        };
        assert!(open_entry(&bad, &SECRET).is_none());
    }

    /// What an `ACK` may cover: every entry up to it taken, none held.
    #[test]
    fn ack_covers_the_taken_prefix_only() {
        let mut read = Read::new(10, Whole::default());
        assert_eq!(read.upto(), 10);
        read.record(11, false);
        read.record(12, true);
        read.record(13, false);
        assert_eq!((read.upto(), read.since), (11, 13));
        // The held one taken once more: the prefix runs on to the last one read.
        read.record(12, false);
        assert_eq!(read.upto(), 13);
        read.record(14, true);
        assert_eq!(read.upto(), 13);
    }
}

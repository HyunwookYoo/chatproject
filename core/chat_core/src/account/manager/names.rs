//! What this person calls a contact, the same on every device of the account (spec 2026-12-31).
//!
//! A device sends another own device what it calls its contacts, and is told of those that are
//! called something else there since (`contacts::outranks`). So one request makes the two alike. All
//! contacts go over a new session, and after that those whose name or contact is new here. An answer
//! never causes a request to the device that gave it.
//!
//! The requests run in spawned tasks and come back as `Input::Mailbox`, as those of
//! `manager/mailbox.rs`.
use super::mailbox::{MailboxEvent, exchange, fatal};
use super::*;
use crate::account::connection::{Input, Session};
use crate::account::contacts::{Contact, is_name, outranks};
use crate::mailbox::wire::{ContactName, MailboxFrame, MailboxReply, PAGE_NAMES};
use std::collections::{BTreeMap, BTreeSet};

/// A request that was not taken goes again after a back-off that doubles between these. An older
/// version says `Busy` for as long as the session lasts.
const RETRY_MIN_MS: u64 = 1_000;
const RETRY_MAX_MS: u64 = 3_600_000;

/// A name from further ahead of the clock here is not taken. A rename goes past the time of the name it
/// replaces, and past the greatest one there is no other. 100 years: no clock is so wrong, neither the
/// one that the name is from nor the one here.
const MAX_AHEAD_MS: u64 = 100 * 365 * 86_400_000;

/// A session with another own device.
struct Link {
    conn: usize,
    /// Contacts to ask about.
    due: BTreeSet<PeerId>,
    /// A request is out.
    out: bool,
    at: u64,
    delay: u64,
}

#[derive(Default)]
pub(super) struct Runtime {
    links: BTreeMap<InstallationId, Link>,
    /// Each request sent: to which device, and about how many contacts.
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) asks: Vec<(InstallationId, usize)>,
}
impl Runtime {
    /// Something is new about these contacts. `from` knows it already.
    pub(super) fn tell(&mut self, contacts: &[PeerId], from: Option<InstallationId>) {
        for (device, link) in &mut self.links {
            if Some(*device) != from {
                link.due.extend(contacts);
            }
        }
    }
}

fn named(contact: &Contact) -> ContactName {
    ContactName {
        peer: contact.peer,
        name: contact.alias.clone(),
        named_at: contact.named_at,
    }
}

impl Manager {
    /// The person calls these contacts so from now on, on every device of the account.
    pub(super) async fn rename_contacts(&mut self, names: Vec<(PeerId, String)>) -> Result<(), CoreError> {
        let request = self.ready()?;
        let now = self.services.clock.wall_ms();
        let mut contacts = self.local()?.contacts.clone();
        let mut renamed = Vec::new();
        for (peer, name) in names {
            crate::account::invite::validate_name(&name)?;
            if !is_name(&name) {
                return Err(crate::account::wire::invalid());
            }
            let contact = contacts.iter_mut().find(|c| c.peer == peer);
            let contact = contact.ok_or_else(|| unavailable(ErrorCode::ContactRequired))?;
            contact.rename(name, now);
            renamed.push(peer);
        }
        self.commit_contacts(contacts, request).await?;
        self.messages.names.tell(&renamed, None);
        Ok(())
    }

    /// Asks each other own device about the contacts that are due.
    pub(super) async fn poll_names(&mut self) {
        let Ok(request) = self.ready() else { return };
        if self.messages.mailbox.halted() || self.messages.mailbox.held() {
            return;
        }
        let now = self.schedule_now();
        let sessions = self.own_sessions();
        let of = |s: &Session| (s.grant.installation, s.conn.stable_id());
        let links = &self.messages.names.links;
        let new: Vec<_> = sessions
            .iter()
            .map(of)
            .filter(|(device, conn)| links.get(device).is_none_or(|link| link.conn != *conn))
            .collect();
        let Ok(local) = self.local() else { return };
        let all: BTreeSet<PeerId> = if new.is_empty() {
            BTreeSet::new()
        } else {
            local.contacts.iter().map(|c| c.peer).collect()
        };
        let links = &mut self.messages.names.links;
        links.retain(|device, link| sessions.iter().any(|s| of(s) == (*device, link.conn)));
        for (device, conn) in new {
            let due = all.clone();
            links.insert(device, Link { conn, due, out: false, at: 0, delay: 0 });
        }
        for session in sessions {
            self.ask_names(session, now, request);
        }
    }

    fn ask_names(&mut self, session: Session, now: u64, request: Request) {
        let Some(link) = self.messages.names.links.get_mut(&session.grant.installation) else {
            return;
        };
        if link.out || now < link.at || link.due.is_empty() {
            return;
        }
        let rest = link.due.iter().nth(PAGE_NAMES).copied();
        let rest = rest.map(|first| link.due.split_off(&first)).unwrap_or_default();
        let asked = std::mem::replace(&mut link.due, rest);
        let Ok(local) = self.local() else { return };
        // One that was deleted since is nobody to ask about.
        let of = local.contacts.iter().filter(|c| asked.contains(&c.peer));
        let names: Vec<_> = of.map(named).collect();
        if names.is_empty() {
            return;
        }
        if let Some(link) = self.messages.names.links.get_mut(&session.grant.installation) {
            link.out = true;
        }
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        let asks = &mut self.messages.names.asks;
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        asks.push((session.grant.installation, names.len()));
        let body = MailboxFrame::Names(names).encode();
        let send = self.auth.send.clone();
        tokio::spawn(async move {
            let answer = exchange(&session, &body).await;
            let event = MailboxEvent::names(request.ticket, &session, asked, answer);
            let _ = send.send(Input::Mailbox(event)).await;
        });
    }

    /// What `from` answered about `asked`. Those stay due until its answer is stored.
    pub(super) async fn names_answered(
        &mut self,
        ticket: u64,
        (from, conn): (InstallationId, usize),
        asked: BTreeSet<PeerId>,
        answer: Result<MailboxReply, ErrorCode>,
    ) {
        // It may have been revoked since.
        let mut sessions = self.own_sessions().into_iter();
        let mine = sessions.any(|s| s.grant.installation == from && s.conn.stable_id() == conn);
        let request = self.ready().ok().filter(|r| r.ticket == ticket && mine);
        let taken = match (request, answer) {
            (Some(request), Ok(MailboxReply::Names(names))) => {
                self.take_names(from, &names, request).await.is_ok()
            }
            _ => false,
        };
        let now = self.schedule_now();
        let links = &mut self.messages.names.links;
        let Some(link) = links.get_mut(&from).filter(|link| link.conn == conn) else {
            return;
        };
        link.out = false;
        if taken {
            (link.at, link.delay) = (0, 0);
        } else {
            link.due.extend(asked);
            link.delay = link.delay.saturating_mul(2).clamp(RETRY_MIN_MS, RETRY_MAX_MS);
            link.at = now.saturating_add(link.delay);
        }
    }

    /// Another own device asks (`receive_mailbox` made sure that it is one).
    pub(super) async fn receive_names(
        &mut self,
        from: InstallationId,
        names: Vec<ContactName>,
        request: Request,
    ) -> Result<MailboxReply, CoreError> {
        match self.take_names(from, &names, request).await {
            Err(error) if fatal(&error) => return Err(error),
            Err(_) => return Ok(MailboxReply::Busy),
            Ok(()) => {}
        }
        let contacts = &self.local()?.contacts;
        let better = names.iter().filter_map(|theirs| {
            let i = contacts.binary_search_by_key(&theirs.peer, |c| c.peer).ok()?;
            let mine = &contacts[i];
            outranks((&mine.alias, mine.named_at), (&theirs.name, theirs.named_at)).then(|| named(mine))
        });
        Ok(MailboxReply::Names(better.collect()))
    }

    /// Takes the names that count more than those here, for contacts that are here. Nothing else of a
    /// contact changes, and who is no contact does not become one.
    async fn take_names(
        &mut self,
        from: InstallationId,
        names: &[ContactName],
        request: Request,
    ) -> Result<(), CoreError> {
        let latest = self.services.clock.wall_ms().saturating_add(MAX_AHEAD_MS);
        let mut contacts = self.local()?.contacts.clone();
        let mut taken = Vec::new();
        for theirs in names.iter().filter(|theirs| theirs.named_at <= latest) {
            let Ok(i) = contacts.binary_search_by_key(&theirs.peer, |c| c.peer) else {
                continue;
            };
            let mine = &mut contacts[i];
            if outranks((&theirs.name, theirs.named_at), (&mine.alias, mine.named_at)) {
                mine.alias = theirs.name.clone();
                mine.named_at = theirs.named_at;
                taken.push(theirs.peer);
            }
        }
        if taken.is_empty() {
            return Ok(());
        }
        self.commit_contacts(contacts, request).await?;
        self.messages.names.tell(&taken, Some(from));
        Ok(())
    }
}

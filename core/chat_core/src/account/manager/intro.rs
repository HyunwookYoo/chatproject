//! Invite consent (spec 8, 9). The inviter's side: an account that presents one of this
//! installation's invites over a direct session is one the user allowed, and is added as a
//! contact. The invitee's side: a contact added from an invite keeps a pending introduction,
//! sent to the inviting installation until it is answered or ends. The rules are
//! `IssuedInvites`' and `intro_outcome`'s; this applies their results.
use super::mls::{Origin, Task};
use super::*;
use crate::account::contacts::{Contact, MAX_CONTACTS};
use crate::account::intro::{
    INTRO_DIAL_GRACE_MS, INTRO_RETRY_MS, INTRO_SILENT_LIMIT, InviteUse, PendingIntro,
};
use crate::message::store::conversation_id;
use crate::mls::wire::{IntroResult, MlsFrame, MlsReply};
use std::collections::{BTreeMap, BTreeSet};

impl Manager {
    /// A `ContactIntro` from `from`, received over a direct session with it (spec 8). The same
    /// introduction again is `Known` and changes nothing but releasing held texts. An account
    /// deleted here is not added back by an invite issued by then (step 4).
    pub(super) async fn receive_intro(
        &mut self,
        from: Origin,
        nonce: [u8; 16],
        name: Option<String>,
        request: Request,
    ) -> MlsReply {
        let Ok(local) = self.local() else {
            return MlsReply::Busy;
        };
        let own = local.keys.peer_id();
        if from.peer == own {
            return MlsReply::Introduced(IntroResult::Unknown);
        }
        let invite = match local
            .invites
            .check(&nonce, self.services.clock.unix_seconds())
        {
            Ok(invite) => invite,
            Err(result) => return MlsReply::Introduced(result),
        };
        if local.removed.blocks(from.peer, invite.issued_at) {
            return MlsReply::Introduced(IntroResult::Unknown);
        }
        let known = local.contacts.iter().any(|c| c.peer == from.peer);
        if let InviteUse::Bound(peer) = invite.usage
            && (peer != from.peer || !known)
        {
            return MlsReply::Introduced(IntroResult::Unknown);
        }
        if known {
            // It added my invite, so it has me now.
            self.release_contact(from.peer).await;
            return MlsReply::Introduced(IntroResult::Known);
        }
        if local.contacts.len() >= MAX_CONTACTS {
            return MlsReply::Introduced(IntroResult::Full);
        }
        let Ok(conversation) = conversation_id(own, from.peer) else {
            return MlsReply::Busy;
        };
        let alias = name.unwrap_or_default();
        let contact = Contact {
            peer: from.peer,
            alias: alias.clone(),
            verified_digest: None,
            known_installation: Some(from.installation),
            new_device: false,
            intro: None,
            left: Vec::new(),
            // Its own choice, which takes the place of no name that this person chose.
            named_at: 0,
        };
        let claim = (invite.usage == InviteUse::Single).then_some(nonce);
        if self.add_contact(contact, claim, request).await.is_err() {
            return MlsReply::Busy;
        }
        self.bus.publish(crate::CoreEvent::ContactIntroduced {
            peer: from.peer,
            conversation,
            alias,
        });
        MlsReply::Introduced(IntroResult::Added)
    }
}

/// What the answer to a sent introduction means (spec 9.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IntroOutcome {
    /// The inviter has this account now.
    Accepted,
    /// It will not: the introduction ends, and texts are held as before invite consent.
    Ended,
    /// Not taken this time: sent again after `INTRO_RETRY_MS`.
    Retry,
    /// Sent, and no answer came: as `Retry`, but `INTRO_SILENT_LIMIT` in a row end it.
    Silent,
}

/// The table of spec 9.2. Any other answer comes from an inviter that does not know the
/// request (an older version, spec 6.1): the introduction ends.
pub(super) fn intro_outcome(result: &Result<MlsReply, ErrorCode>) -> IntroOutcome {
    match result {
        Ok(MlsReply::Introduced(IntroResult::Added | IntroResult::Known)) => IntroOutcome::Accepted,
        Ok(MlsReply::Busy | MlsReply::GroupsOnly) | Err(ErrorCode::TransportFailed) => {
            IntroOutcome::Retry
        }
        Err(ErrorCode::PeerNotConnected | ErrorCode::NetworkTimeout) => IntroOutcome::Silent,
        _ => IntroOutcome::Ended,
    }
}

/// The invitee's sending state (spec 9.2). In memory only: after a restart every pending
/// introduction is due at once and its silent sends count from 0 again.
#[derive(Default)]
pub(super) struct IntroRuntime {
    /// When each contact's introduction may next dial, look up or send (scheduler time); due
    /// now when absent.
    next_at: BTreeMap<PeerId, u64>,
    /// Sends in a row that got no answer.
    silent: BTreeMap<PeerId, u8>,
    /// Contacts whose introduction is on its way, one at a time each.
    pub(super) sending: BTreeSet<PeerId>,
    /// Contacts whose record a lookup was started for, to see whether it still lists the
    /// inviting installation.
    looked_up: BTreeSet<PeerId>,
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) held: bool,
}

impl IntroRuntime {
    /// Drops every entry of `peer`.
    fn forget(&mut self, peer: PeerId) {
        self.next_at.remove(&peer);
        self.silent.remove(&peer);
        self.sending.remove(&peer);
        self.looked_up.remove(&peer);
    }

    /// My record was observed for the first time (first-publish spec 4.2): an introduction that
    /// waits out a retry window, as its dial could not start before, tries at the next tick. One
    /// waiting `INTRO_DIAL_GRACE_MS` or less keeps its wait, which leaves the other side room to
    /// dial.
    pub(super) fn due_all(&mut self, now: u64) {
        self.next_at
            .retain(|_, at| *at <= now.saturating_add(INTRO_DIAL_GRACE_MS));
    }
}

impl Manager {
    /// Test hooks only: a held core, and the M4-peer fixture (a released app has no
    /// introductions), neither send introductions nor wait for them.
    fn intros_off(&self) -> bool {
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        {
            self.messages.intro.held || self.messages.mls.m4_peer
        }
        #[cfg(not(all(feature = "test-hooks", debug_assertions)))]
        {
            false
        }
    }

    fn pending_intro(&self, peer: PeerId) -> Option<&PendingIntro> {
        let contacts = &self.local().ok()?.contacts;
        let at = contacts.binary_search_by_key(&peer, |c| c.peer).ok()?;
        contacts[at].intro.as_ref()
    }

    /// Whether `peer` refusing this account means "not yet" (spec 9.3): it is a contact whose
    /// introduction is still pending.
    pub(super) fn intro_pending(&self, peer: PeerId) -> bool {
        !self.intros_off() && self.pending_intro(peer).is_some()
    }

    /// One tick of the invitee's side (spec 9.2 steps 1-3). A pending introduction past its
    /// invite's expiry ends unsent. Otherwise it goes over a ready session with the inviting
    /// installation; without one, that installation is dialed when the record held lists it, and
    /// the account is looked up when not. Each contact gets one such try per `INTRO_RETRY_MS`,
    /// apart from the dial a lookup that found the device brings forward (`intro_looked_up`).
    pub(super) async fn poll_intro(&mut self) {
        if self.intros_off() {
            return;
        }
        let Ok(request) = self.ready() else { return };
        let Ok(local) = self.local() else { return };
        let pending: Vec<(PeerId, PendingIntro)> = local
            .contacts
            .iter()
            .filter_map(|c| Some((c.peer, c.intro.clone()?)))
            .collect();
        let (now, wall) = (self.schedule_now(), self.services.clock.unix_seconds());
        for (peer, intro) in pending {
            if intro.ended(wall) {
                self.end_intro(peer, request).await;
                continue;
            }
            let runtime = &self.messages.intro;
            if runtime.sending.contains(&peer)
                || runtime.next_at.get(&peer).is_some_and(|at| now < *at)
            {
                continue;
            }
            // The session must be with the inviting account too: an invite may name another
            // account's device, which then would be asked to add this account.
            if let Some(session) = self
                .mls_sessions()
                .into_iter()
                .find(|s| s.grant.peer == peer && s.grant.installation == intro.to)
            {
                let body = MlsFrame::ContactIntro {
                    nonce: intro.nonce,
                    name: intro.name,
                }
                .encode()
                .to_vec();
                self.messages.intro.sending.insert(peer);
                let task = Task::Intro {
                    peer,
                    nonce: intro.nonce,
                };
                self.launch(&session, body, task, request);
                continue;
            }
            self.messages
                .intro
                .next_at
                .insert(peer, now.saturating_add(INTRO_RETRY_MS));
            if self.held_lists(peer, intro.to) == Some(true) {
                // A dial that cannot start now (this device is not authorized) waits for the
                // next try like one that fails. Nor does one go beside another dial to that
                // device still on its way (spawned, or a text's proof): the later of two
                // dials replaces the session the first one makes.
                if !self.messages.mls.dialing.contains(&(request.ticket, peer, intro.to))
                    && !self.proof_dialing(peer, intro.to)
                {
                    self.start_dial(peer, intro.to, request);
                }
            } else {
                self.messages.intro.looked_up.insert(peer);
                self.start_lookup(peer, request);
            }
        }
    }

    /// The introduction with `nonce` to `peer` is no longer on its way. One replaced meanwhile
    /// (a newer invite added) leaves the newer one's sending state alone.
    pub(super) fn intro_sent(&mut self, peer: PeerId, nonce: [u8; 16]) {
        if self
            .pending_intro(peer)
            .is_none_or(|intro| intro.nonce == nonce)
        {
            self.messages.intro.sending.remove(&peer);
        }
    }

    /// The answer to `peer`'s introduction with `nonce` (spec 9.2). It changes nothing when that
    /// introduction is not pending any more: it ended, the contact is gone, or a newer invite
    /// replaced it.
    pub(super) async fn intro_answered(
        &mut self,
        peer: PeerId,
        nonce: [u8; 16],
        result: Result<MlsReply, ErrorCode>,
        request: Request,
    ) {
        if self
            .pending_intro(peer)
            .is_none_or(|intro| intro.nonce != nonce)
        {
            return;
        }
        if result.is_ok() {
            // An answer breaks a run of silent sends.
            self.messages.intro.silent.remove(&peer);
        }
        let retry_at = self.schedule_now().saturating_add(INTRO_RETRY_MS);
        let settled = match intro_outcome(&result) {
            IntroOutcome::Accepted => {
                let cleared = self.clear_intro(peer, request).await;
                if cleared {
                    self.release_contact(peer).await;
                }
                cleared
            }
            IntroOutcome::Ended => self.end_intro(peer, request).await,
            IntroOutcome::Retry => {
                self.messages.intro.next_at.insert(peer, retry_at);
                true
            }
            IntroOutcome::Silent => {
                let silent = self.messages.intro.silent.entry(peer).or_default();
                *silent = silent.saturating_add(1);
                if *silent >= INTRO_SILENT_LIMIT {
                    self.end_intro(peer, request).await
                } else {
                    self.messages.intro.next_at.insert(peer, retry_at);
                    true
                }
            }
        };
        if !settled {
            // The commit failed, which locks the account: once it is open again, the next tick
            // sends this introduction again to get the same answer.
            self.messages.intro.next_at.remove(&peer);
        }
    }

    /// A lookup of `peer`'s record came back (spec 9.2 steps 3, 4). When this introduction
    /// asked for it and the record found no longer lists the inviting installation, the
    /// introduction ends. When it lists it, the next try (a session made meanwhile, or the
    /// dial) comes `INTRO_DIAL_GRACE_MS` from now instead of at the end of the retry window.
    pub(super) async fn intro_looked_up(&mut self, peer: PeerId, found: bool, request: Request) {
        if !self.messages.intro.looked_up.remove(&peer) || !found {
            return;
        }
        let Some(to) = self.pending_intro(peer).map(|intro| intro.to) else {
            return;
        };
        match self.held_lists(peer, to) {
            Some(false) => {
                self.end_intro(peer, request).await;
            }
            Some(true) => {
                let soon = self.schedule_now().saturating_add(INTRO_DIAL_GRACE_MS);
                let next = self.messages.intro.next_at.entry(peer).or_insert(soon);
                *next = (*next).min(soon);
            }
            None => {}
        }
    }

    /// Whether the record of `peer` this device holds (fit to authenticate with) lists
    /// `installation`; `None` without one.
    fn held_lists(&self, peer: PeerId, installation: InstallationId) -> Option<bool> {
        let record = self.held_record(peer)?;
        Some(
            record
                .record
                .devices
                .iter()
                .any(|d| d.installation_id == installation),
        )
    }

    /// A session with `peer`'s `installation` came up (spec 9.2 step 5): an introduction
    /// waiting to reach it goes at the next tick.
    pub(super) fn intro_session_up(&mut self, peer: PeerId, installation: InstallationId) {
        if self
            .pending_intro(peer)
            .is_some_and(|intro| intro.to == installation)
        {
            self.messages.intro.next_at.remove(&peer);
        }
    }

    /// Drops every sending state of `peer`'s introduction: the contact is gone, or its
    /// introduction was replaced.
    pub(super) fn intro_forget(&mut self, peer: PeerId) {
        self.messages.intro.forget(peer);
    }

    /// Drops `peer`'s pending introduction in one account commit, and its sending state. False
    /// when the commit failed: the introduction and its next try stay as they were.
    async fn clear_intro(&mut self, peer: PeerId, request: Request) -> bool {
        let Some(at) = self
            .local()
            .ok()
            .and_then(|l| l.contacts.binary_search_by_key(&peer, |c| c.peer).ok())
        else {
            return false;
        };
        if self
            .commit_local(request, |l| l.contacts[at].intro = None)
            .await
            .is_err()
        {
            return false;
        }
        self.intro_forget(peer);
        true
    }

    /// Ends `peer`'s introduction unanswered: the conversation's group setup asks again, and a
    /// refusal then holds its texts as before invite consent. False when the commit failed.
    async fn end_intro(&mut self, peer: PeerId, request: Request) -> bool {
        let cleared = self.clear_intro(peer, request).await;
        if cleared {
            self.retry_group_with(peer);
        }
        cleared
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_all_ends_retry_waits_and_keeps_the_dial_grace() {
        let (retry, grace) = (PeerId([1; 32]), PeerId([2; 32]));
        let mut runtime = IntroRuntime::default();
        runtime.next_at.insert(retry, 1_000 + INTRO_RETRY_MS);
        runtime.next_at.insert(grace, 1_000 + INTRO_DIAL_GRACE_MS);
        runtime.due_all(1_000);
        assert_eq!(runtime.next_at.get(&retry), None);
        assert_eq!(runtime.next_at.get(&grace), Some(&(1_000 + INTRO_DIAL_GRACE_MS)));
    }

    #[test]
    fn intro_outcome_table() {
        use IntroOutcome::*;
        assert!(matches!(
            intro_outcome(&Ok(MlsReply::Introduced(IntroResult::Added))),
            Accepted
        ));
        assert!(matches!(
            intro_outcome(&Ok(MlsReply::Introduced(IntroResult::Known))),
            Accepted
        ));
        for r in [
            IntroResult::Expired,
            IntroResult::Unknown,
            IntroResult::Full,
        ] {
            assert!(matches!(intro_outcome(&Ok(MlsReply::Introduced(r))), Ended));
        }
        assert!(matches!(
            intro_outcome(&Ok(MlsReply::DecryptFailed { class: 5, epoch: 0 })),
            Ended
        ));
        assert!(matches!(
            intro_outcome(&Ok(MlsReply::ContactRequired)),
            Ended
        ));
        assert!(matches!(
            intro_outcome(&Err(ErrorCode::UnsupportedMessageVersion)),
            Ended
        ));
        assert!(matches!(
            intro_outcome(&Err(ErrorCode::InvalidMessage)),
            Ended
        ));
        assert!(matches!(intro_outcome(&Ok(MlsReply::Busy)), Retry));
        assert!(matches!(intro_outcome(&Ok(MlsReply::GroupsOnly)), Retry));
        assert!(matches!(
            intro_outcome(&Err(ErrorCode::TransportFailed)),
            Retry
        ));
        assert!(matches!(
            intro_outcome(&Err(ErrorCode::PeerNotConnected)),
            Silent
        ));
        assert!(matches!(
            intro_outcome(&Err(ErrorCode::NetworkTimeout)),
            Silent
        ));
    }
}

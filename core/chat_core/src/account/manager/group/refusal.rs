//! Sessions on which the other device takes no 1:1 requests (M9 design 9.2).
//!
//! It answers them with `MlsReply::GroupsOnly` while its user did not confirm this account's new
//! record there. That is so as long as the session lasts: a confirmation ends it, and the next one is
//! a full one. So the session goes on for groups here and is not `ready` any more. Everything 1:1 then
//! goes to another device of that person, and to this one again when the session is over.
use super::*;
use iroh::endpoint::Connection;

/// Nobody can make this device go through its 1:1 work for them more often than this. It is also how
/// long that waits for a new session when the one that refused is over.
const WAKE_GAP_MS: u64 = 5_000;

#[derive(Default)]
pub(super) struct Refusals {
    /// The sessions that refuse, by connection.
    open: BTreeMap<usize, (DeviceId, Connection)>,
    /// People whose 1:1 work goes on as soon as they have a session, and then at the latest
    /// (scheduler time).
    due: BTreeMap<PeerId, u64>,
    /// When it did last.
    woken: BTreeMap<PeerId, u64>,
}

impl Manager {
    /// Follows which sessions refuse 1:1, and lets the work go on that waited for another device or
    /// for the end of such a session.
    pub(in crate::account::manager) async fn poll_refusals(&mut self) {
        let Ok(request) = self.ready() else { return };
        let mut open = BTreeMap::new();
        let mut refused = Vec::new();
        for session in self.auth.registry.0.lock().unwrap().iter_mut() {
            if !session.refuses() || session.conn.close_reason().is_some() {
                continue;
            }
            let conn = session.conn.clone();
            open.insert(conn.stable_id(), (session.device(), conn));
            if std::mem::take(&mut session.ready) {
                session.group = true;
                refused.push(session.device());
            }
        }
        for device in refused {
            if !self.ready_session(device.peer, device.installation) {
                self.bus.publish(crate::CoreEvent::AccountAuthChanged {
                    peer_id: device.peer.to_string(),
                    installation_id: device.installation.to_string(),
                    ready: false,
                });
            }
        }
        let now = self.schedule_now();
        let refusals = &mut self.messages.group.refusals;
        let recent = |at: &u64| now < at.saturating_add(WAKE_GAP_MS);
        refusals.woken.retain(|_, at| recent(at));
        let mut ended = std::mem::replace(&mut refusals.open, open);
        ended.retain(|conn, _| !refusals.open.contains_key(conn));
        for (device, conn) in ended.into_values() {
            if sync::is_crowded_out(&conn) {
                self.messages.group.dialing.leave_alone(device, now);
            }
            let rests = self.messages.group.dialing.is_left_alone(&device, now);
            let refusals = &mut self.messages.group.refusals;
            let at = now.saturating_add(WAKE_GAP_MS);
            refusals.due.entry(device.peer).or_insert(at);
            // It may have the user's confirmation now, while others of that person are off.
            if !rests && !refusals.woken.contains_key(&device.peer) {
                self.start_dial(device.peer, device.installation, request);
            }
        }
        let refusals = &self.messages.group.refusals;
        if refusals.due.is_empty() {
            return;
        }
        let sessions = self.mls_sessions().into_iter();
        let ready: BTreeSet<_> = sessions.map(|session| session.grant.peer).collect();
        let due = refusals.due.iter().filter(|(peer, at)| {
            (**at <= now || ready.contains(peer)) && !refusals.woken.contains_key(peer)
        });
        let due: Vec<_> = due.map(|(peer, _)| *peer).collect();
        for peer in due {
            let refusals = &mut self.messages.group.refusals;
            refusals.due.remove(&peer);
            refusals.woken.insert(peer, now);
            if ready.contains(&peer) {
                self.stop_acquiring(peer);
            }
            let _ = self.message_db(MessageDbOp::Wake(peer, now), request).await;
            self.mailbox_wake(peer);
        }
    }
    /// The outcome of 1:1 work on this session is stored. If the other device refused it, the next
    /// try is not in a while but now, with another device.
    pub(in crate::account::manager) fn passes_over(&mut self, session: &Session) {
        if session.refuses() {
            let refusals = &mut self.messages.group.refusals;
            refusals.due.insert(session.grant.peer, 0);
        }
    }
    /// Whether a device has a session on which it refuses 1:1. Another one would be no better.
    pub(in crate::account::manager) fn is_refused_by(&self, installation: InstallationId) -> bool {
        let sessions = self.auth.registry.0.lock().unwrap();
        let mut sessions = sessions.iter();
        sessions.any(|s| {
            s.grant.installation == installation && s.refuses() && s.conn.close_reason().is_none()
        })
    }
}

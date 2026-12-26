//! Open invites between the devices of this account (M9 design 8.2). Each gives the others what it
//! has: at the start of a session, and what comes later once more. The other device leaves out what it
//! has, so both ways of an invite end in one row and one alert.
use super::*;
use crate::group::wire::OpenInvite;
use crate::group::{ChangeId, MAX_OFFERS};
use crate::message::group_store::offer::Offered as Stored;

#[derive(Default)]
pub(super) struct Offered {
    /// This account's other devices with a session.
    devices: BTreeMap<DeviceId, Told>,
    /// Invites with people that this device does not have as contacts yet. The contact often comes a
    /// little after them, with the 1:1 conversation's `Welcome`. Not more than `MAX_OFFERS`: the
    /// others come with the next session.
    early: BTreeMap<ChangeId, (PeerId, OpenInvite)>,
}
struct Told {
    conn: usize,
    invites: BTreeSet<ChangeId>,
    /// There may be more to tell: what came since, what one frame did not take, or a frame that got
    /// no answer.
    look: bool,
}
impl Offered {
    pub(super) fn told(&mut self, device: DeviceId, offers: &[OpenInvite]) {
        if let Some(told) = self.devices.get_mut(&device) {
            told.invites.extend(offers.iter().map(OpenInvite::id));
        }
    }
    #[cfg(all(feature = "test-hooks", debug_assertions))]
    pub(super) fn is_idle(&self) -> bool {
        self.devices.values().all(|told| !told.look)
    }
}
impl Runtime {
    /// A 1:1 message of somebody else is new here, and it may be an invite.
    pub(in crate::account::manager) fn text_stored(&mut self) {
        let devices = self.offered.devices.values_mut();
        devices.for_each(|told| told.look = true);
    }
}

impl Manager {
    /// Gives the open invites to this account's other devices, and takes those that waited for a
    /// contact.
    pub(super) async fn offer_invites(&mut self, request: Request) -> Result<(), CoreError> {
        let me = self.group_me()?.peer;
        let mut sessions = self.group_sessions();
        sessions.retain(|device, _| device.peer == me);
        let devices = &mut self.messages.group.offered.devices;
        devices.retain(|device, told| {
            let session = sessions.get(device);
            session.is_some_and(|session| session.conn.stable_id() == told.conn)
        });
        for (device, session) in sessions {
            let runtime = &mut self.messages.group;
            let told = runtime.offered.devices.entry(device).or_insert(Told {
                conn: session.conn.stable_id(),
                invites: BTreeSet::new(),
                look: true,
            });
            if !told.look || runtime.links.get(&device).is_some_and(Link::is_offered) {
                continue;
            }
            let op = GroupDbOp::Offers {
                told: told.invites.clone(),
                wall: self.services.clock.wall_ms(),
            };
            let GroupDbReply::Offers(offers) = self.groups_db(NO_GROUP, op, request).await? else {
                continue;
            };
            let runtime = &mut self.messages.group;
            if !offers.is_empty() {
                let link = runtime.links.entry(device);
                let link = link.or_insert_with(|| Link::new(session.conn, BTreeSet::new(), true));
                link.offer(offers);
            } else if let Some(told) = runtime.offered.devices.get_mut(&device) {
                told.look = false;
            }
        }
        let early = std::mem::take(&mut self.messages.group.offered.early);
        let (met, early): (BTreeMap<_, _>, _) = early
            .into_iter()
            .partition(|(_, (peer, _))| self.is_contact(*peer));
        self.messages.group.offered.early = early;
        self.take_offers(met.into_values().map(|(_, offer)| offer), request)
            .await
    }

    /// Another device of this account has these.
    pub(super) async fn take_offers(
        &mut self,
        offers: impl IntoIterator<Item = OpenInvite>,
        request: Request,
    ) -> Result<(), CoreError> {
        for offer in offers {
            let op = GroupDbOp::TakeOffer {
                offer: Box::new(offer.clone()),
                wall: self.services.clock.wall_ms(),
            };
            match self.groups_db(NO_GROUP, op, request).await {
                Ok(GroupDbReply::Offered(Stored::Stored(_))) => self.has_notices(None),
                Ok(GroupDbReply::Offered(Stored::NoContact(peer))) => {
                    let early = &mut self.messages.group.offered.early;
                    if early.len() < MAX_OFFERS {
                        early.insert(offer.id(), (peer, offer));
                    }
                }
                Ok(_) => {}
                // It is not for the others to wait for.
                Err(error) if error.code == ErrorCode::InvalidMessage => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

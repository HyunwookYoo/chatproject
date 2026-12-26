//! Pushing this device's texts to members' devices that have no session, and taking what a push brings
//! (M9 design 9.4). `group_store::push` says which handles and which entries.
//!
//! A text goes once to each device, from the device that wrote it: when it is sealed, or when a session that
//! seemed to be there does not bring it over. A phone that sleeps keeps its session for a while.
use super::super::push::PushOpened;
use super::sync::{Out, Push};
use super::*;

impl Manager {
    /// These were just sealed. Whoever has a session gets them there.
    pub(super) async fn push_texts(
        &mut self,
        group: GroupId,
        hashes: Vec<EntryHash>,
        request: Request,
    ) {
        let near = self.listeners(group);
        let Some(known) = self.known_group(group) else {
            return;
        };
        let mut to = known.allowed.clone();
        to.retain(|device| !near.contains(device));
        self.push_entries(group, hashes, to, request).await;
    }
    async fn push_entries(
        &mut self,
        group: GroupId,
        hashes: Vec<EntryHash>,
        to: BTreeSet<DeviceId>,
        request: Request,
    ) {
        if to.is_empty() || !self.push_on() {
            return;
        }
        let op = GroupDbOp::Push { hashes, to };
        // A push that fails is not tried again (M7 6.2).
        if let Ok(GroupDbReply::Push(batches)) = self.groups_db(group, op, request).await {
            for batch in batches {
                self.push_send(batch, request.ticket);
            }
        }
    }
    /// `device` did not answer `out`, or its session went. Then it has neither what it was asked last nor
    /// what still waits to go to it.
    pub(super) fn not_reached(&mut self, device: DeviceId, out: Option<&Out>) {
        let runtime = &mut self.messages.group;
        let link = runtime.links.get(&device).into_iter();
        let waits = link.clone().flat_map(|link| link.pushes.iter());
        let asked = link.filter_map(|link| link.out.as_ref()).chain(out);
        let asked = asked.filter_map(|out| match out {
            Out::Push(push) => Some(push),
            _ => None,
        });
        for push in asked.chain(waits) {
            if let Push::Put(group, hashes) = push {
                let missed = runtime.unreached.entry((*group, hashes.clone()));
                missed.or_default().insert(device);
            }
        }
    }
    pub(super) async fn push_unreached(&mut self, request: Request) {
        for ((group, hashes), to) in std::mem::take(&mut self.messages.group.unreached) {
            self.push_entries(group, hashes, to, request).await;
        }
    }

    /// Takes a pushed ciphertext. The caller notifies the text in it.
    pub(in crate::account::manager) async fn group_pushed(
        &mut self,
        group: GroupId,
        ciphertext: Vec<u8>,
        request: Request,
    ) -> Result<PushOpened, CoreError> {
        self.load_groups(request).await?;
        let (me, wall) = (self.group_me()?, self.services.clock.wall_ms());
        let op = GroupDbOp::TakePushed { ciphertext, wall };
        let reply = self.groups_db(group, op, request).await?;
        let GroupDbReply::Pushed(pushed) = reply else {
            return Err(unavailable(ErrorCode::InvalidMessage));
        };
        let Some(pushed) = pushed else {
            return Ok(PushOpened::Failed);
        };
        self.took(group, (me, Instant::now()), pushed.hash, &pushed.taken);
        self.group_soon();
        Ok(match pushed.text {
            Some((key, new)) => PushOpened::Text(key, new),
            None => PushOpened::Other,
        })
    }
    /// A push said that there is something in a group. Whoever is on has it.
    pub(in crate::account::manager) fn group_look_around(&mut self) {
        self.messages.group.dialing.at = 0;
        self.group_soon();
    }
    /// The proxy does not take these handles any more.
    pub(in crate::account::manager) async fn group_handles_gone(
        &mut self,
        group: GroupId,
        handles: Vec<Vec<u8>>,
        request: Request,
    ) {
        let op = GroupDbOp::PushGone { handles };
        let _ = self.groups_db(group, op, request).await;
    }
}

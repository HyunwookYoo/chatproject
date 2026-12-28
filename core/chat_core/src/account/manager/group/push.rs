//! Pushing this device's texts to members' devices that have no session, and taking what a push brings
//! (M9 design 9.4). `group_store::push` says which handles and which entries.
//!
//! A text goes once to each device, from the device that wrote it: when it is sealed, or when a session that
//! seemed to be there does not bring it over. A phone that sleeps keeps its session for a while. Who still
//! has to be decided about is in the database (`group_unpushed`), so an app that was suspended or killed in
//! between goes on where it was.
use super::super::push::PushOpened;
use super::sync::{Out, Push};
use super::*;

impl Manager {
    /// Pushes the texts that devices do not have and that no session is bringing to them.
    pub(super) async fn push_unreached(&mut self, request: Request) {
        if !self.push_on() {
            return;
        }
        let mut due = Vec::new();
        for (group, known) in self.messages.group.groups.iter().flatten() {
            if known.unpushed.as_ref().is_some_and(BTreeSet::is_empty) {
                continue;
            }
            let coming = self.coming(*group);
            if !(known.unpushed.as_ref()).is_some_and(|open| open.is_subset(&coming)) {
                due.push((*group, coming));
            }
        }
        let wall = self.services.clock.wall_ms();
        #[cfg(all(feature = "test-hooks", debug_assertions))]
        if !due.is_empty() {
            let trace = &mut self.messages.group.trace;
            trace.pushes.push(trace.sent.len());
        }
        for (group, coming) in due {
            let op = GroupDbOp::Push { coming, wall };
            // A push that fails is not tried again (M7 6.2).
            if let Ok(GroupDbReply::Push(batches, left)) = self.groups_db(group, op, request).await
            {
                for batch in batches {
                    self.push_send(batch, request.ticket);
                }
                if let Some(known) = self.known_group(group) {
                    known.unpushed = Some(left);
                }
            }
        }
    }
    /// What devices with a session are being given of the group. One that did not answer lately is not.
    /// After a start or a resume the devices that are on get the time to be linked for what is left from
    /// just before it.
    fn coming(&self, group: GroupId) -> Unpushed {
        let now = self.schedule_now();
        let runtime = &self.messages.group;
        let left = (now < runtime.linked_by).then_some(&runtime.leftover);
        let links = runtime.links.iter();
        let links = links.filter(|(_, link)| link.rest_until <= now);
        links
            .flat_map(|(device, link)| {
                let asked = link.out.iter().filter_map(|out| match out {
                    Out::Push(push) => Some(push),
                    _ => None,
                });
                let puts = asked
                    .chain(&link.pushes)
                    .filter_map(move |push| match push {
                        Push::Put(of, hashes) if *of == group => Some(hashes),
                        _ => None,
                    });
                puts.flatten().map(|hash| (*hash, *device))
            })
            .chain(left.into_iter().flatten().copied())
            .collect()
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

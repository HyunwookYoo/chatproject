//! Invite consent, the inviter's side (spec 8): an account that presents one of this
//! installation's invites over a direct session is one the user allowed, and is added as a
//! contact. The rules on the issued list are `IssuedInvites`'; this applies their result.
use super::mls::Origin;
use super::*;
use crate::account::contacts::{Contact, MAX_CONTACTS};
use crate::message::store::conversation_id;
use crate::mls::wire::{IntroResult, MlsReply};

impl Manager {
    /// A `ContactIntro` from `from`, received over a direct session with it (spec 8). The same
    /// introduction again is `Known` and changes nothing but releasing held texts.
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
        if let Err(result) = local
            .invites
            .check(&nonce, self.services.clock.unix_seconds())
        {
            return MlsReply::Introduced(result);
        }
        if local.contacts.iter().any(|c| c.peer == from.peer) {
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
        };
        if self.add_contact(contact, request).await.is_err() {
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

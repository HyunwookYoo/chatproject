//! The invites that nobody answered yet, as this account's own devices give them to each other. A
//! device that came into the 1:1 MLS group after an invite was sealed cannot open its message, and
//! only texts are handed over in plain (design 8.2).
use super::super::mailbox_store::mark_notify;
use super::super::mls_store::{Stored, store_invite};
use super::super::store::{bytes, conversation_id, ensure_conversation, integer, invalid, uint};
use super::entries::NOTIFIER;
use super::*;
use crate::account::InstallationId;
use crate::group::change::{Change, ChangeBody};
use crate::group::wire::offers_in_frame;
use crate::mls::payload::{ChatMessage, Content};
use minicbor::Decoder;

pub(crate) enum Offered {
    /// It is in this conversation now.
    Stored(ConversationId),
    /// It is with this person, whom this device does not have as a contact yet.
    NoContact(PeerId),
    /// It is here already, was answered, or is over.
    NotNeeded,
}

/// As many as one frame takes, those first that expire first. An own one is among them once it
/// was delivered.
pub(super) fn open(
    tx: &Transaction<'_>,
    told: &BTreeSet<ChangeId>,
    wall: u64,
) -> R<Vec<OpenInvite>> {
    let open = rows(
        tx,
        "SELECT i.sender_install,i.inviter,i.msg_id,m.lamport,m.prev_hash,m.payload_hash,m.sent_at_ms,m.seen_local,i.body,i.title,i.names,i.count FROM group_invite i JOIN message m ON m.conversation=i.conversation AND m.sender_peer=i.inviter AND m.sender_install=i.sender_install AND m.msg_id=i.msg_id WHERE i.state=?1 AND i.expires_at_ms>?2 AND (m.outgoing=0 OR m.delivered_at_ms IS NOT NULL) ORDER BY i.expires_at_ms,i.invite",
        params![invite::OPEN, integer(wall)?],
        |r| {
            let offer = OpenInvite {
                sender: DeviceId {
                    installation: InstallationId(bytes(r, 0)?),
                    peer: PeerId(bytes(r, 1)?),
                },
                msg_id: MessageId(bytes(r, 2)?),
                lamport: uint(r, 3)?,
                prev_hash: bytes(r, 4)?,
                payload_hash: bytes(r, 5)?,
                sent_at_ms: uint(r, 6)?,
                seen: r.get(7)?,
                invite: r.get(8)?,
                title: r.get(9)?,
                names: Vec::new(),
                count: r.get(11)?,
            };
            Ok((offer, r.get::<_, Vec<u8>>(10)?))
        },
    )?;
    let mut offers = Vec::new();
    for (mut offer, names) in open {
        if !told.contains(&offer.id()) {
            offer.names = Decoder::new(&names).decode().map_err(|_| corrupt())?;
            offers.push(offer);
        }
    }
    Ok(offers_in_frame(offers))
}

/// Stores the invite as if its message had come here. An error leaves nothing behind.
pub(super) fn take(
    tx: &Transaction<'_>,
    local: &LocalAccount,
    identity: Identity,
    offer: OpenInvite,
    wall: u64,
) -> R<Offered> {
    let me = DeviceId::from(identity);
    let invite = Change::decode(&offer.invite)?;
    let ChangeBody::Invite {
        to, expires_at_ms, ..
    } = invite.body
    else {
        return Err(invalid());
    };
    let own = offer.sender.peer == me.peer;
    let other = if own { to } else { offer.sender.peer };
    let here = one(
        tx,
        "SELECT 1 FROM group_invite WHERE invite=?1",
        params![invite.id().0.as_slice()],
        |_| Ok(()),
    )?;
    let over = expires_at_ms <= wall || invite::answered(tx, local, me, &invite)?.is_some();
    if here.is_some() || over || offer.sender == me {
        return Ok(Offered::NotNeeded);
    }
    if !local.contacts.iter().any(|contact| contact.peer == other) {
        return Ok(Offered::NoContact(other));
    }
    let key = MessageKey {
        conversation: conversation_id(me.peer, other)?,
        sender: offer.sender.peer,
        installation: offer.sender.installation,
        id: offer.msg_id,
    };
    ensure_conversation(tx, key.conversation, other)?;
    let now = integer(wall)?;
    if offer.seen && !own {
        // What the `Read` receipt of the other device would leave here.
        write(
            tx,
            "INSERT OR IGNORE INTO mailbox_status_ahead VALUES(?1,?2,?3,1,?4)",
            params![
                key.conversation.0.as_slice(),
                key.sender.0.as_slice(),
                key.id.0.as_slice(),
                now
            ],
        )?;
    }
    let message = ChatMessage {
        msg_id: offer.msg_id,
        lamport: offer.lamport,
        prev_hash: offer.prev_hash,
        sent_at_ms: offer.sent_at_ms,
        content: Content::GroupInvite {
            invite: offer.invite.clone(),
            title: offer.title.clone(),
            names: offer.names.clone(),
            count: offer.count,
        },
    };
    let to = if own { other } else { me.peer };
    let card = (&*offer.invite, &*offer.title, &*offer.names, offer.count);
    let (from, hash) = ((local, identity), &offer.payload_hash);
    let stored = store_invite(tx, from, key, to, &message, card, hash, now)?;
    if !matches!(stored, Stored::New) {
        return Err(invalid());
    }
    if !own {
        // As in `store_plain`: the ciphertext counts as taken, should it come by another way.
        write(
            tx,
            "INSERT OR IGNORE INTO processed_ct VALUES(2,?1,?2,?3,?4)",
            params![
                key.sender.0.as_slice(),
                key.installation.0.as_slice(),
                hash.as_slice(),
                now
            ],
        )?;
        mark_notify(tx, key, NOTIFIER)?;
    }
    Ok(Offered::Stored(key.conversation))
}

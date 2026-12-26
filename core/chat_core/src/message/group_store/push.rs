//! The push for a group's texts (M9 design 9.4): which tag and handle this device has in a group, which
//! devices a text is pushed to, and taking what a push brings.
//!
//! `push_tag` has the tag a group's pushes name, as it has those of 1:1 conversations. Its handle goes to
//! the members on this device's card, and to nobody else. Whoever is out still knows it, so it changes with
//! the queue (`queue::leave_known`):
//!
//! | | names the group | on the card |
//! |---|---|---|
//! | `push_tag` with a handle | yes | yes |
//! | `push_tag` without one | no | the last one, until the proxy gave another |
//! | `push_old_tag` | until `until_ms` | no |
use super::super::push_store::{self, PushBatch, PushTo, batch, item_kind, load_local};
use super::super::store::{bytes, integer};
use super::entries::{self, DONE, DROPPED, UNREADABLE, device};
use super::*;
use crate::mls::push_ct::{restore_group_id, strip_group_id};
use crate::push::ios_state;
use push_wire::{BASE64URL_NOPAD, MAX_BODY, MAX_ITEMS, PushItemKind, Tag};
use std::collections::BTreeSet;

/// How long a push that names a tag from before still shows. Until then this device may have ended before
/// the others got its new card.
const OLD_TAG_MS: u64 = 604_800_000;
/// How many of those a group has. Each one is a file more for iOS, and a founder can bring about a new one
/// every ten minutes.
const OLD_TAGS: u32 = 2;
/// The JSON of one item without its handle and its ciphertext, and that around all items, with room to
/// spare.
const ITEM_JSON: usize = 64;
const BODY_JSON: usize = 64;

/// What this device's card says of its handle.
#[derive(Default)]
pub(super) struct Own {
    pub handle: Option<Vec<u8>>,
    /// This device takes pushes, and has to ask the proxy for its handle.
    pub wanted: bool,
}
/// `said`: the one on the last card. It stays there until there is another one.
pub(super) fn own(g: &Group<'_>, said: Option<Vec<u8>>) -> R<Own> {
    // Without a token there is no handle either, and there is none while push is off.
    if load_local(g.tx)?.token.is_none() {
        return Ok(Own::default());
    }
    let handle = one(
        g.tx,
        "SELECT handle FROM push_tag WHERE conversation=?1 AND handle IS NOT NULL",
        params![g.id.0.as_slice()],
        |r| r.get(0),
    )?;
    Ok(match handle {
        None => Own {
            handle: said,
            wanted: g.phase == GroupPhase::Member,
        },
        handle => Own {
            handle,
            wanted: false,
        },
    })
}
/// Whether this device had a handle under the tag that it has now.
pub(super) fn is_known(g: &Group<'_>) -> R<bool> {
    let known = one(
        g.tx,
        "SELECT issued_at_ms IS NOT NULL FROM push_tag WHERE conversation=?1",
        params![g.id.0.as_slice()],
        |r| r.get(0),
    )?;
    Ok(known == Some(true))
}
/// This device goes on under another tag, which needs a handle of its own.
pub(super) fn change_tag(g: &Group<'_>, wall: u64) -> R<()> {
    let id = params![g.id.0.as_slice()];
    write(
        g.tx,
        "INSERT INTO push_old_tag SELECT tag,conversation,?2 FROM push_tag WHERE conversation=?1 AND handle IS NOT NULL",
        params![g.id.0.as_slice(), integer(wall.saturating_add(OLD_TAG_MS))?],
    )?;
    let over = rows(
        g.tx,
        &format!(
            "DELETE FROM push_old_tag WHERE conversation=?1 AND tag NOT IN (SELECT tag FROM push_old_tag WHERE conversation=?1 ORDER BY until_ms DESC,rowid DESC LIMIT {OLD_TAGS}) RETURNING tag"
        ),
        id,
        |r| bytes::<16>(r, 0),
    )?;
    over.into_iter().for_each(ios_state::gone);
    write(
        g.tx,
        "UPDATE push_tag SET tag=?2,handle=NULL,issued_at_ms=NULL WHERE conversation=?1",
        params![g.id.0.as_slice(), push_store::new_tag()?.as_slice()],
    )?;
    Ok(())
}
/// Nothing names the group any more.
pub(super) fn forget(tx: &Transaction<'_>, group: GroupId) -> R<()> {
    for table in ["push_tag", "push_old_tag"] {
        count_write()?;
        let tags: Vec<Tag> = rows(
            tx,
            &format!("DELETE FROM {table} WHERE conversation=?1 RETURNING tag"),
            params![group.0.as_slice()],
            |r| bytes(r, 0),
        )?;
        tags.into_iter().for_each(ios_state::gone);
    }
    Ok(())
}

// Sending

/// The pushes for these entries of this device to the devices of `to` that are other people's now. Only a
/// text is pushed, and only as it was sealed first: whoever gets it sealed anew has seen it.
pub(super) fn batches(
    g: &Group<'_>,
    hashes: &[EntryHash],
    to: &BTreeSet<DeviceId>,
) -> R<Vec<PushBatch>> {
    let mut batches = Vec::new();
    if !load_local(g.tx)?.enabled {
        return Ok(batches);
    }
    let targets = targets(g, to)?;
    if targets.is_empty() {
        return Ok(batches);
    }
    for hash in hashes {
        let body = one(
            g.tx,
            "SELECT e.body FROM group_text t JOIN group_entry e ON e.conversation=t.conversation AND e.hash=t.hash WHERE t.conversation=?1 AND t.hash=?2 AND t.first_hash=?2",
            params![g.id.0.as_slice(), hash.0.as_slice()],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        let Some(body) = body else { continue };
        let Entry::App { ciphertext, .. } = Entry::decode(g.id, &body)? else {
            return Err(corrupt());
        };
        let kind = item_kind(&strip_group_id(&ciphertext).map_err(|_| corrupt())?);
        for targets in in_requests(&kind, targets.clone()) {
            batches.push(batch(PushTo::Group(g.id), targets, kind.clone()));
        }
    }
    Ok(batches)
}
type Target = (crate::account::InstallationId, Vec<u8>);
/// A handle that is on two cards gets one push: a member can put anybody's on its own.
fn targets(g: &Group<'_>, to: &BTreeSet<DeviceId>) -> R<Vec<Target>> {
    let gone = rows(
        g.tx,
        "SELECT peer,installation FROM group_card WHERE conversation=?1 AND push_gone=1",
        params![g.id.0.as_slice()],
        device,
    )?;
    let (mut targets, mut seen) = (Vec::new(), BTreeSet::new());
    for card in queue::cards(g)? {
        let wanted = card.device.peer != g.me.peer && to.contains(&card.device);
        if let Some(handle) = card.push
            && wanted
            && !gone.contains(&card.device)
            && seen.insert(handle.clone())
        {
            targets.push((card.device.installation, handle));
        }
    }
    Ok(targets)
}
/// The proxy takes only so many items at once, and so many bytes.
fn in_requests(kind: &PushItemKind, targets: Vec<Target>) -> Vec<Vec<Target>> {
    let ciphertext = match kind {
        PushItemKind::Cipher { e } => e.len(),
        _ => 0,
    };
    let (mut requests, mut left) = (Vec::<Vec<_>>::new(), 0);
    for target in targets {
        let size = BASE64URL_NOPAD.encode_len(target.1.len()) + ciphertext + ITEM_JSON;
        match requests.last_mut() {
            Some(request) if request.len() < MAX_ITEMS && size <= left => request.push(target),
            _ => {
                left = MAX_BODY - BODY_JSON;
                requests.push(vec![target]);
            }
        }
        left -= size;
    }
    requests
}
/// The proxy does not take these any more. The cards that name them do not count until there are new ones.
pub(super) fn gone(g: &Group<'_>, handles: &[Vec<u8>]) -> R<()> {
    for card in queue::cards(g)? {
        if card.push.is_some_and(|handle| handles.contains(&handle)) {
            write(
                g.tx,
                "UPDATE group_card SET push_gone=1 WHERE conversation=?1 AND peer=?2 AND installation=?3",
                params![
                    g.id.0.as_slice(),
                    card.device.peer.0.as_slice(),
                    card.device.installation.0.as_slice()
                ],
            )?;
        }
    }
    Ok(())
}

// Receiving

/// What a push brought.
pub(crate) struct Pushed {
    pub hash: EntryHash,
    pub taken: Taken,
    /// The text in it, and whether nobody was notified of it yet. `None`: it is something else.
    pub text: Option<(MessageKey, bool)>,
}
/// Takes a pushed ciphertext like the entry it was taken from. `None` if it cannot be opened now, or a
/// member's device did not seal it. Then the caller keeps nothing of it: nobody knows who sent a push, and
/// if it was true the entry comes by another way too.
///
/// Whoever calls this notifies the text at once, so no notification waits for it any more.
pub(super) fn take(g: &mut Group<'_>, ciphertext: &[u8], wall: u64) -> R<Option<Pushed>> {
    let Ok(ciphertext) = restore_group_id(ciphertext, &g.id.0) else {
        return Ok(None);
    };
    let Some((epoch, _)) = crate::group::mls::marked(g.id, &ciphertext) else {
        return Ok(None);
    };
    if g.phase != GroupPhase::Member || states::current(g)?.is_none() {
        return Ok(None);
    }
    let body = Entry::App { epoch, ciphertext }.encode();
    let hash = Entry::hash(&body);
    let taken = entries::take(g, g.me, None, &body, wall)?;
    let found = one(
        g.tx,
        "SELECT maker_peer,maker_install,state,msg_id FROM group_entry WHERE conversation=?1 AND hash=?2",
        params![g.id.0.as_slice(), hash.0.as_slice()],
        |r| {
            let made = r.get::<_, Option<Vec<u8>>>(0)?.is_some();
            let maker = made.then(|| device(r)).transpose()?;
            let text = r.get::<_, Option<Vec<u8>>>(3)?.is_some();
            let text = text.then(|| bytes(r, 3).map(MessageId)).transpose()?;
            Ok((maker, r.get::<_, u8>(2)?, text))
        },
    )?;
    let (maker, state, text) = found.ok_or_else(corrupt)?;
    let maker = maker.filter(|maker| g.now.allows(*maker));
    let text = match (state, maker, text) {
        (DROPPED, ..) => None,
        (DONE | UNREADABLE, Some(_), None) => None,
        (DONE, Some(maker), Some(id)) => Some(MessageKey {
            conversation: g.id,
            sender: maker.peer,
            installation: maker.installation,
            id,
        }),
        _ => return Ok(None),
    };
    let text = match text {
        Some(key) => {
            let waited = write(
                g.tx,
                "DELETE FROM mailbox_notify WHERE conversation=?1 AND sender_peer=?2 AND sender_install=?3 AND msg_id=?4",
                params![
                    key.conversation.0.as_slice(),
                    key.sender.0.as_slice(),
                    key.installation.0.as_slice(),
                    key.id.0.as_slice()
                ],
            )?;
            Some((key, waited > 0 || taken.stored.contains(&key)))
        }
        None => None,
    };
    Ok(Some(Pushed { hash, taken, text }))
}

#[cfg(test)]
mod tests {
    use super::push_store::MAX_HANDLE;
    use super::*;
    use crate::account::InstallationId;
    use push_wire::{PushItem, PushRequest};

    /// Whatever a card and a text may hold, the proxy takes the request.
    #[test]
    fn every_device_of_a_full_group_is_in_a_request_the_proxy_takes() {
        // The bytes of a handle and of a ciphertext, and how many requests that makes for 119 devices.
        for (handle, sealed, requests) in [(200, 150, 2), (200, 2_100, 6), (MAX_HANDLE, 2_100, 8)] {
            let target = |n: u8| (InstallationId([n; 32]), vec![n; handle]);
            let targets = Vec::from_iter((0..119).map(target));
            let kind = item_kind(&vec![0; sealed]);
            let made = in_requests(&kind, targets.clone());
            assert_eq!(made.concat(), targets);
            for request in &made {
                let items = request.iter().map(|(_, handle)| PushItem {
                    handle: BASE64URL_NOPAD.encode(handle),
                    kind: kind.clone(),
                });
                let items = Vec::from_iter(items);
                assert!(items.len() <= MAX_ITEMS);
                let body = serde_json::to_vec(&PushRequest { items }).unwrap();
                assert!(body.len() <= MAX_BODY, "{} bytes", body.len());
            }
            assert_eq!(made.len(), requests);
        }
    }
}

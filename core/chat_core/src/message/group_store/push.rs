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
use std::collections::{BTreeMap, BTreeSet};

/// How long a push that names a tag from before still shows. Until then this device may have ended before
/// the others got its new card.
const OLD_TAG_MS: u64 = 604_800_000;
/// How long after its first sealing a text is still pushed (wall time). An app that was away for longer
/// has nothing new to tell.
const PUSH_FOR_MS: u64 = 86_400_000;
/// A text that was sealed so shortly before a start may still come over a session (`leftover`).
const LEFTOVER_MS: u64 = 60_000;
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
    write(
        tx,
        "DELETE FROM group_unpushed WHERE conversation=?1",
        params![group.0.as_slice()],
    )?;
    Ok(())
}

// Sending

/// A text was just sealed for the first time. Until `decide` pushes it to these devices of other people, or
/// they say that they have it (`given`), it still has to reach them.
pub(super) fn wait_for(g: &Group<'_>, text: MessageId, wall: u64) -> R<()> {
    write(
        g.tx,
        "INSERT INTO group_unpushed SELECT conversation,?2,peer,installation,?4 FROM group_card WHERE conversation=?1 AND peer<>?3 AND push_gone=0",
        params![
            g.id.0.as_slice(),
            text.0.as_slice(),
            g.me.peer.0.as_slice(),
            integer(wall)?
        ],
    )?;
    Ok(())
}
/// A text was sealed again, as `hash`. It also has to reach the devices that got their leaf after it was
/// sealed before and could not open it then. The others were told of it already.
pub(super) fn wait_for_newcomers(
    g: &Group<'_>,
    text: MessageId,
    hash: EntryHash,
    leaves: &[Leaf],
    wall: u64,
) -> R<()> {
    let before = one(
        g.tx,
        "SELECT max(seq) FROM group_entry WHERE conversation=?1 AND kind=2 AND maker_peer=?2 AND maker_install=?3 AND msg_id=?4 AND hash<>?5",
        params![
            g.id.0.as_slice(),
            g.me.peer.0.as_slice(),
            g.me.installation.0.as_slice(),
            text.0.as_slice(),
            hash.0.as_slice()
        ],
        |r| r.get::<_, Option<i64>>(0),
    )?;
    let Some(before) = before.flatten() else {
        return Ok(());
    };
    let commits = rows(
        g.tx,
        "SELECT seq,came,went FROM group_entry WHERE conversation=?1 AND kind=3 AND came IS NOT NULL ORDER BY seq",
        params![g.id.0.as_slice()],
        |r| {
            let (seq, went) = (r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(2)?);
            Ok((seq, r.get::<_, Vec<u8>>(1)?, went.unwrap_or_default()))
        },
    )?;
    let (old, new) = commits.split_at(commits.partition_point(|commit| commit.0 < before));
    for to in leaves.iter().map(|leaf| leaf.device) {
        let id = [to.installation.0, to.peer.0].concat();
        let has = |devices: &[u8]| devices.chunks(64).any(|one| one == id);
        let last = old.iter().rfind(|(_, came, went)| has(came) || has(went));
        let was_in = last.is_some_and(|(_, came, _)| has(came));
        if to.peer == g.me.peer || was_in || !new.iter().any(|(_, came, _)| has(came)) {
            continue;
        }
        write(
            g.tx,
            "INSERT OR IGNORE INTO group_unpushed SELECT conversation,?2,peer,installation,?5 FROM group_card WHERE conversation=?1 AND peer=?3 AND installation=?4 AND push_gone=0",
            params![
                g.id.0.as_slice(),
                text.0.as_slice(),
                to.peer.0.as_slice(),
                to.installation.0.as_slice(),
                integer(wall)?
            ],
        )?;
    }
    Ok(())
}
/// `by` has this entry.
pub(super) fn given(g: &Group<'_>, hash: EntryHash, by: DeviceId) -> R<()> {
    write(
        g.tx,
        "DELETE FROM group_unpushed WHERE conversation=?1 AND msg_id=(SELECT msg_id FROM group_text WHERE conversation=?1 AND hash=?2) AND peer=?3 AND installation=?4",
        params![
            g.id.0.as_slice(),
            hash.0.as_slice(),
            by.peer.0.as_slice(),
            by.installation.0.as_slice()
        ],
    )?;
    Ok(())
}
/// Texts that devices do not have, as they are sealed now, and that nobody pushed to them.
pub(crate) type Unpushed = BTreeSet<(EntryHash, DeviceId)>;
/// Those of all groups that were sealed within the last minute.
pub(super) fn leftover(tx: &Transaction<'_>, wall: u64) -> R<Unpushed> {
    let left = rows(
        tx,
        "SELECT peer,installation,t.hash FROM group_text t JOIN group_unpushed u USING(conversation,msg_id) WHERE u.made_at_ms>?1 AND t.hash IS NOT NULL",
        params![integer(wall.saturating_sub(LEFTOVER_MS))?],
        |r| Ok((EntryHash(bytes(r, 2)?), device(r)?)),
    )?;
    Ok(left.into_iter().collect())
}
/// Pushes these texts to the devices that do not have them. What is `coming` to a device over a session
/// waits for its answer, and is returned. The rest is over with this transaction, so nothing is pushed
/// twice.
pub(super) fn decide(g: &Group<'_>, coming: &Unpushed, wall: u64) -> R<(Vec<PushBatch>, Unpushed)> {
    write(
        g.tx,
        "DELETE FROM group_unpushed WHERE conversation=?1 AND made_at_ms<?2",
        params![
            g.id.0.as_slice(),
            integer(wall.saturating_sub(PUSH_FOR_MS))?
        ],
    )?;
    let open = rows(
        g.tx,
        "SELECT peer,installation,t.hash FROM group_text t JOIN group_unpushed u USING(conversation,msg_id) WHERE t.conversation=?1 AND t.hash IS NOT NULL ORDER BY t.rowid",
        params![g.id.0.as_slice()],
        |r| Ok((EntryHash(bytes(r, 2)?), device(r)?)),
    )?;
    let (mut batches, mut left) = (Vec::new(), Unpushed::new());
    let phones = if open.iter().all(|one| coming.contains(one)) {
        BTreeMap::new()
    } else {
        phones(g)?
    };
    for text in open.chunk_by(|one, next| one.0 == next.0) {
        let hash = text[0].0;
        // A member can put anybody's handle on its own card. Whoever has it gets one push.
        let mut targets = BTreeMap::new();
        for one in text.iter().filter(|one| !coming.contains(one)) {
            if let Some(handle) = phones.get(&one.1) {
                targets.insert(handle, one.1.installation);
            }
        }
        for one in text {
            let handle = phones.get(&one.1);
            if coming.contains(one) && !handle.is_some_and(|h| targets.contains_key(h)) {
                left.insert(*one);
            } else {
                given(g, hash, one.1)?;
            }
        }
        if targets.is_empty() {
            continue;
        }
        let kind = item_kind(&sealed(g, hash)?);
        let targets = targets.into_iter().map(|(handle, to)| (to, handle.clone()));
        for targets in in_requests(&kind, targets.collect()) {
            batches.push(batch(PushTo::Group(g.id), targets, kind.clone()));
        }
    }
    Ok((batches, left))
}
/// The ciphertext of an entry as it is pushed.
fn sealed(g: &Group<'_>, hash: EntryHash) -> R<Vec<u8>> {
    let body = one(
        g.tx,
        "SELECT body FROM group_entry WHERE conversation=?1 AND hash=?2",
        params![g.id.0.as_slice(), hash.0.as_slice()],
        |r| r.get::<_, Vec<u8>>(0),
    )?;
    let Entry::App { ciphertext, .. } = Entry::decode(g.id, &body.ok_or_else(corrupt)?)? else {
        return Err(corrupt());
    };
    strip_group_id(&ciphertext).map_err(|_| corrupt())
}
/// The handles that can be pushed to now, by their devices.
fn phones(g: &Group<'_>) -> R<BTreeMap<DeviceId, Vec<u8>>> {
    if !load_local(g.tx)?.enabled {
        return Ok(BTreeMap::new());
    }
    let gone = rows(
        g.tx,
        "SELECT peer,installation FROM group_card WHERE conversation=?1 AND push_gone=1",
        params![g.id.0.as_slice()],
        device,
    )?;
    let cards = queue::cards(g)?.into_iter();
    let phones = cards.filter_map(|card| Some((card.device, card.push?)));
    Ok(phones
        .filter(|(device, _)| !gone.contains(device))
        .collect())
}
type Target = (crate::account::InstallationId, Vec<u8>);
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
    // Somebody who is out by now may have written what this device already had.
    let maker = maker.filter(|maker| !taken.fresh || g.now.allows(*maker));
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

    /// At a start one text may wait to be sealed again. It has no hash until then.
    #[test]
    fn only_sealed_texts_of_the_last_minute_are_left_over() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../../storage/schema.sql"))
            .unwrap();
        let tx = c.transaction().unwrap();
        for (id, hash, made_at_ms) in [(1u8, true, 40_001), (2, true, 40_000), (3, false, 90_000)] {
            let hash = hash.then_some([id; 32]);
            tx.execute(
                "INSERT INTO group_text VALUES(zeroblob(32),?1,?2,NULL,1,0)",
                params![[id; 16], hash],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO group_unpushed VALUES(zeroblob(32),?1,zeroblob(32),zeroblob(32),?2)",
                params![[id; 16], made_at_ms],
            )
            .unwrap();
        }
        let left = leftover(&tx, 100_000).unwrap();
        let left = left.into_iter().map(|(hash, _)| hash.0);
        assert_eq!(left.collect::<Vec<_>>(), [[1; 32]]);
    }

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

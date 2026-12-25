//! Entries that came by this device's queue from a device that may not give them as far as this device
//! knows: what says who that is may be behind them, or come over a session (M9 design 9.3).
//!
//! They wait in `group_held` and not in the queue, or whoever fills that could keep it full. Each change of
//! the group is a reason to look at them again. Who gave one is what the item says, which nothing proves,
//! so the same entry can wait under several names.
use super::super::store::{integer, uint};
use super::entries::{self, REFUSED, device};
use super::*;
use queue_wire::ENTRY_TTL_MS;

/// How many wait in a group. The oldest one goes for a new one, and comes over a session.
const MAX_HELD: u32 = 64;

/// Takes an entry like one that `from` gives, or lets it wait.
pub(super) fn take(g: &mut Group<'_>, from: DeviceId, body: &[u8], wall: u64) -> R<Taken> {
    let taken = entries::take(g, from, None, body, wall);
    if taken.as_ref().is_err_and(|error| error.detail == REFUSED) {
        if g.phase != GroupPhase::Left {
            hold(g, from, body, wall)?;
        }
        return Ok(Taken::default());
    }
    let hash = Entry::hash(body);
    write(
        g.tx,
        "DELETE FROM group_held WHERE conversation=?1 AND hash=?2",
        params![g.id.0.as_slice(), hash.0.as_slice()],
    )?;
    taken
}
fn hold(g: &Group<'_>, from: DeviceId, body: &[u8], wall: u64) -> R<()> {
    write(
        g.tx,
        "INSERT OR IGNORE INTO group_held(conversation,peer,installation,hash,body,made_at_ms) VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            g.id.0.as_slice(),
            from.peer.0.as_slice(),
            from.installation.0.as_slice(),
            Entry::hash(body).0.as_slice(),
            body,
            integer(wall)?
        ],
    )?;
    write(
        g.tx,
        "DELETE FROM group_held WHERE conversation=?1 AND n<=(SELECT n FROM group_held WHERE conversation=?1 ORDER BY n DESC LIMIT 1 OFFSET ?2)",
        params![g.id.0.as_slice(), MAX_HELD],
    )?;
    Ok(())
}
/// Those that `take` takes now, with who gave them.
pub(super) fn ready(g: &Group<'_>) -> R<Vec<(DeviceId, Vec<u8>)>> {
    let waiting = rows(
        g.tx,
        "SELECT peer,installation,n FROM group_held WHERE conversation=?1 ORDER BY n",
        params![g.id.0.as_slice()],
        |r| Ok((device(r)?, uint(r, 2)?)),
    )?;
    let mut ready = Vec::new();
    for (from, n) in waiting {
        // Most of what a stranger sends is judged by this.
        if !g.now.allows(from) {
            continue;
        }
        let body = one(
            g.tx,
            "SELECT body FROM group_held WHERE n=?1",
            params![integer(n)?],
            |r| r.get::<_, Vec<u8>>(0),
        )?;
        let body = body.ok_or_else(corrupt)?;
        if entries::may_take(g, from, &body)? {
            ready.push((from, body));
        }
    }
    Ok(ready)
}
/// They wait for as long as they would in the queue.
pub(super) fn prune(g: &Group<'_>, wall: u64) -> R<()> {
    write(
        g.tx,
        "DELETE FROM group_held WHERE conversation=?1 AND made_at_ms<?2",
        params![
            g.id.0.as_slice(),
            integer(wall.saturating_sub(ENTRY_TTL_MS))?
        ],
    )?;
    Ok(())
}

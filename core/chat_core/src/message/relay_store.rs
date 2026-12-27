//! The relay each device this account keeps was last reached through (`device_relay`, schema
//! v6), so that after a restart the first dial to it goes there at once instead of waiting on
//! the address lookup. The devices kept are this account's other devices, its contacts' and those of
//! people in a group with this account (`kept`); a row is written only for one of them, and every
//! account commit deletes, in its own transaction, the rows of devices it no longer keeps
//! (`prune`): a deleted contact's, a device its account's record dropped, and any of an account that
//! is not known.
use rusqlite::{Connection, Transaction, params};
use std::collections::BTreeSet;

use super::store::{DeviceRelays, bytes, sql_error};
use crate::CoreError;
use crate::account::PeerId;
use crate::account::storage::schema::LocalAccount;

type R<T> = Result<T, CoreError>;

/// The transport keys of the devices `local` keeps: those its accepted record lists, but this
/// device, and those that the accepted records of its contacts and of people who share a group list.
pub(crate) fn kept<'a>(
    local: &'a LocalAccount,
    shares: impl Fn(PeerId) -> bool + 'a,
) -> impl Iterator<Item = [u8; 32]> + 'a {
    let own = local.records.accepted.iter().flat_map(|r| &r.record.devices);
    let contact = |peer| local.contacts.binary_search_by_key(&peer, |c| c.peer).is_ok();
    let others = local
        .remote
        .iter()
        .filter(move |r| contact(r.peer) || shares(r.peer))
        .flat_map(|r| &r.accepted.record.devices);
    let this = local.device.transport_public_key();
    own.chain(others)
        .map(|d| d.transport_public_key)
        .filter(move |key| *key != this)
}

/// Whose account records the groups have that this account is in, comes into or leaves.
fn members(c: &Connection) -> R<BTreeSet<PeerId>> {
    c.prepare("SELECT DISTINCT person FROM group_change JOIN group_chat USING(conversation) WHERE kind=2 AND phase<2")
        .and_then(|mut q| {
            q.query_map([], |r| bytes(r, 0).map(PeerId))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(sql_error)
}

/// Every stored relay, by transport key.
pub(super) fn load(c: &Connection) -> R<DeviceRelays> {
    c.prepare("SELECT transport,relay FROM device_relay ORDER BY transport")
        .and_then(|mut q| {
            q.query_map([], |r| Ok((bytes(r, 0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(sql_error)
}

/// Stores `relay` for the device `transport` if `local` keeps it; `false` when it does not.
pub(super) fn store(c: &Connection, local: &LocalAccount, transport: [u8; 32], relay: &str) -> R<bool> {
    let members = members(c)?;
    if !kept(local, |peer| members.contains(&peer)).any(|key| key == transport) {
        return Ok(false);
    }
    c.execute(
        "INSERT INTO device_relay VALUES(?1,?2) ON CONFLICT(transport) DO UPDATE SET relay=excluded.relay",
        params![transport.as_slice(), relay],
    )
    .map_err(sql_error)?;
    Ok(true)
}

/// Deletes the rows of devices `local` does not keep (all of them without an established
/// account), in the transaction that commits `local`.
pub(crate) fn prune(tx: &Transaction<'_>, local: Option<&LocalAccount>) -> R<()> {
    let members = members(tx)?;
    let kept = |local| kept(local, |peer| members.contains(&peer));
    let keep: BTreeSet<[u8; 32]> = local.into_iter().flat_map(kept).collect();
    for (transport, _) in load(tx)? {
        if !keep.contains(&transport) {
            tx.execute(
                "DELETE FROM device_relay WHERE transport=?1",
                params![transport.as_slice()],
            )
            .map_err(sql_error)?;
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "test-hooks", debug_assertions))]
mod tests {
    use super::*;
    use crate::account::storage::{migration_fixtures::mls_account, schema::AccountState};
    use crate::account::{Secret32, derive_device};

    fn transport(seed: u8) -> [u8; 32] {
        derive_device(Secret32::from([seed; 32])).unwrap().transport_public_key()
    }

    /// Device `device` of account `account`, with account `contact` (its device `of`) as a
    /// contact; each record lists the one device.
    fn local(account: u8, device: u8, contact: u8, of: u8) -> Box<LocalAccount> {
        match AccountState::decode(&mls_account((account, device), (contact, of)).state).unwrap() {
            AccountState::Active(local) => local,
            _ => unreachable!(),
        }
    }

    fn stored(c: &Connection) -> BTreeSet<[u8; 32]> {
        load(c).unwrap().into_iter().map(|(key, _)| key).collect()
    }

    fn commit(c: &mut Connection, local: Option<&LocalAccount>) {
        let tx = c.transaction().unwrap();
        prune(&tx, local).unwrap();
        tx.commit().unwrap();
    }

    /// Device 11 of account 1 has account 2 (device 12) as a contact. Its own record lists only
    /// itself at first, then device 13 (another device of account 1) in its place. Only 12 and 13
    /// get a row, and a commit keeps each row while the account keeps the device, and deletes it
    /// once it does not: 13 leaving the record, 2 deleted as a contact though its record stays
    /// (as with a conversation group), and every row without an account.
    #[test]
    fn only_kept_devices_have_a_row_and_a_commit_deletes_the_others() {
        let mut this = local(1, 11, 2, 12);
        let mut c = Connection::open_in_memory().unwrap();
        c.execute_batch(include_str!("../storage/schema.sql")).unwrap();
        let relay = "https://relay.example/";
        for (seed, kept) in [(12, true), (11, false), (13, false), (14, false)] {
            assert_eq!(store(&c, &this, transport(seed), relay).unwrap(), kept, "device {seed}");
        }
        let own_record = this.records.accepted.take();
        this.records.accepted = local(1, 13, 2, 12).records.accepted.take();
        assert!(store(&c, &this, transport(13), relay).unwrap());
        assert_eq!(stored(&c), BTreeSet::from([transport(12), transport(13)]));
        commit(&mut c, Some(&this));
        assert_eq!(stored(&c), BTreeSet::from([transport(12), transport(13)]));

        this.records.accepted = own_record;
        commit(&mut c, Some(&this));
        assert_eq!(stored(&c), BTreeSet::from([transport(12)]));
        let contacts = std::mem::take(&mut this.contacts);
        commit(&mut c, Some(&this));
        assert!(stored(&c).is_empty());

        // Account 2 is in a group with this one, then the group is over.
        c.execute_batch(
            "PRAGMA foreign_keys=OFF;
             INSERT INTO group_chat(conversation,tip,epoch,phase,phase_at_ms,join_at,rejoin_count,rejoin_after_ms,title,members,read_to,read_at_ms,ahead_from,ahead_to,queue_out,queue_out_ms,learned)
             VALUES(zeroblob(32),zeroblob(32),0,0,0,0,0,0,'',2,0,0,0,0,0,0,0)",
        )
        .unwrap();
        c.execute(
            "INSERT INTO group_change VALUES(zeroblob(32),zeroblob(32),2,?1,1,x'00')",
            [this.remote[0].peer.0.as_slice()],
        )
        .unwrap();
        assert!(store(&c, &this, transport(12), relay).unwrap());
        commit(&mut c, Some(&this));
        assert_eq!(stored(&c), BTreeSet::from([transport(12)]));
        c.execute("UPDATE group_chat SET phase=2", []).unwrap();
        commit(&mut c, Some(&this));
        assert!(stored(&c).is_empty());

        this.contacts = contacts;
        assert!(store(&c, &this, transport(12), relay).unwrap());
        commit(&mut c, None);
        assert!(stored(&c).is_empty());
    }
}

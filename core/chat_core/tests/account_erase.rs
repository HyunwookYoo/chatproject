#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! The user's PC took the phone out of the account. The phone erases the account and is linked again
//! as a new device, in the same app and folder (2026-12-31). A1 is the phone, A2 the PC.
include!("support/contact_network.rs");
use chat_core::account::{AccountPhase, PairDirection, PairPhase, PublicationState};
use chat_core::push::ios_state::{ERASE_MARK, INBOX, PUSH_DIR, state_file_name};
use std::collections::BTreeSet;

fn names(dir: &std::path::Path) -> BTreeSet<String> {
    let entries = std::fs::read_dir(dir).unwrap();
    entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
}
async fn is_left_out(f: &Fixture) -> bool {
    f.view().await.publication.left_out
}

/// A2 takes A1 out, and A1 looks up the list of the account, as it does from time to time.
async fn revoked(a1: &Fixture, a2: &Fixture) {
    a2.account.revoke_device(installation(a1).await).await.unwrap();
    a2.account.refresh_record(a2.peer).await.unwrap();
    assert_eq!(a2.view().await.publication.state, PublicationState::Observed);
    let answer = a1.account.refresh_record(a1.peer).await.unwrap_err();
    assert_eq!(answer.code, ErrorCode::RecordConflict);
    assert!(is_left_out(a1).await, "{:?}", a1.view().await.publication);
}

/// The app opens the account on the core that the erase started again.
async fn reopened(f: Fixture, net: &Arc<Backend>) -> Fixture {
    let Fixture { _sql, _dir, slot, bus, events, account: _old, peer, clock } = f;
    // The erase ended the SQL thread that this would stop.
    std::mem::forget(_sql);
    slot.network().unwrap().configure_local(None).await.unwrap();
    let account = slot
        .open_account_with_services(support::protector(), services(net.clone(), clock.clone()))
        .unwrap();
    lifecycle_idle_handle(&account).await;
    let _sql = sql_store::Store::from_fixture(account.storage_test_fixture());
    let f = Fixture { _sql, _dir, slot, bus, events, account, peer, clock };
    online(&f).await;
    f
}

/// `new` shows the QR code, both confirm the code and `old` approves.
async fn joins(new: &Fixture, old: &Fixture) {
    let shown = new.account.pair_begin(PairDirection::NewDisplays, None).await.unwrap();
    old.route(new).await;
    let flow = old.account.pair_scan(shown.qr.clone()).await.unwrap();
    let view = async |f: &Fixture| f.account.pair_view().await.unwrap();
    let code = async |f: &Fixture| view(f).await.and_then(|v| v.sas);
    settle!([old, new], code(new).await.is_some() && code(old).await.is_some());
    for f in [old, new] {
        f.account.pair_confirm_code(flow, true).await.unwrap();
    }
    settle!(
        [old, new],
        view(old).await.is_some_and(|v| v.phase == PairPhase::AwaitingApproval)
    );
    old.account.pair_approve(flow).await.unwrap();
    settle!([old, new], new.view().await.phase == AccountPhase::Active);
}

#[tokio::test]
async fn a_revoked_phone_is_erased_and_linked_again() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let old = send(&b1, &a1, 1, "old").await.key;
    settle!([&a1, &a2, &b1], message(&a1, old).await.is_some() && message(&a2, old).await.is_some());
    let before = installation(&a1).await;

    // While the list has the phone, nothing erases it, and it goes on.
    for f in [&a1, &a2, &b1] {
        assert!(!is_left_out(f).await);
        let kept = f.slot.info();
        let refused = f.slot.erase_account(None, &f.bus).await.unwrap_err();
        assert_eq!(refused.code, ErrorCode::AccountRestricted);
        assert_eq!(f.slot.info(), kept, "the core runs on");
    }
    text(&a1, &b1, 2, &[&a2]).await;
    assert_eq!(a1.account.unsent_texts().await.unwrap(), 0);

    revoked(&a1, &a2).await;
    // What there was for a device that is not linked yet does not do it.
    let refused = a1.account.discard_pending_import().await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::AccountRestricted);

    // What the network says counts, not what the phone heard.
    net.offline.store(true, Ordering::SeqCst);
    let refused = a1.slot.erase_account(None, &a1.bus).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::RecordUnavailable);
    net.offline.store(false, Ordering::SeqCst);

    let core = a1.slot.info().unwrap().instance_id;
    a1.slot.erase_account(None, &a1.bus).await.unwrap();
    assert_ne!(a1.slot.info().unwrap().instance_id, core);
    assert!(names(a1._dir.path()).contains("account.erase"));
    assert!(a1.account.snapshot().await.is_err());
    let a1 = reopened(a1, &net).await;
    let view = a1.view().await;
    assert_eq!(view.phase, AccountPhase::Unconfigured);
    assert!(view.installation.is_none() && view.public_peer_id.is_none() && view.contacts.is_empty());
    // Only what every new installation has.
    let dir = tempfile::tempdir().unwrap();
    let slot = CoreSlot::new();
    slot.start(CoreConfig { data_dir: dir.path().into() }, &EventBus::new()).unwrap();
    let clock = Arc::new(FakeClock::new(NOW, 0));
    let new = slot.open_account_with_services(support::protector(), services(net.clone(), clock)).unwrap();
    lifecycle_idle_handle(&new).await;
    assert_eq!(names(a1._dir.path()), names(dir.path()));

    joins(&a1, &a2).await;
    let after = installation(&a1).await;
    assert_ne!(after, before);
    assert!(!is_left_out(&a1).await && !is_left_out(&a2).await);
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    text(&b1, &a2, 3, &[&a1]).await;
    text(&a1, &b1, 4, &[&a2]).await;
    text(&a2, &b1, 5, &[&a1]).await;
    assert!(message(&a1, old).await.is_none(), "the old texts went");
    assert!(message(&a2, old).await.is_some());
    let members = state(&a2, conv).await.members;
    assert!(members.contains(&after) && !members.contains(&before));
    // It is a device like any other, and nobody erases it.
    let refused = a1.slot.erase_account(None, &a1.bus).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::AccountRestricted);
    text(&b1, &a1, 6, &[&a2]).await;
}

fn put(push: &std::path::Path) {
    std::fs::create_dir_all(push).unwrap();
    for name in [state_file_name(&[3; 16]), INBOX.into(), "theirs".into()] {
        std::fs::write(push.join(name), b"x").unwrap();
    }
}

/// iOS: the folder of the notification extension. This run of the core was not told of it.
#[tokio::test]
async fn an_erase_clears_the_folder_of_the_extension() {
    let (mut a, _b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let group = tempfile::tempdir().unwrap();
    let push = group.path().join(PUSH_DIR);
    put(&push);
    let all = names(&push);
    let config = PushConfig { platform: Some(Platform::Apns), ..Default::default() };
    a1.account.push_configure(config).unwrap();
    // Somebody has an account, so the files are theirs.
    let refused = a2.account.push_forget(group.path().into()).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::AccountRestricted);
    assert_eq!(names(&push), all);

    revoked(&a1, &a2).await;
    a1.slot.erase_account(Some(group.path().into()), &a1.bus).await.unwrap();
    assert!(push.join(ERASE_MARK).exists(), "the extension is quiet");
    let a1 = reopened(a1, &net).await;
    assert_eq!(names(&push), BTreeSet::from(["theirs".into()]));

    // What an extension that ran meanwhile wrote, or an erase that knew another folder left.
    put(&push);
    std::fs::write(push.join(ERASE_MARK), b"").unwrap();
    a1.account.push_forget(group.path().into()).await.unwrap();
    assert_eq!(names(&push), BTreeSet::from(["theirs".into()]));
}

/// The store of the OS keys does not answer.
struct Stubborn(ErrorCode);
impl KeyProtector for Stubborn {
    fn protect(&self, id: StoreId, key: &Secret32) -> Result<Vec<u8>, CoreError> {
        support::protector().protect(id, key)
    }
    fn unprotect(&self, id: StoreId, blob: &[u8]) -> Result<Secret32, CoreError> {
        support::protector().unprotect(id, blob)
    }
    fn delete(&self, _: StoreId) -> Result<(), CoreError> {
        Err(CoreError::new(self.0, "public fixture"))
    }
}

#[tokio::test]
async fn an_erase_that_stopped_goes_on() {
    for code in [ErrorCode::NotAvailable, ErrorCode::StorageFull] {
        let (mut a, _b1, net, _conv) = accounts(&[A1, A2], &[B1]).await;
        let (a1, a2) = (a.remove(0), a.remove(0));
        let other = CoreError::new(code, "no erase began");
        assert_eq!(a1.slot.open_failed(other.clone()), other);
        revoked(&a1, &a2).await;
        a1.slot.erase_account(None, &a1.bus).await.unwrap();
        let Fixture { _sql, _dir, slot, bus, clock, .. } = a1;
        std::mem::forget(_sql);
        let open = |protector: Arc<dyn KeyProtector>| {
            slot.open_account_with_services(protector, services(net.clone(), clock.clone()))
        };
        let failed = open(Arc::new(Stubborn(code))).err().unwrap();
        assert_eq!(failed.code, code);
        assert_eq!(slot.open_failed(failed).code, ErrorCode::EraseIncomplete);
        // The person presses the same button once more, with no account open.
        slot.erase_account(None, &bus).await.unwrap();
        let account = open(support::protector()).unwrap();
        lifecycle_idle_handle(&account).await;
        assert_eq!(account.snapshot().await.unwrap().phase, AccountPhase::Unconfigured);
    }
}

/// The person is told how many texts go that nobody got.
#[tokio::test]
async fn a_revoked_phone_counts_what_it_did_not_send() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&b1, &[&a1, &a2]).await;
    send(&a1, &b1, 1, "one").await;
    send(&a1, &b1, 2, "two").await;
    assert_eq!(a1.account.unsent_texts().await.unwrap(), 2);
    revoked(&a1, &a2).await;
    assert_eq!(a1.account.unsent_texts().await.unwrap(), 2);
}

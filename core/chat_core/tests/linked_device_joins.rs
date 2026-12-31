#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A person links a device while another device of the person and the contact both let it into their 1:1
//! chat. That makes two Commits, and the new device must not get the Welcome of the one that is lost.
include!("support/contact_network.rs");
use chat_core::account::{AccountPhase, PairDirection, PairPhase};

/// Waits in real time until `$cond`. No clock of a device moves here.
macro_rules! until {
    ($cond:expr) => {{
        let start = tokio::time::Instant::now();
        while !$cond {
            assert!(start.elapsed() < Duration::from_secs(60), "never: {}", stringify!($cond));
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }};
}

/// The clocks of these devices go as fast as real time until this is dropped.
struct RealTime(Arc<AtomicBool>);
impl RealTime {
    fn of(devices: &[&Fixture]) -> Self {
        let clocks: Vec<_> = devices.iter().map(|d| d.clock.clone()).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let ends = stop.clone();
        std::thread::spawn(move || {
            let (start, mut told) = (std::time::Instant::now(), 0);
            while !ends.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
                let now = start.elapsed().as_millis() as u64;
                for clock in &clocks {
                    clock.advance_monotonic_ms(now - told);
                }
                told = now;
            }
        });
        Self(stop)
    }
}
impl Drop for RealTime {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// `old`, a device of `account`, links a new one, as its user does.
async fn linked(account: u8, old: &Fixture, net: &Arc<Backend>) -> (Fixture, RealTime) {
    let new = start_as(account, tempfile::tempdir().unwrap(), net.clone()).await;
    let clock = RealTime::of(&[&new]);
    let shown = new.account.pair_begin(PairDirection::NewDisplays, None).await.unwrap();
    old.route(&new).await;
    let flow = old.account.pair_scan(shown.qr.clone()).await.unwrap();
    let phase = async |f: &Fixture| f.account.pair_view().await.unwrap().map(|v| v.phase);
    let code = async |f: &Fixture| f.account.pair_view().await.unwrap().and_then(|v| v.sas);
    until!(code(&new).await.is_some() && code(old).await.is_some());
    for f in [old, &new] {
        f.account.pair_confirm_code(flow, true).await.unwrap();
    }
    until!(phase(old).await == Some(PairPhase::AwaitingApproval));
    old.account.pair_approve(flow).await.unwrap();
    until!(new.view().await.phase == AccountPhase::Active);
    link(&new, old).await;
    (new, clock)
}

/// No connection between the two becomes a session while `apart`.
async fn keep_apart(one: &Fixture, other: &Fixture, apart: bool) {
    for (f, of) in [(one, other), (other, one)] {
        let id = installation(of).await;
        f.account.mls_test_bar(id, apart).await.unwrap();
        if apart {
            f.account.mls_test_close_session(id).await.unwrap();
        }
    }
}

/// `from` sends a text, and `to` have it, and `from` knows, within `ms` of its clock.
async fn arrives(from: &Fixture, peer: &Fixture, n: u8, to: &[&Fixture], ms: u64) {
    let key = send(from, peer, n, &format!("text {n}")).await.key;
    let start = from.clock.monotonic_ms();
    loop {
        let mut all = delivery(from, key).await == DeliveryState::Delivered;
        for f in to {
            all = all && message(f, key).await.is_some();
        }
        if all {
            return;
        }
        let took = from.clock.monotonic_ms() - start;
        assert!(took < ms, "text {n} is not there after {took} ms");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A person links a device. Their other device `mine` and the contact's `theirs` cannot reach each other
/// for a moment, and each lets the new one in.
async fn let_in_twice(account: u8) {
    let (mut a, b1, net, conv) = accounts(&[A2], &[B1]).await;
    let a2 = a.remove(0);
    let (mine, theirs) = if account == A { (&a2, &b1) } else { (&b1, &a2) };
    let _clocks = RealTime::of(&[mine, theirs]);
    for f in [mine, theirs] {
        f.account.mls_test_hold_delivery(true).await.unwrap();
    }
    let before = state(mine, conv).await.group_epoch.unwrap();
    let (new, _clock) = linked(account, mine, &net).await;
    link(&new, theirs).await;
    new.account.mailbox_sync_now().await.unwrap();
    new.account.connect_account(theirs.peer).await.unwrap();
    let made = async |f: &Fixture| state(f, conv).await.group_epoch == Some(before + 1);
    until!(made(mine).await && made(theirs).await);
    let hash = async |f: &Fixture| state(f, conv).await.last_commit_hash.unwrap();
    assert_ne!(hash(mine).await, hash(theirs).await, "each made its own Commit");
    keep_apart(mine, theirs, true).await;
    for f in [mine, theirs] {
        f.account.mls_test_hold_delivery(false).await.unwrap();
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(state(&new, conv).await.group_id.is_none(), "it got a Welcome that may be the lost one");

    keep_apart(mine, theirs, false).await;
    mine.account.connect_account(theirs.peer).await.unwrap();
    tokio::join!(
        async { arrives(theirs, mine, 3, &[mine, &new], 5_000).await },
        async { arrives(mine, theirs, 4, &[theirs, &new], 5_000).await },
        async { arrives(&new, theirs, 5, &[theirs, mine], 5_000).await },
    );
    until!(agreed(mine, theirs, conv).await && agreed(&new, theirs, conv).await);
    assert_eq!(new.account.mls_test_rejoin_total().await.unwrap(), 0);
}

#[tokio::test]
async fn a_phone_let_in_twice_joins_the_group_that_stays() {
    let_in_twice(A).await;
}

#[tokio::test]
async fn a_device_of_the_contact_let_in_twice_joins_the_group_that_stays() {
    let_in_twice(B).await;
}

/// The contact's old device is off when their new one appears. A text to the contact, written at once, goes
/// as soon as the new device is in.
#[tokio::test]
async fn a_text_for_a_new_device_goes_when_it_is_in() {
    let (mut a, b1, net, conv) = accounts(&[A1], &[B1]).await;
    let a1 = a.remove(0);
    b1.account.mls_test_hold_delivery(true).await.unwrap();
    let before = state(&a1, conv).await.group_epoch.unwrap();
    let own = RealTime::of(&[&b1]);
    let (b2, _clock) = linked(B, &b1, &net).await;
    drop(own);
    off(&b1, &[&a1, &b2]).await;
    let _clocks = RealTime::of(&[&a1]);
    link(&b2, &a1).await;
    b2.account.connect_account(a1.peer).await.unwrap();
    until!(state(&a1, conv).await.group_epoch == Some(before + 1));
    assert_eq!(waiting(&a1).await, 1);
    arrives(&a1, &b2, 3, &[&b2], 11_000).await;
}

/// The Welcomes that wait on `f`.
async fn waiting(f: &Fixture) -> usize {
    let sql = "SELECT 1 FROM mls_delivery WHERE kind=2 AND attempts=0 AND next_retry_at_ms>0";
    let now = NOW * 1000 + f.clock.monotonic_ms();
    let rows = f.account.storage_test_fixture().sql(&sql.replace(">0", &format!(">{now}"))).await;
    rows.unwrap().len()
}

/// The contact is off. A phone gets into the chat all the same, after a wait that ends once, and what it
/// and the PC write meanwhile arrives when the contact is back.
#[tokio::test]
async fn a_phone_gets_in_while_the_contact_is_off() {
    let (mut a, b1, net, conv) = accounts(&[A2], &[B1]).await;
    let pc = a.remove(0);
    off(&b1, &[&pc]).await;
    let clocks = RealTime::of(&[&pc]);
    let before = state(&pc, conv).await.group_epoch.unwrap();
    let (phone, clock) = linked(A, &pc, &net).await;
    phone.account.mailbox_sync_now().await.unwrap();
    until!(state(&pc, conv).await.group_epoch == Some(before + 1));
    let start = pc.clock.monotonic_ms();
    until!(agreed(&phone, &pc, conv).await);
    let took = pc.clock.monotonic_ms() - start;
    assert!((6_000..11_000).contains(&took), "in after {took} ms");
    let texts = [send(&phone, &b1, 3, "from the phone").await.key, send(&pc, &b1, 4, "from the PC").await.key];

    drop((clocks, clock));
    let b1 = restarted(B, b1, &net, &[&pc, &phone]).await;
    for (key, from) in texts.into_iter().zip([&phone, &pc]) {
        settle!([&pc, &phone, &b1], delivery(from, key).await == DeliveryState::Delivered);
        assert!(message(&b1, key).await.is_some());
    }
}

/// A phone that left its group asks the PC to let it in. The Welcome waits as long, by the PC's log too.
#[tokio::test]
async fn a_phone_that_asks_gets_in_while_the_contact_is_off() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (phone, pc) = (a.remove(0), a.remove(0));
    off(&b1, &[&phone, &pc]).await;
    let _clocks = RealTime::of(&[&phone, &pc]);
    let start = pc.clock.monotonic_ms();
    assert!(phone.account.mls_test_rejoin(b1.peer).await.unwrap());
    until!(state(&pc, conv).await.deliveries.iter().any(|d| d.1 == 2));
    phone.account.mailbox_sync_now().await.unwrap();
    until!(agreed(&phone, &pc, conv).await);
    let took = pc.clock.monotonic_ms() - start;
    assert!((6_000..11_000).contains(&took), "in after {took} ms");
    assert_eq!(phone.account.mls_test_rejoin_total().await.unwrap(), 1, "it asked once");
}

/// The PC starts again while a Welcome waits, with its wall clock set back an hour meanwhile. The wait is
/// no longer than any other.
#[tokio::test]
async fn a_welcome_does_not_wait_longer_after_a_restart() {
    let (mut a, b1, net, conv) = accounts(&[A2], &[B1]).await;
    let pc = a.remove(0);
    off(&b1, &[&pc]).await;
    let before = state(&pc, conv).await.group_epoch.unwrap();
    let clocks = RealTime::of(&[&pc]);
    let (phone, _clock) = linked(A, &pc, &net).await;
    phone.account.mailbox_sync_now().await.unwrap();
    until!(state(&pc, conv).await.group_epoch == Some(before + 1));
    let an_hour = "UPDATE mls_delivery SET next_retry_at_ms=next_retry_at_ms+3600000 WHERE kind=2";
    pc.account.storage_test_fixture().sql(an_hour).await.unwrap();
    drop(clocks);
    let pc = restarted(A, pc, &net, &[&phone]).await;
    let _clocks = RealTime::of(&[&pc]);
    assert_eq!(waiting(&pc).await, 1);
    phone.account.mailbox_sync_now().await.unwrap();
    let start = pc.clock.monotonic_ms();
    until!(agreed(&phone, &pc, conv).await);
    let took = pc.clock.monotonic_ms() - start;
    assert!(took < 12_000, "in after {took} ms");
}

/// A1 lets B2 in. That A2 has the Commit, or makes the next one, does not say what the contact did, so the
/// Welcome waits until B1 has it too.
#[tokio::test]
async fn a_welcome_waits_for_the_contact_and_not_only_for_an_own_device() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    keep_apart(&a1, &b1, true).await;
    let epoch = lets_in(&a1, B2, b1.peer, conv).await;
    until!(state(&a2, conv).await.group_epoch == Some(epoch));
    until!(state(&a1, conv).await.deliveries.len() == 2);
    assert_eq!(waiting(&a1).await, 1);
    let now = NOW * 1000 + a2.clock.monotonic_ms();
    store(&a2).await.mls_update(conv, b1.peer, now).await.unwrap().expect("a Commit of A2");
    until!(state(&a1, conv).await.group_epoch == Some(epoch + 1));
    assert_eq!(waiting(&a1).await, 1);
    keep_apart(&a1, &b1, false).await;
    a1.account.connect_account(b1.peer).await.unwrap();
    until!(waiting(&a1).await == 0);
    assert!(state(&b1, conv).await.group_epoch >= Some(epoch));
}

/// A1 lets B2 in, and B3 with the next Commit. That B3 needs no Commit for B2 does not say what B1 did.
#[tokio::test]
async fn a_welcome_waits_when_another_device_comes_after() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1, B2, B3]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    keep_apart(&a1, &b1, true).await;
    a1.account.mls_test_hold_delivery(true).await.unwrap();
    lets_in(&a1, B2, b1.peer, conv).await;
    let answered = "UPDATE mls_conversation SET own_commit_unacked=0";
    a1.account.storage_test_fixture().sql(answered).await.unwrap();
    let epoch = lets_in(&a1, B3, b1.peer, conv).await;
    a1.account.mls_test_hold_delivery(false).await.unwrap();
    until!(state(&a2, conv).await.group_epoch == Some(epoch));
    // The Commits for B1 (two) and B2, and both Welcomes.
    until!(state(&a1, conv).await.deliveries.len() == 5);
    assert_eq!(waiting(&a1).await, 2);
}

/// An own device that is off does not hold the Welcome back when the contact has the Commit.
#[tokio::test]
async fn a_welcome_does_not_wait_for_an_own_device_that_is_off() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1, B2]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&a2, &[&a1, &b1]).await;
    let epoch = lets_in(&a1, B2, b1.peer, conv).await;
    until!(waiting(&a1).await == 0);
    assert_eq!(state(&b1, conv).await.group_epoch, Some(epoch));
    assert_eq!(state(&a1, conv).await.deliveries.len(), 2, "the Commit for A2 and the Welcome");
}

const B3: u8 = 16;

/// `f` makes a Commit that adds a device of B, which never runs, at its present time. Returns its epoch.
async fn lets_in(f: &Fixture, device: u8, peer: PeerId, conv: ConversationId) -> u64 {
    let b2 = vec![mls_detached_key_package(peer_of(B), [device; 32])];
    let now = NOW * 1000 + f.clock.monotonic_ms();
    store(f).await.mls_commit(conv, peer, b2, vec![], now).await.unwrap().expect("an own Commit")
}

/// A person links a phone and closes the PC. The devices of the contact let the phone in, and it writes
/// `after` ms after that. Its text and the answers are there after one wait: while the Welcome waits, the
/// phone asks each of them for another one, and none of that may start the wait again. So no Welcome ever
/// waits for longer than 8 s from the first Commit. A busy PC adds to the time of the text, not to that.
async fn writes_first(contact: &[u8], after: u64) {
    let (contact, pc, net, conv) = accounts(contact, &[B1]).await;
    let one = &contact[0];
    pc.account.mls_test_hold_delivery(true).await.unwrap();
    let before = state(one, conv).await.group_epoch;
    let own = RealTime::of(&[&pc]);
    let (phone, _clock) = linked(B, &pc, &net).await;
    drop(own);
    let theirs: Vec<&Fixture> = contact.iter().collect();
    off(&pc, &[&theirs[..], &[&phone]].concat()).await;
    let _clocks = RealTime::of(&theirs);
    for f in &theirs {
        link(&phone, f).await;
    }
    phone.account.connect_account(one.peer).await.unwrap();
    let mut last = Vec::new();
    for f in &theirs {
        until!(state(f, conv).await.group_epoch > before);
        last.push(NOW * 1000 + f.clock.monotonic_ms() + 8_500);
    }
    let waits_once = async || {
        for (f, last) in theirs.iter().zip(&last) {
            let sql = format!("SELECT 1 FROM mls_delivery WHERE kind=2 AND attempts=0 AND next_retry_at_ms>{last}");
            let longer = f.account.storage_test_fixture().sql(&sql).await.unwrap();
            assert!(longer.is_empty(), "written after {after} ms: a Welcome waits again");
        }
        true
    };
    let start = one.clock.monotonic_ms();
    tokio::time::sleep(Duration::from_millis(after)).await;
    let key = send(&phone, one, 3, "first").await.key;
    for (n, f) in theirs.iter().enumerate() {
        until!(waits_once().await && message(f, key).await.is_some());
        let answer = send(f, &phone, 4 + n as u8, "answer").await.key;
        until!(waits_once().await && message(&phone, answer).await.is_some());
    }
    let took = one.clock.monotonic_ms() - start;
    assert!(took < 17_000, "written after {after} ms, answered after {took} ms");
    for f in &theirs {
        until!(waits_once().await && agreed(&phone, f, conv).await);
    }
    assert_eq!(phone.account.mls_test_rejoin_total().await.unwrap(), 0);
}

#[tokio::test]
async fn a_phone_that_writes_first_waits_once() {
    let at = |after| writes_first(&[A1], after);
    tokio::join!(at(0), at(750), at(2_300), at(4_500), at(6_300));
}

#[tokio::test]
async fn a_phone_that_writes_first_to_two_devices_waits_once() {
    let at = |after| writes_first(&[A1, A2], after);
    tokio::join!(at(750), at(2_300), at(6_300));
}

/// The Welcomes of a new chat's first group wait for nobody.
#[tokio::test]
async fn the_first_text_of_a_chat_does_not_wait() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    for f in [&a1, &a2, &b1] {
        store(f).await.mls_drop_group(conv).await.unwrap();
    }
    let _clocks = RealTime::of(&[&a1, &a2, &b1]);
    arrives(&a1, &b1, 1, &[&b1, &a2], 3_000).await;
}

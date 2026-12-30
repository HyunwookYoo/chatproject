#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A contact goes by the same name on every device of this account (spec 2026-12-31). A1 to A3 are
//! this account's devices, B1 is a contact.
include!("support/mailbox_network.rs");

use chat_core::storage_fixture::ContactName;

/// `f` takes an invite of `other` and calls it `name`.
async fn add(f: &Fixture, other: &Fixture, name: &str) {
    let invite = other.account.create_invite(None).await.unwrap();
    let account = &f.account;
    account.accept_invite(invite, name.into(), None).await.unwrap();
}

/// What `f` calls `peer`; `None`: no contact.
async fn name(f: &Fixture, peer: PeerId) -> Option<String> {
    let contacts = f.account.contacts().await.unwrap();
    let contact = contacts.into_iter().find(|c| c.peer_id == peer);
    contact.map(|c| c.alias)
}

/// Devices of A that are connected with each other, and nobody else.
async fn own(seeds: &[u8]) -> (Vec<Fixture>, Arc<Backend>) {
    let ra = record(A, seeds, 0);
    let net = backend(&[(A, ra.clone())]);
    let mut devices = Vec::new();
    for seed in seeds {
        devices.push(device(A, *seed, &ra, &net).await);
    }
    for (i, x) in devices.iter().enumerate() {
        for y in &devices[i + 1..] {
            meet(x, y).await;
        }
    }
    (devices, net)
}
async fn meet(x: &Fixture, y: &Fixture) {
    link(x, y).await;
    x.account.mailbox_sync_now().await.unwrap();
    settle!([x, y], own_session(x, y).await && own_session(y, x).await);
}

/// Somebody without a device that runs.
fn friend() -> PeerId {
    peer_of(9)
}
async fn rename(f: &Fixture, peer: PeerId, name: &str) {
    f.account.rename_contact(peer, name.into()).await.unwrap();
}
/// All of them call `peer` this.
async fn all_call(devices: &[&Fixture], peer: PeerId, called: &str) -> bool {
    for f in devices {
        if name(f, peer).await.as_deref() != Some(called) {
            return false;
        }
    }
    true
}
/// How often `f` asked about names.
async fn asks(f: &Fixture) -> usize {
    f.account.contact_test_name_asks().await.unwrap().len()
}

/// A name typed on one device comes to the other with the contact, which its `Welcome` adds there.
#[tokio::test]
async fn a_contact_added_on_one_device_has_its_name_on_the_other() {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    link(&a1, &a2).await;
    link(&a1, &b1).await;
    a1.account.mailbox_sync_now().await.unwrap();
    settle!([&a1, &a2], own_session(&a1, &a2).await && own_session(&a2, &a1).await);
    add(&a1, &b1, "민수").await;
    a1.account.connect_account(b1.peer).await.unwrap();
    conversation(&a1, &b1).await;
    ensure(&a1, b1.peer).await;
    settle!([&a1, &a2, &b1], name(&a2, b1.peer).await.is_some());
    settle!([&a1, &a2, &b1], name(&a2, b1.peer).await.as_deref() == Some("민수"));
}

/// An invite of somebody who is a contact without a name gives the name that is typed with it.
#[tokio::test]
async fn a_name_typed_with_another_invite_fills_an_empty_one() {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
    let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let b1 = device(B, B1, &rb, &net).await;
    meet(&a1, &a2).await;
    add(&a1, &b1, " ").await;
    a2.account.contact_test_add(b1.peer).await.unwrap();
    add(&a1, &b1, "  ").await;
    assert_eq!(name(&a1, b1.peer).await.as_deref(), Some(" "));
    add(&a1, &b1, "민수").await;
    settle!([&a1, &a2], all_call(&[&a1, &a2], b1.peer, "민수").await);
    // It has the time of a name that the person chose.
    let id = installation(&a1).await;
    let ask = MailboxFrame::Names(vec![called(b1.peer, "", 0)]);
    let answer = a2.account.mailbox_test_exchange(id, ask).await.unwrap();
    assert!(answer == MailboxReply::Names(vec![called(b1.peer, "민수", NOW * 1000)]));
    // A name that is there stays.
    add(&a1, &b1, "지영").await;
    add(&a2, &b1, "보라").await;
    quiet(&[&a1, &a2]).await;
    assert!(all_call(&[&a1, &a2], b1.peer, "민수").await);
}

/// Each way, while they are connected. Then there is silence.
#[tokio::test]
async fn a_name_goes_to_the_other_device_while_both_are_on() {
    let (devices, _net) = own(&[A1, A2]).await;
    let [a1, a2] = &devices[..] else { panic!() };
    for f in [a2, a1] {
        f.account.contact_test_add(friend()).await.unwrap();
    }
    for (f, new) in [(a1, "민수"), (a2, "민수 (회사)"), (a1, "김민수")] {
        rename(f, friend(), new).await;
        settle!([a1, a2], all_call(&[a1, a2], friend(), new).await);
    }
    // No name, and one that is not taken from the person when a contact is added.
    let long = "가".repeat(22);
    for bad in ["", " ", "\u{3000}", "two\nlines", &long] {
        let refused = a1.account.rename_contact(friend(), bad.into()).await;
        assert!(refused.is_err(), "{bad:?}");
    }
    let nobody = a1.account.rename_contact(peer_of(8), "x".into()).await;
    assert_eq!(nobody.unwrap_err().code, chat_core::ErrorCode::ContactRequired);
    quiet(&[a1, a2]).await;
    let before = (asks(a1).await, asks(a2).await);
    quiet(&[a1, a2]).await;
    assert_eq!((asks(a1).await, asks(a2).await), before);
    assert!(all_call(&[a1, a2], friend(), "김민수").await);
}

/// The name chosen last stays, whoever connects, also when one of the clocks is wrong.
#[tokio::test]
async fn devices_that_were_apart_agree_on_the_last_name() {
    let (mut devices, net) = own(&[A1, A2]).await;
    let (a2, a1) = (devices.pop().unwrap(), devices.pop().unwrap());
    a1.account.contact_test_add(friend()).await.unwrap();
    a2.account.contact_test_add(friend()).await.unwrap();
    rename(&a1, friend(), "처음").await;
    settle!([&a1, &a2], all_call(&[&a1, &a2], friend(), "처음").await);

    // Only one of them, while the other is off.
    let off = stop(a2);
    rename(&a1, friend(), "혼자").await;
    let a2 = on(off, &net, &[&a1]).await;
    settle!([&a1, &a2], all_call(&[&a1, &a2], friend(), "혼자").await);

    // Both, and the one that was off is the later one. The clock of the other is not behind.
    let off = stop(a2);
    a1.clock.set_unix_seconds(NOW + 60);
    rename(&a1, friend(), "먼저").await;
    let a1 = stop(a1);
    let a2 = start_as_at(A, off, net.clone(), NOW + 120).await;
    rename(&a2, friend(), "나중").await;
    let a1 = start_as_at(A, a1, net.clone(), NOW + 120).await;
    meet(&a1, &a2).await;
    settle!([&a1, &a2], all_call(&[&a1, &a2], friend(), "나중").await);
    quiet(&[&a1, &a2]).await;
    assert!(all_call(&[&a1, &a2], friend(), "나중").await);

    // A name from a clock that is ahead is corrected by hand on the device with the right one.
    a2.clock.set_unix_seconds(NOW + 500);
    rename(&a2, friend(), "앞선 시계").await;
    settle!([&a1, &a2], all_call(&[&a1, &a2], friend(), "앞선 시계").await);
    rename(&a1, friend(), "고친 이름").await;
    settle!([&a1, &a2], all_call(&[&a1, &a2], friend(), "고친 이름").await);
    quiet(&[&a1, &a2]).await;
    assert!(all_call(&[&a1, &a2], friend(), "고친 이름").await);
}

/// No other device can give a name that stays for good.
#[tokio::test]
async fn a_rename_counts_whatever_time_another_device_gave() {
    let (devices, _net) = own(&[A1, A2]).await;
    let [a1, a2] = &devices[..] else { panic!() };
    for f in [a1, a2] {
        f.account.contact_test_add(friend()).await.unwrap();
    }
    let id = installation(a2).await;
    let tell = async |name: &str, at| {
        let frame = MailboxFrame::Names(vec![called(friend(), name, at)]);
        a1.account.mailbox_test_exchange(id, frame).await.unwrap();
    };
    // The greatest time of all would leave no later one.
    tell("끝", i64::MAX as u64).await;
    for (f, new) in [(a1, "고친 이름"), (a2, "다시 고친 이름")] {
        rename(f, friend(), new).await;
        settle!([a1, a2], all_call(&[a1, a2], friend(), new).await);
    }
    // A clock that is 99 years ahead.
    tell("먼 뒤", (NOW + 99 * 365 * 86_400) * 1000).await;
    assert_eq!(name(a2, friend()).await.as_deref(), Some("먼 뒤"));
    for (f, new) in [(a2, "하나"), (a1, "둘")] {
        rename(f, friend(), new).await;
        settle!([a1, a2], all_call(&[a1, a2], friend(), new).await);
    }
}

/// A name brings no contact, neither one that was deleted nor one that never was.
#[tokio::test]
async fn a_deleted_contact_stays_deleted() {
    let (mut devices, net) = own(&[A1, A2]).await;
    let (a2, a1) = (devices.pop().unwrap(), devices.pop().unwrap());
    let never = peer_of(8);
    a1.account.contact_test_add(never).await.unwrap();
    for f in [&a1, &a2] {
        f.account.contact_test_add(friend()).await.unwrap();
    }
    rename(&a1, friend(), "민수").await;
    settle!([&a1, &a2], all_call(&[&a1, &a2], friend(), "민수").await);
    a2.account.delete_contact(friend()).await.unwrap();
    rename(&a1, friend(), "다시").await;
    rename(&a1, never, "모름").await;
    quiet(&[&a1, &a2]).await;
    assert!(a2.account.contacts().await.unwrap().is_empty());
    let a2 = on(stop(a2), &net, &[&a1]).await;
    settle!([&a1, &a2], own_session(&a2, &a1).await);
    quiet(&[&a1, &a2]).await;
    assert!(a2.account.contacts().await.unwrap().is_empty());
    assert!(all_call(&[&a1], friend(), "다시").await);
    // Added again without a name, it gets the one it has on the other device.
    a2.account.contact_test_add(friend()).await.unwrap();
    settle!([&a1, &a2], all_call(&[&a1, &a2], friend(), "다시").await);
}

/// The first and the last of them never meet.
#[tokio::test]
async fn a_name_goes_on_over_the_device_in_the_middle() {
    let ra = record(A, &[A1, A2, A3], 0);
    let net = backend(&[(A, ra.clone())]);
    let a1 = device(A, A1, &ra, &net).await;
    let a2 = device(A, A2, &ra, &net).await;
    let a3 = device(A, A3, &ra, &net).await;
    let all = [&a1, &a2, &a3];
    for f in all {
        f.account.contact_test_add(friend()).await.unwrap();
    }
    meet(&a1, &a2).await;
    meet(&a2, &a3).await;
    for (f, new) in [(&a1, "하나"), (&a3, "셋"), (&a2, "둘")] {
        rename(f, friend(), new).await;
        settle!(all, all_call(&all, friend(), new).await);
    }
    assert!(!own_session(&a1, &a3).await);
    quiet(&all).await;
    let before = [asks(&a1).await, asks(&a2).await, asks(&a3).await];
    quiet(&all).await;
    assert_eq!([asks(&a1).await, asks(&a2).await, asks(&a3).await], before);
}

/// Half of them have the later name on one device, half on the other.
#[tokio::test]
async fn a_thousand_contacts_with_the_longest_names_agree() {
    let ra = record(A, &[A1, A2], 0);
    let net = backend(&[(A, ra.clone())]);
    let mut devices = Vec::new();
    for seed in [A1, A2] {
        let protector = support::protector();
        devices.push(Fixture::seeded(A, seed, &ra, net.clone(), protector, None, 1000).await);
    }
    let [a1, a2] = &devices[..] else { panic!() };
    let contacts = a1.account.contacts().await.unwrap();
    assert_eq!(contacts.len(), 1000);
    let mut wanted = Vec::new();
    for (i, contact) in contacts.iter().enumerate() {
        let name = format!("{i:04}{}", "가".repeat(20));
        assert_eq!(name.len(), 64);
        wanted.push((contact.peer_id, name));
    }
    let half = |odd| wanted.iter().skip(odd).step_by(2).cloned().collect::<Vec<_>>();
    a1.account.contact_test_rename(half(0)).await.unwrap();
    a2.account.contact_test_rename(half(1)).await.unwrap();
    meet(a1, a2).await;
    let has = async |f: &Fixture| {
        let contacts = f.account.contacts().await.unwrap();
        contacts.into_iter().map(|c| (c.peer_id, c.alias)).collect::<Vec<_>>() == wanted
    };
    settle!([a1, a2], has(a1).await && has(a2).await);
    quiet(&[a1, a2]).await;
    for f in [a1, a2] {
        let asks = f.account.contact_test_name_asks().await.unwrap();
        assert!(asks.iter().all(|(_, contacts)| *contacts <= 500));
        assert!(asks.len() <= 6, "{} requests", asks.len());
    }
}

/// An older version answers `Busy`. Texts and the log go on over the same session, and it is asked
/// less and less often. Once it is updated it has the name.
#[tokio::test]
async fn an_older_version_only_misses_the_names() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a2, a1) = (a.pop().unwrap(), a.pop().unwrap());
    let all = [&a1, &a2, &b1];
    let connections = a1.account.mailbox_test_own_connections().await.unwrap();
    a2.account.group_test_m8_peer(true).await.unwrap();
    let before = asks(&a1).await;
    rename(&a1, b1.peer, "새 이름").await;
    settle!(all, asks(&a1).await > before);
    let key = delivered(&b1, &a1, &[&a2], 1).await;
    settle!(all, message(&a2, key).await.is_some() && caught_up(&a2, &a1).await);
    let pulls = a1.account.mailbox_test_sync_trace().await.unwrap();
    quiet(&all).await;
    // Between `before` and here the clocks went on for a few minutes at most.
    let asked = asks(&a1).await - before;
    assert!((2..=10).contains(&asked), "asked {asked} times");
    assert_eq!(name(&a2, b1.peer).await.as_deref(), Some("remote"));
    let after = a1.account.mailbox_test_sync_trace().await.unwrap();
    assert_eq!((after.pulls_failed, after.silent), (pulls.pulls_failed, 0));
    assert_eq!(a1.account.mailbox_test_own_connections().await.unwrap(), connections);
    a2.account.group_test_m8_peer(false).await.unwrap();
    for f in all {
        f.clock.advance_monotonic_ms(3_600_000);
    }
    settle!(all, name(&a2, b1.peer).await.as_deref() == Some("새 이름"));
}

fn called(peer: PeerId, name: &str, named_at: u64) -> ContactName {
    ContactName {
        peer,
        name: name.into(),
        named_at,
    }
}

/// What it answers, and that one bad name does not keep back the rest.
#[tokio::test]
async fn an_answer_has_only_the_names_that_count_more() {
    let (devices, _net) = own(&[A1, A2]).await;
    let [a1, a2] = &devices[..] else { panic!() };
    let (friend, other) = (friend(), peer_of(8));
    for peer in [friend, other] {
        a2.account.contact_test_add(peer).await.unwrap();
    }
    let id = installation(a2).await;
    let ask = async |names: Vec<ContactName>| {
        let frame = MailboxFrame::Names(names);
        let reply = a1.account.mailbox_test_exchange(id, frame).await.unwrap();
        let MailboxReply::Names(names) = reply else { panic!("no names") };
        names
    };
    let long = "x".repeat(65);
    let sent = vec![
        called(friend, &long, 9),
        called(friend, "a\nb", 9),
        called(peer_of(7), "no contact", 9),
        called(other, "좋은 이름", 5),
    ];
    assert!(ask(sent).await.is_empty());
    assert_eq!(name(a2, friend).await.as_deref(), Some(""));
    assert_eq!(name(a2, other).await.as_deref(), Some("좋은 이름"));
    assert_eq!(a2.account.contacts().await.unwrap().len(), 2);
    // Older, empty, and the same at the same time.
    let mine = called(other, "좋은 이름", 5);
    for theirs in [called(other, "옛 이름", 4), called(other, "", 0), called(other, "", 9)] {
        assert!(ask(vec![theirs, called(friend, "", 0)]).await == [mine.clone()]);
    }
    assert!(ask(vec![mine.clone()]).await.is_empty());
    // At the same time the greater one, on both devices.
    assert!(ask(vec![called(other, "가", 5)]).await == [mine]);
    assert!(ask(vec![called(other, "힣", 5)]).await.is_empty());
    assert_eq!(name(a2, other).await.as_deref(), Some("힣"));
}

/// One name after the other comes from a device while it is revoked.
#[tokio::test]
async fn a_device_revoked_in_the_middle_of_an_exchange_is_out() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a2, a1) = (a.pop().unwrap(), a.pop().unwrap());
    let out = installation(&a2).await;
    let revoked = std::cell::Cell::new(false);
    let renames = async {
        for n in 1.. {
            rename(&a2, b1.peer, &format!("이름 {n}")).await;
            if revoked.get() {
                break;
            }
        }
    };
    let revoke = async {
        settle!([&a1, &a2], name(&a1, b1.peer).await.unwrap().starts_with("이름"));
        a1.account.revoke_device(out).await.unwrap();
        revoked.set(true);
        name(&a1, b1.peer).await
    };
    let ((), last) = tokio::join!(renames, revoke);
    rename(&a2, b1.peer, "나중").await;
    quiet(&[&a1, &a2]).await;
    assert_eq!(name(&a1, b1.peer).await, last);
    rename(&a1, b1.peer, "비밀").await;
    quiet(&[&a1, &a2]).await;
    assert_eq!(name(&a1, b1.peer).await.as_deref(), Some("비밀"));
    assert_eq!(name(&a2, b1.peer).await.as_deref(), Some("나중"));
}

/// Neither a revoked device nor another account is told a name, and neither can give one.
#[tokio::test]
async fn only_an_own_device_that_is_not_revoked_gets_names() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a2, a1) = (a.pop().unwrap(), a.pop().unwrap());
    let (id, out) = (installation(&a1).await, installation(&a2).await);
    let bad = || MailboxFrame::Names(vec![called(b1.peer, "나쁜 이름", 1 << 60), called(b1.peer, "", 0)]);
    let answer = b1.account.mailbox_test_exchange(id, bad()).await.unwrap();
    assert!(answer == MailboxReply::Refused);
    a1.account.revoke_device(out).await.unwrap();
    // An error is a connection that is gone.
    if let Ok(answer) = a2.account.mailbox_test_exchange(id, bad()).await {
        assert!(answer == MailboxReply::Refused);
    }
    let before = asks(&a1).await;
    rename(&a1, b1.peer, "비밀").await;
    quiet(&[&a1, &a2, &b1]).await;
    assert_eq!(asks(&a1).await, before);
    assert_eq!(name(&a1, b1.peer).await.as_deref(), Some("비밀"));
    assert_eq!(name(&a2, b1.peer).await.as_deref(), Some("remote"));
}

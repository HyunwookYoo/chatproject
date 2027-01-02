#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A person with many chats links a phone while the contacts are off. The phone is in every chat at once,
//! and a chat whose way in was lost finds another one.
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

/// A PC with `chats` contacts, all off, and a phone that it just linked.
async fn linked(chats: u8) -> (Fixture, Fixture, Vec<(ConversationId, PeerId)>) {
    linked_but(chats, 0).await
}
/// As `linked`, but the phone's first `lost` requests for the log of the PC get no answer.
async fn linked_but(chats: u8, lost: u32) -> (Fixture, Fixture, Vec<(ConversationId, PeerId)>) {
    let (mut a, b1, net, conv) = accounts(&[A2], &[B1]).await;
    let pc = a.remove(0);
    off(&b1, &[&pc]).await;
    let mut all = vec![(conv, b1.peer)];
    for i in 1..chats {
        let (account, seed) = (40 + i, 120 + i);
        let own = record(account, &[seed], 0);
        publish(&net, account, &own);
        let contact = device(account, seed, &own, &net).await;
        link(&pc, &contact).await;
        befriend(&pc, &contact).await;
        befriend(&contact, &pc).await;
        pc.account.connect_account(contact.peer).await.unwrap();
        let conv = conversation(&pc, &contact).await;
        conversation(&contact, &pc).await;
        ensure(&pc, contact.peer).await;
        settle!([&pc, &contact], agreed(&pc, &contact, conv).await && state(&pc, conv).await.deliveries.is_empty());
        off(&contact, &[&pc]).await;
        all.push((conv, contact.peer));
    }
    let phone = start_as(A, tempfile::tempdir().unwrap(), net).await;
    phone.account.mailbox_test_fail_pulls(lost).await.unwrap();
    let shown = phone.account.pair_begin(PairDirection::NewDisplays, None).await.unwrap();
    pc.route(&phone).await;
    let flow = pc.account.pair_scan(shown.qr.clone()).await.unwrap();
    let pair = async |f: &Fixture| f.account.pair_view().await.unwrap();
    until!(pair(&phone).await.is_some_and(|v| v.sas.is_some()) && pair(&pc).await.is_some_and(|v| v.sas.is_some()));
    for f in [&pc, &phone] {
        f.account.pair_confirm_code(flow, true).await.unwrap();
    }
    until!(pair(&pc).await.is_some_and(|v| v.phase == PairPhase::AwaitingApproval));
    pc.account.pair_approve(flow).await.unwrap();
    until!(phone.view().await.phase == AccountPhase::Active);
    link(&phone, &pc).await;
    phone.account.mailbox_sync_now().await.unwrap();
    (pc, phone, all)
}

/// The Welcomes for a new device that `f` has.
async fn welcomes(f: &Fixture) -> usize {
    let sql = "SELECT 1 FROM mls_delivery WHERE kind=2";
    f.account.storage_test_fixture().sql(sql).await.unwrap().len()
}

/// No clock moves while the PC lets the phone in, so nothing there can wait.
#[tokio::test]
async fn a_new_phone_is_let_into_every_chat_at_once() {
    let (pc, phone, chats) = linked(6).await;
    until!(welcomes(&pc).await == chats.len());
    settle!([&pc, &phone], {
        let mut all = true;
        for (conv, _) in &chats {
            all = all && agreed(&phone, &pc, *conv).await;
        }
        all
    });
}

/// The phone lost what it needs to open the way into the chat. It gets in all the same, and nobody has to
/// write for that.
#[tokio::test]
async fn a_phone_that_cannot_use_its_welcome_gets_another() {
    let (pc, phone, chats) = linked(1).await;
    until!(welcomes(&pc).await == 1);
    let keys = "DELETE FROM mls_kv WHERE scope=zeroblob(32)";
    phone.account.storage_test_fixture().sql(keys).await.unwrap();
    settle!([&pc, &phone], agreed(&phone, &pc, chats[0].0).await);
}

/// How often `from` asked `to` for its group.
async fn questions(from: &Fixture, to: &Fixture) -> usize {
    let sent = from.account.mls_test_sent_frames_to(installation(to).await).await.unwrap();
    sent.iter().filter(|op| *op == "group_query").count()
}

/// As above, and the connection breaks while the phone asks for another way in.
#[tokio::test]
async fn a_phone_asks_again_when_nobody_answered() {
    let (pc, phone, chats) = linked(1).await;
    let (conv, id) = (chats[0].0, installation(&pc).await);
    until!(welcomes(&pc).await == 1);
    let keys = "DELETE FROM mls_kv WHERE scope=zeroblob(32)";
    phone.account.storage_test_fixture().sql(keys).await.unwrap();
    let before = questions(&phone, &pc).await;
    pc.clock.advance_monotonic_ms(8_000);
    // The phone learns which group the Welcome is for. From then on no answer comes over this connection.
    until!(questions(&phone, &pc).await > before);
    phone.account.mls_test_exchange(id, MlsFrame::GroupQuery { conversation: conv }).await.unwrap();
    phone.account.mailbox_test_mute(id).await.unwrap();
    let before = questions(&phone, &pc).await;
    settle!([&pc], welcomes(&pc).await == 0 && questions(&phone, &pc).await > before);
    phone.account.mls_test_close_session(id).await.unwrap();

    let start = phone.clock.monotonic_ms();
    settle!([&pc, &phone], agreed(&phone, &pc, conv).await);
    let took = phone.clock.monotonic_ms() - start;
    assert!(took < 120_000, "it took {took} ms");
}

/// `contact` makes a new group and sends `phone` a Welcome that does not open. `phone` asks once which group
/// it is for. What it asks after that waits for an answer until `mls_test_hold_answers(false)`.
async fn useless_welcome(contact: &Fixture, phone: &Fixture, conversation: ConversationId, member: &[u8]) {
    let (to, sender_install) = (installation(phone).await, installation(contact).await);
    let store = contact.account.storage_test_fixture().messages().await.unwrap();
    store.mls_drop_group(conversation).await.unwrap();
    let group = store.mls_create_group(conversation, phone.peer, vec![member.to_vec()], NOW * 1000).await.unwrap();
    let welcome = MlsFrame::Welcome { conversation, welcome: group.welcome, sender_install };
    until!({
        phone.account.mls_test_hold_answers(false).await.unwrap();
        phone.account.mls_test_hold_answers(true).await.unwrap();
        contact.account.mls_test_exchange(to, welcome.clone()).await.unwrap() != MlsReply::Busy
    });
}

/// A contact sends one Welcome after the other that does not open. That does not make the device ask more
/// often who has the group, and it gets in when it asks again.
#[tokio::test]
async fn many_useless_welcomes_do_not_make_a_device_ask_more() {
    let (phone, contact, _net, conv) = setup_without_intros(&[B1]).await;
    contact.account.mls_test_hold_delivery(true).await.unwrap();
    let store = phone.account.storage_test_fixture();
    let member = store.messages().await.unwrap().mls_key_package().await.unwrap();
    store.sql("DELETE FROM mls_kv WHERE scope=zeroblob(32)").await.unwrap();

    // The connection breaks while the device asks, and after that nobody has the group.
    useless_welcome(&contact, &phone, conv, &member).await;
    until!(questions(&phone, &contact).await == 2);
    let groups = contact.account.storage_test_fixture().messages().await.unwrap();
    groups.mls_drop_group(conv).await.unwrap();
    phone.account.mls_test_close_session(installation(&contact).await).await.unwrap();
    phone.account.mls_test_hold_answers(false).await.unwrap();
    phone.account.connect_account(contact.peer).await.unwrap();
    pass(&[&phone, &contact], 100).await;
    let before = questions(&phone, &contact).await;
    assert!((3..=4).contains(&before), "{before}");

    for _ in 0..10 {
        useless_welcome(&contact, &phone, conv, &member).await;
        phone.account.mls_test_hold_answers(false).await.unwrap();
        pass(&[&phone, &contact], 1).await;
    }
    assert_eq!(questions(&phone, &contact).await, before + 10);
    contact.account.mls_test_hold_delivery(false).await.unwrap();
    settle!([&phone, &contact], agreed(&phone, &contact, conv).await);
}

/// On a slow link the way into the chat is there before the log of the PC. The phone does not know the
/// contact's devices yet, and finds them without the log.
#[tokio::test]
async fn a_phone_without_the_log_gets_into_its_chats() {
    let (pc, phone, chats) = linked_but(3, 1_000).await;
    let start = pc.clock.monotonic_ms();
    settle!([&pc, &phone], {
        let mut all = true;
        for (conv, _) in &chats {
            all = all && agreed(&phone, &pc, *conv).await;
        }
        all
    });
    let took = pc.clock.monotonic_ms() - start;
    assert!(took < 60_000, "it took {took} ms");
}

/// How many KeyPackages `of` gives to `asker`, which asks `times` times in a row.
async fn given(asker: &Fixture, of: &Fixture, times: usize) -> usize {
    let id = installation(of).await;
    let mut given = 0;
    for _ in 0..times {
        let answers = asker.account.mls_test_ask_key_package(of.peer).await.unwrap();
        given += usize::from(answers.contains(&(id, true)));
    }
    given
}

/// What the PC used for a chat does not count: the phone gives it as much as before.
#[tokio::test]
async fn a_chat_that_is_done_makes_room_for_another() {
    let (pc, phone, chats) = linked(1).await;
    settle!([&pc, &phone], agreed(&phone, &pc, chats[0].0).await);
    assert_eq!(given(&pc, &phone, 34).await, 32);
}

/// A new device gives each own device what it needs for 32 chats, and then no more until the first had time
/// to be used. What a contact asks for takes nothing away from that. A revoked device gets nothing.
#[tokio::test]
async fn an_own_device_gets_many_key_packages_and_a_contact_gets_few() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let (new, pc, tablet) = (a.remove(0), a.remove(0), a.remove(0));
    assert_eq!(given(&pc, &new, 34).await, 32);
    assert_eq!(given(&tablet, &new, 34).await, 32);
    for _ in 0..10 {
        assert_eq!(given(&b1, &new, 2).await, 1);
        new.clock.advance_monotonic_ms(1_100);
    }
    let kept = new.account.storage_test_fixture().mls_global_rows(None).await.unwrap();
    assert_eq!(kept.iter().filter(|label| *label == "KeyPackage").count(), 2 * 32 + 4);
    assert_eq!(given(&pc, &new, 2).await, 0);
    new.clock.advance_monotonic_ms(110_000);
    assert_eq!(given(&pc, &new, 34).await, 32);

    new.account.revoke_device(installation(&tablet).await).await.unwrap();
    assert_eq!(given(&tablet, &new, 2).await, 0);
}

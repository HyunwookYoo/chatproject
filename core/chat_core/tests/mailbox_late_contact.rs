#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! B is a contact of A's computer (A2) and not yet of A's phone (A1). What the computer's log has
//! of B comes to the phone once B is a contact there too.
include!("support/mailbox_network.rs");

struct Late {
    phone: Fixture,
    computer: Fixture,
    b1: Fixture,
    net: Arc<Backend>,
    conv: ConversationId,
}

impl Late {
    /// The computer and B1 are contacts. The phone gives no KeyPackage, else B comes to it with the
    /// 1:1 group's `Welcome`.
    async fn new() -> Self {
        let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1], 0));
        let net = backend(&[(A, ra.clone()), (B, rb.clone())]);
        let phone = device(A, A1, &ra, &net).await;
        let computer = device(A, A2, &ra, &net).await;
        let b1 = device(B, B1, &rb, &net).await;
        link(&phone, &computer).await;
        link(&computer, &b1).await;
        let busy = Some(MlsReply::Busy);
        phone
            .account
            .mls_test_answer_key_packages(busy)
            .await
            .unwrap();
        phone.account.mailbox_sync_now().await.unwrap();
        settle!(
            [&phone, &computer],
            own_session(&phone, &computer).await && caught_up(&phone, &computer).await
        );
        // As in `accounts`: two devices that dial each other at once end up without a session.
        for x in [&computer, &b1] {
            x.account.intro_test_hold(true).await.unwrap();
        }
        befriend(&computer, &b1).await;
        befriend(&b1, &computer).await;
        computer.account.connect_account(b1.peer).await.unwrap();
        let conv = conversation(&b1, &computer).await;
        conversation(&computer, &b1).await;
        ensure(&b1, computer.peer).await;
        settle!([&phone, &computer, &b1], agreed(&computer, &b1, conv).await);
        for x in [&computer, &b1] {
            x.account.intro_test_hold(false).await.unwrap();
        }
        Self {
            phone,
            computer,
            b1,
            net,
            conv,
        }
    }
    fn all(&self) -> [&Fixture; 3] {
        [&self.phone, &self.computer, &self.b1]
    }
    /// Two texts of B and between them one that the computer sent.
    async fn talk(&self) -> [MessageKey; 3] {
        let one = delivered(&self.b1, &self.computer, &[&self.phone], 1).await;
        let two = delivered(&self.computer, &self.b1, &[&self.phone], 2).await;
        let three = delivered(&self.b1, &self.computer, &[&self.phone], 3).await;
        [one, two, three]
    }
    /// The phone went through the computer's log and shows nothing of B.
    async fn passed_over(&self) {
        settle!(self.all(), caught_up(&self.phone, &self.computer).await);
        quiet(&self.all()).await;
        assert!(self.phone.account.contacts().await.unwrap().is_empty());
        assert!(notify_events(&self.phone).is_empty());
        let messages = self.phone.account.messages();
        let shown = messages.list_conversations(None, 50).await.unwrap();
        assert!(shown.items.is_empty());
    }
    async fn pulls(&self) -> u64 {
        let trace = self.phone.account.mailbox_test_sync_trace().await;
        trace.unwrap().pulls
    }
}

#[tokio::test]
async fn texts_of_before_come_with_the_contact() {
    let late = Late::new().await;
    let keys = late.talk().await;
    late.passed_over().await;
    befriend(&late.phone, &late.b1).await;
    settle!(late.all(), shown(&late.phone, late.conv).await.len() == 3);
    quiet(&late.all()).await;
    assert_eq!(shown(&late.phone, late.conv).await, keys);
    let texts = page(&late.phone, late.conv).await;
    assert_eq!(texts.iter().filter(|text| text.outgoing).count(), 1);
    let events = notify_events(&late.phone);
    assert_eq!(events.len(), 1, "one alert for all");
    assert_eq!((events[0].new_messages, events[0].unread), (2, 2));
    // Nothing is asked for again.
    let pulls = late.pulls().await;
    quiet(&late.all()).await;
    assert_eq!(late.pulls().await, pulls);
}

/// How many texts wait on the phone for their contact, or to be notified.
async fn waiting(phone: &Fixture) -> u64 {
    let fixture = phone.account.storage_test_fixture();
    fixture.push_peer_state().await.unwrap().mailbox_notify
}

/// New messages of all alerts so far.
fn alerted(phone: &Fixture) -> u32 {
    notify_events(phone)
        .iter()
        .map(|item| item.new_messages)
        .sum()
}

#[tokio::test]
async fn the_contact_comes_with_the_computers_welcome() {
    let late = Late::new().await;
    let keys = late.talk().await;
    late.passed_over().await;
    link(&late.phone, &late.b1).await;
    late.phone
        .account
        .mls_test_answer_key_packages(None)
        .await
        .unwrap();
    settle!(late.all(), shown(&late.phone, late.conv).await.len() == 3);
    quiet(&late.all()).await;
    assert_eq!(shown(&late.phone, late.conv).await, keys);
    assert_eq!((notify_count(&late.phone), alerted(&late.phone)), (1, 2));
}

/// The contact comes while the computer is off, and the phone's app stops before they meet. In the
/// middle of what comes then it stops once more.
#[tokio::test]
async fn the_texts_come_when_the_devices_meet_again() {
    let late = Late::new().await;
    let keys = late.talk().await;
    late.passed_over().await;
    let Late {
        phone,
        computer,
        b1,
        net,
        conv,
    } = late;
    let computer = stop(computer);
    befriend(&phone, &b1).await;
    quiet(&[&phone, &b1]).await;
    assert!(notify_events(&phone).is_empty());
    let phone = stop(phone);
    let computer = start(computer, net.clone()).await;
    let phone = start(phone, net.clone()).await;
    phone.account.mailbox_test_halt_after(1).await.unwrap();
    link(&phone, &computer).await;
    phone.account.mailbox_sync_now().await.unwrap();
    settle!([&phone, &computer], !shown(&phone, conv).await.is_empty());
    let phone = on(stop(phone), &net, &[&computer]).await;
    settle!([&phone, &computer], shown(&phone, conv).await.len() == 3);
    quiet(&[&phone, &computer]).await;
    assert_eq!(shown(&phone, conv).await, keys);
    assert_eq!(alerted(&phone), 2);
    assert_eq!(waiting(&phone).await, 0);
}

/// What came while B was deleted on the phone stays away, also when B is added again by hand.
#[tokio::test]
async fn a_deleted_contact_holds_nothing_up_and_does_not_come_back() {
    let late = Late::new().await;
    befriend(&late.phone, &late.b1).await;
    late.phone
        .account
        .delete_contact(late.b1.peer)
        .await
        .unwrap();
    late.phone
        .account
        .mls_test_answer_key_packages(None)
        .await
        .unwrap();
    late.talk().await;
    late.passed_over().await;
    assert_eq!(waiting(&late.phone).await, 0);
    let pulls = late.pulls().await;
    quiet(&late.all()).await;
    assert_eq!(late.pulls().await, pulls);
    befriend(&late.phone, &late.b1).await;
    quiet(&late.all()).await;
    assert!(notify_events(&late.phone).is_empty());
    let four = delivered(&late.b1, &late.computer, &[&late.phone], 4).await;
    settle!(late.all(), message(&late.phone, four).await.is_some());
    assert_eq!(shown(&late.phone, late.conv).await, [four]);
}

/// B is deleted on the phone while the computer's answer with a text of B is on its way.
#[tokio::test]
async fn a_contact_deleted_meanwhile_leaves_no_key() {
    let late = Late::new().await;
    let account = &late.phone.account;
    let page = account.mailbox_test_pause_page().await.unwrap();
    delivered(&late.b1, &late.computer, &[&late.phone], 1).await;
    settle!(late.all(), !page.is_empty());
    let page = page.await.unwrap();
    let text = account.mailbox_test_pause_page().await.unwrap();
    drop(page);
    settle!(late.all(), !text.is_empty());
    let text = text.await.unwrap();
    befriend(&late.phone, &late.b1).await;
    account.delete_contact(late.b1.peer).await.unwrap();
    drop(text);
    late.passed_over().await;
    assert_eq!(waiting(&late.phone).await, 0);
    befriend(&late.phone, &late.b1).await;
    quiet(&late.all()).await;
    assert!(shown(&late.phone, late.conv).await.is_empty());
}

/// A read that the computer shares comes along. One that it keeps to itself does not.
#[tokio::test]
async fn a_text_read_on_the_computer_does_not_alert() {
    for shares in [true, false] {
        let late = Late::new().await;
        if shares {
            enable_read_sharing(&late.computer).await;
        }
        let [one, _, three] = late.talk().await;
        late.passed_over().await;
        let messages = late.computer.account.messages();
        messages
            .mark_read(late.conv, vec![one, three])
            .await
            .unwrap();
        quiet(&late.all()).await;
        befriend(&late.phone, &late.b1).await;
        settle!(late.all(), shown(&late.phone, late.conv).await.len() == 3);
        quiet(&late.all()).await;
        let messages = late.phone.account.messages();
        let page = messages.list_conversations(None, 50).await.unwrap();
        let unread = page.items[0].unread;
        let expected = if shares { 0 } else { 2 };
        assert_eq!((unread, alerted(&late.phone)), (expected, expected as u32));
    }
}

/// A computer from before this answers `Busy`. Its texts come once it is updated.
#[tokio::test]
async fn an_older_computer_is_asked_again_with_the_next_pull() {
    let late = Late::new().await;
    let account = &late.computer.account;
    account.group_test_m8_peer(true).await.unwrap();
    let [one, two, three] = late.talk().await;
    late.passed_over().await;
    befriend(&late.phone, &late.b1).await;
    quiet(&late.all()).await;
    let pulls = late.pulls().await;
    quiet(&late.all()).await;
    assert_eq!(late.pulls().await, pulls, "it is not asked again by itself");
    assert_eq!(waiting(&late.phone).await, 3);
    let four = delivered(&late.b1, &late.computer, &[&late.phone], 4).await;
    settle!(late.all(), message(&late.phone, four).await.is_some());
    assert_eq!(shown(&late.phone, late.conv).await, [four]);
    account.group_test_m8_peer(false).await.unwrap();
    let five = delivered(&late.b1, &late.computer, &[&late.phone], 5).await;
    settle!(late.all(), shown(&late.phone, late.conv).await.len() == 5);
    quiet(&late.all()).await;
    let keys = [one, two, three, four, five];
    assert_eq!(shown(&late.phone, late.conv).await, keys);
    assert_eq!(alerted(&late.phone), 4);
}

/// One text is gone from the computer, one came to the phone by another way meanwhile.
#[tokio::test]
async fn only_what_is_missing_comes() {
    let late = Late::new().await;
    let [one, two, three] = late.talk().await;
    late.passed_over().await;
    assert_eq!(waiting(&late.phone).await, 3);
    let computer = late.computer.account.storage_test_fixture();
    let four = delivered(&late.b1, &late.computer, &[&late.phone], 4).await;
    late.passed_over().await;
    computer.drop_message(four).await.unwrap();
    let facts = computer.message_facts(one).await.unwrap();
    let text = message(&late.computer, one).await.unwrap();
    let record = chat_core::storage_fixture::PlainRecord {
        conversation: late.conv,
        sender_peer: one.sender,
        sender_install: one.installation,
        msg_id: one.id,
        lamport: text.lamport,
        prev_hash: facts.prev_hash,
        sent_at_ms: NOW * 1000,
        kind: 1,
        body: text.body,
    };
    let phone = late.phone.account.storage_test_fixture();
    let phone = phone.messages().await.unwrap();
    let stored = phone.mailbox_store_plain(record, late.b1.peer, facts.hash, NOW * 1000);
    assert!(stored.await.unwrap());
    befriend(&late.phone, &late.b1).await;
    settle!(late.all(), shown(&late.phone, late.conv).await.len() == 3);
    quiet(&late.all()).await;
    assert_eq!(shown(&late.phone, late.conv).await, [one, two, three]);
    assert!(message(&late.phone, four).await.is_none());
    // The fixture's text is marked for a holder that does not exist, so nothing notifies it.
    assert_eq!((alerted(&late.phone), waiting(&late.phone).await), (1, 1));
}

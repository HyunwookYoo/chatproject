#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Member devices that bring each other's group entries up to date over their own sessions (M9
//! design 9.1, 9.2, 11).
include!("support/group_network.rs");

use chat_core::storage_fixture::{MessageFrame, MlsFrame, decode_message};

/// How often a hash is in a list.
fn count(list: &[EntryHash], hash: EntryHash) -> usize {
    list.iter().filter(|entry| **entry == hash).count()
}

#[tokio::test]
async fn a_missed_entry_comes_from_any_member() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.say(0, group, "for everyone").await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["for everyone"]);
    assert!(net.texts(2, group).await.is_empty());

    net.stop(0).await;
    net.link(1, 2).await;
    net.settle().await;
    assert_eq!(net.texts(2, group).await, ["for everyone"]);
}

#[tokio::test]
async fn entries_pushed_live_are_downloaded_once() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.found(&[0, 1, 2, 3]).await;
    net.link_all().await;
    net.settle().await;
    let mut hashes = Vec::new();
    for n in 0..5 {
        hashes.push(net.say(0, group, &format!("text {n}")).await);
    }
    net.settle().await;
    assert!(net.trace(0).await.came.is_empty(), "the maker got it back");
    for n in 1..4 {
        let news = |frame: &&GroupFrame| matches!(frame, GroupFrame::News { .. });
        let back = net.asked(n, 0).await;
        assert_eq!(back.iter().filter(news).count(), 0, "it has them");
    }
    for n in 1..4 {
        assert_eq!(net.texts(n, group).await.len(), 5);
        let came = net.trace(n).await.came;
        assert!(hashes.iter().all(|hash| count(&came, *hash) == 1));
    }
}

/// `c` is only connected to `b`, which names the new entry to it.
#[tokio::test]
async fn an_entry_reaches_who_has_no_session_with_its_maker() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    net.settle().await;
    let hash = net.say(0, group, "pass it on").await;
    net.settle().await;
    assert_eq!(net.texts(2, group).await, ["pass it on"]);
    assert_eq!(count(&net.trace(2).await.came, hash), 1);
}

#[tokio::test]
async fn changes_come_before_messages() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let text = net.write(0, group, "written first").await;
    let title = net.person(0).rename(group, 1, "climbing");
    let title = net.change(0, group, &title.entry).await;
    net.reread(group, &[0]).await;
    net.link(1, 0).await;
    net.settle().await;

    let taken = net.trace(1).await.taken;
    let at = |hash| taken.iter().position(|entry| *entry == hash).unwrap();
    assert!(at(title) < at(text));
    assert_eq!(net.texts(1, group).await, ["written first"]);
}

#[tokio::test]
async fn hello_names_only_shared_groups() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (shared, other) = (net.found(&[0, 1]).await, net.found(&[0, 2]).await);
    net.link(0, 1).await;
    net.say(0, shared, "for one").await;
    net.say(0, other, "for the other").await;
    net.settle().await;

    let hello = GroupFrame::Hello(vec![]).inner()[..2].to_vec();
    let mut sent = net.trace(0).await.sent;
    sent.extend(net.trace(1).await.sent);
    assert!(sent.iter().any(|frame| frame.1[..2] == hello));
    assert!(sent.iter().any(|frame| contains(&frame.1, &shared.0)));
    assert!(!sent.iter().any(|frame| contains(&frame.1, &other.0)));
    // Asked for the other group by name, it gives nothing away either.
    let theirs = net.asked(1, 0).await;
    let Some(GroupFrame::Hello(mut hellos)) = theirs.into_iter().next() else {
        panic!("no hello")
    };
    hellos[0].group = other;
    let ask = async |frame: GroupFrame| {
        let account = &net.core(1).account;
        let reply = account.group_test_exchange(net.id(0), frame.encode().to_vec());
        GroupReply::decode(&opened(&reply.await.unwrap()).1).unwrap()
    };
    let answer = ask(GroupFrame::Hello(hellos)).await;
    assert!(matches!(answer, GroupReply::Hello(hellos) if hellos.is_empty()));
    let heads = GroupFrame::Heads {
        group: other,
        after: 0,
    };
    assert!(matches!(ask(heads).await, GroupReply::Refused));
    let facts = GroupFrame::Facts {
        group: other,
        skip: 0,
    };
    assert!(matches!(ask(facts).await, GroupReply::Refused));
}

#[tokio::test]
async fn a_member_who_is_no_contact_speaks_kind_19_only() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.link(1, 0).await;
    net.settle().await;
    let ask = async |body: Vec<u8>| {
        let account = &net.core(1).account;
        opened(&account.group_test_exchange(net.id(0), body).await.unwrap())
    };

    let (kind, inner) = ask(envelope(16, &[0])).await;
    let refused = decode_message(&inner).unwrap();
    assert_eq!(kind, 16);
    assert!(matches!(
        refused,
        MessageFrame::Reject(reason) if format!("{reason:?}") == "ContactRequired"
    ));
    let (own, peer) = (net.core(0).peer, net.core(1).peer);
    let conversation = net.store(0).messages().await.unwrap();
    let conversation = conversation.open_dm(own, peer).await.unwrap().id;
    let query = MlsFrame::GroupQuery { conversation };
    let (kind, inner) = ask(query.encode().to_vec()).await;
    assert_eq!(kind, 17);
    let refused = MlsReply::decode(&inner).unwrap();
    assert!(matches!(refused, MlsReply::ContactRequired));

    net.say(1, group, "still here").await;
    net.settle().await;
    assert_eq!(net.texts(0, group).await, ["still here"]);
    assert!(net.linked(0, 1).await);
}

/// The contact is removed from the group too, and its session stays.
#[tokio::test]
async fn the_last_shared_group_ending_closes_the_session() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.core(0)
        .account
        .contact_test_add(net.core(2).peer)
        .await
        .unwrap();
    net.core(2)
        .account
        .contact_test_add(net.core(0).peer)
        .await
        .unwrap();
    net.link(0, 1).await;
    net.link(0, 2).await;
    net.settle().await;

    let mut entries = Vec::new();
    for n in [1, 2] {
        let removal = net.person(0).remove(group, net.core(n).peer);
        entries.push(net.change(0, group, &removal.entry).await);
    }
    let made = net.store(0).group_commit(group, false, NOW * 1000).await;
    entries.extend(made.unwrap().unwrap().entries);
    net.spread(0, group, &entries).await;
    net.settle().await;
    for n in [1, 2] {
        assert!(net.store(n).group_list().await.unwrap().is_empty());
    }
    assert!(net.linked(0, 1).await, "it had time to hear of it");
    net.advance(10_001);
    net.until(async || !net.linked(0, 1).await).await;
    assert!(net.linked(0, 2).await);
    // Its record goes too, so this device does not dial it again.
    let gone = net.id(1);
    let dialed = net
        .core(0)
        .account
        .mls_test_dial(gone.peer, gone.installation);
    assert!(!dialed.await.unwrap());
}

#[tokio::test]
async fn deleting_a_contact_keeps_the_group_and_its_record() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    for (a, b) in [(0, 1), (1, 0)] {
        net.core(a)
            .account
            .contact_test_add(net.core(b).peer)
            .await
            .unwrap();
    }
    let group = net.found(&[0, 1]).await;
    // As the first proof would do for a contact without an invite.
    net.core(0)
        .account
        .refresh_record(net.core(1).peer)
        .await
        .unwrap();
    net.core(1)
        .account
        .refresh_record(net.core(0).peer)
        .await
        .unwrap();
    net.link(0, 1).await;
    net.settle().await;
    net.core(0)
        .account
        .delete_contact(net.core(1).peer)
        .await
        .unwrap();
    net.say(0, group, "after").await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["after"]);
    net.cut(0, 1).await;
    net.link(0, 1).await;
    net.say(1, group, "and back").await;
    net.settle().await;
    assert_eq!(net.texts(0, group).await, ["after", "and back"]);
}

/// The record of the second person names a device that has no leaf, because its app is older.
#[tokio::test]
async fn an_m8_peer_is_asked_once_and_never_sent_kind_19() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1]).await;
    net.core(2).account.group_test_m8_peer(true).await.unwrap();
    net.link(0, 2).await;
    net.settle().await;
    net.say(0, group, "one").await;
    net.advance(600_000);
    net.settle().await;
    assert!(net.linked(0, 2).await);
    net.cut(0, 2).await;
    net.link(0, 2).await;
    net.say(0, group, "two").await;
    net.settle().await;

    assert!(net.linked(0, 2).await);
    let trace = net.trace(0).await;
    assert_eq!(trace.queries, [net.id(2)]);
    assert!(trace.sent.is_empty());
}

#[tokio::test]
async fn a_lost_link_resumes_at_the_cursor() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let mut hashes = Vec::new();
    for n in 0..200 {
        hashes.push(net.write(0, group, &format!("text {n}")).await);
    }
    net.link(1, 0).await;
    net.until(async || net.trace(1).await.taken.len() >= 80)
        .await;
    net.cut(0, 1).await;
    net.settle().await;
    let first = net.trace(1).await;
    assert!(first.taken.len() < 200, "it was cut half way");
    let asked = net.asked(1, 0).await.len();

    net.link(1, 0).await;
    net.settle().await;
    let second = net.trace(1).await;
    let again = &second.came[first.came.len()..];
    assert!(again.iter().all(|hash| count(&first.taken, *hash) == 0));
    assert!(hashes.iter().all(|hash| count(&second.taken, *hash) == 1));
    let frames = net.asked(1, 0).await.split_off(asked);
    let heads = frames.iter().find_map(|frame| match frame {
        GroupFrame::Heads { after, .. } => Some(*after),
        _ => None,
    });
    assert!(heads.unwrap() > 0);
    assert_eq!(net.texts(1, group).await.len(), 200);
}

#[tokio::test]
async fn unknown_or_oversized_kind_19_is_refused_without_closing() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.link(1, 0).await;
    net.settle().await;
    let ask = async |body: Vec<u8>| {
        let account = &net.core(1).account;
        let (kind, inner) = opened(&account.group_test_exchange(net.id(0), body).await.unwrap());
        assert_eq!(kind, 19);
        GroupReply::decode(&inner).unwrap()
    };
    let put = GroupFrame::Put {
        group,
        entries: vec![vec![1]; 17],
    };
    let frames = [
        envelope(19, &[]),
        envelope(19, &[0x82, 1, 99]),
        envelope(19, &vec![0; 61_440]),
        // More entries than one turn of the other device takes.
        put.encode().to_vec(),
        // Entries nobody can read.
        GroupFrame::Put {
            group,
            entries: vec![vec![1], vec![0x82, 1, 99]],
        }
        .encode()
        .to_vec(),
    ];
    for body in frames {
        assert!(matches!(ask(body).await, GroupReply::Refused));
    }
    // Too long, though each of its entries is good.
    let (mut entries, mut long) = (Vec::new(), Vec::new());
    while long.len() <= 61_440 {
        let size = if entries.len() < 3 { 3_900 } else { 900 };
        let hash = net.write(1, group, &"-".repeat(size)).await;
        let store = net.store(1);
        let bodies = store.group_bodies(group, net.id(0), &[hash]).await;
        entries.extend(bodies.unwrap());
        let entries = entries.clone();
        long = GroupFrame::Put { group, entries }.encode().to_vec();
    }
    assert!(entries.len() <= 16);
    assert!(matches!(ask(long).await, GroupReply::Refused));
    assert!(net.texts(0, group).await.is_empty());
    assert!(net.linked(0, 1).await);
    net.say(1, group, "fine").await;
    net.settle().await;
    assert_eq!(net.texts(0, group).await, ["fine"]);
}

/// An entry that cannot be read stays in front of the cursor. It is asked for once in each session,
/// and what comes after it is taken.
#[tokio::test]
async fn an_unreadable_entry_is_asked_for_once_a_session() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.write(0, group, "before").await;
    let junk = net.store(0).group_plant(group, b"junk").await.unwrap();
    net.write(0, group, "after").await;
    net.link(1, 0).await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["before", "after"]);
    assert_eq!(count(&net.trace(1).await.came, junk), 1);

    // A Commit that comes without its change makes it go through the log again in this session.
    let removal = net.person(0).remove(group, net.core(2).peer);
    let removal = net.change(0, group, &removal.entry).await;
    let made = net.store(0).group_commit(group, false, NOW * 1000).await;
    let made = made.unwrap().unwrap().entries;
    net.spread(0, group, &made).await;
    net.settle().await;
    let trace = net.trace(1).await;
    assert_eq!(count(&trace.came, removal), 1);
    let heads = |frame: &&GroupFrame| matches!(frame, GroupFrame::Heads { .. });
    assert!(net.asked(1, 0).await.iter().filter(heads).count() > 2);
    net.say(0, group, "later").await;
    net.advance(600_000);
    net.settle().await;
    assert_eq!(count(&net.trace(1).await.came, junk), 1);

    net.cut(0, 1).await;
    net.link(1, 0).await;
    net.settle().await;
    let came = net.trace(1).await.came;
    assert_eq!(count(&came, junk), 2);
    assert_eq!(net.texts(1, group).await, ["before", "after", "later"]);
}

/// `0` does not know yet that `2` has a leaf, so it may not take the Commit that says so from `2`.
/// It does not ask for it again and again, and it has not lost what `2` wrote.
#[tokio::test]
async fn a_refused_entry_is_asked_for_again_when_the_group_changes() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1]).await;
    net.admit(group, 1, &[2]).await;
    net.reread(group, &[1, 2]).await;
    let text = net.write(2, group, "from my other device").await;
    net.link(2, 0).await;
    net.settle().await;
    let bodies = |frame: &&GroupFrame| matches!(frame, GroupFrame::Bodies { .. });
    let asked = net.asked(0, 2).await.iter().filter(bodies).count();
    assert!(asked > 0);
    net.advance(600_000);
    net.settle().await;
    let again = net.asked(0, 2).await.iter().filter(bodies).count();
    assert_eq!(again, asked);
    assert!(net.texts(0, group).await.is_empty());
    let cursor = net.store(0).group_cursor(group, net.id(2)).await.unwrap();
    let heads = net.store(2).group_heads(group, net.id(0)).await.unwrap();
    assert!(heads.iter().any(|head| head.1 == text && head.0 > cursor));
    assert!(net.linked(0, 2).await);

    net.link(1, 0).await;
    net.settle().await;
    assert_eq!(net.texts(0, group).await, ["from my other device"]);
}

/// `1` was off when `2` came in, so it does not know that `2` may give anything. It learns that
/// from `0` and then takes what `2` has, on the session that is up.
#[tokio::test]
async fn a_new_member_is_heard_as_soon_as_it_is_known() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    net.admit(group, 0, &[2]).await;
    net.reread(group, &[0, 2]).await;
    net.write(2, group, "I am new").await;
    net.link(2, 1).await;
    net.settle().await;
    assert!(net.texts(1, group).await.is_empty());
    assert!(net.trace(1).await.sent.is_empty(), "a stranger so far");

    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["I am new"]);
}

/// The Commit that removed `2` was made while it was off, by a device it has no session with, and
/// `1` started again since.
#[tokio::test]
async fn a_removed_device_hears_of_it_from_any_member() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.write(0, group, "before").await;
    let removal = net.person(0).remove(group, net.core(2).peer);
    net.change(0, group, &removal.entry).await;
    let made = net.store(0).group_commit(group, false, NOW * 1000).await;
    made.unwrap().unwrap();
    net.write(0, group, "after").await;
    net.reread(group, &[0]).await;
    net.link(0, 1).await;
    net.settle().await;
    net.stop(1).await;
    net.start(1).await;

    net.link(2, 1).await;
    net.settle().await;
    assert!(net.store(2).group_list().await.unwrap().is_empty());
    assert_eq!(net.texts(2, group).await, ["before"]);
    net.advance(10_001);
    net.until(async || !net.linked(1, 2).await).await;
}

/// A text written without a session is sent once another device has it.
#[tokio::test]
async fn a_text_counts_as_sent_when_somebody_fetched_it() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    net.write(0, group, "offline").await;
    net.store(0).group_queue_texts(group).await.unwrap();
    let state = async || {
        let messages = net.core(0).account.messages();
        let page = messages.load_messages(group, None, 50).await.unwrap();
        page.items[0].state
    };
    assert_eq!(state().await, DeliveryState::Queued);
    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(state().await, DeliveryState::SentDirect);
}

/// A member recovered the account: another generation and another device. For a contact that is a
/// conflict to look at, for a member it is the record the whole group goes by.
#[tokio::test]
async fn the_newest_record_of_a_member_is_followed() {
    for contact in [false, true] {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        let group = net.found(&[0, 1, 2]).await;
        if contact {
            net.core(0)
                .account
                .contact_test_add(net.core(1).peer)
                .await
                .unwrap();
        }
        let new = net.person(1).device(150);
        let dial = async || {
            let account = &net.core(0).account;
            account
                .mls_test_dial(new.peer, new.installation)
                .await
                .unwrap()
        };
        assert!(!dial().await);
        let newer = net.person(1).published(&recovered(2, &[150], 5));
        let older = net.person(1).published(&recovered(2, &[151], 3));
        for record in [newer, older] {
            net.change(0, group, &record.entry).await;
            net.reread(group, &[0]).await;
        }
        assert_eq!(dial().await, !contact);
        // A contact's record changes only by the rules for contacts, and so until it is none.
        if contact {
            let account = &net.core(0).account;
            account.delete_contact(net.core(1).peer).await.unwrap();
            net.settle().await;
            assert!(dial().await);
        }
    }
}

/// A device that gives for long does not keep the others from giving. Its texts fill several frames.
#[tokio::test]
async fn a_long_giver_lets_the_others_give() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    for n in 0..200 {
        let body = format!("long {n} {}", "-".repeat(1_000));
        net.write(0, group, &body).await;
    }
    net.write(1, group, "short").await;
    net.link(2, 0).await;
    net.until(async || !net.trace(2).await.taken.is_empty())
        .await;
    net.link(2, 1).await;
    net.until(async || {
        net.advance(1_000);
        let short = net.texts(2, group).await;
        short.iter().any(|text| text == "short")
    })
    .await;
    assert!(net.texts(2, group).await.len() < 201);
    net.settle().await;
    assert_eq!(net.texts(2, group).await.len(), 201);
    let came = net.trace(2).await.came;
    assert!(came.iter().all(|hash| count(&came, *hash) == 1));
}

#[tokio::test]
async fn a_long_catch_up_does_not_hold_up_a_direct_text() {
    const ENTRIES: usize = 3_000;
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (a, b) = (net.core(1), net.core(2));
    link(a, b).await;
    befriend(a, b).await;
    befriend(b, a).await;
    a.account.connect_account(b.peer).await.unwrap();
    let direct = conversation(a, b).await;
    conversation(b, a).await;
    grouped(a, b, direct).await;

    let group = net.found(&[0, 1]).await;
    for n in 0..ENTRIES {
        net.write(0, group, &format!("text {n}")).await;
    }
    net.link(1, 0).await;
    net.until(async || net.trace(1).await.taken.len() > 50)
        .await;
    let mut slowest = Duration::ZERO;
    for n in 0..3 {
        let start = tokio::time::Instant::now();
        let sent = send(a, b, n, "in between").await;
        while !page(b, direct).await.iter().any(|m| m.key == sent.key) {
            assert!(start.elapsed() < Duration::from_secs(2));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        slowest = slowest.max(start.elapsed());
    }
    let taken = net.trace(1).await.taken.len();
    assert!(taken < ENTRIES, "it was still catching up");
    let start = tokio::time::Instant::now();
    net.until(async || net.trace(1).await.taken.len() >= ENTRIES)
        .await;
    eprintln!(
        "slowest {slowest:?}, {taken} then, rest in {:?}",
        start.elapsed()
    );
}

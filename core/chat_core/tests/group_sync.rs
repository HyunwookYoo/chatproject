#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! Member devices that bring each other's group entries up to date over their own sessions (M9
//! design 9.1, 9.2, 11).
include!("support/group_network.rs");

use chat_core::storage_fixture::{MessageFrame, MlsFrame, decode_message};

/// The record of an account that nobody here has met.
fn record_of_somebody(secret: [u8; 32]) -> SignedPacket {
    let keys = derive_account(&Secret32::from(secret)).unwrap();
    let device = derive_device(Secret32::from(secret)).unwrap();
    let record = IdentityRecord {
        issued_at: NOW,
        expires_at: NOW + 600,
        generation: Generation([1; 16]),
        devices: vec![RecordDevice {
            installation_id: device.installation_id(),
            transport_public_key: device.transport_public_key(),
            kind: DeviceKind::Desktop,
        }],
    };
    record_packet(&keys, &record, NOW * 1_000_000).unwrap()
}

fn somebody(n: u32) -> SignedPacket {
    let mut secret = [200; 32];
    secret[..4].copy_from_slice(&n.to_be_bytes());
    record_of_somebody(secret)
}

/// The accounts of which `n` keeps the record.
async fn recorded(net: &GroupNet, n: usize) -> BTreeSet<PeerId> {
    let records = net.core(n).view().await.remote_records;
    records.into_iter().map(|record| record.peer).collect()
}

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

/// The others name the entries only when the maker's are there. They hold each question for some
/// seconds. If the entries took longer than that on this computer, the run says nothing, and there is
/// another one with more time.
#[tokio::test]
async fn entries_pushed_live_are_downloaded_once() {
    for seconds in [1, 4, 16, 64] {
        let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
        let group = net.found(&[0, 1, 2, 3]).await;
        net.link_all().await;
        net.settle().await;
        let slow = Duration::from_secs(seconds);
        for n in 1..4 {
            net.core(n).account.group_test_slow(slow).await.unwrap();
        }
        let start = tokio::time::Instant::now();
        let mut hashes = Vec::new();
        for n in 0..5 {
            hashes.push(net.say(0, group, &format!("text {n}")).await);
        }
        net.until(async || {
            let mut all = true;
            for n in 1..4 {
                all &= net.texts(n, group).await.len() == 5;
            }
            all
        })
        .await;
        if start.elapsed() >= slow {
            continue;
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
            let counts: Vec<_> = hashes.iter().map(|hash| count(&came, *hash)).collect();
            assert_eq!(counts, [1; 5], "{n}");
        }
        return;
    }
    panic!("the maker's entries took more than a minute");
}

/// `2` is only connected to `1`, which names what came together in one frame.
#[tokio::test]
async fn entries_of_one_put_are_named_in_one_frame() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1, 2]).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    net.settle().await;
    let mut texts = Vec::new();
    for n in 0..16 {
        texts.push(net.write(0, group, &format!("text {n}")).await);
    }
    net.spread(0, group, &texts).await;
    net.settle().await;
    let news = net.asked(1, 2).await.into_iter().filter_map(|frame| {
        let GroupFrame::News { hashes, .. } = frame else {
            return None;
        };
        Some(hashes.len())
    });
    assert_eq!(news.collect::<Vec<_>>(), [16]);
    assert_eq!(net.texts(2, group).await.len(), 16);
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

/// `1` was off while somebody's devices changed 21 times. It hears of the records before it has the
/// Commits that name them, and cannot keep so many that count for nothing. The one device that gives is
/// asked for them once more, also if whichever answer did not come.
#[tokio::test]
async fn one_giver_is_enough_for_commits_that_name_what_counts_no_more() {
    for answers in 0..12 {
        catches_up_with_21_records(answers).await;
    }
}
async fn catches_up_with_21_records(answers: usize) {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let (store, wall) = (net.store(0), NOW * 1_000);
    let somebody = TestPerson::new(60);
    let accept = somebody.accept(group, "s", &net.person(0), StayId(group.0), &[]);
    net.change(0, group, &accept.entry).await;
    let mut ids = vec![accept.id];
    // They come in the order of their ids. The one that the first Commit names is among those that go.
    let first = (60..=255).map(|seed| somebody.record(&[seed], 19));
    let first = first.min_by_key(|record| record.id).unwrap();
    let others = (20..40).map(|seq| somebody.record(&[seq as u8], seq));
    for record in std::iter::once(first).chain(others) {
        net.change(0, group, &record.entry).await;
        ids.push(record.id);
        ids.sort();
        store
            .group_make(group, None, &[], &[], &ids, wall)
            .await
            .unwrap();
        ids.clear();
    }
    net.reread(group, &[0]).await;
    let account = &net.core(0).account;
    account.group_test_busy_after(answers).await.unwrap();
    net.link(0, 1).await;
    net.settle_after(500).await;
    let tip = async |n| net.store(n).group_status(group).await.unwrap().tip.commits.pop();
    assert_eq!(tip(1).await.unwrap().0, 22, "{answers}");
    assert_eq!(tip(1).await, tip(0).await);
}

#[tokio::test]
async fn changes_come_before_messages() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let text = net.write(0, group, "written first").await;
    let title = net.person(0).rename(group, 2, "climbing");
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
    // Who is greeted before it said `Hello` says none: its answer has the same in it.
    let asked = [net.asked(0, 1).await, net.asked(1, 0).await].concat();
    let hello = asked.into_iter().find_map(|frame| match frame {
        GroupFrame::Hello(hellos) => Some(hellos),
        _ => None,
    });
    let mut hellos = hello.expect("no hello");
    let ask = async |frame: GroupFrame| {
        let account = &net.core(1).account;
        let reply = account.group_test_exchange(net.id(0), frame.encode().to_vec());
        GroupReply::decode(&opened(&reply.await.unwrap()).1).unwrap()
    };
    let answer = ask(GroupFrame::Hello(hellos.clone())).await;
    let GroupReply::Hello(named) = answer else {
        panic!("no answer to a hello")
    };
    assert_eq!(named.iter().map(|hello| hello.group).collect::<Vec<_>>(), [shared]);
    hellos[0].group = other;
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
        epoch: 0,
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

/// The list of 0 changes while it has a session with 2, a device of the member 1 that is not in the group.
/// 0 asks over that session whether 2 knows groups, and 2 refuses it because the proof is of the old
/// list. That says nothing about the app of 2, which gets the group over the next session.
#[tokio::test]
async fn a_question_on_a_stale_session_does_not_make_the_app_an_older_one() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    for (n, other) in [(0, 2), (2, 0)] {
        // No introduction, so 0 never heard of the app of 2.
        net.core(n).account.intro_test_hold(true).await.unwrap();
        befriend(net.core(n), net.core(other)).await;
        let peer = net.id(other).peer;
        net.core(n).account.refresh_record(peer).await.unwrap();
    }
    net.link(0, 2).await;
    net.settle().await;
    let (own, account) = (net.id(0).peer, &net.core(0).account);
    publish(&net.backend, 1, &record(1, &[100], 1));
    net.until(async || {
        let _ = account.refresh_record(own).await;
        !net.sees(2, 0).await
    })
    .await;
    assert!(net.sees(0, 2).await, "0 was told nothing");
    assert!(net.trace(0).await.queries.is_empty());

    net.found(&[0, 1]).await;
    net.until(async || !net.trace(0).await.queries.is_empty()).await;
    net.settle().await;
    net.connected(0, 2).await;
    net.until(async || !net.asked(0, 2).await.is_empty()).await;
}

/// The person deleted 1, and the two are still in a group. 1 refuses a frame of 0 because its proof is of
/// the old list. 0 does not dial it over that, as it does with a contact.
#[tokio::test]
async fn a_refused_proof_brings_no_dial_to_a_deleted_contact() {
    for deleted in [false, true] {
        let net = GroupNet::new(&[&[0], &[1]]).await;
        for (n, other) in [(0, 1), (1, 0)] {
            let (account, peer) = (&net.core(n).account, net.id(other).peer);
            account.contact_test_add(peer).await.unwrap();
            account.refresh_record(peer).await.unwrap();
        }
        let group = net.found(&[0, 1]).await;
        net.link(0, 1).await;
        net.settle().await;
        let (own, account) = (net.id(0).peer, &net.core(0).account);
        if deleted {
            account.delete_contact(net.id(1).peer).await.unwrap();
        }
        publish(&net.backend, 1, &record(1, &[100], 1));
        net.until(async || {
            let _ = account.refresh_record(own).await;
            let _ = net.core(1).account.refresh_record(own).await;
            !net.sees(1, 0).await
        })
        .await;
        assert!(net.sees(0, 1).await, "0 was told nothing");

        net.say(0, group, "one").await;
        // No clock moves, so nothing else is due.
        let mut dialed = false;
        let mut ended = None;
        net.until(async || {
            dialed |= net.is_dialing(0, 1).await || net.linked(0, 1).await;
            if !net.sees(0, 1).await {
                ended.get_or_insert_with(std::time::Instant::now);
            }
            dialed || ended.is_some_and(|at| at.elapsed() > Duration::from_secs(1))
        })
        .await;
        assert_eq!(dialed, !deleted);
    }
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
    let junk = net
        .store(0)
        .group_plant(group, b"junk", false)
        .await
        .unwrap();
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

/// What is left out stays in front of the cursor, however many pages of the log after it are here: an
/// entry that cannot be read, and one that the giver names but does not give, because it fits into
/// no frame. It is asked for once a session. Later sessions repeat the hashes after it and no body.
#[tokio::test]
async fn an_entry_that_was_left_out_is_not_passed_by_later_pages() {
    for left_out in [b"junk".to_vec(), vec![1; 61_440]] {
        let net = GroupNet::new(&[&[0], &[1]]).await;
        let group = net.found(&[0, 1]).await;
        let (store, me, giver) = (net.store(0), net.id(1), net.id(0));
        // It is the last one of the first page.
        let mut texts = Vec::new();
        let start = net.store(1).group_cursor(group, giver).await.unwrap();
        let heads = store.group_heads(group, me).await.unwrap();
        for _ in heads.iter().filter(|head| head.0 > start).count()..511 {
            texts.push(net.write(0, group, "text").await);
        }
        let hash = store.group_plant(group, &left_out, false).await.unwrap();
        for _ in 0..600 {
            texts.push(net.write(0, group, "text").await);
        }
        let heads = store.group_heads(group, me).await.unwrap();
        let at = heads.iter().find(|head| head.1 == hash).unwrap().0;
        for session in 1..=3 {
            net.link(1, 0).await;
            net.settle().await;
            let asked = async || {
                let frames = net.asked(1, 0).await.into_iter();
                let bodies = frames.filter_map(|frame| match frame {
                    GroupFrame::Bodies { hashes, .. } => Some(hashes),
                    _ => None,
                });
                bodies.filter(|hashes| hashes.contains(&hash)).count()
            };
            let once = asked().await;
            // Each of these makes it go through the log again.
            for _ in 0..4 {
                let hello = GroupFrame::Hello(vec![GroupHello {
                    group,
                    tip: CommitHash([8; 32]),
                    epoch: 3,
                    facts: [9; 32],
                    online: Vec::new(),
                }]);
                let account = &net.core(0).account;
                let hello = account.group_test_exchange(me, hello.encode().to_vec());
                hello.await.unwrap();
                net.settle().await;
            }
            assert_eq!(asked().await, once, "session {session}");
            let came = net.trace(1).await.came;
            let once = texts.iter().filter(|text| count(&came, **text) == 1);
            assert_eq!(once.count(), texts.len(), "session {session}");
            let cursor = net.store(1).group_cursor(group, giver).await.unwrap();
            assert!(start < cursor && cursor < at, "{cursor} {at}");
            net.cut(0, 1).await;
        }
    }
}

/// The giver is busy once while two groups come from it. Both go on after a while.
#[tokio::test]
async fn a_busy_answer_holds_up_no_other_group() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let groups = [net.found(&[0, 1]).await, net.found(&[0, 1]).await];
    net.link(1, 0).await;
    net.settle().await;
    net.cut(0, 1).await;
    for group in groups {
        for n in 0..300 {
            net.write(0, group, &format!("text {n}")).await;
        }
    }
    let account = &net.core(0).account;
    account.group_test_busy_after(8).await.unwrap();
    net.link(1, 0).await;
    net.settle_after(1_000).await;
    let [first, second] = groups.map(|group| net.texts(1, group));
    assert_eq!((first.await.len(), second.await.len()), (300, 300));
}

/// The person is out of a group that both devices were still coming into. That ends no session
/// between them, which carries more than groups.
#[tokio::test]
async fn my_own_devices_keep_their_session_when_i_leave() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0]).await;
    let (me, founder) = (net.person(1), net.person(0));
    let accept = me.accept(group, "me", &founder, StayId(group.0), &[]);
    let record = me.published(&net.records[&net.cores[1].account]);
    for entry in [&accept.entry, &record.entry] {
        net.change(0, group, entry).await;
    }
    for n in [1, 2] {
        let store = net.store(n);
        store.group_ask(group, NOW * 1000).await.unwrap();
        carry(group, &net.store(0), &store, NOW * 1000)
            .await
            .unwrap();
    }
    net.reread(group, &[1, 2]).await;
    net.link(2, 1).await;
    net.settle().await;
    let removal = founder.remove(group, net.core(1).peer);
    net.change(1, group, &removal.entry).await;
    net.reread(group, &[1]).await;
    net.cut(1, 2).await;
    let asked = net.asked(2, 1).await.len();
    net.link(2, 1).await;
    net.settle().await;
    // `1` answers it as one that is out of the group.
    let since = &net.asked(2, 1).await[asked..];
    assert!(
        since
            .iter()
            .any(|frame| matches!(frame, GroupFrame::Hello(_)))
    );
    net.advance(10_001);
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(net.linked(1, 2).await);
    }
}

/// `2` is in no group. It cannot tell a group that is here from one that is not, whether the asked
/// device is a member or still comes in.
#[tokio::test]
async fn a_stranger_learns_nothing_of_a_group_by_its_id() {
    let net = GroupNet::new(&[&[0], &[1], &[2], &[3]]).await;
    let group = net.found(&[0, 1]).await;
    net.store(3).group_ask(group, NOW * 1000).await.unwrap();
    net.reread(group, &[3]).await;
    let stranger = net.person(2);
    let hash = EntryHash([7; 32]);
    let frames = |group: GroupId| {
        let put = |entries| GroupFrame::Put { group, entries };
        let news = |hashes| GroupFrame::News { group, hashes };
        let hello = GroupHello {
            group,
            tip: CommitHash([8; 32]),
            epoch: 3,
            facts: [9; 32],
            online: Vec::new(),
        };
        vec![
            GroupFrame::Hello(vec![hello]),
            GroupFrame::Facts {
                group,
                skip: 0,
                epoch: 0,
            },
            GroupFrame::Heads { group, after: 0 },
            GroupFrame::Bodies {
                group,
                hashes: vec![hash],
            },
            put(vec![]),
            put(vec![stranger.rename(group, 5, "mine").entry]),
            put(vec![b"junk".to_vec()]),
            news(vec![]),
            news(vec![hash]),
            GroupFrame::StateInfo { group },
            GroupFrame::Plain { group, hash },
        ]
    };
    let account = &net.core(2).account;
    for n in [0, 3] {
        account.refresh_record(net.core(n).peer).await.unwrap();
        net.link(2, n).await;
        let none = ConversationId([5; 32]);
        for (here, elsewhere) in frames(group).into_iter().zip(frames(none)) {
            let ask = |frame: &GroupFrame| {
                account.group_test_exchange(net.id(n), frame.encode().to_vec())
            };
            let answers = (ask(&here).await.unwrap(), ask(&elsewhere).await.unwrap());
            assert_eq!(answers.0, answers.1, "{here:?} to {n}");
        }
    }
}

/// `1` came in after the first text, which was written while nobody else was in, and may not have it. That
/// it gets a list with that text in it does not make the text sent.
#[tokio::test]
async fn a_text_that_was_not_given_does_not_count_as_sent() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0]).await;
    let before = net.write(0, group, "before").await;
    net.admit(group, 0, &[1]).await;
    net.reread(group, &[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    let after = net.write(0, group, "after").await;
    net.store(0).group_queue_texts(group).await.unwrap();
    net.spread(0, group, &[before, after]).await;
    net.settle().await;
    assert_eq!(net.texts(1, group).await, ["after"]);
    let messages = net.core(0).account.messages();
    let page = messages.load_messages(group, None, 50).await.unwrap();
    let state = |body: &str| page.items.iter().find(|m| m.body == body).unwrap().state;
    assert_eq!(state("after"), DeliveryState::SentDirect);
    assert_eq!(state("before"), DeliveryState::Queued);
}

/// The account state is full, so the record of a member has no place. That is said, and the group
/// goes on without a way to that member.
#[tokio::test]
async fn a_member_record_without_a_place_is_refused() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    let account = &net.core(0).account;
    let records = (0..1_000u32).map(somebody);
    account.group_test_keep(records.collect()).await.unwrap();
    let group = net.found(&[0, 1]).await;
    let member = net.core(1).peer;
    let hash = chat_core::account::record_hash(&net.records[&2]);
    let refused = account.confirm_remote_record(member, hash).await;
    assert_eq!(refused.unwrap_err().code, ErrorCode::StorageFull);
    let refused = account.refresh_record(member).await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::StorageFull);
    net.say(0, group, "still here").await;
    net.settle().await;
    assert_eq!(net.store(0).group_list().await.unwrap(), [group]);
}

/// Records of other accounts fill every place. A contact's takes one of them, whether the record comes
/// before the contact or after.
#[tokio::test]
async fn a_contacts_record_always_fits() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let account = &net.core(0).account;
    let records = (0..1_000u32).map(somebody);
    account.group_test_keep(records.collect()).await.unwrap();
    let [after, before] = [1, 2].map(|n| net.core(n).peer);
    account.contact_test_add(after).await.unwrap();
    account.refresh_record(after).await.unwrap();
    assert!(recorded(&net, 0).await.contains(&after));
    assert_eq!(recorded(&net, 0).await.len(), 1_000);

    link(net.core(2), net.core(0)).await;
    let them = &net.core(2).account;
    them.contact_test_add(net.core(0).peer).await.unwrap();
    them.refresh_record(net.core(0).peer).await.unwrap();
    net.dial(2, 0).await;
    net.connected(2, 0).await;
    assert!(!recorded(&net, 0).await.contains(&before), "nobody knows it yet");
    account.contact_test_add(before).await.unwrap();
    let kept = recorded(&net, 0).await;
    assert!(kept.contains(&after) && kept.contains(&before));
    assert_eq!(kept.len(), 1_000);
}

/// A member makes up 200 people. Their records take no place in the account, but for those who ask for a
/// leaf, and these are no more than a group can have, also when others ask later. Whoever has a leaf takes
/// the place of one who only asks.
#[tokio::test]
async fn made_up_people_take_no_place_from_members() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    let status = net.store(0).group_status(group).await.unwrap();
    let hostile = net.person(1);
    let stay = *status.roster.people[&hostile.peer()].stays.first().unwrap();
    let account = &net.core(0).account;
    let (mut made_up, mut asks) = (Vec::new(), Vec::new());
    for seed in 50..250 {
        let person = TestPerson::new(seed);
        let device = person.rogue(group, seed, person.device(seed).installation, seed);
        made_up.push(person.accept(group, "made up", &hostile, stay, &[]).entry);
        made_up.push(person.record(&[seed], 10).entry);
        asks.push((person.peer(), device.ask(1_000, 3_600)));
    }
    net.store(0).group_know(group, &made_up).await.unwrap();
    net.reread(group, &[0]).await;
    net.settle().await;
    let member = net.core(1).peer;
    assert_eq!(recorded(&net, 0).await, BTreeSet::from([member]));

    account.group_test_never_commit(true).await.unwrap();
    // The later ones go before the others.
    asks.sort_by_key(|ask| std::cmp::Reverse(ask.0));
    for some in asks.chunks(100) {
        for (_, ask) in some {
            net.change(0, group, ask).await;
        }
        net.reread(group, &[0]).await;
        net.settle().await;
        // With this device's own person that makes 50.
        assert_eq!(recorded(&net, 0).await.len(), 49);
    }
    let records = (0..951u32).map(somebody);
    account.group_test_keep(records.collect()).await.unwrap();
    assert_eq!(recorded(&net, 0).await.len(), 1_000);

    // The Commit takes in nobody but this one.
    let guest = net.person(2);
    let accept = guest.accept(group, "2", &net.person(0), StayId(group.0), &[]);
    let record = guest.published(&net.records[&3]);
    let join = net.store(2).group_ask(group, NOW * 1_000).await.unwrap();
    for entry in [&accept.entry, &record.entry, &join] {
        net.change(0, group, entry).await;
    }
    let mut ids = [accept.id, record.id];
    ids.sort();
    let (store, wall) = (net.store(0), NOW * 1_000);
    store
        .group_make(group, None, &[join], &[], &ids, wall)
        .await
        .unwrap();
    net.reread(group, &[0]).await;
    net.settle().await;
    let kept = recorded(&net, 0).await;
    assert_eq!(kept.len(), 1_000);
    assert!(kept.contains(&member) && kept.contains(&net.core(2).peer));
}

/// Somebody has a leaf in one group and none in another, which is read first at a start. The account keeps
/// the record, also when the other group cannot be read after that.
#[tokio::test]
async fn a_start_keeps_the_record_of_whoever_has_a_leaf_in_a_later_group() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let group = net.found(&[0, 1]).await;
    let first = loop {
        let first = net.found(&[0]).await;
        if first < group {
            break first;
        }
    };
    let member = net.person(1);
    let accept = member.accept(first, "1", &net.person(0), StayId(first.0), &[]);
    net.change(0, first, &accept.entry).await;
    net.reread(first, &[0]).await;
    assert!(recorded(&net, 0).await.contains(&member.peer()));
    net.store(0).group_spoil(group).await.unwrap();
    net.stop(0).await;
    net.start(0).await;
    net.turn(0).await;
    assert!(recorded(&net, 0).await.contains(&member.peer()));
}

/// A group whose changes cannot be read does not keep a contact.
#[tokio::test]
async fn a_contact_goes_also_when_a_group_cannot_be_read() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    let peer = net.core(1).peer;
    net.core(0).account.contact_test_add(peer).await.unwrap();
    let group = net.found(&[0, 1]).await;
    net.store(0).group_spoil(group).await.unwrap();
    net.stop(0).await;
    net.start(0).await;
    let account = &net.core(0).account;
    account.delete_contact(peer).await.unwrap();
    assert!(account.contacts().await.unwrap().is_empty());
}

/// `0` does not know yet that `2` has a leaf, so it may not take the Commit that says so from `2`.
/// All that `2` said is that it is where `0` is, as before it came in. So `0` does not ask for the
/// Commit again and again, and it has not lost what `2` wrote.
#[tokio::test]
async fn a_refused_entry_is_asked_for_again_when_the_group_changes() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    let group = net.found(&[0, 1]).await;
    net.admit(group, 1, &[2]).await;
    net.reread(group, &[1, 2]).await;
    let text = net.write(2, group, "from my other device").await;
    let old = net.store(0).group_status(group).await.unwrap().tip.commits;
    let old = net.store(2).group_claim(group, old).await.unwrap();
    net.core(2).account.group_test_claim(old).await.unwrap();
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
    // It hears first that it is out. From then on it takes no text, not even one from before.
    assert!(net.texts(2, group).await.is_empty());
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
    let trace = net.trace(1).await;
    let taken = trace.taken.len();
    assert!(taken < ENTRIES, "it was still catching up");
    assert_eq!(trace.turns.iter().max(), Some(&16));
    let start = tokio::time::Instant::now();
    net.until(async || net.trace(1).await.taken.len() >= ENTRIES)
        .await;
    eprintln!(
        "slowest {slowest:?}, {taken} then, rest in {:?}",
        start.elapsed()
    );
}

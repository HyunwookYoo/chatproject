#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A person founds a group, invites contacts over their 1:1 conversations, they accept, and all
//! their devices get in (M9 design 8). Everything goes through the public API, and the cores find
//! their way with what is in their databases.
include!("support/group_people.rs");

#[tokio::test]
async fn create_invite_accept_and_all_see_the_same_members() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    let founder = net.view(0, group).await.unwrap();
    assert_eq!(founder.title, "hiking");
    assert!(founder.i_am_owner && !founder.connecting && !founder.full);
    assert_eq!(
        BTreeSet::from_iter(founder.invited),
        BTreeSet::from([net.id(1).peer, net.id(2).peer])
    );

    for n in [1, 2] {
        let key = net.invite_at(n, 0).await;
        let card = net.card(n, key).await;
        assert_eq!(
            (card.inviter, card.state),
            (net.id(0).peer, InviteState::Open)
        );
        assert_eq!(
            (&card.title[..], &card.names[..], card.count),
            ("hiking", &[net.name(0)][..], 1)
        );
        assert_eq!(net.accept(n, key).await, group);
        assert_eq!(net.card(n, key).await.state, InviteState::Joined);
        // Again is not another time.
        assert_eq!(net.accept(n, key).await, group);
        net.all_in(group, &[n]).await;
    }
    net.link(1, 2).await;
    net.settle_after(500).await;
    net.pass_until(async || net.members(1, group).await.len() == 3)
        .await;
    let members = net.members(0, group).await;
    let all = BTreeSet::from_iter([0, 1, 2].map(|n| (net.id(n).peer, net.name(n), n == 0)));
    assert_eq!(BTreeSet::from_iter(members.clone()), all);
    let leaves = net.leaves(0, group).await;
    assert_eq!(leaves.len(), 3);
    for n in [0, 1, 2] {
        assert_eq!(net.members(n, group).await, members);
        assert_eq!(net.leaves(n, group).await, leaves);
        let view = net.view(n, group).await.unwrap();
        assert!(view.invited.is_empty());
        assert_eq!(view.i_am_owner, n == 0);
        for member in view.members {
            assert_eq!(member.me, member.peer == net.id(n).peer);
            let contact = !member.me && (n == 0 || member.peer == net.id(0).peer);
            assert_eq!(member.contact, contact);
        }
    }
    // A text goes through, so the keys fit too.
    net.say(1, group, "hello").await;
    net.settle().await;
    assert_eq!(net.texts(2, group).await, ["hello"]);
}

/// Two cores of two people in one group, and a third person whom the first one invited.
async fn invited() -> (GroupNet, GroupId, MessageKey) {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    let invite = vec![net.id(2).peer];
    let groups = net.core(0).account.groups();
    groups.invite(group, invite).await.unwrap();
    let key = net.invite_at(2, 0).await;
    (net, group, key)
}

#[tokio::test]
async fn nobody_is_in_before_accepting() {
    let (net, group, key) = invited().await;
    net.go_on(10).await;
    let guest = net.id(2).peer;
    let (founder, member) = (
        net.view(0, group).await.unwrap(),
        net.view(1, group).await.unwrap(),
    );
    assert_eq!((founder.members.len(), member.members.len()), (2, 2));
    assert_eq!(founder.invited, [guest]);
    // The other member does not hear whom the founder asked, not even in what it stores.
    assert!(member.invited.is_empty());
    let mut given = Vec::new();
    for hash in net.store(0).group_facts(group, net.id(1)).await.unwrap() {
        let store = net.store(0);
        given.extend(store.group_bodies(group, net.id(1), &[hash]).await.unwrap());
    }
    assert!(!given.is_empty());
    assert!(!given.iter().any(|entry| contains(entry, &guest.0)));
    assert!(net.view(2, group).await.is_none());
    assert_eq!(net.card(2, key).await.state, InviteState::Open);
}

#[tokio::test]
async fn declining_tells_nobody() {
    let (net, group, key) = invited().await;
    net.go_on(5).await;
    // Some requests go out again and again, whatever the user does.
    let sent = async || BTreeSet::from_iter(frames(net.core(2)).await);
    let before = sent().await;
    let groups = net.core(2).account.groups();
    groups.decline(key).await.unwrap();
    net.go_on(30).await;
    assert_eq!(sent().await, before);
    assert_eq!(net.trace(2).await.sent, []);
    assert_eq!(net.card(2, key).await.state, InviteState::Declined);
    assert!(groups.join(key, "guest".into()).await.is_err());
    // The one who invited sees nothing of it, and nobody else ever knew.
    assert_eq!(net.view(0, group).await.unwrap().invited, [net.id(2).peer]);
    assert_eq!(net.view(1, group).await.unwrap().members.len(), 2);
}

#[tokio::test]
async fn an_expired_invite_shows_no_join_and_a_late_answer_counts_for_7_days() {
    // How many days ago the invite was made and accepted, and whether its answer still counts.
    for (made, accepted, counts) in [(13, 7, true), (15, 9, false)] {
        let net = GroupNet::new(&[&[0], &[1]]).await;
        net.meet(0, 1).await;
        let direct = net.direct(0, 1).await;
        let group = net.create(0, &[]).await;
        let ended = (7 - made) * 86_400;
        let key = net.late_invite((0, 1), direct, group, ended).await;
        let groups = net.core(1).account.groups();
        assert_eq!(net.card(1, key).await.state, InviteState::Expired);
        let error = groups.join(key, "guest".into()).await.unwrap_err();
        assert_eq!(error.code, ErrorCode::InviteExpired);

        net.accept_late(1, key, group, -accepted * 86_400).await;
        let shown = async || net.card(1, key).await.state;
        if counts {
            assert_eq!(shown().await, InviteState::Joined);
            net.all_in(group, &[1]).await;
        } else {
            // The guest stops waiting as soon as it looks, which may be right away.
            net.go_on(20).await;
            assert_eq!(shown().await, InviteState::Expired);
            // Its answer was taken, and is kept for a while in case somebody let it in.
            assert_eq!(net.phase(1, group).await, Some(GroupPhase::Joining));
        }
        let members = net.view(0, group).await.unwrap().members.len();
        assert_eq!(members == 2, counts, "{made} days");
        assert_eq!(net.is_in(1, group).await, counts);
    }
    // Nobody can answer an expired one any more, so it is not among the open ones.
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let group = net.create(0, &[1]).await;
    for (days, open) in [(6, 1), (8, 0)] {
        net.clocks(&[0], days * 86_400);
        assert_eq!(net.view(0, group).await.unwrap().invited.len(), open);
    }
}

/// The inviter's phone is 0. Its computer 1 is the mailbox: it is on while the phone is off, and it
/// does not know the group. The guest is off when the phone comes back.
#[tokio::test]
async fn an_answer_reaches_an_offline_inviter_through_its_mailbox() {
    let mut net = GroupNet::new(&[&[0, 1], &[2]]).await;
    net.meet(0, 2).await;
    net.link(0, 1).await;
    net.core(1).account.set_mailbox(true).await.unwrap();
    let direct = net.direct(2, 0).await;
    net.settle_after(500).await;
    net.stop(1).await;
    let group = net.create(0, &[2]).await;
    let key = net.invite_at(2, 0).await;
    net.go_on(5).await;
    net.stop(0).await;
    net.start(1).await;
    link(net.core(1), net.core(2)).await;
    let peer = net.id(0).peer;
    net.core(2).account.connect_account(peer).await.unwrap();
    let frames = async |net: &GroupNet| {
        let kept = net
            .store(1)
            .mailbox_state()
            .await
            .unwrap()
            .entries
            .into_iter();
        kept.filter(|entry| entry.sender_peer == net.id(2).peer)
            .count()
    };
    let before = frames(&net).await;
    net.accept(2, key).await;
    // It may be there by now, or still be on its way.
    net.pass_until(async || frames(&net).await > before).await;
    assert!(net.view(1, group).await.is_none());
    net.stop(2).await;

    net.start(0).await;
    net.link(0, 1).await;
    net.core(0).account.mailbox_sync_now().await.unwrap();
    net.pass_until(async || net.leaves(0, group).await.contains(&net.id(2)))
        .await;
    net.start(2).await;
    net.link(0, 2).await;
    net.all_in(group, &[1, 2]).await;
    assert_eq!(net.members(2, group).await, net.members(0, group).await);
    let _ = direct;
}

#[tokio::test]
async fn the_adder_dies_and_the_welcome_comes_from_another_member() {
    // The first in turn is not the one who invites.
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let (maker, founder) = match net.id(0) < net.id(1) {
        true => (0, 1),
        false => (1, 0),
    };
    net.meet(founder, maker).await;
    net.meet(founder, 2).await;
    let group = net.create(founder, &[maker, 2]).await;
    let key = net.invite_at(maker, founder).await;
    net.accept(maker, key).await;
    net.all_in(group, &[maker]).await;

    net.never_commit(maker, true).await;
    net.never_commit(founder, true).await;
    let key = net.invite_at(2, founder).await;
    net.accept(2, key).await;
    let guest = net.id(2).peer;
    let knows = async |n: usize| {
        let view = net.view(n, group).await.unwrap();
        view.members.iter().any(|member| member.peer == guest)
    };
    net.pass_until(async || knows(maker).await && knows(founder).await)
        .await;
    net.stop(2).await;
    net.never_commit(maker, false).await;
    net.pass_until(async || net.leaves(founder, group).await.contains(&net.id(2)))
        .await;
    net.stop(maker).await;
    net.start(2).await;
    assert!(!net.is_in(2, group).await);
    net.link(founder, 2).await;
    net.settle().await;
    assert!(net.is_in(2, group).await);
    assert_eq!(net.leaves(2, group).await, net.leaves(founder, group).await);
}

#[tokio::test]
async fn forged_welcomes_are_refused() {
    let cases = [
        "false founder",
        "not accepted",
        "removed maker",
        "wrong ids",
    ];
    for case in cases {
        let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
        net.meet(0, 1).await;
        net.meet(0, 2).await;
        let group = net.create(0, &[1, 2]).await;
        let key = net.invite_at(1, 0).await;
        net.accept(1, key).await;
        net.all_in(group, &[1]).await;
        net.settle_after(500).await;
        for n in [0, 1] {
            net.never_commit(n, true).await;
        }
        let facts = async |n: usize| {
            let (store, to) = (net.store(n), net.id(n));
            let hashes = store.group_facts(group, to).await.unwrap();
            let mut facts = BTreeSet::new();
            for hash in hashes {
                facts.extend(store.group_bodies(group, to, &[hash]).await.unwrap());
            }
            facts
        };
        let before = facts(0).await;
        if case == "removed maker" {
            // It does not know yet, or it could not commit any more.
            net.cut(0, 1).await;
            let removal = net.person(0).remove(group, net.id(1).peer);
            let hash = net.change(0, group, &removal.entry).await;
            net.spread(0, group, &[hash]).await;
        }
        let key = net.invite_at(2, 0).await;
        net.accept(2, key).await;
        net.pass_until(async || net.asks(0, group, 2).await.is_some())
            .await;
        net.settle().await;
        let asked = net.asks(0, group, 2).await;
        let new: Vec<_> = facts(0).await.difference(&before).cloned().collect();
        let join = new.iter().find(|entry| entry[2] == JOIN).unwrap().clone();
        let new = new.iter().filter_map(|entry| fact_id(group, entry));
        let mut ids: Vec<_> = new.collect();
        ids.sort();

        let stranger = TestPerson::new(9);
        let rogue = stranger.rogue(group, 90, stranger.device(90).installation, 90);
        let entries = if case == "false founder" {
            // A member makes a first state of its own, as only the founder may. All in it is right
            // but that it cannot name the `Found`.
            let all = facts(0).await.into_iter();
            let all = all.filter(|entry| !is_found(group, entry));
            ids = all.filter_map(|entry| fact_id(group, &entry)).collect();
            ids.sort();
            let (seed, own) = (net.cores[1].seed, net.id(1).installation);
            let maker = net.person(1).rogue(group, seed, own, seed);
            maker.found(&join, &ids)
        } else {
            let mut add = vec![join];
            if case == "not accepted" {
                add.push(rogue.ask(1, 86_400));
            }
            let maker = net.store(1);
            let made = maker.group_make(group, None, &add, &[], &ids, WALL);
            let made = made.await.unwrap();
            let own = net.id(1);
            let mut entries = Vec::new();
            for hash in &made.entries {
                entries.extend(maker.group_bodies(group, own, &[*hash]).await.unwrap());
            }
            if case == "wrong ids" {
                entries[2] = reflected_entry(made.commit, 0, 1, ids);
            }
            entries
        };
        assert_eq!(entries.len(), 3);
        let keys = async || {
            let guest = net.store(2);
            let own = guest.group_keys(OWN_KEYS).await.unwrap();
            [guest.group_keys(group).await.unwrap(), own]
        };
        let before = keys().await;
        for entry in &entries {
            let guest = net.store(2);
            let taken = guest.group_take(group, net.id(0), entry, WALL);
            assert!(taken.await.unwrap().fresh, "{case}");
        }
        assert!(keys().await == before, "{case}");
        net.reread(group, &[2]).await;
        assert!(!net.is_in(2, group).await, "{case}");
        assert!(net.view(2, group).await.unwrap().connecting);
        net.pass_until(async || net.asks(0, group, 2).await > asked)
            .await;
        assert!(!net.is_in(2, group).await, "{case}");
        if case != "removed maker" {
            net.never_commit(0, false).await;
            net.all_in(group, &[2]).await;
        }
    }
}

/// The only copies of a request can go: a member puts its key into its own leaf, and MLS refuses the
/// honest one. Nobody tells the guest.
#[tokio::test]
async fn a_request_that_everybody_forgot_is_made_again() {
    let (net, group, key) = invited().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.accept(2, key).await;
    net.pass_until(async || {
        net.asks(0, group, 2).await.is_some() && net.asks(1, group, 2).await.is_some()
    })
    .await;
    net.settle().await;
    let asked = net.asks(0, group, 2).await;
    for n in [0, 1] {
        net.store(n).group_forget(group, net.id(2)).await.unwrap();
        net.reread(group, &[n]).await;
        net.never_commit(n, false).await;
        assert_eq!(net.asks(n, group, 2).await, None);
    }
    net.go_on(10).await;
    assert_eq!(net.asks(0, group, 2).await, None, "too early");
    net.all_in(group, &[2]).await;
    let status = net.store(0).group_status(group).await.unwrap();
    let leaf = status.leaves.iter().find(|leaf| leaf.device == net.id(2));
    assert!(Some(leaf.unwrap().join_at) > asked);
}

/// The guest's phone is open for some seconds at a time. Everybody forgot its request, or its inviter
/// could do nothing with the answer when that came.
#[tokio::test]
async fn a_guest_that_is_open_for_seconds_gets_in() {
    for (seconds, forgot) in [(25, true), (10, true), (25, false), (10, false)] {
        let (mut net, group, key) = invited().await;
        if forgot {
            for n in [0, 1] {
                net.never_commit(n, true).await;
            }
            net.accept(2, key).await;
            net.pass_until(async || net.asks(1, group, 2).await.is_some())
                .await;
            net.settle().await;
            net.stop(2).await;
            for n in [0, 1] {
                net.store(n).group_forget(group, net.id(2)).await.unwrap();
                net.reread(group, &[n]).await;
                net.never_commit(n, false).await;
            }
        } else {
            net.store(0).group_phase(group, 2).await.unwrap();
            net.accept(2, key).await;
            net.pass_until(async || net.queued(2).await.is_empty())
                .await;
            net.settle().await;
            net.stop(2).await;
            net.store(0).group_phase(group, 0).await.unwrap();
            net.reread(group, &[0]).await;
        }
        let got_in = async |net: &GroupNet| net.is_in(2, group).await;
        net.opened_until(2, &[0], seconds, got_in).await;
    }
}

/// What it asked for before it was in does not keep it from coming back later.
#[tokio::test]
async fn a_guest_that_asked_three_times_can_still_rejoin() {
    for (asks, losses) in [(4, 1), (3, 2)] {
        guest_loses_its_keys(asks, losses).await;
    }
}

/// It asked this often before it was in, and has to come back this often then.
async fn guest_loses_its_keys(asks: usize, losses: usize) {
    let (net, group, key) = invited().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.accept(2, key).await;
    let mut asked = BTreeSet::new();
    net.pass_until(async || {
        asked.extend(net.asks(0, group, 2).await);
        asked.len() == asks
    })
    .await;
    for n in [0, 1] {
        net.never_commit(n, false).await;
    }
    net.all_in(group, &[2]).await;
    net.settle_after(500).await;

    let tip = async |n: usize| {
        let status = net.store(n).group_status(group).await.unwrap();
        status.tip.commits.last().copied()
    };
    for _ in 0..losses {
        net.store(2).group_lose_keys(group).await.unwrap();
        let made = net.store(0).group_renew(group, WALL).await.unwrap();
        net.spread(0, group, &made.unwrap().entries).await;
        net.settle().await;
        assert_ne!(tip(2).await, tip(0).await);
        net.go_on(70).await;
        assert_eq!(tip(2).await, tip(0).await);
    }
}

/// Three times in a day and no more, however long nobody grants it.
#[tokio::test]
async fn a_device_asks_again_three_times_a_day() {
    let (net, group, key) = invited().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.accept(2, key).await;
    let mut asked = BTreeSet::new();
    net.pass_until(async || {
        asked.extend(net.asks(0, group, 2).await);
        asked.len() == 4
    })
    .await;
    for _ in 0..10 {
        net.advance(60_000);
        net.settle().await;
        asked.extend(net.asks(0, group, 2).await);
    }
    assert_eq!(asked.len(), 4);
}

#[tokio::test]
async fn a_welcome_made_before_someone_left_still_works() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || net.asks(0, group, 2).await.is_some())
        .await;
    net.settle().await;
    let asked = net.asks(0, group, 2).await;
    let mut net = net;
    net.stop(2).await;
    net.never_commit(0, false).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 3)
        .await;
    // The other member has this Commit, so the next one waits for nobody.
    net.settle().await;
    // The person's stay began with the invite that is in its accept.
    let stays = net.stays(0, group, 1).await;
    let leave = net.person(1).leave(group, &stays);
    let hash = net.change(0, group, &leave.entry).await;
    net.spread(0, group, &[hash]).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 2)
        .await;

    net.start(2).await;
    net.link(0, 2).await;
    net.settle().await;
    assert!(net.is_in(2, group).await);
    assert_eq!(net.leaves(2, group).await, net.leaves(0, group).await);
    assert_eq!(net.members(2, group).await.len(), 2);
    let status = net.store(2).group_status(group).await.unwrap();
    let leaf = status.leaves.iter().find(|leaf| leaf.device == net.id(2));
    assert_eq!(Some(leaf.unwrap().join_at), asked, "it did not ask again");
}

#[tokio::test]
async fn earlier_messages_never_arrive() {
    let (net, group, key) = invited().await;
    net.say(0, group, "before").await;
    net.settle().await;
    net.say(1, group, "also before").await;
    net.settle().await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    net.link(1, 2).await;
    net.go_on(5).await;
    assert_eq!(net.texts(2, group).await, [] as [&str; 0]);
    net.say(0, group, "after").await;
    net.settle().await;
    assert_eq!(net.texts(2, group).await, ["after"]);
    assert_eq!(
        net.lines(2, group).await,
        [MessageKind::Start, MessageKind::Text]
    );
    // Whoever was there sees the guest come. The founder's device made the group, so nothing was
    // before it.
    assert_eq!(
        net.texts(1, group).await,
        ["before", "also before", "after"]
    );
    for (n, starts) in [(0, 0), (1, 1)] {
        let lines = net.lines(n, group).await;
        let count = |kind| lines.iter().filter(|line| **line == kind).count();
        assert_eq!(count(MessageKind::Start), starts);
        assert_eq!(count(MessageKind::Joined), 2 - n);
    }
}

#[tokio::test]
async fn the_join_key_goes_after_7_days() {
    let (net, group, key) = invited().await;
    let guest = net.store(2);
    let keys = async || guest.mls_global_rows(None).await.unwrap().len();
    // The 1:1 conversation has a KeyPackage of its own, which stays.
    let before = keys().await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    assert!(keys().await > before);
    guest.group_prune(group, WALL + 6 * DAY).await.unwrap();
    assert!(keys().await > before);
    guest
        .group_prune(group, WALL + 7 * DAY + 60_000)
        .await
        .unwrap();
    assert_eq!(keys().await, before);
    assert!(net.is_in(2, group).await);
}

#[tokio::test]
async fn my_other_device_and_a_device_linked_later_get_in() {
    // The person's phone is 1 and the computer 2.
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.stop(2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    // The computer has no session with the one who invited.
    net.start(2).await;
    net.link(1, 2).await;
    net.all_in(group, &[2]).await;
    let members = net.members(0, group).await;
    assert_eq!(members.len(), 2);
    assert_eq!(net.members(2, group).await, members);

    let three = record(2, &[101, 102, 103], 1);
    net.add_core(2, &three).await;
    for n in [1, 2] {
        net.renew(n).await;
    }
    net.link(1, 3).await;
    net.all_in(group, &[3]).await;
    // The one who invited takes the new device list.
    let (inviter, peer) = (&net.core(0).account, net.id(1).peer);
    inviter.refresh_record(peer).await.unwrap();
    net.link(0, 1).await;
    assert_eq!(net.members(3, group).await, members);
    let all = BTreeSet::from([0, 1, 2, 3].map(|n| net.id(n)));
    for n in [0, 1, 2, 3] {
        net.pass_until(async || net.leaves(n, group).await == all)
            .await;
    }
}

/// Every own device gives its request to whoever invited, so it needs no other own device.
#[tokio::test]
async fn my_other_device_gets_in_when_the_first_one_is_gone() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    net.settle_after(500).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    // The computer knows of the group as soon as the phone does, though neither is in.
    net.pass_until(async || net.view(2, group).await.is_some())
        .await;
    net.stop(1).await;
    net.never_commit(0, false).await;
    let peer = net.id(0).peer;
    net.core(2).account.connect_account(peer).await.unwrap();
    net.all_in(group, &[2]).await;
    assert!(net.leaves(0, group).await.contains(&net.id(2)));
}

#[tokio::test]
async fn a_removed_device_of_a_member_goes() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    // So that the invite comes to both devices: it is sent to one, and the other may never get it.
    net.direct(0, 1).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1, 2]).await;
    net.settle_after(500).await;
    assert_eq!(net.leaves(0, group).await.len(), 3);
    let members = net.members(0, group).await;

    let gone = net.id(2).installation;
    net.core(1).account.revoke_device(gone).await.unwrap();
    // The record counts once it was found in the network.
    net.core(1)
        .account
        .refresh_record(net.id(1).peer)
        .await
        .unwrap();
    let left = BTreeSet::from([net.id(0), net.id(1)]);
    net.pass_until(async || {
        net.leaves(0, group).await == left && net.leaves(1, group).await == left
    })
    .await;
    assert_eq!(net.members(0, group).await, members);
    assert_eq!(net.members(1, group).await, members);
}

/// It is linked anew, so it has another installation id than the one that was revoked.
#[tokio::test]
async fn a_replacement_phone_gets_in() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let group = net.found(&[0, 1, 2]).await;
    net.settle_after(500).await;
    net.dial_freely(&[0, 1]).await;
    let (gone, person) = (net.id(2).installation, net.id(1).peer);
    net.core(1).account.revoke_device(gone).await.unwrap();
    net.core(1).account.refresh_record(person).await.unwrap();
    let left = BTreeSet::from([net.id(0), net.id(1)]);
    net.pass_until(async || net.leaves(1, group).await == left)
        .await;
    net.stop(2).await;

    net.add_core(2, &record(2, &[101, 103], 5)).await;
    net.renew(1).await;
    net.dial_freely(&[0, 1, 3]).await;
    net.link(1, 3).await;
    let now = BTreeSet::from([net.id(0), net.id(1), net.id(3)]);
    net.pass_until(async || net.leaves(0, group).await == now && net.leaves(3, group).await == now)
        .await;
    net.say(0, group, "to the new phone").await;
    net.pass_until(async || net.texts(3, group).await == ["to the new phone"])
        .await;
}

/// Another own device signed a list from before the phone was linked. Nobody revoked the phone.
#[tokio::test]
async fn a_device_dropped_by_mistake_comes_back() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let group = net.found(&[0, 1, 2]).await;
    net.settle_after(500).await;
    net.dial_freely(&[0, 1, 2]).await;
    let person = net.id(1).peer;
    // The dropped device does not hear of it in between. It would forget the group then.
    net.cut(0, 2).await;
    net.cut(1, 2).await;
    publish(&net.backend, 2, &record(2, &[101], 1));
    net.core(0).account.refresh_record(person).await.unwrap();
    let left = BTreeSet::from([net.id(0), net.id(1)]);
    net.pass_until(async || net.leaves(0, group).await == left)
        .await;

    publish(&net.backend, 2, &record(2, &[101, 102], 2));
    for n in [1, 2] {
        net.core(n).account.refresh_record(person).await.unwrap();
    }
    // The contact's user is asked about a device that comes back. The group does not wait for that, and
    // has a session of its own.
    assert!(net.core(0).account.refresh_record(person).await.is_err());
    net.settle().await;
    net.link(1, 2).await;
    net.mend(0, 2).await;
    let all = BTreeSet::from([net.id(0), net.id(1), net.id(2)]);
    net.pass_until(async || net.leaves(0, group).await == all && net.leaves(2, group).await == all)
        .await;
}

/// The disk is full for a moment when the group is to get the record of a member's new device.
#[tokio::test]
async fn a_record_that_found_no_place_is_kept_later() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let group = net.found(&[0, 1]).await;
    net.settle_after(500).await;
    net.stop(1).await;
    let person = net.id(1).peer;
    publish(&net.backend, 2, &record(2, &[101, 102], 1));
    let store = net.store(0);
    store.group_full_once().await.unwrap();
    net.core(0).account.refresh_record(person).await.unwrap();
    let new = TestPerson::of_account(2).device(102);
    net.pass_until(async || {
        let status = store.group_status(group).await.unwrap();
        status.roster.devices().contains(&new)
    })
    .await;
    assert_eq!(store.group_fail_in(None).await.unwrap(), None);
}

#[tokio::test]
async fn a_recovered_account_is_out_until_invited_again() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    for n in [1, 2] {
        let key = net.invite_at(n, 0).await;
        net.accept(n, key).await;
        net.all_in(group, &[n]).await;
    }
    net.settle_after(500).await;
    net.stop(1).await;
    let new = recovered(2, &[103], 1);
    net.add_core(2, &new).await;
    let person = net.id(1).peer;
    // The contact's new record is not confirmed by hand yet. The group does not wait for that.
    let looked = net.core(0).account.refresh_record(person).await;
    assert!(looked.is_err(), "it differs from the known one");
    let left = BTreeSet::from([net.id(0), net.id(2)]);
    net.pass_until(async || {
        net.leaves(0, group).await == left && net.leaves(2, group).await == left
    })
    .await;
    assert!(net.view(3, group).await.is_none());

    let hash = chat_core::account::record_hash(&new);
    let inviter = &net.core(0).account;
    inviter.confirm_remote_record(person, hash).await.unwrap();
    net.meet(0, 3).await;
    inviter.groups().invite(group, vec![person]).await.unwrap();
    let key = net.invite_at(3, 0).await;
    net.accept(3, key).await;
    net.all_in(group, &[3]).await;
    net.settle_after(500).await;
    assert_eq!(net.members(3, group).await, net.members(2, group).await);
    assert!(net.leaves(2, group).await.contains(&net.id(3)));
}

impl GroupNet {
    /// The person of core `n` types their phrase into a new device. Returns its core number.
    async fn recover(&mut self, n: usize) -> usize {
        let account = self.cores[n].account;
        let dir = tempfile::tempdir().unwrap();
        let on = start_as(account, dir, self.backend.clone()).await;
        let words = chat_core::account::encode_recovery(&Secret32::from([account; 32])).unwrap();
        on.account.recover(words, true).await.unwrap();
        online(&on).await;
        let peer = self.id(n).peer;
        on.account.refresh_record(peer).await.unwrap();
        let view = on.view().await;
        assert_eq!(view.public_peer_id, Some(peer));
        let installation = view.installation.unwrap();
        self.cores.push(Core {
            account,
            seed: 0,
            id: DeviceId { peer, installation },
            on: Some(on),
            dir: None,
        });
        self.cores.len() - 1
    }
}

#[tokio::test]
async fn a_recovered_account_keeps_its_old_device_out() {
    let mut net = GroupNet::lasting(&[&[0], &[1], &[2]], 0, 6 * DAY / 1_000).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    for n in [1, 2] {
        let key = net.invite_at(n, 0).await;
        net.accept(n, key).await;
        net.all_in(group, &[n]).await;
    }
    net.settle_after(500).await;
    net.stop(1).await;
    let person = net.id(1).peer;
    let new = net.recover(1).await;
    let shown = |net: &GroupNet| net.backend.packets.lock().unwrap()[&person].clone();
    let account = &net.core(0).account;
    assert!(account.refresh_record(person).await.is_err());
    let hash = chat_core::account::record_hash(&shown(&net));
    account.confirm_remote_record(person, hash).await.unwrap();
    net.meet(0, new).await;
    net.pass_until(async || !net.leaves(2, group).await.contains(&net.id(1)))
        .await;
    account.groups().invite(group, vec![person]).await.unwrap();
    let key = net.invite_at(new, 0).await;
    net.accept(new, key).await;
    net.all_in(group, &[new]).await;
    net.settle_after(500).await;
    net.stop(new).await;

    // The old device looks its account up a day later and does not find it. So it signs its own
    // list again.
    let late = NOW + 23 * 3_600;
    for core in net.on() {
        core.clock.set_unix_seconds(late);
    }
    net.backend.packets.lock().unwrap().remove(&person);
    net.start_at(1, late).await;
    net.core(1).account.refresh_record(person).await.unwrap();
    let old = chat_core::account::parse_record(&shown(&net), person, late).unwrap();
    assert_eq!(old.devices[0].installation_id, net.id(1).installation);
    // The recovery revoked that device, so its list is no news, however new it is.
    let account = &net.core(0).account;
    account.refresh_record(person).await.unwrap();
    let records = net.core(0).view().await.remote_records;
    assert!(records.iter().all(|r| r.conflict_hash.is_none()));
    link(net.core(1), net.core(0)).await;
    link(net.core(0), net.core(1)).await;
    let to = net.id(0);
    let dialed = net.core(1).account.mls_test_dial(to.peer, to.installation);
    let _ = dialed.await.unwrap();
    net.go_on(60).await;
    for n in [0, 2] {
        let status = net.store(n).group_status(group).await.unwrap();
        let devices = status.roster.devices();
        assert!(!devices.contains(&net.id(1)), "old at {n}");
        assert!(devices.contains(&net.id(new)), "new at {n}");
        assert!(!status.tip.leaves.contains(&net.id(1)), "leaf at {n}");
    }
    net.say(0, group, "secret after the recovery").await;
    net.go_on(10).await;
    let read = net.texts(1, group).await;
    assert!(!read.iter().any(|text| text.starts_with("secret")));
}

#[tokio::test]
async fn whoever_was_removed_comes_back_into_the_same_conversation() {
    let (net, group, key) = invited().await;
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    net.say(0, group, "old").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(2, group).await, ["old"]);
    let before = net.members(2, group).await;

    let removal = net.person(0).remove(group, net.id(2).peer);
    net.change(0, group, &removal.entry).await;
    net.reread(group, &[0]).await;
    net.pass_until(async || {
        let phase = net.view(2, group).await.unwrap().phase;
        phase == GroupPhase::Left && net.leaves(0, group).await.len() == 2
    })
    .await;
    // The invite was for one stay, and that one is over.
    let join = net.core(2).account.groups().join(key, net.name(2)).await;
    assert_eq!(join.unwrap_err().code, ErrorCode::NotAvailable);
    assert_eq!(net.view(2, group).await.unwrap().phase, GroupPhase::Left);
    net.say(0, group, "away").await;
    net.settle_after(500).await;

    let person = net.id(2).peer;
    let groups = net.core(0).account.groups();
    groups.invite(group, vec![person]).await.unwrap();
    net.until(async || net.invites(2, 0).await.len() == 2).await;
    let again = net.invites(2, 0).await[0];
    net.accept(2, again).await;
    net.all_in(group, &[2]).await;
    net.say(0, group, "new").await;
    net.settle_after(500).await;
    assert_eq!(net.texts(2, group).await, ["old", "new"]);
    let lines = net.lines(2, group).await;
    let starts = lines.iter().filter(|kind| **kind == MessageKind::Start);
    assert_eq!(starts.count(), 2);
    assert_eq!(net.members(2, group).await, before);
    assert_eq!(net.members(0, group).await, before);
}

#[tokio::test]
async fn a_full_group_makes_the_51st_wait() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1, 2]).await;
    // 48 more people with one device each.
    let (founder, first) = (net.person(0), StayId(group.0));
    let store = net.store(0);
    let crowd: Vec<_> = (50..98).map(TestPerson::new).collect();
    let mut stays = Vec::new();
    for people in crowd.chunks(16) {
        let (mut ids, mut asked, mut changes) = (Vec::new(), Vec::new(), Vec::new());
        for (person, seed) in people.iter().zip(150 + stays.len() as u8..) {
            let device = person.device(seed);
            let rogue = person.rogue(group, seed, device.installation, seed);
            let accept = person.accept(group, "one of many", &founder, first, &[]);
            let record = person.record(&[seed], 5);
            ids.extend([accept.id, record.id]);
            changes.extend([accept.entry, record.entry]);
            asked.push(rogue.ask(1, 86_400));
            stays.push((device, accept.stay));
        }
        ids.sort();
        store.group_know(group, &changes).await.unwrap();
        let made = store.group_make(group, None, &asked, &[], &ids, WALL);
        let made = made.await.unwrap();
        let hashes = &made.entries[..1];
        let by = stays[0].0;
        store.group_handed(group, hashes, by).await.unwrap();
    }
    net.reread(group, &[0]).await;
    assert!(!net.view(0, group).await.unwrap().full);

    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    let view = net.view(0, group).await.unwrap();
    assert_eq!((view.members.len(), view.full), (50, true));
    let groups = net.core(0).account.groups();
    let more = groups.invite(group, vec![net.id(2).peer]).await;
    assert_eq!(more.unwrap_err().detail, "group_full");

    // This invite is from before.
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.pass_until(async || net.asks(0, group, 2).await.is_some())
        .await;
    net.settle().await;
    let asked = net.asks(0, group, 2).await;
    for _ in 0..5 {
        net.advance(60_000);
        net.settle().await;
    }
    let view = net.view(2, group).await.unwrap();
    assert!(view.connecting && view.full);
    // It waits without asking again, which it may do three times only.
    assert_eq!(net.asks(0, group, 2).await, asked);

    let leave = crowd[0].leave(group, &[stays[0].1]);
    let hash = net.change(0, group, &leave.entry).await;
    net.spread(0, group, &[hash]).await;
    net.all_in(group, &[2]).await;
    assert_eq!(net.leaves(0, group).await.len(), 50);
}

#[tokio::test]
async fn only_my_own_devices_hear_which_groups_i_have() {
    let net = GroupNet::new(&[&[0, 1], &[2]]).await;
    net.meet(0, 2).await;
    net.link(0, 1).await;
    net.go_on(5).await;
    // Without a group nothing goes out, to own devices neither.
    for n in [0, 1, 2] {
        let trace = net.trace(n).await;
        assert!(trace.queries.is_empty() && trace.sent.is_empty());
    }
    let first = net.create(0, &[]).await;
    net.all_in(first, &[1]).await;
    net.settle_after(500).await;
    assert!(net.asked(0, 2).await.is_empty());
    assert!(!net.trace(0).await.queries.contains(&net.id(2)));

    // Not even of a group they share.
    let second = net.create(1, &[]).await;
    net.all_in(second, &[0]).await;
    let groups = net.core(0).account.groups();
    let guest = vec![net.id(2).peer];
    groups.invite(first, guest).await.unwrap();
    let key = net.invite_at(2, 0).await;
    net.accept(2, key).await;
    net.all_in(first, &[2]).await;
    net.settle_after(500).await;
    for n in [0, 1] {
        let asked = net.asked(n, 2).await;
        let lists = asked
            .iter()
            .any(|frame| matches!(frame, GroupFrame::MyGroups(_)));
        assert!(!lists && (n == 1 || !asked.is_empty()));
    }
    // Nor does anybody else tell this device that it is in a group.
    let mine = MyGroup {
        group: ConversationId([7; 32]),
        phase: 0,
        accept: Vec::new(),
    };
    let frame = GroupFrame::MyGroups(vec![mine]).encode();
    let account = &net.core(2).account;
    let reply = account.group_test_exchange(net.id(0), frame.to_vec()).await;
    let (kind, inner) = opened(&reply.unwrap());
    assert_eq!(kind, 19);
    assert!(GroupReply::decode(&inner).unwrap() == GroupReply::Refused);
    assert_eq!(net.store(0).group_list().await.unwrap().len(), 2);
}

/// What `from` seals for one of its queued messages, as the other side gets it.
async fn sealed(from: &Fixture, key: MessageKey) -> Vec<u8> {
    let store = from.account.storage_test_fixture();
    let messages = store.messages().await.unwrap();
    messages.mls_seal(key, WALL).await.unwrap().unwrap();
    let wire = store.mls_outbox(key).await.unwrap().wire;
    mls_app_from_wire(&wire).unwrap().1
}
async fn open(at: &Fixture, from: &Fixture, id: ConversationId, sealed: &[u8]) -> bool {
    let reply = comes(at, from, id, sealed).await;
    reply.is_ok_and(|reply| acked(&reply))
}

/// An invite and its answer in the databases alone: each comes with a death before the commit, then
/// twice, and then sealed again.
#[tokio::test]
async fn an_invite_and_an_answer_count_once_however_often_they_come() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let (a, b) = (net.core(0), net.core(1));
    let direct = conversation(a, b).await;
    grouped(a, b, direct).await;
    net.settle().await;
    for core in [a, b] {
        core.account
            .message_test_hold_scheduler(true)
            .await
            .unwrap();
    }
    let group = net.create(0, &[1]).await;
    let shown = page(a, direct).await;
    assert_eq!((shown.len(), shown[0].kind), (1, MessageKind::Invite));
    assert_eq!((&shown[0].body[..], shown[0].outgoing), ("hiking", true));
    let key = shown[0].key;
    let first = sealed(a, key).await;
    net.store(1)
        .message_open_fault(0, CommitFault::BeforeCommit)
        .await;
    assert!(!open(b, a, direct, &first).await);
    assert!(page(b, direct).await.is_empty());
    assert!(b.account.groups().invite_card(key).await.is_err());
    for _ in 0..2 {
        assert!(open(b, a, direct, &first).await);
    }
    let messages = net.store(0).messages().await.unwrap();
    messages.mls_reencrypt(key, WALL).await.unwrap();
    let again = sealed(a, key).await;
    assert_ne!(again, first);
    assert!(open(b, a, direct, &again).await);
    let shown = page(b, direct).await;
    assert_eq!((shown.len(), shown[0].kind), (1, MessageKind::Invite));
    let unread = b.account.messages().open_dm(a.peer).await.unwrap().unread;
    assert_eq!(unread, 1);
    assert_eq!(net.card(1, key).await.state, InviteState::Open);

    net.accept(1, key).await;
    let queued = net.store(1).messages().await.unwrap();
    let due = queued.due_keys(u64::MAX / 4).await.unwrap();
    let [answer] = due[..] else {
        panic!("one answer")
    };
    // Nobody sees an answer, neither here nor there.
    assert_eq!(page(b, direct).await.len(), 1);
    let waits = async || {
        let entries = net.store(0).group_look(group).await.unwrap().entries;
        let waits = entries.into_iter().filter(|entry| entry.2 == 0);
        waits.map(|entry| entry.1).collect::<Vec<_>>()
    };
    let first = sealed(b, answer).await;
    net.store(0)
        .message_open_fault(0, CommitFault::BeforeCommit)
        .await;
    assert!(!open(a, b, direct, &first).await);
    assert_eq!(waits().await, [] as [u8; 0]);
    for _ in 0..2 {
        assert!(open(a, b, direct, &first).await);
    }
    assert_eq!(waits().await, [1, 1, JOIN]);
    queued.mls_reencrypt(answer, WALL).await.unwrap();
    assert!(open(a, b, direct, &sealed(b, answer).await).await);
    assert_eq!(waits().await, [1, 1, JOIN]);
    assert_eq!(page(a, direct).await.len(), 1);
    let unread = a.account.messages().open_dm(b.peer).await.unwrap().unread;
    assert_eq!(unread, 0);

    // The inviter's app ended before it could do anything with that.
    drop((messages, queued));
    net.stop(0).await;
    net.start(0).await;
    net.link(0, 1).await;
    net.all_in(group, &[1]).await;
}

#[tokio::test]
async fn a_guest_that_ends_after_accepting_goes_on_by_itself() {
    let (mut net, group, key) = invited().await;
    let account = &net.core(2).account;
    account.message_test_hold_scheduler(true).await.unwrap();
    net.accept(2, key).await;
    net.stop(2).await;
    net.start(2).await;
    // It knows no member yet, so it cannot say who is in.
    let view = net.view(2, group).await.unwrap();
    assert!(view.phase == GroupPhase::Joining && view.members.is_empty());
    let peer = net.id(0).peer;
    link(net.core(2), net.core(0)).await;
    net.core(2).account.connect_account(peer).await.unwrap();
    net.all_in(group, &[2]).await;
}

/// The Commit that took the guest in is on a branch that lost. Whoever made it still has the
/// request, and the others hear of it at once.
#[tokio::test]
async fn a_request_outlives_the_branch_that_granted_it() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    let group = net.found(&[0, 1]).await;
    let (person, first) = (net.person(2), StayId(group.0));
    let accept = person.accept(group, "guest", &net.person(0), first, &[]);
    let record = person.published(&net.records[&3]);
    let join = net.store(2).group_ask(group, WALL).await.unwrap();
    for entry in [&accept.entry, &record.entry, &join] {
        net.change(1, group, entry).await;
    }
    let made = net.store(1).group_commit(group, false, WALL).await.unwrap();
    assert!(made.is_some());
    // The other branch is longer.
    let longer = net.store(0);
    for _ in 0..2 {
        let made = longer.group_make(group, None, &[], &[], &[], WALL);
        made.await.unwrap();
    }
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.reread(group, &[0, 1]).await;
    net.link(0, 1).await;
    net.settle().await;
    assert_eq!(net.leaves(1, group).await, net.leaves(0, group).await);
    assert_eq!(net.asks(1, group, 2).await, Some(WALL));
    assert_eq!(net.asks(0, group, 2).await, Some(WALL));
}

/// The id of the 1:1 conversation of two people, whether there is one or not.
fn direct_id(a: PeerId, b: PeerId) -> ConversationId {
    let hash = Sha256::new()
        .chain_update(b"ChatProject/dm/v1")
        .chain_update(a.min(b).0)
        .chain_update(a.max(b).0);
    ConversationId(hash.finalize().into())
}
const OWN_KEYS: ConversationId = ConversationId([0; 32]);

/// A contact can name any id as its group's. The id of a 1:1 conversation, also of one that is
/// still to come, and the zero id, under which the device's own keys are, belong to no group.
#[tokio::test]
async fn an_id_that_is_no_groups_is_never_taken_for_one() {
    let mut net = GroupNet::new(&[&[0], &[1, 3], &[2], &[4]]).await;
    net.meet(0, 1).await;
    net.meet(1, 2).await;
    net.link(1, 3).await;
    let (hostile, me) = (net.id(0).peer, net.id(1).peer);
    // Person 4 is somebody this device knows and has no conversation with.
    let known = vec![net.records[&4].clone()];
    let account = &net.core(1).account;
    account.group_test_keep(known).await.unwrap();
    let direct = net.direct(0, 1).await;
    let friend = net.direct(1, 2).await;
    // And one who is no more than a conversation.
    let stranger = TestPerson::new(9).peer();
    let messages = net.store(1).messages().await.unwrap();
    messages.open_dm(me, stranger).await.unwrap();
    assert_eq!(friend, direct_id(me, net.id(2).peer));
    net.tell(1, 2, 1).await;
    net.tell(2, 1, 2).await;
    let keys = async || {
        let store = net.store(1);
        let own = store.group_keys(OWN_KEYS).await.unwrap();
        [store.group_keys(friend).await.unwrap(), own]
    };
    let before = keys().await;
    let ids = [
        ("a friend's", friend),
        ("the inviter's", direct_id(me, hostile)),
        ("not begun", direct_id(me, net.id(4).peer)),
        ("a stranger's", direct_id(me, stranger)),
        ("zero", OWN_KEYS),
    ];
    for (at, (case, id)) in (1..).zip(ids) {
        let invite = net.person(0).invite(id, me);
        let taken = net
            .invite_comes((0, 1), direct, &invite, "hiking", at)
            .await;
        if let Some(key) = net.invites(1, 0).await.first() {
            let groups = net.core(1).account.groups();
            let _ = groups.join(*key, "guest".into()).await;
        }
        assert!(keys().await == before, "{case}, accepted");
        let accept = net.person(1).take_up(id, "guest", &invite);
        net.told_of(3, 1, id, &accept).await;
        assert!(keys().await == before, "{case}, from an own device");
        assert!(!taken, "{case}");
        assert_eq!(net.invites(1, 0).await, [], "{case}");
        assert!(net.view(1, id).await.is_none(), "{case}");
    }
    net.tell(1, 2, 3).await;
    net.tell(2, 1, 4).await;
    net.stop(1).await;
    net.start(1).await;
    link(net.core(1), net.core(2)).await;
    let peer = net.id(2).peer;
    net.core(1).account.connect_account(peer).await.unwrap();
    net.tell(1, 2, 5).await;
}

/// The other way round: the group is there first, with somebody this device does not know yet.
#[tokio::test]
async fn a_conversation_that_begins_later_takes_its_id_back() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    let id = direct_id(net.id(1).peer, net.id(2).peer);
    let invite = net.person(0).invite(id, net.id(1).peer);
    assert!(net.invite_comes((0, 1), direct, &invite, "hiking", 1).await);
    let key = net.invites(1, 0).await[0];
    assert_eq!(net.accept(1, key).await, id);
    assert_eq!(net.phase(1, id).await, Some(GroupPhase::Joining));

    net.meet(1, 2).await;
    assert_eq!(net.direct(1, 2).await, id);
    net.tell(1, 2, 1).await;
    net.tell(2, 1, 2).await;
    assert!(net.view(1, id).await.is_none());
    let messages = net.core(1).account.messages();
    let shown = messages.open_dm(net.id(2).peer).await.unwrap();
    assert!(shown.peer == Some(net.id(2).peer) && shown.group.is_none());
    // The group work goes on without it.
    let group = net.create(2, &[1]).await;
    let key = net.invite_at(1, 2).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
}

/// Everything in a message is its sender's to choose, its id too. So two devices of a contact can
/// send one invite or one answer twice, or two invites with one id.
#[tokio::test]
async fn messages_with_one_id_from_two_devices_of_a_contact_do_no_harm() {
    let net = GroupNet::new(&[&[0, 1], &[2]]).await;
    net.meet(0, 2).await;
    net.link(0, 1).await;
    let direct = net.direct(2, 0).await;
    let (person, me) = (net.person(0), net.id(2).peer);
    let groups = net.core(2).account.groups();
    let invites = [7, 8, 9].map(|n| person.invite(ConversationId([n; 32]), me));
    let mut keys = Vec::new();
    for (from, invite, title, at, taken) in [
        (0, 0, "one", 1, true),
        (1, 0, "one", 1, false),
        (0, 1, "two", 2, true),
        (1, 2, "three", 2, true),
    ] {
        let invite = &invites[invite];
        let came = net.invite_comes((from, 2), direct, invite, title, at).await;
        assert_eq!(came, taken, "{title} from {from}");
        let key = MessageKey {
            conversation: direct,
            sender: person.peer(),
            installation: net.id(from).installation,
            id: MessageId(u128::from(at).to_be_bytes()),
        };
        match taken {
            true => keys.push((key, title)),
            false => assert!(groups.invite_card(key).await.is_err()),
        }
    }
    for (key, title) in keys {
        assert_eq!(net.card(2, key).await.title, title);
    }

    net.never_commit(2, true).await;
    let group = net.create(2, &[0]).await;
    let guest = net.id(0);
    let invite = net.person(2).invite(group, guest.peer);
    let accept = person.take_up(group, "guest", &invite);
    let record = person.published(&net.records[&1]);
    let join = person.rogue(group, 100, guest.installation, 100);
    let join = join.ask(1, 86_400);
    for from in [0, 1] {
        let store = net.store(from);
        let accepts = [&accept];
        let sealed = store.group_seal_answer(direct, group, &accepts, &record, Some(&join), 3);
        let sealed = sealed.await.unwrap();
        assert!(net.hostile((from, 2), direct, &sealed).await);
    }
    let entries = net.store(2).group_look(group).await.unwrap().entries;
    let joins = entries.iter().filter(|entry| entry.1 == JOIN);
    assert_eq!(joins.count(), 1);
    net.tell(2, 0, 9).await;
}

/// When an invite ended of which an answer counts until five minutes after `NOW`.
const ENDED: i64 = 300 - 7 * 86_400;
/// A time at which it still could be accepted, and one at which its answers count no more.
const OPEN: i64 = ENDED - 6 * 86_400;
const OVER: i64 = 400;
/// Of an invite that ended so long ago that nobody waits for it any more when it is `OVER`.
const LONG_ENDED: i64 = ENDED - 30 * 86_400;

/// While its clock is off, a device can sign an account record that is no good for the others later. So
/// these take the time as it was, and leave the clocks alone.
impl GroupNet {
    /// An invite from the founder that ended then.
    async fn late_invite(
        &self,
        (from, to): (usize, usize),
        direct: ConversationId,
        group: GroupId,
        ended: i64,
    ) -> MessageKey {
        let until = NOW.saturating_add_signed(ended) * 1000;
        let invite = self.person(from);
        let invite = invite.invite_until(group, self.id(to).peer, until);
        let came = self.invite_comes((from, to), direct, &invite, "hiking", 1);
        assert!(came.await);
        self.invites(to, from).await[0]
    }
    /// How often this device said that the conversation of the invite changed.
    fn told(&self, n: usize, key: MessageKey) -> usize {
        let events = self.core(n).events.0.lock().unwrap();
        let of = |event: &&CoreEvent| matches!(event, CoreEvent::MessagesChanged { conversation, .. } if *conversation == key.conversation);
        events.iter().filter(of).count()
    }
    async fn accept_late(&self, n: usize, key: MessageKey, group: GroupId, at: i64) {
        let (store, at) = (self.store(n), NOW.saturating_add_signed(at) * 1000);
        let name = self.name(n);
        store.group_accept(key, &name, WALL, at).await.unwrap();
        self.reread(group, &[n]).await;
    }
}

/// A guest with a phone, 1, and a computer, 2, that both ask to get in. For the inviter the answer came
/// too late.
async fn late_guest() -> (GroupNet, GroupId, MessageKey) {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let direct = net.direct(0, 1).await;
    let group = net.create(0, &[]).await;
    let key = net.late_invite((0, 1), direct, group, ENDED).await;
    net.clocks(&[0], OVER);
    net.accept_late(1, key, group, OPEN).await;
    net.pass_until(async || net.view(2, group).await.is_some())
        .await;
    net.go_on(70).await;
    for n in [1, 2] {
        assert_eq!(net.phase(n, group).await, Some(GroupPhase::Joining));
    }
    (net, group, key)
}

#[tokio::test]
async fn a_guest_that_nobody_lets_in_stops_asking() {
    let (net, group, key) = late_guest().await;
    let own = [1, 2];
    let waits = [Some(GroupPhase::Joining); 2];
    let phases = async || [net.phase(1, group).await, net.phase(2, group).await];
    assert_eq!(net.card(1, key).await.state, InviteState::Joined);

    let (told, place) = (net.told(1, key), net.place(1, 0).await);
    net.clocks(&own, OVER);
    // An open conversation has to show the card again, but it does not move up in the list.
    net.pass_until(async || net.told(1, key) > told).await;
    assert_eq!(net.card(1, key).await.state, InviteState::Expired);
    assert_eq!(net.place(1, 0).await, place);
    let groups = net.core(1).account.groups();
    let error = groups.join(key, "guest".into()).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::InviteExpired);
    net.cut(1, 2).await;
    net.link(1, 2).await;
    for _ in 0..5 {
        net.advance(DAY / 4);
        net.settle().await;
        for n in own {
            assert_eq!(net.queued(n).await, []);
        }
    }
    assert_eq!(phases().await, waits);

    let inviter = net.core(0).account.groups();
    let person = vec![net.id(1).peer];
    inviter.invite(group, person).await.unwrap();
    net.pass_until(async || net.invites(1, 0).await.len() == 2)
        .await;
    let invites = net.invites(1, 0).await;
    let again = *invites.iter().find(|invite| **invite != key).unwrap();
    net.accept(1, again).await;
    net.all_in(group, &own).await;
    assert_eq!(net.card(1, again).await.state, InviteState::Joined);
}

/// No Welcome is left 30 days after the deadline. Until then no session ends the wait.
#[tokio::test]
async fn a_guest_is_out_30_days_after_the_deadline() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let direct = net.direct(0, 1).await;
    let group = net.create(0, &[]).await;
    let own = [1, 2];
    let mut keys = Vec::new();
    for n in own {
        let key = net.late_invite((0, n), direct, group, LONG_ENDED).await;
        net.accept_late(n, key, group, LONG_ENDED - 86_400).await;
        keys.push(key);
    }
    let key = keys[0];
    let out = [Some(GroupPhase::Left); 2];
    let phases = async || [net.phase(1, group).await, net.phase(2, group).await];
    net.link(0, 2).await;
    net.go_on(100).await;
    assert_eq!(phases().await, [Some(GroupPhase::Joining); 2]);
    assert_eq!(net.card(1, key).await.state, InviteState::Expired);

    net.clocks(&[1], OVER);
    let first = async || net.phase(1, group).await == Some(GroupPhase::Left);
    net.pass_until(first).await;
    // The other one still waits, but does not start this one again.
    net.cut(1, 2).await;
    net.link(1, 2).await;
    for _ in 0..70 {
        net.go_on(1).await;
        assert!(first().await);
    }
    net.clocks(&[2], OVER);
    net.pass_until(async || phases().await == out).await;

    let inviter = net.core(0).account.groups();
    let person = vec![net.id(1).peer];
    inviter.invite(group, person).await.unwrap();
    net.pass_until(async || net.invites(1, 0).await.len() == 2)
        .await;
    let invites = net.invites(1, 0).await;
    let again = *invites.iter().find(|invite| **invite != key).unwrap();
    net.accept(1, again).await;
    net.all_in(group, &own).await;
    assert_eq!(net.card(1, key).await.state, InviteState::Expired);
    assert_eq!(net.card(1, again).await.state, InviteState::Joined);
}

/// The clock of one of a person's devices is behind, so it still names the group to one for which the
/// deadline is over. That one waits then, but asks nobody.
#[tokio::test]
async fn own_devices_do_not_keep_each_other_asking() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let direct = net.direct(0, 1).await;
    let group = net.create(0, &[]).await;
    let key = net.late_invite((0, 2), direct, group, ENDED).await;
    // An answer would stay in the outbox.
    net.stop(0).await;
    net.stop(1).await;
    net.accept_late(2, key, group, OPEN).await;
    net.start(1).await;
    net.clocks(&[1], OVER);
    net.link(1, 2).await;
    net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Joining))
        .await;
    assert_eq!(net.queued(1).await, []);
    net.go_on(100).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Joining));
    assert_eq!(net.queued(1).await, []);
}

/// The guest's only device is off for three weeks, and meanwhile the group let it in.
#[tokio::test]
async fn a_guest_that_was_off_past_the_deadline_still_gets_in() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[]).await;
    let key = net.late_invite((0, 1), direct, group, ENDED).await;
    // It ends right after the answer went, before it hears anything of the group.
    let guest = &net.core(1).account;
    guest.group_test_m8_peer(true).await.unwrap();
    net.accept_late(1, key, group, OPEN).await;
    net.pass_until(async || net.asks(0, group, 1).await.is_some())
        .await;
    net.stop(1).await;
    net.never_commit(0, false).await;
    net.pass_until(async || net.leaves(0, group).await.len() == 2)
        .await;

    net.start(1).await;
    // Its own account record has to be good when it starts.
    net.settle().await;
    let guest = net.store(1).group_status(group).await.unwrap();
    assert!(guest.roster.people.is_empty());
    net.backend.offline.store(true, Ordering::SeqCst);
    net.clocks(&[1], OPEN + 21 * 86_400);
    for _ in 0..60 {
        net.advance(60_000);
        net.settle().await;
    }
    assert!(!net.linked(0, 1).await);
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Joining));
    assert_eq!(net.card(1, key).await.state, InviteState::Expired);
    assert_eq!(net.queued(1).await, []);
    net.backend.offline.store(false, Ordering::SeqCst);
    net.stop(1).await;
    net.start(1).await;
    net.clocks(&[0, 1], OVER);
    net.link(0, 1).await;
    net.settle().await;
    net.all_in(group, &[1]).await;
    assert_eq!(net.card(1, key).await.state, InviteState::Joined);
}

/// The guest, 2, is off while the group lets it in. Then it meets a device that does not know that, and
/// the founder's phone, 0, comes back later. Nothing that is not said ends the wait.
#[tokio::test]
async fn a_guest_waits_for_a_device_that_can_tell() {
    for (way, other) in [
        ("the inviter's older app", 1),
        (
            "the inviter's device that was off since before the group",
            1,
        ),
        ("an own device that waits too", 3),
    ] {
        let mut net = GroupNet::new(&[&[0, 1], &[2, 3]]).await;
        net.meet(0, 2).await;
        net.link(2, 3).await;
        let direct = net.direct(0, 2).await;
        net.stop(1).await;
        let group = net.create(0, &[]).await;
        let key = net.late_invite((0, 2), direct, group, ENDED).await;
        // The computer, 3, hears of the group from the phone, and both hear nothing of it from the
        // founder before they are off.
        net.stop(0).await;
        net.accept_late(2, key, group, OPEN).await;
        net.pass_until(async || net.view(3, group).await.is_some())
            .await;
        net.stop(3).await;
        let guest = &net.core(2).account;
        guest.group_test_m8_peer(true).await.unwrap();
        net.start(0).await;
        net.never_commit(0, true).await;
        net.link(0, 2).await;
        net.pass_until(async || net.asks(0, group, 2).await.is_some())
            .await;
        net.stop(2).await;
        net.never_commit(0, false).await;
        net.pass_until(async || net.leaves(0, group).await.len() == 2)
            .await;

        net.stop(0).await;
        net.start(other).await;
        if way.ends_with("older app") {
            let account = &net.core(other).account;
            account.group_test_m8_peer(true).await.unwrap();
        }
        net.start(2).await;
        let guest = net.store(2).group_status(group).await.unwrap();
        assert!(guest.roster.people.is_empty());
        net.clocks(&[2, other], OVER);
        net.link(2, other).await;
        net.go_on(100).await;
        assert!(net.linked(2, other).await, "{way}");
        let phase = net.phase(2, group).await;
        assert_eq!(phase, Some(GroupPhase::Joining), "{way}");
        assert_eq!(net.queued(2).await, [], "{way}");
        assert_eq!(net.card(2, key).await.state, InviteState::Expired, "{way}");

        let told = net.told(2, key);
        net.start(0).await;
        net.clocks(&[0], OVER);
        net.link(0, 2).await;
        net.all_in(group, &[2]).await;
        if other == 3 {
            net.all_in(group, &[3]).await;
        }
        assert_eq!(net.card(2, key).await.state, InviteState::Joined, "{way}");
        assert!(net.told(2, key) > told, "{way}");
    }
}

/// An invite can say that it is good for ever. More than a week and some room for a wrong clock is
/// refused, and what is taken ends for all devices at one time, whenever they heard of it.
#[tokio::test]
async fn an_invite_without_an_end_is_refused() {
    let net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.link(1, 2).await;
    let direct = net.direct(0, 1).await;
    let group = ConversationId([7; 32]);
    let (inviter, guest) = (net.person(0), net.id(1).peer);
    let longest = WALL + 37 * DAY;
    for (at, (until, taken)) in
        (1..).zip([(4 * WALL, false), (longest + 1, false), (longest, true)])
    {
        let invite = inviter.invite_until(group, guest, until);
        for n in [1, 2] {
            let came = net.invite_comes((0, n), direct, &invite, "x", at).await;
            assert_eq!(came, taken, "until {until}");
        }
    }
    let key = net.invites(1, 0).await[0];
    net.accept(1, key).await;
    net.pass_until(async || net.phase(2, group).await == Some(GroupPhase::Joining))
        .await;
    net.cut(1, 2).await;
    for (days, state) in [(43, InviteState::Joined), (45, InviteState::Expired)] {
        net.clocks(&[1, 2], days * 86_400);
        net.go_on(70).await;
        for n in [1, 2] {
            assert_eq!(net.card(n, key).await.state, state, "{n} after {days} days");
        }
    }
}

/// A founder's group has no `Accept` that says since when, and here the first device got in when
/// answers to the invite did not count any more. The devices 2 and 3 never meet the first one.
#[tokio::test]
async fn a_group_reaches_every_own_device_through_any_other() {
    let net = GroupNet::new(&[&[0, 1, 2]]).await;
    net.link(0, 1).await;
    net.link(1, 2).await;
    let group = net.create(0, &[]).await;
    net.all_in(group, &[1, 2]).await;
    assert!(!net.linked(0, 2).await);

    let mut net = GroupNet::new(&[&[0], &[1, 2, 3]]).await;
    net.meet(0, 1).await;
    for n in [2, 3] {
        net.stop(n).await;
    }
    let direct = net.direct(0, 1).await;
    let group = net.create(0, &[]).await;
    let key = net.late_invite((0, 1), direct, group, ENDED).await;
    net.accept_late(1, key, group, OPEN).await;
    net.all_in(group, &[1]).await;
    for n in [2, 3] {
        net.start(n).await;
    }
    net.clocks(&[0, 1, 2, 3], OVER);
    net.link(2, 3).await;
    net.link(1, 2).await;
    net.all_in(group, &[2, 3]).await;
    assert!(!net.linked(1, 3).await);
}

/// The inviter's device could not open the answer three times. Nobody can send a hidden message
/// again by hand.
#[tokio::test]
async fn an_answer_that_failed_does_not_hold_back_the_next_one() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    net.direct(0, 1).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.stop(0).await;
    net.accept(1, key).await;
    net.settle_after(500).await;
    let failed = net.queued(1).await;
    assert_eq!(failed.len(), 1);
    let messages = net.store(1).messages().await.unwrap();
    messages.mls_seal(failed[0], WALL).await.unwrap().unwrap();
    let row = net.store(1).mls_outbox(failed[0]).await.unwrap();
    assert_eq!(row.codec, Some(2));
    for n in 0..3 {
        net.until(async || messages.mls_reencrypt(failed[0], WALL + n).await.is_ok())
            .await;
    }
    let row = net.store(1).mls_outbox(failed[0]).await.unwrap();
    assert_eq!((row.codec, row.reencrypts), (None, 0));
    net.go_on(70).await;
    let next = net.queued(1).await;
    assert!(next.len() == 1 && next != failed);
    net.start(0).await;
    net.link(0, 1).await;
    net.all_in(group, &[1]).await;
}

/// The end of the invite is for whoever is not in. This person has been in for long.
#[tokio::test]
async fn a_device_linked_long_after_the_invite_gets_in() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.meet(0, 1).await;
    net.stop(2).await;
    let direct = net.direct(0, 1).await;
    let group = net.create(0, &[]).await;
    let key = net.late_invite((0, 1), direct, group, ENDED).await;
    net.accept_late(1, key, group, OPEN).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    net.start(2).await;
    net.clocks(&[0, 1, 2], OVER);
    net.link(1, 2).await;
    net.all_in(group, &[2]).await;
}

/// The other device tries for as long as one of the person's `Accept`s allows, and a leave has to end
/// each of them.
#[tokio::test]
async fn an_own_device_names_every_accept() {
    let net = GroupNet::new(&[&[0, 1]]).await;
    net.link(0, 1).await;
    let (me, inviter) = (net.person(0), TestPerson::new(9));
    let mut all = BTreeSet::new();
    for group in (1..=8).map(|n| ConversationId([n; 32])) {
        for days in [2, 1] {
            let invite = inviter.invite_until(group, me.peer(), WALL + days * DAY);
            let accept = me.take_up(group, "me", &invite);
            net.told_of(1, 0, group, &accept).await;
            all.insert(change_bytes(&accept));
        }
    }
    net.cut(0, 1).await;
    let before = net.asked(0, 1).await.len();
    net.link(0, 1).await;
    net.go_on(20).await;
    let asked = net.asked(0, 1).await.into_iter().skip(before);
    let named = asked.filter_map(|frame| match frame {
        GroupFrame::MyGroups(mine) => Some(mine),
        _ => None,
    });
    let named: BTreeSet<_> = named.flatten().map(|mine| mine.accept).collect();
    assert!(named == all);
}

/// The app lets the person cancel while it waits for an answer, and that leaves the group on all
/// devices. A device that has no more than the word of an own one does not know if the person is in.
#[tokio::test]
async fn a_device_that_only_heard_of_a_group_is_connecting() {
    let mut net = GroupNet::new(&[&[0, 2], &[1, 3]]).await;
    for n in [2, 3] {
        net.stop(n).await;
    }
    net.meet(0, 1).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    // The founder has no `Accept`, and the other person has one.
    for (old, new) in [(0, 2), (1, 3)] {
        net.start(new).await;
        for n in [old, new] {
            let slow = Duration::from_secs(3);
            net.core(n).account.group_test_slow(slow).await.unwrap();
        }
        net.link(old, new).await;
        net.until(async || net.view(new, group).await.is_some())
            .await;
        net.stop(old).await;
        for restart in [false, true] {
            if restart {
                net.stop(new).await;
                net.start(new).await;
            }
            let view = net.view(new, group).await.unwrap();
            assert_eq!((view.phase, view.members), (GroupPhase::Joining, vec![]));
            assert!(view.connecting, "{new} {restart}");
        }
        net.start(old).await;
        net.link(old, new).await;
        net.all_in(group, &[new]).await;
    }
}

/// Nobody let the person in yet. The other device cannot know that, so only the one where the person
/// accepted takes it back.
#[tokio::test]
async fn only_the_device_that_accepted_may_cancel() {
    let mut net = GroupNet::new(&[&[0], &[1, 2]]).await;
    net.link(1, 2).await;
    net.meet(0, 1).await;
    net.direct(0, 1).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.stop(0).await;
    net.accept(1, key).await;
    net.pass_until(async || net.view(2, group).await.is_some())
        .await;
    net.settle_after(500).await;
    for restart in [false, true] {
        if restart {
            for n in [1, 2] {
                net.stop(n).await;
                net.start(n).await;
            }
            net.link(1, 2).await;
            net.settle_after(500).await;
        }
        for (n, connecting) in [(1, false), (2, true)] {
            let view = net.view(n, group).await.unwrap();
            assert_eq!(view.phase, GroupPhase::Joining);
            assert_eq!(view.connecting, connecting, "{n} {restart}");
        }
    }
    let groups = net.core(1).account.groups();
    groups.leave(group).await.unwrap();
    net.pass_until(async || {
        let view = net.view(2, group).await.unwrap();
        view.phase != GroupPhase::Joining && !view.connecting
    })
    .await;
}

/// Another own device says that the person is in a group, and nobody says more.
#[tokio::test]
async fn a_device_that_hears_of_a_group_and_no_more_stops() {
    let net = GroupNet::new(&[&[0, 1]]).await;
    net.link(0, 1).await;
    let group = ConversationId([7; 32]);
    // The invite in it expired long ago.
    let (inviter, first) = (TestPerson::new(9), StayId(group.0));
    let accept = net.person(0).accept(group, "me", &inviter, first, &[]);
    net.told_of(0, 1, group, &accept).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Joining));
    net.go_on(70).await;
    assert_eq!(net.phase(1, group).await, Some(GroupPhase::Left));
}

/// A group of 0 and 1, and 1's invite to 2, who has only 1 as a contact.
async fn invited_by_a_member() -> (GroupNet, GroupId, MessageKey) {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(1, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    let groups = net.core(1).account.groups();
    groups.invite(group, vec![net.id(2).peer]).await.unwrap();
    let key = net.invite_at(2, 1).await;
    (net, group, key)
}
impl GroupNet {
    /// Member 1 leaves, and the founder 0 hears of it.
    async fn one_leaves(&self, group: GroupId) {
        let stays = self.stays(0, group, 1).await;
        let leave = self.person(1).leave(group, &stays);
        let hash = self.change(0, group, &leave.entry).await;
        self.spread(0, group, &[hash]).await;
    }
}

#[tokio::test]
async fn an_answer_after_the_inviter_left_goes_nowhere() {
    let (net, group, key) = invited_by_a_member().await;
    net.one_leaves(group).await;
    net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Left))
        .await;
    let before = net.store(1).group_look(group).await.unwrap();
    net.accept(2, key).await;
    net.go_on(40).await;
    assert_eq!(net.queued(2).await, []);
    assert_eq!(net.store(1).group_look(group).await.unwrap(), before);
    assert_eq!(net.members(0, group).await.len(), 1);
    // Nobody tells the guest. It ends as `a_guest_that_nobody_lets_in_stops_asking` shows.
    assert_eq!(net.phase(2, group).await, Some(GroupPhase::Joining));
}

#[tokio::test]
async fn a_guest_whose_answer_came_in_time_gets_in_without_the_inviter() {
    // The inviter was still in, or was leaving, when the answer came.
    for leaving in [false, true] {
        let (net, group, key) = invited_by_a_member().await;
        for n in [0, 1] {
            net.never_commit(n, true).await;
        }
        if leaving {
            net.store(1).group_phase(group, 1).await.unwrap();
            net.reread(group, &[1]).await;
        }
        net.accept(2, key).await;
        net.pass_until(async || net.asks(0, group, 2).await.is_some())
            .await;
        net.one_leaves(group).await;
        net.never_commit(0, false).await;
        net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Left))
            .await;
        net.link(0, 2).await;
        net.all_in(group, &[2]).await;
        assert_eq!(net.members(0, group).await.len(), 2, "leaving: {leaving}");
        assert_eq!(net.members(2, group).await.len(), 2);
    }
}

#[tokio::test]
async fn a_forged_answer_puts_nothing_into_the_group() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    net.never_commit(0, true).await;
    let group = net.create(0, &[]).await;
    let other = net.create(0, &[]).await;
    let [me, guest, third] = [0, 1, 2].map(|n| net.person(n));
    let join = |n: usize, group: GroupId| {
        let (person, seed) = (net.person(n), net.cores[n].seed);
        let device = person.rogue(group, seed, net.id(n).installation, seed);
        device.ask(1, 86_400)
    };
    let to_guest = me.invite(group, guest.peer());
    let to_third = me.invite(group, third.peer());
    let accept = guest.take_up(group, "guest", &to_guest);
    let third_accept = third.take_up(group, "third", &to_third);
    let other_accept = guest.take_up(other, "guest", &me.invite(other, guest.peer()));
    let unsigned = guest.take_up(group, "guest", &third.invite(group, guest.peer()));
    let not_theirs = guest.take_up(group, "guest", &to_third);
    let rename = guest.rename(group, 9, "mine");
    let record = guest.published(&net.records[&2]);
    let third_record = third.published(&net.records[&3]);
    let own = join(1, group);
    // What is in the answer, and whether it is still one that its sender may give.
    let cases = [
        (
            "somebody else's accept",
            vec![&accept, &third_accept],
            &record,
            &own,
            false,
        ),
        (
            "an accept of another group",
            vec![&accept, &other_accept],
            &record,
            &own,
            false,
        ),
        (
            "somebody else's record",
            vec![&accept],
            &third_record,
            &own,
            false,
        ),
        ("a change for a record", vec![&accept], &rename, &own, false),
        (
            "somebody else's join",
            vec![&accept],
            &record,
            &join(2, group),
            false,
        ),
        (
            "a join of another group",
            vec![&accept],
            &record,
            &join(1, other),
            false,
        ),
        (
            "an invite this account did not sign",
            vec![&unsigned],
            &record,
            &own,
            true,
        ),
        (
            "an invite to somebody else",
            vec![&not_theirs],
            &record,
            &own,
            true,
        ),
        (
            "what an honest guest sends",
            vec![&accept],
            &record,
            &own,
            true,
        ),
    ];
    let look = async |group| net.store(0).group_look(group).await.unwrap().entries;
    let before = [look(group).await, look(other).await];
    let last = cases.len() as u64;
    for (at, (case, changes, record, join, fine)) in (1..).zip(cases) {
        let store = net.store(1);
        let sealed = store.group_seal_answer(direct, group, &changes, record, Some(join), at);
        let sealed = sealed.await.unwrap();
        let taken = net.hostile((1, 0), direct, &sealed).await;
        let after = [look(group).await, look(other).await];
        if at == last {
            let new = after[0][before[0].len()..].iter();
            assert_eq!(new.map(|entry| entry.1).collect::<Vec<_>>(), [1, 1, JOIN]);
        } else {
            assert_eq!(after, before, "{case}");
        }
        assert_eq!(taken, fine, "{case}");
    }
}

#[tokio::test]
async fn an_invite_that_is_not_its_senders_shows_no_card() {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    let group = ConversationId([7; 32]);
    let [inviter, guest, third] = [0, 1, 2].map(|n| net.person(n));
    let cases = [
        ("signed by somebody else", third.invite(group, guest.peer())),
        ("for somebody else", inviter.invite(group, third.peer())),
        ("no invite", inviter.rename(group, 1, "hiking")),
    ];
    for (at, (case, invite)) in (1..).zip(cases) {
        let taken = net
            .invite_comes((0, 1), direct, &invite, "hiking", at)
            .await;
        assert!(!taken, "{case}");
        assert_eq!(page(net.core(1), direct).await.len(), 0, "{case}");
    }
}

/// The app shows the card, so nothing of the row in the conversation may pass for what somebody wrote.
#[tokio::test]
async fn an_invite_without_a_title_says_so() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let direct = net.direct(0, 1).await;
    let (inviter, guest) = (net.person(0), net.person(1).peer());
    for (n, title) in (1..).zip(["", "hiking"]) {
        let invite = inviter.invite(ConversationId([n + 6; 32]), guest);
        assert!(
            net.invite_comes((0, 1), direct, &invite, title, n.into())
                .await
        );
    }
    let shown = page(net.core(1), direct).await;
    let untitled = shown.iter().filter(|message| message.is_untitled_invite());
    assert_eq!((shown.len(), untitled.count()), (2, 1));
    for message in shown {
        let card = net.card(1, message.key).await;
        assert_eq!(card.title.is_empty(), message.is_untitled_invite());
    }
}

/// A group tells a device what it is called when it lets the device in. Until then the guest has the
/// word of the inviter.
#[tokio::test]
async fn a_guest_that_waits_sees_which_group_it_waits_for() {
    let mut net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    assert_eq!(net.card(1, key).await.group, group);
    // So that nobody tells the guest that it is a member.
    net.stop(0).await;
    net.accept(1, key).await;
    let view = net.view(1, group).await.unwrap();
    assert_eq!((view.phase, view.connecting), (GroupPhase::Joining, false));
    let messages = net.core(1).account.messages();
    let page = messages.list_conversations(None, 50).await.unwrap();
    let mut listed = page.items.into_iter();
    let listed = listed.find(|shown| shown.id == group).unwrap();
    assert_eq!(
        (view.title, listed.group.unwrap().title),
        ("hiking".to_owned(), "hiking".to_owned())
    );
}

/// One inviter is gone for good, with the answer to it still on its way. The other one
/// got its answer when it could do nothing with that.
#[tokio::test]
async fn an_inviter_that_is_gone_does_not_keep_the_guest_from_asking_another() {
    let mut net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    net.meet(1, 2).await;
    let group = net.create(0, &[1, 2]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[1]).await;
    net.settle_after(500).await;
    let groups = net.core(1).account.groups();
    groups.invite(group, vec![net.id(2).peer]).await.unwrap();
    let keys = [net.invite_at(2, 0).await, net.invite_at(2, 1).await];
    net.stop(0).await;
    net.store(1).group_phase(group, 2).await.unwrap();
    for key in keys {
        net.accept(2, key).await;
    }
    let queued = async || net.queued(2).await.len();
    net.pass_until(async || queued().await == 1).await;
    net.settle_after(500).await;
    net.store(1).group_phase(group, 0).await.unwrap();
    net.reread(group, &[1]).await;
    assert_eq!(net.members(1, group).await.len(), 2);
    net.all_in(group, &[2]).await;
    // The one that is gone still has one answer coming, and no more.
    assert_eq!(queued().await, 1);
}

/// The clock was ahead by much when the device asked for the third time, and was set right since.
#[tokio::test]
async fn a_clock_that_was_ahead_stops_a_guest_for_a_day_at_most() {
    let (net, group, key) = invited().await;
    for n in [0, 1] {
        net.never_commit(n, true).await;
    }
    net.accept(2, key).await;
    net.pass_until(async || net.asks(0, group, 2).await.is_some())
        .await;
    let asked = net.asks(0, group, 2).await;
    let far = NOW * 1000 + 1_000 * DAY;
    net.store(2).group_wait_until(group, far).await.unwrap();
    net.go_on(70).await;
    assert_eq!(net.asks(0, group, 2).await, asked, "too early");
    net.advance(DAY);
    net.pass_until(async || net.asks(0, group, 2).await > asked)
        .await;
}

/// Nobody sees an answer, so nothing may show that there was one.
#[tokio::test]
async fn an_answer_does_not_move_the_conversation_in_the_list() {
    let (net, group, key) = invited().await;
    net.settle_after(500).await;
    let before = [net.place(0, 2).await, net.place(2, 0).await];
    net.accept(2, key).await;
    net.all_in(group, &[2]).await;
    net.settle_after(500).await;
    assert_eq!([net.place(0, 2).await, net.place(2, 0).await], before);
}

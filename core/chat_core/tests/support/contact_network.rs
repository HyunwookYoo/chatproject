// 1:1 texts between accounts whose devices go off, come back and are revoked: the queue harness, with
// what the contact tests share.
include!("queue_network.rs");

type Installation = chat_core::account::InstallationId;

fn id_of(seed: u8) -> Installation {
    derive_device(Secret32::from([seed; 32])).unwrap().installation_id()
}

/// `seconds` pass on the devices.
async fn pass(devices: &[&Fixture], seconds: usize) {
    for _ in 0..seconds {
        for d in devices {
            d.clock.advance_monotonic_ms(1_000);
        }
        for d in devices {
            let _ = d.account.snapshot().await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// `from` sends a text, and `to` and `seen_by` have it within 30 s.
async fn text(from: &Fixture, to: &Fixture, n: u8, seen_by: &[&Fixture]) {
    text_within(30, from, to, n, seen_by).await;
}

async fn text_within(seconds: u64, from: &Fixture, to: &Fixture, n: u8, seen_by: &[&Fixture]) {
    let key = send(from, to, n, &format!("text {n}")).await.key;
    let mut all = vec![from, to];
    all.extend_from_slice(seen_by);
    let start = from.clock.monotonic_ms();
    settle!(all.iter().copied(), {
        let mut ok = delivery(from, key).await == DeliveryState::Delivered;
        for f in &all[1..] {
            ok = ok && message(f, key).await.is_some();
        }
        ok
    });
    let took = from.clock.monotonic_ms() - start;
    assert!(took <= seconds * 1_000, "text {n} took {took} ms");
}

/// `revoked` opens none of the texts that `from` sent, also if it gets every Commit that `from` logged.
async fn cannot_open(revoked: &Fixture, from: &Fixture, conv: ConversationId) {
    let sealed = app_ciphertexts(from).await;
    assert!(!sealed.is_empty());
    let (phone, id, now) = (store(revoked).await, installation(from).await, NOW * 1000);
    let other = if revoked.peer == peer_of(A) { peer_of(B) } else { peer_of(A) };
    let mut commits = Vec::new();
    for entry in mailbox(from).await.entries.iter().filter(|e| e.kind == 1 && e.conversation == conv) {
        if let Ok(MlsFrame::Commit { epoch, commit, .. }) = MlsFrame::decode(&entry.body) {
            commits.push((entry.sender_peer, epoch, commit));
        }
    }
    // It keeps no old epoch for good, so it tries after every Commit.
    for next in std::iter::once(None).chain(commits.into_iter().map(Some)) {
        if let Some((sender, epoch, commit)) = next {
            // The one that takes it out, and those after that, are of no use to it.
            let _ = phone.mls_apply_commit(conv, other, sender, epoch, commit, now).await;
        }
        for ciphertext in &sealed {
            let opened = phone.mls_open_app(from.peer, id, conv, ciphertext.clone(), now).await;
            assert!(!opened.is_ok_and(|reply| acked(&reply)), "a revoked device opened a text");
        }
    }
}

async fn store(f: &Fixture) -> chat_core::storage_fixture::Messages {
    f.account.storage_test_fixture().messages().await.unwrap()
}

/// `f` makes a Commit that adds B2, which never runs. Returns its epoch.
async fn adds_b2(f: &Fixture, peer: PeerId, conv: ConversationId) -> u64 {
    let b2 = vec![mls_detached_key_package(peer_of(B), [B2; 32])];
    let made = store(f).await.mls_commit(conv, peer, b2, vec![], NOW * 1000).await;
    made.unwrap().expect("an own Commit")
}

/// `f`'s network goes off, and `others` see it gone.
async fn off(f: &Fixture, others: &[&Fixture]) {
    f.slot.network().unwrap().execute(NetworkOp::Stop).await.unwrap();
    let id = installation(f).await;
    settle!(others.iter().copied(), {
        let mut gone = true;
        for other in others {
            let (_, sessions) = other.account.mls_test_sessions().await.unwrap();
            gone = gone && sessions.iter().all(|(i, _)| *i != id);
        }
        gone
    });
}

/// `f` has a session with the device derived from `seed`. How long a connection takes in real time says
/// nothing about the product while a test's clock runs ahead, so the tests that measure start here.
async fn reaches(f: &Fixture, seed: u8) -> bool {
    let (_, sessions) = f.account.mls_test_sessions().await.unwrap();
    sessions.contains(&(id_of(seed), true))
}

/// `f` starts again on its data and may dial `others`.
async fn restarted(account: u8, f: Fixture, net: &Arc<Backend>, others: &[&Fixture]) -> Fixture {
    let f = start_as(account, stop(f), net.clone()).await;
    for other in others {
        link(&f, other).await;
    }
    f
}

/// A1, A2, B1 and B2 in one group, with nothing left to deliver.
async fn four() -> ([Fixture; 4], Arc<Backend>, ConversationId) {
    let (ra, rb) = (record(A, &[A1, A2], 0), record(B, &[B1, B2], 0));
    let (mut a, b1, net, conv) = accounts_with(&[A1, A2], ra, rb.clone()).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    let b2 = device(B, B2, &rb, &net).await;
    link(&b2, &b1).await;
    link(&b2, &a1).await;
    befriend(&b2, &a1).await;
    settle!([&a1, &a2, &b1, &b2], agreed(&b2, &a1, conv).await && agreed(&b1, &a1, conv).await);
    settle!([&a1, &a2, &b1, &b2], state(&a1, conv).await.deliveries.is_empty());
    ([a1, a2, b1, b2], net, conv)
}

/// A1 made a Commit that B1 and B2 lack, both off, and is off itself. A2 has it.
async fn both_lack_a_commit() -> ([Fixture; 4], Arc<Backend>, ConversationId) {
    let ([a1, a2, b1, b2], net, conv) = four().await;
    off(&b1, &[&a1, &a2, &b2]).await;
    off(&b2, &[&a1, &a2]).await;
    let made = store(&a1).await.mls_update(conv, b1.peer, NOW * 1000).await;
    let epoch = made.unwrap().expect("an own Commit");
    settle!([&a1, &a2], state(&a2, conv).await.group_epoch == Some(epoch));
    off(&a1, &[&a2]).await;
    ([a1, a2, b1, b2], net, conv)
}

/// Two devices of one account get a session.
async fn meet(one: &Fixture, other: &Fixture) {
    link(one, other).await;
    one.account.mailbox_sync_now().await.unwrap();
    settle!([one, other], own_session(one, other).await);
}

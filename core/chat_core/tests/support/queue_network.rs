// M8 queues between real cores: the push harness (own-device sync and an in-memory push
// proxy), with one queue server every core reaches (`queue_server.rs`).
include!("push_network.rs");
include!("queue_server.rs");

/// A's devices `seeds` and B1, as `accounts` makes them, with records that last a week.
async fn queue_accounts(seeds: &[u8]) -> (Vec<Fixture>, Fixture, Arc<Backend>, ConversationId) {
    accounts_with(seeds, week_record(A, seeds), week_record(B, &[B1])).await
}

/// What `f` keeps of the queue `from` announced in the conversation: `None` without a row,
/// `Some(None)` for a withdrawal.
async fn peer_queue(
    f: &Fixture,
    conv: ConversationId,
    from: &Fixture,
) -> Option<Option<(String, QueueId, [u8; 32])>> {
    let from = installation(from).await;
    peer_row(f, conv, from).await.map(|r| r.queue)
}

async fn peer_row(
    f: &Fixture,
    conv: ConversationId,
    from: chat_core::account::InstallationId,
) -> Option<QueuePeerRow> {
    tables(f)
        .await
        .peers
        .into_iter()
        .find(|r| r.conversation == conv && r.installation == from)
}

/// `QueueRef` frames (kind 2) still queued on `f`.
async fn queue_ref_deliveries(f: &Fixture) -> usize {
    push_state(f)
        .await
        .deliveries
        .iter()
        .filter(|d| d.kind == 2)
        .count()
}

/// `f`'s queue is confirmed and every `QueueRef` it sealed was delivered. A setup that takes a
/// device off waits for this on every device with a queue: a `QueueRef` still on its way to the
/// device that goes off goes into its queue too, beside what the test counts there.
async fn announced_by(f: &Fixture) -> bool {
    active(f).await.first().is_some_and(|q| q.server_confirmed)
        && queue_ref_deliveries(f).await == 0
}

/// `QueueRef` frames (kind 2) still queued on `f` for `to`.
async fn queue_ref_deliveries_to(f: &Fixture, to: &Fixture) -> usize {
    let to = installation(to).await;
    push_state(f)
        .await
        .deliveries
        .iter()
        .filter(|d| d.kind == 2 && d.recipient == to)
        .count()
}

/// A1 and B1 with a conversation and a queue server, both configured with it; returns once
/// each keeps the other's announced queue and neither has anything left to deliver.
async fn announced() -> (
    Fixture,
    Fixture,
    Arc<Backend>,
    ConversationId,
    Arc<FakeQueueServer>,
) {
    announced_with(&[B1]).await
}

/// `announced`, with B's record listing `b_devices` (only B1 runs).
async fn announced_with(
    b_devices: &[u8],
) -> (
    Fixture,
    Fixture,
    Arc<Backend>,
    ConversationId,
    Arc<FakeQueueServer>,
) {
    let (mut a, b1, net, conv) =
        accounts_with(&[A1], week_record(A, &[A1]), week_record(B, b_devices)).await;
    let a1 = a.remove(0);
    let server = queue_server(&net);
    configure(&a1, QUEUE_URL);
    configure(&b1, QUEUE_URL);
    // Between the two devices that run (a device of B's record that never runs keeps its
    // deliveries).
    settle!(
        [&a1, &b1],
        peer_queue(&b1, conv, &a1).await.flatten().is_some()
            && peer_queue(&a1, conv, &b1).await.flatten().is_some()
            && queue_ref_deliveries_to(&a1, &b1).await == 0
            && queue_ref_deliveries_to(&b1, &a1).await == 0
    );
    (a1, b1, net, conv, server)
}

/// The queue entry of `wire`, a frame exactly as `from` writes it to a device it reaches
/// directly, naming `from` as its sender and sealed for `queue`: what `from` puts in it.
async fn entry_of(from: &Fixture, wire: Vec<u8>, queue: &QueueOwnRow) -> Vec<u8> {
    QueueEntry {
        sender_peer: from.peer,
        sender_install: installation(from).await,
        frame: wire,
    }
    .seal(&queue.sender_secret)
}

/// The frame `from`'s attempts write for its text `key` (its outbox wire), sealed now if no
/// attempt sealed it yet (sealing a sealed row gives its ciphertext back).
async fn sealed_wire(from: &Fixture, key: MessageKey) -> Vec<u8> {
    from.account
        .storage_test_fixture()
        .messages()
        .await
        .unwrap()
        .mls_seal(key, NOW * 1000)
        .await
        .unwrap()
        .unwrap();
    outbox(from, key).await.wire
}

/// The queue entry of `from`'s text `key`, for `queue`.
async fn text_entry(from: &Fixture, key: MessageKey, queue: &QueueOwnRow) -> Vec<u8> {
    let wire = sealed_wire(from, key).await;
    entry_of(from, wire, queue).await
}

/// The queue entry of the Commit (`kind` 1) or Welcome (2) `from` has queued for `to` at
/// `epoch`, for `to`'s `queue`: the frame its delivery writes.
async fn delivery_entry(
    from: &Fixture,
    conv: ConversationId,
    to: &Fixture,
    kind: u8,
    epoch: u64,
    queue: &QueueOwnRow,
) -> Vec<u8> {
    let wire = from
        .account
        .storage_test_fixture()
        .mls_delivery_frame(conv, installation(to).await, kind, epoch)
        .await
        .unwrap()
        .expect("a queued delivery");
    entry_of(from, wire, queue).await
}

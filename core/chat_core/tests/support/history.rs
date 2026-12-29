// Past conversations between real cores (M9b), beside `mailbox_network.rs` or `group_network.rs`.
use chat_core::{HistoryRole, HistoryState, HistoryView};

/// Texts from before this device was linked, of every state, with the friends of these numbers: `each`
/// a friend. One in seven failed and does not go. The last one may not be such a one.
async fn past(f: &Fixture, friends: std::ops::Range<u8>, each: u32) {
    assert_ne!(each % 7, 5);
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() };
    let (me, device) = (hex(&f.peer.0), hex(&installation(f).await.0));
    let store = f.account.storage_test_fixture();
    let start = NOW * 1000 - 10_000_000;
    for n in friends {
        let messages = store.messages().await.unwrap();
        let talk = messages.open_dm(f.peer, PeerId([n; 32])).await.unwrap().id;
        let (talk, friend) = (hex(&talk.0), hex(&[n; 32]));
        let own = "i%7 BETWEEN 2 AND 5";
        for sql in [
            format!(
                "WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM t WHERE i<{each})
                 INSERT INTO message SELECT X'{talk}',iif({own},X'{me}',X'{friend}'),iif({own},X'{device}',X'{friend}'),
                 CAST(printf('%03d%013d',{n},i) AS BLOB),i,zeroblob(32),CAST(printf('%016d%016d',{n},i) AS BLOB),
                 {start}+i*1000+{n},{start}+i*1000+{n},'text '||i,{own},iif(i%7=5,3,{own}),
                 iif(i%7 IN (3,4),{start},NULL),iif(i%7=4,{start},NULL),i%7<>0,0,NULL,NULL,X'',1 FROM t"
            ),
            format!(
                "INSERT INTO processed_ct SELECT 2,sender_peer,sender_install,payload_hash,0 FROM message WHERE conversation=X'{talk}' AND lamport%7=6"
            ),
            format!(
                "UPDATE conversation SET lamport_max={each},unread={} WHERE id=X'{talk}'",
                each / 7
            ),
        ] {
            store.sql(&sql).await.unwrap();
        }
    }
}

/// Every text of `f` that a hand-over gives, by conversation in the order of the list, and how many are
/// unread. How many read a text in a group does not go over.
async fn history(f: &Fixture) -> Vec<(chat_core::ConversationView, Vec<MessageView>)> {
    let messages = f.account.messages();
    let mut talks = Vec::new();
    let mut before = None;
    loop {
        let page = messages.list_conversations(before, 50).await.unwrap();
        talks.extend(page.items);
        before = page.next;
        if before.is_none() {
            break;
        }
    }
    let mut found = Vec::new();
    for mut talk in talks {
        talk.change_revision = 0;
        talk.last = None;
        let mut texts = Vec::new();
        let mut before = None;
        loop {
            let page = messages.load_messages(talk.id, before, 50).await.unwrap();
            texts.extend(page.items);
            before = page.next;
            if before.is_none() {
                break;
            }
        }
        texts.retain(|text| {
            !matches!(
                text.state,
                DeliveryState::Failed | DeliveryState::Blocked | DeliveryState::Cancelled
            )
        });
        for text in &mut texts {
            text.read_by = 0;
            // Each device has the time when it wrote this line itself.
            if text.kind == chat_core::MessageKind::Start {
                text.sent_at_ms = 0;
            }
        }
        texts.sort_by_key(|text| (text.lamport, text.key.installation, text.key.id));
        found.push((talk, texts));
    }
    found
}
/// `x` gave to `y`. A text that `x` still sends shows as sent on `y`, as its other copies do.
async fn same_history(x: &Fixture, y: &Fixture) {
    let (mut x, y) = (history(x).await, history(y).await);
    for text in x.iter_mut().flat_map(|(_, texts)| texts) {
        if text.outgoing && text.state == DeliveryState::Queued {
            text.state = DeliveryState::SentDirect;
        }
    }
    let list = |of: &[(chat_core::ConversationView, _)]| -> Vec<_> {
        of.iter().map(|(talk, _)| talk.clone()).collect()
    };
    assert_eq!(list(&x), list(&y), "the lists of conversations");
    for ((_, x), (_, y)) in x.iter().zip(&y) {
        assert_eq!(x.len(), y.len(), "how many texts");
        assert!(x == y, "the texts");
    }
}
async fn has_all(of: &Fixture, f: &Fixture) {
    has_these(history(of).await, f).await;
}
async fn has_these(texts: Vec<(chat_core::ConversationView, Vec<MessageView>)>, f: &Fixture) {
    let here = history(f).await;
    for (talk, texts) in texts {
        let (_, here) = here.iter().find(|(t, _)| t.id == talk.id).unwrap();
        assert!(texts.iter().all(|text| here.contains(text)), "a text lacks");
    }
}

/// As the app was told last. To ask for it would make the core read it again.
async fn handover(f: &Fixture, role: HistoryRole, other: &Fixture) -> Option<HistoryView> {
    let other = installation(other).await;
    let last = changes(f).pop().unwrap_or_default();
    last.into_iter()
        .find(|view| view.role == role && view.installation == other)
}
async fn is(f: &Fixture, role: HistoryRole, other: &Fixture, state: HistoryState) -> bool {
    let view = handover(f, role, other).await;
    view.is_some_and(|view| view.state == state)
}
/// Whether the hand-over stands so on both devices.
async fn both(from: &Fixture, to: &Fixture, state: HistoryState) -> bool {
    is(from, HistoryRole::Give, to, state).await && is(to, HistoryRole::Take, from, state).await
}
fn changes(f: &Fixture) -> Vec<Vec<HistoryView>> {
    let events = f.events.0.lock().unwrap();
    let views = events.iter().filter_map(|event| match event {
        CoreEvent::HistoryChanged { views } => Some(views.clone()),
        _ => None,
    });
    views.collect()
}
async fn give(from: &Fixture, to: &Fixture) {
    let to = installation(to).await;
    from.account.history().give(to).await.unwrap();
}
/// Both devices say that everything is there, and it is so.
async fn all_is_there(from: &Fixture, to: &Fixture) {
    for (f, role, other) in [
        (from, HistoryRole::Give, to),
        (to, HistoryRole::Take, from),
    ] {
        let view = handover(f, role, other).await.unwrap();
        assert_eq!(view.state, HistoryState::Done);
        assert_eq!((view.count, view.lost), (view.total, 0));
        assert!(view.ended_at_ms.is_some());
    }
}

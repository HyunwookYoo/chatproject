#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! A text to a contact that is off shows on my other devices at once. The contact gets it once when it is
//! back, and a device that went out meanwhile never does.
include!("support/contact_network.rs");

async fn has(f: &Fixture, key: MessageKey) -> bool {
    message(f, key).await.is_some()
}

/// `f` shows all of `keys`, in this order.
async fn shows(f: &Fixture, conv: ConversationId, keys: &[MessageKey]) -> bool {
    shown(f, conv).await == keys
}

async fn three_texts(from: &Fixture, to: &Fixture) -> Vec<MessageKey> {
    let mut keys = Vec::new();
    for n in 1..=3 {
        keys.push(send(from, to, n, &format!("text {n}")).await.key);
    }
    keys
}

#[tokio::test]
async fn my_other_device_shows_texts_in_order_and_the_contact_gets_each_once() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&b1, &[&a1, &a2]).await;
    let keys = three_texts(&a1, &b1).await;
    settle!([&a1, &a2], shows(&a2, conv, &keys).await);
    online(&b1).await;
    link(&a1, &b1).await;
    link(&a2, &b1).await;
    let all = [&a1, &a2, &b1];
    settle!(all, {
        let mut done = shows(&b1, conv, &keys).await;
        for key in &keys {
            done = done && delivery(&a1, *key).await == DeliveryState::Delivered;
            done = done && delivery(&a2, *key).await == DeliveryState::Delivered;
        }
        done
    });
    quiet(&all).await;
    for f in all {
        assert!(shows(f, conv, &keys).await);
    }
}

/// The contact's phone lost the network a moment ago, so a connection still seems to be there and an
/// attempt is out. The text does not wait for the end of it.
#[tokio::test]
async fn my_other_device_shows_a_text_while_a_connection_only_seems_to_be_there() {
    let (mut a, b1, _net, _conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    a1.account.message_test_hold_scheduler(true).await.unwrap();
    let key = send(&a1, &b1, 1, "text").await.key;
    settle!([&a1, &a2], has(&a2, key).await);
    assert!(!has(&b1, key).await);
}

/// The contact comes back with a new phone only. It gets what was written while it was away.
#[tokio::test]
async fn the_contact_gets_the_text_on_a_new_phone() {
    let (mut a, b1, net, conv) = accounts(&[A1, A2], &[B1]).await;
    let (a1, a2) = (a.remove(0), a.remove(0));
    off(&b1, &[&a1, &a2]).await;
    let keys = three_texts(&a1, &b1).await;
    settle!([&a1, &a2], shows(&a2, conv, &keys).await);
    let rb = record(B, &[B2], 1);
    publish(&net, B, &rb);
    let b2 = device(B, B2, &rb, &net).await;
    befriend(&b2, &a1).await;
    for f in [&a1, &a2] {
        link(f, &b2).await;
        f.account.refresh_record(b2.peer).await.unwrap();
    }
    b2.account.connect_account(a1.peer).await.unwrap();
    settle!([&a1, &a2, &b2], {
        let mut done = shows(&b2, conv, &keys).await;
        for key in &keys {
            done = done && delivery(&a1, *key).await == DeliveryState::Delivered;
        }
        done
    });
    assert!(page(&b1, conv).await.is_empty(), "the revoked phone got a text");
}

/// My third device was in the group when the text was sealed. It is revoked before it got it.
#[tokio::test]
async fn my_device_that_is_revoked_meanwhile_gets_no_text() {
    let (mut a, b1, _net, conv) = accounts(&[A1, A2, A3], &[B1]).await;
    let (a1, a2, a3) = (a.remove(0), a.remove(0), a.remove(0));
    off(&a3, &[&a1, &a2, &b1]).await;
    off(&b1, &[&a1, &a2]).await;
    let keys = three_texts(&a1, &b1).await;
    settle!([&a1, &a2], shows(&a2, conv, &keys).await);
    a1.account.revoke_device(id_of(A3)).await.unwrap();
    for f in [&a3, &b1] {
        online(f).await;
        link(&a1, f).await;
        link(&a2, f).await;
    }
    link(&a3, &b1).await;
    let _ = a3.account.mailbox_sync_now().await;
    let _ = a3.account.connect_account(b1.peer).await;
    let all = [&a1, &a2, &a3, &b1];
    settle!(all, shows(&b1, conv, &keys).await);
    quiet(&all).await;
    assert!(a3.account.messages().load_messages(conv, None, 50).await.map_or(true, |p| p.items.is_empty()));
}

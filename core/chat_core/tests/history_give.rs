#![cfg(all(feature = "test-hooks", debug_assertions))]
//! M9b: what this device gives of its past conversations, in one store and without a network.
#[path = "support/m4_store.rs"]
#[allow(dead_code)]
mod support;

use chat_core::storage_fixture::{Fixture, HistoryDbOp, HistoryDbReply, mls_account};

#[tokio::test]
async fn a_new_store_has_no_hand_over() {
    let dir = tempfile::tempdir().unwrap();
    let store = Fixture::open(dir.path(), support::protector())
        .await
        .unwrap();
    let account = mls_account((41, 42), (51, 52));
    store.handle.commit_account(account.state).await.unwrap();
    let rows = store.history_op(HistoryDbOp::Rows).await.unwrap();
    let none = HistoryDbReply::Rows {
        gives: Vec::new(),
        takes: Vec::new(),
    };
    assert_eq!(rows, none);
    let kept = "SELECT (SELECT count(*) FROM history_give)+(SELECT count(*) FROM history_take)";
    assert_eq!(store.sql(kept).await.unwrap(), [[0.into()]]);
    store.close().await;
}

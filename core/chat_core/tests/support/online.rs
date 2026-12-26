use chat_core::{NetworkHandle, NetworkOp, NetworkReply, NetworkState};
use std::time::Duration;

/// Starts the network and waits until it is online. Fails at once when the endpoint did not bind.
///
/// The limit is long because a bind asks Windows for its interfaces and, through WMI, for the
/// default route, and nothing limits how long they take. That is some 30 ms on an idle machine, but
/// up to 10 s were measured with many cores starting on two CPUs. The wait sleeps between looks, so
/// that it leaves those CPUs to the bind.
pub async fn go_online(network: &NetworkHandle) {
    const LIMIT: Duration = Duration::from_secs(60);
    network.execute(NetworkOp::Start).await.unwrap();
    let start = tokio::time::Instant::now();
    loop {
        let NetworkReply::Info(info) = network.execute(NetworkOp::Info).await.unwrap() else {
            panic!()
        };
        match info.state {
            NetworkState::Online => return,
            NetworkState::Failed => panic!("the endpoint did not bind"),
            state => assert!(start.elapsed() < LIMIT, "still {state:?} after {LIMIT:?}"),
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

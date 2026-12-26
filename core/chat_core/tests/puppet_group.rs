#![cfg(all(feature = "test-hooks", debug_assertions))]
// The shared harness carries helpers these tests do not use.
#![allow(dead_code, unused_imports)]
//! The M9 Debug control actions (`group_local_*`) reach the account that owns the hook. An answer names
//! a group, a person, a name, a text or a Commit only by a hash, and never has what was written.
include!("support/group_people.rs");

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

/// The control port is fixed, and the tests of one binary run side by side.
static PORT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const BODY: &str = "body-that-stays-here";
const TEXT: MessageId = MessageId([7; 16]);

/// The harness side of one core's control connection.
struct Control {
    socket: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    id: u64,
    /// What no answer may contain.
    private: Vec<String>,
    _port: tokio::sync::MutexGuard<'static, ()>,
}
impl Control {
    async fn new(net: &GroupNet, n: usize) -> Self {
        let port = PORT.lock().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:47000");
        let listener = listener.await.unwrap();
        let server = async {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        };
        let slot = &net.core(n).slot;
        let started = slot.test_hooks_start("ws://127.0.0.1:47000".into(), "group-fixture".into());
        let config = json!({"type":"config","relay":null}).to_string();
        let server = async {
            let mut socket = server.await;
            socket.send(Message::Text(config.into())).await.unwrap();
            socket
        };
        let (started, socket) = tokio::join!(started, server);
        started.unwrap();
        let mut private = vec!["hiking".into(), "person".into(), BODY.into()];
        for core in &net.cores {
            private.extend(forms(&core.id.peer.0));
            private.extend(forms(&core.id.installation.0));
        }
        Self {
            socket,
            id: 0,
            private,
            _port: port,
        }
    }
    async fn reply(&mut self, op: &str, args: Value) -> Value {
        self.id += 1;
        let command = json!({"type":"cmd","id":self.id,"op":op,"args":args});
        let command = Message::Text(command.to_string().into());
        self.socket.send(command).await.unwrap();
        loop {
            let frame = tokio::time::timeout(Duration::from_secs(10), self.socket.next());
            let Message::Text(text) = frame.await.unwrap().unwrap().unwrap() else {
                continue;
            };
            let reply: Value = serde_json::from_str(&text).unwrap();
            if reply["type"] != "result" {
                continue;
            }
            for private in &self.private {
                assert!(!text.contains(private), "{op} answers with private data");
            }
            return reply;
        }
    }
    async fn call(&mut self, op: &str, args: Value) -> Value {
        let mut reply = self.reply(&format!("group_local_{op}"), args).await;
        assert_eq!(reply["ok"], true, "{op}: {reply}");
        reply["value"].take()
    }
    async fn refused(&mut self, op: &str, args: Value) -> String {
        let reply = self.reply(&format!("group_local_{op}"), args).await;
        assert_eq!(reply["error"]["detail"], "Account action failed");
        reply["error"]["code"].as_str().unwrap().into()
    }
    /// From now on no answer may contain this group's id either.
    fn hide(&mut self, group: GroupId) {
        self.private.extend(forms(&group.0));
    }
}
/// How 32 bytes could be written in an answer.
fn forms(id: &[u8; 32]) -> [String; 2] {
    let hex = id.iter().map(|byte| format!("{byte:02x}")).collect();
    [hex, serde_json::to_string(id).unwrap()]
}
fn hash(bytes: &[u8]) -> String {
    let hash = sha2::Sha256::digest(bytes);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Three people. The first one founded a group; the second is in it.
async fn two_in() -> (GroupNet, GroupId) {
    let net = GroupNet::new(&[&[0], &[1], &[2]]).await;
    net.meet(0, 1).await;
    net.meet(0, 2).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    net.accept(1, key).await;
    net.all_in(group, &[0, 1]).await;
    net.settle_after(500).await;
    (net, group)
}

#[tokio::test]
async fn create_founds_a_group_and_invites() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let mut control = Control::new(&net, 0).await;
    let args = json!({"title":"hiking","name":"person 1","invite":[net.id(1).peer]});
    let made = control.call("create", args).await;
    let group = net.store(0).group_list().await.unwrap()[0];
    assert_eq!(made, json!({"group":hash(&group.0)}));
    let key = net.invite_at(1, 0).await;
    assert_eq!(net.card(1, key).await.group, group);
}

#[tokio::test]
async fn invite_reaches_a_contact() {
    let (net, group) = two_in().await;
    let mut control = Control::new(&net, 0).await;
    control.hide(group);
    let args = json!({"group":hash(&group.0),"peers":[net.id(2).peer]});
    assert_eq!(control.call("invite", args).await, Value::Null);
    let key = net.invite_at(2, 0).await;
    assert_eq!(net.card(2, key).await.group, group);
}

#[tokio::test]
async fn join_accepts_an_invite() {
    let net = GroupNet::new(&[&[0], &[1]]).await;
    net.meet(0, 1).await;
    let group = net.create(0, &[1]).await;
    let key = net.invite_at(1, 0).await;
    let mut control = Control::new(&net, 1).await;
    control.hide(group);
    let joined = control.call("join", json!({"key":key,"name":"person 2"}));
    assert_eq!(joined.await, json!({"group":hash(&group.0)}));
    net.all_in(group, &[1]).await;
    assert_eq!(net.members(1, group).await.len(), 2);
}

#[tokio::test]
async fn leave_takes_the_person_out() {
    let (net, group) = two_in().await;
    let mut control = Control::new(&net, 1).await;
    control.hide(group);
    let args = json!({"group":hash(&group.0)});
    assert_eq!(control.call("leave", args).await, Value::Null);
    net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Left))
        .await;
    assert_eq!(net.members(0, group).await.len(), 1);
}

#[tokio::test]
async fn remove_takes_another_person_out() {
    let (net, group) = two_in().await;
    let mut control = Control::new(&net, 0).await;
    control.hide(group);
    let args = json!({"group":hash(&group.0),"peer":net.id(1).peer});
    assert_eq!(control.call("remove", args).await, Value::Null);
    net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Left))
        .await;
}

#[tokio::test]
async fn view_has_the_members_as_hashes() {
    let (net, group) = two_in().await;
    let mut control = Control::new(&net, 1).await;
    control.hide(group);
    let view = control.call("view", json!({"group":hash(&group.0)})).await;
    let member = |n: usize, me: bool| {
        json!({
            "peer": hash(&net.id(n).peer.0),
            "name": hash(net.name(n).as_bytes()),
            "owner": n == 0,
            "me": me,
            "contact": !me,
        })
    };
    let mut members = [member(0, false), member(1, true)];
    members.sort_by_key(|member| member["peer"].to_string());
    assert_eq!(
        view,
        json!({
            "title": hash(b"hiking"),
            "phase": "Member",
            "connecting": false,
            "members": members,
            "invited": 0,
        })
    );
}

#[tokio::test]
async fn send_text_goes_to_the_members() {
    let (net, group) = two_in().await;
    let mut control = Control::new(&net, 0).await;
    control.hide(group);
    let args = json!({"group":hash(&group.0),"id":TEXT,"body":BODY});
    let sent = control.call("send_text", args).await;
    assert_eq!(sent, json!({"text":hash(&TEXT.0)}));
    net.pass_until(async || net.texts(1, group).await == [BODY])
        .await;
}

#[tokio::test]
async fn facts_say_where_the_device_stands() {
    let (net, group) = two_in().await;
    let groups = net.core(0).account.groups();
    let sent = groups.send_text(group, TEXT, BODY.into());
    sent.await.unwrap();
    net.pass_until(async || net.texts(1, group).await == [BODY])
        .await;
    net.settle_after(500).await;
    let tip = net.store(0).group_status(group).await.unwrap().tip.commits;
    let (epoch, commit) = *tip.last().unwrap();
    let mut control = Control::new(&net, 1).await;
    control.hide(group);
    control.private.extend(forms(&commit.0));
    let asked = json!({"group":hash(&group.0)});
    let mut devices = [hash(&net.id(0).peer.0), hash(&net.id(1).peer.0)];
    devices.sort();
    assert_eq!(
        control.call("facts", asked.clone()).await,
        json!({
            "phase": "Member",
            "tip": hash(&commit.0),
            "epoch": epoch,
            "made": [],
            "devices": devices,
            "links": 1,
            "waiting": 0,
            "lost": false,
            "texts": [hash(&TEXT.0)],
            "gaps": 0,
        })
    );

    // Whoever is out keeps what it has, and stands nowhere any more.
    groups.remove(group, net.id(1).peer).await.unwrap();
    net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Left))
        .await;
    assert_eq!(
        control.call("facts", asked).await,
        json!({
            "phase": "Left",
            "tip": null,
            "epoch": null,
            "made": [],
            "devices": [],
            "links": 0,
            "waiting": 0,
            "lost": false,
            "texts": [hash(&TEXT.0)],
            "gaps": 0,
        })
    );
}

#[tokio::test]
async fn facts_have_the_commits_that_this_device_made() {
    let (net, group) = two_in().await;
    let groups = net.core(0).account.groups();
    groups.remove(group, net.id(1).peer).await.unwrap();
    net.pass_until(async || net.phase(1, group).await == Some(GroupPhase::Left))
        .await;
    let tip = net.store(0).group_status(group).await.unwrap().tip.commits;
    let mut control = Control::new(&net, 0).await;
    control.hide(group);
    // A Commit names the one before it; the first state has the group's id for one.
    let made: Vec<_> = tip
        .windows(2)
        .map(|two| {
            json!({
                "epoch": two[1].0,
                "commit": hash(&two[1].1.0),
                "parent": hash(&two[0].1.0),
            })
        })
        .collect();
    assert_eq!(made.len(), 2, "one took the guest in, one took them out");
    for (_, commit) in &tip {
        control.private.extend(forms(&commit.0));
    }
    let asked = json!({"group":hash(&group.0)});
    let facts = control.call("facts", asked).await;
    assert_eq!(facts["made"], json!(made));
    assert_eq!(facts["devices"], json!([hash(&net.id(0).peer.0)]));
}

#[tokio::test]
async fn unknown_input_is_refused() {
    let net = GroupNet::new(&[&[0]]).await;
    let group = net.create(0, &[]).await;
    let mut control = Control::new(&net, 0).await;
    control.hide(group);
    let here = hash(&group.0);
    for (op, args) in [
        ("view", json!({"group":here,"unknown":true})),
        ("view", json!({})),
        ("facts", json!({"group":group})),
        ("create", json!({"title":"hiking"})),
        ("send_text", json!({"group":here,"id":[7],"body":BODY})),
        ("unknown", json!({})),
    ] {
        assert_eq!(control.refused(op, args).await, "InvalidConfig", "{op}");
    }
    // A group that is not here yet is waited for.
    let none = json!({"group":hash(b"none")});
    for op in ["view", "facts", "leave"] {
        assert_eq!(control.refused(op, none.clone()).await, "NotAvailable");
    }
}

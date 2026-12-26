//! Local Debug actions on groups (M9): what the app's group screens call (`GroupHandle`), and where
//! this device stands in a group, for the m9 scenario. An answer names a group, a person, a name, a
//! text or a Commit only by a hash of it, and a group is asked for by the same hash.
use super::account::SecretJson;
use crate::account::PeerId;
use crate::group::{DeviceId, GroupId};
use crate::message::{MessageId, MessageKey, MessageKind};
use crate::{AccountHandle, CoreError, ErrorCode};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use zeroize::Zeroize;

/// More conversations, or lines of one, than a scenario makes.
const PAGE: u32 = 50;

#[derive(Deserialize)]
#[serde(
    tag = "op",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Action {
    Create {
        title: String,
        name: String,
        invite: Vec<PeerId>,
    },
    Invite {
        group: String,
        peers: Vec<PeerId>,
    },
    /// `key` is of the invite's message, as `message_local_load_messages` gives it.
    Join {
        key: MessageKey,
        name: String,
    },
    Leave {
        group: String,
    },
    Remove {
        group: String,
        peer: PeerId,
    },
    View {
        group: String,
    },
    SendText {
        group: String,
        id: MessageId,
        body: String,
    },
    Facts {
        group: String,
    },
}
impl Drop for Action {
    fn drop(&mut self) {
        match self {
            Self::Create { title, name, .. } => {
                title.zeroize();
                name.zeroize();
            }
            Self::Join { name, .. } => name.zeroize(),
            Self::SendText { body, .. } => body.zeroize(),
            _ => {}
        }
    }
}

fn hash(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The group with this hash, also one that this person is out of. `NotAvailable` if it is not here,
/// which the scenario waits on.
async fn find(handle: &AccountHandle, wanted: &str) -> Result<GroupId, CoreError> {
    let page = handle.messages().list_conversations(None, PAGE).await?;
    let mut groups = page.items.iter().filter(|shown| shown.group.is_some());
    groups
        .find(|shown| hash(&shown.id.0) == wanted)
        .map(|shown| shown.id)
        .ok_or_else(|| CoreError::new(ErrorCode::NotAvailable, "No such group"))
}

pub async fn execute(
    handle: Option<AccountHandle>,
    op: &str,
    mut args: SecretJson,
) -> Result<Value, CoreError> {
    let op = op
        .strip_prefix("group_local_")
        .ok_or_else(super::protocol::invalid)?;
    let command = SecretJson(json!({"op":op,"args":std::mem::take(&mut args.0)}));
    let mut action = Action::deserialize(&command.0).map_err(|_| super::protocol::invalid())?;
    let handle =
        handle.ok_or_else(|| CoreError::new(ErrorCode::NotAvailable, "Account not opened"))?;
    let groups = handle.groups();
    Ok(match &mut action {
        Action::Create {
            title,
            name,
            invite,
        } => {
            let (title, name) = (std::mem::take(title), std::mem::take(name));
            let group = groups.create(title, name, std::mem::take(invite)).await?;
            json!({"group": hash(&group.0)})
        }
        Action::Invite { group, peers } => {
            let group = find(&handle, group).await?;
            groups.invite(group, std::mem::take(peers)).await?;
            Value::Null
        }
        Action::Join { key, name } => {
            let group = groups.join(*key, std::mem::take(name)).await?;
            json!({"group": hash(&group.0)})
        }
        Action::Leave { group } => {
            groups.leave(find(&handle, group).await?).await?;
            Value::Null
        }
        Action::Remove { group, peer } => {
            groups.remove(find(&handle, group).await?, *peer).await?;
            Value::Null
        }
        Action::View { group } => {
            let view = groups.view(find(&handle, group).await?).await?;
            let mut members: Vec<_> = view
                .members
                .iter()
                .map(|member| (hash(&member.peer.0), member))
                .collect();
            // By hash, so that every device answers in the same order.
            members.sort_by(|a, b| a.0.cmp(&b.0));
            let members: Vec<_> = members
                .into_iter()
                .map(|(peer, member)| {
                    json!({
                        "peer": peer,
                        "name": hash(member.name.as_bytes()),
                        "owner": member.owner,
                        "me": member.me,
                        "contact": member.contact,
                    })
                })
                .collect();
            json!({
                "title": hash(view.title.as_bytes()),
                "phase": view.phase,
                "connecting": view.connecting,
                "members": members,
                "invited": view.invited.len(),
            })
        }
        Action::SendText { group, id, body } => {
            let group = find(&handle, group).await?;
            let sent = groups.send_text(group, *id, std::mem::take(body)).await?;
            json!({"text": hash(&sent.key.id.0)})
        }
        Action::Facts { group } => facts(&handle, find(&handle, group).await?).await?,
    })
}

async fn facts(handle: &AccountHandle, group: GroupId) -> Result<Value, CoreError> {
    let fixture = handle.storage_test_fixture();
    let status = fixture.group_status(group).await?;
    let look = fixture.group_look(group).await?;
    let page = handle.messages().load_messages(group, None, PAGE).await?;
    let mut lines = page.items;
    lines.sort_by_key(|line| line.lamport);
    let texts = lines.iter().filter(|line| line.kind == MessageKind::Text);
    let texts: Vec<_> = texts.map(|line| hash(&line.key.id.0)).collect();
    let linked = BTreeSet::<DeviceId>::from_iter(handle.group_test_linked().await?);
    let leaves = &status.tip.leaves;
    let mut devices: Vec<_> = leaves.iter().map(|device| hash(&device.peer.0)).collect();
    devices.sort();
    let made = look.made.iter().map(|(epoch, commit, parent)| {
        json!({
            "epoch": epoch,
            "commit": hash(&commit.0),
            "parent": parent.map(|parent| hash(&parent.0)),
        })
    });
    let tip = status.tip.commits.last();
    Ok(json!({
        "phase": status.phase,
        // The last Commit of the state this device is in.
        "tip": tip.map(|(_, commit)| hash(&commit.0)),
        "epoch": tip.map(|(epoch, _)| epoch),
        // The Commits that this device made, whichever branch won.
        "made": made.collect::<Vec<_>>(),
        // The person of each device in that state.
        "devices": devices,
        // With how many of the other devices there is a session.
        "links": leaves.iter().filter(|device| linked.contains(device)).count(),
        // Entries that wait for something else to come (`group_entry.state`).
        "waiting": look.entries.iter().filter(|entry| entry.2 == 0).count(),
        // Another branch wins, and this device cannot go there by itself.
        "lost": status.lost,
        "texts": texts,
        // Lines that say that texts are missing.
        "gaps": lines.iter().filter(|line| line.kind == MessageKind::Gap).count(),
    }))
}

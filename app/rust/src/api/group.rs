//! Group conversations: what the app does in them and shows of them. The texts of a group are read
//! with `load_messages`, and a change of any of this comes as `ChatEvent::MessagesChanged` of its
//! conversation.
use super::chat::{CoreError, MessageKey};
use super::message::{GroupPhase, MessageView, id, integer};
use chat_core::ConversationId;
use chat_core::account::PeerId;
use std::fmt;

/// An invite as its message (`MessageKind::Invite`) shows it. All of it is what the inviter says.
#[derive(Clone, PartialEq, Eq)]
pub struct InviteCard {
    /// The group's conversation. It is there once the state is `Joined`.
    pub group: Vec<u8>,
    pub inviter: Vec<u8>,
    /// Empty when the group has no name yet.
    pub title: String,
    pub names: Vec<String>,
    pub count: u32,
    pub expires_at_ms: u64,
    pub state: InviteState,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteState {
    Open,
    Expired,
    /// Accepted. Whether this device is in is for `group_view` to say.
    Joined,
    /// Declined, or accepted and given up.
    Declined,
}
#[derive(Clone, PartialEq, Eq)]
pub struct GroupMember {
    pub peer: Vec<u8>,
    /// What the person goes by in the group.
    pub name: String,
    pub owner: bool,
    pub me: bool,
    pub contact: bool,
}
#[derive(Clone, PartialEq, Eq)]
pub struct FormerMember {
    pub peer: Vec<u8>,
    /// What the person went by in the group.
    pub name: String,
}
#[derive(Clone, PartialEq, Eq)]
pub struct GroupView {
    pub id: Vec<u8>,
    pub title: String,
    pub phase: GroupPhase,
    /// This device waits for a member to let it in, and the person is a member, or may be one on
    /// another own device. Leaving would end that. If it is false while `phase` is `Joining`, the
    /// person waits to get in and may cancel with `leave_group`.
    pub connecting: bool,
    pub i_am_owner: bool,
    /// Empty once this person is out.
    pub members: Vec<GroupMember>,
    /// Whoever else has something in the conversation. When this person is out, that is everyone.
    pub former: Vec<FormerMember>,
    /// Whom this account invited and who can still accept. No other member knows of them.
    pub invited: Vec<Vec<u8>>,
    /// There is no place for another person.
    pub full: bool,
}
impl fmt::Debug for InviteCard {
    /// Never prints ids, names or the title.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InviteCard")
            .field("count", &self.count)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}
impl fmt::Debug for GroupMember {
    /// Never prints the id or the name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GroupMember")
    }
}
impl fmt::Debug for FormerMember {
    /// Never prints the id or the name.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FormerMember")
    }
}
impl fmt::Debug for GroupView {
    /// Never prints ids, names or the title.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupView")
            .field("phase", &self.phase)
            .field("connecting", &self.connecting)
            .field("members", &self.members.len())
            .field("full", &self.full)
            .finish_non_exhaustive()
    }
}

fn handle() -> Result<chat_core::GroupHandle, CoreError> {
    crate::global::CORE
        .account()
        .map(|account| account.groups())
        .map_err(Into::into)
}
fn group_id(group: Vec<u8>) -> Result<ConversationId, CoreError> {
    id(group).map(ConversationId)
}
fn peers(peers: Vec<Vec<u8>>) -> Result<Vec<PeerId>, CoreError> {
    peers.into_iter().map(|peer| id(peer).map(PeerId)).collect()
}

/// Founds a group and invites these contacts. The title has at most 128 bytes of UTF-8, a person's
/// name 64, and neither may be blank. Returns the conversation, which is there at once.
pub async fn create_group(
    title: String,
    my_name: String,
    invite: Vec<Vec<u8>>,
) -> Result<Vec<u8>, CoreError> {
    let invite = peers(invite)?;
    let group = handle()?.create(title, my_name, invite).await?;
    Ok(group.0.to_vec())
}
/// Invites contacts, all or none. Any member may.
pub async fn invite_to_group(group: Vec<u8>, invite: Vec<Vec<u8>>) -> Result<(), CoreError> {
    let (group, invite) = (group_id(group)?, peers(invite)?);
    handle()?.invite(group, invite).await.map_err(Into::into)
}
/// The invite that a message of kind `Invite` carries.
pub async fn group_invite_card(key: MessageKey) -> Result<InviteCard, CoreError> {
    let key = key.try_into()?;
    let card = handle()?.invite_card(key).await?;
    Ok(card.into())
}
/// Accepts an invite. Returns the conversation, which is there at once. This device is in when a
/// member's device has answered. Until then `leave_group` gives up.
pub async fn join_group(key: MessageKey, my_name: String) -> Result<Vec<u8>, CoreError> {
    let key = key.try_into()?;
    let group = handle()?.join(key, my_name).await?;
    Ok(group.0.to_vec())
}
/// Nobody is told.
pub async fn decline_group(key: MessageKey) -> Result<(), CoreError> {
    let key = key.try_into()?;
    handle()?.decline(key).await.map_err(Into::into)
}
/// Leaves the group on all devices of this account, or gives up before getting in.
pub async fn leave_group(group: Vec<u8>) -> Result<(), CoreError> {
    let group = group_id(group)?;
    handle()?.leave(group).await.map_err(Into::into)
}
/// Takes a member out. Only the owner may.
pub async fn remove_from_group(group: Vec<u8>, peer: Vec<u8>) -> Result<(), CoreError> {
    let (group, peer) = (group_id(group)?, PeerId(id(peer)?));
    handle()?.remove(group, peer).await.map_err(Into::into)
}
/// Gives the group another title. Only the owner may.
pub async fn rename_group(group: Vec<u8>, title: String) -> Result<(), CoreError> {
    let group = group_id(group)?;
    handle()?.rename(group, title).await.map_err(Into::into)
}
pub async fn group_view(group: Vec<u8>) -> Result<GroupView, CoreError> {
    let group = group_id(group)?;
    let view = handle()?.view(group).await?;
    Ok(view.into())
}
/// Writes a text to everyone in the group. It goes out by itself, however long that takes. The same
/// `id` (16 random bytes) with the same text again changes nothing.
pub async fn send_group_text(
    group: Vec<u8>,
    id: Vec<u8>,
    body: String,
) -> Result<MessageView, CoreError> {
    let (group, id) = (group_id(group)?, chat_core::MessageId(self::id(id)?));
    let sent = handle()?.send_text(group, id, body).await?;
    Ok(sent.into())
}
/// The person has seen everything up to this lamport.
pub async fn mark_group_read(group: Vec<u8>, lamport: u64) -> Result<(), CoreError> {
    let (group, lamport) = (group_id(group)?, integer(lamport)?);
    handle()?
        .mark_read(group, lamport)
        .await
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::chat::ErrorCode;
    use crate::api::message::MessageCursor;
    use chat_core::account::InstallationId;

    fn code<T>(result: Result<T, CoreError>) -> Option<ErrorCode> {
        result.err().map(|error| error.code)
    }

    /// No account is open here, so ids that are fine end in another error.
    #[tokio::test]
    async fn group_ids_are_length_checked() {
        let (group, peer) = (vec![1; 32], vec![2; 32]);
        let key = MessageKey {
            conversation: vec![1; 32],
            sender: vec![2; 32],
            installation: vec![3; 32],
            id: vec![4; 16],
        };
        let all = async |group: &[u8], peer: &[u8], key: &MessageKey, id: &[u8]| {
            let (group, text) = (|| group.to_vec(), || "text".to_owned());
            // The wrong one is not the first of the list.
            let people = || vec![vec![9; 32], peer.to_vec()];
            [
                ("create", code(create_group(text(), text(), people()).await)),
                ("invite", code(invite_to_group(group(), people()).await)),
                ("card", code(group_invite_card(key.clone()).await)),
                ("join", code(join_group(key.clone(), text()).await)),
                ("decline", code(decline_group(key.clone()).await)),
                ("leave", code(leave_group(group()).await)),
                (
                    "remove",
                    code(remove_from_group(group(), peer.to_vec()).await),
                ),
                ("rename", code(rename_group(group(), text()).await)),
                ("view", code(group_view(group()).await)),
                (
                    "text",
                    code(send_group_text(group(), id.to_vec(), text()).await),
                ),
                ("read", code(mark_group_read(group(), 1).await)),
            ]
        };
        let refuses = async |group: &[u8], peer: &[u8], key: &MessageKey, id: &[u8]| {
            let all = all(group, peer, key, id).await.into_iter();
            let refused = all.filter(|(_, code)| *code == Some(ErrorCode::InvalidMessage));
            refused.map(|(name, _)| name).collect::<Vec<_>>()
        };
        let id = [4; 16];
        assert!(refuses(&group, &peer, &key, &id).await.is_empty());
        for wrong in [0, 31, 33] {
            let wrong = vec![1; wrong];
            assert_eq!(
                refuses(&wrong, &peer, &key, &id).await,
                [
                    "invite", "leave", "remove", "rename", "view", "text", "read"
                ]
            );
            assert_eq!(
                refuses(&group, &wrong, &key, &id).await,
                ["create", "invite", "remove"]
            );
            let part = |change: fn(&mut MessageKey) -> &mut Vec<u8>| {
                let mut key = key.clone();
                *change(&mut key) = wrong.clone();
                key
            };
            for key in [
                part(|key| &mut key.conversation),
                part(|key| &mut key.sender),
                part(|key| &mut key.installation),
                part(|key| &mut key.id),
            ] {
                assert_eq!(
                    refuses(&group, &peer, &key, &id).await,
                    ["card", "join", "decline"]
                );
            }
        }
        for wrong in [0, 15, 17] {
            let wrong = vec![4; wrong];
            assert_eq!(refuses(&group, &peer, &key, &wrong).await, ["text"]);
        }
        let read = mark_group_read(group, i64::MAX as u64 + 1).await;
        assert_eq!(code(read), Some(ErrorCode::InvalidMessage));
    }

    fn view() -> chat_core::GroupView {
        let member = |n: u8, owner, me, contact| chat_core::GroupMember {
            peer: PeerId([n; 32]),
            name: format!("person {n}"),
            owner,
            me,
            contact,
        };
        chat_core::GroupView {
            id: ConversationId([0xEE; 32]),
            title: "hiking".into(),
            phase: chat_core::GroupPhase::Member,
            connecting: true,
            i_am_owner: false,
            members: vec![
                member(1, true, false, false),
                member(2, false, true, false),
                member(3, false, false, true),
            ],
            former: vec![chat_core::FormerMember {
                peer: PeerId([4; 32]),
                name: "person 4".into(),
            }],
            invited: vec![PeerId([5; 32]), PeerId([6; 32])],
            full: false,
        }
    }
    fn card() -> chat_core::InviteCard {
        chat_core::InviteCard {
            group: ConversationId([0xEE; 32]),
            inviter: PeerId([0xEE; 32]),
            title: "hiking".into(),
            names: vec!["person 1".into(), "person 2".into()],
            count: 7,
            expires_at_ms: 8,
            state: chat_core::InviteState::Open,
        }
    }

    #[test]
    fn group_views_convert_every_field() {
        let member = |n: u8, owner, me, contact| GroupMember {
            peer: vec![n; 32],
            name: format!("person {n}"),
            owner,
            me,
            contact,
        };
        let expected = GroupView {
            id: vec![0xEE; 32],
            title: "hiking".into(),
            phase: GroupPhase::Member,
            connecting: true,
            i_am_owner: false,
            members: vec![
                member(1, true, false, false),
                member(2, false, true, false),
                member(3, false, false, true),
            ],
            former: vec![FormerMember {
                peer: vec![4; 32],
                name: "person 4".into(),
            }],
            invited: vec![vec![5; 32], vec![6; 32]],
            full: false,
        };
        assert_eq!(GroupView::from(view()), expected);
        // The flags do not stand for each other.
        for (connecting, i_am_owner, full) in [(false, true, false), (false, false, true)] {
            let core = chat_core::GroupView {
                connecting,
                i_am_owner,
                full,
                ..view()
            };
            let shown = GroupView::from(core);
            assert_eq!(
                (shown.connecting, shown.i_am_owner, shown.full),
                (connecting, i_am_owner, full)
            );
        }
        use chat_core::InviteState as S;
        for (core, state) in [
            (S::Open, InviteState::Open),
            (S::Expired, InviteState::Expired),
            (S::Joined, InviteState::Joined),
            (S::Declined, InviteState::Declined),
        ] {
            let core = chat_core::InviteCard {
                state: core,
                ..card()
            };
            let expected = InviteCard {
                group: vec![0xEE; 32],
                inviter: vec![0xEE; 32],
                title: "hiking".into(),
                names: vec!["person 1".into(), "person 2".into()],
                count: 7,
                expires_at_ms: 8,
                state,
            };
            assert_eq!(InviteCard::from(core), expected);
        }
        use chat_core::GroupPhase as P;
        for (core, phase) in [
            (P::Joining, GroupPhase::Joining),
            (P::Member, GroupPhase::Member),
            (P::Leaving, GroupPhase::Leaving),
            (P::Left, GroupPhase::Left),
        ] {
            assert_eq!(GroupPhase::from(core), phase);
        }
    }

    fn message(kind: chat_core::MessageKind, body: &str) -> chat_core::MessageView {
        chat_core::MessageView {
            key: chat_core::MessageKey {
                conversation: ConversationId([1; 32]),
                sender: PeerId([2; 32]),
                installation: InstallationId([3; 32]),
                id: chat_core::MessageId([4; 16]),
            },
            lamport: 5,
            sent_at_ms: 6,
            body: body.into(),
            outgoing: true,
            state: chat_core::DeliveryState::SentDirect,
            cancel_requested: false,
            block: None,
            kind,
            read_by: 3,
        }
    }

    /// What the row of such an invite says is no text of anybody.
    #[test]
    fn an_invite_without_a_title_has_no_text() {
        use chat_core::MessageKind as K;
        let shown = |kind, body| MessageView::from(message(kind, body)).body;
        assert_eq!(shown(K::Invite, "그룹"), "");
        assert_eq!(shown(K::Invite, "hiking"), "hiking");
        assert_eq!(shown(K::Text, "그룹"), "그룹");
        assert_eq!(shown(K::Joined, "그룹"), "그룹");
    }

    #[test]
    fn a_group_message_keeps_its_kind_and_readers() {
        use crate::api::message::MessageKind;
        use chat_core::MessageKind as K;
        for (core, kind) in [
            (K::Text, MessageKind::Text),
            (K::Invite, MessageKind::Invite),
            (K::Joined, MessageKind::Joined),
            (K::Left, MessageKind::Left),
            (K::Removed, MessageKind::Removed),
            (K::Renamed, MessageKind::Renamed),
            (K::Gap, MessageKind::Gap),
            (K::Start, MessageKind::Start),
        ] {
            let shown = MessageView::from(message(core, "person 2"));
            assert_eq!((shown.kind, shown.read_by), (kind, 3));
            assert_eq!((shown.key.sender, shown.outgoing), (vec![2; 32], true));
        }
    }

    #[test]
    fn names_and_bodies_are_not_in_debug() {
        let cursor = MessageCursor {
            lamport: 1,
            installation: vec![0xEE; 32],
            id: vec![4; 16],
        };
        let (view, card) = (GroupView::from(view()), InviteCard::from(card()));
        for printed in [
            format!("{view:?}"),
            format!("{:?}", view.members),
            format!("{:?}", view.former),
            format!("{card:?}"),
            format!("{cursor:?}"),
        ] {
            let hidden = ["hiking", "person", "238"];
            assert!(
                !hidden.iter().any(|text| printed.contains(text)),
                "{printed}"
            );
        }
    }
}

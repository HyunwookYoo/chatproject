import 'dart:typed_data';

import '../core_client.dart';
import '../message/message_bridge.dart' show MessageKey, MessageView;
import '../src/rust/api/chat.dart' as rust;
import '../src/rust/api/group.dart' as generated;
import '../src/rust/api/group.dart' show GroupView, InviteCard;

export '../src/rust/api/group.dart'
    show FormerMember, GroupMember, GroupView, InviteCard, InviteState;

/// The core's group calls, behind an interface for widget tests. The texts of a group are read like
/// those of any conversation, by `MessageClient`.
abstract interface class GroupClient {
  Stream<rust.ChatEvent> events();
  Future<Uint8List> createGroup({
    required String title,
    required String myName,
    required List<Uint8List> invite,
  });
  Future<void> inviteToGroup({
    required List<int> group,
    required List<Uint8List> invite,
  });
  Future<InviteCard> groupInviteCard({required MessageKey key});
  Future<Uint8List> joinGroup({
    required MessageKey key,
    required String myName,
  });
  Future<void> declineGroup({required MessageKey key});
  Future<void> leaveGroup({required List<int> group});
  Future<void> removeFromGroup({
    required List<int> group,
    required List<int> peer,
  });
  Future<void> renameGroup({required List<int> group, required String title});
  Future<GroupView> groupView({required List<int> group});
  Future<MessageView> sendGroupText({
    required List<int> group,
    required List<int> id,
    required String body,
  });
  Future<void> markGroupRead({
    required List<int> group,
    required BigInt lamport,
  });
}

class FrbGroupClient implements GroupClient {
  FrbGroupClient(this.core);
  final CoreClient core;
  @override
  Stream<rust.ChatEvent> events() => core.events();
  @override
  Future<Uint8List> createGroup({
    required String title,
    required String myName,
    required List<Uint8List> invite,
  }) => generated.createGroup(title: title, myName: myName, invite: invite);
  @override
  Future<void> inviteToGroup({
    required List<int> group,
    required List<Uint8List> invite,
  }) => generated.inviteToGroup(group: group, invite: invite);
  @override
  Future<InviteCard> groupInviteCard({required MessageKey key}) =>
      generated.groupInviteCard(key: key);
  @override
  Future<Uint8List> joinGroup({
    required MessageKey key,
    required String myName,
  }) => generated.joinGroup(key: key, myName: myName);
  @override
  Future<void> declineGroup({required MessageKey key}) =>
      generated.declineGroup(key: key);
  @override
  Future<void> leaveGroup({required List<int> group}) =>
      generated.leaveGroup(group: group);
  @override
  Future<void> removeFromGroup({
    required List<int> group,
    required List<int> peer,
  }) => generated.removeFromGroup(group: group, peer: peer);
  @override
  Future<void> renameGroup({required List<int> group, required String title}) =>
      generated.renameGroup(group: group, title: title);
  @override
  Future<GroupView> groupView({required List<int> group}) =>
      generated.groupView(group: group);
  @override
  Future<MessageView> sendGroupText({
    required List<int> group,
    required List<int> id,
    required String body,
  }) => generated.sendGroupText(group: group, id: id, body: body);
  @override
  Future<void> markGroupRead({
    required List<int> group,
    required BigInt lamport,
  }) => generated.markGroupRead(group: group, lamport: lamport);
}

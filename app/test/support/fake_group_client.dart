import 'dart:async';
import 'dart:typed_data';

import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/group/group_client.dart';
import 'package:chat_app/group/group_model.dart';
import 'package:chat_app/message/message_bridge.dart';
import 'package:chat_app/message/message_model.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as rust;

import '../account_model_test.dart' show FakeAccountClient;
import 'conversation_fixture.dart' show ReadClient;
import 'fake_message_client.dart';

const me = 9;

GroupMember member(
  int peer,
  String name, {
  bool owner = false,
  bool contact = false,
}) => GroupMember(
  peer: bytes(peer),
  name: name,
  owner: owner,
  me: peer == me,
  contact: contact,
);

FormerMember former(int peer, String name) =>
    FormerMember(peer: bytes(peer), name: name);

GroupView groupNow({
  String title = '주말 등산',
  GroupPhase phase = GroupPhase.member,
  bool connecting = false,
  List<GroupMember>? members,
  List<FormerMember> former = const [],
  List<int> invited = const [],
  bool full = false,
}) {
  final people =
      members ??
      [member(me, '현우'), member(2, '민수닉', owner: true, contact: true)];
  return GroupView(
    id: bytes(1),
    title: title,
    phase: phase,
    connecting: connecting,
    iAmOwner: people.any((person) => person.me && person.owner),
    members: people,
    former: former,
    invited: [for (final peer in invited) bytes(peer)],
    full: full,
  );
}

InviteCard inviteCard({
  String title = '주말 등산',
  List<String> names = const ['민수', '지영', '현우', '보라'],
  InviteState state = InviteState.open,
  Duration left = const Duration(days: 7),
}) => InviteCard(
  group: bytes(30),
  inviter: bytes(2),
  title: title,
  names: names,
  count: names.length,
  expiresAtMs: BigInt.from(DateTime.now().add(left).millisecondsSinceEpoch),
  state: state,
);

/// A row of a group from `sender`, or of the chat with them.
MessageView groupMessage(
  int id, {
  int sender = 2,
  String body = 'Public group text',
  MessageKind kind = MessageKind.text,
  DeliveryState state = DeliveryState.sentDirect,
  int readBy = 0,
}) => MessageView(
  key: MessageKey(
    conversation: bytes(1),
    sender: bytes(sender),
    installation: bytes(3),
    id: Uint8List.fromList([id >> 8, id & 255, ...List.filled(14, 0)]),
  ),
  lamport: BigInt.from(id),
  sentAtMs: BigInt.from(1766800000000),
  body: body,
  outgoing:
      sender == me && [MessageKind.text, MessageKind.invite].contains(kind),
  state: state,
  cancelRequested: false,
  kind: kind,
  readBy: readBy,
);

ConversationView groupRow(
  int id, {
  String title = '주말 등산',
  int members = 4,
  GroupPhase phase = GroupPhase.member,
  MessageView? last,
  int unread = 0,
  int revision = 1,
}) => ConversationView(
  id: bytes(id),
  group: GroupSummary(title: title, members: members, phase: phase),
  last: last,
  unread: BigInt.from(unread),
  changeRevision: BigInt.from(revision),
);

/// The core's group calls, recorded. What they change is for the test to say.
class FakeGroupClient implements GroupClient {
  FakeGroupClient(this.messages);

  /// Has the one event bus.
  final FakeMessageClient messages;
  GroupView view = groupNow();

  /// Groups that are not like `view`, by the byte of their id.
  final others = <int, GroupView>{};
  InviteCard card = inviteCard();

  /// What the next commands fail with, and what happens before they answer.
  rust.ErrorCode? failure;
  void Function()? before;

  /// Holds the answer of the next commands back.
  Completer<void>? answer;
  Completer<GroupView>? pending;
  rust.ErrorCode? viewFailure;
  final calls = <String>[];
  final sent = <({String id, String body})>[];
  final reads = <int>[];
  int views = 0;
  int cards = 0;

  Future<void> _call(String call) async {
    calls.add(call);
    before?.call();
    if (answer case final answer?) await answer.future;
    if (failure case final code?) {
      throw rust.CoreError(code: code, detail: 'private');
    }
  }

  static String _peers(List<Uint8List> peers) =>
      peers.map((peer) => peer.first).join(',');

  @override
  Stream<rust.ChatEvent> events() => messages.events();
  @override
  Future<Uint8List> createGroup({
    required String title,
    required String myName,
    required List<Uint8List> invite,
  }) async {
    await _call('create:$title:$myName:${_peers(invite)}');
    return bytes(1);
  }

  @override
  Future<void> inviteToGroup({
    required List<int> group,
    required List<Uint8List> invite,
  }) => _call('invite:${_peers(invite)}');
  @override
  Future<InviteCard> groupInviteCard({required MessageKey key}) async {
    cards++;
    return card;
  }

  @override
  Future<Uint8List> joinGroup({
    required MessageKey key,
    required String myName,
  }) async {
    await _call('join:$myName');
    return card.group;
  }

  @override
  Future<void> declineGroup({required MessageKey key}) => _call('decline');
  @override
  Future<void> leaveGroup({required List<int> group}) => _call('leave');
  @override
  Future<void> removeFromGroup({
    required List<int> group,
    required List<int> peer,
  }) => _call('remove:${peer.first}');
  @override
  Future<void> renameGroup({required List<int> group, required String title}) =>
      _call('rename:$title');
  @override
  Future<GroupView> groupView({required List<int> group}) async {
    views++;
    if (viewFailure case final code?) {
      throw rust.CoreError(code: code, detail: 'private');
    }
    if (pending case final pending?) return pending.future;
    return others[group.first] ?? view;
  }

  @override
  Future<MessageView> sendGroupText({
    required List<int> group,
    required List<int> id,
    required String body,
  }) async {
    sent.add((id: id.join(','), body: body));
    await _call('send');
    return groupMessage(900, sender: me, body: body);
  }

  @override
  Future<void> markGroupRead({
    required List<int> group,
    required BigInt lamport,
  }) async => reads.add(lamport.toInt());
}

a.ContactView groupContact(int peer, String alias) => a.ContactView(
  peerId: bytes(peer),
  alias: alias,
  verified: false,
  newDevice: false,
  deviceUnverified: false,
  introducing: false,
);

final _record = a.RecordView(
  generation: bytes(1, 16),
  issuedAt: BigInt.one,
  expiresAt: BigInt.two,
  devices: [],
);

/// An account with two contacts, 민수 (2) and 지영 (3), and the group 1.
class GroupFixture {
  final accountClient = FakeAccountClient();
  final client = ReadClient()..rows = [];
  late final groups = FakeGroupClient(client);
  late final AccountModel accounts;
  late final MessageModel model;
  GroupModel? _group;

  /// Reads the group when a test first asks for it.
  GroupModel get group =>
      _group ??= GroupModel(groups, account: accounts, group: bytes(1));
  int _revision = 1;

  Future<void> open() async {
    accounts = AccountModel(accountClient);
    await accounts.open();
    contacts([groupContact(2, '민수'), groupContact(3, '지영')]);
    model = MessageModel(client, account: accounts, groups: groups);
  }

  void contacts(
    List<a.ContactView> contacts, {
    a.AccountPhase phase = a.AccountPhase.active,
    bool published = true,
  }) => accounts.applySnapshot(
    a.AccountView(
      revision: BigInt.from(++_revision),
      phase: phase,
      publicPeerId: bytes(me),
      installation: bytes(8),
      devices: [],
      contacts: contacts,
      remoteRecords: [],
      publishIntents: [],
      publication: a.PublicationView(
        canRepublishAccepted: false,
        canReplaceConflict: false,
        leftOut: false,
        state: a.PublicationState.observed,
        accepted: published ? _record : null,
        observedSeq: BigInt.one,
        allocatedSeq: BigInt.one,
        tombstones: [],
        pendingCount: 0,
        pendingNotifications: [],
        gone: [],
      ),
      disclosurePossible: false,
      pendingPairTransactions: [],
      pairResumes: [],
      pendingImportRequiresRemoteRevoke: false,
    ),
  );

  /// The group is this now, and the core says so.
  void becomes(GroupView view) {
    groups.view = view;
    client.changed(client.revision.toInt() + 1);
  }

  Future<void> close() async {
    _group?.dispose();
    model.dispose();
    accounts.dispose();
    await client.controller.close();
    await accountClient.controller.close();
  }
}

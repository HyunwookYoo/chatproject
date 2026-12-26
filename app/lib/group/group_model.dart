import 'dart:async';

import 'package:flutter/foundation.dart';

import '../account/account_model.dart';
import '../message/message_bridge.dart' show GroupPhase;
import '../message/message_model.dart' show hasConversations;
import '../src/rust/api/account.dart' as a;
import '../src/rust/api/chat.dart' as rust;
import 'group_client.dart';
import 'group_text.dart';
import 'reread.dart';

/// One group as this person sees it now, and what the person does to it. The last view stays until
/// the next one is there, so nothing blinks. Borrows the opened account.
class GroupModel extends ChangeNotifier {
  GroupModel(this.client, {required this.account, required List<int> group})
    : id = Uint8List.fromList(group) {
    _subscription = client.events().listen((event) {
      if (event case rust.ChatEvent_MessagesChanged(
        :final conversation,
      ) when listEquals(conversation, id)) {
        unawaited(refresh());
      }
    });
    account.addListener(_accountChanged);
    _accountChanged();
  }

  final GroupClient client;
  final AccountModel account;
  final Uint8List id;
  late final StreamSubscription<rust.ChatEvent> _subscription;
  late final Future<void> Function() refresh = Reread(_read).call;
  List<a.ContactView>? _contacts;
  bool _ready = false;
  bool _disposed = false;

  GroupView? view;
  late People people = People(account.snapshot);
  bool busy = false;

  /// Of the last thing the person did, or of reading a group that never came up.
  rust.ErrorCode? errorCode;
  bool _ownerOnly = false;

  /// Says why there is no view.
  String get absence => _ready ? error ?? '그룹을 불러오는 중' : '계정을 열면 대화를 볼 수 있어요.';
  String? get error => errorCode == null
      ? null
      : groupErrorMessage(errorCode!, account.snapshot, ownerOnly: _ownerOnly);

  /// The members know this person as one of them.
  bool get isIn => view?.members.any((member) => member.me) ?? false;

  /// The person said yes on this device and nobody let them in yet, so that can still be taken back.
  bool get mayCancel => view?.phase == GroupPhase.joining && !view!.connecting;
  bool get isOver =>
      view?.phase == GroupPhase.leaving || view?.phase == GroupPhase.left;

  void _accountChanged() {
    final next = account.snapshot;
    final ready = hasConversations(next);
    if (ready == _ready && identical(next?.contacts, _contacts)) return;
    final contacts = next?.contacts;
    final changed = ready != _ready || !_sameContacts(contacts, _contacts);
    _ready = ready;
    _contacts = contacts;
    if (!changed) return;
    if (!ready) {
      view = null;
      errorCode = null;
    }
    people = People(next, view);
    notifyListeners();
    if (ready) unawaited(refresh());
  }

  Future<void> _read() async {
    if (_disposed || !_ready) return;
    try {
      final next = await client.groupView(group: id);
      if (_disposed || !_ready) return;
      if (view == null) errorCode = null;
      if (_same(view, next)) return;
      view = next;
      people = People(account.snapshot, next);
    } catch (failure) {
      // What was read before is still the best there is. The next event reads again.
      if (_disposed || view != null) return;
      errorCode = groupErrorCode(failure);
    }
    notifyListeners();
  }

  Future<bool> invite(List<Uint8List> peers) =>
      _run(() => client.inviteToGroup(group: id, invite: peers));
  Future<bool> remove(List<int> peer) => _run(
    () => client.removeFromGroup(group: id, peer: peer),
    ownerOnly: true,
  );
  Future<bool> rename(String title) =>
      _run(() => client.renameGroup(group: id, title: title), ownerOnly: true);

  /// Also takes an answer back that let nobody in yet.
  Future<bool> leave() => _run(() => client.leaveGroup(group: id));

  /// What the call changed comes with an event.
  Future<bool> _run(
    Future<void> Function() action, {
    bool ownerOnly = false,
  }) async {
    if (busy || !_ready) return false;
    _ownerOnly = ownerOnly;
    final before = view;
    busy = true;
    errorCode = null;
    notifyListeners();
    rust.ErrorCode? failed;
    try {
      await action();
    } catch (failure) {
      failed = groupErrorCode(failure);
      await refresh();
      // The group is not what the person saw. The screen shows by now what it is.
      if (failed == rust.ErrorCode.notAvailable && !_same(before, view)) {
        failed = null;
      }
      return false;
    } finally {
      busy = false;
      if (!_disposed) {
        errorCode = failed;
        notifyListeners();
      }
    }
    return true;
  }

  void clearError() {
    if (errorCode == null || view == null) return;
    errorCode = null;
    notifyListeners();
  }

  @override
  void dispose() {
    _disposed = true;
    account.removeListener(_accountChanged);
    unawaited(_subscription.cancel());
    super.dispose();
  }
}

// The generated == compares lists by identity.
bool _sameContacts(List<a.ContactView>? one, List<a.ContactView>? other) =>
    listEquals(
      one?.map((c) => '${c.peerId}${c.alias}').toList(),
      other?.map((c) => '${c.peerId}${c.alias}').toList(),
    );

bool _same(GroupView? one, GroupView? other) =>
    one != null && other != null && listEquals(_shown(one), _shown(other));

List<Object> _shown(GroupView view) => [
  view.title,
  view.phase,
  view.connecting,
  view.iAmOwner,
  view.full,
  for (final m in view.members) ...[
    'member',
    '${m.peer}',
    m.name,
    m.owner,
    m.me,
    m.contact,
  ],
  for (final f in view.former) ...['former', '${f.peer}', f.name],
  for (final peer in view.invited) '$peer',
];

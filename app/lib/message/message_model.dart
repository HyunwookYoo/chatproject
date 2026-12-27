import 'dart:async';
import 'dart:math';

import 'package:flutter/foundation.dart';

import '../account/account_model.dart';
import '../group/group_client.dart';
import '../src/rust/api/account.dart' as a;
import '../src/rust/api/chat.dart' as rust;
import 'error_messages.dart';
import 'message_bridge.dart';
import 'message_client.dart';
import 'room.dart';
import 'unsent.dart';

/// Bounded, disposable projection. The existing AccountModel is borrowed, never
/// opened or disposed here; its coherent snapshot also serves late listeners.
class MessageModel extends ChangeNotifier {
  MessageModel(
    this.client, {
    required this.account,
    this.groups,
    UnsentTexts? unsent,
  }) : unsent = unsent ?? UnsentTexts() {
    _subscription = client.events().listen(
      _event,
      onError: (Object failure) => _failure(failure),
      onDone: () => _failure(null),
    );
    account.addListener(_accountChanged);
    _accountChanged();
  }

  final MessageClient client;
  final AccountModel account;

  /// Null where no group is ever opened or joined.
  final GroupClient? groups;

  /// Outlives this model if the owner keeps it.
  final UnsentTexts unsent;
  late final StreamSubscription<rust.ChatEvent> _subscription;
  bool _disposed = false;
  bool _ready = false;
  String? _identity;
  int _generation = 0;
  BigInt _seenRevision = BigInt.zero;
  bool _dirty = false;
  Future<void>? _refresh;
  Future<bool>? _send;

  /// The last try to send a cancelled text again. The typed text has its own (`Unsent.pending`).
  Sending? _resend;
  Room? _room;
  bool _loaded = false;
  int _messagePages = 1;
  int _conversationPages = 1;
  MessageCursor? _messageNext;
  ConversationCursor? _conversationNext;
  MessageCursor? _messageStart;
  MessageCursor? _messageFirstNext;
  ConversationCursor? _conversationStart;
  ConversationCursor? _conversationFirstNext;
  bool _opening = false;
  bool _commandBusy = false;
  // Replaced, never mutated: the getters hand out the stored unmodifiable lists.
  List<MessageView> _messages = const [];
  List<ConversationView> _conversations = const [];
  Map<String, bool> _connecting = const {};

  List<MessageView> get messages => _messages;
  List<ConversationView> get conversations => _conversations;

  /// `GroupView.connecting` of a group in `conversations` that is `joining`: a device waits for a group
  /// that its person may be in, or else the person waits to get in. Null if that could not be read.
  bool? isConnecting(ConversationView row) => _connecting[_bytes(row.id)];
  BigInt? revision;
  ConversationView? currentConversation;
  MessageKey? scrollAnchor;
  bool saving = false;
  bool get ready => _ready && !_disposed;

  /// What `messages` belong to, once it is open.
  Room? get room => currentConversation == null ? null : _room;

  /// The newest messages of `room` were read, also if there are none.
  bool get loaded => room != null && _loaded;
  bool get busy => _opening || _refresh != null || saving || _commandBusy;
  bool get hasOlder => currentConversation == null
      ? _conversationNext != null
      : _messageNext != null;
  bool get hasLatest => currentConversation == null
      ? _conversationStart != null || _conversationPages > 1
      : _messageStart != null || _messagePages > 1;
  rust.ErrorCode? errorCode;
  String? get error =>
      errorCode == null ? null : messageErrorMessage(errorCode!);

  bool _current(int generation) => ready && generation == _generation;

  void _accountChanged() {
    if (_disposed) return;
    final view = account.snapshot;
    final allowed = hasConversations(view);
    final identity = view == null
        ? null
        : '${_bytes(view.publicPeerId ?? [])}/${_bytes(view.installation ?? [])}';
    if (allowed != _ready || identity != _identity) {
      ++_generation;
      _ready = allowed;
      _identity = identity;
      _messages = const [];
      _conversations = const [];
      currentConversation = null;
      scrollAnchor = null;
      _room = null;
      _loaded = false;
      _send = _resend = null;
      saving = false;
      _opening = false;
      _commandBusy = false;
      _messagePages = _conversationPages = 1;
      _messageNext = null;
      _conversationNext = null;
      _messageStart = _messageFirstNext = null;
      _conversationStart = _conversationFirstNext = null;
      revision = null;
      _seenRevision = BigInt.zero;
      _dirty = false;
      errorCode = null;
    }
    notifyListeners();
  }

  void _event(rust.ChatEvent event) {
    if (!ready) return;
    final (next, conversation) = switch (event) {
      rust.ChatEvent_MessagesChanged(:final revision, :final conversation) => (
        revision,
        conversation,
      ),
      rust.ChatEvent_MessageStateChanged(:final revision, :final key) => (
        revision,
        key.conversation,
      ),
      _ => (null, null),
    };
    final room = currentConversation?.id;
    if (next == null ||
        (room != null && !listEquals(conversation, room)) ||
        next <= _seenRevision ||
        (revision != null && next <= revision!)) {
      return;
    }
    _seenRevision = next;
    unawaited(reload());
  }

  Future<void> openConversation(List<int> peer) => _open(PersonRoom(peer));
  Future<void> openGroup(List<int> group) => _open(GroupRoom(group));

  Future<void> _open(Room room) async {
    if (!ready) return;
    final generation = ++_generation;
    _room = room;
    _loaded = false;
    _send = _resend = null;
    saving = false;
    _commandBusy = false;
    _opening = true;
    _messages = const [];
    currentConversation = null;
    scrollAnchor = null;
    _messagePages = 1;
    _messageNext = null;
    _messageStart = _messageFirstNext = null;
    errorCode = null;
    notifyListeners();
    try {
      switch (room) {
        case PersonRoom(:final peer):
          final view = await client.openDm(peer: List.of(peer));
          if (!_current(generation)) return;
          // open_dm has no global revision envelope: use only selection identity.
          // A room shows no last/unread, so it never reads them.
          currentConversation = ConversationView(
            id: Uint8List.fromList(view.id),
            peer: Uint8List.fromList(view.peer!),
            unread: BigInt.zero,
            changeRevision: view.changeRevision,
          );
        case GroupRoom(:final group):
          currentConversation = ConversationView(
            id: group,
            unread: BigInt.zero,
            changeRevision: BigInt.zero,
          );
      }
      await reload();
    } catch (failure) {
      if (_current(generation)) _failure(failure);
    } finally {
      if (_current(generation)) {
        _opening = false;
        notifyListeners();
      }
    }
  }

  Future<void> loadOlder() async {
    if (!ready || busy || !hasOlder) return;
    if (currentConversation == null) {
      if (_conversationPages < 3) {
        ++_conversationPages;
      } else {
        _conversationStart = _conversationFirstNext;
      }
    } else {
      if (_messagePages < 3) {
        ++_messagePages;
      } else {
        _messageStart = _messageFirstNext;
      }
    }
    await reload();
  }

  Future<void> loadLatest() async {
    if (!ready || busy) return;
    if (currentConversation == null) {
      _conversationStart = null;
      _conversationPages = 1;
    } else {
      _messageStart = null;
      _messagePages = 1;
      scrollAnchor = null;
    }
    await reload();
  }

  /// One refresh in flight, one dirty bit. Each pass starts at the current
  /// window boundary and reads at most three pages. Only two bounded cursor
  /// boundaries survive paging; evicted bodies are not retained. Publish
  /// matching revisions, resnapshot after churn, and converge once events settle.
  Future<void> reload() {
    if (!ready) return Future.value();
    _dirty = true;
    if (_refresh != null) return _refresh!;
    // Install the guard before a client can emit a synchronous query event.
    final refresh = _refresh = Future<void>.microtask(_drain);
    notifyListeners();
    return refresh;
  }

  bool _pageCurrent(BigInt next, BigInt? passRevision, int generation) =>
      _current(generation) &&
      next >= _seenRevision &&
      (revision == null || next >= revision!) &&
      (passRevision == null || next == passRevision);

  Future<void> _drain() async {
    var generation = _generation;
    try {
      refresh:
      while (_dirty && ready) {
        _dirty = false;
        generation = _generation;
        final selected = currentConversation;
        final conversations = <String, ConversationView>{};
        final messages = <String, MessageView>{};
        BigInt? passRevision;
        var conversationCursor = _conversationStart;
        var messageCursor = _messageStart;
        ConversationCursor? conversationFirstNext;
        MessageCursor? messageFirstNext;
        var stale = false;
        // A room shows only its own messages, so it reads no conversation page.
        for (var i = 0; selected == null && i < _conversationPages; i++) {
          final ConversationPage page;
          try {
            page = await client.listConversations(
              before: conversationCursor,
              limit: 50,
            );
          } catch (failure) {
            if (!_current(generation)) continue refresh;
            // A moved/missing anchor cannot locate this older window. Return
            // to latest rather than retaining an invalid cursor or mixed rows.
            if (conversationCursor != null &&
                failure is rust.CoreError &&
                failure.code == rust.ErrorCode.invalidMessage) {
              _conversationStart = null;
              _dirty = true;
              continue refresh;
            }
            rethrow;
          }
          if (!_current(generation)) {
            stale = true;
            break;
          }
          if (!_pageCurrent(page.revision, passRevision, generation)) {
            stale = true;
            _dirty = true;
            break;
          }
          passRevision = page.revision;
          for (final row in page.items) {
            conversations[_bytes(row.id)] = row;
          }
          conversationCursor = page.next;
          if (i == 0) conversationFirstNext = page.next;
          if (conversationCursor == null) break;
        }
        if (stale) continue;
        if (selected != null) {
          for (var i = 0; i < _messagePages; i++) {
            final MessagePage page;
            try {
              page = await client.loadMessages(
                conversation: selected.id,
                before: messageCursor,
                limit: 50,
              );
            } catch (_) {
              if (!_current(generation)) continue refresh;
              rethrow;
            }
            if (!_current(generation)) {
              stale = true;
              break;
            }
            if (!_pageCurrent(page.revision, passRevision, generation)) {
              stale = true;
              _dirty = true;
              break;
            }
            passRevision = page.revision;
            for (final row in page.items) {
              messages[_key(row.key)] = row;
            }
            messageCursor = page.next;
            if (i == 0) messageFirstNext = page.next;
            if (messageCursor == null) break;
          }
        }
        if (stale || !_current(generation)) continue;
        final connecting = await _readConnecting(conversations.values);
        if (!_current(generation)) continue;
        _connecting = connecting;
        _conversations = List.unmodifiable(conversations.values.take(150));
        _messages = List.unmodifiable(messages.values.take(150));
        for (final row in _messages.where((row) => row.cancelRequested)) {
          _retirePendingSend(_key(row.key));
        }
        _conversationNext = conversationCursor;
        _messageNext = messageCursor;
        _conversationFirstNext = conversationFirstNext;
        _messageFirstNext = messageFirstNext;
        if (scrollAnchor != null &&
            !messages.containsKey(_key(scrollAnchor!))) {
          scrollAnchor = null;
        }
        revision = passRevision;
        _loaded = selected != null;
        errorCode = null;
        notifyListeners();
      }
    } catch (failure) {
      if (_current(generation)) _failure(failure);
    } finally {
      _refresh = null;
      if (!_disposed) notifyListeners();
    }
  }

  /// The page of conversations does not tell the two kinds of waiting apart.
  Future<Map<String, bool>> _readConnecting(
    Iterable<ConversationView> rows,
  ) async {
    final connecting = <String, bool>{};
    final groups = this.groups;
    if (groups == null) return connecting;
    for (final row in rows) {
      if (row.group?.phase != GroupPhase.joining) continue;
      try {
        final view = await groups.groupView(group: row.id);
        connecting[_bytes(row.id)] = view.connecting;
      } catch (_) {
        // One group is no reason to show no list.
      }
    }
    return connecting;
  }

  /// True authorizes the caller to clear its composer only after durable commit, also when this model
  /// has another room by then or none.
  /// A failed/lost reply retains its token until matching cancellation is confirmed.
  /// `explain` is asked when the room does not take the text any more: whether the screen says why
  /// by now, so that there is no error to show.
  /// `resend` is for a text that is not the typed one.
  Future<bool> send(
    String body, {
    Future<bool> Function()? explain,
    bool resend = false,
  }) {
    final room = this.room;
    if (!ready || room == null) {
      return Future.value(false);
    }
    final unsent = this.unsent.of(room);
    final pending = resend ? _resend : unsent.pending;
    if (_send != null) {
      return pending?.body == body ? _send! : Future.value(false);
    }
    final random = Random.secure();
    final action = pending != null && pending.body == body
        ? pending
        : (
            body: body,
            id: Uint8List.fromList(
              List.generate(16, (_) => random.nextInt(256)),
            ),
          );
    resend ? _resend = action : unsent.pending = action;
    saving = true;
    errorCode = null;
    final generation = _generation;
    // Install the guard before calling the client or notifying any listeners.
    final result = Completer<bool>();
    _send = result.future;
    unawaited(
      _save(room, action.id, body, generation, explain).then(result.complete),
    );
    notifyListeners();
    return result.future;
  }

  Future<bool> _save(
    Room room,
    List<int> id,
    String body,
    int generation,
    Future<bool> Function()? explain,
  ) async {
    try {
      final row = await switch (room) {
        PersonRoom(:final peer) => client.sendText(
          peer: peer,
          id: id,
          body: body,
        ),
        GroupRoom(:final group) => groups!.sendGroupText(
          group: group,
          id: id,
          body: body,
        ),
      };
      final unsent = this.unsent.of(room);
      if (unsent.pending?.id == id) unsent.pending = null;
      if (_resend?.id == id) _resend = null;
      if (_current(generation)) _showSaved(row);
      return true;
    } catch (failure) {
      final explained =
          explain != null &&
          failure is rust.CoreError &&
          failure.code == rust.ErrorCode.notAvailable &&
          await explain();
      if (!explained && _current(generation)) _failure(failure);
      return false;
    } finally {
      if (_current(generation)) {
        saving = false;
        _send = null;
        notifyListeners();
      }
    }
  }

  /// Shows the row the core saved in the latest window without a re-read; the
  /// change event the save publishes refreshes it. A row already shown came
  /// from a page read after the save, so it stays.
  void _showSaved(MessageView row) {
    final id = _key(row.key);
    if (_messageStart != null || _messages.any((m) => _key(m.key) == id)) {
      return;
    }
    var at = _messages.indexWhere((m) => m.lamport < row.lamport);
    if (at < 0) {
      if (_messageNext != null) return; // Older than the window.
      at = _messages.length;
    }
    _messages = List.unmodifiable(([..._messages]..insert(at, row)).take(150));
  }

  Future<bool> _command(
    Future<Object?> Function() operation, {
    void Function()? onSuccess,
  }) async {
    if (!ready || _commandBusy) return false;
    final generation = _generation;
    _commandBusy = true;
    errorCode = null;
    notifyListeners();
    try {
      await operation();
      if (!_current(generation)) return false;
      onSuccess?.call();
      unawaited(reload());
      return true;
    } catch (failure) {
      if (_current(generation)) _failure(failure);
      return false;
    } finally {
      if (_current(generation)) {
        _commandBusy = false;
        notifyListeners();
      }
    }
  }

  Future<bool> cancel(MessageKey key) {
    final owned = MessageKey(
      conversation: Uint8List.fromList(key.conversation),
      sender: Uint8List.fromList(key.sender),
      installation: Uint8List.fromList(key.installation),
      id: Uint8List.fromList(key.id),
    );
    final identity = _key(owned);
    return _command(
      () => client.cancelSend(key: owned),
      onSuccess: () => _retirePendingSend(identity),
    );
  }

  // Only current-generation cancellation facts end this exact send action.
  // The next same-body send is then a new action with a new idempotency token.
  void _retirePendingSend(String identity) {
    final room = this.room;
    final unsent = room == null ? null : this.unsent.of(room);
    bool retired(Sending? action) =>
        action != null &&
        identity ==
            '${_bytes(currentConversation?.id ?? [])}/${_bytes(account.snapshot?.publicPeerId ?? [])}/${_bytes(account.snapshot?.installation ?? [])}/${_bytes(action.id)}';
    if (retired(unsent?.pending)) unsent!.pending = null;
    if (retired(_resend)) _resend = null;
  }

  Future<bool> retry(MessageKey key) =>
      _command(() => client.retrySend(key: key));

  /// Per-call completion for UI retry bookkeeping, never remote read truth.
  /// An empty filtered set is a successful no-op only while still current.
  Future<bool> markVisibleRead(List<MessageKey> keys) {
    final incoming = {
      for (final row in _messages.where((row) => !row.outgoing))
        _key(row.key): row.key,
    };
    final visible = <String, MessageKey>{};
    for (final key in keys) {
      final row = incoming[_key(key)];
      if (row != null) visible[_key(row)] = row;
    }
    final selected = visible.values.toList();
    return _mark([
      for (var i = 0; i < selected.length; i += 50)
        (conversation) => client.markRead(
          conversation: conversation,
          keys: selected.skip(i).take(50).toList(),
        ),
    ]);
  }

  /// A chat with one person is on the screen and nothing in it was unread. That
  /// too ends a notification, as one for an accepted invite has no row.
  Future<bool> markOpened() => _mark([
    (conversation) =>
        client.markRead(conversation: conversation, keys: const []),
  ]);

  /// A group was seen up to this place.
  Future<bool> markGroupRead(BigInt lamport) =>
      _mark([(group) => groups!.markGroupRead(group: group, lamport: lamport)]);

  Future<bool> _mark(List<Future<void> Function(Uint8List)> calls) async {
    if (!ready || currentConversation == null) return false;
    final generation = _generation;
    final conversation = Uint8List.fromList(currentConversation!.id);
    try {
      for (final call in calls) {
        if (!_current(generation)) return false;
        await call(conversation);
        if (!_current(generation)) return false;
      }
      return _current(generation);
    } catch (failure) {
      if (_current(generation)) _failure(failure);
      return false;
    }
  }

  void _failure(Object? failure) {
    if (_disposed) return;
    errorCode = failure is rust.CoreError
        ? failure.code
        : rust.ErrorCode.notAvailable;
    notifyListeners();
  }

  @override
  void dispose() {
    if (_disposed) return;
    _disposed = true;
    ++_generation;
    account.removeListener(_accountChanged);
    unawaited(_subscription.cancel());
    _messages = const [];
    _conversations = const [];
    currentConversation = null;
    scrollAnchor = null;
    super.dispose();
  }
}

/// Whether the account can show and change conversations now.
bool hasConversations(a.AccountView? view) => switch (view?.phase) {
  a.AccountPhase.localReady ||
  a.AccountPhase.publishPending ||
  a.AccountPhase.active ||
  a.AccountPhase.conflict => true,
  _ => false,
};

// Fixed field separators preserve every identifier's bytes, unlike generated ==.
String _bytes(List<int> bytes) => bytes.join(',');
String _key(MessageKey key) =>
    '${_bytes(key.conversation)}/${_bytes(key.sender)}/${_bytes(key.installation)}/${_bytes(key.id)}';

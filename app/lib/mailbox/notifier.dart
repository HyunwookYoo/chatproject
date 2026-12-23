import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/widgets.dart';

import '../account/screens/contact_preview_screen.dart' show isolatedName;
import '../message/message_bridge.dart' show ConversationCursor;
import '../message/message_client.dart';
import '../src/rust/api/chat.dart' as rust;
import 'mailbox_platform.dart';

/// A conversation's notification id: its first 4 bytes as a signed
/// big-endian int32 (both platforms take a 32-bit int).
int notificationId(List<int> conversation) => ByteData.sublistView(
  Uint8List.fromList(conversation.take(4).toList()),
).getInt32(0);

Future<List<int>?> conversationPeer(
  MessageClient messages, {
  List<int>? conversationId,
  int? platformId,
  Notifier? notifier,
}) async {
  assert((conversationId == null) != (platformId == null));
  try {
    List<int>? match;
    ConversationCursor? before;
    do {
      final page = await messages.listConversations(before: before, limit: 50);
      for (final conversation in page.items) {
        if (conversationId != null) {
          if (listEquals(conversation.id, conversationId)) {
            return conversation.peer;
          }
        } else if (notificationId(conversation.id) == platformId) {
          if (match != null) return null;
          match = conversation.peer;
        }
      }
      before = page.next;
    } while (before != null);
    if (platformId != null &&
        notifier != null &&
        notifier._shown.containsKey(platformId)) {
      final shown = notifier._shown[platformId];
      if (match != null && !listEquals(match, shown)) return null;
      return shown;
    }
    return match;
  } catch (error) {
    debugPrint(
      'ChatProject conversation lookup failed: '
      '${error is rust.CoreError ? error.code.name : error.runtimeType}',
    );
  }
  return null;
}

/// One notification per conversation from `ChatEvent.notify` (M6 spec 4):
/// the contact's alias, and the core's preview or else the unread count
/// (M7); and one for an account added through my invite (invite consent
/// spec 4). Not on Android, where Kotlin posts them (M7 spec 5.5).
class Notifier {
  Notifier({
    required Stream<rust.ChatEvent> events,
    required this.platform,
    required this.aliasOf,
    AppLifecycleState? Function()? lifecycle,
  }) : _lifecycle =
           lifecycle ?? (() => WidgetsBinding.instance.lifecycleState) {
    _subscription = events.listen((event) {
      switch (event) {
        case rust.ChatEvent_Notify(:final items):
          items.forEach(_item);
        case rust.ChatEvent_ContactIntroduced(
          :final peer,
          :final conversation,
          :final alias,
        ):
          _introduced(peer, conversation, alias);
        default:
      }
    });
  }

  final MailboxPlatform platform;
  final String? Function(List<int> peer) aliasOf;
  final AppLifecycleState? Function() _lifecycle;
  late final StreamSubscription<rust.ChatEvent> _subscription;

  /// The peer of the conversation on screen, if any.
  List<int>? openPeer;

  final _shown = <int, List<int>?>{};

  void _remember(int id, List<int> peer) {
    final previous = _shown.putIfAbsent(id, () => List.of(peer));
    if (!listEquals(previous, peer)) _shown[id] = null;
  }

  void _item(rust.NotifyItem item) {
    final id = notificationId(item.conversation);
    if (item.unread == BigInt.zero) {
      _shown.remove(id);
      unawaited(platform.cancelNotification(id));
      return;
    }
    final peer = item.peer;
    // Group conversations have no screen yet.
    if (peer == null) return;
    // No new messages: only the count of a shown notification changes. New
    // texts a generic push notification alerted for (silenced, Ruling R13) go
    // to the platform as an update even when this run showed none (Windows
    // shows an update only in the balloon on screen; it receives no pushes, so
    // it never gets one).
    if (item.newMessages == 0 && !item.silenced && !_shown.containsKey(id)) {
      return;
    }
    if (_lifecycle() == AppLifecycleState.resumed &&
        listEquals(openPeer, peer)) {
      return;
    }
    _remember(id, peer);
    final alias = aliasOf(peer);
    unawaited(
      platform.notify(
        id: id,
        title: alias == null ? '새 메시지' : isolatedName(alias),
        body: item.preview ?? '새 메시지 ${item.unread}개',
        update: item.newMessages == 0,
      ),
    );
  }

  /// Shown also for the conversation on screen: it says who was added. The
  /// first message from them replaces it (same id).
  void _introduced(List<int> peer, List<int> conversation, String alias) {
    final id = notificationId(conversation);
    _remember(id, peer);
    unawaited(
      platform.notify(
        id: id,
        title: '새 연락처',
        body: alias.isEmpty
            ? '내 초대로 새 연락처가 추가됐어요'
            : '${isolatedName(alias)}님이 내 초대로 연락처에 추가됐어요',
        update: false,
      ),
    );
  }

  Future<void> dispose() => _subscription.cancel();
}

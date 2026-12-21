import 'dart:convert';

import '../mailbox/notifier.dart' show notificationId;
import 'push_client.dart';
import 'push_platform.dart';

class PushNotifications {
  PushNotifications(this._host, this._client);

  final PushHost _host;
  final PushClient _client;

  Future<void> shown(List<int>? conversation) => _host.setOpenConversation(
    conversation == null ? null : notificationId(conversation),
  );

  Future<void> ingest(String groupDir) async {
    await _client.ingestInbox('$groupDir/push');
  }

  /// A platform notification is untrusted. Only resolve a 16-byte tag.
  Future<List<int>?> resolve(String tag) async {
    final List<int> bytes;
    try {
      bytes = base64Url.decode(base64Url.normalize(tag));
    } on FormatException {
      return null;
    }
    if (bytes.length != 16) return null;
    return _client.conversationOf(bytes);
  }
}

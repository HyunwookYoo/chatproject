import 'dart:typed_data';

import 'package:flutter/foundation.dart' show listEquals;

import 'message_bridge.dart' show ConversationView;

/// What a conversation is with. A chat with one person opens by the account, a group by the
/// conversation, so neither can be taken for the other.
sealed class Room {
  Room(List<int> id) : _id = Uint8List.fromList(id);

  factory Room.of(ConversationView row) => switch (row.peer) {
    final Uint8List peer => PersonRoom(peer),
    null => GroupRoom(row.id),
  };

  final Uint8List _id;

  @override
  bool operator ==(Object other) =>
      other is Room &&
      other.runtimeType == runtimeType &&
      listEquals(other._id, _id);
  @override
  int get hashCode => Object.hash(runtimeType, Object.hashAll(_id));
}

final class PersonRoom extends Room {
  PersonRoom(super.peer);
  Uint8List get peer => _id;
}

final class GroupRoom extends Room {
  GroupRoom(super.group);
  Uint8List get group => _id;
}

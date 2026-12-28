import 'dart:typed_data';

import 'package:flutter/foundation.dart' show listEquals;
import 'package:flutter/widgets.dart' show TextEditingController;

import '../src/rust/api/account.dart' as a;
import 'message_model.dart' show hasConversations;
import 'room.dart';

/// One text on its way, and the id that makes it the same one if it goes again.
typedef Sending = ({String body, Uint8List id});

/// What the person typed in a conversation and did not send. The input shows this very text, so it is
/// there again whichever way the screen closed.
class Unsent {
  Unsent() {
    input.addListener(_changed);
  }
  final input = TextEditingController();
  String _text = '';

  /// How often the text changed. The end of a syllable and a moved cursor are no changes.
  int edits = 0;

  /// The last try to send this text. It goes again under the same id, as the first may have arrived.
  Sending? pending;

  /// The same for each cancelled message that the person sent again, by the message.
  final resends = <String, Sending>{};

  void _changed() {
    // Whoever deletes a text and types it again means another one. While a syllable is put together
    // an empty input may be only a step.
    if (input.text.isEmpty && !input.value.composing.isValid) pending = null;
    if (input.text == _text) return;
    _text = input.text;
    edits++;
  }

  /// These tries are over: a text with the same words is another one.
  void done(bool Function(Sending) over) {
    if (pending case final last? when over(last)) pending = null;
    resends.removeWhere((_, last) => over(last));
  }

  void clear() {
    pending = null;
    resends.clear();
    input.clear();
  }
}

/// The unsent text of every conversation, for as long as the app runs.
class UnsentTexts {
  final _rooms = <Room, Unsent>{};
  List<int>? _account;

  Unsent of(Room room) => _rooms.putIfAbsent(room, Unsent.new);

  /// A text goes with its account and with its contact.
  void accountChanged(a.AccountView? account) {
    final contacts = hasConversations(account) ? account!.contacts : null;
    final same = listEquals(account?.publicPeerId, _account);
    _account = account?.publicPeerId;
    for (final MapEntry(key: room, value: unsent) in _rooms.entries) {
      final stays =
          same &&
          contacts != null &&
          switch (room) {
            PersonRoom(:final peer) => contacts.any(
              (contact) => listEquals(contact.peerId, peer),
            ),
            GroupRoom() => true,
          };
      if (!stays) unsent.clear();
    }
  }
}

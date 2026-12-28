import 'dart:async';
import 'dart:typed_data';

import 'package:chat_app/history/history_client.dart';
import 'package:chat_app/src/rust/api/chat.dart' as rust;

import 'fake_message_client.dart' show bytes;

HistoryView handOver(
  HistoryRole role,
  HistoryState state, {
  int device = 7,
  int count = 5120,
  int total = 8214,
  int lost = 0,
  DateTime? ended,
  int unsent = 0,
}) => HistoryView(
  // New bytes every time, as from the core.
  installation: bytes(device),
  role: role,
  state: state,
  count: BigInt.from(count),
  total: BigInt.from(total),
  lost: lost,
  endedAtMs: ended == null ? null : BigInt.from(ended.millisecondsSinceEpoch),
  unsent: unsent,
);

HistorySummary history(int texts) =>
    HistorySummary(direct: 12, groups: 3, texts: BigInt.from(texts));

/// The core's hand-over calls, recorded.
class FakeHistoryClient implements HistoryClient {
  final controller = StreamController<rust.ChatEvent>.broadcast(sync: true);
  HistorySummary have = history(8214);
  List<HistoryView> all = [];

  /// `give:7` for the device of `bytes(7)`.
  final calls = <String>[];
  bool fails = false;
  Completer<void>? summaryWait;
  Completer<void>? viewsWait;
  Completer<void>? callWait;

  /// What the core says next.
  void changed(List<HistoryView> views) =>
      controller.add(rust.ChatEvent.historyChanged(views: all = views));

  void _check() {
    if (fails) {
      throw const rust.CoreError(
        code: rust.ErrorCode.notAvailable,
        detail: 'fixture failure',
      );
    }
  }

  Future<void> _call(String name, List<int> installation) async {
    // The generated call cuts what is no byte.
    calls.add('$name:${(installation as Uint8List).toSet().single}');
    await callWait?.future;
    _check();
  }

  @override
  Stream<rust.ChatEvent> events() => controller.stream;
  @override
  Future<HistorySummary> summary() async {
    await summaryWait?.future;
    _check();
    return have;
  }

  @override
  Future<List<HistoryView>> views() async {
    final views = all;
    await viewsWait?.future;
    _check();
    return views;
  }

  @override
  Future<void> give(List<int> installation) => _call('give', installation);
  @override
  Future<void> stop(List<int> installation) => _call('stop', installation);
  @override
  Future<void> retry(List<int> installation) => _call('retry', installation);
}

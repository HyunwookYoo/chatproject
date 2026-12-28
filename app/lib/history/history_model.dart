import 'dart:async';

import 'package:flutter/foundation.dart';

import '../src/rust/api/chat.dart' as rust;
import 'history_client.dart';

/// The hand-overs of past conversations with the other devices of the account (M9b spec 5).
class HistoryModel extends ChangeNotifier {
  HistoryModel(this.client, {this.now = DateTime.now})
    : _seenUntil = now().millisecondsSinceEpoch {
    _subscription = client.events().listen((event) {
      if (event case rust.ChatEvent_HistoryChanged(:final views)) {
        ++_events;
        _show(views);
      }
    }, onError: _log);
  }

  final HistoryClient client;
  final DateTime Function() now;
  late final StreamSubscription<rust.ChatEvent> _subscription;
  bool _closed = false;
  int _events = 0;
  Future<void>? _starting;

  /// The last hand-over with each device in each role, ended ones too.
  List<HistoryView> views = const [];

  /// A call is on its way.
  bool busy = false;
  bool _new = false;

  /// What ended before this is old news in [taking].
  int _seenUntil;

  /// This device was just linked, and no other one has begun to give yet.
  bool get hint => _new && !views.any((view) => view.role == HistoryRole.take);

  /// What to say of taking above the conversations: what goes on, or else what ended since the app
  /// started and was not dismissed.
  HistoryView? get taking {
    final takes = views.where((view) => view.role == HistoryRole.take);
    return takes
            .where((view) => view.state == HistoryState.running)
            .firstOrNull ??
        takes.where((view) => !view.ended).firstOrNull ??
        takes.where((view) => view._endedAt > _seenUntil).firstOrNull;
  }

  /// The hand-over with a device that goes on, or else the last one.
  HistoryView? of(List<int> installation) {
    HistoryView? last;
    for (final view in views) {
      if (!listEquals(view.installation, installation)) continue;
      if (!view.ended) return view;
      if (last == null || view._endedAt > last._endedAt) last = view;
    }
    return last;
  }

  /// The account is open: reads what there is, once.
  Future<void> start() => _starting ??= _read();

  Future<void> _read() async {
    final events = _events;
    try {
      final views = await client.views();
      // An event since then is followed by one more for whatever it did not have.
      if (events == _events) _show(views);
    } catch (failure) {
      _starting = null;
      _log(failure);
    }
  }

  void _show(List<HistoryView> next) {
    views = next;
    _changed();
  }

  /// Null if it could not be read.
  Future<HistorySummary?> summary() async {
    try {
      return await client.summary();
    } catch (failure) {
      _log(failure);
      return null;
    }
  }

  // Each of these is true once the core took it. `views` follow with an event.
  Future<bool> give(List<int> installation) =>
      _call(() => client.give(installation));
  Future<bool> stop(List<int> installation) =>
      _call(() => client.stop(installation));
  Future<bool> retry(List<int> installation) =>
      _call(() => client.retry(installation));

  Future<bool> _call(Future<void> Function() call) async {
    if (busy) return false;
    busy = true;
    _changed();
    try {
      await call();
      return true;
    } catch (failure) {
      _log(failure);
      return false;
    } finally {
      busy = false;
      _changed();
    }
  }

  void linkedAsNew() {
    _new = true;
    _changed();
  }

  /// Closes what stands above the conversations.
  void dismiss() {
    _new = false;
    _seenUntil = now().millisecondsSinceEpoch;
    _changed();
  }

  void _log(Object failure) => debugPrint(
    'ChatProject history operation failed: '
    '${failure is rust.CoreError ? failure.code.name : failure.runtimeType}',
  );

  void _changed() {
    if (!_closed) notifyListeners();
  }

  @override
  void dispose() {
    _closed = true;
    unawaited(_subscription.cancel());
    super.dispose();
  }
}

extension HistoryEnded on HistoryView {
  /// `HistoryState.full` goes on after a retry.
  bool get ended => state == HistoryState.partial || state == HistoryState.done;
  int get _endedAt => endedAtMs?.toInt() ?? 0;
}

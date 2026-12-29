import 'dart:async';

import 'package:flutter/foundation.dart';

import '../src/rust/api/chat.dart' as rust;
import 'history_client.dart';

/// The hand-overs of past conversations with the other devices of the account (M9b spec 5).
class HistoryModel extends ChangeNotifier {
  HistoryModel(this.client, {this.now = DateTime.now})
    : _seenUntil = now().millisecondsSinceEpoch,
      _lackSeenUntil = now().subtract(_lackShows).millisecondsSinceEpoch {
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

  /// The reads that began, and the last one of them that was shown.
  int _reads = 0;
  int _shownRead = 0;
  Future<void>? _starting;

  /// The last hand-over with each device in each role, ended ones too.
  List<HistoryView> views = const [];

  /// A call is on its way.
  bool busy = false;
  bool _new = false;

  /// Whom to ask about the history after linking.
  late final questions = HistoryQuestions(this);

  /// What ended before this is old news in [taking]. An end that lacks something is told again after the
  /// app was started anew, but not for good: the person may never get the rest.
  int _seenUntil;
  int _lackSeenUntil;
  static const _lackShows = Duration(days: 7);

  /// This device was just linked, and no other one has begun to give yet.
  bool get hint => _new && !views.any((view) => view.role == HistoryRole.take);

  /// What to say of taking above the conversations: the one that goes on, or else all that ended
  /// since the app started, or not long ago if they lack something, and were not dismissed. Those that lack
  /// something come first.
  List<HistoryView> get taking {
    final takes = views.where((view) => view.role == HistoryRole.take);
    final going =
        takes.where((view) => view.moves).firstOrNull ??
        takes.where((view) => !view.ended).firstOrNull;
    if (going != null) return [going];
    bool all(HistoryView view) =>
        view.state == HistoryState.done && view.lost == 0;
    return [
      ...takes.where((view) => !all(view) && view._endedAt > _lackSeenUntil),
      ...takes.where((view) => all(view) && view._endedAt > _seenUntil),
    ];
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

  /// How many own texts only this device still sends, if it gave its history to that one. This holds
  /// too when a later receive is what [of] shows.
  int unsentAfterGiving(List<int> installation) =>
      views
          .where(
            (view) =>
                view.role == HistoryRole.give &&
                view.state == HistoryState.done &&
                listEquals(view.installation, installation),
          )
          .firstOrNull
          ?.unsent ??
      0;

  /// The account is open: reads what there is, once.
  Future<void> start() => _starting ??= refresh();

  /// Reads the views again. Texts are written and delivered after a hand-over ended too, and
  /// `unsent` counts them.
  Future<void> refresh() async {
    final events = _events;
    final read = ++_reads;
    try {
      final views = await client.views();
      // An event since then is followed by one more for whatever it did not have.
      if (events != _events || read < _shownRead) return;
      _shownRead = read;
      _show(views);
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

  // Each of these is true once the core took it, and null if it was not asked, as another call is
  // still on its way. `views` follow with an event.
  Future<bool?> give(List<int> installation) =>
      _call(() => client.give(installation));
  Future<bool?> stop(List<int> installation) =>
      _call(() => client.stop(installation));
  Future<bool?> retry(List<int> installation) =>
      _call(() => client.retry(installation));

  Future<bool?> _call(Future<void> Function() call) async {
    if (busy) return null;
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
    _lackSeenUntil = _seenUntil = now().millisecondsSinceEpoch;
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

/// The devices that this one just linked and that the person was not asked about yet, each once, in
/// the order of linking (M9b spec 5.1). Whatever may have been in the way calls [ask] again.
class HistoryQuestions {
  HistoryQuestions(this._model);
  final HistoryModel _model;
  final _waiting = <List<int>>[];

  /// What there is to give, for the next question. Null until it is read, and after a failure.
  Future<HistorySummary?>? _summary;

  bool get isEmpty => _waiting.isEmpty;

  /// Reads ahead, so that the question comes as the linking screen closes.
  void linked(List<int> device) {
    answered(device);
    _waiting.add(device);
    _summary = _model.summary();
  }

  /// The person saw the question for this device, wherever it was opened.
  void answered(List<int> device) =>
      _waiting.removeWhere((waiting) => listEquals(waiting, device));

  /// The one place that decides: opens the next question if [mayAsk] says that its place is on top.
  /// A device with a hand-over needs none.
  Future<void> ask({
    required bool Function() mayAsk,
    required void Function(List<int> device, HistorySummary summary) open,
  }) async {
    List<int>? next() {
      _waiting.removeWhere((device) => _model.of(device) != null);
      return mayAsk() ? _waiting.firstOrNull : null;
    }

    if (next() == null) return;
    final summary = await (_summary ??= _model.summary());
    if (summary == null) {
      _summary = null;
      return;
    }
    // Of two calls that waited the second finds the place taken by the question of the first.
    final device = next();
    if (device == null) return;
    _summary = null;
    if (summary.texts == BigInt.zero) return _waiting.clear();
    answered(device);
    open(device, summary);
  }
}

extension HistoryStands on HistoryView {
  /// Texts are on their way.
  bool get moves =>
      state == HistoryState.running || state == HistoryState.finishing;

  /// `HistoryState.full` goes on after a retry.
  bool get ended => state == HistoryState.partial || state == HistoryState.done;
  int get _endedAt => endedAtMs?.toInt() ?? 0;
}

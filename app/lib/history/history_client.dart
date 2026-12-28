import '../core_client.dart';
import '../src/rust/api/chat.dart' as rust;
import '../src/rust/api/history.dart' as generated;
import '../src/rust/api/history.dart' show HistorySummary, HistoryView;

export '../src/rust/api/history.dart'
    show HistoryRole, HistoryState, HistorySummary, HistoryView;

/// The core's calls for handing past conversations to another own device, behind an interface for
/// widget tests.
abstract interface class HistoryClient {
  Stream<rust.ChatEvent> events();
  Future<HistorySummary> summary();
  Future<void> give(List<int> installation);
  Future<void> stop(List<int> installation);
  Future<void> retry(List<int> installation);
  Future<List<HistoryView>> views();
}

class FrbHistoryClient implements HistoryClient {
  FrbHistoryClient(this.core);
  final CoreClient core;
  @override
  Stream<rust.ChatEvent> events() => core.events();
  @override
  Future<HistorySummary> summary() => generated.historySummary();
  @override
  Future<void> give(List<int> installation) =>
      generated.historyGive(installation: installation);
  @override
  Future<void> stop(List<int> installation) =>
      generated.historyStop(installation: installation);
  @override
  Future<void> retry(List<int> installation) =>
      generated.historyRetry(installation: installation);
  @override
  Future<List<HistoryView>> views() => generated.historyViews();
}

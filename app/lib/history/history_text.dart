import 'package:flutter/material.dart';

import 'history_client.dart';

/// 8214 as 8,214.
String grouped(Object number) => '$number'.replaceAllMapped(
  RegExp(r'\d(?=(\d{3})+$)'),
  (digit) => '${digit[0]},',
);

String _progress(HistoryView view) =>
    '${grouped(view.count)} / ${grouped(view.total)}';

String _day(HistoryView view) {
  final day = DateTime.fromMillisecondsSinceEpoch(view.endedAtMs!.toInt());
  return '${day.month}월 ${day.day}일';
}

/// How a hand-over stands (M9b spec 5.3).
String historyLine(HistoryView view) => switch ((view.role, view.state)) {
  (HistoryRole.give, HistoryState.waiting) => historyWaiting,
  (HistoryRole.give, HistoryState.running) => '넘기는 중 · ${_progress(view)}',
  (HistoryRole.give, HistoryState.partial) => '일부만 넘겼어요 · ${_progress(view)}',
  (HistoryRole.give, HistoryState.done) when view.lost > 0 => _lost(view),
  (HistoryRole.give, HistoryState.done) => '모두 넘겼어요 · ${_day(view)}',
  (HistoryRole.give, HistoryState.full) => '상대 기기의 저장 공간이 부족해요',
  (HistoryRole.take, HistoryState.running) => '받는 중 · ${_progress(view)}',
  (HistoryRole.take, HistoryState.partial) => '일부만 받았어요 · ${_progress(view)}',
  (HistoryRole.take, HistoryState.done) when view.lost > 0 => _lost(view),
  (HistoryRole.take, HistoryState.done) => '대화 기록을 모두 받았어요 · ${_day(view)}',
  (HistoryRole.take, HistoryState.full) => '저장 공간이 부족해서 멈췄어요',
  (HistoryRole.take, HistoryState.waiting) => '이어받기를 기다리는 중이에요',
  // Only a device that gives finds the other one outdated.
  (_, HistoryState.outdated) => '상대 기기가 아직 받을 수 없어요. 두 기기의 앱이 최신인지 확인해 주세요',
};

const historyWaiting = '상대 기기를 기다리는 중이에요. 두 기기의 앱을 열어 두세요';

String _lost(HistoryView view) => view.role == HistoryRole.give
    ? '넘겼어요. 글 ${grouped(view.lost)}개는 넘기지 못했어요'
    : '받았어요. 글 ${grouped(view.lost)}개는 받지 못했어요';

/// The same above the conversations of the device that takes (M9b spec 5.4).
String takingLine(HistoryView view) => switch (view.state) {
  HistoryState.running => '대화 기록을 ${historyLine(view)}',
  HistoryState.done when view.lost == 0 => '모두 받았어요',
  _ => historyLine(view),
};

/// What the device that gave says at the end (M9b spec 5.4).
String givenText(HistoryView view) =>
    '${view.lost > 0 ? _lost(view) : '모두 넘겼어요'}. '
    '새 기기에서 대화를 확인한 뒤 이 기기를 정리하세요.';

/// [line] of a hand-over, for a screen reader as a sentence. It is told of every change but the
/// numbers.
class HistoryLine extends StatelessWidget {
  const HistoryLine(this.view, this.line, {super.key});
  final HistoryView view;
  final String line;

  @override
  Widget build(BuildContext context) => Semantics(
    liveRegion: view.state != HistoryState.running,
    child: Text(
      line,
      semanticsLabel: line.replaceFirst(
        ' · ${_progress(view)}',
        ', ${grouped(view.total)}개 가운데 ${grouped(view.count)}개',
      ),
    ),
  );
}

/// Waits for a call and says so if it did not get through.
Future<bool> orSayFailed(BuildContext context, Future<bool> call) async {
  final done = await call;
  if (!done && context.mounted) sayHistory(context, historyFailed);
  return done;
}

const historyFailed = '지금은 할 수 없어요. 잠시 뒤 다시 시도해 주세요.';

void sayHistory(BuildContext context, String text) =>
    ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(text)));

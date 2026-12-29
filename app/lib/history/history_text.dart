import 'package:flutter/material.dart';

import '../theme/tokens.dart';
import 'history_client.dart';
import 'history_model.dart' show HistoryStands;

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
  (HistoryRole.give, HistoryState.finishing) =>
    '넘기기를 마무리하는 중 · ${_progress(view)}',
  (HistoryRole.give, HistoryState.partial) => '일부만 넘겼어요 · ${_progress(view)}',
  (HistoryRole.give, HistoryState.done) when view.lost > 0 => _lost(view),
  (HistoryRole.give, HistoryState.done) => '모두 넘겼어요 · ${_day(view)}',
  // It may be either device that is full.
  (HistoryRole.give, HistoryState.full) =>
    '저장 공간이 부족해서 멈췄어요. 두 기기의 저장 공간을 확인해 주세요',
  (HistoryRole.take, HistoryState.running) => '받는 중 · ${_progress(view)}',
  (HistoryRole.take, HistoryState.finishing) =>
    '받기를 마무리하는 중 · ${_progress(view)}',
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

/// The same above the conversations of the device that takes, where nothing else says what it is about
/// (M9b spec 5.4).
String takingLine(HistoryView view) => switch (view.state) {
  HistoryState.done when view.lost == 0 => '모두 받았어요',
  HistoryState.done || HistoryState.partial =>
    '대화 기록을 ${historyLine(view)}. 쓰던 기기의 내 기기 화면에서 다시 넘길 수 있어요.',
  HistoryState.full =>
    '대화 기록을 받다가 저장 공간이 부족해서 멈췄어요. 공간을 비운 뒤 내 기기 화면에서 다시 시도해 주세요.',
  HistoryState.running => '대화 기록을 ${historyLine(view)}',
  _ => '대화 기록 ${historyLine(view)}',
};

/// What the device that gave says at the end (M9b spec 5.4).
String givenText(HistoryView view) => view.lost > 0
    ? '${_lost(view)}. 이 기기를 정리하면 그 글은 사라질 수 있어요.'
    : '모두 넘겼어요. 새 기기에서 대화를 확인한 뒤 이 기기를 정리하세요.';

/// [line] of a hand-over, for a screen reader as a sentence, and the warning that belongs to it. A
/// screen reader is told of every change but the numbers.
class HistoryLine extends StatelessWidget {
  const HistoryLine(this.view, this.line, {super.key, this.unsent = 0});
  final HistoryView view;
  final String line;

  /// [HistoryModel.unsentAfterGiving]
  final int unsent;

  @override
  Widget build(BuildContext context) => MergeSemantics(
    child: Semantics(
      liveRegion: !view.moves,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Text(
            line,
            semanticsLabel: line.replaceFirst(
              ' · ${_progress(view)}',
              ', ${grouped(view.total)}개 가운데 ${grouped(view.count)}개',
            ),
          ),
          // Whoever clears the device away after giving loses the texts it still sends.
          if (unsent > 0)
            Padding(
              padding: const EdgeInsets.only(top: 8),
              child: Text(
                '아직 전달되지 않은 글이 ${grouped(unsent)}개 있어요. '
                '이 기기를 정리하면 그 글은 전달되지 않을 수 있어요.',
                style: const TextStyle(color: AppColors.warning),
              ),
            ),
        ],
      ),
    ),
  );
}

/// Waits for a call and says so if it did not get through, also if the person left meanwhile.
Future<bool?> orSayFailed(BuildContext context, Future<bool?> call) async {
  final messenger = ScaffoldMessenger.of(context);
  final done = await call;
  if (done == false && messenger.mounted) {
    messenger.showSnackBar(const SnackBar(content: Text(historyFailed)));
  }
  return done;
}

const historyFailed = '지금은 할 수 없어요. 잠시 뒤 다시 시도해 주세요.';

void sayHistory(BuildContext context, String text) =>
    ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text(text)));

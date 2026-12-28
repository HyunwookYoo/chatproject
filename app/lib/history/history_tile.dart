import 'dart:async';

import 'package:flutter/material.dart';

import '../theme/tokens.dart';
import 'history_client.dart';
import 'history_model.dart';
import 'history_text.dart';

/// How the hand-over with one other device stands, and what the person can do about it (M9b spec
/// 5.3). The button for [onStart] is there before one, and once this device is done taking.
class HistoryTile extends StatelessWidget {
  const HistoryTile({
    super.key,
    required this.model,
    required this.installation,
    this.onStart,
  });
  final HistoryModel model;
  final List<int> installation;
  final VoidCallback? onStart;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: model,
    builder: (context, _) {
      final view = model.of(installation);
      if (view != null) return _standing(context, view);
      // A device that was just linked is there to take.
      if (onStart == null || model.hint) return const SizedBox.shrink();
      return Align(
        alignment: AlignmentDirectional.centerStart,
        child: _start(),
      );
    },
  );

  Widget _start() => TextButton(
    onPressed: model.busy ? null : onStart,
    child: const Text('대화 기록 넘기기'),
  );

  Widget _standing(BuildContext context, HistoryView view) {
    final gives = view.role == HistoryRole.give;
    final what = gives ? '대화 기록 넘기기' : '대화 기록 받기';
    final (String, String, Future<bool> Function(List<int>))? action =
        switch (view.state) {
          HistoryState.waiting ||
          HistoryState.running ||
          HistoryState.outdated => ('그만두기', '$what 그만두기', model.stop),
          HistoryState.full => ('다시 시도', '$what 다시 시도', model.retry),
          HistoryState.partial || HistoryState.done
              when gives &&
                  (view.lost == 0 || view.state == HistoryState.partial) =>
            ('다시 넘기기', '대화 기록 다시 넘기기', model.give),
          HistoryState.partial || HistoryState.done => null,
        };
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 4),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          HistoryLine(view, historyLine(view)),
          UnsentWarning(view),
          if (action case (final label, final spoken, final call))
            TextButton(
              onPressed: model.busy
                  ? null
                  : () => unawaited(
                      orSayFailed(context, call(view.installation)),
                    ),
              child: Text(label, semanticsLabel: spoken),
            )
          else if (!gives && onStart != null)
            _start(),
        ],
      ),
    );
  }
}

/// Whoever clears the device away after giving loses the texts it still sends (M9b spec 5.4).
class UnsentWarning extends StatelessWidget {
  const UnsentWarning(this.view, {super.key});
  final HistoryView view;

  @override
  Widget build(BuildContext context) =>
      view.role == HistoryRole.give &&
          view.state == HistoryState.done &&
          view.unsent > 0
      ? Padding(
          padding: const EdgeInsets.only(top: 8),
          child: Text(
            '아직 전달되지 않은 글이 ${grouped(view.unsent)}개 있어요. '
            '이 기기를 정리하면 그 글은 전달되지 않을 수 있어요.',
            style: const TextStyle(color: AppColors.warning),
          ),
        )
      : const SizedBox.shrink();
}

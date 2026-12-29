import 'dart:async';

import 'package:flutter/material.dart';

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
    final actions = [
      if (view.state == HistoryState.full)
        ('다시 시도', '$what 다시 시도', model.retry),
      if (!view.ended) ('그만두기', '$what 그만두기', model.stop),
      if (view.ended && gives) ('다시 넘기기', '대화 기록 다시 넘기기', model.give),
    ];
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 4),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          HistoryLine(
            view,
            historyLine(view),
            unsent: model.unsentAfterGiving(installation),
          ),
          Wrap(
            children: [
              for (final (label, spoken, call) in actions)
                TextButton(
                  onPressed: model.busy
                      ? null
                      : () => unawaited(
                          orSayFailed(context, call(view.installation)),
                        ),
                  child: Text(label, semanticsLabel: spoken),
                ),
              if (view.ended && !gives && onStart != null) _start(),
            ],
          ),
        ],
      ),
    );
  }
}

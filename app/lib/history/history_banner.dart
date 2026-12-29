import 'package:flutter/material.dart';

import '../theme/tokens.dart';
import 'history_model.dart';
import 'history_text.dart';

/// Above the conversations of a device that takes past ones, or could (M9b spec 5.2, 5.4).
class HistoryBanner extends StatelessWidget {
  const HistoryBanner({super.key, required this.model});
  final HistoryModel model;

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: model,
    builder: (context, _) {
      final views = model.taking;
      if (views.isEmpty && !model.hint) return const SizedBox.shrink();
      return Container(
        margin: const EdgeInsets.only(top: 8),
        padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 14),
        decoration: const BoxDecoration(
          color: AppColors.surface,
          borderRadius: BorderRadius.all(Radius.circular(16)),
        ),
        child: Row(
          children: [
            Expanded(
              child: views.isEmpty
                  ? const Text(
                      '쓰던 기기에서 대화 기록을 넘길 수 있어요. '
                      '쓰던 기기의 내 기기 화면에서 시작하세요. '
                      '버튼이 보이지 않으면 쓰던 기기의 앱을 업데이트해 주세요.',
                    )
                  : Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        // Two givers can end alike.
                        for (final MapEntry(key: line, value: view) in {
                          for (final view in views) takingLine(view): view,
                        }.entries)
                          HistoryLine(view, line),
                      ],
                    ),
            ),
            if (views.every((view) => view.ended))
              IconButton(
                tooltip: '닫기',
                icon: const Icon(Icons.close, color: AppColors.textSecondary),
                onPressed: model.dismiss,
              ),
          ],
        ),
      );
    },
  );
}

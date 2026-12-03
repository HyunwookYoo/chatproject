import 'dart:async';

import 'package:clock/clock.dart';
import 'package:flutter/material.dart';

import '../src/rust/api/account.dart' as a;

/// The words for my first publish (first-publish spec 4.3). Pure, so the widget only shows them.
({String status, String elapsed, String? hint}) publishStatusText(
  a.PublishProgress p,
  int nowSeconds,
) {
  final seconds = (nowSeconds - p.since.toInt()).clamp(0, 1 << 31);
  return (
    status: switch (p.step) {
      a.PublishStep.trying => '내 계정을 공개 목록에 올리고 있어요.',
      a.PublishStep.checking => '공개 목록에 올렸어요. 다른 사람이 찾을 수 있는지 확인하고 있어요.',
      a.PublishStep.noAnswer => '공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.',
    },
    elapsed: seconds < 60
        ? '$seconds초 지났어요'
        : '${seconds ~/ 60}분 ${seconds % 60}초 지났어요',
    hint: p.step == a.PublishStep.noAnswer && seconds >= 60
        ? 'Wi-Fi를 끄거나 다른 네트워크에 연결하면 빨라질 수 있어요.'
        : null,
  );
}

class PublishStatus extends StatefulWidget {
  const PublishStatus({
    super.key,
    required this.progress,
    required this.onRetry,
  });
  final a.PublishProgress progress;

  /// Null while a command runs.
  final VoidCallback? onRetry;
  @override
  State<PublishStatus> createState() => _PublishStatusState();
}

class _PublishStatusState extends State<PublishStatus> {
  late final Timer _tick;

  @override
  void initState() {
    super.initState();
    _tick = Timer.periodic(const Duration(seconds: 1), (_) => setState(() {}));
  }

  @override
  void dispose() {
    _tick.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final text = publishStatusText(
      widget.progress,
      clock.now().millisecondsSinceEpoch ~/ 1000,
    );
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(text.status),
        Text(text.elapsed),
        const Text('반영되면 연락처 추가와 메시지가 자동으로 이어져요.'),
        if (text.hint case final String hint) Text(hint),
        TextButton(onPressed: widget.onRetry, child: const Text('지금 다시 시도')),
      ],
    );
  }
}

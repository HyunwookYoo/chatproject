import 'package:flutter/material.dart';

import 'push_model.dart';

/// The notification question (M7 spec 4, 8): after the recovery phrase check
/// or a recovery, and once after the update on a device onboarded before.
/// Android and iOS only.
class NotificationPermissionScreen extends StatelessWidget {
  const NotificationPermissionScreen({
    super.key,
    required this.model,
    required this.onDone,
  });
  final PushModel model;
  final VoidCallback onDone;

  Future<void> _answer(Future<bool> Function() answer) async {
    if (await answer()) onDone();
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: model,
    builder: (context, _) => Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(
          '새 메시지를 알림으로 알려 드릴까요?',
          style: Theme.of(context).textTheme.headlineSmall,
        ),
        const SizedBox(height: 12),
        const Text(
          '알림 전달 서버와 Apple 또는 Google이 기기 토큰을 처리해요. '
          '알림에는 암호화된 메시지나 동기화 신호가 포함될 수 있어요.',
        ),
        const SizedBox(height: 24),
        if (model.error case final String error)
          Semantics(liveRegion: true, child: Text(error)),
        FilledButton(
          onPressed: model.busy ? null : () => _answer(model.allow),
          child: const Text('알림 켜기'),
        ),
        TextButton(
          onPressed: model.busy ? null : () => _answer(model.later),
          child: const Text('나중에'),
        ),
      ],
    ),
  );
}

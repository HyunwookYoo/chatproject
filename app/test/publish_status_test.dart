import 'package:chat_app/account/publish_status.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:clock/clock.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

a.PublishProgress progress(a.PublishStep step, int since) => a.PublishProgress(
  step: step,
  since: BigInt.from(since),
  attempts: 1,
  nextAt: BigInt.from(since + 3),
);

void main() {
  test('status per step', () {
    expect(
      publishStatusText(progress(a.PublishStep.trying, 1000), 1000).status,
      '내 계정을 공개 목록에 올리고 있어요.',
    );
    expect(
      publishStatusText(progress(a.PublishStep.checking, 1000), 1000).status,
      '공개 목록에 올렸어요. 다른 사람이 찾을 수 있는지 확인하고 있어요.',
    );
    expect(
      publishStatusText(progress(a.PublishStep.noAnswer, 1000), 1000).status,
      '공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.',
    );
  });

  test('elapsed text', () {
    String elapsed(int now) =>
        publishStatusText(progress(a.PublishStep.trying, 1000), now).elapsed;
    expect(elapsed(1045), '45초 지났어요');
    expect(elapsed(1080), '1분 20초 지났어요');
    expect(elapsed(1000), '0초 지났어요');
    expect(elapsed(999), '0초 지났어요', reason: 'a clock behind since');
  });

  test('hint only after a minute of no answer', () {
    String? hint(a.PublishStep step, int now) =>
        publishStatusText(progress(step, 1000), now).hint;
    expect(hint(a.PublishStep.noAnswer, 1059), isNull);
    expect(
      hint(a.PublishStep.noAnswer, 1060),
      'Wi-Fi를 끄거나 다른 네트워크에 연결하면 빨라질 수 있어요.',
    );
    expect(hint(a.PublishStep.checking, 1120), isNull);
    expect(hint(a.PublishStep.trying, 1120), isNull);
  });

  testWidgets('retry button calls back and the elapsed line ticks', (t) async {
    final now = clock.now().millisecondsSinceEpoch ~/ 1000;
    var retries = 0;
    await t.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: PublishStatus(
            progress: progress(a.PublishStep.noAnswer, now - 45),
            onRetry: () => retries++,
          ),
        ),
      ),
    );
    expect(find.text('공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.'), findsOneWidget);
    expect(find.text('45초 지났어요'), findsOneWidget);
    expect(find.text('반영되면 연락처 추가와 메시지가 자동으로 이어져요.'), findsOneWidget);
    expect(find.text('Wi-Fi를 끄거나 다른 네트워크에 연결하면 빨라질 수 있어요.'), findsNothing);
    await t.tap(find.text('지금 다시 시도'));
    expect(retries, 1);
    await t.pump(const Duration(seconds: 1));
    expect(find.text('46초 지났어요'), findsOneWidget);
    await t.pump(const Duration(seconds: 14));
    expect(find.text('1분 0초 지났어요'), findsOneWidget);
    expect(find.text('Wi-Fi를 끄거나 다른 네트워크에 연결하면 빨라질 수 있어요.'), findsOneWidget);
  });

  testWidgets('retry is off without a callback', (t) async {
    await t.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: PublishStatus(
            progress: progress(a.PublishStep.trying, 0),
            onRetry: null,
          ),
        ),
      ),
    );
    expect(
      t
          .widget<TextButton>(find.widgetWithText(TextButton, '지금 다시 시도'))
          .onPressed,
      isNull,
    );
  });
}

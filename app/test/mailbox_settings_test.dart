import 'dart:async';

import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/account_routes.dart';
import 'package:chat_app/mailbox/mailbox_client.dart';
import 'package:chat_app/mailbox/mailbox_model.dart';
import 'package:chat_app/mailbox/mailbox_settings_screen.dart';
import 'package:chat_app/main.dart';
import 'package:chat_app/src/rust/api/chat.dart' show ErrorCode;
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/fake_mailbox.dart';
import 'support/fake_network_client.dart';

const _pcSwitch = '이 PC를 메일박스로 쓰기';
const _deviceSwitch = '이 기기를 메일박스로 쓰기';
const _autostartSwitch = 'Windows 시작 시 자동 실행';

bool _switchOn(WidgetTester tester, String label) => tester
    .widget<SwitchListTile>(find.widgetWithText(SwitchListTile, label))
    .value;

Future<MailboxModel> _settings(
  WidgetTester tester,
  FakeMailboxClient client,
  FakeMailboxPlatform platform,
) async {
  final model = MailboxModel(client, platform);
  addTearDown(model.dispose);
  await model.accountActive();
  await tester.pumpWidget(
    MaterialApp(home: MailboxSettingsScreen(model: model)),
  );
  await tester.pumpAndSettle();
  return model;
}

void main() {
  testWidgets('Windows shows both switches and turning the mailbox on reaches '
      'the core and the platform', (tester) async {
    final client = FakeMailboxClient()..firstLinkShown = true;
    final platform = FakeMailboxPlatform();
    await _settings(tester, client, platform);
    expect(find.widgetWithText(SwitchListTile, _pcSwitch), findsOneWidget);
    expect(
      find.widgetWithText(SwitchListTile, _autostartSwitch),
      findsOneWidget,
    );
    expect(find.text(_deviceSwitch), findsNothing);
    expect(_switchOn(tester, _pcSwitch), isFalse);

    await tester.tap(find.text(_pcSwitch));
    await tester.pumpAndSettle();
    expect(client.sets, [true]);
    expect(platform.calls, ['setMailbox:false', 'setMailbox:true']);
    expect(_switchOn(tester, _pcSwitch), isTrue);

    await tester.tap(find.text(_autostartSwitch));
    await tester.pumpAndSettle();
    expect(platform.calls.last, 'setAutostart:true');
    expect(_switchOn(tester, _autostartSwitch), isTrue);

    await tester.tap(find.text(_pcSwitch));
    await tester.pumpAndSettle();
    expect(client.sets, [true, false]);
    expect(platform.calls.last, 'setMailbox:false');
    expect(_switchOn(tester, _pcSwitch), isFalse);
  }, variant: TargetPlatformVariant.only(TargetPlatform.windows));

  testWidgets('Android shows a mailbox switch, asks the battery exemption when it '
      'turns on', (tester) async {
    final client = FakeMailboxClient();
    final platform = FakeMailboxPlatform();
    await _settings(tester, client, platform);
    expect(find.widgetWithText(SwitchListTile, _deviceSwitch), findsOneWidget);
    expect(find.text(_autostartSwitch), findsNothing);
    expect(_switchOn(tester, _deviceSwitch), isFalse);

    await tester.tap(find.text(_deviceSwitch));
    await tester.pumpAndSettle();
    expect(client.sets, [true]);
    // After the start's setMailbox:false.
    expect(platform.calls.skip(1), [
      'setMailbox:true',
      'requestBatteryExemption',
    ]);
    expect(_switchOn(tester, _deviceSwitch), isTrue);
  }, variant: TargetPlatformVariant.only(TargetPlatform.android));

  testWidgets('Android keeps the switch off and reverts the core when the '
      'platform cannot start the mailbox', (tester) async {
    final client = FakeMailboxClient();
    final platform = FakeMailboxPlatform()..mailboxResult = false;
    await _settings(tester, client, platform);

    await tester.tap(find.text(_deviceSwitch));
    await tester.pumpAndSettle();
    expect(client.sets, [true, false]);
    expect(client.enabled, isFalse);
    expect(platform.calls, isNot(contains('requestBatteryExemption')));
    expect(_switchOn(tester, _deviceSwitch), isFalse);
    expect(find.textContaining('켜지 못했어요'), findsOneWidget);
  }, variant: TargetPlatformVariant.only(TargetPlatform.android));

  test('the stored setting reaches the platform once the account is Active; '
      'the notification permission is asked elsewhere (M7)', () async {
    debugDefaultTargetPlatformOverride = TargetPlatform.android;
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    final client = FakeMailboxClient()..enabled = true;
    final platform = FakeMailboxPlatform();
    final model = MailboxModel(client, platform);
    addTearDown(model.dispose);
    await model.accountActive();
    await model.accountActive();
    expect(client.states, 1);
    expect(model.enabled, isTrue);
    expect(platform.calls, ['setMailbox:true']);
  });

  test('Windows never asks a notification permission at startup', () async {
    debugDefaultTargetPlatformOverride = TargetPlatform.windows;
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    final platform = FakeMailboxPlatform();
    final model = MailboxModel(FakeMailboxClient(), platform);
    addTearDown(model.dispose);
    await model.accountActive();
    expect(platform.calls, ['setMailbox:false']);
  });

  test('an Android start in the background restores the mailbox on the next '
      'resume, without reverting the setting', () async {
    debugDefaultTargetPlatformOverride = TargetPlatform.android;
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    final client = FakeMailboxClient()..enabled = true;
    final platform = FakeMailboxPlatform()..mailboxResult = false;
    final model = MailboxModel(client, platform);
    addTearDown(model.dispose);
    await model.accountActive();
    expect(client.sets, isEmpty);
    expect(model.enabled, isTrue);

    platform.mailboxResult = true;
    model.lifecycle(AppLifecycleState.resumed);
    await pumpEventQueue();
    expect(platform.calls.where((c) => c == 'setMailbox:true').length, 2);
    model.lifecycle(AppLifecycleState.resumed);
    await pumpEventQueue();
    expect(platform.calls.where((c) => c == 'setMailbox:true').length, 2);
  });

  test('resume syncs, going to the background hands off once', () async {
    debugDefaultTargetPlatformOverride = TargetPlatform.iOS;
    addTearDown(() => debugDefaultTargetPlatformOverride = null);
    final client = FakeMailboxClient();
    final model = MailboxModel(
      client,
      FakeMailboxPlatform(),
      lifecycle: () => AppLifecycleState.hidden,
    );
    addTearDown(model.dispose);
    model.lifecycle(AppLifecycleState.hidden);
    await pumpEventQueue();
    expect(client.backgrounds, 0, reason: 'no account yet');

    await model.accountActive();
    model.lifecycle(AppLifecycleState.resumed);
    await pumpEventQueue();
    expect(client.foregrounds, 1);
    model.lifecycle(AppLifecycleState.inactive);
    model.lifecycle(AppLifecycleState.hidden);
    model.lifecycle(AppLifecycleState.paused);
    await pumpEventQueue();
    expect(client.backgrounds, 1);
    model.lifecycle(AppLifecycleState.resumed);
    model.lifecycle(AppLifecycleState.paused);
    await pumpEventQueue();
    expect(client.foregrounds, 2);
    expect(client.backgrounds, 2);
  });

  // Final review, user decision 2026-11-15: an Active account on screen
  // starts the network; a launch in the background (no Dart in FCM,
  // WorkManager; an iOS background refresh may start the engine) waits until
  // the app comes to the foreground. Becoming Active syncs nothing by itself
  // (e2e m6 run 43719156130: an own-device sync at that moment kept the new
  // mailbox from its phone's log); every resume does, as before.
  test('an Active account on screen starts the network at once, a '
      'background launch only when it is resumed', () async {
    final client = FakeMailboxClient();
    final model = MailboxModel(
      client,
      FakeMailboxPlatform(),
      lifecycle: () => AppLifecycleState.resumed,
    );
    addTearDown(model.dispose);
    await model.accountActive();
    await model.accountActive();
    await pumpEventQueue();
    expect((client.starts, client.foregrounds), (1, 0));

    for (final launched in [null, AppLifecycleState.hidden]) {
      final background = FakeMailboxClient();
      final model = MailboxModel(
        background,
        FakeMailboxPlatform(),
        lifecycle: () => launched,
      );
      addTearDown(model.dispose);
      await model.accountActive();
      await pumpEventQueue();
      expect(
        (background.starts, background.foregrounds),
        (0, 0),
        reason: 'launched $launched',
      );
      model.lifecycle(AppLifecycleState.resumed);
      await pumpEventQueue();
      expect(background.foregrounds, 1);
    }
  });

  // Measured 2026-12-30: Windows reports null at the first build, and a window
  // that never had the focus gets no `resumed` that would start it later.
  for (final launched in [null, AppLifecycleState.inactive]) {
    test('Windows: an Active account starts the network without the focus '
        '($launched)', () async {
      debugDefaultTargetPlatformOverride = TargetPlatform.windows;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      final client = FakeMailboxClient();
      final model = MailboxModel(
        client,
        FakeMailboxPlatform(),
        lifecycle: () => launched,
      );
      addTearDown(model.dispose);
      await model.accountActive();
      await model.accountActive();
      await pumpEventQueue();
      expect((client.starts, client.foregrounds), (1, 0));
    });
  }

  for (final launched in [null, AppLifecycleState.inactive]) {
    test('Windows: a --tray start waits until its window is resumed '
        '($launched)', () async {
      debugDefaultTargetPlatformOverride = TargetPlatform.windows;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      final client = FakeMailboxClient();
      final model = MailboxModel(
        client,
        FakeMailboxPlatform(),
        startedInTray: true,
        lifecycle: () => launched,
      );
      addTearDown(model.dispose);
      await model.accountActive();
      await pumpEventQueue();
      expect((client.starts, client.foregrounds), (0, 0));
      model.lifecycle(AppLifecycleState.resumed);
      await pumpEventQueue();
      expect(client.foregrounds, 1);
    });
  }

  for (final phone in [TargetPlatform.android, TargetPlatform.iOS]) {
    test('$phone: `inactive` is a passing state and starts nothing', () async {
      debugDefaultTargetPlatformOverride = phone;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      final client = FakeMailboxClient();
      final model = MailboxModel(
        client,
        FakeMailboxPlatform(),
        lifecycle: () => AppLifecycleState.inactive,
      );
      addTearDown(model.dispose);
      await model.accountActive();
      await pumpEventQueue();
      expect((client.starts, client.foregrounds), (0, 0));
    });
  }

  testWidgets('the app tells its mailbox model of a --tray start', (
    tester,
  ) async {
    for (final (tray, starts) in [(false, 1), (true, 0)]) {
      tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      final core = FakeNetworkClient();
      final accounts = AccountModel(ActiveAccountClient());
      await accounts.open();
      final client = FakeMailboxClient()..firstLinkShown = true;
      await tester.pumpWidget(
        ChatApp(
          key: ValueKey(tray),
          core: core,
          account: accounts,
          mailbox: client,
          mailboxPlatform: FakeMailboxPlatform(),
          startedInTray: tray,
        ),
      );
      await tester.pumpAndSettle();
      expect(client.starts, starts, reason: 'tray $tray');
      await tester.pumpWidget(const SizedBox());
      accounts.dispose();
      await core.controller.close();
    }
  }, variant: TargetPlatformVariant.only(TargetPlatform.windows));

  testWidgets(
    'exit hands off for at most 2 s, then quits',
    (tester) async {
      final client = FakeMailboxClient()..backgroundWait = Completer<void>();
      final platform = FakeMailboxPlatform();
      final model = MailboxModel(client, platform);
      addTearDown(model.dispose);
      await model.accountActive();
      var done = false;
      unawaited(model.exit().then((_) => done = true));
      await tester.pump(const Duration(milliseconds: 1900));
      expect(client.backgrounds, 1);
      expect(platform.calls, isNot(contains('quit')));
      await tester.pump(const Duration(milliseconds: 200));
      expect(platform.calls.last, 'quit');
      expect(done, isTrue);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.windows),
  );

  // M8 spec 4: iOS cannot be a mailbox but uses a queue, so the screen opens
  // there too, with the queue and service choices.
  for (final platform in [
    TargetPlatform.windows,
    TargetPlatform.android,
    TargetPlatform.iOS,
  ]) {
    testWidgets('the account home opens the mailbox settings on '
        '${platform.name}', (tester) async {
      final account = AccountModel(ActiveAccountClient());
      final client = FakeMailboxClient()..firstLinkShown = true;
      final channel = FakeMailboxPlatform();
      final mailbox = MailboxModel(client, channel);
      await account.open();
      await tester.pumpWidget(
        MaterialApp(
          home: AccountRoutes(
            model: account,
            mailbox: mailbox,
            child: const SizedBox(),
          ),
        ),
      );
      await tester.pumpAndSettle();
      addTearDown(() async {
        await tester.pumpWidget(const SizedBox());
        account.dispose();
        mailbox.dispose();
      });
      expect(client.states, 1, reason: 'loaded once the account is Active');
      expect(find.text('메일박스'), findsOneWidget);
      await tester.tap(find.text('메일박스'));
      await tester.pumpAndSettle();
      expect(find.byType(MailboxSettingsScreen), findsOneWidget);
      expect(find.text(_offline), findsOneWidget);
    }, variant: TargetPlatformVariant.only(platform));
  }

  group('오프라인 메시지 (M8 spec 4)', () {
    testWidgets('iOS shows the choice and no mailbox switch', (tester) async {
      await _settings(tester, FakeMailboxClient(), FakeMailboxPlatform());
      expect(find.text(_offline), findsOneWidget);
      for (final label in _choices.values) {
        expect(find.text(label), findsOneWidget);
      }
      expect(find.text(_deviceSwitch), findsNothing);
      expect(find.text(_pcSwitch), findsNothing);
      expect(_chosen(tester), QueueMode.auto);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

    testWidgets('each choice sets the mode in the core', (tester) async {
      final client = FakeMailboxClient()..firstLinkShown = true;
      await _settings(tester, client, FakeMailboxPlatform());
      expect(find.textContaining('기존 항목은 만료 전까지 남을 수 있어요'), findsOneWidget);
      expect(find.textContaining('계정 정보 중계와 연결 중계, 푸시는 별도'), findsOneWidget);
      for (final mode in [QueueMode.always, QueueMode.never, QueueMode.auto]) {
        await tester.ensureVisible(find.text(_choices[mode]!));
        await tester.pumpAndSettle();
        await tester.tap(find.text(_choices[mode]!));
        await tester.pumpAndSettle();
        expect(_chosen(tester), mode);
      }
      expect(client.modes, [QueueMode.always, QueueMode.never, QueueMode.auto]);
    }, variant: TargetPlatformVariant.only(TargetPlatform.windows));

    testWidgets('service choices preserve each other and the queue mode', (
      tester,
    ) async {
      final client = FakeMailboxClient();
      await _settings(tester, client, FakeMailboxPlatform());
      await tester.tap(find.text(_choices[QueueMode.never]!));
      await tester.pumpAndSettle();
      expect(client.queue.recordRelay, isTrue);
      expect(find.textContaining('그룹에서는 모든 멤버에게 전해져요'), findsOneWidget);
      for (final label in ['계정 정보 중계', '연결 중계', '푸시 보내기', '읽음 표시 보내기']) {
        await tester.ensureVisible(find.text(label));
        await tester.pumpAndSettle();
        expect(_switchOn(tester, label), isTrue);
        await tester.tap(find.text(label));
        await tester.pumpAndSettle();
        expect(_switchOn(tester, label), isFalse);
      }
      expect(client.queue.mode, QueueMode.never);
      expect(client.queue.recordRelay, isFalse);
      expect(client.queue.connectionRelay, isFalse);
      expect(client.queue.pushSend, isFalse);
      expect(client.queue.shareRead, isFalse);
      await tester.tap(find.text('읽음 표시 보내기'));
      await tester.pumpAndSettle();
      expect(client.queue.shareRead, isTrue);
      expect(client.queue.pushSend, isFalse);
      expect(client.queue.mode, QueueMode.never);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

    testWidgets('missing servers and a disabled preference are distinct', (
      tester,
    ) async {
      final client = FakeMailboxClient()
        ..queue = const QueueStateView(
          mode: QueueMode.never,
          verdict: Verdict.noMailbox,
          usingQueue: false,
          uptime7DPermille: 0,
          recordRelay: false,
          connectionRelay: true,
          pushSend: true,
          shareRead: true,
          queueConfigured: false,
          recordRelayConfigured: false,
          pushConfigured: false,
        );
      final model = await _settings(tester, client, FakeMailboxPlatform());
      await model.setQueueMode(QueueMode.auto);
      await tester.pumpAndSettle();
      expect(find.textContaining('큐 서버가 설정되지'), findsOneWidget);
      await tester.ensureVisible(find.text('푸시 보내기'));
      await tester.pumpAndSettle();
      expect(find.textContaining('계정 중계 서버가 설정되지'), findsOneWidget);
      expect(find.textContaining('푸시 서버가 설정되지'), findsOneWidget);
      expect(_switchOn(tester, '계정 정보 중계'), isFalse);
      expect(_switchOn(tester, '푸시 보내기'), isTrue);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

    test('a slow refresh cannot undo a newer service selection', () async {
      final client = FakeMailboxClient();
      final model = MailboxModel(client, FakeMailboxPlatform());
      addTearDown(model.dispose);
      await model.accountActive();
      final before = client.queue;
      final pending = Completer<QueueStateView>();
      client.queueRead = pending;
      final refresh = model.refreshQueue();
      client.queueRead = null;
      await model.setServices(recordRelay: false);
      pending.complete(before);
      await refresh;
      expect(model.queue!.recordRelay, isFalse);
    });

    testWidgets('a failed service change preserves the prior selection', (
      tester,
    ) async {
      final client = FakeMailboxClient();
      await _settings(tester, client, FakeMailboxPlatform());
      client.failure = ErrorCode.busy;
      await tester.ensureVisible(find.text('푸시 보내기'));
      await tester.pumpAndSettle();
      await tester.tap(find.text('푸시 보내기'));
      await tester.pumpAndSettle();
      expect(_switchOn(tester, '푸시 보내기'), isTrue);
      expect(find.textContaining('서비스 설정을 바꾸지 못했어요'), findsOneWidget);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

    testWidgets('a failed choice keeps the mode and says so', (tester) async {
      final client = FakeMailboxClient()..firstLinkShown = true;
      await _settings(tester, client, FakeMailboxPlatform());
      client.failure = ErrorCode.busy;
      await tester.ensureVisible(find.text(_choices[QueueMode.never]!));
      await tester.tap(find.text(_choices[QueueMode.never]!));
      await tester.pumpAndSettle();
      expect(_chosen(tester), QueueMode.auto);
      expect(find.textContaining('오프라인 메시지 설정을 바꾸지 못했어요'), findsOneWidget);
    }, variant: TargetPlatformVariant.only(TargetPlatform.android));

    testWidgets('a failed read shows the choice without a value', (
      tester,
    ) async {
      final client = FakeMailboxClient()
        ..firstLinkShown = true
        ..queueStateFailure = ErrorCode.busy;
      await _settings(tester, client, FakeMailboxPlatform());
      for (final label in _choices.values) {
        expect(find.text(label), findsOneWidget);
      }
      expect(_chosen(tester), isNull);
      expect(find.textContaining('메일박스 있음'), findsNothing);
      expect(find.textContaining('메일박스 없음'), findsNothing);
      // Once a read works, the screen has its value.
      client.queueStateFailure = null;
      await tester.ensureVisible(find.text(_choices[QueueMode.always]!));
      await tester.tap(find.text(_choices[QueueMode.always]!));
      await tester.pumpAndSettle();
      expect(_chosen(tester), QueueMode.always);
      expect(find.text('메일박스 없음'), findsOneWidget);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

    testWidgets('a choice the core took shows though the read after it fails', (
      tester,
    ) async {
      final client = FakeMailboxClient()..firstLinkShown = true;
      await _settings(tester, client, FakeMailboxPlatform());
      client.queueStateFailure = ErrorCode.busy;
      await tester.ensureVisible(find.text(_choices[QueueMode.never]!));
      await tester.tap(find.text(_choices[QueueMode.never]!));
      await tester.pumpAndSettle();
      expect(client.modes, [QueueMode.never]);
      expect(_chosen(tester), QueueMode.never);
      expect(find.textContaining('오프라인 메시지 설정을 바꾸지 못했어요'), findsNothing);
    }, variant: TargetPlatformVariant.only(TargetPlatform.android));

    for (final (verdict, enabled, platform, text) in [
      (
        Verdict.hasMailbox,
        true,
        TargetPlatform.windows,
        '메일박스 있음 · 이 PC 7일 가동률 96%',
      ),
      (Verdict.hasMailbox, false, TargetPlatform.android, '메일박스 있음'),
      (Verdict.noMailbox, false, TargetPlatform.iOS, '메일박스 없음'),
      (
        Verdict.noMailbox,
        true,
        TargetPlatform.android,
        '메일박스 없음 · 이 기기 7일 가동률 96%',
      ),
    ]) {
      testWidgets('the verdict reads "$text"', (tester) async {
        final client = FakeMailboxClient()
          ..firstLinkShown = true
          ..enabled = enabled
          ..queue = QueueStateView(
            mode: QueueMode.auto,
            verdict: verdict,
            recordRelay: true,
            connectionRelay: true,
            pushSend: true,
            shareRead: true,
            queueConfigured: true,
            recordRelayConfigured: true,
            pushConfigured: true,
            usingQueue: false,
            uptime7DPermille: 964,
          );
        await _settings(tester, client, FakeMailboxPlatform());
        expect(find.text(text), findsOneWidget);
      }, variant: TargetPlatformVariant.only(platform));
    }

    testWidgets('the verdict is read again when the screen opens', (
      tester,
    ) async {
      final client = FakeMailboxClient()..firstLinkShown = true;
      final model = MailboxModel(client, FakeMailboxPlatform());
      addTearDown(model.dispose);
      await model.accountActive();
      client.queue = const QueueStateView(
        mode: QueueMode.auto,
        verdict: Verdict.hasMailbox,
        recordRelay: true,
        connectionRelay: true,
        pushSend: true,
        shareRead: true,
        queueConfigured: true,
        recordRelayConfigured: true,
        pushConfigured: true,
        usingQueue: false,
        uptime7DPermille: 0,
      );
      await tester.pumpWidget(
        MaterialApp(home: MailboxSettingsScreen(model: model)),
      );
      await tester.pumpAndSettle();
      expect(find.text('메일박스 있음'), findsOneWidget);
    }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));
  });
}

const _offline = '오프라인 메시지';
const _choices = {
  QueueMode.auto: '자동',
  QueueMode.always: '항상 서버 큐 사용',
  QueueMode.never: '서버 큐 사용 안 함',
};

QueueMode? _chosen(WidgetTester tester) =>
    tester.widget<RadioGroup<QueueMode>>(find.byType(RadioGroup<QueueMode>)).groupValue;

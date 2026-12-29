import 'dart:async';

import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/account_routes.dart';
import 'package:chat_app/account/screens/devices_screen.dart';
import 'package:chat_app/account/screens/pair_screen.dart';
import 'package:chat_app/history/history_banner.dart';
import 'package:chat_app/history/history_client.dart';
import 'package:chat_app/history/history_model.dart';
import 'package:chat_app/history/history_offer_screen.dart';
import 'package:chat_app/home/home_screen.dart';
import 'package:chat_app/mailbox/first_link_screen.dart';
import 'package:chat_app/mailbox/mailbox_client.dart';
import 'package:chat_app/mailbox/mailbox_model.dart';
import 'package:chat_app/main.dart';
import 'package:chat_app/message/message_bridge.dart';
import 'package:chat_app/message/screens/conversation_screen.dart';
import 'package:chat_app/push/push_model.dart';
import 'package:chat_app/push/push_platform.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as rust show ErrorCode;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';

import 'pair_devices_test.dart' show UiPairClient, hit;
import 'support/conversation_fixture.dart';
import 'support/fake_history.dart';
import 'support/fake_mailbox.dart';
import 'support/fake_message_client.dart';
import 'support/fake_network_client.dart';
import 'support/fake_push.dart';

const _question = '대화 기록도 넘길까요?';
const _counts = '1:1 12개 · 그룹 3개 · 글 8,214개';
const _later = '내 기기에서 언제든 넘길 수 있어요';
const _failed = '지금은 할 수 없어요. 잠시 뒤 다시 시도해 주세요.';
const _hint =
    '쓰던 기기에서 대화 기록을 넘길 수 있어요. 쓰던 기기의 내 기기 화면에서 시작하세요. '
    '버튼이 보이지 않으면 쓰던 기기의 앱을 업데이트해 주세요.';
const _goOn = '쓰던 기기의 내 기기 화면에서 다시 넘길 수 있어요.';
const _some = '대화 기록을 일부만 받았어요 · 5,120 / 8,214. $_goOn';
const _lacks = '대화 기록을 받았어요. 글 3개는 받지 못했어요. $_goOn';
const _waiting = '상대 기기를 기다리는 중이에요. 두 기기의 앱을 열어 두세요';
const _end = '모두 넘겼어요. 새 기기에서 대화를 확인한 뒤 이 기기를 정리하세요.';
const _notification = '새 메시지를 알림으로 알려 드릴까요?';

/// Also if another page covers it.
final _offer = find.byType(HistoryOfferScreen, skipOffstage: false);

/// The model of the tests was made before this.
final _noon = DateTime(2026, 12, 28, 12);

a.DeviceView _device(int id) => a.DeviceView(
  installationId: bytes(id),
  transportPublicKey: Uint8List(32),
  kind: a.DeviceKind.mobile,
);

HistoryModel _model(FakeHistoryClient client) {
  final model = HistoryModel(client, now: () => DateTime(2026, 12, 28, 9));
  addTearDown(model.dispose);
  return model;
}

/// The old device, with its account home on the screen.
Future<(UiPairClient, FakeHistoryClient)> _oldDevice(
  WidgetTester t, {
  int texts = 8214,
  MailboxModel? mailbox,
  PushModel? push,
}) async {
  final account = UiPairClient()
    ..phase = a.AccountPhase.active
    ..devices = [_device(0), _device(7)];
  final client = FakeHistoryClient()..have = history(texts);
  final accounts = AccountModel(account);
  await accounts.open();
  await t.pumpWidget(
    testApp(
      AccountRoutes(
        model: accounts,
        mailbox: mailbox,
        push: push,
        history: _model(client),
        child: const SizedBox(),
      ),
    ),
  );
  await t.pumpAndSettle();
  addTearDown(() async {
    await t.pumpWidget(const SizedBox());
    await t.pumpAndSettle();
    accounts.dispose();
    await account.controller.close();
  });
  return (account, client);
}

void _awayAndBack(WidgetTester t) {
  for (final state in [
    AppLifecycleState.inactive,
    AppLifecycleState.hidden,
    AppLifecycleState.paused,
    AppLifecycleState.hidden,
    AppLifecycleState.inactive,
    AppLifecycleState.resumed,
  ]) {
    t.binding.handleAppLifecycleStateChanged(state);
  }
}

/// Links a new device up to the screen that says so.
Future<void> _link(WidgetTester t, UiPairClient account) async {
  await hit(t, '내 기기');
  await _linkHere(t, account);
}

/// The same from "내 기기".
Future<void> _linkHere(
  WidgetTester t,
  UiPairClient account, {
  int device = 7,
}) async {
  await hit(t, '기기 연결');
  await hit(t, 'QR 표시');
  account.paired(a.PairPhase.observed, account.beganDirection!, device: device);
  await t.pumpAndSettle();
  expect(find.text('기기를 연결했어요.'), findsOneWidget);
}

Future<(FakeHistoryClient, HistoryModel)> _devices(
  WidgetTester t, {
  List<HistoryView> views = const [],
  double scale = 1,
}) async {
  final account = UiPairClient()
    ..phase = a.AccountPhase.active
    ..devices = [_device(0), _device(7)];
  final client = FakeHistoryClient()..all = views;
  final accounts = AccountModel(account);
  await accounts.open();
  final model = _model(client);
  await model.start();
  await t.pumpWidget(
    testApp(
      DevicesScreen(model: accounts, onPair: (_) {}, history: model),
      scale: scale,
    ),
  );
  await t.pumpAndSettle();
  addTearDown(() async {
    await t.pumpWidget(const SizedBox());
    accounts.dispose();
    await account.controller.close();
  });
  return (client, model);
}

void main() {
  setUp(() {
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
          const MethodChannel('chat_app/account_storage'),
          (_) async => null,
        );
  });

  for (final leave in ['완료', 'arrow', 'back']) {
    testWidgets('after linking the old device asks once, left by $leave', (
      t,
    ) async {
      final (account, client) = await _oldDevice(t);
      await _link(t, account);
      expect(find.text(_question), findsNothing);
      switch (leave) {
        case 'arrow':
          await t.tap(find.byIcon(Icons.arrow_back));
        case 'back':
          await t.binding.handlePopRoute();
        default:
          await t.tap(find.text(leave));
      }
      await t.pumpAndSettle();
      expect(find.byType(PairScreen), findsNothing);
      expect(find.text(_question), findsOneWidget);
      expect(find.text('이 기기에 있는 대화를 새 기기로 모두 보내요.'), findsOneWidget);
      expect(find.text(_counts), findsOneWidget);
      expect(find.text('서버를 거쳐 저장되지 않아요. 두 기기 모두 앱을 열어 두세요.'), findsOneWidget);
      // Going back answers like the button.
      leave == 'back'
          ? await t.binding.handlePopRoute()
          : await t.tap(find.text('나중에'));
      await t.pumpAndSettle();
      expect(find.byType(HistoryOfferScreen), findsNothing);
      expect(find.text(_later), findsOneWidget);
      account.emit();
      await t.pumpAndSettle(const Duration(seconds: 5));
      expect(find.text(_question), findsNothing);
      expect(client.calls, isEmpty);
    });
  }

  testWidgets('a link that is given up asks nothing', (t) async {
    final (account, _) = await _oldDevice(t);
    await hit(t, '내 기기');
    await hit(t, '기기 연결');
    await hit(t, 'QR 표시');
    await t.tap(find.byTooltip('취소'));
    await t.pumpAndSettle();
    await hit(t, '연결 취소');
    expect(account.canceled, hasLength(1));
    expect(find.byType(DevicesScreen), findsOneWidget);
    expect(find.text(_question), findsNothing);
  });

  testWidgets('nothing to give, nothing asked', (t) async {
    final (account, client) = await _oldDevice(t, texts: 0);
    await _link(t, account);
    await hit(t, '완료');
    expect(find.byType(DevicesScreen), findsOneWidget);
    expect(find.byType(HistoryOfferScreen), findsNothing);
    // The person asks for it: that gets an answer.
    await hit(t, '대화 기록 넘기기');
    expect(find.byType(HistoryOfferScreen), findsNothing);
    expect(find.text('넘길 대화 기록이 없어요'), findsOneWidget);
    expect(client.calls, isEmpty);
  });

  testWidgets('giving goes to the linked device and is shown until its end', (
    t,
  ) async {
    final (account, client) = await _oldDevice(t);
    await _link(t, account);
    await hit(t, '완료');
    client.fails = true;
    await hit(t, '모두 넘기기');
    expect(find.text(_failed), findsOneWidget);
    expect(find.text(_question), findsOneWidget);
    client
      ..fails = false
      ..calls.clear()
      ..callWait = Completer();
    await t.tap(find.text('모두 넘기기'));
    await t.pump();
    await t.tap(find.text('모두 넘기기'), warnIfMissed: false);
    client.callWait!.complete();
    client.callWait = null;
    await t.pumpAndSettle();
    expect(client.calls, ['give:7']);
    expect(find.text(_question), findsNothing);
    expect(find.text(_waiting), findsOneWidget);
    client.changed([handOver(HistoryRole.give, HistoryState.running)]);
    await t.pumpAndSettle();
    expect(find.text('넘기는 중 · 5,120 / 8,214'), findsOneWidget);
    await hit(t, '그만두기');
    expect(client.calls.last, 'stop:7');
    client.changed([
      handOver(HistoryRole.give, HistoryState.partial, ended: _noon),
    ]);
    await t.pumpAndSettle();
    await hit(t, '다시 넘기기');
    expect(client.calls.last, 'give:7');
    await hit(t, '닫기');
    expect(find.byType(DevicesScreen), findsOneWidget);
    expect(find.text(_later), findsNothing);
  });

  testWidgets(
    'the first-link screen comes before the question',
    (t) async {
      final queue = Completer<QueueStateView>();
      final box = FakeMailboxClient()..queueRead = queue;
      final mailbox = MailboxModel(box, FakeMailboxPlatform());
      addTearDown(mailbox.dispose);
      final (account, client) = await _oldDevice(t, mailbox: mailbox);
      client.summaryWait = Completer();
      await _link(t, account);
      // The core answers both only after the person left.
      await t.tap(find.text('완료'));
      await t.pump();
      queue.complete(box.queue);
      await t.pumpAndSettle();
      expect(find.byType(FirstLinkScreen), findsOneWidget);
      client.summaryWait!.complete();
      await t.pumpAndSettle();
      expect(find.byType(FirstLinkScreen), findsOneWidget);
      expect(
        find.byType(HistoryOfferScreen, skipOffstage: false),
        findsNothing,
      );
      await hit(t, '확인');
      expect(find.byType(FirstLinkScreen), findsNothing);
      expect(find.text(_question), findsOneWidget);
      await hit(t, '나중에');
      expect(find.byType(HistoryOfferScreen), findsNothing);
      expect(find.byType(DevicesScreen), findsOneWidget);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.windows),
  );

  testWidgets(
    'the question waits until it is known whether the first-link screen is due',
    (t) async {
      final box = FakeMailboxClient()..failure = rust.ErrorCode.notAvailable;
      final mailbox = MailboxModel(box, FakeMailboxPlatform());
      addTearDown(mailbox.dispose);
      final (account, _) = await _oldDevice(t, mailbox: mailbox);
      await _link(t, account);
      await hit(t, '완료');
      expect(_offer, findsNothing);
      box.failure = null;
      account.emit();
      await t.pumpAndSettle();
      expect(find.byType(FirstLinkScreen), findsOneWidget);
      expect(_offer, findsNothing);
      await hit(t, '확인');
      expect(find.text(_question), findsOneWidget);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.windows),
  );

  testWidgets('the question does not cover a page of the person', (t) async {
    final (account, client) = await _oldDevice(t);
    client.summaryWait = Completer();
    await _link(t, account);
    await t.tap(find.text('완료'));
    await t.pump();
    final navigator = t.state<NavigatorState>(find.byType(Navigator));
    final chat = MaterialPageRoute<void>(builder: (_) => const Text('CHAT'));
    unawaited(navigator.push(chat));
    await t.pumpAndSettle();
    client.summaryWait!.complete();
    await t.pumpAndSettle();
    account.emit();
    await t.pumpAndSettle();
    expect(find.text('CHAT'), findsOneWidget);
    expect(_offer, findsNothing);
    navigator.removeRoute(chat);
    await t.pumpAndSettle();
    expect(find.text(_question), findsOneWidget);
    await hit(t, '나중에');
    account.emit();
    await t.pumpAndSettle();
    await t.pageBack();
    await t.pumpAndSettle();
    expect(_offer, findsNothing);
  });

  for (final again in ['resume', 'event']) {
    testWidgets('a summary that could not be read is read again, $again', (
      t,
    ) async {
      final (account, client) = await _oldDevice(t);
      client.fails = true;
      await _link(t, account);
      await hit(t, '완료');
      expect(_offer, findsNothing);
      // The home of the account will do too, but not a page on it.
      await t.pageBack();
      await t.pumpAndSettle();
      await hit(t, '초대 붙여넣기');
      client.fails = false;
      switch (again) {
        case 'resume':
          _awayAndBack(t);
        default:
          client.changed([]);
      }
      await t.pumpAndSettle();
      expect(_offer, findsNothing);
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      expect(find.text(_question), findsOneWidget);
      await hit(t, '나중에');
      client.changed([]);
      await t.pumpAndSettle();
      expect(_offer, findsNothing);
    });
    testWidgets('a summary read again asks on the same page, $again', (
      t,
    ) async {
      final (account, client) = await _oldDevice(t);
      client.fails = true;
      await _link(t, account);
      await hit(t, '완료');
      client.fails = false;
      if (again == 'resume') {
        _awayAndBack(t);
      } else {
        client.changed([]);
      }
      await t.pumpAndSettle();
      expect(find.text(_question), findsOneWidget);
    });
  }

  for (final answer in ['모두 넘기기', '나중에']) {
    testWidgets('a question answered by way of the button is not asked again, '
        '$answer', (t) async {
      final (account, client) = await _oldDevice(t);
      client.fails = true;
      await _link(t, account);
      await hit(t, '완료');
      client.fails = false;
      await hit(t, '대화 기록 넘기기');
      expect(find.text(_question), findsOneWidget);
      await hit(t, answer);
      if (answer != '나중에') await hit(t, '닫기');
      expect(find.byType(DevicesScreen), findsOneWidget);
      expect(_offer, findsNothing);
      client.changed([]);
      await t.pumpAndSettle();
      await t.pageBack();
      await t.pumpAndSettle();
      expect(_offer, findsNothing);
    });
  }

  for (final (role, state) in [
    (HistoryRole.give, HistoryState.waiting),
    (HistoryRole.take, HistoryState.done),
  ]) {
    testWidgets('a hand-over with the device answers the question, '
        '${role.name} ${state.name}', (t) async {
      final (account, client) = await _oldDevice(t);
      client.summaryWait = Completer();
      await _link(t, account);
      await t.tap(find.text('완료'));
      await t.pump();
      // It comes while the numbers are read.
      client.changed([
        handOver(role, state, ended: state == HistoryState.done ? _noon : null),
      ]);
      client.summaryWait!.complete();
      await t.pumpAndSettle();
      expect(find.byType(DevicesScreen), findsOneWidget);
      expect(_offer, findsNothing);
    });
  }

  testWidgets('two devices linked in a row are both asked about', (t) async {
    final (account, client) = await _oldDevice(t);
    client.fails = true;
    await _link(t, account);
    await hit(t, '완료');
    client.fails = false;
    account.devices = [_device(0), _device(7), _device(8)];
    await _linkHere(t, account, device: 8);
    expect(_offer, findsNothing);
    await hit(t, '완료');
    for (final device in [7, 8]) {
      expect(_offer, findsOneWidget);
      expect(find.text(_question), findsOneWidget);
      await hit(t, '모두 넘기기');
      expect(client.calls.last, 'give:$device');
      await hit(t, '닫기');
    }
    expect(client.calls, ['give:7', 'give:8']);
    expect(_offer, findsNothing);
    expect(find.byType(DevicesScreen), findsOneWidget);
  });

  testWidgets(
    'the question does not cover the one about notifications',
    (t) async {
      final host = FakePushHost()..state = NotificationPermission.granted;
      final push = PushModel(FakePushClient(), host);
      addTearDown(push.dispose);
      final (account, client) = await _oldDevice(t, push: push);
      client.fails = true;
      await _link(t, account);
      host.state = NotificationPermission.notDetermined;
      push.lifecycle(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      await hit(t, '완료');
      await t.pageBack();
      await t.pumpAndSettle();
      expect(find.text(_notification), findsOneWidget);
      client.fails = false;
      client.changed([]);
      await t.pumpAndSettle();
      expect(find.text(_notification), findsOneWidget);
      expect(_offer, findsNothing);
      await hit(t, '나중에');
      expect(find.text(_question), findsOneWidget);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );

  for (final fails in [false, true]) {
    testWidgets('leaving while the giving begins, fails=$fails', (t) async {
      final (account, client) = await _oldDevice(t);
      await _link(t, account);
      await hit(t, '완료');
      client.callWait = Completer();
      await t.tap(find.text('모두 넘기기'));
      await t.pump();
      await t.binding.handlePopRoute();
      await t.pumpAndSettle();
      expect(find.byType(DevicesScreen), findsOneWidget);
      expect(find.text(_later), findsNothing);
      client.fails = fails;
      client.callWait!.complete();
      await t.pumpAndSettle();
      expect(client.calls, ['give:7']);
      expect(find.text(_later), findsNothing);
      expect(find.text(_failed), fails ? findsOneWidget : findsNothing);
    });
  }

  testWidgets('a second tap within one frame does nothing', (t) async {
    final (client, _) = await _devices(t);
    await hit(t, '대화 기록 넘기기');
    Future<void> twice(String button) async {
      final core = client.callWait = Completer();
      await t.tap(find.text(button));
      await t.tap(find.text(button));
      core.complete();
      await t.pumpAndSettle();
    }

    await twice('모두 넘기기');
    expect(client.calls, ['give:7']);
    expect(find.text(_failed), findsNothing);
    client.changed([handOver(HistoryRole.give, HistoryState.running)]);
    await t.pumpAndSettle();
    await twice('그만두기');
    expect(client.calls, ['give:7', 'stop:7']);
    expect(find.text(_failed), findsNothing);
  });

  testWidgets('the warning is right again without an event', (t) async {
    HistoryView done(int unsent) => handOver(
      HistoryRole.give,
      HistoryState.done,
      ended: _noon,
      unsent: unsent,
    );
    final (_, client) = await _oldDevice(t);
    client.changed([done(0)]);
    client.all = [done(3)];
    await hit(t, '내 기기');
    expect(find.textContaining('전달되지 않은 글이 3개'), findsOneWidget);
    client.all = [done(0)];
    _awayAndBack(t);
    await t.pumpAndSettle();
    expect(find.text('모두 넘겼어요 · 12월 28일'), findsOneWidget);
    expect(find.textContaining('전달되지 않은'), findsNothing);
  });

  testWidgets(
    'the notification question comes after the one about the history',
    (t) async {
      final host = FakePushHost()..state = NotificationPermission.granted;
      final push = PushModel(FakePushClient(), host);
      addTearDown(push.dispose);
      final (account, _) = await _oldDevice(t, push: push);
      await _link(t, account);
      // It gets due while the linking screen is there.
      host.state = NotificationPermission.notDetermined;
      push.lifecycle(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      await hit(t, '완료');
      expect(find.text(_question), findsOneWidget);
      expect(find.text(_notification), findsNothing);
      await hit(t, '나중에');
      expect(find.text(_question), findsNothing);
      await t.pageBack();
      await t.pumpAndSettle();
      expect(find.text(_notification), findsOneWidget);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );

  testWidgets('the new device says where to start', (t) async {
    final account = UiPairClient()..role = a.PairRole.new_;
    final client = FakeHistoryClient();
    final core = FakeNetworkClient();
    final accounts = AccountModel(account);
    await accounts.open();
    addTearDown(() async {
      accounts.dispose();
      await account.controller.close();
      await core.controller.close();
    });
    final banner = find.byType(HistoryBanner);
    final close = find.descendant(of: banner, matching: find.byTooltip('닫기'));
    Future<void> start({bool link = false}) async {
      await t.pumpWidget(
        ChatApp(
          key: UniqueKey(),
          core: core,
          account: accounts,
          messages: FakeMessageClient(),
          history: client,
        ),
      );
      await t.pumpAndSettle();
      if (link) {
        await hit(t, '다른 기기로 연결');
        await hit(t, 'QR 표시');
        account
          ..phase = a.AccountPhase.active
          ..devices = [_device(0), _device(7)]
          ..paired(a.PairPhase.active, account.beganDirection!);
        await t.pumpAndSettle();
        expect(find.byType(PairScreen), findsNothing);
        expect(find.byType(HistoryOfferScreen), findsNothing);
      }
      await hit(t, '대화 및 네트워크 진단');
    }

    await start(link: true);
    expect(find.text(_hint), findsOneWidget);
    // It is the other device that gives.
    await t.pageBack();
    await t.pumpAndSettle();
    await hit(t, '내 기기');
    expect(find.text('대화 기록 넘기기'), findsNothing);
    await t.pageBack();
    await t.pumpAndSettle();
    await hit(t, '대화 및 네트워크 진단');

    client.changed([handOver(HistoryRole.take, HistoryState.waiting)]);
    await t.pumpAndSettle();
    expect(find.text(_hint), findsNothing);
    expect(find.text('대화 기록 이어받기를 기다리는 중이에요'), findsOneWidget);
    client.changed([handOver(HistoryRole.take, HistoryState.running)]);
    await t.pumpAndSettle();
    expect(find.text('대화 기록을 받는 중 · 5,120 / 8,214'), findsOneWidget);
    client.changed([handOver(HistoryRole.take, HistoryState.finishing)]);
    await t.pumpAndSettle();
    expect(find.text('대화 기록 받기를 마무리하는 중 · 5,120 / 8,214'), findsOneWidget);
    expect(close, findsNothing);
    final soon = DateTime.now().add(const Duration(seconds: 1));
    client.changed([
      handOver(HistoryRole.take, HistoryState.done, ended: soon),
    ]);
    await t.pumpAndSettle();
    expect(find.text('모두 받았어요'), findsOneWidget);
    expect(close, findsOneWidget);

    // Started again: that is old news.
    client.all = [
      handOver(
        HistoryRole.take,
        HistoryState.done,
        ended: DateTime.now().subtract(const Duration(seconds: 1)),
      ),
    ];
    await start();
    expect(find.byType(HomeScreen), findsOneWidget);
    expect(find.text('모두 받았어요'), findsNothing);
    expect(find.text(_hint), findsNothing);
    await t.pumpWidget(const SizedBox());
  });

  testWidgets('the line above the conversations can be closed', (t) async {
    final client = FakeHistoryClient();
    var now = DateTime(2026, 12, 28, 9);
    final model = HistoryModel(client, now: () => now);
    addTearDown(model.dispose);
    await t.pumpWidget(testApp(Scaffold(body: HistoryBanner(model: model))));
    expect(find.byType(Text), findsNothing);
    model.linkedAsNew();
    await t.pumpAndSettle();
    expect(find.text(_hint), findsOneWidget);
    await t.tap(find.byTooltip('닫기'));
    await t.pumpAndSettle();
    expect(find.byType(Text), findsNothing);
    for (final (view, line) in [
      (handOver(HistoryRole.take, HistoryState.done, ended: _noon), '모두 받았어요'),
      (
        handOver(HistoryRole.take, HistoryState.done, ended: _noon, lost: 3),
        _lacks,
      ),
      (handOver(HistoryRole.take, HistoryState.partial, ended: _noon), _some),
    ]) {
      now = DateTime(2026, 12, 28, 9);
      model.dismiss();
      client.changed([view]);
      await t.pumpAndSettle();
      expect(find.text(line), findsOneWidget);
      now = DateTime(2026, 12, 28, 13);
      await t.tap(find.byTooltip('닫기'));
      await t.pumpAndSettle();
      client.changed([view]);
      await t.pumpAndSettle();
      expect(find.byType(Text), findsNothing);
    }
    // What needs the person stays. What this device gives is not said here.
    client.changed([handOver(HistoryRole.take, HistoryState.full)]);
    await t.pumpAndSettle();
    expect(
      find.text(
        '대화 기록을 받다가 저장 공간이 부족해서 멈췄어요. '
        '공간을 비운 뒤 내 기기 화면에서 다시 시도해 주세요.',
      ),
      findsOneWidget,
    );
    expect(find.byTooltip('닫기'), findsNothing);
    client.changed([handOver(HistoryRole.give, HistoryState.running)]);
    await t.pumpAndSettle();
    expect(find.byType(Text), findsNothing);
    // Both ends of two givers are told, one that lacks something first.
    now = DateTime(2026, 12, 28, 9);
    model.dismiss();
    final done = handOver(HistoryRole.take, HistoryState.done, ended: _noon);
    client.changed([
      done,
      handOver(HistoryRole.take, HistoryState.partial, device: 8, ended: _noon),
    ]);
    await t.pumpAndSettle();
    expect(
      t.getTopLeft(find.text(_some)).dy,
      lessThan(t.getTopLeft(find.text('모두 받았어요')).dy),
    );
    client.changed([
      done,
      handOver(HistoryRole.take, HistoryState.done, device: 8, ended: _noon),
    ]);
    await t.pumpAndSettle();
    expect(find.text('모두 받았어요'), findsOneWidget);
    now = DateTime(2026, 12, 28, 13);
    await t.tap(find.byTooltip('닫기'));
    await t.pumpAndSettle();
    expect(find.byType(Text), findsNothing);
    // Of two givers one waits for the other.
    client.changed([
      handOver(HistoryRole.take, HistoryState.waiting),
      handOver(HistoryRole.take, HistoryState.running, device: 8, count: 7),
    ]);
    await t.pumpAndSettle();
    expect(find.text('대화 기록을 받는 중 · 7 / 8,214'), findsOneWidget);
  });

  testWidgets('an end that lacks something is told again after a restart', (
    t,
  ) async {
    final client = FakeHistoryClient();
    // The app starts at this time.
    Future<HistoryModel> start(DateTime now) async {
      final model = HistoryModel(client, now: () => now);
      addTearDown(model.dispose);
      await model.start();
      await t.pumpWidget(testApp(Scaffold(body: HistoryBanner(model: model))));
      await t.pumpAndSettle();
      return model;
    }

    for (final (state, lost, line) in [
      (HistoryState.partial, 0, _some),
      (HistoryState.done, 3, _lacks),
    ]) {
      client.all = [
        handOver(HistoryRole.take, state, lost: lost, ended: _noon),
      ];
      await start(_noon.add(const Duration(days: 6)));
      expect(find.text(line), findsOneWidget);
      await t.tap(find.byTooltip('닫기'));
      await t.pumpAndSettle();
      expect(find.byType(Text), findsNothing);
      await start(_noon.add(const Duration(days: 8)));
      expect(find.byType(Text), findsNothing);
    }
    client.all = [handOver(HistoryRole.take, HistoryState.done, ended: _noon)];
    await start(_noon.add(const Duration(hours: 1)));
    expect(find.byType(Text), findsNothing);
  });

  const give = HistoryRole.give, take = HistoryRole.take;
  for (final (role, state, lost, line, button, call) in [
    (give, HistoryState.waiting, 0, _waiting, '그만두기', 'stop'),
    (take, HistoryState.waiting, 0, '이어받기를 기다리는 중이에요', '그만두기', 'stop'),
    (give, HistoryState.running, 0, '넘기는 중 · 5,120 / 8,214', '그만두기', 'stop'),
    (take, HistoryState.running, 0, '받는 중 · 5,120 / 8,214', '그만두기', 'stop'),
    (
      give,
      HistoryState.finishing,
      0,
      '넘기기를 마무리하는 중 · 5,120 / 8,214',
      '그만두기',
      'stop',
    ),
    (
      take,
      HistoryState.finishing,
      0,
      '받기를 마무리하는 중 · 5,120 / 8,214',
      '그만두기',
      'stop',
    ),
    (
      give,
      HistoryState.partial,
      0,
      '일부만 넘겼어요 · 5,120 / 8,214',
      '다시 넘기기',
      'give',
    ),
    (take, HistoryState.partial, 0, '일부만 받았어요 · 5,120 / 8,214', null, null),
    (give, HistoryState.done, 0, '모두 넘겼어요 · 12월 28일', '다시 넘기기', 'give'),
    (take, HistoryState.done, 0, '대화 기록을 모두 받았어요 · 12월 28일', null, null),
    (give, HistoryState.done, 3, '넘겼어요. 글 3개는 넘기지 못했어요', '다시 넘기기', 'give'),
    (take, HistoryState.done, 3, '받았어요. 글 3개는 받지 못했어요', null, null),
    (
      give,
      HistoryState.full,
      0,
      '저장 공간이 부족해서 멈췄어요. 두 기기의 저장 공간을 확인해 주세요',
      '다시 시도',
      'retry',
    ),
    (take, HistoryState.full, 0, '저장 공간이 부족해서 멈췄어요', '다시 시도', 'retry'),
    (
      give,
      HistoryState.outdated,
      0,
      '상대 기기가 아직 받을 수 없어요. 두 기기의 앱이 최신인지 확인해 주세요',
      '그만두기',
      'stop',
    ),
  ]) {
    testWidgets('each state has its line and its button: ${role.name} '
        '${state.name} lost=$lost', (t) async {
      final ended = state == HistoryState.done || state == HistoryState.partial;
      final (client, _) = await _devices(
        t,
        views: [
          handOver(role, state, lost: lost, ended: ended ? _noon : null),
          // Another device has its own.
          handOver(give, HistoryState.running, device: 8, count: 1),
        ],
      );
      expect(find.text(line), findsOneWidget);
      // Whoever took it all, or some, can still give.
      expect(
        find.text('대화 기록 넘기기'),
        role == take && ended ? findsOneWidget : findsNothing,
      );
      final full = state == HistoryState.full;
      const buttons = ['그만두기', '다시 넘기기', '다시 시도'];
      for (final other in buttons) {
        expect(
          find.text(other),
          other == button || full && other == '그만두기'
              ? findsOneWidget
              : findsNothing,
        );
      }
      if (button == null) return;
      client.callWait = Completer();
      await t.ensureVisible(find.text(button));
      await t.tap(find.text(button));
      await t.pump();
      await t.tap(find.text(button));
      client.callWait!.complete();
      await t.pumpAndSettle();
      expect(client.calls, ['$call:7']);
      expect(find.text(_failed), findsNothing);
      client.fails = true;
      await hit(t, button);
      expect(find.text(_failed), findsOneWidget);
      if (!full) return;
      // The person may also give up what does not fit.
      client.fails = false;
      await hit(t, '그만두기');
      expect(client.calls.last, 'stop:7');
    });
  }

  testWidgets('before a hand-over there is only the button, which asks', (
    t,
  ) async {
    final (client, _) = await _devices(t);
    // The current device has none.
    expect(find.text('대화 기록 넘기기'), findsOneWidget);
    client.fails = true;
    await hit(t, '대화 기록 넘기기');
    expect(find.text(_failed), findsOneWidget);
    client.fails = false;
    await hit(t, '대화 기록 넘기기');
    expect(find.text(_question), findsOneWidget);
    expect(find.text(_counts), findsOneWidget);
    expect(client.calls, isEmpty);
    await hit(t, '모두 넘기기');
    expect(client.calls, ['give:7']);
  });

  testWidgets('a device that took can give in the other direction', (t) async {
    final taken = handOver(take, HistoryState.done, ended: _noon);
    final (client, _) = await _devices(t, views: [taken]);
    await hit(t, '대화 기록 넘기기');
    expect(find.text(_question), findsOneWidget);
    expect(client.calls, isEmpty);
    await hit(t, '모두 넘기기');
    expect(client.calls, ['give:7']);
    client.changed([handOver(give, HistoryState.running), taken]);
    await t.pumpAndSettle();
    await hit(t, '닫기');
    expect(find.text('넘기는 중 · 5,120 / 8,214'), findsOneWidget);
    expect(find.text('대화 기록 넘기기'), findsNothing);
  });

  testWidgets('of two hand-overs with one device the going or last one shows', (
    t,
  ) async {
    final (client, _) = await _devices(
      t,
      views: [
        handOver(give, HistoryState.done, ended: DateTime(2026, 12, 27)),
        handOver(take, HistoryState.done, ended: _noon),
      ],
    );
    expect(find.text('대화 기록을 모두 받았어요 · 12월 28일'), findsOneWidget);
    client.changed([
      handOver(give, HistoryState.waiting),
      handOver(take, HistoryState.done, ended: _noon),
    ]);
    await t.pumpAndSettle();
    expect(find.text(_waiting), findsOneWidget);
    expect(find.textContaining('받았어요'), findsNothing);
  });

  for (final state in [HistoryState.running, HistoryState.done]) {
    testWidgets('a receive does not hide that given texts are undelivered, '
        '${state.name}', (t) async {
      const warning = '아직 전달되지 않은 글이 2개 있어요. 이 기기를 정리하면 그 글은 전달되지 않을 수 있어요.';
      HistoryView gave(int unsent, {int device = 7}) => handOver(
        give,
        HistoryState.done,
        device: device,
        ended: DateTime(2026, 12, 27),
        unsent: unsent,
      );
      final took = handOver(
        take,
        state,
        ended: state == HistoryState.done ? _noon : null,
      );
      final (client, _) = await _devices(t, views: [gave(2), took]);
      expect(find.textContaining('모두 넘겼어요'), findsNothing);
      expect(find.text(warning), findsOneWidget);
      client.changed([gave(0), took]);
      await t.pumpAndSettle();
      expect(find.textContaining('전달되지 않은'), findsNothing);
      // What another device was given is said there.
      client.changed([gave(2, device: 8), took]);
      await t.pumpAndSettle();
      expect(find.textContaining('전달되지 않은'), findsNothing);
    });
  }

  test('an event is newer than a list that was asked for before it', () async {
    final client = FakeHistoryClient()..viewsWait = Completer();
    final model = _model(client);
    final reading = model.start();
    client.changed([handOver(give, HistoryState.running)]);
    client.viewsWait!.complete();
    await reading;
    expect(model.of(bytes(7))?.state, HistoryState.running);
    expect(model.of(bytes(8)), isNull);
  });

  test('of two lists the one asked for last stays', () async {
    final client = FakeHistoryClient()
      ..all = [handOver(give, HistoryState.waiting)];
    final model = _model(client);
    final slow = client.viewsWait = Completer();
    final first = model.start();
    client
      ..all = [handOver(give, HistoryState.running)]
      ..viewsWait = null;
    await model.refresh();
    slow.complete();
    await first;
    expect(model.of(bytes(7))?.state, HistoryState.running);
    // An event since the question is newer than the answer.
    final late = client.viewsWait = Completer();
    final again = model.refresh();
    client.changed([handOver(give, HistoryState.done, ended: _noon)]);
    late.complete();
    await again;
    expect(model.of(bytes(7))?.state, HistoryState.done);
  });

  test('a list that could not be read is asked for again', () async {
    final client = FakeHistoryClient()
      ..fails = true
      ..all = [handOver(give, HistoryState.running)];
    final model = _model(client);
    await model.start();
    expect(model.views, isEmpty);
    client.fails = false;
    await model.start();
    expect(model.views, hasLength(1));
  });

  testWidgets('the end says what to do with the old device', (t) async {
    final (client, model) = await _devices(t);
    await hit(t, '대화 기록 넘기기');
    await hit(t, '모두 넘기기');
    const warning = '아직 전달되지 않은 글이 2개 있어요. 이 기기를 정리하면 그 글은 전달되지 않을 수 있어요.';
    HistoryView done({int unsent = 0, int lost = 0}) => handOver(
      give,
      HistoryState.done,
      ended: _noon,
      unsent: unsent,
      lost: lost,
    );
    client.changed([done(unsent: 2)]);
    await t.pumpAndSettle();
    expect(find.text(_end), findsOneWidget);
    expect(find.text(warning), findsOneWidget);
    client.changed([done()]);
    await t.pumpAndSettle();
    expect(find.text(_end), findsOneWidget);
    expect(find.textContaining('전달되지 않은'), findsNothing);
    client.changed([done(lost: 3)]);
    await t.pumpAndSettle();
    expect(find.textContaining('모두 넘겼어요'), findsNothing);
    expect(
      find.text('넘겼어요. 글 3개는 넘기지 못했어요. 이 기기를 정리하면 그 글은 사라질 수 있어요.'),
      findsOneWidget,
    );
    await hit(t, '닫기');
    // The warning is there too, where a device is cleared away.
    client.changed([done(unsent: 2)]);
    await t.pumpAndSettle();
    expect(find.text(warning), findsOneWidget);
    expect(model.busy, isFalse);
  });

  testWidgets('a screen reader hears the numbers and what a button ends', (
    t,
  ) async {
    final semantics = t.ensureSemantics();
    await _devices(t, views: [handOver(give, HistoryState.running)]);
    expect(find.bySemanticsLabel('넘기는 중, 8,214개 가운데 5,120개'), findsOneWidget);
    expect(find.bySemanticsLabel('대화 기록 넘기기 그만두기'), findsOneWidget);
    semantics.dispose();
  });

  testWidgets('a screen reader hears the warning with the end', (t) async {
    final semantics = t.ensureSemantics();
    final (client, _) = await _devices(t);
    await hit(t, '대화 기록 넘기기');
    await hit(t, '모두 넘기기');
    client.changed([
      handOver(give, HistoryState.done, ended: _noon, unsent: 2),
    ]);
    await t.pumpAndSettle();
    final said = t.getSemantics(find.text(_end));
    expect(said.label, contains(_end));
    expect(said.label, contains('아직 전달되지 않은 글이 2개 있어요.'));
    expect(said.flagsCollection.isLiveRegion, isTrue);
    semantics.dispose();
  });

  MessageView text(int n) {
    final id = Uint8List(16)
      ..[0] = n >> 8
      ..[1] = n & 255;
    return MessageView(
      key: MessageKey(
        conversation: bytes(1),
        sender: bytes(2),
        installation: bytes(3),
        id: id,
      ),
      lamport: BigInt.from(n),
      sentAtMs: BigInt.from(1700000000000 + n),
      body: 'text $n',
      outgoing: n.isEven,
      state: DeliveryState.read,
      cancelRequested: false,
      kind: MessageKind.text,
      readBy: 0,
    );
  }

  // 20: all fit in one page before. 180: read three pages up, then one page further.
  for (final (recent, pages) in [(20, 0), (180, 3)]) {
    testWidgets('older texts that come in do not move what is read, '
        'recent=$recent', (t) async {
      final f = ConversationFixture();
      await f.open();
      addTearDown(f.close);
      f.client.rows = [for (var n = 0; n < recent; n++) text(1000 + n)];
      await pumpConversation(
        t,
        ConversationScreen(model: f.model, peer: bytes(2)),
      );
      final list = find.byKey(const ValueKey('message-viewport'));
      final older = find.text('이전 메시지 더 보기');
      Future<void> more() async {
        await t.dragUntilVisible(older, list, const Offset(0, 400));
        await t.pumpAndSettle();
        await t.tap(older);
        await t.pumpAndSettle();
      }

      for (var i = 0; i < pages; i++) {
        await more();
      }
      final oldest = find.text('text 1000');
      await t.dragUntilVisible(oldest, list, const Offset(0, 300));
      await t.pumpAndSettle();
      final place = t.getTopLeft(oldest);
      f.client.rows = [
        ...f.client.rows,
        for (var n = 1000 - 512; n < 1000; n++) text(n),
      ];
      f.client.changed(2);
      await t.pumpAndSettle();
      expect(t.getTopLeft(oldest), place);

      // Up to the first text, every window goes on without a gap.
      final seen = <int>{};
      void look() {
        final window = [
          for (final row in f.model.messages) row.lamport.toInt(),
        ];
        expect(window, [
          for (var i = 0; i < window.length; i++) window.first - i,
        ]);
        seen.addAll(window);
      }

      look();
      while (f.model.hasOlder) {
        await more();
        look();
      }
      expect(seen, containsAll([for (var n = 488; n <= 1000; n++) n]));
      expect(t.takeException(), isNull);
    });
  }

  final every = [
    for (final role in HistoryRole.values)
      for (final state in HistoryState.values)
        for (final lost in [0, 1234])
          handOver(
            role,
            state,
            lost: lost,
            count: 1234567,
            total: 7654321,
            ended: _noon,
            unsent: 1234,
          ),
  ];
  for (final (width, height, scale) in [
    (320.0, 568.0, 2.0),
    (1600.0, 700.0, 2.0),
    (320.0, 568.0, 1.0),
  ]) {
    testWidgets('large text fits, $width x $height at $scale', (t) async {
      t.view
        ..devicePixelRatio = 1
        ..physicalSize = Size(width, height);
      addTearDown(t.view.reset);
      final (client, model) = await _devices(t, scale: scale);
      for (final view in every) {
        client.changed([view]);
        await t.pumpAndSettle();
      }
      client.changed([]);
      await t.pumpAndSettle();
      await hit(t, '대화 기록 넘기기');
      expect(find.text(_question), findsOneWidget);
      for (final label in ['나중에', '모두 넘기기']) {
        await t.ensureVisible(find.text(label));
        final box = t.getRect(find.text(label));
        expect(box.left >= 0 && box.right <= width, isTrue, reason: label);
      }
      await hit(t, '모두 넘기기');
      for (final view in every) {
        client.changed([view]);
        await t.pumpAndSettle();
        expect(find.text('닫기'), findsOneWidget);
      }

      // The list of conversations, with every other line above it.
      client.changed([]);
      final accounts = AccountModel(ActiveAccountClient([contact(2)]));
      await accounts.open();
      final core = FakeNetworkClient();
      model.linkedAsNew();
      await t.pumpWidget(const SizedBox());
      await t.pumpWidget(
        testApp(
          HomeScreen(
            core: core,
            network: core,
            account: accounts,
            messages: FakeMessageClient(),
            history: model,
            onOpenConversation: (_) {},
          ),
          scale: scale,
        ),
      );
      await t.pumpAndSettle();
      expect(find.text(_hint), findsOneWidget);
      for (final view in every) {
        client.changed([view]);
        await t.pumpAndSettle();
      }
      await t.pumpWidget(const SizedBox());
      accounts.dispose();
    });
  }
}

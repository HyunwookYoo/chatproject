import 'dart:async';

import 'package:chat_app/account/screens/contact_preview_screen.dart';
import 'package:chat_app/group/group_client.dart';
import 'package:chat_app/group/group_screen.dart';
import 'package:chat_app/message/message_bridge.dart';
import 'package:chat_app/message/screens/conversation_screen.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as rust;
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/conversation_fixture.dart' show pumpConversation;
import 'support/fake_group_client.dart';
import 'support/fake_message_client.dart' show bytes;

void main() {
  late GroupFixture f;
  setUp(() {
    f = GroupFixture();
  });
  tearDown(() => f.close());

  Future<void> show(WidgetTester t, {double scale = 1}) => pumpConversation(
    t,
    GroupScreen(messages: f.model, group: f.group),
    scale: scale,
  );
  const connecting = '그룹에 연결하는 중이에요. 멤버가 켜지면 이어져요';
  const waiting = '참여를 기다리는 중';

  testWidgets('an empty group says nobody joined yet', (t) async {
    await f.open();
    f.groups.view = groupNow(members: [member(me, '현우', owner: true)]);
    await show(t);
    expect(find.text('아직 참여한 사람이 없어요'), findsOneWidget);
    expect(find.byType(TextField), findsOneWidget);
    f.becomes(
      groupNow(
        members: [member(me, '현우', owner: true)],
        former: [former(2, '민수닉')],
      ),
    );
    await t.pumpAndSettle();
    expect(find.text('아직 참여한 사람이 없어요'), findsNothing);
  });

  testWidgets('a joining group can be cancelled', (t) async {
    await f.open();
    f.groups.view = groupNow(phase: GroupPhase.joining, members: []);
    await show(t);
    expect(find.text(waiting), findsOneWidget);
    expect(find.text(connecting), findsNothing);
    expect(find.byType(TextField), findsNothing);
    await t.tap(find.text('취소'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['leave']);
  });

  testWidgets('a new device that waits says so', (t) async {
    await f.open();
    f.groups.view = groupNow(
      title: '',
      phase: GroupPhase.joining,
      connecting: true,
      members: [],
    );
    await show(t);
    expect(find.text(connecting), findsOneWidget);
    expect(find.text(waiting), findsNothing);
    expect(find.text('취소'), findsNothing);
    expect(find.text('그룹'), findsOneWidget, reason: 'the title is not blank');
    // Whoever lost the old device can still go.
    await t.tap(find.byTooltip('그룹 정보'));
    await t.pumpAndSettle();
    await t.tap(find.text('그룹 나가기'));
    await t.pumpAndSettle();
    expect(find.text('그룹에서 나갈까요?'), findsOneWidget);
    await t.tap(find.text('나가기'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['leave']);
  });

  testWidgets('messages show the sender and 읽음 N', (t) async {
    await f.open();
    f.client.rows = [
      groupMessage(1, body: '9시에 봐요', readBy: 3),
      groupMessage(2, sender: me, body: '네!', readBy: 2),
      groupMessage(3, sender: me, body: '좋아요'),
      groupMessage(4, sender: me, body: '곧', state: DeliveryState.queued),
    ];
    await show(t);
    expect(find.text(isolatedName('민수')), findsOneWidget);
    expect(find.text('나'), findsNWidgets(3));
    expect(find.text('읽음 2'), findsOneWidget);
    expect(find.textContaining('읽음'), findsOneWidget);
    expect(find.text('보냄'), findsOneWidget);
    expect(find.text('보내기 대기'), findsOneWidget);
    expect(find.text('전달됨'), findsNothing);
    expect(find.text('전송 취소'), findsNothing);
  });

  testWidgets('change lines and the start line are centered lines', (t) async {
    await f.open();
    f.client.rows = [
      groupMessage(1, sender: me, body: '현우', kind: MessageKind.start),
      groupMessage(2, sender: 3, body: '지영닉', kind: MessageKind.joined),
      groupMessage(3, sender: 4, body: '지영', kind: MessageKind.joined),
      groupMessage(4, sender: 3, body: '지영닉', kind: MessageKind.left),
      groupMessage(5, sender: 4, body: '지영', kind: MessageKind.removed),
      groupMessage(6, body: '일요일', kind: MessageKind.renamed),
      groupMessage(7, sender: me, body: '', kind: MessageKind.gap),
      groupMessage(8, sender: me, body: '현우', kind: MessageKind.left),
      groupMessage(9, sender: me, body: '현우', kind: MessageKind.removed),
      groupMessage(10, sender: me, body: '현우', kind: MessageKind.joined),
    ];
    await show(t);
    final name = isolatedName('지영');
    for (final line in [
      '참여하기 전의 대화는 볼 수 없어요',
      '$name님이 참여했어요',
      '연락처에 없는 $name님이 참여했어요',
      '$name님이 그룹에서 나갔어요',
      '연락처에 없는 $name님을 그룹에서 내보냈어요',
      '그룹 이름이 바뀌었어요: ${isolatedName('일요일')}',
      '연결이 오래 끊겨 일부 메시지를 받지 못했어요',
      '내가 그룹에서 나갔어요',
      '방장이 나를 그룹에서 내보냈어요',
      '내가 그룹에 참여했어요',
    ]) {
      expect(find.text(line), findsOneWidget, reason: line);
      expect(t.getCenter(find.text(line)).dx, closeTo(400, 1), reason: line);
    }
  });

  testWidgets('a stranger using a contacts name is told apart', (t) async {
    await f.open();
    f.groups.view = groupNow(
      members: [
        member(me, '현우'),
        member(3, '지영', contact: true),
        member(4, '지영'),
      ],
      former: [former(5, '보라')],
    );
    f.client.rows = [
      groupMessage(1, sender: 3),
      groupMessage(2, sender: 4),
      groupMessage(3, sender: 5),
    ];
    await show(t);
    expect(find.text(isolatedName('지영')), findsOneWidget);
    expect(find.text('${isolatedName('지영')} · 연락처 아님'), findsOneWidget);
    expect(find.text('${isolatedName('보라')} · 연락처 아님'), findsOneWidget);
    // The contact is deleted: from now on it is a stranger with the name it chose.
    final views = f.groups.views;
    f.contacts([groupContact(2, '민수')]);
    await t.pumpAndSettle();
    expect(find.text('${isolatedName('지영')} · 연락처 아님'), findsNWidgets(2));
    expect(f.groups.views, views + 1);
    // An account event that changes no contact reads nothing.
    f.contacts([groupContact(2, '민수')]);
    await t.pumpAndSettle();
    expect(f.groups.views, views + 1);
  });

  for (final phase in [GroupPhase.leaving, GroupPhase.left]) {
    testWidgets('a left group is read only: $phase', (t) async {
      await f.open();
      f.groups.view = groupNow(
        phase: phase,
        members: [],
        former: [former(2, '민수닉')],
      );
      f.client.rows = [groupMessage(1, body: '9시에 봐요')];
      await show(t);
      expect(find.text('9시에 봐요'), findsOneWidget);
      expect(find.byType(TextField), findsNothing);
      expect(find.text('보내기'), findsNothing);
      expect(find.text('나간 그룹이에요. 지난 대화만 볼 수 있어요.'), findsOneWidget);
      expect(find.byTooltip('그룹 정보'), findsNothing);
    });
  }

  testWidgets('an event changes the screen and nothing blinks meanwhile', (
    t,
  ) async {
    await f.open();
    f.client.rows = [groupMessage(1, body: '9시에 봐요')];
    await show(t);
    final views = f.groups.views;
    final held = f.groups.pending = Completer<GroupView>();
    f.client
      ..changed(5)
      ..changed(6)
      ..changed(7);
    await t.pump();
    expect(f.groups.views, views + 1, reason: 'never two at once');
    expect(find.text(isolatedName('주말 등산')), findsOneWidget);
    expect(find.text('9시에 봐요'), findsOneWidget);
    expect(find.byType(TextField), findsOneWidget);
    f.groups
      ..pending = null
      ..view = groupNow(title: '일요일');
    held.complete(groupNow());
    await t.pumpAndSettle();
    expect(find.text(isolatedName('일요일')), findsOneWidget);
    expect(f.groups.views, views + 2, reason: 'once more for all of them');
  });

  testWidgets('a failed text stays and goes again under the same id', (
    t,
  ) async {
    await f.open();
    await show(t);
    f.groups.failure = rust.ErrorCode.storageFull;
    await t.enterText(find.byType(TextField), '9시에 봐요');
    await t.tap(find.text('보내기'));
    await t.pumpAndSettle();
    expect(find.textContaining('저장 공간이 부족해요'), findsOneWidget);
    expect(find.textContaining('private'), findsNothing);
    f.groups.failure = null;
    await t.tap(find.text('보내기'));
    await t.pumpAndSettle();
    expect(f.groups.sent.map((text) => text.body), ['9시에 봐요', '9시에 봐요']);
    expect(f.groups.sent[0].id, f.groups.sent[1].id);
    expect(f.groups.sent[0].id.split(','), hasLength(16));
    expect(
      t.widget<TextField>(find.byType(TextField)).controller!.text,
      isEmpty,
    );
  });

  testWidgets('a text that the group does not take shows why, or an error', (
    t,
  ) async {
    await f.open();
    await show(t);
    f.groups.failure = rust.ErrorCode.notAvailable;
    await t.enterText(find.byType(TextField), '9시에 봐요');
    await t.tap(find.text('보내기'));
    await t.pumpAndSettle();
    expect(find.textContaining('다시 시도해 주세요'), findsOneWidget);
    expect(
      t.widget<TextField>(find.byType(TextField)).controller!.text,
      '9시에 봐요',
    );
    // The person was removed and this device had not shown it yet.
    f.groups.before = () =>
        f.groups.view = groupNow(phase: GroupPhase.leaving, members: []);
    await t.tap(find.text('보내기'));
    await t.pumpAndSettle();
    expect(find.textContaining('다시 시도해 주세요'), findsNothing);
    expect(find.textContaining('나간 그룹이에요'), findsOneWidget);
  });

  testWidgets('the group is read up to the newest row on the screen', (
    t,
  ) async {
    await f.open();
    f.client.rows = [
      for (var i = 1; i <= 60; i++) groupMessage(i, body: 'text $i'),
    ];
    await show(t);
    expect(f.groups.reads, [60]);
    expect(f.client.reads, isEmpty, reason: 'that is for 1:1 chats');
    // Nothing is read while the app is not in front.
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    f.client.rows.add(groupMessage(61, body: 'text 61'));
    f.client.changed(2);
    await t.pumpAndSettle();
    expect(f.groups.reads, [60]);
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await t.pumpAndSettle();
    expect(f.groups.reads, [60, 61]);
    // A row further down than the screen shows does not count.
    await t.drag(
      find.byKey(const ValueKey('message-viewport')),
      const Offset(0, 1500),
    );
    await t.pumpAndSettle();
    f.groups.reads.clear();
    f.client.rows.add(groupMessage(62, body: 'text 62'));
    f.client.changed(3);
    await t.pumpAndSettle();
    expect(find.text('text 62'), findsNothing);
    expect(f.groups.reads, isNot(contains(62)));
  });

  testWidgets('a locked account shows nothing of the group', (t) async {
    await f.open();
    f.client.rows = [groupMessage(1, body: '9시에 봐요')];
    await show(t);
    f.contacts([], phase: a.AccountPhase.locked);
    await t.pumpAndSettle();
    expect(find.text('9시에 봐요'), findsNothing);
    expect(find.text(isolatedName('주말 등산')), findsNothing);
    expect(find.text('계정을 열면 대화를 볼 수 있어요.'), findsOneWidget);
  });

  testWidgets('a group that cannot be read says so and can be read again', (
    t,
  ) async {
    await f.open();
    f.groups.viewFailure = rust.ErrorCode.storageLocked;
    await show(t);
    expect(find.text('기기의 잠금을 해제한 뒤 다시 시도해 주세요.'), findsOneWidget);
    f.groups.viewFailure = null;
    await t.tap(find.text('다시 불러오기'));
    await t.pumpAndSettle();
    expect(find.text(isolatedName('주말 등산')), findsOneWidget);
  });

  testWidgets('a long chat builds only the rows near the screen and reads the '
      'group once', (t) async {
    await f.open();
    f.client.rows = [
      for (var i = 1; i <= 3000; i++) groupMessage(i, body: 'text $i'),
    ];
    f.groups.view = groupNow(
      members: [
        member(me, '현우'),
        for (var i = 20; i < 69; i++) member(i, 'Member $i'),
      ],
    );
    await show(t);
    final views = f.groups.views;
    await t.drag(
      find.byKey(const ValueKey('message-viewport')),
      const Offset(0, 2000),
    );
    await t.pumpAndSettle();
    expect(find.textContaining('text ').evaluate().length, lessThan(30));
    expect(f.groups.views, views);
    expect(t.takeException(), isNull);
  });

  testWidgets('a screen reader hears who said what, from top to bottom', (
    t,
  ) async {
    await f.open();
    final semantics = t.ensureSemantics();
    f.client.rows = [
      groupMessage(1, sender: 3, body: '지영닉', kind: MessageKind.joined),
      groupMessage(2, body: '9시에 봐요'),
      groupMessage(3, sender: me, body: '네!', readBy: 2),
    ];
    await show(t);
    final heard = t.semantics
        .simulatedAccessibilityTraversal()
        .map((node) => node.label.replaceAll('\n', ' '))
        .where((label) => label.isNotEmpty)
        .toList();
    int at(String start) =>
        heard.indexWhere((label) => label.startsWith(start));
    final order = [
      at('그룹 ${isolatedName('주말 등산')}, 멤버 2명'),
      at('${isolatedName('지영')}님이 참여했어요'),
      at('${isolatedName('민수')} 9시에 봐요'),
      at('나 네!'),
      at('메시지 입력'),
      at('보내기'),
    ];
    expect(order, isNot(contains(-1)), reason: '$heard');
    expect(order, [...order]..sort());
    expect(heard[order[3]], endsWith('읽음 2'));
    semantics.dispose();
  });

  for (final scale in [1.0, 2.0]) {
    for (final person in [true, false]) {
      testWidgets('a low window with a keyboard fits, person=$person at '
          '$scale', (t) async {
        await f.open();
        t.view.physicalSize = const Size(800, 360);
        t.view.devicePixelRatio = 1;
        t.view.viewInsets = const FakeViewPadding(bottom: 180);
        addTearDown(t.view.reset);
        f.groups.view = groupNow(members: [member(me, '현우', owner: true)]);
        await pumpConversation(
          t,
          person
              ? ConversationScreen(model: f.model, peer: bytes(2))
              : GroupScreen(messages: f.model, group: f.group),
          scale: scale,
        );
        expect(t.takeException(), isNull);
        expect(find.text('보내기').hitTestable(), findsOneWidget);
        await t.enterText(find.byType(TextField), '글');
        await t.pumpAndSettle();
        expect(t.takeException(), isNull);
        expect(find.text('글').hitTestable(), findsOneWidget);
        f.client.rows = [for (var i = 1; i < 60; i++) groupMessage(i)];
        await f.model.reload();
        await f.model.loadOlder();
        await t.pumpAndSettle();
        expect(find.text('최신 메시지로 이동'), findsOneWidget);
        expect(t.takeException(), isNull);
      });
    }
  }

  testWidgets('200 percent text fits a small phone', (t) async {
    await f.open();
    t.view.physicalSize = const Size(360, 640);
    t.view.devicePixelRatio = 1;
    addTearDown(t.view.reset);
    f.groups.view = groupNow(
      title: '주말마다 함께하는 아주 긴 이름의 등산 모임',
      connecting: true,
    );
    f.client.rows = [
      groupMessage(1, sender: 4, body: '지영', kind: MessageKind.joined),
      groupMessage(2, sender: 4, body: '9시에 봐요'),
    ];
    await show(t, scale: 2);
    expect(t.takeException(), isNull);
    expect(find.text(' (2)').hitTestable(), findsOneWidget);
  });
}

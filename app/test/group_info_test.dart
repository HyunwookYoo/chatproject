import 'package:chat_app/account/screens/contact_preview_screen.dart';
import 'package:chat_app/group/group_client.dart';
import 'package:chat_app/group/group_info_screen.dart';
import 'package:chat_app/message/message_bridge.dart';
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

  Future<void> show(WidgetTester t, {GroupView? view, double scale = 1}) async {
    if (view != null) f.groups.view = view;
    await pumpConversation(t, GroupInfoScreen(group: f.group), scale: scale);
  }

  FilledButton button(WidgetTester t, String label) =>
      t.widget<FilledButton>(find.widgetWithText(FilledButton, label));
  final owned = [
    member(4, '지영'),
    member(3, '지영닉', contact: true),
    member(me, '현우', owner: true),
  ];

  testWidgets('a member who is no contact is marked', (t) async {
    await f.open();
    await show(t, view: groupNow(members: owned));
    expect(find.text('${isolatedName('현우')} (나) · 방장'), findsOneWidget);
    // Two people of one name: only the stranger has the mark.
    expect(find.text(isolatedName('지영')), findsOneWidget);
    expect(find.text('${isolatedName('지영')} · 연락처 아님'), findsOneWidget);
    expect(find.text('그룹 안에서만 대화할 수 있어요'), findsOneWidget);
  });

  testWidgets('a contact without a name goes by its name in the group', (
    t,
  ) async {
    await f.open();
    f.contacts([groupContact(3, ' ')]);
    await show(t, view: groupNow(members: owned));
    expect(find.text(isolatedName('지영닉')), findsOneWidget);
  });

  testWidgets('only the owner sees remove and rename', (t) async {
    await f.open();
    await show(t);
    expect(find.byIcon(Icons.person_remove_outlined), findsNothing);
    expect(find.text('수정'), findsNothing);
    f.becomes(groupNow(members: owned));
    await t.pumpAndSettle();
    expect(
      find.byIcon(Icons.person_remove_outlined),
      findsNWidgets(2),
      reason: 'everyone but the owner',
    );
    expect(find.text('수정'), findsOneWidget);
  });

  testWidgets('the owner removes somebody after a question', (t) async {
    await f.open();
    await show(t, view: groupNow(members: owned));
    final remove = find.byTooltip('${isolatedName('지영')} 내보내기').first;
    await t.tap(remove);
    await t.pumpAndSettle();
    expect(find.text('${isolatedName('지영')}님을 내보낼까요?'), findsOneWidget);
    await t.tap(find.text('돌아가기'));
    await t.pumpAndSettle();
    expect(f.groups.calls, isEmpty);
    await t.tap(remove);
    await t.pumpAndSettle();
    await t.tap(find.text('내보내기'));
    await t.pumpAndSettle();
    expect(f.groups.calls.single, startsWith('remove:'));
  });

  testWidgets('a rename that fails keeps the text', (t) async {
    await f.open();
    await show(t, view: groupNow(members: owned));
    await t.tap(find.text('수정'));
    await t.pumpAndSettle();
    await t.enterText(find.byType(TextField), '일요일 등산');
    await t.pump();
    f.groups.failure = rust.ErrorCode.accountRestricted;
    await t.tap(find.text('바꾸기'));
    await t.pumpAndSettle();
    expect(
      find.descendant(
        of: find.byType(AlertDialog),
        matching: find.textContaining('방장만 할 수 있어요'),
      ),
      findsOneWidget,
    );
    f.groups.failure = null;
    await t.tap(find.text('바꾸기'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['rename:일요일 등산', 'rename:일요일 등산']);
    expect(find.byType(AlertDialog), findsNothing);
  });

  testWidgets('only remove and rename speak of the owner', (t) async {
    await f.open();
    await show(t, view: groupNow(members: owned));
    f.groups.failure = rust.ErrorCode.accountRestricted;
    final owner = find.textContaining('방장만 할 수 있어요');
    for (final (call, speaks) in [
      (() => f.group.remove(bytes(4)), true),
      (() => f.group.invite([bytes(2)]), false),
      (() => f.group.rename('일요일 등산'), true),
      (f.group.leave, false),
    ]) {
      expect(await call(), isFalse);
      await t.pumpAndSettle();
      expect(owner, speaks ? findsOneWidget : findsNothing);
      expect(find.textContaining('계정과 기기 상태를 확인'), findsOneWidget);
    }
  });

  testWidgets('a full group cannot invite', (t) async {
    await f.open();
    await show(t);
    expect(button(t, '초대하기').enabled, isTrue);
    f.becomes(groupNow(full: true));
    await t.pumpAndSettle();
    expect(button(t, '초대하기').enabled, isFalse);
    expect(find.textContaining('가득 찼어요'), findsOneWidget);
  });

  testWidgets('any member invites contacts', (t) async {
    await f.open();
    await show(t, view: groupNow(invited: [3]));
    await t.tap(find.text('초대하기'));
    await t.pumpAndSettle();
    expect(find.text('상대 앱이 최신이 아니면 초대가 보이지 않아요'), findsOneWidget);
    expect(find.text('이미 멤버예요'), findsOneWidget);
    expect(find.text('초대 보냄'), findsOneWidget);
    expect(button(t, '초대하기').enabled, isFalse);
    await t.tap(find.text(isolatedName('지영')));
    await t.pump();
    f.groups.failure = rust.ErrorCode.contactRequired;
    await t.tap(find.widgetWithText(FilledButton, '초대하기'));
    await t.pumpAndSettle();
    expect(find.textContaining('먼저 연락처에 추가해 주세요'), findsOneWidget);
    f.groups.failure = null;
    await t.tap(find.widgetWithText(FilledButton, '초대하기'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['invite:3', 'invite:3']);
    expect(find.text('그룹 정보'), findsOneWidget);
  });

  testWidgets('open invites have names, also of a deleted contact', (t) async {
    await f.open();
    await show(t);
    // An invite that ended sends no event, so opening this screen reads again.
    expect(f.groups.views, 2);
    f.becomes(groupNow(invited: [3, 7]));
    await t.pumpAndSettle();
    expect(find.text('초대 보냄: ${isolatedName('지영')}'), findsOneWidget);
    expect(find.text('초대 보냄: 삭제한 연락처'), findsOneWidget);
  });

  testWidgets('the owner is warned before leaving', (t) async {
    await f.open();
    await show(t, view: groupNow(members: owned));
    await t.tap(find.text('그룹 나가기'));
    await t.pumpAndSettle();
    expect(
      find.textContaining('아무도 멤버를 내보내거나 그룹 이름을 바꿀 수 없어요'),
      findsOneWidget,
    );
    expect(f.groups.calls, isEmpty);
    await t.tap(find.text('나가기'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['leave']);
  });

  testWidgets('a member leaves without the warning for the owner', (t) async {
    await f.open();
    await show(t);
    await t.tap(find.text('그룹 나가기'));
    await t.pumpAndSettle();
    expect(find.textContaining('방장'), findsOneWidget, reason: 'the list');
    expect(find.textContaining('내 모든 기기에서 나가고'), findsOneWidget);
  });

  testWidgets('what is not possible any more is no error if the group shows '
      'it', (t) async {
    await f.open();
    await show(t, view: groupNow(members: owned));
    f.groups
      ..failure = rust.ErrorCode.notAvailable
      ..before = () =>
          f.groups.view = groupNow(members: [member(me, '현우', owner: true)]);
    Future<void> remove() async {
      await t.tap(find.byIcon(Icons.person_remove_outlined).first);
      await t.pumpAndSettle();
      await t.tap(find.text('내보내기'));
      await t.pumpAndSettle();
    }

    await remove();
    expect(find.byIcon(Icons.person_remove_outlined), findsNothing);
    expect(find.textContaining('지금은 할 수 없어요'), findsNothing);
    f.groups.before = null;
    f.becomes(groupNow(members: owned));
    await t.pumpAndSettle();
    await remove();
    expect(find.textContaining('지금은 할 수 없어요'), findsOneWidget);
  });

  testWidgets('a removed person sees that it is over', (t) async {
    await f.open();
    await show(t);
    f.becomes(groupNow(phase: GroupPhase.leaving, members: []));
    await t.pumpAndSettle();
    expect(find.text('나간 그룹이에요.'), findsOneWidget);
    expect(find.text('그룹 나가기'), findsNothing);
  });

  testWidgets('50 members scroll and only those in view are built', (t) async {
    await f.open();
    await show(
      t,
      view: groupNow(
        members: [
          member(me, '현우', owner: true),
          for (var i = 20; i < 69; i++) member(i, 'Member $i'),
        ],
      ),
    );
    expect(find.byType(ListTile).evaluate().length, lessThan(20));
    await t.scrollUntilVisible(
      find.textContaining('Member 68'),
      400,
      scrollable: find.byType(Scrollable).first,
    );
    expect(t.takeException(), isNull);
  });

  testWidgets('200 percent text fits a small phone', (t) async {
    await f.open();
    t.view.physicalSize = const Size(360, 640);
    t.view.devicePixelRatio = 1;
    addTearDown(t.view.reset);
    await show(t, view: groupNow(members: owned, full: true), scale: 2);
    expect(t.takeException(), isNull);
    await t.tap(find.text('수정'));
    await t.pumpAndSettle();
    expect(t.takeException(), isNull);
  });
}

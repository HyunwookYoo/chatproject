import 'package:chat_app/account/screens/contact_preview_screen.dart';
import 'package:chat_app/group/new_group_screen.dart';
import 'package:chat_app/message/screens/message_presentation.dart';
import 'package:chat_app/src/rust/api/chat.dart' as rust;
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/conversation_fixture.dart' show pumpConversation;
import 'support/fake_group_client.dart';

void main() {
  late GroupFixture f;
  List<int>? created;
  setUp(() {
    f = GroupFixture();
    created = null;
  });
  tearDown(() => f.close());

  Finder field(String label) => find.widgetWithText(TextField, label);
  String text(WidgetTester t, String label) =>
      t.widget<TextField>(field(label)).controller!.text;
  bool on(WidgetTester t, String label) =>
      t.widget<FilledButton>(find.widgetWithText(FilledButton, label)).enabled;
  Future<void> show(WidgetTester t, {double scale = 1}) => pumpConversation(
    t,
    NewGroupScreen(
      groups: f.groups,
      account: f.accounts,
      onCreated: (group) => created = group,
    ),
    scale: scale,
  );

  testWidgets('new group needs a name, my name and shows contacts', (t) async {
    await f.open();
    await show(t);
    expect(find.text(isolatedName('민수')), findsOneWidget);
    expect(find.text(isolatedName('지영')), findsOneWidget);
    expect(find.text('상대 앱이 최신이 아니면 초대가 보이지 않아요'), findsOneWidget);
    expect(on(t, '만들기'), isFalse);
    await t.enterText(field('그룹 이름'), '주말 등산');
    await t.pump();
    expect(on(t, '만들기'), isFalse);
    await t.enterText(field('내 이름'), '   ');
    await t.pump();
    expect(on(t, '만들기'), isFalse);
    await t.enterText(field('내 이름'), '현우');
    await t.pump();
    await t.tap(find.text(isolatedName('지영')));
    await t.pump();
    await t.tap(find.text('만들기'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['create:주말 등산:현우:3']);
    expect(created, List.filled(32, 1));
  });

  testWidgets('a contact without a name is 이름 없음 here and in its chat', (
    t,
  ) async {
    await f.open();
    f.contacts([groupContact(2, '민수'), groupContact(3, '')]);
    await show(t);
    expect(find.text('이름 없음'), findsOneWidget);
    expect(peerLabel(f.model, List.filled(32, 3)), '이름 없음');
    expect(peerLabel(f.model, List.filled(32, 2)), isolatedName('민수'));
    // Somebody who is no contact.
    expect(peerLabel(f.model, List.filled(32, 4)), '상대 04040404');
  });

  testWidgets('two quick taps make one group', (t) async {
    await f.open();
    await show(t);
    await t.enterText(field('그룹 이름'), '주말 등산');
    await t.enterText(field('내 이름'), '현우');
    await t.pump();
    final create = t
        .widget<FilledButton>(find.widgetWithText(FilledButton, '만들기'))
        .onPressed!;
    create();
    create();
    await t.pumpAndSettle();
    expect(f.groups.calls, hasLength(1));
  });

  testWidgets('Korean names stop at 128 and 64 bytes', (t) async {
    await f.open();
    await show(t);
    // One syllable has 3 bytes.
    for (final (label, most) in [('그룹 이름', 42), ('내 이름', 21)]) {
      await t.enterText(field(label), '가' * (most + 1));
      expect(text(t, label), '가' * most);
      await t.enterText(field(label), '${'가' * (most - 1)}a👨‍👩‍👧‍👦');
      expect(text(t, label), '${'가' * (most - 1)}a', reason: 'no half emoji');
    }
  });

  testWidgets(
    'a syllable that does not fit any more is not taken',
    (t) async {
      await f.open();
      await show(t);
      final full = '가' * 21;
      await t.enterText(field('내 이름'), full);
      t.testTextInput.updateEditingValue(
        TextEditingValue(
          text: '$fullㄴ',
          selection: const TextSelection.collapsed(offset: 22),
          composing: const TextRange(start: 21, end: 22),
        ),
      );
      await t.pump();
      expect(text(t, '내 이름'), full);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );

  testWidgets('what the core refuses in a name is cut out', (t) async {
    await f.open();
    await show(t);
    await t.enterText(
      field('그룹 이름'),
      '\u202e주말\n\t\u2028 \u2066등\u2069산\u0085\u200e\u200f',
    );
    expect(text(t, '그룹 이름'), '주말 등산\u200e\u200f');
  });

  testWidgets('an error says what to do and keeps what was typed', (t) async {
    await f.open();
    f.groups.failure = rust.ErrorCode.notAvailable;
    f.contacts([groupContact(2, '민수')], published: false);
    await show(t);
    await t.enterText(field('그룹 이름'), '주말 등산');
    await t.enterText(field('내 이름'), '현우');
    await t.pump();
    await t.tap(find.text('만들기'));
    await t.pumpAndSettle();
    expect(find.textContaining('아직 공개되지 않아'), findsOneWidget);
    f.groups.failure = rust.ErrorCode.accountRestricted;
    await t.tap(find.text('만들기'));
    await t.pumpAndSettle();
    expect(find.textContaining('계정과 기기 상태를 확인'), findsOneWidget);
    expect(find.textContaining('방장'), findsNothing);
    expect(text(t, '그룹 이름'), '주말 등산');
    expect(on(t, '만들기'), isTrue);
    expect(created, isNull);
  });

  testWidgets('200 percent text fits a small phone', (t) async {
    await f.open();
    t.view.physicalSize = const Size(360, 640);
    t.view.devicePixelRatio = 1;
    addTearDown(t.view.reset);
    await show(t, scale: 2);
    expect(t.takeException(), isNull);
    expect(find.text('만들기').hitTestable(), findsOneWidget);
  });
}

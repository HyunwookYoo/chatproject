import 'package:chat_app/account/screens/contact_preview_screen.dart';
import 'package:chat_app/group/group_client.dart';
import 'package:chat_app/group/invite_card.dart';
import 'package:chat_app/message/message_bridge.dart';
import 'package:chat_app/message/screens/conversation_screen.dart';
import 'package:chat_app/src/rust/api/chat.dart' as rust;
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/conversation_fixture.dart' show pumpConversation;
import 'support/fake_group_client.dart';
import 'support/fake_message_client.dart';

void main() {
  late GroupFixture f;
  List<int>? opened;
  setUp(() {
    f = GroupFixture();
    opened = null;
    f.client.rows = [groupMessage(1, body: '주말 등산', kind: MessageKind.invite)];
  });
  tearDown(() => f.close());

  Future<void> show(WidgetTester t, {double scale = 1}) => pumpConversation(
    t,
    ConversationScreen(
      model: f.model,
      peer: bytes(2),
      onOpenGroup: (group) => opened = group,
    ),
    scale: scale,
  );
  Finder name() => find.widgetWithText(TextField, '그룹에서 쓸 이름');
  Iterable<String> texts(WidgetTester t) =>
      t.widgetList<Text>(find.byType(Text)).map((text) => text.data ?? '');

  testWidgets('the card shows inviter, title, names and count', (t) async {
    await f.open();
    await show(t);
    expect(find.text('${isolatedName('민수')}님이 그룹에 초대했어요'), findsOneWidget);
    expect(find.text('${isolatedName('주말 등산')} · 4명'), findsOneWidget);
    expect(
      find.text(['민수', '지영', '현우', '보라'].map(isolatedName).join(', ')),
      findsOneWidget,
    );
    expect(
      find.text('참여하면 멤버와 직접 연결돼요. 멤버는 내 IP 주소와 켜져 있는 때를 알 수 있어요'),
      findsOneWidget,
    );
    for (final text in texts(t)) {
      expect(text, isNot(anyOf(contains('0202'), contains('2,2'))));
    }
  });

  testWidgets('an invite without a title never shows the text of its row', (
    t,
  ) async {
    await f.open();
    f.groups.card = inviteCard(title: '');
    f.client.rows = [groupMessage(1, body: '주말 등산', kind: MessageKind.invite)];
    await show(t);
    expect(find.text('${isolatedName('민수')}님이 그룹에 초대했어요'), findsOneWidget);
    expect(find.text('그룹 · 4명'), findsOneWidget);
    expect(find.textContaining('주말 등산'), findsNothing);
  });

  testWidgets('joining needs a name and opens the group', (t) async {
    await f.open();
    await show(t);
    final join = find.widgetWithText(FilledButton, '참여');
    expect(t.widget<FilledButton>(join).enabled, isFalse);
    await t.enterText(name(), '철수');
    await t.pump();
    await t.ensureVisible(join);
    await t.tap(join);
    await t.pumpAndSettle();
    expect(f.groups.calls, ['join:철수']);
    expect(opened, f.groups.card.group);
  });

  testWidgets('two quick taps answer once', (t) async {
    await f.open();
    await show(t);
    await t.enterText(name(), '철수');
    await t.pump();
    final join = t
        .widget<FilledButton>(find.widgetWithText(FilledButton, '참여'))
        .onPressed!;
    final decline = t
        .widget<TextButton>(find.widgetWithText(TextButton, '거절'))
        .onPressed!;
    join();
    join();
    decline();
    await t.pumpAndSettle();
    expect(f.groups.calls, ['join:철수']);
  });

  testWidgets('declining changes only the card', (t) async {
    await f.open();
    await show(t);
    f.groups.before = () =>
        f.groups.card = inviteCard(state: InviteState.declined);
    await t.tap(find.text('거절'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['decline']);
    expect(find.text('참여'), findsNothing);
    expect(find.textContaining('거절했거나 그만둔 초대예요'), findsOneWidget);
  });

  testWidgets('a card of somebody who is no contact can only be declined', (
    t,
  ) async {
    await f.open();
    await show(t);
    await t.enterText(name(), '철수');
    await t.pump();
    const missing = '초대한 사람이 연락처에 없어서 참여할 수 없어요';
    expect(find.text(missing), findsNothing);
    f.contacts([groupContact(3, '지영')]);
    await t.pumpAndSettle();
    expect(find.text(missing), findsOneWidget);
    expect(find.text('참여'), findsNothing);
    // Back in the contacts, the card is as it was.
    f.contacts([groupContact(2, '민수'), groupContact(3, '지영')]);
    await t.pumpAndSettle();
    expect(find.text(missing), findsNothing);
    expect(t.widget<TextField>(name()).controller!.text, '철수');
    expect(
      t.widget<FilledButton>(find.widgetWithText(FilledButton, '참여')).enabled,
      isTrue,
    );
    f.contacts([]);
    await t.pumpAndSettle();
    f.groups.before = () =>
        f.groups.card = inviteCard(state: InviteState.declined);
    await t.ensureVisible(find.text('거절'));
    await t.tap(find.text('거절'));
    await t.pumpAndSettle();
    expect(f.groups.calls, ['decline']);
    expect(find.text(missing), findsNothing);
  });

  testWidgets('only an open invite to me asks for the contact', (t) async {
    await f.open();
    f.contacts([]);
    const missing = '초대한 사람이 연락처에 없어서 참여할 수 없어요';
    for (final state in InviteState.values) {
      f.groups.card = inviteCard(state: state);
      await show(t);
      expect(
        find.text(missing),
        state == InviteState.open ? findsOneWidget : findsNothing,
        reason: '$state',
      );
      await t.pumpWidget(const SizedBox());
    }
    f.client.rows = [groupMessage(1, sender: me, kind: MessageKind.invite)];
    f.groups.card = inviteCard();
    await show(t);
    expect(find.text('아직 답을 기다리고 있어요'), findsOneWidget);
    expect(find.text(missing), findsNothing);
  });

  testWidgets('an expired card has no join button', (t) async {
    await f.open();
    f.groups.card = inviteCard(state: InviteState.expired);
    await show(t);
    expect(find.text('참여'), findsNothing);
    expect(find.text('거절'), findsNothing);
    expect(find.textContaining('만료된 초대예요'), findsOneWidget);
  });

  testWidgets('a card expires on the screen without an event', (t) async {
    await f.open();
    f.groups.card = inviteCard(left: const Duration(minutes: 5));
    await show(t);
    expect(find.text('참여'), findsOneWidget);
    f.groups.card = inviteCard(state: InviteState.expired);
    await t.pump(const Duration(minutes: 5, seconds: 1));
    await t.pumpAndSettle();
    expect(find.text('참여'), findsNothing);
    expect(f.groups.cards, 2, reason: 'read again once');
  });

  testWidgets('a joined card leads to the group', (t) async {
    await f.open();
    f.groups.card = inviteCard(state: InviteState.joined);
    await show(t);
    expect(find.text('참여'), findsNothing);
    await t.tap(find.text('그룹 열기'));
    expect(opened, f.groups.card.group);
  });

  testWidgets('a card that another device answered changes with the chat', (
    t,
  ) async {
    await f.open();
    await show(t);
    await t.enterText(name(), '철수');
    f.groups.card = inviteCard(state: InviteState.joined);
    f.client.rows = [groupMessage(1, kind: MessageKind.invite)];
    f.client.changed(2);
    await t.pumpAndSettle();
    expect(find.text('그룹 열기'), findsOneWidget);
    final read = f.groups.cards;
    await t.pump(const Duration(minutes: 1));
    expect(f.groups.cards, read, reason: 'no reading in a loop');
  });

  testWidgets('a refused answer shows the new card, or else an error', (
    t,
  ) async {
    await f.open();
    await show(t);
    f.groups.failure = rust.ErrorCode.notAvailable;
    await t.enterText(name(), '철수');
    await t.pump();
    await t.ensureVisible(find.text('참여'));
    await t.tap(find.text('참여'));
    await t.pumpAndSettle();
    expect(find.text('지금은 할 수 없어요. 잠시 뒤 다시 시도해 주세요.'), findsOneWidget);
    expect(t.widget<TextField>(name()).controller!.text, '철수');
    f.groups
      ..failure = rust.ErrorCode.inviteExpired
      ..before = () => f.groups.card = inviteCard(state: InviteState.expired);
    await t.ensureVisible(find.text('참여'));
    await t.tap(find.text('참여'));
    await t.pumpAndSettle();
    expect(find.textContaining('만료된 초대예요'), findsOneWidget);
    expect(find.textContaining('초대가 만료됐어요'), findsNothing);
    expect(opened, isNull);
  });

  testWidgets('my own invite cannot be answered or sent as a text', (t) async {
    await f.open();
    f.client.rows = [
      MessageView(
        key: groupMessage(1, sender: me).key,
        lamport: BigInt.one,
        sentAtMs: BigInt.one,
        body: '주말 등산',
        outgoing: true,
        state: DeliveryState.cancelled,
        cancelRequested: true,
        kind: MessageKind.invite,
        readBy: 0,
      ),
    ];
    await show(t);
    expect(find.text('${isolatedName('민수')}님을 그룹에 초대했어요'), findsOneWidget);
    expect(find.text('참여'), findsNothing);
    expect(find.text('새 메시지로 보내기'), findsNothing);
    expect(find.text('보내기를 취소한 초대예요'), findsOneWidget);
    expect(find.text('아직 답을 기다리고 있어요'), findsNothing);
    f.client.rows = [
      groupMessage(1, sender: me, body: '주말 등산', kind: MessageKind.invite),
    ];
    f.client.changed(2);
    await t.pumpAndSettle();
    expect(find.text('아직 답을 기다리고 있어요'), findsOneWidget);
  });

  testWidgets('the typed name survives scrolling away', (t) async {
    await f.open();
    f.client.rows = [
      groupMessage(1, kind: MessageKind.invite),
      for (var i = 2; i < 40; i++) groupMessage(i, body: 'text $i'),
    ];
    await show(t);
    expect(
      f.client.reads.expand((keys) => keys).map((key) => key.id[1]),
      isNot(contains(1)),
    );
    final list = find
        .descendant(
          of: find.byKey(const ValueKey('message-viewport')),
          matching: find.byType(Scrollable),
        )
        .first;
    await t.scrollUntilVisible(name(), 300, scrollable: list);
    await t.enterText(name(), '철수');
    await t.pumpAndSettle();
    final place = t.state<ScrollableState>(list).position;
    final there = place.pixels;
    f.client.reads.clear();
    place.jumpTo(0);
    await t.pumpAndSettle();
    expect(name(), findsNothing);
    expect(f.client.reads, isEmpty);
    // Every row moves by one.
    f.client.rows = [...f.client.rows, groupMessage(40, body: 'text 40')];
    f.client.changed(2);
    await t.pumpAndSettle();
    expect(find.text('text 40'), findsOneWidget);
    place.jumpTo(there);
    await t.pumpAndSettle();
    await t.scrollUntilVisible(name(), 100, scrollable: list);
    expect(t.widget<TextField>(name()).controller!.text, '철수');
    expect(t.takeException(), isNull);
  });

  testWidgets('a card that is only kept near the screen counts as unread', (
    t,
  ) async {
    await f.open();
    f.client.rows = [
      groupMessage(1, kind: MessageKind.invite),
      for (var i = 2; i < 40; i++) groupMessage(i, body: 'text $i'),
    ];
    await show(t);
    final place = t
        .state<ScrollableState>(
          find
              .descendant(
                of: find.byKey(const ValueKey('message-viewport')),
                matching: find.byType(Scrollable),
              )
              .first,
        )
        .position;
    final card = find.byType(InviteCardView, skipOffstage: false);
    while (card.evaluate().isEmpty) {
      place.jumpTo(place.pixels + 50);
      await t.pumpAndSettle();
    }
    place.jumpTo(0);
    await t.pumpAndSettle();
    place.jumpTo(100);
    await t.pumpAndSettle();
    expect(card, findsOneWidget, reason: 'it is kept');
    expect(
      f.client.reads.expand((keys) => keys).map((key) => key.id[1]),
      isNot(contains(1)),
    );
  });
}

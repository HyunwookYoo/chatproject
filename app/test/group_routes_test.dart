import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/screens/contact_preview_screen.dart';
import 'package:chat_app/group/group_screen.dart';
import 'package:chat_app/group/new_group_screen.dart';
import 'package:chat_app/main.dart';
import 'package:chat_app/message/message_bridge.dart';
import 'package:chat_app/message/screens/conversation_screen.dart';
import 'package:chat_app/src/rust/api/chat.dart' as rust;
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/fake_group_client.dart';
import 'support/fake_mailbox.dart';
import 'support/fake_message_client.dart';
import 'support/fake_network_client.dart';

/// The app with one contact, 민수 (2), and its list of conversations on the screen.
Future<
  ({FakeMessageClient messages, FakeGroupClient groups, FakeMailboxPlatform os})
>
_open(WidgetTester t, List<ConversationView> conversations) async {
  final core = FakeNetworkClient();
  final messages = FakeMessageClient()
    ..rows = []
    ..conversations = conversations;
  final groups = FakeGroupClient(messages);
  final accounts = AccountModel(ActiveAccountClient([groupContact(2, '민수')]));
  await accounts.open();
  final os = FakeMailboxPlatform();
  t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
  await t.pumpWidget(
    ChatApp(
      core: core,
      network: core,
      account: accounts,
      messages: messages,
      groups: groups,
      mailbox: FakeMailboxClient()..firstLinkShown = true,
      mailboxPlatform: os,
    ),
  );
  await t.pumpAndSettle();
  await t.tap(find.text('대화 및 네트워크 진단'));
  await t.pumpAndSettle();
  addTearDown(() async {
    accounts.dispose();
    await core.controller.close();
  });
  return (messages: messages, groups: groups, os: os);
}

rust.ChatEvent _notify(int conversation, {int? peer}) => rust.ChatEvent.notify(
  items: [
    rust.NotifyItem(
      conversation: bytes(conversation),
      peer: peer == null ? null : bytes(peer),
      newMessages: 1,
      unread: BigInt.one,
      title: '주말 등산',
      silenced: false,
    ),
  ],
);

void main() {
  final windows = TargetPlatformVariant.only(TargetPlatform.windows);

  testWidgets('a new group takes the place of the screen that made it', (
    t,
  ) async {
    final app = await _open(t, []);
    await t.tap(find.byTooltip('새 그룹'));
    await t.pumpAndSettle();
    await t.enterText(find.widgetWithText(TextField, '그룹 이름'), '주말 등산');
    await t.enterText(find.widgetWithText(TextField, '내 이름'), '현우');
    await t.tap(find.text(isolatedName('민수')));
    await t.pump();
    await t.tap(find.text('만들기'));
    await t.pumpAndSettle();
    expect(app.groups.calls, ['create:주말 등산:현우:2']);
    expect(find.byType(GroupScreen), findsOneWidget);
    // The group on the screen is quiet, a chat that is not is heard.
    app.messages.controller.add(_notify(1));
    expect(app.os.notifications, isEmpty);
    app.messages.controller.add(_notify(5, peer: 2));
    expect(app.os.notifications, hasLength(1));
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byType(NewGroupScreen), findsNothing);
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    app.messages.controller.add(_notify(1));
    expect(app.os.notifications, hasLength(2));
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets('joining from a card opens the group instead of the chat', (
    t,
  ) async {
    final app = await _open(t, [conversation(1)]);
    app.messages.rows = [
      groupMessage(1, body: '주말 등산', kind: MessageKind.invite),
    ];
    await t.tap(find.text(isolatedName('민수')));
    await t.pumpAndSettle();
    await t.enterText(find.widgetWithText(TextField, '그룹에서 쓸 이름'), '철수');
    await t.pump();
    app.groups.view = groupNow(phase: GroupPhase.joining, members: []);
    await t.ensureVisible(find.text('참여'));
    await t.tap(find.text('참여'));
    await t.pumpAndSettle();
    expect(app.groups.calls, ['join:철수']);
    expect(find.byType(ConversationScreen), findsNothing);
    expect(
      t.widget<GroupScreen>(find.byType(GroupScreen)).group.id,
      app.groups.card.group,
    );
    expect(find.text('참여를 기다리는 중'), findsOneWidget);
    // The chat that went is not the one on the screen any more, the group is.
    app.messages.controller.add(_notify(30));
    expect(app.os.notifications, isEmpty);
    app.messages.controller.add(_notify(1, peer: 2));
    expect(app.os.notifications, hasLength(1));
    // Giving up leads back to the list.
    await t.tap(find.text('취소'));
    await t.pumpAndSettle();
    expect(app.groups.calls.last, 'leave');
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    // And another conversation opens.
    await t.tap(find.text(isolatedName('민수')));
    await t.pumpAndSettle();
    expect(find.byType(ConversationScreen), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets(
    'the list opens a group and leaving ends in the read only chat',
    (t) async {
      final app = await _open(t, [groupRow(1)]);
      await t.tap(find.text(isolatedName('주말 등산')));
      await t.pumpAndSettle();
      await t.tap(find.byTooltip('그룹 정보'));
      await t.pumpAndSettle();
      app.groups.before = () {
        app.groups.view = groupNow(phase: GroupPhase.leaving, members: []);
        app.messages.changed(2);
      };
      await t.tap(find.text('그룹 나가기'));
      await t.pumpAndSettle();
      await t.tap(find.text('나가기'));
      await t.pumpAndSettle();
      expect(find.byType(GroupScreen), findsOneWidget);
      expect(find.byType(TextField), findsNothing);
      expect(find.textContaining('나간 그룹이에요'), findsOneWidget);
      await t.pumpWidget(const SizedBox());
    },
    variant: windows,
  );
}

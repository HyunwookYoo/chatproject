import 'dart:async';

import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/screens/contact_preview_screen.dart';
import 'package:chat_app/group/group_client.dart';
import 'package:chat_app/group/group_info_screen.dart';
import 'package:chat_app/group/group_screen.dart';
import 'package:chat_app/group/new_group_screen.dart';
import 'package:chat_app/main.dart';
import 'package:chat_app/message/message_bridge.dart';
import 'package:chat_app/message/screens/conversation_screen.dart';
import 'package:chat_app/push/push_platform.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as rust;
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/fake_group_client.dart';
import 'support/fake_mailbox.dart';
import 'support/fake_message_client.dart';
import 'support/fake_network_client.dart';
import 'support/fake_push.dart';

typedef _App = ({
  FakeMessageClient messages,
  FakeGroupClient groups,
  FakeMailboxPlatform os,
  FakePushHost push,
  AccountModel accounts,
});

/// The app with one contact, 민수 (2), and its list of conversations on the screen.
Future<_App> _open(
  WidgetTester t,
  List<ConversationView> conversations, {
  bool list = true,
}) async {
  final core = FakeNetworkClient();
  final messages = FakeMessageClient()
    ..rows = []
    ..conversations = conversations;
  final groups = FakeGroupClient(messages);
  final accounts = AccountModel(ActiveAccountClient([groupContact(2, '민수')]));
  await accounts.open();
  final os = FakeMailboxPlatform();
  final push = FakePushHost()..state = NotificationPermission.granted;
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
      push: FakePushClient(),
      pushHost: push,
    ),
  );
  if (list) {
    await t.pumpAndSettle();
    await t.tap(find.text('대화 및 네트워크 진단'));
    await t.pumpAndSettle();
  }
  addTearDown(() async {
    accounts.dispose();
    await core.controller.close();
  });
  return (
    messages: messages,
    groups: groups,
    os: os,
    push: push,
    accounts: accounts,
  );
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

/// What the core says next of the account. 민수 is a contact unless `contact` is false.
void _accountIs(
  _App app, {
  int id = 0,
  a.AccountPhase phase = a.AccountPhase.active,
  bool contact = true,
}) {
  final before = app.accounts.snapshot!;
  app.accounts.applySnapshot(
    a.AccountView(
      revision: before.revision + BigInt.one,
      phase: phase,
      publicPeerId: bytes(id),
      devices: [],
      contacts: [if (contact) groupContact(2, '민수')],
      remoteRecords: [],
      publishIntents: [],
      publication: before.publication,
      disclosurePossible: false,
      pendingPairTransactions: [],
      pairResumes: [],
      pendingImportRequiresRemoteRevoke: false,
    ),
  );
}

/// The platform's number for the notification of a conversation.
int _number(int conversation) => conversation * 0x01010101;

Future<void> _fillNewGroup(WidgetTester t) async {
  await t.tap(find.byTooltip('새 그룹'));
  await t.pumpAndSettle();
  await t.enterText(find.widgetWithText(TextField, '그룹 이름'), '주말 등산');
  await t.enterText(find.widgetWithText(TextField, '내 이름'), '현우');
  await t.pump();
}

/// The first frames of a closing screen, which is still mounted then.
Future<void> _closing(WidgetTester t) async {
  await t.pageBack();
  await t.pump();
  await t.pump(const Duration(milliseconds: 100));
}

final _composer = find.widgetWithText(TextField, '메시지 입력');
String _draft(WidgetTester t) =>
    t.widget<TextField>(_composer).controller!.text;
List<int> _peer(WidgetTester t) =>
    t.widget<ConversationScreen>(find.byType(ConversationScreen)).peer;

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

  testWidgets('joining from a card opens the group on top of the chat', (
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
    // The chat below is not the one on the screen any more, the group is.
    app.messages.controller.add(_notify(30));
    expect(app.os.notifications, isEmpty);
    app.messages.controller.add(_notify(1, peer: 2));
    expect(app.os.notifications, hasLength(1));
    // Giving up leads back to the chat, which is the quiet one again.
    await t.tap(find.text('취소'));
    await t.pumpAndSettle();
    expect(app.groups.calls.last, 'leave');
    expect(_peer(t), bytes(2));
    app.messages.controller.add(_notify(1, peer: 2));
    expect(app.os.notifications, hasLength(1));
    app.messages.controller.add(_notify(30));
    expect(app.os.notifications, hasLength(2));
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets('the list and the group say the same of a device that waits', (
    t,
  ) async {
    const connecting = '그룹에 연결하는 중이에요. 멤버가 켜지면 이어져요';
    final app = await _open(t, [
      groupRow(1, phase: GroupPhase.joining),
    ], list: false);
    app.groups.view = groupNow(
      phase: GroupPhase.joining,
      connecting: true,
      members: [],
    );
    await t.pumpAndSettle();
    await t.tap(find.text('대화 및 네트워크 진단'));
    await t.pumpAndSettle();
    expect(find.text(connecting), findsOneWidget);
    await t.tap(find.text(isolatedName('주말 등산')));
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen), findsOneWidget);
    expect(find.text(connecting), findsOneWidget);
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

  testWidgets('a group that is made after the person left does not open', (
    t,
  ) async {
    final app = await _open(t, []);
    await _fillNewGroup(t);
    final answer = app.groups.answer = Completer();
    await t.tap(find.text('만들기'));
    await _closing(t);
    expect(find.byType(NewGroupScreen), findsOneWidget);
    answer.complete();
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen), findsNothing);
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets('a group that is made under a chat leaves the chat alone', (
    t,
  ) async {
    final app = await _open(t, [conversation(1)]);
    await _fillNewGroup(t);
    final answer = app.groups.answer = Completer();
    await t.tap(find.text('만들기'));
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    await t.enterText(_composer, '쓰던 글');
    answer.complete();
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen), findsNothing);
    expect(_draft(t), '쓰던 글');
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byType(NewGroupScreen), findsNothing);
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets('a screen that is done under a chat is gone', (t) async {
    final app = await _open(t, [groupRow(8), conversation(1, revision: 2)]);
    app.os.onOpenConversation!(_number(8));
    await t.pumpAndSettle();
    await t.tap(find.byTooltip('그룹 정보'));
    await t.pumpAndSettle();
    await t.tap(find.text('초대하기'));
    await t.pumpAndSettle();
    await t.tap(find.text(isolatedName('민수')));
    await t.pump();
    final answer = app.groups.answer = Completer();
    final invite = find.widgetWithText(FilledButton, '초대하기');
    await t.tap(invite);
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    answer.complete();
    await t.pumpAndSettle();
    expect(find.byType(ConversationScreen), findsOneWidget);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byType(InviteToGroupScreen), findsNothing);
    expect(find.byType(GroupInfoScreen), findsOneWidget);
    // The same for leaving. The group itself stays, and counts as seen again.
    await t.tap(find.text('그룹 나가기'));
    await t.pumpAndSettle();
    final left = app.groups.answer = Completer();
    await t.tap(find.text('나가기'));
    await t.pump();
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    app.messages.rows = [groupMessage(1, body: '새 글')];
    left.complete();
    await t.pumpAndSettle();
    expect(find.byType(ConversationScreen), findsOneWidget);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byType(GroupInfoScreen), findsNothing);
    expect(find.byType(GroupScreen), findsOneWidget);
    app.messages.controller.add(
      rust.ChatEvent.messagesChanged(
        revision: app.messages.revision += BigInt.one,
        conversation: bytes(8),
      ),
    );
    await t.pumpAndSettle();
    expect(app.groups.reads, [1]);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets('a group joined after the person left does not open', (t) async {
    final app = await _open(t, [conversation(1)]);
    app.messages.rows = [
      groupMessage(1, body: '주말 등산', kind: MessageKind.invite),
    ];
    await t.tap(find.text(isolatedName('민수')));
    await t.pumpAndSettle();
    await t.enterText(find.widgetWithText(TextField, '그룹에서 쓸 이름'), '철수');
    await t.pump();
    final answer = app.groups.answer = Completer();
    await t.ensureVisible(find.text('참여'));
    await t.tap(find.text('참여'));
    await _closing(t);
    expect(find.byType(ConversationScreen), findsOneWidget);
    answer.complete();
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen), findsNothing);
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets('an answer to a screen that is closing closes no other', (
    t,
  ) async {
    final app = await _open(t, [groupRow(1)]);
    app.groups.view = groupNow(members: [member(me, '현우', owner: true)]);
    await t.tap(find.text(isolatedName('주말 등산')));
    await t.pumpAndSettle();
    await t.tap(find.byTooltip('그룹 정보'));
    await t.pumpAndSettle();
    Future<void> late(Future<void> Function() close, String call) async {
      await t.pump();
      await t.pump(const Duration(milliseconds: 50));
      await close();
      await t.pump();
      await t.pump(const Duration(milliseconds: 50));
      expect(app.groups.calls.last, call);
      app.groups.answer!.complete();
      app.groups.answer = null;
      await t.pumpAndSettle();
    }

    await t.tap(find.text('수정'));
    await t.pumpAndSettle();
    app.groups.answer = Completer();
    await t.tap(find.text('바꾸기'));
    await late(() => t.tap(find.text('돌아가기')), 'rename:주말 등산');
    expect(find.byType(AlertDialog), findsNothing);
    expect(find.byType(GroupInfoScreen), findsOneWidget);

    await t.tap(find.text('초대하기'));
    await t.pumpAndSettle();
    await t.tap(find.text(isolatedName('민수')));
    await t.pump();
    app.groups.answer = Completer();
    await t.tap(find.widgetWithText(FilledButton, '초대하기'));
    await late(t.pageBack, 'invite:2');
    expect(find.byType(InviteToGroupScreen), findsNothing);
    expect(find.byType(GroupInfoScreen), findsOneWidget);

    await t.tap(find.text('그룹 나가기'));
    await t.pumpAndSettle();
    app.groups.answer = Completer();
    await t.tap(find.text('나가기'));
    await t.pumpAndSettle();
    await late(t.pageBack, 'leave');
    expect(find.byType(GroupInfoScreen), findsNothing);
    expect(find.byType(GroupScreen), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets('giving up closes only the group itself', (t) async {
    final app = await _open(t, [groupRow(8), conversation(1)]);
    app.groups.view = groupNow(phase: GroupPhase.joining, members: []);
    await t.tap(find.text(isolatedName('주말 등산')));
    await t.pumpAndSettle();
    final answer = app.groups.answer = Completer();
    await t.tap(find.text('취소'));
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    answer.complete();
    await t.pumpAndSettle();
    expect(find.byType(ConversationScreen), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  final both = TargetPlatformVariant({
    TargetPlatform.windows,
    TargetPlatform.android,
  });

  for (final button in ['그룹 열기', '참여']) {
    testWidgets('back from the group of a card returns to the typed text, '
        '$button', (t) async {
      final app = await _open(t, [conversation(1)]);
      app.messages.rows = [groupMessage(1, kind: MessageKind.invite)];
      if (button == '그룹 열기') {
        app.groups.card = inviteCard(state: InviteState.joined);
      }
      await t.tap(find.text(isolatedName('민수')));
      await t.pumpAndSettle();
      if (button == '참여') {
        await t.enterText(find.widgetWithText(TextField, '그룹에서 쓸 이름'), '철수');
      }
      await t.enterText(_composer, '쓰던 글');
      await t.pump();
      await t.ensureVisible(find.text(button));
      await t.tap(find.text(button));
      await t.pumpAndSettle();
      expect(find.byType(GroupScreen), findsOneWidget);
      expect(_draft(t), isEmpty);
      await t.pageBack();
      await t.pumpAndSettle();
      expect(_peer(t), bytes(2));
      expect(_draft(t), '쓰던 글');
      await t.pageBack();
      await t.pumpAndSettle();
      expect(find.byTooltip('새 그룹'), findsOneWidget);
      await t.pumpWidget(const SizedBox());
    }, variant: both);
  }

  testWidgets('the chat under the group of a card stays unread and a tap for '
      'it goes back to it', (t) async {
    final app = await _open(t, [conversation(1)]);
    app.messages.rows = [groupMessage(1, kind: MessageKind.invite)];
    app.groups.card = inviteCard(state: InviteState.joined);
    await t.tap(find.text(isolatedName('민수')));
    await t.pumpAndSettle();
    await t.enterText(_composer, '쓰던 글');
    await t.tap(find.text('그룹 열기'));
    await t.pumpAndSettle();
    app.messages.reads.clear();
    app.messages.rows = [...app.messages.rows, groupMessage(2, body: '새 글')];
    app.messages.changed(2);
    await t.pumpAndSettle();
    expect(app.messages.reads, isEmpty);
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen, skipOffstage: false), findsNothing);
    expect(_draft(t), '쓰던 글');
    expect(find.text('새 글'), findsOneWidget);
    expect(app.messages.reads, hasLength(1));
    // It was one room all the time.
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: both);

  testWidgets('leaving the group of a card leads back to the typed text', (
    t,
  ) async {
    final app = await _open(t, [conversation(1)]);
    app.messages.rows = [groupMessage(1, kind: MessageKind.invite)];
    app.groups.card = inviteCard(state: InviteState.joined);
    await t.tap(find.text(isolatedName('민수')));
    await t.pumpAndSettle();
    await t.enterText(_composer, '쓰던 글');
    await t.tap(find.text('그룹 열기'));
    await t.pumpAndSettle();
    await t.tap(find.byTooltip('그룹 정보'));
    await t.pumpAndSettle();
    app.groups.before = () {
      app.groups.view = groupNow(phase: GroupPhase.leaving, members: []);
      app.groups.card = inviteCard(state: InviteState.declined);
      app.messages.rows = [groupMessage(1, kind: MessageKind.invite)];
      // The core tells of the group and of the chat with the card.
      for (final conversation in [30, 1]) {
        app.messages.controller.add(
          rust.ChatEvent.messagesChanged(
            revision: app.messages.revision += BigInt.one,
            conversation: bytes(conversation),
          ),
        );
      }
    };
    await t.tap(find.text('그룹 나가기'));
    await t.pumpAndSettle();
    await t.tap(find.text('나가기'));
    await t.pumpAndSettle();
    expect(find.textContaining('나간 그룹이에요'), findsOneWidget);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(_peer(t), bytes(2));
    expect(_draft(t), '쓰던 글');
    expect(find.text('그룹 열기'), findsNothing);
    expect(find.textContaining('거절했거나 그만둔 초대예요'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: both);

  testWidgets('a tapped notification opens on top and back returns to the '
      'typed text', (t) async {
    // Nobody touched the app yet, as after a start by the tap.
    final app = await _open(t, [
      conversation(1),
      conversation(5, revision: 2),
      groupRow(8, revision: 3),
    ], list: false);
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    expect(_peer(t), bytes(2));
    await t.enterText(_composer, '첫 글');
    app.os.onOpenConversation!(_number(8));
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen), findsOneWidget);
    await t.enterText(_composer, '둘째 글');
    app.os.onOpenConversation!(_number(5));
    await t.pumpAndSettle();
    expect(_peer(t), bytes(6));
    expect(find.text('둘째 글'), findsNothing);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen), findsOneWidget);
    expect(_draft(t), '둘째 글');
    await t.pageBack();
    await t.pumpAndSettle();
    expect(_peer(t), bytes(2));
    expect(_draft(t), '첫 글');
    await t.pumpWidget(const SizedBox());
  }, variant: both);

  for (final group in [false, true]) {
    testWidgets('a text that is sent under another room is not sent again, '
        'group=$group', (t) async {
      final app = await _open(t, [conversation(1), groupRow(8, revision: 2)]);
      Completer<void>? answer;
      app.messages.sending = (id, body) async {
        await answer!.future;
        return groupMessage(900, sender: me, body: body);
      };
      List<String> sent() => group
          ? [for (final text in app.groups.sent) text.id]
          : [for (final id in app.messages.tokens) id.join(',')];
      final (own, other) = group ? (8, 1) : (1, 8);
      Future<void> sendUnderAnother() async {
        answer = app.groups.answer = Completer();
        await t.tap(find.text('보내기'));
        app.os.onOpenConversation!(_number(other));
        await t.pumpAndSettle();
      }

      app.os.onOpenConversation!(_number(own));
      await t.pumpAndSettle();
      // The last syllable is still being put together, and is done when the input loses the focus.
      await t.showKeyboard(_composer);
      t.testTextInput.updateEditingValue(
        const TextEditingValue(
          text: '한 번만',
          selection: TextSelection.collapsed(offset: 4),
          composing: TextRange(start: 3, end: 4),
        ),
      );
      // It fails: the text stays and goes again as the same one.
      await sendUnderAnother();
      answer!.completeError(
        const rust.CoreError(code: rust.ErrorCode.storageFull, detail: ''),
      );
      await t.pumpAndSettle();
      await t.pageBack();
      await t.pumpAndSettle();
      expect(_draft(t), '한 번만');
      await t.showKeyboard(_composer);
      t.testTextInput.updateEditingValue(
        const TextEditingValue(
          text: '한 번만',
          selection: TextSelection.collapsed(offset: 4),
          composing: TextRange(start: 3, end: 4),
        ),
      );
      await sendUnderAnother();
      answer!.complete();
      await t.pumpAndSettle();
      await t.pageBack();
      await t.pumpAndSettle();
      expect(sent(), hasLength(2));
      expect(sent().toSet(), hasLength(1));
      expect(_draft(t), isEmpty);
      // What is typed meanwhile is another text.
      await t.enterText(_composer, '한 번만');
      answer = app.groups.answer = Completer();
      await t.tap(find.text('보내기'));
      await t.enterText(_composer, '다음 글');
      app.os.onOpenConversation!(_number(other));
      await t.pumpAndSettle();
      answer!.complete();
      await t.pumpAndSettle();
      await t.pageBack();
      await t.pumpAndSettle();
      expect(_draft(t), '다음 글');
      await t.pumpWidget(const SizedBox());
    }, variant: both);
  }

  for (final group in [false, true]) {
    final own = group ? 8 : 1;

    Future<_App> start(WidgetTester t) =>
        _open(t, [conversation(1), groupRow(8, revision: 2)], list: false);
    Future<void> show(WidgetTester t, _App app) async {
      app.os.onOpenConversation!(_number(own));
      await t.pumpAndSettle();
    }

    Future<void> back(WidgetTester t) async {
      await t.pageBack();
      await t.pumpAndSettle();
      expect(_composer, findsNothing);
    }

    /// Lets the test answer the next text itself, and says under which ids they went.
    ({Completer<void> answer, List<String> Function() ids}) hold(_App app) {
      final answer = app.groups.answer = Completer();
      app.messages.sending = (id, body) async {
        await answer.future;
        return groupMessage(900, sender: me, body: body);
      };
      return (
        answer: answer,
        ids: () => group
            ? [for (final text in app.groups.sent) text.id]
            : [for (final id in app.messages.tokens) id.join(',')],
      );
    }

    const lost = rust.CoreError(code: rust.ErrorCode.notAvailable, detail: '');

    testWidgets('a text is there again after back, group=$group', (t) async {
      final app = await start(t);
      await show(t, app);
      await t.enterText(_composer, '쓰던 글');
      await back(t);
      // Only there.
      app.os.onOpenConversation!(_number(group ? 1 : 8));
      await t.pumpAndSettle();
      expect(_draft(t), isEmpty);
      await back(t);
      await show(t, app);
      expect(_draft(t), '쓰던 글');
      // The one that closes and the one that opens are on the screen together.
      await _closing(t);
      await show(t, app);
      expect(_draft(t), '쓰던 글');
      await t.enterText(_composer, '');
      await back(t);
      await show(t, app);
      expect(_draft(t), isEmpty);
      await t.pumpWidget(const SizedBox());
    }, variant: both);

    testWidgets('a room that closes in a syllable keeps it, group=$group', (
      t,
    ) async {
      final app = await start(t);
      await show(t, app);
      await t.showKeyboard(_composer);
      t.testTextInput.updateEditingValue(
        const TextEditingValue(
          text: '쓰던 글',
          selection: TextSelection.collapsed(offset: 4),
          composing: TextRange(start: 3, end: 4),
        ),
      );
      await t.pump();
      await back(t);
      await show(t, app);
      final value = t.widget<TextField>(_composer).controller!.value;
      expect(value.text, '쓰던 글');
      // Or else the next letter would take the place of the syllable.
      expect(value.composing, TextRange.empty);
      await t.pumpWidget(const SizedBox());
    }, variant: both);

    testWidgets('a text sent after its room closed is gone, group=$group', (
      t,
    ) async {
      final app = await start(t);
      late List<String> Function() ids;
      Future<Completer<void>> sendAndClose(String text) async {
        final Completer<void> answer;
        (:answer, :ids) = hold(app);
        await t.enterText(_composer, text);
        await t.tap(find.text('보내기'));
        await back(t);
        return answer;
      }

      await show(t, app);
      // The same words again are another text.
      for (var sent = 1; sent <= 2; sent++) {
        (await sendAndClose('하나')).complete();
        await t.pumpAndSettle();
        await show(t, app);
        expect(_draft(t), isEmpty);
        expect(ids().toSet(), hasLength(sent));
      }
      // The answer comes when the room is open again.
      final second = await sendAndClose('둘');
      await show(t, app);
      expect(_draft(t), '둘');
      second.complete();
      await t.pumpAndSettle();
      expect(_draft(t), isEmpty);
      // A newer text stays.
      final third = await sendAndClose('셋');
      await show(t, app);
      await t.enterText(_composer, '넷');
      await back(t);
      third.complete();
      await t.pumpAndSettle();
      await show(t, app);
      expect(_draft(t), '넷');
      // What arrived is done, also if the person goes back to the same words.
      (await sendAndClose('셋')).complete();
      await t.pumpAndSettle();
      expect(ids(), hasLength(5));
      expect(ids().toSet(), hasLength(5));
      await t.pumpWidget(const SizedBox());
    }, variant: both);

    testWidgets('a text that failed after its room closed goes again as the '
        'same one, group=$group', (t) async {
      final app = await start(t);
      await show(t, app);
      final first = hold(app);
      await t.enterText(_composer, '한 번만');
      await t.tap(find.text('보내기'));
      await back(t);
      first.answer.completeError(lost);
      await t.pumpAndSettle();
      await show(t, app);
      expect(_draft(t), '한 번만');
      hold(app).answer.complete();
      await t.tap(find.text('보내기'));
      await t.pumpAndSettle();
      expect(_draft(t), isEmpty);
      expect(first.ids(), hasLength(2));
      expect(first.ids().toSet(), hasLength(1));
      // The same words later are another text.
      await t.enterText(_composer, '한 번만');
      await t.tap(find.text('보내기'));
      await t.pumpAndSettle();
      expect(first.ids().toSet(), hasLength(2));
      await t.pumpWidget(const SizedBox());
    }, variant: both);

    testWidgets('a text that was deleted takes the id of its failed send '
        'along, group=$group', (t) async {
      final app = await start(t);
      await show(t, app);
      late List<String> Function() ids;
      Future<void> fail() async {
        final Completer<void> answer;
        (:answer, :ids) = hold(app);
        await t.tap(find.text('보내기'));
        await t.pump();
        answer.completeError(lost);
        await t.pumpAndSettle();
      }

      await t.enterText(_composer, '네');
      await fail();
      await t.enterText(_composer, '');
      await back(t);
      await show(t, app);
      await t.enterText(_composer, '네');
      await fail();
      expect(ids().toSet(), hasLength(2));

      Future<void> type(String text, TextRange composing) async {
        // A click on the button took the focus away on Windows.
        await t.showKeyboard(_composer);
        t.testTextInput.updateEditingValue(
          TextEditingValue(
            text: text,
            selection: TextSelection.collapsed(offset: text.length),
            composing: composing,
          ),
        );
        await t.pump();
      }

      // Empty for a moment while a syllable is put together: the same text goes on.
      await type('', const TextRange.collapsed(0));
      await type('네', const TextRange(start: 0, end: 1));
      await fail();
      expect(ids().toSet(), hasLength(2));
      // The syllable was deleted, and only then its composition ends.
      await type('', const TextRange.collapsed(0));
      await type('', TextRange.empty);
      await type('네', const TextRange(start: 0, end: 1));
      await fail();
      expect(ids(), hasLength(4));
      expect(ids().toSet(), hasLength(3));
      await t.pumpWidget(const SizedBox());
    }, variant: both);

    for (final other in ['a lock', 'another account']) {
      testWidgets('$other takes the text, group=$group', (t) async {
        final app = await start(t);
        await show(t, app);
        final first = hold(app);
        await t.enterText(_composer, '쓰던 글');
        await t.tap(find.text('보내기'));
        await t.pump();
        first.answer.completeError(lost);
        await back(t);
        if (other == 'a lock') {
          _accountIs(app, phase: a.AccountPhase.locked);
          _accountIs(app);
        } else {
          _accountIs(app, id: 7);
        }
        await t.pumpAndSettle();
        await show(t, app);
        expect(_draft(t), isEmpty);
        // Nor does its id go to another text.
        hold(app).answer.complete();
        await t.enterText(_composer, '쓰던 글');
        await t.tap(find.text('보내기'));
        await t.pumpAndSettle();
        expect(first.ids().toSet(), hasLength(2));
        await t.pumpWidget(const SizedBox());
      }, variant: both);
    }
  }

  for (final (between, sameId) in [
    ('the room opened again', true),
    ('a lock', false),
    ('another account', false),
  ]) {
    testWidgets('a resend whose answer was lost, then $between', (t) async {
      final app = await _open(t, [conversation(1)], list: false);
      // Two cancelled messages with the same words.
      app.messages.rows = [
        for (final id in [1, 2])
          groupMessage(
            id,
            sender: me,
            body: '네',
            state: DeliveryState.cancelled,
          ),
      ];
      Future<void> show() async {
        app.os.onOpenConversation!(_number(1));
        await t.pumpAndSettle();
      }

      Future<String> resend(int row, {required bool lost}) async {
        app.messages.sending = (_, body) async => lost
            ? throw const rust.CoreError(
                code: rust.ErrorCode.notAvailable,
                detail: '',
              )
            : groupMessage(900, sender: me, body: body);
        // The newest message is the first in the list.
        final button = find.text('새 메시지로 보내기').at(2 - row);
        await t.ensureVisible(button);
        await t.tap(button);
        await t.pumpAndSettle();
        return app.messages.tokens.last.join(',');
      }

      await show();
      final first = await resend(1, lost: true);
      final other = await resend(2, lost: true);
      expect(other, isNot(first), reason: 'another message');
      await t.pageBack();
      await t.pumpAndSettle();
      if (between == 'a lock') {
        _accountIs(app, phase: a.AccountPhase.locked);
        _accountIs(app);
      } else if (between == 'another account') {
        _accountIs(app, id: 7);
      }
      await t.pumpAndSettle();
      await show();
      final again = await resend(1, lost: false);
      expect(again, sameId ? first : isNot(anyOf(first, other)));
      // That one is there now, so the next is new.
      expect(await resend(1, lost: false), isNot(again));
      expect(await resend(2, lost: false), sameId ? other : isNot(other));
      await t.pumpWidget(const SizedBox());
    }, variant: both);
  }

  testWidgets('a deleted contact takes the text', (t) async {
    final app = await _open(t, [conversation(1)], list: false);
    Future<void> show() async {
      app.os.onOpenConversation!(_number(1));
      await t.pumpAndSettle();
    }

    for (final open in [false, true]) {
      await show();
      await t.enterText(_composer, '쓰던 글');
      if (!open) await t.pageBack();
      await t.pumpAndSettle();
      _accountIs(app, contact: false);
      await t.pumpAndSettle();
      _accountIs(app);
      await t.pumpAndSettle();
      if (!open) await show();
      expect(_draft(t), isEmpty, reason: 'open=$open');
    }
    await t.pumpWidget(const SizedBox());
  }, variant: both);

  testWidgets('a group that is left takes the text', (t) async {
    final app = await _open(t, [groupRow(8)], list: false);
    Future<void> show() async {
      app.os.onOpenConversation!(_number(8));
      await t.pumpAndSettle();
    }

    Future<void> becomes(GroupView view) async {
      app.groups.view = view;
      app.messages.controller.add(
        rust.ChatEvent.messagesChanged(
          revision: app.messages.revision += BigInt.one,
          conversation: bytes(8),
        ),
      );
      await t.pumpAndSettle();
    }

    await show();
    await t.enterText(_composer, '쓰던 글');
    await becomes(groupNow(phase: GroupPhase.leaving, members: []));
    expect(_composer, findsNothing);
    await becomes(groupNow());
    expect(_draft(t), isEmpty);
    // Out and invited again while the room was closed.
    await t.enterText(_composer, '쓰던 글');
    await t.pageBack();
    await t.pumpAndSettle();
    app.groups.view = groupNow(phase: GroupPhase.joining, members: []);
    await show();
    await becomes(groupNow());
    expect(_draft(t), isEmpty);
    // A device that connects again is no leave.
    await t.enterText(_composer, '쓰던 글');
    await becomes(groupNow(connecting: true));
    await becomes(groupNow());
    expect(_draft(t), '쓰던 글');
    await t.pumpWidget(const SizedBox());
  }, variant: both);

  testWidgets('going back to a room that is open keeps the text of the one '
      'above', (t) async {
    final app = await _open(t, [
      groupRow(30),
      conversation(1, revision: 2),
    ], list: false);
    app.messages.rows = [groupMessage(1, kind: MessageKind.invite)];
    app.groups.card = inviteCard(state: InviteState.joined);
    // The group is open, and the card of the chat above leads back to it.
    app.os.onOpenConversation!(_number(30));
    await t.pumpAndSettle();
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    await t.enterText(_composer, '민수에게');
    await t.tap(find.text('그룹 열기'));
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen), findsOneWidget);
    await t.enterText(_composer, '모두에게');
    await t.pageBack();
    await t.pumpAndSettle();
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    expect(_draft(t), '민수에게');
    // The chat is open, and its notification leads back to it from the group above.
    await t.tap(find.text('그룹 열기'));
    await t.pumpAndSettle();
    expect(_draft(t), '모두에게');
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    expect(_draft(t), '민수에게');
    await t.tap(find.text('그룹 열기'));
    await t.pumpAndSettle();
    expect(_draft(t), '모두에게');
    await t.pumpWidget(const SizedBox());
  }, variant: both);

  testWidgets('a tap for a room that is open goes back to it', (t) async {
    final app = await _open(t, [
      groupRow(8, revision: 3),
      conversation(5, revision: 2),
    ]);
    app.groups.view = groupNow(members: [member(me, '현우', owner: true)]);
    app.os.onOpenConversation!(_number(8));
    await t.pumpAndSettle();
    await t.enterText(_composer, '쓰던 글');
    // Under its own screens.
    await t.tap(find.byTooltip('그룹 정보'));
    await t.pumpAndSettle();
    await t.tap(find.text('수정'));
    await t.pumpAndSettle();
    app.os.onOpenConversation!(_number(8));
    await t.pumpAndSettle();
    expect(find.byType(AlertDialog), findsNothing);
    expect(find.byType(GroupInfoScreen), findsNothing);
    expect(_draft(t), '쓰던 글');
    // Under another chat.
    app.os.onOpenConversation!(_number(5));
    await t.pumpAndSettle();
    app.os.onOpenConversation!(_number(8));
    await t.pumpAndSettle();
    expect(find.byType(ConversationScreen, skipOffstage: false), findsNothing);
    expect(_draft(t), '쓰던 글');
    // It was one room all the time.
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.byType(GroupScreen, skipOffstage: false), findsNothing);
    expect(find.byTooltip('새 그룹'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
  }, variant: both);

  testWidgets(
    'a card for a group that is open further down goes back to it',
    (t) async {
      final app = await _open(t, [groupRow(30), conversation(1, revision: 2)]);
      app.os.onOpenConversation!(_number(30));
      await t.pumpAndSettle();
      app.messages.rows = [groupMessage(1, kind: MessageKind.invite)];
      app.groups.card = inviteCard(state: InviteState.joined);
      app.os.onOpenConversation!(_number(1));
      await t.pumpAndSettle();
      await t.tap(find.text('그룹 열기'));
      await t.pumpAndSettle();
      expect(find.byType(GroupScreen, skipOffstage: false), findsOneWidget);
      expect(
        find.byType(ConversationScreen, skipOffstage: false),
        findsNothing,
      );
      await t.pumpWidget(const SizedBox());
    },
    variant: windows,
  );

  testWidgets('only the room on top is quiet', (t) async {
    final app = await _open(t, [conversation(1), groupRow(8, revision: 2)]);
    int heard(rust.ChatEvent event) {
      final before = app.os.notifications.length;
      app.messages.controller.add(event);
      return app.os.notifications.length - before;
    }

    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    app.os.onOpenConversation!(_number(8));
    await t.pumpAndSettle();
    expect(heard(_notify(8)), 0);
    expect(heard(_notify(1, peer: 2)), 1);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(heard(_notify(8)), 1);
    expect(heard(_notify(1, peer: 2)), 0);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(heard(_notify(1, peer: 2)), 1);
    await t.pumpWidget(const SizedBox());
  }, variant: windows);

  testWidgets(
    'Android is told the room on top',
    (t) async {
      final app = await _open(t, [conversation(1), groupRow(8, revision: 2)]);
      String shown() =>
          app.push.calls.lastWhere((c) => c.startsWith('setOpenConversation'));
      app.os.onOpenConversation!(_number(1));
      await t.pumpAndSettle();
      expect(shown(), 'setOpenConversation:${_number(1)}');
      app.os.onOpenConversation!(_number(8));
      await t.pumpAndSettle();
      expect(shown(), 'setOpenConversation:${_number(8)}');
      await t.pageBack();
      await t.pumpAndSettle();
      expect(shown(), 'setOpenConversation:${_number(1)}');
      await t.pageBack();
      await t.pumpAndSettle();
      expect(shown(), 'setOpenConversation:null');
      await t.pumpWidget(const SizedBox());
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );

  testWidgets('what comes into a room under another one is not read', (
    t,
  ) async {
    final app = await _open(t, [conversation(1), groupRow(8, revision: 2)]);
    app.os.onOpenConversation!(_number(1));
    await t.pumpAndSettle();
    app.os.onOpenConversation!(_number(8));
    await t.pumpAndSettle();
    app.messages.reads.clear();
    app.messages.rows = [groupMessage(1, body: '새 글')];
    app.messages.changed(2);
    await t.pumpAndSettle();
    expect(app.messages.reads, isEmpty);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.text('새 글'), findsOneWidget);
    expect(app.messages.reads, hasLength(1));
    await t.pumpWidget(const SizedBox());
  }, variant: windows);
}

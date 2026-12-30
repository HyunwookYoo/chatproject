import 'dart:async';
import 'dart:convert';

import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/screens/contact_preview_screen.dart';
import 'package:chat_app/mailbox/mailbox_platform.dart';
import 'package:chat_app/mailbox/notifier.dart';
import 'package:chat_app/group/group_screen.dart';
import 'package:chat_app/main.dart';
import 'package:chat_app/message/room.dart';
import 'package:chat_app/message/screens/conversation_screen.dart';
import 'package:chat_app/push/push_platform.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as r;
import 'package:flutter/services.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/fake_group_client.dart';
import 'support/fake_mailbox.dart';
import 'support/fake_message_client.dart' as m;
import 'support/fake_network_client.dart';
import 'support/fake_push.dart';

Uint8List _bytes(int value) => Uint8List.fromList(List.filled(32, value));

r.NotifyItem _item(
  int conversation,
  int newMessages,
  int unread, {
  bool silenced = false,
}) => r.NotifyItem(
  conversation: _bytes(conversation),
  peer: _bytes(conversation + 100),
  newMessages: newMessages,
  unread: BigInt.from(unread),
  title: '',
  silenced: silenced,
);

/// 0x01010101: the first 4 conversation bytes as a big-endian int32.
const _id1 = 0x01010101;

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  late StreamController<r.ChatEvent> bus;
  late FakeMailboxPlatform platform;
  late Notifier notifier;
  var lifecycle = AppLifecycleState.resumed;
  setUp(() {
    bus = StreamController<r.ChatEvent>.broadcast(sync: true);
    platform = FakeMailboxPlatform();
    lifecycle = AppLifecycleState.resumed;
    notifier = Notifier(
      events: bus.stream,
      platform: platform,
      aliasOf: (peer) => switch (peer.first) {
        101 => 'Alice',
        103 => '',
        _ => null,
      },
      lifecycle: () => lifecycle,
    );
  });
  tearDown(() async {
    await notifier.dispose();
    await bus.close();
  });

  void notify(List<r.NotifyItem> items) =>
      bus.add(r.ChatEvent.notify(items: items));

  test('new messages notify once with the alias and the unread count', () {
    notify([_item(1, 3, 3)]);
    expect(platform.notifications, [
      (id: _id1, title: isolatedName('Alice'), body: '새 메시지 3개', update: false),
    ]);
    expect(platform.notifications.single.title.runes.first, 0x2068);
    expect(platform.cancelled, isEmpty);
  });

  test('what is shown goes with the account', () async {
    notify([_item(1, 3, 3), _item(2, 1, 1)]);
    final shown = platform.notifications.map((n) => n.id).toList();
    await notifier.dispose();
    expect(shown, hasLength(2));
    expect(platform.cancelled, shown);
  });

  test('a conversation without a contact alias is titled 새 메시지', () {
    notify([_item(2, 1, 1)]);
    expect(platform.notifications.single.title, '새 메시지');
    expect(platform.notifications.single.body, '새 메시지 1개');
    // A contact without a name.
    notify([_item(3, 1, 1)]);
    expect(platform.notifications.last.title, '이름 없음');
  });

  test("the body is the core's preview when it has one (Windows)", () {
    notify([
      r.NotifyItem(
        conversation: _bytes(1),
        peer: _bytes(101),
        newMessages: 2,
        unread: BigInt.from(2),
        title: 'Alice',
        preview: '안녕 외 1개',
        silenced: false,
      ),
    ]);
    expect(platform.notifications.single.body, '안녕 외 1개');
  });

  r.NotifyItem group(int newMessages, int unread, {String title = 'hiking'}) =>
      r.NotifyItem(
        conversation: _bytes(1),
        newMessages: newMessages,
        unread: BigInt.from(unread),
        title: title,
        preview: unread == 0 ? null : '\u2068민수\u2069: 9시에 봐요',
        silenced: false,
      );

  test('a group is notified under its title and ends with its last unread '
      'text', () {
    notify([group(1, 1), _item(2, 1, 1)]);
    expect(platform.notifications, [
      (
        id: _id1,
        title: isolatedName('hiking'),
        body: '\u2068민수\u2069: 9시에 봐요',
        update: false,
      ),
      (id: 0x02020202, title: '새 메시지', body: '새 메시지 1개', update: false),
    ]);
    notify([group(0, 0)]);
    expect(platform.cancelled, [_id1]);
    notify([group(1, 1, title: '')]);
    expect(platform.notifications.last.title, '그룹');
  });

  test('only the group on screen is quiet, not a chat with the same id', () {
    notifier.openRoom = GroupRoom(_bytes(1));
    notify([group(1, 1)]);
    expect(platform.notifications, isEmpty);
    notifier.openRoom = PersonRoom(_bytes(1));
    notify([group(1, 1)]);
    expect(platform.notifications, hasLength(1));
  });

  test('a tap finds a group by the 4 bytes and by the whole id', () async {
    final messages = m.FakeMessageClient()
      ..conversations = [groupRow(1), m.conversation(5, revision: 2)];
    addTearDown(messages.controller.close);
    expect(
      await conversationRoom(messages, platformId: _id1),
      GroupRoom(_bytes(1)),
    );
    expect(
      await conversationRoom(messages, conversationId: _bytes(1)),
      GroupRoom(_bytes(1)),
    );
    // A group and a chat share the 4 bytes: nothing says which one was meant.
    messages.conversations.add(m.conversation(1, revision: 3));
    expect(await conversationRoom(messages, platformId: _id1), isNull);
    // The notification says it is a group, and the list says it is a chat.
    messages.conversations = [m.conversation(1)];
    notify([group(1, 1)]);
    expect(
      await conversationRoom(messages, platformId: _id1, notifier: notifier),
      isNull,
    );
  });

  test('unread 0 cancels the conversation notification', () {
    notify([_item(1, 3, 3)]);
    notify([_item(1, 0, 0)]);
    expect(platform.cancelled, [_id1]);
    expect(platform.notifications, hasLength(1));
  });

  test('a lower unread count updates a shown notification and posts no new '
      'one', () {
    notify([_item(1, 0, 2)]);
    expect(
      platform.notifications,
      isEmpty,
      reason: 'read elsewhere, none shown',
    );
    notify([_item(1, 3, 3)]);
    notify([_item(1, 0, 1)]);
    // The count change is sent as an update: the platform never alerts for
    // it and drops it when the notification was dismissed (Ruling 31).
    expect(platform.notifications.map((n) => (n.body, n.update)), [
      ('새 메시지 3개', false),
      ('새 메시지 1개', true),
    ]);
    notify([_item(1, 2, 3)]);
    expect(platform.notifications.last.update, isFalse, reason: 'new messages');
  });

  test('silenced new texts reach the platform as an update even when none '
      'is shown (Ruling R13)', () {
    notify([_item(1, 0, 1, silenced: true)]);
    expect(platform.notifications.map((n) => (n.body, n.update)), [
      ('새 메시지 1개', true),
    ]);
  });

  test('a contact notification opens before the first message unless its '
      'short ID is ambiguous', () async {
    // Shown also while that conversation is open: it says who was added.
    notifier.openRoom = PersonRoom(_bytes(7));
    bus.add(
      r.ChatEvent.contactIntroduced(
        peer: _bytes(7),
        conversation: _bytes(1),
        alias: '에이',
      ),
    );
    expect(platform.notifications, [
      (
        id: _id1,
        title: '새 연락처',
        body: '\u2068에이\u2069님이 내 초대로 연락처에 추가됐어요',
        update: false,
      ),
    ]);
    for (final alias in ['', ' ']) {
      bus.add(
        r.ChatEvent.contactIntroduced(
          peer: _bytes(8),
          conversation: _bytes(2),
          alias: alias,
        ),
      );
      expect(platform.notifications.last.body, '내 초대로 새 연락처가 추가됐어요');
    }
    final messages = m.FakeMessageClient()..conversations = [];
    addTearDown(messages.controller.close);
    Future<Room?> tap() =>
        conversationRoom(messages, platformId: _id1, notifier: notifier);
    expect(await tap(), PersonRoom(_bytes(7)));
    messages.conversations = [m.conversation(1)];
    expect(await tap(), isNull);
    messages.conversations = [];
    notify([_item(1, 1, 1)]);
    expect(await tap(), isNull);
  });

  test('the channel sends update with every notify', () async {
    final sent = <Object?>[];
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(const MethodChannel('chat_app/mailbox'), (
          call,
        ) async {
          sent.add([call.method, call.arguments]);
          return null;
        });
    addTearDown(
      () => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(
            const MethodChannel('chat_app/mailbox'),
            null,
          ),
    );
    const channel = ChannelMailboxPlatform();
    await channel.notify(id: -2, title: 't', body: 'b');
    await channel.notify(id: 5, title: 't', body: 'b', update: true);
    expect(sent, [
      [
        'notify',
        {'id': -2, 'title': 't', 'body': 'b', 'update': false},
      ],
      [
        'notify',
        {'id': 5, 'title': 't', 'body': 'b', 'update': true},
      ],
    ]);
  });

  test(
    'the conversation on screen is not notified while the app is resumed',
    () {
      notifier.openRoom = PersonRoom(_bytes(101));
      notify([_item(1, 2, 2)]);
      expect(platform.notifications, isEmpty);
      lifecycle = AppLifecycleState.hidden;
      notify([_item(1, 1, 3)]);
      expect(platform.notifications.single.body, '새 메시지 3개');
    },
  );

  test('two conversations in one event notify twice', () {
    notify([_item(1, 1, 1), _item(2, 4, 5)]);
    expect(platform.notifications.map((n) => (n.id, n.body)), [
      (_id1, '새 메시지 1개'),
      (0x02020202, '새 메시지 5개'),
    ]);
  });

  test('the id is the signed big-endian int32 of the conversation prefix', () {
    expect(notificationId([0xff, 0xff, 0xff, 0xfe, 9, 9]), -2);
    expect(notificationId([0x7f, 0xff, 0xff, 0xff]), 0x7fffffff);
    expect(notificationId([0, 0, 1, 0]), 256);
  });

  test('a short ID must be unique across pages', () async {
    final messages = m.FakeMessageClient()
      ..conversations = [
        for (var i = 1; i <= 50; i++) m.conversation(i, revision: 52 - i),
      ];
    expect(
      await conversationRoom(messages, platformId: _id1),
      PersonRoom(_bytes(2)),
    );
    expect(await conversationRoom(messages, platformId: 77), isNull);
    final unknown = _bytes(1)..last = 99;
    expect(await conversationRoom(messages, conversationId: unknown), isNull);
    final other = m.conversation(51)..id.setRange(0, 4, _bytes(1));
    messages.conversations.add(other);
    expect(await conversationRoom(messages, platformId: _id1), isNull);
    expect(
      await conversationRoom(messages, conversationId: other.id),
      PersonRoom(other.peer!),
    );
    await messages.controller.close();
  });

  testWidgets('the app notifies, opens a tapped conversation it looks up, '
      'stays quiet for it while open, and hands off before quitting', (
    tester,
  ) async {
    final core = FakeNetworkClient();
    final messages = m.FakeMessageClient()
      ..conversations = [m.conversation(1), m.conversation(5, revision: 2)];
    final accounts = AccountModel(
      ActiveAccountClient([
        a.ContactView(
          peerId: _bytes(2),
          alias: 'Alice',
          verified: false,
          newDevice: false,
          deviceUnverified: false,
          introducing: false,
        ),
      ]),
    );
    await accounts.open();
    final mailbox = FakeMailboxClient()..firstLinkShown = true;
    final channel = FakeMailboxPlatform();
    await tester.pumpWidget(
      ChatApp(
        core: core,
        network: core,
        account: accounts,
        messages: messages,
        mailbox: mailbox,
        mailboxPlatform: channel,
      ),
    );
    await tester.pumpAndSettle();
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    r.NotifyItem item(int conversation, int unread) => r.NotifyItem(
      conversation: _bytes(conversation),
      peer: _bytes(conversation + 1),
      newMessages: 1,
      unread: BigInt.from(unread),
      title: '',
      silenced: false,
    );

    messages.controller.add(r.ChatEvent.notify(items: [item(1, 1)]));
    expect(channel.notifications.single.title, isolatedName('Alice'));

    channel.onOpenConversation!(0x0a0b0c0d);
    await tester.pumpAndSettle();
    expect(find.byType(ConversationScreen), findsNothing);

    channel.onOpenConversation!(0x05050505);
    await tester.pumpAndSettle();
    expect(
      tester.widget<ConversationScreen>(find.byType(ConversationScreen)).peer,
      _bytes(6),
    );
    messages.controller.add(r.ChatEvent.notify(items: [item(5, 2)]));
    expect(channel.notifications, hasLength(1));

    await channel.onExitRequested!();
    expect(mailbox.backgrounds, 1);
    expect(channel.calls.last, 'quit');

    await tester.pumpWidget(const SizedBox());
    accounts.dispose();
    await core.controller.close();
  }, variant: TargetPlatformVariant.only(TargetPlatform.windows));

  for (final platformName in [TargetPlatform.windows, TargetPlatform.android]) {
    testWidgets(
      'a notification opens the group',
      (tester) async {
        final core = FakeNetworkClient();
        final messages = m.FakeMessageClient()
          ..conversations = [groupRow(1), m.conversation(5, revision: 2)];
        final groups = FakeGroupClient(messages);
        final accounts = AccountModel(ActiveAccountClient());
        await accounts.open();
        final channel = FakeMailboxPlatform();
        await tester.pumpWidget(
          ChatApp(
            core: core,
            network: core,
            account: accounts,
            messages: messages,
            groups: groups,
            mailbox: FakeMailboxClient()..firstLinkShown = true,
            mailboxPlatform: channel,
          ),
        );
        // Nobody touched the app yet, as after a start by the tap.
        channel.onOpenConversation!(_id1);
        await tester.pumpAndSettle();
        expect(find.byType(ConversationScreen), findsNothing);
        expect(
          tester.widget<GroupScreen>(find.byType(GroupScreen)).group.id,
          _bytes(1),
        );
        await tester.pageBack();
        await tester.pumpAndSettle();
        channel.onOpenConversation!(0x05050505);
        await tester.pumpAndSettle();
        expect(find.byType(GroupScreen), findsNothing);
        expect(
          tester
              .widget<ConversationScreen>(find.byType(ConversationScreen))
              .peer,
          _bytes(6),
        );
        await tester.pumpWidget(const SizedBox());
        accounts.dispose();
        await core.controller.close();
      },
      variant: TargetPlatformVariant.only(platformName),
    );
  }

  testWidgets('a push tag selects the full conversation ID even when a '
      'different conversation has the same notification ID', (tester) async {
    final core = FakeNetworkClient();
    final first = m.conversation(100, revision: 2)..id.setAll(0, _bytes(1));
    final target = m.conversation(5);
    target.id.setRange(0, 4, first.id);
    final messages = m.FakeMessageClient()..conversations = [first, target];
    final accounts = AccountModel(ActiveAccountClient());
    await accounts.open();
    final channel = FakeMailboxPlatform();
    final host = FakePushHost()..state = NotificationPermission.granted;
    final push = FakePushClient()..conversation = target.id;
    await tester.pumpWidget(
      ChatApp(
        core: core,
        network: core,
        account: accounts,
        messages: messages,
        mailbox: FakeMailboxClient()..firstLinkShown = true,
        mailboxPlatform: channel,
        push: push,
        pushHost: host,
      ),
    );
    await tester.pumpAndSettle();
    messages.controller.add(r.ChatEvent.notify(items: [_item(1, 1, 1)]));
    final tag = base64Url.encode(List.filled(16, 3));
    expect(await host.onOpened!(tag), isTrue);
    await tester.pumpAndSettle();
    expect(
      tester.widget<ConversationScreen>(find.byType(ConversationScreen)).peer,
      target.peer,
    );
    tester.state<NavigatorState>(find.byType(Navigator).first).pop();
    await tester.pumpAndSettle();
    channel.onOpenConversation!(_id1);
    await tester.pumpAndSettle();
    expect(find.byType(ConversationScreen), findsNothing);
    await tester.pumpWidget(const SizedBox());
    accounts.dispose();
    await core.controller.close();
  }, variant: TargetPlatformVariant.only(TargetPlatform.iOS));

  testWidgets('Android posts nothing from Dart (Kotlin does), still opens a '
      'tapped conversation and reports the one on screen', (tester) async {
    final core = FakeNetworkClient();
    final messages = m.FakeMessageClient()
      ..conversations = [m.conversation(5, revision: 2)];
    final accounts = AccountModel(ActiveAccountClient());
    await accounts.open();
    final channel = FakeMailboxPlatform();
    final host = FakePushHost()..state = NotificationPermission.granted;
    await tester.pumpWidget(
      ChatApp(
        core: core,
        network: core,
        account: accounts,
        messages: messages,
        mailbox: FakeMailboxClient()..firstLinkShown = true,
        mailboxPlatform: channel,
        push: FakePushClient(),
        pushHost: host,
      ),
    );
    await tester.pumpAndSettle();
    tester.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    r.NotifyItem item(int conversation, int unread) => r.NotifyItem(
      conversation: _bytes(conversation),
      peer: _bytes(conversation + 1),
      newMessages: 1,
      unread: BigInt.from(unread),
      title: '',
      silenced: false,
    );
    messages.controller.add(r.ChatEvent.notify(items: [item(1, 1)]));
    await tester.pumpAndSettle();
    expect(channel.notifications, isEmpty);
    expect(channel.cancelled, isEmpty);

    channel.onOpenConversation!(0x05050505);
    await tester.pumpAndSettle();
    expect(
      tester.widget<ConversationScreen>(find.byType(ConversationScreen)).peer,
      _bytes(6),
    );
    expect(host.calls, contains('setOpenConversation:${0x05050505}'));
    tester.state<NavigatorState>(find.byType(Navigator).first).pop();
    await tester.pumpAndSettle();
    expect(host.calls.last, 'setOpenConversation:null');

    await tester.pumpWidget(const SizedBox());
    accounts.dispose();
    await core.controller.close();
  }, variant: TargetPlatformVariant.only(TargetPlatform.android));
}

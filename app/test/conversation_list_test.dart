import 'dart:async';
import 'dart:typed_data';
import 'package:chat_app/message/message_bridge.dart';
import 'package:chat_app/message/message_model.dart';
import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/main.dart';
import 'package:chat_app/message/screens/conversation_screen.dart';
import 'package:chat_app/src/rust/api/account.dart' as account;
import 'package:chat_app/src/rust/api/chat.dart' as rust;
import 'package:chat_app/message/screens/conversation_list_screen.dart';
import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'support/conversation_fixture.dart';
import 'support/fake_group_client.dart';
import 'support/fake_message_client.dart';
import 'support/fake_network_client.dart';
import 'account_onboarding_test.dart' show ScreenClient;

void main() {
  late ConversationFixture f;
  setUp(() async {
    f = ConversationFixture();
  });
  tearDown(() async => f.close());
  testWidgets(
    'list controls reach oldest of 225 conversations and return to latest after events',
    (t) async {
      await f.open();
      f.client.conversations = List.generate(
        225,
        (i) => conversation(i + 1, revision: i + 1),
      );
      List<int>? opened;
      await pumpConversation(
        t,
        Scaffold(
          body: ConversationListScreen(
            model: f.model,
            onOpen: (peer) => opened = peer,
          ),
        ),
      );
      final seen = <int>{};
      for (var page = 0; page < 5; page++) {
        expect(f.model.conversations.length, lessThanOrEqualTo(150));
        seen.addAll(f.model.conversations.map((row) => row.id.first));
        if (page == 3) {
          f.client.conversations.add(conversation(226, revision: 226));
          f.client.changed(2);
          f.client.changed(2);
          await t.pumpAndSettle();
          expect(f.model.conversations.first.id.first, 175);
        }
        if (page < 4) {
          expect(f.model.hasOlder, true);
          await t.scrollUntilVisible(
            find.text('이전 대화 더 보기'),
            2000,
            maxScrolls: 100,
          );
          await t.tap(find.text('이전 대화 더 보기'));
          await t.pumpAndSettle();
        }
      }
      expect(seen, containsAll(List.generate(225, (i) => i + 1)));
      final oldest = find.byKey(ValueKey(bytes(1).join(',')));
      await t.scrollUntilVisible(oldest, 2000, maxScrolls: 100);
      await t.tap(oldest);
      expect(opened, bytes(2));
      await t.tap(find.text('최신 대화로 이동'));
      await t.pumpAndSettle();
      expect(f.model.conversations.length, 50);
      final newest = find.byKey(ValueKey(bytes(226).join(',')));
      expect(newest.hitTestable(), findsOneWidget);
      await t.tap(newest);
      expect(opened, bytes(227));
      expect(t.takeException(), isNull);
    },
  );

  testWidgets(
    'a refresh of 150 conversations builds only the tiles near view',
    (t) async {
      await f.open();
      f.client.conversations = List.generate(
        150,
        (i) => _CountedConversation(i + 1),
      );
      await pumpConversation(
        t,
        Scaffold(
          body: ConversationListScreen(model: f.model, onOpen: (_) {}),
        ),
      );
      for (var i = 0; i < 2; i++) {
        unawaited(f.model.loadOlder());
        await t.pumpAndSettle();
      }
      expect(f.model.conversations, hasLength(150));
      _CountedConversation.built = 0;
      f.client.changed(2);
      await t.pumpAndSettle();
      expect(_CountedConversation.built, inInclusiveRange(1, 20));
    },
  );

  testWidgets('replacing a borrowed list projection reloads the new owner', (
    t,
  ) async {
    await f.open();
    await pumpConversation(
      t,
      Scaffold(
        body: ConversationListScreen(model: f.model, onOpen: (_) {}),
      ),
    );
    final replacement = MessageModel(f.client, account: f.accounts);
    await pumpConversation(
      t,
      Scaffold(
        body: ConversationListScreen(model: replacement, onOpen: (_) {}),
      ),
    );
    expect(find.text('fixture'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
    replacement.dispose();
  });
  testWidgets(
    'contact opens offline DM and room disposal leaves shared account and list paging usable',
    (t) async {
      await f.open();
      final core = FakeNetworkClient();
      final client = ScreenClient()
        ..phase = account.AccountPhase.localReady
        ..saved = [
          account.ContactView(
            peerId: bytes(2),
            alias: 'Public contact',
            verified: false,
            newDevice: false,
            deviceUnverified: false,
            introducing: false,
          ),
        ];
      final accounts = AccountModel(client);
      await accounts.open();
      f.client.conversations = List.generate(
        60,
        (i) => conversation(i + 1, revision: i + 1),
      );
      await t.pumpWidget(
        ChatApp(
          core: core,
          network: core,
          account: accounts,
          messages: f.client,
        ),
      );
      await t.pumpAndSettle();
      await t.tap(find.text('\u2068Public contact\u2069'));
      await t.pumpAndSettle();
      await t.tap(find.text('대화 시작'));
      await t.pumpAndSettle();
      final room = t.widget<ConversationScreen>(
        find.byType(ConversationScreen),
      );
      expect(identical(room.model.account, accounts), true);
      expect(identical(room.model.client, f.client), true);
      expect(room.model.ready, true);
      await t.pageBack();
      await t.pumpAndSettle();
      expect(room.model.ready, false);
      expect(accounts.snapshot!.phase, account.AccountPhase.localReady);
      await t.tap(find.byTooltip('취소').first);
      await t.pumpAndSettle();
      expect(find.text('내 기기'), findsOneWidget);
      await t.tap(find.text('대화 및 네트워크 진단'));
      await t.pumpAndSettle();
      expect(find.byTooltip('네트워크 측정'), findsOneWidget);
      await t.tap(find.byType(ListTile).first);
      await t.pumpAndSettle();
      await t.pageBack();
      await t.pumpAndSettle();
      await t.scrollUntilVisible(find.text('이전 대화 더 보기'), 1000);
      await t.tap(find.text('이전 대화 더 보기'));
      await t.pumpAndSettle();
      expect(find.text('이전 대화 더 보기'), findsNothing);
      await t.pumpWidget(const SizedBox());
      accounts.dispose();
      await client.controller.close();
      await core.controller.close();
    },
  );
  testWidgets(
    'list exposes durable last state exact unread and opens selected peer',
    (t) async {
      await f.open();
      List<int>? opened;
      f.client.conversations = [
        ConversationView(
          id: bytes(1),
          peer: bytes(2),
          last: row(1, state: DeliveryState.sentDirect),
          unread: BigInt.parse('9007199254740993'),
          changeRevision: BigInt.one,
        ),
      ];
      await pumpConversation(
        t,
        Scaffold(
          body: ConversationListScreen(
            model: f.model,
            onOpen: (peer) => opened = peer,
          ),
        ),
        scale: 2,
      );
      expect(find.text('전송됨'), findsOneWidget);
      expect(find.text('전달됨'), findsNothing);
      expect(find.textContaining('9007199254740993'), findsOneWidget);
      await t.tap(find.text('Public test message'));
      await t.pump();
      expect(opened, bytes(2));
      expect(t.takeException(), isNull);
    },
  );
  testWidgets('groups and chats share the list and open their own screens', (
    t,
  ) async {
    await f.open();
    final g = GroupFixture();
    await g.open();
    g.client.conversations = [
      groupRow(
        9,
        last: groupMessage(1, body: '9시에 봐요'),
        unread: 2,
        revision: 9,
      ),
      groupRow(
        8,
        title: '',
        last: groupMessage(1, sender: 4, body: '지영', kind: MessageKind.joined),
        revision: 8,
      ),
      groupRow(
        7,
        title: '떠난 모임',
        phase: GroupPhase.leaving,
        last: groupMessage(1, sender: 4, body: '모르는 사람의 글'),
        revision: 7,
      ),
      groupRow(
        6,
        title: '새 모임',
        phase: GroupPhase.joining,
        last: groupMessage(1, sender: me, body: '네!', readBy: 2),
        revision: 6,
      ),
      ConversationView(
        id: bytes(1),
        peer: bytes(2),
        last: groupMessage(1, body: '주말 등산', kind: MessageKind.invite),
        unread: BigInt.one,
        changeRevision: BigInt.one,
      ),
    ];
    final opened = <(String, int)>[];
    await pumpConversation(
      t,
      Scaffold(
        body: ConversationListScreen(
          model: g.model,
          onOpen: (peer) => opened.add(('person', peer.first)),
          onOpenGroup: (group) => opened.add(('group', group.first)),
        ),
      ),
    );
    String iso(String name) => '\u2068$name\u2069';
    for (final text in [
      iso('주말 등산'),
      '${iso('민수')}: 9시에 봐요',
      '미확인 2개',
      '그룹',
      '연락처에 없는 ${iso('지영')}님이 참여했어요',
      '나간 그룹',
      '모르는 사람의 글',
      '참여를 기다리는 중',
      '읽음 2',
      iso('민수'),
      '그룹 초대: ${iso('주말 등산')}',
    ]) {
      await t.scrollUntilVisible(find.text(text), 100);
      expect(find.text(text), findsOneWidget, reason: text);
    }
    expect(find.text('전달됨'), findsNothing);
    await t.tap(find.text(iso('민수')));
    await t.scrollUntilVisible(find.text(iso('주말 등산')), -100);
    await t.tap(find.text(iso('주말 등산')));
    expect(opened, [('person', 2), ('group', 9)]);
    expect(
      find.text(' (4)'),
      findsNWidgets(2),
      reason:
          'who is not in, or '
          'out, does not know the number',
    );
    expect(g.groups.views, 1, reason: 'only the group that waits is read');
    await t.pumpWidget(const SizedBox());
    await g.close();
  });
  testWidgets('the list tells who waits to get in from a device that waits', (
    t,
  ) async {
    const waiting = '참여를 기다리는 중';
    const connecting = '그룹에 연결하는 중이에요. 멤버가 켜지면 이어져요';
    await f.open();
    final g = GroupFixture();
    await g.open();
    g.groups.others[8] = groupNow(phase: GroupPhase.joining, members: []);
    g.groups.others[7] = groupNow(
      phase: GroupPhase.joining,
      connecting: true,
      members: [],
    );
    g.client.conversations = [
      for (final id in [8, 7])
        groupRow(id, phase: GroupPhase.joining, revision: id),
    ];
    Finder row(int id, String text) => find.descendant(
      of: find.byKey(ValueKey(bytes(id).join(','))),
      matching: find.text(text),
    );
    await pumpConversation(
      t,
      Scaffold(
        body: ConversationListScreen(model: g.model, onOpen: (_) {}),
      ),
    );
    expect(row(8, waiting), findsOneWidget);
    expect(row(7, connecting), findsOneWidget);
    expect(find.text(waiting), findsOneWidget);
    expect(find.text(connecting), findsOneWidget);
    // Another own device accepted an invite to the first group too.
    g.groups.others[8] = g.groups.others[7]!;
    g.client.changed(2);
    await t.pumpAndSettle();
    expect(row(8, connecting), findsOneWidget);
    // The list does not guess, and is there also without the answer.
    g.groups.viewFailure = rust.ErrorCode.notAvailable;
    g.client.changed(3);
    await t.pumpAndSettle();
    expect(find.text(waiting), findsNothing);
    expect(find.text(connecting), findsNothing);
    expect(find.byType(ListTile), findsNWidgets(2));
    expect(g.model.error, isNull);
    await t.pumpWidget(const SizedBox());
    await g.close();
  });
  testWidgets(
    'empty list directs contacts and bounded cursor paging loads older conversations',
    (t) async {
      await f.open();
      f.client.conversations = [];
      await pumpConversation(
        t,
        Scaffold(
          body: ConversationListScreen(model: f.model, onOpen: (_) {}),
        ),
      );
      expect(find.text('아직 대화가 없어요'), findsOneWidget);
      f.client.conversations = List.generate(
        60,
        (i) => conversation(i + 1, revision: i + 1),
      );
      unawaited(f.model.reload());
      await t.pumpAndSettle();
      expect(f.model.conversations.length, 50);
      await t.scrollUntilVisible(find.text('이전 대화 더 보기'), 1000);
      await t.tap(find.text('이전 대화 더 보기'));
      await t.pumpAndSettle();
      expect(f.model.conversations.length, 60);
      f.lock();
      await t.pumpAndSettle();
      expect(find.text('fixture'), findsNothing);
    },
  );
}

/// Counts tile builds: a tile reads its conversation's peer for the title.
class _CountedConversation extends ConversationView {
  _CountedConversation(int id)
    : super(
        id: bytes(id),
        peer: bytes(id + 1),
        last: message(1, conversation: id),
        unread: BigInt.zero,
        changeRevision: BigInt.from(id),
      );
  static int built = 0;
  @override
  Uint8List? get peer {
    built++;
    return super.peer;
  }
}

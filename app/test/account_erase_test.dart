import 'dart:io';

import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/screens/devices_screen.dart';
import 'package:chat_app/bootstrap.dart';
import 'package:chat_app/main.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as r;
import 'package:chat_app/push/push_platform.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';

import 'account_onboarding_test.dart' show ScreenClient;
import 'support/fake_mailbox.dart';
import 'support/fake_network_client.dart';
import 'support/fake_push.dart';

const _released = '이 기기는 계정에서 해제됐어요';
const _button = '이 기기를 지우고 다시 연결';
const _changed = '다른 기기에서 목록이 바뀌었어요. 현재 목록을 확인해 주세요.';
const _noRights =
    '이 기기가 현재 목록에 없어요. 목록 확인으로 권한을 되찾을 수 없어요. 신뢰하는 기기를 통해 다시 연결하거나 복구 방법을 확인해 주세요.';

/// A device whose list was replaced by one without it.
class _RevokedClient extends ScreenClient {
  bool leftOut = true;
  bool began = false;
  bool erased = false;
  int erases = 0;
  int retries = 0;
  Object? eraseError;
  Object? countError;
  int unsent = 3;

  @override
  a.AccountView view() {
    final base = super.view();
    if (erased) return base;
    return a.AccountView(
      revision: base.revision,
      phase: a.AccountPhase.conflict,
      publicPeerId: Uint8List(32),
      devices: [],
      contacts: [],
      remoteRecords: [],
      publishIntents: [],
      publication: a.PublicationView(
        canRepublishAccepted: false,
        canReplaceConflict: false,
        leftOut: leftOut,
        state: a.PublicationState.conflict,
        observedSeq: BigInt.two,
        allocatedSeq: BigInt.one,
        conflictHash: Uint8List(32),
        conflict: a.RecordView(
          generation: Uint8List(16),
          issuedAt: BigInt.one,
          expiresAt: BigInt.from(9999999999),
          devices: [],
        ),
        tombstones: [],
        pendingCount: 0,
        pendingNotifications: [],
        gone: [],
      ),
      disclosurePossible: false,
      pendingPairTransactions: [],
      pairResumes: [],
      pendingImportRequiresRemoteRevoke: false,
    );
  }

  void _erased() {
    erased = true;
    phase = a.AccountPhase.unconfigured;
    // The core starts again and counts from the beginning.
    revision = 1;
  }

  /// What opening the empty folder answers.
  Object? openError;
  final folders = <String?>[];

  @override
  Future<void> eraseAccount(String? snapshotDir) async {
    erases++;
    folders.add(snapshotDir);
    if (eraseError case final error?) throw error;
    began = true;
  }

  @override
  Future<void> openAccount() async {
    if (!began || erased) return;
    if (openError case final error?) throw error;
    _erased();
  }

  @override
  Future<a.AccountView> snapshot() async {
    if (began && !erased) {
      throw const r.CoreError(
        code: r.ErrorCode.notAvailable,
        detail: 'account not opened',
      );
    }
    return view();
  }

  int looks = 0;

  /// What the core answers while it holds another list.
  @override
  Future<void> refreshRecord(List<int> peer) async {
    looks++;
    throw const r.CoreError(
      code: r.ErrorCode.recordConflict,
      detail: 'fixture',
    );
  }

  @override
  Future<int> unsentTexts() async {
    if (countError case final error?) throw error;
    return unsent;
  }

  @override
  Future<a.AccountView> retryOpen() async {
    retries++;
    if (openError case final error?) throw error;
    _erased();
    return view();
  }
}

void main() {
  Future<AccountModel> devices(WidgetTester t, _RevokedClient client) async {
    client.revision = 40;
    final model = AccountModel(client, pushHost: FakePushHost());
    await model.open();
    await t.pumpWidget(
      MaterialApp(
        home: DevicesScreen(model: model, onPair: (_) {}),
      ),
    );
    await t.pumpAndSettle();
    addTearDown(() async {
      await t.pumpWidget(const SizedBox());
      model.dispose();
      await client.controller.close();
    });
    return model;
  }

  Future<void> press(WidgetTester t, String text) async {
    await t.ensureVisible(find.text(text));
    await t.tap(find.text(text));
    await t.pumpAndSettle();
  }

  testWidgets('the button stands only where the account took this device out', (
    t,
  ) async {
    final client = _RevokedClient()..leftOut = false;
    await devices(t, client);
    expect(find.text(_released), findsNothing);
    expect(find.text(_button), findsNothing);
    expect(find.text(_noRights), findsOneWidget);
    expect(find.text('이 목록 확인'), findsOneWidget);

    client
      ..leftOut = true
      ..emit();
    await t.pumpAndSettle();
    expect(find.text(_released), findsOneWidget);
    expect(find.text(_button), findsOneWidget);
    expect(find.text('목록 충돌'), findsNothing);
    expect(find.text(_noRights), findsNothing);
    expect(find.text('이 목록 확인'), findsNothing);
  });

  testWidgets('a look at the list adds no question to the notice', (t) async {
    final client = _RevokedClient();
    await devices(t, client);
    await press(t, '목록 다시 확인');
    expect(client.looks, 1);
    expect(find.text(_released), findsOneWidget);
    expect(find.text(_changed), findsNothing);

    client
      ..leftOut = false
      ..emit();
    await t.pumpAndSettle();
    await press(t, '목록 다시 확인');
    expect(find.text(_changed), findsOneWidget);
  });

  testWidgets('nothing goes without the second press', (t) async {
    final client = _RevokedClient();
    await devices(t, client);
    await press(t, _button);
    expect(client.erases, 0);
    final dialog = find.byType(AlertDialog);
    for (final text in [
      '대화가 모두 지워져요',
      '이 기기에만 있는 대화는 되찾을 수 없어요',
      '전달이 끝나지 않은 글 3개도',
      '해제한 적이 없다면 지우기 전에 다른 내 기기에서 기기 목록을 확인해 주세요',
    ]) {
      expect(
        find.descendant(of: dialog, matching: find.textContaining(text)),
        findsOneWidget,
      );
    }
    await press(t, '취소');
    expect(client.erases, 0);

    client.unsent = 0;
    await press(t, _button);
    expect(find.text('전달이 끝나지 않은 글은 없어요.'), findsOneWidget);
    await t.tapAt(const Offset(5, 5));
    await t.pumpAndSettle();
    expect(dialog, findsNothing);
    expect(client.erases, 0);

    client.countError = const r.CoreError(
      code: r.ErrorCode.storageCorrupt,
      detail: 'fixture',
    );
    await press(t, _button);
    expect(find.textContaining('확인하지 못했어요'), findsOneWidget);
    await press(t, '모두 지우기');
    expect(client.erases, 1);
  });

  testWidgets('a refusal keeps the account and says so', (t) async {
    final client = _RevokedClient()
      ..eraseError = const r.CoreError(
        code: r.ErrorCode.recordUnavailable,
        detail: 'fixture',
      );
    final model = await devices(t, client);
    await press(t, _button);
    await press(t, '모두 지우기');
    expect(client.erases, 1);
    expect(model.erasures, 0);
    expect(model.busy, isFalse);
    expect(model.snapshot!.phase, a.AccountPhase.conflict);
    expect(find.text('기기 목록을 확인할 수 없어요. 연결 상태를 확인해 주세요.'), findsOneWidget);
    expect(find.text(_button), findsOneWidget);
  });

  testWidgets(
    'the erase gets the folder of the extension',
    (t) async {
      final client = _RevokedClient();
      await devices(t, client);
      await press(t, _button);
      await press(t, '모두 지우기');
      expect(client.folders, ['/group']);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );

  testWidgets(
    'without that folder nothing is erased on iOS',
    (t) async {
      final client = _RevokedClient();
      final model = AccountModel(
        client,
        pushHost: FakePushHost()..groupDir = null,
      );
      await model.open();
      await model.erase();
      expect(client.erases, 0);
      expect(model.snapshot!.phase, a.AccountPhase.conflict);
      expect(model.error, '계정 작업을 완료할 수 없어요. 다시 시도해 주세요.');
      model.dispose();
      await client.controller.close();
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );

  /// The whole app over a revoked device, on its page of devices.
  Future<(FakeMailboxPlatform, FakePushHost, FakePushClient)> app(
    WidgetTester t,
    _RevokedClient client, {
    bool ownsAutostart = true,
  }) async {
    client.revision = 40;
    final platform = FakeMailboxPlatform();
    final host = FakePushHost()..state = NotificationPermission.granted;
    final push = FakePushClient();
    final core = FakeNetworkClient();
    final model = AccountModel(client, pushHost: host);
    await model.open();
    await t.pumpWidget(
      AccountGate(
        model: model,
        child: ChatApp(
          core: core,
          account: model,
          mailbox: FakeMailboxClient(),
          mailboxPlatform: platform,
          push: push,
          pushHost: host,
          ownsAutostart: ownsAutostart,
        ),
      ),
    );
    await t.pumpAndSettle();
    addTearDown(() async {
      await t.pumpWidget(const SizedBox());
      await client.controller.close();
      await core.controller.close();
    });
    expect(platform.calls, isNot(contains('setMailbox:false')));
    expect(host.calls, isNot(contains('clearNotifications')));
    expect(find.textContaining(_released), findsOneWidget);
    await press(t, '내 기기');
    return (platform, host, push);
  }

  testWidgets('after it the app is on its first page without a restart', (
    t,
  ) async {
    final client = _RevokedClient();
    final (platform, host, push) = await app(t, client);
    final before = t.state(find.byType(ChatApp));
    host.calls.clear();
    await press(t, _button);
    await press(t, '모두 지우기');
    expect(t.state(find.byType(ChatApp)), isNot(same(before)));
    expect(find.byType(DevicesScreen), findsNothing);
    expect(find.text('새 계정 만들기'), findsOneWidget);
    expect(
      platform.calls,
      containsAll(['setMailbox:false', 'setAutostart:false']),
    );
    expect(host.calls, contains('clearNotifications'));
    // A room that was open is not on the screen any more.
    expect(host.calls, contains('setOpenConversation:null'));
    expect(push.calls, ['forget:/group']);
  });

  testWidgets('invite links go on after it', (t) async {
    final client = _RevokedClient();
    await app(t, client);
    Future<Object?> link() async {
      const codec = StandardMethodCodec();
      ByteData? answer;
      await t.binding.defaultBinaryMessenger.handlePlatformMessage(
        'chat_app/account_storage',
        codec.encodeMethodCall(
          const MethodCall('identityInvite', 'chatproject:identity-invite/x'),
        ),
        (data) => answer = data,
      );
      return answer == null ? null : codec.decodeEnvelope(answer!);
    }

    expect(await link(), isTrue);
    await press(t, _button);
    await press(t, '모두 지우기');
    expect(find.text('새 계정 만들기'), findsOneWidget);
    expect(await link(), isTrue);
  });

  for (final code in [
    r.ErrorCode.eraseIncomplete,
    r.ErrorCode.notAvailable,
    r.ErrorCode.storageFull,
  ]) {
    testWidgets('an error after the erase began can be tried again, '
        '${code.name}', (t) async {
      final client = _RevokedClient()
        ..openError = r.CoreError(code: code, detail: 'fixture');
      await app(t, client);
      await press(t, _button);
      await press(t, '모두 지우기');
      expect(find.byType(ChatApp), findsNothing);
      expect(find.text(_button), findsNothing);
      // The core gives this code whenever its mark is there.
      final says = code == r.ErrorCode.eraseIncomplete;
      expect(
        find.textContaining('지우는 일이 아직 끝나지 않았어요'),
        says ? findsOneWidget : findsNothing,
      );
      expect(find.textContaining('잠금을 해제'), findsNothing);
      if (says) expect(find.text('계정 보호 저장을 열 수 없어요.'), findsNothing);
      await press(t, '다시 시도');
      expect(find.text('다시 시도'), findsOneWidget);
      client.openError = null;
      await press(t, '다시 시도');
      expect(client.retries, 2);
      expect(find.text('새 계정 만들기'), findsOneWidget);
    });
  }

  for (final remembers in [true, false]) {
    test('a second app leaves the setting of the usual one, '
        'remembers=$remembers', () async {
      TestWidgetsFlutterBinding.ensureInitialized();
      debugDefaultTargetPlatformOverride = TargetPlatform.windows;
      addTearDown(() => debugDefaultTargetPlatformOverride = null);
      const channel = MethodChannel('chat_app/mailbox');
      final calls = <MethodCall>[];
      final messenger =
          TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
            ..setMockMethodCallHandler(channel, (call) async {
              calls.add(call);
              return true;
            });
      addTearDown(() => messenger.setMockMethodCallHandler(channel, null));
      final core = FakeNetworkClient();
      final app =
          await bootstrap(
                remembers
                    ? []
                    : [
                        '--data-dir',
                        Platform.isWindows ? 'C:/other' : '/other',
                      ],
                initializeRust: () async {},
                createClient: (_) => core,
              )
              as ChatApp;
      await app.mailboxPlatform.setMailbox(false);
      expect(
        calls.single.arguments,
        remembers ? false : {'on': false, 'remember': false},
      );
      await core.controller.close();
    });
  }

  testWidgets('an erase that stopped half way is ended by the locked page', (
    t,
  ) async {
    final client = _RevokedClient()
      ..eraseError = const r.CoreError(
        code: r.ErrorCode.eraseIncomplete,
        detail: 'fixture',
      );
    final (platform, _, _) = await app(t, client, ownsAutostart: false);
    await press(t, _button);
    await press(t, '모두 지우기');
    expect(find.byType(ChatApp), findsNothing);
    await press(t, '다시 시도');
    expect(client.retries, 1);
    expect(find.text('새 계정 만들기'), findsOneWidget);
    expect(platform.calls, contains('setMailbox:false'));
    expect(
      platform.calls,
      isNot(contains('setAutostart:false')),
      reason: 'the login entry is of the account in the usual folder',
    );
  });
}

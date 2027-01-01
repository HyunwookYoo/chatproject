import 'dart:async';
import 'package:chat_app/account/account_client.dart';
import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/account_routes.dart';
import 'package:chat_app/account/sensitive_screen.dart';
import 'package:chat_app/account/screens/recover_screen.dart';
import 'package:chat_app/push/push_model.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as r;
import 'package:flutter/foundation.dart' show listEquals;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter/scheduler.dart';
import 'package:flutter_test/flutter_test.dart';

import 'support/fake_push.dart';

// Public invalid fixture words, never a real mnemonic.
class ScreenClient implements AccountClient {
  final remoteConfirmations = <(List<int>, List<int>)>[];
  @override
  Future<void> confirmRemoteRecord(List<int> peer, List<int> hash) async {
    remoteConfirmations.add((List.of(peer), List.of(hash)));
    check();
  }

  final connectedPeers = <List<int>>[];
  bool proofFails = false;
  @override
  Future<void> connectAccount(List<int> peer) async {
    connectedPeers.add(List.of(peer));
    if (proofFails) {
      throw const r.CoreError(
        code: r.ErrorCode.authFailed,
        detail: 'public failed proof fixture',
      );
    }
    saved = saved
        .map(
          (c) => a.ContactView(
            peerId: c.peerId,
            alias: c.alias,
            verified: c.verified,
            newDevice: c.newDevice,
            deviceUnverified: false,
            introducing: false,
          ),
        )
        .toList();
    emit();
  }

  final controller = StreamController<r.ChatEvent>.broadcast(sync: true);
  a.AccountPhase phase = a.AccountPhase.unconfigured;
  int revision = 1,
      begins = 0,
      cancels = 0,
      confirms = 0,
      recoveries = 0,
      accepts = 0,
      verifications = 0;
  r.ErrorCode? failure;
  List<String> answers = [];
  List<a.ContactView> saved = [];
  Completer<a.RecoveryDisplay>? pending;
  Completer<void>? cancelWait;
  Completer<void>? confirmWait;
  Completer<a.SafetyDisplay>? safetyWait;
  final safetyRequests = <(List<int>, List<int>)>[];
  final canceledFlows = <List<int>>[];
  List<a.RemoteRecordView> remoteRecords = [];
  List<int>? verifiedPeer, verifiedDigest;
  Uint8List? localPeer;
  Uint8List? nextFlow;
  a.PublishProgress? progress;
  final refreshed = <List<int>>[];
  Completer<void>? refreshWait;
  @override
  Future<void> refreshRecord(List<int> peer) async {
    refreshed.add(List.of(peer));
    await refreshWait?.future;
    check();
  }

  final dismissed = <(List<int>, List<int>)>[];
  @override
  Future<void> dismissNewDevice(List<int> peer, List<int> shown) async {
    dismissed.add((List.of(peer), List.of(shown)));
    check();
  }

  List<a.GoneDevice> gone = [];
  final closed = <a.GoneDevice>[];
  @override
  Future<void> dismissGoneDevices(List<a.GoneDevice> shown) async {
    check();
    closed.addAll(shown);
    gone = [...gone.where((device) => !shown.contains(device))];
    emit();
  }

  int nudged = 0;
  Completer<void>? nudgeWait;
  @override
  Future<void> nudgeMyRecord() async {
    nudged++;
    await nudgeWait?.future;
    check();
  }

  final flow = Uint8List.fromList(List.filled(16, 7));
  a.AccountView view() => a.AccountView(
    revision: BigInt.from(revision),
    phase: phase,
    publicPeerId: phase == a.AccountPhase.unconfigured
        ? null
        : localPeer ?? Uint8List(32),
    devices: [],
    contacts: saved,
    remoteRecords: remoteRecords,
    publishIntents: [],
    publication: a.PublicationView(
      canRepublishAccepted: false,
      canReplaceConflict: false,
      leftOut: false,
      state: a.PublicationState.pending,
      observedSeq: BigInt.zero,
      allocatedSeq: BigInt.one,
      tombstones: [],
      pendingCount: 1,
      pendingNotifications: [],
      gone: gone,
      progress: progress,
    ),
    disclosurePossible: false,
    pendingPairTransactions: [],
    pairResumes: [],
    pendingImportRequiresRemoteRevoke: false,
  );
  void emit() {
    revision++;
    controller.add(
      r.ChatEvent.accountChanged(revision: BigInt.from(revision), view: view()),
    );
  }

  void check() {
    if (failure != null) {
      throw r.CoreError(code: failure!, detail: 'PUBLIC_RAW_DETAIL');
    }
  }

  @override
  Stream<r.ChatEvent> events() => controller.stream;
  @override
  Future<void> openAccount() async {}
  @override
  Future<a.AccountView> snapshot() async => view();
  @override
  Future<a.AccountView> retryOpen() => snapshot();
  @override
  Future<a.RecoveryDisplay> beginCreate() async {
    begins++;
    return pending == null ? display() : pending!.future;
  }

  a.RecoveryDisplay display() => a.RecoveryDisplay(
    flow: nextFlow ?? flow,
    words: List.generate(24, (i) => 'public-marker-${i + 1}'),
    positions: Uint8List.fromList([1, 9, 24]),
  );
  @override
  Future<void> cancelCreate(List<int> id) async {
    canceledFlows.add(List.of(id));
    cancels++;
    await cancelWait?.future;
  }

  @override
  Future<void> confirmCreate(List<int> id, List<String> input) async {
    confirms++;
    answers = List.of(input);
    await confirmWait?.future;
    check();
    phase = a.AccountPhase.publishPending;
    emit();
  }

  @override
  Future<void> recover(String words, bool replacement) async {
    recoveries++;
    check();
    phase = a.AccountPhase.publishPending;
    saved = [];
    emit();
  }

  @override
  Future<a.InvitePreview> parseInvite(String input, BigInt now) async {
    check();
    return a.InvitePreview(
      peerId: Uint8List.fromList(List.filled(32, 1)),
      installation: a.DeviceView(
        installationId: Uint8List(16),
        transportPublicKey: Uint8List(32),
        kind: a.DeviceKind.mobile,
      ),
      displayName: '친구\u202ePUBLIC',
      issuedAt: BigInt.zero,
      expiresAt: BigInt.from(9999999999),
    );
  }

  final myNames = <String?>[];
  @override
  Future<a.ContactView> acceptInvite(
    String input,
    String alias,
    String? myName,
  ) async {
    accepts++;
    myNames.add(myName);
    check();
    final contact = saved.isEmpty
        ? a.ContactView(
            peerId: Uint8List.fromList(List.filled(32, 1)),
            alias: alias,
            verified: false,
            newDevice: false,
            deviceUnverified: false,
            introducing: false,
          )
        : saved.first;
    saved = [contact];
    emit();
    return contact;
  }

  final renamed = <(List<int>, String)>[];
  @override
  Future<void> renameContact(List<int> peer, String name) async {
    renamed.add((List.of(peer), name));
    check();
    saved = [
      for (final c in saved)
        listEquals(c.peerId, peer)
            ? a.ContactView(
                peerId: c.peerId,
                alias: name,
                verified: c.verified,
                newDevice: c.newDevice,
                deviceUnverified: c.deviceUnverified,
                introducing: c.introducing,
              )
            : c,
    ];
    emit();
  }

  final deleted = <List<int>>[];
  @override
  Future<void> deleteContact(List<int> peer) async {
    deleted.add(List.of(peer));
    check();
    saved = saved.where((c) => !listEquals(c.peerId, peer)).toList();
    emit();
  }

  @override
  Future<String> createSingleUseInvite(String? name) async {
    check();
    return 'SINGLE_INVITE';
  }

  @override
  Future<String> createInvite(String? name) async {
    check();
    return 'PUBLIC_INVITE';
  }

  @override
  Future<a.SafetyDisplay> safetyDisplay(List<int> local, List<int> peer) async {
    safetyRequests.add((List.of(local), List.of(peer)));
    if (safetyWait != null) return safetyWait!.future;
    return a.SafetyDisplay(
      digest: Uint8List.fromList(List.generate(32, (i) => i)),
      groups: List.generate(
        32,
        (i) => i.toRadixString(16).padLeft(2, '0'),
      ).join(),
      qr: 'PUBLIC_SAFETY',
    );
  }

  @override
  Future<void> confirmSafety(List<int> peer, List<int> digest) async {
    verifications++;
    verifiedPeer = List.of(peer);
    verifiedDigest = List.of(digest);
    expect(digest, List.generate(32, (i) => i));
    check();
    saved = [
      a.ContactView(
        peerId: Uint8List.fromList(peer),
        alias: saved.first.alias,
        verified: true,
        newDevice: false,
        deviceUnverified: false,
        introducing: false,
      ),
    ];
    emit();
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Future<AccountModel> mountAccount(
  WidgetTester t,
  ScreenClient c, {
  double scale = 1,
  PushModel? push,
}) async {
  TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
      .setMockMethodCallHandler(
        const MethodChannel('chat_app/account_storage'),
        (_) async => null,
      );
  final m = AccountModel(c);
  await m.open();
  await t.pumpWidget(
    MaterialApp(
      home: MediaQuery(
        data: MediaQueryData(textScaler: TextScaler.linear(scale)),
        child: AccountRoutes(
          model: m,
          push: push,
          child: const Text('diagnostic host'),
        ),
      ),
    ),
  );
  await t.pumpAndSettle();
  addTearDown(() async {
    await t.pumpWidget(const SizedBox());
    await t.pumpAndSettle();
    m.dispose();
    await c.controller.close();
  });
  return m;
}

Future<void> tapText(WidgetTester t, String label) async {
  await t.ensureVisible(find.text(label).last);
  await t.tap(find.text(label).last);
  await t.pumpAndSettle();
}

int fixtureFrame = 10;

Future<void> completeSensitiveRaster(WidgetTester t) async {
  t.binding.platformDispatcher.onReportTimings?.call([
    FrameTiming(
      vsyncStart: 0,
      buildStart: 1,
      buildFinish: 2,
      rasterStart: 3,
      rasterFinish: 4,
      rasterFinishWallTime: 5,
      frameNumber: fixtureFrame - 1,
    ),
  ]);
  await t.pump();
}

void main() {
  testWidgets('a new invite allows one account unless reuse is selected', (
    t,
  ) async {
    final client = ScreenClient()..phase = a.AccountPhase.active;
    await mountAccount(t, client);
    await tapText(t, '초대 붙여넣기');
    await tapText(t, '내 초대 만들기');
    expect(find.text('SINGLE_INVITE'), findsOneWidget);
    expect(find.textContaining('링크를 가진 사람은 누구나'), findsOneWidget);
    await tapText(t, '여러 계정에 초대 허용');
    expect(find.text('SINGLE_INVITE'), findsNothing);
    expect(find.textContaining('여러 사람이 같은 초대'), findsOneWidget);
    await tapText(t, '내 초대 만들기');
    expect(find.text('PUBLIC_INVITE'), findsOneWidget);
    await tapText(t, '여러 계정에 초대 허용');
    expect(find.text('PUBLIC_INVITE'), findsNothing);
  });

  testWidgets('preview sends my name and checks 64 bytes', (t) async {
    final c = ScreenClient()..phase = a.AccountPhase.active;
    await mountAccount(t, c);
    Future<void> preview() async {
      await tapText(t, '초대 붙여넣기');
      expect(find.textContaining('한 계정만 초대해요'), findsOneWidget);
      await t.enterText(find.byType(TextField), 'PUBLIC_INVITE');
      await tapText(t, '초대 확인');
    }

    final myName = find.widgetWithText(TextField, '상대에게 보일 내 이름');
    await preview();
    expect(myName, findsOneWidget);
    expect(find.text('비워 두면 이름 없이 추가돼요.'), findsOneWidget);
    expect(t.widget<TextField>(myName).textDirection, TextDirection.ltr);
    await t.enterText(myName, '가' * 21 + 'ab');
    await tapText(t, '연락처 추가');
    expect(c.accepts, 0);
    expect(find.text('이름은 UTF-8 64바이트까지 입력할 수 있어요.'), findsOneWidget);
    await t.enterText(myName, '가' * 21 + 'a');
    await tapText(t, '연락처 추가');
    expect(c.myNames, ['가' * 21 + 'a']);

    await preview();
    await tapText(t, '연락처 추가');
    expect(c.myNames.last, isNull, reason: 'empty: added without a name');
  });

  testWidgets(
    'contact conflict consent pins selected peer and displayed hash',
    (t) async {
      final peer = Uint8List.fromList(List.filled(32, 8));
      final hash = Uint8List.fromList(List.filled(32, 19));
      final c = ScreenClient()..phase = a.AccountPhase.active;
      c.saved = [
        a.ContactView(
          peerId: peer,
          alias: '상대 A',
          verified: true,
          newDevice: false,
          deviceUnverified: true,
          introducing: false,
        ),
      ];
      c.remoteRecords = [
        a.RemoteRecordView(
          peer: peer,
          acceptedGeneration: Uint8List(16),
          acceptedHash: Uint8List(32),
          conflictReturns: false,
          conflictHash: hash,
          cached: false,
          conflict: a.RecordView(
            generation: Uint8List.fromList(List.filled(16, 3)),
            issuedAt: BigInt.one,
            expiresAt: BigInt.from(9999999999),
            devices: [
              a.DeviceView(
                installationId: Uint8List.fromList(List.filled(32, 9)),
                transportPublicKey: Uint8List(32),
                kind: a.DeviceKind.mobile,
              ),
            ],
          ),
        ),
      ];
      await mountAccount(t, c);
      await t.tap(find.textContaining('상대 A'));
      await t.pumpAndSettle();
      expect(find.textContaining('계정 세대가 바뀌었어요'), findsOneWidget);
      const returns = '전에 목록에서 빠졌던 기기가 다시 들어 있어요. 상대에게 직접 확인해 주세요.';
      expect(find.text(returns), findsNothing);
      final shown = c.remoteRecords.single;
      c.remoteRecords = [
        a.RemoteRecordView(
          peer: peer,
          acceptedGeneration: shown.conflict!.generation,
          acceptedHash: Uint8List(32),
          conflictReturns: true,
          conflictHash: hash,
          cached: false,
          conflict: shown.conflict,
        ),
      ];
      c.emit();
      await t.pumpAndSettle();
      expect(find.textContaining('계정 세대가 바뀌었어요'), findsNothing);
      expect(find.text(returns), findsOneWidget);
      await tapText(t, '이 목록 확인');
      c.failure = r.ErrorCode.recordConflict;
      await tapText(t, '확인한 목록 적용');
      expect(c.remoteConfirmations, hasLength(1));
      expect(c.remoteConfirmations.single.$1, peer);
      expect(c.remoteConfirmations.single.$2, hash);
      expect(find.text('현재 기기 인증됨'), findsNothing);
      expect(find.textContaining('다른 기기에서 목록이 바뀌었어요'), findsOneWidget);
    },
  );
  testWidgets(
    'coherent proof cache snapshots resist late events and contact switching',
    (t) async {
      final aPeer = Uint8List.fromList(List.filled(32, 8));
      final bPeer = Uint8List.fromList(List.filled(32, 9));
      final c = ScreenClient()..phase = a.AccountPhase.active;
      a.ContactView contact(Uint8List peer, String alias, bool unverified) =>
          a.ContactView(
            peerId: peer,
            alias: alias,
            verified: true,
            newDevice: false,
            deviceUnverified: unverified,
            introducing: false,
          );
      c.saved = [contact(aPeer, '상대 A', true), contact(bPeer, '상대 B', true)];
      await mountAccount(t, c);
      await t.tap(find.textContaining('상대 A'));
      await t.pumpAndSettle();
      final old = c.view();
      c.controller.add(
        const r.ChatEvent.accountAuthChanged(
          peerId: 'other',
          installationId: 'other',
          ready: true,
        ),
      );
      c.controller.add(const r.ChatEvent.accountCacheUsed(peerId: 'other'));
      await t.pumpAndSettle();
      expect(find.text('현재 기기 인증됨'), findsNothing);
      c.saved = [contact(aPeer, '상대 A', false), contact(bPeer, '상대 B', true)];
      c.remoteRecords = [
        a.RemoteRecordView(
          peer: aPeer,
          acceptedGeneration: Uint8List(16),
          acceptedHash: Uint8List(32),
          conflictReturns: false,
          cached: true,
        ),
      ];
      c.emit();
      c.controller.add(
        r.ChatEvent.accountChanged(revision: old.revision, view: old),
      );
      await t.pumpAndSettle();
      expect(find.text('현재 기기 인증됨'), findsOneWidget);
      expect(find.textContaining('저장된 기기 목록으로 인증했어요'), findsOneWidget);
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      await t.tap(find.textContaining('상대 B'));
      await t.pumpAndSettle();
      expect(find.text('현재 기기 인증됨'), findsNothing);
      expect(find.textContaining('저장된 기기 목록으로 인증했어요'), findsNothing);
      c.saved = [contact(aPeer, '상대 A', true), contact(bPeer, '상대 B', true)];
      c.remoteRecords = [];
      c.emit();
      await t.pumpAndSettle();
      expect(find.text('현재 기기 인증됨'), findsNothing);
    },
  );
  for (final fails in [false, true]) {
    testWidgets(
      'contact route deliberately starts real model account proof fails=$fails',
      (t) async {
        final c = ScreenClient()
          ..phase = a.AccountPhase.active
          ..proofFails = fails;
        c.saved = [
          a.ContactView(
            peerId: Uint8List.fromList(List.filled(32, 8)),
            alias: '선택한 상대',
            verified: true,
            newDevice: false,
            deviceUnverified: true,
            introducing: false,
          ),
        ];
        await mountAccount(t, c);
        await t.tap(find.textContaining('선택한 상대'));
        await t.pumpAndSettle();
        expect(find.text('현재 기기 인증'), findsOneWidget);
        await tapText(t, '현재 기기 인증');
        expect(c.connectedPeers, [List.filled(32, 8)]);
        expect(find.text('현재 기기 인증됨'), fails ? findsNothing : findsOneWidget);
        expect(
          find.text('기기 목록을 확인하지 못했어요'),
          fails ? findsOneWidget : findsNothing,
        );
        await t.pumpWidget(const SizedBox());
      },
    );
  }
  testWidgets(
    'recovery consent warns paired devices retain signing keys without phrase',
    (t) async {
      await t.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RecoverScreen(busy: false, onRecover: (_) async {}),
          ),
        ),
      );
      expect(find.textContaining('문구를 받은 적이 없어도'), findsOneWidget);
      expect(find.textContaining('계정 서명 키 사본'), findsOneWidget);
      expect(find.textContaining('새 계정 ID'), findsOneWidget);
      expect(find.text('계정 ID는 돌아오지만 내 연락처와 대화 기록은 돌아오지 않아요'), findsOneWidget);
      expect(
        t
            .widget<FilledButton>(find.widgetWithText(FilledButton, '계정 복구'))
            .onPressed,
        isNull,
      );
    },
  );
  setUp(() {
    fixtureFrame = 10;
    SensitiveScreen.frameNumberForTesting = () => fixtureFrame++;
  });
  tearDown(() => SensitiveScreen.frameNumberForTesting = null);
  for (final dispose in [false, true]) {
    testWidgets(
      'deferred invalid confirmation ${dispose ? 'disposal' : 'back'} eventually cancels exact native flow',
      (t) async {
        final c = ScreenClient()..confirmWait = Completer<void>();
        final m = await mountAccount(t, c);
        await tapText(t, '새 계정 만들기');
        await tapText(t, '적어 두었어요');
        expect(find.textContaining('공개키와 기기 목록'), findsOneWidget);
        await tapText(t, '확인하고 계정 만들기');
        expect(c.confirms, 1);
        expect(m.busy, isTrue);
        if (dispose) {
          await t.pumpWidget(const SizedBox());
          await t.pumpAndSettle();
        } else {
          await t.binding.handlePopRoute();
          await t.pumpAndSettle();
          expect(find.text('새 계정 만들기'), findsOneWidget);
        }
        expect(c.cancels, 0);
        c.confirmWait!.completeError(
          const r.CoreError(
            code: r.ErrorCode.invalidRecovery,
            detail: 'PUBLIC_INVALID_ANSWERS',
          ),
        );
        await t.pumpAndSettle();
        expect(c.cancels, 1);
        expect(c.canceledFlows, [c.flow]);
        expect(m.recoveryDisplay, isNull);
        expect(m.snapshot!.phase, a.AccountPhase.unconfigured);
        expect(c.controller.hasListener, isTrue);
      },
    );
    testWidgets(
      'abandoned successful confirmation ${dispose ? 'disposal' : 'back'} is never rolled back',
      (t) async {
        final c = ScreenClient()..confirmWait = Completer<void>();
        final m = await mountAccount(t, c);
        await tapText(t, '새 계정 만들기');
        await tapText(t, '적어 두었어요');
        await tapText(t, '확인하고 계정 만들기');
        if (dispose) {
          await t.pumpWidget(const SizedBox());
          await t.pumpAndSettle();
        } else {
          await t.binding.handlePopRoute();
          await t.pumpAndSettle();
          expect(find.text('새 계정 만들기'), findsOneWidget);
        }
        c.confirmWait!.complete();
        await t.pumpAndSettle();
        expect(c.cancels, 0);
        expect(m.snapshot!.phase, a.AccountPhase.publishPending);
        expect(m.recoveryDisplay, isNull);
      },
    );
  }
  testWidgets(
    'deferred failed confirmation cleanup cannot clear or error a replacement route',
    (t) async {
      final c = ScreenClient()
        ..confirmWait = Completer<void>()
        ..cancelWait = Completer<void>();
      final m = await mountAccount(t, c);
      await tapText(t, '새 계정 만들기');
      await tapText(t, '적어 두었어요');
      await tapText(t, '확인하고 계정 만들기');
      await tapText(t, '취소');
      c.confirmWait!.completeError(
        const r.CoreError(
          code: r.ErrorCode.invalidRecovery,
          detail: 'PUBLIC_INVALID_ANSWERS',
        ),
      );
      await t.pumpAndSettle();
      expect(c.cancels, 1);
      expect(c.canceledFlows, [c.flow]);
      c.nextFlow = Uint8List.fromList(List.filled(16, 8));
      await tapText(t, '새 계정 만들기');
      final replacement = m.recoveryDisplay;
      expect(replacement!.flow, c.nextFlow);
      c.cancelWait!.completeError(
        const r.CoreError(
          code: r.ErrorCode.notAvailable,
          detail: 'PUBLIC_CANCEL_FAILED',
        ),
      );
      await t.pumpAndSettle();
      expect(m.recoveryDisplay, same(replacement));
      expect(m.errorCode, isNull);
      expect(find.textContaining('취소하지 못했어요'), findsNothing);
      expect(find.text('1. public-marker-1'), findsOneWidget);
    },
  );

  test(
    'abandoned cleanup cannot clear a replacement display or set its error',
    () async {
      final c = ScreenClient()
        ..pending = Completer<a.RecoveryDisplay>()
        ..cancelWait = Completer<void>();
      final m = AccountModel(c);
      await m.open();
      final abandoned = m.beginCreate();
      m.clearSecrets();
      c.pending!.complete(c.display());
      await Future<void>.delayed(Duration.zero);
      expect(c.cancels, 1);
      c.pending = null;
      c.nextFlow = Uint8List.fromList(List.filled(16, 8));
      final replacement = await m.beginCreate();
      expect(replacement!.flow, c.nextFlow);
      c.cancelWait!.completeError(
        const r.CoreError(
          code: r.ErrorCode.notAvailable,
          detail: 'PUBLIC_RAW_DETAIL',
        ),
      );
      expect(await abandoned, isNull);
      expect(m.recoveryDisplay, same(replacement));
      expect(m.errorCode, isNull);
      m.dispose();
      await c.controller.close();
    },
  );
  testWidgets(
    'native failure cancels generated words instead of retaining them',
    (t) async {
      final c = ScreenClient();
      final m = await mountAccount(t, c);
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(
            const MethodChannel('chat_app/account_storage'),
            (_) async => throw PlatformException(code: 'PUBLIC_FAILURE'),
          );
      await tapText(t, '새 계정 만들기');
      expect(find.textContaining('public-marker'), findsNothing);
      expect(m.recoveryDisplay, isNull);
      expect(c.cancels, 1);
      expect(find.textContaining('보호할 수 없어요'), findsOneWidget);
    },
  );
  testWidgets(
    'background discards entered recovery text; resume starts empty',
    (t) async {
      final c = ScreenClient();
      await mountAccount(t, c);
      await tapText(t, '복구 문구로 복구');
      await t.enterText(find.byType(TextField), 'PUBLIC_INPUT_MARKER');
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await t.pumpAndSettle();
      expect(find.byType(TextField), findsNothing);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      await tapText(t, '복구 문구로 복구');
      expect(
        t.widget<TextField>(find.byType(TextField)).controller!.text,
        isEmpty,
      );
      expect(c.recoveries, 0);
    },
  );
  testWidgets(
    'confirmation keyboard and semantics follow actual requested positions',
    (t) async {
      final c = ScreenClient();
      await mountAccount(t, c);
      await tapText(t, '새 계정 만들기');
      await tapText(t, '적어 두었어요');
      final h = t.ensureSemantics();
      final fields = t.widgetList<TextField>(find.byType(TextField)).toList();
      expect(fields.map((f) => f.decoration!.labelText), [
        '1번째 단어',
        '9번째 단어',
        '24번째 단어',
      ]);
      await t.tap(find.byType(TextField).first);
      await t.pump();
      final first = t
          .widgetList<EditableText>(find.byType(EditableText))
          .toList();
      expect(first[0].focusNode.hasFocus, isTrue);
      await t.sendKeyEvent(LogicalKeyboardKey.tab);
      await t.pump();
      expect(first[1].focusNode.hasFocus, isTrue);
      await t.sendKeyEvent(LogicalKeyboardKey.tab);
      await t.pump();
      expect(first[2].focusNode.hasFocus, isTrue);
      final semantics = t
          .getSemantics(find.byType(Scaffold).last)
          .toStringDeep();
      expect(
        semantics.indexOf('1번째 단어'),
        lessThan(semantics.indexOf('9번째 단어')),
      );
      expect(
        semantics.indexOf('9번째 단어'),
        lessThan(semantics.indexOf('24번째 단어')),
      );
      h.dispose();
    },
  );

  testWidgets(
    'background during pending begin discards late words and cancels flow',
    (t) async {
      final c = ScreenClient()..pending = Completer<a.RecoveryDisplay>();
      final m = await mountAccount(t, c);
      await t.tap(find.text('새 계정 만들기'));
      await t.pump();
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await t.pump();
      c.pending!.complete(c.display());
      await t.pumpAndSettle();
      expect(c.cancels, 1);
      expect(m.recoveryDisplay, isNull);
      expect(find.textContaining('public-marker'), findsNothing);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      expect(find.text('새 계정 만들기'), findsOneWidget);
    },
  );

  testWidgets(
    'background cancels create and retains native concealment until resume',
    (t) async {
      final c = ScreenClient();
      final m = await mountAccount(t, c);
      final calls = <bool>[];
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(
            const MethodChannel('chat_app/account_storage'),
            (call) async {
              calls.add(call.arguments as bool);
              return null;
            },
          );
      await tapText(t, '새 계정 만들기');
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await t.pumpAndSettle();
      expect(c.cancels, 1);
      expect(m.recoveryDisplay, isNull);
      expect(find.textContaining('public-marker'), findsNothing);
      expect(calls.last, isTrue);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      await completeSensitiveRaster(t);
      expect(calls.last, isFalse);
      expect(find.textContaining('public-marker'), findsNothing);
      expect(find.text('새 계정 만들기'), findsOneWidget);
    },
  );
  testWidgets('native protection failure withholds sensitive child', (t) async {
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
          const MethodChannel('chat_app/account_storage'),
          (_) async => throw PlatformException(code: 'PUBLIC_FAILURE'),
        );
    await t.pumpWidget(
      const MaterialApp(
        home: SensitiveScreen(child: Text('PUBLIC_HIDDEN_CHILD')),
      ),
    );
    await t.pumpAndSettle();
    expect(find.text('PUBLIC_HIDDEN_CHILD'), findsNothing);
    expect(find.textContaining('보호할 수 없어요'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
    await t.pumpAndSettle();
  });
  testWidgets('overlapping sensitive routes release only last reference', (
    t,
  ) async {
    final calls = <bool>[];
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
          const MethodChannel('chat_app/account_storage'),
          (call) async {
            calls.add(call.arguments as bool);
            return null;
          },
        );
    await t.pumpWidget(
      const MaterialApp(
        home: Column(
          children: [
            SensitiveScreen(key: ValueKey('a'), child: Text('a')),
            SensitiveScreen(key: ValueKey('b'), child: Text('b')),
          ],
        ),
      ),
    );
    await t.pumpAndSettle();
    await t.pumpWidget(
      const MaterialApp(
        home: Column(
          children: [SensitiveScreen(key: ValueKey('b'), child: Text('b'))],
        ),
      ),
    );
    await t.pumpAndSettle();
    expect(calls, isNot(contains(false)));
    await t.pumpWidget(const SizedBox());
    await t.pumpAndSettle();
    await completeSensitiveRaster(t);
    expect(calls.last, isFalse);
  });
  testWidgets(
    'pending begin duplicate and route disposal cancel exact late reply',
    (t) async {
      final c = ScreenClient()..pending = Completer<a.RecoveryDisplay>();
      final m = await mountAccount(t, c);
      await t.tap(find.text('새 계정 만들기'));
      await t.pump();
      await t.tap(find.text('새 계정 만들기'));
      await t.pump();
      expect(c.begins, 1);
      await t.pumpWidget(const SizedBox());
      c.pending!.complete(c.display());
      await t.pumpAndSettle();
      expect(c.cancels, 1);
      expect(m.recoveryDisplay, isNull);
      expect(c.controller.hasListener, isTrue);
    },
  );

  test(
    'late abandoned create cancels exact flow without clearing newer display',
    () async {
      final c = ScreenClient()..pending = Completer<a.RecoveryDisplay>();
      final m = AccountModel(c);
      await m.open();
      final pending = m.beginCreate();
      m.clearSecrets();
      c.pending!.complete(c.display());
      expect(await pending, isNull);
      expect(c.cancels, 1);
      expect(m.recoveryDisplay, isNull);
      c.pending = null;
      expect(await m.beginCreate(), isNotNull);
      expect(c.cancels, 1);
      expect(m.recoveryDisplay, isNotNull);
      m.dispose();
      await c.controller.close();
    },
  );

  testWidgets('new account: words, three positions, publish pending', (
    t,
  ) async {
    final c = ScreenClient();
    await mountAccount(t, c);
    await tapText(t, '새 계정 만들기');
    expect(find.text('1. public-marker-1'), findsOneWidget);
    await tapText(t, '적어 두었어요');
    for (var i = 0; i < 3; i++) {
      await t.enterText(
        find.byType(TextField).at(i),
        ['public-marker-1', 'public-marker-9', 'public-marker-24'][i],
      );
    }
    await tapText(t, '확인하고 계정 만들기');
    expect(c.answers, [
      'public-marker-1',
      'public-marker-9',
      'public-marker-24',
    ]);
    expect(find.text('공개 목록 반영을 기다리고 있어요.'), findsOneWidget);
  });
  testWidgets('word error and save failure never imply success', (t) async {
    final c = ScreenClient()..failure = r.ErrorCode.invalidRecovery;
    await mountAccount(t, c);
    await tapText(t, '새 계정 만들기');
    await tapText(t, '적어 두었어요');
    await tapText(t, '확인하고 계정 만들기');
    expect(find.text('복구 문구의 단어와 순서를 확인해 주세요.'), findsOneWidget);
    c.failure = r.ErrorCode.storageCorrupt;
    await tapText(t, '확인하고 계정 만들기');
    expect(find.textContaining('계정 저장 정보를 열 수 없어요'), findsOneWidget);
    expect(find.text('공개 목록 반영을 기다리고 있어요.'), findsNothing);
  });
  testWidgets('confirmation cancel calls exact flow', (t) async {
    final c = ScreenClient();
    final m = await mountAccount(t, c);
    await tapText(t, '새 계정 만들기');
    await tapText(t, '적어 두었어요');
    await tapText(t, '취소');
    expect(c.cancels, 1);
    expect(m.recoveryDisplay, isNull);
    expect(find.text('새 계정 만들기'), findsOneWidget);
  });
  testWidgets('recover warns before input; contacts are not restored', (
    t,
  ) async {
    final c = ScreenClient();
    await mountAccount(t, c);
    await tapText(t, '복구 문구로 복구');
    expect(find.text('계정 ID는 돌아오지만 내 연락처와 대화 기록은 돌아오지 않아요'), findsOneWidget);
    expect(find.textContaining('이전에 신뢰한 기기는'), findsOneWidget);
    await t.enterText(find.byType(TextField), 'PUBLIC_INVALID_RECOVERY');
    await tapText(t, '기존 기기 교체에 동의해요');
    await tapText(t, '계정 복구');
    expect(c.recoveries, 1);
    expect(c.saved, isEmpty);
    expect(find.text('공개 목록 반영을 기다리고 있어요.'), findsOneWidget);
  });
  Future<PushModel> pushModel(WidgetTester t) async {
    final push = PushModel(FakePushClient(), FakePushHost());
    addTearDown(push.dispose);
    await t.pump();
    return push;
  }

  testWidgets('the notification question follows the recovery phrase check, '
      'once', (t) async {
    final c = ScreenClient();
    await mountAccount(t, c, push: await pushModel(t));
    await tapText(t, '새 계정 만들기');
    await tapText(t, '적어 두었어요');
    expect(find.text('새 메시지를 알림으로 알려 드릴까요?'), findsNothing);
    await tapText(t, '확인하고 계정 만들기');
    expect(find.text('새 메시지를 알림으로 알려 드릴까요?'), findsOneWidget);
    await tapText(t, '알림 켜기');
    expect(find.text('새 메시지를 알림으로 알려 드릴까요?'), findsNothing);
    expect(find.text('공개 목록 반영을 기다리고 있어요.'), findsOneWidget);
  }, variant: TargetPlatformVariant.only(TargetPlatform.android));
  testWidgets(
    'the notification question follows a recovery',
    (t) async {
      final c = ScreenClient();
      await mountAccount(t, c, push: await pushModel(t));
      await tapText(t, '복구 문구로 복구');
      await t.enterText(find.byType(TextField), 'PUBLIC_INVALID_RECOVERY');
      await tapText(t, '기존 기기 교체에 동의해요');
      await tapText(t, '계정 복구');
      expect(find.text('새 메시지를 알림으로 알려 드릴까요?'), findsOneWidget);
      await tapText(t, '나중에');
      expect(find.text('공개 목록 반영을 기다리고 있어요.'), findsOneWidget);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );
  testWidgets(
    'Windows goes home after the check without asking',
    (t) async {
      final c = ScreenClient();
      await mountAccount(t, c, push: await pushModel(t));
      await tapText(t, '새 계정 만들기');
      await tapText(t, '적어 두었어요');
      await tapText(t, '확인하고 계정 만들기');
      expect(find.text('새 메시지를 알림으로 알려 드릴까요?'), findsNothing);
      expect(find.text('공개 목록 반영을 기다리고 있어요.'), findsOneWidget);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.windows),
  );
  testWidgets('home shows publish status and retries my record', (t) async {
    final c = ScreenClient()
      ..phase = a.AccountPhase.localReady
      ..localPeer = Uint8List.fromList(List.filled(32, 4))
      ..progress = a.PublishProgress(
        step: a.PublishStep.noAnswer,
        since: BigInt.from(DateTime.now().millisecondsSinceEpoch ~/ 1000),
        attempts: 2,
        nextAt: BigInt.zero,
      );
    await mountAccount(t, c);
    expect(find.text('공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.'), findsOneWidget);
    expect(find.text('반영되면 연락처 추가와 메시지가 자동으로 이어져요.'), findsOneWidget);
    expect(find.text('공개 목록 반영을 기다리고 있어요.'), findsNothing);
    await tapText(t, '지금 다시 시도');
    expect(c.refreshed, [List.filled(32, 4)]);
  });
  testWidgets('resume nudges my record while waiting', (t) async {
    final c = ScreenClient()
      ..phase = a.AccountPhase.localReady
      ..localPeer = Uint8List.fromList(List.filled(32, 4));
    await mountAccount(t, c);
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    await t.pumpAndSettle();
    expect(c.nudged, 0);
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await t.pumpAndSettle();
    expect(c.nudged, 1);
    expect(c.refreshed, isEmpty);
  });
  testWidgets(
    'resume on iOS leaves my record to the native resume',
    (t) async {
      final c = ScreenClient()
        ..phase = a.AccountPhase.localReady
        ..localPeer = Uint8List.fromList(List.filled(32, 4));
      await mountAccount(t, c);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await t.pumpAndSettle();
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      expect(c.nudged, 0);
      expect(c.refreshed, isEmpty);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.iOS),
  );
  const unavailable = '기기 목록을 확인할 수 없어요. 연결 상태를 확인해 주세요.';
  ScreenClient waiting() => ScreenClient()
    ..phase = a.AccountPhase.localReady
    ..localPeer = Uint8List.fromList(List.filled(32, 4))
    ..failure = r.ErrorCode.recordUnavailable
    ..progress = a.PublishProgress(
      step: a.PublishStep.noAnswer,
      since: BigInt.zero,
      attempts: 2,
      nextAt: BigInt.zero,
    );
  TextButton retry(WidgetTester t) =>
      t.widget<TextButton>(find.widgetWithText(TextButton, '지금 다시 시도'));
  testWidgets('a failing resume refresh stays quiet and keeps buttons on', (
    t,
  ) async {
    final c = waiting()..nudgeWait = Completer<void>();
    await mountAccount(t, c);
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    await t.pumpAndSettle();
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await t.pump();
    expect(c.nudged, 1);
    expect(retry(t).onPressed, isNotNull, reason: 'resume holds no busy');
    c.nudgeWait!.complete();
    await t.pumpAndSettle();
    expect(find.text(unavailable), findsNothing);
    expect(retry(t).onPressed, isNotNull);
  });
  testWidgets('retry that gets no answer shows no error', (t) async {
    final c = waiting();
    await mountAccount(t, c);
    await tapText(t, '지금 다시 시도');
    expect(c.refreshed, hasLength(1));
    expect(find.text(unavailable), findsNothing);
    c.failure = r.ErrorCode.recordConflict;
    await tapText(t, '지금 다시 시도');
    expect(
      find.text('다른 기기에서 목록이 바뀌었어요. 현재 목록을 확인해 주세요.'),
      findsOneWidget,
      reason: 'other failures still show',
    );
  });
  // The core looks nothing up for a record that is good. It looks for contacts it waits for.
  testWidgets('resume_when_active_does_not_refresh', (t) async {
    final c = ScreenClient()..phase = a.AccountPhase.active;
    await mountAccount(t, c);
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    await t.pumpAndSettle();
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await t.pumpAndSettle();
    expect(c.refreshed, isEmpty);
    expect(c.nudged, 1);
  });
  testWidgets('active does not offer overwrite recovery', (t) async {
    final c = ScreenClient()..phase = a.AccountPhase.active;
    await mountAccount(t, c);
    expect(find.text('계정 복구'), findsNothing);
    expect(find.text('새 계정 만들기'), findsNothing);
    expect(c.recoveries, 0);
  });
  testWidgets('mnemonic semantics excluded and 200 percent keyboard layout', (
    t,
  ) async {
    final c = ScreenClient();
    await mountAccount(t, c, scale: 2);
    await tapText(t, '새 계정 만들기');
    final h = t.ensureSemantics();
    expect(
      t.getSemantics(find.byType(Scaffold).last).toStringDeep(),
      isNot(contains('public-marker')),
    );
    await tapText(t, '적어 두었어요');
    await t.sendKeyEvent(LogicalKeyboardKey.tab);
    expect(FocusManager.instance.primaryFocus, isNotNull);
    await tapText(t, '취소');
    expect(t.takeException(), isNull);
    h.dispose();
  });
}

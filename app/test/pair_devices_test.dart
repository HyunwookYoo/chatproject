import 'dart:async';
import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/account/account_routes.dart';
import 'package:chat_app/account/invite_links.dart';
import 'package:chat_app/account/public_id.dart';
import 'package:chat_app/account/screens/pair_screen.dart';
import 'package:chat_app/account/screens/devices_screen.dart';
import 'package:chat_app/bootstrap.dart';
import 'package:chat_app/account/sensitive_screen.dart';
import 'package:flutter/scheduler.dart';
import 'package:chat_app/src/rust/api/chat.dart' as r;
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:chat_app/push/push_model.dart';
import 'account_onboarding_test.dart' show ScreenClient;
import 'support/fake_push.dart';

class PairClient extends ScreenClient {
  final pairReply = Completer<a.PairDisplay>();
  final pairCanceled = <List<int>>[];
  @override
  Future<a.PairDisplay> pairBegin(
    a.PairDirection direction,
    Uint8List? resume,
  ) => pairReply.future;
  @override
  Future<void> pairCancel(List<int> flow) async {
    pairCanceled.add(List.of(flow));
  }
}

void main() {
  test(
    'canonical public installation id is 52 lowercase base32 characters',
    () {
      final encoded = publicId(List.filled(32, 7));
      expect(encoded, 'a4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dq');
      expect(encoded.length, 52);
      expect(publicId(List.filled(32, 255)), '${List.filled(51, '7').join()}q');
    },
  );
  expandedTests();
  setUp(() {
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
          const MethodChannel('chat_app/account_storage'),
          (_) async => null,
        );
  });
  testWidgets('welcome enters pairing with the app model', (tester) async {
    final client = PairClient();
    final model = AccountModel(client);
    await model.open();
    await tester.pumpWidget(
      MaterialApp(
        home: AccountRoutes(model: model, child: const SizedBox()),
      ),
    );
    await tester.tap(find.text('다른 기기로 연결'));
    await tester.pumpAndSettle();
    expect(find.text('QR 표시'), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
    await tester.pumpAndSettle();
    model.dispose();
    addTearDown(() => client.controller.close());
  });
  testWidgets('active account has a device management entry', (tester) async {
    final client = PairClient()..phase = a.AccountPhase.active;
    final model = AccountModel(client);
    await model.open();
    await tester.pumpWidget(
      MaterialApp(
        home: AccountRoutes(model: model, child: const SizedBox()),
      ),
    );
    expect(find.text('내 기기'), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
    await tester.pumpAndSettle();
    model.dispose();
    addTearDown(() => client.controller.close());
  });
  test('late abandoned pair begin cancels its exact flow', () async {
    final client = PairClient();
    final model = AccountModel(client);
    await model.open();
    final pending = model.pairBegin(a.PairDirection.newDisplays);
    model.clearSecrets();
    final flow = Uint8List.fromList(List.filled(16, 4));
    client.pairReply.complete(
      a.PairDisplay(
        flow: flow,
        qr: 'PUBLIC_INVALID_PAIR_FIXTURE',
        expiresAt: BigInt.from(9999999999),
      ),
    );
    expect(await pending, isNull);
    expect(client.pairCanceled, [flow]);
    await model.close();
    await client.controller.close();
  });
}

class LinkClient extends ScreenClient {
  final parsed = <String>[];
  @override
  Future<a.InvitePreview> parseInvite(String input, BigInt now) async {
    parsed.add(input);
    return super.parseInvite(input, now);
  }
}

class UiPairClient extends ScreenClient {
  a.PublicationView? publication;
  final republishedHashes = <List<int>>[];
  @override
  Future<void> republishAcceptedRecord(List<int> hash) async {
    republishedHashes.add(List.of(hash));
    await commandWait?.future;
    if (!listEquals(hash, publication?.acceptedHash)) {
      throw const r.CoreError(
        code: r.ErrorCode.recordConflict,
        detail: 'PUBLIC_STALE_HASH',
      );
    }
    check();
  }

  final confirmedHashes = <List<int>>[];
  bool staleConflict = false, conflictNotFound = false;
  @override
  Future<void> confirmRecordConflict(List<int> hash) async {
    confirmedHashes.add(List.of(hash));
    if (staleConflict) {
      throw const r.CoreError(
        code: r.ErrorCode.recordConflict,
        detail: 'changed fixture',
      );
    }
    if (conflictNotFound) {
      throw const r.CoreError(
        code: r.ErrorCode.recordUnavailable,
        detail: 'absent fixture',
      );
    }
  }

  a.PairView? pairing;
  a.PairRole role = a.PairRole.existing;
  a.PairDirection? beganDirection;
  Uint8List? beganResume, scanTransaction;
  bool disclosed = false, remoteRevoke = false, expired = false;
  int approvals = 0, matches = 0, revokes = 0, discards = 0, refreshes = 0;
  List<a.DeviceView> devices = [];
  List<a.PairResumeView> resumes = [];
  Completer<void>? commandWait;
  Completer<a.PairDisplay>? beginWait;
  int? expiry;
  final canceled = <List<int>>[];
  @override
  a.AccountView view() {
    final base = super.view();
    return a.AccountView(
      revision: base.revision,
      phase: phase,
      publicPeerId: base.publicPeerId,
      installation: Uint8List(32),
      devices: devices,
      contacts: [],
      remoteRecords: [],
      pair: pairing,
      publishIntents: [],
      publication: publication ?? base.publication,
      disclosurePossible: disclosed,
      pendingPairTransactions: resumes.map((e) => e.transaction).toList(),
      pairResumes: resumes,
      pendingImportRequiresRemoteRevoke: remoteRevoke,
    );
  }

  void paired(a.PairPhase phase, a.PairDirection direction, {int device = 7}) {
    pairing = a.PairView(
      flow: flow,
      direction: direction,
      localRole: role,
      remoteInstallation: Uint8List.fromList(List.filled(32, device)),
      remoteKind: a.DeviceKind.mobile,
      transaction: beganResume ?? scanTransaction,
      phase: phase,
      sas: 'ABCD-EFGH',
      expiresAt: BigInt.from(expiry ?? 9999999999),
      disclosurePossible: disclosed,
    );
    emit();
  }

  @override
  Future<a.PairDisplay> pairBegin(
    a.PairDirection direction,
    Uint8List? resume,
  ) async {
    if (beginWait case final Completer<a.PairDisplay> wait) return wait.future;
    beganDirection = direction;
    beganResume = resume;
    paired(a.PairPhase.comparing, direction);
    return a.PairDisplay(
      flow: flow,
      qr: 'PUBLIC_INVALID_PAIR_FIXTURE',
      expiresAt: BigInt.from(expired ? 0 : 9999999999),
    );
  }

  r.ErrorCode? scanFailure;
  @override
  Future<Uint8List> pairScan(String input) async {
    await commandWait?.future;
    if (scanFailure case final code?) {
      throw r.CoreError(code: code, detail: 'PUBLIC_SCAN_FIXTURE');
    }
    paired(a.PairPhase.comparing, a.PairDirection.existingDisplays);
    return flow;
  }

  @override
  Future<void> pairConfirmCode(List<int> flow, bool value) async {
    await commandWait?.future;
    matches++;
    check();
  }

  @override
  Future<void> pairApprove(List<int> flow) async {
    await commandWait?.future;
    approvals++;
    disclosed = true;
    paired(a.PairPhase.disclosurePossible, beganDirection!);
  }

  @override
  Future<void> pairCancel(List<int> flow) async {
    canceled.add(List.of(flow));
    await cancelWait?.future;
    check();
    if (listEquals(pairing?.flow, flow)) pairing = null;
    emit();
  }

  @override
  Future<void> revokeDevice(List<int> id) async {
    revokes++;
    check();
  }

  @override
  Future<void> discardPendingImport() async {
    discards++;
    check();
    phase = a.AccountPhase.unconfigured;
    resumes = [];
    remoteRevoke = false;
    emit();
  }

  @override
  Future<void> refreshRecord(List<int> id) async {
    refreshes++;
  }
}

Future<AccountModel> mountPair(
  WidgetTester t,
  UiPairClient c, {
  a.PairResumeView? resume,
  bool devices = false,
  bool locked = false,
  bool pushed = false,
  double scale = 1,
}) async {
  final model = AccountModel(c);
  await model.open();
  await t.pumpWidget(
    locked
        ? AccountGate(
            model: model,
            child: const MaterialApp(home: Text('UNLOCKED')),
          )
        : MaterialApp(
            builder: (context, child) => MediaQuery(
              data: MediaQuery.of(
                context,
              ).copyWith(textScaler: TextScaler.linear(scale)),
              child: child!,
            ),
            home: devices
                ? DevicesScreen(model: model, onPair: (_) {})
                : pushed
                ? Builder(
                    builder: (context) => Scaffold(
                      body: TextButton(
                        onPressed: () => Navigator.of(context).push(
                          MaterialPageRoute<void>(
                            builder: (_) =>
                                PairScreen(model: model, resume: resume),
                          ),
                        ),
                        child: const Text('OPEN PAIR'),
                      ),
                    ),
                  )
                : PairScreen(model: model, resume: resume),
          ),
  );
  await t.pumpAndSettle();
  if (pushed) await hit(t, 'OPEN PAIR');
  addTearDown(() async {
    await t.pumpWidget(const SizedBox());
    await t.pumpAndSettle();
    if (!locked) model.dispose();
    await c.controller.close();
  });
  return model;
}

Future<void> hit(WidgetTester t, String text) async {
  await t.ensureVisible(find.text(text).last);
  await t.tap(find.text(text).last);
  await t.pumpAndSettle();
}

Future<void> keyboardActivate(
  WidgetTester t,
  String label, {
  bool last = false,
}) async {
  final target = last ? find.text(label).last : find.text(label);
  await t.ensureVisible(target);
  for (var i = 0; i < 40 && !Focus.of(t.element(target)).hasFocus; i++) {
    await t.sendKeyEvent(LogicalKeyboardKey.tab);
    await t.pumpAndSettle();
  }
  expect(
    Focus.of(t.element(target)).hasFocus,
    isTrue,
    reason: '$label reachable by Tab',
  );
  await t.sendKeyEvent(LogicalKeyboardKey.enter);
  await t.pumpAndSettle();
}

a.PublicationView retainedPublication({
  bool eligible = true,
  int hashByte = 19,
  bool missingAccepted = false,
}) {
  final devices = List.generate(
    5,
    (i) => a.DeviceView(
      installationId: Uint8List.fromList(List.filled(32, i)),
      transportPublicKey: Uint8List.fromList(List.filled(32, i + 10)),
      kind: i.isEven ? a.DeviceKind.desktop : a.DeviceKind.mobile,
    ),
  );
  final accepted = a.RecordView(
    generation: Uint8List.fromList(List.filled(16, 3)),
    issuedAt: BigInt.one,
    expiresAt: BigInt.from(9999999999),
    devices: devices,
  );
  return a.PublicationView(
    canRepublishAccepted: eligible,
    canReplaceConflict: false,
    leftOut: false,
    state: a.PublicationState.conflict,
    generation: accepted.generation,
    observedSeq: BigInt.one,
    allocatedSeq: BigInt.one,
    acceptedHash: missingAccepted
        ? null
        : Uint8List.fromList(List.filled(32, hashByte)),
    accepted: missingAccepted ? null : accepted,
    conflictHash: Uint8List.fromList(List.filled(32, 25)),
    conflict: accepted,
    tombstones: [],
    pendingCount: 0,
    pendingNotifications: [],
    gone: [],
  );
}

// Manager.view projects a stored Active account's retained publication Conflict
// as AccountPhase.conflict; the local Rust conversion preserves that projection.
UiPairClient retainedClient(a.PublicationView publication) => UiPairClient()
  ..phase = a.AccountPhase.conflict
  ..publication = publication
  ..devices = publication.accepted?.devices ?? [];

void expandedTests() {
  testWidgets(
    'retained resend reviews accepted full list at 200 percent and cancel sends nothing',
    (t) async {
      t.view.physicalSize = const Size(360, 640);
      t.view.devicePixelRatio = 1;
      addTearDown(t.view.resetPhysicalSize);
      addTearDown(t.view.resetDevicePixelRatio);
      final c = retainedClient(retainedPublication());
      await mountPair(t, c, devices: true, scale: 2);
      expect(find.text('저장된 목록 다시 게시'), findsOneWidget);
      await keyboardActivate(t, '저장된 목록 다시 게시');
      final dialog = find.byType(AlertDialog);
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(List.filled(32, 19))),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(List.filled(32, 25))),
        ),
        findsNothing,
      );
      expect(
        find.descendant(
          of: dialog,
          matching: find.text('세대: ${publicId(List.filled(16, 3))}'),
        ),
        findsOneWidget,
      );
      for (final d in c.publication!.accepted!.devices) {
        expect(
          find.descendant(
            of: dialog,
            matching: find.textContaining(publicId(d.installationId)),
          ),
          findsOneWidget,
        );
      }
      expect(
        find.text(
          '저장된 기기 목록을 그대로 다시 게시합니다. 기존 충돌은 유지되며, 이후 공개 목록을 다시 확인하고 충돌 해결을 완료해야 합니다.',
        ),
        findsOneWidget,
      );
      expect(t.takeException(), isNull);
      await keyboardActivate(t, '취소');
      expect(c.republishedHashes, isEmpty);
      expect(c.refreshes, 0);
      expect(c.confirmedHashes, isEmpty);
    },
  );
  testWidgets(
    'retained resend captures accepted hash while dialog snapshot changes',
    (t) async {
      final c = retainedClient(retainedPublication());
      final m = await mountPair(t, c, devices: true);
      expect(m.snapshot!.phase, a.AccountPhase.conflict);
      expect(m.snapshot!.publication.state, a.PublicationState.conflict);
      expect(m.snapshot!.publication.canRepublishAccepted, isTrue);
      expect(find.text('저장된 목록 다시 게시'), findsOneWidget);
      await hit(t, '저장된 목록 다시 게시');
      c.publication = retainedPublication(hashByte: 20);
      c.emit();
      await t.pumpAndSettle();
      final dialog = find.byType(AlertDialog);
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(List.filled(32, 19))),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(List.filled(32, 20))),
        ),
        findsNothing,
      );
      await hit(t, '다시 게시');
      expect(c.republishedHashes, [List.filled(32, 19)]);
      expect(m.errorCode, r.ErrorCode.recordConflict);
      expect(find.text('목록을 다시 보냈어요. 공개 목록 확인이 필요해요.'), findsNothing);
      expect(find.text('목록 충돌'), findsOneWidget);
      expect(c.refreshes, 0);
      expect(c.confirmedHashes, isEmpty);
    },
  );
  testWidgets(
    'retained resend ACK is once-only and leaves conflict without refresh or apply',
    (t) async {
      final c = retainedClient(retainedPublication())
        ..commandWait = Completer<void>();
      final m = await mountPair(t, c, devices: true);
      expect(m.snapshot!.phase, a.AccountPhase.conflict);
      expect(m.snapshot!.publication.state, a.PublicationState.conflict);
      expect(m.snapshot!.publication.canRepublishAccepted, isTrue);
      expect(find.text('저장된 목록 다시 게시'), findsOneWidget);
      await hit(t, '저장된 목록 다시 게시');
      await hit(t, '다시 게시');
      expect(m.busy, isTrue);
      expect(c.republishedHashes, [List.filled(32, 19)]);
      expect(
        t
            .widget<TextButton>(find.widgetWithText(TextButton, '저장된 목록 다시 게시'))
            .onPressed,
        isNull,
      );
      await t.tap(find.text('저장된 목록 다시 게시'));
      await t.pump();
      expect(c.republishedHashes, hasLength(1));
      c.commandWait!.complete();
      await t.pumpAndSettle();
      expect(find.text('목록을 다시 보냈어요. 공개 목록 확인이 필요해요.'), findsOneWidget);
      expect(find.text('목록 충돌'), findsOneWidget);
      expect(m.snapshot!.phase, a.AccountPhase.conflict);
      expect(m.snapshot!.publication.state, a.PublicationState.conflict);
      expect(c.republishedHashes, [List.filled(32, 19)]);
      expect(c.refreshes, 0);
      expect(c.confirmedHashes, isEmpty);
      expect(c.connectedPeers, isEmpty);
    },
  );
  for (final missing in [false, true]) {
    testWidgets(
      'retained resend absent without eligibility/evidence missing=$missing',
      (t) async {
        final c = retainedClient(
          retainedPublication(eligible: missing, missingAccepted: missing),
        );
        await mountPair(t, c, devices: true);
        expect(find.text('저장된 목록 다시 게시'), findsNothing);
        expect(c.republishedHashes, isEmpty);
      },
    );
  }
  testWidgets(
    'retained resend hides consent on inactive lifecycle and cannot send',
    (t) async {
      final c = retainedClient(retainedPublication());
      await mountPair(t, c, devices: true);
      expect(find.text('저장된 목록 다시 게시'), findsOneWidget);
      await hit(t, '저장된 목록 다시 게시');
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await t.pumpAndSettle();
      expect(find.text('다시 게시'), findsNothing);
      expect(find.textContaining('저장된 기기 목록을 그대로'), findsNothing);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      expect(find.text('다시 게시'), findsNothing);
      expect(c.republishedHashes, isEmpty);
      await t.binding.handlePopRoute();
      await t.pumpAndSettle();
    },
  );

  testWidgets(
    'retained resend late ACK after inactive/resume cannot report success',
    (t) async {
      final c = retainedClient(retainedPublication())
        ..commandWait = Completer<void>();
      await mountPair(t, c, devices: true);
      expect(find.text('저장된 목록 다시 게시'), findsOneWidget);
      await hit(t, '저장된 목록 다시 게시');
      await hit(t, '다시 게시');
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
      await t.pump();
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      c.commandWait!.complete();
      await t.pumpAndSettle();
      expect(c.republishedHashes, hasLength(1));
      expect(find.text('목록을 다시 보냈어요. 공개 목록 확인이 필요해요.'), findsNothing);
      expect(find.text('목록 충돌'), findsOneWidget);
      expect(c.refreshes, 0);
      expect(c.confirmedHashes, isEmpty);
    },
  );
  testWidgets('retained resend disposed dialog never sends', (t) async {
    final c = retainedClient(retainedPublication());
    await mountPair(t, c, devices: true);
    expect(find.text('저장된 목록 다시 게시'), findsOneWidget);
    await hit(t, '저장된 목록 다시 게시');
    await t.pumpWidget(const SizedBox());
    await t.pumpAndSettle();
    expect(c.republishedHashes, isEmpty);
    expect(t.takeException(), isNull);
  });

  testWidgets(
    'conflict review five devices at 200 percent supports keyboard and stale hash',
    (t) async {
      t.view.physicalSize = const Size(360, 640);
      t.view.devicePixelRatio = 1;
      addTearDown(t.view.resetPhysicalSize);
      addTearDown(t.view.resetDevicePixelRatio);
      final hash = Uint8List.fromList(List.filled(32, 19));
      final newer = Uint8List.fromList(List.filled(32, 20));
      final generation = Uint8List.fromList(List.filled(16, 3));
      final devices = List.generate(
        5,
        (i) => a.DeviceView(
          installationId: Uint8List.fromList(List.filled(32, i)),
          transportPublicKey: Uint8List(32),
          kind: a.DeviceKind.desktop,
        ),
      );
      a.PublicationView publication(Uint8List h) => a.PublicationView(
        canRepublishAccepted: false,
        canReplaceConflict: false,
        leftOut: false,
        state: a.PublicationState.conflict,
        observedSeq: BigInt.one,
        allocatedSeq: BigInt.one,
        conflictHash: h,
        conflict: a.RecordView(
          generation: generation,
          issuedAt: BigInt.one,
          expiresAt: BigInt.from(9999999999),
          devices: devices,
        ),
        tombstones: [],
        pendingCount: 1,
        pendingNotifications: [],
        gone: [],
      );
      final c = UiPairClient()
        ..phase = a.AccountPhase.conflict
        ..publication = publication(hash);
      await mountPair(t, c, devices: true, scale: 2);
      Future<void> keyboardActivate(String label) async {
        final button = find.widgetWithText(FilledButton, label);
        await t.ensureVisible(button);
        bool focused() =>
            FocusManager.instance.primaryFocus?.context
                ?.findAncestorWidgetOfExactType<FilledButton>() ==
            t.widget<FilledButton>(button);
        for (var i = 0; i < 20 && !focused(); i++) {
          await t.sendKeyEvent(LogicalKeyboardKey.tab);
          await t.pumpAndSettle();
        }
        expect(focused(), isTrue, reason: 'keyboard must reach $label');
        await t.sendKeyEvent(LogicalKeyboardKey.enter);
        await t.pumpAndSettle();
      }

      expect(find.textContaining(publicId(hash)), findsOneWidget);
      expect(find.text('세대: ${publicId(generation)}'), findsOneWidget);
      for (final d in devices) {
        expect(find.textContaining(publicId(d.installationId)), findsWidgets);
      }
      await keyboardActivate('이 목록 확인');
      final dialog = find.byType(AlertDialog);
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(hash)),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(generation)),
        ),
        findsOneWidget,
      );
      for (final d in devices) {
        expect(
          find.descendant(
            of: dialog,
            matching: find.textContaining(publicId(d.installationId)),
          ),
          findsOneWidget,
        );
      }
      c.publication = publication(newer);
      c.staleConflict = true;
      c.emit();
      await t.pumpAndSettle();
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(hash)),
        ),
        findsOneWidget,
      );
      expect(
        find.descendant(
          of: dialog,
          matching: find.textContaining(publicId(newer)),
        ),
        findsNothing,
      );
      await keyboardActivate('확인한 목록 적용');
      expect(c.confirmedHashes, [hash]);
      expect(find.text('목록 충돌'), findsOneWidget);
      expect(t.takeException(), isNull);
    },
  );
  testWidgets(
    'a list that a recovery found late can be replaced after naming its devices',
    (t) async {
      t.view.physicalSize = const Size(360, 640);
      t.view.devicePixelRatio = 1;
      addTearDown(t.view.resetPhysicalSize);
      addTearDown(t.view.resetDevicePixelRatio);
      final hash = Uint8List.fromList(List.filled(32, 19));
      final record = a.RecordView(
        generation: Uint8List.fromList(List.filled(16, 3)),
        issuedAt: BigInt.from(
          DateTime(2026, 12, 20, 14, 3).millisecondsSinceEpoch ~/ 1000,
        ),
        expiresAt: BigInt.from(9999999999),
        devices: [
          for (final (id, kind) in [
            (8, a.DeviceKind.desktop),
            (9, a.DeviceKind.mobile),
          ])
            a.DeviceView(
              installationId: Uint8List.fromList(List.filled(32, id)),
              transportPublicKey: Uint8List(32),
              kind: kind,
            ),
        ],
      );
      final c = UiPairClient()
        ..phase = a.AccountPhase.conflict
        ..publication = a.PublicationView(
          canRepublishAccepted: false,
          canReplaceConflict: true,
          leftOut: false,
          state: a.PublicationState.conflict,
          generation: Uint8List.fromList(List.filled(16, 4)),
          observedSeq: BigInt.one,
          allocatedSeq: BigInt.one,
          conflictHash: hash,
          conflict: record,
          tombstones: [],
          pendingCount: 1,
          pendingNotifications: [],
          gone: [],
        );
      await mountPair(t, c, devices: true, scale: 2);
      expect(find.textContaining('신뢰하는 기기를 통해 다시 연결'), findsNothing);
      expect(find.textContaining('복구 방법을 확인'), findsNothing);
      expect(find.textContaining('계정 세대가 바뀌었어요'), findsNothing);
      expect(find.text('이 목록 확인'), findsNothing);
      expect(find.textContaining('다시 복구한 목록일 수도 있으니'), findsOneWidget);
      expect(find.text('마지막 갱신: 2026.12.20 14:03'), findsOneWidget);

      final dialog = find.byType(AlertDialog);
      for (final answer in ['취소', '목록 바꾸기']) {
        await hit(t, '이 목록도 바꾸기');
        for (final text in [
          '데스크톱 · ${publicId(List.filled(32, 8))}',
          '모바일 · ${publicId(List.filled(32, 9))}',
          publicId(hash),
          '마지막 갱신: 2026.12.20 14:03',
          '아직 전달하지 못한 글은 전달되지 않을 수 있고, 대화 기록도 넘겨받을 수 없어요',
          '다시 복구한 목록일 수도 있으니',
          '거기에도 목록 충돌이 나오면 여기서 이 목록도 바꿔 주세요',
          '나오지 않으면 바꾸지 말고, 이 앱의 데이터를 지운 뒤 그 기기에서 이 기기를 연결해 주세요',
        ]) {
          expect(
            find.descendant(of: dialog, matching: find.textContaining(text)),
            findsOneWidget,
          );
        }
        expect(c.confirmedHashes, isEmpty);
        c.conflictNotFound = true;
        await hit(t, answer);
      }
      expect(c.confirmedHashes, [hash]);
      expect(find.text('기기 목록을 찾지 못했어요. 잠시 뒤 다시 눌러 주세요.'), findsOneWidget);
      expect(find.text('이 목록도 바꾸기'), findsOneWidget);
      expect(t.takeException(), isNull);
    },
  );
  for (final excluded in [false, true]) {
    testWidgets(
      'own conflict displays exact competing membership excluded=$excluded',
      (t) async {
        final hash = Uint8List.fromList(List.filled(32, 19));
        final installation = Uint8List.fromList(
          List.filled(32, excluded ? 9 : 0),
        );
        final record = a.RecordView(
          generation: Uint8List.fromList(List.filled(16, 3)),
          issuedAt: BigInt.one,
          expiresAt: BigInt.from(9999999999),
          devices: [
            a.DeviceView(
              installationId: installation,
              transportPublicKey: Uint8List(32),
              kind: a.DeviceKind.desktop,
            ),
          ],
        );
        final c = UiPairClient()
          ..phase = a.AccountPhase.conflict
          ..publication = a.PublicationView(
            canRepublishAccepted: false,
            canReplaceConflict: false,
            leftOut: false,
            state: a.PublicationState.conflict,
            observedSeq: BigInt.one,
            allocatedSeq: BigInt.one,
            conflictHash: hash,
            conflict: record,
            tombstones: [],
            pendingCount: 1,
            pendingNotifications: [],
            gone: [],
          );
        await mountPair(t, c, devices: true);
        expect(find.text('검토할 현재 공개 목록'), findsOneWidget);
        expect(find.textContaining(publicId(installation)), findsOneWidget);
        expect(find.textContaining(publicId(hash)), findsOneWidget);
        if (excluded) {
          expect(find.textContaining('이 기기가 현재 목록에 없어요'), findsOneWidget);
          expect(find.text('이 목록도 바꾸기'), findsNothing);
          expect(
            t
                .widget<FilledButton>(
                  find.widgetWithText(FilledButton, '이 목록 확인'),
                )
                .onPressed,
            isNull,
          );
        } else {
          await t.ensureVisible(find.text('이 목록 확인'));
          await t.tap(find.text('이 목록 확인'));
          await t.pumpAndSettle();
          c.staleConflict = true;
          await t.tap(find.text('확인한 목록 적용'));
          await t.pumpAndSettle();
          expect(c.confirmedHashes, [hash]);
          expect(find.textContaining('다른 기기에서 목록이 바뀌었어요'), findsOneWidget);
          expect(find.text('목록 충돌'), findsOneWidget);
        }
        await t.pumpWidget(const SizedBox());
      },
    );
  }
  testWidgets(
    'successful SAS rejection clears owned cached and visible QR through disposal',
    (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      final model = await mountPair(t, c, pushed: true);
      await hit(t, 'QR 표시');
      expect(model.pairDisplay, isNotNull);
      expect(find.text('PUBLIC_INVALID_PAIR_FIXTURE'), findsOneWidget);
      await hit(t, '코드가 달라요');
      expect(c.matches, 1);
      expect(model.pairDisplay, isNull);
      expect(find.text('PUBLIC_INVALID_PAIR_FIXTURE'), findsNothing);
      expect(find.text('ABCD-EFGH'), findsNothing);
      expect(c.canceled, isEmpty);
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      await hit(t, '연결 취소');
      expect(find.byType(PairScreen), findsNothing);
      expect(find.text('OPEN PAIR'), findsOneWidget);
      expect(model.pairDisplay, isNull);
      expect(find.text('PUBLIC_INVALID_PAIR_FIXTURE'), findsNothing);
      expect(c.canceled, isEmpty);
    },
  );
  for (final role in a.PairRole.values) {
    testWidgets(
      'close warning covers delayed ${role.name} consent and disclosure',
      (t) async {
        final c = UiPairClient()
          ..phase = a.AccountPhase.active
          ..role = role;
        await mountPair(t, c, pushed: true);
        await hit(t, 'QR 표시');
        if (role == a.PairRole.existing) {
          c.paired(a.PairPhase.awaitingApproval, c.beganDirection!);
          await t.pumpAndSettle();
        }
        c.commandWait = Completer<void>();
        await hit(t, role == a.PairRole.existing ? '이 기기 연결 승인' : '양쪽 코드가 같아요');
        await t.tap(find.byTooltip('취소'));
        await t.pumpAndSettle();
        final warning = find.descendant(
          of: find.byType(AlertDialog),
          matching: find.textContaining('원격 사본이 지워졌다고'),
        );
        expect(warning, findsOneWidget);
        expect(find.textContaining('키 전달 전 연결을 취소'), findsNothing);
        c.commandWait!.complete();
        await t.pumpAndSettle();
        expect(warning, findsOneWidget);
        expect(c.canceled, isEmpty);
        await hit(t, '연결 취소');
        expect(c.canceled, [c.flow]);
        expect(find.text('OPEN PAIR'), findsOneWidget);
      },
    );
  }
  testWidgets('open close warning follows newly projected disclosure', (
    t,
  ) async {
    final c = UiPairClient()..phase = a.AccountPhase.active;
    await mountPair(t, c);
    await t.tap(find.byTooltip('취소'));
    await t.pumpAndSettle();
    c.disclosed = true;
    c.emit();
    await t.pumpAndSettle();
    expect(
      find.descendant(
        of: find.byType(AlertDialog),
        matching: find.textContaining('원격 사본이 지워졌다고'),
      ),
      findsOneWidget,
    );
  });
  testWidgets(
    'failed close stays visible and retries exact old flow without replacement',
    (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      final model = await mountPair(t, c, pushed: true);
      await hit(t, 'QR 표시');
      c.failure = r.ErrorCode.notAvailable;
      c.cancelWait = Completer<void>();
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      await hit(t, '연결 취소');
      expect(find.byType(PairScreen), findsOneWidget);
      expect(find.text('PUBLIC_INVALID_PAIR_FIXTURE'), findsNothing);
      // Another owner publishes a new flow while the old cancellation is pending.
      final replacement = a.PairView(
        flow: Uint8List.fromList(List.filled(16, 99)),
        direction: a.PairDirection.newDisplays,
        localRole: a.PairRole.new_,
        phase: a.PairPhase.comparing,
        sas: 'OTHER-FLOW',
        expiresAt: BigInt.from(9999999999),
        disclosurePossible: false,
      );
      c.pairing = replacement;
      c.emit();
      c.cancelWait!.complete();
      await t.pumpAndSettle();
      expect(find.byType(PairScreen), findsOneWidget);
      expect(find.textContaining('연결 취소를 확인하지 못했어요'), findsOneWidget);
      expect(find.text('QR 표시'), findsNothing);
      expect(find.text('OTHER-FLOW'), findsNothing);
      expect(model.error, isNull);
      c.failure = null;
      c.beginWait = Completer<a.PairDisplay>();
      final replacementBegin = model.pairBegin(a.PairDirection.newDisplays);
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      await hit(t, '연결 취소');
      expect(c.canceled, [c.flow, c.flow]);
      expect(c.pairing, same(replacement));
      expect(model.snapshot!.pair!.flow, replacement.flow);
      expect(find.text('OPEN PAIR'), findsOneWidget);
      expect(model.error, isNull);
      c.beginWait!.complete(
        a.PairDisplay(
          flow: replacement.flow,
          qr: 'PUBLIC_INVALID_REPLACEMENT_FIXTURE',
          expiresAt: BigInt.from(9999999999),
        ),
      );
      expect(await replacementBegin, isNotNull);
      expect(c.canceled, [c.flow, c.flow]);
    },
  );
  testWidgets(
    'confirmed close waits for pending approval then reports cancel failure and retries',
    (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      await mountPair(t, c, pushed: true);
      await hit(t, 'QR 표시');
      c.paired(a.PairPhase.awaitingApproval, c.beganDirection!);
      await t.pumpAndSettle();
      c.commandWait = Completer<void>();
      c.failure = r.ErrorCode.notAvailable;
      await hit(t, '이 기기 연결 승인');
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      await hit(t, '연결 취소');
      expect(c.canceled, isEmpty);
      expect(find.byType(PairScreen), findsOneWidget);
      expect(find.text('QR 표시'), findsNothing);
      expect(find.text('PUBLIC_INVALID_PAIR_FIXTURE'), findsNothing);
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      expect(find.byType(AlertDialog), findsNothing);
      c.commandWait!.complete();
      await t.pumpAndSettle();
      expect(c.approvals, 1);
      expect(c.disclosed, isTrue);
      expect(c.canceled, [c.flow]);
      expect(find.textContaining('연결 취소를 확인하지 못했어요'), findsOneWidget);
      expect(find.textContaining('원격 사본이 지워졌다고'), findsOneWidget);
      c.failure = null;
      c.cancelWait = Completer<void>();
      await hit(t, '연결 취소 다시 시도');
      expect(find.text('QR 표시'), findsNothing);
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      await hit(t, '연결 취소');
      expect(c.canceled, [c.flow, c.flow]); // Close shares the in-flight retry.
      expect(find.byType(PairScreen), findsOneWidget);
      c.cancelWait!.complete();
      await t.pumpAndSettle();
      expect(c.canceled, [c.flow, c.flow]);
      expect(find.text('OPEN PAIR'), findsOneWidget);
    },
  );
  testWidgets(
    'pair and close dialog at 200 percent remain keyboard actionable',
    (t) async {
      t.view.physicalSize = const Size(360, 640);
      t.view.devicePixelRatio = 1;
      addTearDown(t.view.resetPhysicalSize);
      addTearDown(t.view.resetDevicePixelRatio);
      final c = UiPairClient()..phase = a.AccountPhase.active;
      await mountPair(t, c, scale: 2, pushed: true);
      await keyboardActivate(t, 'QR 표시');
      expect(find.text('ABCD-EFGH'), findsOneWidget);
      await keyboardActivate(t, '양쪽 코드가 같아요');
      expect(c.matches, 1);
      c.disclosed = true;
      c.emit();
      await t.pumpAndSettle();
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      expect(t.takeException(), isNull);
      await keyboardActivate(t, '계속');
      expect(find.byType(AlertDialog), findsNothing);
      expect(c.canceled, isEmpty);
    },
  );
  for (final pending in [false, true]) {
    testWidgets(
      'devices and warning at 200 percent keyboard pending=$pending',
      (t) async {
        t.view.physicalSize = const Size(360, 640);
        t.view.devicePixelRatio = 1;
        addTearDown(t.view.resetPhysicalSize);
        addTearDown(t.view.resetDevicePixelRatio);
        final c = UiPairClient()
          ..phase = pending
              ? a.AccountPhase.pendingImport
              : a.AccountPhase.active;
        c.devices = List.generate(
          2,
          (i) => a.DeviceView(
            installationId: Uint8List.fromList(List.filled(32, i)),
            transportPublicKey: Uint8List(32),
            kind: a.DeviceKind.desktop,
          ),
        );
        await mountPair(t, c, devices: true, scale: 2);
        expect(t.takeException(), isNull);
        for (final device in c.devices) {
          final id = find.textContaining(publicId(device.installationId));
          await t.ensureVisible(id);
          await t.pumpAndSettle();
          expect(t.getSize(id).width, lessThanOrEqualTo(312));
          final tile = find.ancestor(of: id, matching: find.byType(ListTile));
          final title = find.descendant(
            of: tile,
            matching: find.textContaining('데스크톱'),
          );
          expect(t.getRect(title).bottom, lessThanOrEqualTo(t.getRect(id).top));
          expect(
            t.getRect(id).bottom,
            lessThanOrEqualTo(t.getRect(tile).bottom),
          );
        }
        await keyboardActivate(t, pending ? '중단된 연결 버리기' : '해제', last: true);
        expect(t.takeException(), isNull);
        expect(find.byType(AlertDialog), findsOneWidget);
        await keyboardActivate(t, pending ? '로컬 연결 버리기' : '기기 해제');
        expect(pending ? c.discards : c.revokes, 1);
        expect(find.byType(AlertDialog), findsNothing);
        expect(t.takeException(), isNull);
      },
    );
  }
  testWidgets(
    'foreground release waits for later raster and ignores stale timing',
    (t) async {
      final calls = <bool>[];
      var reads = 0;
      SensitiveScreen.frameNumberForTesting = () => reads++ == 0 ? 10 : 12;
      addTearDown(() => SensitiveScreen.frameNumberForTesting = null);
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(
            const MethodChannel('chat_app/account_storage'),
            (call) async {
              if (call.method == 'setSensitiveScreen') {
                calls.add(call.arguments as bool);
              }
              return null;
            },
          );
      await t.pumpWidget(
        const MaterialApp(home: SensitiveScreen(child: Text('PUBLIC FRAME'))),
      );
      await t.pumpAndSettle();
      await t.pumpWidget(const SizedBox());
      await t.pumpAndSettle();
      expect(calls, isNot(contains(false)));
      void timing(int frame) =>
          t.binding.platformDispatcher.onReportTimings?.call([
            FrameTiming(
              vsyncStart: 0,
              buildStart: 1,
              buildFinish: 2,
              rasterStart: 3,
              rasterFinish: 4,
              rasterFinishWallTime: 5,
              frameNumber: frame,
            ),
          ]);
      timing(10);
      await t.pump();
      expect(calls, isNot(contains(false)));
      timing(11); // Delayed intermediate timing after replacement was built.
      await t.pump();
      expect(calls, isNot(contains(false)));
      timing(12);
      await t.pump();
      expect(calls.last, isFalse);
    },
  );
  testWidgets(
    'public native link queues until configured then previews before explicit save',
    (t) async {
      const payload = 'chatproject:identity-invite/1/PUBLIC_INVALID_FIXTURE';
      InviteLinks.initial = payload;
      final c = LinkClient();
      final m = AccountModel(c);
      await m.open();
      await t.pumpWidget(
        MaterialApp(
          home: AccountRoutes(model: m, child: const SizedBox()),
        ),
      );
      await t.pumpAndSettle();
      expect(c.parsed, isEmpty);
      c.phase = a.AccountPhase.active;
      c.emit();
      await t.pumpAndSettle();
      expect(c.parsed, [payload]);
      expect(find.text('연락처 이름 확인'), findsOneWidget);
      expect(c.accepts, 0);
      await hit(t, '연락처 추가');
      expect(c.accepts, 1);
      const codec = StandardMethodCodec();
      await t.binding.defaultBinaryMessenger.handlePlatformMessage(
        'chat_app/account_storage',
        codec.encodeMethodCall(
          const MethodCall(
            'identityInvite',
            'chatproject:pair/1/PUBLIC_INVALID',
          ),
        ),
        (_) {},
      );
      await t.pumpAndSettle();
      expect(c.parsed, [payload]);
      await t.binding.defaultBinaryMessenger.handlePlatformMessage(
        'chat_app/account_storage',
        codec.encodeMethodCall(const MethodCall('identityInvite', payload)),
        (_) {},
      );
      await t.pumpAndSettle();
      expect(c.parsed, [payload, payload]);
      expect(c.accepts, 1);
      await t.pumpWidget(const SizedBox());
      await t.pumpAndSettle();
      m.dispose();
      addTearDown(() => c.controller.close());
    },
  );
  testWidgets(
    'negative frame identity fails closed and new owner invalidates release',
    (t) async {
      final calls = <bool>[];
      var frame = -1;
      SensitiveScreen.frameNumberForTesting = () => frame < 0 ? -1 : frame++;
      addTearDown(() => SensitiveScreen.frameNumberForTesting = null);
      t.binding.defaultBinaryMessenger.setMockMethodCallHandler(
        const MethodChannel('chat_app/account_storage'),
        (call) async {
          if (call.method == 'setSensitiveScreen') {
            calls.add(call.arguments as bool);
          }
          return null;
        },
      );
      Future<void> show(String label) async {
        await t.pumpWidget(
          MaterialApp(
            home: SensitiveScreen(key: ValueKey(label), child: Text(label)),
          ),
        );
        await t.pumpAndSettle();
      }

      void timing(int id) =>
          t.binding.platformDispatcher.onReportTimings?.call([
            FrameTiming(
              vsyncStart: 0,
              buildStart: 1,
              buildFinish: 2,
              rasterStart: 3,
              rasterFinish: 4,
              rasterFinishWallTime: 5,
              frameNumber: id,
            ),
          ]);
      await show('PUBLIC A');
      await t.pumpWidget(const SizedBox());
      await t.pumpAndSettle();
      timing(100);
      await t.pump();
      expect(calls, isNot(contains(false)));
      frame = 20;
      await show('PUBLIC B');
      await t.pumpWidget(const SizedBox());
      await t.pumpAndSettle();
      await show('PUBLIC C');
      timing(21);
      await t.pump();
      expect(calls, isNot(contains(false)));
      await t.pumpWidget(const SizedBox());
      await t.pumpAndSettle();
      timing(23);
      await t.pump();
      expect(calls.last, isFalse);
    },
  );
  testWidgets(
    'disposal during local confirmation cancels exact flow when command settles',
    (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      await mountPair(t, c);
      await hit(t, 'QR 표시');
      c.commandWait = Completer<void>();
      await hit(t, '양쪽 코드가 같아요');
      await t.pumpWidget(const SizedBox());
      expect(c.canceled, isEmpty);
      c.commandWait!.complete();
      await t.pumpAndSettle();
      expect(c.matches, 1);
      expect(c.canceled, [c.flow]);
      expect(c.approvals, 0);
    },
  );
  testWidgets(
    'replacement public pair cannot display old route SAS or metadata',
    (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      await mountPair(t, c);
      await hit(t, 'QR 표시');
      c.pairing = a.PairView(
        flow: Uint8List.fromList(List.filled(16, 99)),
        direction: a.PairDirection.existingDisplays,
        localRole: a.PairRole.existing,
        phase: a.PairPhase.comparing,
        sas: 'OTHER-FLOW',
        remoteInstallation: Uint8List(32),
        remoteKind: a.DeviceKind.desktop,
        expiresAt: BigInt.from(9999999999),
        disclosurePossible: false,
      );
      c.emit();
      await t.pumpAndSettle();
      expect(find.text('ABCD-EFGH'), findsNothing);
      expect(find.text('OTHER-FLOW'), findsNothing);
      expect(find.textContaining('상대 기기 유형:'), findsNothing);
    },
  );
  for (final role in a.PairRole.values) {
    testWidgets(
      'pair ${role.name} same SAS local match never auto approves or completes',
      (t) async {
        final c = UiPairClient()
          ..role = role
          ..phase = role == a.PairRole.existing
              ? a.AccountPhase.active
              : a.AccountPhase.candidate;
        await mountPair(t, c);
        await hit(t, 'QR 표시');
        expect(
          c.beganDirection,
          role == a.PairRole.existing
              ? a.PairDirection.existingDisplays
              : a.PairDirection.newDisplays,
        );
        expect(find.text('ABCD-EFGH'), findsOneWidget);
        expect(find.text('상대 기기 유형: 모바일'), findsOneWidget);
        expect(
          find.text(
            '상대 기기: a4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dq',
          ),
          findsOneWidget,
        );
        expect(find.text('최신 목록에서 이 기기 활성 확인'), findsNothing);
        await hit(t, '양쪽 코드가 같아요');
        expect(c.matches, 1);
        expect(c.approvals, 0);
        if (role == a.PairRole.existing) {
          c.paired(a.PairPhase.awaitingApproval, c.beganDirection!);
          await t.pumpAndSettle();
          await hit(t, '이 기기 연결 승인');
          expect(c.approvals, 1);
          expect(find.text('최신 목록에서 이 기기 활성 확인'), findsNothing);
        } else {
          expect(find.text('이 기기 연결 승인'), findsNothing);
        }
      },
    );
  }
  const unverified =
      '이 QR로 연결하지 못했어요. 상대 기기의 기기 연결 화면에서 새 QR을 띄워 주세요. '
      '계속 안 되면 두 기기의 인터넷과 앱 업데이트를 확인해 주세요.';
  const unresumed = '선택한 연결을 확인하지 못했어요. 상대 기기의 새 QR로 다시 시도해 주세요.';
  for (final (role, code, resumes, shown) in [
    (a.PairRole.new_, r.ErrorCode.authFailed, false, unverified),
    (a.PairRole.new_, r.ErrorCode.authFailed, true, unresumed),
    (a.PairRole.new_, r.ErrorCode.recordUnavailable, false, unverified),
    (a.PairRole.existing, r.ErrorCode.authFailed, false, unverified),
    // Its own list, before it met the new device.
    (a.PairRole.existing, r.ErrorCode.recordUnavailable, false, null),
    (a.PairRole.new_, r.ErrorCode.storageFull, false, null),
  ]) {
    testWidgets('a scan that fails with ${code.name} on the ${role.name} '
        'device says what to do resume=$resumes', (t) async {
      final c = UiPairClient()
        ..role = role
        ..phase = role == a.PairRole.existing
            ? a.AccountPhase.active
            : a.AccountPhase.candidate
        ..scanFailure = code;
      final resume = a.PairResumeView(transaction: Uint8List(16), role: role);
      await mountPair(t, c, resume: resumes ? resume : null);
      await hit(t, '상대 QR 스캔 또는 붙여넣기');
      await t.enterText(find.byType(TextField), 'PUBLIC_INVALID_PAIR_FIXTURE');
      await hit(t, '입력 확인');
      for (final text in [unverified, unresumed]) {
        expect(find.text(text), text == shown ? findsOneWidget : findsNothing);
      }
      expect(find.text('QR 표시'), findsOneWidget);
    });
  }
  const cut =
      '상대 기기와의 연결이 끊겼어요. 두 기기가 인터넷에 연결되어 있고 앱이 최신인지 보고 새 QR로 다시 시도해 주세요.';
  const expiredText = 'QR이 만료됐어요. 새 QR로 다시 연결해 주세요.';
  testWidgets('a device whose code goes away because the other one ended the '
      'link says what to do', (t) async {
    final c = UiPairClient()..phase = a.AccountPhase.active;
    await mountPair(t, c);
    await hit(t, 'QR 표시');
    expect(find.text(cut), findsNothing);
    c.pairing = null;
    c.emit();
    await t.pumpAndSettle();
    expect(find.text(cut), findsOneWidget);
    await hit(t, '새 QR로 다시 시작');
    expect(find.text(cut), findsNothing);
  });
  const resumable = '상대 기기와의 연결이 끊겼어요. 내 기기에서 중단된 기기 연결 재개를 눌러 주세요.';
  for (final (role, phase, account, resumes, told) in [
    // The transaction is stored, the keys are not.
    (
      a.PairRole.new_,
      a.PairPhase.comparing,
      a.AccountPhase.pendingImport,
      false,
      resumable,
    ),
    (
      a.PairRole.existing,
      a.PairPhase.disclosurePossible,
      a.AccountPhase.active,
      false,
      resumable,
    ),
    // This screen resumes the link already.
    (
      a.PairRole.new_,
      a.PairPhase.comparing,
      a.AccountPhase.pendingImport,
      true,
      cut,
    ),
  ]) {
    for (final expired in [false, true]) {
      testWidgets(
        'a link cut at ${phase.name} on the ${role.name} device names '
        'the way on resume=$resumes expired=$expired',
        (t) async {
          final tx = Uint8List.fromList(List.filled(16, 8));
          final resume = a.PairResumeView(transaction: tx, role: role);
          final c = UiPairClient()
            ..role = role
            ..phase = role == a.PairRole.new_
                ? a.AccountPhase.candidate
                : a.AccountPhase.active;
          await mountPair(t, c, resume: resumes ? resume : null);
          await hit(t, 'QR 표시');
          c
            ..phase = account
            ..scanTransaction = tx
            ..resumes = [resume]
            ..expiry = expired ? 1 : null
            ..paired(phase, c.beganDirection!);
          await t.pumpAndSettle();
          c.pairing = null;
          c.emit();
          await t.pumpAndSettle();
          final shown = expired && resumes ? expiredText : told;
          for (final text in [cut, resumable, expiredText]) {
            expect(
              find.text(text),
              text == shown ? findsOneWidget : findsNothing,
            );
          }
        },
      );
    }
  }
  for (final phase in [a.PairPhase.comparing, a.PairPhase.awaitingApproval]) {
    testWidgets('a QR that expires at ${phase.name} says so on the device that '
        'scanned it', (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      await mountPair(t, c);
      await hit(t, '상대 QR 스캔 또는 붙여넣기');
      await t.enterText(find.byType(TextField), 'PUBLIC_INVALID_PAIR_FIXTURE');
      await hit(t, '입력 확인');
      c
        ..expiry = 1
        ..paired(phase, a.PairDirection.newDisplays);
      // The core ends the session before the timer of the screen looks.
      c.pairing = null;
      c.emit();
      await t.pumpAndSettle();
      expect(find.text(expiredText), findsOneWidget);
      expect(find.text(cut), findsNothing);
    });
  }
  testWidgets('a QR that expires while the keys are on their way is resumed', (
    t,
  ) async {
    final c = UiPairClient()..phase = a.AccountPhase.active;
    await mountPair(t, c);
    await hit(t, '상대 QR 스캔 또는 붙여넣기');
    await t.enterText(find.byType(TextField), 'PUBLIC_INVALID_PAIR_FIXTURE');
    await hit(t, '입력 확인');
    c
      ..expiry = 1
      ..scanTransaction = Uint8List.fromList(List.filled(16, 8))
      ..resumes = [
        a.PairResumeView(
          transaction: c.scanTransaction!,
          role: a.PairRole.existing,
        ),
      ]
      ..paired(a.PairPhase.disclosurePossible, a.PairDirection.newDisplays);
    await t.pump(const Duration(seconds: 2));
    await t.pumpAndSettle();
    expect(find.text(resumable), findsOneWidget);
    expect(find.text(expiredText), findsNothing);
  });
  testWidgets('a code refused here is not called a cut link', (t) async {
    final c = UiPairClient()..phase = a.AccountPhase.active;
    await mountPair(t, c);
    await hit(t, 'QR 표시');
    c.commandWait = Completer<void>();
    await t.ensureVisible(find.text('코드가 달라요'));
    await t.tap(find.text('코드가 달라요'));
    await t.pump();
    c.pairing = null;
    c.emit();
    await t.pump();
    expect(find.text(cut), findsNothing);
    c.commandWait!.complete();
    await t.pumpAndSettle();
    expect(find.text(cut), findsNothing);
    expect(c.matches, 1);
  });
  for (final matching in [true, false]) {
    testWidgets(
      'selected resume scan validates exact public transaction matching=$matching',
      (t) async {
        final tx = Uint8List.fromList(List.filled(16, 8));
        final c = UiPairClient()
          ..role = a.PairRole.new_
          ..phase = a.AccountPhase.candidate
          ..scanTransaction = matching ? tx : Uint8List(16);
        await mountPair(
          t,
          c,
          resume: a.PairResumeView(transaction: tx, role: a.PairRole.new_),
        );
        await hit(t, '상대 QR 스캔 또는 붙여넣기');
        await t.enterText(
          find.byType(TextField),
          'PUBLIC_INVALID_RESUME_FIXTURE',
        );
        await hit(t, '입력 확인');
        if (matching) {
          expect(find.text('ABCD-EFGH'), findsOneWidget);
          expect(c.canceled, isEmpty);
          await hit(t, '양쪽 코드가 같아요');
          expect(c.matches, 1);
        } else {
          expect(find.text('ABCD-EFGH'), findsNothing);
          expect(c.canceled, [c.flow]);
          expect(c.matches, 0);
          expect(c.approvals, 0);
        }
      },
    );
  }
  testWidgets('Active N resume uses public role not Active phase', (t) async {
    final resume = a.PairResumeView(
      transaction: Uint8List(16),
      role: a.PairRole.new_,
    );
    final c = UiPairClient()
      ..phase = a.AccountPhase.active
      ..role = a.PairRole.new_;
    await mountPair(t, c, resume: resume);
    await hit(t, 'QR 표시');
    expect(c.beganDirection, a.PairDirection.newDisplays);
    expect(c.beganResume, resume.transaction);
    expect(c.matches, 0);
    expect(c.approvals, 0);
  });
  for (final disclosed in [false, true]) {
    testWidgets('cancel warning disclosure=$disclosed without current flow', (
      t,
    ) async {
      final c = UiPairClient()
        ..phase = a.AccountPhase.active
        ..disclosed = disclosed;
      await mountPair(t, c);
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      expect(
        find.textContaining(disclosed ? '원격 사본이 지워졌다고' : '연결 취소를 요청해요'),
        findsWidgets,
      );
      expect(c.canceled, isEmpty);
    });
  }
  testWidgets(
    'a linked new device lands on the notification question by itself',
    (t) async {
      final c = UiPairClient()..role = a.PairRole.new_;
      final model = AccountModel(c);
      await model.open();
      final push = PushModel(FakePushClient(), FakePushHost());
      await t.pumpWidget(
        MaterialApp(
          home: AccountRoutes(
            model: model,
            push: push,
            child: const SizedBox(),
          ),
        ),
      );
      addTearDown(() async {
        await t.pumpWidget(const SizedBox());
        await t.pumpAndSettle();
        push.dispose();
        model.dispose();
        await c.controller.close();
      });
      await hit(t, '다른 기기로 연결');
      await hit(t, 'QR 표시');
      c.phase = a.AccountPhase.active;
      c.paired(a.PairPhase.active, c.beganDirection!);
      await t.pumpAndSettle();
      expect(find.byType(PairScreen), findsNothing);
      expect(find.text('새 메시지를 알림으로 알려 드릴까요?'), findsOneWidget);
      expect(c.canceled, isEmpty);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );
  for (final resumed in [false, true]) {
    for (final asking in [false, true]) {
      testWidgets(
        'a linked new device closes once resumed=$resumed dialog=$asking',
        (t) async {
          final c = UiPairClient()..role = a.PairRole.new_;
          final model = await mountPair(
            t,
            c,
            pushed: true,
            resume: resumed
                ? a.PairResumeView(
                    transaction: Uint8List.fromList(List.filled(16, 8)),
                    role: a.PairRole.new_,
                  )
                : null,
          );
          await hit(t, 'QR 표시');
          if (asking) {
            await t.tap(find.byTooltip('취소'));
            await t.pumpAndSettle();
            expect(find.byType(AlertDialog), findsOneWidget);
          }
          c.phase = a.AccountPhase.active;
          c.paired(a.PairPhase.active, c.beganDirection!);
          await t.pump();
          c.emit();
          await t.pumpAndSettle();
          expect(find.byType(AlertDialog), findsNothing);
          expect(find.byType(PairScreen), findsNothing);
          expect(find.text('OPEN PAIR'), findsOneWidget);
          expect(model.pairDisplay, isNull);
          expect(c.canceled, isEmpty);
        },
      );
    }
  }
  for (final leave in ['완료', 'arrow', 'back']) {
    testWidgets('a linked existing device says so and closes by $leave', (
      t,
    ) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      await mountPair(t, c, pushed: true);
      await hit(t, 'QR 표시');
      c.paired(a.PairPhase.observed, c.beganDirection!);
      await t.pumpAndSettle();
      expect(find.text('기기를 연결했어요.'), findsOneWidget);
      expect(find.byType(FilledButton), findsOneWidget);
      expect(find.text('ABCD-EFGH'), findsNothing);
      expect(find.text('PUBLIC_INVALID_PAIR_FIXTURE'), findsNothing);
      c.pairing = null; // The core's session ends after the link is done.
      c.emit();
      await t.pumpAndSettle();
      expect(find.text('기기를 연결했어요.'), findsOneWidget);
      switch (leave) {
        case 'arrow':
          await t.tap(find.byIcon(Icons.arrow_back));
        case 'back':
          await t.binding.handlePopRoute();
        default:
          await t.tap(find.text(leave));
      }
      await t.pumpAndSettle();
      expect(find.byType(AlertDialog), findsNothing);
      expect(find.byType(PairScreen), findsNothing);
      expect(find.text('OPEN PAIR'), findsOneWidget);
      expect(c.canceled, isEmpty);
    });
  }
  testWidgets('a link that completes under the close dialog drops the dialog', (
    t,
  ) async {
    final c = UiPairClient()..phase = a.AccountPhase.active;
    await mountPair(t, c, pushed: true);
    await hit(t, 'QR 표시');
    await t.tap(find.byTooltip('취소'));
    await t.pumpAndSettle();
    c.paired(a.PairPhase.observed, c.beganDirection!);
    await t.pumpAndSettle();
    expect(find.byType(AlertDialog), findsNothing);
    expect(find.text('기기를 연결했어요.'), findsOneWidget);
    await hit(t, '완료');
    expect(find.text('OPEN PAIR'), findsOneWidget);
    expect(c.canceled, isEmpty);
  });
  testWidgets('pause and disposal after completion cancel nothing', (t) async {
    final c = UiPairClient()..phase = a.AccountPhase.active;
    await mountPair(t, c);
    await hit(t, 'QR 표시');
    c.paired(a.PairPhase.observed, c.beganDirection!);
    await t.pumpAndSettle();
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await t.pumpAndSettle();
    expect(find.text('기기를 연결했어요.'), findsOneWidget);
    await t.pumpWidget(const SizedBox());
    await t.pumpAndSettle();
    expect(c.canceled, isEmpty);
  });
  const publishing = '새 기기가 들어간 목록을 게시하고 있어요';
  const awaiting = '공개 목록에 이 기기가 올라오면 연결이 끝나요';
  final tx = Uint8List.fromList(List.filled(16, 8));

  /// The key transfer of [role] is over at [phase]; the public list is not.
  Future<UiPairClient> transferred(
    WidgetTester t,
    a.PairRole role,
    a.PairPhase phase,
  ) async {
    final c = UiPairClient()
      ..role = role
      ..scanTransaction = tx
      ..phase = role == a.PairRole.new_
          ? a.AccountPhase.candidate
          : a.AccountPhase.active;
    await mountPair(t, c, pushed: true);
    await hit(t, 'QR 표시');
    if (role == a.PairRole.new_) c.phase = a.AccountPhase.pendingImport;
    c
      ..disclosed = true
      ..resumes = [a.PairResumeView(transaction: tx, role: role)];
    c.paired(phase, c.beganDirection!);
    await t.pumpAndSettle();
    return c;
  }

  for (final (role, phase) in [
    (a.PairRole.new_, a.PairPhase.receiptReady),
    (a.PairRole.new_, a.PairPhase.publishPending),
    (a.PairRole.existing, a.PairPhase.receiptVerified),
    (a.PairRole.existing, a.PairPhase.publishPending),
  ]) {
    final waiting = role == a.PairRole.new_ ? awaiting : publishing;
    testWidgets('${role.name} at ${phase.name} waits, offers no cancel and '
        'finishes without the session', (t) async {
      final c = await transferred(t, role, phase);
      expect(find.textContaining(waiting), findsOneWidget);
      expect(find.text('새 QR로 다시 시작'), findsNothing);
      expect(find.text('ABCD-EFGH'), findsNothing);
      c.pairing = null;
      c.emit();
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      expect(find.textContaining(waiting), findsOneWidget);
      // A locked account lists no transactions; that is not a published list.
      final held = (c.phase, c.resumes);
      c
        ..phase = a.AccountPhase.locked
        ..resumes = [];
      c.emit();
      await t.pumpAndSettle();
      expect(find.text('기기를 연결했어요.'), findsNothing);
      c
        ..phase = held.$1
        ..resumes = held.$2;
      c.emit();
      await t.pumpAndSettle();
      expect(find.textContaining(waiting), findsOneWidget);
      c
        ..phase = a.AccountPhase.active
        ..resumes = [];
      c.emit();
      await t.pumpAndSettle();
      if (role == a.PairRole.existing) {
        expect(find.textContaining(waiting), findsNothing);
        expect(find.text('기기를 연결했어요.'), findsOneWidget);
        await hit(t, '완료');
      }
      expect(find.text('OPEN PAIR'), findsOneWidget);
      expect(find.byType(PairScreen), findsNothing);
      expect(c.canceled, isEmpty);
    });
    testWidgets('${role.name} at ${phase.name} closes with no dialog', (
      t,
    ) async {
      final c = await transferred(t, role, phase);
      await t.binding.handlePopRoute();
      await t.pumpAndSettle();
      expect(find.byType(AlertDialog), findsNothing);
      expect(find.text('OPEN PAIR'), findsOneWidget);
      expect(c.canceled, isEmpty);
    });
  }
  testWidgets('a link that completes while the screen closes pops it once', (
    t,
  ) async {
    final c = await transferred(t, a.PairRole.new_, a.PairPhase.receiptReady);
    await t.tap(find.text('닫기'));
    await t.pump();
    c
      ..phase = a.AccountPhase.active
      ..resumes = [];
    c.emit();
    await t.pumpAndSettle();
    expect(find.text('OPEN PAIR'), findsOneWidget);
  });
  testWidgets('a new device whose existing device was revoked is told so', (
    t,
  ) async {
    final c = await transferred(t, a.PairRole.new_, a.PairPhase.publishPending);
    // The accepted list no longer has the device this one was linked with.
    c.publication = retainedPublication();
    c.publication = a.PublicationView(
      canRepublishAccepted: false,
      canReplaceConflict: false,
      leftOut: false,
      state: a.PublicationState.localBlocked,
      observedSeq: BigInt.one,
      allocatedSeq: BigInt.zero,
      accepted: c.publication!.accepted,
      tombstones: [],
      pendingCount: 0,
      pendingNotifications: [],
      gone: [],
    );
    c.emit();
    await t.pumpAndSettle();
    expect(find.textContaining(awaiting), findsNothing);
    expect(find.textContaining('이 연결은 끝낼 수 없어요'), findsOneWidget);
  });

  /// The list a new device was linked with, as the core keeps it with the keys.
  a.PublicationView storedImport() => a.PublicationView(
    canRepublishAccepted: false,
    canReplaceConflict: false,
    leftOut: false,
    state: a.PublicationState.localBlocked,
    observedSeq: BigInt.one,
    allocatedSeq: BigInt.zero,
    accepted: a.RecordView(
      generation: Uint8List(16),
      issuedAt: BigInt.one,
      expiresAt: BigInt.from(9999999999),
      devices: [
        a.DeviceView(
          installationId: Uint8List.fromList(List.filled(32, 7)),
          transportPublicKey: Uint8List(32),
          kind: a.DeviceKind.desktop,
        ),
      ],
    ),
    tombstones: [],
    pendingCount: 0,
    pendingNotifications: [],
    gone: [],
  );

  /// The window loses the focus and gets it back. The screen hides and cancels its flow.
  Future<void> awayAndBack(WidgetTester t) async {
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.inactive);
    await t.pumpAndSettle();
    t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
    await t.pumpAndSettle();
  }

  for (final shown in [false, true]) {
    testWidgets('an existing device that lost the focus while it published '
        'shows the finished link shown=$shown', (t) async {
      final c = await transferred(
        t,
        a.PairRole.existing,
        a.PairPhase.disclosurePossible,
      );
      final pair = c.pairing;
      await awayAndBack(t);
      expect(find.textContaining('민감한 내용을 숨겼어요'), findsOneWidget);
      expect(c.canceled, [c.flow]);
      if (shown) {
        // The cancel came after the transfer: the core kept the session.
        c
          ..pairing = pair
          ..paired(a.PairPhase.publishPending, c.beganDirection!);
        await t.pumpAndSettle();
        expect(find.textContaining(publishing), findsOneWidget);
      }
      c
        ..pairing = null
        ..resumes = [];
      c.emit();
      await t.pumpAndSettle();
      expect(find.textContaining('민감한 내용을 숨겼어요'), findsNothing);
      expect(find.text('기기를 연결했어요.'), findsOneWidget);
      await hit(t, '완료');
      expect(find.text('OPEN PAIR'), findsOneWidget);
      expect(c.canceled, [c.flow]);
    });
  }
  testWidgets('a link that was canceled before the transfer is not shown as '
      'finished', (t) async {
    final c = await transferred(
      t,
      a.PairRole.existing,
      a.PairPhase.awaitingApproval,
    );
    c.resumes = []; // Nothing was approved: the core stored no transaction.
    await awayAndBack(t);
    c.emit();
    await t.pumpAndSettle();
    expect(find.text('기기를 연결했어요.'), findsNothing);
    expect(find.textContaining('민감한 내용을 숨겼어요'), findsOneWidget);
  });
  testWidgets('a new device that lost the focus while it stored the keys goes '
      'on by itself', (t) async {
    final c = await transferred(t, a.PairRole.new_, a.PairPhase.comparing);
    c.phase = a.AccountPhase.candidate;
    await awayAndBack(t);
    // The transaction is known, the keys are not stored yet.
    c.phase = a.AccountPhase.pendingImport;
    c.emit();
    await t.pumpAndSettle();
    expect(find.textContaining(awaiting), findsNothing);
    c.publication = storedImport();
    c.emit();
    await t.pumpAndSettle();
    expect(find.textContaining(awaiting), findsOneWidget);
    c
      ..phase = a.AccountPhase.active
      ..resumes = [];
    c.emit();
    await t.pumpAndSettle();
    expect(find.text('OPEN PAIR'), findsOneWidget);
  });
  for (final (role, phase) in [
    (a.PairRole.existing, a.PairPhase.receiptVerified),
    (a.PairRole.new_, a.PairPhase.receiptReady),
  ]) {
    testWidgets('a transfer that ends while the canceled screen closes leaves '
        'the page below ${role.name}', (t) async {
      final c = await transferred(t, role, a.PairPhase.disclosurePossible);
      final pair = c.pairing;
      await t.tap(find.byTooltip('취소'));
      await t.pumpAndSettle();
      await t.tap(find.text('연결 취소'));
      await t.pump();
      await t.pump(const Duration(milliseconds: 50));
      expect(c.canceled, [c.flow]);
      expect(find.byType(PairScreen), findsOneWidget); // Closing.
      c
        ..pairing = pair
        ..paired(phase, c.beganDirection!);
      await t.pumpAndSettle();
      expect(find.byType(PairScreen), findsNothing);
      expect(find.text('OPEN PAIR'), findsOneWidget);
    });
  }
  for (final (role, phase) in [
    (a.PairRole.existing, a.PairPhase.receiptVerified),
    (a.PairRole.new_, a.PairPhase.active),
  ]) {
    testWidgets('a link that ends below another page leaves that page open '
        '${role.name}', (t) async {
      final c = await transferred(t, role, a.PairPhase.disclosurePossible);
      final navigator = t.state<NavigatorState>(find.byType(Navigator));
      unawaited(
        navigator.push(
          MaterialPageRoute<void>(builder: (_) => const Text('CHAT')),
        ),
      );
      await t.pumpAndSettle();
      if (role == a.PairRole.new_) c.phase = a.AccountPhase.active;
      c.paired(phase, c.beganDirection!);
      await t.pumpAndSettle();
      expect(find.text('CHAT'), findsOneWidget);
      navigator.pop();
      await t.pumpAndSettle();
      final existing = role == a.PairRole.existing;
      expect(
        find.textContaining(publishing),
        existing ? findsOneWidget : findsNothing,
      );
      expect(find.text('OPEN PAIR'), existing ? findsNothing : findsOneWidget);
    });
  }
  testWidgets('a waiting new device names the resume for a lost receipt', (
    t,
  ) async {
    await transferred(t, a.PairRole.new_, a.PairPhase.receiptReady);
    expect(find.textContaining('중단된 기기 연결 재개'), findsOneWidget);
  });
  testWidgets('a resume screen with no QR closes once this device is active', (
    t,
  ) async {
    final resume = a.PairResumeView(transaction: tx, role: a.PairRole.new_);
    final c = UiPairClient()
      ..role = a.PairRole.new_
      ..phase = a.AccountPhase.pendingImport
      ..resumes = [resume];
    await mountPair(t, c, pushed: true, resume: resume);
    c.emit();
    await t.pumpAndSettle();
    expect(find.text('QR 표시'), findsOneWidget);
    c.phase = a.AccountPhase.active;
    c.emit();
    await t.pumpAndSettle();
    expect(find.byType(PairScreen), findsNothing);
    expect(find.text('OPEN PAIR'), findsOneWidget);
    expect(c.canceled, isEmpty);
  });
  for (final stored in [true, false]) {
    testWidgets('home while a new device is not in the list yet '
        'stored=$stored', (t) async {
      final c = UiPairClient()
        ..phase = a.AccountPhase.pendingImport
        ..remoteRevoke = true
        ..resumes = [a.PairResumeView(transaction: tx, role: a.PairRole.new_)];
      if (stored) {
        c.publication = storedImport();
      }
      final model = AccountModel(c);
      await model.open();
      await t.pumpWidget(
        MaterialApp(
          home: AccountRoutes(model: model, child: const SizedBox()),
        ),
      );
      await t.pumpAndSettle();
      expect(
        find.textContaining('저절로 끝나요'),
        stored ? findsOneWidget : findsNothing,
      );
      expect(
        find.textContaining('중단된 기기 연결이 있어요'),
        stored ? findsNothing : findsOneWidget,
      );
      expect(find.text('내 기기'), findsOneWidget);
      expect(find.text('연락처'), findsNothing);
      await t.pumpWidget(const SizedBox());
      await t.pumpAndSettle();
      model.dispose();
      await c.controller.close();
    });
  }
  testWidgets('a list conflict replaces the publishing line', (t) async {
    final c = await transferred(
      t,
      a.PairRole.existing,
      a.PairPhase.disclosurePossible,
    );
    // The view of a refused put, as a_refused_list_keeps_the_finished_session has it.
    c
      ..phase = a.AccountPhase.conflict
      ..publication = retainedPublication();
    c.paired(a.PairPhase.publishPending, c.beganDirection!);
    await t.pumpAndSettle();
    expect(find.textContaining(publishing), findsNothing);
    expect(find.textContaining('다른 기기에서 목록이 바뀌었어요'), findsOneWidget);
    expect(find.text('기기를 연결했어요.'), findsNothing);
    expect(c.canceled, isEmpty);
  });
  testWidgets(
    'a resumed app nudges a pending import and an unfinished link',
    (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.pendingImport;
      final model = AccountModel(c);
      await model.open();
      await t.pumpWidget(
        MaterialApp(
          home: AccountRoutes(model: model, child: const SizedBox()),
        ),
      );
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      expect(c.nudged, 1);
      c
        ..phase = a.AccountPhase.active
        ..resumes = [
          a.PairResumeView(transaction: tx, role: a.PairRole.existing),
        ];
      c.emit();
      await t.pumpAndSettle();
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.paused);
      t.binding.handleAppLifecycleStateChanged(AppLifecycleState.resumed);
      await t.pumpAndSettle();
      expect(c.nudged, 2);
      await t.pumpWidget(const SizedBox());
      await t.pumpAndSettle();
      model.dispose();
      await c.controller.close();
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );
  for (final (role, phase) in [
    (a.PairRole.new_, a.PairPhase.comparing),
    (a.PairRole.existing, a.PairPhase.disclosurePossible),
  ]) {
    testWidgets('${role.name} at ${phase.name} still asks and cancels', (
      t,
    ) async {
      final c = await transferred(t, role, phase);
      await t.binding.handlePopRoute();
      await t.pumpAndSettle();
      expect(find.text('연결 화면을 닫을까요?'), findsOneWidget);
      await hit(t, '연결 취소');
      expect(c.canceled, [c.flow]);
      expect(find.text('OPEN PAIR'), findsOneWidget);
    });
  }
  testWidgets('expired display cleared and exact flow canceled', (t) async {
    final c = UiPairClient()
      ..phase = a.AccountPhase.active
      ..expired = true;
    await mountPair(t, c);
    await hit(t, 'QR 표시');
    await t.pump(const Duration(seconds: 2));
    await t.pumpAndSettle();
    expect(find.text('PUBLIC_INVALID_PAIR_FIXTURE'), findsNothing);
    expect(c.canceled, [c.flow]);
    expect(find.textContaining('QR이 만료'), findsOneWidget);
  });
  testWidgets(
    'device cap current and last revoke denied; target warning explicit',
    (t) async {
      final c = UiPairClient()..phase = a.AccountPhase.active;
      c.devices = List.generate(
        5,
        (i) => a.DeviceView(
          installationId: Uint8List.fromList(List.filled(32, i)),
          transportPublicKey: Uint8List(32),
          kind: a.DeviceKind.desktop,
        ),
      );
      await mountPair(t, c, devices: true);
      expect(
        t
            .widget<FilledButton>(find.widgetWithText(FilledButton, '기기 연결'))
            .onPressed,
        isNull,
      );
      expect(
        t
            .widget<TextButton>(find.widgetWithText(TextButton, '해제').first)
            .onPressed,
        isNull,
      );
      await t.ensureVisible(find.widgetWithText(TextButton, '해제').at(1));
      await t.tap(find.widgetWithText(TextButton, '해제').at(1));
      await t.pumpAndSettle();
      expect(c.revokes, 0);
      expect(find.textContaining('해제할 기기:'), findsOneWidget);
      expect(
        find.text(
          '해제하면 그 기기가 아직 전달하지 못한 글은 전달되지 않을 수 있어요. '
          '그 기기에서 아직 받지 못한 대화 기록도 받을 수 없어요.',
        ),
        findsOneWidget,
      );
      await hit(t, '기기 해제');
      expect(c.revokes, 1);
      c.devices = [
        c.devices[1],
      ]; // Last remaining device is not the current one.
      c.emit();
      await t.pumpAndSettle();
      expect(
        t.widget<TextButton>(find.widgetWithText(TextButton, '해제')).onPressed,
        isNull,
      );
    },
  );
  testWidgets('pending discard failure stays pending and refresh is explicit', (
    t,
  ) async {
    final c = UiPairClient()
      ..phase = a.AccountPhase.pendingImport
      ..remoteRevoke = true
      ..failure = r.ErrorCode.notAvailable;
    final model = await mountPair(t, c, devices: true);
    expect(c.refreshes, 0);
    await hit(t, '중단된 연결 버리기');
    await hit(t, '로컬 연결 버리기');
    expect(c.discards, 1);
    expect(model.snapshot!.phase, a.AccountPhase.pendingImport);
    expect(model.error, isNotNull);
    expect(find.text('중단된 연결 버리기'), findsOneWidget);
    await hit(t, '목록 다시 확인');
    expect(c.refreshes, 1);
  });
  testWidgets('Locked pending gate exposes explicit retry discard', (t) async {
    final c = UiPairClient()
      ..phase = a.AccountPhase.locked
      ..remoteRevoke = true
      ..failure = r.ErrorCode.storageLocked;
    final model = await mountPair(t, c, locked: true);
    await hit(t, '중단된 연결 상태 확인');
    await hit(t, '중단된 연결 버리기');
    await hit(t, '로컬 연결 버리기');
    expect(model.snapshot!.phase, a.AccountPhase.locked);
    expect(c.discards, 1);
    c.failure = null;
    await hit(t, '중단된 연결 버리기');
    await hit(t, '로컬 연결 버리기');
    expect(model.snapshot!.phase, a.AccountPhase.unconfigured);
    expect(c.discards, 2);
  });
  testWidgets('disposal during approval cancels exact flow after disclosure', (
    t,
  ) async {
    final c = UiPairClient()..phase = a.AccountPhase.active;
    await mountPair(t, c);
    await hit(t, 'QR 표시');
    c.paired(a.PairPhase.awaitingApproval, c.beganDirection!);
    await t.pumpAndSettle();
    c.commandWait = Completer<void>();
    await hit(t, '이 기기 연결 승인');
    await t.pumpWidget(const SizedBox());
    c.commandWait!.complete();
    await t.pumpAndSettle();
    expect(c.canceled, [c.flow]);
    expect(c.disclosed, isTrue);
  });
  test(
    'abandoned late scan returns no flow and cancels exact core reply',
    () async {
      final c = UiPairClient()..commandWait = Completer<void>();
      final m = AccountModel(c);
      await m.open();
      final future = m.pairScan('PUBLIC_INVALID_PAIR_FIXTURE');
      m.clearSecrets();
      c.commandWait!.complete();
      expect(await future, isNull);
      expect(c.canceled, [c.flow]);
      m.dispose();
      await c.controller.close();
    },
  );
  testWidgets('devices screen shows publish status instead of blocked', (
    t,
  ) async {
    final c = UiPairClient()
      ..phase = a.AccountPhase.localReady
      ..localPeer = Uint8List.fromList(List.filled(32, 6))
      ..publication = a.PublicationView(
        canRepublishAccepted: false,
        canReplaceConflict: false,
        leftOut: false,
        state: a.PublicationState.localBlocked,
        observedSeq: BigInt.zero,
        allocatedSeq: BigInt.one,
        tombstones: [],
        pendingCount: 1,
        pendingNotifications: [],
        gone: [],
        progress: a.PublishProgress(
          step: a.PublishStep.noAnswer,
          since: BigInt.zero,
          attempts: 1,
          nextAt: BigInt.zero,
        ),
      );
    await mountPair(t, c, devices: true);
    expect(find.text('이 기기에서 차단됨'), findsNothing);
    expect(find.text('공개 목록이 아직 응답하지 않아요. 자동으로 다시 시도하고 있어요.'), findsOneWidget);
    await hit(t, '지금 다시 시도');
    expect(c.refreshes, 1);
  });
}

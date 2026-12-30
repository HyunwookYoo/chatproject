import 'dart:async';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart' show Uint8List;
import 'package:flutter_test/flutter_test.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:chat_app/src/rust/api/chat.dart' as r;
import 'account_onboarding_test.dart' show ScreenClient, mountAccount, tapText;

final _alias = find.widgetWithText(TextField, '내가 부를 이름');

a.ContactView _contact(
  Uint8List peer, {
  bool introducing = false,
  String alias = '친구',
}) => a.ContactView(
  peerId: peer,
  alias: alias,
  verified: false,
  newDevice: false,
  deviceUnverified: false,
  introducing: introducing,
);

void main() {
  testWidgets('introducing contact shows the intro line', (t) async {
    final peer = Uint8List.fromList(List.filled(32, 1));
    final c = ScreenClient()
      ..phase = a.AccountPhase.active
      ..saved = [_contact(peer, introducing: true)];
    await mountAccount(t, c);
    await tapText(t, '\u2068친구\u2069');
    expect(find.text('상대에게 연락처 추가를 알리는 중이에요.'), findsOneWidget);
    c.saved = [_contact(peer)];
    c.emit();
    await t.pumpAndSettle();
    expect(find.text('상대에게 연락처 추가를 알리는 중이에요.'), findsNothing);
  });

  testWidgets('a contact gets another name on its page and in the list', (
    t,
  ) async {
    final peer = Uint8List.fromList(List.filled(32, 1));
    final c = ScreenClient()
      ..phase = a.AccountPhase.active
      ..saved = [_contact(peer)];
    await mountAccount(t, c);
    await tapText(t, '\u2068친구\u2069');
    await tapText(t, '이름 바꾸기');
    await t.enterText(_alias, '  ');
    await t.pump();
    // An empty name is not taken.
    await tapText(t, '바꾸기');
    expect(find.byType(AlertDialog), findsOneWidget);
    await tapText(t, '돌아가기');
    expect(c.renamed, isEmpty);

    await tapText(t, '이름 바꾸기');
    await t.enterText(_alias, ' 민수 ');
    await t.pump();
    await tapText(t, '바꾸기');
    expect(find.byType(AlertDialog), findsNothing);
    expect(c.renamed.single.$1, peer);
    expect(c.renamed.single.$2, '민수');
    expect(find.text('\u2068민수\u2069'), findsOneWidget);
    expect(find.text('\u2068친구\u2069'), findsNothing);

    // The name came from another device while the page is open.
    c.saved = [_contact(peer, alias: '지영')];
    c.emit();
    await t.pumpAndSettle();
    expect(find.text('\u2068지영\u2069'), findsOneWidget);
  });

  testWidgets('a name that was not saved says so on the page', (t) async {
    final peer = Uint8List.fromList(List.filled(32, 1));
    final c = ScreenClient()
      ..phase = a.AccountPhase.active
      ..saved = [_contact(peer)]
      ..failure = r.ErrorCode.storageLocked;
    final model = await mountAccount(t, c);
    await tapText(t, '\u2068친구\u2069');
    await tapText(t, '이름 바꾸기');
    await t.enterText(_alias, '민수');
    await t.pump();
    await tapText(t, '바꾸기');
    expect(model.error, isNotNull);
    expect(find.text(model.error!), findsOneWidget);
    expect(find.text('\u2068친구\u2069'), findsOneWidget);
  });

  testWidgets('a contact without a name can be found and named', (t) async {
    final peer = Uint8List.fromList(List.filled(32, 1));
    final c = ScreenClient()
      ..phase = a.AccountPhase.active
      ..saved = [_contact(peer, alias: '')];
    await mountAccount(t, c);
    await tapText(t, '이름 없음');
    expect(find.text('이름 없음'), findsOneWidget);
    await tapText(t, '이름 바꾸기');
    expect(t.widget<TextField>(_alias).controller!.text, isEmpty);
    await t.enterText(_alias, '민수');
    await t.pump();
    await tapText(t, '바꾸기');
    expect(find.text('\u2068민수\u2069'), findsOneWidget);
  });

  testWidgets('delete contact asks first and returns to the list', (t) async {
    final peer = Uint8List.fromList(List.filled(32, 1));
    final c = ScreenClient()
      ..phase = a.AccountPhase.active
      ..saved = [_contact(peer)];
    await mountAccount(t, c);
    await tapText(t, '\u2068친구\u2069');
    await tapText(t, '연락처 삭제');
    expect(find.text('이 연락처를 삭제할까요?'), findsOneWidget);
    expect(
      find.text(
        '대화 기록은 이 기기에 남아요. 아직 보내지 못한 메시지는 전송 취소돼요. '
        '상대는 전에 받은 내 초대로 다시 추가되지 않아요. 내 다른 기기의 연락처는 그대로예요.',
      ),
      findsOneWidget,
    );
    await tapText(t, '유지');
    expect(c.deleted, isEmpty);
    expect(find.text('이 연락처를 삭제할까요?'), findsNothing);
    expect(find.text('안전번호 확인'), findsOneWidget);

    await tapText(t, '연락처 삭제');
    await tapText(t, '연락처 삭제');
    expect(c.deleted, [peer]);
    expect(find.text('연락처'), findsOneWidget);
    expect(find.text('안전번호 확인'), findsNothing);
    expect(find.text('\u2068친구\u2069'), findsNothing);
  });

  testWidgets(
    'displayed safety consent cannot survive a local identity change',
    (t) async {
      final peer = Uint8List.fromList(List.filled(32, 1));
      final c = ScreenClient()
        ..phase = a.AccountPhase.active
        ..saved = [
          a.ContactView(
            peerId: peer,
            alias: '친구',
            verified: false,
            newDevice: false,
            deviceUnverified: false,
            introducing: false,
          ),
        ];
      await mountAccount(t, c);
      await tapText(t, '\u2068친구\u2069');
      await tapText(t, '안전번호 확인');
      await tapText(t, '상대와 별도 경로로 전체 번호를 비교했어요');
      c.localPeer = Uint8List.fromList(List.filled(32, 3));
      c.emit();
      await t.pumpAndSettle();
      expect(find.text('확인 완료'), findsNothing);
      expect(c.verifications, 0);
      expect(find.text('안전번호 확인'), findsOneWidget);
    },
  );

  testWidgets('late safety for A cannot replace or verify selected contact B', (
    t,
  ) async {
    await t.binding.setSurfaceSize(const Size(1200, 900));
    addTearDown(() => t.binding.setSurfaceSize(null));
    final peerA = Uint8List.fromList(List.filled(32, 1)),
        peerB = Uint8List.fromList(List.filled(32, 2));
    final c = ScreenClient()
      ..phase = a.AccountPhase.active
      ..saved = [
        a.ContactView(
          peerId: peerA,
          alias: '친구 A',
          verified: false,
          newDevice: false,
          deviceUnverified: false,
          introducing: false,
        ),
        a.ContactView(
          peerId: peerB,
          alias: '친구 B',
          verified: false,
          newDevice: false,
          deviceUnverified: false,
          introducing: false,
        ),
      ]
      ..safetyWait = Completer<a.SafetyDisplay>();
    await mountAccount(t, c);
    await tapText(t, '\u2068친구 A\u2069');
    await tapText(t, '안전번호 확인');
    expect(c.safetyRequests.single.$2, peerA);
    await tapText(t, '\u2068친구 B\u2069');
    c.safetyWait!.complete(
      a.SafetyDisplay(
        digest: Uint8List.fromList(List.filled(32, 9)),
        groups: 'PUBLIC_A_SAFETY',
        qr: 'PUBLIC_A_QR',
      ),
    );
    await t.pumpAndSettle();
    expect(find.text('PUBLIC_A_SAFETY'), findsNothing);
    expect(find.text('\u2068친구 B\u2069'), findsNWidgets(2));
    expect(find.text('확인 완료'), findsNothing);
    expect(c.verifications, 0);
    c.safetyWait = null;
    await tapText(t, '안전번호 확인');
    expect(c.safetyRequests.last.$2, peerB);
    await tapText(t, '상대와 별도 경로로 전체 번호를 비교했어요');
    await tapText(t, '확인 완료');
    expect(c.verifiedPeer, peerB);
    expect(c.verifiedDigest, List.generate(32, (i) => i));
  });
  testWidgets('changed local identity invalidates pending safety response', (
    t,
  ) async {
    final peer = Uint8List.fromList(List.filled(32, 1));
    final c = ScreenClient()
      ..phase = a.AccountPhase.active
      ..saved = [
        a.ContactView(
          peerId: peer,
          alias: '친구',
          verified: false,
          newDevice: false,
          deviceUnverified: false,
          introducing: false,
        ),
      ]
      ..safetyWait = Completer<a.SafetyDisplay>();
    await mountAccount(t, c);
    await tapText(t, '\u2068친구\u2069');
    await tapText(t, '안전번호 확인');
    c.localPeer = Uint8List.fromList(List.filled(32, 3));
    c.emit();
    c.safetyWait!.complete(
      a.SafetyDisplay(
        digest: Uint8List(32),
        groups: 'PUBLIC_OLD_LOCAL_SAFETY',
        qr: 'PUBLIC_OLD_QR',
      ),
    );
    await t.pumpAndSettle();
    expect(find.text('PUBLIC_OLD_LOCAL_SAFETY'), findsNothing);
    expect(find.text('확인 완료'), findsNothing);
    expect(c.verifications, 0);
  });

  testWidgets(
    'selected contact status follows the coherent account projection',
    (t) async {
      final c = ScreenClient()..phase = a.AccountPhase.active;
      final m = await mountAccount(t, c);
      await tapText(t, '초대 붙여넣기');
      await t.enterText(find.byType(TextField), 'PUBLIC_INVITE');
      await tapText(t, '초대 확인');
      await t.enterText(_alias, '친구');
      expect(find.textContaining('읽음 표시 보내기’를 켜면'), findsOneWidget);
      await tapText(t, '연락처 추가');
      await tapText(t, '\u2068친구\u2069');
      final previous = c.saved.single;
      c.saved = [
        a.ContactView(
          peerId: previous.peerId,
          alias: previous.alias,
          verified: true,
          newDevice: true,
          deviceUnverified: false,
          introducing: false,
        ),
      ];
      final list = Uint8List.fromList(List.filled(32, 9));
      c.remoteRecords = [
        a.RemoteRecordView(
          peer: previous.peerId,
          acceptedGeneration: Uint8List(16),
          acceptedHash: list,
          conflictReturns: false,
          cached: false,
        ),
      ];
      c.emit();
      await t.pumpAndSettle();
      expect(find.text('안전번호 확인됨'), findsOneWidget);
      expect(find.text('상대에게 새 기기가 있어요'), findsOneWidget);
      c.failure = r.ErrorCode.storageFull;
      await tapText(t, '닫기');
      expect(c.dismissed.single.$1, previous.peerId);
      expect(c.dismissed.single.$2, list);
      expect(find.text(m.error!), findsOneWidget);
    },
  );

  testWidgets(
    'wide layout keeps contacts beside selected detail at 200 percent',
    (t) async {
      await t.binding.setSurfaceSize(const Size(1200, 900));
      addTearDown(() => t.binding.setSurfaceSize(null));
      final c = ScreenClient()..phase = a.AccountPhase.active;
      await mountAccount(t, c, scale: 2);
      await tapText(t, '초대 붙여넣기');
      await t.enterText(find.byType(TextField), 'PUBLIC_INVITE');
      await tapText(t, '초대 확인');
      await t.enterText(_alias, '친구');
      await tapText(t, '연락처 추가');
      await tapText(t, '\u2068친구\u2069');
      expect(find.text('연락처'), findsOneWidget);
      expect(find.text('안전번호 확인'), findsOneWidget);
      expect(find.text('\u2068친구\u2069'), findsNWidgets(2));
      expect(t.takeException(), isNull);
    },
  );

  testWidgets('64/65 UTF8 name and isolated suggestion require explicit add', (
    t,
  ) async {
    final c = ScreenClient()..phase = a.AccountPhase.active;
    await mountAccount(t, c);
    await tapText(t, '초대 붙여넣기');
    await t.enterText(find.byType(TextField), 'PUBLIC_INVITE');
    await tapText(t, '초대 확인');
    expect(c.accepts, 0);
    expect(find.textContaining('\u2068'), findsWidgets);
    await t.enterText(_alias, '가' * 21 + 'ab');
    await tapText(t, '연락처 추가');
    expect(c.accepts, 0);
    expect(find.text('이름은 UTF-8 64바이트까지 입력할 수 있어요.'), findsOneWidget);
    await t.enterText(_alias, '가' * 21 + 'a');
    await tapText(t, '연락처 추가');
    expect(c.accepts, 1);
  });
  testWidgets('duplicate_contact_keeps_alias', (t) async {
    final c = ScreenClient()..phase = a.AccountPhase.active;
    await mountAccount(t, c);
    for (var i = 0; i < 2; i++) {
      await tapText(t, '초대 붙여넣기');
      await t.enterText(find.byType(TextField), 'PUBLIC_INVITE');
      await tapText(t, '초대 확인');
      await t.enterText(_alias, i == 0 ? '내 별칭' : '다른 별칭');
      await tapText(t, '연락처 추가');
    }
    expect(c.saved.single.alias, '내 별칭');
    expect(find.text('다른 별칭'), findsNothing);
  });
  testWidgets('verification_requires_explicit_digest_confirm', (t) async {
    final c = ScreenClient()..phase = a.AccountPhase.active;
    await mountAccount(t, c);
    await tapText(t, '초대 붙여넣기');
    await t.enterText(find.byType(TextField), 'PUBLIC_INVITE');
    await tapText(t, '초대 확인');
    await tapText(t, '연락처 추가');
    await tapText(t, '\u2068${c.saved.first.alias}\u2069');
    await tapText(t, '안전번호 확인');
    expect(
      find.text(
        List.generate(32, (i) => i.toRadixString(16).padLeft(2, '0')).join(),
      ),
      findsOneWidget,
    );
    expect(c.verifications, 0);
    await tapText(t, '확인 완료');
    expect(c.verifications, 0);
    await tapText(t, '상대와 별도 경로로 전체 번호를 비교했어요');
    await tapText(t, '확인 완료');
    expect(c.verifications, 1);
    expect(c.saved.single.verified, isTrue);
  });
}

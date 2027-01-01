import 'package:chat_app/account/account_model.dart';
import 'package:chat_app/src/rust/api/account.dart' as a;
import 'package:flutter/material.dart';
import 'package:flutter/services.dart' show Uint8List;
import 'package:flutter_test/flutter_test.dart';

import 'account_onboarding_test.dart' show ScreenClient, mountAccount, tapText;

const _title = '계정에서 해제된 기기가 있어요';
final _phoneAt = DateTime(2027, 1, 2, 14, 5);

a.GoneDevice _gone(int seed, a.DeviceKind kind, DateTime at) => a.GoneDevice(
  installationId: Uint8List.fromList(List.filled(32, seed)),
  kind: kind,
  at: BigInt.from(at.millisecondsSinceEpoch ~/ 1000),
);
final _phone = _gone(0, a.DeviceKind.mobile, _phoneAt);
final _pc = _gone(255, a.DeviceKind.desktop, DateTime(2027, 1, 3, 9));
const _phoneLine = '모바일 · aaaaaaaa · 2027.01.02 14:05에 확인';
const _pcLine = '데스크톱 · 77777777 · 2027.01.03 09:00에 확인';

ScreenClient _client(List<a.GoneDevice> gone) => ScreenClient()
  ..phase = a.AccountPhase.active
  ..gone = gone;

void main() {
  testWidgets('without a device that went out nothing is said', (t) async {
    await mountAccount(t, _client([]));
    expect(find.text(_title), findsNothing);
    await tapText(t, '내 기기');
    expect(find.text(_title), findsNothing);
  });

  testWidgets('the first page names every device and leads to 내 기기', (t) async {
    await mountAccount(t, _client([_phone, _pc]));
    expect(find.text(_title), findsOneWidget);
    expect(find.text(_phoneLine), findsOneWidget);
    expect(find.text(_pcLine), findsOneWidget);
    await tapText(t, '내 기기 보기');
    expect(find.text('이전에 수용한 기기 목록'), findsOneWidget);
    expect(find.text(_title), findsOneWidget);
    expect(find.text(_phoneLine), findsOneWidget);
    expect(find.text('내 기기 보기'), findsNothing);
  });

  testWidgets('it stays until the person closes it, also after a restart', (
    t,
  ) async {
    final client = _client([_phone]);
    await mountAccount(t, client);
    client.emit();
    await t.pumpAndSettle();
    expect(find.text(_title), findsOneWidget);
    // The app starts again and reads the account from the core.
    await t.pumpWidget(const SizedBox());
    final AccountModel model = await mountAccount(t, client);
    expect(find.text(_phoneLine), findsOneWidget);
    await tapText(t, '내 기기 보기');
    await tapText(t, '닫기');
    expect(client.closed, [_phone]);
    expect(find.text(_title), findsNothing);
    expect(model.snapshot!.publication.gone, isEmpty);
    await t.pageBack();
    await t.pumpAndSettle();
    expect(find.text(_title), findsNothing);
  });

  testWidgets('a device that goes meanwhile is not closed with the others', (
    t,
  ) async {
    final client = _client([_phone]);
    await mountAccount(t, client);
    // The core knows of it, and the screen does not yet.
    client.gone = [_phone, _pc];
    await tapText(t, '닫기');
    expect(client.closed, [_phone]);
    expect(find.text(_phoneLine), findsNothing);
    expect(find.text(_pcLine), findsOneWidget);
  });

  testWidgets('it fits a small screen at 200 percent', (t) async {
    await t.binding.setSurfaceSize(const Size(360, 640));
    addTearDown(() => t.binding.setSurfaceSize(null));
    await mountAccount(t, _client([_phone, _pc]), scale: 2);
    expect(find.text(_title), findsOneWidget);
    expect(find.bySemanticsLabel('해제된 기기 알림 닫기'), findsOneWidget);
    expect(t.takeException(), isNull);
  });
}

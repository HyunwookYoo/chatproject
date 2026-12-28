import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:chat_e2e/src/controller.dart';
import 'package:chat_e2e/src/diagnostic.dart';
import 'package:chat_e2e/src/group_scenario.dart';
import 'package:chat_e2e/src/protocol.dart';
import 'package:chat_e2e/src/push_scenario.dart' show AppNotification;
import 'package:test/test.dart';
import 'controller_test.dart' show MockParticipant;

const privateMarker = 'PRIVATE_M9_GROUP_ID_AND_NAME_SENTINEL';

Future<ProcessResult> cli(String profile, String root) =>
    Process.run(Platform.resolvedExecutable, [
      'run',
      'bin/run.dart',
      '--profile',
      profile,
      '--scenario',
      'm9',
      '--repo-root',
      root,
    ]);

Future<void> run(GroupFixture fixture, {Duration? timeout}) => runGroupScenario(
  fixture.controller,
  GroupCast(
    founder: fixture.participants['founder']!,
    keeper: fixture.participants['keeper']!,
    leaver: fixture.participants['leaver']!,
    phone: fixture.participants['phone']!,
    removed: fixture.participants['removed']!,
  ),
  airplane: (participant, on) async =>
      fixture.actions.add('${participant.name} airplane $on'),
  foreground: (participant) async =>
      fixture.actions.add('${participant.name} foreground'),
  stop: fixture.stop,
  notifications: (participant) async => fixture.posted,
  evidence: (stage, data) => fixture.stages.add((stage, data)),
  timeout: timeout ?? const Duration(seconds: 2),
  slow: timeout ?? const Duration(seconds: 2),
  quiet: const Duration(milliseconds: 100),
);

void main() {
  test('CLI admits m9 on android and preserves failure cleanup', () async {
    final root = await Directory.systemTemp.createTemp('m9-cli-');
    try {
      final result = await cli('android', root.path);
      expect(result.exitCode, 1);
      expect(result.stdout, isNot(contains('PASS')));
      final records = root.listSync(recursive: true).whereType<File>();
      expect(records.any((file) => file.path.endsWith('failure.log')), isTrue);
    } finally {
      await root.delete(recursive: true);
    }
  });
  for (final profile in ['windows', 'mixed']) {
    test('CLI refuses m9 on $profile: it needs two emulators', () async {
      final root = await Directory.systemTemp.createTemp('m9-cli-');
      try {
        final result = await cli(profile, root.path);
        expect(result.exitCode, 64);
        expect(result.stderr, contains('m9'));
        expect(root.listSync(recursive: true), isEmpty);
      } finally {
        await root.delete(recursive: true);
      }
    });
  }
  test('group results and errors are wholly redacted', () async {
    final logs = await Directory.systemTemp.createTemp('m9-private-');
    final controller = await Controller.start(port: 0, logDir: logs);
    final peer = await MockParticipant.connect(controller);
    try {
      await peer.next();
      final participant = await controller.waitParticipant('node');
      final call = participant.call('group_local_view', {
        'group': privateMarker,
      });
      final command = await peer.next();
      peer.result(command['id'] as int, {'title': privateMarker});
      expect(await call, {'title': privateMarker});
      final failure = expectLater(
        participant.call('group_local_leave', {'group': privateMarker}),
        throwsA(
          isA<RpcError>()
              .having((e) => e.detail, 'detail', '[redacted]')
              .having((e) => e.op, 'op', 'group_local_leave'),
        ),
      );
      final next = await peer.next();
      peer.send({
        'type': 'result',
        'id': next['id'],
        'ok': false,
        'error': {'code': 'NotAvailable', 'detail': privateMarker},
      });
      await failure;
      await controller.close();
      final retained = await File('${logs.path}/wire.jsonl').readAsString();
      expect(retained, isNot(contains(privateMarker)));
    } finally {
      await peer.close();
      await controller.close();
      await logs.delete(recursive: true);
    }
  });
  test('a group op is a wait that the summary may name', () {
    final waits = safeWaits({'group_local_join': 4}, const {}, const {});
    expect(waits, [
      {'name': 'group_local_join', 'ms': 4},
    ]);
  });
  test('the steps run in order and leave counts only', () async {
    final fixture = GroupFixture();
    await fixture.start();
    waitMs.clear();
    try {
      await run(fixture);
      expect(fixture.stages.map((s) => s.$1), [
        'all_in',
        'rivals',
        'three_left',
        'sender_off',
        'phone_received',
        'removed_got_nothing',
      ]);
      expect(fixture.actions, [
        'founder create',
        'keeper join',
        'leaver join',
        'phone join',
        'removed join',
        'founder text',
        'founder offline true',
        'removed offline true',
        // Both were asked before either answered: the fixture holds the
        // answers back until it has both.
        'leaver leave',
        'founder remove',
        'founder offline false',
        'removed offline false',
        'phone airplane true',
        'phone offline true',
        'founder text',
        'founder direct text',
        'founder stopped',
        'phone airplane false',
        'phone offline false',
        'phone foreground',
      ]);
      for (final (_, data) in fixture.stages) {
        expect(
          data.values,
          everyElement(
            anyOf(isA<int>(), isA<bool>(), everyElement(isA<int>())),
          ),
        );
      }
      expect(fixture.stages[1].$2, {
        'founder_commits': [1, 2],
        'keeper_commits': [2],
        'phone_commits': <int>[],
      });
      expect(fixture.stages[2].$2, {
        'people': 3,
        'epoch': 3,
        'founder_commits': [1, 2],
        'keeper_commits': [2, 3],
        'phone_commits': <int>[],
      });
      expect(
        waitMs.keys,
        containsAll([
          'Group scenario deadline: all_in',
          'Group scenario deadline: rivals',
          'Group scenario deadline: three_left',
          'Group scenario deadline: keeper_has_text',
          'Group scenario deadline: phone_received',
        ]),
      );
    } finally {
      waitMs.clear();
      await fixture.close();
    }
  });
  test('only the founder is anyone\'s contact', () async {
    final fixture = GroupFixture();
    await fixture.start();
    try {
      await run(fixture);
      expect(fixture.contacts, {
        for (final guest in ['keeper', 'leaver', 'phone', 'removed']) ...{
          'founder $guest',
          '$guest founder',
        },
      });
    } finally {
      await fixture.close();
    }
  });
  for (final (fault, step, facts) in [
    (
      'forked',
      'three_left',
      {
        'm9_tip_founder': 'a',
        'm9_tip_keeper': 'a',
        'm9_tip_phone': 'b',
        'm9_tip_leaver': 'none',
        'm9_phase_removed': 'Left',
        'm9_members_phone': 'p3',
        'm9_epoch_phone': 'e3',
        'm9_made_keeper': 'c2',
        'm9_lost_phone': 'no',
        'm9_texts_phone': 't1',
      },
    ),
    (
      'strangers_apart',
      'linked',
      {
        'm9_links_founder': 'l4',
        'm9_links_keeper': 'l1',
        'm9_devices_keeper': 'd5',
        'm9_waiting_keeper': 'w0',
      },
    ),
    (
      'never_back',
      'phone_received',
      {
        // The founder is off by then: nobody can ask it any more.
        'm9_network_founder': 'unknown',
        'm9_phase_founder': 'unknown',
        'm9_tip_founder': 'unknown',
        'm9_network_phone': 'Online',
        'm9_texts_phone': 't1',
        'm9_texts_keeper': 't2',
      },
    ),
    ('deaf', 'removed_reachable', {'m9_phase_removed': 'Left'}),
    ('member_missing', 'all_in', {'m9_members_phone': 'p4'}),
    ('device_left_over', 'all_in', {'m9_devices_phone': 'd6plus'}),
    ('other_name', 'all_in', {'m9_members_phone': 'p5'}),
    ('text_lost', 'first_text', {'m9_texts_leaver': 't0'}),
    ('no_first_alert', 'first_alert', {'m9_texts_phone': 't1'}),
    ('not_posted', 'first_posted', {'m9_texts_phone': 't1'}),
    ('never_cut', 'apart', {'m9_network_founder': 'Online'}),
    ('one_maker', 'rivals', {'m9_made_founder': 'c2', 'm9_made_keeper': 'c0'}),
    (
      'other_parent',
      'rivals',
      {'m9_made_founder': 'c2', 'm9_made_keeper': 'c1'},
    ),
    ('knew_both', 'rivals', {'m9_devices_founder': 'd3'}),
    ('lingers', 'out', {'m9_phase_removed': 'Leaving'}),
    ('still_on', 'phone_off', {'m9_network_phone': 'Online'}),
    ('keeper_missed', 'keeper_has_text', {'m9_texts_keeper': 't1'}),
    ('not_posted_again', 'phone_posted', {'m9_texts_phone': 't2'}),
  ]) {
    test('$fault runs into the limit of $step and notes fixed facts', () async {
      final fixture = GroupFixture()..fault = fault;
      await fixture.start();
      failureFacts.clear();
      try {
        final text = 'Group scenario deadline: $step';
        await expectLater(
          run(fixture, timeout: const Duration(seconds: 1)),
          throwsA(
            isA<ScenarioDeadline>().having((e) => e.message, 'text', text),
          ),
        );
        expect(loadSafeDetails(), contains(text));
        for (final MapEntry(:key, :value) in facts.entries) {
          expect(failureFacts, containsPair(key, value));
        }
        // Every key and value is an allowed one.
        expect(safeFacts(failureFacts, loadSafeFacts()), failureFacts);
        expect(failureFacts.length, 5 * 11);
      } finally {
        failureFacts.clear();
        await fixture.close();
      }
    });
  }
  for (final (fault, code) in [
    ('early', 'phone_isolated'),
    ('duplicate', 'phone_once'),
    ('gap', 'phone_once'),
    ('second_alert', 'one_alert'),
    ('two_in_one_alert', 'one_alert'),
    ('posted_twice', 'one_posted'),
    ('queue', 'no_queue'),
    ('push', 'no_push'),
    ('leak', 'removed_got_nothing'),
    ('removed_off', 'removed_got_nothing'),
    ('extra_contact', 'strangers'),
  ]) {
    test('the scenario fails on $fault', () async {
      final fixture = GroupFixture()..fault = fault;
      await fixture.start();
      try {
        final text = 'Group scenario: $code';
        await expectLater(
          run(fixture),
          throwsA(isA<StateError>().having((e) => e.message, 'code', text)),
        );
        expect(loadSafeDetails(), contains(text));
      } finally {
        failureFacts.clear();
        await fixture.close();
      }
    });
  }
}

const people = ['founder', 'keeper', 'leaver', 'phone', 'removed'];

// Orchestration fixture only: no native account, MLS or network claim.
class GroupFixture {
  late Directory logs;
  late Controller controller;
  final sockets = <String, WebSocket>{};
  final participants = <String, Participant>{};
  final actions = <String>[];
  final stages = <(String, Map<String, Object?>)>[];
  final contacts = <String>{};
  String? fault;
  final active = <String>{};
  final joined = <String>{};
  final out = <String>{};
  // Who is out as each device sees it: a side that is cut off knows only of
  // its own change, until everybody is on again.
  final gone = {for (final name in people) name: <String>{}};
  final made = <String, List<Map<String, Object?>>>{};
  final tip = {for (final name in people) name: 'first'};
  final offline = <String>{};
  // The texts each device shows in the group.
  final texts = {for (final name in people) name: <String>[]};
  var missed = <String>[];
  var direct = 0;
  var alerts = 0;
  var notified = 0;
  var posted = <AppNotification>[];
  final both = Completer<void>();

  List<int> peer(String name) => List.filled(32, people.indexOf(name) + 1);
  List<int> dm(String name) => List.filled(32, people.indexOf(name) + 11);

  Future<void> start() async {
    logs = await Directory.systemTemp.createTemp('m9-scenario-');
    controller = await Controller.start(
      port: 0,
      logDir: logs,
      accountRecords: true,
    );
    for (final name in people) {
      await join(name);
    }
  }

  List<String> byHash(List<String> names) =>
      [...names]..sort((a, b) => hashed(peer(a)).compareTo(hashed(peer(b))));

  Future<void> stop(Participant participant) async {
    actions.add('${participant.name} stopped');
    await sockets.remove(participant.name)!.close();
  }

  List<String> members(String of) => [
    for (final name in people)
      if ((name == 'founder' || joined.contains(name)) &&
          !gone[of]!.contains(name))
        name,
  ];

  void commit(String name, int epoch, String after) {
    made[name] = [
      ...?made[name],
      {
        'epoch': epoch,
        'commit': 'by $name $epoch',
        'parent': fault == 'other_parent' && name == 'keeper' && epoch == 2
            ? 'another'
            : after,
      },
    ];
    tip[name] = 'by $name $epoch';
  }

  // Both sides made their change. The keeper takes the founder's Commit and
  // makes the one that brings its own change back.
  void meet() {
    for (final name in people) {
      gone[name] = {...out};
    }
    commit('keeper', 3, tip['founder']!);
    for (final name in people) {
      tip[name] = tip['keeper']!;
    }
  }

  void give(String name, String text) {
    if (fault == 'text_lost' && name == 'leaver') return;
    texts[name]!.add(text);
    if (name != 'phone') return;
    final late = text == missed.lastOrNull;
    if (fault == 'no_first_alert') return;
    alerts += fault == 'second_alert' && late ? 2 : 1;
    notified += fault == 'two_in_one_alert' && late ? 2 : 1;
    if (fault == 'not_posted' || fault == 'not_posted_again' && late) return;
    final shown = AppNotification(
      'message',
      'm9 group',
      'founder: ${bodies[text]}',
    );
    posted = [shown, if (fault == 'posted_twice' && late) shown];
  }

  final bodies = <String, String>{};

  void back() {
    if (fault == 'never_back') return;
    for (final text in missed) {
      give('phone', text);
      if (fault == 'duplicate') texts['phone']!.add(text);
    }
    missed = [...missed];
  }

  Future<Object?> handle(String name, String op, Map args) async {
    switch (op) {
      case 'account_local_snapshot':
        final on = active.contains(name);
        return {
          'phase': on ? 'Active' : 'Unconfigured',
          'public_peer_id': on ? peer(name) : null,
        };
      case 'account_local_begin_create':
        return {
          'flow': List.filled(16, 9),
          'words': List.filled(24, privateMarker),
          'positions': [1, 2, 3],
        };
      case 'account_local_confirm_create':
        active.add(name);
      case 'account_local_create_invite':
        return '$privateMarker $name';
      case 'account_local_accept_invite':
        contacts.add('$name ${(args['input'] as String).split(' ').last}');
        return {'verified': false};
      case 'account_local_refresh_record' ||
          'account_local_route' ||
          'account_local_connect_account':
        break;
      case 'network_info':
        final off =
            offline.contains(name) &&
                !(fault == 'never_cut' && name == 'founder') &&
                !(fault == 'still_on' && name == 'phone') ||
            fault == 'removed_off' &&
                name == 'removed' &&
                !sockets.containsKey('founder');
        return {
          'ticket': off ? null : 'ticket-$name',
          'state': off ? 'Stopped' : 'Online',
        };
      case 'set_offline':
        final off = args['offline'] as bool;
        actions.add('$name offline $off');
        off ? offline.add(name) : offline.remove(name);
        if (!off && name == 'phone') back();
        if (!off && offline.isEmpty && out.length == 2 && name == 'removed') {
          meet();
        }
      case 'mailbox_local_test_counters':
        return {'missing': 0, 'notifications': alerts, 'notified': notified};
      case 'queue_local_test_counts':
        return {'created': fault == 'queue' ? 1 : 0};
      case 'push_local_status':
        return {
          'enabled': true,
          'platform': null,
          'handles': fault == 'push' ? 1 : 0,
        };
      case 'message_local_open_dm':
        return {'id': dm(name)};
      case 'message_local_load_messages':
        return {
          'items': [
            {
              'key': {'conversation': args['conversation'], 'id': 1},
              'kind': 'Invite',
            },
            for (var n = 0; name == 'removed' && n < direct; n++)
              {
                'key': {'conversation': args['conversation'], 'id': n + 2},
                'kind': 'Text',
              },
          ],
        };
      case 'message_local_send_text':
        actions.add('$name direct text');
        if (fault != 'deaf') direct++;
        return {'key': privateMarker};
      case 'group_local_create':
        actions.add('$name create');
        return {'group': 'g'};
      case 'group_local_join':
        actions.add('$name join');
        joined.add(name);
        if (joined.length == 4) {
          commit('founder', 1, 'none');
          for (final name in people) {
            tip[name] = tip['founder']!;
          }
        }
        return {'group': 'g'};
      case 'group_local_leave' || 'group_local_remove':
        actions.add('$name ${op.split('_').last}');
        out.add(op.endsWith('leave') ? name : 'removed');
        if (op.endsWith('leave')) {
          for (final name in ['keeper', 'leaver', 'phone']) {
            gone[name] = {'leaver'};
          }
          final before = tip['keeper']!;
          tip['phone'] = 'by keeper 2';
          if (fault == 'one_maker') {
            tip['keeper'] = 'by keeper 2';
          } else {
            commit('keeper', 2, before);
          }
        } else {
          gone['founder'] = {'removed', if (fault == 'knew_both') 'leaver'};
          commit('founder', 2, tip['founder']!);
        }
        if (out.length == 2) both.complete();
        await both.future;
      case 'group_local_send_text':
        actions.add('$name text');
        final text = hashed(args['id'] as List);
        bodies[text] = args['body'] as String;
        for (final to in members(name)) {
          if (fault == 'keeper_missed' && to == 'keeper' && out.isNotEmpty) {
            continue;
          }
          if (offline.contains(to)) {
            missed.add(text);
            if (fault == 'early') texts[to]!.add(text);
          } else {
            give(to, text);
          }
        }
        if (fault == 'leak' && out.isNotEmpty) texts['removed']!.add(text);
        return {'text': text};
      case 'group_local_view':
        return {
          'title': 'hash',
          'phase': gone[name]!.contains(name) ? 'Left' : 'Member',
          'connecting': false,
          'invited': 0,
          'members': [
            for (final member in byHash(members(name)))
              // On every device, so that they agree and are all wrong.
              if (!(fault == 'member_missing' && member == 'keeper'))
                {
                  'peer': hashed(peer(member)),
                  'name':
                      fault == 'other_name' &&
                          name == 'phone' &&
                          member == 'keeper'
                      ? 'another'
                      : 'hash of $member',
                  'owner': member == 'founder',
                  'me': member == name,
                  'contact':
                      member != name &&
                          (name == 'founder' || member == 'founder')
                      ? true
                      : fault == 'extra_contact' &&
                            name == 'phone' &&
                            member == 'keeper',
                },
          ],
        };
      case 'group_local_facts':
        final left = gone[name]!.contains(name);
        final apart = fault == 'strangers_apart' && name != 'founder';
        return {
          'phase': !left
              ? 'Member'
              : fault == 'lingers' && name == 'removed'
              ? 'Leaving'
              : 'Left',
          'tip': left
              ? null
              : fault == 'forked' && name == 'phone' && out.isNotEmpty
              ? 'other'
              : tip[name],
          'epoch': left ? null : 1 + gone[name]!.length,
          'made': left ? <Object?>[] : made[name] ?? <Object?>[],
          'devices': [
            if (!left)
              for (final member in byHash(members(name))) hashed(peer(member)),
            if (fault == 'device_left_over' && name == 'phone') 'another',
          ],
          'links': left
              ? 0
              : apart
              ? 1
              : members(name).length - 1,
          'waiting': 0,
          'lost': false,
          'texts': texts[name],
          'gaps': fault == 'gap' && name == 'phone' ? 1 : 0,
        };
      default:
        throw StateError('Unexpected fixture operation $op');
    }
    return null;
  }

  Future<void> join(String name) async {
    final socket = await WebSocket.connect('ws://127.0.0.1:${controller.port}');
    sockets[name] = socket;
    socket.listen((raw) async {
      final request = jsonDecode(raw as String) as Map;
      if (request['type'] != 'cmd') return;
      final result = await handle(
        name,
        request['op'] as String,
        request['args'] as Map,
      );
      socket.add(
        jsonEncode({
          'type': 'result',
          'id': request['id'],
          'ok': true,
          'value': result,
        }),
      );
    });
    socket.add(
      jsonEncode({
        'type': 'hello',
        'name': name,
        'instance': name,
        'protocol': puppetProtocol,
        'relay': localRelay,
      }),
    );
    participants[name] = await controller.waitParticipant(name);
  }

  Future<void> close() async {
    for (final socket in sockets.values) {
      await socket.close();
    }
    try {
      await controller.close();
    } catch (_) {}
    await logs.delete(recursive: true);
  }
}

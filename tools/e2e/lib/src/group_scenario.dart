import 'dart:async';
import 'dart:convert';

import 'package:crypto/crypto.dart';

import 'controller.dart';
import 'diagnostic.dart';
import 'mailbox_scenario.dart' show AirplaneMode, Foreground;
import 'protocol.dart';
import 'push_scenario.dart' show AppNotification;

/// Who plays whom. Three stay to the end: the founder, whom nobody can remove
/// and who sends the text of step 3; the keeper, who hands it on; and the
/// phone, which missed it. So the leaver and the removed one are the others.
class GroupCast {
  const GroupCast({
    required this.founder,
    required this.keeper,
    required this.leaver,
    required this.phone,
    required this.removed,
  });

  /// A node whose process can be stopped.
  final Participant founder;
  final Participant keeper;
  final Participant leaver;

  /// An app that can go off the network.
  final Participant phone;
  final Participant removed;

  List<Participant> get guests => [keeper, leaver, phone, removed];
  List<Participant> get all => [founder, ...guests];
  List<Participant> get stay => [founder, keeper, phone];
  Map<String, Participant> get sides => {
    'founder': founder,
    'keeper': keeper,
    'leaver': leaver,
    'phone': phone,
    'removed': removed,
  };
}

/// How the puppet names a group, a person or a text (`group_local_*`).
String hashed(List<Object?> id) => sha256.convert(id.cast<int>()).toString();

/// M9 ④ (spec 15): five people with one device each in one group, over the
/// local relay. No queue server and no push proxy is configured, so what a
/// device misses can only come from another member.
///
/// The founder and each guest are contacts, because an invite is a 1:1 message.
/// The guests are strangers to each other: they get each other's account
/// records from the group. Each participant learns every address
/// ([routes]), which stands in for the public address lookup: local endpoints
/// have none, and a card names only an HTTPS relay by its host name, which the
/// local relay is not.
///
/// 1. The founder makes the group and invites four, who accept. All five show
///    the same five people, are at the same last Commit and have a session with
///    each other. The founder's first text comes to all.
/// 2. The founder and the removed one are cut off from the others. The founder
///    takes the removed one out while the leaver leaves, and neither side hears
///    of the other's change: the founder commits the removal, and the keeper or
///    the phone commits the leave, on the same Commit. Then they meet, and the
///    three that stay end at the same last Commit.
/// 3. The phone goes off the network. The founder writes a text, which the
///    keeper gets, and its process ends. The phone comes back and gets the
///    text: one line, one alert, one notification of the app.
/// 4. The removed one, which is on and got a 1:1 text that the founder wrote
///    after the group text, has nothing after the first text.
Future<void> runGroupScenario(
  Controller controller,
  GroupCast cast, {
  required AirplaneMode airplane,
  required Foreground foreground,
  required Future<void> Function(Participant) stop,
  // What the participant's app has posted.
  required Future<List<AppNotification>> Function(Participant) notifications,
  void Function(String, Map<String, Object?>)? evidence,
  Duration timeout = const Duration(seconds: 60),
  // A Commit is made in turns 10 s apart, and a dial that failed rests 30 s.
  Duration slow = const Duration(minutes: 3),
  // Texts that come together are gathered for up to 5 s before an alert.
  Duration quiet = const Duration(seconds: 12),
}) async {
  final GroupCast(:founder, :keeper, :leaver, :phone, :removed) = cast;
  Map<String, Object?> object(Object? value) =>
      (value as Map).cast<String, Object?>();
  bool same(Object? left, Object? right) =>
      jsonEncode(left) == jsonEncode(right);
  void require(bool ok, String code) {
    if (!ok) throw StateError('Group scenario: $code');
  }

  // The participant of the latest call, named by a deadline.
  String? who;
  Future<Object?> call(
    Participant p,
    String op, [
    Map<String, Object?> args = const {},
  ]) {
    who = p.name;
    return p.call(op, args, timeout: timeout);
  }

  Object? group;
  Future<T> until<T>(
    Future<T> Function() read,
    bool Function(T) matches,
    String phase, {
    Duration? within,
  }) async {
    final name = 'Group scenario deadline: $phase';
    final took = Stopwatch()..start();
    final deadline = DateTime.now().add(within ?? timeout);
    String? last;
    while (DateTime.now().isBefore(deadline)) {
      try {
        final value = await read();
        last = observedView(value);
        if (matches(value)) {
          noteWait(name, took.elapsedMilliseconds);
          return value;
        }
      } on RpcError catch (error) {
        if (error.code != 'NotAvailable') rethrow;
        last = observedView(error);
      }
      await Future<void>.delayed(const Duration(milliseconds: 250));
    }
    noteWait(name, took.elapsedMilliseconds);
    final lagging = who;
    await noteGroups(cast.sides, group);
    throw ScenarioDeadline(name, lastView: last, participant: lagging);
  }

  Future<Map<String, Object?>> snapshot(Participant p) async =>
      object(await call(p, 'account_local_snapshot'));
  Future<Map<String, Object?>> network(Participant p) async =>
      object(await call(p, 'network_info'));

  Future<List<Object?>> create(Participant p) async {
    await until(
      () => snapshot(p),
      (v) => v['phase'] == 'Unconfigured',
      'initial_account',
    );
    final display = object(await call(p, 'account_local_begin_create'));
    final words = (display['words'] as List).cast<String>();
    final answers = (display['positions'] as List)
        .map((n) => words[(n as int) - 1])
        .toList();
    try {
      await call(p, 'account_local_confirm_create', {
        'flow': display['flow'],
        'answers': answers,
      });
    } finally {
      answers.clear();
      words.clear();
      display.clear();
    }
    final peer = (await snapshot(p))['public_peer_id'];
    await call(p, 'account_local_refresh_record', {'peer': peer});
    await until(() => snapshot(p), (v) => v['phase'] == 'Active', 'created');
    return peer as List;
  }

  Future<void> contact(Participant owner, Participant recipient) async {
    Object? invite = await call(owner, 'account_local_create_invite', {
      'name': null,
    });
    try {
      await call(recipient, 'account_local_accept_invite', {
        'input': invite,
        'alias': 'group fixture',
      });
    } finally {
      invite = null;
    }
  }

  Future<void> routes() async {
    for (final target in cast.all) {
      final info = await until(
        () => network(target),
        (v) => v['ticket'] is String,
        'ticket',
      );
      for (final p in cast.all) {
        if (p != target) {
          await call(p, 'account_local_route', {'ticket': info['ticket']});
        }
      }
    }
  }

  Future<List<Map<String, Object?>>> direct(
    Participant p,
    Object? conversation,
  ) async {
    final page = object(
      await call(p, 'message_local_load_messages', {
        'conversation': conversation,
        'before': null,
        'limit': 50,
      }),
    );
    return (page['items'] as List).map(object).toList();
  }

  Future<Map<String, Object?>> view(Participant p) async =>
      object(await call(p, 'group_local_view', {'group': group}));
  Future<Map<String, Object?>> facts(Participant p) async =>
      object(await call(p, 'group_local_facts', {'group': group}));
  // Reads [devices] one after the other up to the first that does not match,
  // so that a deadline names it.
  Future<bool> each(
    List<Participant> devices,
    Future<bool> Function(Participant) matches,
  ) async {
    for (final p in devices) {
      if (!await matches(p)) return false;
    }
    return true;
  }

  final peers = <Participant, List<Object?>>{};
  // The persons as every device answers them: one device each.
  List<String> hashes(Iterable<Participant> people) =>
      [for (final person in people) hashed(peers[person]!)]..sort();
  // Whether [p] is in and shows exactly these people.
  Future<bool> shows(Participant p, List<Participant> people) async {
    final v = await view(p);
    final members = (v['members'] as List).map((m) => (m as Map)['peer']);
    return v['phase'] == 'Member' &&
        v['connecting'] == false &&
        same(members.toList(), hashes(people));
  }

  // [devices] show each other and nobody else, by the same names, and are in
  // the same state, which has their devices and no more.
  Future<bool> agreed(List<Participant> devices) async {
    Object? tip;
    Object? names;
    return each(devices, (p) async {
      if (!await shows(p, devices)) return false;
      final f = await facts(p);
      final v = await view(p);
      final shown = [
        for (final m in v['members'] as List)
          [(m as Map)['peer'], m['name'], m['owner']],
      ];
      tip ??= f['tip'];
      names ??= [v['title'], shown];
      return tip != null &&
          f['tip'] == tip &&
          same(f['devices'], hashes(devices)) &&
          same(names, [v['title'], shown]);
    });
  }

  // Whether [p] is at a Commit of its own that follows [parent] and leaves
  // exactly these people in.
  Future<bool> committed(
    Participant p,
    Object? parent,
    Iterable<Participant> people,
  ) async {
    final f = await facts(p);
    return same(f['devices'], hashes(people)) &&
        (f['made'] as List).any(
          (made) =>
              (made as Map)['commit'] == f['tip'] && made['parent'] == parent,
        );
  }

  // The epochs of the Commits that each of those who stay made.
  Future<Map<String, Object?>> made() async => {
    for (final MapEntry(key: side, value: p) in cast.sides.entries)
      if (cast.stay.contains(p))
        '${side}_commits': [
          for (final made in (await facts(p))['made'] as List)
            (made as Map)['epoch'],
        ],
  };

  const title = 'm9 group';
  String body(int n) => 'm9 text $n';
  List<int> id(int n) => List.filled(16, 0x90 + n);
  // The first [n] texts of the founder, as every device shows them.
  List<String> texts(int n) => [for (var i = 1; i <= n; i++) hashed(id(i))];
  Future<void> write(int n) async {
    await call(founder, 'group_local_send_text', {
      'group': group,
      'id': id(n),
      'body': body(n),
    });
  }

  // The core counts the alerts; the app posts one notification for a group.
  Future<Map<String, Object?>> counters() async =>
      object(await call(phone, 'mailbox_local_test_counters'));
  Future<int> since(Map<String, Object?> before, String what) async =>
      ((await counters())[what] as int) - (before[what] as int);
  Future<List<AppNotification>> posted() async => [
    for (final shown in await notifications(phone))
      if (shown.tag == 'message' && shown.title == title) shown,
  ];
  Future<bool> hasPosted(int n) async =>
      (await posted()).any((shown) => (shown.text ?? '').contains(body(n)));

  // Setup: the accounts, and the founder as each guest's contact.
  for (final p in cast.all) {
    peers[p] = await create(p);
  }
  for (final guest in cast.guests) {
    await contact(founder, guest);
    await contact(guest, founder);
  }
  await routes();
  for (final guest in cast.guests) {
    await call(guest, 'account_local_connect_account', {
      'peer': peers[founder],
    });
  }

  // 1. One group of five.
  group = object(
    await call(founder, 'group_local_create', {
      'title': title,
      'name': 'founder',
      'invite': [for (final guest in cast.guests) peers[guest]],
    }),
  )['group'];
  final conversations = <Participant, Object?>{};
  for (final guest in cast.guests) {
    conversations[guest] = object(
      await call(guest, 'message_local_open_dm', {'peer': peers[founder]}),
    )['id'];
  }
  for (final MapEntry(key: side, value: guest) in cast.sides.entries) {
    if (guest == founder) continue;
    final items = await until(
      () => direct(guest, conversations[guest]),
      (items) => items.any((m) => m['kind'] == 'Invite'),
      'invited',
      within: slow,
    );
    await call(guest, 'group_local_join', {
      'key': items.firstWhere((m) => m['kind'] == 'Invite')['key'],
      'name': side,
    });
  }
  await until(() => agreed(cast.all), (all) => all, 'all_in', within: slow);
  await until(
    () => each(
      cast.all,
      (p) async => (await facts(p))['links'] == cast.all.length - 1,
    ),
    (all) => all,
    'linked',
    within: slow,
  );
  for (final guest in cast.guests) {
    final known = [
      for (final m in (await view(guest))['members'] as List)
        if ((m as Map)['contact'] == true) m['peer'],
    ];
    require(same(known, [hashed(peers[founder]!)]), 'strangers');
  }
  final silent = await counters();
  await write(1);
  await until(
    () =>
        each(cast.all, (p) async => same((await facts(p))['texts'], texts(1))),
    (all) => all,
    'first_text',
  );
  // Its alert may take 5 s, and must not count for the next text.
  await until(
    () => since(silent, 'notifications'),
    (alerts) => alerts > 0,
    'first_alert',
  );
  await until(() => hasPosted(1), (posted) => posted, 'first_posted');
  final agreedOn = await facts(founder);
  evidence?.call('all_in', {
    'people': cast.all.length,
    'epoch': agreedOn['epoch'],
  });

  // 2. Two changes at once. The founder is cut off from those who hear of the
  // leave, and so is the removed one, or it could be the one to commit that.
  final cut = [founder, removed];
  for (final p in cut) {
    await call(p, 'set_offline', {'offline': true});
  }
  await until(
    () => each(cut, (p) async => (await network(p))['state'] == 'Stopped'),
    (all) => all,
    'apart',
  );
  await Future.wait([
    call(leaver, 'group_local_leave', {'group': group}),
    call(founder, 'group_local_remove', {
      'group': group,
      'peer': peers[removed],
    }),
  ]);
  final parent = agreedOn['tip'];
  await until(
    () async =>
        await committed(founder, parent, cast.all.where((p) => p != removed)) &&
        (await committed(keeper, parent, cast.all.where((p) => p != leaver)) ||
            await committed(phone, parent, cast.all.where((p) => p != leaver))),
    (all) => all,
    'rivals',
    within: slow,
  );
  evidence?.call('rivals', await made());
  for (final p in cut) {
    await call(p, 'set_offline', {'offline': false});
  }
  await until(
    () => agreed(cast.stay),
    (all) => all,
    'three_left',
    within: slow,
  );
  await until(
    () => each([
      leaver,
      removed,
    ], (p) async => (await facts(p))['phase'] == 'Left'),
    (all) => all,
    'out',
    within: slow,
  );
  evidence?.call('three_left', {
    'people': cast.stay.length,
    'epoch': (await facts(founder))['epoch'],
    ...await made(),
  });

  // 3. The phone goes off, the way the platform does it.
  await airplane(phone, true);
  await call(phone, 'set_offline', {'offline': true});
  await until(
    () => network(phone),
    (v) => v['state'] == 'Stopped',
    'phone_off',
  );
  final before = await counters();
  await write(2);
  await until(
    () async => (await facts(keeper))['texts'],
    (shown) => same(shown, texts(2)),
    'keeper_has_text',
  );
  // For step 4: written after the group text, on the same session.
  await call(founder, 'message_local_send_text', {
    'peer': peers[removed],
    'id': id(3),
    'body': 'm9 direct text',
  });
  await until(
    () => direct(removed, conversations[removed]),
    (items) => items.any((m) => m['kind'] == 'Text'),
    'removed_reachable',
  );
  require(same((await facts(phone))['texts'], texts(1)), 'phone_isolated');
  await stop(founder);
  evidence?.call('sender_off', {'keeper_texts': 2, 'phone_texts': 1});

  final back = Stopwatch()..start();
  await airplane(phone, false);
  await call(phone, 'set_offline', {'offline': false});
  await foreground(phone);
  await until(
    () async => (await facts(phone))['texts'] as List,
    (shown) => shown.contains(texts(2).last),
    'phone_received',
    within: slow,
  );
  final took = back.elapsedMilliseconds;
  await until(
    () => since(before, 'notifications'),
    (alerts) => alerts > 0,
    'phone_alerted',
  );
  await until(() => hasPosted(2), (posted) => posted, 'phone_posted');
  // Long enough for a second line or a second alert to come.
  await Future<void>.delayed(quiet);
  final shown = await facts(phone);
  require(same(shown['texts'], texts(2)) && shown['gaps'] == 0, 'phone_once');
  final alerts = await since(before, 'notifications');
  final notified = await since(before, 'notified');
  require(alerts == 1 && notified == 1, 'one_alert');
  final left = (await posted()).length;
  require(left == 1, 'one_posted');
  // It has no queue of its own and gave nobody a push handle.
  final queue = object(await call(phone, 'queue_local_test_counts'));
  require(queue['created'] == 0, 'no_queue');
  final push = object(await call(phone, 'push_local_status'));
  require(push['handles'] == 0, 'no_push');
  evidence?.call('phone_received', {
    'notifications': alerts,
    'notified': notified,
    'posted': left,
    'return_to_stored_ms': took,
  });

  // 4. The removed one is still on, and shows only what came before.
  final outside = await facts(removed);
  final on = (await network(removed))['state'] == 'Online';
  require(on && same(outside['texts'], texts(1)), 'removed_got_nothing');
  evidence?.call('removed_got_nothing', {'online': on, 'later_texts': 0});
}

/// Notes each side of the m9 group as fixed values (`group_local_facts`,
/// `network_info`): `m9_network_<side>`, `m9_phase_<side>`,
/// `m9_members_<side>` (people it shows), `m9_devices_<side>` (of its state),
/// `m9_made_<side>` (Commits it made, whichever branch won),
/// `m9_tip_<side>` (its last Commit: sides with the same letter are at the
/// same one), `m9_epoch_<side>`, `m9_links_<side>` (sessions with devices of
/// the group), `m9_waiting_<side>` (entries that wait for others),
/// `m9_lost_<side>` (it cannot follow the branch that wins) and
/// `m9_texts_<side>`. `unknown` when it could not be read.
Future<void> noteGroups(Map<String, Participant> sides, Object? group) async {
  final tips = <Object?>[];
  for (final MapEntry(key: side, value: p) in sides.entries) {
    Future<Map<Object?, Object?>?> read(
      String op, [
      Map<String, Object?> args = const {},
    ]) async {
      try {
        final value = await p.call(
          op,
          args,
          timeout: const Duration(seconds: 5),
          failOnTimeout: false,
        );
        return value is Map ? value : null;
      } catch (_) {
        return null;
      }
    }

    void note(String what, String value) =>
        failureFacts['m9_${what}_$side'] = value;
    final state = (await read('network_info'))?['state'];
    note(
      'network',
      const {'Stopped', 'Starting', 'Online', 'Failed'}.contains(state)
          ? state as String
          : 'unknown',
    );
    final asked = {'group': group};
    final facts = await read('group_local_facts', asked);
    final members = (await read('group_local_view', asked))?['members'];
    final phase = facts?['phase'];
    note(
      'phase',
      const {'Joining', 'Member', 'Leaving', 'Left'}.contains(phase)
          ? phase as String
          : 'unknown',
    );
    int? count(Object? list) => list is List ? list.length : null;
    note('members', factBucket(count(members), 'p', 6));
    note('devices', factBucket(count(facts?['devices']), 'd', 6));
    note('made', factBucket(count(facts?['made']), 'c', 5));
    final tip = facts?['tip'];
    if (tip != null && !tips.contains(tip)) tips.add(tip);
    note(
      'tip',
      facts == null
          ? 'unknown'
          : tip == null
          ? 'none'
          : 'abcde'[tips.indexOf(tip)],
    );
    note(
      'epoch',
      facts != null && facts['epoch'] == null
          ? 'none'
          : factBucket(facts?['epoch'], 'e', 9),
    );
    note('links', factBucket(facts?['links'], 'l', 5));
    note('waiting', factBucket(facts?['waiting'], 'w', 3));
    note('lost', switch (facts?['lost']) {
      true => 'yes',
      false => 'no',
      _ => 'unknown',
    });
    note('texts', factBucket(count(facts?['texts']), 't', 3));
  }
}

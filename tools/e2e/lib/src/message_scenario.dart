import 'dart:async';
import 'dart:convert';
import 'package:crypto/crypto.dart';

import 'account_scenario.dart' show AccountRestart;
import 'controller.dart';
import 'diagnostic.dart';
import 'protocol.dart';

/// Native participants own their existing protected account and message store.
Future<void> runMessageScenario(
  Controller controller,
  List<Participant> apps, {
  required AccountRestart restart,
  int Function(List<String>)? auditRecovery,
  void Function(String, Map<String, Object?>)? evidence,
  Duration timeout = const Duration(seconds: 45),
}) async {
  if (apps.length != 2) throw ArgumentError('Two app participants required');
  var a = apps[0];
  var b = apps[1];
  Map<String, Object?> object(Object? value) =>
      (value as Map).cast<String, Object?>();
  bool same(Object? left, Object? right) =>
      jsonEncode(left) == jsonEncode(right);
  void require(bool ok, String code) {
    if (!ok) throw StateError('Message scenario: $code');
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

  Future<Map<String, Object?>> snapshot(Participant p) async =>
      object(await call(p, 'account_local_snapshot'));
  Future<Object?> facts(
    Participant p,
    String op, [
    Map<String, Object?> args = const {},
  ]) => p.call(
    op,
    args,
    timeout: const Duration(seconds: 5),
    failOnTimeout: false,
  );
  // Whether A's row of the text waits, was tried or is under way, both sides'
  // groups, and how each side's sessions with the other account ended.
  Future<void> noteText(Map<String, Object?> key) async {
    for (final (side, p) in [('sender', a), ('receiver', b)]) {
      await noteOutbox(
        side,
        () => facts(p, 'message_local_test_outbox_facts', {'key': key}),
      );
      await noteGroup(
        side,
        () => facts(p, 'message_local_test_group_facts', {
          'conversation': key['conversation'],
          'key': p == a ? key : null,
        }),
        scenario: 'm4',
      );
    }
  }

  // A deadline also notes the facts about the text `noted`. `eachSecond` runs
  // once for each second of the wait.
  Future<Map<String, Object?>> until(
    Future<Map<String, Object?>> Function() read,
    bool Function(Map<String, Object?>) matches,
    String phase, {
    String Function(Map<String, Object?>) observe = observedView,
    Map<String, Object?>? noted,
    Future<void> Function()? eachSecond,
  }) async {
    final name = 'Message scenario deadline: $phase';
    final took = Stopwatch()..start();
    final deadline = DateTime.now().add(timeout);
    String? last;
    var seconds = 0;
    while (DateTime.now().isBefore(deadline)) {
      try {
        final view = await read();
        last = observe(view);
        if (matches(view)) {
          noteWait(name, took.elapsedMilliseconds);
          return view;
        }
        if (eachSecond != null && took.elapsed.inSeconds > seconds) {
          seconds++;
          await eachSecond();
        }
      } on RpcError catch (error) {
        if (error.code != 'NotAvailable') rethrow;
        last = observedView(error);
      }
      await Future<void>.delayed(const Duration(milliseconds: 100));
    }
    noteWait(name, took.elapsedMilliseconds);
    if (noted != null) await noteText(noted);
    throw ScenarioDeadline(
      name,
      lastView: last,
      participant: who,
    );
  }

  // The controlled clocks stand still: what the sender puts off for some
  // seconds goes only if its clock moves on while the scenario waits for it.
  Future<void> senderSecond() => call(a, 'clock_advance', {'seconds': 1});

  // `phase` names which create a deadline was (the first or the fresh-store one).
  Future<Map<String, Object?>> create(Participant p, String phase) async {
    await until(() => snapshot(p), (v) => v['phase'] == 'Unconfigured', phase);
    final display = object(await call(p, 'account_local_begin_create'));
    final words = (display['words'] as List).cast<String>();
    final answers = (display['positions'] as List)
        .map((n) => words[(n as int) - 1])
        .toList();
    final confirm = <String, Object?>{
      'flow': display['flow'],
      'answers': answers,
    };
    try {
      await call(p, 'account_local_confirm_create', confirm);
    } finally {
      final patterns = <String>[];
      try {
        if (auditRecovery != null) {
          patterns.addAll([
            words.join(' '),
            jsonEncode(display),
            jsonEncode(words),
            jsonEncode(answers),
            jsonEncode(confirm),
          ]);
          final files = auditRecovery(patterns);
          evidence?.call('recovery_privacy_pass', {'files': files});
        }
      } finally {
        patterns.clear();
        confirm.clear();
        answers.clear();
        words.clear();
        display.clear();
      }
    }
    await call(p, 'account_local_refresh_record', {
      'peer': (await snapshot(p))['public_peer_id'],
    });
    return until(() => snapshot(p), (v) => v['phase'] == 'Active', 'created');
  }

  // The alias each side gives the other, and the name the recipient sends.
  const name = 'private fixture';
  Future<void> contact(Participant owner, Participant recipient) async {
    Object? invite = await call(owner, 'account_local_create_invite', {
      'name': null,
    });
    try {
      await call(recipient, 'account_local_accept_invite', {
        'input': invite,
        'alias': name,
        'my_name': name,
      });
    } finally {
      invite = null;
    }
  }

  Future<void> routes() async {
    for (final pair in [(a, b), (b, a)]) {
      final network = await until(
        () async => object(await call(pair.$2, 'network_info')),
        (v) => v['ticket'] is String,
        'route',
      );
      await call(pair.$1, 'account_local_route', {'ticket': network['ticket']});
    }
  }

  Future<Map<String, Object?>> page(
    Participant p,
    Object? conversation,
  ) async => object(
    await call(p, 'message_local_load_messages', {
      'conversation': conversation,
      'before': null,
      'limit': 50,
    }),
  );
  // `phase` names the wait; a deadline reports the message's last state.
  Future<Map<String, Object?>> state(
    Participant p,
    Map<String, Object?> key,
    Set<String> states,
    String phase, {
    bool noted = false,
    Future<void> Function()? eachSecond,
  }) async {
    final result = await until(
      () => page(p, key['conversation']),
      (v) => (v['items'] as List).any(
        (item) =>
            same((item as Map)['key'], key) && states.contains(item['state']),
      ),
      phase,
      observe: (v) => observedState(
        (v['items'] as List)
            .where((item) => same((item as Map)['key'], key))
            .firstOrNull,
      ),
      noted: noted ? key : null,
      eachSecond: eachSecond,
    );
    return object(
      (result['items'] as List).singleWhere(
        (item) => same((item as Map)['key'], key),
      ),
    );
  }

  var av = await create(a, 'initial_account'),
      bv = await create(b, 'initial_account');
  var aPeer = av['public_peer_id'], bPeer = bv['public_peer_id'];
  require(!same(aPeer, bPeer), 'distinct_accounts');
  // Only A adds B's invite. A's introduction makes B add A, so the text is
  // never held for a contact B lacks. It can need a retry if B joins late.
  await contact(b, a);
  await routes();
  await call(a, 'account_local_connect_account', {'peer': bPeer});
  final introSent = object(
    await call(a, 'message_local_send_text', {
      'peer': bPeer,
      'id': List.filled(16, 1),
      'body': 'M4_PRIVATE_CONTACT_BODY_SENTINEL',
    }),
  );
  final introKey = object(introSent['key']);
  final reached = await state(
    a,
    introKey,
    {'Delivered', 'Blocked'},
    'contact_delivered',
    noted: true,
    eachSecond: senderSecond,
  );
  require(
    introSent['state'] != 'Blocked' && reached['state'] == 'Delivered',
    'contact_never_blocked',
  );
  bool introducedA(Map<String, Object?> e) =>
      e['kind'] == 'contact_introduced' && same(e['peer'], aPeer);
  final introduced = await b.expectEvent(introducedA, timeout: timeout);
  var introducedEvents = 1;
  try {
    // B added A before it took A's text, so any second event would already be
    // buffered.
    await b.expectEvent(introducedA, timeout: Duration.zero);
    introducedEvents++;
  } on TimeoutException {
    // The one event expected.
  }
  final bContacts = (await call(b, 'account_local_contacts')) as List;
  require(
    introducedEvents == 1 &&
        introduced['alias'] == name &&
        bContacts.any(
          (c) => same((c as Map)['peer_id'], aPeer) && c['alias'] == name,
        ),
    'contact_introduced_once',
  );
  final contactRows =
      (await page(b, introKey['conversation']))['items'] as List;
  require(
    contactRows.where((item) => same((item as Map)['key'], introKey)).length ==
        1,
    'contact_intro_one_receiver',
  );
  evidence?.call('contact_intro_then_delivered', {
    'key': introKey,
    'receiver_rows': contactRows.length,
    'introduced_events': introducedEvents,
  });

  // Separate the completed contact case from the ACK-loss case. Old stores
  // remain retained; only the later sender restarts prove same-store persistence.
  final contactA = a, contactB = b;
  final contactAPeer = aPeer, contactBPeer = bPeer;
  a = await restart(a, freshStore: true);
  b = await restart(b, freshStore: true);
  require(
    a.instance != contactA.instance && b.instance != contactB.instance,
    'fresh_store_instances',
  );
  av = await create(a, 'fresh_initial_account');
  bv = await create(b, 'fresh_initial_account');
  aPeer = av['public_peer_id'];
  bPeer = bv['public_peer_id'];
  require(
    !same(aPeer, contactAPeer) &&
        !same(bPeer, contactBPeer) &&
        !same(aPeer, bPeer),
    'fresh_store_identities',
  );
  await contact(b, a);
  await contact(a, b);
  final freshConversation = object(
    await call(a, 'message_local_open_dm', {'peer': bPeer}),
  )['id'];
  require(
    ((await page(a, freshConversation))['items'] as List).isEmpty &&
        ((await page(b, freshConversation))['items'] as List).isEmpty,
    'fresh_store_no_messages',
  );
  evidence?.call('fresh_owned_stores_for_lost_ack', {
    'sender_instance': a.instance,
    'receiver_instance': b.instance,
    'receiver_rows': 0,
  });

  Future<void> wakeSenderBackoff() async {
    // Cover the existing scheduler's maximum retained retry delay. This moves
    // time only; the normal scheduler and current proof still authorize work.
    await call(a, 'clock_advance', {'seconds': 300});
    bool proved(Map<String, Object?> view) => (view['contacts'] as List).any(
      (contact) => (contact as Map)['device_unverified'] == false,
    );
    if (!proved(await snapshot(a)) || !proved(await snapshot(b))) {
      await call(a, 'account_local_connect_account', {'peer': bPeer});
    }
    for (final participant in [a, b]) {
      await until(() => snapshot(participant), proved, 'proof_after_clock');
    }
  }

  await call(b, 'set_offline', {'offline': true});
  await call(a, 'set_offline', {'offline': true});
  const retainedBody = 'M4_PRIVATE_RESTART_BODY_SENTINEL';
  final sent = object(
    await call(a, 'message_local_send_text', {
      'peer': bPeer,
      'id': List.filled(16, 2),
      'body': retainedBody,
    }),
  );
  final key = object(sent['key']);
  require(sent['state'] == 'Queued', 'offline_enqueue');
  final bodyHash = sha256.convert(utf8.encode(retainedBody)).toString();
  final ackBaseline = object(await call(b, 'message_local_test_write_counts'));
  await call(b, 'message_local_test_ack_loss_arm', {'key': key});
  final old = a;
  a = await restart(a);
  require(a.instance != old.instance, 'new_core_instance');
  final reopened = await until(
    () => snapshot(a),
    (v) => v['public_peer_id'] != null,
    'restart_account',
  );
  require(
    same(reopened['public_peer_id'], aPeer) &&
        same(reopened['installation'], av['installation']),
    'same_store_identity',
  );
  final retained = await state(a, key, {
    'Queued',
    'Blocked',
    'SentDirect',
  }, 'restart_retained');
  require(
    retained['body'] == retainedBody && retained['lamport'] == sent['lamport'],
    'retained_message',
  );
  evidence?.call('restart_same_store_keeps_queued_message', {
    'key': key,
    'lamport': retained['lamport'],
    'instance': a.instance,
    'body_sha256': bodyHash,
  });
  await call(b, 'set_offline', {'offline': false});
  await call(a, 'set_offline', {'offline': false});
  await call(a, 'network_start');
  await routes();
  await call(a, 'account_local_connect_account', {'peer': bPeer});
  await wakeSenderBackoff();
  String? lastProgress;
  var waited = 0;
  Object? written = 0;
  await until(
    () async {
      final receiver = await page(b, key['conversation']);
      final sender = (await page(a, key['conversation']))['items'] as List;
      final writes = object(await call(a, 'message_local_test_write_counts'));
      written = writes['payload_writes'];
      final view = await snapshot(a);
      final progress = <String, Object?>{
        for (final state in ['Queued', 'Blocked', 'SentDirect', 'Failed'])
          'sender_$state': sender
              .where(
                (item) =>
                    same((item as Map)['key'], key) && item['state'] == state,
              )
              .length,
        'sender_clock_advance_seconds': 300 + waited,
        'payload_writes': writes['payload_writes'],
        'response_writes': writes['response_writes'],
        'ready_contacts': (view['contacts'] as List)
            .where((contact) => (contact as Map)['device_unverified'] == false)
            .length,
        'receiver_rows': (receiver['items'] as List)
            .where((item) => same((item as Map)['key'], key))
            .length,
      };
      final signature = jsonEncode(progress);
      if (signature != lastProgress) {
        lastProgress = signature;
        evidence?.call('receiver_commit_progress', progress);
      }
      return receiver;
    },
    (v) => (v['items'] as List).any((item) => same((item as Map)['key'], key)),
    'receiver_commit',
    noted: key,
    // Not once the text is out: B's `Ack` is held, and this could make the text
    // due again before A is killed (`first_actual_payload`).
    eachSecond: () async {
      if (written != 0) return;
      waited++;
      await senderSecond();
    },
  );
  await call(b, 'clock_advance', {'seconds': 1});
  final checkpoints = object(await call(b, 'message_local_test_ack_loss_wait'));
  // Between two M5 cores the text came over MLS: the held `Ack` is B's only
  // acknowledgement (no Delivered receipt job to hold), and B's response
  // writes since the baseline include its answers to A's group setup, so the
  // held Ack shows as A not having it (the state check below).
  final receiptJob = checkpoints['receipt_job'] != false;
  require(
    checkpoints['response_checkpoint'] == true &&
        (checkpoints['receipt_checkpoint'] == true || !receiptJob),
    'ack_checkpoints',
  );
  final ackHeld = object(await call(b, 'message_local_test_write_counts'));
  require(!receiptJob || same(ackHeld, ackBaseline), 'ack_written_before_kill');
  await state(a, key, {'Queued', 'SentDirect'}, 'ack_lost_pending');
  final firstWrites = object(await call(a, 'message_local_test_write_counts'));
  require(firstWrites['payload_writes'] == 1, 'first_actual_payload');
  final beforeDuplicate = object(
    await call(b, 'message_local_open_dm', {'peer': aPeer}),
  );
  evidence?.call('lost_ack_before_owned_kill', {
    'key': key,
    'receiver_rows': 1,
    'payload_writes': firstWrites['payload_writes'],
    'ack_payload_delta': 0,
    'ack_response_delta': 0,
  });

  // Keep receiver time frozen: the held old receipt cannot outrun the retained
  // sender's normal retransmission after fresh proof. No manual attempt RPC.
  final lostInstance = a.instance;
  a = await restart(a);
  require(a.instance != lostInstance, 'lost_ack_new_instance');
  final afterLoss = await until(
    () => snapshot(a),
    (v) => v['public_peer_id'] != null,
    'lost_ack_restart',
  );
  require(
    same(afterLoss['public_peer_id'], aPeer) &&
        same(afterLoss['installation'], av['installation']),
    'lost_ack_same_store',
  );
  await call(a, 'network_start');
  await routes();
  await call(a, 'account_local_connect_account', {'peer': bPeer});
  await wakeSenderBackoff();
  try {
    await state(a, key, {'Delivered'}, 'retransmit_delivered', noted: true);
  } on ScenarioDeadline {
    // Whether B answered again.
    Object? writes;
    try {
      writes = await facts(b, 'message_local_test_write_counts');
    } catch (_) {
      /* What could not be read stays unknown. */
    }
    final now = writes is Map ? writes['response_writes'] : null;
    final held = ackHeld['response_writes'];
    failureFacts['m4_responses_receiver'] =
        now is int && held is int && now >= held
        ? factBucket(now - held, 'w', 2)
        : 'unknown';
    rethrow;
  }
  final secondWrites = object(await call(a, 'message_local_test_write_counts'));
  require(
    (secondWrites['payload_writes'] as int) >= 1,
    'actual_retransmission',
  );
  final afterDuplicate = object(
    await call(b, 'message_local_open_dm', {'peer': aPeer}),
  );
  require(
    afterDuplicate['unread'] == beforeDuplicate['unread'],
    'duplicate_unread_stable',
  );
  await call(b, 'message_local_test_ack_loss_release');
  evidence?.call('native_payload_retransmit_deduplicated', {
    'key': key,
    'first_instance': lostInstance,
    'second_instance': a.instance,
    'first_payload_writes': firstWrites['payload_writes'],
    'second_payload_writes': secondWrites['payload_writes'],
    'sender_clock_advance_seconds': 300,
    'unread': afterDuplicate['unread'],
    'body_sha256': bodyHash,
  });
  final duplicate = object(
    await call(a, 'message_local_send_text', {
      'peer': bPeer,
      'id': List.filled(16, 2),
      'body': retainedBody,
    }),
  );
  require(same(duplicate['key'], key), 'idempotent_send');
  final received = await page(b, key['conversation']);
  final matching = (received['items'] as List)
      .where((item) => same((item as Map)['key'], key))
      .toList();
  require(matching.length == 1, 'one_receiver_row');
  require(
    sha256
            .convert(utf8.encode((matching.single as Map)['body'] as String))
            .toString() ==
        bodyHash,
    'receiver_body_hash',
  );
  await call(b, 'queue_local_set_share_read', {'enabled': true});
  await call(b, 'message_local_mark_read', {
    'conversation': key['conversation'],
    'keys': [key],
  });
  await state(a, key, {'Read'}, 'read');
  evidence?.call('durable_ack_and_read', {
    'key': key,
    'receiver_rows': matching.length,
    'revision': received['revision'],
    'body_sha256': bodyHash,
  });
}

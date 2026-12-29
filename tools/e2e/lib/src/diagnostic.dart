import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:isolate';

import 'protocol.dart';

/// Fixed public failure texts the retained summary may name. The checked-in
/// list is shared with tools/ci/write_e2e_summary.py.
Set<String> loadSafeDetails() => loadSafeValues('details');

/// One fixed value list of tools/e2e/diagnostic_details.json (`details`,
/// `last_view`, `participants`).
Set<String> loadSafeValues(String key) {
  final source = Isolate.resolvePackageUriSync(
    Uri.parse('package:chat_e2e/src/diagnostic.dart'),
  )!;
  final file = File.fromUri(source.resolve('../../diagnostic_details.json'));
  final data = jsonDecode(file.readAsStringSync()) as Map<String, dynamic>;
  return (data[key] as List).cast<String>().toSet();
}

/// The allowed fact keys and their values (`facts`).
Map<String, Set<String>> loadSafeFacts() {
  final source = Isolate.resolvePackageUriSync(
    Uri.parse('package:chat_e2e/src/diagnostic.dart'),
  )!;
  final file = File.fromUri(source.resolve('../../diagnostic_details.json'));
  final data = jsonDecode(file.readAsStringSync()) as Map<String, dynamic>;
  return {
    for (final MapEntry(:key, :value)
        in (data['facts'] as Map<String, dynamic>).entries)
      key: (value as List).cast<String>().toSet(),
  };
}

/// Only listed keys with listed values; null when nothing is left.
Map<String, String>? safeFacts(
  Map<String, String> facts,
  Map<String, Set<String>> allowed,
) {
  final kept = {
    for (final MapEntry(:key, :value) in facts.entries)
      if (allowed[key]?.contains(value) == true) key: value,
  };
  return kept.isEmpty ? null : kept;
}

/// The failure's own text only when it is one of [allowed]; otherwise null.
String? safeDetail(Object? error, Set<String> allowed) {
  final text = switch (error) {
    StateError() => error.message,
    TimeoutException() => error.message,
    RpcError() => error.toString(),
    _ => null,
  };
  return allowed.contains(text) ? text : null;
}

/// Fixed facts a scenario notes about the state a failure left behind, e.g. both
/// sides of a failed pairing. Keys and values are checked against
/// `facts` in tools/e2e/diagnostic_details.json before they are kept.
final failureFacts = <String, String>{};

const _pairPhases = {
  'WaitingQr',
  'Comparing',
  'Approved',
  'AwaitingApproval',
  'DisclosurePossible',
  'ReceiptReady',
  'ReceiptVerified',
  'PublishPending',
  'Active',
  'Observed',
};
const _publications = {'LocalBlocked', 'Pending', 'Observed', 'Conflict'};

const _networkStates = {'Stopped', 'Starting', 'Online', 'Failed'};

/// Notes `<side>_phase`, `<side>_pair`, `<side>_publication` and
/// `<side>_network` of one pairing side from its account snapshot and
/// `network_info` (`unknown` when one could not be read).
Future<void> notePairSide(
  String side,
  Future<Object?> Function() snapshot,
  Future<Object?> Function() network,
) async {
  Object? info;
  try {
    info = await network();
  } catch (_) {
    info = null;
  }
  final state = info is Map ? info['state'] : null;
  failureFacts['${side}_network'] = _networkStates.contains(state)
      ? state as String
      : 'unknown';
  Object? view;
  try {
    view = await snapshot();
  } catch (_) {
    view = null;
  }
  final map = view is Map ? view : const {};
  final phase = map['phase'];
  final pair = map['pair'];
  final publication = map['publication'];
  failureFacts['${side}_phase'] = _phases.contains(phase)
      ? phase as String
      : 'unknown';
  failureFacts['${side}_pair'] = view == null
      ? 'unknown'
      : pair == null
      ? 'none'
      : pair is Map && _pairPhases.contains(pair['phase'])
      ? pair['phase'] as String
      : 'unknown';
  failureFacts['${side}_publication'] =
      publication is Map && _publications.contains(publication['state'])
      ? publication['state'] as String
      : 'unknown';
}

/// [value] as a fixed fact bucket: `<prefix><n>`, `<prefix><top>plus`, or
/// `unknown` when it is not a count.
String factBucket(Object? value, String prefix, int top) =>
    _bucket(value, prefix, top);

String _bucket(Object? value, String prefix, int top) => value is! int
    ? 'unknown'
    : value >= top
    ? '$prefix${top}plus'
    : '$prefix$value';

/// Notes one A side's own-device sync as buckets (`push_local_test_counts`)
/// under the [scenario]'s prefix (`m6`, `m7` or `m8`):
/// `m6_own_sessions_<side>` (ready sessions with my other devices now),
/// `m6_pulls_<side>` (pulls started since the core started) and how they
/// ended (`_done`, `_failed`, `_stopped`: a `Refused` or out-of-order page ends
/// syncing over that session), how sessions with my other devices came about
/// (`_own_dials_*`, `_own_accepts_*`, each with the last failure's code) and
/// how they ended (`_own_closes`, `_own_reader_ends`, `_own_closed_lost`,
/// `_own_simultaneous`, with the last one's name). `unknown` when it could not
/// be read.
Future<void> noteOwnSync(
  String side,
  Future<Object?> Function() facts, {
  String scenario = 'm6',
}) async {
  Object? value;
  try {
    value = await facts();
  } catch (_) {
    value = null;
  }
  final map = value is Map ? value : const {};
  failureFacts['${scenario}_own_sessions_$side'] = _bucket(
    map['own_sessions'],
    's',
    1,
  );
  failureFacts['${scenario}_pulls_$side'] = _bucket(map['pulls'], 'p', 2);
  failureFacts['${scenario}_pulls_done_$side'] = _bucket(
    map['pulls_done'],
    'd',
    2,
  );
  failureFacts['${scenario}_pulls_failed_$side'] = _bucket(
    map['pulls_failed'],
    'pf',
    2,
  );
  failureFacts['${scenario}_pulls_stopped_$side'] = _bucket(
    map['pulls_stopped'],
    'ps',
    1,
  );
  failureFacts['${scenario}_pull_failure_$side'] = _named(
    map['pull_failure'],
    _pullFailures,
  );
  failureFacts['${scenario}_own_closes_$side'] = _bucket(
    map['own_closes'],
    'c',
    2,
  );
  failureFacts['${scenario}_own_close_$side'] = _named(
    map['own_close'],
    _closes,
  );
  failureFacts['${scenario}_pull_error_$side'] = _named(
    map['pull_error'],
    _errors,
  );
  failureFacts['${scenario}_own_dials_ok_$side'] = _bucket(
    map['own_dials_ok'],
    'k',
    2,
  );
  failureFacts['${scenario}_own_dials_failed_$side'] = _bucket(
    map['own_dials_failed'],
    'x',
    2,
  );
  failureFacts['${scenario}_own_dial_error_$side'] = _named(
    map['own_dial_error'],
    _errors,
  );
  failureFacts['${scenario}_own_accepts_ok_$side'] = _bucket(
    map['own_accepts_ok'],
    'a',
    3,
  );
  failureFacts['${scenario}_own_accepts_failed_$side'] = _bucket(
    map['own_accepts_failed'],
    'r',
    2,
  );
  failureFacts['${scenario}_own_accept_error_$side'] = _named(
    map['own_accept_error'],
    _errors,
  );
  failureFacts['${scenario}_own_reader_ends_$side'] = _bucket(
    map['own_reader_ends'],
    'n',
    3,
  );
  failureFacts['${scenario}_own_reader_end_$side'] = _named(
    map['own_reader_end'],
    _readerEnds,
  );
  failureFacts['${scenario}_own_closed_lost_$side'] = _bucket(
    map['own_closed_lost'],
    'l',
    1,
  );
  failureFacts['${scenario}_own_simultaneous_$side'] = _bucket(
    map['own_simultaneous'],
    'y',
    2,
  );
}

/// Notes one m4 side's facts about the text (`message_local_test_outbox_facts`)
/// under the [scenario]'s prefix: its outbox row (`_outbox_state` ready,
/// in_flight, blocked or none; `_outbox_attempts`; `_outbox_due`, when it is
/// due again) and how its latest try ended (`_outbox_attempt`), and how this
/// side's sessions with the other account's devices ended (`_reader_ends`,
/// `_reader_end`, `_closed_lost`, `_closes`, `_close`, `_simultaneous`).
/// `unknown` when it could not be read.
Future<void> noteOutbox(
  String side,
  Future<Object?> Function() facts, {
  String scenario = 'm4',
}) async {
  Object? value;
  try {
    value = await facts();
  } catch (_) {
    value = null;
  }
  final map = value is Map ? value : const {};
  final read = value is Map;
  final state = map['dispatch_state'];
  failureFacts['${scenario}_outbox_state_$side'] = !read
      ? 'unknown'
      : state == null
      ? 'none'
      : const {0: 'ready', 1: 'in_flight', 2: 'blocked'}[state] ?? 'unknown';
  failureFacts['${scenario}_outbox_attempts_$side'] =
      read && map['attempts'] == null
      ? 'none'
      : _bucket(map['attempts'], 't', 3);
  failureFacts['${scenario}_outbox_due_$side'] = _named(map['due'], _dues);
  failureFacts['${scenario}_outbox_attempt_$side'] = _named(
    map['attempt'],
    _attempts,
  );
  failureFacts['${scenario}_reader_ends_$side'] = _bucket(
    map['reader_ends'],
    'n',
    3,
  );
  failureFacts['${scenario}_reader_end_$side'] = _named(
    map['reader_end'],
    _readerEnds,
  );
  failureFacts['${scenario}_closed_lost_$side'] = _bucket(
    map['closed_lost'],
    'l',
    1,
  );
  failureFacts['${scenario}_closes_$side'] = _bucket(map['closes'], 'c', 2);
  failureFacts['${scenario}_close_$side'] = _named(map['close'], _closes);
  failureFacts['${scenario}_simultaneous_$side'] = _bucket(
    map['simultaneous'],
    'y',
    2,
  );
}

const _errors = {
  'none',
  'NetworkTimeout',
  'TransportFailed',
  'PeerNotConnected',
  'InvalidMessage',
  'AuthFailed',
  'Busy',
  'StorageLocked',
  'AccountRestricted',
  'NetworkNotStarted',
  'other',
};
const _readerEnds = {
  'none',
  'peer_closed',
  'read',
  'queue_full',
  'reply',
  'gate',
  'write',
  'timeout',
  'cancelled',
};
const _dues = {'due', 'le5s', 'le60s', 'le300s', 'gt300s', 'none'};
const _attempts = {
  'none',
  'acked',
  'written',
  'no_reply',
  'peer_update',
  'decrypt_failed',
  'receipt',
  'blocked',
  'permanent',
  'transient_network_timeout',
  'transient_transport_failed',
  'transient_peer_not_connected',
  'transient_busy',
  'transient_storage_full',
  'transient_invalid_message',
  'transient_other',
  'prelaunch_busy',
  'prelaunch_restricted',
  'prelaunch_other',
  'deferred_lookup',
  'deferred_proof',
  'deferred_group',
  'deferred_storage',
  'deferred_other',
};

const _pullFailures = {
  'none',
  'busy',
  'request',
  'entries',
  'storage',
  'session_gone',
  'plain',
};
const _closes = {
  'none',
  'open',
  'local',
  'timeout',
  'reset',
  'peer_simultaneous_dial',
  'peer_stream_ended',
  'peer_stale_proof',
  'peer_new_proof',
  'peer_restricted',
  'peer_auth_failed',
  'peer_record_changed',
  'peer_stopped',
  'peer_other',
  'other',
  'restricted',
  'replaced',
};
String _named(Object? value, Set<String> names) =>
    names.contains(value) ? value as String : 'unknown';

/// Notes one side's MLS group for the conversation as buckets
/// (`message_local_test_group_facts`) under the [scenario]'s prefix (`m6` or
/// `m8`): `m6_group_<side>` (members or `none`),
/// `m6_epoch_<side>`, `m6_received_<side>` (MLS ciphertexts processed),
/// `m6_deliveries_<side>` (queued Commits/Welcomes), `m6_welcomes_<side>` (of
/// them Welcomes: a member left without its group), `m6_holds_<side>` and
/// `m6_attempted_<side>` (receivers the sent text was tried to). `unknown`
/// when it could not be read.
Future<void> noteGroup(
  String side,
  Future<Object?> Function() facts, {
  String scenario = 'm6',
}) async {
  Object? value;
  try {
    value = await facts();
  } catch (_) {
    value = null;
  }
  final map = value is Map ? value : const {};
  final group = map['group'];
  failureFacts['${scenario}_group_$side'] = group == false
      ? 'none'
      : group == true
      ? _bucket(map['members'], 'm', 4)
      : 'unknown';
  failureFacts['${scenario}_epoch_$side'] = group == false
      ? 'none'
      : _bucket(map['epoch'], 'e', 3);
  failureFacts['${scenario}_received_$side'] = _bucket(
    map['processed_mls'],
    'p',
    3,
  );
  failureFacts['${scenario}_deliveries_$side'] = _bucket(
    map['deliveries'],
    'd',
    2,
  );
  failureFacts['${scenario}_welcomes_$side'] = _bucket(map['welcomes'], 'w', 1);
  failureFacts['${scenario}_holds_$side'] = _bucket(map['holds'], 'h', 1);
  failureFacts['${scenario}_attempted_$side'] = _bucket(
    map['attempted'],
    'r',
    3,
  );
}

/// The slowest time in ms of each named wait, pass or fail: a scenario
/// deadline's text, an RPC op or an m2 timeout kind (`waits`).
final waitMs = <String, int>{};

/// The most waits a summary keeps.
const waitsLimit = 8;

/// Keeps [ms] if it is the slowest [name] so far.
void noteWait(String name, int ms) {
  if (ms > (waitMs[name] ?? -1)) waitMs[name] = ms;
}

final _scenarioOp = RegExp(
  r'^(?:account|message|mailbox|push|queue|group)_local_[a-z_]{1,48}$',
);

/// The [waitsLimit] slowest waits whose name is a listed failure text, a listed
/// m2 kind or a scenario op, slowest first; null when none is left.
List<Map<String, Object>>? safeWaits(
  Map<String, int> waits,
  Set<String> details,
  Set<String> kinds,
) {
  final kept = [
    for (final MapEntry(:key, :value) in waits.entries)
      if (details.contains(key) ||
          kinds.contains(key) ||
          _scenarioOp.hasMatch(key))
        {'name': key, 'ms': value},
  ]..sort((a, b) => (b['ms'] as int).compareTo(a['ms'] as int));
  return kept.isEmpty ? null : kept.take(waitsLimit).toList();
}

/// A scenario wait that ran out. Besides its fixed text it names, as fixed
/// values, what the last read showed (an account phase, `NotAvailable` or
/// `other`) and which participant it read.
class ScenarioDeadline extends TimeoutException {
  ScenarioDeadline(String super.message, {this.lastView, this.participant});
  final String? lastView;
  final String? participant;
}

const _phases = {
  'Unconfigured',
  'Candidate',
  'PendingImport',
  'LocalReady',
  'PublishPending',
  'Active',
  'Conflict',
  'Locked',
};

const _states = {
  'Queued',
  'SentDirect',
  'Delivered',
  'Read',
  'Blocked',
  'Failed',
  'Cancelled',
};

/// A message's delivery state as a fixed value: `absent` when the page does
/// not hold it, `other` for anything unknown.
String observedState(Object? item) {
  if (item == null) return 'absent';
  final state = item is Map ? item['state'] : null;
  return _states.contains(state) ? state as String : 'other';
}

/// The fixed category of one read in a scenario wait: an account snapshot's
/// phase, `NotAvailable` for that RPC error, otherwise `other`.
String observedView(Object? read) {
  if (read is RpcError) {
    return read.code == 'NotAvailable' ? 'NotAvailable' : 'other';
  }
  if (read is Map && _phases.contains(read['phase'])) {
    return read['phase'] as String;
  }
  return 'other';
}

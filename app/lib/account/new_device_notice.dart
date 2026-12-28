import 'package:flutter/foundation.dart' show listEquals;
import 'package:flutter/material.dart';

import 'account_model.dart';

/// Says that the contact `peer` has a new device, until the user puts that away.
class NewDeviceNotice extends StatelessWidget {
  const NewDeviceNotice({
    super.key,
    required this.model,
    required this.peer,
    this.onClosed,
  });
  final AccountModel model;
  final List<int> peer;

  /// Whether the notice could be put away.
  final ValueChanged<bool>? onClosed;

  @override
  Widget build(BuildContext context) {
    // Only what is on the screen is put away, not a device that comes meanwhile.
    final shown = model.snapshot?.remoteRecords
        .where((record) => listEquals(record.peer, peer))
        .firstOrNull
        ?.acceptedHash;
    return Row(
      children: [
        Expanded(
          child: Semantics(
            liveRegion: true,
            child: const Text('상대에게 새 기기가 있어요'),
          ),
        ),
        TextButton(
          onPressed: model.busy || shown == null
              ? null
              : () async {
                  final closed = await model.dismissNewDevice(peer, shown);
                  onClosed?.call(closed);
                },
          child: const Text('닫기', semanticsLabel: '새 기기 알림 닫기'),
        ),
      ],
    );
  }
}

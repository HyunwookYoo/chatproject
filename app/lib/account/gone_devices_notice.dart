import 'package:flutter/material.dart';

import '../message/screens/message_presentation.dart' show messageTime;
import '../src/rust/api/account.dart' as a;
import '../theme/tokens.dart';
import 'account_model.dart';
import 'public_id.dart';

/// Names every device that went out of the account without the person taking it out on this one, until
/// the person puts that away (M3 5.1).
class GoneDevicesNotice extends StatelessWidget {
  const GoneDevicesNotice({super.key, required this.model, this.onDevices});
  final AccountModel model;

  /// Opens "내 기기". Null on that page itself.
  final VoidCallback? onDevices;

  static String line(a.GoneDevice device) =>
      '${device.kind == a.DeviceKind.desktop ? '데스크톱' : '모바일'}'
      ' · ${publicId(device.installationId).substring(0, 8)}'
      ' · ${messageTime(device.at * BigInt.from(1000))}에 확인';

  @override
  Widget build(BuildContext context) {
    // Only what is on the screen is put away, not a device that goes meanwhile.
    final shown = model.snapshot?.publication.gone ?? const <a.GoneDevice>[];
    if (shown.isEmpty) return const SizedBox.shrink();
    return Container(
      margin: const EdgeInsets.symmetric(vertical: 8),
      padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 14),
      decoration: const BoxDecoration(
        color: AppColors.surface,
        borderRadius: BorderRadius.all(Radius.circular(16)),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          Semantics(
            liveRegion: true,
            child: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                const Text('계정에서 해제된 기기가 있어요'),
                for (final device in shown) Text(line(device)),
              ],
            ),
          ),
          const SizedBox(height: 8),
          Text(
            '직접 해제하지 않았다면 ${onDevices == null ? '아래 목록' : '내 기기'}에서 '
            '잃어버렸거나 모르는 기기를 찾아 해제해 주세요.',
            style: const TextStyle(color: AppColors.textSecondary),
          ),
          Wrap(
            children: [
              if (onDevices case final open?)
                TextButton(onPressed: open, child: const Text('내 기기 보기')),
              TextButton(
                onPressed: model.busy
                    ? null
                    : () => model.dismissGoneDevices(shown),
                child: const Text('닫기', semanticsLabel: '해제된 기기 알림 닫기'),
              ),
            ],
          ),
        ],
      ),
    );
  }
}

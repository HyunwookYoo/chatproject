import 'package:flutter/material.dart';
import '../message/screens/message_presentation.dart' show messageTime;
import '../src/rust/api/account.dart' as a;
import 'public_id.dart';

/// Consent captures the exact public evidence displayed, never a later snapshot.
class RecordReview extends StatelessWidget {
  const RecordReview({
    super.key,
    required this.record,
    required this.hash,
    required this.enabled,
    required this.generationChanged,
    this.deviceReturns = false,
    this.replaces = false,
    required this.onConfirm,
  });
  final a.RecordView record;
  final List<int> hash;
  final bool enabled, generationChanged;

  /// A device is in it again that was taken out of the list.
  final bool deviceReturns;

  /// The list of a recovery that found it late: the consent takes its devices out.
  final bool replaces;
  final Future<bool> Function(List<int>) onConfirm;

  static const _ifInUse =
      '다른 곳에서 이 계정을 다시 복구한 목록일 수도 있으니, 지금 쓰는 기기가 들어 있으면 그 기기에서 내 기기 화면을 먼저 보세요. '
      '거기에도 목록 충돌이 나오면 여기서 이 목록도 바꿔 주세요. '
      '나오지 않으면 바꾸지 말고, 이 앱의 데이터를 지운 뒤 그 기기에서 이 기기를 연결해 주세요.';

  /// A device in use renews its list about once a day, so this tells an old list from such a one.
  String get _renewed =>
      '마지막 갱신: ${messageTime(record.issuedAt * BigInt.from(1000))}';

  Iterable<String> get _devices => record.devices.map(
    (d) =>
        '${d.kind == a.DeviceKind.desktop ? '데스크톱' : '모바일'} · ${publicId(d.installationId)}',
  );

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      if (replaces) ...const [
        Text('복구한 뒤에 다른 기기 목록을 찾았어요. 복구하기 전에 쓰던 목록이면 이 목록도 바꿔 주세요.'),
        Text(_ifInUse),
      ],
      const Text('검토할 현재 공개 목록'),
      Text('세대: ${publicId(record.generation)}'),
      Text('목록 해시: ${publicId(hash)}'),
      if (generationChanged && !replaces)
        const Text('계정 세대가 바뀌었어요. 복구 또는 기기 변경 내용을 직접 확인한 뒤 결정해 주세요.'),
      if (deviceReturns)
        const Text('전에 목록에서 빠졌던 기기가 다시 들어 있어요. 상대에게 직접 확인해 주세요.'),
      if (replaces) ...[Text(_renewed), const Text('바꾸면 내 계정에서 빠지는 기기')],
      for (final device in _devices) Text(device),
      FilledButton(
        onPressed: !enabled
            ? null
            : () async {
                final displayedHash = List<int>.of(hash);
                final yes = await showDialog<bool>(
                  context: context,
                  builder: (context) => AlertDialog(
                    title: Text(replaces ? '이 목록도 바꿀까요?' : '현재 목록을 확인했나요?'),
                    content: SingleChildScrollView(
                      child: Text(
                        replaces
                            ? '아래 기기가 내 계정에서 빠져요. '
                                  '그 기기가 아직 전달하지 못한 글은 전달되지 않을 수 있고, 대화 기록도 넘겨받을 수 없어요.\n'
                                  '${_devices.join('\n')}\n$_renewed\n목록 해시: ${publicId(displayedHash)}\n$_ifInUse'
                            : '세대: ${publicId(record.generation)}\n목록 해시: ${publicId(displayedHash)}\n${record.devices.map((d) => publicId(d.installationId)).join('\n')}\n목록을 수용한 뒤에도 새 기기 인증이 필요해요.',
                      ),
                    ),
                    actions: [
                      TextButton(
                        onPressed: () => Navigator.pop(context, false),
                        child: const Text('취소'),
                      ),
                      FilledButton(
                        onPressed: () => Navigator.pop(context, true),
                        child: Text(replaces ? '목록 바꾸기' : '확인한 목록 적용'),
                      ),
                    ],
                  ),
                );
                if (yes == true) await onConfirm(displayedHash);
              },
        child: Text(replaces ? '이 목록도 바꾸기' : '이 목록 확인'),
      ),
    ],
  );
}

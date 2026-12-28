import 'dart:async';

import 'package:flutter/material.dart';

import 'mailbox_client.dart';
import 'mailbox_model.dart';

/// The verdict as the settings show it (M8 spec 4), with this device's uptime
/// while its mailbox role is on.
String verdictLabel(QueueStateView state, {required bool mailboxOn}) {
  final verdict = switch (state.verdict) {
    Verdict.hasMailbox => '메일박스 있음',
    Verdict.noMailbox => '메일박스 없음',
  };
  if (!mailboxOn) return verdict;
  final device = MailboxModel.windows ? '이 PC' : '이 기기';
  return '$verdict · $device 7일 가동률 ${state.uptime7DPermille ~/ 10}%';
}

/// Settings of this device's mailbox role (M6 spec 4; not on iOS) and its
/// "오프라인 메시지" server queue (M8 spec 4; every platform).
class MailboxSettingsScreen extends StatefulWidget {
  const MailboxSettingsScreen({super.key, required this.model});
  final MailboxModel model;

  @override
  State<MailboxSettingsScreen> createState() => _MailboxSettingsScreenState();
}

class _MailboxSettingsScreenState extends State<MailboxSettingsScreen> {
  @override
  void initState() {
    super.initState();
    unawaited(widget.model.refreshQueue());
  }

  @override
  Widget build(BuildContext context) {
    final model = widget.model;
    return Scaffold(
      appBar: AppBar(title: const Text('메일박스')),
      bottomNavigationBar: ListenableBuilder(
        listenable: model,
        builder: (context, _) => switch (model.error) {
          final String error => SafeArea(
            child: Padding(
              padding: const EdgeInsets.all(16),
              child: Semantics(liveRegion: true, child: Text(error)),
            ),
          ),
          null => const SizedBox.shrink(),
        },
      ),
      body: SafeArea(
        child: ListenableBuilder(
          listenable: model,
          builder: (context, _) {
            final ready = model.loaded && !model.busy;
            final queue = model.queue;
            return ListView(
              padding: const EdgeInsets.symmetric(vertical: 16),
              children: [
                if (MailboxModel.supported)
                  SwitchListTile(
                    title: Text(
                      MailboxModel.windows ? '이 PC를 메일박스로 쓰기' : '이 기기를 메일박스로 쓰기',
                    ),
                    subtitle: Text(
                      MailboxModel.windows
                          ? '창을 닫아도 트레이에 남아 내 다른 기기로 오는 메시지를 받아 둬요.'
                          : '"연결 상태" 알림을 띄워 둔 채 내 다른 기기로 오는 메시지를 받아 둬요.',
                    ),
                    value: model.enabled,
                    onChanged: ready ? model.setEnabled : null,
                  ),
                if (MailboxModel.windows)
                  SwitchListTile(
                    title: const Text('Windows 시작 시 자동 실행'),
                    subtitle: const Text('로그인하면 창 없이 트레이에서 시작해요.'),
                    value: model.autostart,
                    onChanged: ready ? model.setAutostart : null,
                  ),
                ListTile(
                  title: const Text('오프라인 메시지'),
                  subtitle: queue == null
                      ? null
                      : Text(verdictLabel(queue, mailboxOn: model.enabled)),
                ),
                if (queue != null && !queue.queueConfigured)
                  const ListTile(
                    subtitle: Text(
                      '큐 서버가 설정되지 않아 선택한 설정과 관계없이 서버 큐를 사용할 수 없어요.',
                    ),
                  ),
                RadioGroup<QueueMode>(
                  groupValue: queue?.mode,
                  onChanged: (mode) {
                    if (mode != null) model.setQueueMode(mode);
                  },
                  child: Column(
                    children: [
                      RadioListTile<QueueMode>(
                        value: QueueMode.auto,
                        enabled: ready,
                        title: const Text('자동'),
                        subtitle: const Text('사용 가능한 내 메일박스가 없으면 서버 큐에 암호화된 메시지를 보관해요.'),
                      ),
                      RadioListTile<QueueMode>(
                        value: QueueMode.always,
                        enabled: ready,
                        title: const Text('항상 서버 큐 사용'),
                        subtitle: const Text('메일박스가 있어도 서버가 받아 둬요.'),
                      ),
                      RadioListTile<QueueMode>(
                        value: QueueMode.never,
                        enabled: ready,
                        title: const Text('서버 큐 사용 안 함'),
                        subtitle: const Text(
                          '이 기기는 서버 큐에 메시지를 보내거나 가져오지 않아요. '
                          '오프라인 메시지는 내 메일박스나 상대가 다시 보낼 때 받아요. '
                          '기존 항목은 만료 전까지 남을 수 있어요. 계정 정보 중계와 연결 중계, 푸시는 별도예요.',
                        ),
                      ),
                    ],
                  ),
                ),
                if (queue != null)
                  Column(
                    children: [
                      const Divider(),
                      const ListTile(title: Text('이 기기의 외부 서비스')),
                      SwitchListTile(
                        title: const Text('계정 정보 중계'),
                        subtitle: Text(
                          '공개 네트워크(DHT)에서 계정 조회나 게시가 실패하면 중계 서버에 공개키나 계정 정보를 보내요. '
                          '꺼도 DHT는 계속 사용해요.'
                          '${queue.recordRelayConfigured ? '' : ' 계정 중계 서버가 설정되지 않아 사용할 수 없어요.'}',
                        ),
                        value: queue.recordRelay,
                        onChanged: ready
                            ? (on) => model.setServices(recordRelay: on)
                            : null,
                      ),
                      SwitchListTile(
                        title: const Text('연결 중계'),
                        subtitle: const Text(
                          '중계 서버를 통해 기기끼리 연결할 수 있어요. '
                          '끄면 직접 연결만 시도해요. 상대의 주소를 찾지 못하거나 공유기나 방화벽이 막으면 연결할 수 없어요.',
                        ),
                        value: queue.connectionRelay,
                        onChanged: ready
                            ? (on) => model.setServices(connectionRelay: on)
                            : null,
                      ),
                      SwitchListTile(
                        title: const Text('푸시 보내기'),
                        subtitle: Text(
                          '기기 깨우기, 메시지 전달, 내 다른 기기의 읽은 알림 정리를 위해 푸시 서버에 요청해요. '
                          '알림 설정에서 푸시 알림을 끄면 보낼 수도 없어요. 이 스위치는 수신이나 운영체제 알림 권한을 바꾸지 않아요.'
                          '${queue.pushConfigured ? '' : ' 푸시 서버가 설정되지 않아 보낼 수 없어요.'}',
                        ),
                        value: queue.pushSend,
                        onChanged: ready
                            ? (on) => model.setServices(pushSend: on)
                            : null,
                      ),
                      SwitchListTile(
                        title: const Text('읽음 표시 보내기'),
                        subtitle: const Text(
                          '앞으로 이 기기에서 읽는 메시지의 읽음 표시를 상대에게 보내요. '
                          '그룹에서는 모든 멤버에게 전해져요. '
                          '끄면 내 다른 기기에 읽음 상태가 반영되지 않을 수 있어요. '
                          '이미 보낸 표시는 취소되지 않으며 다른 기기는 별도로 설정해야 해요.',
                        ),
                        value: queue.shareRead,
                        onChanged: ready
                            ? (on) => model.setServices(shareRead: on)
                            : null,
                      ),
                    ],
                  ),
              ],
            );
          },
        ),
      ),
    );
  }
}

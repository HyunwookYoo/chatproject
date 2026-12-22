import 'dart:convert';
import 'package:flutter/material.dart';
import '../qr_input.dart';

class InviteScreen extends StatefulWidget {
  const InviteScreen({
    super.key,
    required this.busy,
    required this.onParse,
    required this.onCreate,
  });
  final bool busy;
  final Future<void> Function(String) onParse;
  final Future<String?> Function(String?, {required bool reusable}) onCreate;
  @override
  State<InviteScreen> createState() => _InviteScreenState();
}

class _InviteScreenState extends State<InviteScreen> {
  final _input = TextEditingController();
  String? _invite, _error;
  bool _scan = false;
  int _scanTicket = 0;
  bool _reusable = false;
  int _inviteTicket = 0;
  @override
  void dispose() {
    _input.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      Text('초대', style: Theme.of(context).textTheme.headlineSmall),
      const Text('초대 링크를 붙여넣어 확인해 주세요. 상대의 실제 신원은 안전번호로 따로 확인해요.'),
      const SizedBox(height: 16),
      TextButton(
        onPressed: widget.busy
            ? null
            : () => setState(() {
                _scan = !_scan;
                ++_scanTicket;
              }),
        child: const Text('QR 스캔'),
      ),
      if (_scan)
        QrInput(
          key: ValueKey(_scanTicket),
          busy: widget.busy,
          onPayload: widget.onParse,
        ),
      TextField(
        controller: _input,
        decoration: InputDecoration(
          labelText: '초대 링크 또는 내 표시 이름',
          errorText: _error,
        ),
      ),
      FilledButton(
        onPressed: widget.busy ? null : () => widget.onParse(_input.text),
        child: const Text('초대 확인'),
      ),
      SwitchListTile(
        title: const Text('여러 계정에 초대 허용'),
        subtitle: Text(
          _reusable
              ? '유효한 동안 여러 사람이 같은 초대를 쓸 수 있어요. 초대를 사용한 사람은 내 연락처에도 추가돼요.'
              : '한 계정만 초대해요. 내 연락처에 처음 추가된 계정만 이 초대를 쓸 수 있어요. 링크를 가진 사람은 누구나 공개 정보를 보고 먼저 등록할 수 있으니 원하는 사람에게만 공유하세요.',
        ),
        value: _reusable,
        onChanged: (value) => setState(() {
          _reusable = value;
          _invite = null;
          ++_inviteTicket;
        }),
      ),
      const Text('이 선택은 새로 만드는 초대에만 적용돼요. 이미 만든 초대는 취소되지 않아요.'),
      TextButton(
        onPressed: widget.busy
            ? null
            : () async {
                if (utf8.encode(_input.text).length > 64) {
                  setState(() => _error = '이름은 UTF-8 64바이트까지 입력할 수 있어요.');
                  return;
                }
                final ticket = ++_inviteTicket;
                final result = await widget.onCreate(
                  _input.text.isEmpty ? null : _input.text,
                  reusable: _reusable,
                );
                if (mounted && ticket == _inviteTicket) {
                  setState(() => _invite = result);
                }
              },
        child: const Text('내 초대 만들기'),
      ),
      if (_invite != null) QrPayload(payload: _invite!),
    ],
  );
}

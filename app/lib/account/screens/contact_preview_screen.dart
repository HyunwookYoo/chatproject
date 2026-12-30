import 'dart:convert';
import 'package:flutter/material.dart';
import '../../src/rust/api/account.dart';

String isolatedName(String value) => '\u2068$value\u2069';

/// What a contact is called on screen. A device that was linked by an older app has contacts without
/// a name.
String contactName(String alias) =>
    alias.trim().isEmpty ? '이름 없음' : isolatedName(alias);

class ContactPreviewScreen extends StatefulWidget {
  const ContactPreviewScreen({
    super.key,
    required this.preview,
    required this.busy,
    required this.onAdd,
  });
  final InvitePreview preview;
  final bool busy;

  /// The alias, and the name the inviter sees (null when left empty).
  final Future<void> Function(String alias, String? myName) onAdd;
  @override
  State<ContactPreviewScreen> createState() => _ContactPreviewScreenState();
}

class _ContactPreviewScreenState extends State<ContactPreviewScreen> {
  late final _name = TextEditingController(
    text: widget.preview.displayName ?? '',
  );
  final _myName = TextEditingController();
  String? _error;
  String? _myNameError;
  @override
  void dispose() {
    _name.dispose();
    _myName.dispose();
    super.dispose();
  }

  void _add() {
    String? tooLong(String value) =>
        utf8.encode(value).length > 64 ? '이름은 UTF-8 64바이트까지 입력할 수 있어요.' : null;
    final error = tooLong(_name.text), myNameError = tooLong(_myName.text);
    setState(() {
      _error = error;
      _myNameError = myNameError;
    });
    if (error != null || myNameError != null) return;
    widget.onAdd(_name.text, _myName.text.isEmpty ? null : _myName.text);
  }

  @override
  Widget build(BuildContext context) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      Text('연락처 이름 확인', style: Theme.of(context).textTheme.headlineSmall),
      const Text('서명은 초대 내용을 확인해요. 상대의 실제 신원을 보장하지 않아요.'),
      if (widget.preview.displayName != null)
        Text('제안된 이름: ${isolatedName(widget.preview.displayName!)}'),
      const SizedBox(height: 16),
      TextField(
        controller: _name,
        textDirection: TextDirection.ltr,
        decoration: InputDecoration(labelText: '내가 부를 이름', errorText: _error),
      ),
      TextField(
        controller: _myName,
        textDirection: TextDirection.ltr,
        decoration: InputDecoration(
          labelText: '상대에게 보일 내 이름',
          helperText: '비워 두면 이름 없이 추가돼요.',
          errorText: _myNameError,
        ),
      ),
      const SizedBox(height: 12),
      const Text(
        '연락처를 추가하면 상대에게 알려요. 이 기기에서 ‘읽음 표시 보내기’를 켜면 메시지를 읽을 때 상대에게 알려요.',
      ),
      FilledButton(
        onPressed: widget.busy ? null : _add,
        child: const Text('연락처 추가'),
      ),
    ],
  );
}

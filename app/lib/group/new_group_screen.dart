import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';

import '../account/account_model.dart';
import '../account/screens/contact_preview_screen.dart' show isolatedName;
import '../src/rust/api/account.dart' as a;
import '../src/rust/api/chat.dart' as rust;
import '../theme/tokens.dart';
import 'group_client.dart';
import 'group_model.dart';
import 'group_text.dart';
import 'name_field.dart';
import 'on_top.dart';

/// Makes a group and invites contacts into it.
class NewGroupScreen extends StatefulWidget {
  const NewGroupScreen({
    super.key,
    required this.groups,
    required this.account,
    required this.onCreated,
  });
  final GroupClient groups;
  final AccountModel account;
  final ValueChanged<List<int>> onCreated;
  @override
  State<NewGroupScreen> createState() => _NewGroupScreenState();
}

class _NewGroupScreenState extends State<NewGroupScreen> {
  final _title = TextEditingController();
  final _myName = TextEditingController();
  final _chosen = <String>{};
  rust.ErrorCode? _error;
  bool _busy = false;

  @override
  void dispose() {
    _title.dispose();
    _myName.dispose();
    super.dispose();
  }

  Future<void> _create(String title, String myName) async {
    if (_busy) return;
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      final group = await widget.groups.createGroup(
        title: title,
        myName: myName,
        invite: _peers(widget.account, _chosen),
      );
      if (!mounted) return;
      if (isOnTop(context)) {
        widget.onCreated(group);
      } else {
        // The person went on and may come back here. What is still filled in would make it twice.
        _title.clear();
        _chosen.clear();
      }
    } catch (failure) {
      if (mounted) setState(() => _error = groupErrorCode(failure));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(title: const Text('새 그룹')),
    body: SafeArea(
      child: ListenableBuilder(
        listenable: Listenable.merge([widget.account, _title, _myName]),
        builder: (context, _) {
          final title = nameOf(_title, titleBytes);
          final myName = nameOf(_myName, nameBytes);
          return _ContactPicker(
            account: widget.account,
            chosen: _chosen,
            onChanged: () => setState(() {}),
            header: [
              NameField(
                controller: _title,
                label: '그룹 이름',
                maxBytes: titleBytes,
              ),
              const SizedBox(height: 12),
              NameField(
                controller: _myName,
                label: '내 이름',
                helper: '그룹의 멤버에게 보여요.',
                maxBytes: nameBytes,
              ),
            ],
            error: _error,
            action: FilledButton(
              onPressed: _busy || title == null || myName == null
                  ? null
                  : () => _create(title, myName),
              child: const Text('만들기'),
            ),
          );
        },
      ),
    ),
  );
}

/// Invites more contacts into a group that is there.
class InviteToGroupScreen extends StatefulWidget {
  const InviteToGroupScreen({super.key, required this.group});
  final GroupModel group;
  @override
  State<InviteToGroupScreen> createState() => _InviteToGroupScreenState();
}

class _InviteToGroupScreenState extends State<InviteToGroupScreen> {
  final _chosen = <String>{};

  Future<void> _invite() async {
    final group = widget.group;
    if (!await group.invite(_peers(group.account, _chosen)) || !mounted) return;
    if (isOnTop(context)) {
      Navigator.pop(context);
    } else {
      setState(_chosen.clear);
    }
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    appBar: AppBar(title: const Text('초대하기')),
    body: SafeArea(
      child: ListenableBuilder(
        listenable: Listenable.merge([widget.group, widget.group.account]),
        builder: (context, _) {
          final group = widget.group;
          final full = group.view?.full ?? false;
          return _ContactPicker(
            account: group.account,
            chosen: _chosen,
            onChanged: () => setState(() {}),
            notes: {
              for (final peer in group.view?.invited ?? const <Uint8List>[])
                _id(peer): '초대 보냄',
              for (final member in group.view?.members ?? const <GroupMember>[])
                _id(member.peer): '이미 멤버예요',
            },
            header: [if (full) const Text(fullText)],
            error: group.errorCode,
            action: FilledButton(
              onPressed: group.busy || full || !group.isIn || _chosen.isEmpty
                  ? null
                  : _invite,
              child: const Text('초대하기'),
            ),
          );
        },
      ),
    ),
  );
}

const fullText = '그룹이 가득 찼어요. 자리가 나면 초대할 수 있어요.';

String _id(List<int> peer) => peer.join(',');

/// Who is chosen and still a contact.
List<Uint8List> _peers(AccountModel account, Set<String> chosen) => [
  for (final contact in account.snapshot?.contacts ?? const <a.ContactView>[])
    if (chosen.contains(_id(contact.peerId))) contact.peerId,
];

/// The contacts to tick, with what comes before them in the same list and the button under it.
class _ContactPicker extends StatelessWidget {
  const _ContactPicker({
    required this.account,
    required this.chosen,
    required this.onChanged,
    required this.header,
    required this.error,
    required this.action,
    this.notes = const {},
  });
  final AccountModel account;
  final Set<String> chosen;
  final VoidCallback onChanged;
  final List<Widget> header;

  /// What to say of a contact, by its id.
  final Map<String, String> notes;
  final rust.ErrorCode? error;
  final Widget action;

  @override
  Widget build(BuildContext context) {
    final contacts = account.snapshot?.contacts ?? const <a.ContactView>[];
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 600),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            Expanded(
              child: ListView.builder(
                itemCount: contacts.length + 1,
                itemBuilder: (context, index) {
                  if (index == 0) return _top(context, contacts.isEmpty);
                  final contact = contacts[index - 1];
                  final id = _id(contact.peerId);
                  return CheckboxListTile(
                    key: ValueKey(id),
                    controlAffinity: ListTileControlAffinity.leading,
                    title: Text(isolatedName(contact.alias)),
                    subtitle: switch (notes[id]) {
                      final note? => Text(note),
                      null => null,
                    },
                    value: chosen.contains(id),
                    onChanged: (on) {
                      on! ? chosen.add(id) : chosen.remove(id);
                      onChanged();
                    },
                  );
                },
              ),
            ),
            if (error case final error?)
              Padding(
                padding: const EdgeInsets.symmetric(horizontal: 16),
                child: Semantics(
                  liveRegion: true,
                  child: Text(
                    groupErrorMessage(error, account.snapshot),
                    style: const TextStyle(color: AppColors.warning),
                  ),
                ),
              ),
            Padding(padding: const EdgeInsets.all(16), child: action),
          ],
        ),
      ),
    );
  }

  Widget _top(BuildContext context, bool empty) => Padding(
    padding: const EdgeInsets.all(16),
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        ...header,
        const SizedBox(height: 16),
        Text('초대할 사람', style: Theme.of(context).textTheme.titleMedium),
        const SizedBox(height: 4),
        Text(
          empty
              ? '아직 연락처가 없어요. 연락처를 추가하면 초대할 수 있어요.'
              : '상대 앱이 최신이 아니면 초대가 보이지 않아요',
          style: const TextStyle(color: AppColors.textSecondary),
        ),
      ],
    ),
  );
}

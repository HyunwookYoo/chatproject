import 'dart:async';

import 'package:flutter/material.dart';

import '../account/screens/contact_preview_screen.dart' show isolatedName;
import '../src/rust/api/account.dart' as a;
import '../theme/tokens.dart';
import 'group_client.dart';
import 'group_model.dart';
import 'group_text.dart';
import 'name_field.dart';
import 'new_group_screen.dart';
import 'on_top.dart';

/// Who is in a group, and what can be done about that. Borrows the group of the conversation.
class GroupInfoScreen extends StatefulWidget {
  const GroupInfoScreen({super.key, required this.group});
  final GroupModel group;
  @override
  State<GroupInfoScreen> createState() => _GroupInfoScreenState();
}

class _GroupInfoScreenState extends State<GroupInfoScreen> {
  GroupModel get group => widget.group;

  @override
  void initState() {
    super.initState();
    // An open invite ends without an event.
    unawaited(group.refresh());
  }

  Future<void> _invite() async {
    group.clearError();
    await Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (_) => InviteToGroupScreen(group: group),
      ),
    );
    group.clearError();
  }

  Future<void> _rename() async {
    group.clearError();
    await showDialog<void>(
      context: context,
      builder: (_) => _RenameDialog(group: group),
    );
    group.clearError();
  }

  Future<bool> _sure({
    required String title,
    required String text,
    required String yes,
  }) async =>
      await showDialog<bool>(
        context: context,
        builder: (context) => AlertDialog(
          scrollable: true,
          title: Text(title),
          content: Text(text),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(context, false),
              child: const Text('돌아가기'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(context, true),
              child: Text(yes),
            ),
          ],
        ),
      ) ??
      false;

  Future<void> _remove(GroupMember member, String name) async {
    if (await _sure(
      title: '$name님을 내보낼까요?',
      text: '이 그룹의 새 메시지를 더는 받지 못해요. 내보낸 사람은 방장만 다시 초대할 수 있어요.',
      yes: '내보내기',
    )) {
      await group.remove(member.peer);
    }
  }

  Future<void> _leave() async {
    final owner = group.view?.iAmOwner ?? false;
    if (!await _sure(
      title: '그룹에서 나갈까요?',
      text: [
        if (owner) '내가 나가면 방장이 없어져서 아무도 멤버를 내보내거나 그룹 이름을 바꿀 수 없어요.',
        '내 모든 기기에서 나가고 새 메시지를 받지 않아요. 지난 대화는 남아요.',
      ].join('\n\n'),
      yes: '나가기',
    )) {
      return;
    }
    if (await group.leave() && mounted && isOnTop(context)) {
      Navigator.of(context).pop();
    }
  }

  Widget _member(GroupView view, GroupMember member) {
    final person = group.people.of(member.peer, called: member.name);
    final stranger = person.standing == Standing.stranger;
    final name = member.me ? isolatedName(member.name) : person.name;
    return ListTile(
      key: ValueKey(member.peer.join(',')),
      title: Text(
        [
          member.me ? '$name (나)' : name,
          if (member.owner) '방장',
          if (stranger) '연락처 아님',
        ].join(' · '),
      ),
      subtitle: stranger ? const Text('그룹 안에서만 대화할 수 있어요') : null,
      trailing: view.iAmOwner && !member.me
          ? IconButton(
              tooltip: '$name 내보내기',
              icon: const Icon(Icons.person_remove_outlined),
              onPressed: group.busy ? null : () => _remove(member, name),
            )
          : null,
    );
  }

  Widget _invited(List<int> peer) {
    final contacts =
        group.account.snapshot?.contacts ?? const <a.ContactView>[];
    final known = contacts.any((c) => c.peerId.join(',') == peer.join(','));
    return ListTile(
      title: Text('초대 보냄: ${known ? group.people.of(peer).name : '삭제한 연락처'}'),
    );
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: group,
    builder: (context, _) {
      final view = group.view;
      return Scaffold(
        appBar: AppBar(title: const Text('그룹 정보')),
        body: SafeArea(
          child: Center(
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 600),
              child: view == null
                  ? Text(group.absence)
                  : group.isOver
                  ? const Text('나간 그룹이에요.')
                  : _content(view),
            ),
          ),
        ),
      );
    },
  );

  /// This person first, then the others by name.
  List<GroupMember> _members(GroupView view) {
    final names = {
      for (final m in view.members)
        m: group.people.of(m.peer, called: m.name).name,
    };
    return [...view.members]..sort(
      (a, b) => a.me != b.me ? (a.me ? -1 : 1) : names[a]!.compareTo(names[b]!),
    );
  }

  Widget _content(GroupView view) {
    final members = _members(view);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Expanded(
          child: ListView.builder(
            itemCount: 1 + members.length + view.invited.length,
            itemBuilder: (context, index) {
              if (index == 0) return _top(view);
              index -= 1;
              if (index < members.length) return _member(view, members[index]);
              return _invited(view.invited[index - members.length]);
            },
          ),
        ),
        Padding(
          padding: const EdgeInsets.all(16),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              if (group.error case final error?)
                Semantics(
                  liveRegion: true,
                  child: Text(
                    error,
                    style: const TextStyle(color: AppColors.warning),
                  ),
                ),
              if (view.full) const Text(fullText),
              FilledButton(
                onPressed: group.busy || view.full || !group.isIn
                    ? null
                    : _invite,
                child: const Text('초대하기'),
              ),
              const SizedBox(height: 8),
              TextButton(
                onPressed: group.busy ? null : _leave,
                child: const Text('그룹 나가기'),
              ),
            ],
          ),
        ),
      ],
    );
  }

  Widget _top(GroupView view) => Padding(
    padding: const EdgeInsets.all(16),
    child: Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Row(
          children: [
            Expanded(
              child: Text(
                groupTitle(view.title),
                style: Theme.of(context).textTheme.headlineSmall,
              ),
            ),
            if (view.iAmOwner)
              TextButton(
                onPressed: group.busy ? null : _rename,
                child: const Text('수정'),
              ),
          ],
        ),
        Text(
          view.connecting
              ? '그룹에 연결하는 중이에요. 멤버가 켜지면 이어져요'
              : '멤버 ${view.members.length}명',
          style: const TextStyle(color: AppColors.textSecondary),
        ),
      ],
    ),
  );
}

class _RenameDialog extends StatefulWidget {
  const _RenameDialog({required this.group});
  final GroupModel group;
  @override
  State<_RenameDialog> createState() => _RenameDialogState();
}

class _RenameDialogState extends State<_RenameDialog> {
  late final _title = TextEditingController(
    text: widget.group.view?.title ?? '',
  );

  @override
  void dispose() {
    _title.dispose();
    super.dispose();
  }

  Future<void> _save(String title) async {
    if (await widget.group.rename(title) && mounted && isOnTop(context)) {
      Navigator.pop(context);
    }
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: Listenable.merge([widget.group, _title]),
    builder: (context, _) {
      final title = nameOf(_title, titleBytes);
      return AlertDialog(
        scrollable: true,
        title: const Text('그룹 이름 바꾸기'),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            NameField(
              controller: _title,
              label: '그룹 이름',
              maxBytes: titleBytes,
              autofocus: true,
            ),
            if (widget.group.error case final error?)
              Semantics(
                liveRegion: true,
                child: Text(
                  error,
                  style: const TextStyle(color: AppColors.warning),
                ),
              ),
          ],
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('돌아가기'),
          ),
          FilledButton(
            onPressed: widget.group.busy || title == null
                ? null
                : () => _save(title),
            child: const Text('바꾸기'),
          ),
        ],
      );
    },
  );
}

import 'dart:async';

import 'package:flutter/material.dart';

import '../message/message_bridge.dart';
import '../message/message_model.dart';
import '../message/room.dart';
import '../message/screens/room_view.dart';
import '../theme/tokens.dart';
import 'group_client.dart';
import 'group_info_screen.dart';
import 'group_model.dart';
import 'group_text.dart';
import 'on_top.dart';

/// The conversation of a group. Borrows the projection of its texts and the group itself.
class GroupScreen extends StatefulWidget {
  const GroupScreen({super.key, required this.messages, required this.group});
  final MessageModel messages;
  final GroupModel group;
  @override
  State<GroupScreen> createState() => _GroupScreenState();
}

class _GroupScreenState extends State<GroupScreen> {
  GroupModel get group => widget.group;

  @override
  void initState() {
    super.initState();
    group.addListener(_groupChanged);
    unawaited(widget.messages.openGroup(group.id));
  }

  /// A text goes with the group. Whoever waits to get in was out before.
  void _groupChanged() {
    if (group.isOver || group.mayCancel) {
      widget.messages.unsent.of(GroupRoom(group.id)).clear();
    }
  }

  @override
  void dispose() {
    group.removeListener(_groupChanged);
    super.dispose();
  }

  Future<void> _info() async {
    await Navigator.of(context).push(
      MaterialPageRoute<void>(builder: (_) => GroupInfoScreen(group: group)),
    );
    group.clearError();
  }

  Future<void> _cancel() async {
    if (await group.leave() && mounted && isOnTop(context)) {
      await Navigator.of(context).maybePop();
    }
  }

  /// A text that the group does not take needs no error once the input is gone.
  Future<bool> _explain() async {
    await group.refresh();
    return !group.isIn;
  }

  Widget _row(MessageView row) {
    if (row.kind != MessageKind.text) {
      return Center(
        child: Text(
          lineText(row, group.people),
          textAlign: TextAlign.center,
          style: const TextStyle(color: AppColors.textSecondary),
        ),
      );
    }
    final (:name, :standing) = group.people.of(row.key.sender);
    return MessageBubble(
      row: row,
      sender: standing == Standing.stranger ? '$name · 연락처 아님' : name,
      under: [
        if (row.outgoing)
          Text(
            groupDeliveryLabel(row),
            style: const TextStyle(color: AppColors.accent),
          ),
      ],
      child: Text(row.body),
    );
  }

  /// What is to be said of the group itself.
  List<Widget> _notice(GroupView view) => [
    if (view.connecting)
      Text(waitingText(connecting: true), textAlign: TextAlign.center)
    else if (group.mayCancel) ...[
      Text(waitingText(connecting: false)),
      TextButton(
        onPressed: group.busy ? null : _cancel,
        child: const Text('취소'),
      ),
    ] else if (group.isIn && view.members.length == 1)
      Text(
        view.former.isEmpty ? '아직 참여한 사람이 없어요' : '지금은 그룹에 나만 있어요',
        textAlign: TextAlign.center,
      ),
    if (group.error case final error?)
      Semantics(
        liveRegion: true,
        child: Text(
          error,
          textAlign: TextAlign.center,
          style: const TextStyle(color: AppColors.warning),
        ),
      ),
  ];

  Widget _body(GroupView? view) {
    if (view == null) {
      return Center(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Text(group.absence, textAlign: TextAlign.center),
            if (group.error != null)
              TextButton(
                onPressed: group.refresh,
                child: const Text('다시 불러오기'),
              ),
          ],
        ),
      );
    }
    final notice = _notice(view);
    return Column(
      children: [
        if (notice.isNotEmpty)
          Padding(
            padding: const EdgeInsets.symmetric(horizontal: 16, vertical: 8),
            child: Column(children: notice),
          ),
        Expanded(
          child: RoomView(
            model: widget.messages,
            room: GroupRoom(group.id),
            row: _row,
            empty: group.isIn ? '첫 메시지를 보내 보세요.' : null,
            closed: group.isIn
                ? null
                : group.isOver
                ? const Padding(
                    padding: EdgeInsets.all(12),
                    child: Text(
                      '나간 그룹이에요. 지난 대화만 볼 수 있어요.',
                      textAlign: TextAlign.center,
                    ),
                  )
                : const SizedBox.shrink(),
            explain: _explain,
          ),
        ),
      ],
    );
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: group,
    builder: (context, _) {
      final view = group.view;
      return Scaffold(
        appBar: AppBar(
          title: GroupTitle(
            title: view?.title ?? '',
            members: view?.members.length ?? 0,
          ),
          actions: [
            // Whoever waits to get in, or is out, has nothing to see or do there.
            if (view != null && !group.mayCancel && !group.isOver)
              IconButton(
                tooltip: '그룹 정보',
                icon: const Icon(Icons.info_outline),
                onPressed: _info,
              ),
          ],
        ),
        body: SafeArea(child: _body(view)),
      );
    },
  );
}

/// The title of a group and how many are in it. A long title is cut, the number is not.
class GroupTitle extends StatelessWidget {
  const GroupTitle({super.key, required this.title, required this.members});
  final String title;

  /// 0 while that is not known.
  final int members;

  @override
  Widget build(BuildContext context) => Semantics(
    label: members > 0
        ? '그룹 ${groupTitle(title)}, 멤버 $members명'
        : '그룹 ${groupTitle(title)}',
    excludeSemantics: true,
    child: Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Flexible(
          child: Text(
            groupTitle(title),
            maxLines: 1,
            overflow: TextOverflow.ellipsis,
          ),
        ),
        if (members > 0) Text(' ($members)'),
      ],
    ),
  );
}

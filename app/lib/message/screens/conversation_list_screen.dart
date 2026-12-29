import 'dart:async';
import 'package:flutter/material.dart';
import '../../group/group_screen.dart' show GroupTitle;
import '../../group/group_text.dart';
import '../message_bridge.dart';
import '../message_model.dart';
import 'message_presentation.dart';

/// Borrows a list-only projection. The owner disposes it, not this screen.
class ConversationListScreen extends StatefulWidget {
  const ConversationListScreen({
    super.key,
    required this.model,
    required this.onOpen,
    this.onOpenGroup,
    this.top,
  });
  final MessageModel model;
  final ValueChanged<List<int>> onOpen;
  final ValueChanged<List<int>>? onOpenGroup;

  /// Stands above the conversations and scrolls with them.
  final Widget? top;
  @override
  State<ConversationListScreen> createState() => _ConversationListScreenState();
}

class _ConversationListScreenState extends State<ConversationListScreen> {
  final _scroll = ScrollController();

  Future<void> _latest() async {
    final model = widget.model;
    await model.loadLatest();
    if (mounted && widget.model == model && _scroll.hasClients) {
      _scroll.jumpTo(0);
    }
  }

  @override
  void dispose() {
    _scroll.dispose();
    super.dispose();
  }

  @override
  void initState() {
    super.initState();
    unawaited(widget.model.reload());
  }

  @override
  void didUpdateWidget(ConversationListScreen oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.model != widget.model) unawaited(widget.model.reload());
  }

  /// The icon and the number tell a group from a person of the same name.
  Widget _groupTitle(GroupSummary group) => Row(
    children: [
      const Icon(Icons.group_outlined, size: 20),
      const SizedBox(width: 8),
      Flexible(
        child: GroupTitle(
          title: group.title,
          members: group.phase == GroupPhase.member ? group.members : 0,
        ),
      ),
    ],
  );

  /// How this person stands to a group, if not simply in it.
  String? _standing(ConversationView row) => switch (row.group?.phase) {
    GroupPhase.joining => switch (widget.model.isConnecting(row)) {
      final connecting? => waitingText(connecting: connecting),
      null => null,
    },
    GroupPhase.leaving || GroupPhase.left => '나간 그룹',
    GroupPhase.member || null => null,
  };

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: widget.model,
    builder: (context, _) {
      final model = widget.model;
      if (!model.ready) return const Center(child: Text('계정을 열면 대화를 볼 수 있어요.'));
      final conversations = model.conversations;
      final people = People(model.account.snapshot);
      final header = [
        ?widget.top,
        if (model.error case final String error)
          Padding(
            padding: const EdgeInsets.all(16),
            child: Column(
              children: [
                Semantics(liveRegion: true, child: Text(error)),
                TextButton(
                  onPressed: model.busy ? null : model.reload,
                  child: const Text('다시 불러오기'),
                ),
              ],
            ),
          ),
        if (conversations.isEmpty)
          Padding(
            padding: const EdgeInsets.symmetric(vertical: 32),
            child: Column(
              children: [
                Text(
                  model.busy ? '대화를 불러오는 중' : '아직 대화가 없어요',
                  style: Theme.of(context).textTheme.titleLarge,
                ),
                const SizedBox(height: 12),
                const Text(
                  '연락처에서 상대를 선택하고 대화를 시작해 보세요.',
                  textAlign: TextAlign.center,
                ),
              ],
            ),
          ),
      ];
      return Column(
        children: [
          if (model.hasLatest)
            TextButton(
              onPressed: model.busy ? null : _latest,
              child: const Text('최신 대화로 이동'),
            ),
          Expanded(
            child: ListView.builder(
              controller: _scroll,
              itemCount:
                  header.length +
                  conversations.length +
                  (model.hasOlder ? 1 : 0),
              itemBuilder: (context, index) {
                if (index < header.length) return header[index];
                index -= header.length;
                if (index == conversations.length) {
                  return TextButton(
                    onPressed: model.busy ? null : model.loadOlder,
                    child: const Text('이전 대화 더 보기'),
                  );
                }
                final conversation = conversations[index];
                final group = conversation.group;
                return ListTile(
                  key: ValueKey(conversation.id.join(',')),
                  contentPadding: const EdgeInsets.symmetric(
                    vertical: 8,
                    horizontal: 4,
                  ),
                  title: group == null
                      ? Text(peerLabel(model, conversation.peer!))
                      : _groupTitle(group),
                  subtitle: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      if (_standing(conversation) case final standing?)
                        Text(standing),
                      if (conversation.last case final last?) ...[
                        Text(
                          group == null && last.kind == MessageKind.text
                              ? last.body
                              : lastText(last, people),
                          maxLines: 2,
                          overflow: TextOverflow.ellipsis,
                        ),
                        Text(messageTime(last.sentAtMs)),
                        if (last.outgoing)
                          Text(
                            group == null
                                ? deliveryLabel(last.state)
                                : groupDeliveryLabel(last),
                          ),
                      ],
                      if (conversation.unread > BigInt.zero)
                        Text('미확인 ${conversation.unread}개'),
                    ],
                  ),
                  onTap: () => group == null
                      ? widget.onOpen(List.of(conversation.peer!))
                      : widget.onOpenGroup?.call(List.of(conversation.id)),
                );
              },
            ),
          ),
        ],
      );
    },
  );
}

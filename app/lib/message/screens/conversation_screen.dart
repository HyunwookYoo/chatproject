import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';

import '../../account/new_device_notice.dart';
import '../../group/invite_card.dart';
import '../../src/rust/api/account.dart' show ContactView;
import '../../theme/tokens.dart';
import '../message_bridge.dart';
import '../message_model.dart';
import '../room.dart';
import 'message_presentation.dart';
import 'room_view.dart';

/// A chat with one person. Borrows one room projection.
class ConversationScreen extends StatefulWidget {
  const ConversationScreen({
    super.key,
    required this.model,
    required this.peer,
    this.onOpenGroup,
  });
  final MessageModel model;
  final List<int> peer;

  /// Opens the group of an invite that this account accepted.
  final ValueChanged<List<int>>? onOpenGroup;
  @override
  State<ConversationScreen> createState() => _ConversationScreenState();
}

class _ConversationScreenState extends State<ConversationScreen> {
  MessageModel get model => widget.model;

  /// The device list whose notice could not be put away. The next notice is about another one.
  List<int>? _notClosed;

  /// Null after the contact was deleted: the history stays, nothing can be
  /// sent (invite consent spec 13.1).
  ContactView? get _contact => model.account.snapshot?.contacts
      .where((contact) => listEquals(contact.peerId, widget.peer))
      .firstOrNull;

  @override
  void initState() {
    super.initState();
    model.addListener(_changed);
    unawaited(model.openConversation(widget.peer));
  }

  @override
  void didUpdateWidget(ConversationScreen oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.model != model || !listEquals(oldWidget.peer, widget.peer)) {
      oldWidget.model.removeListener(_changed);
      model.addListener(_changed);
      _notClosed = null;
      unawaited(model.openConversation(widget.peer));
    }
  }

  void _changed() {
    if (mounted) setState(() {});
  }

  @override
  void dispose() {
    model.removeListener(_changed);
    super.dispose();
  }

  Future<void> _resend(MessageView row) async {
    if (!model.saving && ModalRoute.of(context)?.isCurrent == true) {
      await model.send(row.body, resend: row.key);
    }
  }

  Future<void> _cancel(MessageKey key) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: const Text('전송을 취소할까요?'),
        content: const Text('이미 전송 중인 메시지는 상대에게 도착했을 수 있어요.'),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context, false),
            child: const Text('돌아가기'),
          ),
          TextButton(
            onPressed: () => Navigator.pop(context, true),
            child: const Text('전송 중단'),
          ),
        ],
      ),
    );
    if (confirmed == true &&
        mounted &&
        listEquals(model.currentConversation?.id, key.conversation)) {
      await model.cancel(key);
    }
  }

  Widget _message(MessageView row, {required bool contact}) {
    final canCancel =
        !row.cancelRequested &&
        [
          DeliveryState.queued,
          DeliveryState.sentDirect,
          DeliveryState.blocked,
        ].contains(row.state);
    final invite = row.kind == MessageKind.invite;
    return MessageBubble(
      row: row,
      sender: row.outgoing ? '나' : peerLabel(model, widget.peer),
      under: [
        if (row.outgoing) ...[
          Text(
            deliveryLabel(row.state),
            style: const TextStyle(color: AppColors.accent),
          ),
          if (row.cancelRequested && row.state != DeliveryState.cancelled)
            const Text('재전송 중단됨 · 이미 상대에게 도착했을 수 있어요.'),
          if (row.state == DeliveryState.blocked) Text(blockLabel(row.block)),
          if (row.state == DeliveryState.failed)
            const Text('자동으로 다시 보내지 않아요. 메시지 내용과 상대 상태를 확인해 주세요.'),
          Wrap(
            spacing: 8,
            children: [
              if (canCancel)
                TextButton(
                  onPressed: model.busy ? null : () => _cancel(row.key),
                  child: const Text('전송 취소'),
                ),
              if (contact &&
                  row.state == DeliveryState.blocked &&
                  !row.cancelRequested)
                TextButton(
                  onPressed: model.busy ? null : () => model.retry(row.key),
                  child: const Text('다시 시도'),
                ),
              if (contact && !invite && row.state == DeliveryState.cancelled)
                TextButton(
                  onPressed: model.busy ? null : () => _resend(row),
                  child: const Text('새 메시지로 보내기'),
                ),
            ],
          ),
        ],
      ],
      child: invite
          ? InviteCardView(
              groups: model.groups!,
              account: model.account,
              row: row,
              peer: contact ? peerLabel(model, widget.peer) : null,
              onOpenGroup: widget.onOpenGroup,
            )
          : Text(row.body),
    );
  }

  @override
  Widget build(BuildContext context) {
    final view = _contact;
    final contact = view != null;
    return Scaffold(
      appBar: AppBar(title: Text(peerLabel(model, widget.peer))),
      body: SafeArea(
        child: Column(
          children: [
            if (view?.newDevice ?? false)
              Padding(
                padding: const EdgeInsets.symmetric(horizontal: 12),
                child: Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    NewDeviceNotice(
                      model: model.account,
                      peer: widget.peer,
                      onClosed: (list) {
                        if (mounted) setState(() => _notClosed = list);
                      },
                    ),
                    if (_notClosed != null &&
                        listEquals(
                          _notClosed,
                          model.account.acceptedHash(widget.peer),
                        ))
                      Semantics(
                        liveRegion: true,
                        child: const Text('닫지 못했어요. 다시 시도해 주세요.'),
                      ),
                  ],
                ),
              ),
            Expanded(
              child: RoomView(
                model: model,
                room: PersonRoom(widget.peer),
                row: (row) => _message(row, contact: contact),
                empty: contact ? '첫 메시지를 보내 보세요.' : null,
                closed: contact
                    ? null
                    : const Padding(
                        padding: EdgeInsets.all(12),
                        child: Text(
                          '연락처에서 삭제한 상대예요. 다시 연락처에 추가하면 메시지를 보낼 수 있어요.',
                        ),
                      ),
              ),
            ),
          ],
        ),
      ),
    );
  }
}

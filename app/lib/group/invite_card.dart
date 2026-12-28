import 'dart:async';

import 'package:flutter/material.dart';

import '../account/account_model.dart';
import '../account/screens/contact_preview_screen.dart' show isolatedName;
import '../message/message_bridge.dart';
import '../src/rust/api/chat.dart' as rust;
import '../theme/tokens.dart';
import 'group_client.dart';
import 'group_text.dart';
import 'name_field.dart';
import 'on_top.dart';
import 'reread.dart';

/// An invite to a group in the chat with one person. The message only says that there is one: all
/// that is shown comes from the card, which is read again whenever the chat changed.
class InviteCardView extends StatefulWidget {
  const InviteCardView({
    super.key,
    required this.groups,
    required this.account,
    required this.row,
    required this.peer,
    required this.onOpenGroup,
  });
  final GroupClient groups;
  final AccountModel account;
  final MessageView row;

  /// The person the chat is with. Null when that is no contact any more.
  final String? peer;
  final ValueChanged<List<int>>? onOpenGroup;
  @override
  State<InviteCardView> createState() => _InviteCardViewState();
}

class _InviteCardViewState extends State<InviteCardView>
    with AutomaticKeepAliveClientMixin {
  final _name = TextEditingController();
  late final _refresh = Reread(_read).call;
  Timer? _expiry;
  InviteCard? _card;
  rust.ErrorCode? _error;
  bool _busy = false;

  // A card out of view keeps the name that was typed, and has its size when it is back.
  @override
  bool get wantKeepAlive => true;

  @override
  void initState() {
    super.initState();
    _name.addListener(_typed);
    unawaited(_refresh());
  }

  @override
  void didUpdateWidget(InviteCardView oldWidget) {
    super.didUpdateWidget(oldWidget);
    // Every read of the chat makes new rows.
    if (!identical(oldWidget.row, widget.row)) unawaited(_refresh());
  }

  @override
  void dispose() {
    _expiry?.cancel();
    _name.dispose();
    super.dispose();
  }

  void _typed() => setState(() {});

  Future<void> _read() async {
    if (!mounted) return;
    try {
      final card = await widget.groups.groupInviteCard(key: widget.row.key);
      if (!mounted) return;
      _watchExpiry(card);
      setState(() {
        if (_card?.state != card.state) _error = null;
        _card = card;
      });
    } catch (failure) {
      if (!mounted || _card != null) return;
      setState(() => _error = groupErrorCode(failure));
    }
  }

  /// Nobody says when the time is over.
  void _watchExpiry(InviteCard card) {
    _expiry?.cancel();
    if (card.state != InviteState.open) return;
    final left =
        card.expiresAtMs - BigInt.from(DateTime.now().millisecondsSinceEpoch);
    if (left <= BigInt.zero) return;
    _expiry = Timer(
      Duration(milliseconds: left.toInt() + 1),
      () => unawaited(_refresh()),
    );
  }

  Future<bool> _answer(Future<void> Function() call) async {
    if (_busy) return false;
    final before = _card?.state;
    setState(() {
      _busy = true;
      _error = null;
    });
    try {
      await call();
      await _refresh();
      return true;
    } catch (failure) {
      await _refresh();
      // If the card is another one by now, it says itself why this did not work.
      if (mounted && _card?.state == before) {
        setState(() => _error = groupErrorCode(failure));
      }
      return false;
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _join(String name) async {
    List<int>? group;
    final joined = await _answer(() async {
      group = await widget.groups.joinGroup(key: widget.row.key, myName: name);
    });
    if (joined && mounted && isOnTop(context)) widget.onOpenGroup?.call(group!);
  }

  Future<void> _decline() =>
      _answer(() => widget.groups.declineGroup(key: widget.row.key));

  @override
  Widget build(BuildContext context) {
    super.build(context);
    final card = _card;
    final mine = widget.row.outgoing;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(switch (widget.peer) {
          null when mine => '상대를 그룹에 초대했어요',
          null => '상대가 그룹에 초대했어요',
          final peer when mine => '$peer님을 그룹에 초대했어요',
          final peer => '$peer님이 그룹에 초대했어요',
        }),
        if (card != null) ...[
          const SizedBox(height: 4),
          Text(
            '${groupTitle(card.title)} · ${card.count}명',
            style: Theme.of(context).textTheme.titleMedium,
          ),
          if (card.names.isNotEmpty)
            Text(
              card.names.map(isolatedName).join(', '),
              style: const TextStyle(color: AppColors.textSecondary),
            ),
        ],
        const SizedBox(height: 8),
        if (card == null && _error == null)
          const Text('초대를 불러오는 중')
        else if (card == null)
          TextButton(
            onPressed: () {
              setState(() => _error = null);
              unawaited(_refresh());
            },
            child: const Text('다시 불러오기'),
          )
        else
          ...switch (card.state) {
            _ when mine && widget.row.state == DeliveryState.cancelled =>
              const [Text('보내기를 취소한 초대예요')],
            InviteState.open when mine => const [Text('아직 답을 기다리고 있어요')],
            InviteState.open => _open(),
            InviteState.expired => [
              Text(
                mine
                    ? '만료된 초대예요. 그룹 정보에서 다시 초대할 수 있어요.'
                    : '만료된 초대예요. 참여하려면 다시 초대받아 주세요.',
              ),
            ],
            InviteState.joined => [
              const Text('초대를 수락했어요'),
              TextButton(
                onPressed: () => widget.onOpenGroup?.call(card.group),
                child: const Text('그룹 열기'),
              ),
            ],
            InviteState.declined => const [
              Text('거절했거나 그만둔 초대예요. 참여하려면 다시 초대받아 주세요.'),
            ],
          },
        if (_error case final error?)
          Semantics(
            liveRegion: true,
            child: Text(
              groupErrorMessage(error, widget.account.snapshot),
              style: const TextStyle(color: AppColors.warning),
            ),
          ),
      ],
    );
  }

  List<Widget> _open() {
    final name = nameOf(_name, nameBytes);
    // The answer goes to the inviter, and only to a contact. Without one the wait would not end.
    final reachable = widget.peer != null;
    return [
      if (reachable) ...[
        const Text('참여하면 멤버와 직접 연결돼요. 멤버는 내 IP 주소와 켜져 있는 때를 알 수 있어요'),
        NameField(controller: _name, label: '그룹에서 쓸 이름', maxBytes: nameBytes),
      ] else
        const Text('초대한 사람이 연락처에 없어서 참여할 수 없어요'),
      const SizedBox(height: 8),
      Align(
        alignment: Alignment.centerRight,
        child: Wrap(
          spacing: 8,
          children: [
            TextButton(
              onPressed: _busy ? null : _decline,
              child: const Text('거절'),
            ),
            if (reachable)
              FilledButton(
                onPressed: _busy || name == null ? null : () => _join(name),
                child: const Text('참여'),
              ),
          ],
        ),
      ),
    ];
  }
}

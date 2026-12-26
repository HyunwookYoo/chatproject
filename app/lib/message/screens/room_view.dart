import 'dart:async';
import 'dart:math' show max;
import 'dart:ui' show ViewFocusEvent, ViewFocusState;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../../src/rust/api/chat.dart' as rust;
import '../../theme/tokens.dart';
import '../message_bridge.dart';
import '../message_model.dart';
import '../room.dart';
import 'message_presentation.dart';

/// What every conversation on the screen does: it shows the rows and pages through them, says what
/// of them was seen, and takes the text to send. The screen around it opens the room and knows what
/// a row looks like. Owns only its visible rows, listeners and input.
class RoomView extends StatefulWidget {
  const RoomView({
    super.key,
    required this.model,
    required this.room,
    required this.row,
    this.empty,
    this.closed,
    this.explain,
  });
  final MessageModel model;
  final Room room;
  final Widget Function(MessageView row) row;

  /// Stands where the messages will be.
  final String? empty;

  /// Takes the place of the input when nothing can be written.
  final Widget? closed;

  /// See `MessageModel.send`.
  final Future<bool> Function()? explain;
  @override
  State<RoomView> createState() => _RoomViewState();
}

class _RoomViewState extends State<RoomView> with WidgetsBindingObserver {
  final _composer = TextEditingController();
  final _scroll = ScrollController();
  final _viewport = GlobalKey();
  final _rows = <String, GlobalKey>{};
  final _read = <String>{};
  bool _framePending = false;
  bool _opened = false;
  bool _reading = false;
  bool _readFailed = false;
  bool _focused = true;
  int _generation = 0;
  String _text = '';
  int _edits = 0;
  bool _selected = false;
  AppLifecycleState? _lifecycle;
  ModalRoute<void>? _route;

  MessageModel get model => widget.model;

  @override
  void initState() {
    super.initState();
    _lifecycle = WidgetsBinding.instance.lifecycleState;
    WidgetsBinding.instance.addObserver(this);
    model.addListener(_changed);
    _composer.addListener(_edited);
    _scroll.addListener(_scheduleRead);
  }

  /// The end of a syllable and a moved cursor also come here, and are no edits.
  void _edited() {
    if (_composer.text == _text) return;
    _text = _composer.text;
    _edits++;
  }

  @override
  void didUpdateWidget(RoomView oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.model != model || oldWidget.room != widget.room) {
      oldWidget.model.removeListener(_changed);
      model.addListener(_changed);
      _clearPrivate();
    }
  }

  void _clearPrivate() {
    ++_generation;
    _composer.clear();
    _rows.clear();
    _read.clear();
    _opened = false;
    _readFailed = false;
    _selected = false;
  }

  void _changed() {
    if (!mounted) return;
    if (!model.ready || (_selected && model.currentConversation == null)) {
      _clearPrivate();
    }
    _selected = model.currentConversation != null;
    final keys = model.messages.map((row) => messageIdentity(row.key)).toSet();
    _rows.removeWhere((key, _) => !keys.contains(key));
    _read.retainAll(keys);
    setState(() {});
    _scheduleRead();
  }

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    final route = ModalRoute.of<void>(context);
    if (_route != route) {
      _route?.animation?.removeStatusListener(_routeChanged);
      _route?.secondaryAnimation?.removeStatusListener(_routeChanged);
      _route = route;
      route?.animation?.addStatusListener(_routeChanged);
      route?.secondaryAnimation?.addStatusListener(_routeChanged);
    }
    _scheduleRead();
  }

  void _routeChanged(AnimationStatus status) => _scheduleRead();

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    _lifecycle = state;
    if (state == AppLifecycleState.resumed) _scheduleRead();
  }

  @override
  void didChangeViewFocus(ViewFocusEvent event) {
    if (event.viewId != View.of(context).viewId) return;
    _focused = event.state == ViewFocusState.focused;
    if (_focused) _scheduleRead();
  }

  bool get _eligible =>
      mounted &&
      model.ready &&
      _lifecycle == AppLifecycleState.resumed &&
      _focused &&
      ModalRoute.of(context)?.isCurrent == true &&
      _route?.animation?.status == AnimationStatus.completed &&
      _route?.secondaryAnimation?.status == AnimationStatus.dismissed &&
      model.room == widget.room;

  void _scheduleRead() {
    if (_framePending || !mounted) return;
    _framePending = true;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      _framePending = false;
      if (_eligible && !_reading && !_readFailed) unawaited(_markRendered());
    });
    WidgetsBinding.instance.scheduleFrame();
  }

  bool _onScreen(MessageView row, Rect bounds) {
    final box = _rows[messageIdentity(row.key)]?.currentContext
        ?.findRenderObject();
    if (box is! RenderBox || !box.attached || !box.hasSize) return false;
    final place = box.localToGlobal(Offset.zero);
    // A row that only stays alive, as an input in it has the focus, is nowhere.
    return place.isFinite && bounds.overlaps(place & box.size);
  }

  Future<void> _markRendered() async {
    final viewport = _viewport.currentContext?.findRenderObject();
    if (!_eligible || viewport is! RenderBox || !viewport.hasSize) return;
    final bounds = viewport.localToGlobal(Offset.zero) & viewport.size;
    // The newest comes first.
    final seen = model.messages.where((row) => _onScreen(row, bounds));
    final Iterable<MessageView> unread;
    final Future<bool> Function() mark;
    switch (widget.room) {
      case PersonRoom():
        // One native batch per frame/check. Recheck route, focus and geometry
        // after its await instead of allowing model batching to outlive focus.
        final rows = unread = seen
            .where((row) => !row.outgoing && !_isRead(row))
            .take(50)
            .toList();
        if (rows.isEmpty && (_opened || !model.loaded)) return;
        mark = rows.isEmpty
            ? model.markOpened
            : () => model.markVisibleRead([for (final row in rows) row.key]);
      case GroupRoom():
        final rows = seen.toList();
        unread = rows.where((row) => !_isRead(row)).toList();
        if (unread.isEmpty) return;
        mark = () => model.markGroupRead(rows.first.lamport);
    }
    if (!_eligible) return;
    final generation = _generation;
    // Record before await: read events may immediately refresh the model.
    _read.addAll(unread.map((row) => messageIdentity(row.key)));
    _opened = true;
    _reading = true;
    final completed = await mark();
    _reading = false;
    if (!mounted) return;
    if (generation != _generation) {
      _scheduleRead();
      return;
    }
    if (!completed) setState(() => _readFailed = true);
    _scheduleRead();
  }

  bool _isRead(MessageView row) => _read.contains(messageIdentity(row.key));

  Future<void> _retryRead() async {
    final generation = _generation;
    await model.reload();
    if (!mounted || generation != _generation || model.errorCode != null) {
      return;
    }
    setState(() {
      _read.clear();
      _opened = false;
      _readFailed = false;
    });
    _scheduleRead();
  }

  Future<void> _latest() async {
    final generation = _generation;
    await model.loadLatest();
    if (!mounted || generation != _generation) return;
    if (_scroll.hasClients) _scroll.jumpTo(0);
    _scheduleRead();
  }

  Future<void> _send() async {
    if (!model.ready ||
        model.saving ||
        ModalRoute.of(context)?.isCurrent != true) {
      return;
    }
    final body = _composer.text;
    if (body.trim().isEmpty) return;
    final generation = _generation;
    final edits = _edits;
    final sent = await model.send(body, explain: widget.explain);
    if (sent &&
        mounted &&
        generation == _generation &&
        edits == _edits &&
        _composer.text == body) {
      _composer.clear();
    }
  }

  /// The input, and what there is to say above it.
  Widget _foot() => Column(
    children: [
      if (model.error case final String error)
        ConstrainedBox(
          constraints: const BoxConstraints(maxHeight: 110),
          child: SingleChildScrollView(
            padding: const EdgeInsets.symmetric(horizontal: 16),
            child: Semantics(
              liveRegion: true,
              child: Text(
                model.errorCode == rust.ErrorCode.storageFull
                    ? '$error 기존 메시지는 지우지 않아요. 대기 메시지 한도도 확인해 주세요.'
                    : error,
              ),
            ),
          ),
        ),
      if (_readFailed)
        TextButton(
          onPressed: model.busy ? null : _retryRead,
          child: const Text('읽음 반영 다시 시도'),
        ),
      if (model.saving) Semantics(liveRegion: true, child: const Text('저장 중')),
      if (widget.closed case final closed?)
        closed
      else
        Padding(
          padding: const EdgeInsets.all(12),
          child: Shortcuts(
            shortcuts: const {
              SingleActivator(LogicalKeyboardKey.enter, control: true):
                  _SendIntent(),
              SingleActivator(LogicalKeyboardKey.enter, meta: true):
                  _SendIntent(),
            },
            child: Actions(
              actions: {
                _SendIntent: CallbackAction<_SendIntent>(
                  onInvoke: (_) {
                    unawaited(_send());
                    return null;
                  },
                ),
              },
              child: Column(
                children: [
                  TextField(
                    controller: _composer,
                    minLines: 1,
                    maxLines: 4,
                    keyboardType: TextInputType.multiline,
                    textInputAction: TextInputAction.newline,
                    decoration: const InputDecoration(
                      labelText: '메시지 입력',
                      border: OutlineInputBorder(),
                    ),
                  ),
                  Align(
                    alignment: Alignment.centerRight,
                    child: FilledButton(
                      onPressed:
                          model.saving || model.currentConversation == null
                          ? null
                          : _send,
                      child: const Text('보내기'),
                    ),
                  ),
                ],
              ),
            ),
          ),
        ),
    ],
  );

  @override
  Widget build(BuildContext context) {
    _scheduleRead();
    late final places = {
      for (final (index, row) in model.messages.indexed)
        messageIdentity(row.key): index,
    };
    return Center(
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 760),
        child: !model.ready
            ? const Text('계정을 열면 대화를 볼 수 있어요.')
            : LayoutBuilder(
                builder: (context, space) => Column(
                  children: [
                    if (model.hasLatest)
                      TextButton(
                        onPressed: model.busy ? null : _latest,
                        child: const Text('최신 메시지로 이동'),
                      ),
                    Expanded(
                      child: SizedBox(
                        key: _viewport,
                        child: NotificationListener<ScrollMetricsNotification>(
                          onNotification: (_) {
                            _scheduleRead();
                            return false;
                          },
                          child: ListView.builder(
                            key: const ValueKey('message-viewport'),
                            controller: _scroll,
                            reverse: true,
                            itemCount: model.messages.length + 1,
                            // A new message moves every row. Without this a row
                            // that is kept alive out of view would be lost then.
                            findChildIndexCallback: (key) =>
                                places[(key as ValueKey<String>).value],
                            itemBuilder: (context, index) {
                              if (index < model.messages.length) {
                                final row = model.messages[index];
                                final id = messageIdentity(row.key);
                                return KeyedSubtree(
                                  key: ValueKey(id),
                                  child: Padding(
                                    key: _rows.putIfAbsent(id, GlobalKey.new),
                                    padding: const EdgeInsets.symmetric(
                                      vertical: 6,
                                      horizontal: 16,
                                    ),
                                    child: widget.row(row),
                                  ),
                                );
                              }
                              return Padding(
                                padding: const EdgeInsets.all(16),
                                child: Column(
                                  children: [
                                    if (model.messages.isEmpty &&
                                        (model.busy || widget.empty != null))
                                      Text(
                                        model.busy
                                            ? '대화를 불러오는 중'
                                            : widget.empty!,
                                      ),
                                    if (model.hasOlder)
                                      TextButton(
                                        onPressed: model.busy
                                            ? null
                                            : model.loadOlder,
                                        child: const Text('이전 메시지 더 보기'),
                                      ),
                                  ],
                                ),
                              );
                            },
                          ),
                        ),
                      ),
                    ),
                    // In a low window this scrolls, as it would not fit.
                    ConstrainedBox(
                      constraints: BoxConstraints(
                        maxHeight: max(
                          0,
                          space.maxHeight -
                              (model.hasLatest ? kMinInteractiveDimension : 0),
                        ),
                      ),
                      child: SingleChildScrollView(
                        primary: false,
                        reverse: true,
                        child: _foot(),
                      ),
                    ),
                  ],
                ),
              ),
      ),
    );
  }

  @override
  void dispose() {
    ++_generation;
    WidgetsBinding.instance.removeObserver(this);
    _route?.animation?.removeStatusListener(_routeChanged);
    _route?.secondaryAnimation?.removeStatusListener(_routeChanged);
    model.removeListener(_changed);
    _composer.dispose();
    _scroll.dispose();
    super.dispose();
  }
}

class _SendIntent extends Intent {
  const _SendIntent();
}

/// Who said something, what, and when. What is only for the writer comes under it.
class MessageBubble extends StatelessWidget {
  const MessageBubble({
    super.key,
    required this.row,
    required this.sender,
    required this.child,
    this.under = const [],
  });
  final MessageView row;
  final String sender;
  final Widget child;
  final List<Widget> under;

  @override
  Widget build(BuildContext context) => Align(
    alignment: row.outgoing ? Alignment.centerRight : Alignment.centerLeft,
    child: Container(
      constraints: const BoxConstraints(maxWidth: 560),
      padding: const EdgeInsets.all(14),
      decoration: BoxDecoration(
        color: AppColors.surface,
        borderRadius: BorderRadius.circular(16),
      ),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        mainAxisSize: MainAxisSize.min,
        children: [
          Text(sender, style: const TextStyle(color: AppColors.textSecondary)),
          const SizedBox(height: 4),
          child,
          const SizedBox(height: 8),
          Text(
            messageTime(row.sentAtMs),
            style: const TextStyle(color: AppColors.textSecondary),
          ),
          ...under,
        ],
      ),
    ),
  );
}

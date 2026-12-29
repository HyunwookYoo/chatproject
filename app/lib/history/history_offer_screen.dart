import 'package:flutter/material.dart';

import 'history_client.dart';
import 'history_model.dart';
import 'history_text.dart';
import 'history_tile.dart';

/// Asks whether to hand all conversations to the device [to], and then shows how that goes until the
/// person closes it (M9b spec 5.1, 5.4).
class HistoryOfferScreen extends StatefulWidget {
  const HistoryOfferScreen({
    super.key,
    required this.model,
    required this.to,
    required this.summary,
  });
  final HistoryModel model;
  final List<int> to;
  final HistorySummary summary;
  @override
  State<HistoryOfferScreen> createState() => _HistoryOfferScreenState();
}

enum _Step { asking, giving, given }

class _HistoryOfferScreenState extends State<HistoryOfferScreen> {
  _Step _step = _Step.asking;

  @override
  void initState() {
    super.initState();
    widget.model.questions.answered(widget.to);
  }

  Future<void> _give() async {
    if (_step != _Step.asking) return;
    _step = _Step.giving;
    final given = await orSayFailed(context, widget.model.give(widget.to));
    if (!mounted) return;
    setState(() => _step = given == true ? _Step.given : _Step.asking);
  }

  void _close() => Navigator.of(context).pop();

  List<Widget> _ask() {
    final HistorySummary(:direct, :groups, :texts) = widget.summary;
    return [
      Text('대화 기록도 넘길까요?', style: Theme.of(context).textTheme.headlineSmall),
      const SizedBox(height: 12),
      const Text('이 기기에 있는 대화를 새 기기로 모두 보내요.'),
      Text(
        '1:1 ${grouped(direct)}개 · 그룹 ${grouped(groups)}개 · '
        '글 ${grouped(texts)}개',
      ),
      const SizedBox(height: 12),
      const Text('서버를 거쳐 저장되지 않아요. 두 기기 모두 앱을 열어 두세요.'),
      const SizedBox(height: 24),
      OverflowBar(
        alignment: MainAxisAlignment.spaceBetween,
        overflowAlignment: OverflowBarAlignment.end,
        children: [
          TextButton(
            onPressed: widget.model.busy ? null : _close,
            child: const Text('나중에'),
          ),
          FilledButton(
            onPressed: widget.model.busy ? null : _give,
            child: const Text('모두 넘기기'),
          ),
        ],
      ),
    ];
  }

  List<Widget> _show() {
    final view = widget.model.of(widget.to);
    return [
      if (view == null)
        const Text(historyWaiting)
      else if (view.role == HistoryRole.give && view.state == HistoryState.done)
        HistoryLine(view, givenText(view), unsent: view.unsent)
      else
        HistoryTile(model: widget.model, installation: widget.to),
      const SizedBox(height: 24),
      FilledButton(onPressed: _close, child: const Text('닫기')),
    ];
  }

  @override
  Widget build(BuildContext context) => PopScope(
    onPopInvokedWithResult: (didPop, _) {
      // However the person left the question, it is not asked again.
      if (didPop && _step == _Step.asking) {
        sayHistory(context, '내 기기에서 언제든 넘길 수 있어요');
      }
    },
    child: Scaffold(
      appBar: AppBar(title: const Text('대화 기록 넘기기')),
      body: SafeArea(
        child: Align(
          alignment: Alignment.topCenter,
          child: SingleChildScrollView(
            padding: const EdgeInsets.all(24),
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: 600),
              child: ListenableBuilder(
                listenable: widget.model,
                builder: (context, _) => Column(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: _step == _Step.given ? _show() : _ask(),
                ),
              ),
            ),
          ),
        ),
      ),
    ),
  );
}

import 'record_review.dart';
import 'dart:async';
import 'package:flutter/material.dart';
import 'package:flutter/foundation.dart'
    show TargetPlatform, defaultTargetPlatform, listEquals;
import '../group/name_field.dart';
import '../group/on_top.dart';
import '../history/history_model.dart';
import '../history/history_offer_screen.dart';
import '../mailbox/first_link_screen.dart';
import '../mailbox/mailbox_model.dart';
import '../mailbox/mailbox_settings_screen.dart';
import '../push/notification_permission_screen.dart';
import '../push/notification_settings_screen.dart';
import '../message/message_model.dart' show hasConversations;
import '../push/push_model.dart';
import '../src/rust/api/account.dart' as a;
import 'account_model.dart';
import 'gone_devices_notice.dart';
import 'new_device_notice.dart';
import 'publish_status.dart';
import 'sensitive_screen.dart';
import 'invite_links.dart';
import 'screens/welcome_screen.dart';
import 'screens/pair_screen.dart';
import 'screens/devices_screen.dart';
import 'screens/recovery_words_screen.dart';
import 'screens/recovery_confirm_screen.dart';
import 'screens/recover_screen.dart';
import 'screens/invite_screen.dart';
import 'screens/contact_preview_screen.dart';
import 'screens/safety_screen.dart';

enum _Page {
  home,
  words,
  confirm,
  recover,
  invite,
  preview,
  contact,
  safety,
  notifications,
}

/// One application model; only short-lived display state belongs to this route.
class AccountRoutes extends StatefulWidget {
  const AccountRoutes({
    super.key,
    required this.model,
    required this.child,
    this.onPair,
    this.onOpenConversation,
    this.mailbox,
    this.push,
    this.history,
  });
  final AccountModel model;
  final Widget child;
  final VoidCallback? onPair;
  final ValueChanged<List<int>>? onOpenConversation;
  final MailboxModel? mailbox;
  final PushModel? push;
  final HistoryModel? history;
  @override
  State<AccountRoutes> createState() => _AccountRoutesState();
}

class _AccountRoutesState extends State<AccountRoutes>
    with WidgetsBindingObserver {
  _Page _page = _Page.home;
  a.RecoveryDisplay? _words;
  List<int>? _flow;
  Future<bool>? _confirmation;
  List<int> _positions = [];
  String? _invite;
  a.InvitePreview? _preview;
  a.ContactView? _contact;
  ({a.SafetyDisplay display, List<int> local, List<int> peer})? _safety;
  final _links = InviteLinks();
  String? _incomingInvite;
  int _ticket = 0;
  bool _working = false;
  String? _routeError;

  /// The notification question was shown in this run.
  bool _pushAsked = false;

  Route<void>? _devicesRoute;
  AccountModel get model => widget.model;
  @override
  void initState() {
    super.initState();
    model.addListener(_changed);
    widget.push?.addListener(_askPush);
    widget.mailbox?.addListener(_askHistory);
    widget.history?.addListener(_askHistory);
    WidgetsBinding.instance.addObserver(this);
    _mailboxActive();
    WidgetsBinding.instance.addPostFrameCallback((_) => _askPush());
    unawaited(
      _links.start((payload) {
        _incomingInvite = payload;
        _consumeInvite();
      }),
    );
  }

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) {
    widget.mailbox?.lifecycle(state);
    widget.push?.lifecycle(state);
    if (state == AppLifecycleState.resumed) {
      // Its answer also asks the question that may still wait.
      if (hasConversations(model.snapshot)) {
        unawaited(widget.history?.refresh());
      }
    }
    // Before a display exists there is no SensitiveScreen observer yet.
    if (state != AppLifecycleState.resumed && _page == _Page.home && _working) {
      unawaited(_cancel());
    }
    // Android and desktop only: iOS resumes the account natively, and that resume already tries (spec 4.2).
    // With a good record of mine the core only looks for contacts it waits for.
    final phase = model.snapshot?.phase;
    if (state == AppLifecycleState.resumed &&
        (phase == a.AccountPhase.active ||
            phase == a.AccountPhase.localReady ||
            phase == a.AccountPhase.publishPending ||
            phase == a.AccountPhase.pendingImport ||
            model.snapshot?.pendingPairTransactions.isNotEmpty == true) &&
        defaultTargetPlatform != TargetPlatform.iOS) {
      unawaited(model.nudgeMyRecord());
    }
  }

  void _consumeInvite() {
    if (!mounted ||
        model.busy ||
        _working ||
        ![_Page.home, _Page.invite].contains(_page) ||
        ![
          a.AccountPhase.active,
          a.AccountPhase.localReady,
          a.AccountPhase.publishPending,
          a.AccountPhase.conflict,
        ].contains(model.snapshot?.phase)) {
      return;
    }
    final payload = _incomingInvite;
    if (payload == null) return;
    _incomingInvite = null;
    final ticket = _ticket;
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (_current(ticket) && [_Page.home, _Page.invite].contains(_page)) {
        unawaited(_parse(payload));
      }
    });
    WidgetsBinding.instance.scheduleFrame();
  }

  void _mailboxActive() {
    if (model.snapshot?.phase == a.AccountPhase.active) {
      unawaited(widget.mailbox?.accountActive());
      unawaited(widget.push?.start());
    }
    if (hasConversations(model.snapshot)) unawaited(widget.history?.start());
  }

  /// The page after onboarding: the notification question while the platform
  /// has not asked yet, once per run.
  _Page _afterOnboarding() {
    if (_pushAsked || widget.push?.askDue != true) return _Page.home;
    _pushAsked = true;
    return _Page.notifications;
  }

  /// A device onboarded before the update is asked on its first run after it.
  void _askPush() {
    if (!mounted ||
        _page != _Page.home ||
        _working ||
        model.snapshot?.phase != a.AccountPhase.active) {
      return;
    }
    final page = _afterOnboarding();
    if (page != _Page.home) setState(() => _page = page);
  }

  void _changed() {
    if (!mounted) return;
    _mailboxActive();
    _askPush();
    _consumeInvite();
    setState(() {
      final safety = _safety;
      if (safety != null &&
          !listEquals(safety.local, model.snapshot?.publicPeerId)) {
        ++_ticket;
        _safety = null;
        if (_page == _Page.safety) _page = _Page.contact;
      }
      final selected = _contact;
      if (selected != null) {
        for (final contact in model.snapshot?.contacts ?? <a.ContactView>[]) {
          if (listEquals(contact.peerId, selected.peerId)) {
            _contact = contact;
            break;
          }
        }
      }
    });
  }

  bool _current(int ticket) => mounted && ticket == _ticket;
  void _drop() {
    _words = null;
    _positions = [];
    model.clearSecrets();
  }

  Future<void> _cancel() async {
    final ticket = ++_ticket;
    final flow = _flow;
    final confirmation = _confirmation;
    _flow = null;
    _confirmation = null;
    _drop();
    if (mounted) {
      setState(() {
        _page = _Page.home;
        _working = false;
      });
    }
    if (flow != null) {
      final ok = await _cancelFlow(flow, confirmation);
      if (_current(ticket) && !ok) {
        setState(
          () => _routeError = '계정 생성을 취소하지 못했어요. 현재 상태를 확인한 뒤 다시 시도해 주세요.',
        );
      }
    }
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    widget.push?.removeListener(_askPush);
    widget.mailbox?.removeListener(_askHistory);
    widget.history?.removeListener(_askHistory);
    model.removeListener(_changed);
    _links.dispose();
    _incomingInvite = null;
    ++_ticket;
    final flow = _flow;
    final confirmation = _confirmation;
    _flow = null;
    _confirmation = null;
    _drop();
    if (flow != null) unawaited(_cancelFlow(flow, confirmation));
    super.dispose();
  }

  Future<bool> _cancelFlow(List<int> flow, Future<bool>? confirmation) =>
      confirmation == null
      ? model.cancelCreate(flow)
      : model.cancelAbandonedCreate(flow, afterConfirmation: confirmation);

  Future<void> _begin() async {
    if (_working || model.busy) return;
    final ticket = ++_ticket;
    setState(() {
      _working = true;
      _routeError = null;
    });
    final display = await model.beginCreate();
    if (!_current(ticket)) return;
    setState(() {
      _working = false;
      if (display != null) {
        _words = display;
        _flow = List.of(display.flow);
        _positions = List.of(display.positions);
        _page = _Page.words;
      }
    });
  }

  void _confirmPage() {
    setState(() {
      _words = null;
      model.clearSecrets();
      _page = _Page.confirm;
    });
  }

  Future<void> _confirm(List<String> answers) async {
    final flow = _flow;
    if (flow == null || _working || model.busy) return;
    final ticket = _ticket;
    _working = true;
    final confirmation = model.confirmCreate(flow, answers);
    _confirmation = confirmation;
    final ok = await confirmation;
    if (identical(_confirmation, confirmation)) _confirmation = null;
    if (!_current(ticket)) return;
    setState(() {
      _working = false;
      if (ok) {
        _flow = null;
        _drop();
        _page = _afterOnboarding();
      }
    });
  }

  Future<void> _recover(String words) async {
    if (_working || model.busy) return;
    final ticket = _ticket;
    _working = true;
    final ok = await model.recover(words, true);
    if (!_current(ticket)) return;
    setState(() {
      _working = false;
      if (ok) _page = _afterOnboarding();
    });
  }

  Future<void> _parse(String input) async {
    final ticket = _ticket;
    final preview = await model.parseInvite(
      input,
      BigInt.from(DateTime.now().millisecondsSinceEpoch ~/ 1000),
    );
    if (_current(ticket) && preview != null) {
      setState(() {
        _invite = input;
        _preview = preview;
        _page = _Page.preview;
      });
    }
  }

  Future<void> _add(String name, String? myName) async {
    final input = _invite;
    if (input == null) return;
    final ticket = _ticket;
    final contact = await model.acceptInvite(input, name, myName);
    if (_current(ticket) && contact != null) {
      setState(() {
        _contact = null;
        _preview = null;
        _invite = null;
        _page = _Page.home;
      });
    }
  }

  Future<void> _showSafety() async {
    final local = model.snapshot?.publicPeerId;
    final peer = _contact?.peerId;
    if (local == null || peer == null) return;
    final ticket = _ticket;
    final requestLocal = List<int>.of(local);
    final requestPeer = List<int>.of(peer);
    final display = await model.safetyDisplay(requestLocal, requestPeer);
    if (_current(ticket) &&
        display != null &&
        listEquals(requestLocal, model.snapshot?.publicPeerId) &&
        listEquals(requestPeer, _contact?.peerId)) {
      setState(() {
        _safety = (display: display, local: requestLocal, peer: requestPeer);
        _page = _Page.safety;
      });
    }
  }

  Future<void> _verify() async {
    final safety = _safety;
    if (safety == null ||
        !listEquals(safety.local, model.snapshot?.publicPeerId) ||
        !listEquals(safety.peer, _contact?.peerId)) {
      return;
    }
    final ticket = _ticket;
    final ok = await model.confirmSafety(safety.peer, safety.display.digest);
    if (_current(ticket) && ok) {
      setState(() {
        _safety = null;
        _page = _Page.home;
      });
    }
  }

  Future<void> _rename() async {
    final contact = _contact!;
    final ticket = _ticket;
    final name = await showDialog<String>(
      context: context,
      builder: (_) => _RenameDialog(alias: contact.alias),
    );
    if (name == null || !_current(ticket)) return;
    await model.renameContact(List<int>.of(contact.peerId), name);
  }

  Future<void> _delete() async {
    final peer = List<int>.of(_contact!.peerId);
    final ticket = _ticket;
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (context) => AlertDialog(
        title: const Text('이 연락처를 삭제할까요?'),
        content: const Text(
          '대화 기록은 이 기기에 남아요. 아직 보내지 못한 메시지는 전송 취소돼요. '
          '상대는 전에 받은 내 초대로 다시 추가되지 않아요. 내 다른 기기의 연락처는 그대로예요.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context, false),
            child: const Text('유지'),
          ),
          FilledButton(
            onPressed: () => Navigator.pop(context, true),
            child: const Text('연락처 삭제'),
          ),
        ],
      ),
    );
    if (confirmed != true || !_current(ticket)) return;
    if (await model.deleteContact(peer) && _current(ticket)) {
      _contact = null;
      _go(_Page.home);
    }
  }

  void _go(_Page page) {
    ++_ticket;
    setState(() {
      _page = page;
      _routeError = null;
    });
  }

  void _pair([a.PairResumeView? resume]) => Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (_) => PairScreen(
        model: model,
        resume: resume,
        onLinkedAsNew: widget.history?.linkedAsNew,
        // The page below asks when this one has closed.
        onLinkedTo: widget.history?.questions.linked,
      ),
    ),
  );

  /// The question about the history belongs to "내 기기" and to this home, and covers nothing else.
  /// On Windows [FirstLinkScreen] goes first. The notification question is a page of this route: a
  /// question from "내 기기" comes before it, and else this one waits for it.
  bool _mayAskHistory() =>
      mounted &&
      widget.mailbox?.firstLinkDone != false &&
      (_devicesRoute?.isCurrent == true ||
          isOnTop(context) && _page == _Page.home);

  void _askHistory() {
    final history = widget.history;
    if (history == null) return;
    unawaited(
      history.questions.ask(
        mayAsk: _mayAskHistory,
        open: (device, summary) => Navigator.of(context).push(
          MaterialPageRoute<void>(
            builder: (_) => HistoryOfferScreen(
              model: history,
              to: device,
              summary: summary,
            ),
          ),
        ),
      ),
    );
  }

  void _devices() => Navigator.of(context).push(
    _devicesRoute = MaterialPageRoute<void>(
      builder: (_) => DevicesScreen(
        model: model,
        onPair: _pair,
        history: widget.history,
        onTop: _askHistory,
      ),
    ),
  );
  void _mailboxSettings(MailboxModel mailbox) => Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (_) => MailboxSettingsScreen(model: mailbox),
    ),
  );
  void _pushSettings(PushModel push) => Navigator.of(context).push(
    MaterialPageRoute<void>(
      builder: (_) => NotificationSettingsScreen(model: push),
    ),
  );
  Widget _contactDetail() {
    final selectedPeer = List<int>.of(_contact!.peerId);
    final remote = model.snapshot?.remoteRecords
        .where((r) => listEquals(r.peer, selectedPeer))
        .firstOrNull;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text(
          contactName(_contact!.alias),
          style: Theme.of(context).textTheme.headlineSmall,
        ),
        Text(_contact!.verified ? '안전번호 확인됨' : '안전번호 미확인'),
        if (_contact!.introducing) const Text('상대에게 연락처 추가를 알리는 중이에요.'),
        if (_contact!.newDevice)
          NewDeviceNotice(model: model, peer: selectedPeer),
        if (remote?.cached == true)
          const Text('저장된 기기 목록으로 인증했어요. 최신 공개 목록은 확인하지 못했어요.'),
        if (remote?.conflict case final a.RecordView conflict)
          if (remote?.conflictHash case final List<int> hash)
            RecordReview(
              record: conflict,
              hash: hash,
              enabled: !model.busy,
              generationChanged: !listEquals(
                conflict.generation,
                remote?.acceptedGeneration,
              ),
              deviceReturns: remote?.conflictReturns ?? false,
              onConfirm: (displayedHash) =>
                  model.confirmRemoteRecord(selectedPeer, displayedHash),
            ),
        if (_contact!.deviceUnverified) const Text('기기 목록을 확인하지 못했어요'),
        if (!_contact!.deviceUnverified) const Text('현재 기기 인증됨'),
        if (widget.onOpenConversation != null)
          FilledButton(
            onPressed: model.busy
                ? null
                : () => widget.onOpenConversation!(selectedPeer),
            child: const Text('대화 시작'),
          ),
        FilledButton(
          onPressed: model.busy
              ? null
              : () => model.connectAccount(List<int>.of(_contact!.peerId)),
          child: const Text('현재 기기 인증'),
        ),
        FilledButton(
          onPressed: model.busy ? null : _showSafety,
          child: const Text('안전번호 확인'),
        ),
        TextButton(
          onPressed: model.busy ? null : _rename,
          child: const Text('이름 바꾸기'),
        ),
        TextButton(
          onPressed: model.busy ? null : _delete,
          child: const Text('연락처 삭제'),
        ),
      ],
    );
  }

  Widget _contacts(a.AccountView view) => Column(
    crossAxisAlignment: CrossAxisAlignment.stretch,
    children: [
      GoneDevicesNotice(model: model, onDevices: _devices),
      TextButton(onPressed: _devices, child: const Text('내 기기')),
      if (widget.mailbox case final MailboxModel mailbox)
        TextButton(
          onPressed: () => _mailboxSettings(mailbox),
          child: const Text('메일박스'),
        ),
      if (widget.push case final PushModel push when PushModel.supported)
        TextButton(
          onPressed: () => _pushSettings(push),
          child: const Text('알림'),
        ),
      Text('연락처', style: Theme.of(context).textTheme.headlineMedium),
      const SizedBox(height: 16),
      if (view.publication.leftOut)
        const Text('이 기기는 계정에서 해제됐어요. 내 기기에서 다시 연결해 주세요.')
      else if (view.publication.progress case final a.PublishProgress progress)
        PublishStatus(
          progress: progress,
          onRetry: model.busy ? null : () => unawaited(model.refreshMyRecord()),
        )
      else if (view.phase == a.AccountPhase.publishPending ||
          view.phase == a.AccountPhase.localReady)
        const Text('공개 목록 반영을 기다리고 있어요.'),
      if (view.phase == a.AccountPhase.conflict && !view.publication.leftOut)
        const Text('다른 기기에서 목록이 바뀌었어요. 현재 목록을 확인해 주세요.'),
      if (view.contacts.isEmpty)
        const Padding(
          padding: EdgeInsets.symmetric(vertical: 24),
          child: Text('아직 연락처가 없어요. 초대를 확인하고 직접 추가해 주세요.'),
        ),
      for (final contact in view.contacts)
        ListTile(
          title: Text(contactName(contact.alias)),
          subtitle: Text(contact.verified ? '안전번호 확인됨' : '안전번호 미확인'),
          onTap: () {
            ++_ticket;
            setState(() {
              _contact = contact;
              _safety = null;
              _page = _Page.contact;
            });
          },
        ),
      FilledButton(
        onPressed: () => _go(_Page.invite),
        child: const Text('초대 붙여넣기'),
      ),
      TextButton(
        onPressed: () => Navigator.of(
          context,
        ).push(MaterialPageRoute<void>(builder: (_) => widget.child)),
        child: const Text('대화 및 네트워크 진단'),
      ),
    ],
  );
  Widget _bounded(Widget child) => Align(
    alignment: Alignment.topCenter,
    child: SingleChildScrollView(
      padding: const EdgeInsets.all(24),
      child: ConstrainedBox(
        constraints: const BoxConstraints(maxWidth: 600),
        child: FocusTraversalGroup(
          policy: ReadingOrderTraversalPolicy(),
          child: Column(
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              child,
              if (_routeError ?? model.error case final String error) ...[
                const SizedBox(height: 16),
                Semantics(liveRegion: true, child: Text(error)),
              ],
            ],
          ),
        ),
      ),
    ),
  );
  @override
  Widget build(BuildContext context) {
    // This home may be what a waiting question waits for.
    if (ModalRoute.isCurrentOf(context) == true &&
        widget.history?.questions.isEmpty == false) {
      WidgetsBinding.instance.addPostFrameCallback((_) => _askHistory());
    }
    final view = model.snapshot;
    final unconfigured =
        view == null ||
        view.phase == a.AccountPhase.unconfigured ||
        view.phase == a.AccountPhase.candidate;
    final busy = _working || model.busy;
    final content = switch (_page) {
      _Page.words => RecoveryWordsScreen(
        words: _words?.words ?? [],
        onContinue: _confirmPage,
      ),
      _Page.confirm => RecoveryConfirmScreen(
        positions: _positions,
        busy: busy,
        onConfirm: _confirm,
      ),
      _Page.recover => RecoverScreen(busy: busy, onRecover: _recover),
      _Page.invite => InviteScreen(
        busy: busy,
        onParse: _parse,
        onCreate: model.createInvite,
      ),
      _Page.preview => ContactPreviewScreen(
        preview: _preview!,
        busy: busy,
        onAdd: _add,
      ),
      _Page.contact => _contactDetail(),
      _Page.safety => SafetyScreen(
        display: _safety!.display,
        busy: busy,
        onConfirm: _verify,
      ),
      _Page.notifications => NotificationPermissionScreen(
        model: widget.push!,
        onDone: () {
          if (mounted && _page == _Page.notifications) _go(_Page.home);
        },
      ),
      _Page.home =>
        unconfigured || view.phase == a.AccountPhase.pendingImport
            ? Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  if (view?.pendingPairTransactions.isNotEmpty == true) ...[
                    Text(
                      view != null &&
                              pendingImportStored(view) &&
                              view.publication.state !=
                                  a.PublicationState.conflict
                          ? '이 기기를 연결하고 있어요. 공개 목록에 이 기기가 올라오면 저절로 끝나요. 오래 걸리면 내 기기에서 연결을 재개하거나 버릴 수 있어요.'
                          : '중단된 기기 연결이 있어요. 새 QR로 재개하거나 로컬 연결을 버릴 수 있어요.',
                    ),
                    TextButton(onPressed: _devices, child: const Text('내 기기')),
                  ] else ...[
                    WelcomeScreen(
                      busy: busy,
                      onCreate: _begin,
                      onRecover: () => _go(_Page.recover),
                      onPair: widget.onPair ?? _pair,
                    ),
                    if (view?.phase == a.AccountPhase.candidate)
                      TextButton(
                        onPressed: _devices,
                        child: const Text('내 기기'),
                      ),
                  ],
                ],
              )
            : _contacts(view),
    };
    final sensitive = [
      _Page.words,
      _Page.confirm,
      _Page.recover,
    ].contains(_page);
    final body = _bounded(content);
    final page = PopScope(
      canPop: _page == _Page.home,
      onPopInvokedWithResult: (didPop, result) {
        if (!didPop) unawaited(_cancel());
      },
      child: Scaffold(
        appBar: AppBar(
          title: const Text('ChatProject'),
          leading: _page == _Page.home
              ? null
              : IconButton(
                  tooltip: '취소',
                  onPressed: _cancel,
                  icon: const Icon(Icons.arrow_back),
                ),
          actions: [
            if (_page != _Page.home)
              TextButton(onPressed: _cancel, child: const Text('취소')),
          ],
        ),
        body: SafeArea(
          child: sensitive
              ? SensitiveScreen(
                  key: const ValueKey('account-sensitive'),
                  onHidden: () => unawaited(_cancel()),
                  onProtectionFailure: () {
                    unawaited(_cancel());
                    if (mounted) {
                      setState(
                        () =>
                            _routeError = '민감한 화면을 보호할 수 없어요. 잠시 뒤 다시 시도해 주세요.',
                      );
                    }
                  },
                  child: body,
                )
              : LayoutBuilder(
                  builder: (context, constraints) {
                    if (!unconfigured &&
                        constraints.maxWidth >= 900 &&
                        [_Page.contact, _Page.safety].contains(_page)) {
                      return Row(
                        crossAxisAlignment: CrossAxisAlignment.start,
                        children: [
                          Expanded(child: _bounded(_contacts(view))),
                          const VerticalDivider(),
                          Expanded(child: body),
                        ],
                      );
                    }
                    return body;
                  },
                ),
        ),
      ),
    );
    final mailbox = widget.mailbox;
    return mailbox == null ? page : FirstLinkGate(model: mailbox, child: page);
  }
}

class _RenameDialog extends StatefulWidget {
  const _RenameDialog({required this.alias});
  final String alias;
  @override
  State<_RenameDialog> createState() => _RenameDialogState();
}

class _RenameDialogState extends State<_RenameDialog> {
  late final _name = TextEditingController(text: widget.alias);
  @override
  void dispose() {
    _name.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => ListenableBuilder(
    listenable: _name,
    builder: (context, _) {
      final name = nameOf(_name, nameBytes);
      return AlertDialog(
        scrollable: true,
        title: const Text('이름 바꾸기'),
        content: NameField(
          controller: _name,
          label: '내가 부를 이름',
          maxBytes: nameBytes,
          helper: '상대에게는 알리지 않아요. 내 다른 기기에서도 이 이름으로 보여요.',
          autofocus: true,
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('돌아가기'),
          ),
          FilledButton(
            onPressed: name == null ? null : () => Navigator.pop(context, name),
            child: const Text('바꾸기'),
          ),
        ],
      );
    },
  );
}

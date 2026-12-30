import 'dart:async';

import 'package:flutter/foundation.dart' show listEquals;
import 'package:flutter/material.dart';

import 'bootstrap.dart';
import 'account/account_model.dart';
import 'account/account_routes.dart';
import 'account/invite_links.dart';
import 'core_client.dart';
import 'group/group_client.dart';
import 'group/group_model.dart';
import 'group/group_screen.dart';
import 'group/new_group_screen.dart';
import 'history/history_client.dart';
import 'history/history_model.dart';
import 'home/home_screen.dart';
import 'mailbox/mailbox_client.dart';
import 'mailbox/mailbox_model.dart';
import 'mailbox/mailbox_platform.dart';
import 'mailbox/notifier.dart';
import 'message/message_client.dart';
import 'message/message_model.dart';
import 'message/room.dart';
import 'message/screens/conversation_screen.dart';
import 'message/unsent.dart';
import 'network/network_client.dart';
import 'push/push_client.dart';
import 'push/push_model.dart';
import 'push/push_platform.dart';
import 'src/rust/api/account.dart' show AccountPhase;
import 'src/rust/frb_generated.dart';
import 'theme/app_theme.dart';

Future<void> main(List<String> arguments) async {
  WidgetsFlutterBinding.ensureInitialized();
  for (final argument in arguments) {
    if (InviteLinks.isPublicInvite(argument)) InviteLinks.initial = argument;
  }
  runApp(
    await bootstrap(
      arguments.where((value) => !value.startsWith('chatproject:')).toList(),
      initializeRust: RustLib.init,
      createClient: (dataDir) => FrbCoreClient(dataDir: dataDir),
    ),
  );
}

class ChatApp extends StatefulWidget {
  const ChatApp({
    super.key,
    required this.core,
    this.network,
    this.account,
    this.messages,
    this.groups,
    this.history,
    this.mailbox,
    this.mailboxPlatform = const ChannelMailboxPlatform(),
    this.push,
    this.pushHost = const ChannelPushHost(),
    this.pushUrl,
    this.ownsAutostart = true,
  });

  final CoreClient core;
  final AccountModel? account;
  final MessageClient? messages;
  final GroupClient? groups;
  final HistoryClient? history;
  final MailboxClient? mailbox;
  final MailboxPlatform mailboxPlatform;
  final NetworkClient? network;
  final PushClient? push;
  final PushHost pushHost;

  /// Debug `--push-url`.
  final String? pushUrl;

  /// False with `--data-dir`: the login entry of Windows starts the app without it, so it belongs
  /// to another account.
  final bool ownsAutostart;

  @override
  State<ChatApp> createState() => _ChatAppState();
}

class _ChatAppState extends State<ChatApp> {
  /// The conversations that are open, the one on top last. No room is in here twice.
  final _rooms = <_OpenRoom>[];
  final _unsent = UnsentTexts();
  final _navigator = GlobalKey<NavigatorState>();
  MailboxModel? _mailbox;
  Notifier? _notifier;
  PushModel? _push;
  HistoryModel? _history;

  @override
  void initState() {
    super.initState();
    final account = widget.account;
    if (account == null) return;
    account.addListener(_accountChanged);
    _accountChanged();
    if (account.snapshot?.phase == AccountPhase.unconfigured) _forgetAccount();
    if (widget.history case final HistoryClient history) {
      _history = HistoryModel(history);
    }
    if (widget.push case final PushClient push) {
      _push = PushModel(push, widget.pushHost, proxyUrl: widget.pushUrl)
        ..onOpen = (conversation) =>
            unawaited(_openNotification(conversationId: conversation));
    }
    final client = widget.mailbox;
    if (client == null) return;
    final platform = widget.mailboxPlatform;
    final mailbox = _mailbox = MailboxModel(client, platform);
    final messages = widget.messages;
    // Android's notifications are Kotlin's, with or without Flutter (M7 spec
    // 5.5); posting from Dart too would alert twice.
    if (messages != null && !MailboxModel.android) {
      _notifier = Notifier(
        events: messages.events(),
        platform: platform,
        aliasOf: (peer) => account.snapshot?.contacts
            .where((c) => listEquals(c.peerId, peer))
            .firstOrNull
            ?.alias,
      );
    }
    platform.listen(
      onExitRequested: mailbox.exit,
      onOpenConversation: (id) => unawaited(_openNotification(platformId: id)),
    );
  }

  /// There is no account, so what the platform keeps is of one that was erased, maybe by a push
  /// while this app was closed.
  void _forgetAccount() {
    unawaited(widget.mailboxPlatform.setMailbox(false));
    if (widget.ownsAutostart) {
      unawaited(widget.mailboxPlatform.setAutostart(false));
    }
    unawaited(widget.pushHost.clearNotifications());
    unawaited(widget.pushHost.setOpenConversation(null));
    unawaited(_forgetPush());
  }

  /// An erase reaches only the folder that it knew, and the extension may have run meanwhile.
  Future<void> _forgetPush() async {
    try {
      final folder = await widget.pushHost.appGroupDir();
      if (folder != null) await widget.push?.forget(folder);
    } catch (error) {
      debugPrint(
        'ChatProject push folder cleanup failed: ${error.runtimeType}',
      );
    }
  }

  void _accountChanged() => _unsent.accountChanged(widget.account!.snapshot);

  @override
  void dispose() {
    widget.account?.removeListener(_accountChanged);
    unawaited(_notifier?.dispose());
    _mailbox?.dispose();
    _push?.dispose();
    _history?.dispose();
    super.dispose();
  }

  Future<void> _openNotification({
    List<int>? conversationId,
    int? platformId,
  }) async {
    final messages = widget.messages;
    if (messages == null) return;
    final room = await conversationRoom(
      messages,
      conversationId: conversationId,
      platformId: platformId,
      notifier: _notifier,
    );
    final context = _navigator.currentContext;
    if (room != null && context != null && context.mounted) {
      await _open(context, room);
    }
  }

  /// Opens a conversation on top of what is there, or goes back to it if it is open. With `replace`
  /// it takes the place of the screen of `context`, which has to be on top.
  Future<void> _open(
    BuildContext context,
    Room room, {
    bool replace = false,
  }) async {
    final account = widget.account;
    final messages = widget.messages;
    final groups = widget.groups;
    if (account == null || messages == null) return;
    if (room is GroupRoom && groups == null) return;
    final navigator = Navigator.of(context);
    for (final open in _rooms) {
      if (open.room == room) {
        navigator.popUntil((route) => route == open.route);
        return;
      }
    }
    late final _OpenRoom open;
    open = _OpenRoom(
      room,
      MaterialPageRoute<void>(
        builder: (context) => _ConversationRoute(
          account: account,
          messages: messages,
          groups: groups,
          unsent: _unsent,
          room: room,
          onShown: (conversation) {
            open.shown = conversation;
            _roomsChanged();
          },
          onOpenGroup: (group) => unawaited(_open(context, GroupRoom(group))),
        ),
      ),
    );
    _rooms.add(open);
    _roomsChanged();
    await (replace
        ? navigator.pushReplacement(open.route)
        : navigator.push(open.route));
    _rooms.remove(open);
    _roomsChanged();
  }

  /// Only the conversation on top is quiet.
  void _roomsChanged() {
    final top = _rooms.lastOrNull;
    _notifier?.openRoom = top?.room;
    _push?.conversationShown(top?.shown);
  }

  void _newGroup(BuildContext context, GroupClient groups) => unawaited(
    Navigator.of(context).push(
      MaterialPageRoute<void>(
        builder: (context) => NewGroupScreen(
          groups: groups,
          account: widget.account!,
          onCreated: (group) =>
              unawaited(_open(context, GroupRoom(group), replace: true)),
        ),
      ),
    ),
  );

  @override
  Widget build(BuildContext context) {
    return MaterialApp(
      navigatorKey: _navigator,
      title: 'ChatProject',
      theme: buildAppTheme(),
      home: Builder(
        builder: (context) {
          final home = HomeScreen(
            core: widget.core,
            network: widget.network,
            account: widget.account,
            messages: widget.messages,
            groups: widget.groups,
            history: _history,
            onOpenConversation: (peer) => _open(context, PersonRoom(peer)),
            onOpenGroup: (group) => _open(context, GroupRoom(group)),
            onNewGroup: switch (widget.groups) {
              final groups? when widget.account != null => () => _newGroup(
                context,
                groups,
              ),
              _ => null,
            },
          );
          return widget.account == null
              ? home
              : AccountRoutes(
                  model: widget.account!,
                  mailbox: _mailbox,
                  push: _push,
                  history: _history,
                  onOpenConversation: widget.messages == null
                      ? null
                      : (peer) => _open(context, PersonRoom(peer)),
                  child: home,
                );
        },
      ),
    );
  }
}

class _OpenRoom {
  _OpenRoom(this.room, this.route);
  final Room room;
  final Route<void> route;

  /// The id of the conversation, once it is known.
  List<int>? shown;
}

/// One active room owns a disposable projection, borrowing the opened account
/// and the core's cached message client/event broadcast. No core/account close.
class _ConversationRoute extends StatefulWidget {
  const _ConversationRoute({
    required this.account,
    required this.messages,
    required this.groups,
    required this.unsent,
    required this.room,
    required this.onOpenGroup,
    required this.onShown,
  });
  final AccountModel account;
  final MessageClient messages;

  /// Never null for a group.
  final GroupClient? groups;
  final UnsentTexts unsent;
  final Room room;
  final ValueChanged<List<int>> onOpenGroup;

  /// The id of the conversation, once it is known.
  final ValueChanged<List<int>> onShown;
  @override
  State<_ConversationRoute> createState() => _ConversationRouteState();
}

class _ConversationRouteState extends State<_ConversationRoute> {
  late final _model = MessageModel(
    widget.messages,
    account: widget.account,
    groups: widget.groups,
    unsent: widget.unsent,
  );
  GroupModel? _group;
  List<int>? _shown;

  @override
  void initState() {
    super.initState();
    _model.addListener(_conversationChanged);
    if (widget.room case GroupRoom(:final group)) {
      _group = GroupModel(
        widget.groups!,
        account: widget.account,
        group: group,
      );
    }
  }

  void _conversationChanged() {
    final id = _model.currentConversation?.id;
    if (id == null || listEquals(id, _shown)) return;
    widget.onShown(_shown = List.of(id));
  }

  @override
  Widget build(BuildContext context) => switch (widget.room) {
    PersonRoom(:final peer) => ConversationScreen(
      model: _model,
      peer: peer,
      onOpenGroup: widget.onOpenGroup,
    ),
    GroupRoom() => GroupScreen(messages: _model, group: _group!),
  };

  @override
  void dispose() {
    _model.removeListener(_conversationChanged);
    _model.dispose();
    _group?.dispose();
    super.dispose();
  }
}

// GENERATED CODE - DO NOT MODIFY BY HAND
// coverage:ignore-file
// ignore_for_file: type=lint
// ignore_for_file: unused_element, deprecated_member_use, deprecated_member_use_from_same_package, use_function_type_syntax_for_parameters, unnecessary_const, avoid_init_to_null, invalid_override_different_default_values_named, prefer_expression_function_bodies, annotate_overrides, invalid_annotation_target, unnecessary_question_mark

part of 'chat.dart';

// **************************************************************************
// FreezedGenerator
// **************************************************************************

T _$identity<T>(T value) => value;

/// @nodoc
mixin _$ChatEvent {
  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType && other is ChatEvent);
  }

  @override
  int get hashCode => runtimeType.hashCode;

  @override
  String toString() {
    return 'ChatEvent()';
  }
}

/// @nodoc
class $ChatEventCopyWith<$Res> {
  $ChatEventCopyWith(ChatEvent _, $Res Function(ChatEvent) __);
}

/// Adds pattern-matching-related methods to [ChatEvent].
extension ChatEventPatterns on ChatEvent {
  /// A variant of `map` that fallback to returning `orElse`.
  ///
  /// It is equivalent to doing:
  /// ```dart
  /// switch (sealedClass) {
  ///   case final Subclass value:
  ///     return ...;
  ///   case _:
  ///     return orElse();
  /// }
  /// ```

  @optionalTypeArgs
  TResult maybeMap<TResult extends Object?>({
    TResult Function(ChatEvent_MessagesChanged value)? messagesChanged,
    TResult Function(ChatEvent_MessageStateChanged value)? messageStateChanged,
    TResult Function(ChatEvent_AccountChanged value)? accountChanged,
    TResult Function(ChatEvent_AccountAuthChanged value)? accountAuthChanged,
    TResult Function(ChatEvent_AccountCacheUsed value)? accountCacheUsed,
    TResult Function(ChatEvent_ConnectionState value)? connectionState,
    TResult Function(ChatEvent_Error value)? error,
    TResult Function(ChatEvent_NetworkChanged value)? networkChanged,
    TResult Function(ChatEvent_PeerChanged value)? peerChanged,
    TResult Function(ChatEvent_ProbeTextReceived value)? probeTextReceived,
    TResult Function(ChatEvent_Notify value)? notify,
    TResult Function(ChatEvent_ContactIntroduced value)? contactIntroduced,
    TResult Function(ChatEvent_HistoryChanged value)? historyChanged,
    required TResult orElse(),
  }) {
    final _that = this;
    switch (_that) {
      case ChatEvent_MessagesChanged() when messagesChanged != null:
        return messagesChanged(_that);
      case ChatEvent_MessageStateChanged() when messageStateChanged != null:
        return messageStateChanged(_that);
      case ChatEvent_AccountChanged() when accountChanged != null:
        return accountChanged(_that);
      case ChatEvent_AccountAuthChanged() when accountAuthChanged != null:
        return accountAuthChanged(_that);
      case ChatEvent_AccountCacheUsed() when accountCacheUsed != null:
        return accountCacheUsed(_that);
      case ChatEvent_ConnectionState() when connectionState != null:
        return connectionState(_that);
      case ChatEvent_Error() when error != null:
        return error(_that);
      case ChatEvent_NetworkChanged() when networkChanged != null:
        return networkChanged(_that);
      case ChatEvent_PeerChanged() when peerChanged != null:
        return peerChanged(_that);
      case ChatEvent_ProbeTextReceived() when probeTextReceived != null:
        return probeTextReceived(_that);
      case ChatEvent_Notify() when notify != null:
        return notify(_that);
      case ChatEvent_ContactIntroduced() when contactIntroduced != null:
        return contactIntroduced(_that);
      case ChatEvent_HistoryChanged() when historyChanged != null:
        return historyChanged(_that);
      case _:
        return orElse();
    }
  }

  /// A `switch`-like method, using callbacks.
  ///
  /// Callbacks receives the raw object, upcasted.
  /// It is equivalent to doing:
  /// ```dart
  /// switch (sealedClass) {
  ///   case final Subclass value:
  ///     return ...;
  ///   case final Subclass2 value:
  ///     return ...;
  /// }
  /// ```

  @optionalTypeArgs
  TResult map<TResult extends Object?>({
    required TResult Function(ChatEvent_MessagesChanged value) messagesChanged,
    required TResult Function(ChatEvent_MessageStateChanged value)
    messageStateChanged,
    required TResult Function(ChatEvent_AccountChanged value) accountChanged,
    required TResult Function(ChatEvent_AccountAuthChanged value)
    accountAuthChanged,
    required TResult Function(ChatEvent_AccountCacheUsed value)
    accountCacheUsed,
    required TResult Function(ChatEvent_ConnectionState value) connectionState,
    required TResult Function(ChatEvent_Error value) error,
    required TResult Function(ChatEvent_NetworkChanged value) networkChanged,
    required TResult Function(ChatEvent_PeerChanged value) peerChanged,
    required TResult Function(ChatEvent_ProbeTextReceived value)
    probeTextReceived,
    required TResult Function(ChatEvent_Notify value) notify,
    required TResult Function(ChatEvent_ContactIntroduced value)
    contactIntroduced,
    required TResult Function(ChatEvent_HistoryChanged value) historyChanged,
  }) {
    final _that = this;
    switch (_that) {
      case ChatEvent_MessagesChanged():
        return messagesChanged(_that);
      case ChatEvent_MessageStateChanged():
        return messageStateChanged(_that);
      case ChatEvent_AccountChanged():
        return accountChanged(_that);
      case ChatEvent_AccountAuthChanged():
        return accountAuthChanged(_that);
      case ChatEvent_AccountCacheUsed():
        return accountCacheUsed(_that);
      case ChatEvent_ConnectionState():
        return connectionState(_that);
      case ChatEvent_Error():
        return error(_that);
      case ChatEvent_NetworkChanged():
        return networkChanged(_that);
      case ChatEvent_PeerChanged():
        return peerChanged(_that);
      case ChatEvent_ProbeTextReceived():
        return probeTextReceived(_that);
      case ChatEvent_Notify():
        return notify(_that);
      case ChatEvent_ContactIntroduced():
        return contactIntroduced(_that);
      case ChatEvent_HistoryChanged():
        return historyChanged(_that);
    }
  }

  /// A variant of `map` that fallback to returning `null`.
  ///
  /// It is equivalent to doing:
  /// ```dart
  /// switch (sealedClass) {
  ///   case final Subclass value:
  ///     return ...;
  ///   case _:
  ///     return null;
  /// }
  /// ```

  @optionalTypeArgs
  TResult? mapOrNull<TResult extends Object?>({
    TResult? Function(ChatEvent_MessagesChanged value)? messagesChanged,
    TResult? Function(ChatEvent_MessageStateChanged value)? messageStateChanged,
    TResult? Function(ChatEvent_AccountChanged value)? accountChanged,
    TResult? Function(ChatEvent_AccountAuthChanged value)? accountAuthChanged,
    TResult? Function(ChatEvent_AccountCacheUsed value)? accountCacheUsed,
    TResult? Function(ChatEvent_ConnectionState value)? connectionState,
    TResult? Function(ChatEvent_Error value)? error,
    TResult? Function(ChatEvent_NetworkChanged value)? networkChanged,
    TResult? Function(ChatEvent_PeerChanged value)? peerChanged,
    TResult? Function(ChatEvent_ProbeTextReceived value)? probeTextReceived,
    TResult? Function(ChatEvent_Notify value)? notify,
    TResult? Function(ChatEvent_ContactIntroduced value)? contactIntroduced,
    TResult? Function(ChatEvent_HistoryChanged value)? historyChanged,
  }) {
    final _that = this;
    switch (_that) {
      case ChatEvent_MessagesChanged() when messagesChanged != null:
        return messagesChanged(_that);
      case ChatEvent_MessageStateChanged() when messageStateChanged != null:
        return messageStateChanged(_that);
      case ChatEvent_AccountChanged() when accountChanged != null:
        return accountChanged(_that);
      case ChatEvent_AccountAuthChanged() when accountAuthChanged != null:
        return accountAuthChanged(_that);
      case ChatEvent_AccountCacheUsed() when accountCacheUsed != null:
        return accountCacheUsed(_that);
      case ChatEvent_ConnectionState() when connectionState != null:
        return connectionState(_that);
      case ChatEvent_Error() when error != null:
        return error(_that);
      case ChatEvent_NetworkChanged() when networkChanged != null:
        return networkChanged(_that);
      case ChatEvent_PeerChanged() when peerChanged != null:
        return peerChanged(_that);
      case ChatEvent_ProbeTextReceived() when probeTextReceived != null:
        return probeTextReceived(_that);
      case ChatEvent_Notify() when notify != null:
        return notify(_that);
      case ChatEvent_ContactIntroduced() when contactIntroduced != null:
        return contactIntroduced(_that);
      case ChatEvent_HistoryChanged() when historyChanged != null:
        return historyChanged(_that);
      case _:
        return null;
    }
  }

  /// A variant of `when` that fallback to an `orElse` callback.
  ///
  /// It is equivalent to doing:
  /// ```dart
  /// switch (sealedClass) {
  ///   case Subclass(:final field):
  ///     return ...;
  ///   case _:
  ///     return orElse();
  /// }
  /// ```

  @optionalTypeArgs
  TResult maybeWhen<TResult extends Object?>({
    TResult Function(BigInt revision, Uint8List conversation)? messagesChanged,
    TResult Function(
      BigInt revision,
      MessageKey key,
      DeliveryState state,
      bool cancelRequested,
    )?
    messageStateChanged,
    TResult Function(BigInt revision, AccountView view)? accountChanged,
    TResult Function(String peerId, String installationId, bool ready)?
    accountAuthChanged,
    TResult Function(String peerId)? accountCacheUsed,
    TResult Function(
      int directPeers,
      bool mailboxOk,
      bool usingQueue,
      bool hasMailbox,
    )?
    connectionState,
    TResult Function(ErrorCode code, String detail)? error,
    TResult Function(NetworkInfo info)? networkChanged,
    TResult Function(BigInt revision, PeerInfo peer)? peerChanged,
    TResult Function(String peerId, String text)? probeTextReceived,
    TResult Function(List<NotifyItem> items)? notify,
    TResult Function(Uint8List peer, Uint8List conversation, String alias)?
    contactIntroduced,
    TResult Function(List<HistoryView> views)? historyChanged,
    required TResult orElse(),
  }) {
    final _that = this;
    switch (_that) {
      case ChatEvent_MessagesChanged() when messagesChanged != null:
        return messagesChanged(_that.revision, _that.conversation);
      case ChatEvent_MessageStateChanged() when messageStateChanged != null:
        return messageStateChanged(
          _that.revision,
          _that.key,
          _that.state,
          _that.cancelRequested,
        );
      case ChatEvent_AccountChanged() when accountChanged != null:
        return accountChanged(_that.revision, _that.view);
      case ChatEvent_AccountAuthChanged() when accountAuthChanged != null:
        return accountAuthChanged(
          _that.peerId,
          _that.installationId,
          _that.ready,
        );
      case ChatEvent_AccountCacheUsed() when accountCacheUsed != null:
        return accountCacheUsed(_that.peerId);
      case ChatEvent_ConnectionState() when connectionState != null:
        return connectionState(
          _that.directPeers,
          _that.mailboxOk,
          _that.usingQueue,
          _that.hasMailbox,
        );
      case ChatEvent_Error() when error != null:
        return error(_that.code, _that.detail);
      case ChatEvent_NetworkChanged() when networkChanged != null:
        return networkChanged(_that.info);
      case ChatEvent_PeerChanged() when peerChanged != null:
        return peerChanged(_that.revision, _that.peer);
      case ChatEvent_ProbeTextReceived() when probeTextReceived != null:
        return probeTextReceived(_that.peerId, _that.text);
      case ChatEvent_Notify() when notify != null:
        return notify(_that.items);
      case ChatEvent_ContactIntroduced() when contactIntroduced != null:
        return contactIntroduced(_that.peer, _that.conversation, _that.alias);
      case ChatEvent_HistoryChanged() when historyChanged != null:
        return historyChanged(_that.views);
      case _:
        return orElse();
    }
  }

  /// A `switch`-like method, using callbacks.
  ///
  /// As opposed to `map`, this offers destructuring.
  /// It is equivalent to doing:
  /// ```dart
  /// switch (sealedClass) {
  ///   case Subclass(:final field):
  ///     return ...;
  ///   case Subclass2(:final field2):
  ///     return ...;
  /// }
  /// ```

  @optionalTypeArgs
  TResult when<TResult extends Object?>({
    required TResult Function(BigInt revision, Uint8List conversation)
    messagesChanged,
    required TResult Function(
      BigInt revision,
      MessageKey key,
      DeliveryState state,
      bool cancelRequested,
    )
    messageStateChanged,
    required TResult Function(BigInt revision, AccountView view) accountChanged,
    required TResult Function(String peerId, String installationId, bool ready)
    accountAuthChanged,
    required TResult Function(String peerId) accountCacheUsed,
    required TResult Function(
      int directPeers,
      bool mailboxOk,
      bool usingQueue,
      bool hasMailbox,
    )
    connectionState,
    required TResult Function(ErrorCode code, String detail) error,
    required TResult Function(NetworkInfo info) networkChanged,
    required TResult Function(BigInt revision, PeerInfo peer) peerChanged,
    required TResult Function(String peerId, String text) probeTextReceived,
    required TResult Function(List<NotifyItem> items) notify,
    required TResult Function(
      Uint8List peer,
      Uint8List conversation,
      String alias,
    )
    contactIntroduced,
    required TResult Function(List<HistoryView> views) historyChanged,
  }) {
    final _that = this;
    switch (_that) {
      case ChatEvent_MessagesChanged():
        return messagesChanged(_that.revision, _that.conversation);
      case ChatEvent_MessageStateChanged():
        return messageStateChanged(
          _that.revision,
          _that.key,
          _that.state,
          _that.cancelRequested,
        );
      case ChatEvent_AccountChanged():
        return accountChanged(_that.revision, _that.view);
      case ChatEvent_AccountAuthChanged():
        return accountAuthChanged(
          _that.peerId,
          _that.installationId,
          _that.ready,
        );
      case ChatEvent_AccountCacheUsed():
        return accountCacheUsed(_that.peerId);
      case ChatEvent_ConnectionState():
        return connectionState(
          _that.directPeers,
          _that.mailboxOk,
          _that.usingQueue,
          _that.hasMailbox,
        );
      case ChatEvent_Error():
        return error(_that.code, _that.detail);
      case ChatEvent_NetworkChanged():
        return networkChanged(_that.info);
      case ChatEvent_PeerChanged():
        return peerChanged(_that.revision, _that.peer);
      case ChatEvent_ProbeTextReceived():
        return probeTextReceived(_that.peerId, _that.text);
      case ChatEvent_Notify():
        return notify(_that.items);
      case ChatEvent_ContactIntroduced():
        return contactIntroduced(_that.peer, _that.conversation, _that.alias);
      case ChatEvent_HistoryChanged():
        return historyChanged(_that.views);
    }
  }

  /// A variant of `when` that fallback to returning `null`
  ///
  /// It is equivalent to doing:
  /// ```dart
  /// switch (sealedClass) {
  ///   case Subclass(:final field):
  ///     return ...;
  ///   case _:
  ///     return null;
  /// }
  /// ```

  @optionalTypeArgs
  TResult? whenOrNull<TResult extends Object?>({
    TResult? Function(BigInt revision, Uint8List conversation)? messagesChanged,
    TResult? Function(
      BigInt revision,
      MessageKey key,
      DeliveryState state,
      bool cancelRequested,
    )?
    messageStateChanged,
    TResult? Function(BigInt revision, AccountView view)? accountChanged,
    TResult? Function(String peerId, String installationId, bool ready)?
    accountAuthChanged,
    TResult? Function(String peerId)? accountCacheUsed,
    TResult? Function(
      int directPeers,
      bool mailboxOk,
      bool usingQueue,
      bool hasMailbox,
    )?
    connectionState,
    TResult? Function(ErrorCode code, String detail)? error,
    TResult? Function(NetworkInfo info)? networkChanged,
    TResult? Function(BigInt revision, PeerInfo peer)? peerChanged,
    TResult? Function(String peerId, String text)? probeTextReceived,
    TResult? Function(List<NotifyItem> items)? notify,
    TResult? Function(Uint8List peer, Uint8List conversation, String alias)?
    contactIntroduced,
    TResult? Function(List<HistoryView> views)? historyChanged,
  }) {
    final _that = this;
    switch (_that) {
      case ChatEvent_MessagesChanged() when messagesChanged != null:
        return messagesChanged(_that.revision, _that.conversation);
      case ChatEvent_MessageStateChanged() when messageStateChanged != null:
        return messageStateChanged(
          _that.revision,
          _that.key,
          _that.state,
          _that.cancelRequested,
        );
      case ChatEvent_AccountChanged() when accountChanged != null:
        return accountChanged(_that.revision, _that.view);
      case ChatEvent_AccountAuthChanged() when accountAuthChanged != null:
        return accountAuthChanged(
          _that.peerId,
          _that.installationId,
          _that.ready,
        );
      case ChatEvent_AccountCacheUsed() when accountCacheUsed != null:
        return accountCacheUsed(_that.peerId);
      case ChatEvent_ConnectionState() when connectionState != null:
        return connectionState(
          _that.directPeers,
          _that.mailboxOk,
          _that.usingQueue,
          _that.hasMailbox,
        );
      case ChatEvent_Error() when error != null:
        return error(_that.code, _that.detail);
      case ChatEvent_NetworkChanged() when networkChanged != null:
        return networkChanged(_that.info);
      case ChatEvent_PeerChanged() when peerChanged != null:
        return peerChanged(_that.revision, _that.peer);
      case ChatEvent_ProbeTextReceived() when probeTextReceived != null:
        return probeTextReceived(_that.peerId, _that.text);
      case ChatEvent_Notify() when notify != null:
        return notify(_that.items);
      case ChatEvent_ContactIntroduced() when contactIntroduced != null:
        return contactIntroduced(_that.peer, _that.conversation, _that.alias);
      case ChatEvent_HistoryChanged() when historyChanged != null:
        return historyChanged(_that.views);
      case _:
        return null;
    }
  }
}

/// @nodoc

class ChatEvent_MessagesChanged extends ChatEvent {
  const ChatEvent_MessagesChanged({
    required this.revision,
    required this.conversation,
  }) : super._();

  final BigInt revision;
  final Uint8List conversation;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_MessagesChangedCopyWith<ChatEvent_MessagesChanged> get copyWith =>
      _$ChatEvent_MessagesChangedCopyWithImpl<ChatEvent_MessagesChanged>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_MessagesChanged &&
            (identical(other.revision, revision) ||
                other.revision == revision) &&
            const DeepCollectionEquality().equals(
              other.conversation,
              conversation,
            ));
  }

  @override
  int get hashCode => Object.hash(
    runtimeType,
    revision,
    const DeepCollectionEquality().hash(conversation),
  );

  @override
  String toString() {
    return 'ChatEvent.messagesChanged(revision: $revision, conversation: $conversation)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_MessagesChangedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_MessagesChangedCopyWith(
    ChatEvent_MessagesChanged value,
    $Res Function(ChatEvent_MessagesChanged) _then,
  ) = _$ChatEvent_MessagesChangedCopyWithImpl;
  @useResult
  $Res call({BigInt revision, Uint8List conversation});
}

/// @nodoc
class _$ChatEvent_MessagesChangedCopyWithImpl<$Res>
    implements $ChatEvent_MessagesChangedCopyWith<$Res> {
  _$ChatEvent_MessagesChangedCopyWithImpl(this._self, this._then);

  final ChatEvent_MessagesChanged _self;
  final $Res Function(ChatEvent_MessagesChanged) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? revision = null, Object? conversation = null}) {
    return _then(
      ChatEvent_MessagesChanged(
        revision: null == revision
            ? _self.revision
            : revision // ignore: cast_nullable_to_non_nullable
                  as BigInt,
        conversation: null == conversation
            ? _self.conversation
            : conversation // ignore: cast_nullable_to_non_nullable
                  as Uint8List,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_MessageStateChanged extends ChatEvent {
  const ChatEvent_MessageStateChanged({
    required this.revision,
    required this.key,
    required this.state,
    required this.cancelRequested,
  }) : super._();

  final BigInt revision;
  final MessageKey key;
  final DeliveryState state;
  final bool cancelRequested;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_MessageStateChangedCopyWith<ChatEvent_MessageStateChanged>
  get copyWith =>
      _$ChatEvent_MessageStateChangedCopyWithImpl<
        ChatEvent_MessageStateChanged
      >(this, _$identity);

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_MessageStateChanged &&
            (identical(other.revision, revision) ||
                other.revision == revision) &&
            (identical(other.key, key) || other.key == key) &&
            (identical(other.state, state) || other.state == state) &&
            (identical(other.cancelRequested, cancelRequested) ||
                other.cancelRequested == cancelRequested));
  }

  @override
  int get hashCode =>
      Object.hash(runtimeType, revision, key, state, cancelRequested);

  @override
  String toString() {
    return 'ChatEvent.messageStateChanged(revision: $revision, key: $key, state: $state, cancelRequested: $cancelRequested)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_MessageStateChangedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_MessageStateChangedCopyWith(
    ChatEvent_MessageStateChanged value,
    $Res Function(ChatEvent_MessageStateChanged) _then,
  ) = _$ChatEvent_MessageStateChangedCopyWithImpl;
  @useResult
  $Res call({
    BigInt revision,
    MessageKey key,
    DeliveryState state,
    bool cancelRequested,
  });
}

/// @nodoc
class _$ChatEvent_MessageStateChangedCopyWithImpl<$Res>
    implements $ChatEvent_MessageStateChangedCopyWith<$Res> {
  _$ChatEvent_MessageStateChangedCopyWithImpl(this._self, this._then);

  final ChatEvent_MessageStateChanged _self;
  final $Res Function(ChatEvent_MessageStateChanged) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({
    Object? revision = null,
    Object? key = null,
    Object? state = null,
    Object? cancelRequested = null,
  }) {
    return _then(
      ChatEvent_MessageStateChanged(
        revision: null == revision
            ? _self.revision
            : revision // ignore: cast_nullable_to_non_nullable
                  as BigInt,
        key: null == key
            ? _self.key
            : key // ignore: cast_nullable_to_non_nullable
                  as MessageKey,
        state: null == state
            ? _self.state
            : state // ignore: cast_nullable_to_non_nullable
                  as DeliveryState,
        cancelRequested: null == cancelRequested
            ? _self.cancelRequested
            : cancelRequested // ignore: cast_nullable_to_non_nullable
                  as bool,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_AccountChanged extends ChatEvent {
  const ChatEvent_AccountChanged({required this.revision, required this.view})
    : super._();

  final BigInt revision;
  final AccountView view;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_AccountChangedCopyWith<ChatEvent_AccountChanged> get copyWith =>
      _$ChatEvent_AccountChangedCopyWithImpl<ChatEvent_AccountChanged>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_AccountChanged &&
            (identical(other.revision, revision) ||
                other.revision == revision) &&
            (identical(other.view, view) || other.view == view));
  }

  @override
  int get hashCode => Object.hash(runtimeType, revision, view);

  @override
  String toString() {
    return 'ChatEvent.accountChanged(revision: $revision, view: $view)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_AccountChangedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_AccountChangedCopyWith(
    ChatEvent_AccountChanged value,
    $Res Function(ChatEvent_AccountChanged) _then,
  ) = _$ChatEvent_AccountChangedCopyWithImpl;
  @useResult
  $Res call({BigInt revision, AccountView view});
}

/// @nodoc
class _$ChatEvent_AccountChangedCopyWithImpl<$Res>
    implements $ChatEvent_AccountChangedCopyWith<$Res> {
  _$ChatEvent_AccountChangedCopyWithImpl(this._self, this._then);

  final ChatEvent_AccountChanged _self;
  final $Res Function(ChatEvent_AccountChanged) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? revision = null, Object? view = null}) {
    return _then(
      ChatEvent_AccountChanged(
        revision: null == revision
            ? _self.revision
            : revision // ignore: cast_nullable_to_non_nullable
                  as BigInt,
        view: null == view
            ? _self.view
            : view // ignore: cast_nullable_to_non_nullable
                  as AccountView,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_AccountAuthChanged extends ChatEvent {
  const ChatEvent_AccountAuthChanged({
    required this.peerId,
    required this.installationId,
    required this.ready,
  }) : super._();

  final String peerId;
  final String installationId;
  final bool ready;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_AccountAuthChangedCopyWith<ChatEvent_AccountAuthChanged>
  get copyWith =>
      _$ChatEvent_AccountAuthChangedCopyWithImpl<ChatEvent_AccountAuthChanged>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_AccountAuthChanged &&
            (identical(other.peerId, peerId) || other.peerId == peerId) &&
            (identical(other.installationId, installationId) ||
                other.installationId == installationId) &&
            (identical(other.ready, ready) || other.ready == ready));
  }

  @override
  int get hashCode => Object.hash(runtimeType, peerId, installationId, ready);

  @override
  String toString() {
    return 'ChatEvent.accountAuthChanged(peerId: $peerId, installationId: $installationId, ready: $ready)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_AccountAuthChangedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_AccountAuthChangedCopyWith(
    ChatEvent_AccountAuthChanged value,
    $Res Function(ChatEvent_AccountAuthChanged) _then,
  ) = _$ChatEvent_AccountAuthChangedCopyWithImpl;
  @useResult
  $Res call({String peerId, String installationId, bool ready});
}

/// @nodoc
class _$ChatEvent_AccountAuthChangedCopyWithImpl<$Res>
    implements $ChatEvent_AccountAuthChangedCopyWith<$Res> {
  _$ChatEvent_AccountAuthChangedCopyWithImpl(this._self, this._then);

  final ChatEvent_AccountAuthChanged _self;
  final $Res Function(ChatEvent_AccountAuthChanged) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({
    Object? peerId = null,
    Object? installationId = null,
    Object? ready = null,
  }) {
    return _then(
      ChatEvent_AccountAuthChanged(
        peerId: null == peerId
            ? _self.peerId
            : peerId // ignore: cast_nullable_to_non_nullable
                  as String,
        installationId: null == installationId
            ? _self.installationId
            : installationId // ignore: cast_nullable_to_non_nullable
                  as String,
        ready: null == ready
            ? _self.ready
            : ready // ignore: cast_nullable_to_non_nullable
                  as bool,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_AccountCacheUsed extends ChatEvent {
  const ChatEvent_AccountCacheUsed({required this.peerId}) : super._();

  final String peerId;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_AccountCacheUsedCopyWith<ChatEvent_AccountCacheUsed>
  get copyWith =>
      _$ChatEvent_AccountCacheUsedCopyWithImpl<ChatEvent_AccountCacheUsed>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_AccountCacheUsed &&
            (identical(other.peerId, peerId) || other.peerId == peerId));
  }

  @override
  int get hashCode => Object.hash(runtimeType, peerId);

  @override
  String toString() {
    return 'ChatEvent.accountCacheUsed(peerId: $peerId)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_AccountCacheUsedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_AccountCacheUsedCopyWith(
    ChatEvent_AccountCacheUsed value,
    $Res Function(ChatEvent_AccountCacheUsed) _then,
  ) = _$ChatEvent_AccountCacheUsedCopyWithImpl;
  @useResult
  $Res call({String peerId});
}

/// @nodoc
class _$ChatEvent_AccountCacheUsedCopyWithImpl<$Res>
    implements $ChatEvent_AccountCacheUsedCopyWith<$Res> {
  _$ChatEvent_AccountCacheUsedCopyWithImpl(this._self, this._then);

  final ChatEvent_AccountCacheUsed _self;
  final $Res Function(ChatEvent_AccountCacheUsed) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? peerId = null}) {
    return _then(
      ChatEvent_AccountCacheUsed(
        peerId: null == peerId
            ? _self.peerId
            : peerId // ignore: cast_nullable_to_non_nullable
                  as String,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_ConnectionState extends ChatEvent {
  const ChatEvent_ConnectionState({
    required this.directPeers,
    required this.mailboxOk,
    required this.usingQueue,
    required this.hasMailbox,
  }) : super._();

  final int directPeers;
  final bool mailboxOk;

  /// This device uses a server queue (M8 spec 4).
  final bool usingQueue;

  /// The account has a qualified mailbox (M8 spec 5.1). The home card shows while
  /// `using_queue` and not `has_mailbox` (spec 4).
  final bool hasMailbox;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_ConnectionStateCopyWith<ChatEvent_ConnectionState> get copyWith =>
      _$ChatEvent_ConnectionStateCopyWithImpl<ChatEvent_ConnectionState>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_ConnectionState &&
            (identical(other.directPeers, directPeers) ||
                other.directPeers == directPeers) &&
            (identical(other.mailboxOk, mailboxOk) ||
                other.mailboxOk == mailboxOk) &&
            (identical(other.usingQueue, usingQueue) ||
                other.usingQueue == usingQueue) &&
            (identical(other.hasMailbox, hasMailbox) ||
                other.hasMailbox == hasMailbox));
  }

  @override
  int get hashCode =>
      Object.hash(runtimeType, directPeers, mailboxOk, usingQueue, hasMailbox);

  @override
  String toString() {
    return 'ChatEvent.connectionState(directPeers: $directPeers, mailboxOk: $mailboxOk, usingQueue: $usingQueue, hasMailbox: $hasMailbox)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_ConnectionStateCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_ConnectionStateCopyWith(
    ChatEvent_ConnectionState value,
    $Res Function(ChatEvent_ConnectionState) _then,
  ) = _$ChatEvent_ConnectionStateCopyWithImpl;
  @useResult
  $Res call({
    int directPeers,
    bool mailboxOk,
    bool usingQueue,
    bool hasMailbox,
  });
}

/// @nodoc
class _$ChatEvent_ConnectionStateCopyWithImpl<$Res>
    implements $ChatEvent_ConnectionStateCopyWith<$Res> {
  _$ChatEvent_ConnectionStateCopyWithImpl(this._self, this._then);

  final ChatEvent_ConnectionState _self;
  final $Res Function(ChatEvent_ConnectionState) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({
    Object? directPeers = null,
    Object? mailboxOk = null,
    Object? usingQueue = null,
    Object? hasMailbox = null,
  }) {
    return _then(
      ChatEvent_ConnectionState(
        directPeers: null == directPeers
            ? _self.directPeers
            : directPeers // ignore: cast_nullable_to_non_nullable
                  as int,
        mailboxOk: null == mailboxOk
            ? _self.mailboxOk
            : mailboxOk // ignore: cast_nullable_to_non_nullable
                  as bool,
        usingQueue: null == usingQueue
            ? _self.usingQueue
            : usingQueue // ignore: cast_nullable_to_non_nullable
                  as bool,
        hasMailbox: null == hasMailbox
            ? _self.hasMailbox
            : hasMailbox // ignore: cast_nullable_to_non_nullable
                  as bool,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_Error extends ChatEvent {
  const ChatEvent_Error({required this.code, required this.detail}) : super._();

  final ErrorCode code;
  final String detail;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_ErrorCopyWith<ChatEvent_Error> get copyWith =>
      _$ChatEvent_ErrorCopyWithImpl<ChatEvent_Error>(this, _$identity);

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_Error &&
            (identical(other.code, code) || other.code == code) &&
            (identical(other.detail, detail) || other.detail == detail));
  }

  @override
  int get hashCode => Object.hash(runtimeType, code, detail);

  @override
  String toString() {
    return 'ChatEvent.error(code: $code, detail: $detail)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_ErrorCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_ErrorCopyWith(
    ChatEvent_Error value,
    $Res Function(ChatEvent_Error) _then,
  ) = _$ChatEvent_ErrorCopyWithImpl;
  @useResult
  $Res call({ErrorCode code, String detail});
}

/// @nodoc
class _$ChatEvent_ErrorCopyWithImpl<$Res>
    implements $ChatEvent_ErrorCopyWith<$Res> {
  _$ChatEvent_ErrorCopyWithImpl(this._self, this._then);

  final ChatEvent_Error _self;
  final $Res Function(ChatEvent_Error) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? code = null, Object? detail = null}) {
    return _then(
      ChatEvent_Error(
        code: null == code
            ? _self.code
            : code // ignore: cast_nullable_to_non_nullable
                  as ErrorCode,
        detail: null == detail
            ? _self.detail
            : detail // ignore: cast_nullable_to_non_nullable
                  as String,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_NetworkChanged extends ChatEvent {
  const ChatEvent_NetworkChanged({required this.info}) : super._();

  final NetworkInfo info;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_NetworkChangedCopyWith<ChatEvent_NetworkChanged> get copyWith =>
      _$ChatEvent_NetworkChangedCopyWithImpl<ChatEvent_NetworkChanged>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_NetworkChanged &&
            (identical(other.info, info) || other.info == info));
  }

  @override
  int get hashCode => Object.hash(runtimeType, info);

  @override
  String toString() {
    return 'ChatEvent.networkChanged(info: $info)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_NetworkChangedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_NetworkChangedCopyWith(
    ChatEvent_NetworkChanged value,
    $Res Function(ChatEvent_NetworkChanged) _then,
  ) = _$ChatEvent_NetworkChangedCopyWithImpl;
  @useResult
  $Res call({NetworkInfo info});
}

/// @nodoc
class _$ChatEvent_NetworkChangedCopyWithImpl<$Res>
    implements $ChatEvent_NetworkChangedCopyWith<$Res> {
  _$ChatEvent_NetworkChangedCopyWithImpl(this._self, this._then);

  final ChatEvent_NetworkChanged _self;
  final $Res Function(ChatEvent_NetworkChanged) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? info = null}) {
    return _then(
      ChatEvent_NetworkChanged(
        info: null == info
            ? _self.info
            : info // ignore: cast_nullable_to_non_nullable
                  as NetworkInfo,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_PeerChanged extends ChatEvent {
  const ChatEvent_PeerChanged({required this.revision, required this.peer})
    : super._();

  final BigInt revision;
  final PeerInfo peer;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_PeerChangedCopyWith<ChatEvent_PeerChanged> get copyWith =>
      _$ChatEvent_PeerChangedCopyWithImpl<ChatEvent_PeerChanged>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_PeerChanged &&
            (identical(other.revision, revision) ||
                other.revision == revision) &&
            (identical(other.peer, peer) || other.peer == peer));
  }

  @override
  int get hashCode => Object.hash(runtimeType, revision, peer);

  @override
  String toString() {
    return 'ChatEvent.peerChanged(revision: $revision, peer: $peer)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_PeerChangedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_PeerChangedCopyWith(
    ChatEvent_PeerChanged value,
    $Res Function(ChatEvent_PeerChanged) _then,
  ) = _$ChatEvent_PeerChangedCopyWithImpl;
  @useResult
  $Res call({BigInt revision, PeerInfo peer});
}

/// @nodoc
class _$ChatEvent_PeerChangedCopyWithImpl<$Res>
    implements $ChatEvent_PeerChangedCopyWith<$Res> {
  _$ChatEvent_PeerChangedCopyWithImpl(this._self, this._then);

  final ChatEvent_PeerChanged _self;
  final $Res Function(ChatEvent_PeerChanged) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? revision = null, Object? peer = null}) {
    return _then(
      ChatEvent_PeerChanged(
        revision: null == revision
            ? _self.revision
            : revision // ignore: cast_nullable_to_non_nullable
                  as BigInt,
        peer: null == peer
            ? _self.peer
            : peer // ignore: cast_nullable_to_non_nullable
                  as PeerInfo,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_ProbeTextReceived extends ChatEvent {
  const ChatEvent_ProbeTextReceived({required this.peerId, required this.text})
    : super._();

  final String peerId;
  final String text;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_ProbeTextReceivedCopyWith<ChatEvent_ProbeTextReceived>
  get copyWith =>
      _$ChatEvent_ProbeTextReceivedCopyWithImpl<ChatEvent_ProbeTextReceived>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_ProbeTextReceived &&
            (identical(other.peerId, peerId) || other.peerId == peerId) &&
            (identical(other.text, text) || other.text == text));
  }

  @override
  int get hashCode => Object.hash(runtimeType, peerId, text);

  @override
  String toString() {
    return 'ChatEvent.probeTextReceived(peerId: $peerId, text: $text)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_ProbeTextReceivedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_ProbeTextReceivedCopyWith(
    ChatEvent_ProbeTextReceived value,
    $Res Function(ChatEvent_ProbeTextReceived) _then,
  ) = _$ChatEvent_ProbeTextReceivedCopyWithImpl;
  @useResult
  $Res call({String peerId, String text});
}

/// @nodoc
class _$ChatEvent_ProbeTextReceivedCopyWithImpl<$Res>
    implements $ChatEvent_ProbeTextReceivedCopyWith<$Res> {
  _$ChatEvent_ProbeTextReceivedCopyWithImpl(this._self, this._then);

  final ChatEvent_ProbeTextReceived _self;
  final $Res Function(ChatEvent_ProbeTextReceived) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? peerId = null, Object? text = null}) {
    return _then(
      ChatEvent_ProbeTextReceived(
        peerId: null == peerId
            ? _self.peerId
            : peerId // ignore: cast_nullable_to_non_nullable
                  as String,
        text: null == text
            ? _self.text
            : text // ignore: cast_nullable_to_non_nullable
                  as String,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_Notify extends ChatEvent {
  const ChatEvent_Notify({required final List<NotifyItem> items})
    : _items = items,
      super._();

  final List<NotifyItem> _items;
  List<NotifyItem> get items {
    if (_items is EqualUnmodifiableListView) return _items;
    // ignore: implicit_dynamic_type
    return EqualUnmodifiableListView(_items);
  }

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_NotifyCopyWith<ChatEvent_Notify> get copyWith =>
      _$ChatEvent_NotifyCopyWithImpl<ChatEvent_Notify>(this, _$identity);

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_Notify &&
            const DeepCollectionEquality().equals(other._items, _items));
  }

  @override
  int get hashCode =>
      Object.hash(runtimeType, const DeepCollectionEquality().hash(_items));

  @override
  String toString() {
    return 'ChatEvent.notify(items: $items)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_NotifyCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_NotifyCopyWith(
    ChatEvent_Notify value,
    $Res Function(ChatEvent_Notify) _then,
  ) = _$ChatEvent_NotifyCopyWithImpl;
  @useResult
  $Res call({List<NotifyItem> items});
}

/// @nodoc
class _$ChatEvent_NotifyCopyWithImpl<$Res>
    implements $ChatEvent_NotifyCopyWith<$Res> {
  _$ChatEvent_NotifyCopyWithImpl(this._self, this._then);

  final ChatEvent_Notify _self;
  final $Res Function(ChatEvent_Notify) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? items = null}) {
    return _then(
      ChatEvent_Notify(
        items: null == items
            ? _self._items
            : items // ignore: cast_nullable_to_non_nullable
                  as List<NotifyItem>,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_ContactIntroduced extends ChatEvent {
  const ChatEvent_ContactIntroduced({
    required this.peer,
    required this.conversation,
    required this.alias,
  }) : super._();

  final Uint8List peer;
  final Uint8List conversation;
  final String alias;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_ContactIntroducedCopyWith<ChatEvent_ContactIntroduced>
  get copyWith =>
      _$ChatEvent_ContactIntroducedCopyWithImpl<ChatEvent_ContactIntroduced>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_ContactIntroduced &&
            const DeepCollectionEquality().equals(other.peer, peer) &&
            const DeepCollectionEquality().equals(
              other.conversation,
              conversation,
            ) &&
            (identical(other.alias, alias) || other.alias == alias));
  }

  @override
  int get hashCode => Object.hash(
    runtimeType,
    const DeepCollectionEquality().hash(peer),
    const DeepCollectionEquality().hash(conversation),
    alias,
  );

  @override
  String toString() {
    return 'ChatEvent.contactIntroduced(peer: $peer, conversation: $conversation, alias: $alias)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_ContactIntroducedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_ContactIntroducedCopyWith(
    ChatEvent_ContactIntroduced value,
    $Res Function(ChatEvent_ContactIntroduced) _then,
  ) = _$ChatEvent_ContactIntroducedCopyWithImpl;
  @useResult
  $Res call({Uint8List peer, Uint8List conversation, String alias});
}

/// @nodoc
class _$ChatEvent_ContactIntroducedCopyWithImpl<$Res>
    implements $ChatEvent_ContactIntroducedCopyWith<$Res> {
  _$ChatEvent_ContactIntroducedCopyWithImpl(this._self, this._then);

  final ChatEvent_ContactIntroduced _self;
  final $Res Function(ChatEvent_ContactIntroduced) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({
    Object? peer = null,
    Object? conversation = null,
    Object? alias = null,
  }) {
    return _then(
      ChatEvent_ContactIntroduced(
        peer: null == peer
            ? _self.peer
            : peer // ignore: cast_nullable_to_non_nullable
                  as Uint8List,
        conversation: null == conversation
            ? _self.conversation
            : conversation // ignore: cast_nullable_to_non_nullable
                  as Uint8List,
        alias: null == alias
            ? _self.alias
            : alias // ignore: cast_nullable_to_non_nullable
                  as String,
      ),
    );
  }
}

/// @nodoc

class ChatEvent_HistoryChanged extends ChatEvent {
  const ChatEvent_HistoryChanged({required final List<HistoryView> views})
    : _views = views,
      super._();

  final List<HistoryView> _views;
  List<HistoryView> get views {
    if (_views is EqualUnmodifiableListView) return _views;
    // ignore: implicit_dynamic_type
    return EqualUnmodifiableListView(_views);
  }

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @JsonKey(includeFromJson: false, includeToJson: false)
  @pragma('vm:prefer-inline')
  $ChatEvent_HistoryChangedCopyWith<ChatEvent_HistoryChanged> get copyWith =>
      _$ChatEvent_HistoryChangedCopyWithImpl<ChatEvent_HistoryChanged>(
        this,
        _$identity,
      );

  @override
  bool operator ==(Object other) {
    return identical(this, other) ||
        (other.runtimeType == runtimeType &&
            other is ChatEvent_HistoryChanged &&
            const DeepCollectionEquality().equals(other._views, _views));
  }

  @override
  int get hashCode =>
      Object.hash(runtimeType, const DeepCollectionEquality().hash(_views));

  @override
  String toString() {
    return 'ChatEvent.historyChanged(views: $views)';
  }
}

/// @nodoc
abstract mixin class $ChatEvent_HistoryChangedCopyWith<$Res>
    implements $ChatEventCopyWith<$Res> {
  factory $ChatEvent_HistoryChangedCopyWith(
    ChatEvent_HistoryChanged value,
    $Res Function(ChatEvent_HistoryChanged) _then,
  ) = _$ChatEvent_HistoryChangedCopyWithImpl;
  @useResult
  $Res call({List<HistoryView> views});
}

/// @nodoc
class _$ChatEvent_HistoryChangedCopyWithImpl<$Res>
    implements $ChatEvent_HistoryChangedCopyWith<$Res> {
  _$ChatEvent_HistoryChangedCopyWithImpl(this._self, this._then);

  final ChatEvent_HistoryChanged _self;
  final $Res Function(ChatEvent_HistoryChanged) _then;

  /// Create a copy of ChatEvent
  /// with the given fields replaced by the non-null parameter values.
  @pragma('vm:prefer-inline')
  $Res call({Object? views = null}) {
    return _then(
      ChatEvent_HistoryChanged(
        views: null == views
            ? _self._views
            : views // ignore: cast_nullable_to_non_nullable
                  as List<HistoryView>,
      ),
    );
  }
}

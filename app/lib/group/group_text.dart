import '../account/screens/contact_preview_screen.dart' show isolatedName;
import '../message/error_messages.dart';
import '../message/message_bridge.dart';
import '../src/rust/api/account.dart' as a;
import '../src/rust/api/chat.dart' as rust;
import 'group_client.dart';

/// A group's title can be missing for a while.
String groupTitle(String title) => title.isEmpty ? '그룹' : isolatedName(title);

/// The two ways to wait for a group, see `GroupView.connecting`.
String waitingText({required bool connecting}) =>
    connecting ? '그룹에 연결하는 중이에요. 멤버가 켜지면 이어져요' : '참여를 기다리는 중';

enum Standing { me, contact, stranger }

/// Somebody in a group, as this person knows them.
typedef Person = ({String name, Standing standing});

/// Who is who, by account id. A contact goes by the name this person gave it. Everybody else goes by
/// the name they chose for the group, which may be that of a contact, so whoever shows it also has to
/// say that this is a stranger.
class People {
  People(a.AccountView? account, [GroupView? group])
    : _me = _id(account?.publicPeerId ?? const []),
      _contacts = {
        for (final contact in account?.contacts ?? const <a.ContactView>[])
          _id(contact.peerId): contact.alias,
      },
      _names = {
        for (final person in group?.former ?? const <FormerMember>[])
          _id(person.peer): person.name,
        for (final person in group?.members ?? const <GroupMember>[])
          _id(person.peer): person.name,
      };

  final String _me;
  final Map<String, String> _contacts;
  final Map<String, String> _names;

  /// `called` is the name the group knows them by, if that is at hand.
  Person of(List<int> peer, {String called = ''}) {
    final id = _id(peer);
    if (id == _me) return (name: '나', standing: Standing.me);
    final chosen = called.isEmpty ? _names[id] ?? '' : called;
    final alias = _contacts[id];
    final name = alias == null || alias.trim().isEmpty ? chosen : alias;
    return (
      name: name.isEmpty ? '이름을 모르는 멤버' : isolatedName(name),
      standing: alias == null ? Standing.stranger : Standing.contact,
    );
  }

  static String _id(List<int> peer) => peer.join(',');
}

/// The sentence of a line in a group. A stranger is told apart in it, as in the rest of the group.
String lineText(MessageView row, People people) {
  final (:name, :standing) = people.of(
    row.key.sender,
    called: row.kind == MessageKind.renamed ? '' : row.body,
  );
  final who = standing == Standing.stranger ? '연락처에 없는 $name님' : '$name님';
  final me = standing == Standing.me;
  return switch (row.kind) {
    MessageKind.joined => me ? '내가 그룹에 참여했어요' : '$who이 참여했어요',
    MessageKind.left => me ? '내가 그룹에서 나갔어요' : '$who이 그룹에서 나갔어요',
    MessageKind.removed => me ? '방장이 나를 그룹에서 내보냈어요' : '$who을 그룹에서 내보냈어요',
    MessageKind.renamed => '그룹 이름이 바뀌었어요: ${groupTitle(row.body)}',
    MessageKind.start => '참여하기 전의 대화는 볼 수 없어요',
    MessageKind.gap => '연결이 오래 끊겨 일부 메시지를 받지 못했어요',
    MessageKind.text || MessageKind.invite => row.body,
  };
}

/// What the list of conversations shows of the last thing in one. The name of a stranger is not at
/// hand there, so a text of one stands alone.
String lastText(MessageView row, People people) {
  if (row.kind == MessageKind.invite) {
    return row.body.isEmpty ? '그룹 초대' : '그룹 초대: ${isolatedName(row.body)}';
  }
  if (row.kind != MessageKind.text) return lineText(row, people);
  final (:name, :standing) = people.of(row.key.sender);
  return standing == Standing.contact ? '$name: ${row.body}' : row.body;
}

/// How far a text of this person got. Nobody says that a text arrived with one member, and a group
/// text cannot be cancelled.
String groupDeliveryLabel(MessageView row) => row.readBy > 0
    ? '읽음 ${row.readBy}'
    : row.state == DeliveryState.queued
    ? '보내기 대기'
    : '보냄';

rust.ErrorCode groupErrorCode(Object failure) =>
    failure is rust.CoreError ? failure.code : rust.ErrorCode.notAvailable;

/// What the person can do after a group call failed. `ownerOnly` is for a call that only the owner
/// may make.
String groupErrorMessage(
  rust.ErrorCode code,
  a.AccountView? account, {
  bool ownerOnly = false,
}) => switch (code) {
  rust.ErrorCode.invalidMessage => '쓸 수 없는 이름이에요. 글자를 바꾸거나 줄여서 다시 시도해 주세요.',
  rust.ErrorCode.contactRequired => '내 연락처에 있는 사람만 초대할 수 있어요. 먼저 연락처에 추가해 주세요.',
  rust.ErrorCode.inviteExpired => '초대가 만료됐어요. 다시 초대해 달라고 해 주세요.',
  rust.ErrorCode.messageNotFound => '초대를 찾을 수 없어요. 다시 초대해 달라고 해 주세요.',
  rust.ErrorCode.accountRestricted when ownerOnly =>
    '방장만 할 수 있어요. 내가 방장이면 계정과 기기 상태를 확인해 주세요.',
  rust.ErrorCode.notAvailable when account?.publication.accepted == null =>
    '내 계정이 아직 공개되지 않아 그룹을 쓸 수 없어요. 인터넷에 연결하고 잠시 뒤 다시 시도해 주세요.',
  rust.ErrorCode.notAvailable => '지금은 할 수 없어요. 잠시 뒤 다시 시도해 주세요.',
  rust.ErrorCode.busy => '다른 일을 하는 중이에요. 잠시 뒤 다시 시도해 주세요.',
  rust.ErrorCode.coreNotStarted => '앱이 아직 준비 중이에요. 잠시 뒤 다시 시도해 주세요.',
  _ => messageErrorMessage(code),
};

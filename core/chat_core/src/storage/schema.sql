CREATE TABLE storage_meta (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 10),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;

-- kind: 1 1:1, 2 group. Only a 1:1 conversation has a peer.
CREATE TABLE conversation (
    id BLOB PRIMARY KEY NOT NULL CHECK(length(id)=32),
    peer BLOB UNIQUE CHECK(peer IS NULL OR length(peer)=32),
    lamport_max INTEGER NOT NULL CHECK(lamport_max>=0),
    local_prev_hash BLOB NOT NULL CHECK(length(local_prev_hash)=32),
    change_revision INTEGER NOT NULL CHECK(change_revision>=0),
    unread INTEGER NOT NULL CHECK(unread>=0),
    kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    CHECK((peer IS NULL) = (kind=2))
) STRICT;

-- kind: 1 text, 2 invite, 3 joined, 4 left, 5 removed, 6 renamed, 7 texts missing, 8 start,
-- 9 answer to an invite (never shown).
CREATE TABLE message (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    lamport INTEGER NOT NULL CHECK(lamport>=0),
    prev_hash BLOB NOT NULL CHECK(length(prev_hash)=32),
    payload_hash BLOB NOT NULL CHECK(length(payload_hash)=32),
    sent_at_ms INTEGER NOT NULL CHECK(sent_at_ms>=0),
    recv_at_ms INTEGER NOT NULL CHECK(recv_at_ms>=0),
    body TEXT NOT NULL CHECK(length(CAST(body AS BLOB)) BETWEEN 1 AND 16384),
    outgoing INTEGER NOT NULL CHECK(outgoing IN (0,1)),
    outcome INTEGER NOT NULL CHECK(outcome IN (0,1,2,3)),
    delivered_at_ms INTEGER CHECK(delivered_at_ms IS NULL OR delivered_at_ms>=0),
    read_at_ms INTEGER CHECK(read_at_ms IS NULL OR read_at_ms>=0),
    seen_local INTEGER NOT NULL CHECK(seen_local IN (0,1)),
    cancel_requested INTEGER NOT NULL CHECK(cancel_requested IN (0,1)),
    block_reason INTEGER CHECK(block_reason IS NULL OR block_reason IN (1,2,3)),
    failure_code TEXT CHECK(failure_code IS NULL OR failure_code IN
        ('InvalidConfig','AlreadyStartedDifferentConfig','CoreNotStarted','NetworkNotStarted',
         'InvalidPeerAddress','SelfConnection','PeerNotConnected','MessageTooLarge','Busy',
         'NetworkTimeout','TransportFailed','NotAvailable','InvalidRecovery','StorageLocked',
         'StorageMissing','StorageCorrupt','StorageFull','AccountExists','WriterBusy',
         'InvalidInvite','InviteExpired','DeviceLimit','PairMismatch','PairExpired',
         'RecordConflict','RecordUnavailable','AuthFailed','AccountRestricted','PairHistoryFull',
         'InvalidMessage','MessageConflict','MessageNotFound','ContactRequired',
         'UnsupportedMessageVersion','StorageUncertain')),
    attempted_receivers BLOB NOT NULL CHECK(length(attempted_receivers)<=160 AND length(attempted_receivers)%32=0),
    kind INTEGER NOT NULL DEFAULT 1 CHECK(kind BETWEEN 1 AND 9),
    PRIMARY KEY(conversation,sender_peer,sender_install,msg_id),
    UNIQUE(conversation,lamport,sender_install,msg_id),
    FOREIGN KEY(conversation) REFERENCES conversation(id)
) STRICT;

CREATE TABLE outbox (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    codec INTEGER NOT NULL CHECK(codec IN (2,3)),
    wire BLOB NOT NULL CHECK(length(wire)<=61440 AND (codec=3 OR length(wire)>=1)),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 0 AND 4294967295),
    retry_delay_ms INTEGER NOT NULL CHECK(retry_delay_ms BETWEEN 0 AND 300000),
    next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms>=0),
    dispatch_state INTEGER NOT NULL CHECK(dispatch_state IN (0,1,2)),
    reencrypts INTEGER NOT NULL DEFAULT 0 CHECK(reencrypts BETWEEN 0 AND 3),
    waiting_peer_update INTEGER NOT NULL DEFAULT 0 CHECK(waiting_peer_update IN (0,1)),
    pushed INTEGER NOT NULL DEFAULT 0 CHECK(pushed IN (0,1)),
    payload BLOB CHECK(payload IS NULL OR length(payload) BETWEEN 1 AND 60416),
    PRIMARY KEY(conversation,sender_peer,sender_install,msg_id),
    FOREIGN KEY(conversation,sender_peer,sender_install,msg_id)
        REFERENCES message(conversation,sender_peer,sender_install,msg_id)
) STRICT;

CREATE TABLE processed_ct (
    codec INTEGER NOT NULL CHECK(codec>=1),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    hash BLOB NOT NULL CHECK(length(hash)=32),
    seen_at_ms INTEGER NOT NULL CHECK(seen_at_ms>=0),
    PRIMARY KEY(codec,sender_peer,sender_install,hash)
) STRICT;

CREATE TABLE receipt_job (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    recipient_install BLOB NOT NULL CHECK(length(recipient_install)=32),
    kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms>=0),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 0 AND 4294967295),
    PRIMARY KEY(conversation,sender_peer,sender_install,msg_id,recipient_install,kind),
    FOREIGN KEY(conversation,sender_peer,sender_install,msg_id)
        REFERENCES message(conversation,sender_peer,sender_install,msg_id)
) STRICT;

CREATE INDEX message_order ON message(conversation,lamport DESC,sender_install DESC,msg_id DESC);
CREATE INDEX outbox_due ON outbox(dispatch_state,next_retry_at_ms,conversation);
CREATE INDEX receipt_due ON receipt_job(next_retry_at_ms,conversation);
CREATE INDEX conversation_recency ON conversation(change_revision DESC,id DESC);

CREATE TABLE account_state (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    installation BLOB NOT NULL CHECK(length(installation) = 32),
    payload BLOB NOT NULL CHECK(length(payload) <= 4194304)
) STRICT;

CREATE TABLE mls_kv (
    scope BLOB NOT NULL CHECK(length(scope)=32),
    key BLOB PRIMARY KEY NOT NULL CHECK(length(key) BETWEEN 1 AND 4096),
    value BLOB NOT NULL CHECK(length(value)<=4194304)
) STRICT;
CREATE INDEX mls_kv_scope ON mls_kv(scope);

CREATE TABLE mls_conversation (
    conversation BLOB PRIMARY KEY NOT NULL CHECK(length(conversation)=32),
    group_id BLOB NOT NULL CHECK(length(group_id) BETWEEN 1 AND 64),
    first_commit_hash BLOB NOT NULL CHECK(length(first_commit_hash)=32),
    epoch INTEGER NOT NULL CHECK(epoch>=0),
    previous_epoch_snapshot BLOB,
    own_commit_unacked INTEGER NOT NULL CHECK(own_commit_unacked IN (0,1)),
    rejoin_count INTEGER NOT NULL CHECK(rejoin_count>=0),
    rejoin_after_ms INTEGER NOT NULL CHECK(rejoin_after_ms>=0),
    peer_mls INTEGER NOT NULL CHECK(peer_mls IN (0,1)),
    last_commit_hash BLOB CHECK(last_commit_hash IS NULL OR length(last_commit_hash)=32),
    FOREIGN KEY(conversation) REFERENCES conversation(id)
) STRICT;

CREATE TABLE mls_delivery (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    recipient_install BLOB NOT NULL CHECK(length(recipient_install)=32),
    kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    epoch INTEGER NOT NULL CHECK(epoch>=0),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 0 AND 4294967295),
    next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms>=0),
    PRIMARY KEY(conversation,recipient_install,kind,epoch)
) STRICT;

CREATE TABLE mls_hold (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    body_hash BLOB NOT NULL CHECK(length(body_hash)=32),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    held_at_ms INTEGER NOT NULL CHECK(held_at_ms>=0),
    PRIMARY KEY(conversation,body_hash)
) STRICT;

-- Installations of the conversation's peer account that have spoken MLS to this device (an
-- accepted App, Commit or Welcome). Never cleared, not even when the group is dropped or
-- rejoined: the downgrade guard refuses plaintext texts from exactly these installations.
CREATE TABLE mls_peer (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    PRIMARY KEY(conversation,installation),
    FOREIGN KEY(conversation) REFERENCES conversation(id)
) STRICT;

-- A sealed MLS receipt (`Content::Receipt`) for a received message: its retries resend this
-- same ciphertext, the way a sealed text's retries resend its outbox wire. Dropped when the job
-- settles, when the recipient could not open it, and with the group.
CREATE TABLE mls_receipt (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    wire BLOB NOT NULL CHECK(length(wire) BETWEEN 1 AND 61440),
    PRIMARY KEY(conversation,sender_peer,sender_install,msg_id,kind)
) STRICT;

-- 이 기기의 기록 (spec 5.1). seq는 단조 증가, 재사용하지 않는다.
CREATE TABLE mailbox_store (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),  -- 원래 보낸 기기 (MLS leaf)
    kind INTEGER NOT NULL CHECK(kind IN (1,2,3,4)),  -- 1 kind 17 frame inner, 2 Delivered 노트, 3 HandoffStop 노트, 4 HandoffWithdraw 노트
    msg_id BLOB CHECK(msg_id IS NULL OR length(msg_id)=16),  -- App Text와 노트의 대상 메시지
    hash BLOB UNIQUE NOT NULL CHECK(length(hash)=32),  -- SHA-256(body)
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61434),
    recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0)
) STRICT;
CREATE INDEX mailbox_store_age ON mailbox_store(recorded_at_ms);

-- 내 다른 기기가 이 기기 기록을 어디까지 가져갔나 (보관 판정)
CREATE TABLE mailbox_cursor (
    installation BLOB PRIMARY KEY NOT NULL CHECK(length(installation)=32),
    next_seq INTEGER NOT NULL CHECK(next_seq>=1)
) STRICT;

-- 이 기기가 내 다른 기기 기록을 어디까지 처리했나
CREATE TABLE mailbox_pull (
    installation BLOB PRIMARY KEY NOT NULL CHECK(length(installation)=32),
    since_seq INTEGER NOT NULL CHECK(since_seq>=0)
) STRICT;

-- 메시지보다 먼저 온 상태: 1 내가 읽음, 2 상대 전달, 3 상대 읽음, 4 송신 인계 철회 (Ruling 27)
CREATE TABLE mailbox_status_ahead (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    kind INTEGER NOT NULL CHECK(kind IN (1,2,3,4)),
    at_ms INTEGER NOT NULL CHECK(at_ms>=0),
    PRIMARY KEY(conversation,sender_peer,msg_id,kind)
) STRICT;

-- 메일박스가 넘겨받은 암호문
CREATE TABLE mailbox_handoff (
    origin_install BLOB NOT NULL CHECK(length(origin_install)=32),
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    peer BLOB NOT NULL CHECK(length(peer)=32),
    ciphertext BLOB NOT NULL CHECK(length(ciphertext) BETWEEN 1 AND 61434),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 0 AND 4294967295),
    next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms>=0),
    received_at_ms INTEGER NOT NULL CHECK(received_at_ms>=0),
    PRIMARY KEY(origin_install,conversation,msg_id)
) STRICT;

-- 이 기기의 메일박스 설정과 내 다른 기기가 알린 상태, 가동 기록
CREATE TABLE mailbox_local (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton=1),
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
    first_link_shown INTEGER NOT NULL CHECK(first_link_shown IN (0,1))
) STRICT;
INSERT INTO mailbox_local VALUES(1,0,0);
CREATE TABLE mailbox_device (
    installation BLOB PRIMARY KEY NOT NULL CHECK(length(installation)=32),
    mailbox INTEGER NOT NULL CHECK(mailbox IN (0,1)),
    announced_at_ms INTEGER NOT NULL CHECK(announced_at_ms>=0),
    qualified INTEGER NOT NULL DEFAULT 0 CHECK(qualified IN (0,1)),
    last_seen_ms INTEGER CHECK(last_seen_ms IS NULL OR last_seen_ms>=0)
) STRICT;
CREATE TABLE mailbox_uptime (
    started_at_ms INTEGER PRIMARY KEY NOT NULL CHECK(started_at_ms>=0),
    ended_at_ms INTEGER NOT NULL CHECK(ended_at_ms>=started_at_ms)
) STRICT;

-- 다른 내 기기 기록에서 가져와 저장한, 아직 알리지 않은 상대 텍스트 (Ruling 35). 그 가져오기가
-- 끝나면(또는 다시 켜진 뒤) 알리고 지운다. message에 그 메시지가 없는 행은 뜻이 다르다: 아직 연락처가
-- 아닌 상대의 텍스트 키이고, 연락처가 생기면 holder에게 그 텍스트를 묻는다 (M6 6.5절).
CREATE TABLE mailbox_notify (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_peer BLOB NOT NULL CHECK(length(sender_peer)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    holder BLOB NOT NULL CHECK(length(holder)=32),  -- 가져온 기록의 기기
    PRIMARY KEY(conversation,sender_peer,sender_install,msg_id)
) STRICT;

-- 이 기기의 푸시 설정 (한 행). platform NULL = 푸시 받지 않음(Windows, 권한 없음)
CREATE TABLE push_local (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
    platform INTEGER CHECK(platform IS NULL OR platform IN (1,2)),
    token TEXT CHECK(token IS NULL OR length(CAST(token AS BLOB)) BETWEEN 1 AND 512),
    own_tag BLOB NOT NULL CHECK(length(own_tag)=16),
    own_handle BLOB CHECK(own_handle IS NULL OR length(own_handle) BETWEEN 1 AND 1024),
    own_issued_at_ms INTEGER CHECK(own_issued_at_ms IS NULL OR own_issued_at_ms>=0)
) STRICT;
-- 이 기기가 대화마다 발급받은 handle (spec 5.1)
CREATE TABLE push_tag (
    conversation BLOB PRIMARY KEY NOT NULL CHECK(length(conversation)=32),
    tag BLOB UNIQUE NOT NULL CHECK(length(tag)=16),
    handle BLOB CHECK(handle IS NULL OR length(handle) BETWEEN 1 AND 1024),
    issued_at_ms INTEGER CHECK(issued_at_ms IS NULL OR issued_at_ms>=0),
    announced INTEGER NOT NULL CHECK(announced IN (0,1)),  -- 현재 handle(또는 철회)을 봉인했나
    -- 푸시로 "새 메시지"가 울린 뒤 아직 다 읽지 않았나: 그동안 이 대화의 새 글은 소리 없이 고친다 (Ruling R13)
    generic INTEGER NOT NULL DEFAULT 0 CHECK(generic IN (0,1))
) STRICT;
-- 상대 기기가 알린 handle: (대화, 상대 leaf installation)마다 최신 하나 (spec 5.2)
-- handle NULL = 철회(묘비). sent_at_ms(그 frame의 ChatMessage.sent_at_ms)가 더 큰 것만 덮어쓴다 (Ruling R10)
CREATE TABLE push_peer (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    handle BLOB CHECK(handle IS NULL OR length(handle) BETWEEN 1 AND 1024),
    sent_at_ms INTEGER NOT NULL CHECK(sent_at_ms>=0),
    received_at_ms INTEGER NOT NULL CHECK(received_at_ms>=0),
    PRIMARY KEY(conversation, installation)
) STRICT;
-- 내 다른 Android 기기가 Announce로 알린 handle (읽음 정리, spec 7)
CREATE TABLE push_own (
    installation BLOB PRIMARY KEY NOT NULL CHECK(length(installation)=32),
    handle BLOB NOT NULL CHECK(length(handle) BETWEEN 1 AND 1024)
) STRICT;
-- 봉인한 PushHandle(kind 1)·QueueRef(kind 2) frame의 상대 기기별 전달 (mls_delivery와 같은 방식)
CREATE TABLE push_delivery (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    recipient_install BLOB NOT NULL CHECK(length(recipient_install)=32),
    kind INTEGER NOT NULL DEFAULT 1 CHECK(kind IN (1,2)),  -- 1 PushHandle, 2 QueueRef
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    wire BLOB NOT NULL CHECK(length(wire) BETWEEN 1 AND 61440),
    attempts INTEGER NOT NULL CHECK(attempts BETWEEN 0 AND 4294967295),
    next_retry_at_ms INTEGER NOT NULL CHECK(next_retry_at_ms>=0),
    handed_off INTEGER NOT NULL CHECK(handed_off IN (0,1)),
    PRIMARY KEY(conversation, recipient_install, kind)
) STRICT;

-- 이 기기의 큐 설정과 판정 (한 행, spec 5). mode 0 자동, 1 항상 서버 사용, 2 서버 사용 안 함
CREATE TABLE queue_local (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    mode INTEGER NOT NULL CHECK(mode IN (0,1,2)),
    qualified INTEGER NOT NULL CHECK(qualified IN (0,1)),  -- 이 기기가 메일박스 자격이 있다고 알렸나
    qualified_at_ms INTEGER CHECK(qualified_at_ms IS NULL OR qualified_at_ms>=0),
    verdict_at_ms INTEGER CHECK(verdict_at_ms IS NULL OR verdict_at_ms>=0)
) STRICT;
INSERT INTO queue_local VALUES(1,0,0,NULL,NULL);
-- 이 기기가 받는 큐 (spec 6.2). state 0 Active, 1 Retiring(delete_at_ms까지 가져온 뒤 DELETE)
-- whole_at_ms: 그룹의 큐에 이 벽시계 시각까지 빠진 것이 없다 (M9 spec 9.1). NULL: 멤버 한 대와 맞출 때까지 알 수 없다
-- taken_since: 그 큐를 끝까지 읽은 뒤에 서버에서 지운 항목 수
CREATE TABLE queue_own (
    queue_id BLOB PRIMARY KEY NOT NULL CHECK(length(queue_id)=32),
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    recipient_secret BLOB NOT NULL CHECK(length(recipient_secret)=32),
    sender_secret BLOB NOT NULL CHECK(length(sender_secret)=32),
    created_at_ms INTEGER NOT NULL CHECK(created_at_ms>=0),
    state INTEGER NOT NULL CHECK(state IN (0,1)),
    delete_at_ms INTEGER CHECK((delete_at_ms IS NULL) = (state=0) AND (delete_at_ms IS NULL OR delete_at_ms>=0)),
    last_seq INTEGER NOT NULL CHECK(last_seq>=0),
    server_confirmed INTEGER NOT NULL CHECK(server_confirmed IN (0,1))  -- CREATE가 성공했나
    , whole_at_ms INTEGER CHECK(whole_at_ms IS NULL OR whole_at_ms>=0), taken_since INTEGER NOT NULL DEFAULT 0 CHECK(taken_since>=0)
) STRICT;
-- Active는 대화마다 많아야 하나
CREATE UNIQUE INDEX queue_own_active ON queue_own(conversation) WHERE state=0;
CREATE INDEX queue_own_conversation ON queue_own(conversation,state);
-- 상대 기기가 알린 큐: (대화, 상대 leaf installation)마다 최신 하나 (spec 7.2)
-- queue_id NULL = 철회(묘비). sent_at_ms가 더 큰 frame만 덮어쓴다 (push_peer와 같다)
CREATE TABLE queue_peer (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    server_url TEXT CHECK(server_url IS NULL OR length(CAST(server_url AS BLOB)) BETWEEN 1 AND 2048),
    queue_id BLOB CHECK(queue_id IS NULL OR length(queue_id)=32),
    sender_secret BLOB CHECK(sender_secret IS NULL OR length(sender_secret)=32),
    sent_at_ms INTEGER NOT NULL CHECK(sent_at_ms>=0),
    received_at_ms INTEGER NOT NULL CHECK(received_at_ms>=0),
    dead INTEGER NOT NULL CHECK(dead IN (0,1)),  -- 서버가 gone이라 답했다: 다음 QueueRef까지 쓰지 않는다 (spec 8.3)
    PRIMARY KEY(conversation, installation),
    CHECK((server_url IS NULL) = (queue_id IS NULL) AND (sender_secret IS NULL) = (queue_id IS NULL))
) STRICT;
-- 큐에 넣은 frame: 받는 기기와 frame 해시마다. 그 기기의 큐(queue_id)가 보관하는 동안(expires_at_ms까지)
-- 다시 넣지 않는다. 보관이 끝나도 아직 보낼 frame이면 다시 넣는다 (spec 8.2)
CREATE TABLE queue_delivery (
    recipient_install BLOB NOT NULL CHECK(length(recipient_install)=32),
    frame_hash BLOB NOT NULL CHECK(length(frame_hash)=32),
    queue_id BLOB NOT NULL CHECK(length(queue_id)=32),
    expires_at_ms INTEGER NOT NULL CHECK(expires_at_ms>=0),
    PRIMARY KEY(recipient_install,frame_hash)
) STRICT;
CREATE INDEX queue_delivery_due ON queue_delivery(expires_at_ms);

-- The relay each device this account keeps (its own other devices, its contacts') was last
-- reached through, by transport key: the URL an invite may carry (HTTPS, a host name, no IP).
CREATE TABLE device_relay (
    transport BLOB PRIMARY KEY NOT NULL CHECK(length(transport)=32),
    relay TEXT NOT NULL CHECK(length(CAST(relay AS BLOB)) BETWEEN 9 AND 256 AND substr(relay,1,8)='https://')
) STRICT;

CREATE TABLE service_local (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    record_relay INTEGER NOT NULL CHECK(record_relay IN (0,1)),
    connection_relay INTEGER NOT NULL CHECK(connection_relay IN (0,1)),
    push_send INTEGER NOT NULL CHECK(push_send IN (0,1)),
    share_read INTEGER NOT NULL CHECK(share_read IN (0,1))
) STRICT;
INSERT INTO service_local VALUES(1,1,1,1,0);

-- Group conversations (M9). A device is (peer, installation): two people may use the same
-- installation id. The keys of a group's current state are in mls_kv under its id.
-- The first state's Commit hash is the group id, so tip always has a value.
-- phase: 0 in the group (joined_at_ms NULL: still getting in), 1 leaving, 2 left.
-- title and members are copied from the roster for the conversation list.
-- lost_to: the last signed StateInfo that beat this device's state while the device had no way there,
-- and lost_at_ms when that was said (scheduler time), NULL once that is too long ago to count. Whether
-- it still does is judged at each use.
-- waits_since_ms: since when this device waits for a Welcome (scheduler time). Each loss sets it anew.
-- out_from to out_until: the epochs that went by while this device was on a branch that lost, until a
-- Welcome brought it back. back_in is that Welcome's Commit until a line says that texts are missing.
-- back_at_ms: since when, after that, some are missing and the line waits for them (scheduler time).
-- read_to: how far the others were told that this person has read, 0 if they were not. read_in is the
-- state this device sealed that in (NULL: another own device did), read_at_ms when (scheduler time).
-- ahead_from to ahead_to: the person read these on another device before they came here. Texts after
-- the first lamport and up to the second one come in read.
-- queue_out: 1 while somebody who is out knows this device's queue of the group and the handle that its
-- pushes go to. queue_out_ms is when it gave them up for that last (scheduler time), 0 if it never did.
-- learned: 1 if another own device said that the person is in the group or wants in. While this device waits
-- for its first Welcome, that one may be in already.
CREATE TABLE group_chat (
    conversation BLOB PRIMARY KEY NOT NULL CHECK(length(conversation)=32),
    tip BLOB NOT NULL CHECK(length(tip)=32),
    epoch INTEGER NOT NULL CHECK(epoch>=0),
    phase INTEGER NOT NULL CHECK(phase IN (0,1,2)),
    phase_at_ms INTEGER NOT NULL CHECK(phase_at_ms>=0),
    joined_at_ms INTEGER CHECK(joined_at_ms IS NULL OR joined_at_ms>=0),
    join_at INTEGER NOT NULL CHECK(join_at>=0),
    rejoin_count INTEGER NOT NULL CHECK(rejoin_count>=0),
    rejoin_after_ms INTEGER NOT NULL CHECK(rejoin_after_ms>=0),
    title TEXT NOT NULL CHECK(length(CAST(title AS BLOB))<=128),
    members INTEGER NOT NULL CHECK(members>=0),
    lost_to BLOB CHECK(lost_to IS NULL OR length(lost_to)>=1),
    lost_at_ms INTEGER CHECK(lost_at_ms IS NULL OR (lost_at_ms>=0 AND lost_to IS NOT NULL)),
    waits_since_ms INTEGER CHECK(waits_since_ms IS NULL OR waits_since_ms>=0),
    out_from INTEGER CHECK(out_from IS NULL OR out_from>=0),
    out_until INTEGER CHECK((out_until IS NULL) = (out_from IS NULL) AND (out_until IS NULL OR out_until>out_from)),
    back_in BLOB CHECK(back_in IS NULL OR (length(back_in)=32 AND out_from IS NOT NULL)),
    back_at_ms INTEGER CHECK(back_at_ms IS NULL OR (back_at_ms>=0 AND back_in IS NOT NULL)),
    read_to INTEGER NOT NULL CHECK(read_to>=0),
    read_in BLOB CHECK(read_in IS NULL OR length(read_in)=32),
    read_at_ms INTEGER NOT NULL CHECK(read_at_ms>=0),
    ahead_from INTEGER NOT NULL CHECK(ahead_from>=0),
    ahead_to INTEGER NOT NULL CHECK(ahead_to>=ahead_from),
    queue_out INTEGER NOT NULL CHECK(queue_out IN (0,1)),
    queue_out_ms INTEGER NOT NULL CHECK(queue_out_ms>=0),
    learned INTEGER NOT NULL CHECK(learned IN (0,1)),
    FOREIGN KEY(conversation) REFERENCES conversation(id)
) STRICT;
-- kind: 1 signed change or revoke, 2 account record. person is who signed it. counts: it has an effect,
-- or this person's own devices keep it. A step reads the others only when a change may make them count.
CREATE TABLE group_change (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    id BLOB NOT NULL CHECK(length(id)=32),
    kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    person BLOB NOT NULL CHECK(length(person)=32),
    counts INTEGER NOT NULL CHECK(counts IN (0,1)),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    PRIMARY KEY(conversation,id)
) STRICT;
-- States to come back to. hash is the Commit that made the state, ids the changes it reflects,
-- commits its Tip.commits. snapshot is NULL for the current state, which has not been left.
-- keys_at_ms: since when this device's leaf in that state has its keys.
CREATE TABLE group_state (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    hash BLOB NOT NULL CHECK(length(hash)=32),
    parent BLOB CHECK(parent IS NULL OR length(parent)=32),
    epoch INTEGER NOT NULL CHECK(epoch>=0),
    ids BLOB NOT NULL CHECK(length(ids)%32=0),
    commits BLOB NOT NULL CHECK(length(commits)>=1),
    snapshot BLOB CHECK(snapshot IS NULL OR length(snapshot)>=1),
    left_at_ms INTEGER CHECK((left_at_ms IS NULL) = (snapshot IS NULL) AND (left_at_ms IS NULL OR left_at_ms>=0)),
    own INTEGER NOT NULL CHECK(own IN (0,1)),
    keys_at_ms INTEGER NOT NULL CHECK(keys_at_ms>=0),
    PRIMARY KEY(conversation,hash)
) STRICT;
CREATE UNIQUE INDEX group_state_current ON group_state(conversation) WHERE snapshot IS NULL;
-- Entries in the order this device took them. kind is the entry's own number (group/wire.rs).
-- The maker is NULL until it is known: an App names it only once it is opened. msg_id is the text of
-- that maker that an App carries, so NULL in one that is done means that there is no text in it.
-- state: 0 waiting, 1 done, 2 could not be opened, 3 dropped, 4 a text sealed while this device was
-- out: another device of this account or the writer's may give it, 5 opened, but not to be read by
-- this version.
-- tag: what an App says of itself without being opened (group/mls.rs, Mark). 16 bytes stand for the
-- text in it, the same each time it is sealed, and none for a read position. NULL: it says nothing.
-- came and went: the devices that got or lost their leaf by this Commit, 64 bytes each
-- (installation, peer). NULL until it is applied. They say which entries a device may have. went is
-- only on the entry this device made the state from, so never when a Welcome gave the state.
CREATE TABLE group_entry (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    hash BLOB NOT NULL CHECK(length(hash)=32),
    kind INTEGER NOT NULL CHECK(kind BETWEEN 1 AND 7),
    epoch INTEGER CHECK(epoch IS NULL OR epoch>=0),
    commit_hash BLOB CHECK(commit_hash IS NULL OR length(commit_hash)=32),
    parent BLOB CHECK(parent IS NULL OR length(parent)=32),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    maker_peer BLOB CHECK(maker_peer IS NULL OR length(maker_peer)=32),
    maker_install BLOB CHECK((maker_install IS NULL) = (maker_peer IS NULL) AND (maker_install IS NULL OR length(maker_install)=32)),
    msg_id BLOB CHECK(msg_id IS NULL OR length(msg_id)=16),
    tag BLOB CHECK(tag IS NULL OR length(tag) IN (0,16)),
    state INTEGER NOT NULL CHECK(state IN (0,1,2,3,4,5)),
    recorded_at_ms INTEGER NOT NULL CHECK(recorded_at_ms>=0),
    came BLOB CHECK(came IS NULL OR length(came)%64=0),
    went BLOB CHECK(went IS NULL OR length(went)%64=0),
    UNIQUE(conversation,hash)
) STRICT;
-- Each entry that is taken asks for these, and nearly all rows are texts that are done.
CREATE INDEX group_entry_commit ON group_entry(conversation,commit_hash) WHERE kind=3;
CREATE INDEX group_entry_waiting ON group_entry(conversation) WHERE state=0;
CREATE INDEX group_entry_missed ON group_entry(conversation) WHERE state=4;
CREATE INDEX group_entry_unopened ON group_entry(conversation) WHERE state=2;
CREATE INDEX group_entry_tag ON group_entry(conversation,tag) WHERE length(tag)=16;
-- How far this device has taken each other device's entries, by that device's seq, and about when it
-- had a session with that device last (0: never).
CREATE TABLE group_cursor (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    peer BLOB NOT NULL CHECK(length(peer)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    after_seq INTEGER NOT NULL CHECK(after_seq>=0),
    seen_at_ms INTEGER NOT NULL CHECK(seen_at_ms>=0),
    PRIMARY KEY(conversation,peer,installation)
) STRICT;
-- The newest card of each device. push_gone: the push proxy does not take the handle on it any more.
CREATE TABLE group_card (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    peer BLOB NOT NULL CHECK(length(peer)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    serial INTEGER NOT NULL CHECK(serial>=0),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    push_gone INTEGER NOT NULL CHECK(push_gone IN (0,1)),
    PRIMARY KEY(conversation,peer,installation)
) STRICT;
CREATE TABLE group_join (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    peer BLOB NOT NULL CHECK(length(peer)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    join_at INTEGER NOT NULL CHECK(join_at>=0),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    PRIMARY KEY(conversation,peer,installation)
) STRICT;
-- What the people went by whose messages are still here after this device forgot the group.
CREATE TABLE group_name (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    person BLOB NOT NULL CHECK(length(person)=32),
    name TEXT NOT NULL CHECK(length(CAST(name AS BLOB))<=64),
    PRIMARY KEY(conversation,person)
) STRICT;
-- This device's own texts. hash is the entry that carries the text (NULL: not sealed yet),
-- commit_hash the state it was sealed in. sealed: 1 it was at least once, which chose the devices in
-- group_unpushed, 2 a device of somebody else has this entry, or with hash NULL it goes to nobody.
-- written_at_ms is the scheduler's time.
CREATE TABLE group_text (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    hash BLOB CHECK(hash IS NULL OR length(hash)=32),
    commit_hash BLOB CHECK(commit_hash IS NULL OR length(commit_hash)=32),
    sealed INTEGER NOT NULL CHECK(sealed IN (0,1,2) AND (sealed>0 OR hash IS NULL)),
    written_at_ms INTEGER NOT NULL CHECK(written_at_ms>=0),
    PRIMARY KEY(conversation,msg_id)
) STRICT;
CREATE INDEX group_text_hash ON group_text(conversation,hash);
-- The devices that do not have an own text yet as far as this device knows, and were not pushed to for it:
-- of a group those of other people, of a 1:1 text those that were sent a copy and have not answered.
-- made_at_ms is when it was first sealed for that device, or the copy sent (wall time).
CREATE TABLE group_unpushed (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    peer BLOB NOT NULL CHECK(length(peer)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    made_at_ms INTEGER NOT NULL CHECK(made_at_ms>=0),
    PRIMARY KEY(conversation,msg_id,peer,installation)
) STRICT;
-- The highest lamport each person has seen on any of their devices. A person who left and is back has
-- one more row, for what came after the lamport `since`. An older row ends where they left.
CREATE TABLE group_read (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    person BLOB NOT NULL CHECK(length(person)=32),
    since INTEGER NOT NULL CHECK(since>=0),
    lamport INTEGER NOT NULL CHECK(lamport>=since),
    PRIMARY KEY(conversation,person,since)
) STRICT;
-- Entries that this device still has to put into other devices' queues, oldest first. A row goes when that
-- is done or not needed any more, so an entry goes in once, also after the server dropped it. packed: the
-- item may carry others of the device too. after_ms: not before this time (scheduler time).
CREATE TABLE group_queued (
    n INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    peer BLOB NOT NULL CHECK(length(peer)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    hash BLOB NOT NULL CHECK(length(hash)=32),
    packed INTEGER NOT NULL CHECK(packed IN (0,1)),
    tries INTEGER NOT NULL CHECK(tries>=0),
    after_ms INTEGER NOT NULL CHECK(after_ms>=0),
    made_at_ms INTEGER NOT NULL CHECK(made_at_ms>=0),
    UNIQUE(conversation,peer,installation,hash)
) STRICT;
-- Entries that came by this device's queue from a device that it cannot tell about yet, oldest first. They
-- wait here for a change of the group, a limited number for each group.
CREATE TABLE group_held (
    n INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    peer BLOB NOT NULL CHECK(length(peer)=32),
    installation BLOB NOT NULL CHECK(length(installation)=32),
    hash BLOB NOT NULL CHECK(length(hash)=32),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    made_at_ms INTEGER NOT NULL CHECK(made_at_ms>=0),
    UNIQUE(conversation,peer,installation,hash)
) STRICT;
-- Bytes all groups together may still put into queues, at at_ms (scheduler time). Starts full, at 16 MiB.
CREATE TABLE group_budget (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    tokens INTEGER NOT NULL CHECK(tokens BETWEEN 0 AND 16777216),
    at_ms INTEGER NOT NULL CHECK(at_ms>=0)
) STRICT;
INSERT INTO group_budget VALUES(1,16777216,0);
-- Invites that came with a 1:1 message, also those this account sent. state: 0 open, 1 joined, 2 declined.
-- accepted_by: the first message that said that somebody accepted it, which is the one that is notified.
-- accept_shown: that notification may still show. It ends when the person opens the conversation.
CREATE TABLE group_invite (
    invite BLOB PRIMARY KEY NOT NULL CHECK(length(invite)=32),
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    sender_install BLOB NOT NULL CHECK(length(sender_install)=32),
    msg_id BLOB NOT NULL CHECK(length(msg_id)=16),
    group_id BLOB NOT NULL CHECK(length(group_id)=32),
    inviter BLOB NOT NULL CHECK(length(inviter)=32),
    title TEXT NOT NULL CHECK(length(CAST(title AS BLOB))<=128),
    names BLOB NOT NULL,
    count INTEGER NOT NULL CHECK(count>=0),
    body BLOB NOT NULL CHECK(length(body) BETWEEN 1 AND 61440),
    expires_at_ms INTEGER NOT NULL CHECK(expires_at_ms>=0),
    state INTEGER NOT NULL CHECK(state IN (0,1,2)),
    accepted_by BLOB CHECK(accepted_by IS NULL OR length(accepted_by)=16),
    accept_shown INTEGER NOT NULL DEFAULT 0 CHECK(accept_shown IN (0,1))
) STRICT;
-- Tags that this device gave up in a group because somebody who knew them went. A push may still name one
-- until until_ms (wall time), like the new one in push_tag: not everybody has the new card yet.
CREATE TABLE push_old_tag (
    tag BLOB PRIMARY KEY NOT NULL CHECK(length(tag)=16),
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    until_ms INTEGER NOT NULL CHECK(until_ms>=0)
) STRICT;

-- Handing past conversations to another own device (M9b).
-- One row for each own device that this one gives its history to. The permission is a row with
-- state 0, 1 or 4. state: 0 offered, 1 running, 2 done, 3 ended early, 4 the other device is full.
-- asked_at_ms: when that device asked last, at first the start. max_row: the largest message.rowid at
-- the start. A rowid must stay what it is while a row has state 0, 1 or 4: no VACUUM, and no message
-- is deleted. lost: texts that could not be given.
CREATE TABLE history_give (
    installation BLOB PRIMARY KEY NOT NULL CHECK(length(installation)=32),
    id BLOB NOT NULL CHECK(length(id)=16),
    state INTEGER NOT NULL CHECK(state IN (0,1,2,3,4)),
    started_at_ms INTEGER NOT NULL CHECK(started_at_ms>=0),
    asked_at_ms INTEGER NOT NULL CHECK(asked_at_ms>=0),
    max_row INTEGER NOT NULL CHECK(max_row>=0),
    total INTEGER NOT NULL CHECK(total>=0),
    given INTEGER NOT NULL CHECK(given>=0),
    lost INTEGER NOT NULL CHECK(lost BETWEEN 0 AND 4294967295),
    ended_at_ms INTEGER CHECK((ended_at_ms IS NULL) = (state IN (0,1,4)) AND (ended_at_ms IS NULL OR ended_at_ms>=0))
) STRICT;
-- Messages, by message.rowid, that go last. late: the usual sync brings them to that device. The others
-- may not go yet, or may still have to be sealed again.
CREATE TABLE history_skip (
    installation BLOB NOT NULL CHECK(length(installation)=32),
    row INTEGER NOT NULL CHECK(row>=1),
    late INTEGER NOT NULL CHECK(late IN (0,1)),
    PRIMARY KEY(installation,row)
) STRICT;
-- One row for each own device that gives this one its history. state: as in history_give, but 4 is
-- that this device is full. heard_at_ms: when that device was heard last. at: where to go on (a
-- HistoryAt), NULL when nothing is left. lost: texts that are not here in the end. told: the other
-- device has heard of state 2, 3 or 4. It means nothing in state 0 and 1.
CREATE TABLE history_take (
    installation BLOB PRIMARY KEY NOT NULL CHECK(length(installation)=32),
    id BLOB NOT NULL CHECK(length(id)=16),
    state INTEGER NOT NULL CHECK(state IN (0,1,2,3,4)),
    started_at_ms INTEGER NOT NULL CHECK(started_at_ms>=0),
    heard_at_ms INTEGER NOT NULL CHECK(heard_at_ms>=0),
    at BLOB CHECK(at IS NULL OR length(at) BETWEEN 1 AND 64),
    total INTEGER NOT NULL CHECK(total>=0),
    got INTEGER NOT NULL CHECK(got>=0),
    lost INTEGER NOT NULL CHECK(lost BETWEEN 0 AND 4294967295),
    told INTEGER NOT NULL CHECK(told IN (0,1)),
    ended_at_ms INTEGER CHECK((ended_at_ms IS NULL) = (state IN (0,1,4)) AND (ended_at_ms IS NULL OR ended_at_ms>=0))
) STRICT;
-- When the last message of a conversation was sent (0: it has none), until the take that said so ends.
CREATE TABLE history_head (
    installation BLOB NOT NULL CHECK(length(installation)=32),
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    last_at_ms INTEGER NOT NULL CHECK(last_at_ms>=0),
    PRIMARY KEY(installation,conversation)
) STRICT;
-- Where the line over what this device will ever see of a group belongs. line is its msg_id.
-- lamport NULL: nowhere. from_install is the giver until its hand-over is done, and 32 zero bytes in the
-- row that counts.
CREATE TABLE history_start (
    conversation BLOB NOT NULL CHECK(length(conversation)=32),
    line BLOB NOT NULL CHECK(length(line)=16),
    from_install BLOB NOT NULL CHECK(length(from_install)=32),
    lamport INTEGER CHECK(lamport IS NULL OR lamport>=0),
    PRIMARY KEY(conversation,line,from_install)
) STRICT;
-- History goes from the newest text to the oldest.
CREATE INDEX message_sent ON message(sent_at_ms);
-- The own texts that nobody has yet, and the lines about who came into a group or went (group_store::texts).
-- Both are few among many messages. SQLite reads the row itself for a column of the condition that is not in
-- the index too.
CREATE INDEX message_unsent ON message(conversation,sender_install,sent_at_ms,outgoing,outcome,cancel_requested) WHERE outgoing=1 AND outcome=0 AND cancel_requested=0;
CREATE INDEX message_line ON message(conversation) WHERE kind IN (3,4,5);

-- conversation: peer becomes optional and kind is added, so the table is rebuilt. message, outbox
-- and others refer to it, so this runs with foreign_keys off (see upgrade_v8_to_v9).
CREATE TABLE conversation_v9 (
    id BLOB PRIMARY KEY NOT NULL CHECK(length(id)=32),
    peer BLOB UNIQUE CHECK(peer IS NULL OR length(peer)=32),
    lamport_max INTEGER NOT NULL CHECK(lamport_max>=0),
    local_prev_hash BLOB NOT NULL CHECK(length(local_prev_hash)=32),
    change_revision INTEGER NOT NULL CHECK(change_revision>=0),
    unread INTEGER NOT NULL CHECK(unread>=0),
    kind INTEGER NOT NULL CHECK(kind IN (1,2)),
    CHECK((peer IS NULL) = (kind=2))
) STRICT;
INSERT INTO conversation_v9
    SELECT id,peer,lamport_max,local_prev_hash,change_revision,unread,1 FROM conversation;
DROP TABLE conversation;
ALTER TABLE conversation_v9 RENAME TO conversation;
CREATE INDEX conversation_recency ON conversation(change_revision DESC,id DESC);

-- kind: 1 text, 2 invite to a group, 3 to 8 lines of a group, 9 answer to an invite (never shown).
ALTER TABLE message ADD COLUMN kind INTEGER NOT NULL DEFAULT 1 CHECK(kind BETWEEN 1 AND 9);
-- The message to seal (mls/payload.rs). NULL for a text, whose words are in message.body.
ALTER TABLE outbox ADD COLUMN payload BLOB CHECK(payload IS NULL OR length(payload) BETWEEN 1 AND 60416);
-- Nothing is missing from a queue of a group up to whole_at_ms (wall time, M9 spec 9.1). NULL: nobody
-- knows until this device met a member. taken_since: how many entries went at the server since the queue
-- was read to its end.
ALTER TABLE queue_own ADD COLUMN whole_at_ms INTEGER CHECK(whole_at_ms IS NULL OR whole_at_ms>=0);
ALTER TABLE queue_own ADD COLUMN taken_since INTEGER NOT NULL DEFAULT 0 CHECK(taken_since>=0);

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

-- storage_meta: only the schema_version CHECK changes, so the table is rebuilt.
CREATE TABLE storage_meta_v9 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 9),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v9
    SELECT singleton,9,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v9 RENAME TO storage_meta;

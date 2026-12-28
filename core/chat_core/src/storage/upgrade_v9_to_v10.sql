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

-- storage_meta: only the schema_version CHECK changes, so the table is rebuilt.
CREATE TABLE storage_meta_v10 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 10),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v10
    SELECT singleton,10,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v10 RENAME TO storage_meta;

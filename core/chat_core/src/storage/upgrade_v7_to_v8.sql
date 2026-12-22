CREATE TABLE service_local_v8 (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    record_relay INTEGER NOT NULL CHECK(record_relay IN (0,1)),
    connection_relay INTEGER NOT NULL CHECK(connection_relay IN (0,1)),
    push_send INTEGER NOT NULL CHECK(push_send IN (0,1)),
    share_read INTEGER NOT NULL CHECK(share_read IN (0,1))
) STRICT;
-- Existing devices already sent read receipts. New stores opt in separately.
INSERT INTO service_local_v8 SELECT id,record_relay,connection_relay,push_send,1 FROM service_local;
DROP TABLE service_local;
ALTER TABLE service_local_v8 RENAME TO service_local;

CREATE TABLE storage_meta_v8 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 8),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v8
    SELECT singleton,8,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v8 RENAME TO storage_meta;

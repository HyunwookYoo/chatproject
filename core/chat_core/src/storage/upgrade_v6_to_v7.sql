CREATE TABLE service_local (
    id INTEGER PRIMARY KEY CHECK(id = 1),
    record_relay INTEGER NOT NULL CHECK(record_relay IN (0,1)),
    connection_relay INTEGER NOT NULL CHECK(connection_relay IN (0,1)),
    push_send INTEGER NOT NULL CHECK(push_send IN (0,1))
) STRICT;
-- Only Never (2) previously disabled the account record relay.
INSERT INTO service_local VALUES(1,(SELECT mode<>2 FROM queue_local WHERE id=1),1,1);

-- storage_meta: only the schema_version CHECK changes, so the table is rebuilt.
CREATE TABLE storage_meta_v7 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 7),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v7
    SELECT singleton,7,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v7 RENAME TO storage_meta;

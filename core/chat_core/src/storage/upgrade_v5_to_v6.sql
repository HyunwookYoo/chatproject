-- The relay each device this account keeps (its own other devices, its contacts') was last
-- reached through, by transport key: the URL an invite may carry (HTTPS, a host name, no IP).
CREATE TABLE device_relay (
    transport BLOB PRIMARY KEY NOT NULL CHECK(length(transport)=32),
    relay TEXT NOT NULL CHECK(length(CAST(relay AS BLOB)) BETWEEN 9 AND 256 AND substr(relay,1,8)='https://')
) STRICT;

-- storage_meta: only the schema_version CHECK changes, so the table is rebuilt.
CREATE TABLE storage_meta_v6 (
    singleton INTEGER PRIMARY KEY NOT NULL CHECK(singleton = 1),
    schema_version INTEGER NOT NULL CHECK(schema_version = 6),
    db_id BLOB NOT NULL CHECK(length(db_id) = 16),
    binding BLOB NOT NULL,
    legacy_hash BLOB CHECK(legacy_hash IS NULL OR length(legacy_hash) = 32),
    migration_ready INTEGER NOT NULL CHECK(migration_ready IN (0, 1)),
    message_revision INTEGER NOT NULL CHECK(message_revision BETWEEN 0 AND 9223372036854775807)
) STRICT;
INSERT INTO storage_meta_v6
    SELECT singleton,6,db_id,binding,legacy_hash,migration_ready,message_revision FROM storage_meta;
DROP TABLE storage_meta;
ALTER TABLE storage_meta_v6 RENAME TO storage_meta;

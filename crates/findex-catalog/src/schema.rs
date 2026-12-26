//! Versioned schema migrations, tracked in `PRAGMA user_version`. Forward-only: each entry
//! runs once, in order, inside one transaction.

use rusqlite::Connection;

use crate::CatalogError;

/// Migration `i` brings the schema from version `i` to `i + 1`.
const MIGRATIONS: &[&str] = &[
    // v1: Devices, Volumes, Entries, Change Log.
    r"
    CREATE TABLE users (
        id    INTEGER PRIMARY KEY,
        name  TEXT NOT NULL UNIQUE
    );

    CREATE TABLE devices (
        id             INTEGER PRIMARY KEY,
        owner_id       INTEGER NOT NULL REFERENCES users(id),
        name           TEXT NOT NULL,
        public_key     BLOB NOT NULL UNIQUE,
        install_nonce  BLOB,
        session_token  BLOB,
        revoked        INTEGER NOT NULL DEFAULT 0,
        created_ns     INTEGER NOT NULL,
        last_seen_ns   INTEGER
    );

    CREATE TABLE volumes (
        device_id        INTEGER NOT NULL REFERENCES devices(id),
        volume_id        INTEGER NOT NULL,
        fingerprint      BLOB,
        filesystem       TEXT,
        mount_point      BLOB,
        cursor           BLOB,
        last_seq         INTEGER NOT NULL DEFAULT 0,
        reconcile_epoch  INTEGER,
        PRIMARY KEY (device_id, volume_id)
    ) WITHOUT ROWID;

    CREATE TABLE entries (
        device_id        INTEGER NOT NULL,
        volume_id        INTEGER NOT NULL,
        local_id         INTEGER NOT NULL,
        parent_local_id  INTEGER NOT NULL,
        name             BLOB NOT NULL,
        name_encoding    INTEGER NOT NULL,
        kind             INTEGER NOT NULL,
        size             INTEGER,
        mtime_ns         INTEGER,
        ctime_ns         INTEGER,
        attributes       INTEGER,
        mode             INTEGER,
        seen_epoch       INTEGER,
        PRIMARY KEY (device_id, volume_id, local_id),
        FOREIGN KEY (device_id, volume_id) REFERENCES volumes(device_id, volume_id)
    ) WITHOUT ROWID;
    CREATE INDEX entries_parent ON entries(device_id, volume_id, parent_local_id);

    CREATE TABLE change_log (
        seq        INTEGER PRIMARY KEY AUTOINCREMENT,
        device_id  INTEGER NOT NULL,
        volume_id  INTEGER NOT NULL,
        local_id   INTEGER NOT NULL,
        op         INTEGER NOT NULL  -- 1 = upsert, 2 = delete
    );
    ",
    // v2: the previous Session Token, accepted once so an Agent that crashed before saving a
    // freshly issued token isn't locked out.
    r"
    ALTER TABLE devices ADD COLUMN prev_session_token BLOB;
    ",
    // v3: authentication. Secrets are stored only as hashes (Argon2id for passwords, SHA-256 for
    // 256-bit random tokens and enrollment secrets).
    r"
    ALTER TABLE users ADD COLUMN password_hash TEXT;
    CREATE TABLE api_tokens (
        token_hash  BLOB PRIMARY KEY,
        user_id     INTEGER NOT NULL REFERENCES users(id),
        name        TEXT NOT NULL,
        created_ns  INTEGER NOT NULL
    ) WITHOUT ROWID;
    CREATE TABLE enrollments (
        secret_hash  BLOB PRIMARY KEY,
        user_id      INTEGER NOT NULL REFERENCES users(id),
        device_name  TEXT NOT NULL,
        expires_ns   INTEGER NOT NULL,
        used         INTEGER NOT NULL DEFAULT 0
    ) WITHOUT ROWID;
    ",
    // v4: the admin role (D9). The first User, if any, becomes admin.
    r"
    ALTER TABLE users ADD COLUMN is_admin INTEGER NOT NULL DEFAULT 0;
    UPDATE users SET is_admin = 1 WHERE id = (SELECT MIN(id) FROM users);
    ",
    // v5: Volumes hidden from search (Settings → Sources); their Entries stay in the Catalog.
    r"
    ALTER TABLE volumes ADD COLUMN hidden INTEGER NOT NULL DEFAULT 0;
    ",
    // v6: Windows volume GUID paths (`\\?\Volume{GUID}\`), a second path form for Entries.
    r"
    ALTER TABLE volumes ADD COLUMN volume_path TEXT;
    ",
    // v7: the Index Roots an Agent syncs on each Volume (one per line), for display in Sources.
    r"
    ALTER TABLE volumes ADD COLUMN index_roots TEXT;
    ",
    // v8: disk details from the Agent (encoded findex.v1.DiskInfo), for Sources.
    r"
    ALTER TABLE volumes ADD COLUMN disk_info BLOB;
    ",
    // v9: when the Server last applied a Batch for the Volume (Sources: "Last synced").
    r"
    ALTER TABLE volumes ADD COLUMN last_synced_ns INTEGER;
    ",
    // v10: where to wake a Device that isn't connected (UnifiedPush endpoint).
    r"
    ALTER TABLE devices ADD COLUMN push_endpoint TEXT;
    ",
    // v11: per-User preferences (Bookmarks, Filters) as JSON, shared by all of a User's clients.
    r"
    CREATE TABLE user_prefs (
        user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
        key TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (user_id, key)
    ) WITHOUT ROWID;
    ",
    // v12: free-form Volume Properties replace the typed disk details (`disk_info`). Agents
    // announce every Volume at Session start, so the set fills again on their next connection.
    r"
    CREATE TABLE volume_properties (
        device_id INTEGER NOT NULL,
        volume_id INTEGER NOT NULL,
        key TEXT NOT NULL,
        type TEXT NOT NULL,
        -- No declared type: BLOB affinity stores each value as given ('ANY' would be NUMERIC and
        -- turn the text '0042' into 42).
        value,
        PRIMARY KEY (device_id, volume_id, key),
        FOREIGN KEY (device_id, volume_id) REFERENCES volumes(device_id, volume_id) ON DELETE CASCADE
    ) WITHOUT ROWID;
    ALTER TABLE volumes DROP COLUMN disk_info;
    ",
    // v13: what Sources shows about the Agent (from its Hello) and the last announce of each
    // Volume, with its time: Volume Properties are only as fresh as that. Empty until the next
    // Session.
    r"
    ALTER TABLE devices ADD COLUMN agent_version TEXT;
    ALTER TABLE devices ADD COLUMN platform TEXT;
    ALTER TABLE volumes ADD COLUMN capabilities TEXT;
    ALTER TABLE volumes ADD COLUMN access_tier TEXT;
    ALTER TABLE volumes ADD COLUMN announced_ns INTEGER;
    ",
    // v14: the physical disks of each Device (`DisksAnnounce`), with their health.
    r"
    CREATE TABLE disks (
        device_id INTEGER NOT NULL REFERENCES devices(id) ON DELETE CASCADE,
        disk_id TEXT NOT NULL,
        -- Ids of the Volumes on it, one per line.
        volume_ids TEXT NOT NULL,
        reported_ns INTEGER NOT NULL,
        PRIMARY KEY (device_id, disk_id)
    ) WITHOUT ROWID;
    CREATE TABLE disk_properties (
        device_id INTEGER NOT NULL,
        disk_id TEXT NOT NULL,
        key TEXT NOT NULL,
        type TEXT NOT NULL,
        value,
        PRIMARY KEY (device_id, disk_id, key),
        FOREIGN KEY (device_id, disk_id) REFERENCES disks(device_id, disk_id) ON DELETE CASCADE
    ) WITHOUT ROWID;
    ",
];

/// The schema version this build writes.
pub(crate) const LATEST: u32 = 14;

/// Applies pending migrations. Refuses a database newer than this build.
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), CatalogError> {
    let current: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if current > LATEST {
        return Err(CatalogError::SchemaTooNew {
            found: current,
            supported: LATEST,
        });
    }
    for (version, sql) in MIGRATIONS.iter().enumerate().skip(current as usize) {
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.pragma_update(
            None,
            "user_version",
            u32::try_from(version + 1).unwrap_or(LATEST),
        )?;
        tx.commit()?;
    }
    Ok(())
}

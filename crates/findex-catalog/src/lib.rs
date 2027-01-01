//! The Catalog: the Server's durable, authoritative store (SQLite).
//!
//! It owns sync state: per-Volume Cursors and Batch sequence numbers live here, not on the
//! Agent, so a Server restored from backup tells Agents where to resume (see
//! <https://findex-search.github.io/architecture>, sync model). Every applied Change is appended to the Change Log,
//! which the Search Engine replays on top of its Snapshot.

mod apply;
mod auth;
mod devices;
mod disks;
mod properties;
mod read;
mod rebuild;
mod schema;
mod sources;

pub use apply::{ApplyOutcome, ReconcileOutcome};
pub use auth::EnrollOutcome;
pub use devices::{Device, DeviceId, VolumeResume};
pub use disks::SourceDisk;
pub use properties::Properties;
pub use read::{ChangeRow, DeviceInfo, EntryRow, MountPoint};
pub use rebuild::Rebuilt;
pub use sources::{SourceDevice, SourceVolume};

use std::path::Path;

use rusqlite::Connection;

/// Errors from the Catalog.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CatalogError {
    /// SQLite failed.
    #[error("catalog database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The database was written by a newer findex version.
    #[error("catalog schema v{found} is newer than this build supports (v{supported})")]
    SchemaTooNew {
        /// Version found on disk.
        found: u32,
        /// Newest version this build knows.
        supported: u32,
    },
    /// A message referenced a Device or Volume the Catalog doesn't know.
    #[error("unknown {0}")]
    Unknown(&'static str),
    /// A value doesn't fit the Catalog's integer columns (e.g. a `u64` id above `i64::MAX`).
    #[error("value out of range: {0}")]
    OutOfRange(&'static str),
    /// The change would leave the Server without an admin.
    #[error("the last admin can't lose the admin role")]
    LastAdmin,
    /// The Catalog couldn't be rebuilt.
    #[error("rebuilding the catalog: {0}")]
    Rebuild(String),
    /// A file couldn't be read, written or renamed.
    #[error("catalog file: {0}")]
    Io(#[from] std::io::Error),
}

/// Size the write-ahead log file is cut back to once it starts over.
const WAL_KEPT_BYTES: i64 = 256 << 20;

/// An open Catalog.
pub struct Catalog {
    conn: Connection,
}

impl Catalog {
    /// Opens (or creates) the Catalog at `path` and applies pending migrations.
    ///
    /// # Errors
    /// SQLite errors, or [`CatalogError::SchemaTooNew`].
    pub fn open(path: &Path) -> Result<Self, CatalogError> {
        Self::init(Connection::open(path)?)
    }

    /// An in-memory Catalog, for tests.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn open_in_memory() -> Result<Self, CatalogError> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self, CatalogError> {
        // WAL for concurrent readers; NORMAL is durable at checkpoints and safe with WAL.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Without a limit the log file keeps the size of its largest moment.
        conn.pragma_update(None, "journal_size_limit", WAL_KEPT_BYTES)?;
        schema::migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// Merges the write-ahead log into the database and empties its file. SQLite does the merging
    /// by itself after every few megabytes, but the log can only start over when nothing reads an
    /// older state: one long read from outside while Agents sync lets it grow by gigabytes.
    /// Returns false when such a reader is in the way (after waiting for it a few seconds).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn merge_wal(&self) -> Result<bool, CatalogError> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
        Ok(busy == 0)
    }

    /// Schema version of the open database.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn schema_version(&self) -> Result<u32, CatalogError> {
        Ok(self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?)
    }

    /// Number of Entries currently stored for a Device (all Volumes).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn entry_count(&self, device: DeviceId) -> Result<u64, CatalogError> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM entries WHERE device_id = ?1",
            [device.0],
            |r| r.get(0),
        )?;
        u64::try_from(n).map_err(|_| CatalogError::OutOfRange("entry count"))
    }

    /// The newest Change Log sequence number given out (0 when none), also when that record is
    /// trimmed already.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn last_change_seq(&self) -> Result<u64, CatalogError> {
        let n = last_change(&self.conn)?;
        u64::try_from(n).map_err(|_| CatalogError::OutOfRange("change seq"))
    }
}

pub(crate) fn last_change(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row(
        "SELECT COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'change_log'), 0)",
        [],
        |r| r.get(0),
    )
}

/// Stores a Local ID in SQLite's `i64` by reinterpreting its bits. Local IDs are opaque: NTFS file
/// reference numbers use all 64 bits (the top 16 are a reuse counter), so a range check would
/// reject real files.
pub(crate) fn id_to_i64(v: u64) -> i64 {
    v.cast_signed()
}

/// Converts a protocol `u64` count or sequence number to SQLite's `i64`.
pub(crate) fn to_i64(v: u64, what: &'static str) -> Result<i64, CatalogError> {
    i64::try_from(v).map_err(|_| CatalogError::OutOfRange(what))
}

#[cfg(test)]
mod tests;

/// Now, Unix ns (0 if the clock is before 1970).
pub(crate) fn now_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok())
        .unwrap_or(0)
}

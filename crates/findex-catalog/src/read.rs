//! Read APIs for the Search Engine: a full load at start, then the Change Log since a sequence.

use rusqlite::{OptionalExtension as _, Row, params};

use crate::{Catalog, CatalogError, DeviceId};

/// One Entry as stored, with what the Search Engine needs to place and display it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRow {
    /// Device it belongs to.
    pub device: DeviceId,
    /// Agent-assigned Volume id.
    pub volume_id: i64,
    /// Agent-assigned Local ID.
    pub local_id: i64,
    /// Parent Folder's Local ID (0 at an Index Root).
    pub parent_local_id: i64,
    /// Raw Name bytes and their encoding.
    pub name: Vec<u8>,
    /// `NameEncoding` value.
    pub name_encoding: i32,
    /// `EntryKind` value.
    pub kind: i32,
    /// Size in bytes, when known.
    pub size: Option<i64>,
    /// Modification time, Unix ns, when known.
    pub mtime_ns: Option<i64>,
}

/// One Change Log record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeRow {
    /// Change Log sequence number.
    pub seq: i64,
    /// Device.
    pub device: DeviceId,
    /// Volume.
    pub volume_id: i64,
    /// Local ID.
    pub local_id: i64,
    /// True for a delete, false for an upsert.
    pub deleted: bool,
}

/// Display data of a Device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Catalog id.
    pub id: DeviceId,
    /// Owning User.
    pub owner_id: i64,
    /// Display name.
    pub name: String,
}

const ENTRY_COLUMNS: &str =
    "device_id, volume_id, local_id, parent_local_id, name, name_encoding, kind, size, mtime_ns";

fn entry_row(r: &Row<'_>) -> rusqlite::Result<EntryRow> {
    Ok(EntryRow {
        device: DeviceId(r.get(0)?),
        volume_id: r.get(1)?,
        local_id: r.get(2)?,
        parent_local_id: r.get(3)?,
        name: r.get(4)?,
        name_encoding: r.get(5)?,
        kind: r.get(6)?,
        size: r.get(7)?,
        mtime_ns: r.get(8)?,
    })
}

impl Catalog {
    /// Calls `f` for every Entry, in storage order.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn for_each_entry(&self, mut f: impl FnMut(EntryRow)) -> Result<(), CatalogError> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {ENTRY_COLUMNS} FROM entries"))?;
        let rows = stmt.query_map([], entry_row)?;
        for row in rows {
            f(row?);
        }
        Ok(())
    }

    /// One Entry, if it exists.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn entry(
        &self,
        device: DeviceId,
        volume_id: i64,
        local_id: i64,
    ) -> Result<Option<EntryRow>, CatalogError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {ENTRY_COLUMNS} FROM entries WHERE device_id = ?1 AND volume_id = ?2 AND local_id = ?3"
        ))?;
        Ok(stmt
            .query_row(params![device.0, volume_id, local_id], entry_row)
            .optional()?)
    }

    /// Change Log records with `seq > after`, oldest first, at most `limit`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn changes_since(&self, after: i64, limit: usize) -> Result<Vec<ChangeRow>, CatalogError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, device_id, volume_id, local_id, op FROM change_log WHERE seq > ?1 ORDER BY seq LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt.query_map(params![after, limit], |r| {
            Ok(ChangeRow {
                seq: r.get(0)?,
                device: DeviceId(r.get(1)?),
                volume_id: r.get(2)?,
                local_id: r.get(3)?,
                deleted: r.get::<_, i64>(4)? == 2,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Deletes up to `limit` of the oldest Change Log records with `seq <= applied`. The Search
    /// Engine is their only reader and loads all Entries at start, so a record it has applied is of
    /// no use any more. Returns how many were deleted (fewer than `limit`: none are left).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn trim_change_log(&self, applied: i64, limit: u32) -> Result<usize, CatalogError> {
        Ok(self.conn.execute(
            "DELETE FROM change_log WHERE seq IN
               (SELECT seq FROM change_log WHERE seq <= ?1 ORDER BY seq LIMIT ?2)",
            params![applied, limit],
        )?)
    }

    /// All Devices with their Owner and name.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn devices(&self) -> Result<Vec<DeviceInfo>, CatalogError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, owner_id, name FROM devices ORDER BY id")?;
        let rows = stmt.query_map([], |r| {
            Ok(DeviceInfo {
                id: DeviceId(r.get(0)?),
                owner_id: r.get(1)?,
                name: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Mount Points of all Volumes as `(device, volume_id, mount_point bytes)`.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn mount_points(&self) -> Result<Vec<MountPoint>, CatalogError> {
        let mut stmt = self
            .conn
            .prepare("SELECT device_id, volume_id, mount_point, volume_path FROM volumes")?;
        let rows = stmt.query_map([], |r| {
            Ok(MountPoint {
                device: DeviceId(r.get(0)?),
                volume_id: r.get(1)?,
                mount_point: r.get::<_, Option<Vec<u8>>>(2)?.unwrap_or_default(),
                volume_path: r.get::<_, Option<String>>(3)?.filter(|p| !p.is_empty()),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}

/// Where a Volume is mounted, for display paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountPoint {
    /// Device.
    pub device: DeviceId,
    /// Agent-assigned Volume id.
    pub volume_id: i64,
    /// Mount Point bytes as announced.
    pub mount_point: Vec<u8>,
    /// Windows volume GUID path (`\\?\Volume{GUID}\`), when the Agent reported one.
    pub volume_path: Option<String>,
}

//! Sources: every Device with its owner and Volumes, for the Settings page.

use rusqlite::params;

use crate::{Catalog, CatalogError, DeviceId};

/// One Volume of a [`SourceDevice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceVolume {
    /// Agent-assigned Volume id.
    pub volume_id: i64,
    /// Filesystem the Agent reported (`ntfs`, `ext4` …), if any.
    pub filesystem: Option<String>,
    /// Current Mount Point.
    pub mount_point: String,
    /// Last applied Batch sequence.
    pub last_seq: i64,
}

/// One Device and who owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceDevice {
    /// Catalog id.
    pub id: DeviceId,
    /// Display name.
    pub name: String,
    /// Owning User's name.
    pub owner: String,
    /// Revoked Devices can't connect any more.
    pub revoked: bool,
    /// Enrollment time, Unix ns.
    pub created_ns: i64,
    /// Last Session, Unix ns.
    pub last_seen_ns: Option<i64>,
    /// Its Volumes.
    pub volumes: Vec<SourceVolume>,
}

impl Catalog {
    /// Devices of `owner`, or of everyone when `None` (admins), with their Volumes.
    ///
    /// # Errors
    /// Database errors.
    pub fn sources(&self, owner: Option<i64>) -> Result<Vec<SourceDevice>, CatalogError> {
        let mut stmt = self.conn.prepare(
            "SELECT d.id, d.name, u.name, d.revoked, d.created_ns, d.last_seen_ns
             FROM devices d JOIN users u ON u.id = d.owner_id
             WHERE ?1 IS NULL OR d.owner_id = ?1
             ORDER BY u.name, d.name",
        )?;
        let mut devices = stmt
            .query_map(params![owner], |r| {
                Ok(SourceDevice {
                    id: DeviceId(r.get(0)?),
                    name: r.get(1)?,
                    owner: r.get(2)?,
                    revoked: r.get::<_, i64>(3)? != 0,
                    created_ns: r.get(4)?,
                    last_seen_ns: r.get(5)?,
                    volumes: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut vols = self.conn.prepare(
            "SELECT volume_id, filesystem, mount_point, last_seq FROM volumes
             WHERE device_id = ?1 ORDER BY mount_point",
        )?;
        for d in &mut devices {
            d.volumes = vols
                .query_map(params![d.id.0], |r| {
                    Ok(SourceVolume {
                        volume_id: r.get(0)?,
                        filesystem: r.get::<_, Option<String>>(1)?.filter(|f| !f.is_empty()),
                        mount_point: String::from_utf8_lossy(
                            &r.get::<_, Option<Vec<u8>>>(2)?.unwrap_or_default(),
                        )
                        .into_owned(),
                        last_seq: r.get(3)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
        }
        Ok(devices)
    }
}

//! Sources: every Device with its owner and Volumes, for the Settings page.

use rusqlite::params;

use crate::{Catalog, CatalogError, DeviceId};

/// One Volume of a [`SourceDevice`].
#[derive(Debug, Clone, PartialEq)]
pub struct SourceVolume {
    /// Agent-assigned Volume id.
    pub volume_id: i64,
    /// Filesystem the Agent reported (`ntfs`, `ext4` …), if any.
    pub filesystem: Option<String>,
    /// Current Mount Point.
    pub mount_point: String,
    /// Last applied Batch sequence.
    pub last_seq: i64,
    /// Hidden from search (the Entries stay).
    pub hidden: bool,
    /// Windows volume GUID path (`\\?\Volume{GUID}\`), when reported.
    pub volume_path: Option<String>,
    /// The folders the Agent indexes on this Volume (e.g. `/storage/0F57-08D8` under the Mount
    /// Point `/storage`).
    pub index_roots: Vec<String>,
    /// When the Server last applied a Batch for this Volume, Unix ns.
    pub last_synced_ns: Option<i64>,
    /// Capabilities the Agent reported for this Volume.
    pub capabilities: Vec<String>,
    /// How the Agent got its access (`shizuku`, `admin` …), when reported.
    pub access_tier: Option<String>,
    /// A Reconcile has begun and not ended (it is running, or the Session broke off).
    pub reconciling: bool,
    /// When the Agent last announced this Volume, Unix ns: the age of `properties`.
    pub announced_ns: Option<i64>,
    /// Volume Properties as last announced by the Agent, in key order.
    pub properties: crate::Properties,
}

/// One Device and who owns it.
#[derive(Debug, Clone, PartialEq)]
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
    /// When the last Session started or, once it ended, when it did, Unix ns.
    pub last_seen_ns: Option<i64>,
    /// Agent build from the last Hello.
    pub agent_version: Option<String>,
    /// Platform from the last Hello (`linux`, `windows`, `android`).
    pub platform: Option<String>,
    /// Its Volumes.
    pub volumes: Vec<SourceVolume>,
    /// Its physical disks, also those without an indexed Volume.
    pub disks: Vec<crate::SourceDisk>,
}

/// A list stored one item per line.
fn lines(stored: Option<String>) -> Vec<String> {
    stored
        .map(|s| s.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

impl Catalog {
    /// Devices of `owner`, or of everyone when `None` (admins), with their Volumes.
    ///
    /// # Errors
    /// Database errors.
    pub fn sources(&self, owner: Option<i64>) -> Result<Vec<SourceDevice>, CatalogError> {
        let mut stmt = self.conn.prepare(
            "SELECT d.id, d.name, u.name, d.revoked, d.created_ns, d.last_seen_ns,
                    d.agent_version, d.platform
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
                    agent_version: r.get(6)?,
                    platform: r.get(7)?,
                    volumes: Vec::new(),
                    disks: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut vols = self.conn.prepare(
            "SELECT volume_id, filesystem, mount_point, last_seq, hidden, volume_path, index_roots, last_synced_ns,
                    capabilities, access_tier, reconcile_epoch IS NOT NULL, announced_ns
             FROM volumes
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
                        hidden: r.get::<_, i64>(4)? != 0,
                        volume_path: r.get::<_, Option<String>>(5)?.filter(|p| !p.is_empty()),
                        index_roots: lines(r.get(6)?),
                        last_synced_ns: r.get(7)?,
                        capabilities: lines(r.get(8)?),
                        access_tier: r.get(9)?,
                        reconciling: r.get(10)?,
                        announced_ns: r.get(11)?,
                        properties: crate::Properties::new(),
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            d.disks = self.disks(d.id)?;
            for v in &mut d.volumes {
                v.properties = self.volume_properties(d.id, v.volume_id)?;
            }
        }
        Ok(devices)
    }

    /// Hides a Volume from search, or shows it again. Returns false when it doesn't exist.
    ///
    /// # Errors
    /// Database errors.
    pub fn set_volume_hidden(
        &self,
        device: DeviceId,
        volume_id: i64,
        hidden: bool,
    ) -> Result<bool, CatalogError> {
        let n = self.conn.execute(
            "UPDATE volumes SET hidden = ?3 WHERE device_id = ?1 AND volume_id = ?2",
            params![device.0, volume_id, i64::from(hidden)],
        )?;
        Ok(n == 1)
    }

    /// Forgets a Volume: deletes its Entries, Volume Properties, Change Log records and the
    /// Volume itself, in one transaction. Returns false when it doesn't exist. An Agent that
    /// still announces the Volume brings it back on its next Session (as a fresh full sync).
    ///
    /// # Errors
    /// Database errors.
    pub fn forget_volume(
        &mut self,
        device: DeviceId,
        volume_id: i64,
    ) -> Result<bool, CatalogError> {
        let tx = self.conn.transaction()?;
        let p = params![device.0, volume_id];
        for sql in [
            "DELETE FROM change_log WHERE device_id = ?1 AND volume_id = ?2",
            "DELETE FROM entries WHERE device_id = ?1 AND volume_id = ?2",
            "DELETE FROM volume_properties WHERE device_id = ?1 AND volume_id = ?2",
        ] {
            tx.execute(sql, p)?;
        }
        let n = tx.execute(
            "DELETE FROM volumes WHERE device_id = ?1 AND volume_id = ?2",
            p,
        )?;
        tx.commit()?;
        Ok(n == 1)
    }

    /// Volumes hidden from search.
    ///
    /// # Errors
    /// Database errors.
    pub fn hidden_volumes(&self) -> Result<Vec<(DeviceId, i64)>, CatalogError> {
        let mut stmt = self
            .conn
            .prepare("SELECT device_id, volume_id FROM volumes WHERE hidden != 0")?;
        let rows = stmt.query_map([], |r| Ok((DeviceId(r.get(0)?), r.get(1)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// The owning User of a Device.
    ///
    /// # Errors
    /// Database errors.
    pub fn device_owner(&self, device: DeviceId) -> Result<Option<i64>, CatalogError> {
        use rusqlite::OptionalExtension as _;
        Ok(self
            .conn
            .query_row(
                "SELECT owner_id FROM devices WHERE id = ?1",
                params![device.0],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Stores where to wake a Device (`None` forgets it).
    ///
    /// # Errors
    /// Database errors.
    pub fn set_push_endpoint(
        &self,
        device: DeviceId,
        url: Option<&str>,
    ) -> Result<(), CatalogError> {
        self.conn.execute(
            "UPDATE devices SET push_endpoint = ?2 WHERE id = ?1",
            params![device.0, url],
        )?;
        Ok(())
    }

    /// Where to wake a Device, if it registered one.
    ///
    /// # Errors
    /// Database errors.
    pub fn push_endpoint(&self, device: DeviceId) -> Result<Option<String>, CatalogError> {
        use rusqlite::OptionalExtension as _;
        Ok(self
            .conn
            .query_row(
                "SELECT push_endpoint FROM devices WHERE id = ?1",
                params![device.0],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }
}

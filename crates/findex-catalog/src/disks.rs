//! The physical disks of each Device, as its Agent last reported them (`DisksAnnounce`).

use findex_proto::v1::Disk;
use rusqlite::params;

use crate::properties::{decode, encode};
use crate::{Catalog, CatalogError, DeviceId, Properties, to_i64};

/// One physical disk of a Device.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceDisk {
    /// Serial number or World Wide Name (`dev:<name>` for a disk with neither).
    pub disk_id: String,
    /// Indexed Volumes with data on it.
    pub volume_ids: Vec<i64>,
    /// When the Agent reported it, Unix ns.
    pub reported_ns: i64,
    /// `disk.*`, `smart.*` and `nvme.*`, in key order.
    pub properties: Properties,
}

impl Catalog {
    /// Replaces the disks of a Device: a disk no longer reported is gone, with its readings.
    ///
    /// # Errors
    /// Database errors or an out-of-range Volume id.
    pub fn announce_disks(&self, device: DeviceId, disks: &[Disk]) -> Result<(), CatalogError> {
        let now = crate::now_ns();
        let tx = self.conn.unchecked_transaction()?;
        for sql in [
            "DELETE FROM disk_properties WHERE device_id = ?1",
            "DELETE FROM disks WHERE device_id = ?1",
        ] {
            tx.execute(sql, [device.0])?;
        }
        for d in disks {
            let volumes = d
                .volume_ids
                .iter()
                .map(|v| Ok(to_i64(*v, "volume_id")?.to_string()))
                .collect::<Result<Vec<_>, CatalogError>>()?
                .join("\n");
            tx.execute(
                "INSERT INTO disks(device_id, disk_id, volume_ids, reported_ns)
                 VALUES (?1, ?2, ?3, ?4)",
                params![device.0, d.disk_id, volumes, now],
            )?;
            let mut insert = tx.prepare_cached(
                "INSERT INTO disk_properties(device_id, disk_id, key, type, value)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for (key, value) in &d.properties {
                if let Some((ty, v)) = encode(value) {
                    insert.execute(params![device.0, d.disk_id, key, ty, v])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The disks of a Device, by id.
    ///
    /// # Errors
    /// Database errors.
    pub fn disks(&self, device: DeviceId) -> Result<Vec<SourceDisk>, CatalogError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT disk_id, volume_ids, reported_ns FROM disks WHERE device_id = ?1
             ORDER BY disk_id",
        )?;
        let mut disks = stmt
            .query_map([device.0], |r| {
                Ok(SourceDisk {
                    disk_id: r.get(0)?,
                    volume_ids: r
                        .get::<_, String>(1)?
                        .lines()
                        .filter_map(|v| v.parse().ok())
                        .collect(),
                    reported_ns: r.get(2)?,
                    properties: Properties::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut stmt = self.conn.prepare_cached(
            "SELECT key, type, value FROM disk_properties WHERE device_id = ?1 AND disk_id = ?2",
        )?;
        for d in &mut disks {
            let rows = stmt.query_map(params![device.0, d.disk_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, rusqlite::types::Value>(2)?,
                ))
            })?;
            for row in rows {
                let (key, ty, v) = row?;
                if let Some(value) = decode(&ty, v) {
                    d.properties.insert(key, value);
                }
            }
        }
        Ok(disks)
    }
}

//! Users, Devices and Volumes.

use findex_proto::v1::VolumeAnnounce;
use rusqlite::{OptionalExtension as _, params};

use crate::{Catalog, CatalogError, to_i64};

/// A Device's Catalog id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeviceId(pub i64);

/// A Device as the Catalog knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// Catalog id.
    pub id: DeviceId,
    /// Owning User.
    pub owner_id: i64,
    /// Display name.
    pub name: String,
    /// Install Nonce from the most recent accepted Hello.
    pub install_nonce: Option<Vec<u8>>,
    /// Session Token the Agent must present next (empty right after Enrollment).
    pub session_token: Option<Vec<u8>>,
    /// The token issued before `session_token`. Accepted once, for an Agent that crashed
    /// before saving the newest token; presenting anything older is a clone.
    pub prev_session_token: Option<Vec<u8>>,
    /// Revoked Devices are refused.
    pub revoked: bool,
}

/// Server-authoritative resume state of one Volume (goes into `HelloReply`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeResume {
    /// Agent-assigned Volume id.
    pub volume_id: u64,
    /// Last applied Cursor (empty if none).
    pub cursor: Vec<u8>,
    /// Last applied Batch sequence number.
    pub last_seq: u64,
}

impl Catalog {
    /// Id of the User `name`, creating it if needed. The first User created is admin (D9).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn ensure_user(&self, name: &str) -> Result<i64, CatalogError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO users(name, is_admin)
             VALUES (?1, NOT EXISTS (SELECT 1 FROM users))",
            [name],
        )?;
        Ok(self
            .conn
            .query_row("SELECT id FROM users WHERE name = ?1", [name], |r| r.get(0))?)
    }

    /// Registers an enrolled Device with its Device Credential public key.
    ///
    /// # Errors
    /// SQLite errors (e.g. the key is already registered).
    pub fn register_device(
        &self,
        owner_id: i64,
        name: &str,
        public_key: &[u8],
        now_ns: i64,
    ) -> Result<DeviceId, CatalogError> {
        self.conn.execute(
            "INSERT INTO devices(owner_id, name, public_key, created_ns) VALUES (?1, ?2, ?3, ?4)",
            params![owner_id, name, public_key, now_ns],
        )?;
        Ok(DeviceId(self.conn.last_insert_rowid()))
    }

    /// The Device holding this public key, if enrolled.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn device_by_key(&self, public_key: &[u8]) -> Result<Option<Device>, CatalogError> {
        Ok(self
            .conn
            .query_row(
                "SELECT id, owner_id, name, install_nonce, session_token, revoked, prev_session_token
                 FROM devices WHERE public_key = ?1",
                [public_key],
                |r| {
                    Ok(Device {
                        id: DeviceId(r.get(0)?),
                        owner_id: r.get(1)?,
                        name: r.get(2)?,
                        install_nonce: r.get(3)?,
                        session_token: r.get(4)?,
                        revoked: r.get::<_, i64>(5)? != 0,
                        prev_session_token: r.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    /// Records an accepted Session: the new rolling Session Token, the Install Nonce and the time.
    /// The previous token moves along only when `presented` was the current one: an Agent whose
    /// replies got lost twice (it keeps presenting its old token) isn't locked out.
    ///
    /// # Errors
    /// SQLite errors, or [`CatalogError::Unknown`] for an unknown Device.
    pub fn accept_session(
        &self,
        device: DeviceId,
        presented: &[u8],
        next_token: &[u8],
        install_nonce: &[u8],
        now_ns: i64,
    ) -> Result<(), CatalogError> {
        let n = self.conn.execute(
            "UPDATE devices SET
                    prev_session_token = CASE WHEN session_token = ?5 THEN session_token
                                              ELSE prev_session_token END,
                    session_token = ?2, install_nonce = ?3, last_seen_ns = ?4
             WHERE id = ?1",
            params![device.0, next_token, install_nonce, now_ns, presented],
        )?;
        if n == 0 {
            return Err(CatalogError::Unknown("device"));
        }
        Ok(())
    }

    /// Records the Agent build and platform from an accepted Hello.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn set_agent_info(
        &self,
        device: DeviceId,
        agent_version: &str,
        platform: &str,
    ) -> Result<(), CatalogError> {
        self.conn.execute(
            "UPDATE devices SET agent_version = NULLIF(?2, ''), platform = NULLIF(?3, '')
             WHERE id = ?1",
            params![device.0, agent_version, platform],
        )?;
        Ok(())
    }

    /// Records that a Device was connected until now (its Session ended).
    ///
    /// # Errors
    /// SQLite errors.
    pub fn touch_device(&self, device: DeviceId) -> Result<(), CatalogError> {
        self.conn.execute(
            "UPDATE devices SET last_seen_ns = ?2 WHERE id = ?1",
            params![device.0, crate::now_ns()],
        )?;
        Ok(())
    }

    /// Revokes a Device Credential.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn revoke_device(&self, device: DeviceId) -> Result<(), CatalogError> {
        self.conn
            .execute("UPDATE devices SET revoked = 1 WHERE id = ?1", [device.0])?;
        Ok(())
    }

    /// Creates or updates a Volume from a `VolumeAnnounce` and replaces its Volume Properties.
    /// Sync state (Cursor, sequence) is kept.
    ///
    /// # Errors
    /// SQLite errors or an out-of-range id.
    pub fn announce_volume(
        &self,
        device: DeviceId,
        v: &VolumeAnnounce,
    ) -> Result<(), CatalogError> {
        let mount = v.mount_point.as_ref().map(|m| m.bytes.clone());
        let roots = v
            .index_roots
            .iter()
            .map(|r| String::from_utf8_lossy(&r.bytes).into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        let capabilities = v.capabilities.join("\n");
        let volume_id = to_i64(v.volume_id, "volume_id")?;
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO volumes(device_id, volume_id, fingerprint, filesystem, mount_point, volume_path,
                                 index_roots, capabilities, access_tier, announced_ns)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(device_id, volume_id) DO UPDATE SET
               fingerprint = excluded.fingerprint, filesystem = excluded.filesystem,
               mount_point = excluded.mount_point, volume_path = excluded.volume_path,
               index_roots = excluded.index_roots, capabilities = excluded.capabilities,
               access_tier = excluded.access_tier, announced_ns = excluded.announced_ns",
            params![
                device.0,
                volume_id,
                v.fingerprint,
                v.filesystem,
                mount,
                Some(v.volume_path.as_str()).filter(|p| !p.is_empty()),
                Some(roots).filter(|r| !r.is_empty()),
                Some(capabilities).filter(|c| !c.is_empty()),
                Some(v.access_tier.as_str()).filter(|t| !t.is_empty()),
                crate::now_ns(),
            ],
        )?;
        // The announce carries the whole set: keys it no longer has are gone.
        crate::properties::replace(&tx, device, volume_id, &v.properties)?;
        tx.commit()?;
        Ok(())
    }

    /// Resume state for every Volume of a Device.
    ///
    /// # Errors
    /// SQLite errors.
    pub fn resume(&self, device: DeviceId) -> Result<Vec<VolumeResume>, CatalogError> {
        let mut stmt = self.conn.prepare(
            "SELECT volume_id, cursor, last_seq FROM volumes WHERE device_id = ?1 ORDER BY volume_id",
        )?;
        let rows = stmt.query_map([device.0], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<Vec<u8>>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (volume_id, cursor, last_seq) = row?;
            Ok(VolumeResume {
                volume_id: u64::try_from(volume_id)
                    .map_err(|_| CatalogError::OutOfRange("volume_id"))?,
                cursor: cursor.unwrap_or_default(),
                last_seq: u64::try_from(last_seq)
                    .map_err(|_| CatalogError::OutOfRange("last_seq"))?,
            })
        })
        .collect()
    }
}

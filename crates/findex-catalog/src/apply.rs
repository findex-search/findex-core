//! Applying Batches and Reconciles, one SQLite transaction each.

use findex_proto::v1::{Batch, EntryRecord, change};
use rusqlite::{OptionalExtension as _, Transaction, params};

use crate::{Catalog, CatalogError, DeviceId, id_to_i64, to_i64};

const OP_UPSERT: i64 = 1;
const OP_DELETE: i64 = 2;

/// Local IDs of an Entry and everything below it (`?1` device, `?2` volume, `?3` root).
/// `UNION` (not `UNION ALL`) stops on cycles. `CROSS JOIN` fixes the join order: SQLite then looks
/// children up by `entries_parent` (device, volume, parent). With a plain `JOIN` it put `entries`
/// first and scanned the whole Volume per step, about 0.5 s per deleted file at 1.7 M Entries.
pub(crate) const SUBTREE: &str = "WITH RECURSIVE sub(id) AS (
    SELECT ?3
    UNION
    SELECT e.local_id FROM sub CROSS JOIN entries e
      ON e.device_id = ?1 AND e.volume_id = ?2 AND e.parent_local_id = sub.id)";

/// Result of [`Catalog::apply_batch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Applied; the Agent may commit the Batch's Cursor.
    Applied {
        /// Change Log sequence number after this Batch.
        last_change_seq: u64,
    },
    /// Already applied earlier (resent after a lost ack): ack again, change nothing.
    Duplicate,
    /// Sequence jump: Changes may be missing. The Agent must Reconcile.
    Gap {
        /// The sequence number the Catalog expected.
        expected: u64,
    },
}

/// Result of [`Catalog::reconcile_end`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconcileOutcome {
    /// Complete: Entries not seen during the epoch were deleted.
    Completed {
        /// How many Entries were deleted.
        deleted: u64,
    },
    /// The Scan was aborted: nothing was deleted.
    Aborted,
    /// The epoch doesn't match the running Reconcile (stale or unknown): ignored.
    StaleEpoch,
}

impl Catalog {
    /// Applies one Batch atomically, enforcing `seq == last_seq + 1`.
    ///
    /// # Errors
    /// SQLite errors, an unknown Volume, out-of-range ids, or a delete of Local ID 0.
    pub fn apply_batch(
        &mut self,
        device: DeviceId,
        batch: &Batch,
    ) -> Result<ApplyOutcome, CatalogError> {
        let volume = to_i64(batch.volume_id, "volume_id")?;
        let seq = to_i64(batch.seq, "seq")?;
        let tx = self.conn.transaction()?;
        let (last_seq, epoch): (i64, Option<i64>) = tx
            .query_row(
                "SELECT last_seq, reconcile_epoch FROM volumes WHERE device_id = ?1 AND volume_id = ?2",
                params![device.0, volume],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or(CatalogError::Unknown("volume"))?;
        if seq <= last_seq {
            return Ok(ApplyOutcome::Duplicate);
        }
        if seq != last_seq + 1 {
            let expected =
                u64::try_from(last_seq + 1).map_err(|_| CatalogError::OutOfRange("seq"))?;
            return Ok(ApplyOutcome::Gap { expected });
        }
        for c in &batch.changes {
            match &c.kind {
                Some(change::Kind::Upsert(e)) => upsert(&tx, device, volume, e, epoch)?,
                Some(change::Kind::DeleteLocalId(id)) => delete_subtree(&tx, device, volume, *id)?,
                None => {}
            }
        }
        tx.execute(
            "UPDATE volumes SET cursor = ?3, last_seq = ?4, last_synced_ns = ?5
             WHERE device_id = ?1 AND volume_id = ?2",
            params![device.0, volume, batch.cursor, seq, crate::now_ns()],
        )?;
        let last = crate::last_change(&tx)?;
        tx.commit()?;
        Ok(ApplyOutcome::Applied {
            last_change_seq: u64::try_from(last)
                .map_err(|_| CatalogError::OutOfRange("change seq"))?,
        })
    }

    /// Starts a Reconcile of a whole Volume. Upserts until the matching end are stamped with the
    /// epoch. (Scoped Reconciles of one Index Root are not implemented yet.)
    ///
    /// # Errors
    /// SQLite errors or an unknown Volume.
    pub fn reconcile_begin(
        &self,
        device: DeviceId,
        volume_id: u64,
        epoch: u64,
    ) -> Result<(), CatalogError> {
        let n = self.conn.execute(
            "UPDATE volumes SET reconcile_epoch = ?3 WHERE device_id = ?1 AND volume_id = ?2",
            params![
                device.0,
                to_i64(volume_id, "volume_id")?,
                to_i64(epoch, "epoch")?
            ],
        )?;
        if n == 0 {
            return Err(CatalogError::Unknown("volume"));
        }
        Ok(())
    }

    /// Ends a Reconcile. When `complete`, deletes every Entry of the Volume not upserted during
    /// the epoch; when aborted, deletes nothing.
    ///
    /// # Errors
    /// SQLite errors or an unknown Volume.
    pub fn reconcile_end(
        &mut self,
        device: DeviceId,
        volume_id: u64,
        epoch: u64,
        complete: bool,
    ) -> Result<ReconcileOutcome, CatalogError> {
        let volume = to_i64(volume_id, "volume_id")?;
        let epoch = to_i64(epoch, "epoch")?;
        let tx = self.conn.transaction()?;
        let running: Option<i64> = tx
            .query_row(
                "SELECT reconcile_epoch FROM volumes WHERE device_id = ?1 AND volume_id = ?2",
                params![device.0, volume],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(CatalogError::Unknown("volume"))?;
        if running != Some(epoch) {
            return Ok(ReconcileOutcome::StaleEpoch);
        }
        tx.execute(
            "UPDATE volumes SET reconcile_epoch = NULL WHERE device_id = ?1 AND volume_id = ?2",
            params![device.0, volume],
        )?;
        if !complete {
            tx.commit()?;
            return Ok(ReconcileOutcome::Aborted);
        }
        tx.execute(
            "INSERT INTO change_log(device_id, volume_id, local_id, op)
             SELECT device_id, volume_id, local_id, ?4 FROM entries
             WHERE device_id = ?1 AND volume_id = ?2 AND (seen_epoch IS NULL OR seen_epoch != ?3)",
            params![device.0, volume, epoch, OP_DELETE],
        )?;
        let deleted = tx.execute(
            "DELETE FROM entries
             WHERE device_id = ?1 AND volume_id = ?2 AND (seen_epoch IS NULL OR seen_epoch != ?3)",
            params![device.0, volume, epoch],
        )?;
        tx.commit()?;
        Ok(ReconcileOutcome::Completed {
            deleted: u64::try_from(deleted).map_err(|_| CatalogError::OutOfRange("deleted"))?,
        })
    }
}

fn upsert(
    tx: &Transaction<'_>,
    device: DeviceId,
    volume: i64,
    e: &EntryRecord,
    epoch: Option<i64>,
) -> Result<(), CatalogError> {
    let local = id_to_i64(e.local_id);
    let name = e.name.as_ref().ok_or(CatalogError::Unknown("name"))?;
    let a = e.attributes.clone().unwrap_or_default();
    let size = a.size.map(|s| to_i64(s, "size")).transpose()?;
    // A Reconcile sends every Entry, nearly all of them unchanged: those only need their epoch, and
    // neither the Change Log nor the Search Engine has to hear of them.
    let unchanged = tx
        .prepare_cached(
            "SELECT seen_epoch FROM entries
             WHERE device_id = ?1 AND volume_id = ?2 AND local_id = ?3 AND parent_local_id = ?4
               AND name = ?5 AND name_encoding = ?6 AND kind = ?7 AND size IS ?8
               AND mtime_ns IS ?9 AND ctime_ns IS ?10 AND attributes IS ?11 AND mode IS ?12",
        )?
        .query_row(
            params![
                device.0,
                volume,
                local,
                id_to_i64(e.parent_local_id),
                name.bytes,
                name.encoding,
                e.kind,
                size,
                a.date_modified_ns,
                a.date_created_ns,
                a.windows_attributes,
                a.mode,
            ],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?;
    if let Some(seen) = unchanged {
        if seen != epoch {
            tx.prepare_cached(
                "UPDATE entries SET seen_epoch = ?4
                 WHERE device_id = ?1 AND volume_id = ?2 AND local_id = ?3",
            )?
            .execute(params![device.0, volume, local, epoch])?;
        }
        return Ok(());
    }
    tx.prepare_cached(
        "INSERT INTO entries(device_id, volume_id, local_id, parent_local_id, name, name_encoding,
                             kind, size, mtime_ns, ctime_ns, attributes, mode, seen_epoch)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT(device_id, volume_id, local_id) DO UPDATE SET
           parent_local_id = excluded.parent_local_id, name = excluded.name,
           name_encoding = excluded.name_encoding, kind = excluded.kind, size = excluded.size,
           mtime_ns = excluded.mtime_ns, ctime_ns = excluded.ctime_ns,
           attributes = excluded.attributes, mode = excluded.mode, seen_epoch = excluded.seen_epoch",
    )?
    .execute(params![
            device.0,
            volume,
            local,
            id_to_i64(e.parent_local_id),
            name.bytes,
            name.encoding,
            e.kind,
            size,
            a.date_modified_ns,
            a.date_created_ns,
            a.windows_attributes,
            a.mode,
            epoch,
        ])?;
    log(tx, device, volume, local, OP_UPSERT)
}

/// Deletes an Entry and everything below it, logging each deleted Entry.
fn delete_subtree(
    tx: &Transaction<'_>,
    device: DeviceId,
    volume: i64,
    local_id: u64,
) -> Result<(), CatalogError> {
    if local_id == 0 {
        return Err(CatalogError::OutOfRange(
            "delete of local_id 0 (reserved for Index Root parents)",
        ));
    }
    let local = id_to_i64(local_id);
    tx.execute(
        &format!(
            "{SUBTREE} INSERT INTO change_log(device_id, volume_id, local_id, op)
             SELECT ?1, ?2, e.local_id, {OP_DELETE} FROM entries e
             WHERE e.device_id = ?1 AND e.volume_id = ?2 AND e.local_id IN (SELECT id FROM sub)"
        ),
        params![device.0, volume, local],
    )?;
    tx.execute(
        &format!(
            "{SUBTREE} DELETE FROM entries
             WHERE device_id = ?1 AND volume_id = ?2 AND local_id IN (SELECT id FROM sub)"
        ),
        params![device.0, volume, local],
    )?;
    Ok(())
}

fn log(
    tx: &Transaction<'_>,
    device: DeviceId,
    volume: i64,
    local: i64,
    op: i64,
) -> Result<(), CatalogError> {
    tx.prepare_cached(
        "INSERT INTO change_log(device_id, volume_id, local_id, op) VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![device.0, volume, local, op])?;
    Ok(())
}

use findex_proto::v1::{
    Attributes, Batch, Change, EntryKind, EntryRecord, NameEncoding, RawName, VolumeAnnounce,
    change,
};

use super::*;
use findex_proto::v1::property_value::Kind;

const VOL: u64 = 7;

fn setup() -> Result<(Catalog, DeviceId), CatalogError> {
    let cat = Catalog::open_in_memory()?;
    let owner = cat.ensure_user("alex")?;
    let dev = cat.register_device(owner, "laptop", b"pubkey-1", 1)?;
    cat.announce_volume(
        dev,
        &VolumeAnnounce {
            volume_id: VOL,
            ..VolumeAnnounce::default()
        },
    )?;
    Ok((cat, dev))
}

fn rec(local: u64, parent: u64, name: &[u8], kind: EntryKind) -> Change {
    Change {
        kind: Some(change::Kind::Upsert(EntryRecord {
            local_id: local,
            parent_local_id: parent,
            name: Some(RawName {
                bytes: name.to_vec(),
                encoding: NameEncoding::PosixBytes.into(),
            }),
            kind: kind.into(),
            attributes: Some(Attributes {
                size: Some(1),
                ..Attributes::default()
            }),
        })),
    }
}

fn del(local: u64) -> Change {
    Change {
        kind: Some(change::Kind::DeleteLocalId(local)),
    }
}

fn batch(seq: u64, changes: Vec<Change>) -> Batch {
    Batch {
        volume_id: VOL,
        seq,
        changes,
        cursor: format!("c{seq}").into_bytes(),
        agent_time_ns: 0,
    }
}

/// Folder 1 with Files 2 and 3; Folder 4 inside 1 with File 5.
fn tree() -> Vec<Change> {
    vec![
        rec(1, 0, b"docs", EntryKind::Folder),
        rec(2, 1, b"a.txt", EntryKind::File),
        rec(3, 1, b"b.txt", EntryKind::File),
        rec(4, 1, b"sub", EntryKind::Folder),
        rec(5, 4, b"c.txt", EntryKind::File),
    ]
}

#[test]
fn migrates_to_latest() -> Result<(), CatalogError> {
    let (cat, _) = setup()?;
    assert_eq!(cat.schema_version()?, schema::LATEST);
    Ok(())
}

#[test]
fn applies_in_order_and_records_cursor() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    let out = cat.apply_batch(dev, &batch(1, tree()))?;
    assert_eq!(out, ApplyOutcome::Applied { last_change_seq: 5 });
    assert_eq!(cat.entry_count(dev)?, 5);
    assert_eq!(
        cat.resume(dev)?,
        [VolumeResume {
            volume_id: VOL,
            cursor: b"c1".to_vec(),
            last_seq: 1
        }]
    );
    let synced = cat.sources(None)?[0].volumes[0].last_synced_ns;
    assert!(synced.is_some_and(|t| t > 0), "{synced:?}");
    Ok(())
}

#[test]
fn duplicate_batch_is_acked_without_reapplying() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    assert_eq!(
        cat.apply_batch(dev, &batch(1, vec![del(1)]))?,
        ApplyOutcome::Duplicate
    );
    assert_eq!(cat.entry_count(dev)?, 5);
    Ok(())
}

#[test]
fn sequence_jump_is_a_gap_and_changes_nothing() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    assert_eq!(
        cat.apply_batch(dev, &batch(3, vec![del(1)]))?,
        ApplyOutcome::Gap { expected: 2 }
    );
    assert_eq!(cat.entry_count(dev)?, 5);
    assert_eq!(cat.resume(dev)?[0].last_seq, 1);
    Ok(())
}

#[test]
fn rename_and_move_are_upserts() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    // Move c.txt (5) from sub (4) to docs (1) under a new name.
    cat.apply_batch(
        dev,
        &batch(2, vec![rec(5, 1, b"c-renamed.txt", EntryKind::File)]),
    )?;
    assert_eq!(cat.entry_count(dev)?, 5);
    // Deleting sub (4) no longer takes c.txt with it.
    cat.apply_batch(dev, &batch(3, vec![del(4)]))?;
    assert_eq!(cat.entry_count(dev)?, 4);
    Ok(())
}

#[test]
fn deleting_a_folder_deletes_its_subtree_and_logs_each_entry() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    let before = cat.last_change_seq()?;
    cat.apply_batch(dev, &batch(2, vec![del(1)]))?;
    assert_eq!(cat.entry_count(dev)?, 0);
    assert_eq!(cat.last_change_seq()? - before, 5);
    Ok(())
}

#[test]
fn deleting_local_id_zero_is_refused() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    assert!(matches!(
        cat.apply_batch(dev, &batch(1, vec![del(0)])),
        Err(CatalogError::OutOfRange(_))
    ));
    Ok(())
}

#[test]
fn completed_reconcile_deletes_unseen_entries() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    cat.reconcile_begin(dev, VOL, 9)?;
    // The rescan only finds docs (1) and a.txt (2).
    cat.apply_batch(dev, &batch(2, tree().into_iter().take(2).collect()))?;
    assert_eq!(
        cat.reconcile_end(dev, VOL, 9, true)?,
        ReconcileOutcome::Completed { deleted: 3 }
    );
    assert_eq!(cat.entry_count(dev)?, 2);
    Ok(())
}

#[test]
fn aborted_or_stale_reconcile_deletes_nothing() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    cat.reconcile_begin(dev, VOL, 9)?;
    assert_eq!(
        cat.reconcile_end(dev, VOL, 8, true)?,
        ReconcileOutcome::StaleEpoch
    );
    assert_eq!(
        cat.reconcile_end(dev, VOL, 9, false)?,
        ReconcileOutcome::Aborted
    );
    assert_eq!(cat.entry_count(dev)?, 5);
    // After the abort no Reconcile runs, so a late end is stale too.
    assert_eq!(
        cat.reconcile_end(dev, VOL, 9, true)?,
        ReconcileOutcome::StaleEpoch
    );
    Ok(())
}

#[test]
fn non_utf8_names_round_trip_as_bytes() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    let name: &[u8] = b"caf\xe9-\xff.txt"; // Latin-1 bytes, invalid UTF-8
    cat.apply_batch(dev, &batch(1, vec![rec(1, 0, name, EntryKind::File)]))?;
    let stored: Vec<u8> =
        cat.conn
            .query_row("SELECT name FROM entries WHERE local_id = 1", [], |r| {
                r.get(0)
            })?;
    assert_eq!(stored, name);
    Ok(())
}

#[test]
fn unknown_volume_is_an_error() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    let mut b = batch(1, tree());
    b.volume_id = 99;
    assert!(matches!(
        cat.apply_batch(dev, &b),
        Err(CatalogError::Unknown("volume"))
    ));
    Ok(())
}

#[test]
fn sessions_rotate_tokens_and_revocation_sticks() -> Result<(), CatalogError> {
    let (cat, dev) = setup()?;
    cat.accept_session(dev, b"", b"token-2", b"nonce", 5)?;
    let d = cat
        .device_by_key(b"pubkey-1")?
        .ok_or(CatalogError::Unknown("device"))?;
    assert_eq!(d.session_token.as_deref(), Some(&b"token-2"[..]));
    cat.revoke_device(dev)?;
    assert!(cat.device_by_key(b"pubkey-1")?.is_some_and(|d| d.revoked));
    assert!(cat.device_by_key(b"other")?.is_none());
    Ok(())
}

#[test]
fn state_survives_reopen() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("findex-catalog-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("catalog.db");
    let dev = {
        let mut cat = Catalog::open(&path)?;
        let owner = cat.ensure_user("alex")?;
        let dev = cat.register_device(owner, "laptop", b"k", 1)?;
        cat.announce_volume(
            dev,
            &VolumeAnnounce {
                volume_id: VOL,
                ..VolumeAnnounce::default()
            },
        )?;
        cat.apply_batch(dev, &batch(1, tree()))?;
        dev
    };
    let cat = Catalog::open(&path)?;
    assert_eq!(cat.resume(dev)?[0].last_seq, 1);
    assert_eq!(cat.entry_count(dev)?, 5);
    drop(cat);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn refuses_a_newer_schema() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("findex-catalog-new-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("catalog.db");
    rusqlite::Connection::open(&path)?.pragma_update(None, "user_version", 99)?;
    assert!(matches!(
        Catalog::open(&path),
        Err(CatalogError::SchemaTooNew { found: 99, .. })
    ));
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn change_log_and_reads_feed_the_search_engine() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    cat.apply_batch(dev, &batch(2, vec![del(4)]))?;
    let changes = cat.changes_since(0, 100)?;
    assert_eq!(changes.len(), 7); // 5 upserts, then sub (4) and c.txt (5) deleted
    assert!(changes[5].deleted && changes[6].deleted);
    assert_eq!(cat.changes_since(changes[4].seq, 100)?.len(), 2);
    let mut n = 0;
    cat.for_each_entry(|_| n += 1)?;
    assert_eq!(n, 3);
    let a = cat
        .entry(dev, 7, 2)?
        .ok_or(CatalogError::Unknown("entry"))?;
    assert_eq!((a.parent_local_id, a.name.as_slice()), (1, &b"a.txt"[..]));
    assert!(cat.entry(dev, 7, 4)?.is_none());
    assert_eq!(cat.devices()?[0].name, "laptop");
    Ok(())
}

#[test]
fn ntfs_file_ids_above_i64_max_are_stored() -> Result<(), CatalogError> {
    // Regression: an FRN whose reuse counter has the top bit set exceeds i64::MAX.
    let (mut cat, dev) = setup()?;
    let frn: u64 = 0x8001_0000_0000_1234;
    cat.apply_batch(
        dev,
        &batch(1, vec![rec(frn, 0, b"old.log", EntryKind::File)]),
    )?;
    cat.apply_batch(
        dev,
        &batch(2, vec![rec(frn + 1, frn, b"child", EntryKind::File)]),
    )?;
    assert_eq!(cat.entry_count(dev)?, 2);
    cat.apply_batch(dev, &batch(3, vec![del(frn)]))?;
    assert_eq!(cat.entry_count(dev)?, 0);
    Ok(())
}

#[test]
fn passwords_tokens_and_one_time_enrollment() -> Result<(), CatalogError> {
    let (mut cat, _) = setup()?;
    let id = cat.set_password("sam", "$argon2id$fake")?;
    assert_eq!(
        cat.password_of("sam")?,
        Some((id, "$argon2id$fake".to_owned()))
    );
    assert_eq!(cat.password_of("nobody")?, None);
    cat.add_api_token(id, "cli", b"hash-1", 1)?;
    assert_eq!(cat.user_by_token(b"hash-1")?, Some(id));
    assert_eq!(cat.user_by_token(b"hash-2")?, None);

    cat.add_enrollment(id, "phone", b"secret-hash", 100)?;
    assert_eq!(
        cat.redeem_enrollment(b"secret-hash", b"key-x", 200)?,
        EnrollOutcome::Refused
    ); // expired
    cat.add_enrollment(id, "phone", b"secret-2", 1_000)?;
    let EnrollOutcome::Enrolled(dev) = cat.redeem_enrollment(b"secret-2", b"key-x", 500)? else {
        return Err(CatalogError::Unknown("enrollment"));
    };
    assert!(
        cat.device_by_key(b"key-x")?
            .is_some_and(|d| d.id == dev && d.owner_id == id)
    );
    assert_eq!(
        cat.redeem_enrollment(b"secret-2", b"key-y", 600)?,
        EnrollOutcome::Refused
    ); // used
    Ok(())
}

/// Regression: the subtree walk must look children up by parent, not scan the Volume per step
/// (a scan made each journal delete cost ~0.5 s on a 1.7 M-Entry Catalog).
#[test]
fn subtree_delete_uses_the_parent_index() -> Result<(), CatalogError> {
    let (cat, _) = setup()?;
    let sql = format!(
        "EXPLAIN QUERY PLAN {} DELETE FROM entries
         WHERE device_id = ?1 AND volume_id = ?2 AND local_id IN (SELECT id FROM sub)",
        crate::apply::SUBTREE
    );
    let mut stmt = cat.conn.prepare(&sql)?;
    let plan: Vec<String> = stmt
        .query_map(rusqlite::params![1, 1, 7], |r| r.get::<_, String>(3))?
        .collect::<Result<_, _>>()?;
    assert!(
        plan.iter()
            .any(|l| l.contains("entries_parent") && l.contains("parent_local_id=?")),
        "plan: {plan:?}"
    );
    Ok(())
}

#[test]
fn the_first_user_is_admin_and_the_last_admin_stays() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let first = cat.ensure_user("alex")?;
    let second = cat.ensure_user("sam")?;
    assert!(cat.is_admin(first)?);
    assert!(!cat.is_admin(second)?);
    assert!(!cat.is_admin(999)?, "unknown Users aren't admins");
    assert!(matches!(
        cat.set_admin(first, false),
        Err(CatalogError::LastAdmin)
    ));
    assert!(cat.is_admin(first)?, "the refused change was rolled back");
    cat.set_admin(second, true)?;
    cat.set_admin(first, false)?;
    assert!(!cat.is_admin(first)?);
    Ok(())
}

#[test]
fn lost_replies_dont_lock_a_device_out() -> Result<(), CatalogError> {
    type Tokens = (Option<Vec<u8>>, Option<Vec<u8>>);
    let (cat, dev) = setup()?;
    let tokens = |c: &Catalog| -> Result<Tokens, CatalogError> {
        let d = c
            .device_by_key(b"pubkey-1")?
            .ok_or(CatalogError::Unknown("device"))?;
        Ok((d.session_token, d.prev_session_token))
    };
    cat.accept_session(dev, b"", b"t0", b"n", 1)?;
    // The Agent holds t0; two handshakes whose replies it never received.
    cat.accept_session(dev, b"t0", b"n1", b"n", 2)?;
    cat.accept_session(dev, b"t0", b"n2", b"n", 3)?;
    assert_eq!(
        tokens(&cat)?,
        (Some(b"n2".to_vec()), Some(b"t0".to_vec())),
        "t0 stays the fallback"
    );
    Ok(())
}

#[test]
fn sources_list_devices_with_owner_and_volumes() -> Result<(), CatalogError> {
    let (cat, dev) = setup()?;
    let other = cat.ensure_user("sam")?;
    cat.register_device(other, "phone", b"pubkey-2", 1)?;
    let all = cat.sources(None)?;
    assert_eq!(all.len(), 2);
    let laptop = all.iter().find(|d| d.id == dev).expect("laptop listed");
    assert_eq!(laptop.owner, "alex");
    assert_eq!(laptop.volumes.len(), 1);
    assert!(cat.set_volume_hidden(dev, VOL.cast_signed(), true)?);
    assert_eq!(cat.hidden_volumes()?, [(dev, VOL.cast_signed())]);
    assert!(
        cat.sources(None)?
            .iter()
            .any(|d| d.volumes.iter().any(|v| v.hidden))
    );
    assert!(!cat.set_volume_hidden(dev, 999, true)?);
    assert_eq!(cat.push_endpoint(dev)?, None);
    cat.set_push_endpoint(dev, Some("https://ntfy.example/upABC?up=1"))?;
    assert_eq!(
        cat.push_endpoint(dev)?.as_deref(),
        Some("https://ntfy.example/upABC?up=1")
    );
    // The Index Roots announced are listed, so an SD card shows as itself, not its Mount Point.
    let root = |p: &str| RawName {
        bytes: p.as_bytes().to_vec(),
        encoding: NameEncoding::Utf8.into(),
    };
    cat.announce_volume(
        dev,
        &VolumeAnnounce {
            volume_id: VOL,
            mount_point: Some(root("/storage")),
            index_roots: vec![root("/storage/0F57-08D8")],
            properties: props(&[
                ("partition.label", Kind::Text("TABLET".into())),
                ("partition.total_bytes", Kind::Int(64_000_000_000)),
                ("disk.bus", Kind::Text("sd".into())),
                ("smart.temperature_c", Kind::Float(40.9)),
                ("disk.removable", Kind::Flag(true)),
                ("x.example.code", Kind::Text("0042".into())),
            ]),
            ..VolumeAnnounce::default()
        },
    )?;
    let listed = cat.sources(None)?;
    let vol = &listed.iter().find(|d| d.id == dev).expect("listed").volumes[0];
    assert_eq!(vol.index_roots, ["/storage/0F57-08D8"]);
    assert_eq!(vol.properties.len(), 6);
    assert_eq!(
        vol.properties["smart.temperature_c"].kind,
        Some(Kind::Float(40.9))
    );
    assert_eq!(
        vol.properties["x.example.code"].kind,
        Some(Kind::Text("0042".into())),
        "text stays text"
    );
    assert_eq!(
        vol.properties["disk.removable"].kind,
        Some(Kind::Flag(true))
    );
    // A later announce replaces the whole set.
    cat.announce_volume(
        dev,
        &VolumeAnnounce {
            volume_id: VOL,
            mount_point: Some(root("/storage")),
            properties: props(&[("partition.free_bytes", Kind::Int(5))]),
            ..VolumeAnnounce::default()
        },
    )?;
    let listed = cat.sources(None)?;
    let vol = &listed.iter().find(|d| d.id == dev).expect("listed").volumes[0];
    assert_eq!(
        vol.properties.keys().collect::<Vec<_>>(),
        ["partition.free_bytes"]
    );
    assert_eq!(vol.last_synced_ns, None);
    let own = cat.sources(Some(other))?;
    assert_eq!(
        own.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
        ["phone"]
    );
    Ok(())
}

#[test]
fn forget_volume_deletes_entries_properties_and_changes() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    cat.announce_volume(
        dev,
        &VolumeAnnounce {
            volume_id: VOL,
            properties: props(&[("partition.label", Kind::Text("Old".into()))]),
            ..VolumeAnnounce::default()
        },
    )?;
    let vol = i64::try_from(VOL).unwrap_or_default();
    assert!(cat.forget_volume(dev, vol)?);
    assert_eq!(cat.entry_count(dev)?, 0);
    assert_eq!(cat.changes_since(0, 100)?.len(), 0);
    assert_eq!(cat.volume_properties(dev, vol)?.len(), 0);
    assert_eq!(cat.sources(None)?[0].volumes.len(), 0);
    assert!(!cat.forget_volume(dev, vol)?, "already gone");
    Ok(())
}

#[test]
fn sources_carry_agent_and_announce_facts() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    let before = crate::now_ns();
    cat.set_agent_info(dev, "0.14.0", "linux")?;
    cat.announce_volume(
        dev,
        &VolumeAnnounce {
            volume_id: VOL,
            capabilities: vec!["fanotify".into(), "file_identity".into()],
            access_tier: "admin".into(),
            ..VolumeAnnounce::default()
        },
    )?;
    cat.touch_device(dev)?;
    cat.reconcile_begin(dev, VOL, 7)?;
    let d = &cat.sources(None)?[0];
    assert_eq!(d.agent_version.as_deref(), Some("0.14.0"));
    assert_eq!(d.platform.as_deref(), Some("linux"));
    assert!(d.last_seen_ns.is_some_and(|t| t >= before));
    let v = &d.volumes[0];
    assert_eq!(v.capabilities, ["fanotify", "file_identity"]);
    assert_eq!(v.access_tier.as_deref(), Some("admin"));
    assert!(v.announced_ns.is_some_and(|t| t >= before));
    assert!(v.reconciling);
    cat.reconcile_end(dev, VOL, 7, true)?;
    assert!(!cat.sources(None)?[0].volumes[0].reconciling);
    Ok(())
}

#[test]
fn announced_disks_replace_the_old_list() -> Result<(), CatalogError> {
    let (cat, dev) = setup()?;
    let disk = |id: &str, volumes: Vec<u64>, passed| findex_proto::v1::Disk {
        disk_id: id.into(),
        volume_ids: volumes,
        properties: props(&[("smart.passed", Kind::Flag(passed))]),
    };
    cat.announce_disks(dev, &[disk("OLD", vec![VOL], true)])?;
    cat.announce_disks(
        dev,
        &[disk("PARITY", vec![], true), disk("DATA", vec![VOL], false)],
    )?;
    let disks = &cat.sources(None)?[0].disks;
    let ids: Vec<_> = disks.iter().map(|d| d.disk_id.as_str()).collect();
    assert_eq!(ids, ["DATA", "PARITY"], "the replaced disk is gone");
    assert_eq!(disks[0].volume_ids, [VOL.cast_signed()]);
    assert_eq!(
        disks[0].properties["smart.passed"].kind,
        Some(Kind::Flag(false))
    );
    assert!(disks[1].volume_ids.is_empty() && disks[1].reported_ns > 0);
    Ok(())
}

#[test]
fn the_wal_is_emptied_unless_something_reads() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("findex-wal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("catalog.db");
    let cat = Catalog::open(&path)?;
    let wal = || std::fs::metadata(dir.join("catalog.db-wal")).map(|m| m.len());
    let reader = rusqlite::Connection::open(&path)?;
    cat.ensure_user("alex")?;
    reader.execute_batch("BEGIN; SELECT count(*) FROM users;")?;
    cat.ensure_user("sam")?;
    assert!(!cat.merge_wal()? && wal()? > 0, "a reader needs the log");
    reader.execute_batch("COMMIT")?;
    assert!(cat.merge_wal()?);
    assert_eq!(wal()?, 0);
    drop((cat, reader));
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn unchanged_entries_are_seen_but_not_logged() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    let before = cat.last_change_seq()?;
    cat.reconcile_begin(dev, VOL, 7)?;
    cat.apply_batch(dev, &batch(2, tree()))?;
    assert_eq!(cat.last_change_seq()?, before, "nothing changed");
    // They count as seen: a complete Reconcile deletes none of them.
    let out = cat.reconcile_end(dev, VOL, 7, true)?;
    assert!(matches!(out, ReconcileOutcome::Completed { deleted: 0 }));
    assert_eq!(cat.entry_count(dev)?, 5);
    // A missing value is a value: NULL and a size differ, in both directions.
    let with_size = |size| {
        let mut all = tree();
        if let Some(change::Kind::Upsert(r)) = &mut all[0].kind {
            r.attributes = Some(Attributes {
                size,
                ..Attributes::default()
            });
        }
        all
    };
    cat.apply_batch(dev, &batch(3, with_size(None)))?;
    let none = cat.last_change_seq()?;
    cat.apply_batch(dev, &batch(4, with_size(Some(77))))?;
    assert_eq!(cat.last_change_seq()?, none + 1);
    cat.apply_batch(dev, &batch(5, with_size(Some(77))))?;
    assert_eq!(cat.last_change_seq()?, none + 1);
    cat.apply_batch(dev, &batch(6, with_size(None)))?;
    assert_eq!(cat.last_change_seq()?, none + 2);
    Ok(())
}

#[test]
fn the_change_log_is_trimmed_up_to_what_was_applied() -> Result<(), CatalogError> {
    let (mut cat, dev) = setup()?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    assert_eq!(cat.trim_change_log(3, 2)?, 2);
    assert_eq!(cat.trim_change_log(3, 2)?, 1);
    assert_eq!(cat.trim_change_log(3, 2)?, 0);
    let left: Vec<i64> = cat.changes_since(0, 100)?.iter().map(|c| c.seq).collect();
    assert_eq!(left, [4, 5], "not applied yet");
    assert_eq!(cat.trim_change_log(5, 100)?, 2);
    assert_eq!(cat.last_change_seq()?, 5, "numbers go on");
    cat.apply_batch(dev, &batch(2, vec![del(1)]))?;
    assert_eq!(cat.changes_since(5, 100)?[0].seq, 6);
    Ok(())
}

#[test]
fn a_rebuild_keeps_everything_but_the_change_log() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("findex-rebuild-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("catalog.db");
    let mut cat = Catalog::open(&path)?;
    let alex = cat.ensure_user("alex")?;
    cat.set_user_pref(alex, "filters", "[1]")?;
    let dev = cat.register_device(alex, "laptop", b"pubkey", 1)?;
    cat.announce_volume(
        dev,
        &VolumeAnnounce {
            volume_id: VOL,
            properties: props(&[("partition.label", Kind::Text("0042".into()))]),
            ..VolumeAnnounce::default()
        },
    )?;
    cat.apply_batch(dev, &batch(1, tree()))?;
    let dump = |cat: &Catalog| -> Result<String, CatalogError> {
        let mut rows = Vec::new();
        cat.for_each_entry(|r| rows.push(format!("{r:?}")))?;
        Ok(format!("{rows:?} {:?}", cat.sources(None)?))
    };
    let before = dump(&cat)?;
    assert!(Catalog::rebuild(&path).is_err(), "it is open");
    assert!(!dir.join("catalog.db.new").exists() && !dir.join("catalog.db.old").exists());
    drop(cat);
    std::fs::write(dir.join("catalog.db.new"), "x")?;
    assert!(Catalog::rebuild(&path).is_err(), "an unfinished copy");
    std::fs::remove_file(dir.join("catalog.db.new"))?;
    // Until the new file is in place, nothing can read or write the old one.
    let mut locked = false;
    let r = crate::rebuild::rebuild(&path, || {
        let read = || -> rusqlite::Result<i64> {
            let other = rusqlite::Connection::open(&path)?;
            other.busy_timeout(std::time::Duration::ZERO)?;
            other.query_row("SELECT count(*) FROM entries", [], |r| r.get(0))
        };
        locked = matches!(
            read().map_err(|e| e.sqlite_error_code()),
            Err(Some(rusqlite::ErrorCode::DatabaseBusy))
        );
    })?;
    assert!(locked);
    for left in ["catalog.db-wal", "catalog.db-journal", "catalog.db.new"] {
        assert!(!dir.join(left).exists(), "{left}");
    }
    assert!(r.rows.contains(&("entries".into(), 5)) && r.old.exists());
    let mut cat = Catalog::open(&path)?;
    assert_eq!(dump(&cat)?, before);
    assert_eq!(cat.user_pref(alex, "filters")?.as_deref(), Some("[1]"));
    assert_eq!(cat.changes_since(0, 10)?.len(), 0);
    assert_eq!(cat.last_change_seq()?, 5);
    cat.apply_batch(dev, &batch(2, vec![del(1)]))?;
    assert_eq!(cat.changes_since(5, 10)?.len(), 5);
    drop(cat);
    assert!(
        Catalog::rebuild(&path).is_err(),
        "never overwrites the old file"
    );
    let schema = |p: &std::path::Path| -> rusqlite::Result<Vec<String>> {
        rusqlite::Connection::open(p)?
            .prepare("SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL ORDER BY type, name")?
            .query_map([], |r| r.get(0))?
            .collect()
    };
    assert_eq!(schema(&path)?, schema(&r.old)?);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn user_prefs_round_trip_per_user() -> Result<(), CatalogError> {
    let cat = Catalog::open_in_memory()?;
    let alex = cat.ensure_user("alex")?;
    let sam = cat.ensure_user("sam")?;
    assert_eq!(cat.user_pref(alex, "bookmarks")?, None);
    cat.set_user_pref(alex, "bookmarks", "[1]")?;
    cat.set_user_pref(alex, "bookmarks", "[2]")?;
    assert_eq!(cat.user_pref(alex, "bookmarks")?.as_deref(), Some("[2]"));
    assert_eq!(cat.user_pref(sam, "bookmarks")?, None);
    Ok(())
}

/// A property set from `(key, value)` pairs.
fn props(
    pairs: &[(&str, findex_proto::v1::property_value::Kind)],
) -> std::collections::BTreeMap<String, findex_proto::v1::PropertyValue> {
    pairs
        .iter()
        .map(|(k, v)| {
            (
                (*k).to_owned(),
                findex_proto::v1::PropertyValue {
                    kind: Some(v.clone()),
                },
            )
        })
        .collect()
}

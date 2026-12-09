use findex_catalog::{Catalog, CatalogError, DeviceId};
use findex_proto::v1::{
    Attributes, Batch, Change, EntryKind, EntryRecord, NameEncoding, RawName, VolumeAnnounce,
    change,
};

use super::*;

fn rec(local: u64, parent: u64, name: &str, kind: EntryKind, size: u64) -> Change {
    Change {
        kind: Some(change::Kind::Upsert(EntryRecord {
            local_id: local,
            parent_local_id: parent,
            name: Some(RawName {
                bytes: name.as_bytes().to_vec(),
                encoding: NameEncoding::Utf8.into(),
            }),
            kind: kind.into(),
            attributes: Some(Attributes {
                size: Some(size),
                ..Attributes::default()
            }),
        })),
    }
}

fn batch(seq: u64, changes: Vec<Change>) -> Batch {
    Batch {
        volume_id: 1,
        seq,
        changes,
        cursor: Vec::new(),
        agent_time_ns: 0,
    }
}

fn device(
    cat: &Catalog,
    owner: &str,
    name: &str,
    key: &[u8],
    mount: &str,
) -> Result<DeviceId, CatalogError> {
    let o = cat.ensure_user(owner)?;
    let d = cat.register_device(o, name, key, 1)?;
    let announce = VolumeAnnounce {
        volume_id: 1,
        mount_point: Some(RawName {
            bytes: mount.as_bytes().to_vec(),
            encoding: NameEncoding::Utf8.into(),
        }),
        ..VolumeAnnounce::default()
    };
    cat.announce_volume(d, &announce)?;
    Ok(d)
}

fn names(r: &SearchResult) -> Vec<&str> {
    r.hits.iter().map(|h| h.name.as_str()).collect()
}

fn query(text: &str) -> Query {
    Query {
        text: text.into(),
        count: 100,
        ..Query::default()
    }
}

#[test]
fn loads_searches_and_builds_display_paths() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let pc = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    cat.apply_batch(
        pc,
        &batch(
            1,
            vec![
                rec(1, 0, "Users", EntryKind::Folder, 0),
                rec(2, 1, "alex", EntryKind::Folder, 0),
                rec(3, 2, "Notes.txt", EntryKind::File, 10),
                rec(4, 2, "photo.JPG", EntryKind::File, 30),
            ],
        ),
    )?;
    let e = Engine::load(&cat)?;
    assert_eq!(e.len(), 4);
    let r = e.search(&query("notes"));
    assert_eq!(r.total, 1);
    assert_eq!(
        r.hits[0],
        Hit {
            device_id: pc.0,
            device: "pc".into(),
            parent_path: "C:\\Users\\alex".into(),
            name: "Notes.txt".into(),
            folder: false,
            size: Some(10),
            mtime_ns: None,
        }
    );
    assert_eq!(
        r.matched,
        Counts {
            items: 1,
            folders: 0,
            size: 10
        }
    );
    assert_eq!(
        r.indexed,
        Counts {
            items: 4,
            folders: 2,
            size: 40
        }
    );
    Ok(())
}

#[test]
fn sync_applies_later_batches_incrementally() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let nas = device(&cat, "alex", "nas", b"k1", "/mnt/data")?;
    cat.apply_batch(
        nas,
        &batch(
            1,
            vec![
                rec(1, 0, "media", EntryKind::Folder, 0),
                rec(2, 1, "a.mkv", EntryKind::File, 5),
                rec(3, 1, "b.mkv", EntryKind::File, 7),
            ],
        ),
    )?;
    let mut e = Engine::load(&cat)?;
    // Rename b.mkv, delete the folder with a.mkv in it (b moves out first).
    cat.apply_batch(nas, &batch(2, vec![rec(3, 0, "c.mkv", EntryKind::File, 7)]))?;
    cat.apply_batch(
        nas,
        &batch(
            3,
            vec![Change {
                kind: Some(change::Kind::DeleteLocalId(1)),
            }],
        ),
    )?;
    assert_eq!(e.sync(&cat)?, 3); // 1 upsert + 2 deletes (folder and a.mkv)
    let r = e.search(&query("mkv"));
    assert_eq!(names(&r), ["c.mkv"]);
    assert_eq!(r.hits[0].parent_path, "/mnt/data");
    assert_eq!(e.sync(&cat)?, 0);
    Ok(())
}

#[test]
fn sorting_paging_and_terms() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let d = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    cat.apply_batch(
        d,
        &batch(
            1,
            vec![
                rec(1, 0, "b report.pdf", EntryKind::File, 300),
                rec(2, 0, "a report.pdf", EntryKind::File, 100),
                rec(3, 0, "c report.doc", EntryKind::File, 200),
            ],
        ),
    )?;
    let e = Engine::load(&cat)?;
    assert_eq!(
        names(&e.search(&query("report"))),
        ["a report.pdf", "b report.pdf", "c report.doc"]
    );
    assert_eq!(
        names(&e.search(&query("REPORT pdf"))),
        ["a report.pdf", "b report.pdf"]
    );
    let by_size = Query {
        sort: Sort::Size,
        descending: true,
        ..query("report")
    };
    assert_eq!(
        names(&e.search(&by_size)),
        ["b report.pdf", "c report.doc", "a report.pdf"]
    );
    let page = Query {
        offset: 1,
        count: 1,
        ..query("report")
    };
    let r = e.search(&page);
    assert_eq!((r.total, names(&r)), (3, vec!["b report.pdf"]));
    Ok(())
}

#[test]
fn owner_filter_hides_other_users_devices() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let a = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    let b = device(&cat, "sam", "laptop", b"k2", "D:\\")?;
    cat.apply_batch(
        a,
        &batch(1, vec![rec(1, 0, "alex.txt", EntryKind::File, 1)]),
    )?;
    cat.apply_batch(b, &batch(1, vec![rec(1, 0, "sam.txt", EntryKind::File, 1)]))?;
    let e = Engine::load(&cat)?;
    assert_eq!(e.search(&query("txt")).total, 2);
    let alex = cat.ensure_user("alex")?;
    assert_eq!(
        names(&e.search(&Query {
            owner: Some(alex),
            ..query("txt")
        })),
        ["alex.txt"]
    );
    Ok(())
}

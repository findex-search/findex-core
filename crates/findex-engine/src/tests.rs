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
    let r = e.search(&query("notes")).expect("valid query");
    assert_eq!(r.total, 1);
    assert_eq!(
        r.hits[0],
        Hit {
            device_id: pc.0,
            volume_id: 1,
            local_id: 3,
            device: "pc".into(),
            parent_path: "C:\\Users\\alex".into(),
            name: "Notes.txt".into(),
            folder: false,
            size: Some(10),
            mtime_ns: None,
            volume_parent_path: None,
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
    let r = e.search(&query("mkv")).expect("valid query");
    assert_eq!(names(&r), ["c.mkv"]);
    assert_eq!(r.hits[0].parent_path, "/mnt/data");
    assert_eq!(e.sync(&cat)?, 0);
    Ok(())
}

#[test]
fn forget_volume_drops_its_entries() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let nas = device(&cat, "alex", "nas", b"k1", "/mnt/data")?;
    let pc = device(&cat, "alex", "pc", b"k2", "C:")?;
    cat.apply_batch(nas, &batch(1, vec![rec(1, 0, "a.mkv", EntryKind::File, 5)]))?;
    cat.apply_batch(pc, &batch(1, vec![rec(1, 0, "b.mkv", EntryKind::File, 7)]))?;
    let mut e = Engine::load(&cat)?;
    assert!(cat.forget_volume(nas, 1)?);
    assert_eq!(e.forget_volume(&cat, nas.0, 1)?, 1);
    let r = e.search(&query("mkv")).expect("valid query");
    assert_eq!(names(&r), ["b.mkv"]);
    assert!(!e.volume_counts().contains_key(&(nas.0, 1)));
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
        names(&e.search(&query("report")).expect("valid query")),
        ["a report.pdf", "b report.pdf", "c report.doc"]
    );
    assert_eq!(
        names(&e.search(&query("REPORT pdf")).expect("valid query")),
        ["a report.pdf", "b report.pdf"]
    );
    let by_size = Query {
        sort: Sort::Size,
        descending: true,
        ..query("report")
    };
    assert_eq!(
        names(&e.search(&by_size).expect("valid query")),
        ["b report.pdf", "c report.doc", "a report.pdf"]
    );
    let page = Query {
        offset: 1,
        count: 1,
        ..query("report")
    };
    let r = e.search(&page).expect("valid query");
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
    assert_eq!(e.search(&query("txt")).expect("valid query").total, 2);
    let alex = cat.ensure_user("alex")?;
    assert_eq!(
        names(
            &e.search(&Query {
                owner: Some(alex),
                ..query("txt")
            })
            .expect("valid query")
        ),
        ["alex.txt"]
    );
    Ok(())
}

fn found_in(e: &Engine, q: &str) -> Vec<String> {
    names(&e.search(&query(q)).expect("valid query"))
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

#[test]
fn query_syntax_end_to_end() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let pc = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    let nas = device(&cat, "alex", "nas", b"k2", "/srv")?;
    cat.apply_batch(
        pc,
        &batch(
            1,
            vec![
                rec(1, 0, "Users", EntryKind::Folder, 0),
                rec(2, 1, "alex", EntryKind::Folder, 0),
                rec(3, 2, "Downloads", EntryKind::Folder, 0),
                rec(4, 3, "song.mp3", EntryKind::File, 5 * 1024 * 1024),
                rec(5, 3, "Setup.EXE", EntryKind::File, 2 * 1024 * 1024 * 1024),
                rec(6, 2, "notes.txt", EntryKind::File, 100),
                rec(7, 2, "song.mp3.txt", EntryKind::File, 10),
            ],
        ),
    )?;
    cat.apply_batch(
        nas,
        &batch(1, vec![rec(1, 0, "music.flac", EntryKind::File, 0)]),
    )?;
    let e = Engine::load(&cat)?;
    let found = |q: &str| {
        let mut r = names(&e.search(&query(q)).expect("valid query"))
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>();
        r.sort();
        r
    };
    assert_eq!(found("*.mp3"), ["song.mp3"]);
    assert_eq!(found("song !txt"), ["song.mp3"]);
    assert_eq!(found("ext:mp3;flac"), ["music.flac", "song.mp3"]);
    assert_eq!(found("audio:"), ["music.flac", "song.mp3"]);
    assert_eq!(found("exe: | notes"), ["Setup.EXE", "notes.txt"]);
    assert_eq!(found("size:>1gb"), ["Setup.EXE"]);
    assert_eq!(found("size:empty"), ["music.flac"]);
    assert_eq!(found("\\downloads\\ file:"), ["Setup.EXE", "song.mp3"]);
    assert_eq!(found("folder: alex"), ["alex"]);
    assert_eq!(
        found("parent:c:\\users\\alex"),
        ["Downloads", "notes.txt", "song.mp3.txt"]
    );
    assert_eq!(found("case:setup"), Vec::<String>::new());
    assert_eq!(found("case:Setup"), ["Setup.EXE"]);
    assert_eq!(found("device:nas"), ["music.flac"]);
    assert_eq!(found("root:"), ["Users", "music.flac"]);
    assert_eq!(found("depth:3 file:"), ["notes.txt", "song.mp3.txt"]);
    assert_eq!(found("stem:song ext:txt"), ["song.mp3.txt"]);
    assert_eq!(found("<song | music> !ext:txt"), ["music.flac", "song.mp3"]);
    assert_eq!(found("regex:^s.*3$"), ["song.mp3"]);
    // A regex escape isn't a path separator.
    assert_eq!(found(r"regex:^song\.mp3$"), ["song.mp3"]);
    assert_eq!(found("ww:song"), ["song.mp3", "song.mp3.txt"]);
    assert_eq!(found("count:1 ext:mp3;flac").len(), 1);
    assert!(e.search(&query("content:abc")).is_err());
    let mut e = e;
    cat.set_volume_hidden(nas, 1, true)?;
    e.refresh_meta(&cat)?;
    assert_eq!(found_in(&e, "device:nas"), Vec::<String>::new());
    let per_volume = e.volume_counts();
    assert_eq!(per_volume[&(nas.0, 1)].items, 1);
    assert_eq!(per_volume[&(pc.0, 1)].folders, 3);
    Ok(())
}

#[test]
fn volume_guid_paths_show_and_match() -> Result<(), CatalogError> {
    const GUID: &str = "\\\\?\\Volume{0b0e9a0c-1111-2222-3333-444455556666}\\";
    let mut cat = Catalog::open_in_memory()?;
    let pc = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    cat.announce_volume(
        pc,
        &VolumeAnnounce {
            volume_id: 1,
            mount_point: Some(RawName {
                bytes: b"C:\\".to_vec(),
                encoding: NameEncoding::Utf8.into(),
            }),
            volume_path: GUID.into(),
            ..VolumeAnnounce::default()
        },
    )?;
    cat.apply_batch(
        pc,
        &batch(
            1,
            vec![
                rec(1, 0, "Users", EntryKind::Folder, 0),
                rec(2, 1, "Notes.txt", EntryKind::File, 10),
            ],
        ),
    )?;
    let e = Engine::load(&cat)?;
    let r = e.search(&query("notes")).expect("valid query");
    assert_eq!(
        r.hits[0].volume_parent_path.as_deref(),
        Some("\\\\?\\Volume{0b0e9a0c-1111-2222-3333-444455556666}\\Users")
    );
    // Written in GUID form (any case), a path finds the same Entry.
    let by_guid = query("\"\\\\?\\volume{0B0E9A0C-1111-2222-3333-444455556666}\\users\\\" notes");
    assert_eq!(
        names(&e.search(&by_guid).expect("valid query")),
        ["Notes.txt"]
    );
    assert_eq!(e.get(pc.0, 1, 2).map(|h| h.name), Some("Notes.txt".into()));
    assert!(e.get(pc.0, 1, 99).is_none());
    Ok(())
}

#[test]
fn child_empty_and_dupe_filters() -> Result<(), Box<dyn std::error::Error>> {
    let mut cat = Catalog::open_in_memory()?;
    let pc = device(&cat, "alex", "pc", b"k1", "/")?;
    cat.apply_batch(
        pc,
        &batch(
            1,
            vec![
                rec(1, 0, "photos", EntryKind::Folder, 0),
                rec(2, 1, "a.jpg", EntryKind::File, 1),
                rec(3, 1, "b.jpg", EntryKind::File, 1),
                rec(4, 1, "raw", EntryKind::Folder, 0),
                rec(5, 0, "empty", EntryKind::Folder, 0),
                rec(6, 0, "A.JPG", EntryKind::File, 1),
            ],
        ),
    )?;
    let e = Engine::load(&cat)?;
    let run = |q: &str| -> Result<Vec<String>, QueryError> {
        let mut n: Vec<String> = names(&e.search(&query(q))?)
            .into_iter()
            .map(str::to_owned)
            .collect();
        n.sort();
        Ok(n)
    };
    assert_eq!(run("child:a.jpg")?, ["photos"]);
    assert_eq!(run("child:*.jpg")?, ["photos"]);
    assert_eq!(run("childcount:3")?, ["photos"]);
    assert_eq!(run("childfilecount:2")?, ["photos"]);
    assert_eq!(run("childfoldercount:>0")?, ["photos"]);
    assert_eq!(run("empty:")?, ["empty", "raw"]);
    assert_eq!(run("dupe:")?, ["A.JPG", "a.jpg"]);
    assert_eq!(run("dupe: !a")?, Vec::<String>::new());
    Ok(())
}

#[test]
fn first_n_over_parallel_chunks_keeps_the_smallest() {
    let items: Vec<usize> = (0..400_000).map(|i| (i * 7_919) % 400_000).collect();
    let mut got = super::first_n(items, 1000, &|a: &usize, b: &usize| b.cmp(a));
    got.sort_unstable();
    assert_eq!(got, (399_000..400_000).collect::<Vec<_>>());
}

#[test]
fn index_root_slash_gives_single_slash_paths() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let pi = device(&cat, "alex", "pi", b"k1", "/")?;
    cat.apply_batch(
        pi,
        &batch(
            1,
            vec![
                rec(2, 0, "/", EntryKind::Folder, 0),
                rec(3, 2, "usr", EntryKind::Folder, 0),
                rec(4, 3, "bin", EntryKind::Folder, 0),
                rec(5, 4, "tool", EntryKind::File, 1),
            ],
        ),
    )?;
    let e = Engine::load(&cat)?;
    let r = e.search(&query("tool")).expect("valid query");
    assert_eq!(r.hits[0].parent_path, "/usr/bin");
    let r = e.search(&query("usr")).expect("valid query");
    assert_eq!(r.hits[0].parent_path, "/");
    let r = e.search(&query("path:/usr/bin/tool")).expect("valid query");
    assert_eq!(names(&r), ["tool"]);
    Ok(())
}

/// A small pseudo-random generator, so a failure repeats.
fn next(seed: &mut u64) -> usize {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    usize::try_from(*seed >> 33).unwrap_or(0)
}

#[test]
fn path_tests_agree_with_the_path_text() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let mounts = ["C:\\", "/", "/mnt/ab", "\\\\nas\\a", ""];
    let words = ["a", "ab", "B", "ba.b", "aa", "\u{e9}a"];
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    for (i, mount) in mounts.iter().enumerate() {
        let d = device(&cat, "alex", mount, &[u8::try_from(i).unwrap_or(0)], mount)?;
        let mut changes = Vec::new();
        for id in 1..=120_u64 {
            let parent = next(&mut seed) as u64 % id;
            let kind = if id < 80 {
                EntryKind::Folder
            } else {
                EntryKind::File
            };
            let parent = if parent >= 80 { 0 } else { parent };
            changes.push(rec(
                id,
                parent,
                words[next(&mut seed) % words.len()],
                kind,
                1,
            ));
        }
        cat.apply_batch(d, &batch(1, changes))?;
    }
    let e = Engine::load(&cat)?;
    let all: Vec<(String, String)> = (0..e.key.len())
        .map(|s| {
            let (parent, sep, _) = e.parent_path(s);
            let name = e.names.display(e.name[s]);
            let full = if parent.is_empty() || parent.ends_with(sep) {
                format!("{parent}{name}")
            } else {
                format!("{parent}{sep}{name}")
            };
            (parent, full)
        })
        .collect();
    let mut needles: Vec<String> = [
        "\\", "/", "/ab/", "nas\\a\\", "c:", "c:\\", "mnt/a", "/mnt", "zz",
    ]
    .map(str::to_owned)
    .into();
    for _ in 0..400 {
        let full: Vec<char> = all[next(&mut seed) % all.len()].1.chars().collect();
        let from = next(&mut seed) % full.len();
        let to = from + 1 + next(&mut seed) % (full.len() - from);
        needles.push(full[from..to].iter().collect());
    }
    for n in &needles {
        for case in [false, true] {
            let fold = |s: &str| if case { s.to_owned() } else { s.to_lowercase() };
            let n = fold(n);
            let sub = query::Pattern::Sub(n.clone());
            let exact = query::Pattern::Exact(n.trim_end_matches(['/', '\\']).to_owned());
            let test = |parent, p| paths::PathTest::new(&e, parent, p, case).expect("prepared");
            let (full, parent, is) = (test(false, &sub), test(true, &sub), test(true, &exact));
            for (s, (dir, path)) in all.iter().enumerate() {
                assert_eq!(
                    full.matches(&e, s),
                    fold(path).contains(&n),
                    "{n:?} in {path:?}"
                );
                let has = fold(dir).contains(&n);
                assert_eq!(parent.matches(&e, s), has, "{n:?} in {dir:?}");
                // `parent:` ignores trailing separators, the Mount Point `/` included.
                let want = n.trim_end_matches(['/', '\\']);
                let same =
                    fold(dir).trim_end_matches('/') == want && !(want.is_empty() && dir.is_empty());
                assert_eq!(is.matches(&e, s), same, "{n:?} is {dir:?}");
            }
        }
    }
    Ok(())
}

#[test]
fn entries_find_a_parent_that_comes_later_or_moves() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let pc = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    let mut e = Engine::load(&cat)?;
    let path = |e: &Engine| {
        let r = e.search(&query("f.txt")).expect("valid query");
        r.hits[0].parent_path.clone()
    };
    cat.apply_batch(pc, &batch(1, vec![rec(9, 5, "f.txt", EntryKind::File, 1)]))?;
    e.sync(&cat)?;
    assert_eq!(path(&e), "C:");
    assert_eq!(e.awaited.len(), 1);
    // It moves on while still waiting: the first parent no longer counts.
    cat.apply_batch(pc, &batch(2, vec![rec(9, 6, "f.txt", EntryKind::File, 1)]))?;
    e.sync(&cat)?;
    assert_eq!(e.awaited.len(), 1, "no longer waits for the first");
    cat.apply_batch(pc, &batch(3, vec![rec(5, 0, "old", EntryKind::Folder, 0)]))?;
    e.sync(&cat)?;
    assert_eq!(path(&e), "C:");
    cat.apply_batch(pc, &batch(4, vec![rec(6, 5, "new", EntryKind::Folder, 0)]))?;
    e.sync(&cat)?;
    assert_eq!(path(&e), "C:\\old\\new");
    assert!(e.orphans.is_empty() && e.awaited.is_empty());
    Ok(())
}

#[test]
fn parent_cycles_end() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let pc = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    cat.apply_batch(
        pc,
        &batch(
            1,
            vec![
                rec(1, 2, "a", EntryKind::Folder, 0),
                rec(2, 1, "b", EntryKind::Folder, 0),
                rec(3, 3, "self", EntryKind::Folder, 0),
            ],
        ),
    )?;
    let e = Engine::load(&cat)?;
    assert_eq!(e.search(&query("path:x\\y")).expect("valid").total, 0);
    assert_eq!(e.search(&query("path:self\\self")).expect("valid").total, 1);
    Ok(())
}

#[test]
fn a_passed_deadline_gives_a_partial_result() -> Result<(), CatalogError> {
    let mut cat = Catalog::open_in_memory()?;
    let pc = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    cat.apply_batch(pc, &batch(1, vec![rec(1, 0, "a", EntryKind::File, 1)]))?;
    let e = Engine::load(&cat)?;
    let q = Query {
        deadline: Some(std::time::Instant::now()),
        ..query("a")
    };
    let r = e.search(&q).expect("valid query");
    assert!(r.partial && r.hits.is_empty());
    assert!(!e.search(&query("a")).expect("valid query").partial);
    Ok(())
}

#[test]
fn the_engine_follows_a_trimmed_and_rebuilt_catalog() -> Result<(), Box<dyn std::error::Error>> {
    let dir = std::env::temp_dir().join(format!("findex-trim-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("catalog.db");
    let mut cat = Catalog::open(&path)?;
    let pc = device(&cat, "alex", "pc", b"k1", "C:\\")?;
    cat.apply_batch(pc, &batch(1, vec![rec(1, 0, "one", EntryKind::File, 1)]))?;
    let found = |e: &Engine, q: &str| e.search(&query(q)).expect("valid query").total;
    let mut e = Engine::load(&cat)?;
    assert_eq!(cat.trim_change_log(e.last_seq(), 100)?, 1);
    cat.apply_batch(pc, &batch(2, vec![rec(2, 0, "two", EntryKind::File, 1)]))?;
    assert_eq!(e.sync(&cat)?, 1);
    assert_eq!((found(&e, "one"), found(&e, "two")), (1, 1));
    drop(cat);
    Catalog::rebuild(&path)?;
    let mut cat = Catalog::open(&path)?;
    let mut e = Engine::load(&cat)?;
    assert_eq!((found(&e, "one"), found(&e, "two")), (1, 1));
    let again = vec![
        rec(1, 0, "one", EntryKind::File, 1),
        rec(3, 0, "three", EntryKind::File, 1),
    ];
    cat.apply_batch(pc, &batch(3, again))?;
    assert_eq!(e.sync(&cat)?, 1, "the unchanged one isn't sent again");
    assert_eq!(found(&e, "three"), 1);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

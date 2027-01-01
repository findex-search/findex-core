//! Rebuilds the Catalog file without its Change Log. Deleting rows only leaves free pages behind,
//! and a `VACUUM` needs room for everything twice. Here everything but the Change Log is copied into
//! a new file beside the old one, which is only read and stays as `<name>.old`. The Change Log isn't
//! needed: a Server loads all Entries at start and reads only what is logged after that.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::{Catalog, CatalogError};

/// What [`Catalog::rebuild`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebuilt {
    /// Rows copied per table.
    pub rows: Vec<(String, u64)>,
    /// The old file.
    pub old: PathBuf,
    /// Sizes of the old and the new file in bytes.
    pub bytes: (u64, u64),
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

impl Catalog {
    /// Replaces the Catalog at `path` with a copy without Change Log. Nothing else may have it open.
    /// On any error the old file is still in place and unchanged.
    ///
    /// # Errors
    /// The Catalog is in use, an old or unfinished copy is in the way, a check of the copy fails, or
    /// SQLite and I/O errors.
    pub fn rebuild(path: &Path) -> Result<Rebuilt, CatalogError> {
        let (new, old) = (beside(path, ".new"), beside(path, ".old"));
        for p in [&new, &old] {
            if p.exists() {
                return Err(CatalogError::Rebuild(format!("{} exists", p.display())));
            }
        }
        if !path.exists() {
            return Err(CatalogError::Rebuild(format!("no {}", path.display())));
        }
        let result = copy(path, &new).and_then(|rows| {
            // A log file left behind would be applied to the new database.
            for log in ["-wal", "-journal"] {
                if size(&beside(path, log)) > 0 || size(&beside(&new, log)) > 0 {
                    return Err(CatalogError::Rebuild("a log file is left over".into()));
                }
            }
            let bytes = (size(path), size(&new));
            std::fs::File::open(&new)?.sync_all()?;
            std::fs::rename(path, &old)?;
            if let Err(e) = std::fs::rename(&new, path) {
                std::fs::rename(&old, path)?;
                return Err(e.into());
            }
            Ok(Rebuilt {
                rows,
                old: old.clone(),
                bytes,
            })
        });
        if result.is_err() {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let _ = std::fs::remove_file(beside(&new, suffix));
            }
        }
        result
    }
}

/// Copies every table but the Change Log from `path` to the new file `new` and checks the copy.
fn copy(path: &Path, new: &Path) -> Result<Vec<(String, u64)>, CatalogError> {
    drop(Catalog::open(path)?); // brings the schema up to date
    drop(Catalog::open(new)?); // the same schema, empty
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    // Fails while anything else has the file open, even an idle Server.
    conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    conn.execute_batch("BEGIN IMMEDIATE; COMMIT;")
        .map_err(|e| CatalogError::Rebuild(format!("the Catalog is in use: {e}")))?;
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let name = new
        .to_str()
        .ok_or_else(|| CatalogError::Rebuild(format!("{} is not valid UTF-8", new.display())))?;
    conn.execute("ATTACH ?1 AS n", [name])?;
    // No safety net for the copy: it is thrown away when anything fails.
    conn.query_row("PRAGMA n.journal_mode = OFF", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA n.synchronous = OFF")?;
    let indexes = strings(
        &conn,
        "SELECT name FROM n.sqlite_schema WHERE type = 'index' AND sql IS NOT NULL",
    )?;
    let create = strings(
        &conn,
        "SELECT sql FROM n.sqlite_schema WHERE type = 'index' AND sql IS NOT NULL",
    )?;
    conn.execute_batch("BEGIN")?;
    // Filling first and indexing after is much faster than keeping the index sorted.
    for i in &indexes {
        conn.execute_batch(&format!("DROP INDEX n.\"{i}\""))?;
    }
    let tables = strings(
        &conn,
        "SELECT name FROM main.sqlite_schema
         WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name != 'change_log'
         ORDER BY name",
    )?;
    let mut rows = Vec::new();
    for t in &tables {
        let columns = strings(
            &conn,
            &format!("SELECT '\"' || name || '\"' FROM pragma_table_info('{t}', 'main')"),
        )?
        .join(", ");
        let copied = conn.execute(
            &format!("INSERT INTO n.\"{t}\"({columns}) SELECT {columns} FROM main.\"{t}\""),
            [],
        )?;
        rows.push((t.clone(), copied as u64));
    }
    // Sequence numbers go on where they were: they are never used twice.
    conn.execute_batch(
        "DELETE FROM n.sqlite_sequence;
         INSERT INTO n.sqlite_sequence(name, seq) SELECT name, seq FROM main.sqlite_sequence;",
    )?;
    for sql in &create {
        let sql = sql.replacen("CREATE INDEX ", "CREATE INDEX n.", 1);
        conn.execute_batch(&sql)?;
    }
    conn.execute_batch("COMMIT")?;
    check(&conn, &rows, indexes.len())?;
    conn.execute_batch("DETACH n")?;
    conn.close().map_err(|(_, e)| e)?;
    let conn = Connection::open(new)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.close().map_err(|(_, e)| e)?;
    Ok(rows)
}

fn check(conn: &Connection, rows: &[(String, u64)], indexes: usize) -> Result<(), CatalogError> {
    let wrong = |what: String| Err(CatalogError::Rebuild(format!("the copy is wrong: {what}")));
    for (t, copied) in rows {
        for db in ["main", "n"] {
            let n: i64 =
                conn.query_row(&format!("SELECT count(*) FROM {db}.\"{t}\""), [], |r| {
                    r.get(0)
                })?;
            if u64::try_from(n).ok() != Some(*copied) {
                return wrong(format!("{db}.{t} has {n} rows, copied {copied}"));
            }
        }
    }
    let quick: String = conn.query_row("PRAGMA n.quick_check(1)", [], |r| r.get(0))?;
    if quick != "ok" {
        return wrong(quick);
    }
    if conn
        .prepare("PRAGMA n.foreign_key_check")?
        .query([])?
        .next()?
        .is_some()
    {
        return wrong("a reference points nowhere".into());
    }
    let made: i64 = conn.query_row(
        "SELECT count(*) FROM n.sqlite_schema WHERE type = 'index' AND sql IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    if usize::try_from(made).ok() != Some(indexes) {
        return wrong("an index is missing".into());
    }
    Ok(())
}

fn strings(conn: &Connection, sql: &str) -> Result<Vec<String>, CatalogError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

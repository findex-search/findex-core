//! Rebuilds the Catalog file without its Change Log. Deleting rows only leaves free pages behind,
//! and a `VACUUM` needs room for everything twice. Here everything but the Change Log is copied into
//! a new file beside the old one, which is only read and stays as `<name>.old`. The Change Log isn't
//! needed: a Server loads all Entries at start and reads only what is logged after that.

use std::path::{Path, PathBuf};

use rusqlite::Connection;

use crate::{Catalog, CatalogError, schema};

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
    /// Replaces the Catalog at `path` with a copy without Change Log. Nothing else may have it open,
    /// and nothing else can open it until the new file is in place. On any error the old file is
    /// still there with all its content. Sorting needs room for temporary files about the size of
    /// an index where SQLite puts them (`SQLITE_TMPDIR`).
    ///
    /// # Errors
    /// The Catalog is in use or of another schema version, an old or unfinished copy is in the way,
    /// a check of the copy fails, or SQLite and I/O errors.
    pub fn rebuild(path: &Path) -> Result<Rebuilt, CatalogError> {
        rebuild(path, || ())
    }
}

/// `before_swap` runs when the copy is finished and the old file is still locked (for tests).
pub(crate) fn rebuild(path: &Path, before_swap: impl FnOnce()) -> Result<Rebuilt, CatalogError> {
    let (new, old) = (beside(path, ".new"), beside(path, ".old"));
    if old.exists() {
        return Err(CatalogError::Rebuild(format!(
            "{} exists: move or delete it first",
            old.display()
        )));
    }
    if new.exists() {
        return Err(CatalogError::Rebuild(format!(
            "{} is left from an interrupted run: delete it first",
            new.display()
        )));
    }
    if !path.exists() {
        return Err(CatalogError::Rebuild(format!("no {}", path.display())));
    }
    let result = lock(path).and_then(|conn| {
        let rows = copy(&conn, &new)?;
        // Out of WAL mode, so that no log file of this name is left, or removed after the swap. The
        // file stays locked until `conn` is dropped.
        let mode: String = conn.query_row("PRAGMA main.journal_mode = MEMORY", [], |r| r.get(0))?;
        if mode != "memory" {
            return Err(CatalogError::Rebuild(format!("journal mode stays {mode}")));
        }
        conn.execute_batch("BEGIN EXCLUSIVE; COMMIT;")?;
        for log in ["-wal", "-journal"] {
            if beside(path, log).exists() || size(&beside(&new, log)) > 0 {
                return Err(CatalogError::Rebuild("a log file is left over".into()));
            }
        }
        before_swap();
        let bytes = (size(path), size(&new));
        // A second name for the old file first, then one atomic step: there is always a Catalog.
        std::fs::hard_link(path, &old)?;
        if let Err(e) = std::fs::rename(&new, path) {
            std::fs::remove_file(&old)?;
            return Err(e.into());
        }
        drop(conn);
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::File::open(dir)?.sync_all()?;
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

/// Opens the Catalog so that nothing else can read or write it until the connection is dropped.
fn lock(path: &Path) -> Result<Connection, CatalogError> {
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(2))?;
    // Fails while anything else has the file open, even an idle Server.
    conn.pragma_update(None, "locking_mode", "EXCLUSIVE")?;
    conn.execute_batch("BEGIN IMMEDIATE; COMMIT;")
        .map_err(|e| CatalogError::Rebuild(format!("the Catalog is in use: {e}")))?;
    let found: u32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if found != schema::LATEST {
        return Err(CatalogError::Rebuild(format!(
            "schema v{found}, this build has v{}: start and stop its server once",
            schema::LATEST
        )));
    }
    Ok(conn)
}

/// Copies every table but the Change Log to the new file `new`, checks the copy and writes it out
/// to the disk.
fn copy(conn: &Connection, new: &Path) -> Result<Vec<(String, u64)>, CatalogError> {
    drop(Catalog::open(new)?); // the same schema, empty
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let name = new
        .to_str()
        .ok_or_else(|| CatalogError::Rebuild(format!("{} is not valid UTF-8", new.display())))?;
    conn.execute("ATTACH ?1 AS n", [name])?;
    // No safety net for the copy: it is thrown away when anything fails.
    conn.query_row("PRAGMA n.journal_mode = OFF", [], |_| Ok(()))?;
    conn.execute_batch("PRAGMA n.synchronous = OFF")?;
    let indexes = strings(
        conn,
        "SELECT name FROM n.sqlite_schema WHERE type = 'index' AND sql IS NOT NULL",
    )?;
    let create = strings(
        conn,
        "SELECT sql FROM n.sqlite_schema WHERE type = 'index' AND sql IS NOT NULL",
    )?;
    conn.execute_batch("BEGIN")?;
    // Filling first and indexing after is much faster than keeping the index sorted.
    for i in &indexes {
        conn.execute_batch(&format!("DROP INDEX n.\"{i}\""))?;
    }
    let tables = strings(
        conn,
        "SELECT name FROM main.sqlite_schema
         WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' AND name != 'change_log'
         ORDER BY name",
    )?;
    let mut rows = Vec::new();
    for t in &tables {
        let columns = strings(
            conn,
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
    check(conn, &rows, indexes.len())?;
    conn.execute_batch("DETACH n")?;
    let made = Connection::open(new)?;
    made.pragma_update(None, "journal_mode", "WAL")?;
    made.close().map_err(|(_, e)| e)?;
    std::fs::File::open(new)?.sync_all()?;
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
    // References that were broken before aren't the copy's fault.
    let broken = |db: &str| {
        strings(
            conn,
            &format!(
                "SELECT \"table\" || ' -> ' || parent FROM pragma_foreign_key_check(NULL, '{db}')"
            ),
        )
    };
    let (before, after) = (broken("main")?, broken("n")?);
    if after.len() > before.len() {
        return wrong(format!("references point nowhere: {}", after[0]));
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

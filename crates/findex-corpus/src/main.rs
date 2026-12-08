//! `findex-corpus <out.tsv> <root>...`: writes one line per Entry under each root:
//! `type<TAB>size<TAB>mtime_unix<TAB>path` with type `f`, `d` or `l`, and `e<TAB><path><TAB><error>`
//! for anything unreadable. Links (incl. junctions and mount points) are listed, never followed.
//! Only reads; refuses to overwrite an existing output file. Paths are escaped (`\\`, `\t`,
//! `\n`, `\r`). Used to build realistic name corpora for `findex-bench`; output contains real
//! paths, so keep it out of git. `FINDEX_CORPUS_MAX` (default 20 000 000) caps the number of
//! lines as a safety net against filesystems that enumerate without end.

use std::fmt::Write as _;
use std::io::{BufWriter, Write};
use std::time::UNIX_EPOCH;

use anyhow::Context as _;
use walkdir::WalkDir;

/// Folders that are system noise or private by nature, skipped entirely.
const SKIP: [&str; 3] = ["System Volume Information", "$Recycle.Bin", "$RECYCLE.BIN"];

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let out = args
        .next()
        .context("usage: findex-corpus <out.tsv> <root>...")?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&out)
        .context("create output (it must not exist yet)")?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    let max: u64 = std::env::var("FINDEX_CORPUS_MAX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000_000);
    let (mut entries, mut errors, mut failed_roots) = (0u64, 0u64, 0u32);
    for root in args {
        let walker = WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !e.file_name().to_str().is_some_and(|n| SKIP.contains(&n)));
        for item in walker {
            if entries + errors >= max {
                eprintln!("stopped at FINDEX_CORPUS_MAX={max}");
                break;
            }
            let e = match item {
                Ok(e) => e,
                Err(err) => {
                    errors += 1;
                    let path = err
                        .path()
                        .map(|p| escape(&p.to_string_lossy()))
                        .unwrap_or_default();
                    if err.depth() == 0 {
                        failed_roots += 1;
                    }
                    writeln!(w, "e\t{path}\t{}", escape(&err.to_string()))?;
                    continue;
                }
            };
            let ft = e.file_type();
            let kind = if ft.is_symlink() {
                'l'
            } else if ft.is_dir() {
                'd'
            } else {
                'f'
            };
            let (size, mtime) = e.metadata().map_or((0, 0), |m| {
                let t = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs());
                (if kind == 'f' { m.len() } else { 0 }, t)
            });
            let mut line = String::new();
            let _ = write!(
                line,
                "{kind}\t{size}\t{mtime}\t{}",
                escape(&e.path().to_string_lossy())
            );
            writeln!(w, "{line}")?;
            entries += 1;
        }
    }
    w.flush()?;
    eprintln!("entries={entries} errors={errors} failed_roots={failed_roots}");
    anyhow::ensure!(
        failed_roots == 0,
        "{failed_roots} root(s) could not be read"
    );
    Ok(())
}

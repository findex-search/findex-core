//! Loads real file-name corpora written by `findex-corpus` (`type\tsize\tmtime\tpath` per line,
//! parents listed before children) into an [`Arena`], and draws realistic queries from it.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};

use anyhow::Context as _;

use crate::engine::{Arena, KIND_FILE, KIND_FOLDER, RawEntry};
use crate::generate::Rng;

const NS: i64 = 1_000_000_000;
/// Parent of a top-level Entry (the corpus root).
const NO_PARENT: u32 = u32::MAX;

/// Splits a path into (parent path, name), accepting `/` and `\`.
fn split(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches(['/', '\\']);
    match trimmed.rfind(['/', '\\']) {
        Some(i) => (&trimmed[..i], &trimmed[i + 1..]),
        None => ("", trimmed),
    }
}

/// Reverses `findex-corpus` escaping (`\\`, `\t`, `\n`, `\r`).
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(o) => out.push(o),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Appends every corpus file `repeat` times; each copy becomes its own Device.
pub(crate) fn load(files: &[String], repeat: u16) -> anyhow::Result<Arena> {
    let mut arena = Arena::with_capacity(1 << 20);
    let mut device = 0u16;
    for _ in 0..repeat.max(1) {
        for file in files {
            let reader =
                BufReader::new(std::fs::File::open(file).with_context(|| format!("open {file}"))?);
            let mut folders: HashMap<String, u32> = HashMap::new();
            for line in reader.split(b'\n') {
                let line = line?;
                let line = String::from_utf8_lossy(&line);
                let mut cols = line.splitn(4, '\t');
                let (Some(kind), Some(size), Some(mtime), Some(path)) =
                    (cols.next(), cols.next(), cols.next(), cols.next())
                else {
                    continue;
                };
                if kind == "e" {
                    continue;
                }
                let path = unescape(path);
                let path = path.as_str();
                let (parent_path, name) = split(path);
                if name.is_empty() {
                    continue;
                }
                let parent = folders.get(parent_path).copied().unwrap_or(NO_PARENT);
                let is_folder = kind == "d";
                let slot = arena.push(&RawEntry {
                    name: name.to_owned(),
                    parent,
                    kind: if is_folder { KIND_FOLDER } else { KIND_FILE },
                    device,
                    owner: 0,
                    size: size.parse().unwrap_or(0),
                    mtime_ns: mtime.parse::<i64>().unwrap_or(0).saturating_mul(NS),
                    attributes: if is_folder { 0x10 } else { 0x20 },
                })?;
                if is_folder {
                    folders.insert(path.trim_end_matches(['/', '\\']).to_owned(), slot);
                }
            }
            device += 1;
        }
    }
    Ok(arena)
}

/// Realistic needles: a word token (letters/digits, at least 3 bytes) cut from the Name of a
/// random Entry. Mirrors how people search for part of a name they remember.
pub(crate) fn sample_needles(arena: &Arena, count: usize, seed: u64) -> Vec<String> {
    let mut rng = Rng::new(seed);
    let mut out = Vec::with_capacity(count);
    let n = u64::try_from(arena.len()).unwrap_or(1).max(1);
    let mut tries = 0;
    while out.len() < count && tries < count * 50 {
        tries += 1;
        let slot = usize::try_from(rng.below(n)).unwrap_or(0);
        let name = String::from_utf8_lossy(arena.name(slot)).into_owned();
        let tokens: Vec<&str> = name
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| t.len() >= 3)
            .collect();
        if tokens.is_empty() {
            continue;
        }
        let pick = usize::try_from(rng.below(tokens.len() as u64)).unwrap_or(0);
        out.push(tokens[pick].to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::split;

    #[test]
    fn split_handles_both_separators() {
        assert_eq!(split("/mnt/a/b.txt"), ("/mnt/a", "b.txt"));
        assert_eq!(split(r"C:\Users\x\y.doc"), (r"C:\Users\x", "y.doc"));
        assert_eq!(split(r"C:\"), ("", "C:"));
        assert_eq!(split("/mnt/a/"), ("/mnt", "a"));
    }
}

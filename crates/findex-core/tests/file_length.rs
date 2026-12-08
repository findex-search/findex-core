//! Enforces the 1000-line limit for every Rust source file in the workspace (clippy has no
//! file-length lint). Lives here because the workspace root has no package of its own.

use std::path::{Path, PathBuf};

const LIMIT: usize = 1000;

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_files(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

#[test]
fn no_source_file_exceeds_the_line_limit() -> std::io::Result<()> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for krate in std::fs::read_dir(&crates)? {
        let krate = krate?.path();
        for sub in ["src", "tests", "benches", "examples"] {
            let dir = krate.join(sub);
            if dir.is_dir() {
                rust_files(&dir, &mut files)?;
            }
        }
    }
    assert!(
        !files.is_empty(),
        "found no Rust files under {}",
        crates.display()
    );
    let too_long: Vec<String> = files
        .iter()
        .filter_map(|f| {
            let lines = std::fs::read_to_string(f).ok()?.lines().count();
            (lines > LIMIT).then(|| format!("{} ({lines} lines)", f.display()))
        })
        .collect();
    assert!(
        too_long.is_empty(),
        "files over {LIMIT} lines: {too_long:?}"
    );
    Ok(())
}

//! Compiles `proto/findex/v1/*.proto` with `protox` (pure Rust), so no system `protoc` is needed.

use std::path::PathBuf;

const FILES: [&str; 3] = [
    "findex/v1/common.proto",
    "findex/v1/sync.proto",
    "findex/v1/query.proto",
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    let files: Vec<PathBuf> = FILES.iter().map(|f| root.join(f)).collect();
    for file in &files {
        println!("cargo:rerun-if-changed={}", file.display());
    }

    let descriptors = protox::compile(&files, [&root])?;
    prost_build::Config::new()
        // Raw names and Cursors are opaque byte strings; `bytes::Bytes` isn't needed.
        // Ordered maps: Volume Properties encode and list in key order.
        .btree_map(["."])
        .compile_fds(descriptors)?;
    Ok(())
}

//! `findex-bench`: measures the prototype in-RAM Search Engine on synthetic Entries.
//!
//! Usage: `findex-bench <entries> [devices] [snapshot-dir]` (synthetic Entries), or
//! `findex-bench corpus <repeat> <file.tsv>...` (real names from `findex-corpus`). JSON on stdout.
//! Linux only for RSS figures (reads `/proc/self/status`). Set `FINDEX_BENCH_SKIP_SNAPSHOT=1` to skip
//! the snapshot round trip, which roughly doubles peak memory.

mod bench_corpus;
mod bench_index;
mod corpus;
mod engine;
mod generate;
mod index;
mod planner;
mod query;

use std::time::Instant;

use anyhow::{Context as _, Result};
use serde_json::{Value, json};

use engine::{Arena, KIND_FILE, Orderings, RawEntry, merge_into_name_order};

const RUNS: usize = 5;

/// Median wall time of `RUNS` runs, in milliseconds, plus the last result.
pub(crate) fn time_ms<T>(mut f: impl FnMut() -> T) -> (f64, T) {
    let mut times = Vec::with_capacity(RUNS);
    let mut last = None;
    for _ in 0..RUNS {
        let t = Instant::now();
        last = Some(f());
        times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    times.sort_by(f64::total_cmp);
    (times[RUNS / 2], last.unwrap_or_else(f))
}

/// `a / b` for reporting; precision loss above 2^52 bytes is irrelevant here.
#[allow(clippy::cast_precision_loss)]
pub(crate) fn ratio(a: usize, b: usize) -> f64 {
    a as f64 / b.max(1) as f64
}

fn rss_kib(field: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with(field))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

fn queries(arena: &Arena, ord: &Orderings) -> Value {
    let re = planner::build_regex(r"^img_\d{3}7\.(jpg|png)$");
    let mut out = serde_json::Map::new();
    let mut run = |label: &str, order: &[u32], f: &dyn Fn() -> query::Bits| {
        let (ms, (first, total)) = time_ms(|| query::page(arena, order, &f(), 0, 100));
        out.insert(
            label.into(),
            json!({ "median_ms": ms, "total": total, "returned": first.len() }),
        );
    };
    run("name_substring_sorted_by_name", &ord.name, &|| {
        query::name_substring(arena, "report")
    });
    run("name_substring_rare", &ord.name, &|| {
        query::name_substring(arena, "東京")
    });
    run("name_substring_common_sorted_by_mtime", &ord.mtime, &|| {
        query::name_substring(arena, "jpg")
    });
    run("path_substring", &ord.name, &|| {
        query::path_substring(arena, "holiday")
    });
    if let Some(re) = &re {
        run("regex", &ord.name, &|| query::name_regex(arena, re));
    }
    run("size_gt_100mb_ext_mkv_sorted_by_size", &ord.size, &|| {
        query::size_and_ext(arena, 100 << 20, "mkv")
    });
    Value::Object(out)
}

/// Adds `mismatches`: indexed queries whose total differs from the scan's total.
fn with_mismatches(mut indexed: Value, scan: &Value) -> Value {
    let scan_key = |k: &str| {
        if k.starts_with("regex") {
            "regex".to_owned()
        } else {
            k.to_owned()
        }
    };
    let mut bad = Vec::new();
    if let Some(q) = indexed["queries_owner_filtered_first_100"].as_object() {
        for (k, v) in q {
            let s = &scan[scan_key(k)]["total"];
            if &v["total"] != s {
                bad.push(json!({ "query": k, "indexed": v["total"], "scan": s }));
            }
        }
    }
    indexed["mismatches"] = json!(bad);
    indexed
}

fn snapshot(arena: &Arena, ord: &Orderings, dir: &str) -> Result<Value> {
    let path = std::path::Path::new(dir).join("findex-bench.snapshot.zst");
    let t = Instant::now();
    let bytes = postcard::to_stdvec(&(arena, ord)).context("encode snapshot")?;
    let packed = zstd::bulk::compress(&bytes, 1).context("compress snapshot")?;
    std::fs::write(&path, &packed).context("write snapshot")?;
    let write_ms = t.elapsed().as_secs_f64() * 1000.0;

    let t = Instant::now();
    let read = std::fs::read(&path).context("read snapshot")?;
    let raw = zstd::bulk::decompress(&read, bytes.len()).context("decompress snapshot")?;
    let (a, o): (Arena, Orderings) = postcard::from_bytes(&raw).context("decode snapshot")?;
    let load_ms = t.elapsed().as_secs_f64() * 1000.0;
    std::fs::remove_file(&path).ok();
    Ok(json!({
        "raw_bytes": bytes.len(), "compressed_bytes": packed.len(),
        "write_ms": write_ms, "load_ms": load_ms, "roundtrip_ok": a.len() == arena.len() && o.name.len() == ord.name.len(),
    }))
}

fn update(arena: &mut Arena, ord: &Orderings, n: usize) -> Result<Value> {
    let mut rng = generate::Rng::new(7);
    let mut new_slots: Vec<u32> = (0..n)
        .map(|i| {
            arena.push(&RawEntry {
                name: format!("new_file_{i}_{}.txt", rng.below(1000)),
                parent: 0,
                kind: KIND_FILE,
                device: 0,
                owner: 0,
                size: rng.below(1 << 20),
                mtime_ns: 0,
                attributes: 0x20,
            })
        })
        .collect::<Result<_>>()?;
    let t = Instant::now();
    let merged = merge_into_name_order(arena, &ord.name, &mut new_slots);
    Ok(
        json!({ "changes": n, "merge_name_order_ms": t.elapsed().as_secs_f64() * 1000.0, "len": merged.len() }),
    )
}

fn main() -> Result<()> {
    let cli: Vec<String> = std::env::args().skip(1).collect();
    if cli.first().map(String::as_str) == Some("corpus") {
        let repeat: u16 = cli
            .get(1)
            .context("usage: findex-bench corpus <repeat> <file.tsv>...")?
            .parse()?;
        let report = bench_corpus::run(repeat, &cli[2..])?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let mut args = cli.into_iter();
    let entries: usize = args.next().unwrap_or_else(|| "1000000".into()).parse()?;
    let devices: u16 = args.next().unwrap_or_else(|| "6".into()).parse()?;
    let snap_dir = args
        .next()
        .unwrap_or_else(|| std::env::temp_dir().display().to_string());

    let t = Instant::now();
    let mut arena = generate::generate(entries, devices, 42)?;
    let gen_ms = t.elapsed().as_secs_f64() * 1000.0;
    let t = Instant::now();
    let ord = Orderings::build(&arena);
    let sort_ms = t.elapsed().as_secs_f64() * 1000.0;
    let n = arena.len();

    let scan = queries(&arena, &ord);
    let report = json!({
        "entries": n, "devices": devices, "threads": rayon::current_num_threads(),
        "build": { "generate_ms": gen_ms, "orderings_ms": sort_ms },
        "memory": {
            "arena_bytes": arena.heap_bytes(), "orderings_bytes": ord.heap_bytes(),
            "bytes_per_entry": ratio(arena.heap_bytes() + ord.heap_bytes(), n),
            "names_pool_bytes": arena.names.capacity(),
            "rss_kib": rss_kib("VmRSS:"), "peak_rss_kib": rss_kib("VmHWM:"),
        },
        "queries_owner_filtered_first_100": scan.clone(),
        "snapshot": if std::env::var_os("FINDEX_BENCH_SKIP_SNAPSHOT").is_some() {
            json!("skipped (FINDEX_BENCH_SKIP_SNAPSHOT)")
        } else {
            snapshot(&arena, &ord, &snap_dir)?
        },
        "trigram_index": with_mismatches(bench_index::run(&arena, &ord)?, &scan),
        "update": update(&mut arena, &ord, 10_000)?,
    });
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

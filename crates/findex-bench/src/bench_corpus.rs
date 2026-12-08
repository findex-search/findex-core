//! `findex-bench corpus <repeat> <file.tsv>...`: real-name benchmark. Draws realistic needles from
//! the corpus, runs each through the planner and through a full scan, and reports latency
//! percentiles, plan choices and any total mismatch.

use std::time::Instant;

use serde_json::{Value, json};

use crate::engine::Orderings;
use crate::index::{NameIndex, top_k};
use crate::{corpus, planner, query, ratio};

const PAGE: usize = 100;
const QUERIES: usize = 200;

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    // Index rounding is fine for a report.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

pub(crate) fn run(repeat: u16, files: &[String]) -> anyhow::Result<Value> {
    let t = Instant::now();
    let arena = corpus::load(files, repeat)?;
    let load_ms = ms_since(t);
    let t = Instant::now();
    let ord = Orderings::build(&arena);
    let idx = NameIndex::build(&arena, &ord.name)?;
    let build_ms = ms_since(t);
    let n = arena.len();
    let by_name = |a: &u32, b: &u32| {
        arena
            .name(*a as usize)
            .cmp(arena.name(*b as usize))
            .then(a.cmp(b))
    };

    let needles = corpus::sample_needles(&arena, QUERIES, 99);
    let (mut first, mut scan_ms, mut shares) = (Vec::new(), Vec::new(), Vec::new());
    let (mut index_plans, mut mismatches) = (0usize, Vec::new());
    let mut detail: Vec<(f64, Value)> = Vec::new();
    for needle in &needles {
        let lower = needle.to_lowercase();
        let t = Instant::now();
        let (plan, page, total) = planner::substring(
            &arena,
            &idx,
            &planner::PageRequest {
                order: &ord.name,
                needle,
                owner: 0,
                count: PAGE,
            },
            by_name,
        );
        let first_ms = ms_since(t);
        first.push(first_ms);
        let t = Instant::now();
        let bits = query::name_substring(&arena, &lower);
        let scan_total = (0..n)
            .filter(|&i| bits.get(i) && arena.owner[i] == 0)
            .count();
        scan_ms.push(ms_since(t));
        shares.push(ratio(scan_total, n));
        detail.push((first_ms, json!({ "plan": plan.label(), "first_page_ms": first_ms, "share": ratio(scan_total, n), "matches": scan_total, "needle_len": needle.len() })));
        if plan == planner::Plan::Index {
            index_plans += 1;
        }
        // The page must be the true first page by name: compare with the scan's own top-k.
        let all: Vec<u32> = (0..n)
            .filter(|&i| bits.get(i))
            .filter_map(|i| u32::try_from(i).ok())
            .collect();
        let (expected, _) = top_k(all, PAGE, by_name);
        if total.is_some_and(|t| t != scan_total) || page != expected {
            mismatches.push(json!({ "needle": needle, "plan": plan.label(), "total": total, "scan_total": scan_total }));
        }
    }
    detail.sort_by(|a, b| b.0.total_cmp(&a.0));
    for v in [&mut first, &mut scan_ms, &mut shares] {
        v.sort_by(f64::total_cmp);
    }
    Ok(json!({
        "entries": n, "devices": files.len() * usize::from(repeat.max(1)),
        "distinct_names": idx.distinct_names(), "load_ms": load_ms, "build_ms": build_ms,
        "queries": needles.len(), "index_plans": index_plans,
        "match_share": { "p50": percentile(&shares, 0.5), "p90": percentile(&shares, 0.9), "max": percentile(&shares, 1.0) },
        "planned_first_page_ms": { "p50": percentile(&first, 0.5), "p95": percentile(&first, 0.95), "max": percentile(&first, 1.0) },
        "full_scan_ms": { "p50": percentile(&scan_ms, 0.5), "p95": percentile(&scan_ms, 0.95), "max": percentile(&scan_ms, 1.0) },
        "mismatches": mismatches,
        "slowest": detail.into_iter().take(8).map(|(_, v)| v).collect::<Vec<_>>(),
    }))
}

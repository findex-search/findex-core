//! Times the same queries as the scan benchmark, answered through the trigram [`NameIndex`].

use std::time::Instant;

use serde_json::{Value, json};

use crate::engine::{Arena, Orderings};
use crate::index::{NameIndex, top_k};
use crate::planner;
use crate::time_ms;

const PAGE: usize = 100;

// Ties break on the slot, so the returned page is deterministic.
fn by_name(arena: &Arena) -> impl Fn(&u32, &u32) -> std::cmp::Ordering + Sync + '_ {
    move |a, b| {
        arena
            .name(*a as usize)
            .cmp(arena.name(*b as usize))
            .then(a.cmp(b))
    }
}

fn by_mtime(arena: &Arena) -> impl Fn(&u32, &u32) -> std::cmp::Ordering + Sync + '_ {
    move |a, b| {
        arena.mtime_ns[*a as usize]
            .cmp(&arena.mtime_ns[*b as usize])
            .then(a.cmp(b))
    }
}

fn by_size(arena: &Arena) -> impl Fn(&u32, &u32) -> std::cmp::Ordering + Sync + '_ {
    move |a, b| {
        arena.size[*a as usize]
            .cmp(&arena.size[*b as usize])
            .then(a.cmp(b))
    }
}

fn queries(arena: &Arena, idx: &NameIndex) -> Value {
    let mut out = serde_json::Map::new();
    let mut put = |label: &str, (ms, (first, total)): (f64, (Vec<u32>, usize))| {
        out.insert(
            label.into(),
            json!({ "median_ms": ms, "total": total, "returned": first.len() }),
        );
    };
    let sub = |needle: &str| {
        idx.slots(
            arena,
            &idx.names_containing(needle.to_lowercase().as_bytes()),
            0,
        )
    };
    put(
        "name_substring_sorted_by_name",
        time_ms(|| top_k(sub("report"), PAGE, by_name(arena))),
    );
    put(
        "name_substring_rare",
        time_ms(|| top_k(sub("東京"), PAGE, by_name(arena))),
    );
    put(
        "name_substring_common_sorted_by_mtime",
        time_ms(|| top_k(sub("jpg"), PAGE, by_mtime(arena))),
    );
    // Allocated once, outside the timed closure; path_slots leaves it all false again.
    let mut scratch = vec![false; arena.len()];
    put(
        "path_substring",
        time_ms(|| {
            top_k(
                idx.path_slots(arena, b"holiday", 0, &mut scratch),
                PAGE,
                by_name(arena),
            )
        }),
    );
    if let Some(re) = planner::build_regex(r"^img_\d{3}7\.(jpg|png)$") {
        put(
            "regex_with_literal_prefilter",
            time_ms(|| {
                top_k(
                    idx.slots(arena, &idx.names_matching_regex(&re, Some(b"img_")), 0),
                    PAGE,
                    by_name(arena),
                )
            }),
        );
        put(
            "regex_no_prefilter",
            time_ms(|| {
                top_k(
                    idx.slots(arena, &idx.names_matching_regex(&re, None), 0),
                    PAGE,
                    by_name(arena),
                )
            }),
        );
    }
    put(
        "size_gt_100mb_ext_mkv_sorted_by_size",
        time_ms(|| {
            let slots: Vec<u32> = sub(".mkv")
                .into_iter()
                .filter(|&s| {
                    arena.size[s as usize] > 100 << 20 && arena.name(s as usize).ends_with(b".mkv")
                })
                .collect();
            top_k(slots, PAGE, by_size(arena))
        }),
    );
    Value::Object(out)
}

/// Planned queries: the planner picks index or early-exit ordered scan; `first_page_ms` is the
/// time until the first page is ready, `total_ms` the extra time for the exact total when the
/// plan defers it.
fn planned(arena: &Arena, idx: &NameIndex, ord: &Orderings) -> Value {
    let mut out = serde_json::Map::new();
    let cases: [(&str, &str, &[u32], bool); 4] = [
        ("report_by_name", "report", &ord.name, true),
        ("rare_by_name", "東京", &ord.name, true),
        ("common_jpg_by_mtime", "jpg", &ord.mtime, false),
        ("selective_by_name", "budget_meeting", &ord.name, true),
    ];
    for (label, needle, order, by_name_sort) in cases {
        let (ms, (plan, first, total)) = time_ms(|| {
            if by_name_sort {
                planner::substring(
                    arena,
                    idx,
                    &planner::PageRequest {
                        order,
                        needle,
                        owner: 0,
                        count: PAGE,
                    },
                    by_name(arena),
                )
            } else {
                planner::substring(
                    arena,
                    idx,
                    &planner::PageRequest {
                        order,
                        needle,
                        owner: 0,
                        count: PAGE,
                    },
                    by_mtime(arena),
                )
            }
        });
        let total_ms = if total.is_none() {
            let lower = needle.to_lowercase();
            let (t, n) = time_ms(|| {
                let bits = crate::query::name_substring(arena, &lower);
                (0..arena.len())
                    .filter(|&i| bits.get(i) && arena.owner[i] == 0)
                    .count()
            });
            json!({ "total_ms": t, "total": n })
        } else {
            json!({ "total_ms": 0.0, "total": total })
        };
        out.insert(label.into(), json!({
            "plan": plan.label(), "first_page_ms": ms, "returned": first.len(), "deferred_total": total_ms,
        }));
    }
    let pattern = r"^img_\d{3}7\.(jpg|png)$";
    if let Some(re) = planner::build_regex(pattern) {
        let prefix = planner::required_prefix(pattern);
        let (ms, (first, total)) = time_ms(|| {
            top_k(
                idx.slots(arena, &idx.names_matching_regex(&re, prefix.as_deref()), 0),
                PAGE,
                by_name(arena),
            )
        });
        out.insert(
            "regex_auto_prefix".into(),
            json!({
                "prefix": prefix.map(|p| String::from_utf8_lossy(&p).into_owned()),
                "first_page_ms": ms, "total": total, "returned": first.len(),
            }),
        );
    }
    Value::Object(out)
}

/// Builds the index, measures its memory and the indexed queries.
pub(crate) fn run(arena: &Arena, ord: &Orderings) -> anyhow::Result<Value> {
    let t = Instant::now();
    let idx = NameIndex::build(arena, &ord.name)?;
    let build_ms = t.elapsed().as_secs_f64() * 1000.0;
    let parts = idx.bytes();
    let total: usize = parts.iter().map(|(_, b)| b).sum();
    let n = arena.len();
    Ok(json!({
        "build_ms": build_ms,
        "distinct_names": idx.distinct_names(),
        "distinct_ratio": crate::ratio(idx.distinct_names(), n),
        "bytes": parts.iter().map(|(k, b)| ((*k).to_owned(), json!(b))).collect::<serde_json::Map<_, _>>(),
        "bytes_per_entry": crate::ratio(total, n),
        "queries_owner_filtered_first_100": queries(arena, &idx),
        "planned_queries": planned(arena, &idx, ord),
    }))
}

//! Prototype query planner: index for selective queries, early-exit ordered scan for broad ones.

use memchr::memmem;
use rayon::prelude::*;
use regex_syntax::hir::literal::{ExtractKind, Extractor};

use crate::engine::Arena;
use crate::index::{NameIndex, top_k};

/// Default share of all Entries above which a query counts as broad (3 %, tuned on 5.6 M real
/// names: 2-5 % gave the best 95th percentile). Override with
/// `FINDEX_BENCH_BROAD_SHARE` to tune it on a corpus.
pub(crate) const BROAD_SHARE: f64 = 0.03;

fn broad_share() -> f64 {
    std::env::var("FINDEX_BENCH_BROAD_SHARE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(BROAD_SHARE)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Plan {
    /// Trigram index, exact total.
    Index,
    /// Walk the given ordering, stop at the first page; total computed separately (lazily).
    OrderedScan,
}

impl Plan {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::OrderedScan => "ordered_scan_early_exit",
        }
    }
}

/// The broad-query limit in Entries for an arena of `n`.
pub(crate) fn limit(n: usize) -> usize {
    // Precision loss is irrelevant for a threshold.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let l = (n as f64 * broad_share()) as usize;
    l.max(1)
}

pub(crate) fn plan_substring(idx: &NameIndex, needle: &[u8], n: usize) -> Plan {
    match idx.estimate_slots(needle, limit(n)) {
        Some(_) => Plan::Index,
        None => Plan::OrderedScan,
    }
}

/// First page of slots in `order` whose Name contains `needle`, visible to `owner`.
///
/// Scans the ordering in blocks: each block is split across threads, results are kept in
/// order, and scanning stops after the first block that completes the page. Clustered matches
/// (common with real names) no longer force a long single-threaded walk.
pub(crate) fn ordered_scan(
    arena: &Arena,
    order: &[u32],
    needle: &[u8],
    owner: u16,
    count: usize,
) -> Vec<u32> {
    const BLOCK: usize = 1 << 18;
    let finder = memmem::Finder::new(needle);
    let hit =
        |s: u32| arena.owner[s as usize] == owner && finder.find(arena.name(s as usize)).is_some();
    let mut out = Vec::with_capacity(count);
    for block in order.chunks(BLOCK) {
        let found: Vec<Vec<u32>> = block
            .par_chunks(BLOCK / 64)
            .map(|part| part.iter().copied().filter(|&s| hit(s)).collect())
            .collect();
        for s in found.into_iter().flatten() {
            out.push(s);
            if out.len() == count {
                return out;
            }
        }
    }
    out
}

/// One page request: which ordering to page through, what to look for, for whom.
pub(crate) struct PageRequest<'a> {
    pub(crate) order: &'a [u32],
    pub(crate) needle: &'a str,
    pub(crate) owner: u16,
    pub(crate) count: usize,
}

/// Substring query with planning. Returns the plan, the first page and the total if known.
pub(crate) fn substring(
    arena: &Arena,
    idx: &NameIndex,
    req: &PageRequest<'_>,
    cmp: impl Fn(&u32, &u32) -> std::cmp::Ordering + Sync,
) -> (Plan, Vec<u32>, Option<usize>) {
    let needle = req.needle.to_lowercase();
    let plan = plan_substring(idx, needle.as_bytes(), arena.len());
    match plan {
        Plan::Index => {
            let slots = idx.slots(arena, &idx.names_containing(needle.as_bytes()), req.owner);
            let (first, total) = top_k(slots, req.count, cmp);
            (plan, first, Some(total))
        }
        Plan::OrderedScan => (
            plan,
            ordered_scan(arena, req.order, needle.as_bytes(), req.owner, req.count),
            None,
        ),
    }
}

/// Compiles a user regex the way the engine runs it: case-insensitive, against lowercased Names.
pub(crate) fn build_regex(pattern: &str) -> Option<regex::bytes::Regex> {
    regex::bytes::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .ok()
}

/// Longest literal (lowercased) that every match of `pattern` must start with, if any. Parsed
/// case-insensitively like [`build_regex`], so case variants collapse. Used to narrow regex
/// candidates through the trigram index.
pub(crate) fn required_prefix(pattern: &str) -> Option<Vec<u8>> {
    let hir = regex_syntax::ParserBuilder::new()
        .case_insensitive(true)
        .build()
        .parse(pattern)
        .ok()?;
    let seq = Extractor::new().kind(ExtractKind::Prefix).extract(&hir);
    let mut lits: Vec<Vec<u8>> = seq
        .literals()?
        .iter()
        .map(|l| {
            String::from_utf8_lossy(l.as_bytes())
                .to_lowercase()
                .into_bytes()
        })
        .collect();
    lits.sort();
    lits.dedup();
    // A single literal shared by all alternatives; with several, use their common prefix.
    let first = lits.first()?.clone();
    let common = lits.iter().fold(first.len(), |len, l| {
        first
            .iter()
            .zip(l)
            .take(len)
            .take_while(|(a, b)| a == b)
            .count()
    });
    (common >= 3).then(|| first[..common].to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_from_anchored_regex() {
        assert_eq!(
            required_prefix(r"^img_\d{3}7\.(jpg|png)$").as_deref(),
            Some(&b"img_"[..])
        );
        assert_eq!(
            required_prefix(r"^(report|reporting)_x").as_deref(),
            Some(&b"report"[..])
        );
        assert_eq!(required_prefix(r"\d+\.txt$"), None);
        assert_eq!(required_prefix(r"^ab"), None);
    }

    #[test]
    fn prefix_is_case_insensitive() {
        assert_eq!(required_prefix(r"^IMG_\d+").as_deref(), Some(&b"img_"[..]));
        assert_eq!(required_prefix(r"(?i)^img_").as_deref(), Some(&b"img_"[..]));
        assert!(build_regex(r"^IMG_\d+").is_some_and(|re| re.is_match(b"img_12")));
    }

    #[test]
    fn limit_is_at_least_one() {
        assert_eq!(limit(10), 1);
        assert_eq!(limit(1_000_000), 30_000);
    }
}

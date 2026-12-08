//! Query kernels over the [`Arena`]: each returns a match bitset; [`page`] then walks an ordering
//! to produce the first `count` Results plus the total, like a sorted, paged UI query.

use memchr::memmem;
use rayon::prelude::*;
use regex::bytes::Regex;

use crate::engine::Arena;

/// One bit per slot.
pub(crate) struct Bits(Vec<u64>);

impl Bits {
    fn new(n: usize) -> Self {
        Self(vec![0; n.div_ceil(64)])
    }

    fn set(&mut self, i: usize) {
        self.0[i / 64] |= 1 << (i % 64);
    }

    pub(crate) fn get(&self, i: usize) -> bool {
        self.0[i / 64] & (1 << (i % 64)) != 0
    }

    fn from_pred(n: usize, pred: impl Fn(usize) -> bool + Sync) -> Self {
        let words = (0..n.div_ceil(64))
            .into_par_iter()
            .map(|w| {
                let mut word = 0u64;
                for b in 0..64 {
                    let i = w * 64 + b;
                    if i < n && pred(i) {
                        word |= 1 << b;
                    }
                }
                word
            })
            .collect();
        Self(words)
    }
}

/// Substring over Names: one `memmem` pass over the shared pool, in parallel chunks.
pub(crate) fn name_substring(arena: &Arena, needle: &str) -> Bits {
    let needle = needle.to_lowercase();
    let finder = memmem::Finder::new(needle.as_bytes());
    let pool = &arena.names;
    let chunks = rayon::current_num_threads() * 8;
    let step = pool.len().div_ceil(chunks).max(1);
    // Chunk boundaries moved forward to the next name start (after a `\0`).
    let mut bounds: Vec<usize> = (0..=chunks)
        .map(|c| {
            let p = (c * step).min(pool.len());
            pool[p..]
                .iter()
                .position(|&b| b == 0)
                .map_or(pool.len(), |q| (p + q + 1).min(pool.len()))
        })
        .collect();
    bounds[0] = 0;
    bounds.dedup();
    let hits: Vec<Vec<usize>> = bounds
        .par_windows(2)
        .map(|w| {
            finder
                .find_iter(&pool[w[0]..w[1]])
                .map(|off| arena.slot_at_offset(w[0] + off))
                .collect()
        })
        .collect();
    let mut bits = Bits::new(arena.len());
    for slot in hits.into_iter().flatten() {
        bits.set(slot);
    }
    bits
}

/// Path substring, approximated as "the Name of the Entry or of any ancestor Folder contains it".
/// Matches spanning a separator are not found (fine for timing). Relies on parents having lower
/// slots than children, so one forward pass propagates matches down the tree.
pub(crate) fn path_substring(arena: &Arena, needle: &str) -> Bits {
    let mut bits = name_substring(arena, needle);
    for (slot, &parent) in arena.parent.iter().enumerate() {
        if parent != u32::MAX && bits.get(parent as usize) {
            bits.set(slot);
        }
    }
    bits
}

/// Regex over Names, evaluated per Entry in parallel.
pub(crate) fn name_regex(arena: &Arena, re: &Regex) -> Bits {
    Bits::from_pred(arena.len(), |i| re.is_match(arena.name(i)))
}

/// `size:>min` combined with an Extension test (`ext:` Filter).
pub(crate) fn size_and_ext(arena: &Arena, min: u64, ext: &str) -> Bits {
    let suffix = format!(".{ext}");
    Bits::from_pred(arena.len(), |i| {
        arena.size[i] > min && arena.name(i).ends_with(suffix.as_bytes())
    })
}

/// Walks `order`, keeps slots matching `bits` and visible to `owner`, returns
/// `(first count slots, total matches)`.
pub(crate) fn page(
    arena: &Arena,
    order: &[u32],
    bits: &Bits,
    owner: u16,
    count: usize,
) -> (Vec<u32>, usize) {
    let visible = |s: u32| bits.get(s as usize) && arena.owner[s as usize] == owner;
    let total = order.par_iter().filter(|&&s| visible(s)).count();
    let first = order
        .iter()
        .copied()
        .filter(|&s| visible(s))
        .take(count)
        .collect();
    (first, total)
}

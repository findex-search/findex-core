//! Prototype trigram index over **distinct** Names.
//!
//! - Names are deduplicated: `slot_name[slot]` → name id; `name_slots` (CSR) maps back.
//! - For each byte trigram of each distinct lowercase Name, a posting list of name ids,
//!   delta + varint compressed.
//! - Children lists (CSR) let path queries descend from matching Folders only.
//!
//! Queries return matching slots; ranking picks the first page with a top-k selection, so no
//! query walks all Entries unless it matches most of them.

use memchr::memmem;
use rayon::prelude::*;

use crate::engine::{Arena, KIND_FOLDER};

const TRIGRAMS: usize = 1 << 24;

/// Compressed-sparse-row list: `items[off[i]..off[i + 1]]` belongs to key `i`.
#[derive(Default)]
pub(crate) struct Csr {
    pub(crate) off: Vec<u32>,
    pub(crate) items: Vec<u32>,
}

impl Csr {
    pub(crate) fn get(&self, i: usize) -> &[u32] {
        &self.items[self.off[i] as usize..self.off[i + 1] as usize]
    }

    fn bytes(&self) -> usize {
        (self.off.capacity() + self.items.capacity()) * 4
    }

    /// Builds from `len` items, item `i` belonging to key `key(i)`. Uses `off` itself as the fill
    /// cursor (no second offsets array).
    fn from_key_fn(len: usize, key_count: usize, key: impl Fn(usize) -> u32) -> Self {
        let mut off = vec![0u32; key_count + 1];
        for i in 0..len {
            off[key(i) as usize + 1] += 1;
        }
        for i in 0..key_count {
            off[i + 1] += off[i];
        }
        let mut items = vec![0u32; len];
        for i in 0..len {
            let pos = &mut off[key(i) as usize];
            // `len` comes from an Arena, which never exceeds u32::MAX items.
            items[*pos as usize] = u32::try_from(i).unwrap_or(u32::MAX);
            *pos += 1;
        }
        // Each off[k] now holds the end of key k; shift right to get starts again.
        off.rotate_right(1);
        off[0] = 0;
        Self { off, items }
    }
}

pub(crate) struct NameIndex {
    /// Distinct lowercase Names, `\0`-separated.
    pub(crate) pool: Vec<u8>,
    pub(crate) name_start: Vec<u32>,
    pub(crate) slot_name: Vec<u32>,
    pub(crate) name_slots: Csr,
    /// Posting lists by trigram: byte ranges into `postings`.
    tri_off: Vec<u32>,
    postings: Vec<u8>,
    pub(crate) children: Csr,
}

fn trigram(w: &[u8]) -> usize {
    (usize::from(w[0]) << 16) | (usize::from(w[1]) << 8) | usize::from(w[2])
}

fn push_varint(out: &mut Vec<u8>, mut v: u32) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap_or(0) | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap_or(0));
}

fn decode(bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::with_capacity(bytes.len());
    let (mut acc, mut shift, mut prev) = (0u32, 0u32, 0u32);
    for &b in bytes {
        acc |= u32::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            prev += acc;
            out.push(prev);
            acc = 0;
            shift = 0;
        } else {
            shift += 7;
        }
    }
    out
}

/// Sorted-list intersection, galloping through the larger list.
fn intersect(small: &[u32], large: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(small.len());
    let mut lo = 0;
    for &x in small {
        lo += large[lo..].partition_point(|&y| y < x);
        if lo < large.len() && large[lo] == x {
            out.push(x);
        }
    }
    out
}

fn to_u32(x: usize) -> anyhow::Result<u32> {
    u32::try_from(x).map_err(|_| anyhow::anyhow!("{x} exceeds the u32 range of this prototype"))
}

fn varint_len(v: u32) -> u32 {
    match v {
        0..=0x7f => 1,
        0x80..=0x3fff => 2,
        0x4000..=0x1f_ffff => 3,
        0x20_0000..=0xfff_ffff => 4,
        _ => 5,
    }
}

/// Distinct trigrams of one Name, sorted.
fn trigrams_of(name: &[u8], out: &mut Vec<usize>) {
    out.clear();
    out.extend(name.windows(3).map(trigram));
    out.sort_unstable();
    out.dedup();
}

/// Deduplicates Names by walking the name ordering: equal Names are adjacent there, so no
/// hash map is needed. Name ids come out in sorted order.
fn dedup(arena: &Arena, name_order: &[u32]) -> anyhow::Result<(Vec<u8>, Vec<u32>, Vec<u32>)> {
    let mut pool = Vec::new();
    let mut name_start = Vec::new();
    let mut slot_name = vec![0u32; arena.len()];
    let mut prev: Option<&[u8]> = None;
    for &slot in name_order {
        let name = arena.name(slot as usize);
        if prev != Some(name) {
            name_start.push(to_u32(pool.len())?);
            pool.extend_from_slice(name);
            pool.push(0);
            prev = Some(name);
        }
        slot_name[slot as usize] = to_u32(name_start.len() - 1)?;
    }
    name_start.push(to_u32(pool.len())?);
    pool.shrink_to_fit();
    name_start.shrink_to_fit();
    Ok((pool, name_start, slot_name))
}

/// Delta-varint posting lists written straight into their final buffer (two passes, no
/// intermediate `u32` postings).
fn postings(pool: &[u8], name_start: &[u32]) -> anyhow::Result<(Vec<u32>, Vec<u8>)> {
    let names = name_start.len() - 1;
    let name_of = |n: usize| &pool[name_start[n] as usize..name_start[n + 1] as usize - 1];
    let mut last = vec![0u32; TRIGRAMS];
    let mut tri_off = vec![0u32; TRIGRAMS + 1];
    let mut seen = Vec::new();
    for n in 0..names {
        let id = to_u32(n)?;
        trigrams_of(name_of(n), &mut seen);
        for &t in &seen {
            tri_off[t + 1] = tri_off[t + 1]
                .checked_add(varint_len(id - last[t]))
                .ok_or_else(|| anyhow::anyhow!("posting list too long"))?;
            last[t] = id;
        }
    }
    for i in 0..TRIGRAMS {
        tri_off[i + 1] = tri_off[i]
            .checked_add(tri_off[i + 1])
            .ok_or_else(|| anyhow::anyhow!("postings exceed 4 GiB"))?;
    }
    let mut out = vec![0u8; tri_off[TRIGRAMS] as usize];
    let mut cursor = tri_off.clone();
    last.fill(0);
    let mut buf = Vec::with_capacity(5);
    for n in 0..names {
        let id = to_u32(n)?;
        trigrams_of(name_of(n), &mut seen);
        for &t in &seen {
            buf.clear();
            push_varint(&mut buf, id - last[t]);
            let at = cursor[t] as usize;
            out[at..at + buf.len()].copy_from_slice(&buf);
            cursor[t] += to_u32(buf.len())?;
            last[t] = id;
        }
    }
    Ok((tri_off, out))
}

impl NameIndex {
    /// Builds the index. `name_order` is the slots sorted by Name.
    pub(crate) fn build(arena: &Arena, name_order: &[u32]) -> anyhow::Result<Self> {
        let (pool, name_start, slot_name) = dedup(arena, name_order)?;
        let names = name_start.len() - 1;
        let name_slots = Csr::from_key_fn(slot_name.len(), names, |i| slot_name[i]);
        let (tri_off, postings) = postings(&pool, &name_start)?;
        // Children of each Folder. Roots (parent u32::MAX) go under an extra key at the end.
        let root_key = to_u32(arena.len())?;
        let children = Csr::from_key_fn(arena.len(), arena.len() + 1, |i| match arena.parent[i] {
            u32::MAX => root_key,
            p => p,
        });
        Ok(Self {
            pool,
            name_start,
            slot_name,
            name_slots,
            tri_off,
            postings,
            children,
        })
    }

    /// Distinct Names as `u32`; `dedup` built ids with checked conversions, so this fits.
    fn distinct_u32(&self) -> u32 {
        u32::try_from(self.distinct_names()).unwrap_or(u32::MAX)
    }

    pub(crate) fn distinct_names(&self) -> usize {
        self.name_start.len() - 1
    }

    fn name(&self, n: usize) -> &[u8] {
        &self.pool[self.name_start[n] as usize..self.name_start[n + 1] as usize - 1]
    }

    fn posting(&self, t: usize) -> &[u8] {
        &self.postings[self.tri_off[t] as usize..self.tri_off[t + 1] as usize]
    }

    /// Bytes by component.
    pub(crate) fn bytes(&self) -> Vec<(&'static str, usize)> {
        vec![
            (
                "distinct_name_pool",
                self.pool.capacity() + self.name_start.capacity() * 4,
            ),
            ("slot_name", self.slot_name.capacity() * 4),
            ("name_slots", self.name_slots.bytes()),
            ("trigram_offsets", self.tri_off.capacity() * 4),
            ("trigram_postings", self.postings.capacity()),
            ("children", self.children.bytes()),
        ]
    }

    /// Upper bound on the Entries whose Name contains `needle`, or `None` when it exceeds
    /// `limit` or would cost too much to estimate. Intersects the three rarest trigram lists
    /// (as the query itself would), so multi-word needles made of common words are still seen
    /// as selective.
    pub(crate) fn estimate_slots(&self, needle: &[u8], limit: usize) -> Option<usize> {
        // About 8 MiB of postings decode in a few milliseconds; beyond that, treat as broad.
        const DECODE_CAP: usize = 8 << 20;
        if needle.len() < 3 {
            return None;
        }
        let mut lists: Vec<&[u8]> = needle
            .windows(3)
            .map(|w| self.posting(trigram(w)))
            .collect();
        lists.sort_by_key(|l| l.len());
        // For a 3-byte needle the posting list *is* the answer: each posting takes 1-5 bytes, so
        // it names at least len/5 distinct Names, each with an Entry, which proves "broad"
        // without decoding. Longer needles must be intersected first: common trigrams can still
        // combine into a selective needle.
        if lists[0].len() > DECODE_CAP || (needle.len() == 3 && lists[0].len() / 5 > limit) {
            return None;
        }
        let mut cand = decode(lists[0]);
        for l in lists.iter().skip(1).take(2) {
            if cand.is_empty() || l.len() > DECODE_CAP {
                break;
            }
            cand = intersect(&cand, &decode(l));
        }
        let total: usize = cand
            .iter()
            .map(|&n| self.name_slots.get(n as usize).len())
            .sum();
        (total <= limit).then_some(total)
    }

    /// Distinct name ids whose Name contains `needle` (lowercased by the caller).
    pub(crate) fn names_containing(&self, needle: &[u8]) -> Vec<u32> {
        let finder = memmem::Finder::new(needle);
        if needle.len() < 3 {
            return (0..self.distinct_u32())
                .into_par_iter()
                .filter(|&n| finder.find(self.name(n as usize)).is_some())
                .collect();
        }
        let mut lists: Vec<&[u8]> = needle
            .windows(3)
            .map(|w| self.posting(trigram(w)))
            .collect();
        lists.sort_by_key(|l| l.len());
        // The 3 rarest lists narrow candidates enough; memmem confirms.
        let mut cand = decode(lists[0]);
        for l in lists.iter().skip(1).take(2) {
            if cand.is_empty() {
                break;
            }
            cand = intersect(&cand, &decode(l));
        }
        cand.into_par_iter()
            .filter(|&n| finder.find(self.name(n as usize)).is_some())
            .collect()
    }

    /// Distinct name ids matching a regex: prefilter by a required literal when given.
    pub(crate) fn names_matching_regex(
        &self,
        re: &regex::bytes::Regex,
        literal: Option<&[u8]>,
    ) -> Vec<u32> {
        let cands: Vec<u32> = match literal {
            Some(l) => self.names_containing(l),
            None => (0..self.distinct_u32()).collect(),
        };
        cands
            .into_par_iter()
            .filter(|&n| re.is_match(self.name(n as usize)))
            .collect()
    }

    /// Expands name ids to slots visible to `owner`.
    pub(crate) fn slots(&self, arena: &Arena, names: &[u32], owner: u16) -> Vec<u32> {
        names
            .par_iter()
            .flat_map_iter(|&n| self.name_slots.get(n as usize).iter().copied())
            .filter(|&s| arena.owner[s as usize] == owner)
            .collect()
    }

    /// All slots visible to `owner` whose own Name, or an ancestor Folder's Name, contains
    /// `needle`. `scratch` must be all `false` and `arena.len()` long; it is left all `false`.
    pub(crate) fn path_slots(
        &self,
        arena: &Arena,
        needle: &[u8],
        owner: u16,
        scratch: &mut [bool],
    ) -> Vec<u32> {
        let names = self.names_containing(needle);
        let mut out = Vec::new();
        let mut visited = Vec::new();
        let mut stack: Vec<u32> = self.slots(arena, &names, owner);
        while let Some(s) = stack.pop() {
            if std::mem::replace(&mut scratch[s as usize], true) {
                continue;
            }
            visited.push(s);
            if arena.owner[s as usize] == owner {
                out.push(s);
            }
            if arena.kind[s as usize] == KIND_FOLDER {
                stack.extend(self.children.get(s as usize).iter().copied());
            }
        }
        for s in visited {
            scratch[s as usize] = false;
        }
        out
    }
}

/// First `count` slots by `cmp` (a top-k selection), plus the total.
pub(crate) fn top_k(
    mut slots: Vec<u32>,
    count: usize,
    cmp: impl Fn(&u32, &u32) -> std::cmp::Ordering + Sync,
) -> (Vec<u32>, usize) {
    let total = slots.len();
    if slots.len() > count {
        slots.select_nth_unstable_by(count, &cmp);
        slots.truncate(count);
    }
    slots.sort_unstable_by(&cmp);
    (slots, total)
}

//! Prototype in-RAM Search Engine: struct-of-arrays arena, one shared lowercase name pool, and
//! precomputed orderings. Deliberately simple so its costs are easy to reason about.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};

pub(crate) const KIND_FILE: u8 = 1;
pub(crate) const KIND_FOLDER: u8 = 2;

/// One Entry as the generator produces it.
pub(crate) struct RawEntry {
    pub(crate) name: String,
    pub(crate) parent: u32,
    pub(crate) kind: u8,
    pub(crate) device: u16,
    pub(crate) owner: u16,
    pub(crate) size: u64,
    pub(crate) mtime_ns: i64,
    pub(crate) attributes: u32,
}

/// All Entries, column by column. Index = Entry slot (`u32`).
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Arena {
    /// Lowercased UTF-8 names, `\0`-separated so a substring can't span two names.
    pub(crate) names: Vec<u8>,
    pub(crate) name_start: Vec<u32>,
    pub(crate) name_len: Vec<u16>,
    pub(crate) parent: Vec<u32>,
    pub(crate) kind: Vec<u8>,
    pub(crate) device: Vec<u16>,
    pub(crate) owner: Vec<u16>,
    pub(crate) size: Vec<u64>,
    pub(crate) mtime_ns: Vec<i64>,
    pub(crate) attributes: Vec<u32>,
}

impl Arena {
    pub(crate) fn with_capacity(n: usize) -> Self {
        Self {
            names: Vec::with_capacity(n * 16),
            name_start: Vec::with_capacity(n),
            name_len: Vec::with_capacity(n),
            parent: Vec::with_capacity(n),
            kind: Vec::with_capacity(n),
            device: Vec::with_capacity(n),
            owner: Vec::with_capacity(n),
            size: Vec::with_capacity(n),
            mtime_ns: Vec::with_capacity(n),
            attributes: Vec::with_capacity(n),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.parent.len()
    }

    /// Appends an Entry and returns its slot.
    ///
    /// # Errors
    /// Fails past `u32::MAX` Entries or name-pool bytes, or for a Name over 65 535 bytes. This
    /// keeps the invariant every `u32` slot/offset conversion elsewhere relies on.
    pub(crate) fn push(&mut self, e: &RawEntry) -> anyhow::Result<u32> {
        let slot =
            u32::try_from(self.len()).map_err(|_| anyhow::anyhow!("more than u32::MAX Entries"))?;
        let lower = e.name.to_lowercase();
        self.name_start.push(
            u32::try_from(self.names.len()).map_err(|_| anyhow::anyhow!("name pool over 4 GiB"))?,
        );
        self.name_len.push(
            u16::try_from(lower.len()).map_err(|_| anyhow::anyhow!("name over 65535 bytes"))?,
        );
        self.names.extend_from_slice(lower.as_bytes());
        self.names.push(0);
        self.parent.push(e.parent);
        self.kind.push(e.kind);
        self.device.push(e.device);
        self.owner.push(e.owner);
        self.size.push(e.size);
        self.mtime_ns.push(e.mtime_ns);
        self.attributes.push(e.attributes);
        Ok(slot)
    }

    /// Number of Entries as `u32`. Cannot truncate: [`Arena::push`] refuses to grow past it.
    pub(crate) fn len_u32(&self) -> u32 {
        u32::try_from(self.len()).unwrap_or(u32::MAX)
    }

    pub(crate) fn name(&self, slot: usize) -> &[u8] {
        let start = self.name_start[slot] as usize;
        &self.names[start..start + self.name_len[slot] as usize]
    }

    /// Maps each byte offset of `names` back to its slot, for one-pass pool scans.
    /// Uses binary search over `name_start` instead (no extra memory).
    pub(crate) fn slot_at_offset(&self, offset: usize) -> usize {
        // Pool offsets fit in u32: `push` refuses to grow the pool past it.
        let off = u32::try_from(offset).unwrap_or(u32::MAX);
        self.name_start.partition_point(|&s| s <= off) - 1
    }

    /// Bytes held by the columns (capacity, not just length).
    pub(crate) fn heap_bytes(&self) -> usize {
        self.names.capacity()
            + self.name_start.capacity() * 4
            + self.name_len.capacity() * 2
            + self.parent.capacity() * 4
            + self.kind.capacity()
            + self.device.capacity() * 2
            + self.owner.capacity() * 2
            + self.size.capacity() * 8
            + self.mtime_ns.capacity() * 8
            + self.attributes.capacity() * 4
    }
}

/// Precomputed sort orders: slots sorted by a key. 4 bytes per Entry each.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Orderings {
    pub(crate) name: Vec<u32>,
    pub(crate) size: Vec<u32>,
    pub(crate) mtime: Vec<u32>,
}

impl Orderings {
    pub(crate) fn build(arena: &Arena) -> Self {
        let all = || (0..arena.len_u32()).collect::<Vec<u32>>();
        let mut by_name = all();
        // Ties break on the slot so every ordering is deterministic (equal Names are common).
        by_name.par_sort_unstable_by(|&a, &b| {
            arena
                .name(a as usize)
                .cmp(arena.name(b as usize))
                .then(a.cmp(&b))
        });
        let mut by_size = all();
        by_size.par_sort_unstable_by_key(|&s| (arena.size[s as usize], s));
        let mut by_mtime = all();
        by_mtime.par_sort_unstable_by_key(|&s| (arena.mtime_ns[s as usize], s));
        Self {
            name: by_name,
            size: by_size,
            mtime: by_mtime,
        }
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        (self.name.capacity() + self.size.capacity() + self.mtime.capacity()) * 4
    }
}

/// Inserts new slots (already pushed into the arena) into `by_name` with one linear merge:
/// O(n + k log k) instead of a full re-sort. Returns the merged ordering.
pub(crate) fn merge_into_name_order(
    arena: &Arena,
    order: &[u32],
    new_slots: &mut [u32],
) -> Vec<u32> {
    new_slots.sort_unstable_by(|&a, &b| arena.name(a as usize).cmp(arena.name(b as usize)));
    let mut out = Vec::with_capacity(order.len() + new_slots.len());
    let (mut i, mut j) = (0, 0);
    while i < order.len() && j < new_slots.len() {
        if arena.name(order[i] as usize) <= arena.name(new_slots[j] as usize) {
            out.push(order[i]);
            i += 1;
        } else {
            out.push(new_slots[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&order[i..]);
    out.extend_from_slice(&new_slots[j..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> RawEntry {
        RawEntry {
            name: name.into(),
            parent: u32::MAX,
            kind: crate::engine::KIND_FILE,
            device: 0,
            owner: 0,
            size: 1,
            mtime_ns: 1,
            attributes: 0,
        }
    }

    /// Regression: equal Names used to come out in arbitrary order, so an early-exit scan over
    /// the ordering returned a different first page than a top-k selection (found with real
    /// names, where `index.js` & co. repeat).
    #[test]
    fn orderings_break_ties_by_slot() -> anyhow::Result<()> {
        let mut arena = Arena::with_capacity(8);
        for name in ["b", "a", "b", "a", "b", "a"] {
            arena.push(&entry(name))?;
        }
        let ord = Orderings::build(&arena);
        assert_eq!(ord.name, [1, 3, 5, 0, 2, 4]);
        assert_eq!(ord.size, [0, 1, 2, 3, 4, 5]);
        assert_eq!(ord.mtime, [0, 1, 2, 3, 4, 5]);
        Ok(())
    }

    #[test]
    fn push_rejects_names_over_65535_bytes() {
        let mut arena = Arena::with_capacity(1);
        assert!(arena.push(&entry(&"x".repeat(70_000))).is_err());
    }
}

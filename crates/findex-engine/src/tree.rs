//! Parent → children lists and Name counts, built once per change for the Filters that look at
//! a Folder's content or at other Entries: `child:`, `childcount:`, `childfilecount:`,
//! `childfoldercount:`, `empty:` and `dupe:` (as in the Everything app).

use std::collections::HashMap;

use crate::{Engine, KIND_FOLDER};

pub(crate) struct Tree {
    /// Children of slot `s` are `children[start[s]..start[s + 1]]`.
    start: Vec<u32>,
    children: Vec<u32>,
    /// Per Name id: how many live Entries have that Name, case-insensitively.
    name_count: Vec<u32>,
}

impl Tree {
    pub(crate) fn build(engine: &Engine) -> Self {
        let n = engine.key.len();
        // Parent slot per slot, `u32::MAX` for none (4 bytes each, not 16 for `Option<usize>`).
        let parent_slot = |s: usize| -> u32 {
            if !engine.alive[s] || engine.parent[s] == 0 {
                return u32::MAX;
            }
            let (device, volume, _) = engine.key[s];
            engine
                .slot_of
                .get(&(device, volume, engine.parent[s]))
                .copied()
                .filter(|&p| engine.alive[p as usize])
                .unwrap_or(u32::MAX)
        };
        let mut count = vec![0u32; n + 1];
        let parents: Vec<u32> = (0..n).map(parent_slot).collect();
        let parent = |p: &u32| (*p != u32::MAX).then_some(*p as usize);
        for p in parents.iter().filter_map(parent) {
            count[p + 1] += 1;
        }
        for i in 1..=n {
            count[i] += count[i - 1];
        }
        let start = count.clone();
        let mut fill = count;
        let mut children = vec![0u32; start[n] as usize];
        for (s, p) in parents.iter().enumerate() {
            if let (Some(p), Ok(s)) = (parent(p), u32::try_from(s)) {
                children[fill[p] as usize] = s;
                fill[p] += 1;
            }
        }
        let mut per_id = vec![0u32; engine.names.len()];
        for s in (0..n).filter(|&s| engine.alive[s]) {
            per_id[engine.name[s] as usize] += 1;
        }
        let mut per_lower: HashMap<&str, u32> = HashMap::new();
        for (id, c) in per_id.iter().enumerate().filter(|(_, c)| **c > 0) {
            if let Ok(id) = u32::try_from(id) {
                *per_lower.entry(engine.names.lower(id)).or_default() += c;
            }
        }
        let name_count = (0..per_id.len())
            .map(|id| {
                u32::try_from(id)
                    .ok()
                    .and_then(|id| per_lower.get(engine.names.lower(id)))
                    .copied()
                    .unwrap_or(0)
            })
            .collect();
        Self {
            start,
            children,
            name_count,
        }
    }

    pub(crate) fn children(&self, slot: usize) -> &[u32] {
        // A tree built before `slot` existed (see `Stale`) has no children for it.
        match (self.start.get(slot), self.start.get(slot + 1)) {
            (Some(&a), Some(&b)) => self.children.get(a as usize..b as usize).unwrap_or(&[]),
            _ => &[],
        }
    }

    /// (Files, Folders) directly inside `slot`.
    pub(crate) fn counts(&self, engine: &Engine, slot: usize) -> (u64, u64) {
        let folders = self
            .children(slot)
            .iter()
            .filter(|&&c| engine.kind[c as usize] == KIND_FOLDER)
            .count() as u64;
        (self.children(slot).len() as u64 - folders, folders)
    }

    /// True when another live Entry has the same Name (case-insensitive).
    pub(crate) fn dupe(&self, engine: &Engine, slot: usize) -> bool {
        self.name_count
            .get(engine.name[slot] as usize)
            .is_some_and(|&c| c > 1)
    }
}

//! Name order as numbers: sorting millions of Results by Name compares two integers instead of
//! two strings. Built from the distinct Names (far fewer than Entries) and reused while the
//! index changes; Names added since the build get a number between their neighbours.

use rayon::prelude::*;

use crate::names::Names;

/// Sort keys for Names, by lowercase text.
pub(crate) struct NameRank {
    /// Per Name id: `2 * r + 1`, where `r` is the number of distinct lowercase Names before it.
    rank: Vec<u64>,
    /// One Name id per distinct lowercase Name, in order.
    order: Vec<u32>,
}

impl NameRank {
    pub(crate) fn build(names: &Names) -> Self {
        let n = u32::try_from(names.len()).unwrap_or(u32::MAX);
        let mut ids: Vec<u32> = (0..n).collect();
        ids.par_sort_unstable_by(|&a, &b| names.lower(a).cmp(names.lower(b)));
        let mut rank = vec![0u64; ids.len()];
        let mut order = Vec::new();
        for &id in &ids {
            let same = order
                .last()
                .is_some_and(|&p: &u32| names.lower(p) == names.lower(id));
            if !same {
                order.push(id);
            }
            rank[id as usize] = 2 * (order.len() as u64 - 1) + 1;
        }
        Self { rank, order }
    }

    /// Names there were when it was built.
    pub(crate) fn len(&self) -> usize {
        self.rank.len()
    }

    /// The key of Name `id`. Names newer than the build get an even key: the gap between the
    /// distinct Names around them, or the odd key of an equal one. Callers break ties between
    /// equal even keys by comparing the text.
    pub(crate) fn key(&self, names: &Names, id: u32) -> u64 {
        if let Some(&r) = self.rank.get(id as usize) {
            return r;
        }
        let lower = names.lower(id);
        match self.order.binary_search_by(|&p| names.lower(p).cmp(lower)) {
            Ok(i) => 2 * i as u64 + 1,
            Err(i) => 2 * i as u64,
        }
    }

    /// Orders two Names: by key, then by text where the key alone can't tell.
    pub(crate) fn cmp(&self, names: &Names, a: u32, b: u32) -> std::cmp::Ordering {
        let (ka, kb) = (self.key(names, a), self.key(names, b));
        ka.cmp(&kb).then_with(|| {
            if ka % 2 == 0 {
                names.lower(a).cmp(names.lower(b))
            } else {
                std::cmp::Ordering::Equal
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_matches_text_order_including_later_names() {
        let mut names = Names::new();
        let words = ["delta", "Alpha", "charlie", "alpha"];
        for w in words {
            names.intern(w.as_bytes(), 1);
        }
        let r = NameRank::build(&names);
        for w in ["bravo", "zulu", "ALPHA", "a", "beta", "charlie2"] {
            names.intern(w.as_bytes(), 1);
        }
        let n = u32::try_from(names.len()).unwrap_or(0);
        for a in 0..n {
            for b in 0..n {
                assert_eq!(
                    r.cmp(&names, a, b),
                    names.lower(a).cmp(names.lower(b)),
                    "{} vs {}",
                    names.lower(a),
                    names.lower(b)
                );
            }
        }
    }
}

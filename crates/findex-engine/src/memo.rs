//! Tests that depend only on an Entry's Name (text, wildcards and regexes on the Name or Stem,
//! `ext:`, `filelist:`, `len:`) are evaluated once per distinct Name before a search, into a
//! bitset; each Entry then costs one bit lookup instead of a string search. Millions of Entries
//! share far fewer distinct Names (about 1 in 3 to 1 in 4 on real disks).

use rayon::prelude::*;

use crate::eval::{find, split_ext};
use crate::names::Names;
use crate::query::{Node, Target, Test};

/// A test on `(display name, lowercased name)`.
type NameTest = Box<dyn Fn(&str, &str) -> bool + Sync>;

/// One bitset per memoized test, indexed by Name id.
#[derive(Default)]
pub(crate) struct NameMemo {
    bits: Vec<Vec<u64>>,
}

impl NameMemo {
    /// Whether memoized test `i` holds for Name `id`.
    pub(crate) fn get(&self, i: usize, id: u32) -> bool {
        let id = id as usize;
        self.bits
            .get(i)
            .and_then(|b| b.get(id / 64))
            .is_some_and(|w| w >> (id % 64) & 1 == 1)
    }
}

/// Rewrites `root` for evaluation and returns the memo it refers to: name-only tests become
/// [`Test::Memo`], and the parts of every AND are ordered cheap first (once, not per Entry).
pub(crate) fn compile(root: &mut Node, names: &Names) -> NameMemo {
    let mut memo = NameMemo::default();
    rewrite(root, names, &mut memo);
    memo
}

fn rewrite(node: &mut Node, names: &Names, memo: &mut NameMemo) {
    match node {
        Node::And(parts) => {
            for p in parts.iter_mut() {
                rewrite(p, names, memo);
            }
            // Stable: keeps the user's order among equally cheap parts.
            parts.sort_by_key(crate::eval::costly);
        }
        Node::Or(parts) => {
            for p in parts.iter_mut() {
                rewrite(p, names, memo);
            }
        }
        Node::Not(n) => rewrite(n, names, memo),
        Node::Term(t) => {
            let case = t.mods.case;
            let files_only = matches!(t.test, Test::Ext(_));
            let test = std::mem::replace(&mut t.test, Test::Any);
            let check: Option<NameTest> = match &test {
                Test::Text(Target::Name, p) => {
                    let p = p.clone();
                    Some(Box::new(move |d, l| find(&p, case, d, Some(l))))
                }
                Test::Text(Target::Stem, p) => {
                    let p = p.clone();
                    Some(Box::new(move |d, l| {
                        find(&p, case, split_ext(d).0, Some(split_ext(l).0))
                    }))
                }
                Test::Ext(list) => {
                    let list = list.clone();
                    Some(Box::new(move |_, l| {
                        let (_, ext) = split_ext(l);
                        !ext.is_empty() && list.iter().any(|x| x == ext)
                    }))
                }
                Test::FileList(list) => {
                    let list = list.clone();
                    Some(Box::new(move |_, l| list.iter().any(|n| n == l)))
                }
                Test::Len(c) => {
                    let c = *c;
                    Some(Box::new(move |d, _| {
                        c.matches(i128::try_from(d.encode_utf16().count()).ok())
                    }))
                }
                _ => None,
            };
            t.test = match check {
                Some(f) => {
                    memo.bits.push(bitset(names, &*f));
                    Test::Memo(memo.bits.len() - 1, files_only)
                }
                None => test,
            };
        }
    }
}

/// `f(display, lower)` for every Name, 64 Names per word, in parallel.
fn bitset(names: &Names, f: &(dyn Fn(&str, &str) -> bool + Sync)) -> Vec<u64> {
    let n = names.len();
    (0..n.div_ceil(64))
        .into_par_iter()
        .map(|w| {
            let mut word = 0u64;
            for b in 0..64 {
                let id = w * 64 + b;
                if id >= n {
                    break;
                }
                let id32 = u32::try_from(id).unwrap_or(u32::MAX);
                if f(names.display(id32), names.lower(id32)) {
                    word |= 1 << b;
                }
            }
            word
        })
        .collect()
}

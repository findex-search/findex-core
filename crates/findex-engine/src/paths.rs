//! Text tests on paths without building the paths. A full path is the Mount Point and the Names of
//! the parents joined by the Volume's separator, so a needle is either inside one Name, or it
//! spans separators: then its last piece starts a Name and the rest ends the path above. Whether
//! a Folder's path contains the needle is remembered per Query, so each Folder is looked at once,
//! however many Entries are below it. (Keeping the text of every Folder path instead took a
//! gigabyte and seconds to rebuild at tens of millions of Entries.)

use std::sync::atomic::{AtomicU64, Ordering};

use crate::memo::bitset;
use crate::query::Pattern;
use crate::{Engine, MAX_DEPTH};

/// True for the Name of an Index Root of `/`: the separator itself, which adds nothing to a path.
pub(crate) fn root_only(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b == b'/' || b == b'\\')
}

/// A Volume's separator and its Mount Point without trailing separators.
pub(crate) struct Mount<'a> {
    pub(crate) sep: char,
    pub(crate) text: &'a str,
    /// The Mount Point is only separators (`/`).
    pub(crate) bare: bool,
}

impl<'a> Mount<'a> {
    pub(crate) fn new(mount: &'a str) -> Self {
        Self {
            sep: if mount.contains('\\') || mount.ends_with(':') {
                '\\'
            } else {
                '/'
            },
            text: mount.trim_end_matches(['/', '\\']),
            bare: root_only(mount),
        }
    }
}

/// How a needle is matched where the separator is a given character.
struct Split {
    /// The needle up to its last separator; `None` when it has none.
    head: Option<String>,
    /// Per Name id: contains the needle, or with a `head`: starts with the rest of it.
    names: Vec<u64>,
}

/// Per Volume: what the needle means there.
struct Top {
    sep: char,
    /// The Mount Point as compared (lowercase unless the test is case-sensitive).
    text: String,
    bare: bool,
    /// The Mount Point alone already contains the needle.
    hit: bool,
}

/// One substring test on paths, prepared for a Query.
pub(crate) struct PathNeedle {
    case: bool,
    backslash: Option<Split>,
    slash: Option<Split>,
    /// Per Volume index.
    tops: Vec<Top>,
    /// Two bits per slot: known, and the path of this Entry contains the needle.
    state: Vec<AtomicU64>,
}

fn name(engine: &Engine, slot: usize, case: bool) -> &str {
    let id = engine.name[slot];
    if case {
        engine.names.display(id)
    } else {
        engine.names.lower(id)
    }
}

impl PathNeedle {
    pub(crate) fn new(engine: &Engine, needle: &str, case: bool) -> Self {
        let mut tops = Self::new_tops(engine, case);
        for t in &mut tops {
            // The Mount Point `/` alone is shown with its separator.
            t.hit = if t.bare {
                needle.chars().eq([t.sep])
            } else {
                t.text.contains(needle)
            };
        }
        let split = |sep: char| {
            tops.iter().any(|t| t.sep == sep).then(|| {
                let (head, last) = match needle.rfind(sep) {
                    Some(i) => (Some(needle[..i].to_owned()), &needle[i + sep.len_utf8()..]),
                    None => (None, needle),
                };
                let whole = head.is_none();
                let names = bitset(&engine.names, &|display, lower| {
                    let n = if case { display } else { lower };
                    if whole {
                        n.contains(last)
                    } else {
                        n.starts_with(last)
                    }
                });
                Split { head, names }
            })
        };
        Self {
            case,
            backslash: split('\\'),
            slash: split('/'),
            state: (0..engine.key.len().div_ceil(32))
                .map(|_| AtomicU64::new(0))
                .collect(),
            tops,
        }
    }

    fn known(&self, slot: usize) -> Option<bool> {
        let bits = self.state.get(slot / 32)?.load(Ordering::Relaxed) >> (slot % 32 * 2);
        (bits & 1 == 1).then_some(bits & 2 == 2)
    }

    fn remember(&self, slot: usize, hit: bool) {
        if let Some(w) = self.state.get(slot / 32) {
            w.fetch_or(
                (1 | u64::from(hit) << 1) << (slot % 32 * 2),
                Ordering::Relaxed,
            );
        }
    }

    fn split(&self, top: &Top) -> Option<&Split> {
        if top.sep == '\\' {
            self.backslash.as_ref()
        } else {
            self.slash.as_ref()
        }
    }

    /// Whether the needle ends inside the Name of `slot`.
    fn ends_in(&self, engine: &Engine, slot: usize) -> bool {
        let top = &self.tops[engine.vol[slot] as usize];
        let Some(split) = self.split(top) else {
            return false;
        };
        let id = engine.name[slot] as usize;
        let hit = split
            .names
            .get(id / 64)
            .is_some_and(|w| w >> (id % 64) & 1 == 1);
        if !hit || root_only(engine.names.display(engine.name[slot])) {
            return false;
        }
        match &split.head {
            None => true,
            Some(head) => ends_with(
                engine,
                engine.parent_slot(slot),
                top,
                head,
                self.case,
                false,
            ),
        }
    }

    /// Whether the full path of `slot`, its Name included, contains the needle.
    pub(crate) fn full_path(&self, engine: &Engine, slot: usize) -> bool {
        let top = &self.tops[engine.vol[slot] as usize];
        // Without a Mount Point, an Entry at the top is shown as its bare Name.
        if top.text.is_empty()
            && !top.bare
            && engine.parent_slot(slot).is_none()
            && self.split(top).is_some_and(|s| s.head.is_some())
        {
            return false;
        }
        self.ends_in(engine, slot) || self.parent_path(engine, slot)
    }

    /// Whether the path of the folder `slot` is in contains the needle.
    pub(crate) fn parent_path(&self, engine: &Engine, slot: usize) -> bool {
        let top = &self.tops[engine.vol[slot] as usize];
        // Up to the first Folder whose answer is known, then back down.
        let mut chain = Vec::new();
        let mut at = engine.parent_slot(slot);
        let mut hit = top.hit;
        while let Some(p) = at {
            if let Some(k) = self.known(p) {
                hit = k;
                break;
            }
            if chain.len() == MAX_DEPTH {
                break;
            }
            chain.push(p);
            at = engine.parent_slot(p);
        }
        for &p in chain.iter().rev() {
            hit = hit || self.ends_in(engine, p);
            self.remember(p, hit);
        }
        hit
    }
}

/// Whether the path that ends at Folder `at` (`None`: at the Mount Point) ends with `want`;
/// with `whole`, whether it is exactly `want`.
fn ends_with(
    engine: &Engine,
    mut at: Option<usize>,
    top: &Top,
    want: &str,
    case: bool,
    whole: bool,
) -> bool {
    let mut rest = want;
    for _ in 0..MAX_DEPTH {
        let Some(slot) = at else {
            return if whole {
                rest == top.text
            } else {
                top.text.ends_with(rest)
            };
        };
        at = engine.parent_slot(slot);
        if root_only(engine.names.display(engine.name[slot])) {
            continue;
        }
        let n = name(engine, slot, case);
        if !whole && rest.len() <= n.len() {
            return n.ends_with(rest);
        }
        // The whole Name, then the separator before it, then the path above.
        let Some(above) = rest.strip_suffix(n).and_then(|r| r.strip_suffix(top.sep)) else {
            return false;
        };
        rest = above;
    }
    false
}

/// A `parent:` test: the path of the parent folder is exactly this one.
pub(crate) struct ParentIs {
    want: String,
    case: bool,
    tops: Vec<Top>,
}

impl ParentIs {
    pub(crate) fn new(engine: &Engine, want: &str, case: bool) -> Self {
        // The query drops trailing separators, so `parent:/` arrives empty.
        let tops = PathNeedle::new_tops(engine, case);
        Self {
            want: want.trim_end_matches(['/', '\\']).to_owned(),
            case,
            tops,
        }
    }

    pub(crate) fn matches(&self, engine: &Engine, slot: usize) -> bool {
        let top = &self.tops[engine.vol[slot] as usize];
        // An empty path is the Mount Point `/`, never an unknown one.
        (!self.want.is_empty() || top.bare)
            && ends_with(
                engine,
                engine.parent_slot(slot),
                top,
                &self.want,
                self.case,
                true,
            )
    }
}

impl PathNeedle {
    fn new_tops(engine: &Engine, case: bool) -> Vec<Top> {
        engine
            .vols
            .iter()
            .map(|v| {
                let m = Mount::new(engine.mounts.get(v).map_or("", String::as_str));
                Top {
                    sep: m.sep,
                    text: if case {
                        m.text.to_owned()
                    } else {
                        m.text.to_lowercase()
                    },
                    bare: m.bare,
                    hit: false,
                }
            })
            .collect()
    }
}

/// The path tests of a Query that are answered without building paths.
pub(crate) enum PathTest {
    FullPath(PathNeedle),
    Parent(PathNeedle),
    ParentIs(ParentIs),
}

impl PathTest {
    /// Prepares a test, if `pattern` is one that needs no path text.
    pub(crate) fn new(engine: &Engine, parent: bool, p: &Pattern, case: bool) -> Option<Self> {
        match (p, parent) {
            (Pattern::Sub(n), _) if n.is_empty() => None,
            (Pattern::Sub(n), false) => Some(Self::FullPath(PathNeedle::new(engine, n, case))),
            (Pattern::Sub(n), true) => Some(Self::Parent(PathNeedle::new(engine, n, case))),
            (Pattern::Exact(n), true) => Some(Self::ParentIs(ParentIs::new(engine, n, case))),
            _ => None,
        }
    }

    pub(crate) fn matches(&self, engine: &Engine, slot: usize) -> bool {
        match self {
            Self::FullPath(n) => n.full_path(engine, slot),
            Self::Parent(n) => n.parent_path(engine, slot),
            Self::ParentIs(p) => p.matches(engine, slot),
        }
    }
}

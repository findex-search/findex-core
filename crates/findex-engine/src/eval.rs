//! Evaluates a parsed Query ([`crate::query`]) against one Entry. Full paths are built only when
//! a term needs them, and AND evaluates cheap terms before path terms.

use std::borrow::Cow;

use crate::query::{Mods, Node, Pattern, Target, Term, Test};
use crate::{Engine, KIND_FOLDER};

/// A folder's full path in display and lowercase form, its separator and number of parents.
#[derive(Debug, Clone)]
pub(crate) struct FolderPath {
    display: Box<str>,
    lower: Box<str>,
    sep: char,
    depth: usize,
}

impl FolderPath {
    fn new(display: String, sep: char, depth: usize) -> Self {
        Self {
            lower: display.to_lowercase().into_boxed_str(),
            display: display.into_boxed_str(),
            sep,
            depth,
        }
    }
}

/// Full paths of all folders, built once per Query that needs paths, so each Entry finds its
/// parent path with one lookup instead of walking its parents.
///
/// Paths are kept for folders only, and per Entry just one `u32`: with tens of millions of
/// Entries, a path slot per Entry cost about a gigabyte.
pub(crate) struct Folders {
    paths: Vec<FolderPath>,
    /// Per slot: the index in `paths` of its parent folder (`u32::MAX`: none indexed).
    parent_path: Vec<u32>,
}

impl Folders {
    pub(crate) fn build(engine: &Engine) -> Self {
        use rayon::prelude::*;
        let n = engine.key.len();
        let folder = |s: usize| engine.alive[s] && engine.kind[s] == KIND_FOLDER;
        // Per slot: its index in `paths` when it is a folder.
        let mut index = vec![u32::MAX; n];
        let mut next = 0u32;
        for (s, i) in index.iter_mut().enumerate() {
            if folder(s) {
                *i = next;
                next = next.saturating_add(1);
            }
        }
        let paths = (0..n)
            .into_par_iter()
            .filter(|&s| folder(s))
            .map(|s| {
                let (parent, sep, depth) = engine.parent_path(s);
                let name = engine.names.display(engine.name[s]);
                let full = if parent.is_empty() {
                    name.to_owned()
                } else if parent.ends_with(sep) {
                    format!("{parent}{name}")
                } else {
                    format!("{parent}{sep}{name}")
                };
                FolderPath::new(full, sep, depth + 1)
            })
            .collect();
        let parent_path = (0..n)
            .into_par_iter()
            .map(|s| {
                let (device, volume, _) = engine.key[s];
                engine
                    .slot_of
                    .get(&(device, volume, engine.parent[s]))
                    .and_then(|&p| index.get(p as usize).copied())
                    .unwrap_or(u32::MAX)
            })
            .collect();
        Self { paths, parent_path }
    }
}

/// Per-Entry values computed on first use.
pub(crate) struct Entry<'a> {
    engine: &'a Engine,
    memo: Option<&'a crate::memo::NameMemo>,
    folders: Option<&'a Folders>,
    tree: Option<&'a crate::tree::Tree>,
    slot: usize,
    parent: Option<Cow<'a, FolderPath>>,
}

impl<'a> Entry<'a> {
    pub(crate) fn new(
        engine: &'a Engine,
        memo: Option<&'a crate::memo::NameMemo>,
        folders: Option<&'a Folders>,
        tree: Option<&'a crate::tree::Tree>,
        slot: usize,
    ) -> Self {
        Self {
            engine,
            memo,
            folders,
            tree,
            slot,
            parent: None,
        }
    }

    fn name(&self) -> &'a str {
        self.engine.names.display(self.engine.name[self.slot])
    }

    fn lower(&self) -> &'a str {
        self.engine.names.lower(self.engine.name[self.slot])
    }

    fn folder(&self) -> bool {
        self.engine.kind[self.slot] == KIND_FOLDER
    }

    /// The parent folder's path (the Mount Point for top-level Entries).
    fn parent(&mut self) -> &FolderPath {
        let (engine, slot, folders) = (self.engine, self.slot, self.folders);
        self.parent.get_or_insert_with(|| {
            let cached = folders.and_then(|f| f.paths.get(*f.parent_path.get(slot)? as usize));
            cached.map_or_else(
                || {
                    let (path, sep, depth) = engine.parent_path(slot);
                    Cow::Owned(FolderPath::new(path, sep, depth))
                },
                Cow::Borrowed,
            )
        })
    }

    /// Matches `p` against the full path without building it for case-insensitive substrings.
    fn full_path_matches(&mut self, p: &Pattern, case: bool) -> bool {
        let (name, lower) = (self.name(), self.lower());
        let parent = self.parent();
        if parent.display.is_empty() {
            return find(p, case, name, Some(lower));
        }
        if let Pattern::Sub(needle) = p
            && !case
        {
            return joined_contains(&parent.lower, parent.sep, lower, needle);
        }
        let full = format!("{}{}{name}", parent.display, parent.sep);
        find(p, case, &full, None)
    }
}

/// True when `a + sep + b` contains `needle`, without building the joined string: a match
/// across the join covers the separator, so it is one of the separators in `needle`, with the
/// text before it ending `a` and the text after it starting `b`.
fn joined_contains(a: &str, sep: char, b: &str, needle: &str) -> bool {
    a.contains(needle)
        || b.contains(needle)
        || needle
            .match_indices(sep)
            .any(|(k, _)| a.ends_with(&needle[..k]) && b.starts_with(&needle[k + sep.len_utf8()..]))
}

pub(crate) fn find(p: &Pattern, case: bool, display: &str, lower: Option<&str>) -> bool {
    match p {
        Pattern::Sub(needle) if case => display.contains(needle.as_str()),
        Pattern::Sub(needle) => match lower {
            Some(l) => l.contains(needle.as_str()),
            None => display.to_lowercase().contains(needle.as_str()),
        },
        Pattern::Exact(want) if case => display == want,
        Pattern::Exact(want) => {
            lower.map_or_else(|| display.to_lowercase() == *want, |l| l == want)
        }
        Pattern::Re(re) => re.is_match(display),
    }
}

pub(crate) fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
    }
}

/// True when `node` looks at children or other Entries (needs a [`crate::tree::Tree`]).
pub(crate) fn needs_tree(node: &Node) -> bool {
    match node {
        Node::And(v) | Node::Or(v) => v.iter().any(needs_tree),
        Node::Not(n) => needs_tree(n),
        Node::Term(t) => matches!(
            t.test,
            Test::Child(_)
                | Test::ChildCount(_)
                | Test::ChildFiles(_)
                | Test::ChildFolders(_)
                | Test::Empty
                | Test::Dupe
        ),
    }
}

/// True when evaluating `node` builds a full path (evaluated last inside an AND).
pub(crate) fn costly(node: &Node) -> bool {
    match node {
        Node::And(v) | Node::Or(v) => v.iter().any(costly),
        Node::Not(n) => costly(n),
        Node::Term(t) => matches!(
            t.test,
            Test::Text(Target::FullPath | Target::Parent, _) | Test::Depth(_)
        ),
    }
}

pub(crate) fn eval(node: &Node, e: &mut Entry<'_>) -> bool {
    match node {
        // `memo::compile` already put the cheap parts first.
        Node::And(parts) => parts.iter().all(|n| eval(n, e)),
        Node::Or(parts) => parts.iter().any(|n| eval(n, e)),
        Node::Not(n) => !eval(n, e),
        Node::Term(t) => term(t, e),
    }
}

fn kind_ok(mods: Mods, e: &Entry<'_>) -> bool {
    !(mods.file && e.folder() || mods.folder && !e.folder())
}

fn term(t: &Term, e: &mut Entry<'_>) -> bool {
    if !kind_ok(t.mods, e) {
        return false;
    }
    let case = t.mods.case;
    let engine = e.engine;
    let slot = e.slot;
    match &t.test {
        Test::Any => true,
        Test::Memo(i, files_only) => {
            !(*files_only && e.folder()) && e.memo.is_some_and(|m| m.get(*i, engine.name[slot]))
        }
        Test::Text(Target::Name, p) => find(p, case, e.name(), Some(e.lower())),
        Test::Text(Target::Stem, p) => {
            let (stem, _) = split_ext(e.name());
            let (lower, _) = split_ext(e.lower());
            find(p, case, stem, Some(lower))
        }
        Test::Text(Target::FullPath, p) => e.full_path_matches(p, case),
        Test::Text(Target::Parent, p) => {
            let parent = e.parent();
            find(p, case, &parent.display, Some(&parent.lower))
        }
        Test::Ext(list) => {
            !e.folder() && {
                let (_, ext) = split_ext(e.lower());
                !ext.is_empty() && list.iter().any(|x| x == ext)
            }
        }
        Test::FileList(list) => list.iter().any(|n| n == e.lower()),
        Test::Size(c) => c.matches(if e.folder() {
            None
        } else {
            crate::known(engine.size[slot]).map(i128::from)
        }),
        Test::DateModified(c) => c.matches(crate::known(engine.mtime[slot]).map(i128::from)),
        Test::Depth(c) => {
            let depth = e.parent().depth;
            c.matches(i128::try_from(depth).ok())
        }
        Test::Len(c) => c.matches(i128::try_from(e.name().encode_utf16().count()).ok()),
        Test::Root => engine.parent[slot] == 0,
        Test::Device(p) => {
            let name = engine
                .devices
                .get(&engine.key[slot].0)
                .map_or("", |d| d.name.as_str());
            find(p, case, name, None)
        }
        Test::Child(p) => e.tree.is_some_and(|t| {
            e.folder()
                && t.children(slot).iter().any(|&c| {
                    let id = engine.name[c as usize];
                    find(
                        p,
                        case,
                        engine.names.display(id),
                        Some(engine.names.lower(id)),
                    )
                })
        }),
        Test::ChildCount(c) | Test::ChildFiles(c) | Test::ChildFolders(c) => {
            e.folder()
                && e.tree.is_some_and(|tree| {
                    let (files, folders) = tree.counts(engine, slot);
                    let n = match &t.test {
                        Test::ChildFiles(_) => files,
                        Test::ChildFolders(_) => folders,
                        _ => files + folders,
                    };
                    c.matches(Some(i128::from(n)))
                })
        }
        Test::Empty => e.folder() && e.tree.is_some_and(|t| t.children(slot).is_empty()),
        Test::Dupe => e.tree.is_some_and(|t| t.dupe(engine, slot)),
    }
}

#[cfg(test)]
mod tests {
    use super::joined_contains;

    #[test]
    fn joined_contains_spans_the_separator() {
        assert!(joined_contains("c:\\users", '\\', "notes.txt", "users\\no"));
        assert!(joined_contains("/srv", '/', "a", "/a"));
        assert!(joined_contains("/srv", '/', "abc", "abc"));
        assert!(!joined_contains("/srv", '/', "abc", "srvabc"));
        assert!(joined_contains("é", '/', "ü", "é/ü"));
        assert!(joined_contains(
            "c:\\x\\downloads",
            '\\',
            "f",
            "\\downloads\\"
        ));
        assert!(!joined_contains(
            "c:\\x\\download",
            '\\',
            "sf",
            "\\downloads\\"
        ));
        assert!(joined_contains("/a", '/', "b", "/"));
    }
}

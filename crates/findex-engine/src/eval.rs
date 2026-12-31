//! Evaluates a parsed Query ([`crate::query`]) against one Entry. Full paths are built only when
//! a term needs them, and AND evaluates cheap terms before path terms.

use crate::query::{Mods, Node, Pattern, Target, Term, Test};
use crate::{Engine, KIND_FOLDER};

/// Per-Entry values computed on first use.
pub(crate) struct Entry<'a> {
    engine: &'a Engine,
    memo: &'a crate::memo::Memo,
    tree: Option<&'a crate::tree::Tree>,
    slot: usize,
    /// The parent folder's path, its separator and number of parents.
    parent: Option<(String, char, usize)>,
}

impl<'a> Entry<'a> {
    pub(crate) fn new(
        engine: &'a Engine,
        memo: &'a crate::memo::Memo,
        tree: Option<&'a crate::tree::Tree>,
        slot: usize,
    ) -> Self {
        Self {
            engine,
            memo,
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

    /// The parent folder's path (the Mount Point for top-level Entries). Substring tests don't
    /// need it ([`crate::paths`]); regular expressions, wildcards and `depth:` do.
    fn parent(&mut self) -> &(String, char, usize) {
        let (engine, slot) = (self.engine, self.slot);
        self.parent.get_or_insert_with(|| engine.parent_path(slot))
    }

    fn full_path_matches(&mut self, p: &Pattern, case: bool) -> bool {
        let name = self.name();
        let (parent, sep, _) = self.parent();
        let full = if parent.is_empty() || parent.ends_with(*sep) {
            format!("{parent}{name}")
        } else {
            format!("{parent}{sep}{name}")
        };
        find(p, case, &full, None)
    }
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
            Test::Text(Target::FullPath | Target::Parent, _) | Test::Depth(_) | Test::Path(_)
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
            !(*files_only && e.folder()) && e.memo.get(*i, engine.name[slot])
        }
        Test::Text(Target::Name, p) => find(p, case, e.name(), Some(e.lower())),
        Test::Text(Target::Stem, p) => {
            let (stem, _) = split_ext(e.name());
            let (lower, _) = split_ext(e.lower());
            find(p, case, stem, Some(lower))
        }
        Test::Text(Target::FullPath, p) => e.full_path_matches(p, case),
        Test::Text(Target::Parent, p) => find(p, case, &e.parent().0, None),
        Test::Path(i) => e.memo.path(*i, engine, slot),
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
            let depth = e.parent().2;
            c.matches(i128::try_from(depth).ok())
        }
        Test::Len(c) => c.matches(i128::try_from(e.name().encode_utf16().count()).ok()),
        Test::Root => engine.parent[slot] == crate::TOP,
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

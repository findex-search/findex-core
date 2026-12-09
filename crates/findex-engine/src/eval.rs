//! Evaluates a parsed Query ([`crate::query`]) against one Entry. Full paths are built only when
//! a term needs them, and AND evaluates cheap terms before path terms.

use crate::query::{Mods, Node, Pattern, Target, Term, Test};
use crate::{Engine, KIND_FOLDER};

/// Full paths and depths of all folders, built once per Query that needs paths, so each Entry
/// finds its parent path with one lookup instead of walking its parents.
pub(crate) struct Folders {
    paths: Vec<Option<(Box<str>, usize)>>,
}

impl Folders {
    pub(crate) fn build(engine: &Engine) -> Self {
        use rayon::prelude::*;
        let paths = (0..engine.key.len())
            .into_par_iter()
            .map(|s| {
                (engine.alive[s] && engine.kind[s] == KIND_FOLDER).then(|| {
                    let (parent, sep, depth) = engine.parent_path(s);
                    let name = engine.names.display(engine.name[s]);
                    let full = if parent.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{parent}{sep}{name}")
                    };
                    (full.into_boxed_str(), depth + 1)
                })
            })
            .collect();
        Self { paths }
    }
}

/// Per-Entry values computed on first use.
pub(crate) struct Entry<'a> {
    engine: &'a Engine,
    folders: Option<&'a Folders>,
    slot: usize,
    parent: Option<(String, char, usize)>,
}

impl<'a> Entry<'a> {
    pub(crate) fn new(engine: &'a Engine, folders: Option<&'a Folders>, slot: usize) -> Self {
        Self {
            engine,
            folders,
            slot,
            parent: None,
        }
    }

    fn name(&self) -> &str {
        self.engine.names.display(self.engine.name[self.slot])
    }

    fn lower(&self) -> &str {
        self.engine.names.lower(self.engine.name[self.slot])
    }

    fn folder(&self) -> bool {
        self.engine.kind[self.slot] == KIND_FOLDER
    }

    /// Parent path, its separator and the number of parents.
    fn parent(&mut self) -> &(String, char, usize) {
        let (engine, slot, folders) = (self.engine, self.slot, self.folders);
        self.parent.get_or_insert_with(|| {
            let (device, volume, _) = engine.key[slot];
            let cached = folders.and_then(|f| {
                let p = *engine.slot_of.get(&(device, volume, engine.parent[slot]))?;
                f.paths.get(p as usize)?.as_ref()
            });
            match cached {
                Some((path, depth)) => {
                    let sep = if path.contains('\\') || path.ends_with(':') {
                        '\\'
                    } else {
                        '/'
                    };
                    ((**path).to_owned(), sep, *depth)
                }
                None => engine.parent_path(slot),
            }
        })
    }

    fn full_path(&mut self) -> String {
        let name = self.engine.names.display(self.engine.name[self.slot]);
        let (parent, sep, _) = self.parent();
        if parent.is_empty() {
            name.to_owned()
        } else {
            format!("{parent}{sep}{name}")
        }
    }
}

fn find(p: &Pattern, case: bool, display: &str, lower: Option<&str>) -> bool {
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

fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i + 1..]),
        _ => (name, ""),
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
        Node::And(parts) => {
            parts.iter().filter(|n| !costly(n)).all(|n| eval(n, e))
                && parts.iter().filter(|n| costly(n)).all(|n| eval(n, e))
        }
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
        Test::Text(Target::Name, p) => find(p, case, e.name(), Some(e.lower())),
        Test::Text(Target::Stem, p) => {
            let (stem, _) = split_ext(e.name());
            let (lower, _) = split_ext(e.lower());
            find(p, case, stem, Some(lower))
        }
        Test::Text(Target::FullPath, p) => find(p, case, &e.full_path(), None),
        Test::Text(Target::Parent, p) => find(p, case, &e.parent().0, None),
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
            engine.size[slot].map(i128::from)
        }),
        Test::DateModified(c) => c.matches(engine.mtime[slot].map(i128::from)),
        Test::Depth(c) => {
            let depth = e.parent().2;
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
    }
}

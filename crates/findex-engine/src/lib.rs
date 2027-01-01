//! The Search Engine: an in-RAM index of all Entries, loaded from the Catalog at start and kept
//! current by replaying the Change Log (see <https://findex-search.github.io/architecture>).
//!
//! v1 answers Queries with a parallel scan over distinct lowercase Names plus a top-k selection,
//! which the benchmarks measured at a ~27 ms median for 5.6 M real names on NAS-class hardware.
//! The trigram index and query planner from `findex-bench` plug in behind [`Engine::search`] next.

mod eval;
mod memo;
mod names;
mod paths;
mod query;
mod rank;
mod tree;
mod values;

use std::collections::HashMap;

use findex_catalog::{Catalog, CatalogError, EntryRow};
use rayon::prelude::*;

use names::Names;
pub use query::QueryError;

/// Macro names and the extensions behind them (`audio:`, `image:` …), for clients' Filter lists.
#[must_use]
pub fn macros() -> Vec<(&'static str, Vec<&'static str>)> {
    query::MACROS
        .iter()
        .map(|(name, exts)| (*name, exts.split(';').collect()))
        .collect()
}

/// `EntryKind::Folder` (see `common.proto`).
const KIND_FOLDER: i32 = 2;
/// `Engine::parent` of an Entry at the top of its Volume.
const TOP: u32 = u32::MAX;
/// `Engine::parent` of an Entry whose parent isn't indexed (yet).
const ORPHAN: u32 = u32::MAX - 1;
/// Names added since the Name order was built before it is built again. Until then new Names are
/// placed by comparing text, which costs a few comparisons each.
const RANK_LAG: usize = 100_000;
/// Entries looked at between two checks of a Query's deadline.
const STEP: usize = 16 * 1024;
/// Deepest parent chain followed when building a display path (guards against cycles).
const MAX_DEPTH: usize = 4096;

type Key = (i64, i64, i64);

/// How long a structure built from the index (the folder tree) may be used after
/// the index changed. Building them takes seconds at millions of Entries, and a syncing Device
/// changes the index every few seconds; results that need them may miss the last minute.
#[cfg(not(test))]
const STALE_FOR: std::time::Duration = std::time::Duration::from_secs(60);
/// Tests check results right after changes.
#[cfg(test)]
const STALE_FOR: std::time::Duration = std::time::Duration::ZERO;

/// A structure built from the index on demand, rebuilt once it is out of date for [`STALE_FOR`].
/// An unknown Size or Date Modified. It sorts first, as `None` did.
const NONE: i64 = i64::MIN;

/// A stored Size or Date Modified as an `Option`.
fn known(v: i64) -> Option<i64> {
    (v != NONE).then_some(v)
}

struct Stale<T> {
    inner: std::sync::Mutex<Option<(std::sync::Arc<T>, Option<std::time::Instant>)>>,
}

impl<T> Default for Stale<T> {
    fn default() -> Self {
        Self {
            inner: std::sync::Mutex::new(None),
        }
    }
}

impl<T> Stale<T> {
    /// Marks it out of date (the index changed); the clock starts at the first change.
    fn touch(&mut self) {
        let inner = self
            .inner
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, dirty)) = inner {
            dirty.get_or_insert_with(std::time::Instant::now);
        }
    }

    /// The one there is, unless `outdated`; otherwise a new one.
    fn get_unless(
        &self,
        outdated: impl FnOnce(&T) -> bool,
        build: impl FnOnce() -> T,
    ) -> std::sync::Arc<T> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((v, _)) = &*inner
            && !outdated(v)
        {
            return std::sync::Arc::clone(v);
        }
        *inner = None;
        let v = std::sync::Arc::new(build());
        *inner = Some((std::sync::Arc::clone(&v), None));
        v
    }

    /// The current one, rebuilt with `build` when missing or out of date for too long.
    fn get(&self, build: impl FnOnce() -> T) -> std::sync::Arc<T> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match &*inner {
            Some((v, None)) => return std::sync::Arc::clone(v),
            Some((v, Some(since))) if since.elapsed() < STALE_FOR => {
                return std::sync::Arc::clone(v);
            }
            _ => {}
        }
        // Drop the old one first, so the two never sit in RAM together (gigabytes at tens of
        // millions of Entries). Queries still running keep theirs.
        *inner = None;
        let v = std::sync::Arc::new(build());
        *inner = Some((std::sync::Arc::clone(&v), None));
        v
    }
}

/// The `n` smallest of `items` by `cmp`, in no particular order. Large inputs are cut down in
/// parallel chunks first (each keeps its own `n` smallest), then once more.
fn first_n<T: Copy + Send + Sync>(
    mut items: Vec<T>,
    n: usize,
    cmp: &(impl Fn(&T, &T) -> std::cmp::Ordering + Sync),
) -> Vec<T> {
    const CHUNK: usize = 1 << 16;
    if n == 0 {
        return Vec::new();
    }
    if n >= items.len() {
        return items;
    }
    if items.len() > 4 * CHUNK && n < CHUNK / 4 {
        items = items
            .par_chunks_mut(CHUNK)
            .flat_map_iter(|c: &mut [T]| {
                if n < c.len() {
                    c.select_nth_unstable_by(n - 1, cmp);
                }
                let keep = n.min(c.len());
                c[..keep].to_vec()
            })
            .collect();
    }
    items.select_nth_unstable_by(n - 1, cmp);
    items.truncate(n);
    items
}

/// Sort orders of [`Query`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Sort {
    /// By Name (case-insensitive).
    #[default]
    Name,
    /// By size.
    Size,
    /// By modification time.
    DateModified,
}

/// A search request.
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// The Query in findex Query Syntax (a superset of the Everything app's syntax, see
    /// the module docs of `query.rs`). Empty matches everything.
    pub text: String,
    /// Sort order.
    pub sort: Sort,
    /// Reverse the order.
    pub descending: bool,
    /// Results to skip.
    pub offset: usize,
    /// Results to return (capped at 1000).
    pub count: usize,
    /// Only Entries of Devices owned by this User.
    pub owner: Option<i64>,
    /// "Now" for relative dates (`dm:today`), Unix ns; `None` uses the system clock.
    pub now_ns: Option<i64>,
    /// When to stop looking: the result then holds what was found so far ([`SearchResult::partial`]).
    pub deadline: Option<std::time::Instant>,
}

/// One search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// Catalog id of the Device.
    pub device_id: i64,
    /// Agent-assigned Volume id; with `device_id` and `local_id` it names the Entry.
    pub volume_id: i64,
    /// Agent-assigned id of the Entry on its Volume (inode, NTFS file id, …).
    pub local_id: i64,
    /// Device name.
    pub device: String,
    /// Mount Point joined with the Parent Path.
    pub parent_path: String,
    /// Name for display.
    pub name: String,
    /// True for Folders.
    pub folder: bool,
    /// Size in bytes, when known.
    pub size: Option<i64>,
    /// Modification time, Unix ns, when known.
    pub mtime_ns: Option<i64>,
    /// The parent path in volume GUID form (`\\?\Volume{GUID}\folder`), when the Volume has one.
    pub volume_parent_path: Option<String>,
}

/// Item, Folder and size totals over a set of Entries (for a status bar).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Files, Folders and links.
    pub items: usize,
    /// Folders among them.
    pub folders: usize,
    /// Summed size of the Files whose size is known, in bytes.
    pub size: u64,
}

impl Counts {
    fn add(mut self, other: Self) -> Self {
        self.items += other.items;
        self.folders += other.folders;
        self.size = self.size.saturating_add(other.size);
        self
    }
}

/// Results of [`Engine::search`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchResult {
    /// Total matches.
    pub total: usize,
    /// The requested page.
    pub hits: Vec<Hit>,
    /// Totals over all matches.
    pub matched: Counts,
    /// Totals over every Entry the caller may see (the whole index for them).
    pub indexed: Counts,
    /// The deadline passed before every Entry was looked at: there may be more matches.
    pub partial: bool,
}

struct Device {
    owner: i64,
    name: String,
}

/// Devices, Mount Points and hidden Volumes as the Catalog has them.
struct Meta {
    hidden: std::collections::HashSet<(i64, i64)>,
    devices: HashMap<i64, Device>,
    volume_paths: HashMap<(i64, i64), String>,
    mounts: HashMap<(i64, i64), String>,
}

impl Meta {
    fn read(catalog: &Catalog) -> Result<Self, CatalogError> {
        let mounts = catalog.mount_points()?;
        Ok(Self {
            hidden: catalog
                .hidden_volumes()?
                .into_iter()
                .map(|(d, v)| (d.0, v))
                .collect(),
            devices: catalog
                .devices()?
                .into_iter()
                .map(|d| {
                    (
                        d.id.0,
                        Device {
                            owner: d.owner_id,
                            name: d.name,
                        },
                    )
                })
                .collect(),
            volume_paths: mounts
                .iter()
                .filter_map(|m| Some(((m.device.0, m.volume_id), m.volume_path.clone()?)))
                .collect(),
            mounts: mounts
                .into_iter()
                .map(|m| {
                    let path = String::from_utf8_lossy(&m.mount_point).into_owned();
                    ((m.device.0, m.volume_id), path)
                })
                .collect(),
        })
    }
}

/// Changes read from the Catalog, to apply under a short write lock ([`Engine::apply`]).
pub struct Pending {
    rows: Vec<(Key, Option<EntryRow>)>,
    last_seq: i64,
    meta: Meta,
}

impl Pending {
    /// Number of Changes read.
    #[must_use]
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// True when nothing changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// The in-RAM index.
pub struct Engine {
    slot_of: HashMap<Key, u32>,
    /// Per slot: index into `vols`, so per-Volume checks are array lookups, not hash lookups.
    vol: Vec<u32>,
    /// `(device, volume)` per Volume index, and the reverse map.
    vols: Vec<(i64, i64)>,
    vol_of: HashMap<(i64, i64), u32>,
    key: Vec<Key>,
    /// Slot of the parent folder, [`TOP`] or [`ORPHAN`].
    parent: Vec<u32>,
    /// Orphans and the parent each waits for, and the reverse.
    orphans: HashMap<u32, Key>,
    awaited: HashMap<Key, Vec<u32>>,
    name: Vec<u32>,
    kind: Vec<i32>,
    /// Size and Date Modified, [`NONE`] when unknown (an `Option<i64>` takes twice the room).
    size: Vec<i64>,
    mtime: Vec<i64>,
    alive: Vec<bool>,
    names: Names,
    devices: HashMap<i64, Device>,
    mounts: HashMap<(i64, i64), String>,
    /// Windows volume GUID paths per Volume (`\\?\Volume{GUID}\`).
    volume_paths: HashMap<(i64, i64), String>,
    /// Volumes hidden from search (Settings → Sources).
    hidden: std::collections::HashSet<(i64, i64)>,
    last_seq: i64,
    /// Totals of everything searchable, per owner (`None`: all), kept until the next change.
    indexed: std::sync::Mutex<HashMap<Option<i64>, Counts>>,
    /// Children lists and Name counts for `child:`/`empty:`/`dupe:`, kept until the next change.
    tree: Stale<tree::Tree>,
    /// Name order as numbers for sorting by Name.
    rank: Stale<rank::NameRank>,
}

impl Engine {
    /// Loads every Entry from the Catalog.
    ///
    /// # Errors
    /// Catalog errors.
    pub fn load(catalog: &Catalog) -> Result<Self, CatalogError> {
        let mut e = Self {
            slot_of: HashMap::new(),
            vol: Vec::new(),
            vols: Vec::new(),
            vol_of: HashMap::new(),
            key: Vec::new(),
            parent: Vec::new(),
            orphans: HashMap::new(),
            awaited: HashMap::new(),
            name: Vec::new(),
            kind: Vec::new(),
            size: Vec::new(),
            mtime: Vec::new(),
            alive: Vec::new(),
            names: Names::new(),
            devices: HashMap::new(),
            mounts: HashMap::new(),
            volume_paths: HashMap::new(),
            hidden: std::collections::HashSet::new(),
            last_seq: i64::try_from(catalog.last_change_seq()?).unwrap_or(i64::MAX),
            indexed: std::sync::Mutex::new(HashMap::new()),
            tree: Stale::default(),
            rank: Stale::default(),
        };
        // Parents may come after their children: link them once every Entry has its slot.
        let mut parents: Vec<i64> = Vec::new();
        catalog.for_each_entry(|row| {
            if let Some(slot) = e.store(&row) {
                if parents.len() <= slot {
                    parents.resize(slot + 1, 0);
                }
                parents[slot] = row.parent_local_id;
            }
        })?;
        e.link_all(&parents);
        drop(parents);
        e.shrink();
        e.refresh_meta(catalog)?;
        Ok(e)
    }

    /// The newest Change Log record applied: older ones are of no more use.
    #[must_use]
    pub fn last_seq(&self) -> i64 {
        self.last_seq
    }

    /// Applies Change Log records newer than the last one applied. Same as [`Engine::pending`]
    /// followed by [`Engine::apply`].
    ///
    /// # Errors
    /// Catalog errors.
    pub fn sync(&mut self, catalog: &Catalog) -> Result<usize, CatalogError> {
        let p = self.pending(catalog)?;
        Ok(self.apply(p))
    }

    /// Reads what changed in the Catalog since the last [`Engine::apply`], without changing the
    /// Engine: callers hold only a read lock (searches keep running) while this reads SQLite.
    ///
    /// # Errors
    /// Catalog errors.
    pub fn pending(&self, catalog: &Catalog) -> Result<Pending, CatalogError> {
        let mut rows = Vec::new();
        let mut last_seq = self.last_seq;
        loop {
            let changes = catalog.changes_since(last_seq, 50_000)?;
            if changes.is_empty() {
                break;
            }
            for c in &changes {
                let key = (c.device.0, c.volume_id, c.local_id);
                // The current row: a later Change may already have deleted it.
                let row = match catalog.entry(c.device, c.volume_id, c.local_id)? {
                    Some(row) if !c.deleted => Some(row),
                    _ => None,
                };
                rows.push((key, row));
                last_seq = c.seq;
            }
        }
        Ok(Pending {
            rows,
            last_seq,
            meta: Meta::read(catalog)?,
        })
    }

    /// Applies what [`Engine::pending`] read; fast, so the write lock is held only briefly.
    /// Returns the number of Changes applied.
    pub fn apply(&mut self, p: Pending) -> usize {
        let n = p.rows.len();
        if n > 0
            && let Ok(c) = self.indexed.get_mut()
        {
            c.clear();
        }
        for (key, row) in p.rows {
            match row {
                Some(row) => self.upsert(&row),
                None => self.remove(key),
            }
        }
        self.last_seq = self.last_seq.max(p.last_seq);
        self.set_meta(p.meta);
        n
    }

    /// Entries currently searchable.
    #[must_use]
    pub fn len(&self) -> usize {
        self.alive.iter().filter(|a| **a).count()
    }

    /// Distinct Names held (each stored once).
    #[must_use]
    pub fn distinct_names(&self) -> usize {
        self.names.len()
    }

    /// True when nothing is indexed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Re-reads Devices, Mount Points and hidden Volumes (after a Settings change).
    ///
    /// # Errors
    /// Catalog errors.
    pub fn refresh_meta(&mut self, catalog: &Catalog) -> Result<(), CatalogError> {
        self.set_meta(Meta::read(catalog)?);
        Ok(())
    }

    fn set_meta(&mut self, m: Meta) {
        if let Ok(c) = self.indexed.get_mut() {
            c.clear();
        }
        self.hidden = m.hidden;
        self.devices = m.devices;
        self.volume_paths = m.volume_paths;
        self.mounts = m.mounts;
    }

    /// Drops every Entry of a forgotten Volume ([`Catalog::forget_volume`]) and re-reads the
    /// Devices and Mount Points. The Catalog keeps no Change Log records for it, so
    /// [`Engine::sync`] can't do this. Returns the number of Entries dropped.
    ///
    /// # Errors
    /// Catalog errors.
    ///
    /// [`Catalog::forget_volume`]: findex_catalog::Catalog::forget_volume
    pub fn forget_volume(
        &mut self,
        catalog: &Catalog,
        device: i64,
        volume: i64,
    ) -> Result<usize, CatalogError> {
        let mut dropped = 0;
        if let Some(&v) = self.vol_of.get(&(device, volume)) {
            self.tree.touch();
            for s in 0..self.key.len() {
                if self.vol[s] == v && self.alive[s] {
                    self.alive[s] = false;
                    dropped += 1;
                }
            }
        }
        self.refresh_meta(catalog)?;
        Ok(dropped)
    }

    /// Totals per Volume `(device, volume)` over every live Entry (for the Sources view).
    #[must_use]
    pub fn volume_counts(&self) -> HashMap<(i64, i64), Counts> {
        (0..self.key.len())
            .into_par_iter()
            .filter(|&s| self.alive[s])
            .fold(HashMap::new, |mut m: HashMap<(i64, i64), Counts>, s| {
                let (d, v, _) = self.key[s];
                let c = m.entry((d, v)).or_default();
                *c = c.add(self.counts(s));
                m
            })
            .reduce(HashMap::new, |mut a, b| {
                for (k, c) in b {
                    let e = a.entry(k).or_default();
                    *e = e.add(c);
                }
                a
            })
    }

    /// Children lists, built on first use after a change.
    fn tree(&self) -> std::sync::Arc<tree::Tree> {
        self.tree.get(|| tree::Tree::build(self))
    }

    fn upsert(&mut self, row: &EntryRow) {
        self.tree.touch();
        let known = self.key.len();
        let Some(slot) = self.store(row) else {
            return;
        };
        self.link(slot, row.parent_local_id);
        if slot == known {
            self.adopt(slot);
        }
    }

    /// Links every Entry to its parent; `parents` holds the parent's Local ID per slot.
    fn link_all(&mut self, parents: &[i64]) {
        self.parent = parents
            .par_iter()
            .enumerate()
            .map(|(slot, &parent)| self.find_parent(slot, parent))
            .collect();
        for (slot, &parent) in parents.iter().enumerate() {
            if self.parent[slot] == ORPHAN {
                self.wait_for(slot, parent);
            }
        }
    }

    fn find_parent(&self, slot: usize, parent: i64) -> u32 {
        if parent == 0 {
            return TOP;
        }
        let (device, volume, _) = self.key[slot];
        self.slot_of
            .get(&(device, volume, parent))
            .copied()
            .unwrap_or(ORPHAN)
    }

    fn link(&mut self, slot: usize, parent: i64) {
        self.parent[slot] = self.find_parent(slot, parent);
        if self.parent[slot] == ORPHAN {
            self.wait_for(slot, parent);
        } else if let Ok(s) = u32::try_from(slot)
            && let Some(old) = self.orphans.remove(&s)
        {
            self.stop_waiting(s, old);
        }
    }

    fn wait_for(&mut self, slot: usize, parent: i64) {
        let (device, volume, _) = self.key[slot];
        let key = (device, volume, parent);
        let Ok(s) = u32::try_from(slot) else {
            return;
        };
        let old = self.orphans.insert(s, key);
        if old == Some(key) {
            return;
        }
        if let Some(old) = old {
            self.stop_waiting(s, old);
        }
        self.awaited.entry(key).or_default().push(s);
    }

    /// Takes the Entry at `slot` off the list of those waiting for `parent`.
    fn stop_waiting(&mut self, slot: u32, parent: Key) {
        if let Some(waiting) = self.awaited.get_mut(&parent) {
            waiting.retain(|&s| s != slot);
            if waiting.is_empty() {
                self.awaited.remove(&parent);
            }
        }
    }

    /// Links the Entries that were waiting for the new Entry at `slot`.
    fn adopt(&mut self, slot: usize) {
        let key = self.key[slot];
        for child in self.awaited.remove(&key).unwrap_or_default() {
            if let Ok(s) = u32::try_from(slot) {
                self.orphans.remove(&child);
                self.parent[child as usize] = s;
            }
        }
    }

    /// The slot of the folder `slot` is in; `None` at the top or when it isn't indexed.
    fn parent_slot(&self, slot: usize) -> Option<usize> {
        let p = self.parent[slot];
        (p < ORPHAN).then_some(p as usize)
    }

    /// Stores everything but the parent, in a new slot for a new Entry. Returns the slot.
    fn store(&mut self, row: &EntryRow) -> Option<usize> {
        let key = (row.device.0, row.volume_id, row.local_id);
        let Some(name) = self.names.intern(&row.name, row.name_encoding) else {
            return None; // more than u32::MAX distinct Names: refuse rather than corrupt
        };
        let slot = if let Some(&s) = self.slot_of.get(&key) {
            s as usize
        } else {
            let s = u32::try_from(self.key.len()).ok().filter(|&s| s < ORPHAN)?;
            self.slot_of.insert(key, s);
            let next = u32::try_from(self.vols.len()).unwrap_or(u32::MAX);
            let v = *self.vol_of.entry((key.0, key.1)).or_insert(next);
            if v == next {
                self.vols.push((key.0, key.1));
            }
            self.vol.push(v);
            self.key.push(key);
            self.parent.push(ORPHAN);
            self.name.push(0);
            self.kind.push(0);
            self.size.push(NONE);
            self.mtime.push(NONE);
            self.alive.push(false);
            s as usize
        };
        self.name[slot] = name;
        self.kind[slot] = row.kind;
        self.size[slot] = row.size.unwrap_or(NONE);
        self.mtime[slot] = row.mtime_ns.unwrap_or(NONE);
        self.alive[slot] = true;
        Some(slot)
    }

    /// Gives back the spare room growing left behind (up to half of each per-slot list).
    fn shrink(&mut self) {
        self.slot_of.shrink_to_fit();
        self.vol.shrink_to_fit();
        self.key.shrink_to_fit();
        self.parent.shrink_to_fit();
        self.name.shrink_to_fit();
        self.kind.shrink_to_fit();
        self.size.shrink_to_fit();
        self.mtime.shrink_to_fit();
        self.alive.shrink_to_fit();
        self.names.shrink();
    }

    fn remove(&mut self, key: Key) {
        self.tree.touch();
        if let Some(&s) = self.slot_of.get(&key) {
            self.alive[s as usize] = false;
        }
    }

    /// Runs a Query.
    ///
    /// # Errors
    /// The Query uses an unsupported Filter or a malformed value.
    pub fn search(&self, q: &Query) -> Result<SearchResult, QueryError> {
        let now = q.now_ns.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_nanos()).ok())
                .unwrap_or(0)
        });
        let mut parsed = query::parse(&self.volume_paths_to_mounts(&q.text), now)?;
        let memo = memo::compile(&mut parsed.root, self);
        // The caller's Devices, minus Volumes hidden from search.
        // Per Volume, once per Query: searchable by the caller (its Devices, not hidden).
        let allowed: Vec<bool> = self
            .vols
            .iter()
            .map(|&(device, volume)| {
                !self.hidden.contains(&(device, volume))
                    && q.owner
                        .is_none_or(|o| self.devices.get(&device).is_some_and(|d| d.owner == o))
            })
            .collect();
        let owned = |slot: usize| {
            allowed
                .get(self.vol[slot] as usize)
                .copied()
                .unwrap_or(false)
        };
        let tree = eval::needs_tree(&parsed.root).then(|| self.tree());
        let late = std::sync::atomic::AtomicBool::new(false);
        let mut hits: Vec<usize> = (0..self.key.len().div_ceil(STEP))
            .into_par_iter()
            .flat_map_iter(|step| {
                let from = step * STEP;
                let mut to = (from + STEP).min(self.key.len());
                if q.deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                    late.store(true, std::sync::atomic::Ordering::Relaxed);
                    to = from;
                }
                let (parsed, memo, tree) = (&parsed, &memo, tree.as_deref());
                (from..to).filter(move |&s| {
                    self.alive[s]
                        && owned(s)
                        && eval::eval(&parsed.root, &mut eval::Entry::new(self, memo, tree, s))
                })
            })
            .collect();
        let rank = matches!(q.sort, Sort::Name).then(|| {
            self.rank.get_unless(
                |r| r.len() + RANK_LAG < self.names.len(),
                || rank::NameRank::build(&self.names),
            )
        });
        let cmp = |a: &usize, b: &usize| {
            let o = match (q.sort, &rank) {
                (Sort::Name, Some(r)) => r.cmp(&self.names, self.name[*a], self.name[*b]),
                (Sort::Name, None) => self
                    .names
                    .lower(self.name[*a])
                    .cmp(self.names.lower(self.name[*b])),
                (Sort::Size, _) => self.size[*a].cmp(&self.size[*b]),
                (Sort::DateModified, _) => self.mtime[*a].cmp(&self.mtime[*b]),
            };
            let o = if q.descending { o.reverse() } else { o };
            o.then(a.cmp(b))
        };
        // `count:` keeps the first n in the requested order, as in the Everything app.
        if let Some(limit) = parsed.limit
            && limit < hits.len()
        {
            hits = first_n(hits, limit, &cmp);
        }
        let total = hits.len();
        // Everything the caller can search: the same for every Query until the index changes.
        let cached = self
            .indexed
            .lock()
            .ok()
            .and_then(|c| c.get(&q.owner).copied());
        let indexed = cached.unwrap_or_else(|| {
            let c = (0..self.key.len())
                .into_par_iter()
                .filter(|&s| self.alive[s] && owned(s))
                .map(|s| self.counts(s))
                .reduce(Counts::default, Counts::add);
            if let Ok(mut m) = self.indexed.lock() {
                m.insert(q.owner, c);
            }
            c
        });
        // An empty Query matches everything the caller can search: its totals are `indexed`.
        let everything =
            matches!(&parsed.root, query::Node::And(v) if v.is_empty()) && parsed.limit.is_none();
        let matched = if everything {
            indexed
        } else {
            hits.par_iter()
                .map(|&s| self.counts(s))
                .reduce(Counts::default, Counts::add)
        };
        let want = q.offset.saturating_add(q.count.min(1000)).min(total);
        hits = first_n(hits, want, &cmp);
        hits.par_sort_unstable_by(cmp);
        Ok(SearchResult {
            total,
            matched,
            indexed,
            partial: late.into_inner(),
            hits: hits
                .into_iter()
                .skip(q.offset)
                .map(|s| self.hit(s))
                .collect(),
        })
    }

    fn counts(&self, slot: usize) -> Counts {
        let folder = self.kind[slot] == KIND_FOLDER;
        Counts {
            items: 1,
            folders: usize::from(folder),
            size: if folder {
                0
            } else {
                known(self.size[slot])
                    .and_then(|v| u64::try_from(v).ok())
                    .unwrap_or(0)
            },
        }
    }

    /// Parent path of `slot` (Mount Point joined with the parent folders), its separator and the
    /// number of parents.
    pub(crate) fn parent_path(&self, slot: usize) -> (String, char, usize) {
        let (device, volume, _) = self.key[slot];
        let mount = paths::Mount::new(
            self.mounts
                .get(&(device, volume))
                .map_or("", String::as_str),
        );
        let sep = mount.sep;
        let mut parts = Vec::new();
        let mut at = self.parent_slot(slot);
        while let Some(p) = at.filter(|_| parts.len() < MAX_DEPTH) {
            parts.push(self.names.display(self.name[p]));
            at = self.parent_slot(p);
        }
        parts.reverse();
        // An Index Root of `/` is a folder whose Name is the separator itself; it adds nothing to
        // the path (else `/usr` would show as `///usr`), and alone it is the path `/`.
        parts.retain(|p| !paths::root_only(p));
        let mut path = mount.text.to_owned();
        let depth = path.split(['/', '\\']).filter(|c| !c.is_empty()).count() + parts.len();
        for p in parts {
            path.push(sep);
            path.push_str(p);
        }
        if path.is_empty() && mount.bare {
            path.push(sep);
        }
        (path, sep, depth)
    }

    /// Rewrites volume GUID paths (`\\?\Volume{GUID}\…`) in a Query to the Volume's Mount Point,
    /// so a path written in either form matches. Unknown GUIDs stay as they are (and match nothing).
    fn volume_paths_to_mounts(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for (key, guid) in &self.volume_paths {
            let Some(mount) = self.mounts.get(key) else {
                continue;
            };
            let guid = guid.trim_end_matches('\\');
            let mount = mount.trim_end_matches(['/', '\\']);
            while let Some(at) = out.to_ascii_lowercase().find(&guid.to_ascii_lowercase()) {
                out.replace_range(at..at + guid.len(), mount);
            }
        }
        out
    }

    /// The Entry `(device, volume, local_id)`, if it is live (for opening it).
    #[must_use]
    pub fn get(&self, device: i64, volume: i64, local_id: i64) -> Option<Hit> {
        let slot = *self.slot_of.get(&(device, volume, local_id))? as usize;
        self.alive[slot].then(|| self.hit(slot))
    }

    fn hit(&self, slot: usize) -> Hit {
        let (device, volume, local_id) = self.key[slot];
        let (path, _, _) = self.parent_path(slot);
        let volume_parent_path = self.volume_paths.get(&(device, volume)).and_then(|guid| {
            let mount = self.mounts.get(&(device, volume))?;
            let rest = path.get(mount.trim_end_matches(['/', '\\']).len()..)?;
            Some(format!("{}{}", guid.trim_end_matches('\\'), rest))
        });
        Hit {
            device_id: device,
            volume_id: volume,
            local_id,
            volume_parent_path,
            device: self
                .devices
                .get(&device)
                .map(|d| d.name.clone())
                .unwrap_or_default(),
            parent_path: path,
            name: self.names.display(self.name[slot]).to_owned(),
            folder: self.kind[slot] == KIND_FOLDER,
            size: known(self.size[slot]),
            mtime_ns: known(self.mtime[slot]),
        }
    }
}

#[cfg(test)]
mod tests;

//! Deterministic synthetic file trees with a rough real-world shape: deep-ish folders, many
//! repeated names (`index.js`, `IMG_1234.jpg`), a skewed extension mix and a few non-ASCII names.

use crate::engine::{Arena, KIND_FILE, KIND_FOLDER, RawEntry};

/// `SplitMix64`: tiny, fast and deterministic; good enough for test data.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n` (n > 0). Modulo bias is irrelevant for test data.
    pub(crate) fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        let len = u64::try_from(items.len()).unwrap_or(1);
        items[usize::try_from(self.below(len)).unwrap_or(0)]
    }
}

const WORDS: [&str; 48] = [
    "report",
    "invoice",
    "holiday",
    "photo",
    "backup",
    "notes",
    "project",
    "final",
    "draft",
    "src",
    "lib",
    "test",
    "data",
    "config",
    "assets",
    "images",
    "music",
    "video",
    "docs",
    "build",
    "cache",
    "node_modules",
    "target",
    "logs",
    "archive",
    "scan",
    "budget",
    "meeting",
    "readme",
    "index",
    "main",
    "utils",
    "server",
    "client",
    "release",
    "debug",
    "temp",
    "export",
    "import",
    "mobile",
    "Café",
    "Übersicht",
    "東京",
    "résumé",
    "naïve",
    "Москва",
    "photos",
    "screenshot",
];

/// Weighted toward common extensions.
const EXTS: [&str; 24] = [
    "jpg", "jpg", "jpg", "png", "png", "js", "js", "js", "ts", "json", "txt", "txt", "pdf", "docx",
    "mp3", "flac", "mp4", "mkv", "rs", "py", "html", "css", "zip", "log",
];

const DAY_NS: i64 = 86_400_000_000_000;
const BASE_NS: i64 = 1_700_000_000_000_000_000;

fn file_name(rng: &mut Rng) -> String {
    match rng.below(10) {
        0..=2 => format!("IMG_{:04}.{}", rng.below(10_000), rng.pick(&EXTS[..5])),
        3 => format!("index.{}", rng.pick(&["js", "ts", "html"])),
        4 => format!("{}.{}", rng.pick(&WORDS), rng.pick(&EXTS)),
        _ => format!(
            "{}_{}_{}.{}",
            rng.pick(&WORDS),
            rng.pick(&WORDS),
            rng.below(1000),
            rng.pick(&EXTS)
        ),
    }
}

fn folder_name(rng: &mut Rng) -> String {
    if rng.below(4) == 0 {
        format!("{}-{}", rng.pick(&WORDS), 2000 + rng.below(27))
    } else {
        rng.pick(&WORDS).to_owned()
    }
}

/// Builds `total` Entries spread over `devices` Devices (one Volume each).
/// About 8 % are Folders, with fan-out between 2 and 40.
pub(crate) fn generate(total: usize, devices: u16, seed: u64) -> anyhow::Result<Arena> {
    let mut rng = Rng::new(seed);
    let mut arena = Arena::with_capacity(total);
    let per_device = total / usize::from(devices.max(1));
    for device in 0..devices.max(1) {
        let root = arena.push(&RawEntry {
            name: format!("device{device}"),
            parent: u32::MAX,
            kind: KIND_FOLDER,
            device,
            owner: device % 3,
            size: 0,
            mtime_ns: BASE_NS,
            attributes: 0x10,
        })?;
        let mut folders = vec![root];
        let start = arena.len();
        while arena.len() - start < per_device {
            let parent_slot = usize::try_from(rng.below(folders.len() as u64)).unwrap_or(0);
            let parent = folders[parent_slot];
            let is_folder = rng.below(100) < 8;
            let entry = RawEntry {
                name: if is_folder {
                    folder_name(&mut rng)
                } else {
                    file_name(&mut rng)
                },
                parent,
                kind: if is_folder { KIND_FOLDER } else { KIND_FILE },
                device,
                owner: device % 3,
                size: if is_folder {
                    0
                } else {
                    // Log-uniform-ish: 1 B .. ~4 GB.
                    1u64 << rng.below(32) | rng.below(1024)
                },
                mtime_ns: BASE_NS + i64::try_from(rng.below(3000)).unwrap_or(0) * DAY_NS,
                attributes: if is_folder { 0x10 } else { 0x20 },
            };
            let id = arena.push(&entry)?;
            if is_folder {
                folders.push(id);
            }
        }
    }
    Ok(arena)
}

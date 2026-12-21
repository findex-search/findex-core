//! Distinct Names: each byte string is stored once with its display and lowercase forms.

use std::collections::HashMap;

/// `NameEncoding` values (see `common.proto`).
const UTF16LE: i32 = 3;

pub(crate) struct Names {
    ids: HashMap<Box<[u8]>, u32>,
    display: Vec<Box<str>>,
    lower: Vec<Box<str>>,
}

/// Lossy display form of raw Name bytes in their encoding.
fn display(raw: &[u8], encoding: i32) -> String {
    if encoding == UTF16LE {
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(raw).into_owned()
    }
}

impl Names {
    pub(crate) fn new() -> Self {
        Self {
            ids: HashMap::new(),
            display: Vec::new(),
            lower: Vec::new(),
        }
    }

    /// Id of `raw`, adding it if new. Encoding is part of the identity only through the bytes:
    /// the same bytes always display the same way for a given Device, which is what matters here.
    pub(crate) fn intern(&mut self, raw: &[u8], encoding: i32) -> Option<u32> {
        if let Some(&id) = self.ids.get(raw) {
            return Some(id);
        }
        let id = u32::try_from(self.display.len()).ok()?;
        let shown = display(raw, encoding);
        self.lower.push(shown.to_lowercase().into_boxed_str());
        self.display.push(shown.into_boxed_str());
        self.ids.insert(raw.into(), id);
        Some(id)
    }

    pub(crate) fn display(&self, id: u32) -> &str {
        &self.display[id as usize]
    }

    pub(crate) fn lower(&self, id: u32) -> &str {
        &self.lower[id as usize]
    }

    pub(crate) fn shrink(&mut self) {
        self.ids.shrink_to_fit();
        self.display.shrink_to_fit();
        self.lower.shrink_to_fit();
    }

    pub(crate) fn len(&self) -> usize {
        self.display.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_names_with_lone_surrogates_display_lossily() {
        let raw: Vec<u8> = [0x61u16, 0xD800, 0x62]
            .iter()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(display(&raw, UTF16LE), "a\u{FFFD}b");
    }

    #[test]
    fn names_are_deduplicated() {
        let mut n = Names::new();
        let a = n.intern(b"Index.JS", 1);
        assert_eq!(n.intern(b"Index.JS", 1), a);
        assert_eq!(n.len(), 1);
        assert_eq!(a.map(|id| n.lower(id)), Some("index.js"));
    }
}

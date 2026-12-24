//! Posting identity and spelling helpers left after the mutable NameIndex moved to Salsa.
//!
//! A `Posting` is `(file sequence, reading id, declaration index)`, the stable pointer used by the
//! per-file Salsa posting queries. `NameIndexCost` is retained only until the memory report accounts for
//! Salsa memo/input memory; production name postings now live in `db` queries over the summary and cooked inputs.

/// Where one fact lives: which file (by sequence number), which of its readings, and which entry of that list.
///
/// **A file has more than one reading**, and a posting says which one it was indexed from: `0` is the file's own
/// summary (the file read on its own), and `1..` are the programs that have read it as part of a translation unit, in
/// the order they did — see [`crate::ProjectIndex::insert_cooked_in_a_program`]. Two programs that read one header
/// under different macros file different declarations for it, and a posting that did not say which reading it came
/// from would point a lookup at another translation unit's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Posting {
    pub file: u32,
    pub reading: u32,
    slot: u32,
}

impl Posting {
    /// The position in the list it points into.
    pub fn index(self) -> usize {
        self.slot as usize
    }

    pub(crate) fn from_parts(file: u32, reading: u32, slot: u32) -> Self {
        Posting {
            file,
            reading,
            slot,
        }
    }
}

/// Legacy report placeholder kept for `MemoryReport` compatibility. Its fields are zero after the mutable
/// `NameIndex` was deleted; Salsa memo/input memory is not counted here yet.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NameIndexCost {
    /// Distinct names in `by_name`.
    pub name_entries: usize,
    /// Postings across them — one per non-local declaration.
    pub name_postings: usize,
    /// Distinct scopes in `by_scope`.
    pub scope_entries: usize,
    /// Postings across those.
    pub scope_postings: usize,
    /// Spellings in `sorted` — the case-insensitive search's own copy of every name.
    pub spelling_entries: usize,
    /// The estimated bytes of all four maps.
    pub bytes: usize,
}

/// `text` lowercased — the form the sorted map is keyed by, and the form a search is compared in.
pub(crate) fn lowercase(text: &str) -> String {
    if text.is_ascii() {
        text.to_ascii_lowercase()
    } else {
        text.to_lowercase()
    }
}

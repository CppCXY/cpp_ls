//! **The environment a header is read in** — the translation unit a reader chooses for it, and the alternatives.
//!
//! A header has no compilation of its own. The project resolves one for it — `[header_context]`, the source beside it,
//! then the include graph ([`Session::header_context_candidates`]) — and that resolution is a *guess about the
//! program*: `items.h` included by `a.c` and by `b.c` declares whatever those units' macros make of it, and the reader
//! looking at the header may be looking at it because of `b.c`. This module stores that choice and lists what can be
//! chosen; `textDocument/headerContext` and `textDocument/switchHeaderContext` are the protocol surface.
//!
//! # What a choice changes
//!
//! Everything computed about the file in the old environment: its timeline ([`Session::the_unit_that_reads`]), its
//! configuration ([`Session::config_for_file`]: include paths, defines, language), its cooked rendering, its summary,
//! its refinement. [`Session::set_header_context`] throws them away and queues the file again, so the next query — a
//! diagnostics pull, an inlay hint, an inactive region — is answered in the environment the reader asked for.
//!
//! A reader's choice is written to `.cppls/header_context.json` and read back at the next `Session::open`, so it
//! survives a restart. `[header_context]` remains the project's hand-written default; the JSON file is the reader's
//! state and is deliberately separate from the project's configuration.

use std::path::{Path, PathBuf};

use crate::CACHE_DIRECTORY;

use super::*;

/// **One place a file is read from** — the translation unit that includes it, and the `#include` line that names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderContextSite {
    /// The translation unit that reads the file.
    pub includer: PathBuf,
    /// The `#include` directive in that unit, when there is one. `None` for a context `[header_context]` forces and
    /// the includer does not include the file: the choice is real, but no line names it.
    pub at: Option<SourceRange>,
}

impl<F: FileProvider + Clone> Session<F> {
    /// **Every translation unit that reads this file**, the one in force first.
    ///
    /// A file whose extension states its own family (`.c`, `.cpp`, `.cppm`, …) *is* its own translation unit: there is
    /// nothing to choose, and the list is empty. A header answers the configured context, the source beside it, and
    /// every includer the index knows — one entry per unit, with the `#include` line the file is named at.
    pub fn header_context_sites(&self, file: &Path) -> Vec<HeaderContextSite> {
        if CompilerConfig::states_its_own_family(file) {
            return Vec::new();
        }
        let mut units: Vec<PathBuf> = Vec::new();
        if let Some(chosen) = self.configured_header_context(file) {
            units.push(chosen);
        }
        if let Some(sibling) = self.the_source_beside_a_header(file) {
            units.push(sibling);
        }
        let mut includers = self.store.index().includers_of(file);
        includers.sort();
        units.extend(includers);

        let mut seen: HashSet<String> = HashSet::new();
        let mut sites: Vec<HeaderContextSite> = Vec::new();
        for includer in units {
            if queue_key(&includer) == queue_key(file) || !seen.insert(queue_key(&includer)) {
                continue;
            }
            sites.push(HeaderContextSite {
                at: self.the_include_of(&includer, file),
                includer: self.the_project_spelling(&includer),
            });
        }

        // **The choice in force leads**, so a picker can mark its first row without knowing any of this.
        if let Some(chosen) = self.header_context_of(file)
            && let Some(index) = sites
                .iter()
                .position(|site| queue_key(&site.includer) == queue_key(&chosen))
        {
            let chosen = sites.remove(index);
            sites.insert(0, chosen);
        }
        sites
    }

    /// **The translation unit this file is read in** — the reader's choice if there is one, the project's otherwise.
    pub fn header_context_of(&self, file: &Path) -> Option<PathBuf> {
        self.the_unit_that_reads(file)
            .filter(|root| queue_key(root) != queue_key(file))
    }

    /// **The choice the reader made**, if any — `None` is the project's own resolution.
    pub fn chosen_header_context(&self, file: &Path) -> Option<PathBuf> {
        let chosen = self
            .header_context_overrides
            .lock()
            .ok()?
            .get(&queue_key(file))
            .cloned()?;
        // A choice for a file the project no longer has is stale, not a context: fall back to the project's rules
        // rather than making every query about the header fail.
        self.files.exists(&chosen).then_some(chosen)
    }

    /// **Read `file` in `includer`'s translation unit**, or go back to the project's resolution with `None`.
    ///
    /// Returns whether the file's reading was thrown away and queued again. A file whose extension states its own
    /// family is its own translation unit and is refused — there is no environment to swap. Everything cached about the file is thrown away
    /// ([`Session::forget_the_reading`]) and the file is queued again, so the next answer is computed in the new
    /// environment rather than out of a rendering made in the old one.
    pub fn set_header_context(&mut self, file: &Path, includer: Option<&Path>) -> bool {
        if CompilerConfig::states_its_own_family(file) {
            return false;
        }
        let Some(includer) = includer else {
            let removed = self
                .header_context_overrides
                .lock()
                .map(|mut known| known.remove(&queue_key(file)).is_some())
                .unwrap_or(false);
            if removed {
                self.forget_the_reading(file);
                self.persist_header_context_overrides();
                self.publish_header_context_overrides();
            }
            return removed;
        };
        if !self.files.exists(includer) {
            return false;
        }
        let chosen = self.the_project_spelling(includer);
        let changed = self
            .header_context_overrides
            .lock()
            .map(|mut known| {
                let previous = known.insert(queue_key(file), chosen);
                previous.as_deref() != Some(includer)
            })
            .unwrap_or(false);
        // **Re-reading is the point of the command, even when the choice is already the persisted one.** The
        // header's first cook can happen before its includer is indexed, and that reading is cached under a
        // configuration without the unit's `-D`s; asking for the same context has to throw it away or the switch
        // appears to do nothing. A header with an invalid context still returns `false`, above.
        self.forget_the_reading(file);
        if changed {
            self.persist_header_context_overrides();
        }
        self.publish_header_context_overrides();
        true
    }

    /// A clone of the chosen header contexts for snapshot publication.
    pub fn header_context_overrides_snapshot(&self) -> HashMap<String, PathBuf> {
        self.header_context_overrides
            .lock()
            .map(|known| known.clone())
            .unwrap_or_default()
    }

    fn publish_header_context_overrides(&self) {
        let overrides = self.header_context_overrides_snapshot();
        if let Ok(mut host) = self.database.lock() {
            host.publish_header_context_overrides(Arc::new(overrides));
        }
    }

    /// **The JSON file a reader's context choices live in** — `.cppls/header_context.json`.
    pub(crate) fn header_context_file(&self) -> PathBuf {
        self.root.join(CACHE_DIRECTORY).join("header_context.json")
    }

    /// **Write the current choices**, root-relative so a checkout can move. A failed write is silent: the choice is
    /// already in memory and the next session falls back to the project's resolution.
    pub(crate) fn persist_header_context_overrides(&self) {
        let Ok(known) = self.header_context_overrides.lock() else {
            return;
        };
        let mut table = serde_json::Map::new();
        for (header, source) in known.iter() {
            table.insert(
                relative_or_absolute(&self.root, Path::new(header)),
                serde_json::Value::String(relative_or_absolute(&self.root, source)),
            );
        }
        let file = self.header_context_file();
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(text) = serde_json::to_string_pretty(&serde_json::Value::Object(table)) else {
            return;
        };
        let temporary = file.with_extension("json.tmp");
        if std::fs::write(&temporary, text).is_ok() {
            let _ = std::fs::rename(&temporary, &file);
        }
    }

    /// **The spelling this project uses for a path.**
    ///
    /// The include graph stores a path the way the resolver compares it — lowercased on Windows — and an answer that
    /// carries that spelling opens the right file but does not *match* the URI the client opened (`file:///C:/…` vs
    /// `file:///c:/…`). The project's own file list has the spelling the user's workspace does, so an answer names the
    /// file the way every other answer does. A path the project does not list keeps its own spelling.
    pub(crate) fn the_project_spelling(&self, path: &Path) -> PathBuf {
        let wanted = queue_key(path);
        self.project
            .iter()
            .find(|listed| queue_key(listed) == wanted)
            .cloned()
            .unwrap_or_else(|| path.to_path_buf())
    }

    /// **The `#include` line of `included` inside `includer`**, when there is one.
    pub(crate) fn the_include_of(&self, includer: &Path, included: &Path) -> Option<SourceRange> {
        let summary = self.directive_summary(includer)?;
        summary
            .includes
            .iter()
            .find(|include| {
                include
                    .resolved
                    .as_deref()
                    .is_some_and(|resolved| queue_key(resolved) == queue_key(included))
            })
            .map(|include| include.range)
    }
}

/// A path in the form the JSON file stores: relative to the workspace root when it is inside it, absolute otherwise.
fn relative_or_absolute(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// **Read the choices written by an earlier session.** Keys and values are relative to the root; an absolute spelling
/// is accepted, because that is what a project file written by hand may contain.
pub(crate) fn load_header_context_overrides(root: &Path) -> HashMap<String, PathBuf> {
    let file = root.join(CACHE_DIRECTORY).join("header_context.json");
    let Ok(text) = std::fs::read_to_string(&file) else {
        return HashMap::new();
    };
    let Ok(serde_json::Value::Object(table)) = serde_json::from_str(&text) else {
        return HashMap::new();
    };
    let mut known = HashMap::new();
    for (header, source) in table {
        let Some(source) = source.as_str() else {
            continue;
        };
        let header = PathBuf::from(header.replace('/', std::path::MAIN_SEPARATOR_STR));
        let header = if header.is_absolute() {
            header
        } else {
            root.join(header)
        };
        let source = PathBuf::from(source.replace('/', std::path::MAIN_SEPARATOR_STR));
        let source = if source.is_absolute() {
            source
        } else {
            root.join(source)
        };
        known.insert(queue_key(&header), source);
    }
    known
}

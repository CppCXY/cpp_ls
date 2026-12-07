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
//! It is a **session** state, not a file on disk: `[header_context]` is the persistent form, and this is what a reader
//! changes while reading. Restarting the server goes back to the project's resolution.

use std::path::{Path, PathBuf};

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
    /// Returns whether the state changed. A file whose extension states its own family is its own translation unit and
    /// is refused — there is no environment to swap. Everything cached about the file is thrown away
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
        if changed {
            self.forget_the_reading(file);
        }
        changed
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

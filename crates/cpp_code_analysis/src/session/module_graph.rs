//! **The module graph a project summary holds** — files as nodes, their module and header-unit imports as edges.
//!
//! This is the breadth view an inspector (or a custom editor request) needs before a single translation unit is
//! cooked: every `ModuleReading` the index has, with the named imports the index can pair with an interface unit,
//! the resolved partition files, and the resolved header units. It is not the semantic module graph a compiler
//! builds; it is what the summaries can answer without re-reading files, so it is cheap and explicit about what it
//! does not know (`pending_*` counts, unresolved module names).
//!
//! Unresolved **header units** are not in a summary (the summary stores only resolved header-unit files, see
//! [`ModuleReading::header_units`](crate::ModuleReading)); they remain diagnostics, not graph edges, until the
//! project's search answers them.

use crate::FileProvider;
use crate::Session;
use std::path::PathBuf;

use crate::FactGuard;

/// **The project's module files and the imports in their summaries.**
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModuleGraphReport {
    /// Files the index has been asked for but has not read yet. A non-zero count means units or edges may be
    /// missing from a report taken while the session is still indexing.
    pub pending_files: usize,
    /// Module units the session still has to read. A non-zero count means declarations behind those units are not
    /// in the index yet, though the file-level edges below may already be present.
    pub pending_units: usize,
    /// Every file whose summary declares a module or writes at least one module/partition/header-unit import.
    pub files: Vec<ModuleGraphFile>,
}

impl ModuleGraphReport {
    /// Is this report taken with no indexing work outstanding?
    pub fn is_complete(&self) -> bool {
        self.pending_files == 0 && self.pending_units == 0
    }
}

/// **One file in the module graph.** `module` is `None` for a plain translation unit that only imports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleGraphFile {
    pub file: PathBuf,
    pub module: Option<Box<str>>,
    pub partition: Option<Box<str>>,
    pub is_interface: bool,
    pub has_private_fragment: bool,
    pub dependencies: Vec<ModuleGraphDependency>,
}

/// **One import written by a file**, in source order as far as the summary's stored offsets say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleGraphDependency {
    pub target: ModuleGraphTarget,
    pub is_reexport: bool,
    pub in_private_fragment: bool,
    pub guard: FactGuard,
    /// The import declaration's rendering offset, the same position the diagnostics point at.
    pub at: u32,
}

/// **What an import names**, with the file the summary or the interface table could pair it with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModuleGraphTarget {
    /// `import module;` / `export import module;`. A project interface unit is the resolved file when the index
    /// knows one; a module outside the project stays unresolved here.
    Module {
        name: Box<str>,
        resolved: Option<PathBuf>,
    },
    /// `import :partition;`. The summary has already resolved it to the partition unit's file.
    Partition { resolved: PathBuf },
    /// `import "header";` / `import <header>;`. The summary has already resolved it to the header file.
    HeaderUnit { resolved: PathBuf },
}

impl<F: FileProvider + Clone> Session<F> {
    /// **The module graph the index currently describes.**
    ///
    /// The report is built from summaries only, so it costs one walk over the index and no file reads. A file that
    /// has not been indexed yet is represented by [`ModuleGraphReport::pending_files`], not guessed at; a header
    /// unit that could not be found is absent, for the same reason.
    pub fn module_graph(&self) -> ModuleGraphReport {
        let index = self.index();
        let mut files = Vec::new();
        for summary in index.summaries() {
            let modules = &summary.modules;
            if modules.module.is_none()
                && modules.imports.is_empty()
                && modules.partitions.is_empty()
                && modules.header_units.is_empty()
            {
                continue;
            }
            let mut dependencies = Vec::new();
            for dependency in &modules.imports {
                dependencies.push(ModuleGraphDependency {
                    target: ModuleGraphTarget::Module {
                        name: dependency.target.clone(),
                        resolved: index
                            .interface_unit_of(&dependency.target)
                            .map(PathBuf::from),
                    },
                    is_reexport: dependency.is_reexport,
                    in_private_fragment: dependency.in_private_fragment,
                    guard: dependency.guard,
                    at: dependency.at,
                });
            }
            for dependency in &modules.partitions {
                dependencies.push(ModuleGraphDependency {
                    target: ModuleGraphTarget::Partition {
                        resolved: dependency.target.clone(),
                    },
                    is_reexport: dependency.is_reexport,
                    in_private_fragment: dependency.in_private_fragment,
                    guard: dependency.guard,
                    at: dependency.at,
                });
            }
            for dependency in &modules.header_units {
                dependencies.push(ModuleGraphDependency {
                    target: ModuleGraphTarget::HeaderUnit {
                        resolved: dependency.target.clone(),
                    },
                    is_reexport: dependency.is_reexport,
                    in_private_fragment: dependency.in_private_fragment,
                    guard: dependency.guard,
                    at: dependency.at,
                });
            }
            dependencies.sort_by_key(|dependency| dependency.at);
            files.push(ModuleGraphFile {
                file: summary.path.clone(),
                module: modules.module.clone(),
                partition: modules.partition.clone(),
                is_interface: modules.is_interface,
                has_private_fragment: modules.private_fragment_start.is_some(),
                dependencies,
            });
        }
        files.sort_by(|left, right| left.file.cmp(&right.file));
        ModuleGraphReport {
            pending_files: self.pending(),
            pending_units: self.pending_units(),
            files,
        }
    }
}

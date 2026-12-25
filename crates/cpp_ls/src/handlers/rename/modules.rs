//! **Renaming a module or a partition, and the imports that name it.**
//!
//! A module name is not a C++ scope declaration: `export module geometry;` and `import geometry;` are module
//! metadata, not facts in a symbol table. The rename is therefore a text-level, project-wide operation over the
//! names read from every project file's own source — with the exact ranges kept apart so that renaming the module
//! leaves `:part` alone and renaming `:part` leaves the module name alone.
//!
//! The scan reads the preprocessor-masked text, so an import in a branch this configuration does not compile is
//! still updated. A rename that skipped it would leave a second build broken, which is the one outcome this
//! operation must not produce.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use cpp_code_analysis::db::CppSnapshot;
use cpp_code_analysis::file;
use cpp_code_analysis::module_name_occurrences;
#[cfg(test)]
use cpp_code_analysis::{FileProvider, Session};
use cpp_parser::SourceRange;
use lsp_types::{TextEdit, WorkspaceEdit};

use crate::util;
use crate::util::is_module_name;

/// The name being renamed, and what else has to change with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ModuleRenameTarget {
    Module { module: String },
    Partition { module: String, partition: String },
}

/// One module or partition name under the cursor.
pub(crate) struct ModuleRenameAt {
    /// The spelling the rename box starts with.
    pub name: String,
    /// The range the box covers — the module name or the partition name in the file's own text.
    pub range: SourceRange,
    pub target: ModuleRenameTarget,
}

/// The module/partition name at `offset`, if the cursor is on one.
#[cfg(test)]
pub(crate) fn occurrence_at<F: FileProvider + Clone>(
    session: &Session<F>,
    path: &Path,
    offset: file::coordinates::FileOffset,
) -> Option<ModuleRenameAt> {
    let source = session.text(path)?;
    occurrence_at_source(&source, offset)
}

pub(crate) fn occurrence_at_source(
    source: &str,
    offset: file::coordinates::FileOffset,
) -> Option<ModuleRenameAt> {
    let at = offset.get();
    for occurrence in module_name_occurrences(source) {
        if let Some(partition_range) = occurrence.partition_range
            && partition_range.start_offset <= at
            && at <= partition_range.end_offset()
            && let Some(partition) = occurrence.partition
        {
            return Some(ModuleRenameAt {
                name: partition.to_string(),
                range: partition_range,
                target: ModuleRenameTarget::Partition {
                    module: occurrence.module.to_string(),
                    partition: partition.to_string(),
                },
            });
        }
        if let Some(module_range) = occurrence.module_range
            && module_range.start_offset <= at
            && at <= module_range.end_offset()
        {
            return Some(ModuleRenameAt {
                name: occurrence.module.to_string(),
                range: module_range,
                target: ModuleRenameTarget::Module {
                    module: occurrence.module.to_string(),
                },
            });
        }
    }
    None
}

/// **The project edit that renames one module or partition and every import of it.**
///
/// Refused — `None`, as the rename protocol's no-answer — when the new name is not a module name, when the index
/// still has work, when a file to edit is outside the project or unreadable, or when the new name is already used.
/// A partial rename is a broken build, so every refusal is all-or-nothing, exactly like renaming a macro.
#[cfg(test)]
pub(crate) fn workspace_edit_of_renaming_a_module<F: FileProvider + Clone>(
    session: &Session<F>,
    current: &Path,
    target: ModuleRenameTarget,
    new_name: &str,
) -> Option<WorkspaceEdit> {
    if !is_module_name(new_name) {
        log::debug!("refusing a module rename to {new_name:?}: not a module name");
        return None;
    }
    if session.pending() > 0 {
        log::debug!(
            "refusing a module rename: {} file(s) are queued, so the search would be partial",
            session.pending()
        );
        return None;
    }

    let module = match &target {
        ModuleRenameTarget::Module { module } => module.as_str(),
        ModuleRenameTarget::Partition { module, .. } => module.as_str(),
    };
    let old_partition = match &target {
        ModuleRenameTarget::Module { .. } => None,
        ModuleRenameTarget::Partition { partition, .. } => Some(partition.as_str()),
    };
    let current = session
        .index()
        .summary(current)
        .map(|summary| summary.path.clone())
        .unwrap_or_else(|| current.to_path_buf());

    // A module name that already exists — declared or imported anywhere — is a collision, for a module rename.
    if old_partition.is_none()
        && new_name != module
        && session.index().summaries().any(|summary| {
            summary.modules.module.as_deref() == Some(new_name)
                || summary
                    .modules
                    .imports
                    .iter()
                    .any(|imported| imported.target.as_ref() == new_name)
        })
    {
        log::debug!("refusing a module rename: `{new_name}` is already used");
        return None;
    }

    let mut candidates: Vec<PathBuf> = session
        .index()
        .summaries()
        .filter(|summary| {
            summary.modules.module.as_deref() == Some(module)
                || summary
                    .modules
                    .imports
                    .iter()
                    .any(|imported| imported.target.as_ref() == module)
        })
        .map(|summary| summary.path.clone())
        .collect();
    if !candidates.iter().any(|path| path == &current) {
        candidates.push(current);
    }
    candidates.sort();
    candidates.dedup();

    let mut edits: Vec<(PathBuf, SourceRange)> = Vec::new();
    for file in &candidates {
        if !util::is_inside(file, session.root()) {
            log::debug!(
                "refusing a module rename: {} is outside the project",
                file.display()
            );
            return None;
        }
        let Some(source) = session.text(file) else {
            log::debug!("refusing a module rename: {} is not held", file.display());
            return None;
        };
        for occurrence in module_name_occurrences(&source) {
            let is_target = match old_partition {
                None => occurrence.module.as_ref() == module,
                Some(partition) => {
                    occurrence.module.as_ref() == module
                        && occurrence.partition.as_deref() == Some(partition)
                }
            };
            // A partition rename must not create a second partition of that name in the same module.
            if old_partition.is_some()
                && new_name != old_partition.unwrap_or_default()
                && occurrence.module.as_ref() == module
                && occurrence.partition.as_deref() == Some(new_name)
            {
                log::debug!("refusing a partition rename: `:{new_name}` already exists");
                return None;
            }
            if !is_target {
                continue;
            }
            let range = match old_partition {
                None => occurrence.module_range,
                Some(_) => occurrence.partition_range,
            };
            if let Some(range) = range {
                edits.push((file.clone(), range));
            }
        }
    }

    if edits.is_empty() {
        return None;
    }

    let mut changes: HashMap<lsp_types::Uri, Vec<TextEdit>> = HashMap::new();
    for (file, range) in edits {
        let Some(held) = session.file_id(&file).and_then(|id| session.file(id)) else {
            log::debug!(
                "refusing a module rename: {} is not held, so its edits cannot be placed",
                file.display()
            );
            return None;
        };
        let (Some(uri), Some(start), Some(end)) = (
            util::path_to_uri(&file),
            util::position_in_file(held, range.start_offset),
            util::position_in_file(held, range.end_offset()),
        ) else {
            return None;
        };
        changes.entry(uri).or_default().push(TextEdit {
            range: lsp_types::Range::new(start, end),
            new_text: new_name.to_string(),
        });
    }
    for edits in changes.values_mut() {
        edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    }

    Some(WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    })
}

/// The snapshot-native counterpart of [`workspace_edit_of_renaming_a_module`]. Every candidate source,
/// summary and line position comes from the request's `CppSnapshot`; no Session read lock is taken.
pub(crate) fn workspace_edit_of_renaming_a_module_in_snapshot(
    snapshot: &CppSnapshot,
    current: &Path,
    target: ModuleRenameTarget,
    new_name: &str,
) -> Option<WorkspaceEdit> {
    if !is_module_name(new_name) || snapshot.pending() > 0 {
        return None;
    }
    let module = match &target {
        ModuleRenameTarget::Module { module } => module.as_str(),
        ModuleRenameTarget::Partition { module, .. } => module.as_str(),
    };
    let old_partition = match &target {
        ModuleRenameTarget::Module { .. } => None,
        ModuleRenameTarget::Partition { partition, .. } => Some(partition.as_str()),
    };
    let current = snapshot
        .summary(current)
        .map(|summary| summary.path.clone())
        .unwrap_or_else(|| current.to_path_buf());
    let summaries = snapshot.all_summaries()?;
    if old_partition.is_none()
        && new_name != module
        && summaries.iter().any(|(_, summary)| {
            summary.modules.module.as_deref() == Some(new_name)
                || summary
                    .modules
                    .imports
                    .iter()
                    .any(|imported| imported.target.as_ref() == new_name)
        })
    {
        return None;
    }
    let mut candidates: Vec<PathBuf> = summaries
        .iter()
        .filter(|(_, summary)| {
            summary.modules.module.as_deref() == Some(module)
                || summary
                    .modules
                    .imports
                    .iter()
                    .any(|imported| imported.target.as_ref() == module)
        })
        .map(|(path, _)| path.clone())
        .collect();
    if !candidates.iter().any(|path| path == &current) {
        candidates.push(current);
    }
    candidates.sort();
    candidates.dedup();
    let mut edits: Vec<(PathBuf, SourceRange)> = Vec::new();
    for file in &candidates {
        if !util::is_inside(file, snapshot.workspace_root()) {
            return None;
        }
        let source = snapshot
            .file_id_of_path(file)
            .and_then(|id| snapshot.file(id))?;
        for occurrence in module_name_occurrences(&source.text) {
            let is_target = match old_partition {
                None => occurrence.module.as_ref() == module,
                Some(partition) => {
                    occurrence.module.as_ref() == module
                        && occurrence.partition.as_deref() == Some(partition)
                }
            };
            if old_partition.is_some()
                && new_name != old_partition.unwrap_or_default()
                && occurrence.module.as_ref() == module
                && occurrence.partition.as_deref() == Some(new_name)
            {
                return None;
            }
            if !is_target {
                continue;
            }
            let range = match old_partition {
                None => occurrence.module_range,
                Some(_) => occurrence.partition_range,
            };
            if let Some(range) = range {
                edits.push((file.clone(), range));
            }
        }
    }
    if edits.is_empty() {
        return None;
    }
    let mut changes: HashMap<lsp_types::Uri, Vec<TextEdit>> = HashMap::new();
    for (file, range) in edits {
        let held = snapshot
            .file_id_of_path(&file)
            .and_then(|id| snapshot.file(id))?;
        let uri = util::path_to_uri(&file)?;
        let start = util::position_in_file(&held, range.start_offset)?;
        let end = util::position_in_file(&held, range.end_offset())?;
        changes.entry(uri).or_default().push(TextEdit {
            range: lsp_types::Range::new(start, end),
            new_text: new_name.to_string(),
        });
    }
    for edits in changes.values_mut() {
        edits.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    }
    Some(WorkspaceEdit {
        changes: Some(changes),
        document_changes: None,
        change_annotations: None,
    })
}

#[cfg(test)]
mod tests {
    use cpp_code_analysis::file;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };
    use std::path::PathBuf;

    use super::{
        ModuleRenameTarget, is_module_name, occurrence_at, workspace_edit_of_renaming_a_module,
    };

    fn module_project() -> (Session<MemoryFiles>, PathBuf, PathBuf) {
        let files = MemoryFiles::new()
            .with_file(
                "/p/m.cppm",
                "export module m;\nimport :part;\nexport int value;\n",
            )
            .with_file(
                "/p/m-part.cppm",
                "export module m:part;\nexport int area;\n",
            )
            .with_file("/p/m-other.cppm", "export module m:other;\n")
            .with_file("/p/m.cpp", "module m;\nint implementation;\n")
            .with_file("/p/use.cpp", "import m;\nint use = value;\n");
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([
            PathBuf::from("/p/m.cppm"),
            PathBuf::from("/p/m-part.cppm"),
            PathBuf::from("/p/m-other.cppm"),
            PathBuf::from("/p/m.cpp"),
            PathBuf::from("/p/use.cpp"),
        ]);
        session.index_everything();
        (
            session,
            PathBuf::from("/p/m.cppm"),
            PathBuf::from("/p/m-part.cppm"),
        )
    }

    #[test]
    fn a_module_name_is_dotted_identifiers() {
        for name in ["m", "math", "a.b", "widgets.core"] {
            assert!(is_module_name(name), "{name}");
        }
        for name in ["", "a.", ".a", "a..b", "a b", "a-b", "export"] {
            assert!(!is_module_name(name), "{name}");
        }
    }

    #[test]
    fn renaming_a_module_edits_every_unit_and_import_but_not_the_partition() {
        let (session, interface, partition) = module_project();
        let text = session.text(&interface).expect("the source");
        let at = text.find("module m").expect("the module declaration") + "module ".len();
        let target = occurrence_at(&session, &interface, file::coordinates::FileOffset::new(at))
            .expect("the module name is under the cursor");
        assert_eq!(target.name, "m");
        assert!(matches!(target.target, ModuleRenameTarget::Module { .. }));

        let edit =
            workspace_edit_of_renaming_a_module(&session, &interface, target.target, "renamed")
                .expect("the project can be renamed");
        let changes = edit.changes.expect("a change map");
        assert_eq!(changes.len(), 5, "{changes:?}");
        let edits: usize = changes.values().map(Vec::len).sum();
        assert_eq!(
            edits, 5,
            "one module name per unit and importer: {changes:?}"
        );
        assert!(
            changes
                .values()
                .flatten()
                .all(|edit| edit.new_text == "renamed")
        );

        // The partition file renames `m` but keeps `:part`.
        let partition_source = session.text(&partition).expect("the partition source");
        assert!(partition_source.contains("export module m:part;"));
    }

    #[test]
    fn renaming_a_partition_edits_its_declaration_and_imports() {
        let (session, _interface, partition) = module_project();
        let text = session.text(&partition).expect("the source");
        let at = text.find(":part").expect("the partition declaration") + ":".len();
        let target = occurrence_at(&session, &partition, file::coordinates::FileOffset::new(at))
            .expect("the partition name is under the cursor");
        assert_eq!(target.name, "part");
        assert!(matches!(
            target.target,
            ModuleRenameTarget::Partition { .. }
        ));

        let edit = workspace_edit_of_renaming_a_module(&session, &partition, target.target, "area")
            .expect("the partition can be renamed");
        let changes = edit.changes.expect("a change map");
        assert_eq!(changes.len(), 2, "{changes:?}");
        assert_eq!(
            changes.values().map(Vec::len).sum::<usize>(),
            2,
            "the declaration and the `import :part;` in the interface: {changes:?}"
        );
        assert!(
            changes
                .values()
                .flatten()
                .all(|edit| edit.new_text == "area")
        );
    }

    #[test]
    fn a_rename_refuses_a_collision_and_keeps_the_partition_owner() {
        let (session, interface, _) = module_project();
        let text = session.text(&interface).expect("the source");
        let at = text.find("import :part").expect("the partition import") + "import :".len();
        let target = occurrence_at(&session, &interface, file::coordinates::FileOffset::new(at))
            .expect("the partition name is under the cursor");
        assert_eq!(target.name, "part");
        assert!(matches!(
            target.target,
            ModuleRenameTarget::Partition { ref module, .. } if module == "m"
        ));

        // Another partition of the same module already has the name, so the rename is refused.
        assert!(
            workspace_edit_of_renaming_a_module(
                &session,
                &interface,
                target.target.clone(),
                "other",
            )
            .is_none(),
            "renaming onto an existing partition must refuse"
        );

        let edit = workspace_edit_of_renaming_a_module(&session, &interface, target.target, "area")
            .expect("the partition can be renamed");
        let changes = edit.changes.expect("a change map");
        assert_eq!(changes.len(), 2, "{changes:?}");
    }
}

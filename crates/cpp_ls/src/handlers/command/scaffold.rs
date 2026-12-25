//!
//! **File-creating module scaffolding**, shared by the server command [`super::create_module_interface`] and the
//! implementation-unit code action. A module interface is created only by the command; a missing implementation unit
//! is still offered as a `refactor.rewrite` action beside the interface.

use std::path::{Path, PathBuf};

use cpp_code_analysis::db::CppSnapshot;
use cpp_code_analysis::{FileProvider, Session, module_name_occurrences};
use lsp_types::{
    CreateFile, CreateFileOptions, DocumentChangeOperation, Position, Range, TextEdit,
    WorkspaceEdit,
};

use crate::handlers::switch_source_header;
use crate::util;

/// The extensions a module interface may use. The same list clangd-style source/header tools use, minus the source
/// extensions a module interface must not have.
pub(crate) const MODULE_INTERFACE_EXTENSIONS: &[&str] = &["cppm", "ixx", "mpp", "ccm", "cxxm"];
const HEADER_EXTENSIONS: &[&str] = &["h", "hh", "hpp", "hxx", "h++", "inl", "ipp", "tcc"];

/// A module file to create, with the edit that creates it and the title both callers can show.
pub(crate) struct CreatedModuleFile {
    pub(crate) title: String,
    pub(crate) edit: WorkspaceEdit,
    pub(crate) path: PathBuf,
}

/// **Header → module interface wrapper**: `<module>.cppm` beside the header, with the header kept in the global
/// module fragment. The wrapper exports nothing by itself; the generated comment says so.
#[cfg(test)]
pub(crate) fn create_module_interface<F: FileProvider + Clone>(
    session: &Session<F>,
    path: &Path,
) -> Option<CreatedModuleFile> {
    if !util::is_inside(path, session.root()) || !file_exists(session, path) {
        return None;
    }
    if !extension_of(path).is_some_and(|extension| HEADER_EXTENSIONS.contains(&extension.as_str()))
    {
        return None;
    }
    // A summary can answer after a file was indexed; an open buffer can answer before it was. Either enough to know
    // that this is not already a module unit.
    if session
        .index()
        .summary(path)
        .is_some_and(|summary| summary.modules.module.is_some())
    {
        return None;
    }
    match session.text(path) {
        Some(source)
            if module_name_occurrences(&source)
                .iter()
                .any(|occurrence| occurrence.is_declaration) =>
        {
            return None;
        }
        None if session.index().summary(path).is_none() => return None,
        _ => {}
    }

    let module = module_name_for_header(path)?;
    if interface_file_exists(session, path, &module) {
        return None;
    }
    let header = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let new_path = path.with_file_name(format!("{module}.cppm"));
    let content = format!(
        "module;\n#include \"{header}\"\nexport module {module};\n\n// Add export declarations or move declarations here to export them.\n"
    );
    Some(CreatedModuleFile {
        title: format!("Create module interface `{module}` for `{header}`"),
        edit: create_file_edit(&new_path, content)?,
        path: new_path,
    })
}

/// The snapshot-native form of [`create_module_interface`]: every file, summary and text comes from the
/// request's `CppSnapshot`; no Session read lock is taken.
pub(crate) fn create_module_interface_in_snapshot(
    snapshot: &CppSnapshot,
    path: &Path,
) -> Option<CreatedModuleFile> {
    if !util::is_inside(path, snapshot.workspace_root()) || !file_exists_in_snapshot(snapshot, path)
    {
        return None;
    }
    if !extension_of(path).is_some_and(|extension| HEADER_EXTENSIONS.contains(&extension.as_str()))
    {
        return None;
    }
    if snapshot
        .summary(path)
        .is_some_and(|summary| summary.modules.module.is_some())
    {
        return None;
    }
    let source = snapshot
        .file_id_of_path(path)
        .and_then(|id| snapshot.file(id))
        .map(|file| file.text);
    match source {
        Some(source)
            if module_name_occurrences(&source)
                .iter()
                .any(|occurrence| occurrence.is_declaration) =>
        {
            return None;
        }
        None if snapshot.summary(path).is_none() => return None,
        _ => {}
    }
    let module = module_name_for_header(path)?;
    if interface_file_exists_in_snapshot(snapshot, path, &module) {
        return None;
    }
    let header = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let new_path = path.with_file_name(format!("{module}.cppm"));
    let content = format!(
        "module;\n#include \"{header}\"\nexport module {module};\n\n// Add export declarations or move declarations here to export them.\n"
    );
    Some(CreatedModuleFile {
        title: format!("Create module interface `{module}` for `{header}`"),
        edit: create_file_edit(&new_path, content)?,
        path: new_path,
    })
}

fn file_exists_in_snapshot(snapshot: &CppSnapshot, path: &Path) -> bool {
    path.exists() || snapshot.summary(path).is_some() || snapshot.file_id_of_path(path).is_some()
}

fn interface_file_exists_in_snapshot(snapshot: &CppSnapshot, path: &Path, module: &str) -> bool {
    let Some(directory) = path.parent() else {
        return true;
    };
    MODULE_INTERFACE_EXTENSIONS.iter().any(|extension| {
        file_exists_in_snapshot(snapshot, &directory.join(format!("{module}.{extension}")))
    })
}

/// **Module interface → implementation unit**: the paired source file, with the module declaration and — for a
/// partition — the explicit `import :partition;` a partition implementation unit needs.
pub(crate) fn create_implementation_unit<F: FileProvider + Clone>(
    session: &Session<F>,
    path: &Path,
) -> Option<CreatedModuleFile> {
    if !util::is_inside(path, session.root()) {
        return None;
    }
    let summary = session.index().summary(path)?;
    if !summary.modules.is_interface
        || !extension_of(path)
            .is_some_and(|extension| MODULE_INTERFACE_EXTENSIONS.contains(&extension.as_str()))
    {
        return None;
    }
    let module = summary.modules.module.as_deref()?;
    if session.index().summaries().any(|other| {
        other.modules.module.as_deref() == Some(module)
            && other.modules.partition.as_deref() == summary.modules.partition.as_deref()
            && !other.modules.is_interface
    }) {
        return None;
    }
    let counterpart = switch_source_header::the_counterpart_of(session, path)?;
    if file_exists(session, &counterpart) {
        return None;
    }
    let content = match summary.modules.partition.as_deref() {
        Some(partition) => format!("module {module}:{partition};\nimport :{partition};\n"),
        None => format!("module {module};\n"),
    };
    let name = counterpart
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| counterpart.display().to_string());
    Some(CreatedModuleFile {
        title: format!("Create implementation unit `{name}` for module `{module}`"),
        edit: create_file_edit(&counterpart, content)?,
        path: counterpart,
    })
}

fn create_file_edit(path: &Path, content: String) -> Option<WorkspaceEdit> {
    let uri = util::path_to_uri(path)?;
    let create = DocumentChangeOperation::Op(lsp_types::ResourceOp::Create(CreateFile {
        uri: uri.clone(),
        options: Some(CreateFileOptions {
            overwrite: Some(false),
            ignore_if_exists: Some(false),
        }),
        annotation_id: None,
    }));
    let edit = DocumentChangeOperation::Edit(lsp_types::TextDocumentEdit {
        text_document: lsp_types::OptionalVersionedTextDocumentIdentifier { uri, version: None },
        edits: vec![lsp_types::OneOf3::Left(TextEdit {
            range: Range::new(
                Position {
                    line: 0,
                    character: 0,
                },
                Position {
                    line: 0,
                    character: 0,
                },
            ),
            new_text: content,
        })],
    });
    Some(WorkspaceEdit {
        changes: None,
        document_changes: Some(lsp_types::DocumentChanges::Operations(vec![create, edit])),
        change_annotations: None,
    })
}

fn file_exists<F: FileProvider + Clone>(session: &Session<F>, path: &Path) -> bool {
    path.exists() || session.index().summary(path).is_some() || session.file_id(path).is_some()
}

pub(crate) fn extension_of(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

/// A header's stem made into a module name: separators and characters an identifier cannot carry become `_`, and
/// a leading digit gets one too.
fn module_name_for_header(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let mut parts = Vec::new();
    for part in stem.split('.') {
        let mut name = String::new();
        for character in part.chars() {
            if character.is_ascii_alphanumeric() || character == '_' {
                name.push(character);
            } else {
                name.push('_');
            }
        }
        if name.is_empty() {
            name.push('_');
        }
        if name
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_digit())
        {
            name.insert(0, '_');
        }
        parts.push(name);
    }
    let name = parts.join(".");
    util::is_module_name(&name).then_some(name)
}

#[cfg(test)]
fn interface_file_exists<F: FileProvider + Clone>(
    session: &Session<F>,
    path: &Path,
    module: &str,
) -> bool {
    let Some(directory) = path.parent() else {
        return true;
    };
    MODULE_INTERFACE_EXTENSIONS
        .iter()
        .any(|extension| file_exists(session, &directory.join(format!("{module}.{extension}"))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, SessionFiles, WatchFilter,
    };

    fn session_with(files: MemoryFiles, paths: &[&str]) -> Session<MemoryFiles> {
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files(paths.iter().map(PathBuf::from));
        session.index_everything();
        session
    }

    #[test]
    fn a_header_becomes_a_module_interface_wrapper() {
        let files = MemoryFiles::new().with_file("/p/widget.h", "struct Widget { int size; };\n");
        let session = session_with(files, &["/p/widget.h"]);
        let created = create_module_interface(&session, Path::new("/p/widget.h"))
            .expect("a header has a module interface to create");
        assert!(created.path.ends_with("widget.cppm"));
        assert_eq!(
            created.title,
            "Create module interface `widget` for `widget.h`"
        );
        let Some(lsp_types::DocumentChanges::Operations(operations)) =
            created.edit.document_changes.as_ref()
        else {
            panic!("the edit creates and fills a file");
        };
        assert!(operations.iter().any(|operation| matches!(
            operation,
            DocumentChangeOperation::Op(lsp_types::ResourceOp::Create(create))
                if create.uri.as_str().ends_with("/p/widget.cppm")
        )));
        assert!(operations.iter().any(|operation| matches!(
            operation,
            DocumentChangeOperation::Edit(edit)
                if edit.edits.iter().any(|edit| matches!(
                    edit,
                    lsp_types::OneOf3::Left(edit)
                        if edit.new_text.contains("export module widget;")
                ))
        )));
    }

    #[test]
    fn an_existing_module_interface_file_blocks_creation() {
        let files = MemoryFiles::new()
            .with_file("/p/widget.h", "struct Widget { int size; };\n")
            .with_file("/p/widget.ixx", "export module widget;\n");
        let session = session_with(files, &["/p/widget.h", "/p/widget.ixx"]);
        assert!(
            create_module_interface(&session, Path::new("/p/widget.h")).is_none(),
            "a module interface for the same stem already exists"
        );
    }
}

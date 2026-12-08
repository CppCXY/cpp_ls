//! # `cppls/fileContext` — why is this file read like this
//!
//! Every answer about a file is a function of a handful of facts: which compiler's headers and macros it is read
//! with, which command line named that compiler, what the standard and defines are, and, for a header, which
//! translation unit gives it its environment. When one of them is wrong the symptom is a *different* answer — a name
//! nobody declares, a branch nobody takes — and the first question a reader asks is why.
//!
//! ```text
//! cppls/fileContext  { textDocument: { uri } }
//!   →  { path, language, standard,
//!        compiler: { path, version, source, note } | null,
//!        includePaths: [{ path, system }], defines, undefines,
//!        database, arguments, directory,
//!        header: { unit, origin, candidates } | null }
//! ```
//!
//! It is an **extension method**: there is no capability to advertise, and the client that wants the page is the one
//! that sends the request. The answer is the analysis's own [`FileContext`](cpp_code_analysis::FileContext) mapped onto
//! the wire — no new analysis happens here, which is the point: the page shows what the server already decided.
//!
//! The header context is the field worth knowing: `origin` names the rule that chose the unit (`[header_context]`, the
//! source beside it, a file that includes it, or the reader's own choice), and `candidates` says how many units could
//! have. `textDocument/switchHeaderContext` is where the choice is made and persisted.

use std::path::Path;

use cpp_code_analysis::{FileContext, FileProvider, HeaderContextOrigin, ProjectLanguage, Session};
use cpp_parser::features::Family;
use lsp_types::{ClientCapabilities, ServerCapabilities};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::DocumentOrUri;
use super::RegisterCapabilities;
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_query};
use crate::util::uri_to_file_path;

/// **The extension method itself.**
pub enum FileContextRequest {}

impl lsp_types::request::Request for FileContextRequest {
    type Params = DocumentOrUri;
    type Result = FileContextAnswer;
    const METHOD: &'static str = "cppls/fileContext";
}

/// **One file's analysis, as a page shows it.**
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileContextAnswer {
    /// The file, absolute, spelled with forward slashes so a URL and a label agree.
    pub path: String,
    /// `C`, `C++`, `CUDA C++`, `Unreal C++` or `Ascend C`.
    pub language: String,
    /// The standard in force, as a command spells it (`c++20`).
    pub standard: Option<String>,
    pub compiler: Option<CompilerAnswer>,
    pub include_paths: Vec<IncludePathAnswer>,
    /// The command-line macros, as `NAME` or `NAME=VALUE`.
    pub defines: Vec<String>,
    pub undefines: Vec<String>,
    /// The compilation database the command came from, when there was one.
    pub database: Option<String>,
    /// The command line the file is read with.
    pub arguments: Option<Vec<String>>,
    /// The directory that command runs in.
    pub directory: Option<String>,
    pub header: Option<HeaderAnswer>,
}

/// The compiler whose headers, macros and standard the file is read with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompilerAnswer {
    pub path: Option<String>,
    pub version: Option<String>,
    /// How it was chosen — `.cppls.toml`, the compile database, `CXX`/`CC`, the platform, `PATH`, or the system's
    /// header directories.
    pub source: String,
    /// Something worth knowing about this answer, when there is something.
    pub note: Option<String>,
}

/// One `-I`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IncludePathAnswer {
    pub path: String,
    pub system: bool,
}

/// The translation unit a header is read in, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderAnswer {
    pub unit: String,
    /// The rule that chose the unit, in a phrase a page can print.
    pub origin: String,
    /// How many units could read the file.
    pub candidates: usize,
}

pub async fn on_file_context(
    context: ServerContextSnapshot,
    params: DocumentOrUri,
    cancel_token: CancellationToken,
) -> RequestOutcome<FileContextAnswer> {
    let Some(uri) = params.the_uri().cloned() else {
        return RequestOutcome::Ready(FileContextAnswer::default());
    };
    snapshot_query(context.analysis(), cancel_token, move |session| {
        Some(match uri_to_file_path(&uri) {
            Some(path) => answer_of(session, &path),
            None => FileContextAnswer::default(),
        })
    })
    .await
}

/// **The analysis's context, on the wire.**
fn answer_of<F>(session: &Session<F>, path: &Path) -> FileContextAnswer
where
    F: FileProvider + Clone,
{
    let context = session.file_context(path);
    FileContextAnswer {
        path: spelled(&context.path),
        language: the_language(&context),
        standard: context.standard.clone(),
        compiler: context.compiler.as_ref().map(|compiler| CompilerAnswer {
            path: compiler.path.as_deref().map(spelled),
            version: compiler.version.clone(),
            source: compiler.source.to_string(),
            note: compiler.note.clone(),
        }),
        include_paths: context
            .include_paths
            .iter()
            .map(|include| IncludePathAnswer {
                path: spelled(&include.directory),
                system: include.system,
            })
            .collect(),
        defines: context.defines.clone(),
        undefines: context.undefines.clone(),
        database: context.database.as_deref().map(spelled),
        arguments: context.arguments.clone(),
        directory: context.directory.as_deref().map(spelled),
        header: context.header.as_ref().map(|header| HeaderAnswer {
            unit: spelled(&header.unit),
            origin: the_origin(header.origin).to_string(),
            candidates: header.candidates,
        }),
    }
}

/// **The language as a reader names it**, from the family and the project's dialect.
fn the_language(context: &FileContext) -> String {
    match context.language {
        ProjectLanguage::Cuda => "CUDA C++".to_string(),
        ProjectLanguage::AscendC => "Ascend C".to_string(),
        ProjectLanguage::Unreal => "Unreal C++".to_string(),
        ProjectLanguage::Cpp => match context.family {
            Some(Family::C) => "C".to_string(),
            _ => "C++".to_string(),
        },
    }
}

/// The rule that chose a header's unit, as a phrase a page prints.
fn the_origin(origin: HeaderContextOrigin) -> &'static str {
    match origin {
        HeaderContextOrigin::Choice => "chosen by the reader",
        HeaderContextOrigin::Configuration => "`[header_context]` in .cppls.toml",
        HeaderContextOrigin::Sibling => "the source beside it",
        HeaderContextOrigin::Includer => "a file that includes it",
    }
}

/// A path as a page prints it: forward slashes on every platform, so a URL and a label agree.
fn spelled(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// The declarations this extension contributes — none: `cppls/fileContext` has no capability.
pub struct FileContextCapabilities;

impl RegisterCapabilities for FileContextCapabilities {
    fn register_capabilities(_: &mut ServerCapabilities, _: &ClientCapabilities) {}
}

#[cfg(test)]
mod tests {
    use super::answer_of;
    use super::tests_support::session_with;

    /// **The answer is the analysis's own facts, mapped**: language and family, the standard the configuration states,
    /// the include paths and macros, and the header context with the rule that chose the unit.
    #[test]
    fn the_answer_names_the_environment_the_file_is_read_in() {
        let directory = std::env::temp_dir().join("cppls-file-context");
        let header = directory.join("items.h");
        let source = directory.join("items.c");
        let session = session_with(&[
            (&source, "int items_count(void) { return 0; }\n"),
            (&header, "int items_count(void);\n"),
        ]);

        let header_context = answer_of(&session, &header);
        assert_eq!(header_context.language, "C", "{header_context:?}");
        assert_eq!(
            header_context.standard.as_deref(),
            Some("c17"),
            "{header_context:?}"
        );
        assert_eq!(
            header_context
                .header
                .as_ref()
                .map(|header| header.origin.as_str()),
            Some("the source beside it")
        );
        assert!(
            header_context
                .header
                .as_ref()
                .is_some_and(|header| header.unit.ends_with("items.c")),
            "the sibling gives the header its environment: {header_context:?}"
        );
        assert_eq!(
            header_context.include_paths.len(),
            1,
            "the fixture's own directory is its include path: {header_context:?}"
        );
        assert_eq!(header_context.defines, vec!["VALUE=1".to_string()]);
        assert_eq!(header_context.undefines, vec!["OTHER".to_string()]);
    }
}

#[cfg(test)]
mod tests_support {
    use cpp_code_analysis::include::config::{CommandLineMacro, IncludePath};
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    /// A session over files on an **absolute** path, in C, with a standard, a define and an undefine of its own — the
    /// facts the answer is built from. The text is held in memory; nothing is written to disk.
    pub(super) fn session_with(files: &[(&std::path::Path, &str)]) -> Session<MemoryFiles> {
        let root = files
            .first()
            .and_then(|(path, _)| path.parent())
            .expect("a fixture names a directory")
            .to_path_buf();
        // **A Windows path is compared the way the filesystem compares it**, so the resolver's lowercase candidates
        // find the file — see the same note in the header-context handler.
        let mut memory = MemoryFiles::new().with_case_insensitive(cfg!(windows));
        for (path, source) in files {
            memory = memory.with_file(path.to_string_lossy().to_string(), *source);
        }
        let providers = SessionFiles::new(OpenDocuments::new(), memory);
        let config = CompilerConfig {
            root: Some(root.clone()),
            standard: Some("c17".into()),
            include_paths: vec![IncludePath::user(&root)],
            defines: vec![CommandLineMacro::with_value("VALUE", "1")],
            undefines: vec!["OTHER".into()],
            ..CompilerConfig::default()
        };
        let mut session =
            Session::with_config(root.clone(), providers, WatchFilter::new(root), config);
        session.add_project_files(files.iter().map(|(path, _)| path.to_path_buf()));
        session
    }
}

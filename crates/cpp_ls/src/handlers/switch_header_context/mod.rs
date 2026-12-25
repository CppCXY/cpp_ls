//! # `textDocument/switchHeaderContext` — the environment a header is read in
//!
//! A header has no compilation of its own. The analysis resolves one for it — `[header_context]`, the source beside
//! it, then the include graph — and that resolution is a **guess about the program**: `items.h` included by `a.c` and
//! by `b.c` declares whatever those units' macros make of it, and the reader looking at the header may be looking at
//! it because of `b.c`. This pair of extension methods is how a client changes and inspects that choice:
//!
//! ```text
//! textDocument/headerContext         the units that read this file, and the one in force
//! textDocument/switchHeaderContext   read it in one of them, or go back to the project's resolution (null)
//! ```
//!
//! # What a switch does
//!
//! It sets the **session's** context for the file ([`Session::set_header_context`]): the file's timeline,
//! configuration (include paths, defines, language), cooked rendering, summary and refinement are dropped and the file
//! is queued again. Everything answered about the header afterwards — diagnostics, inlay hints, semantic tokens,
//! inactive regions — is answered in the chosen environment, which is why the handler asks the client to ask again
//! once the switch is in place (`workspace/diagnostic/refresh`, `workspace/inlayHint/refresh`,
//! `workspace/semanticTokens/refresh`) and re-publishes the inactive regions, whose channel is a push.
//!
//! The choice is a session state, not a file on disk: `[header_context]` is the persistent form, and a restart goes
//! back to it.
//!
//! # The answer
//!
//! ```json
//! { "chosen": { "uri": …, "range": … } | null,
//!   "candidates": [ { "uri": …, "range": … }, … ] }
//! ```
//!
//! Each location is a **unit that reads the file**, and its `range` is the `#include` line in that unit — or `(0,0)`
//! for a context that does not include it (a `[header_context]` choice, the sibling source). `chosen` is the one in
//! force, and it is also the first candidate. A file whose extension states its own family is its own translation
//! unit: it has no candidates, and a switch is refused.

use std::path::Path;

#[cfg(test)]
use cpp_code_analysis::FileProvider;
#[cfg(test)]
use cpp_code_analysis::Session;
use cpp_code_analysis::db::CppSnapshot;
use lsp_types::{ClientCapabilities, Location, Position, Range, ServerCapabilities};
use tokio_util::sync::CancellationToken;

use super::DocumentOrUri;
use super::RegisterCapabilities;
use super::inactive_regions;
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_database_query};
use crate::util::{path_to_uri, position_in_file, uri_to_file_path};

/// **The read half**: `textDocument/headerContext`.
pub enum HeaderContext {}

impl lsp_types::request::Request for HeaderContext {
    type Params = DocumentOrUri;
    type Result = HeaderContextAnswer;
    const METHOD: &'static str = "textDocument/headerContext";
}

/// **The write half**: `textDocument/switchHeaderContext`.
pub enum SwitchHeaderContext {}

/// **The write's parameters** — the document, and the context to read it in (`null` = the project's resolution).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchHeaderContextParams {
    #[serde(flatten)]
    document: DocumentOrUri,
    /// The unit to read the document in. Only its **URI** is used: the site is a file, and the include line is the
    /// server's to know. `None` is "go back to the project's resolution".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<Location>,
}

impl lsp_types::request::Request for SwitchHeaderContext {
    type Params = SwitchHeaderContextParams;
    type Result = HeaderContextAnswer;
    const METHOD: &'static str = "textDocument/switchHeaderContext";
}

/// **The answer both halves give**: the environment in force, and every environment that can be chosen.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderContextAnswer {
    /// The unit the file is read in, and where it names the file. `None` when nothing in the project reads it.
    pub chosen: Option<Location>,
    /// Every unit that reads it, the chosen one first.
    pub candidates: Vec<Location>,
}

pub async fn on_header_context(
    context: ServerContextSnapshot,
    params: DocumentOrUri,
    cancel_token: CancellationToken,
) -> RequestOutcome<HeaderContextAnswer> {
    let Some(uri) = params.the_uri().cloned() else {
        return RequestOutcome::Ready(HeaderContextAnswer::default());
    };
    let Some(path) = uri_to_file_path(&uri) else {
        return RequestOutcome::Ready(HeaderContextAnswer::default());
    };
    snapshot_answer(&context, path, cancel_token).await
}

pub async fn on_switch_header_context(
    context: ServerContextSnapshot,
    params: SwitchHeaderContextParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<HeaderContextAnswer> {
    let Some(uri) = params.document.the_uri().cloned() else {
        return RequestOutcome::Ready(HeaderContextAnswer::default());
    };
    let Some(path) = uri_to_file_path(&uri) else {
        return RequestOutcome::Ready(HeaderContextAnswer::default());
    };
    // **A context the client cannot name a file for** is answered with the state as it stands rather than an error:
    // the reader asked for something that is not a path, and the file still has a resolution.
    let chosen = params
        .context
        .as_ref()
        .and_then(|location| uri_to_file_path(&location.uri));

    let context_path = path.clone();
    let context_chosen = chosen.clone();
    let changed = context
        .analysis()
        .update_session("switch a header's context", move |session| {
            session.set_header_context(&context_path, context_chosen.as_deref())
        })
        .await;
    let Some(changed) = changed else {
        return RequestOutcome::Ready(HeaderContextAnswer::default());
    };
    if changed {
        // **The answer changes without the document changing**, which is the one case a client cannot notice by
        // itself: every category computed from the old environment has to be asked for again, and the inactive
        // regions have no refresh to ask for — they are a push.
        if context.lsp_features().supports_refresh_inlay_hint() {
            context.client().refresh_inlay_hints();
        }
        if context.lsp_features().supports_refresh_semantic_tokens() {
            context.client().refresh_semantic_tokens();
        }
        context.diagnostics().refresh_pull(context.clone());
        inactive_regions::publish_all(&context).await;
        // **And the re-cook has to be woken**: the file was queued by the switch, and the pump only runs what the
        // wake tells it to.
        context.analysis().wake();
    }

    snapshot_answer(&context, path, cancel_token).await
}

/// Answer a header-context question from one snapshot, retrying a content-modification cancellation:
/// switching a context changes the published override input, so a concurrent revision can legitimately cancel
/// the first read.
async fn snapshot_answer(
    context: &ServerContextSnapshot,
    path: std::path::PathBuf,
    cancel_token: CancellationToken,
) -> RequestOutcome<HeaderContextAnswer> {
    for attempt in 0..4 {
        let snapshot_path = path.clone();
        let answer =
            snapshot_database_query(context.analysis(), cancel_token.clone(), move |snapshot| {
                Some(answer_of_in_snapshot(&snapshot, &snapshot_path))
            })
            .await;
        match answer {
            RequestOutcome::Cancelled(crate::context::CancelSource::ContentModified)
                if attempt < 3 =>
            {
                tokio::task::yield_now().await;
            }
            other => return other,
        }
    }
    RequestOutcome::Cancelled(crate::context::CancelSource::ContentModified)
}

/// The snapshot-native form of [`answer_of`]: chosen context and sites come from the request snapshot,
/// including the session's published header-context overrides.
fn answer_of_in_snapshot(snapshot: &CppSnapshot, path: &Path) -> HeaderContextAnswer {
    let chosen = snapshot.header_context_of(path);
    let mut candidates: Vec<Location> = Vec::new();
    for site in snapshot.header_context_sites(path) {
        let includer = snapshot.project_path(&site.includer);
        let Some(uri) = path_to_uri(&includer) else {
            continue;
        };
        let range = match site.at {
            Some(at) => {
                let Some(held) = snapshot
                    .file_id_of_path(&includer)
                    .and_then(|id| snapshot.file(id))
                else {
                    continue;
                };
                let Some(start) = position_in_file(&held, at.start_offset) else {
                    continue;
                };
                let Some(end) = position_in_file(&held, at.end_offset()) else {
                    continue;
                };
                Range::new(start, end)
            }
            None => Range::new(Position::new(0, 0), Position::new(0, 0)),
        };
        candidates.push(Location { uri, range });
    }
    let chosen = chosen
        .as_ref()
        .and_then(|chosen| {
            let chosen = path_to_uri(&snapshot.project_path(chosen))?;
            candidates
                .iter()
                .find(|candidate| candidate.uri == chosen)
                .cloned()
        })
        .or_else(|| candidates.first().cloned());
    HeaderContextAnswer { chosen, candidates }
}

/// **The analysis's sites, as the protocol's locations.**
///
/// A site's range is the `#include` line in the unit; a context that does not include the file opens at `(0, 0)`,
/// which is a real position in the unit and the one a reader starts at. A site whose text cannot be read contributes
/// no location — the server cannot name a position in a file it cannot open.
#[cfg(test)]
fn answer_of<F>(session: &Session<F>, path: &Path) -> HeaderContextAnswer
where
    F: FileProvider + Clone,
{
    let chosen = session.header_context_of(path);
    let mut candidates: Vec<Location> = Vec::new();
    for site in session.header_context_sites(path) {
        let Some(uri) = path_to_uri(&site.includer) else {
            continue;
        };
        let range = match site.at {
            Some(at) => {
                let Some(held) = session
                    .file_id(&site.includer)
                    .and_then(|id| session.file(id))
                else {
                    continue;
                };
                let Some(start) = position_in_file(held, at.start_offset) else {
                    continue;
                };
                let Some(end) = position_in_file(held, at.end_offset()) else {
                    continue;
                };
                Range::new(start, end)
            }
            None => Range::new(Position::new(0, 0), Position::new(0, 0)),
        };
        candidates.push(Location { uri, range });
    }
    let chosen = chosen
        .as_ref()
        .and_then(|chosen| {
            let chosen = path_to_uri(chosen)?;
            candidates
                .iter()
                .find(|candidate| candidate.uri == chosen)
                .cloned()
        })
        .or_else(|| candidates.first().cloned());
    HeaderContextAnswer { chosen, candidates }
}

/// The declarations this extension contributes — none: an extension method has no capability.
pub struct HeaderContextCapabilities;

impl RegisterCapabilities for HeaderContextCapabilities {
    fn register_capabilities(_: &mut ServerCapabilities, _: &ClientCapabilities) {}
}

/// The read method and the write method share one capability row — see [`HeaderContextCapabilities`].
pub type SwitchHeaderContextCapabilities = HeaderContextCapabilities;

#[cfg(test)]
mod tests {
    use super::HeaderContextAnswer;
    use super::SwitchHeaderContextParams;
    use super::answer_of;
    use super::tests_support::session_with;

    /// **Both param shapes name the document**, and the context is optional — `null` and an absent field both mean
    /// "the project's resolution".
    #[test]
    fn the_params_name_a_document_and_an_optional_context() {
        let bare: SwitchHeaderContextParams = serde_json::from_str(
            r#"{"uri":"file:///p/items.h","context":{"uri":"file:///p/src/b.c","range":{"start":{"line":0,"character":0},"end":{"line":0,"character":0}}}}"#,
        )
        .expect("a bare uri and a context");
        assert_eq!(
            bare.document.the_uri().map(|uri| uri.as_str()),
            Some("file:///p/items.h")
        );
        assert_eq!(
            bare.context
                .map(|location| location.uri.as_str().to_string()),
            Some("file:///p/src/b.c".to_string())
        );

        let nested: SwitchHeaderContextParams =
            serde_json::from_str(r#"{"textDocument":{"uri":"file:///p/items.h"},"context":null}"#)
                .expect("the LSP-shaped document and an explicit null");
        assert_eq!(
            nested.document.the_uri().map(|uri| uri.as_str()),
            Some("file:///p/items.h")
        );
        assert!(nested.context.is_none());

        let absent: SwitchHeaderContextParams =
            serde_json::from_str(r#"{"textDocument":{"uri":"file:///p/items.h"}}"#)
                .expect("an absent context");
        assert!(absent.context.is_none());
    }

    /// **The answer names the sites and marks the one in force**, and a file with no sites answers `null` with an
    /// empty list.
    #[test]
    fn the_answer_lists_the_sites_and_the_one_in_force() {
        let directory = std::env::temp_dir().join("cppls-header-context-answer");
        let header = directory.join("items.h");
        let a = directory.join("a.c");
        let b = directory.join("b.c");
        let notes = directory.join("notes.txt");
        let session = session_with(&[
            (&a, "#define VALUE int\n#include \"items.h\"\n"),
            (&b, "#define VALUE double\n#include \"items.h\"\n"),
            (&header, "VALUE value;\n"),
            (&notes, "nothing\n"),
        ]);

        let answer = answer_of(&session, &header);
        assert_eq!(answer.candidates.len(), 2, "{answer:?}");
        assert_eq!(
            answer.chosen.as_ref().map(|chosen| chosen.uri.as_str()),
            Some(answer.candidates[0].uri.as_str()),
            "the chosen site is the first candidate"
        );
        assert!(
            answer.candidates[0]
                .uri
                .as_str()
                .replace('\\', "/")
                .ends_with("a.c"),
            "the project's resolution leads: {answer:?}"
        );
        assert_eq!(
            answer.candidates[0].range.start.line, 1,
            "the include line, not the top of the unit: {answer:?}"
        );

        assert_eq!(
            answer_of(&session, &notes),
            HeaderContextAnswer::default(),
            "a text file is not a header"
        );
    }
}

#[cfg(test)]
mod tests_support {
    use cpp_code_analysis::include::config::IncludePath;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    /// A session over files on an **absolute** path — the answer carries `file://` URIs, and `Url::from_file_path`
    /// refuses a relative spelling. The text is held in memory; nothing is written to disk.
    pub(super) fn session_with(files: &[(&std::path::Path, &str)]) -> Session<MemoryFiles> {
        let root = files
            .first()
            .and_then(|(path, _)| path.parent())
            .expect("a fixture names a directory")
            .to_path_buf();
        // **A Windows path is compared the way the filesystem compares it.** The resolver normalizes a candidate to
        // lowercase on Windows (the filesystem is case-insensitive); a case-sensitive store would then miss the file.
        let mut memory = MemoryFiles::new().with_case_insensitive(cfg!(windows));
        for (path, source) in files {
            memory = memory.with_file(path.to_string_lossy().to_string(), *source);
        }
        let providers = SessionFiles::new(OpenDocuments::new(), memory);
        // **The fixture's include path is its own directory**, spelled the way the configuration takes one: a quoted
        // include is searched relative to the includer first, but a project with no database states its search path.
        let config = CompilerConfig {
            root: Some(root.clone()),
            include_paths: vec![IncludePath::user(&root)],
            ..CompilerConfig::default()
        };
        let mut session =
            Session::with_config(root.clone(), providers, WatchFilter::new(root), config);
        let paths: Vec<std::path::PathBuf> =
            files.iter().map(|(path, _)| path.to_path_buf()).collect();
        session.add_project_files(paths.clone());
        // The include graph is what says which units read the header, and it is built by reading the files.
        for path in &paths {
            session.load(path);
            session.want_cooked_reading(path);
        }
        session.index_everything();
        session
    }
}

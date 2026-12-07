//! # `textDocument/switchHeaderContext` — the translation unit a header belongs to, and the header a source owns
//!
//! A header has no compilation of its own. The header-context work taught the analysis to answer *which* translation
//! unit interprets one — `[header_context]`, then the source beside it, then the include graph — and that answer is not
//! only an internal choice: a reader looking at `items.h` wants to open the file that **reads** it, and a reader looking
//! at `items.c` wants to open the header it is the context of. That is this method.
//!
//! ```text
//! items.h   →  items.c      the unit that interprets it, at its `#include` line
//! items.c   →  items.h      the header it is the context of, at the top
//! ```
//!
//! # Why an extension method, and why a list
//!
//! The protocol has no request for this, and clangd's `textDocument/switchSourceHeader` answers **one** URI with no
//! position. A header with several readers has several contexts, and the place the relation is written — the `#include`
//! line in the unit — is what makes the jump worth making. So the answer is:
//!
//! ```text
//! { "target": { "uri": …, "range": … } | null,   the one to open
//!   "candidates": [ { "uri": …, "range": … }, … ] }  the target first, then the other readers
//! ```
//!
//! `target` is `candidates[0]` when there is one, so a client that ignores the list and a client that shows a picker
//! agree about which file is the answer. A file that is neither a header nor a source, or one nothing in the project
//! joins, answers `null` and an empty list.
//!
//! # The direction, from the file's own kind
//!
//! The handler does not need a `direction` field: the server decides from the extension. A **header** answers the
//! translation units that can interpret it ([`Session::header_context_candidates`]), the resolved one first, each with
//! the `#include` line that names it. A **source** answers the headers whose own context resolves back to it — the
//! sibling by name and the included headers — and those open at their top, because the include line is in the file the
//! reader is already looking at.
//!
//! # No capability
//!
//! Like `textDocument/switchSourceHeader`, this is an extension method a client either sends or does not; there is no
//! capability to advertise. The row in [`crate::handlers`]' table exists so the module takes part in the same
//! registration as every other, and says why it contributes nothing.

use std::path::Path;

use cpp_code_analysis::FileProvider;
use cpp_code_analysis::Session;
use lsp_types::{ClientCapabilities, Location, Position, Range, ServerCapabilities};
use tokio_util::sync::CancellationToken;

use super::DocumentOrUri;
use super::RegisterCapabilities;
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_query};
use crate::util::{path_to_uri, position_in_file, uri_to_file_path};

/// **The extension method itself.**
pub enum SwitchHeaderContext {}

impl lsp_types::request::Request for SwitchHeaderContext {
    type Params = DocumentOrUri;
    type Result = SwitchHeaderContextAnswer;
    const METHOD: &'static str = "textDocument/switchHeaderContext";
}

/// **The answer**: the file to open, and every file the context relation joins.
///
/// `target` is `candidates[0]` when there is one. The two are kept apart because the protocol's requests answer one
/// object, and a client that has no picker should not have to read a list to find the target.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchHeaderContextAnswer {
    /// The file the command should open, at the place the relation is written. `None` when there is no counterpart.
    pub target: Option<Location>,
    /// Every counterpart, the target first. Empty when there is none.
    pub candidates: Vec<Location>,
}

pub async fn on_switch_header_context(
    context: ServerContextSnapshot,
    params: DocumentOrUri,
    cancel_token: CancellationToken,
) -> RequestOutcome<SwitchHeaderContextAnswer> {
    let Some(uri) = params.the_uri().cloned() else {
        // **A request that names no document** is answered with the empty answer rather than an error: the client
        // asked a question the server cannot answer, and an empty answer says so without failing the session.
        return RequestOutcome::Ready(SwitchHeaderContextAnswer::default());
    };

    snapshot_query(context.analysis(), cancel_token, move |session| {
        Some(match uri_to_file_path(&uri) {
            Some(path) => answer_of(session, &path),
            None => SwitchHeaderContextAnswer::default(),
        })
    })
    .await
}

/// **The analysis's targets, as the protocol's locations.**
///
/// A target with no `at` opens at the top of its file — `(0, 0)` is a real position, and a client that reveals it puts
/// the cursor where a reader starts reading. A file whose text cannot be read contributes no location: a target the
/// server cannot name a position in is not one the editor can open.
fn answer_of<F>(session: &Session<F>, path: &Path) -> SwitchHeaderContextAnswer
where
    F: FileProvider + Clone,
{
    let candidates: Vec<Location> = session
        .header_context_targets(path)
        .into_iter()
        .filter_map(|target| {
            let uri = path_to_uri(&target.file)?;
            let range = match target.at {
                Some(at) => {
                    let held = session.files().held(&target.file)?;
                    Range::new(
                        position_in_file(held, at.start_offset)?,
                        position_in_file(held, at.end_offset())?,
                    )
                }
                None => Range::new(Position::new(0, 0), Position::new(0, 0)),
            };
            Some(Location { uri, range })
        })
        .collect();
    SwitchHeaderContextAnswer {
        target: candidates.first().cloned(),
        candidates,
    }
}

/// The declarations this extension contributes — none: an extension method has no capability.
pub struct SwitchHeaderContextCapabilities;

impl RegisterCapabilities for SwitchHeaderContextCapabilities {
    fn register_capabilities(_: &mut ServerCapabilities, _: &ClientCapabilities) {}
}

#[cfg(test)]
mod tests {
    use super::DocumentOrUri;
    use super::SwitchHeaderContextAnswer;
    use super::answer_of;
    use super::tests_support::*;

    /// **Both param shapes name the document**, the same two `textDocument/switchSourceHeader` accepts.
    #[test]
    fn both_param_shapes_name_the_document() {
        let bare: DocumentOrUri =
            serde_json::from_str(r#"{"uri":"file:///p/items.h"}"#).expect("a bare uri");
        assert_eq!(
            bare.the_uri().map(|uri| uri.as_str()),
            Some("file:///p/items.h")
        );

        let nested: DocumentOrUri =
            serde_json::from_str(r#"{"textDocument":{"uri":"file:///p/items.c"}}"#)
                .expect("the LSP-shaped document");
        assert_eq!(
            nested.the_uri().map(|uri| uri.as_str()),
            Some("file:///p/items.c")
        );
    }

    /// **The answer's two halves agree**: the target is the first candidate, and an empty relation answers `null` and
    /// an empty list rather than a guessed file.
    ///
    /// The fixture lives on an **absolute** path because the answer carries `file://` URIs: `Url::from_file_path`
    /// refuses a relative spelling, which is the one thing a `/p/...` fixture cannot provide. The text is held in
    /// memory — nothing is written to disk.
    #[test]
    fn the_target_is_the_first_candidate() {
        let directory = std::env::temp_dir().join("cppls-switch-header-context");
        let header = directory.join("items.h");
        let source = directory.join("items.c");
        let unrelated = directory.join("notes.txt");
        let session = session_with(&[
            (&header, "int items_count(void);\n"),
            (
                &source,
                "#include \"items.h\"\nint items_count(void) { return 0; }\n",
            ),
            (&unrelated, "nothing to compile\n"),
        ]);

        let answer = answer_of(&session, &header);
        assert_eq!(answer.target, answer.candidates.first().cloned());
        assert_eq!(answer.candidates.len(), 1, "{answer:?}");
        assert_eq!(
            answer.candidates[0].range.start.line, 0,
            "the `#include` line is where the context is written: {answer:?}"
        );
        assert!(
            answer.candidates[0]
                .uri
                .as_str()
                .replace('\\', "/")
                .ends_with("items.c"),
            "the candidate is the source beside the header: {answer:?}"
        );

        // **The inverse direction answers too**, with no line of its own to point at.
        let back = answer_of(&session, &source);
        assert_eq!(back.candidates.len(), 1, "{back:?}");
        assert_eq!(back.candidates[0].range.start.line, 0);

        let nothing = answer_of(&session, &unrelated);
        assert_eq!(nothing, SwitchHeaderContextAnswer::default());
    }
}

#[cfg(test)]
mod tests_support {
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    /// A session over files on an **absolute** path — see the note in the answer test.
    pub(super) fn session_with(files: &[(&std::path::Path, &str)]) -> Session<MemoryFiles> {
        let root = files
            .first()
            .and_then(|(path, _)| path.parent())
            .expect("a fixture names a directory")
            .to_path_buf();
        let mut memory = MemoryFiles::new();
        for (path, source) in files {
            memory = memory.with_file(path.to_string_lossy().to_string(), *source);
        }
        let providers = SessionFiles::new(OpenDocuments::new(), memory);
        let mut session = Session::with_config(
            root.clone(),
            providers,
            WatchFilter::new(root),
            CompilerConfig::default(),
        );
        session.add_project_files(files.iter().map(|(path, _)| path.to_path_buf()));
        session
    }
}

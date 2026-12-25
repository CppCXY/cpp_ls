//! # `textDocument/documentHighlight` — the other places in this file the name under the cursor is used
//!
//! The analysis already answers the hard part: [`local_references_of`] resolves every identifier in a file to the
//! **declaration** it names, by C++'s own lookup (innermost scope outward, shadowing respected) rather than by spelling.
//! That is why this handler is a translation and not a search: the question "where else is this local used" is answered
//! once for the whole file, and the cursor only selects which answer to show.
//!
//! # What is highlighted, and as what
//!
//! ```text
//! the declaration's own name   DocumentHighlightKind::Write   it is where the value is introduced
//! every use                    DocumentHighlightKind::Read
//! ```
//!
//! # Why nothing is highlighted for a project-wide name
//!
//! [`local_references_of`] is about **locals**: a member, a global or a macro is resolved through the index rather than
//! through one file's scopes, and the answer would be a different query. A client asks for a highlight on every cursor
//! move, so the honest behaviour for a name this file cannot resolve alone is an empty list rather than a partial one.

use crate::handlers;
use cpp_code_analysis::FileProvider;
use cpp_code_analysis::FileView;
use cpp_code_analysis::Known;
use cpp_code_analysis::Session;
use cpp_code_analysis::VfsFile;
use cpp_code_analysis::file;
use cpp_code_analysis::sema::declarations::{LocalReferences, local_references_of};
use cpp_parser::SourceRange;
use lsp_types::{
    ClientCapabilities, DocumentHighlight, DocumentHighlightKind, DocumentHighlightParams, OneOf,
    Range, ServerCapabilities,
};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{
    RequestOutcome, ServerContextSnapshot, snapshot_database_query, snapshot_query,
};
use crate::util::{file_offset_at_position_in_written, position_in_file, uri_to_file_path};

pub async fn on_document_highlight(
    context: ServerContextSnapshot,
    params: DocumentHighlightParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Vec<DocumentHighlight>> {
    let uri = params.text_document_position_params.text_document.uri;
    let position = params.text_document_position_params.position;

    let snapshot_uri = uri.clone();
    let snapshot_position = position.clone();
    let snapshot_answer =
        snapshot_database_query(context.analysis(), cancel_token.clone(), move |snapshot| {
            let path = uri_to_file_path(&snapshot_uri)?;
            let id = snapshot.file_id_for_path(&path)?;
            let written = snapshot.written_file(id)?;
            let held = snapshot.file(id)?;
            let in_the_file =
                file_offset_at_position_in_written(&written.tokens, snapshot_position)?;
            let view = snapshot.view(&path)?;
            let offset = view.reading_offset_of(in_the_file)?;
            let locals: Vec<LocalReferences> = local_references_of(&view.scopes, &view.root)
                .into_iter()
                .filter_map(|entry| {
                    let declared_at = view
                        .file_offset_of(file::coordinates::ReadingOffset::new(
                            entry.declared_at as usize,
                        ))?
                        .get() as u32;
                    let uses = entry
                        .uses
                        .iter()
                        .filter_map(|at| {
                            view.file_offset_of(file::coordinates::ReadingOffset::new(*at as usize))
                                .map(|offset| offset.get() as u32)
                        })
                        .collect();
                    Some(LocalReferences { declared_at, uses })
                })
                .collect();
            let mut found =
                highlights_of(&held, &written.tokens.source, in_the_file.get(), &locals);
            if found.is_empty() {
                found = symbol_highlights_in_snapshot(&snapshot, &view, offset)?;
            }
            Some(found)
        })
        .await;
    match snapshot_answer {
        RequestOutcome::Ready(found) => return RequestOutcome::Ready(found),
        RequestOutcome::Cancelled(source) => return RequestOutcome::Cancelled(source),
        RequestOutcome::Missing | RequestOutcome::Failed { .. } => {}
    }

    snapshot_query(context.analysis(), cancel_token, move |session| {
        let path = uri_to_file_path(&uri)?;
        // The cursor is a file offset; the scopes are the rendered tree's. A local's offsets are mapped out of the
        // reading once, so both the local highlights and the symbol fallback land in the file the client shows.
        let written = session.written_file(&path)?;
        let held = session
            .file_id(&written.tokens.path)
            .and_then(|id| session.file(id))?;
        let in_the_file = file_offset_at_position_in_written(&written.tokens, position)?;
        let view = session.view_of(session.file_id(&path)?)?;
        let offset = view.reading_offset_of(in_the_file)?;

        let locals: Vec<LocalReferences> = local_references_of(&view.scopes, &view.root)
            .into_iter()
            .filter_map(|entry| {
                let declared_at = view
                    .file_offset_of(file::coordinates::ReadingOffset::new(
                        entry.declared_at as usize,
                    ))?
                    .get() as u32;
                let uses = entry
                    .uses
                    .iter()
                    .filter_map(|at| {
                        view.file_offset_of(file::coordinates::ReadingOffset::new(*at as usize))
                            .map(|offset| offset.get() as u32)
                    })
                    .collect();
                Some(LocalReferences { declared_at, uses })
            })
            .collect();
        let mut found = highlights_of(held, &written.tokens.source, in_the_file.get(), &locals);
        // **A member, a global or a function is not a local**, and the local answer for it is empty rather than wrong.
        // The same rule Find References applies is what fills the gap, restricted to this file: one class's member,
        // its declaration here, and its uses here.
        if found.is_empty() {
            found = symbol_highlights(session, &view, offset);
        }
        Some(found)
    })
    .await
}

/// **Every occurrence of a symbol in this file** — the answer for a member, a global or a function, where
/// [`highlights_of`] answers for a local.
///
/// The set comes from `references::name_level_offsets`, which is the rule Find References and Rename both use: one
/// class's member, its declaration, and its uses — and not another class's member of the same spelling. The protocol
/// wants a *kind* per range, so the declaration's own name is a `Write` and the rest are `Read`s; which one is a
/// declaration is asked of the same facts that produced the list.
fn symbol_highlights<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Vec<DocumentHighlight> {
    if !matches!(session.definitions(view, offset), Known::Yes(_)) {
        return Vec::new();
    }
    let here = file::paths::normalize_path(&view.path, cfg!(windows));

    let mut found = Vec::new();
    for (file, range) in handlers::references::name_level_offsets(session, view, offset, true) {
        if file::paths::normalize_path(&file, cfg!(windows)) != here {
            continue;
        }
        let Some(held) = session.file_id(&file).and_then(|id| session.file(id)) else {
            continue;
        };
        let (Some(start), Some(end)) = (
            position_in_file(held, range.start_offset),
            position_in_file(held, range.end_offset()),
        ) else {
            continue;
        };
        let kind = if is_a_declaration_here(session, view, offset, &file, range) {
            DocumentHighlightKind::WRITE
        } else {
            DocumentHighlightKind::READ
        };
        found.push(DocumentHighlight {
            range: Range { start, end },
            kind: Some(kind),
        });
    }
    found
}

fn symbol_highlights_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<Vec<DocumentHighlight>> {
    let defined = snapshot.definitions_at(view, offset)?;
    let Known::Yes(defined) = defined else {
        return Some(Vec::new());
    };
    let here = file::paths::normalize_path(&view.path, cfg!(windows));
    let mut found = Vec::new();
    for (file, range) in
        handlers::references::name_level_offsets_in_snapshot(snapshot, view, offset, true)?
    {
        if file::paths::normalize_path(&file, cfg!(windows)) != here {
            continue;
        }
        let Some(held) = snapshot
            .file_id_for_path(&file)
            .and_then(|id| snapshot.file(id))
        else {
            continue;
        };
        let (Some(start), Some(end)) = (
            position_in_file(&held, range.start_offset),
            position_in_file(&held, range.end_offset()),
        ) else {
            continue;
        };
        let is_declaration = defined.found.iter().any(|definition| {
            let Some((declared_in, fact)) = snapshot.definition_parts(definition) else {
                return false;
            };
            file::paths::normalize_path(&declared_in, cfg!(windows)) == here
                && fact.name_range == range
        });
        found.push(DocumentHighlight {
            range: Range { start, end },
            kind: Some(if is_declaration {
                DocumentHighlightKind::WRITE
            } else {
                DocumentHighlightKind::READ
            }),
        });
    }
    Some(found)
}

/// Is `(file, range)` one of the declarations the cursor's name resolves to?
fn is_a_declaration_here<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    file: &std::path::Path,
    range: SourceRange,
) -> bool {
    let Known::Yes(defined) = session.definitions(view, offset) else {
        return false;
    };
    let normalized = file::paths::normalize_path(file, cfg!(windows));
    defined.found.iter().any(|definition| {
        let Some((declared_in, fact)) = session.definition_parts(definition) else {
            return false;
        };
        file::paths::normalize_path(&declared_in, cfg!(windows)) == normalized
            && fact.name_range == range
    })
}
/// Every occurrence of the local the cursor is on — or nothing when the cursor is not on one.
///
/// A free function because the decisions are worth testing without a client: **which** declaration the cursor selects
/// (the one it is the name of, or a use of), and the extent of each highlight (the identifier, not a zero-width point).
pub fn highlights_of(
    file: &VfsFile,
    source: &str,
    offset: usize,
    locals: &[LocalReferences],
) -> Vec<DocumentHighlight> {
    let Some(entry) = locals.iter().find(|entry| {
        entry.declared_at as usize == offset || entry.uses.iter().any(|at| *at as usize == offset)
    }) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    push_highlight(
        file,
        source,
        entry.declared_at as usize,
        DocumentHighlightKind::WRITE,
        &mut found,
    );
    for at in &entry.uses {
        push_highlight(
            file,
            source,
            *at as usize,
            DocumentHighlightKind::READ,
            &mut found,
        );
    }
    found
}

/// One highlight, over the **identifier** that starts at `offset`.
fn push_highlight(
    file: &VfsFile,
    source: &str,
    offset: usize,
    kind: DocumentHighlightKind,
    found: &mut Vec<DocumentHighlight>,
) {
    let Some(text) = source.get(offset..) else {
        return;
    };
    let length = text
        .bytes()
        .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
        .count();
    let (Some(start), Some(end)) = (
        position_in_file(file, offset),
        position_in_file(file, offset + length),
    ) else {
        return;
    };
    found.push(DocumentHighlight {
        range: Range { start, end },
        kind: Some(kind),
    });
}

pub struct DocumentHighlightCapabilities;

impl RegisterCapabilities for DocumentHighlightCapabilities {
    fn register_capabilities(server: &mut ServerCapabilities, _client: &ClientCapabilities) {
        server.document_highlight_provider = Some(OneOf::Left(true));
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    use super::*;

    /// **The declaration is a write and the uses are reads, and the cursor may be on either.**
    ///
    /// The resolution itself is the analysis's — this test is about the two things the handler decides: which entry a
    /// cursor selects (a use selects its declaration's entry, not a same-spelled neighbour), and the extent of each
    /// highlight (the identifier, which is what a client underlines).
    #[test]
    fn a_local_used_twice_is_one_write_and_two_reads() {
        let text = "void f() {\n    int value = 0;\n    value = value + 1;\n}\n";
        let files = MemoryFiles::new().with_file("/p/a.cpp", text);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.load("/p/a.cpp");

        let path = PathBuf::from("/p/a.cpp");
        let held = session.files().held(&path).expect("the file is held");
        let written = session
            .written_file(&path)
            .expect("the written file is held");
        let view = session
            .view_of_the_rendering_now(&path)
            .expect("the file cooks");
        let locals: Vec<LocalReferences> = local_references_of(&view.scopes, &view.root)
            .into_iter()
            .filter_map(|entry| {
                let declared_at = view
                    .file_offset_of(file::coordinates::ReadingOffset::new(
                        entry.declared_at as usize,
                    ))?
                    .get() as u32;
                let uses = entry
                    .uses
                    .iter()
                    .filter_map(|at| {
                        view.file_offset_of(file::coordinates::ReadingOffset::new(*at as usize))
                            .map(|offset| offset.get() as u32)
                    })
                    .collect();
                Some(LocalReferences { declared_at, uses })
            })
            .collect();

        // The cursor on the first use of `value` on the third line: a use selects its declaration's entry.
        let on_a_use = text.find("value = value").expect("the fixture uses it");
        let found = highlights_of(held, &written.tokens.source, on_a_use, &locals);
        assert_eq!(found.len(), 3, "the declaration and two uses: {found:?}");
        assert_eq!(found[0].kind, Some(DocumentHighlightKind::WRITE));
        assert!(
            found[1..]
                .iter()
                .all(|highlight| highlight.kind == Some(DocumentHighlightKind::READ)),
            "the uses are reads: {found:?}"
        );
        // The highlight covers the identifier, not a zero-width point.
        assert_eq!(
            found[0].range.start.character, 8,
            "`int value`: the name starts at column 8"
        );
        assert_eq!(
            found[0].range.end.character, 13,
            "`value` is five characters"
        );

        // A cursor on nothing is no highlight at all, which is what a client expects on every blank position.
        assert!(highlights_of(held, &written.tokens.source, 0, &locals).is_empty());
    }
}
#[cfg(test)]
mod a_symbol {
    use cpp_code_analysis::file;
    use std::path::PathBuf;

    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    use super::symbol_highlights;

    const BASE_H: &str = "\
struct First {
    int _value;
    void update();
};
struct Second {
    int _value;
    void update();
};
";

    const USE_CPP: &str = "\
#include \"base.h\"
void First::update() { _value = 1; }
void Second::update() { _value = 2; }
";

    /// **A member is highlighted in this file, and another class's member is not.**
    ///
    /// The handler used to answer `[]` for every non-local, which its module documents as deliberate — but a reader
    /// with the cursor on `_value` sees nothing highlighted, and the answer is a query away: the same rule Find
    /// References applies, restricted to the file the client is showing.
    #[test]
    fn is_highlighted_in_this_file_and_another_class_is_not() {
        let files = MemoryFiles::new()
            .with_file("/p/base.h", BASE_H)
            .with_file("/p/use.cpp", USE_CPP);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([PathBuf::from("/p/base.h"), PathBuf::from("/p/use.cpp")]);
        session.index_everything();

        let path = PathBuf::from("/p/use.cpp");
        let view = session
            .view_of_the_rendering_now(&path)
            .expect("the file cooks");
        let at = USE_CPP
            .find("_value = 1")
            .expect("the fixture writes it in First::update");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the use is in the rendering");

        let found = symbol_highlights(&session, &view, at);
        println!(
            "highlights: {:?}",
            found
                .iter()
                .map(|highlight| (highlight.range.start.line, highlight.kind))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            found.len(),
            1,
            "one use in this file, and the declaration is in the header: {found:?}"
        );
        assert_eq!(found[0].range.start.line, 1, "the use in `First::update`");
    }
}

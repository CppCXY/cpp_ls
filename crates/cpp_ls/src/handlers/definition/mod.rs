//! # `textDocument/definition` — where the name at the cursor is declared
//!
//! The port template for a **pull** handler: resolve the position, ask the analysis session, turn `Known` into
//! `RequestOutcome`.
//!
//! ```text
//! uri + position ──> path + offset ──> session.view(path) ──> session.definitions(&view, offset)
//!                          │                                        │
//!                          │                                        └─ Known<ProjectDefinitions> { found, conditional }
//!                          └─ util::offset_at_position                    │
//!                                                                        └─ Yes → one location, or **all of them**
//!                                                                           No / Unknown → Missing (null)
//! ```
//!
//! **`Known` is why this handler does not guess.** `No` means "there is no such declaration" and `Unknown` means
//! "the index cannot say yet" — both answer `null`, because a client that jumps to a wrong location is worse off
//! than one that gets no location at all.
//!
//! # Why several locations, and when
//!
//! One name can cover several declarations, and the protocol has a shape for that: `Location[]` is what a client
//! shows as a peek list. `find` in `std::basic_string` is one **overload set** (seventeen declarations in MSVC's
//! library), `std::cin` is written twice in `<iostream>`, and neither is an ambiguity a reader wants to be told
//! about — they are the answer. The analysis side says which lists are worth sending
//! ([`cpp_code_analysis::ProjectIndex::definitions`]): one namespace collapses to one entry, because a namespace
//! is one entity however many files reopen it, and `std` alone has fifty-eight declarations in the index.
//!
//! A single declaration is still sent as `Scalar`, which is the shape every client has handled since before lists
//! existed — and the shape this handler sent before it could answer with more than one.
//!
//! # The range is the name, in the *declaring* file
//!
//! [`DeclFact::name_range`] is the fact's own offsets, so the range is computed by reading the declaring file
//! through the session (the buffer when it is open — a declaration in an unsaved buffer is at the offsets the user
//! can see) and mapping them onto a line and column. When that file cannot be read at all, the answer is still the
//! file, with a zero-width range at its start: a jump that lands at the top of the right file is worth having, and
//! the position of a name the analysis cannot see is not something this layer can invent.
//!
//! # The fourth answer: an `#include` points at a file
//!
//! `#include <vector>` **declares nothing** — no scope declares it, the index has no fact by that name, and the
//! macro table has no entry for it — so every question above answers "nothing found" for a line whose whole purpose
//! is to name a file. It is asked first ([`cpp_code_analysis::Session::header_at`]) because the shape at the cursor
//! decides which question applies, and there is no position at which both can be true.

use crate::handlers;
use cpp_code_analysis::BindingKind;
use cpp_code_analysis::DeclFact;
use cpp_code_analysis::FileProvider;
use cpp_code_analysis::FileView;
use cpp_code_analysis::HeaderTarget;
use cpp_code_analysis::ProjectDefinition;
use cpp_code_analysis::ProjectDefinitions;
use cpp_code_analysis::doc;
use cpp_code_analysis::file;
use cpp_code_analysis::file::view::TokensOf;
use cpp_code_analysis::sema;
use cpp_code_analysis::{DiskFiles, Known, Session};
use lsp_types::{
    ClientCapabilities, GotoDefinitionParams, GotoDefinitionResponse, Location, OneOf, Range,
    ServerCapabilities,
};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{
    ReadPurpose, Readiness, RequestOutcome, ServerContextSnapshot, snapshot_database_query,
    snapshot_query,
};
use crate::util::{
    file_offset_at_position, offset_at_position, path_to_uri, position_in, position_in_file,
    uri_to_file_path,
};

pub async fn on_goto_definition_handler(
    context: ServerContextSnapshot,
    params: GotoDefinitionParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<GotoDefinitionResponse> {
    let uri = params.text_document_position_params.text_document.uri;
    let position = params.text_document_position_params.position;

    // **A jump asked for while the file's closure is still being read waits for it.** Clicking a name just after a
    // window opens used to answer `null` from a half-built index, and the reader saw the name as unresolved; the
    // wait is bounded and read-only, exactly like hover's, and a warm index settles on the first check.
    const DEFINITION_CLOSURE_BUDGET: std::time::Duration = std::time::Duration::from_millis(2000);
    if let Some(path) = uri_to_file_path(&uri) {
        let readiness = context
            .analysis()
            .wait_for_a_readable(
                &path,
                ReadPurpose::Definition,
                DEFINITION_CLOSURE_BUDGET,
                &cancel_token,
            )
            .await;
        if readiness != Readiness::Ready {
            log::debug!(
                "definition answers provisionally: {readiness:?} for {}",
                path.display()
            );
        }
    }

    let snapshot_uri = uri.clone();
    let snapshot_position = position;
    let snapshot_answer =
        snapshot_database_query(context.analysis(), cancel_token.clone(), move |snapshot| {
            let path = uri_to_file_path(&snapshot_uri)?;
            let view = snapshot.view(&path)?;
            let offset = offset_at_position(&view, snapshot_position)?;
            let in_the_file = file_offset_at_position(&view, snapshot_position)?;
            if let Known::Yes(header) = snapshot.header_at(&view, in_the_file)? {
                return location_of_a_file_in_snapshot(&snapshot, &header)
                    .map(GotoDefinitionResponse::Scalar);
            }
            if view.root.descendants().any(|node| {
                let range = node.text_range();
                cpp_parser::CppSyntaxKind::from(node.kind())
                    == cpp_parser::CppSyntaxKind::ImportDecl
                    && offset.get() >= usize::from(range.start())
                    && offset.get() < usize::from(range.end())
            }) {
                if let Some(module) = snapshot.module_unit_at(&view, offset) {
                    return Some(GotoDefinitionResponse::Scalar(Location {
                        uri: path_to_uri(&module.file)?,
                        range: Range::new(
                            lsp_types::Position::new(0, 0),
                            lsp_types::Position::new(0, 0),
                        ),
                    }));
                }
                return None;
            }
            let source = view.written_text().unwrap_or(&view.source);
            if doc::target_at(source, in_the_file.get()).is_some() {
                return definition_of_a_documentation_link_in_snapshot(
                    &snapshot,
                    &view,
                    in_the_file,
                )
                .map(GotoDefinitionResponse::Scalar);
            }
            let id = snapshot.file_id_for_path(&path)?;
            let written = snapshot.written_file(id)?;
            if let Some(token) = written.tokens.tokens.iter().find(|token| {
                token.kind == cpp_parser::CppTokenKind::Identifier
                    && token.range.start_offset <= in_the_file.get()
                    && in_the_file.get() < token.range.end_offset()
            }) {
                let name = written
                    .tokens
                    .source
                    .get(token.range.start_offset..token.range.end_offset())?;
                if !snapshot.files_defining_macro(name)?.is_empty() {
                    return macro_definition_location_in_snapshot(
                        &snapshot,
                        &written.tokens,
                        in_the_file,
                    )
                    .map(GotoDefinitionResponse::Scalar);
                }
            }
            let found = match snapshot.definitions_at(&view, offset)? {
                Known::Yes(found) => found,
                _ => {
                    if let Some(answer) =
                        a_definition_in_the_headers_unit_in_snapshot(&snapshot, &view, offset)
                    {
                        return Some(answer);
                    }
                    return template_parameter_location(&view, offset);
                }
            };
            let found = handlers::references::narrowed_to_the_cursors_class_in_snapshot(
                &snapshot,
                &view,
                offset.get(),
                found,
            );
            let in_a_call = view.root.descendants().any(|node| {
                cpp_parser::CppSyntaxKind::from(node.kind()) == cpp_parser::CppSyntaxKind::CallExpr
                    && usize::from(node.text_range().start()) <= offset.get()
                    && offset.get() < usize::from(node.text_range().end())
            });
            if in_a_call
                && found.found.len() > 1
                && found.found.iter().any(|declaration| {
                    snapshot
                        .definition_parts(declaration)
                        .is_some_and(|(_, fact)| fact.kind == cpp_code_analysis::DeclKind::Function)
                })
            {
                // Function overloads need the Session's argument-driven ordering to choose the first
                // location; leave that set to the fallback instead of returning an ambiguous order.
                return None;
            }
            let found = definitions_where_there_are_bodies_in_snapshot(&snapshot, found);
            let mut locations = Vec::new();
            for declaration in &found.found {
                let (file, fact) = snapshot.definition_parts(declaration)?;
                let held = snapshot.file(snapshot.file_id_for_path(&file)?)?;
                let range = Range::new(
                    position_in_file(&held, fact.name_range.start_offset)?,
                    position_in_file(&held, fact.name_range.end_offset())?,
                );
                locations.push(Location {
                    uri: path_to_uri(&file)?,
                    range,
                });
            }
            match locations.len() {
                0 => None,
                1 => Some(GotoDefinitionResponse::Scalar(locations.remove(0))),
                _ => Some(GotoDefinitionResponse::Array(locations)),
            }
        })
        .await;
    match snapshot_answer {
        RequestOutcome::Ready(answer) => return RequestOutcome::Ready(answer),
        RequestOutcome::Cancelled(source) => return RequestOutcome::Cancelled(source),
        RequestOutcome::Missing | RequestOutcome::Failed { .. } => {}
    }

    // The file is read in first, under the write lock, so that the query below can be a read: a file the client has
    // open is already held by `didOpen`, and this covers the request that arrives about one that is not.

    snapshot_query(context.analysis(), cancel_token, move |session| {
        let path = uri_to_file_path(&uri)?;
        // **The cursor is read from the file's own text, and the question is asked of the same reading.**
        //
        // The note below says why for the `#include` case, and the reason does not stop there: a rendering has the
        // directives *resolved*, its line breaks **deleted**, and everything a macro expanded written out in place —
        // so a line and a column from a client name a different place in it, and the reader at that place is not the
        // reader the client is looking at. Measured on a live server: a plain identifier inside a function was read as
        // a qualified name in scope `std`, because with the whole file on one line the recovery glued the `std::` of
        // `std::string name;` to the name being typed.
        //
        // The offset and the view are taken **together**, from one reading. Resolving the position through one and
        // querying the other is the mistake this replaces — and it is not hypothetical: a completion fix that did
        // exactly that resolved the same client position to offset 53 before an edit and 26 after it.
        let view = session.view_of(session.file_id(&path)?)?;
        let offset = offset_at_position(&view, position)?;
        // **The file's own offset for the one query that lives in the file's text**: a header name is a
        // directive's argument, and `Session::header_at` parses the written text to find it. Everything below
        // works in the rendering, which is why both offsets are held and each is named.
        let in_the_file = file_offset_at_position(&view, position)?;

        // **A header name before a declaration**, because the two cannot both be here and only one of them can
        // answer: `#include <vector>` declares nothing, so the declaration question below would answer "nothing
        // found" for a name that has a perfectly good file behind it. Asked first rather than as a fallback for
        // the same reason a member query is asked before a name query — the *shape* at the cursor decides which
        // question applies, and the shape here is a directive.
        //
        // **Asked of the file's own text, not of the rendering.** A rendering has the directives *resolved*: the
        // `#include` line is gone from it, because what it stood for is written out in its place. So the one
        // position a reader most obviously wants to jump from — the header they wrote — is not in the reading the
        // rest of this handler works in, and asking there finds nothing.
        if let Known::Yes(header) = session.header_at(&view, in_the_file) {
            // A header this session cannot hold — the file is on disk but the VFS refused it — answers
            // `None` rather than a location with no range, which is the same "nothing to go to" the reader
            // had before.
            return location_of_a_file(session, &header).map(GotoDefinitionResponse::Scalar);
        }

        // **A module name or partition, which declares nothing either.** `import :shapes;` in the module unit
        // `geometry` names the partition `geometry:shapes`, which is a file of its own — reported from an editor,
        // where a jump on `:shapes` landed in `shapes.cppm`, a *different* module that happens to share the
        // partition's spelling. `Session::module_unit_at` reads the rendering tree's own import ranges, so the
        // cursor is the rendering offset here; using the file offset shifted the range whenever a comment preceded
        // the import.
        if let Some(module) = session.module_unit_at(&view, offset) {
            let uri = path_to_uri(&module.file)?;
            return Some(GotoDefinitionResponse::Scalar(Location {
                uri,
                // **At the top of the unit**, which is where a module declaration is written ([module.unit] puts it
                // before every import and every declaration). A range inside the file would need that file's text,
                // and this handler has no line index for a file the session may not hold; the name is what the hover
                // reports, and the cursor lands on the declaration.
                range: Range::new(
                    lsp_types::Position::new(0, 0),
                    lsp_types::Position::new(0, 0),
                ),
            }));
        }

        // **A macro use**, which no declaration query can answer: the cook expanded it, so the rendering holds no
        // `C23_SUM` and `definitions` is a query about *declarations* — a macro has none. Measured on a C corpus:
        // `C23_SUM(count, 1, 2, 3)` answered nothing at all, while the *hover* on the same name worked, because hover
        // asks this question and this handler did not. The `#define` is found from the **file's** text — the coordinates
        // `header_at` above uses — and the range is the macro's **name**, which is what a reader clicks.
        if let Known::Yes(found) = session.macro_at_a_file_offset(&view, in_the_file) {
            let uri = path_to_uri(&found.file)?;
            let declaring = session
                .file_id(&found.file)
                .and_then(|id| session.file(id))?;
            let range = Range::new(
                position_in_file(declaring, found.fact.range.start_offset)?,
                position_in_file(declaring, found.fact.range.end_offset())?,
            );
            return Some(GotoDefinitionResponse::Scalar(Location { uri, range }));
        }

        if let Some(found) = definition_of_a_documentation_link(session, &view, in_the_file) {
            return Some(GotoDefinitionResponse::Scalar(found));
        }

        let Known::Yes(found) = session.definitions(&view, offset) else {
            // **A header's prefix names are in its unit.** `BOOL`, `LPCSTR` and a prefix macro are declared by headers
            // the including source read before it; the header's own scope cannot answer and the cursor is still on a
            // name with a place behind it. The unit query is the same context the hover uses.
            if let Some(found) = a_definition_in_the_headers_unit(session, &view, offset) {
                return Some(found);
            }
            // **A template parameter has no fact to jump to.** It is a binding in the file's scope tree — the
            // summary does not file template parameters as declarations — so the project query answers
            // `NotDeclaredHere` even though the file resolves the name. The declaration is still a place the
            // reader can be sent: the binding carries its range. `impl<0, Elements...>` is the reported case.
            return template_parameter_location(&view, offset);
        };
        // **One class's member, not every class's.** `definitions` answers by *name*, and three classes in a real
        // project declare `_diagnosticStyle` — so a cursor inside one of them was offered all three. The cursor's own
        // class decides which is meant; see `references::narrowed_to_the_cursors_class`, which is the same rule Find
        // References applies and the reason the two answer consistently.
        let found = handlers::references::narrowed_to_the_cursors_class(
            &view,
            offset.get(),
            found,
            session.index(),
        );

        // **A declaration is not a definition, and this request is the one for definitions.** `class vector<bool,
        // _Alloc>;` forward-declares the specialization `<vector>` then defines it, and both are candidates for the
        // name — measured on MSVC's `<vector>`, a jump to `vector` offered three places, one of them the forward
        // declaration. C++ has no rule that hides it, but a reader asking *where this is defined* means the body,
        // and a list whose entries are "the definition, a promise that one exists, another definition" makes the
        // promise look like a place. What is kept per group — one file, one scope, one name — is the definitions when
        // a group has any, and everything when it has none (a declaration is a better answer than no answer).
        let found = definitions_where_there_are_bodies(session, found);

        // **The overload a call means comes first.** The protocol allows a list and a client shows it in order, so the
        // first entry is what a reader who does not pick from the popup gets — and for a call that is the declaration
        // its arguments select. The same two queries the hover marks from, so the two handlers cannot disagree.
        let chosen = chosen_definition(session, &view, offset, &found);

        let mut ordered: Vec<(bool, Location)> = Vec::new();
        for (at, declaration) in found.found.iter().enumerate() {
            let Some((file, fact)) = session.definition_parts(declaration) else {
                continue;
            };
            let Some(uri) = path_to_uri(&file) else {
                continue;
            };
            let range = name_range(session, &file, &fact).unwrap_or_default();
            ordered.push((Some(at) == chosen, Location { uri, range }));
        }
        // Stable, so everything that is not the chosen one keeps the order the index answered in.
        ordered.sort_by_key(|(is_the_one, _)| !*is_the_one);
        let mut locations: Vec<Location> =
            ordered.into_iter().map(|(_, location)| location).collect();

        match locations.len() {
            0 => None,
            1 => Some(GotoDefinitionResponse::Scalar(locations.remove(0))),
            _ => Some(GotoDefinitionResponse::Array(locations)),
        }
    })
    .await
}

/// Snapshot-native form of [`a_definition_in_the_headers_unit`]: a header's unresolved prefix
/// names are looked up in the translation unit chosen by the snapshot's header-context state.
fn a_definition_in_the_headers_unit_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<GotoDefinitionResponse> {
    let unit = snapshot.header_context_of(&view.path)?;
    let (name, _) = sema::resolve::qualified_name_at(&view.root, offset.get())?;
    if let Some(Known::Yes(found)) = snapshot.definitions_by_name(&name, &unit) {
        let declaration = found
            .found
            .iter()
            .find(|definition| {
                snapshot
                    .definition_parts(definition)
                    .is_some_and(|(_, fact)| fact.scope.is_none())
            })
            .or_else(|| found.found.first());
        if let Some(declaration) = declaration
            && let Some((file, fact)) = snapshot.definition_parts(declaration)
            && let Some(uri) = path_to_uri(&file)
            && let Some(declaring) = snapshot
                .file_id_of_path(&file)
                .and_then(|id| snapshot.file(id))
        {
            return Some(GotoDefinitionResponse::Scalar(Location {
                uri,
                range: Range::new(
                    position_in_file(&declaring, fact.name_range.start_offset)?,
                    position_in_file(&declaring, fact.name_range.end_offset())?,
                ),
            }));
        }
    }
    let site = snapshot
        .header_context_sites(&view.path)
        .into_iter()
        .find(|site| {
            file::paths::normalize_path(&site.includer, cfg!(windows))
                == file::paths::normalize_path(&unit, cfg!(windows))
        })?;
    let at = site.at?;
    let written = snapshot
        .file_id_of_path(&unit)
        .and_then(|id| snapshot.written_file(id))?;
    let at_offset = at.start_offset;
    let token = written.tokens.tokens.iter().find(|token| {
        token.kind == cpp_parser::CppTokenKind::Identifier
            && token.range.start_offset <= at_offset
            && at_offset < token.range.end_offset()
    })?;
    let token_name = written
        .tokens
        .source
        .get(token.range.start_offset..token.range.end_offset())?;
    let Known::Yes(found) =
        snapshot.macro_definition(token_name, &written.tokens.path, at_offset)?
    else {
        return None;
    };
    let declaring = snapshot.file(snapshot.file_id_of_path(&found.file)?)?;
    Some(GotoDefinitionResponse::Scalar(Location {
        uri: path_to_uri(&found.file)?,
        range: Range::new(
            position_in_file(&declaring, found.fact.range.start_offset)?,
            position_in_file(&declaring, found.fact.range.end_offset())?,
        ),
    }))
}

/// **A header name whose declaration lives in the unit that includes it.** The same two questions the hover asks:
/// a declaration in the unit's index, preferring the global one, or the macro that was defined before the include.
fn a_definition_in_the_headers_unit(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<GotoDefinitionResponse> {
    let unit = session.header_context_of(&view.path)?;
    // **The whole qualified spelling, not just the member.** A qualifier is part of the question.
    let (name, _) = sema::resolve::qualified_name_at(&view.root, offset.get())?;

    if let Known::Yes(found) = session.definitions_by_name(&name, &unit)
        && let Some(declaration) = found
            .found
            .iter()
            .find(|definition| {
                session
                    .definition_fact(definition)
                    .is_some_and(|fact| fact.scope.is_none())
            })
            .or_else(|| found.found.first())
        && let Some((file, fact)) = session.definition_parts(declaration)
        && let Some(uri) = path_to_uri(&file)
    {
        return Some(GotoDefinitionResponse::Scalar(Location {
            uri,
            range: name_range(session, &file, &fact).unwrap_or_default(),
        }));
    }

    let site = session
        .header_context_sites(&view.path)
        .into_iter()
        .find(|site| site.includer == unit)?;
    let at = site.at?;
    let unit_view = session.view_of(session.file_id(&unit)?)?;
    let Known::Yes(found) = session.macro_at_a_file_offset(
        &unit_view,
        file::coordinates::FileOffset::new(at.start_offset),
    ) else {
        return None;
    };
    let declaring = session
        .file_id(&found.file)
        .and_then(|id| session.file(id))?;
    Some(GotoDefinitionResponse::Scalar(Location {
        uri: path_to_uri(&found.file)?,
        range: Range::new(
            position_in_file(declaring, found.fact.range.start_offset)?,
            position_in_file(declaring, found.fact.range.end_offset())?,
        ),
    }))
}

/// **A template parameter's declaration, from the file's own scope tree.** The index files declarations, and a
/// template parameter is not one; the binding is still a range the reader can be placed at. Only a
/// `TemplateParameter` takes this path, so an ordinary unresolved name still answers `None`.
fn template_parameter_location(
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<GotoDefinitionResponse> {
    let Known::Yes(binding) = sema::resolve::definition_at(&view.scopes, &view.root, offset.get())
    else {
        return None;
    };
    if binding.kind != BindingKind::TemplateParameter {
        return None;
    }
    let start = position_in(
        &view.source,
        &view.line_index,
        binding.name_range.start_offset,
    )?;
    let end = position_in(
        &view.source,
        &view.line_index,
        binding.name_range.end_offset(),
    )?;
    Some(GotoDefinitionResponse::Scalar(Location {
        uri: path_to_uri(&view.path)?,
        range: Range::new(start, end),
    }))
}

/// **A jump to a file rather than to a name in it** — what `#include <vector>` points at.
///
/// The range is the **whole first line** rather than a point at the top of the file, and the difference is what a
/// client does with it: an editor that receives a scalar location *selects* the range, and a zero-width range at
/// offset zero selects nothing and scrolls to a column that may not be where anything is. The file itself is the
/// answer — a header has nothing to highlight — so the range says "here, from the beginning" and no more.
///
/// `None` when the resolved path cannot be spelled as a URI or is not in the VFS, which leaves the client with the
/// same "no definition" it had before rather than with a URI it cannot open.
fn location_of_a_file(session: &Session<DiskFiles>, header: &HeaderTarget) -> Option<Location> {
    let uri = path_to_uri(&header.resolved)?;
    let file = session
        .file_id(&header.resolved)
        .and_then(|id| session.file(id))?;

    let end_of_the_first_line = file
        .text
        .find('\n')
        .map_or_else(|| file.text.len(), |newline| newline + 1);
    let end = position_in_file(file, end_of_the_first_line)?;
    Some(Location {
        uri,
        range: Range::new(lsp_types::Position::new(0, 0), end),
    })
}

/// **The definition under a header name** — a snapshot-native counterpart of the Session helper.
fn location_of_a_file_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    header: &HeaderTarget,
) -> Option<Location> {
    let uri = path_to_uri(&header.resolved)?;
    let file = snapshot.file(snapshot.file_id_of_path(&header.resolved)?)?;
    let end_of_the_first_line = file
        .text
        .find('\n')
        .map_or_else(|| file.text.len(), |newline| newline + 1);
    let end = position_in_file(&file, end_of_the_first_line)?;
    Some(Location {
        uri,
        range: Range::new(lsp_types::Position::new(0, 0), end),
    })
}

fn macro_definition_location_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    written: &TokensOf,
    offset: file::coordinates::FileOffset,
) -> Option<Location> {
    let at = offset.get();
    let token = written.tokens.iter().find(|token| {
        token.kind == cpp_parser::CppTokenKind::Identifier
            && token.range.start_offset <= at
            && at < token.range.end_offset()
    })?;
    let name = written
        .source
        .get(token.range.start_offset..token.range.end_offset())?;
    let Known::Yes(found) = snapshot.macro_definition(name, &written.path, at)? else {
        return None;
    };
    let uri = path_to_uri(&found.file)?;
    let declaring = snapshot.file(snapshot.file_id_of_path(&found.file)?)?;
    Some(Location {
        uri,
        range: Range::new(
            position_in_file(&declaring, found.fact.range.start_offset)?,
            position_in_file(&declaring, found.fact.range.end_offset())?,
        ),
    })
}

fn definition_of_a_documentation_link_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    view: &FileView,
    in_the_file: file::coordinates::FileOffset,
) -> Option<Location> {
    let target = doc::target_at(
        view.written_text().unwrap_or(&view.source),
        in_the_file.get(),
    )?;
    let spelling = target.spelled_for_a_lookup();
    if let Some(Known::Yes(found)) = snapshot.definition_by_name(spelling, &view.path) {
        let (file, fact) = snapshot.definition_parts(&found)?;
        let declaring = snapshot.file(snapshot.file_id_of_path(&file)?)?;
        return Some(Location {
            uri: path_to_uri(&file)?,
            range: Range::new(
                position_in_file(&declaring, fact.name_range.start_offset)?,
                position_in_file(&declaring, fact.name_range.end_offset())?,
            ),
        });
    }
    let written = snapshot.written_file(snapshot.file_id_of_path(&view.path)?)?;
    macro_definition_location_in_snapshot(snapshot, &written.tokens, in_the_file)
}

/// **Where the symbol a documentation comment names is declared** — Rust's ``[`Widget::grow`]``.
///
/// A comment is trivia, so the rendering has none of it and every declaration query in this handler answers about
/// the token *after* the comment. The link is read from the file's own text and the target resolved with the same
/// query a name jump uses — `ProjectIndex::definition` — so the jump and the hover's card about it cannot disagree.
///
/// A link whose target nothing declares answers `None`, which is the same "nothing to go to" a name the analysis
/// cannot place gets.
fn definition_of_a_documentation_link<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    in_the_file: file::coordinates::FileOffset,
) -> Option<Location> {
    let target = doc::target_at(
        view.written_text().unwrap_or(&view.source),
        in_the_file.get(),
    )?;
    // **The punctuation a reference may add**: ``[`f()`]`` and ``[`MAX!`]`` say what a reader means, and neither the
    // parentheses nor the bang is part of the name.
    let spelling = target.spelled_for_a_lookup();
    if let Known::Yes(found) = session.definition_by_name(spelling, &view.path) {
        let (file, fact) = session.definition_parts(&found)?;
        let uri = path_to_uri(&file)?;
        let declaring = session.file_id(&file).and_then(|id| session.file(id))?;
        return Some(Location {
            uri,
            range: Range::new(
                position_in_file(declaring, fact.name_range.start_offset)?,
                position_in_file(declaring, fact.name_range.end_offset())?,
            ),
        });
    }

    // **A macro has no declaration to go to**, so its `#define` is the answer — the same query the handler asks for
    // a macro use, which reads the file's own text and the macro table.
    let Known::Yes(found) = session.macro_at_a_file_offset(view, in_the_file) else {
        return None;
    };
    let uri = path_to_uri(&found.file)?;
    let declaring = session
        .file_id(&found.file)
        .and_then(|id| session.file(id))?;
    Some(Location {
        uri,
        range: Range::new(
            position_in_file(declaring, found.fact.range.start_offset)?,
            position_in_file(declaring, found.fact.range.end_offset())?,
        ),
    })
}

/// The declaration's name, as a range in the file that declares it.
fn name_range(
    session: &Session<DiskFiles>,
    file: &std::path::Path,
    fact: &DeclFact,
) -> Option<Range> {
    // The declaring file, from the VFS: its text and **its line index**, which is the pair the entry was made with.
    // No parse — a name's line and column do not need a tree — and no second read of a header this session is
    // already holding.
    let declaring = session.file_id(file).and_then(|id| session.file(id))?;

    Some(Range::new(
        position_in_file(declaring, fact.name_range.start_offset)?,
        position_in_file(declaring, fact.name_range.end_offset())?,
    ))
}

pub struct DefinitionCapabilities;

/// **Keep the candidates that are written as definitions, per group — and everything when a group has none.**
///
/// A group is *one file, one scope, one name*: the same entity declared twice. `class vector<bool, _Alloc>;` and the
/// specialization that follows it are one such group, and C++ says they are two declarations of one entity — the
/// first a promise, the second the body. A reader who asked for the definition means the body, and a list that holds
/// both makes the promise look like a place to go.
///
/// # How a fact says "definition" without a field for it
///
/// A [`DeclFact`](cpp_code_analysis::DeclFact) records where a declaration is written, so the file's own text answers
/// the question: the first `{`, `:` or `;` after the declaration's range is a **body**, a **base clause** (or a
/// constructor's initializer list) — both of which only a definition has — or the semicolon that ends a declaration.
/// Measured on the four spellings that matter:
///
/// ```text
/// struct A;                range "struct A"        → `;`      a declaration
/// struct A { int x; };     range "struct A { … }"  → `;` after a `{` *inside* the range
/// struct A : public B {…}  range "struct A : public B" → `:`   a definition
/// void f(); void f() {…}   range "f()"             → `;` / `{`
/// ```
///
/// The braces are looked for **inside** the range as well, because a class's range already contains its body while a
/// function's does not; and nothing is claimed when the file's text is not held — a filter that guessed about a file
/// it cannot read would be removing answers it knows nothing about.
fn definitions_where_there_are_bodies<F: FileProvider + Clone>(
    session: &Session<F>,
    found: ProjectDefinitions,
) -> ProjectDefinitions {
    if found.found.len() < 2 {
        return found;
    }

    let written_as_a_definition: Vec<bool> = found
        .found
        .iter()
        .map(|declaration| {
            session
                .definition_parts(declaration)
                .is_some_and(|(file, fact)| is_written_as_a_definition(session, &file, &fact))
        })
        .collect();

    let describe =
        |declaration: &ProjectDefinition| -> Option<(std::path::PathBuf, Option<String>, String)> {
            let file = session.definition_path(declaration)?;
            let fact = session.definition_fact(declaration)?;
            Some((
                file,
                fact.scope.clone().map(|scope| scope.to_string()),
                fact.name.to_string(),
            ))
        };

    // The groups that have one, and the ones that do not are left whole.
    let groups_with_a_body: std::collections::HashSet<(
        std::path::PathBuf,
        Option<String>,
        String,
    )> = found
        .found
        .iter()
        .zip(&written_as_a_definition)
        .filter(|(_, definition)| **definition)
        .filter_map(|(declaration, _)| describe(declaration))
        .collect();
    if groups_with_a_body.is_empty() {
        return found;
    }

    let kept: Vec<ProjectDefinition> = found
        .found
        .into_iter()
        .zip(written_as_a_definition)
        .filter(|(declaration, definition)| {
            describe(declaration)
                .is_none_or(|group| !groups_with_a_body.contains(&group) || *definition)
        })
        .map(|(declaration, _)| declaration)
        .collect();

    ProjectDefinitions {
        found: kept,
        ..found
    }
}

/// **Is this declaration written with a body?** — see [`definitions_where_there_are_bodies`].
fn is_written_as_a_definition<F: FileProvider + Clone>(
    session: &Session<F>,
    file: &std::path::Path,
    fact: &DeclFact,
) -> bool {
    let Some(text) = session.text(file) else {
        return false;
    };
    let start = fact.range.start_offset.min(text.len());
    let end = fact.range.end_offset().min(text.len());
    let Some(written) = text.get(start..end) else {
        return false;
    };

    // **A range that ends its own declaration is a declaration** — and the semicolon is *inside* it: measured,
    // `class Box;` has the range `class Box;`, so looking past the end would find the next declaration's body and call
    // a promise a definition.
    if written.trim_end().ends_with(';') {
        return false;
    }

    // A class's range already holds its body: `struct A { int x; }` is one range, while a function's range is its
    // declarator — `f()` — with the body written after it.
    if written.contains('{') {
        return true;
    }

    for character in text.get(end..).unwrap_or_default().chars() {
        match character {
            '{' | ':' => return true,
            ';' => return false,
            _ => {}
        }
    }

    false
}

impl RegisterCapabilities for DefinitionCapabilities {
    fn register_capabilities(server_capabilities: &mut ServerCapabilities, _: &ClientCapabilities) {
        server_capabilities.definition_provider = Some(OneOf::Left(true));
    }
}

fn definitions_where_there_are_bodies_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    found: ProjectDefinitions,
) -> ProjectDefinitions {
    if found.found.len() < 2 {
        return found;
    }
    let written_as_a_definition: Vec<bool> = found
        .found
        .iter()
        .map(|declaration| {
            snapshot
                .definition_parts(declaration)
                .is_some_and(|(file, fact)| {
                    is_written_as_a_definition_in_snapshot(snapshot, &file, &fact)
                })
        })
        .collect();
    let describe =
        |declaration: &ProjectDefinition| -> Option<(std::path::PathBuf, Option<String>, String)> {
            let (file, fact) = snapshot.definition_parts(declaration)?;
            Some((
                file,
                fact.scope.clone().map(|scope| scope.to_string()),
                fact.name.to_string(),
            ))
        };
    let groups_with_a_body: std::collections::HashSet<(
        std::path::PathBuf,
        Option<String>,
        String,
    )> = found
        .found
        .iter()
        .zip(&written_as_a_definition)
        .filter(|(_, definition)| **definition)
        .filter_map(|(declaration, _)| describe(declaration))
        .collect();
    if groups_with_a_body.is_empty() {
        return found;
    }
    let kept: Vec<ProjectDefinition> = found
        .found
        .into_iter()
        .zip(written_as_a_definition)
        .filter(|(declaration, definition)| {
            describe(declaration)
                .is_none_or(|group| !groups_with_a_body.contains(&group) || *definition)
        })
        .map(|(declaration, _)| declaration)
        .collect();
    ProjectDefinitions {
        found: kept,
        ..found
    }
}

fn is_written_as_a_definition_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    file: &std::path::Path,
    fact: &DeclFact,
) -> bool {
    let Some(text) = snapshot
        .file_id_of_path(file)
        .and_then(|id| snapshot.file(id))
        .map(|file| file.text)
    else {
        return false;
    };
    let start = fact.range.start_offset.min(text.len());
    let end = fact.range.end_offset().min(text.len());
    let Some(written) = text.get(start..end) else {
        return false;
    };
    if written.trim_end().ends_with(';') {
        return false;
    }
    if written.contains('{') {
        return true;
    }
    for character in text.get(end..).unwrap_or_default().chars() {
        match character {
            '{' | ':' => return true,
            ';' => return false,
            _ => {}
        }
    }
    false
}

/// **Which declaration a call at this offset means**, as an index into `found.found`.
///
/// `None` for a name with one declaration, for a cursor that is not on a call, and for a call whose arguments select
/// nothing — the three cases in which there is no first location to move forward.
fn chosen_definition(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    found: &ProjectDefinitions,
) -> Option<usize> {
    if found.found.len() < 2 {
        return None;
    }
    // **Each declaration's parameters, structurally** — the facts resolved once through the index, which is also
    // where the list-level `...` comes from. The resolver never sees a parameter list's text.
    let parameters: Vec<sema::overload::DeclaredParameters> = found
        .found
        .iter()
        .map(|declaration| {
            let Some(fact) = session.definition_fact(declaration) else {
                return sema::overload::DeclaredParameters::default();
            };
            let Some(file) = session.definition_path(declaration) else {
                return sema::overload::DeclaredParameters::default();
            };
            session.declared_parameters_of(&file, &fact)
        })
        .collect();
    let template_parameters: Vec<Vec<String>> = found
        .found
        .iter()
        .map(|declaration| {
            let Some(fact) = session.definition_fact(declaration) else {
                return Vec::new();
            };
            let Some(file) = session.definition_path(declaration) else {
                return Vec::new();
            };
            session
                .text(file)
                .map(|text| {
                    sema::deduction::template_parameters_before(&text, fact.name_range.start_offset)
                })
                .unwrap_or_default()
        })
        .collect();
    session.the_declaration_a_call_means(view, offset, &parameters, &template_parameters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_code_analysis::file;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    /// **A documentation link jumps to what it names** — Rust's ``[`Widget::grow`]``.
    ///
    /// The link is read from the file's own text (a comment is trivia, so the rendering has none of it) and its
    /// target is resolved with the same query a name jump uses, so the card and this answer cannot disagree.
    #[test]
    fn a_documentation_link_jumps_to_the_declaration_it_names() {
        let source = "\
struct Widget {
    /// See [`Widget::grow`] for the rule.
    void grow(int by);
};
";
        let memory = MemoryFiles::new()
            .with_file("/p/a.cpp", source)
            .with_file("/p/b.cpp", "int main() { return 0; }\n");
        let providers = SessionFiles::new(OpenDocuments::new(), memory);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([std::path::PathBuf::from("/p/a.cpp")]);
        session.index_everything();
        session.load("/p/a.cpp");

        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/a.cpp"))
            .expect("the written text");
        let at = source.find("See [`").expect("the fixture") + "See [`Widget::".len();
        let found = definition_of_a_documentation_link(
            &session,
            &view,
            file::coordinates::FileOffset::new(at),
        )
        .expect("a link jumps");

        // The declarator's name — `    void grow(int by);` is line 2 (zero-based), column 9.
        assert_eq!(found.range.start.line, 2, "{found:?}");
        assert_eq!(found.range.start.character, 9, "{found:?}");
    }

    /// **A forward declaration is not a place a definition lives.**
    ///
    /// The two-definitions shape is MSVC's `<vector>`: `class vector<bool, _Alloc>;` forward-declares the
    /// specialization, and the definition with its base clause follows a few hundred lines later — so a jump to
    /// `vector` offered three places, one of them a promise. The filter keeps the two definitions and drops the
    /// promise, and a name that is *only* declared keeps its declaration (a better answer than none).
    #[test]
    fn a_forward_declaration_is_not_offered_beside_its_definition() {
        let header = "\
class Box;
class Box { int size; };
class Box<bool>;
class Box<bool> : public Box { };
class Promised;
";
        let source = "#include \"box.h\"\nBox b;\nPromised* promised;\n";
        let mut memory = MemoryFiles::new()
            .with_file("/p/box.h", header)
            .with_file("/p/main.cpp", source);
        memory = memory.with_file("/p/other.cpp", "int main() { return 0; }\n");
        let providers = SessionFiles::new(OpenDocuments::new(), memory);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([
            std::path::PathBuf::from("/p/box.h"),
            std::path::PathBuf::from("/p/main.cpp"),
        ]);
        session.index_everything();

        let found = session
            .index()
            .definitions("Box", std::path::Path::new("/p/main.cpp"));
        let Known::Yes(found) = found else {
            panic!("the name is declared: {found:?}");
        };
        assert_eq!(found.found.len(), 4, "four declarations before the filter");

        let kept = definitions_where_there_are_bodies(&session, found);
        let written: Vec<String> = kept
            .found
            .iter()
            .filter_map(|declaration| {
                let (file, fact) = session.definition_parts(declaration)?;
                let text = session.text(&file).expect("held");
                Some(text[fact.range.start_offset..fact.range.end_offset()].to_string())
            })
            .collect();
        assert_eq!(
            written.len(),
            2,
            "a forward declaration is not a definition: {written:?}"
        );
        assert!(
            written.iter().all(|declaration| declaration.contains('{')),
            "what survived is what has a body: {written:?}"
        );

        // **A name nothing defines keeps its declaration.** `Promised` is only ever forward-declared here, and a
        // declaration is a better answer than "not found" — the filter removes places that cannot be the definition,
        // it does not require one to exist.
        let known = session
            .index()
            .definitions("Promised", std::path::Path::new("/p/main.cpp"));
        let Known::Yes(known) = known else {
            panic!("the name is declared: {known:?}");
        };
        assert_eq!(
            definitions_where_there_are_bodies(&session, known)
                .found
                .len(),
            1,
            "a declaration with nothing to prefer stays"
        );
    }

    /// **A template parameter has no fact, and still has a place to jump to.** `impl<0, Elements...>` names the
    /// pack in a base clause; the file's scopes bind it, the summary files no declaration for it, and the project
    /// query therefore answers `NotDeclaredHere`. The binding's range is the declaration.
    #[test]
    fn a_template_parameter_is_a_place_to_jump_to() {
        let source = "template <typename... Elements>\n\
                      struct tuple : impl<0, Elements...> {\n\
                          int own;\n\
                      };\n";
        let memory = MemoryFiles::new().with_file("/p/a.cpp", source);
        let providers = SessionFiles::new(OpenDocuments::new(), memory);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([std::path::PathBuf::from("/p/a.cpp")]);
        session.index_everything();
        session.load("/p/a.cpp");

        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/a.cpp"))
            .expect("the written text");
        let at = source.rfind("Elements").expect("the base argument");
        let found = template_parameter_location(&view, file::coordinates::ReadingOffset::new(at))
            .expect("the parameter has a declaration");

        let GotoDefinitionResponse::Scalar(location) = found else {
            panic!("one declaration");
        };
        assert_eq!(location.range.start.line, 0);
        assert_eq!(location.range.start.character, 22);
    }
}

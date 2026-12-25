//! # `textDocument/references` — where else this name is written
//!
//! # What this answers
//!
//! **Macros, exactly.** [`Session::macro_references`] walks the four-level ladder the index documents — the candidate
//! files (a file can only use a macro it can see), the text filter (a file whose bytes do not contain the name has no
//! identifier of that name), the lexer (a comment and a string are one token, so a name inside them is not an
//! identifier at all) and then the macro environment, which is the one level that decides by meaning rather than by
//! shape.
//!
//! **And an ordinary name** — a class, a variable, a function — through [`places_of`]: the same query the code lens
//! counts, so the number a lens shows and the places a click reveals cannot disagree. That path resolves the name at
//! the cursor, asks the index for its declaration, and searches the files that can see it (its own file, its
//! includers, and the modules that import the unit it is declared in). It used to answer nothing for a symbol, which
//! is a false claim rather than a smaller truth: an empty list says "nothing uses this name", and a reader renames on
//! it. `rename` writes exactly this list.
//!
//! # Uncertain references are **shown** and not edited
//!
//! A use reached through a conditional `#include` or an `#if` is a place where the name is a macro but not
//! certainly *this* one. A reader asking "where is this used" wants to see it — it is a real occurrence of the
//! spelling, and hiding it would make the list lie about the text — while a **rename** must not touch it, which is
//! [`MacroReferences::rename`]'s own decision rather than this handler's. The protocol has nowhere to put the
//! caveat, so the list carries the occurrences and the rename carries the caution.

use crate::util;
use cpp_code_analysis::DeclFact;
use cpp_code_analysis::FileProvider;
use cpp_code_analysis::FileView;
use cpp_code_analysis::MacroReferences;
use cpp_code_analysis::ProjectDefinition;
use cpp_code_analysis::ProjectDefinitions;
use cpp_code_analysis::ProjectIndex;
use cpp_code_analysis::ReferenceBudget;
use cpp_code_analysis::ScopeKind;
use cpp_code_analysis::ScopeTree;
use cpp_code_analysis::UnknownReason;
use cpp_code_analysis::db::CppSnapshot;
use cpp_code_analysis::file;
use cpp_code_analysis::index;
use cpp_code_analysis::sema;
use cpp_code_analysis::{Known, ReferenceKind, Session};
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::SourceRange;
use cpp_parser::token_at;
use lsp_types::{ClientCapabilities, Location, ReferenceParams, ServerCapabilities};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{
    RequestOutcome, ServerContextSnapshot, snapshot_database_query, snapshot_query,
};
use crate::util::{path_to_uri, position_in_file, uri_to_file_path};

pub async fn on_references(
    context: ServerContextSnapshot,
    params: ReferenceParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Vec<Location>> {
    let uri = params.text_document_position.text_document.uri;
    let position = params.text_document_position.position;
    let include_declaration = params.context.include_declaration;

    let snapshot_uri = uri.clone();
    let snapshot_position = position;
    let snapshot_answer =
        snapshot_database_query(context.analysis(), cancel_token.clone(), move |snapshot| {
            let path = uri_to_file_path(&snapshot_uri)?;
            let id = snapshot.file_id_for_path(&path)?;
            let written = snapshot.written_file(id)?;
            let in_the_file =
                util::file_offset_at_position_in_written(&written.tokens, snapshot_position)?;
            if let Some(token) = written.tokens.tokens.iter().find(|token| {
                token.kind == cpp_parser::CppTokenKind::Identifier
                    && token.range.start_offset <= in_the_file.get()
                    && in_the_file.get() < token.range.end_offset()
            }) {
                let name = written
                    .tokens
                    .source
                    .get(token.range.start_offset..token.range.end_offset())?;
                let is_macro = !snapshot.files_defining_macro(name)?.is_empty();
                if is_macro {
                    let Known::Yes(found) =
                        snapshot.macro_references_at_written(&written.tokens, in_the_file)?
                    else {
                        return None;
                    };
                    return locations_of_macro_in_snapshot(&snapshot, &found, include_declaration);
                }
            }
            let view = snapshot.view(&path)?;
            let offset = view.reading_offset_of(in_the_file)?;
            let Known::Yes(defined) = snapshot.definitions_at(&view, offset)? else {
                return None;
            };
            let first = defined.found.first()?;
            let (first_file, first_fact) = snapshot.definition_parts(first)?;
            let places =
                places_of_in_snapshot(&snapshot, &first_fact, first_file, include_declaration)?;
            Some(
                places
                    .into_iter()
                    .filter_map(|(file, range)| {
                        let held = snapshot
                            .file_id_for_path(&file)
                            .and_then(|id| snapshot.file(id))?;
                        let start = position_in_file(&held, range.start_offset)?;
                        let end = position_in_file(&held, range.end_offset())?;
                        Some(Location {
                            uri: path_to_uri(&file)?,
                            range: lsp_types::Range::new(start, end),
                        })
                    })
                    .collect(),
            )
        })
        .await;
    match snapshot_answer {
        RequestOutcome::Ready(locations) => return RequestOutcome::Ready(locations),
        RequestOutcome::Cancelled(source) => return RequestOutcome::Cancelled(source),
        RequestOutcome::Missing | RequestOutcome::Failed { .. } => {}
    }

    snapshot_query(context.analysis(), cancel_token, move |session| {
        let path = uri_to_file_path(&uri)?;

        // **Which reading this question belongs to depends on what is under the cursor, so look.**
        //
        // A view is of the **rendering** — the file with its macros replaced, which is where declarations, types and
        // members are resolved. That is the right reading for a symbol and the wrong one for a macro: `MAX_ITEMS`
        // is not in the rendering at all, because it was replaced by what it stands for, so a question about the
        // use the cursor is on finds nothing there and answers "no references" — a false claim rather than a
        // smaller truth, and one a user would rename on.
        //
        // The file's own text is where a macro's spelling lives, so the name at the cursor is read there first and
        // the choice follows from it. Both reads are needed and neither is a fallback: each is the only reading that
        // can answer its own half.
        let written = session.written_file(&path)?;
        let in_the_file = util::file_offset_at_position_in_written(&written.tokens, position)?;
        if let Known::Yes(found) = session.macro_references_at_written(&written.tokens, in_the_file)
        {
            return locations_of_macro(session, &found, include_declaration);
        }

        // **A symbol, which is the ordinary case and was the missing one.**
        //
        // This used to fall through to the rendering and ask about a macro *again*: `locations` begins with
        // `macro_references`, so a name that is not a macro answered an empty list — measured on a real file,
        // `class Sux` answered **0 references** with `Sux sux;` two lines below it, and `sux` answered 0 with
        // `sux.print()` on the next line. The protocol has no "and there may be more" for a reference list, so an
        // empty answer is not a smaller truth: it is the claim that nothing uses the name, and a user who renames on
        // it changes the declaration and nothing else.
        //
        // The cursor is resolved from the **file's own text** — the same reading the macro check above used, and the
        // only one that can place a position inside a comment or a directive — and the search is across files, which
        // is why this handler waited for the analysis first. **The list itself is [`places_of`]**, which the code lens
        // asks too: one implementation, so the number a lens shows and the places a click reveals cannot disagree.
        let view = session.view_of(session.file_id(&path)?)?;
        let offset = view.reading_offset_of(in_the_file)?;
        match session.definitions(&view, offset) {
            Known::Yes(defined) => {
                let first = defined.found.first()?;
                let (first_file, first_fact) = session.definition_parts(first)?;
                let places = places_of(session, &first_fact, first_file, include_declaration);
                let Known::Yes(places) = places else {
                    return None;
                };
                Some(
                    places
                        .into_iter()
                        .filter_map(|(file, range)| {
                            let held = session.file_id(&file).and_then(|id| session.file(id))?;
                            let start = position_in_file(held, range.start_offset)?;
                            let end = position_in_file(held, range.end_offset())?;
                            Some(Location {
                                uri: path_to_uri(&file)?,
                                range: lsp_types::Range::new(start, end),
                            })
                        })
                        .collect(),
                )
            }
            // The analysis cannot say *which* symbol the cursor is on, or a candidate file could not be listed.
            // `None` is the protocol's "I cannot answer that" — the same refusal `rename` gives, and the honest one:
            // a list assembled from a guessed symbol is a list of the wrong things.
            Known::No | Known::Unknown(_) => None,
        }
    })
    .await
}

/// Every place the macro at `offset` is written, as locations.
///
/// # `None` while the index still has work, and why that is the honest answer
///
/// A reference list is a **claim about the whole project**: "these are the places this name is used". The protocol
/// gives it no way to say "and there may be more" — no `isIncomplete`, unlike a completion list — so an answer
/// assembled from a partially read index is not a smaller truth, it is a false one, and a user who renames on the
/// strength of it changes some uses and not others.
///
/// That state is ordinary rather than exotic: a file's summary is dropped the moment it is edited, so any request
/// that arrives between a keystroke and the next drain would be missing that file's own uses. `None` is the
/// protocol's "I cannot answer that", the same refusal `rename` gives for the same reason.
///
/// Generic over the file provider so that a test can build the refused state exactly — a session whose queue has
/// work in it — instead of hoping to catch a real one between two keystrokes.
pub fn locations<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    include_declaration: bool,
) -> Option<Vec<Location>> {
    // **Answered from what is indexed, and the omission is on the record.** This used to answer `null` while any file
    // was queued, on the reasoning that a use in an unread file would be missing — true, and the cost was that a reader
    // who asked during a project's first minute got *nothing*, which an editor shows as "no occurrences". A partial
    // list is what clangd answers in the same state, and the count below is how the next reader sees that it was
    // partial rather than complete.
    if session.pending() > 0 {
        log::info!(
            "a reference list while {} file(s) are still queued: uses in those files are not in this answer",
            session.pending()
        );
    }

    let Known::Yes(found) = session.macro_references(view, offset) else {
        // **Not a macro: a name-level answer.** The candidate rule is the macro path's own — a file can only refer to a
        // name it can see, so the files that declare it and everything that includes them. What differs is the second
        // level: a macro is decided by its environment, a name by its **scopes**, and a candidate that declares the
        // spelling as a local is therefore not searched at all rather than guessed at.
        return Some(name_level_locations(
            session,
            view,
            offset,
            include_declaration,
        ));
    };

    locations_of_macro(session, &found, include_declaration)
}

fn locations_of_macro_in_snapshot(
    snapshot: &CppSnapshot,
    found: &MacroReferences,
    include_declaration: bool,
) -> Option<Vec<Location>> {
    if found.not_looked_at > 0 || !found.unreadable.is_empty() {
        return None;
    }
    let mut locations = Vec::new();
    for file in &found.files {
        let Some(held) = snapshot
            .file_id_for_path(&file.file)
            .and_then(|id| snapshot.file(id))
        else {
            continue;
        };
        for reference in &file.references {
            if !include_declaration && matches!(reference.kind, ReferenceKind::Definition) {
                continue;
            }
            let Some(uri) = path_to_uri(&file.file) else {
                continue;
            };
            let (Some(start), Some(end)) = (
                position_in_file(&held, reference.range.start_offset),
                position_in_file(&held, reference.range.end_offset()),
            ) else {
                continue;
            };
            locations.push(Location {
                uri,
                range: lsp_types::Range::new(start, end),
            });
        }
    }
    Some(locations)
}

fn locations_of_macro<F: FileProvider + Clone>(
    session: &Session<F>,
    found: &MacroReferences,
    include_declaration: bool,
) -> Option<Vec<Location>> {
    let mut locations = Vec::new();
    for file in &found.files {
        let Some(held) = session.file_id(&file.file).and_then(|id| session.file(id)) else {
            continue;
        };
        for reference in &file.references {
            if !include_declaration && matches!(reference.kind, ReferenceKind::Definition) {
                continue;
            }
            let Some(uri) = path_to_uri(&file.file) else {
                continue;
            };
            let (Some(start), Some(end)) = (
                position_in_file(held, reference.range.start_offset),
                position_in_file(held, reference.range.end_offset()),
            ) else {
                continue;
            };
            locations.push(Location {
                uri,
                range: lsp_types::Range::new(start, end),
            });
        }
    }
    if found.not_looked_at > 0 || !found.unreadable.is_empty() {
        log::warn!(
            "no reference list for `{}`: {} candidate file(s) were not looked at and {} could not be read",
            found.name,
            found.not_looked_at,
            found.unreadable.len()
        );
        return None;
    }
    Some(locations)
}

/// **The macro the cursor is on**: its name, and the range the name occupies in this file.
///
pub struct ReferencesCapabilities;

impl RegisterCapabilities for ReferencesCapabilities {
    fn register_capabilities(server_capabilities: &mut ServerCapabilities, _: &ClientCapabilities) {
        server_capabilities.references_provider = Some(lsp_types::OneOf::Left(true));
    }
}

#[cfg(test)]
mod tests {
    use super::{locations_of_macro, name_level_offsets};
    use cpp_code_analysis::Known;
    use cpp_code_analysis::file;

    /// **The class comes from the declaration, not from where the cursor is.**
    ///
    /// `b.SpellCheck(1)` is written inside `Format` and names `Builder`'s member. A cursor on that *use* resolves to
    /// `Builder::SpellCheck`, so the owning class is `Builder` — while `the_class_the_cursor_is_in` says `Format` and
    /// therefore also keeps `this->SpellCheck(2)`, a use of a different member. The declaration is the authority.
    #[test]
    fn the_owning_class_comes_from_the_declaration_not_from_the_cursor() {
        const SOURCE: &str = "\
struct Builder { int SpellCheck(int t) { return t; } };
struct Format {
    int SpellCheck(int t) { return t; }
    int Run(Builder &b) { return b.SpellCheck(1) + this->SpellCheck(2); }
};
";
        let files = MemoryFiles::new().with_file("/p/a.cpp", SOURCE);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([PathBuf::from("/p/a.cpp")]);
        session.load("/p/a.cpp");
        session.index_everything();
        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/a.cpp"))
            .expect("a view");

        let at_the_use = SOURCE.find("b.SpellCheck").expect("the use on a Builder") + "b.".len();
        let places = name_level_offsets(
            &session,
            &view,
            file::coordinates::ReadingOffset::new(at_the_use),
            false,
        );
        assert_eq!(
            places.len(),
            1,
            "the use on the Builder, and neither Format's member nor its use"
        );
    }
    /// **The same rule across files** — two headers and a `.cpp`, which is the shape the editor reported.
    ///
    /// `format.cpp` calls `builder.SpellCheck(...)` inside `Format::NameStyleCheck`, and `builder` is a `Builder`. A list
    /// of uses of `Format::SpellCheck` must not contain it. The single-file fixture above passes; this one exists because
    /// the report was cross-file, where the candidate set is the declaring header plus its includers and the occurrence
    /// is written in a *third* file's include closure.
    #[test]
    fn a_member_use_on_another_class_is_not_this_members_use_across_files() {
        const BUILDER_H: &str = "struct Builder { int SpellCheck(int t) { return t; } };\n";
        const FORMAT_H: &str = "\
#include \"builder.h\"
struct Format {
    int NameStyleCheck(Builder &builder, int style);
    int SpellCheck(int t);
};
";
        const FORMAT_CPP: &str = "\
#include \"format.h\"
int Format::NameStyleCheck(Builder &builder, int style) { return builder.SpellCheck(style); }
int Format::SpellCheck(int t) { return t; }
";
        let files = MemoryFiles::new()
            .with_file("/p/builder.h", BUILDER_H)
            .with_file("/p/format.h", FORMAT_H)
            .with_file("/p/format.cpp", FORMAT_CPP);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([
            PathBuf::from("/p/builder.h"),
            PathBuf::from("/p/format.h"),
            PathBuf::from("/p/format.cpp"),
        ]);
        for file in ["/p/format.h", "/p/format.cpp"] {
            session.load(file);
            session.want_cooked_reading(std::path::Path::new(file));
        }
        session.index_everything();

        let view = session.view("/p/format.h").expect("the header is cooked");
        let declaration = FORMAT_H
            .rfind("int SpellCheck(int t);")
            .expect("Format's own member")
            + "int ".len();
        let declaration = view
            .reading_offset_of(file::coordinates::FileOffset::new(declaration))
            .expect("the member is in the rendering");
        let places = name_level_offsets(&session, &view, declaration, false);
        let spelled: Vec<String> = places
            .iter()
            .map(|(_, range)| range.start_offset)
            .map(|offset| format!("{offset}"))
            .collect();
        assert_eq!(
            places.len(),
            0,
            "nobody calls Format::SpellCheck; the call in format.cpp is on a Builder — got {spelled:?}"
        );
    }
    /// **A member is attributed by its declaration, not by the class the cursor is in.**
    ///
    /// Two classes with a same-named member, and a call on an instance of the *other* class written inside the first:
    /// the call names `Builder::SpellCheck` and is *written* in `Format`, so a filter that compares "the class the cursor
    /// is in" passes it and Find References for `Format::SpellCheck` lists another class's member. Measured report: a
    /// lens said 1 reference while Find All References showed the other class's function.
    #[test]
    fn a_member_use_on_another_class_is_not_this_members_use() {
        const SOURCE: &str = "\
struct Builder { int SpellCheck(int t) { return t; } };
struct Format {
    int NameStyleCheck(Builder &builder, int style) { return builder.SpellCheck(style); }
    int SpellCheck(int t) { return t; }
};
";
        let files = MemoryFiles::new().with_file("/p/a.cpp", SOURCE);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([PathBuf::from("/p/a.cpp")]);
        session.load("/p/a.cpp");
        session.index_everything();
        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/a.cpp"))
            .expect("a view");

        let declaration = SOURCE
            .rfind("int SpellCheck(int t) { return t; }")
            .expect("Format's own member")
            + "int ".len();
        let places = name_level_offsets(
            &session,
            &view,
            file::coordinates::ReadingOffset::new(declaration),
            false,
        );
        assert_eq!(
            places.len(),
            0,
            "nobody calls Format::SpellCheck; the call in NameStyleCheck is on a Builder"
        );
    }
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };
    use std::path::PathBuf;

    const LIMITS_H: &str = "#define MAX_ITEMS 64\n";
    const ITEMS_CPP: &str = "#include \"limits.h\"\nint items[MAX_ITEMS];\n";

    fn session_with_an_unread_project() -> Session<MemoryFiles> {
        let files = MemoryFiles::new()
            .with_file("/p/limits.h", LIMITS_H)
            .with_file("/p/items.cpp", ITEMS_CPP);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );

        // A project list, and the text of one file held: the state a request lands in when it arrives between a
        // keystroke and the drain — the file is readable, and the index has not read it yet.
        session.add_project_files([PathBuf::from("/p/limits.h"), PathBuf::from("/p/items.cpp")]);
        session.load("/p/items.cpp");
        session
    }

    /// **A reference list is answered while the index has work, and grows when it finishes**, deterministically.
    ///
    /// The request arrives with both files queued: the use in `items.cpp` cannot be found, because nothing has read
    /// that file. The answer is a **list of what can be seen**, not `null` — the earlier version refused, on the
    /// reasoning that a partial list is a lie, and a reader who asked during a project's first minute got nothing at
    /// all. What makes a partial list honest is that it grows: the second half is the same call after the pump, and it
    /// finds at least what the first one did.
    #[test]
    fn a_reference_list_is_partial_while_the_index_has_work_and_complete_after() {
        let mut session = session_with_an_unread_project();
        let written = session
            .written_file("/p/items.cpp")
            .expect("the file is written");
        let on_the_use = file::coordinates::FileOffset::new(
            ITEMS_CPP
                .find("MAX_ITEMS")
                .expect("the fixture uses the macro"),
        );

        assert!(
            session.pending() > 0,
            "the fixture is the state this test is about"
        );
        let partial = match session.macro_references_at_written(&written.tokens, on_the_use) {
            Known::Yes(found) => locations_of_macro(&session, &found, true).unwrap_or_default(),
            _ => Vec::new(),
        };
        assert!(
            partial.len() <= 1,
            "and it holds only what an unread `items.cpp` can already show: {partial:?}"
        );

        session.index_everything();
        assert_eq!(session.pending(), 0);

        let Known::Yes(found) = session.macro_references_at_written(&written.tokens, on_the_use)
        else {
            panic!("the macro is still answerable");
        };
        let found = locations_of_macro(&session, &found, true).expect("the index is complete now");
        assert_eq!(found.len(), 2, "the `#define` and the one use: {found:?}");
        assert!(
            found
                .iter()
                .any(|location| location.uri.as_str().ends_with("limits.h")),
            "including the file that defines it: {found:?}"
        );
        assert_eq!(
            {
                let Known::Yes(found) =
                    session.macro_references_at_written(&written.tokens, on_the_use)
                else {
                    panic!("the macro is answerable");
                };
                locations_of_macro(&session, &found, false).expect("complete")
            }
            .len(),
            1,
            "and `includeDeclaration: false` leaves the `#define` out"
        );
    }
}

/// How many candidate files one name-level find-references will read.
///
/// The same shape as `cpp_code_analysis::index::references`' macro budget: a bound that is **reported** rather than
/// silently enforced. A project this server measures is a thousand files and a closure of a few hundred, so the
/// default is past anything measured.
const NAME_REFERENCE_BUDGET: usize = 2000;

/// **Every place a declaration is used — the one answer Find References and the code lens give.**
///
/// # Why this exists beside [`name_level_offsets`]
///
/// Two queries were answering "where is this used": `textDocument/references` asked
/// [`cpp_code_analysis::Session::symbol_references`], and the code lens asked [`name_level_offsets`], which is the
/// **rename** rule. Measured on `EmmyLuaCodeStyle`: the lens read `0 references` over `LuaParseError`'s constructor
/// while Find References at the same byte listed eight uses, and `7` over `CompleteMarker`'s constructor where Find
/// References listed nineteen — a number a reader clicks and a different number they then see. So this is the
/// single implementation, and both ask it.
///
/// # What it answers, in one sentence per rule
///
/// ```text
/// the declarations, uses and definition  `symbol_references_of`, which resolves the declaration off the index —
///                                        no spelling search, no second parse for the answer itself
/// `include_declaration = false`          only the places it is *used*: the header's declaration and the definition
///                                        are where the name is introduced, and a function nobody calls must not read
///                                        `1 reference` on the line that introduces it
/// a member of a class                    occurrences that are **provably another class's** are dropped — see
///                                        [`an_occurrence_of_another_class`] for the two shapes and why the
///                                        conservative direction is "keep"
/// a constructor or a destructor          **not** filtered by class: its name *is* its class's, so `const Widget &w`
///                                        inside another class's body is a use of it, not another class's member
/// ```
///
/// # The cost
///
/// One reference query, and one parse per file that has an occurrence **when the declaration is a class member** (the
/// scopes are what say which class an occurrence sits in). The parse is cached per file for the one call, and a file
/// with no occurrence is never parsed — the same shape, and the same price, as [`name_level_offsets`].
pub fn places_of<F: FileProvider + Clone>(
    session: &Session<F>,
    fact: &DeclFact,
    file: std::path::PathBuf,
    include_declaration: bool,
) -> Known<Vec<(std::path::PathBuf, SourceRange)>> {
    let Known::Yes(found) = session.symbol_references_of(fact, file, ReferenceBudget::default())
    else {
        return Known::Unknown(UnknownReason::NotDeclaredHere(Box::from(
            fact.name.to_string(),
        )));
    };

    // **The class whose member this is** — `None` for a free function, and for a constructor, whose name is the
    // class's own. A constructor's uses are therefore every place the class name is written, which is exactly what
    // Find References answers at that byte: the language gives a constructor no name to write on its own.
    let owner = match (fact.scope.as_deref(), fact.kind) {
        (Some(scope), _) if scope != fact.name => Some(scope.to_string()),
        _ => None,
    };

    let mut parsed: std::collections::HashMap<std::path::PathBuf, Option<FileView>> =
        std::collections::HashMap::new();
    let mut places = Vec::new();
    for reference_group in &found.files {
        for reference in &reference_group.references {
            if !include_declaration
                && matches!(
                    reference.kind,
                    ReferenceKind::Declaration | ReferenceKind::Definition
                )
            {
                continue;
            }
            if let Some(owner) = &owner {
                let view = parsed
                    .entry(reference_group.file.clone())
                    .or_insert_with(|| session.view_of_the_rendering_now(&reference_group.file));
                if let Some(view) = view.as_ref()
                    && let Some(reading) = view.reading_offset_of(
                        file::coordinates::FileOffset::new(reference.range.start_offset),
                    )
                    && an_occurrence_of_another_class(session, view, reading.get(), owner)
                {
                    continue;
                }
            }
            places.push((reference_group.file.clone(), reference.range));
        }
    }

    Known::Yes(places)
}

pub(crate) fn places_of_in_snapshot(
    snapshot: &CppSnapshot,
    fact: &DeclFact,
    file: std::path::PathBuf,
    include_declaration: bool,
) -> Option<Vec<(std::path::PathBuf, SourceRange)>> {
    let owner = match (fact.scope.as_deref(), fact.kind) {
        (Some(scope), _) if scope != fact.name => Some(scope.to_string()),
        _ => None,
    };
    let Known::Yes(found) =
        snapshot.symbol_references_of(fact, file, ReferenceBudget::default())?
    else {
        return None;
    };
    let mut parsed: std::collections::HashMap<std::path::PathBuf, Option<FileView>> =
        std::collections::HashMap::new();
    let mut places = Vec::new();
    for reference_group in &found.files {
        for reference in &reference_group.references {
            if !include_declaration
                && matches!(
                    reference.kind,
                    ReferenceKind::Declaration | ReferenceKind::Definition
                )
            {
                continue;
            }
            if let Some(owner) = &owner {
                let view = parsed
                    .entry(reference_group.file.clone())
                    .or_insert_with(|| snapshot.view(&reference_group.file));
                if let Some(view) = view.as_ref()
                    && let Some(reading) = view.reading_offset_of(
                        file::coordinates::FileOffset::new(reference.range.start_offset),
                    )
                    && an_occurrence_of_another_class_in_snapshot(
                        snapshot,
                        view,
                        reading.get(),
                        owner,
                    )?
                {
                    continue;
                }
            }
            places.push((reference_group.file.clone(), reference.range));
        }
    }
    Some(places)
}

/// The locations of a **name** — a function, a class, a variable — as opposed to a macro's.
///
/// The declarations come from the index (`Session::definitions`), which is the same answer "go to definition" gives;
/// the uses come from `name_references`, which lexes the files that can see those declarations. The two are merged and
/// deduplicated, because a declaration is also a place the name is written and a client shows it once.
///
/// # A member of one class is not a member of another, and this function is where that is decided
///
/// The lexer answers *every* occurrence of the spelling, because a spelling is all a lexer can see: asking for
/// `_diagnosticStyle` on a real project answered three classes' members and eighteen uses, and a reader looking at
/// `CodeFormat::_diagnosticStyle` was shown `LuaCodeFormat`'s and `FormatState`'s as well. That is a list of the
/// **wrong entities** — a rename built on it would rewrite another class's member.
///
/// So the cursor's own class decides which declaration is meant, and an occurrence is dropped when it is *provably*
/// another class's:
///
/// ```text
/// the cursor is inside a class body     → the declaration whose `scope` is that class is the one meant
/// an occurrence is a bare name inside   → dropped: unqualified lookup in a member function finds its own
///   a member of a *different* class       class's member before anything else, so it cannot be this one
/// an occurrence has a qualifier         → kept: `x.`, `p->`, `Type::` — which class or object the receiver is
///   (`.`, `->`, `::`)                     is a type question this list does not answer, and keeping it is the
///                                         conservative direction for a reader who is looking, not renaming
/// no enclosing class at all             → kept, for the same reason
/// ```
///
/// The declarations are filtered by the same rule, which is what keeps another class's *declaration* out of the list.
pub fn name_level_offsets<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    include_declaration: bool,
) -> Vec<(std::path::PathBuf, SourceRange)> {
    let Known::Yes(defined) = session.definitions(view, offset) else {
        return Vec::new();
    };
    let Some(first) = defined.found.first() else {
        return Vec::new();
    };
    let Some(first_fact) = session.definition_fact(first) else {
        return Vec::new();
    };
    let name = first_fact.name.clone();

    // **The class the cursor is in**, which is what says *which* of the declarations is meant.
    let owner = the_class_the_cursor_is_in(&view.scopes, &view.root, offset.get());
    let defined = narrowed_to_the_cursors_class(view, offset.get(), defined, session.index());
    let aimed: Vec<&ProjectDefinition> = defined.found.iter().collect();

    // **A local's rename stays inside its own function.** A local, a parameter and a range-`for` variable are names
    // whose identity only the file's own scopes can answer — `local_references_of` is C++'s lookup, shadowing
    // respected — and the answer cannot leave the file, because nothing outside it can see the name. Renaming by
    // spelling instead would edit a *different* local of the same spelling in another function, which is exactly the
    // scope mistake this query exists to avoid.
    let mut locals_here = sema::declarations::local_references_of(&view.scopes, &view.root);
    // **Only what a function body owns is a local.** The table lists the file's bindings, and a file-scope variable is
    // one of them; asking it alone made a rename of a global take the local path and answer **only its declaration** —
    // measured: `int size = 0;` renamed nothing in the function that reads it, a half rename that breaks the build. The
    // declaration's own scope chain decides.
    locals_here.retain(|entry| {
        let Some(id) = view.scopes.scope_at(entry.declared_at as usize) else {
            return false;
        };
        view.scopes.scope_chain(id).into_iter().any(|id| {
            view.scopes.scope(id).is_some_and(|scope| {
                matches!(
                    scope.kind,
                    ScopeKind::Function | ScopeKind::Block | ScopeKind::Lambda
                )
            })
        })
    });
    // **The declaration's own entry in that table is the test.** A file-scope variable is not in it — the table is
    // about names a function body owns — so a global keeps the name path below, where the index decides.
    let target_is_a_local = aimed.iter().any(|definition| {
        session
            .definition_parts(definition)
            .is_some_and(|(file, fact)| {
                file == view.path
                    && locals_here
                        .iter()
                        .any(|entry| entry.declared_at as usize == fact.name_range.start_offset)
            })
    });
    if target_is_a_local {
        let length = aimed
            .first()
            .and_then(|definition| session.definition_fact(definition))
            .map(|fact| fact.name_range.length)
            .unwrap_or(0);
        let mut found: Vec<(std::path::PathBuf, SourceRange)> = Vec::new();
        if include_declaration {
            for definition in &aimed {
                if let Some((file, fact)) = session.definition_parts(definition) {
                    found.push((file, fact.name_range));
                }
            }
        }
        for entry in locals_here {
            if !aimed.iter().any(|definition| {
                session
                    .definition_parts(definition)
                    .is_some_and(|(_, fact)| {
                        fact.name_range.start_offset == entry.declared_at as usize
                    })
            }) {
                continue;
            }
            for use_at in entry.uses {
                found.push((view.path.clone(), SourceRange::new(use_at as usize, length)));
            }
        }
        found.sort_by_key(|(file, range)| (file.clone(), range.start_offset));
        found.dedup();
        return found;
    }

    let mut declaring: Vec<std::path::PathBuf> = aimed
        .iter()
        .filter_map(|definition| session.definition_parts(definition).map(|(file, _)| file))
        .collect();
    declaring.sort();
    declaring.dedup();

    let mut found: Vec<(std::path::PathBuf, SourceRange)> = Vec::new();
    let push = |file: &std::path::Path,
                range: SourceRange,
                found: &mut Vec<(std::path::PathBuf, SourceRange)>| {
        let key = (file.to_path_buf(), range);
        if !found.contains(&key) {
            found.push(key);
        }
    };

    if include_declaration {
        for definition in &aimed {
            if let Some((file, fact)) = session.definition_parts(definition) {
                push(&file, fact.name_range, &mut found);
            }
        }
    }

    let read =
        |path: &std::path::Path| session.files().held(path).map(|file| file.text.to_string());
    let references = index::references::name_references(
        &|path| session.index().includers_of(path),
        &read,
        &name,
        &declaring,
        NAME_REFERENCE_BUDGET,
    );
    // **One parse per candidate file, and only if it has an occurrence.** The scopes are what says which class an
    // occurrence is inside, and a file with no occurrence of the name is never parsed.
    let mut parsed: std::collections::HashMap<std::path::PathBuf, Option<FileView>> =
        std::collections::HashMap::new();
    for (file, ranges) in references.found {
        let scopes = match &owner {
            Some(class) => {
                let view = parsed
                    .entry(file.clone())
                    .or_insert_with(|| session.view_of_the_rendering_now(&file));
                view.as_ref().map(|view| (class, view))
            }
            None => None,
        };
        for range in ranges {
            if let Some((class, view)) = &scopes
                && let Some(reading) =
                    view.reading_offset_of(file::coordinates::FileOffset::new(range.start_offset))
                && an_occurrence_of_another_class(session, view, reading.get(), class)
            {
                continue;
            }
            push(&file, range, &mut found);
        }
    }

    // **A use that lands on a local is not this name's use.** A candidate file may declare its own `size`, and every
    // occurrence of the spelling inside that function is *that* local's — the file-level guard in the scan used to skip
    // the whole file for it, which lost the use of a file-scope name in another function of the same file (measured: a
    // rename of `int size = 0;` answered 0 places). The question is per occurrence, and the file's own scopes answer it:
    // the occurrence is dropped when it resolves to a binding a function body owns.
    let mut kept: Vec<(std::path::PathBuf, SourceRange)> = Vec::new();
    let mut parsed: std::collections::HashMap<std::path::PathBuf, Option<FileView>> =
        std::collections::HashMap::new();
    for (file, range) in found {
        let view = parsed
            .entry(file.clone())
            .or_insert_with(|| session.view_of_the_rendering_now(&file));
        let Some(view) = view else {
            // A file this session cannot hold keeps its places: the answer is a name, and dropping them silently would
            // be the partial list this whole function exists to avoid.
            kept.push((file, range));
            continue;
        };
        let reading =
            view.reading_offset_of(file::coordinates::FileOffset::new(range.start_offset));
        if reading.is_some_and(|reading| resolves_to_a_function_local(view, reading.get())) {
            continue;
        }
        kept.push((file, range));
    }
    let mut found = kept;

    // **A declaration is not a use.** `name_references` reports every occurrence whose *spelling* matches, and one of
    // them is the same entity's own declaration — the `.cpp` definition beside the header's declaration — which a list
    // of *uses* must not contain. Measured on a fixture: `grow` declared in a header, defined and called twice in a
    // `.cpp`, answered 3 places where there are 2 uses — which is also why a count over the same name read one too
    // many. The offsets come from the index's own facts, so no second parse is paid for.
    if !include_declaration {
        // A path is compared **as text, lowercased**, because the index's entries and the session's paths arrive
        // spelled differently (measured on a real project: the `.cpp` candidates came back
        // `c:/users/…/codestylechecker.cpp` while the fact said `C:\Users\…\CodeStyleChecker.cpp`).
        fn key(file: &std::path::Path) -> String {
            file.to_string_lossy().to_lowercase().replace('\\', "/")
        }
        let declared: std::collections::HashSet<(String, usize)> = session
            .index()
            .every_fact_named(&name)
            .into_iter()
            .filter(|(_, fact)| fact.name == name)
            .map(|(file, fact)| (key(&file), fact.name_range.start_offset))
            .collect();
        found.retain(|(file, range)| !declared.contains(&(key(file), range.start_offset)));
    }

    found
}

/// The snapshot-side equivalent for global/free-symbol names (no enclosing class filter, and therefore exact).
/// Returns `None` for a class-scoped name because that filter still needs Session type-at.
pub(crate) fn name_level_offsets_in_snapshot(
    snapshot: &CppSnapshot,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    include_declaration: bool,
) -> Option<Vec<(std::path::PathBuf, SourceRange)>> {
    let Some(Known::Yes(defined)) = snapshot.definitions_at(view, offset) else {
        return Some(Vec::new());
    };
    let first = defined.found.first()?;
    let name = snapshot.definition_parts(first)?.1.name.clone();
    let owner = the_class_the_cursor_is_in(&view.scopes, &view.root, offset.get());

    let mut locals_here = sema::declarations::local_references_of(&view.scopes, &view.root);
    locals_here.retain(|entry| {
        let Some(id) = view.scopes.scope_at(entry.declared_at as usize) else {
            return false;
        };
        view.scopes.scope_chain(id).into_iter().any(|id| {
            view.scopes.scope(id).is_some_and(|scope| {
                matches!(
                    scope.kind,
                    ScopeKind::Function | ScopeKind::Block | ScopeKind::Lambda
                )
            })
        })
    });
    if defined.found.iter().any(|definition| {
        snapshot
            .definition_parts(definition)
            .is_some_and(|(file, fact)| {
                file == view.path
                    && locals_here
                        .iter()
                        .any(|entry| entry.declared_at as usize == fact.name_range.start_offset)
            })
    }) {
        return None;
    }

    let mut declaring: Vec<std::path::PathBuf> = defined
        .found
        .iter()
        .filter_map(|definition| snapshot.definition_parts(definition).map(|(file, _)| file))
        .collect();
    declaring.sort();
    declaring.dedup();

    let mut found: Vec<(std::path::PathBuf, SourceRange)> = Vec::new();
    let push = |file: &std::path::Path,
                range: SourceRange,
                found: &mut Vec<(std::path::PathBuf, SourceRange)>| {
        let key = (file.to_path_buf(), range);
        if !found.contains(&key) {
            found.push(key);
        }
    };
    if include_declaration {
        for definition in &defined.found {
            if let Some((file, fact)) = snapshot.definition_parts(definition) {
                push(&file, fact.name_range, &mut found);
            }
        }
    }

    let read = |path: &std::path::Path| {
        snapshot
            .file_id_for_path(path)
            .and_then(|id| snapshot.file(id))
            .map(|file| file.text.to_string())
    };
    let references = index::references::name_references(
        &|path| snapshot.includers_of(path).unwrap_or_default(),
        &read,
        &name,
        &declaring,
        NAME_REFERENCE_BUDGET,
    );
    for (file, ranges) in references.found {
        for range in ranges {
            push(&file, range, &mut found);
        }
    }

    let mut parsed: std::collections::HashMap<std::path::PathBuf, Option<FileView>> =
        std::collections::HashMap::new();
    let mut kept = Vec::new();
    for (file, range) in found {
        let view = parsed
            .entry(file.clone())
            .or_insert_with(|| snapshot.view(&file));
        let Some(view) = view else {
            kept.push((file, range));
            continue;
        };
        let reading =
            view.reading_offset_of(file::coordinates::FileOffset::new(range.start_offset));
        if let Some(reading) = reading {
            if let Some(owner) = &owner
                && an_occurrence_of_another_class_in_snapshot(snapshot, view, reading.get(), owner)?
            {
                continue;
            }
            if resolves_to_a_function_local(view, reading.get()) {
                continue;
            }
        }
        kept.push((file, range));
    }
    let mut found = kept;

    if !include_declaration {
        fn key(file: &std::path::Path) -> String {
            file.to_string_lossy().to_lowercase().replace('\\', "/")
        }
        let declared: std::collections::HashSet<(String, usize)> = snapshot
            .every_fact_named(&name)?
            .into_iter()
            .filter(|(_, fact)| fact.name == name)
            .map(|(file, fact)| (key(&file), fact.name_range.start_offset))
            .collect();
        found.retain(|(file, range)| !declared.contains(&(key(file), range.start_offset)));
    }
    Some(found)
}

/// [`name_level_offsets`], as protocol positions.
fn name_level_locations<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    include_declaration: bool,
) -> Vec<Location> {
    name_level_offsets(session, view, offset, include_declaration)
        .into_iter()
        .filter_map(|(file, range)| {
            let uri = path_to_uri(&file)?;
            // A path is only a lookup key until it becomes the one identity every access uses.
            let id = session.file_id(&file)?;
            let held = session.file(id)?;
            let start = util::position_in(&held.text, &held.line_index, range.start_offset)?;
            let end = util::position_in(&held.text, &held.line_index, range.end_offset())?;
            Some(Location {
                uri,
                range: lsp_types::Range { start, end },
            })
        })
        .collect()
}
/// The **innermost class** whose body contains `offset` — by name, which is what a `DeclFact::scope` carries.
///
/// # The two ways a position is "inside a class", and only one of them is a scope
///
/// A member function defined **inside** its class body has a class scope around the position, and the scope tree says
/// so. A member function defined **outside** it — `void CodeFormat::UpdateCodeStyle() { … }` in a `.cpp`, which is
/// where most code a reader asks about lives — has no class scope at all: the position is inside a *function* at file
/// scope, and the class exists only in the declarator's text (`CodeFormat::UpdateCodeStyle`).
///
/// Both are answered here, because the second is the ordinary case in a real project: without it every reference
/// query in a `.cpp` had no class to compare against and nothing was filtered.
pub fn the_class_the_cursor_is_in(
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    offset: usize,
) -> Option<String> {
    if let Some(id) = scopes.scope_at(offset)
        && let Some(class) = scopes.scope_chain(id).into_iter().find_map(|id| {
            let scope = scopes.scope(id)?;
            (scope.kind == ScopeKind::Class)
                .then(|| scope.name.as_ref().map(|name| name.to_string()))
                .flatten()
        })
    {
        return Some(class);
    }
    // **The class a qualified definition names.** `void CodeFormat::UpdateCodeStyle(…)` is a `FunctionDef` whose
    // declarator reads `CodeFormat::UpdateCodeStyle`, so the last `::` segment before the parameter list is the class.
    let token = token_at(root, offset)?;
    // **A definition parses as a `Declaration` with a body**, not as a `FunctionDef` — measured by printing the
    // ancestors of a name inside one: `IdentifierExpr, BinaryExpr, ExpressionStat, CompoundStat, Declaration,
    // TranslationUnit`. Both kinds are accepted because a function defined *inside* a class body is the other shape.
    let definition = token.parent_ancestors().find(|node| {
        matches!(
            CppSyntaxKind::from(node.kind()),
            CppSyntaxKind::FunctionDef | CppSyntaxKind::Declaration
        )
    })?;
    // **The declaration's own text, up to its parameter list.** The `InitDeclarator` of a definition holds only
    // `()` — measured: `void First::update() { … }` has children `[DeclSpecifierSeq, InitDeclarator, CompoundStat]`
    // and the declarator's text is `"()"` — so the qualified spelling lives in the declaration, and the first `(`
    // ends the signature.
    let text = definition.text().to_string();
    let before_the_parameters = text.split('(').next()?.trim();
    let (before_the_name, _) = before_the_parameters.rsplit_once("::")?;
    // **The last identifier before the name is the class**, not the whole left side: `void First::update` splits
    // into `void First` and `update`, and `void First` is not a class spelling. `ns::C::f` gives `C`, because a
    // `DeclFact::scope` carries the last segment and the class itself is the last word of what is left.
    before_the_name
        .rsplit(|character: char| !(character.is_alphanumeric() || character == '_'))
        .next()
        .map(str::trim)
        .filter(|class| !class.is_empty())
        .map(str::to_string)
}

/// **The declarations the cursor's own class is about**, when the cursor is inside a class and the name is one of its
/// members — the rule [`name_level_locations`] and Go to Definition both need.
///
/// Reported twice from the same screenshot: Go to Definition on `_diagnosticStyle` listed three classes' members, and
/// Find References listed the same three twice over. A member of one class is not a member of another, and the cursor's
/// enclosing class is what says which one is meant.
///
/// A name the class does **not** declare itself is left alone: lookups reached further out (a base's member, a
/// namespace's name), and the whole list is the honest answer then.
pub(crate) fn narrowed_to_the_cursors_class(
    view: &FileView,
    offset: usize,
    found: ProjectDefinitions,
    index: &ProjectIndex,
) -> ProjectDefinitions {
    let Some(class) = the_class_the_cursor_is_in(&view.scopes, &view.root, offset) else {
        return found;
    };
    let inside: Vec<ProjectDefinition> = found
        .found
        .iter()
        .filter(|definition| {
            index
                .definition_fact(definition)
                .is_some_and(|fact| fact.scope.as_deref() == Some(class.as_str()))
        })
        .cloned()
        .collect();
    if inside.is_empty() {
        return found;
    }
    let mut narrowed = found;
    narrowed.found = inside;
    narrowed
}

pub(crate) fn narrowed_to_the_cursors_class_in_snapshot(
    snapshot: &CppSnapshot,
    view: &FileView,
    offset: usize,
    found: ProjectDefinitions,
) -> ProjectDefinitions {
    let Some(class) = the_class_the_cursor_is_in(&view.scopes, &view.root, offset) else {
        return found;
    };
    let inside: Vec<ProjectDefinition> = found
        .found
        .iter()
        .filter(|definition| {
            snapshot
                .fact_of_ref(definition.fact)
                .is_some_and(|fact| fact.scope.as_deref() == Some(class.as_str()))
        })
        .cloned()
        .collect();
    if inside.is_empty() {
        return found;
    }
    let mut narrowed = found;
    narrowed.found = inside;
    narrowed
}
/// **Is this occurrence provably another class's member?** — the filter [`name_level_locations`] applies.
///
/// Two shapes, and they are answered by different questions because the language answers them differently:
///
/// ```text
/// a bare name       `_value` inside `Second::update` — unqualified lookup finds that class's member first, so a
///                   different enclosing class proves it is not this one
/// a qualified name  `other._value` / `p->_value` / `Type::_value` — the *receiver's type* is what decides, and
///                   `Session::type_at` is the same inference every other query uses
/// ```
///
/// A receiver whose type cannot be worked out keeps the occurrence: a list a reader cannot rename from is a
/// smaller problem than a list that hides a use.
fn an_occurrence_of_another_class_in_snapshot(
    snapshot: &CppSnapshot,
    view: &FileView,
    offset: usize,
    owner: &str,
) -> Option<bool> {
    if let Some(access) = sema::resolve::member_access_at(&view.root, offset)
        && access.member_range.start_offset == offset
    {
        let at =
            file::coordinates::ReadingOffset::new(usize::from(access.object.text_range().start()));
        return match snapshot.type_at(view, at)? {
            Known::Yes(found) => Some(
                found
                    .type_value
                    .as_ref()
                    .map_or_else(
                        || sema::types::parse_type_spelling(&found.type_of),
                        Clone::clone,
                    )
                    .class_name()
                    .is_some_and(|class| !the_same_class(class, owner)),
            ),
            _ => Some(false),
        };
    }
    Some(
        the_class_the_cursor_is_in(&view.scopes, &view.root, offset)
            .is_some_and(|class| !the_same_class(&class, owner)),
    )
}

fn an_occurrence_of_another_class<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: usize,
    owner: &str,
) -> bool {
    use cpp_code_analysis::Known;

    // **Qualified**: the member access the occurrence is in names it, and its object's type is the answer.

    if let Some(access) = sema::resolve::member_access_at(&view.root, offset)
        && access.member_range.start_offset == offset
    {
        let at =
            file::coordinates::ReadingOffset::new(usize::from(access.object.text_range().start()));
        return match session.type_at(view, at) {
            Known::Yes(found) => found
                .type_value
                .as_ref()
                .map_or_else(
                    || sema::types::parse_type_spelling(&found.type_of),
                    Clone::clone,
                )
                .class_name()
                .is_some_and(|class| !the_same_class(class, owner)),
            _ => false,
        };
    }

    // **Bare**: the enclosing class decides, and a class that is not this one means the name is not this member.
    match the_class_the_cursor_is_in(&view.scopes, &view.root, offset) {
        Some(class) => !the_same_class(&class, owner),
        None => false,
    }
}

/// **Are these two spellings the same class?** — equal spellings, or one bare and the other qualified.
///
/// The owner comes from a declaration fact, which is **qualified** when the class is in a namespace or a module
/// (`math::Point`), while the class a use's object has may be written bare (`Point`). Comparing the two as strings
/// called every use another class's: measured on the `cpp_modules` fixture, `point.length_squared()` in `main.cpp`
/// was dropped as "another class's member" because `Point != math::Point`, and Find References answered **0** for a
/// method used twice. Two *qualified* spellings that differ are deliberately not equal — `a::Point` and `b::Point` are
/// two classes, and the conservative direction here is to keep the occurrence.
fn the_same_class(one: &str, other: &str) -> bool {
    fn bare(spelling: &str) -> &str {
        spelling.rsplit("::").next().unwrap_or(spelling)
    }
    if one == other {
        return true;
    }
    bare(one) == bare(other) && !(one.contains("::") && other.contains("::"))
}
#[cfg(test)]
mod name_level {
    use cpp_code_analysis::file;
    use std::path::PathBuf;

    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    use super::name_level_locations;

    const BASE_H: &str = "struct Widget {\n    int size;\n};\n";
    const USE_CPP: &str = "#include \"base.h\"\nvoid f(Widget w) {\n    (void)w.size;\n}\n";

    /// **A name's references cross files, and the declaration is one of them.**
    ///
    /// The candidate rule is the macro path's — a file can only refer to a name it can see — and the second level is
    /// scopes: `use.cpp` does not declare `Widget` itself, so its identifiers are name-level uses. The assertion that
    /// matters for a reader is that the answer spans **both** files; the one that matters for a rename is that the
    /// declaration is in the list when it is asked for.
    #[test]
    fn a_class_declared_in_a_header_is_referenced_from_the_file_that_includes_it() {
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

        let use_path = PathBuf::from("/p/use.cpp");
        let view = session
            .view_of_the_rendering_now(&use_path)
            .expect("the file cooks");
        let at = USE_CPP.find("Widget").expect("the fixture uses it");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");

        let locations = name_level_locations(&session, &view, at, true);

        assert!(
            locations
                .iter()
                .any(|found| found.uri.path().ends_with("base.h")),
            "the declaration in the header is one of the references: {locations:?}"
        );
        assert!(
            locations
                .iter()
                .any(|found| found.uri.path().ends_with("use.cpp")),
            "and the use in the file that included it: {locations:?}"
        );
    }
}
#[cfg(test)]
mod a_member_of_one_class {
    use cpp_code_analysis::file;
    use std::path::PathBuf;

    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    use super::name_level_locations;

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

    /// **One class's member is not another class's**, and the declaration in the header is one of its references.
    ///
    /// Measured from a reader's screenshot: Find References on `_diagnosticStyle` answered three classes' members and
    /// eighteen uses, all by spelling, and no header at all. The spelling is all a lexer can see, so the filter is a
    /// scope question — and for a `.cpp` the class is not a scope but the prefix of a qualified definition
    /// (`void First::update()`), which is the case this test pins.
    #[test]
    fn is_not_another_class_member_and_the_header_declaration_counts() {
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
        // The cursor on `_value` **inside `First::update`** — the member the reader asked about.
        let at = USE_CPP
            .find("_value = 1")
            .expect("the fixture writes the member in First::update");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the member is in the rendering");

        let locations = name_level_locations(&session, &view, at, true);
        println!(
            "references: {:?}",
            locations
                .iter()
                .map(|found| (found.uri.path().to_string(), found.range.start.line))
                .collect::<Vec<_>>()
        );

        assert!(
            locations
                .iter()
                .any(|found| found.uri.path().ends_with("base.h")),
            "the declaration in the header is a reference: {locations:?}"
        );
        assert_eq!(
            locations
                .iter()
                .filter(|found| found.uri.path().ends_with("use.cpp"))
                .count(),
            1,
            "one use — `First::update`'s — and not `Second`'s: {locations:?}"
        );
    }
}
#[cfg(test)]
mod a_file_the_session_does_not_hold {
    use crate::util;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    /// **A held file is positioned through its `FileId`.** Text and LineIndex come from the VFS entry, not from a
    /// fresh read + fresh `LineIndex::parse`.
    #[test]
    fn is_positioned_through_its_file_id() {
        let root = std::env::temp_dir().join("cpp_ls-references-disk");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("a scratch directory");
        let header = root.join("only_on_disk.h");
        let source = "struct Widget {\n    int size;\n};\n";

        let files = MemoryFiles::new().with_file(&header, source);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            &root,
            providers,
            WatchFilter::new(&root),
            CompilerConfig::default(),
        );
        let id = session.load(&header).expect("the loader owns this file");
        assert_eq!(session.file_id(&header), Some(id));
        let held = session.file(id).expect("the id names the held file");

        // The `size` of line 2, counted from zero: its position is line 1, character 8.
        let at = "struct Widget {\n    int ".len();
        let found = util::position_in(&held.text, &held.line_index, at)
            .expect("the held file's index places the offset");
        println!("{header:?} at {at} → {found:?}");
        assert_eq!(found.line, 1);
        assert_eq!(found.character, 8);
    }
}
#[cfg(test)]
mod a_definition_in_a_class {
    use super::narrowed_to_the_cursors_class;
    use cpp_code_analysis::Known;
    use cpp_code_analysis::file;
    use std::path::PathBuf;

    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    /// **Go to Definition on a member answers its own class's declaration, not every class's.**
    ///
    /// The first screenshot of this report: three `_diagnosticStyle`s, from `CodeFormat`, `FormatState` and
    /// `DiagnosticBuilder`, offered for a cursor inside one of them. `definitions` answers by name — it has to, a name
    /// is what a lookup is — so the narrowing belongs to the caller that knows where the cursor is.
    #[test]
    fn is_the_class_the_cursor_is_in() {
        let base = "\
struct First {
    int _value;
    void update();
};
struct Second {
    int _value;
    void update();
};
";
        let use_cpp = "\
#include \"base.h\"
void First::update() { _value = 1; }
";
        let files = MemoryFiles::new()
            .with_file("/p/base.h", base)
            .with_file("/p/use.cpp", use_cpp);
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
        let at = use_cpp.find("_value").expect("the fixture uses it");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the member is in the rendering");

        let Known::Yes(found) = session.definitions(&view, at) else {
            panic!("`_value` is declared");
        };
        println!(
            "before: {:?}",
            found
                .found
                .iter()
                .map(|definition| {
                    session
                        .definition_fact(definition)
                        .map(|fact| fact.qualified_name())
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
        );
        assert_eq!(found.found.len(), 2, "the fixture is two classes' members");

        let narrowed = narrowed_to_the_cursors_class(&view, at.get(), found, session.index());
        let names: Vec<String> = narrowed
            .found
            .iter()
            .map(|definition| {
                session
                    .definition_fact(definition)
                    .map(|fact| fact.qualified_name())
                    .unwrap_or_default()
            })
            .collect();
        println!("after: {names:?}");
        assert_eq!(
            names,
            ["First::_value"],
            "the cursor is in `First::update`, so that is the declaration meant"
        );
    }
}
#[cfg(test)]
mod a_receiver_of_another_class {
    use cpp_code_analysis::file;
    use std::path::PathBuf;

    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    use super::name_level_locations;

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
void Second::update() {
    First first;
    first._value = 2;    // First's member, reached through a First
    _value = 3;          // Second's member
}
";

    /// **A qualified use is the receiver's**, so `first._value` belongs to `First` even from `Second`'s member.
    ///
    /// This is the half the bare-name rule cannot answer: the occurrence is inside `Second::update`, which would make
    /// every unqualified `_value` there `Second`'s — and it is, except the one behind `.`. The receiver's type decides,
    /// with the same inference every other query uses.
    #[test]
    fn is_the_receivers_and_a_bare_name_is_the_enclosing_class() {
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

        // **From `First::update`**: its own use, the receiver-qualified one, and not `Second`'s.
        let at = USE_CPP
            .find("_value = 1")
            .expect("the fixture writes it in First::update");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the member is in the rendering");
        let found = name_level_locations(&session, &view, at, true);
        let lines: Vec<u32> = found
            .iter()
            .filter(|location| location.uri.path().ends_with("use.cpp"))
            .map(|location| location.range.start.line)
            .collect();
        println!("lines in use.cpp for First::_value: {lines:?}");
        assert_eq!(
            lines,
            [1, 4],
            "the bare use in `First::update` and the receiver-qualified one — not `Second`'s own"
        );
    }
}

/// **Does this occurrence resolve to a binding a function body owns?** — a local, a parameter, a loop variable.
///
/// The file's own scopes answer it (`definition_at`), and the declaration's scope chain says whether the binding lives
/// inside a function. That is the per-occurrence question the scan cannot ask and the reason a file-level "declares a
/// local" guard was wrong: the same file can hold a local `size` *and* a use of a file-scope `size`.
fn resolves_to_a_function_local(view: &FileView, offset: usize) -> bool {
    let Known::Yes(binding) = sema::resolve::definition_at(&view.scopes, &view.root, offset) else {
        return false;
    };
    view.scopes
        .scope_chain(binding.scope)
        .into_iter()
        .any(|id| {
            view.scopes.scope(id).is_some_and(|scope| {
                matches!(
                    scope.kind,
                    ScopeKind::Function | ScopeKind::Block | ScopeKind::Lambda
                )
            })
        })
}

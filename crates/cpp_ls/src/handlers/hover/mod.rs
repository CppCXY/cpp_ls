//! # `textDocument/hover` — what the name under the cursor is
//!
//! Three questions, in the order the preprocessor asks them:
//!
//! ```text
//! 1. is this a macro?        a name that a #define settles IS that macro at this point in the file
//! 2. otherwise, what does it name?  the index's declaration, rendered from what the fact records
//! 3. and if it names nothing, what is it?  the type of the expression the cursor is in — see below
//! ```
//!
//! Macros first because that is what the text means: `#define WIDGET_MAX 8` makes `WIDGET_MAX` eight, and a hover
//! that instead described some declaration of the same spelling would describe a name the compiler never saw. The
//! analysis answers that question the same way — `macro_across_files` walks the `#define`/`#undef` history before
//! the cursor's offset, and `#undef` counts, so a name that *was* a macro answers "not a macro here" rather than
//! pointing at the definition it no longer has.
//!
//! # What is shown, and what is deliberately not
//!
//! The declaration **as the file writes it** (the fact carries the declaration's range, and the text is read
//! through the session — the buffer for an open file), the qualified name, what kind of thing it is, its written
//! type or return type, the documentation comment above it, and the caveats the fact itself records: a declaration
//! inside a conditional block, or one the parser recovered around. That is the point of a fact-only hover:
//! everything shown is something the analysis *knows*, and nothing is a guess dressed as a signature.
//!
//! The third question is the one a cursor on `this`, `*p` or `f(1)` needs, and it is asked **only** when the
//! second one names nothing: a name is what a reader is asking about, and the type of the expression around it is
//! a fallback rather than a second answer competing with the first.
//!
//! No `range` is set on the answer: an LSP hover may carry one, and computing it would mean deciding where the
//! name under the cursor starts and ends — a second implementation of "what is a name" beside the one the analysis
//! already has (`sema::resolve::name_at`), which is free to disagree with it. The client positions the popup
//! itself when the answer carries none, which is what happens today.

use crate::handlers;
use crate::util;
use cpp_code_analysis::BindingKind;
use cpp_code_analysis::DeclModifiers;
use cpp_code_analysis::FileProvider;
use cpp_code_analysis::HeaderTarget;
use cpp_code_analysis::IncludeForm;
use cpp_code_analysis::MacroFact;
use cpp_code_analysis::ModuleInfo;
use cpp_code_analysis::ProjectDefinitions;
use cpp_code_analysis::ProjectIndex;
use cpp_code_analysis::ProjectMember;
use cpp_code_analysis::WrittenAttribute;
use cpp_code_analysis::doc;
use cpp_code_analysis::file;
use cpp_code_analysis::header_at;
use cpp_code_analysis::index::project::FactRef;
use cpp_code_analysis::members_of;
use cpp_code_analysis::normalize_path;
use cpp_code_analysis::sema;
use cpp_code_analysis::session;
use cpp_code_analysis::{
    DeclFact, DeclKind, DeclaredType, DiskFiles, FactGuard, FileView, Known, ProjectDefinition,
    ProjectMacro, Session, UnknownReason,
};
use cpp_parser::CppAstNode;
use cpp_parser::CppAttributeList;
use cpp_parser::CppDeclaration;
use cpp_parser::CppDocComment;
use cpp_parser::CppExpr;
#[cfg(test)]
use cpp_parser::CppParser;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::CppSyntaxToken;
use cpp_parser::CppTokenKind;
#[cfg(test)]
use cpp_parser::ParserConfig;
use cpp_parser::ProjectLanguage;
use cpp_parser::SourceRange;
use cpp_parser::a_keyword_name;
use cpp_parser::is_trivia;
use cpp_parser::source_range;
use cpp_parser::token_at;
use lsp_types::{
    ClientCapabilities, Hover, HoverContents, HoverParams, HoverProviderCapability, MarkedString,
    MarkupContent, MarkupKind, ServerCapabilities,
};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{
    ReadPurpose, Readiness, RequestOutcome, ServerContextSnapshot, snapshot_database_query,
    snapshot_query,
};
use crate::util::{file_offset_at_position_in_written, uri_to_file_path};

/// The two vocabularies a popup has an answer for and the analysis does not: keywords, and Doxygen's commands.
mod vocabulary;

/// How long an expression quoted in a hover may be before it is cut.
///
/// An expression is quoted *inside a line of markdown*, so it is collapsed to one line first; the cut is what
/// keeps a long call from filling the popup with code the reader is already looking at.
const MAX_INLINE_CHARS: usize = 80;

/// **How long a hover waits for the file's closure to be in the index** — see
/// [`AnalysisState::wait_for_the_closure`], which is where the measurement is.
///
/// A ceiling rather than an expectation: on a warm index the check is one snapshot read, and on a cold start the pump
/// reads a standard-heavy closure in about a second (`test_cpp`'s cold index settles in ~3 s for the whole project).
/// Two seconds covers the first hover on a cold project without becoming a wait a reader can feel in the ordinary case.
const HOVER_CLOSURE_BUDGET: std::time::Duration = std::time::Duration::from_millis(2000);
pub async fn on_hover(
    context: ServerContextSnapshot,
    params: HoverParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Hover> {
    let uri = params.text_document_position_params.text_document.uri;
    let position = params.text_document_position_params.position;

    // **The read-only readiness contract, shared with the other read requests.** Hover waits — bounded — for this
    // file's unconditional closure and for its own cooked reading, then answers from whatever the session has. It no
    // longer calls `prepare_for_a_read` or `catch_up`: those take the write lock, and the writer (`didOpen`, the update
    // queue, the pump) owns every index mutation. A hover that arrives first is allowed to be provisional; it must not
    // become the request that builds the index.
    //
    // The wait is what keeps a macro-declared type such as `Array` visible after an edit: the raw text has no `Array`
    // fact, the cooked reading does, and the pump is the only thing allowed to build it. A file nobody has open, or a
    // cook that was refused, settles at once.
    if let Some(path) = uri_to_file_path(&uri) {
        let readiness = context
            .analysis()
            .wait_for_a_readable(
                &path,
                ReadPurpose::Hover,
                HOVER_CLOSURE_BUDGET,
                &cancel_token,
            )
            .await;
        if readiness != Readiness::Ready {
            log::debug!(
                "hover answers provisionally: {readiness:?} for {}",
                path.display()
            );
        }
    }

    // **A hover on an `#include` target is a summary question, not a type-inference one.** Answer it from the
    // published snapshot before asking for the Session read lock; every other hover still goes down the old path
    // below. This is the first snapshot-native branch of hover, not a replacement for the rest of it.
    let include_uri = uri.clone();
    let include_answer =
        snapshot_database_query(context.analysis(), cancel_token.clone(), move |snapshot| {
            let path = uri_to_file_path(&include_uri)?;
            let view = snapshot.view(&path)?;
            let id = snapshot.file_id_for_path(&path)?;
            let written = snapshot.written_file(id)?;
            let in_the_file = file_offset_at_position_in_written(&written.tokens, position)?;
            if let Known::Yes(header) = snapshot.header_at(&view, in_the_file)? {
                return Some(markdown(header_markdown(&header)));
            }
            // Two more early hover branches are pure views of the file: an attribute (`[[maybe_unused]]`) and a
            // module declaration's name. They read no Session state, so answer them from the snapshot too.
            let reading = view.reading_offset_of(in_the_file)?;
            if let Some(found) = the_attribute_at(&view, reading) {
                return Some(markdown(found));
            }
            if let Some(found) = module_declaration_hover(&view, reading) {
                return Some(found);
            }
            if let Some(card) = hover_of_a_template_parameter_in_snapshot(&snapshot, &view, reading)
            {
                return Some(markdown(card));
            }
            if let Some(card) = module_import_hover_in_snapshot(&snapshot, &view, reading) {
                return Some(card);
            }
            // **A Doxygen command in a comment** (`@param`, `@return`, …): comments declare nothing, so this is
            // pure written-text + vocabulary and cannot shadow a declaration card.
            if let Some(found) = doc_command_at(
                view.written_text().unwrap_or(&view.source),
                in_the_file.get(),
            )
            .and_then(|name| vocabulary::command_hover(&name))
            {
                return Some(markdown(found));
            }
            // **A directive keyword's own hover** (`#ifdef`, `#define`, …) is a text fact: the written directive
            // list plus the word under the cursor, no Session. Macro names inside the directive still need the
            // macro environment and fall through to the Session path.
            if let Some(directive) = written.directive_at(in_the_file) {
                use cpp_code_analysis::preprocess::directive::DirectiveKind;
                let kind = directive.directive.kind();
                let word = word_in_the_file(&view, in_the_file);
                if !word.is_empty()
                    && matches!(
                        kind,
                        DirectiveKind::Ifdef
                            | DirectiveKind::Ifndef
                            | DirectiveKind::Define
                            | DirectiveKind::Undef
                    )
                    && word == kind.name()
                {
                    return Some(markdown(format!("`#{word}` — a preprocessor directive.")));
                }
            }
            None
        })
        .await;
    match include_answer {
        RequestOutcome::Ready(hover) => return RequestOutcome::Ready(hover),
        // **A cancelled snapshot query falls through to the old path, not to the client.** A background input write
        // cancels a Salsa snapshot (`ContentModified`); hover was not a cancellable method and the Session path can
        // still answer for the cursor. Only `Ready` is a snapshot answer here.
        RequestOutcome::Cancelled(_) | RequestOutcome::Missing | RequestOutcome::Failed { .. } => {}
    }

    snapshot_query(context.analysis(), cancel_token, move |session| {
        struct Step(&'static str, std::time::Instant);
        impl Drop for Step {
            fn drop(&mut self) {
                let ms = self.1.elapsed().as_millis();
                if ms >= 15 {
                    log::warn!("hover: stage {} took {ms} ms", self.0);
                }
            }
        }
        let _whole = Step("query", std::time::Instant::now());
        let path = uri_to_file_path(&uri)?;

        // **The cursor is read from the file's own text, then mapped into the rendering.** The written reading
        // answers the questions about text (`#include <vector>`) before any tree is asked for; the rendering
        // answers declarations, types, members and the rest of the program. The two offsets are kept apart because
        // the two readings have different coordinate systems, and the order here cannot drift.
        let view_step = Step("written_file", std::time::Instant::now());
        let written_file = session.written_file(&path)?;
        drop(view_step);
        let in_the_file = file_offset_at_position_in_written(&written_file.tokens, position)?;
        // The include question is about the written text, not the program: answer it before asking for a C++ tree.
        if let Known::Yes(header) = header_at(
            session.index(),
            &written_file.tokens.path,
            in_the_file.get(),
            &written_file.tokens.source,
        ) {
            return Some(markdown(header_markdown(&header)));
        }
        let view_step = Step("view", std::time::Instant::now());
        // **Build the view here rather than ask the pump for it.** `Session::view` answers `None` and queues a
        // rendering when it is not read yet; the previous `.or_else(view_of_the_rendering_now)` then built it
        // anyway, leaving that queued request behind. After the hover came back the pump cooked the same file in
        // the background — on a large project a few hovers over unread files kept a core busy. The synchronous
        // form is the one this request already paid for on a miss, without the duplicate ask.
        let view = session.view_of_the_rendering_now(&path)?;
        drop(view_step);
        // Everything below — `definitions`, `type_at`, `members_of`, the doc comment — is a name or type question,
        // so it is asked in the reading. The written offsets for the text questions are already in `in_the_file`.
        let offset = view.reading_offset_of(in_the_file)?;
        // **A hover inside a region this configuration does not compile says so.** The dimming raises the question,
        // and a card that answers a name in dead code without mentioning it is a confident answer about text the
        // compiler never saw. Only spans whose branch decisions were exact qualify; a guessed span gets no note rather
        // than a wrong one, and an exact span is still worth the note when another branch of the file was guessed.
        let inside_inactive_code = session.inactive_regions(&path).is_some_and(|answer| {
            answer.exact_spans.iter().any(|span| {
                span.start_offset <= in_the_file.get() && in_the_file.get() < span.end_offset()
            })
        });

        let card = hover(session, &view, offset, in_the_file);
        match (card, inside_inactive_code) {
            (Some(card), true) => Some(with_the_inactive_note(card)),
            (None, true) => {
                let word = word_in_the_file(&view, in_the_file);
                let spelling = if word.is_empty() {
                    String::new()
                } else {
                    format!("\n\n`{word}` — this spelling is written here, outside the compiler's reading.")
                };
                Some(markdown(format!("{INACTIVE_NOTE}{spelling}")))
            }
            (card, false) => card,
        }
    })
    .await
}

/// **The Doxygen command at `offset`**, when the cursor is on one inside a documentation comment.
///
/// Read from the file's text and line by line, for the reason the completion's version is: a comment is trivia, so
/// no rendering contains it, and the cursor lands at a doc line's end after a keystroke.
///
/// Only a *documentation* comment answers: `// note to self: @param` is prose with an `@` in it.
fn doc_command_at(text: &str, offset: usize) -> Option<String> {
    let offset = offset.min(text.len());
    let before = text.get(..offset)?;
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);

    // **The whole line, not the text before the caret**: a cursor inside `@param` has only `@pa` in front of it,
    // and the word it is in is the whole one. The caret is a position in the line, tested against each word's span.
    let line_end = text[offset..]
        .find('\n')
        .map_or(text.len(), |at| offset + at);
    let line = text.get(line_start..line_end)?;
    let caret = offset - line_start;

    let trimmed = line.trim_start();
    let is_a_documentation_line = trimmed.starts_with("///")
        || trimmed.starts_with("//!")
        || trimmed.starts_with("/**")
        || trimmed.starts_with("/*!");
    let inside_a_documentation_block = if is_a_documentation_line {
        true
    } else {
        match (before.rfind("/*"), before.rfind("*/")) {
            (Some(opened), closed) => {
                let still_open = closed.is_none_or(|closed| closed < opened);
                still_open
                    && (before[opened..].starts_with("/**") || before[opened..].starts_with("/*!"))
            }
            _ => false,
        }
    };
    if !inside_a_documentation_block {
        return None;
    }

    // **The word under the cursor**, or the one it is just past: a cursor anywhere inside `@param` — including at
    // its end, where a keystroke leaves it — is a question about `param`.
    let bytes = line.as_bytes();
    let mut at = 0usize;
    while at < bytes.len() {
        if !matches!(bytes[at], b'@' | b'\\') {
            at += 1;
            continue;
        }
        let mut end = at + 1;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        let word_start = at + 1;
        // The caret must be **on** the word: inside it, or just past its last letter.
        if end > word_start && word_start <= caret && caret <= end {
            return Some(line[word_start..end].to_string());
        }
        at = end.max(at + 1);
    }

    None
}

/// **A symbol reference in a doc comment, when the cursor is on it** — Rust's ``[`Widget::grow`]``, or Doxygen's
/// `@see Widget::grow`.
///
/// Read from the file's own text, like [`doc_command_at`], and for the same reason: a comment is trivia, so the
/// rendering has none of it and every tree-based question would answer about the token *after* the comment.
///
/// The rule itself lives one layer down, in [`cpp_code_analysis::doc`], because a symbol reference is one question
/// with four consumers — the colour, this card, the jump and the completion — and a second copy of it here would be a
/// second answer to disagree with the first.
pub(crate) fn doc_target_at(text: &str, offset: usize) -> Option<doc::DocTarget> {
    doc::target_at(text, offset)
}

/// What the name at `offset` is — `None` when it does not name anything the analysis can answer about.
///
/// `None` is the answer for punctuation, for whitespace, and for a name the analysis cannot place: a client shows
/// nothing, and "there is nothing to say here" is true, where an empty popup would not be.
/// The **identifier the cursor is on**, read from the file's own text — the word a macro question is about.
///
/// The same walk `Session::macro_at_a_file_offset` makes; it is repeated here because the answer is needed *before*
/// that query, to ask the toolchain about a name that no file defines.
fn word_in_the_file(view: &FileView, offset: file::coordinates::FileOffset) -> String {
    // **The file's own text, from whichever view this is** — see `FileView::the_written_text`: the handler holds the
    // plain view, whose root is the file's own text, and `written_text()` alone is `None` for it.
    let Some(written) = view.the_written_text() else {
        return String::new();
    };
    let bytes = written.as_bytes();
    let is_a_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let at = offset.get().min(bytes.len());
    let mut start = at;
    while start > 0 && is_a_word(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = at;
    while end < bytes.len() && is_a_word(bytes[end]) {
        end += 1;
    }
    written.get(start..end).unwrap_or_default().to_string()
}

/// **Does a C++ declaration resolve at the cursor?** `Ambiguous` counts: the card's next step is the overload list.
fn a_declaration_resolves_at(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> bool {
    matches!(
        session.definition(view, offset),
        Known::Yes(_) | Known::Unknown(UnknownReason::Ambiguous(_))
    )
}

/// **Is the cursor on a preprocessor directive's line?** A macro name there is the directive's subject, not a use.
fn the_cursor_is_in_a_directive(
    session: &Session<DiskFiles>,
    view: &FileView,
    in_the_file: file::coordinates::FileOffset,
) -> bool {
    session
        .written_file(&view.path)
        .is_some_and(|written| written.directive_at(in_the_file).is_some())
}

/// **A macro subject of a preprocessor directive, hovered on the directive's own line** — `#ifdef NAME`,
/// `#ifndef NAME`, `#define NAME …`, `#undef NAME`, and identifiers in `#if` conditions.
///
/// The rendering never contains a directive (the preprocessor consumed it), so the ordinary program query must
/// not be asked at its mapped reading offset. Here the written directive is the authority: the word under the
/// cursor has to be the directive's subject before any macro lookup runs, and the answer is a macro card rather
/// than whichever C++ declaration happened to sit at the mapping.
fn hover_in_a_preprocessor_directive(
    session: &Session<DiskFiles>,
    view: &FileView,
    in_the_file: file::coordinates::FileOffset,
) -> Option<String> {
    use cpp_code_analysis::preprocess::directive::{Directive, DirectiveKind};
    let written = session.written_file(&view.path)?;
    let directive = written.directive_at(in_the_file)?;
    let word = word_in_the_file(view, in_the_file);
    if word.is_empty() {
        return None;
    }
    let is_a_subject = match &directive.directive {
        Directive::Ifdef { name, .. } => word == name.as_ref(),
        Directive::Define(define) => define.macro_def.as_ref().is_some_and(|macro_def| {
            macro_def.name.as_ref() == word && macro_def.name_range.contain(in_the_file.get())
        }),
        Directive::Undef { name: Some(name) } => word == name.as_ref(),
        Directive::Conditional { condition, .. } => {
            word != "defined" && condition.iter().any(|token| token.text() == word)
        }
        _ => false,
    };
    if !is_a_subject {
        // A directive keyword itself is worth a plain explanation, never a neighbouring C++ declaration.
        let kind = directive.directive.kind();
        if matches!(
            kind,
            DirectiveKind::Ifdef
                | DirectiveKind::Ifndef
                | DirectiveKind::Define
                | DirectiveKind::Undef
        ) && word == kind.name()
        {
            return Some(format!("`#{word}` — a preprocessor directive."));
        }
        return None;
    }
    if let Known::Yes(found) = session.macro_at_a_file_offset(view, in_the_file)
        && !a_pass_through_macro(&found)
    {
        return Some(macro_markdown(session, view, &found, Some(in_the_file)));
    }
    if let Some(found) = session.macro_candidate_at_a_file_offset(view, in_the_file)
        && !a_pass_through_macro(&found)
    {
        let mut card = macro_markdown(session, view, &found, Some(in_the_file));
        card.push_str(
            "\n\n*The definition is inside a conditional block whose condition this configuration has not decided.*\n",
        );
        return Some(card);
    }
    if let Some(card) = hover_of_a_compiler_macro(session, view, in_the_file) {
        return Some(card);
    }
    if let Some(text) = session.macro_definition_text(&view.path, in_the_file.get(), &word) {
        return Some(format!("```c\n{text}\n```"));
    }
    if let Some(predefined) = session.predefined_macro(&word, &view.path) {
        return Some(if predefined.is_empty() {
            format!("`{word}` — predefined by the compiler this project builds with.")
        } else {
            format!(
                "`{word}` — predefined by the compiler this project builds with, as `{predefined}`."
            )
        });
    }
    if let Some(what) = a_standard_macro_meaning(&word) {
        return Some(format!("`{word}` — predefined by the compiler: {what}."));
    }
    if directive.directive.kind() == DirectiveKind::Define {
        return None;
    }
    Some(format!(
        "`{word}` — no `#define` in this file or the compilation command defines it at this point."
    ))
}

/// **Is a function-like macro invoked at the cursor?** It is replaced only when the next preprocessing token is `(`;
/// `Channel::read` names the enumerator and leaves `read` alone. The written token stream answers that on the file's
/// own coordinates, with whitespace and comments skipped the way the preprocessor does.
fn a_function_like_macro_is_invoked(
    session: &Session<DiskFiles>,
    view: &FileView,
    in_the_file: file::coordinates::FileOffset,
) -> bool {
    let Some(written) = session.written_file(&view.path) else {
        return false;
    };
    let bytes = written.tokens.source.as_bytes();
    let is_a_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let at = in_the_file.get().min(bytes.len());
    let mut start = at;
    while start > 0 && is_a_word(bytes[start - 1]) {
        start -= 1;
    }
    let tokens = written.tokens.tokens.as_ref();
    let Some(index) = tokens
        .iter()
        .position(|token| token.range.start_offset == start)
    else {
        return false;
    };
    let next = tokens[index + 1..]
        .iter()
        .find(|token| !is_trivia(token.kind));
    next.is_some_and(|token| {
        written
            .tokens
            .source
            .get(token.range.start_offset..token.range.end_offset())
            == Some("(")
    })
}

/// **Does a macro card yield to the declaration the compiler sees?**
///
/// A macro that certainly replaces this token keeps its card: an object-like macro does, and a function-like macro
/// that is invoked does. What does not replace it is a function-like macro with no `(`, or any macro whose condition
/// the analysis cannot decide — and when a C++ declaration resolves there, that declaration is the answer.
fn a_macro_card_yields_to_a_declaration(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    in_the_file: file::coordinates::FileOffset,
    definition: &ProjectMacro,
    conditional: bool,
) -> bool {
    if the_cursor_is_in_a_directive(session, view, in_the_file) {
        return false;
    }
    let replaces_this_token = if conditional {
        false
    } else if definition.fact.function_like {
        a_function_like_macro_is_invoked(session, view, in_the_file)
    } else {
        true
    };
    !replaces_this_token && a_declaration_resolves_at(session, view, offset)
}

/// **The card's markdown**, for a caller that is not speaking the protocol — a tool, a test, a probe.
///
/// [`hover`] answers with `lsp_types::Hover`, which is the right type for the server and the wrong one for a caller that
/// wants the text: it would have to depend on `lsp_types` to read one field. See `tools/inspect`.
pub fn hover_text(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    in_the_file: file::coordinates::FileOffset,
) -> Option<String> {
    let hover = hover(session, view, offset, in_the_file)?;
    Some(match hover.contents {
        HoverContents::Markup(markup) => markup.value,
        HoverContents::Scalar(one) => match one {
            MarkedString::String(text) => text,
            MarkedString::LanguageString(string) => string.value,
        },
        HoverContents::Array(many) => many
            .into_iter()
            .map(|one| match one {
                MarkedString::String(text) => text,
                MarkedString::LanguageString(string) => string.value,
            })
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

/// **One call, timed, and said out loud when it is slow.** The stage names are the only way to tell "the query" from
/// what the query asked: a hover's own second has been attributed to the pump, the cook and the locks in earlier
/// rounds, and each time it was one of these calls — so the next attribution comes from a name, not a theory.
macro_rules! timed {
    ($name:expr, $call:expr) => {{
        let started = std::time::Instant::now();
        let value = $call;
        let ms = started.elapsed().as_millis();
        if ms >= 15 {
            log::warn!("hover: stage {} took {ms} ms", $name);
        }
        value
    }};
}

pub fn hover(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    in_the_file: file::coordinates::FileOffset,
) -> Option<Hover> {
    // **The written token stream decides first whether this is source C++ or a directive.** A directive is not
    // in the rendering at all; looking up its mapped reading offset answered `snprintf` for `#ifdef
    // HAVE_PWD_FUNCS` (the nearest token of the rendering). Parse the directive, check the word under the cursor,
    // and only then answer the subject as a macro.
    if let Some(found) = timed!(
        "preprocessor directive",
        hover_in_a_preprocessor_directive(session, view, in_the_file)
    ) {
        return Some(markdown(found));
    }

    // **An attribute is a word with a meaning of its own, and it is not a name in the program.** `[[maybe_unused]]`
    // declares nothing, so every question below answers "no" and the popup was the declaration's documentation or
    // nothing at all: measured with `inspect hover` on `test_cpp/src/attributes.cpp:37`,
    // `[[maybe_unused]] int local = 3;` at the attribute's name — `hover at 37:10: none`.
    //
    // Asked first because the token is an identifier like any other: the program query below would look it up as a
    // name, and the *declaration* the attribute is attached to is not the subject either.
    if let Some(found) = timed!("attribute", the_attribute_at(view, offset)) {
        return Some(markdown(found));
    }

    // **A module declaration's name is not a declaration in any C++ scope.** It has no declaration fact for the
    // program query to reach, so `export module geometry:shapes;` had no hover at all. The module itself is the
    // subject here, and the comment above its declaration is the text that documents it.
    if let Some(found) = timed!("module declaration", module_declaration_hover(view, offset)) {
        return Some(found);
    }

    if let Some(found) = timed!(
        "program",
        hover_of_the_program(session, view, offset, in_the_file)
    ) {
        // **A card that names a failure may be the plain reading's failure, not the program's answer.** The file's
        // text has `kvec_t(int64_t) ids = …`, which the plain reading files as an expression with no binding; a member
        // card then says "`ids` has no member `size` — members could not be read". The rendering has
        // `struct { size_t size; … } ids`, and the same member question is answerable there. The same applies to a
        // name a conditional block happens to `#define` in the plain reading — `uint64_t` in a C header — where the
        // rendering's typedef is the declaration a compiler sees.
        //
        // Only these two card shapes are re-asked. A card that answers a declaration is the program's answer and is
        // returned as it is; re-asking every hover would pay a rendering parse for every ordinary name.
        if a_failed_card_may_need_the_rendering(&found)
            && let Some(rendered) = hover_of_the_rendering(session, view, in_the_file)
        {
            return Some(rendered);
        }
        return Some(found);
    }

    // **An imported module name is not a declaration in any scope.** `import math;` names the interface unit
    // `math.cppm`, which can be shown without pretending the name is a type or a namespace.
    if let Some(found) = timed!("module import", module_import_hover(session, view, offset)) {
        return Some(found);
    }

    // **A macro the build defined with `-D`.** It has no `#define` to jump to and no fact, so every query above
    // answered nothing; the compilation that reads this file is where it comes from.
    if let Some(card) = hover_of_a_compiler_macro(session, view, in_the_file) {
        return Some(markdown(card));
    }

    // **A template parameter has a binding but no fact.** The project query has nothing to compose a card from,
    // and the expression fallback has no type to name, so `impl<0, Elements...>` answered no hover at all. The
    // file's scope tree knows exactly what it is and where it is declared.
    if let Some(card) = timed!(
        "template parameter",
        hover_of_a_template_parameter(session, view, offset)
    ) {
        return Some(markdown(card));
    }

    // **A name a header takes from its unit's prefix.** `BOOL`, `LPCSTR` and `VOID` are declared or defined by
    // headers the including source read before it, so neither the header's own scopes nor its include closure has
    // them. The unit is the context the reader chose, and its index is the answer.
    if let Some(card) = hover_of_the_headers_unit(session, view, offset) {
        return Some(markdown(card));
    }

    // **The rendering, when the file's own text has nothing to say.** A declaration a *macro* wrote is not in the
    // file's text at all: `kvec_t(SignItem) signs = …` is `struct { … } signs = …` to a compiler, and the plain
    // reading files `signs` with no type — so hovering the declarator, or a member of it, answered nothing
    // (neovim's `src/nvim/decoration.c:1040`). The rendering is asked at the position mapped through its spans,
    // because the expansion makes the two layouts differ on that very line. `view()` answers `None` unless a cook
    // already read the rendering, so this costs nothing on a project that has not.
    if let Some(found) = hover_of_the_rendering(session, view, in_the_file) {
        return Some(found);
    }

    // **The two vocabularies are the last questions, not the first.**
    //
    // `this` is a keyword *and* a value with a type in this context, and `nullptr` is a literal with one; the analysis
    // has the better answer for both, and asking the vocabulary first shadowed it. Measured: hovering `this` inside
    // a member function showed the keyword's meaning instead of "a pointer to the object", which is the sentence a
    // reader on `this->size` is looking for.
    //
    // A keyword the analysis has nothing to say about — `constexpr`, `noexcept`, `friend` — reaches here, which is
    // the case that had no popup at all before.
    //
    // **Only when the cursor is on the word in the file.** The rendering drops blank lines and comments, so a cursor
    // on a blank line maps into the next token in it: measured, hovering the empty line above `void f()` was
    // answered with what `void` means. The token's own span, mapped back to the file, is what says whether the reader
    // is looking at it.
    if let Some(token) = token_at(&view.root, offset.get()) {
        let in_the_rendering = source_range(token.text_range());
        let start = view
            .file_offset_of(file::coordinates::ReadingOffset::new(
                in_the_rendering.start_offset,
            ))
            .map(|at| at.get());
        let end = view
            .file_offset_of_end(file::coordinates::ReadingOffset::new(
                in_the_rendering.end_offset(),
            ))
            .map(|at| at.get());
        let covers_the_cursor = match (start, end) {
            (Some(start), Some(end)) => start <= in_the_file.get() && in_the_file.get() <= end,
            _ => false,
        };

        if covers_the_cursor && let Some(text) = vocabulary::keyword_hover(&token) {
            // **A keyword that *begins a declaration's name* is that declaration.** `operator` is the case: it is a
            // keyword token, so the name resolution refuses it (`UnparsableName`) and the card was the keyword's
            // meaning — *"this function defines what an operator means for a type"* — for a reader pointing at
            // `std::size_t operator()(std::string const& value) const`, a whole function. Measured on
            // `test_cpp/src/containers.cpp:63`.
            //
            // The declaration's own spelling is what the scope tree has (`operator()`, `operator+`, `operator bool`),
            // and the index files the fact under exactly it, so this is one lookup rather than a second reading of the
            // declaration. Asked before the vocabulary and only for `operator`: every other keyword that reaches here
            // (`constexpr`, `noexcept`, `friend`) declares nothing.
            if CppTokenKind::from(token.kind()) == CppTokenKind::OperatorKeyword
                && let Some(name) = session.the_name_declared_at(view, in_the_file.get())
                && name.starts_with("operator")
                && let Known::Yes(found) = session.definitions_by_name(&name, &view.path)
                // **The declaration under the cursor**, not the first class that declares this operator:
                // `operator()` written in two classes is one spelling with two facts, and the list is by name.
                && let Some(one) = found
                    .found
                    .iter()
                    .find(|one| {
                        session
                            .definition_fact(one)
                            .is_some_and(|fact| fact.name_range.start_offset == in_the_file.get())
                    })
                    .or_else(|| found.found.first())
            {
                let definition = one.clone();
                return Some(markdown(declaration_markdown(
                    session,
                    view,
                    &definition,
                    None,
                )));
            }
            return Some(markdown(text));
        }

        // **A C keyword *construct* — `_Static_assert`, `_Generic`, `typeof` — which the lexer does not call a
        // keyword.** Each is a contextual spelling (`_Static_assert` is an identifier, `typeof` is only a keyword where
        // the language allows it), so the table above cannot answer, and a reader hovering `_Static_assert(...)` got a
        // popup about a *function call* or nothing at all. The vocabulary is keyed by the spelling.
        if covers_the_cursor && let Some(text) = vocabulary::construct_hover(&token) {
            return Some(markdown(text));
        }

        // **…and CUDA's / Ascend C's own vocabulary, which is not keywords at all.** `__global__` and `__aicore__` are
        // identifiers to the lexer and specifiers to their compilers, so the question is the project's *family* rather
        // than the token's kind. It is asked after the keyword table and not before: a word that is both belongs to
        // the declaration if there is one, and `hover_of_the_program` has already had its say by the time this runs.
        if covers_the_cursor {
            let family = session.config().language();
            let text = match family {
                ProjectLanguage::Cuda => vocabulary::cuda_hover(&token, true),
                ProjectLanguage::AscendC => vocabulary::ascend_hover(&token, true),
                _ => None,
            };
            if let Some(text) = text {
                return Some(markdown(text));
            }
        }
    }

    // **A symbol reference in a documentation comment** — Rust's ``[`Widget::grow`]``. Asked here, after the
    // program's own answer (a comment declares nothing, so the two cannot collide) and before the command table:
    // a link is the one place a reader expects a card about *another* declaration, and the target is resolved with
    // the same query a jump uses, so the card and the jump cannot disagree.
    // **A symbol reference in a documentation comment** — Rust's ``[`Widget::grow`]``, or Doxygen's
    // `@see Widget::grow`. Asked here, after the program's own answer (a comment declares nothing, so the two cannot
    // collide) and before the command table: a reference is the one place a reader expects a card about *another*
    // declaration, and the target is resolved with the same query a jump uses, so the card and the jump cannot
    // disagree.
    if let Some(target) = doc_target_at(
        view.written_text().unwrap_or(&view.source),
        in_the_file.get(),
    ) {
        // **The punctuation a reference may add.** ``[`f()`]`` and ``[`MAX!`]`` say what a reader means — that it is a
        // call, that it is a macro — and neither is part of the name.
        let spelling = target.spelled_for_a_lookup();
        if let Known::Yes(found) = session.definition_by_name(spelling, &view.path) {
            return Some(markdown(declaration_markdown(session, view, &found, None)));
        }
        // **A macro has no declaration to name**, so it is the second question rather than a spelling of the first —
        // the same one the parser asks for a `#define` this file writes.
        if let Known::Yes(found) = session.macro_at_a_file_offset(view, in_the_file) {
            return Some(markdown(macro_markdown(
                session,
                view,
                &found,
                Some(in_the_file),
            )));
        }
    }

    // **A Doxygen command**, asked of the file's own text: a comment is trivia, so the rendering has none of it —
    // the same reason the completion and the doc tokens read the written text. `@param` is a word the reader cannot
    // look up anywhere else in the editor.
    if let Some(name) = doc_command_at(
        view.written_text().unwrap_or(&view.source),
        in_the_file.get(),
    ) && let Some(text) = vocabulary::command_hover(&name)
    {
        return Some(markdown(text));
    }

    None
}

/// **The program's own answer** — declarations, types, expressions, headers, macros — and `None` when it has none.
/// **The same question, asked of the rendering** — see the note in [`hover`].
///
/// A macro that expands to a *type* is the shape this exists for: the file's text has `kvec_t(SignItem) signs`, whose
/// plain reading gives `signs` no type at all, and the rendering has `struct { … } signs`, whose members are real.
/// The position is mapped through the rendering's spans rather than reused, because the expansion is longer than the
/// invocation and every column after it moves.
fn hover_of_the_rendering(
    session: &Session<DiskFiles>,
    view: &FileView,
    in_the_file: file::coordinates::FileOffset,
) -> Option<Hover> {
    let rendered = session.view(&view.path)?;
    // **The spelling is what keeps a macro argument's call site from mapping to the invocation's first token.** The
    // ordinary map walks written starts and, for an argument token whose written span the cook dropped, answers with
    // the previous token: `ids.items` inside `DICT_OBJ(...)` landed on `ids` ten lines above. The rendered view can
    // check the span's own spelling, which is the fact the map does not carry.
    let spelling = token_at(&view.root, in_the_file.get())
        .map(|token| token.text().to_string())
        .unwrap_or_default();
    let mapped = rendered
        .reading_offset_of_the_written(in_the_file.get(), &spelling)
        .map(|at| at.get())
        .or_else(|| session.the_rendering_offset(&view.path, in_the_file.get()));

    let offset = mapped?;

    let offset = file::coordinates::ReadingOffset::new(offset);
    hover_of_the_program(session, &rendered, offset, in_the_file)
}

/// **Does this card describe a failure the rendering may be able to answer?**
///
/// Two shapes, both measured on neovim's `channel.c`: a member card for an anonymous struct a macro wrote
/// (`kvec_t(int64_t) ids` → "`ids` has no member `size` … members could not be read") and a macro card for a name
/// whose plain reading found a conditional `#define` while the rendering has the compiler's typedef (`uint64_t`).
/// A declaration card is left alone; the rendering fallback is for the cards that say the plain reading did not find
/// the declaration.
fn a_failed_card_may_need_the_rendering(hover: &Hover) -> bool {
    let HoverContents::Markup(markup) = &hover.contents else {
        return false;
    };
    let text = &markup.value;
    text.contains("has no member")
        || text.contains("members could not be read")
        || text.contains("The type of")
        || text.contains("whose `#define` is inside a conditional block")
        || text.contains("This definition is inside a conditional block.")
}

/// **A macro that expands to its own name** — the self-identical definition a platform compatibility header writes.
///
/// `#define uint64_t uint64_t` under `#ifdef __NetBSD__` in neovim's `map_defs.h` is the measurement: it changes no
/// text, so it cannot be the whole answer to "what is `uint64_t`". The declaration or the standard typedef behind it
/// is.
fn a_pass_through_macro(found: &ProjectMacro) -> bool {
    found.fact.alias.as_deref() == Some(found.fact.name.as_str())
}

/// **What a standard fixed-width integer typedef is**, for a name whose only competing definition is a conditional
/// pass-through macro.
fn a_standard_integer_typedef(name: &str) -> Option<&'static str> {
    Some(match name {
        "int8_t" => "the 8-bit signed integer type from `<stdint.h>`",
        "uint8_t" => "the 8-bit unsigned integer type from `<stdint.h>`",
        "int16_t" => "the 16-bit signed integer type from `<stdint.h>`",
        "uint16_t" => "the 16-bit unsigned integer type from `<stdint.h>`",
        "int32_t" => "the 32-bit signed integer type from `<stdint.h>`",
        "uint32_t" => "the 32-bit unsigned integer type from `<stdint.h>`",
        "int64_t" => "the 64-bit signed integer type from `<stdint.h>`",
        "uint64_t" => "the 64-bit unsigned integer type from `<stdint.h>`",
        "intptr_t" => "the signed integer type wide enough to hold a pointer",
        "uintptr_t" => "the unsigned integer type wide enough to hold a pointer",
        "intmax_t" => "the widest signed integer type",
        "uintmax_t" => "the widest unsigned integer type",
        "size_t" => "the unsigned type of a `sizeof` result",
        "ssize_t" => "the signed counterpart of `size_t`",
        "ptrdiff_t" => "the signed type of a pointer difference",
        _ => return None,
    })
}

/// **The card for an attribute name at the cursor**, when that is what the cursor is on — see [`hover`].
///
/// The walk is the one every other question here uses: up from the token, stopping at the first node that is a
/// *declaration*. An attribute list is written inside the declaration it belongs to, so reaching a declaration first
/// means the token is one of the declaration's own names and not an attribute's.
fn the_attribute_at(view: &FileView, offset: file::coordinates::ReadingOffset) -> Option<String> {
    let token = token_at(&view.root, offset.get())?;
    if CppTokenKind::from(token.kind()) != CppTokenKind::Identifier {
        return None;
    }
    let mut node = token.parent();
    while let Some(current) = node {
        match CppSyntaxKind::from(current.kind()) {
            CppSyntaxKind::AttributeList => {
                // A C++26 annotation is not an attribute with a name: its operands are expressions in the
                // program (`[[= widget_annotation]]` names a variable). Returning the attribute vocabulary here
                // would shadow the program's answer; the label is not a word with a fixed meaning.
                if CppAttributeList::cast(current.clone()).is_some_and(|list| list.is_annotation())
                {
                    return None;
                }
                return vocabulary::attribute_hover(token.text());
            }
            CppSyntaxKind::Declaration
            | CppSyntaxKind::CompoundStat
            | CppSyntaxKind::TranslationUnit => return None,
            _ => node = current.parent(),
        }
    }
    None
}

fn hover_of_the_program(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    in_the_file: file::coordinates::FileOffset,
) -> Option<Hover> {
    // A project can turn the popup off (`hover.enable = false` in `.cppls.toml`), which is a preference about the
    // editor rather than about the analysis — so it is checked here, at the edge, and the queries below do not know
    // it exists.
    if session.project_config().config.hover.enable == Some(false) {
        return None;
    }

    // **A cursor on the `::` of a qualified name is asking about the segment it introduces.** Every name query below
    // is keyed on an *identifier*, so at the operator itself all of them answer nothing and the fall-through was the
    // expression card: hovering `std::meta::nonstatic_data_members_of` on its `::` said
    // "`std::meta::nonstatic_data_members_of` — has type `vector<info>`" — the type of the *call*, offered as if it
    // were the function. Moving the question one token right answers what the reader pointed at.
    let offset = past_a_scope_operator(&view.root, offset);

    // **A header name before a declaration**, for the reason the jump asks it first: `#include <vector>` declares
    // nothing, so every question below answers "nothing to say" for a name whose answer is a file on disk. The
    // popup is the resolved path, which is the one thing a reader cannot see from the line they wrote — the header
    // is found by a search, and *which* of the four thousand files on this machine's search path it found is the
    // answer to the question the line asks.
    if let Known::Yes(header) = timed!("header_at", session.header_at(view, in_the_file)) {
        return Some(markdown(header_markdown(&header)));
    }

    // **And the format string**, which is the other thing a reader points at and the index cannot answer: `%zu` is a
    // `size_t` in decimal and `{:#x}` is hex with a prefix, and both are inside a literal that no declaration
    // describes. Asked here — after the header, before every name question — because a string literal is not a name
    // and the queries below would spend their time finding that out.
    if let Some(found) = timed!(
        "format_string",
        handlers::format::format_string_hover(session, view, in_the_file)
    ) {
        return Some(found);
    }

    // **A member access is a question about the object's type, not about the name.** `z.append(…)` used to fall through
    // to the name query, which answers "every declaration called `append` in the project" — nine `basic_string::append`
    // overloads for a `std::vector`. The honest answers are two: the member the object's type actually has, or a popup
    // that says the type is not known here. Listing unrelated names is neither.
    if let Some(access) = sema::resolve::member_access_at(&view.root, offset.get()) {
        return Some(markdown(member_markdown(session, view, &access)));
    }

    // **The cook already answered which `#define` this use took.** The expansion's provenance is on every rendered
    // token ([`cpp_toolchain::Origin::Expanded`]), and the view carries the spans; the index's candidate list is only
    // needed when the file has no rendering. This is the answer that makes `#if !defined(NAME)` / `<assert.h>` exact
    // rather than a "could be conditional" caveat.
    if let Some(found) = session.macro_invocation_at_a_file_offset(view, in_the_file) {
        return Some(markdown(macro_invocation_markdown(
            session,
            view,
            &found,
            in_the_file,
        )));
    }

    // **The macro question, asked in the file's coordinates.** A macro use has no footprint in the rendering — the cook
    // expanded it — so the query takes the file offset the client gave us. Measured: a hover on a file's own
    // `#define MAX(a, b)` answered nothing, because the reading offset named a position the file does not have.
    //
    // **A macro whose body is its own name is a pass-through, not an answer.** neovim's `map_defs.h` writes
    // `#ifdef __NetBSD__ / #define uint64_t uint64_t / #endif`: on this Windows compilation the macro is not in
    // force, and even where it is, it expands to the same token, so the typedef from `<stdint.h>` is what a reader
    // needs. A conditional pass-through used to stop the hover at "a macro whose #define is inside a conditional
    // block" for every `uint64_t` in `channel.c`.
    let word = word_in_the_file(view, in_the_file);
    if let Known::Yes(found) = timed!(
        "macro_at_a_file_offset",
        session.macro_at_a_file_offset(view, in_the_file)
    ) && !a_pass_through_macro(&found)
        && !a_macro_card_yields_to_a_declaration(session, view, offset, in_the_file, &found, false)
    {
        return Some(markdown(macro_markdown(
            session,
            view,
            &found,
            Some(in_the_file),
        )));
    }
    // …and the rendering's coordinates for a macro written where the cook kept it (a `#define`'s own body, a directive
    // argument), which is what the old path answered.
    // **A macro whose `#define` is inside a condition this reading cannot decide** is still a macro to the reader
    // when no C++ declaration answers there — `<gtest/gtest.h>` writes `#define TEST(a, b) …` behind
    // `#if !GTEST_DONT_DEFINE_TEST`, and the file that uses `TEST(Format, LocalStatement)` plainly has it. The popup
    // says what the name is and that its existence depends on the compilation, rather than saying nothing at all
    // (which is what an editor reported: no hover on `TEST`). A declaration that resolves at the cursor wins over a
    // conditional candidate — see [`a_macro_card_yields_to_a_declaration`].
    match timed!("macro_definition", session.macro_definition(view, offset)) {
        Known::Yes(found)
            if !a_pass_through_macro(&found)
                && !a_macro_card_yields_to_a_declaration(
                    session,
                    view,
                    offset,
                    in_the_file,
                    &found,
                    false,
                ) =>
        {
            return Some(markdown(macro_markdown(
                session,
                view,
                &found,
                Some(in_the_file),
            )));
        }
        Known::Unknown(UnknownReason::ConditionalCompilation) => {
            let candidate = session.macro_candidate_at_a_file_offset(view, in_the_file);
            let shadowed = candidate.as_ref().is_some_and(|found| {
                !a_pass_through_macro(found)
                    && a_macro_card_yields_to_a_declaration(
                        session,
                        view,
                        offset,
                        in_the_file,
                        found,
                        true,
                    )
            });
            if !shadowed {
                // **A conditional macro does not hide a standard type.** `uint64_t` has a `#define uint64_t uint64_t`
                // under `__NetBSD__` in `map_defs.h`, but the type a compiler sees comes from `<stdint.h>`; the macro is
                // conditional and self-identical. The type's name is the honest card, and it is what the reader asked
                // for. The fixed-width family is the same reading `layout.rs` already sizes by name.
                if let Some(what) = a_standard_integer_typedef(&word) {
                    return Some(markdown(format!("`{word}` — {what}.")));
                }
                // **Show the definition even when the condition is undecided.** `#if !defined(NAME)` /
                // `#ifndef NAME` is the system-header idiom that defines most Windows macros, and the name is certainly
                // a macro after it even though which `#define` is in force can depend on an earlier header. The old
                // answer — "a macro whose #define is inside a conditional block" — told a reader nothing about the
                // replacement list they pointed at. The card says what the definition says and then names the doubt.
                if let Some(found) = candidate
                    && !a_pass_through_macro(&found)
                {
                    let mut card = macro_markdown(session, view, &found, Some(in_the_file));
                    card.push_str(
                    "\n\n*This definition is inside a conditional block. The configuration this file is \
                     analysed with has not decided the condition, so an earlier header may have defined the name \
                     instead.*\n",
                );
                    return Some(markdown(card));
                }
                let written = token_at(&view.root, offset.get())
                    .map(|token| token.text().to_string())
                    .unwrap_or_default();
                if !written.is_empty() {
                    return Some(markdown(format!(
                        "`{written}` — a macro whose `#define` is inside a conditional block, so whether it exists here \
                     depends on the compilation. The analysis is reporting what the header says, not what a compiler \
                    concluded."
                    )));
                }
            }
        }
        Known::Yes(_) | Known::Unknown(_) | Known::No => {}
    }
    // **A macro the compiler itself defines** — `__STDC_VERSION__`, `__GNUC__`, `_WIN32`. It is in no file, so every
    // query above answers nothing for it, and a reader hovering `#ifdef __STDC_VERSION__` was told nothing at all —
    // which reads as "this name is unknown" for the one kind of name a compiler defines by itself. The value is the
    // standard's own where the standard defines one, and the toolchain's `-dM` table otherwise.
    let word = word_in_the_file(view, in_the_file);

    // **A directive this very file writes**, read from its text. The index's summaries are pushed by the work loop, so
    // a file opened a moment ago has a view and no summary — and a hover on its own `#define MAX(a, b)` answered nothing
    // at all. The card is the directive itself, which is what a reader pointing at a definition wants to see.
    if !word.is_empty()
        && let Some(directive) = session.macro_definition_text(&view.path, in_the_file.get(), &word)
    {
        // A definition found by spelling is a fallback, not a fact about this code position: on `Channel::read`
        // the local `#define read(...)` is not an invocation, and the enumerator is what the compiler sees. The
        // directive's own line still gets its card; a code name yields to a declaration that resolves.
        let in_a_directive = the_cursor_is_in_a_directive(session, view, in_the_file);
        if in_a_directive || !a_declaration_resolves_at(session, view, offset) {
            return Some(markdown(format!("```c\n{directive}\n```")));
        }
    }
    if !word.is_empty()
        && let Some(predefined) = session.predefined_macro(&word, &view.path)
    {
        return Some(markdown(if predefined.is_empty() {
            format!("`{word}` — predefined by the compiler this project builds with.")
        } else {
            format!(
                "`{word}` — predefined by the compiler this project builds with, as `{predefined}`."
            )
        }));
    }
    // **A macro the standard defines and no table holds.** `__LINE__`, `__FILE__`, `__DATE__`, `__TIME__` and
    // `__COUNTER__` have no value to show — the value is the line, the file, the date and the time the compiler was on —
    // and `-dM` does not print them (measured: `g++ -dM -E` answers `__cplusplus` and none of these). So the card says
    // what each one *is*, which is the only true thing it can say, and it says it in the same words the valued ones use.
    // Before this branch, `__cplusplus` had a card and `__LINE__` had none.
    if let Some(what) = a_standard_macro_meaning(&word) {
        return Some(markdown(format!(
            "`{word}` — predefined by the compiler: {what}."
        )));
    }

    // **The spelling the cursor sits on**, when it is a template-id use. Read once here rather than inside the card:
    // the card is also asked about declarations the cursor does *not* name (an overload list, a member resolved
    // through `->`), and those must not borrow this file's spelling.
    let written = written_template_id(view, offset);

    // **A member of a template-id alias is resolved before ordinary lookup**, because ordinary lookup has no
    // declaration for a dependent member and would answer null; the helper substitutes the alias's parameters and
    // asks for the target's member, or explains the dependency when that substitution cannot name one.
    if let Some(card) = dependent_alias_member_markdown(session, view, offset) {
        return Some(markdown(card));
    }

    match session.definition(view, offset) {
        Known::Yes(found) => {
            let mut card = declaration_markdown(session, view, &found, written.as_deref());
            // **A declaration found for the *alias name* is not a declaration of its member.** The ordinary lookup
            // can resolve `Viewer` and hand back the alias itself when the member is dependent; say what the cursor
            // is on rather than leaving the reader with a card about a different name.
            if let Some(fact) = session.definition_fact(&found)
                && fact.kind == DeclKind::Type
                && fact.has_type_of()
                && let Some((member, alias)) = a_member_of_a_template_alias(session, view, offset)
            {
                card.push_str(&format!(
                    "\n\n`{member}` is a member of the template alias `{alias}<>`. Resolving it requires the \
                     alias to be instantiated; the alias declaration is shown because the member itself has no \
                     declaration in the index."
                ));
            }
            Some(markdown(card))
        }
        // **A name with several declarations is a popup with several signatures**, not none. `std::format` is four
        // overloads, so the name question has always answered `Ambiguous` — and `Ambiguous` used to fall through to
        // the *expression* question, which has nothing to say about a name that is not in an expression: hovering
        // `std::format` showed an empty popup on the most ordinary call in modern C++. The list is what the reader
        // is asking for ("what can I call here"), and the index can now show each one's parameters.
        Known::Unknown(UnknownReason::Ambiguous(_)) => match session.definitions(view, offset) {
            Known::Yes(found) => {
                // **A member of one class is not a member of another.** The index answers every declaration of the
                // *spelling*, so hovering `_supportNonStandardSymbol` in `CodeFormat.cpp` listed `CodeFormat`'s and
                // `LuaLexer`'s and told the reader "which one a call means is decided by the arguments" — about a
                // **data member**, which has no arguments and no second reading. Find References and Go to Definition
                // narrow by the cursor's class; this is the same rule, at the same offset.
                let found = handlers::references::narrowed_to_the_cursors_class(
                    view,
                    offset.get(),
                    found,
                    session.index(),
                );
                // **A class name is one declaration, not an overload set.** `LuaParser p(…)` hovers three facts — the
                // class and its two constructors, which are filed under the same name because a constructor's name is
                // its class's — and the answer listed the constructors as if a call were meant ("3 declarations …
                // decided by the arguments"), about a name being *declared* in that very line. When one of the facts is
                // a type, that is the one the reader named.
                // **Which of several types the reader named.** `std::vector<std::string>` has three type facts in
                // the index: a **forward declaration** in `<format>` (`template <typename, typename> class vector;`),
                // the **definition** in `stl_vector.h`, and the `vector<bool>` **specialization** in
                // `stl_bvector.h`. `find(kind == Type)` answered the first, so the card described a class with no
                // body, declared in a header the reader never included — reported with a picture ("the definition is
                // incomplete, it points at the forward declaration in <format>").
                //
                // A **definition** beats a forward declaration, and among definitions the one with the **most
                // template parameters** is the general one — a partial specialization is a narrower shape
                // (`vector<bool>`'s pattern has one parameter, the primary's two), so the general one is what a
                // spelling that did not write the specialization means.

                if let Some(the_type) = found
                    .found
                    .iter()
                    .filter(|definition| {
                        session
                            .definition_fact(definition)
                            .is_some_and(|fact| matches!(fact.kind, DeclKind::Type))
                    })
                    .max_by_key(|definition| {
                        // **More template parameters is the more general declaration** — `fact.parameters()` is the
                        // template head's own names, and it is what says which fact a partial specialization is:
                        // the primary's are `[_Tp, _Alloc]`, `vector<bool>`'s are `[_Alloc]`, and a forward
                        // declaration's are the empty names of `template <typename, typename>`. (`pattern` is `None`
                        // for all three here, so it cannot separate them — measured, not assumed.)
                        let fact = session.definition_fact(definition);
                        (
                            fact.as_ref().is_some_and(|fact| fact.definition),
                            fact.as_ref().map_or(0, |fact| fact.parameters().len()),
                        )
                    })
                {
                    return Some(markdown(declaration_markdown(
                        session,
                        view,
                        the_type,
                        written.as_deref(),
                    )));
                }
                match found.found.len() {
                    1 => Some(markdown(declaration_markdown(
                        session,
                        view,
                        &found.found[0],
                        written.as_deref(),
                    ))),
                    2.. => Some(markdown(overloads_markdown(
                        session,
                        Some(view),
                        offset,
                        &found,
                    ))),
                    _ => None,
                }
            }
            _ => expression_markdown(session, view, offset).map(markdown),
        },
        // **A name inside a member function may be a member of the class** — C++ looks there before it gives up, and
        // that is the one place a bare name can name a declaration no scope in this file writes:
        // `shared_from_this()` in a class deriving `std::enable_shared_from_this<Node>`. The analysis answers with the
        // member list, substituted; without this the hover had **no content at all** for the call (reported, with a
        // screenshot of an empty popup).
        Known::No | Known::Unknown(_) => {
            match session.member_row_of_the_enclosing_class(view, offset) {
                Some(row) => {
                    let found = ProjectDefinition {
                        file: row.fact.file,
                        fact: row.fact,
                    };
                    let shown = session.index().member_display_fact(&row);
                    Some(markdown(declaration_markdown_with(
                        session,
                        view,
                        &found,
                        shown.as_ref(),
                        None,
                    )))
                }
                // The cursor may still be *in* something the analysis can type — `this`, `*p`, `f(1)` — which is a
                // different question about the same position, and the one a reader on a keyword is asking.
                None => expression_markdown(session, view, offset).map(markdown),
            }
        }
    }
}

/// **The class an alias target names after the index's alias walk** — `Wrapper<U>` answers `Wrapper`, and
/// `Text<U>::StrV` is followed to `Wrapper<U>` before its class name is read.
fn the_class_an_alias_target_names(
    session: &Session<DiskFiles>,
    view: &FileView,
    target: &str,
) -> Option<String> {
    let target = target.trim();
    let target = target.strip_prefix("typename ").unwrap_or(target).trim();
    let resolved = match target.split_once("::") {
        Some((class, written)) => session.index().spelling_through_the_aliases(
            &view.scopes,
            &view.root,
            &view.path,
            class,
            written,
        ),
        None => target.to_string(),
    };
    sema::types::parse_type_spelling(&resolved)
        .class_name()
        .map(str::to_string)
}

/// The member and the template-id alias immediately before it, for a cursor on `Viewer<>::Type`.
///
/// This is the source-level half of [`dependent_alias_member_markdown`]; it deliberately does no lookup, so a caller
/// that already has the alias declaration can still explain a member that the index cannot declare.
fn a_member_of_a_template_alias(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<(String, String)> {
    let (member, range) = sema::resolve::name_at(&view.root, offset.get())?;
    let start = range.start_offset;
    let before = view
        .source
        .get(..start)?
        .trim_end()
        .strip_suffix("::")?
        .trim_end();
    let alias = the_template_name_before(before)?;
    // **The name before `::` is not a template just because it is qualified.** An ordinary namespace
    // (`ns::member`) reaches this function too, and appending `<>` to it invents a template that is not there.
    // The index is the evidence: only a type whose declaration has parameters is a template alias.
    let Known::Yes(definitions) = session.definitions_by_name(alias, &view.path) else {
        return None;
    };
    let is_a_template = definitions.found.iter().any(|definition| {
        session.definition_fact(definition).is_some_and(|fact| {
            // **The alias's own declaration**, not a class the lookup reached through it. `json` is
            // `using json = basic_json<>;` — an alias with no template head — while `basic_json` is a class
            // template. Asking whether *anything named json* has parameters answered yes through the target and
            // then explained `json::parse` as a dependent member of `json<>`.
            fact.name == alias && fact.kind == DeclKind::Type && !fact.parameters().is_empty()
        })
    });
    is_a_template.then(|| (member, alias.to_string()))
}

/// **A member of a template-id alias, when the member itself cannot be declared yet.**
///
/// `template<class U = T> using Viewer = ...;` followed by `Viewer<>::Type` is a **dependent** name: the alias's target
/// is not instantiated here, so `Type` has no declaration in the index even when the target would have one after
/// substitution. A blank popup is the wrong answer — the reader pointed at a real name, and the alias is the thing that
/// explains it. This finds the alias spelling immediately before the member (`Viewer<>`, `Text<Tu_>`), resolves the
/// alias declaration, and renders that declaration with a note about the dependent member.
///
/// It deliberately does **not** invent a member: the target can be `typename Text<Tu_>::StrV::Type`, whose `Type` is a
/// member of the *instantiated* target, and substituting it is the type engine's job. What is shown is what the index
/// knows and what the reader can act on.
fn dependent_alias_member_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<String> {
    let (member, range) = sema::resolve::name_at(&view.root, offset.get())?;
    let start = range.start_offset;
    let before = view.source.get(..start)?.trim_end();
    // The member is qualified: `Viewer<>::Type`. A bare `Type` is a different question, answered by the ordinary
    // lookup above.
    let before = before.strip_suffix("::")?.trim_end();
    let alias_name = the_template_name_before(before)?;

    let Known::Yes(definitions) = session.definitions_by_name(alias_name, &view.path) else {
        return None;
    };
    let alias = definitions.found.iter().find(|definition| {
        session.definition_fact(definition).is_some_and(|fact| {
            // **A template alias, not a class its target names.** `json` is `using json = basic_json<>;` — an
            // alias with no template head; `basic_json` is the class template behind it. The note below says
            // `json<>`, and that `parse` is a dependent member, which is false for an ordinary alias.
            fact.name == alias_name
                && fact.kind == DeclKind::Type
                && fact.has_type_of()
                && !fact.parameters().is_empty()
        })
    })?;
    let alias_fact = session.definition_fact(alias)?;

    // **The instantiated half.** `Viewer = Wrapper<U>` with the default substituted gives `Wrapper<T>`; an alias
    // chain such as `Text<U>::StrV` is followed by the index's alias walk before the member is asked. The declaration
    // is then `Wrapper::Type`, which the index can answer without a C++ evaluator.
    let target_spelling = session.index().type_spelling_of(&alias_fact);
    let target = target_spelling.as_deref().unwrap_or("its target");
    let parameters: Vec<String> = alias_fact
        .parameters()
        .iter()
        .map(ToString::to_string)
        .collect();
    let defaults: Vec<String> = alias_fact
        .parameter_defaults()
        .iter()
        .map(ToString::to_string)
        .collect();
    let substituted = sema::types::substituted_spelling_with_defaults(
        target,
        &parameters,
        &defaults,
        &[] as &[String],
    );
    if let Some(class) = the_class_an_alias_target_names(session, view, &substituted)
        && let Known::Yes(found) = session
            .index()
            .definition(&format!("{class}::{member}"), &view.path)
    {
        return Some(declaration_markdown(session, view, &found, None));
    }

    let card = declaration_markdown(session, view, alias, None);
    Some(format!(
        "{card}\n\n`{member}` is a member of the alias `{alias_name}<>`. The alias target is `{target}`; resolving a \
         dependent member requires the template to be instantiated, which the index does not do. If the instantiated \
         target has no `{member}`, the code is ill-formed and there is no declaration to show; the alias declaration \
         is what can be shown without guessing."
    ))
}

/// The template-id name immediately before a `::`, e.g. `Viewer` in `Viewer<>` or `Text` in `Text<Tu_>`.
fn the_template_name_before(before: &str) -> Option<&str> {
    let before = before.trim_end();
    if !before.ends_with('>') {
        return trailing_identifier(before);
    }

    let mut depth = 0i32;
    let bytes = before.as_bytes();
    for at in (0..bytes.len()).rev() {
        match bytes[at] {
            b'>' => depth += 1,
            b'<' => {
                depth -= 1;
                if depth == 0 {
                    return trailing_identifier(&before[..at]);
                }
            }
            _ => {}
        }
    }
    None
}

/// The identifier at the end of `text`, if it ends in one.
fn trailing_identifier(text: &str) -> Option<&str> {
    let text = text.trim_end();
    let start = text
        .char_indices()
        .rev()
        .take_while(|(_, character)| character.is_alphanumeric() || *character == '_')
        .last()
        .map(|(at, _)| at)?;
    Some(&text[start..])
}

/// **The member a `.` or `->` names, resolved through the object's type** — or an explanation when the type is unknown.
fn member_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    access: &sema::resolve::MemberAccess,
) -> String {
    let object = access.object.text().to_string();
    let object = object.trim();
    // **The object's own node, not the byte at its end.**
    //
    // This used to read the type at the object's *last* byte, for a real reason: the first byte of `win->w_buffer` is
    // the `w` of `win`, and asking there answered `win_T*` for a `buf_T*` chain (measured on neovim's `arglist.c`,
    // where the popup said `` `win_T*` has no member `b_fnum` ``). That reason is a property of *offsets*, and the
    // caller here has the **node**: `access.object` is the whole chain. Reading it directly is the same answer for
    // `win->w_buffer` and the right one for objects that end in a delimiter — `Pair<int, int>{1, 2}`'s last byte is
    // inside the braced list, and the offset question answered `int` for it, which is the "`int` has no member `sum`"
    // in the report.
    let object_type = match session.type_of_the_expression(view, &access.object) {
        Known::Yes(found) => Some(found),
        // **A macro call has no type in the file's own text; its expansion has.** `ci_func(ci)->p` in Lua 5.5.0's
        // `ldebug.c:101` is the case: `ci_func` is a macro, so the object is a `MacroCall` that nothing can type, and
        // the card said "the type of `ci_func(ci)` is not known here" beside a member the project's own headers
        // declare. The rendering holds the expansion, and the chain types there. The card still spells the object the
        // way the **file** writes it — the expansion is a compiler's text, not the reader's.
        _ if expression_contains_a_macro_call(&access.object) => {
            session.the_type_of_an_expression_in_the_rendering(&view.path, &access.object)
        }
        _ => None,
    };
    // **A generic lambda's parameter is narrowed by the `if constexpr` around it** — `std::visit([](auto const&
    // value) { if constexpr (std::is_same_v<T, Circle>) { … value.radius … } }, shape)`. The parameter has no type of
    // its own (`auto`), and the condition names the alternative; the session answers that question for this node.
    let object_type =
        object_type.or_else(|| session.a_narrowed_generic_parameter(view, &access.object));
    let Some(found) = object_type else {
        // **Saying "I do not know" is the answer.** A reader who sees this knows the popup is about a type the analysis
        // could not read, and the next thing to do — annotate the declaration, or read the header it comes from — is
        // theirs. Nine unrelated declarations would tell them the same thing at four times the size, and worse.
        return format!(
            "`{}`\n\nThe type of `{object}` is not known here, so `{}` cannot be resolved. That usually means the \
             declaration's type is `auto`, a template parameter, or comes from a header this project has not read.",
            access.member, access.member
        );
    };
    let found_type = found.type_value.clone();
    let written = found.type_of;
    // **An arrow reaches the pointee's members**, and the completion already says so (`the_class_after_the_operator`):
    // `ptr->c_str` on a `std::shared_ptr<std::string>` is `std::string`'s `c_str`, and asking `members_of` about the
    // *written* type instead is what made this popup say "`std::shared_ptr<std::string>` has no member `c_str`" while
    // the list at the same cursor offered 187 members of `std::string`.
    //
    // **But the handle's own members answer too.** `ptr->reset` is not in the list the completion offers (a smart
    // pointer's `reset`/`get` are the handle's, not the pointee's), and a reader who writes it gets a popup: the
    // pointee is asked first, then the type as written. The two readers stay one — the first step is
    // `the_class_after_the_operator`, the second is the class the type names.
    let reached = match access.arrow {
        true => session.the_type_after_the_operator(view, &written, true),
        false => None,
    };
    let mut list = None;
    // **The object's own type first, the arrow's class second, and the order is the fix for a card that answered in
    // the class's own letters.** `the_class_after_the_operator` answers a **bare class name** — it follows a handle
    // to a pointee and has no arguments to carry — so asking it first replaced `std::pair<const std::string,
    // std::string>` with `std::pair`, and the member list of *that* is the class template: `second` came back as
    // `_Ty2`, the letter MSVC's `pair` declares it with, while `members_of` of the instantiation answers
    // `std::string` (measured). The written type is the one whose arguments are known, and `members_of` substitutes
    // them; the arrow's class is the fallback for a member the handle does not have (`ptr->twin` on a
    // `shared_ptr<Node>`), which is why it is still asked.
    let own = found_type
        .as_ref()
        .map(|class| session.members_of_type(view, class));
    for candidates in own
        .into_iter()
        .chain(std::iter::once_with(|| session.members_of(view, &written)))
        .chain(
            reached
                .iter()
                .map(|class| session.members_of_type(view, class)),
        )
    {
        if let Known::Yes(candidates) = candidates {
            if candidates
                .members
                .iter()
                .any(|member| session.index().member_name(member) == access.member)
            {
                list = Some(candidates);
                break;
            }
            list = list.or(Some(candidates));
        }
    }
    let Some(list) = list else {
        // **An object with no known type has no class to ask for members.** A type splice that the analysis cannot
        // evaluate (`typename[:schema:]`) used to be reported as the reflection variable's own name, so this
        // message had a spelling; now the type is honestly empty, and two empty backticks are not an answer.
        if written.is_empty() {
            return format!(
                "the type of `{object}` is not known here, so `{member}` cannot be resolved as a member",
                member = access.member
            );
        }
        return format!(
            "`{written}` has no member `{}`\n\n`{object}` is a `{written}`, and its members could not be read — the \
             class is out of the index, or a base is.",
            access.member
        );
    };
    // **Every declaration of the name, not the first.** A class that declares `void call(Fn &&fn)` and
    // `void call(Fn &&fn) const` has two members, and which one is callable depends on the object's constness — which the
    // type model does not carry yet (`type_of` is `Foo` for both `Foo foo;` and `const Foo cfoo;`).
    //
    // **A standard-library member is shown as its header writes it.** The substituted list turns `map::insert`'s
    // `std::pair<iterator, bool>` into a `_Rb_tree<…>::iterator` chain — the reader is then shown the implementation
    // of the map rather than the signature of its `insert`. The raw facts carry the meaning the header wrote
    // (`iterator`, `value_type`, `_Pair`), and the hover is documentation rather than instantiation. The substituted
    // list still decides whether the name is a member; the raw facts replace only what is printed.
    let standard = written.starts_with("std::") || written.starts_with("__gnu_cxx::");
    let raw = standard
        .then(|| {
            members_of(
                session.index(),
                &view.scopes,
                &view.root,
                &view.path,
                &written,
            )
        })
        .and_then(Known::value);
    let members: &[ProjectMember] = raw
        .as_ref()
        .filter(|raw| {
            // A **function** is documentation as the header writes it; a **data member** is a value whose
            // instantiated type is the answer — `std::pair<int,int>::second` is `int`, not `_T2`.
            raw.members.iter().any(|member| {
                session.index().member_name(member) == access.member
                    && session.index().member_kind(member) == Some(DeclKind::Function)
            })
        })
        .map_or(&list.members, |raw| &raw.members);
    let candidates: Vec<&ProjectMember> = members
        .iter()
        .filter(|member| session.index().member_name(member) == access.member)
        .collect();

    // **Which of them this call can reach**, when the cursor is on one. Members are where a reader meets an overload set
    // most often, and printing all nine `basic_string::append` declarations for a call that can reach two answers a
    // question nobody asked. The question is the free-function path's, over the member facts: same resolver, same
    // `parameter_list` spellings.
    let call_selected: Option<Vec<usize>> = (candidates.len() > 1)
        .then(|| {
            // **Each candidate's parameters, structurally** — resolved through the index, so the resolver is handed
            // types rather than the declaration's spelling.
            let parameters: Vec<sema::overload::DeclaredParameters> = candidates
                .iter()
                .map(|candidate| {
                    let Some(fact) = session.index().member_fact(candidate) else {
                        return sema::overload::DeclaredParameters::default();
                    };
                    let Some(file) = session.index().member_path(candidate) else {
                        return sema::overload::DeclaredParameters::default();
                    };
                    session.declared_parameters_of(&file, &fact)
                })
                .collect();
            let template_parameters: Vec<Vec<String>> = candidates
                .iter()
                .map(|candidate| {
                    session
                        .index()
                        .member_path(candidate)
                        .and_then(|path| session.text(path))
                        .map(|text| {
                            sema::deduction::template_parameters_before(
                                &text,
                                session
                                    .index()
                                    .member_fact(candidate)
                                    .map_or(0, |fact| fact.name_range.start_offset),
                            )
                        })
                        .unwrap_or_default()
                })
                .collect();
            session.the_declarations_a_call_means(
                view,
                file::coordinates::ReadingOffset::new(access.member_range.start_offset),
                &parameters,
                &template_parameters,
            )
        })
        .flatten();

    // **Exactly one of them is the call's** — then the card is that member's, with the details and the location a member
    // that is not overloaded gets, rather than a list of one.
    if let Some(selected) = call_selected
        .as_ref()
        .filter(|selected| selected.len() == 1)
        && let Some(member) = candidates.get(selected[0])
    {
        let definition = ProjectDefinition {
            file: member.fact.file,
            fact: member.fact,
        };
        let shown = session.index().member_display_fact(member);
        return declaration_markdown_with(session, view, &definition, shown.as_ref(), None);
    }

    // **Several can take the call, or the cursor is not on one** — print what the call can reach, or all of them.
    //
    // **A `const` object cannot call a member that is not `const`.** The sentence below has always *said* that rule
    // and the card listed both overloads anyway: `std::lexicographical_compare(left.begin(), …)` in
    // `containers.cpp:57` showed `iterator begin()` and `const_iterator begin() const`, with the advice that "a `const`
    // object can only call the `const` one" — advice the reader has to apply to a list the analysis could have
    // filtered. `left` is `std::string const&`, so `begin()` is not callable and there is one answer, which is what a
    // reader wants to see.
    //
    // The object's type is what decides it, and a type this layer cannot read leaves the list alone: a constness
    // nobody can see must not become a list with something removed.
    // **The declaration's specifiers, not the object's type.** `type_at` answers `std::string&` for a parameter
    // declared `std::string const&` (the type's spelling drops specifiers on purpose — it is a name for lookup), so a
    // filter reading it would never fire. See [`cpp_code_analysis::Session::the_object_is_const`].
    let object_is_const = session
        .the_object_is_const(view, usize::from(access.object.text_range().start()))
        .unwrap_or(false);
    let mut shown: Vec<&ProjectMember> = match &call_selected {
        Some(selected) => selected
            .iter()
            .filter_map(|at| candidates.get(*at).copied())
            .collect(),
        None => candidates.clone(),
    };
    if object_is_const {
        let const_ones: Vec<&ProjectMember> = shown
            .iter()
            .copied()
            .filter(|candidate| {
                session
                    .index()
                    .member_modifiers(candidate)
                    .is_some_and(|modifiers| modifiers.contains(DeclModifiers::CONST))
            })
            .collect();
        // **Only when one is left**: a class that declares no `const` overload at all (`std::list::remove`) is a
        // member no `const` object can call, and that is a *finding* about the code rather than a reason to empty the
        // card — the list stays, and the reader sees why nothing matches.
        if !const_ones.is_empty() {
            shown = const_ones;
        }
    }
    if shown.len() == 1
        && let Some(member) = shown.first()
    {
        let definition = ProjectDefinition {
            file: member.fact.file,
            fact: member.fact,
        };
        let displayed = session.index().member_display_fact(member);
        return declaration_markdown_with(session, view, &definition, displayed.as_ref(), None);
    }
    if shown.len() > 1 {
        let mut out = String::from("```cpp\n");
        for candidate in &shown {
            let Some(fact) = session.index().member_display_fact(candidate) else {
                continue;
            };
            out.push_str(&a_line(session, &fact));
            out.push('\n');
        }
        out.push_str("```\n\n");
        let scope = shown
            .iter()
            .find_map(|candidate| {
                session
                    .index()
                    .member_fact(candidate)
                    .and_then(|fact| fact.scope.as_ref().map(ToString::to_string))
            })
            .unwrap_or_else(|| written.clone());
        let sentence = if call_selected.is_some() {
            format!(
                "`{scope}::{}` — {} of {} declarations can accept this call's arguments; the types do not decide \
                 between them, so they are all shown. Which one a call means depends on `{object}`: a `const` object can \
                 only call the `const` one.",
                access.member,
                shown.len(),
                candidates.len()
            )
        } else {
            format!(
                "`{scope}::{}` — {} declarations, told apart by their qualifiers.\n\nWhich one a call means depends \
                 on `{object}`: a `const` object can only call the `const` one.",
                access.member,
                candidates.len()
            )
        };
        out.push_str(&sentence);
        return out;
    }
    let Some(member) = candidates.first().copied().or_else(|| {
        list.members
            .iter()
            .find(|member| session.index().member_name(member) == access.member)
    }) else {
        // **A member written through a macro is not a missing member**, and this is C's ordinary way of renaming a
        // field: neovim writes `#define b_fnum handle` *inside* `struct file_buffer`, so `buf->b_fnum` is
        // `buf->handle` after the preprocessor while the file's own text has no member called `b_fnum` at all.
        //
        // Measured through the server on neovim's `arglist.c`: the popup said `` `buf_T*` has no member `b_fnum` `` —
        // true about this reading, and useless to the reader. The expansion is the answer, and it costs **one query
        // on the miss**, which is why it is asked here rather than for every member hover.
        if let Some(expansion) =
            session.macro_body_at(&view.path, access.member_range.start_offset, &access.member)
        {
            return format!(
                "`{}` is a macro here: it expands to `{expansion}`, and `{expansion}` is a member of `{written}`.\n\n\
                 This hover reads the file's own text, where the macro name is what was written.",
                access.member
            );
        }
        return format!(
            "`{written}` has no member `{}`\n\n`{object}` is a `{written}`.",
            access.member
        );
    };

    let definition = ProjectDefinition {
        file: member.fact.file,
        fact: member.fact,
    };
    let displayed = session.index().member_display_fact(member);
    declaration_markdown_with(session, view, &definition, displayed.as_ref(), None)
}

/// **Every declaration of one name**, as one popup — what a hover says about an overloaded function.
///
/// # Why a signature per declaration rather than each declaration's text
///
/// Because the question is a choice: a reader hovering `std::format` wants to know what they can call, and a code
/// block holding four whole definitions (bodies and all) answers a different question at four times the size. The
/// line is built from the fact — the return type and the parameter list, both of which the index records — so this
/// costs no parsing, whoever's header it is.
///
/// A declaration whose parameters were never read (a fact written before the field existed) still gets a line, with
/// the `(…)` the old detail line used: less than the truth, and not more.
fn overloads_markdown(
    session: &Session<DiskFiles>,
    view: Option<&FileView>,
    offset: file::coordinates::ReadingOffset,
    found: &ProjectDefinitions,
) -> String {
    // **Which of them this call can reach, if the reader is on a call.**
    //
    // `the_declarations_a_call_means` is the same resolution the argument checks and the signature popup use, asked over
    // the declarations this hover holds: one index when it decided, the **viable set** when it did not. It is `None`
    // when the cursor is not on a call at all (a bare `std::format`), and then the list is all there is.
    //
    // The viable set is what a reader wants printed. Hovering `append` in `result_str.append(x)` used to draw **nine**
    // declarations of `basic_string::append`, several of which cannot accept one argument at all — a page about a call
    // that cannot be that call.
    let call_selected: Option<Vec<usize>> = view.and_then(|view| {
        // **The declarations' parameters, structurally.** The resolver takes types, so each declaration's facts are
        // resolved once through the index — `declared_parameters_of` also says whether the list ends in `...` — and
        // nothing here reads a parameter list's text.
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
        // One `text` read per declaration, and the files are held afterwards.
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
                        sema::deduction::template_parameters_before(
                            &text,
                            fact.name_range.start_offset,
                        )
                    })
                    .unwrap_or_default()
            })
            .collect();

        let selected = session.the_declarations_a_call_means(
            view,
            offset,
            &parameters,
            &template_parameters,
        )?;
        (!selected.is_empty()).then_some(selected)
    });
    // **How many of them the popup prints.** A name with a dozen overloads — `std::format` has one per character
    // type and per allocator — drew a page: the reader asked what the name is, and the answer filled the screen and
    // pushed the sentence that explains it off the bottom (reported from an editor as "hover 结果很多").
    //
    // **On a call, the card prints exactly the declarations the call can reach** — one of them when the resolution
    // decides, several when the types do not. Off a call it prints the first few, and the count and the files are
    // said either way; `go to definition` lists them all.
    const MAX_SHOWN: usize = 6;
    let chosen_index = call_selected
        .as_ref()
        .filter(|selected| selected.len() == 1)
        .map(|selected| selected[0]);
    let mut shown: Vec<usize> = match &call_selected {
        Some(selected) => selected.clone(),
        None => (0..found.found.len()).collect(),
    };
    let candidates_before_the_cut = shown.len();
    let hidden = found.found.len().saturating_sub(shown.len().min(MAX_SHOWN));
    shown.truncate(MAX_SHOWN);

    let mut lines = String::new();
    let mut shown_lines: Vec<String> = Vec::new();
    for index in &shown {
        let declaration = &found.found[*index];
        let is_the_one = chosen_index == Some(*index);
        let Some(declaration_fact) = session.definition_fact(declaration) else {
            continue;
        };
        let Some(declaration_file) = session.definition_path(declaration) else {
            continue;
        };
        // **A declaration the file's own text splits across a directive has no written type** — see
        // [`DeclFact::split_by_a_directive`]. The handler holds the session, so it asks the reading where the
        // directive is *resolved*: `bits/stl_bvector.h` writes `emplace_back` returning `reference` under
        // `#if __cplusplus > 201402L` and `void` under `#else`, and only the rendering knows which one this
        // compilation means.
        let mut fact = declaration_fact.clone();
        if fact.split_by_a_directive
            && let Some(read) = session.fact_from_the_rendering(
                &declaration_file,
                &fact.name,
                fact.scope.as_deref(),
            )
        {
            // **The rendering's facts are synthesized**, so they carry computed types rather than handles into a
            // table this copy could not resolve. Adopting them clears the stale handles — see
            // [`DeclFact::use_the_types_of`].
            fact.use_the_types_of(&read);
        }
        let mut line = a_line(session, &fact);
        if is_the_one
            && let Some(view) = view
            && let Some(text) = session.text(&declaration_file)
        {
            // **The instantiated spelling, when the call fixes it.** `take(T* value)` is what the declaration says and
            // `take(int* value)` is what this call means; a reader who sees only the first cannot tell that the analysis
            // deduced anything. The deduction is structural — the declaration's parameter **types**, resolved from its
            // facts, and the call's argument types — and only the substituted line is text, because the card prints it.
            let names = sema::deduction::template_parameters_before(
                &text,
                declaration_fact.name_range.start_offset,
            );
            let parameters = session
                .index()
                .parameter_types_of(&declaration_file, &declaration_fact);
            if let Some(arguments) =
                session.the_deduced_arguments(view, offset, &names, &parameters)
            {
                let arguments: Vec<String> = arguments.iter().map(ToString::to_string).collect();
                line = sema::types::substituted_spelling(&line, &names, &arguments);
            }
        }
        // **One line per distinct signature.** A name declared twice with the same shape — `std::is_same_v` is
        // libstdc++'s `#if __cplusplus > …` branch and its `#else` — printed the same sentence twice and read as an
        // overload set with two identical members. The count of declarations is still said below; the block is what a
        // reader compares, and two identical lines compare to nothing.
        let marked = format!("{}{line}", if is_the_one { "→ " } else { "  " });
        let duplicate = shown_lines
            .iter()
            .any(|existing| existing.trim_start_matches("→ ").trim_start_matches("  ") == line);
        shown_lines.push(marked);
        if !duplicate {
            lines.push_str(&format!("{}{line}\n", if is_the_one { "→ " } else { "  " }));
        }
    }
    // **Too many overloads to compare in a popup.** When no call chose one, a first signature and a count say
    // what the name is; the full list is what `go to definition` is for. Small sets keep their lines because the
    // order of a few declarations is itself useful.
    let collapsed_overloads = (chosen_index.is_none() && candidates_before_the_cut > 3)
        .then(|| {
            let distinct = shown_lines
                .iter()
                .map(|line| line.trim_start_matches("→ ").trim_start_matches("  "))
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            (distinct > 3).then_some(candidates_before_the_cut.saturating_sub(1))
        })
        .flatten();
    if let Some(more) = collapsed_overloads {
        let first = shown_lines
            .first()
            .map(|line| line.trim())
            .unwrap_or_default();
        lines = format!("{first}\n// +{more} overloads\n");
    }

    // **The file a reader is sent to** is the declaration the card is about: the one the call selects when it selects
    // one, and the first declaration otherwise.
    let first = &found.found[chosen_index.unwrap_or(0)];
    let first_fact = session.definition_fact(first);
    let qualified = first_fact
        .as_ref()
        .map(|fact| fact.qualified_name())
        .unwrap_or_default();
    let distinct = shown_lines
        .iter()
        .map(|line| line.trim_start_matches("→ ").trim_start_matches("  "))
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let mut out = code_block(lines.trim_end());

    let explanation = if let Some(more) = collapsed_overloads {
        format!(
            "The first declaration is shown; +{more} more overloads. `go to definition` lists them all."
        )
    } else {
        String::from(if let Some(selected) = &call_selected {
            if selected.len() == 1 {
                "The `→` one is what this call means: its parameter list accepts the arguments, and the others cannot. \
                 `go to definition` lists them all."
            } else {
                "These are the declarations whose parameter list accepts this call's arguments; the types do not \
                 decide between them, so they are all shown — `go to definition` lists the rest."
            }
        } else if hidden > 0 {
            "The ones printed here are the call's own (when the cursor is on one) and the first of the rest — the \
             count and the files below are complete, and `go to definition` lists them all."
        } else if distinct == 1 {
            // **One shape, several declarations.** A variable template written under `#if`/`#else`, a redeclaration in a
            // header it includes, an `inline constexpr` defined twice — none of them is an overload set, and the arguments
            // sentence is simply false about them.
            "The declarations spell the **same signature** — a redeclaration, or the two branches of a conditional \
             header — so which one is in effect depends on the compilation, not on a call."
        } else {
            "Which one a call means is decided by the arguments, so they are all here rather than one of them being \
             guessed at."
        })
    };
    out.push_str(&format!(
        "\n`{qualified}` — {} declarations. {}\n",
        found.found.len(),
        explanation
    ));

    if found.conditional > 0 {
        out.push_str(&format!(
            "\n{} more declaration(s) of this name are reachable only through a conditional `#include`, so whether \
             they are in scope depends on the compilation.\n",
            found.conditional
        ));
    }

    let files: std::collections::BTreeSet<std::path::PathBuf> = found
        .found
        .iter()
        .filter_map(|declaration| session.definition_path(declaration))
        .collect();
    let first_file = session.definition_path(first);
    out.push_str(&format!(
        "\nDeclared in {}",
        where_clause(
            session,
            None,
            first_file
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new("")),
            first_fact
                .as_ref()
                .map_or(0, |fact| fact.name_range.start_offset)
        )
    ));
    if files.len() > 1 {
        out.push_str(&format!(" and {} other file(s)", files.len() - 1));
    }

    out
}

/// One declaration, as the line a hover shows: `string format(const _Fmt, _Args...)`.
/// Can the facts spell this declaration as a signature? A return type, a parameter list or a written type is what the
/// reconstruction needs; a class or a namespace has none of them, and keeps its raw text.
/// **The return type a specifier sequence has once the macros in it are dropped** — `WINBOOL` for
/// `WINBASEAPI WINBOOL WINAPI SetConsoleOutputCP(…)`.
///
/// The question is asked only when the card's return type **ends in a name the project defines as a macro**
/// ([`crate::ProjectIndex::files_defining_macro`], a name-table lookup). Then the written text before the declarator
/// is read out of the file, split into identifiers, and every identifier that is a macro somewhere is dropped — which
/// is what a compiler's expansion leaves — and what remains is the type.
///
/// `None` means "leave the fact's answer alone" — the ordinary case, and also every case the text cannot answer: a
/// declaration whose written text holds no specifiers (a constructor, a `using`), or one where dropping the macros
/// would leave nothing.
fn the_type_the_macros_leave<F: FileProvider + Clone>(
    session: &Session<F>,
    file: &std::path::Path,
    fact: &DeclFact,
    returns: &str,
) -> Option<String> {
    let last = returns.split_whitespace().next_back()?;
    // **A keyword is never a macro's spelling**, whatever a header under an `#if` claims. MSVC's `xkeycheck.h`
    // writes `#define void ...` inside `#if defined(void)`, and the name index registers that conditional fact; the
    // correction below then rewrote `void` as the last words of a template head (`T, U, V>`) on every template
    // function. A language word is the answer no header can replace.
    if a_keyword_name(last) {
        return None;
    }
    if !last
        .chars()
        .all(|character| character.is_alphanumeric() || character == '_' || character == ':')
    {
        return None;
    }
    if session.index().files_defining_macro(last).is_empty() {
        return None;
    }

    let text = session.text(file)?;
    let before = text.get(..fact.name_range.start_offset)?;
    // The specifiers are what stands between the end of the previous declaration and this name: a `;`, `{`, `}`,
    // `#` or a blank line ends them. Read by line rather than by token, because the card is showing a spelling and
    // not parsing a declaration.
    //
    // **A documentation comment ends them too, and that is the whole of a defect this walk had.** `json.hpp` writes
    // its own type over three doc paragraphs, and the walk that crossed the comment read
    //
    // ```cpp
    //     @since version 1.0.0
    //     */
    //     constexpr bool is_string() const noexcept
    // ```
    //
    // as the specifiers of `is_string`: every word that was not a macro was kept, so the card printed
    // `constexpr @since version 1.0.0 is_string() const` — a type that is a comment line — for a declaration whose
    // fact says `returns: bool` and whose own-file card is correct. Measured on `EmmyLuaCodeStyle`'s
    // `LSP/LSP.cpp:72`: `json["data"].is_string()` had no hover at all, and once it did, this was what it said.
    //
    // **And a comment is not the only end**: a line that is part of a comment (a `*` continuation, a `@param`, a
    // `*/`) says the walk has left the declaration, whatever it looks like.
    let mut specifiers = String::new();
    for line in before.lines().rev() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.ends_with(';') || line.ends_with('{') {
            if !specifiers.is_empty() {
                break;
            }
            continue;
        }
        if line.ends_with('}') {
            break;
        }
        // **A comment line ends the walk.** A declaration's specifiers are code; the text above one is a comment as
        // often as it is another declaration, and none of the words in a comment can be part of a type.
        if line.starts_with("//")
            || line.starts_with("/*")
            || line.ends_with("*/")
            || line.starts_with('*')
            || line.starts_with("@")
        {
            break;
        }
        specifiers.insert_str(0, line);
        specifiers.insert(0, ' ');
        // Two lines is the most a return type is ever broken across in practice, and a third would be a guess.
        if specifiers.matches(' ').count() > 24 {
            break;
        }
    }
    if specifiers.trim().is_empty() {
        return None;
    }

    let mut kept: Vec<&str> = Vec::new();
    for word in specifiers.split_whitespace() {
        let trimmed = word.trim_matches(|character: char| {
            !(character.is_alphanumeric() || character == '_' || character == ':')
        });
        if trimmed.is_empty() {
            continue;
        }
        if session.index().files_defining_macro(trimmed).is_empty() {
            kept.push(word);
        }
    }
    if kept.is_empty() {
        return None;
    }

    let spelling = kept.join(" ");
    let spelling = spelling.trim().to_string();
    // **What survives must still be a type.** A macro name that was the *only* type word leaves the specifier
    // keywords behind — `constexpr bool` minus the `bool` some header defines as a macro is `constexpr`, which is
    // not a type and would be shown as one. The fact's own answer is better than that, so nothing is corrected.
    if spelling.is_empty() || spelling.split_whitespace().all(is_a_specifier_word) {
        return None;
    }
    (!spelling.is_empty() && spelling != returns).then_some(spelling)
}

/// **A word that shapes a declaration but names no type** — `constexpr`, `static`, `inline`, and their family.
///
/// The set is closed and small, which is why it is a list rather than a question asked of the model: what it guards is
/// "the correction left no type at all", and a word this list does not know simply falls through to the answer the
/// walk has always given.
fn is_a_specifier_word(word: &str) -> bool {
    matches!(
        word,
        "static"
            | "inline"
            | "constexpr"
            | "consteval"
            | "constinit"
            | "const"
            | "volatile"
            | "virtual"
            | "explicit"
            | "friend"
            | "extern"
            | "register"
            | "mutable"
            | "thread_local"
            | "typename"
            | "class"
            | "struct"
    )
}
/// **The declaration's line, rebuilt** — the renderer's single-line form, for a card or an overload list.
///
/// The type writer and the parameter parser live in [`cpp_code_analysis::sema::render`], so a line printed in a list and
/// the same line printed above a card are the same line, generated the same way. The two type spellings are asked of
/// the index: a stored fact's handle is printed from the store, a synthesized fact's computed value is printed directly.
fn a_line(session: &Session<DiskFiles>, fact: &DeclFact) -> String {
    let index = session.index();
    sema::render::a_line_with(
        fact,
        None,
        None,
        &|fact| {
            index
                .type_spelling_of(fact)
                .map(|spelled| spelled.to_string())
        },
        &|fact| {
            index
                .returns_spelling_of(fact)
                .map(|spelled| spelled.to_string())
        },
    )
}

/// Does this expression contain a macro invocation? See the session's matching helper; the hover fallback into
/// the rendering is for those expressions only.
fn expression_contains_a_macro_call(expression: &CppSyntaxNode) -> bool {
    CppSyntaxKind::from(expression.kind()) == CppSyntaxKind::MacroCall
        || expression
            .descendants()
            .any(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::MacroCall)
}

/// **A fact's type as the card prints it** — the stored handle printed from the index's store, or the synthesized
/// value printed directly. This is the display edge; nothing is parsed.
fn shown_type_of(index: &ProjectIndex, fact: &DeclFact) -> Option<String> {
    index
        .type_spelling_of(fact)
        .map(|spelled| spelled.to_string())
}

/// [`shown_type_of`] for a function's return type.
fn shown_returns_of(index: &ProjectIndex, fact: &DeclFact) -> Option<String> {
    index
        .returns_spelling_of(fact)
        .map(|spelled| spelled.to_string())
}

/// **Replace a display copy's type with a spelling produced here** — a deduced type, a macro-stripped one, a type with
/// the declaration's qualifiers put back.
///
/// The copy is synthesized for one card and has no arena to hold a handle, so the spelling is parsed **once, at this
/// edge**, into the computation-layer value the rest of the path reads. No store is minted for it.
fn set_the_written_type(fact: &mut DeclFact, written: String) {
    fact.type_of = DeclaredType::Computed(std::sync::Arc::new(sema::types::parse_type_spelling(
        &written,
    )));
}

/// [`set_the_written_type`] for a function's return type.
fn set_the_written_returns(fact: &mut DeclFact, written: String) {
    fact.returns = DeclaredType::Computed(std::sync::Arc::new(sema::types::parse_type_spelling(
        &written,
    )));
}

pub(crate) fn markdown(value: String) -> Hover {
    Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range: None,
    }
}

/// **The module an `import` under the cursor names**, as a card rather than a declaration.
///
/// A module name is not a C++ declaration: `import math;` names the interface unit `math.cppm`, not a namespace or
/// a type. The hover query above therefore finds nothing, and without this an editor showed no popup at all on
/// every `import` line — the one place a reader expects to see where the module comes from.
/// The module-import hover over snapshot inputs: the module interfaces map is published, and the imports of a
/// rendering come from the shared pure scanner (`module_imports_from_snapshot`) rather than from the module
/// scanner state a Session owns.
fn module_import_hover_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<Hover> {
    let at = offset.get();
    let token = token_at(&view.root, at)?;
    if !token
        .parent_ancestors()
        .any(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::ImportDecl)
    {
        return None;
    }
    let declared = snapshot
        .summary(&view.path)
        .and_then(|summary| summary.modules.module.clone());
    let interfaces = snapshot.module_interfaces();
    let (imports, _unresolved) = cpp_code_analysis::session::module_imports_from_snapshot(
        view,
        declared.as_deref(),
        &interfaces,
    );
    let import = imports
        .into_iter()
        .find(|import| import.range.start_offset <= at && at <= import.range.end_offset())?;
    let mut card = format!("`{}` — an imported module", import.name);
    match &import.resolved {
        Some(path) => card.push_str(&format!("\n\nInterface unit: `{}`", path.display())),
        None => card.push_str("\n\nNo interface unit was found for this module."),
    }
    Some(markdown(card))
}

fn module_import_hover<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<Hover> {
    let at = offset.get();
    // **Only an import can be hovered as a module name.** The ancestor test is a few nodes and keeps every other
    // failed hover from walking the whole file looking for `ImportDecl`s.
    let token = token_at(&view.root, at)?;
    if !token
        .parent_ancestors()
        .any(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::ImportDecl)
    {
        return None;
    }
    let import = session
        .module_imports_of(view)
        .into_iter()
        .find(|import| import.range.start_offset <= at && at <= import.range.end_offset())?;
    let mut card = format!("`{}` — an imported module", import.name);
    match &import.resolved {
        Some(path) => card.push_str(&format!("\n\nInterface unit: `{}`", path.display())),
        None => card.push_str("\n\nNo interface unit was found for this module."),
    }
    Some(markdown(card))
}

/// **The module a `module` declaration names**, with the comment block above it as its documentation.
///
/// `export module geometry:shapes;` writes a module name that is not a declaration in any C++ scope: the program
/// query finds nothing, and without this the name had no hover at all. A module declaration has a natural place for
/// a file's header comment to attach — the declaration itself — so the comment above it is what the card shows,
/// falling back to the file's leading comment when a global module fragment (`module;` plus its `#include`s) stands
/// between that header and `export module`.
fn module_declaration_hover(
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<Hover> {
    let token = token_at(&view.root, offset.get())?;
    let in_the_name = token.parent_ancestors().any(|node| {
        matches!(
            CppSyntaxKind::from(node.kind()),
            CppSyntaxKind::ModuleName | CppSyntaxKind::ModulePartition
        )
    });
    if !in_the_name {
        return None;
    }
    let declaration = token
        .parent_ancestors()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::ModuleDecl)?;
    let info = ModuleInfo::from_tree(&view.root);
    let name = info.qualified_name()?;
    let unit = info.unit?;
    let description = match (unit.is_interface(), unit.is_partition()) {
        (true, true) => "a module interface partition",
        (true, false) => "a module interface unit",
        (false, true) => "a module implementation partition",
        (false, false) => "a module implementation unit",
    };
    let mut card = format!("`{name}` — {description}");
    let unit_line = if unit.is_interface() {
        format!("\n\nInterface unit: `{}`", view.path.display())
    } else {
        format!("\n\nImplementation unit: `{}`", view.path.display())
    };
    card.push_str(&unit_line);

    let start = usize::from(declaration.text_range().start());
    let in_the_file = view
        .file_offset_of(file::coordinates::ReadingOffset::new(start))?
        .get();
    let written = view.written_text().unwrap_or(&view.source);
    if let Some(comment) = module_declaration_comment(written, in_the_file) {
        card.push_str("\n\n");
        card.push_str(&render_documentation(&comment));
    }
    Some(markdown(card))
}

/// The comment that documents a module declaration: the block directly above it, or the file's leading block when
/// the global module fragment separates the two.
fn module_declaration_comment(text: &str, declaration_start: usize) -> Option<String> {
    file::view::doc_comment_before(text, declaration_start)
        .or_else(|| comments_immediately_above(text, declaration_start))
        .or_else(|| leading_comment_block(text))
}

/// A run of plain `//` lines directly above `offset`, with its markers stripped.
fn comments_immediately_above(text: &str, offset: usize) -> Option<String> {
    let before = text.get(..offset.min(text.len()))?;
    let mut lines: Vec<&str> = before.lines().collect();
    // The declaration's own line is not part of the comment.
    lines.pop();
    let mut collected: Vec<&str> = Vec::new();
    for line in lines.iter().rev() {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed
            .strip_prefix("///")
            .or_else(|| trimmed.strip_prefix("//"))
        else {
            break;
        };
        collected.push(rest.trim_start());
    }
    let comment = collected.into_iter().rev().collect::<Vec<_>>().join("\n");
    (!comment.trim().is_empty()).then_some(comment)
}

/// The first plain `//` block at the start of a file, skipping leading blank lines.
fn leading_comment_block(text: &str) -> Option<String> {
    let mut collected: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() && collected.is_empty() {
            continue;
        }
        let Some(rest) = trimmed
            .strip_prefix("///")
            .or_else(|| trimmed.strip_prefix("//"))
        else {
            break;
        };
        collected.push(rest.trim_start());
    }
    let comment = collected.join("\n");
    (!comment.trim().is_empty()).then_some(comment)
}

/// **What a hover says when the cursor is inside a region this configuration does not compile**, and what every card
/// inside one is prefixed with.
///
/// One line, not a card of its own: the dimming raises the question ("why is this grey?"), and the answer belongs
/// beside the answer the reader actually asked for — a name in a dead branch still has a declaration, and hiding it
/// behind "this is dead" would be trading one missing answer for another.
const INACTIVE_NOTE: &str = "**Inactive region** — the configuration this project is analysed with does not compile \
                               this code; the analysis reads it anyway, so the card below describes text a compiler \
                               would not see.";

/// [`INACTIVE_NOTE`] in front of a card, for the one shape [`markdown`] produces.
fn with_the_inactive_note(card: Hover) -> Hover {
    match card.contents {
        HoverContents::Markup(mut markup) => {
            markup.value = format!("{INACTIVE_NOTE}\n\n{}", markup.value);
            Hover {
                contents: HoverContents::Markup(markup),
                range: card.range,
            }
        }
        // Every card this server builds is markdown (`markdown` is its only door), so the other shapes are a value
        // this function does not have to know how to prepend to: leaving one alone is better than mangling it.
        other => Hover {
            contents: other,
            range: card.range,
        },
    }
}

/// **A header, as the file it resolved to** — what a hover on `#include <vector>` says.
///
/// One line and a path, because that is the whole answer: the reader wrote a name, a search turned it into a file,
/// and the file is the thing they cannot see. The **delimiters are the form the directive used**, put back on the
/// name so that the line reads as the reader wrote it — the two spellings search differently, and seeing which one
/// was applied is how a reader tells "found beside the file" from "found on the search path".
fn header_markdown(header: &HeaderTarget) -> String {
    let (open, close) = match header.form {
        IncludeForm::Quote => ('"', '"'),
        // A macro include never reaches here: its target is a macro, and the question about it is the macro
        // question, which is asked above. Both remaining forms are the angle one as far as a reader is concerned.
        IncludeForm::Angle | IncludeForm::Macro => ('<', '>'),
    };

    format!(
        "```cpp\n#include {open}{}{close}\n```\n\n`{}`\n",
        header.spelling,
        header.resolved.display()
    )
}

/// A macro, as the definition writes it.
/// **Is this offset inside the macro's own definition?** — the question that keeps a `#define` from expanding
/// under itself.
///
/// Only answerable in the file that writes the directive: a hover in another file is on a use by construction.
fn on_the_definition(
    view: &FileView,
    file: &std::path::Path,
    fact: &MacroFact,
    at: file::coordinates::FileOffset,
) -> bool {
    if !is_the_viewed_file(view, file) {
        return false;
    }
    let text = view.written_text().unwrap_or(&view.source);
    let name = fact.range.start_offset.min(text.len());
    let end = fact
        .body_range
        .map_or(fact.range.end_offset(), |body| body.end_offset())
        .min(text.len());
    let line_start = text[..name].rfind('\n').map_or(0, |offset| offset + 1);
    let at = at.get();
    at >= line_start && at <= end
}

/// **A macro's expansion as the lines a reader can read**: line splices gone, trailing space gone, indentation
/// taken out, blank lines collapsed.
///
/// `#define kvi_ensure_space(v, len) \` followed by five lines of `\`-terminated body is *one* line of source and
/// came out as one line of popup: a wall of `\` in a code span. The reader wants the shape the author wrote, which
/// is what a fenced block with real newlines is — and the client highlights it, because the block says `cpp`.
fn the_expansion_as_lines(expanded: &str) -> String {
    // **The splices first**: `\` at the end of a line is the preprocessor's, not the author's.
    let mut lines: Vec<String> = Vec::new();
    for line in expanded.lines() {
        let line = line.strip_suffix('\\').unwrap_or(line);
        lines.push(line.trim_end().to_string());
    }
    while lines.first().is_some_and(|line| line.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.pop();
    }
    // **The common indentation**, which is the directive's, not the expression's.
    let indent = lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| line.len() - line.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut collapsed: Vec<&str> = Vec::new();
    for line in &lines {
        let line = &line[indent.min(line.len())..];
        if line.trim().is_empty() && collapsed.last().is_some_and(|last| last.trim().is_empty()) {
            continue;
        }
        collapsed.push(line);
    }
    collapsed.join("\n")
}

/// **A comment read from the text, rendered as the popup shows a declaration's** — see [`doc_comment_before`].
///
/// [`doc_comment_before`]: cpp_code_analysis::file::view::doc_comment_before
fn documentation_text_from_the_lines(comment: &str) -> Option<String> {
    let text = comment.trim();
    (!text.is_empty()).then(|| render_documentation(text))
}

/// A macro use answered from the cook's own expansion provenance: the exact `#define` the invocation took.
fn macro_invocation_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    found: &session::MacroInvocationSite,
    at: file::coordinates::FileOffset,
) -> String {
    let mut out = format!(
        "{}\n\n`{}` — the `#define` this use was expanded from, at {}\n",
        code_block(found.definition.trim()),
        found.name,
        where_clause(session, None, &found.file, found.definition_start),
    );
    if let Some(expansion) = the_macros_expansion_markdown(session, view, at) {
        out.push_str(&expansion);
    }
    out
}

/// **What the macro invocation at this position expands to**, formatted — the same answer for an invocation whose
/// `#define` came from the cook's provenance and one found through the index.
fn the_macros_expansion_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    at: file::coordinates::FileOffset,
) -> Option<String> {
    let expanded = session.the_expansion_of_a_macro(view, at)?;
    if expanded.trim().is_empty() {
        return None;
    }
    Some(format!(
        "\n**Expands to**\n\n{}\n\n*The expansion a compiler makes: `#` and `##` applied, and every macro the \
         result names expanded again — formatted.*\n",
        code_block(&the_expansion_as_lines(&expanded))
    ))
}

fn macro_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    found: &ProjectMacro,
    at: Option<file::coordinates::FileOffset>,
) -> String {
    let fact = &found.fact;

    if !fact.kind.is_definition() {
        return format!(
            "`#undef {}`{}\n\n`{}` is not a macro at this point in the file.",
            fact.name,
            where_clause(session, None, &found.file, fact.range.start_offset),
            fact.name
        );
    }

    let mut out = String::new();
    let definition = definition_line(
        session,
        view,
        &found.file,
        fact.range.start_offset,
        fact.body_range,
    );
    out.push_str(&code_block(&definition.text));

    out.push_str(&format!(
        "\n`{}` — a {}{}, defined in {}\n",
        fact.name,
        if fact.function_like {
            "function-like macro"
        } else {
            "macro"
        },
        match &fact.value {
            Some(value) => format!(" whose value is `{value}`"),
            None => String::new(),
        },
        where_clause(session, None, &found.file, fact.range.start_offset)
    ));

    // **What the invocation expands to**, when the cursor is on one. A macro's card otherwise says what the `#define`
    // wrote and leaves the substitution to the reader, which is the one thing a macro makes hard: `TEST_CPP_MAX(2, 5)`
    // is `((2) > (5) ? (2) : (5))` only after the arguments go in. Reported from an editor, with a screenshot of exactly
    // that card.
    //
    // **The expansion is the preprocessor's own**: [`Session::the_expansion_of_a_macro`] runs the invocation through
    // the same cook a file's reading goes through, so `#` and `##` are applied and the macros the result names are
    // expanded again, and it formats the answer. The card used to say it was textual, and it was: `PASTE(foo, bar)`
    // arrived as `foo ## bar`.
    // **A use, not the definition.** Hovering the `#define` itself is a question about the macro, and its own
    // replacement list is already the code block above; expanding it under itself is noise — reported with a
    // screenshot of `kvi_ensure_space`'s definition showing its whole body again as one line. Only a *use* has an
    // answer the code block cannot give, because only a use puts arguments in.
    if let Some(at) = at
        && !on_the_definition(view, &found.file, fact, at)
        && let Some(expansion) = the_macros_expansion_markdown(session, view, at)
    {
        out.push_str(&expansion);
    }

    // **A macro's documentation is a comment above a `#define`**, which the tree's owner accessors do not attach
    // (they resolve a comment to a *declaration*; a directive is not one), so the text answers where the tree
    // cannot. Measured on neovim's `src/klib/kvec.h`: `kv_drop` is documented with `@param[out]`/`@param[in]` and
    // the popup showed the source lines as a code block and nothing else.
    if let Some(documentation) =
        documentation_of_a_fact(session, view, &found.file, fact.range.start_offset).or_else(|| {
            is_the_viewed_file(view, &found.file)
                .then(|| {
                    let text = view.written_text().unwrap_or(&view.source);
                    file::view::doc_comment_before(text, fact.range.start_offset)
                })
                .flatten()
                .and_then(|comment| documentation_text_from_the_lines(&comment))
        })
    {
        out.push_str(&format!("\n{documentation}\n"));
    }

    out
}

/// **The template-id the reader wrote at the cursor**, if that is where the cursor is: `std::map<std::string, int>`.
///
/// # Why the use is read and not the declaration
///
/// A class template's fact describes the **declaration** — the parameter names, in the order the header wrote them —
/// and a use says only which arguments were passed. Both are needed for the card a reader wants, and the index can
/// only give the first: `map<_Kty, _Ty, _Pr, _Alloc>` is the shape, `std::map<std::string, int>` is what the file in
/// front of them says. So the spelling is read from the file, where it is written exactly once.
///
/// The walk is [`cpp_code_analysis::sema::resolve::name_node_at`] — the innermost name node holding the offset —
/// and the parser folds a whole qualified name with its argument list into that one node (see `read_named`), so its
/// text *is* the spelling. `None` when the name has no arguments (`Widget`), which is the case the declaration's own
/// text already answers.
fn written_template_id(
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<String> {
    let node = sema::resolve::name_node_at(&view.root, offset.get())?;
    let written = node.text().to_string();
    let written = written.trim();

    (written.contains('<') && !written.is_empty()).then(|| written.to_string())
}

/// The reference a structured binding pattern adds to the element type — `&` for `auto& [key, value]`, `&&` for
/// `auto&& [key, value]`, and no reference for `auto [key, value]`.
fn structured_binding_reference(written: &str) -> &'static str {
    match (written.contains("&&"), written.contains('&')) {
        (true, _) => "&&",
        (_, true) => "&",
        _ => "",
    }
}

/// **The placeholder a structured binding records** — `const auto &[, score]` for `for (const auto& [key, value] : map)`.
/// The fact has the pattern's spelling, not the per-name type; [`Session::type_at`] is the layer that decomposes it.
fn is_a_structured_binding_type(written: &str) -> bool {
    written.contains("auto") && written.contains('[')
}

/// **Is this a class template written without its arguments?** `std::pair pair{1, 2}` records the written spelling
/// `std::pair`, which is a template-id with a hole rather than a type. The declaration the index holds is what says
/// so; the question is asked only for a *variable's* card, and the deduced answer is used only when it is the
/// instantiation of that same spelling (see the caller).
fn names_a_class_template_without_arguments(
    session: &Session<DiskFiles>,
    at: &std::path::Path,
    written: &str,
) -> bool {
    let written = written.trim();
    if written.is_empty() || written.contains('<') {
        return false;
    }
    let written = written
        .trim_start_matches("const ")
        .trim_start_matches("volatile ")
        .trim();
    if written.is_empty() {
        return false;
    }
    session
        .index()
        .files_declaring(written, at)
        .iter()
        .any(|found| found.fact.kind == DeclKind::Type && !found.fact.parameters().is_empty())
}

fn declaration_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    found: &ProjectDefinition,
    written: Option<&str>,
) -> String {
    declaration_markdown_with(session, view, found, None, written)
}

/// **The signature of a lambda a variable was initialised with** — `[](double a, double b) -> double`.
///
/// A closure type is unnamed, so the declaration's written type (`auto`) cannot say how to call it. The syntax does
/// carry the capture list, parameter list, qualifiers and return type, and for a variable template the template head
/// stays around it. The body is never copied into the card.
fn the_lambda_signature(declaration: &CppDeclaration) -> Option<String> {
    use cpp_parser::CppAstNode as _;
    let initializer = declaration.get_initializer()?;
    let CppExpr::LambdaExpr(lambda) = initializer.get_expr()? else {
        return None;
    };
    let syntax = lambda.syntax();
    let body = lambda.get_body()?;
    let text = syntax.text().to_string();
    let start = usize::from(syntax.text_range().start());
    let body_start = usize::from(body.syntax().text_range().start()).checked_sub(start)?;
    let mut signature = text.get(..body_start)?.trim_end().to_string();
    // A lambda with no written parameter list takes none; make the empty list explicit, after the capture list and
    // any explicit template head, before qualifiers such as `mutable` or `noexcept`.
    if lambda.get_param_list().is_none()
        && let Some(captures) = lambda.get_captures()
    {
        let capture_end = usize::from(captures.syntax().text_range().end()).checked_sub(start)?;
        let rest = signature
            .get(capture_end..)
            .unwrap_or_default()
            .trim_start();
        if !rest.starts_with('<') && !rest.starts_with('(') {
            signature.insert_str(capture_end, "()");
        }
    }
    // When the lambda did not write a trailing return, the body may still deduce one — for a concrete parameter
    // list. A generic lambda has no parameter types at this point; leaving the return out is honest, and the
    // parameter list is still the signature the reader needs.
    if lambda.get_trailing_return_type().is_none()
        && let Some(returned) = sema::declarations::a_lambdas_return_type(syntax, &[])
        && !returned.trim().is_empty()
    {
        signature.push_str(&format!(" -> {}", returned.trim()));
    }
    Some(signature)
}

/// The same card, with an **already-substituted fact** when the caller has one.
///
/// A [`ProjectDefinition`] is a reference to the declaration's own arena entry, which is the unsubstituted spelling
/// (`std::optional<V>`); a member accessed through `Box<int>` is `std::optional<int>`, and that fact exists only in the
/// member list. Display is where the substitution is allowed to be materialized — the same reason a `ComputedType` is.
fn declaration_markdown_with(
    session: &Session<DiskFiles>,
    view: &FileView,
    found: &ProjectDefinition,
    substituted: Option<&DeclFact>,
    written: Option<&str>,
) -> String {
    let Some(mut found_fact) = substituted
        .cloned()
        .or_else(|| session.definition_fact(found))
    else {
        return code_block("the answer does not resolve through the index");
    };
    let Some(found_file) = session.definition_path(found) else {
        return code_block("the answer names a file the index does not hold");
    };

    // **A using-declaration of a type is a type name, not a variable-like declaration.** `using nlohmann::json;`
    // and `using json = basic_json;` both introduce a name a reader uses as a type; the fact builder has no field
    // for that target, so the card reads the declaration's own text and presents it as an alias. A function
    // using-declaration (`using std::swap;`) is left alone: its target is not a type, and the ordinary member card
    // is the right one.
    if found_fact.kind == DeclKind::Other
        && let Some(target) = a_using_declarations_type(session, view, &found_file, &found_fact)
    {
        found_fact.kind = DeclKind::Type;
        found_fact.local = false;
        found_fact.type_of =
            DeclaredType::from_computed(Some(sema::types::parse_type_spelling(&target)));
    }
    let found_fact = &found_fact;
    // **A return type read as a macro's name is corrected here.** `wincon.h` writes
    //
    // ```c
    // WINBASEAPI WINBOOL WINAPI SetConsoleOutputCP(UINT wCodePageID);
    // ```
    //
    // and its own text defines neither `WINBASEAPI` nor `WINAPI` — they arrive from the includer (`windows.h`).
    // The grammar's rule for a sequence of names is "the last one wins" (it is what fixes
    // `_NODISCARD _CONSTEXPR20 reference back()`), which picks `WINAPI`, so the card read "a function returning
    // `WINAPI`" — reported from an editor, with a screenshot. The index knows better: the name table says which
    // names are macros anywhere in the project (`files_defining_macro`), and the written specifier sequence minus
    // those names is the type the compiler would have seen. See `the_type_the_macros_leave`.
    // **A binding is a place to jump to; the card wants the declaration's facts.** `ProjectDefinition::from_binding`
    // records no type and no return type, deliberately — they are facts about the file's text, and a binding carries
    // none of them. A hover on a function's own definition therefore printed `make_sized()` and "a function", while the
    // index held `std::array<int, Size>` (reported, fig 5; `facts` and the card disagreed about the same declaration).
    //
    // The index is asked only when the binding's fact has **nothing to compose from** — no type, no return type, no
    // parameter list — so a declaration the file spells keeps its own answer, and one the index does not hold falls back
    // to the binding rather than to an empty card.
    // **A binding is a place to jump to; the card wants the declaration's facts.** `ProjectDefinition::from_binding`
    // records no type and no return type, deliberately — they are facts about the file's text, and a binding carries
    // none of them. A hover on a function's own definition therefore printed `make_sized()` and "a function", while the
    // index held `std::array<int, Size>`; and a **member alias** hovered at its declaration printed the bare name
    // (`value_type`) where the index holds `T` — measured with `inspect hover` on a class template.
    //
    // The index is asked only when the binding's fact has **nothing to render from** — no type, no return type, no
    // parameter list — so a declaration the file spells keeps its own answer, and one the index does not hold falls back
    // to the binding rather than to an empty card.
    // **A local is never looked up by name in the index.** A binding carries no type, so the condition below was
    // always true for one — and the index lookup it triggered was a *bare name*, because a local's
    // `qualified_name()` is just its spelling (`scope` is `None`: a function body contributes no segment). Measured
    // on `EmmyLuaCodeStyle`'s `LSPHandle.cpp:139`, `auto result = std::make_shared<lsp::DocumentFormattingResult>();`:
    // the card for the variable `result` was `` `codecvt_base::result` — a type of type `int`, in `codecvt_base`,
    // declared in `xlocale:581:11` `` — a real declaration of the same spelling from the standard library, inside a
    // conditional block. `definitions` and `type_at` had the local right; only the card re-asked. `LSP.cpp:12`'s
    // `auto object = nlohmann::json::object();` was the same shape: a variable shown as the static function
    // `basic_json::object(initializer_list_t init = ...)`. See `docs/worklog.md`.
    // **A type is never re-asked either.** A class fact has no type, no return type and no parameter list — the
    // fields the re-ask exists to recover from a *binding* — so the condition below was true for every class, and
    // the name lookup replaced the declaration the caller had chosen with whatever the bare spelling answered:
    // `std::vector<std::string>`'s card was a forward declaration in `<format>` and then the `vector<bool>`
    // specialization, never the definition the hover had just selected (`CPPLS_TRACE_HOVER=1` shows
    // `[card] heard vector … => indexed stl_bvector.h:vector`). See `docs/worklog.md`.
    let indexed = if !found_fact.local
        && !matches!(found_fact.kind, DeclKind::Type | DeclKind::Namespace)
        // **Nothing to render at all**, which is what a *binding* leaves behind: a binding is a place to jump to and
        // carries no type, no return type, no parameter list and no annotation.
        //
        // **`||` here was a defect, and this is the line the whole `std::optional<V>` report ended at.** The
        // annotation clause was the last one written, and as a disjunction it made the re-ask true for **every** fact
        // without a reflection annotation — which is every ordinary declaration — so a fact that already had
        // everything was thrown away and the *index's* copy asked for. The copy is unsubstituted by construction:
        // `ProjectIndex::definition` answers the spelling the class wrote, while the caller here had a member list
        // whose `Box<int>` arguments had already been substituted through it. Measured: `members_of("Box<int>")`
        // answered `returns: Some("std::optional<int>")`, and the card printed `std::optional<V>` because of this
        // `||`. A conjunction asks exactly the question the comment asks — "does this fact have nothing at all".
        && !found_fact.has_type_of()
        && !found_fact.has_returns()
        && found_fact.parameter_list().is_none()
        && found_fact.reflection().is_none()
    {
        session
            .index()
            .definition(&found_fact.qualified_name(), &found_file)
            .value()
    } else {
        None
    };

    let (found_file, found_fact) = match &indexed {
        Some(indexed) => (
            session
                .definition_path(indexed)
                .unwrap_or_else(|| found_file.clone()),
            session
                .definition_fact(indexed)
                .unwrap_or_else(|| found_fact.clone()),
        ),
        None => (found_file, found_fact.clone()),
    };

    let mut corrected = found_fact.clone();
    // **A binding is a place to jump to, and the card is about the declaration.** `definitions` answers a *binding*
    // while the file's summary is still being built — the first hover after a file is opened — and a binding records
    // no return type and no parameter list, so the card printed `name_of(…)`: a signature with the two things a
    // signature is made of missing, and no `constexpr`. Measured on `C:\Users\zc\Desktop\cpp\src\reflect.hpp` with a
    // cold cache: the **first** hover answered `name_of(…)`, the second `constexpr std::string_view name_of(E value)`,
    // because by then the summary existed. The file's own view is here either way, and its facts are the same facts
    // the summary would hold — read synchronously, so the first hover is not worse than the second.
    //
    // **Except for a class or a namespace**, and the exception is the same argument one paragraph up: a type fact has
    // no type, no return type and no parameter list *by construction*, so the condition below was true for every
    // class and the re-read replaced the fact the caller had chosen with one built from the view — and for a standard
    // header that view's own reading is not the cooked one, so `std::vector`'s card lost its scope (`std::`), its
    // `clean` and its guard, and read "a type template over `_Ty`, `_Alloc`" beside two warnings about a conditional
    // block and a parse recovery that the cooked reading does not have (measured: `vector` cooked reports **0**
    // errors). A class is exactly the fact the index holds best; nothing here can complete it.
    if !corrected.has_type_of()
        && !corrected.has_returns()
        && corrected.parameter_list().is_none()
        && !(corrected.definition && matches!(corrected.kind, DeclKind::Type | DeclKind::Namespace))
        && let Some(the_view) = if found_file == view.path {
            Some(view.clone())
        } else {
            session.view_of_the_rendering_now(&found_file)
        }
        && let Some(complete) = session
            .facts_of_the_view(&the_view)
            .into_iter()
            .find(|fact| {
                fact.name == corrected.name
                    && fact.name_range.start_offset == corrected.name_range.start_offset
            })
    {
        corrected = complete;
    }
    // **A deduced type is shown as the type it deduced to.** The fact records what the file *wrote* — `auto&` — which
    // is the spelling a lookup wants and no answer at all to "what is this". The engine has the answer (`type_at`, the
    // same one the inlay hint draws), so the card shows it: measured on a user's file,
    // `auto &syntaxTree = opSyntaxTree.value();` hovers as "`syntaxTree` — a variable, declared in a function body"
    // with no type, while the inlay hint on the same line draws `LuaSyntaxTree&`.
    //
    // The spelling replaces the written one **whole**: the deduced type already carries the `&` (or `&&`) that the
    // declarator writes, so nothing is appended beside it and nothing of `auto` is kept.
    let written_type = shown_type_of(session.index(), &corrected);
    let a_placeholder = matches!(corrected.kind, DeclKind::Variable)
        && written_type.as_deref().is_none_or(|written| {
            sema::types::is_a_deduced_type(written) || is_a_structured_binding_type(written)
        });
    // **A class template with no written arguments is not a type either.** `std::pair pair{1, 2}` records
    // `std::pair`, and the braces are the only place its arguments are written; the card shows what the same
    // declaration's `type_at` answers. A class template whose deduction failed answers `Unknown`, so nothing is
    // replaced and the card keeps the written spelling — the same refusal the sentence above makes for `auto`.
    let a_class_template = matches!(corrected.kind, DeclKind::Variable)
        && written_type.as_deref().is_some_and(|written| {
            names_a_class_template_without_arguments(session, &view.path, written)
        });
    if (a_placeholder || a_class_template)
        && is_the_viewed_file(view, &found_file)
        && let Some(reading) = view.reading_offset_of(file::coordinates::FileOffset::new(
            corrected.name_range.start_offset,
        ))
        && let Known::Yes(deduced) = session.type_at(view, reading)
        // **An empty type is "no answer", not `void`.** A declaration whose type has no spelling — an anonymous
        // struct's variable — reaches this point with the empty `ComputedType`, and parsing that spelling is the one
        // way this layer can turn "nothing was written" into the *type* `void`.
        && !deduced.type_of.trim().is_empty()
    {
        // The reference belongs to the binding, not to the element type — and for a class template the deduced answer
        // must be the **instantiation of the written name**, not some other type the expression path happened to
        // reach. `std::pair` → `std::pair<int, int>` qualifies; `int` for a written `std::pair` does not.
        let more_specific = a_placeholder
            || written_type.as_deref().is_some_and(|written| {
                let written = written
                    .trim()
                    .trim_start_matches("const ")
                    .trim_start_matches("volatile ")
                    .trim();
                if written.contains('<') {
                    return false;
                }
                // The written spelling may be unqualified where the index's declaration is not (`pair` vs
                // `std::pair`), so the **last segment** is what says the deduced instantiation is this class.
                let written_last = written.rsplit("::").next().unwrap_or(written);
                let deduced_last = deduced
                    .type_of
                    .split('<')
                    .next()
                    .unwrap_or(&deduced.type_of)
                    .rsplit("::")
                    .next()
                    .unwrap_or(&deduced.type_of);
                written_last == deduced_last && deduced.type_of.contains('<')
            });
        if more_specific {
            // **The reference belongs to the binding, not to the element type.** `type_at` decomposes the pattern to the
            // element (`const std::string`); the `&` in `const auto& [key, value]` is still what the name denotes.
            let reference =
                structured_binding_reference(written_type.as_deref().unwrap_or_default());
            let deduced = if reference.is_empty() || deduced.type_of.ends_with('&') {
                deduced.type_of
            } else {
                format!("{}{reference}", deduced.type_of)
            };
            set_the_written_type(&mut corrected, deduced);
        }
    }
    if let Some(returns) = shown_returns_of(session.index(), &corrected)
        && let Some(better) = the_type_the_macros_leave(session, &found_file, &corrected, &returns)
    {
        set_the_written_returns(&mut corrected, better);
    }
    // **The annotation the file writes, when the index has not recorded it yet.** `UCLASS(Blueprintable)` is read into
    // the fact from the file's text, and the summary that holds it is built by the pump — a hover can arrive first.
    // The declaring file's own view is right here (the node below is taken from it), and its facts are the same facts
    // the summary would hold, so the card reads them rather than showing a class with no annotation.
    if corrected.reflection().is_none()
        && let Some(facts) = session
            .view_of_the_rendering_now(&found_file)
            .map(|view| session.facts_of_the_view(&view))
        && let Some(the_files) = facts
            .iter()
            .find(|theirs| theirs.name_range.start_offset == corrected.name_range.start_offset)
    {
        corrected.detail_mut().reflection = the_files.reflection().cloned();
    }
    let fact = &mut corrected;
    // **A member of a class template is answered for the instantiation the reader wrote.** `Builder<std::string>::
    // build()` hovers on `build`, and the fact is the *definition* the file declares — `T build(…)` — while what runs
    // is `std::string build()`. The argument is written in the **qualifier**, which is why the class-template rule
    // below (it reads a `Type` fact's own spelling) never saw it: measured on `test_cpp`'s `templates.cpp:170`, where
    // the card read "a function returning `T`" with no instantiation anywhere.
    //
    // `members_of` is the query that substitutes: the same one the member list and the call typing use, so the card
    // and a `.` completion cannot disagree about what `Builder<std::string>::build` is.
    let instantiated = written
        .and_then(|written| {
            written
                .rsplit_once("::")
                .map(|(class, member)| (class.trim(), member.trim()))
        })
        .filter(|(class, member)| {
            class.contains('<') && *member == fact.name.as_str() && fact.kind == DeclKind::Function
        });
    if let Some((class, _)) = instantiated
        && let Known::Yes(list) = session.members_of(view, class)
        && let Some(the_member) = list.members.iter().find(|member| {
            member.depth == 0
                && session.index().member_name(member) == fact.name
                && session.index().member_kind(member) == Some(DeclKind::Function)
        })
        && let Some(displayed) = session.index().member_display_fact(the_member)
        && displayed.has_returns()
    {
        *fact = displayed;
    }

    let mut out = String::new();

    // **The instantiation the reader wrote is the signature they asked about.** A class template's fact describes
    // the *declaration* — `pattern` is `map<_Kty, _Ty, _Pr, _Alloc>`, which is what the header says — while the
    // cursor is on `std::map<std::string, LuaTokenKind, std::less<>>` and the reader is asking what *that* is. The
    // card showed only the declaration's parameter names, which names nothing the reader can see (reported from an
    // editor, on `LuaLexer.cpp`'s `LuaReserved`). So the written spelling becomes the signature line and the
    // subject of the sentence, and the face the fact describes follows it.
    let subject = match written {
        Some(written) if matches!(fact.kind, DeclKind::Type) && !fact.parameters().is_empty() => {
            written
        }
        // **And a member of an instantiation**, whose signature line above is the substituted one: the sentence
        // beside it has to name the same thing, or the card says `std::string build()` and then talks about `T`.
        Some(written) if instantiated.is_some() => written,
        _ => "",
    };

    // **Reconstructed from the facts when they can spell it, and copied only when they cannot.** The raw text of a
    // declaration is what a *reader* cannot use in a popup: it carries the vendor's macro noise (`& _CLR_OR_THIS_CALL
    // read(…)` for `basic_istream::read`), the lines the file happened to break it across, and the spelling of the one
    // declaration that was found rather than the shape of the thing. The signature line is the same reconstruction the
    // overload popup uses, so the two answers cannot disagree — and a declaration whose facts are too thin to spell (a
    // class, a namespace) keeps the raw text rather than a worse guess.
    // **An enumerator is drawn as one, with the value the compilation gives it.** `OPR_MUL` is a `Variable` in the
    // fact — that is the kind a name in a scope has, and `DeclKind` has no enumerator — so a card that only asks the
    // fact says "`BinOpr::OPR_MUL` — a variable", which is true and useless: what a reader hovering an enumerator
    // wants is which set it belongs to and **what number it is** (reported from an editor: "the member has no hover,
    // and if it did it should show the value"). The value is not in the fact: it is computed from the enumerators
    // written before it, which is what the language does and what the raw text of the file holds.
    // **The value, folded the way a compiler folds it** — `TK_AND = FIRST_RESERVED` and `const int FIRST_RESERVED =
    // UCHAR_MAX + 1;` are the two shapes an editor reported as "no value shown". The layer is
    // `sema::constant`, which also says what it refuses; `enumerator_value` stays the question "is this an
    // enumerator at all", which decides the sentence below.
    // **The value is read from the file that *declares* the enumerator**, not from the file the cursor is in.
    // The two coordinate systems are different: a fact from an included header carries its own header's offsets, and
    // passing them to the cursor's view found another enumerator's body — neovim's `EVENT_BUFADD` (= 0) was drawn
    // as `= 3` from whatever declaration happened to sit at that offset in `buffer.c`.
    let enumerator = session
        .view_of_the_rendering_now(&found_file)
        .and_then(|declaring_view| {
            // The fact's range is a **written** offset; `declaring_view` is the rendering, whose offsets moved by
            // every macro expansion before the enum. Without this map `kShellOptFilter = 1` in `shell.h` landed in
            // an earlier header's enum and was reported as 16. Comments are not in this view — they are read from
            // the written file below.
            let at = declaring_view.reading_offset_of(file::coordinates::FileOffset::new(
                fact.name_range.start_offset,
            ))?;
            enumerator_value(&declaring_view, at.get())
        });
    // **The value is folded in the unit where the declaration is read**, not in the file the cursor happens to be
    // in: a header's `UCHAR_MAX` comes from `<climits>`, which the header itself need not include — every `.cpp` that
    // includes it does. See [`cpp_code_analysis::Session::constant_value_of_a_declaration`].
    let constant_value = enumerator.or_else(|| {
        session.constant_value_of_a_declaration(&found_file, fact.name_range, &view.path)
    });

    // **The code block is generated from the model** — see [`cpp_code_analysis::sema::render`]. Not the declaration's
    // text, not the fact's strings joined together, and no `template <…>` cut out of the file: a type is a `Type`
    // printed by its own writer, a parameter list is parsed and rebuilt, and the head comes from the declaration's
    // template parameters. The renderer is the one place that decides this, so the card, the overload list and the
    // member list cannot disagree.
    //
    // **The specifiers the grammar keeps outside the declaration's node** are added here, because they are the one
    // part of the declaration the fact cannot hold: `__attribute__((cold)) int f();`, `[[nodiscard]] int f();` and
    // `NESTED int f();` parse with the attribute or the macro as the declaration's *sibling*. A macro is expanded,
    // and the result is drawn the way a compiler's diagnostics draw it — the attributes above the declaration, the
    // specifier words in front of its type:
    //
    // ```text
    // __attribute__((always_inline)) __attribute__((cold))
    // inline int f_flat(int x)
    // ```
    //
    // Measured on a CUDA project: `#define FLAT __inline__ __attribute__((always_inline)) __attribute__((cold))` was
    // the declaration's whole meaning and the card showed `int f_flat(int x)`.
    // **A local has no annotations of its own here, and the walk would take its enclosing declaration's.** The walk
    // starts at the *declaration* the fact's offset is in, which for a parameter or a local is the function — so the
    // macro before the function became the parameter's annotation: measured on Lua 5.5.0's `ldebug.c`, the parameter
    // `level` of `LUA_API int lua_getstack (lua_State *L, int level, lua_Debug *ar)` was drawn `extern int level`
    // (`LUA_API` is `#define LUA_API extern`), and the sentence beside it correctly said "a variable of type `int`,
    // declared in a function body". A *declaration* in a function body can carry an annotation; a parameter's
    // specifiers are its own and the sentence already names the body.
    // **The declaration's node, from the name when the range starts before it.** A typedef's fact starts at its
    // `struct`/`union` body (its target), and the reader's name is the declarator at the end — asking at the range's
    // start found no declaration at all, so `an_item` got no syntax and a typedef of a class rendered as
    // `using T = T;`. The name's own offset is inside the `TypedefDecl` both spellings share.
    let node = session
        .the_declaration_node(&found_file, fact.range.start_offset)
        .or_else(|| session.the_declaration_node(&found_file, fact.name_range.start_offset));
    // **Annotations sit before the declaration node**, while a function's fact starts at its *name*. Scanning
    // backwards from the fact's range therefore started at `int` and found no attribute; the node's own start is
    // the file position the annotations were written before.
    let annotation_offset = node
        .as_ref()
        .and_then(|node| {
            let view = session.view_of_the_rendering_now(&found_file)?;
            view.file_offset_of(file::coordinates::ReadingOffset::new(usize::from(
                node.text_range().start(),
            )))
            .map(|offset| offset.get())
        })
        .unwrap_or(fact.range.start_offset);
    let annotations = if fact.local {
        Vec::new()
    } else {
        session.the_attributes_before_a_declaration(&found_file, annotation_offset)
    };
    let (attributes, specifiers) = the_annotations_as_the_card_shows_them(&annotations);
    // **The qualifiers a declaration keeps in its own specifier sequence.** They are not in the fact: `type_of` is a
    // name for lookup and drops the specifier words on purpose (`static const Widget` records `Widget`, so a lookup by
    // name finds the class). The node has them, and it is the *parameter's* node here even for a parameter — the
    // parser's declaration union has no `Parameter` (it is not one of the shapes a list of declarations iterates), so
    // asking for a `CppDeclaration` answered the enclosing function and the words were lost: measured,
    // `[](auto const& value)` hovered as "a variable of type `auto&`" and `bool operator()(std::string const& left, …)`
    // as `std::string& left`.
    //
    // Added to the *fact* rather than to the printed line, so the code block and the sentence beside it — "a variable of
    // type `auto&`" is the same fact read once more — cannot disagree.
    //
    // **And only when there is a type to qualify.** An anonymous class body's spelling is the empty string — the type
    // layer's way of saying "no name to write" (see `types::the_specifiers_of_a_declaration`) — and prefixing a
    // qualifier to it made `const ` out of nothing, which the type writer then read as `const void`: measured on
    // `static const struct { unsigned char left; unsigned char right; } priority[]`, whose card said
    // "static const const void priority" while the fact's own `type_of` was empty.
    if matches!(fact.kind, DeclKind::Variable)
        && let Some(qualifiers) = Some(sema::render::the_qualifiers_of_node(node.as_ref()))
            .filter(|qualifiers| !qualifiers.is_empty())
        && let Some(written) =
            shown_type_of(session.index(), fact).filter(|written| !written.trim().is_empty())
        && !written.starts_with("const")
        && !written.starts_with("volatile")
    {
        set_the_written_type(fact, format!("{qualifiers}{written}"));
    }
    let the_declaration = node.as_ref().and_then(|node| {
        use cpp_parser::CppAstNode as _;
        CppDeclaration::cast(node.clone())
            // **The hover is on a name inside the declaration, not on its first token.** `} T;` puts the
            // cursor on the typedef's name, whose node is a `NameExpr`; the declaration that carries the
            // `typedef` keyword and the body is an ancestor. Without this walk `an_item` got `None`, and a
            // typedef of a class rendered as `using T = T;` — the self-alias the ancestor can explain.
            .or_else(|| node.ancestors().find_map(CppDeclaration::cast))
    });
    let lambda_signature = the_declaration.as_ref().and_then(the_lambda_signature);
    let mut declaration = sema::render::an_item_with(
        fact,
        the_declaration.as_ref(),
        constant_value,
        &|fact| {
            session
                .index()
                .type_spelling_of(fact)
                .map(|spelled| spelled.to_string())
        },
        &|fact| {
            session
                .index()
                .returns_spelling_of(fact)
                .map(|spelled| spelled.to_string())
        },
    );
    // A variable initialised with a lambda is shown with the lambda's signature: the written type is `auto`, which
    // answers neither how to call it nor what it accepts. The body is not printed.
    if matches!(fact.kind, DeclKind::Variable)
        && let Some(signature) = &lambda_signature
        && let Some(line) = declaration.last_mut()
    {
        *line = format!("{} = {}", line.trim_end(), signature);
    }
    if !attributes.is_empty() {
        declaration.insert(0, attributes.join(" "));
    }
    if !specifiers.is_empty()
        && let Some(line) = declaration.last_mut()
        && !line.is_empty()
    {
        // **A word the line already carries is not repeated.** A declaration written `inline NESTED int f()` renders
        // with its `inline` from the fact and would get a second one from the macro's expansion.
        let mut fresh: Vec<&str> = Vec::new();
        for specifier in specifiers.iter().map(|specifier| specifier.as_str()) {
            if fresh.contains(&specifier) || line.split_whitespace().any(|word| word == specifier) {
                continue;
            }
            fresh.push(specifier);
        }
        if !fresh.is_empty() {
            *line = format!("{} {}", fresh.join(" "), line);
        }
    }
    // **A signature is wrapped at its generic boundaries, not clipped.** A pipeline's type is one declaration with
    // six nested argument lists; drawn as one line it scrolls out of the popup exactly where the reader needs the
    // nesting. The wrapper keeps every argument and indents each level — see `util::wrapped_declaration`.
    let declaration_text = declaration
        .iter()
        .map(|line| util::wrapped_declaration(line, 72))
        .collect::<Vec<_>>()
        .join("\n");
    out.push_str(&code_block(&declaration_text));
    // **The instantiation the reader wrote**, when it is not what the declaration says. A class template's fact
    // describes the declaration; the cursor may be on `std::map<std::string, LuaTokenKind>` and the signature that
    // matters is the class's. Parsed by the type writer like everything else.
    if !subject.is_empty() {
        out.push_str(&format!(
            "\nAs written here: `{}`\n",
            sema::render::a_type(subject)
        ));
    }
    let qualified = if subject.is_empty() {
        fact.qualified_name()
    } else {
        subject.to_string()
    };
    let is_an_enumerator = fact.enumerator || enumerator.is_some();
    match is_an_enumerator {
        true => out.push_str(&format!(
            "\n`{}` — an enumerator of `{}`\n",
            qualified,
            fact.scope.as_deref().unwrap_or("(an anonymous enum)")
        )),
        false => {
            let written_type = shown_type_of(session.index(), fact);
            let written_returns = shown_returns_of(session.index(), fact);
            out.push_str(&format!(
                "\n`{}` — {}\n",
                qualified,
                kind_words(
                    fact,
                    written_type.as_deref(),
                    written_returns.as_deref(),
                    lambda_signature.is_some(),
                )
            ));
        }
    }

    // **A variable whose type is deduced from an initializer that could not be typed** — say why, rather than
    // leaving the reader with a popup that mentions no type at all. `auto enenn = std::format(…)` was reported for
    // exactly this: the card said "a variable" and nothing else, and the reason the analysis had — `std::format` is
    // declared more than once in what this file can see, with nothing choosing between the declarations — was never
    // shown. The sentence is the analysis's own (`UnknownReason::describe`), not a second opinion.
    let written_type = shown_type_of(session.index(), fact);
    if matches!(fact.kind, DeclKind::Variable)
        && written_type
            .as_deref()
            .is_none_or(|written| written == "auto")
        && is_the_viewed_file(view, &found_file)
        && lambda_signature.is_none()
        && let Some(reading) = view.reading_offset_of(file::coordinates::FileOffset::new(
            fact.name_range.start_offset,
        ))
        && let Known::Unknown(reason) = session.type_at(view, reading)
    {
        out.push_str(&format!(
            "\nThe type is deduced from the initializer, and that could not be typed: {}.\n",
            reason.describe()
        ));
    }

    if let Some(value) = constant_value {
        let how = if is_an_enumerator {
            "counted from the enumerators written before it, as a compiler does."
        } else {
            "folded from its initializer, as a compiler does."
        };
        out.push_str(&format!("\nValue **{value}** — {how}\n"));
    }

    // The comment the file writes above the declaration, in the place clangd and the C++ extension put it: after
    // the signature, before where it was declared from.
    let documentation = if is_an_enumerator {
        documentation_of_an_enumerator(session, &found_file, fact.name_range.end_offset())
    } else {
        documentation_of_a_fact(session, view, &found_file, fact.range.start_offset)
    };
    if let Some(documentation) = documentation {
        out.push_str(&format!("\n{documentation}\n"));
    }

    // A synthesized member — `std::pair::first`/`second` — has no written declaration to point at; its range is
    // empty, and saying `file:1:1` is a location the reader cannot use.
    if found.fact.reading != FactRef::SYNTHETIC_READING {
        out.push_str(&format!(
            "\nDeclared in {}",
            where_clause(session, None, &found_file, fact.name_range.start_offset)
        ));
    }

    // **The reflection annotation the declaration was written under.** `UCLASS(Blueprintable)` and
    // `UPROPERTY(EditAnywhere, Category="Game")` are empty macros: the tree has nothing of them, and the card a reader
    // gets for a member said only its type. The specifiers are what the engine's build tool acts on — the reason the
    // declaration is what it is to the editor — so the card shows them exactly as the file wrote them.
    if let Some(reflection) = &fact.reflection() {
        out.push_str(&format!(
            "\n\n`{}({})`",
            reflection.macro_name,
            reflection.specifiers.join(", ")
        ));
        out.push_str(match reflection.specifiers.len() {
            0 => "\n\nThe declaration is annotated for Unreal's reflection system, with no specifiers.",
            _ => "\n\nThe specifiers Unreal's reflection system acts on, as the declaration wrote them.",
        });
    }

    // **What the class costs in memory**, which is the question `sizeof` answers and no reading answers for the
    // offsets — the shape rust-analyzer puts on a struct's hover. Shown only when every data member could be sized:
    // the numbers beside a partial layout would be a guess, and a guess about offsets is worse than no answer.
    //
    // **The spelling asked about is the one the reader wrote.** `fact.name` is the declaration's own (`vector`), and
    // the size of `std::vector` — a class template with no arguments — is not a question with an answer: the
    // instantiation's arguments are what make its members sizes, so a card that asked by name could only ever
    // decline. Measured: `std::vector<widget::Widget>` reported "not computed" while the arguments were right there
    // in `subject`.
    if matches!(fact.kind, DeclKind::Type)
        && { true }
        && let Known::Yes(layout) = session.the_layout_of(
            view,
            if subject.is_empty() {
                fact.name.as_str()
            } else {
                subject
            },
        )
    {
        // **A partial layout is not shown.** The numbers beside it would be a guess, and listing every member the
        // walk could not size buried the useful part of the card under implementation names (`std::string`'s
        // `_M_dataplus`, `find`, `rfind`, …). Silence is the honest card when the answer is unknown.
        if layout.unknown.is_empty() {
            out.push_str(&format!("\n\n{}", layout.describe(&qualified)));
        }
    }

    if let FactGuard::Region(_) = fact.guard {
        out.push_str(
            "\n\nThis declaration is inside a conditional block, so whether it exists depends on the compilation \
             — the analysis is reporting what the file says, not what a compiler concluded.",
        );
    }

    if !fact.clean {
        out.push_str(
            "\n\nThe parser recovered from an error inside this declaration, so its text may not mean what it \
             looks like.",
        );
    }

    out
}

/// **The specifiers written before a declaration, split the way the card draws them** — attributes above the
/// declaration, specifier words in front of its type.
///
/// Each annotation is a sibling the parser kept out of the declaration: an `AttributeList` (`__attribute__((cold))`,
/// `[[nodiscard]]`, `__declspec(dllexport)`) or a `MacroCall` (`NESTED`, `__global__`). A macro is expanded first —
/// the point of the line is that the source's macro name is not what the declaration means — and the expansion is
/// split by [`cpp_code_analysis::sema::render::attributes_and_specifiers`].
///
/// Two fallbacks, both "as written": a macro with no expansion (`__global__`) is a specifier word, and so is a macro
/// whose expansion is not a specifier sequence at all (it holds `;` or `{`, so it is a declaration macro and not
/// something that belongs in front of a type).
fn the_annotations_as_the_card_shows_them(
    annotations: &[WrittenAttribute],
) -> (Vec<String>, Vec<String>) {
    let mut attributes = Vec::new();
    let mut specifiers = Vec::new();
    for annotation in annotations {
        let expanded = annotation.expansion.as_deref().filter(|expanded| {
            !expanded.contains(';') && !expanded.contains('{') && !expanded.contains('}')
        });
        // **A macro whose expansion is a statement is not this declaration's annotation.**
        // `_GLIBCXX_END_NAMESPACE_CXX11` expands to `}`, and it stands above `stringfwd.h`'s `typedef … string`; the
        // filter drops that expansion, and the fallback below used to draw the **written** name instead — measured on
        // `std::string`, whose card read `_GLIBCXX_END_NAMESPACE_CXX11 using string = basic_string<char>;`. An
        // expansion that is known and is not a specifier is evidence the macro is something else entirely, so it is
        // skipped; only a macro with no known expansion keeps its written spelling (there is nothing else to show).
        // **A macro whose expansion is unknown is left out, and only a macro the index knows.** The card is
        // *synthesized* from the declaration's facts — a type is a `Type`, a parameter list is parsed and rebuilt —
        // and a macro's **name** is not one of those facts: it is a spelling whose meaning lives in a header this
        // session could not expand. Printed anyway, MSVC's `_EXPORT_STD template <class _Ty, …> bool
        // holds_alternative(…)` read as `_EXPORT_STD constexpr bool holds_alternative(…)`, i.e. a macro name made to
        // look like part of the type. A name **nothing defines** is not known to be a macro — it may be a type the
        // project has not read (`__global__`, `WINBASEAPI`) — and keeps its written place.
        //
        // An `[[attribute]]` written in the file is a specifier of the **language**, so only the macro case is
        // refused here.
        let text = match (expanded, &annotation.expansion) {
            (Some(expanded), _) => expanded,
            (None, Some(_)) => continue,
            (None, None) if annotation.a_macro_the_index_knows => continue,
            (None, None) => annotation.written.as_str(),
        };
        let (their_attributes, their_specifiers) = sema::render::attributes_and_specifiers(text);
        attributes.extend(their_attributes);
        specifiers.extend(their_specifiers);
    }
    (attributes, specifiers)
}

/// The comment a declaration is documented by, as markdown — `None` when the file writes none.
///
/// # Why only a comment written *as* documentation
///
/// The parser answers "which comment documents this declaration" for any comment above it, and it also answers
/// whether that comment is written as documentation ([`cpp_parser::CppDocComment::is_documentation`]): `///`, `//!`, `/**`,
/// `/*!`. This asks the second question as well, because of what a plain `//` comment above a declaration usually
/// is in a real codebase — `// TODO`, `// NOLINT`, a banner of slashes — and a popup that showed every one of them
/// would dress a note to the reader as an interface description. A codebase that documents with plain `//` gets no
/// hover text: a deliberate miss rather than a silent wrong answer.
///
/// # Why the comment is shown as it was written
///
/// Doxygen's `@brief` and `@param` are left as the file spells them rather than turned into a markdown list. That
/// is the same choice clangd and the C++ extension make, and the alternative is a *rendering policy* the file did
/// not write: the structure is available (`CppDocComment::get_commands`) for the feature that needs it, and
/// signature help — which has to line a parameter up with its documentation — is where that will be.
fn documentation_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    file: &std::path::Path,
    offset: usize,
) -> Option<String> {
    documentation_text(&session.documentation(view, file, offset)?)
}

/// The comment as markdown — `None` when it is not written as documentation, or says nothing.
///
/// Shared with signature help, which shows the same comment beside the parameter being typed: one rendering, so
/// that two popups about one declaration cannot disagree about what it says.
pub(crate) fn documentation_text(comment: &CppDocComment) -> Option<String> {
    if !comment.is_documentation() {
        return None;
    }

    // Delimiters, line markers and the blank lines around them are the parser's reading; an empty comment — `///`
    // with nothing after it — has nothing to show.
    let text = comment.get_comment_text();
    let text = text.trim();

    (!text.is_empty()).then(|| render_documentation(text))
}

/// **A documentation comment as markdown** — its Doxygen commands rendered rather than dumped.
///
/// # Why this is not "show the comment as it was written"
///
/// That was the rule, and a screenshot of the result is why it changed. Markdown joins a paragraph's lines, so
///
/// ```text
/// /// @brief Prints a message with a preceding newline.
/// /// @param message The message to print after a newline.
/// /// @param count The number of times to print the message after a newline.
/// ```
///
/// — the ordinary shape of a documented C++ function — arrived in the popup as **one run-on paragraph** with the tags
/// still in it, and `@param` read as a word in a sentence rather than as the name of a parameter. The rule's own
/// argument ("a rendering policy the file did not write") is about *inventing* structure; the file wrote this
/// structure, and Doxygen's tags are its spelling of it.
///
/// # What is rendered, and what is left alone
///
/// A **command is a block**. `@brief`/`@details` become their own paragraph; `@param`/`@tparam`/`@return`/`@note`/
/// `@warning`/`@see`/`@deprecated` become one list, with the parameter's name or the label in bold; a continuation
/// line belongs to the block above it; a blank line ends the block. `\brief` is the same command as `@brief` — both
/// spellings are Doxygen's — and a command this table does not know is shown **as it was written**, in prose, because
/// a policy that silently dropped the parts it did not recognise would be worse than the run-on paragraph.
fn render_documentation(text: &str) -> String {
    // The blocks of the answer, in the order the file wrote them, and the **one list** they share: Doxygen's
    // parameter and label commands are one list even when a `@note` sits between two `@param`s.
    let mut blocks: Vec<String> = Vec::new();
    let mut list: Vec<String> = Vec::new();
    let mut prose: Option<String> = None;

    fn end_prose(blocks: &mut Vec<String>, prose: &mut Option<String>) {
        if let Some(text) = prose.take()
            && !text.trim().is_empty()
        {
            blocks.push(text);
        }
    }
    fn end_list(blocks: &mut Vec<String>, list: &mut Vec<String>) {
        if !list.is_empty() {
            blocks.push(list.join("\n"));
            list.clear();
        }
    }
    fn say(prose: &mut Option<String>, line: &str) {
        match prose {
            Some(text) => {
                text.push(' ');
                text.push_str(line);
            }
            None => *prose = Some(line.to_string()),
        }
    }

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            end_prose(&mut blocks, &mut prose);
            end_list(&mut blocks, &mut list);
            continue;
        }

        let Some((command, rest)) = command_of(trimmed) else {
            // **A line with no command continues the block above it** — a parameter's description that ran onto the
            // next line, or a paragraph that did. With nothing open it starts a paragraph of its own.
            if let Some(prose) = &mut prose {
                prose.push(' ');
                prose.push_str(trimmed);
            } else if let Some(item) = list.last_mut() {
                item.push(' ');
                item.push_str(trimmed);
            } else {
                say(&mut prose, trimmed);
            }
            continue;
        };

        match command {
            "param" | "tparam" | "arg" | "return" | "returns" | "result" | "note" | "warning"
            | "attention" | "see" | "deprecated" | "todo" | "pre" | "post" | "remark" => {
                end_prose(&mut blocks, &mut prose);
                let item = match command {
                    // `@param[in] name description` — the direction is part of the command, not of the name, and it
                    // is worth keeping: "this parameter is read" is the first thing the description has to be read
                    // against.
                    "param" | "tparam" | "arg" => {
                        let (direction, rest) = direction_of(rest);
                        match rest.split_once(char::is_whitespace) {
                            Some((name, description)) => match direction {
                                Some(direction) => {
                                    format!("- **`{name}`** ({direction}) — {}", description.trim())
                                }
                                None => format!("- **`{name}`** — {}", description.trim()),
                            },
                            None => format!("- **{}** — {rest}", t!("doc.parameter")),
                        }
                    }
                    "return" | "returns" | "result" => {
                        format!("- **{}** — {rest}", t!("doc.returns"))
                    }
                    "note" => format!("- **{}** — {rest}", t!("doc.note")),
                    "warning" => format!("- **{}** — {rest}", t!("doc.warning")),
                    "attention" => format!("- **{}** — {rest}", t!("doc.attention")),
                    "see" => format!("- **{}** — {rest}", t!("doc.see")),
                    "deprecated" => format!("- **{}** — {rest}", t!("doc.deprecated")),
                    "todo" => format!("- **{}** — {rest}", t!("doc.todo")),
                    // A label this table has no translation for keeps the command's own spelling, capitalised:
                    // `@pre` reads as **Pre**, which is what the file wrote and what Doxygen calls it.
                    other => format!("- **{}** — {rest}", capitalize(other)),
                };
                list.push(item);
            }
            // `@brief` and `@details` are what a paragraph says, so they open one.
            "brief" | "details" | "short" => {
                end_list(&mut blocks, &mut list);
                say(&mut prose, rest);
            }
            // **A command this table does not know is shown as the file wrote it**, in a block of its own — dropping
            // it would be a policy nobody asked for, and merging it into the paragraph above hides where it starts.
            _ => {
                end_list(&mut blocks, &mut list);
                end_prose(&mut blocks, &mut prose);
                say(&mut prose, trimmed);
            }
        }
    }

    end_prose(&mut blocks, &mut prose);
    end_list(&mut blocks, &mut list);
    blocks
        .into_iter()
        .map(|block| the_inline_commands_as_markdown(&block))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// **Doxygen's inline commands, as markdown** — `@c char` and `\c char` are `char` set as code, and `@e slow` is
/// *slow*.
///
/// The block commands are handled above; these are the ones that name a word inside a sentence, and the standard
/// library writes them heavily: `stringfwd.h`'s whole documentation for `std::string` is `/// A string of @c char`.
/// Left as written, the card said exactly that, tag and all — a reader sees `@c` and thinks the comment is broken.
///
/// Only the **tag plus one word** is converted, which is what the commands mean; text after the word is prose again.
fn the_inline_commands_as_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['@', '\\']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at + 1..];
        // **`em` before `e`**: `@em` starts with the same byte as `@e`, and the longer tag is the one that applies.
        let mut matched: Option<(&str, &str, &str)> = None;
        for (command, mark) in [("c", "`"), ("p", "`"), ("em", "*"), ("e", "*")] {
            if let Some(after) = tail.strip_prefix(command)
                && after.starts_with(|character: char| character.is_whitespace())
            {
                matched = Some((command, after.trim_start(), mark));
                break;
            }
        }
        let Some((command, after, mark)) = matched else {
            out.push(rest.as_bytes()[at] as char);
            rest = tail;
            continue;
        };
        let end = after
            .find(|character: char| {
                character.is_whitespace() || matches!(character, ',' | ';' | '.' | ')' | '(')
            })
            .unwrap_or(after.len());
        if end == 0 {
            out.push(rest.as_bytes()[at] as char);
            out.push_str(command);
            rest = after;
            continue;
        }
        out.push_str(mark);
        out.push_str(&after[..end]);
        out.push_str(mark);
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// The direction a parameter command carries, and the rest — `@param[in] p` is `(Some("in"), "p")`.
fn direction_of(rest: &str) -> (Option<String>, &str) {
    let Some(after) = rest.strip_prefix('[') else {
        return (None, rest);
    };
    let Some(end) = after.find(']') else {
        return (None, rest);
    };
    (
        Some(after[..end].trim().to_string()),
        after[end + 1..].trim_start(),
    )
}

/// The Doxygen command a comment line starts with, and the text after it — `None` for prose.
///
/// Both spellings are Doxygen's: `@brief` and `\brief` are one command, and a real codebase uses both.
fn command_of(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix('@').or_else(|| line.strip_prefix('\\'))?;
    let end = rest
        .find(|character: char| !character.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let command = &rest[..end];
    (!command.is_empty()).then(|| (command, rest[end..].trim_start()))
}

/// A command's own spelling, capitalised — the label for one this crate has no translation for.
fn capitalize(word: &str) -> String {
    let mut characters = word.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
        None => String::new(),
    }
}
/// What the expression at the cursor is, when no declaration is at it.
///
/// The fallback for `this`, `*p`, `f(1)`, `w.size`: positions where there is no *name* to look up and the analysis
/// still knows the type. `None` when it does not — which is the ordinary answer, because most positions are in no
/// expression at all and the ones that are may be a call through a function pointer or a template parameter that
/// nothing here instantiates.
fn expression_markdown(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<String> {
    let Known::Yes(found) = session.type_at(view, offset) else {
        return None;
    };

    // `this` is the one expression whose type is not what the word means: the analysis answers with the enclosing
    // *class*, and calling that the type of `this` would be wrong about a pointer.
    if found.expression == "this" {
        return Some(format!(
            "`this` — a pointer to the enclosing class `{}`",
            found.type_of
        ));
    }

    Some(format!(
        "`{}` — has type `{}`",
        inline(&found.expression),
        found.type_of
    ))
}

/// An expression's text for a line of markdown: one line, and short enough to read.
fn inline(text: &str) -> String {
    let mut collapsed = String::new();
    let mut after_space = false;

    for character in text.chars() {
        if character.is_whitespace() {
            after_space = true;
            continue;
        }

        if after_space && !collapsed.is_empty() {
            collapsed.push(' ');
        }
        after_space = false;
        collapsed.push(character);
    }

    if collapsed.chars().count() <= MAX_INLINE_CHARS {
        return collapsed;
    }

    let cut: String = collapsed.chars().take(MAX_INLINE_CHARS - 1).collect();
    format!("{cut}…")
}

/// What kind of declaration this is, as a sentence fragment.
/// **The value of an enumerator, counted from the text** — `None` when the cursor is not on one.
///
/// An enumerator's value is not stored in its fact and should not be: it is a function of the enumerators written
/// before it in the same body (an explicit `= 1` sets it, anything after it counts on), and the fact is a fact about
/// one name. The file's own tree is where the sequence is, so this walks it:
///
/// ```text
/// enum class E { A = 1, B, C = 0x10, D };    A 1, B 2, C 16, D 17
/// ```
///
/// `None` when an explicit initialiser is not an integer literal — `1 << 4` or `Other` are values this layer does not
/// evaluate, and a card that guessed at them would be worse than one that says the number it knows.
fn enumerator_value(view: &FileView, offset: usize) -> Option<i64> {
    let token = token_at(&view.root, offset)?;
    let declaration = token
        .parent_ancestors()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::EnumeratorDecl)?;
    let body = declaration.parent()?;

    let mut value: i64 = -1;
    for enumerator in body.children() {
        if CppSyntaxKind::from(enumerator.kind()) != CppSyntaxKind::EnumeratorDecl {
            continue;
        }
        // **The significant tokens of the whole enumerator, nested ones included**: `A = 1 << 4` holds three of them
        // after the name, and an initialiser that is not exactly one integer literal is not a value this layer
        // evaluates — `None` rather than the first number it happened to see.
        let mut tokens: Vec<CppSyntaxToken> = enumerator
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| !is_trivia(CppTokenKind::from(token.kind())))
            .collect();
        tokens.retain(|token| !token.text().trim().is_empty());
        match tokens.get(1) {
            Some(token) if CppTokenKind::from(token.kind()) == CppTokenKind::Assign => {
                let literal = tokens.get(2)?;
                if tokens.len() != 3
                    || CppTokenKind::from(literal.kind()) != CppTokenKind::IntegerLiteral
                {
                    return None;
                }
                value = an_integer(literal.text())?;
            }
            _ => value += 1,
        }
        if enumerator.text_range() == declaration.text_range() {
            return Some(value);
        }
    }

    None
}

/// An integer literal's value — decimal, hexadecimal, binary, with a `u`/`l` suffix if one is written.
fn an_integer(text: &str) -> Option<i64> {
    let text = text.trim_end_matches(|character: char| {
        character.is_ascii_alphabetic() && !matches!(character, 'x' | 'X' | 'b' | 'B')
    });
    let text = text.replace('\'', "");
    let (digits, radix) = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(digits) => (digits, 16),
        None => match text.strip_prefix("0b").or_else(|| text.strip_prefix("0B")) {
            Some(digits) => (digits, 2),
            None => (text.as_str(), 10),
        },
    };
    i64::from_str_radix(digits, radix).ok()
}

/// **A type as prose can carry it.** The code block above the sentence has the full, wrapped type; the sentence is
/// one inline line, so the same nesting is abbreviated there rather than allowed to run off the popup.
fn a_prose_type(written: &str) -> String {
    let shown = sema::render::a_type(written);
    if shown.chars().count() > 72 {
        util::abbreviated_type(&shown)
    } else {
        shown
    }
}

fn kind_words(
    fact: &DeclFact,
    written_type: Option<&str>,
    written_returns: Option<&str>,
    is_a_lambda: bool,
) -> String {
    let kind = if is_a_lambda {
        "a lambda"
    } else {
        match fact.kind {
            DeclKind::Type => "a type",
            DeclKind::Function => "a function",
            DeclKind::Variable => "a variable",
            DeclKind::Namespace => "a namespace",
            DeclKind::MacroLike => "a macro-like declaration",
            DeclKind::Other => "a declaration",
        }
    };

    let mut words = kind.to_string();

    // **The template parameters, which the head cannot show.** `DeclFact::range` is the *declarator*, so a class
    // template's `template <class T>` is not in it: the head of `Box` comes out as `class Box`, and a reader of
    // `Box<int> b;` has no way to see that the class takes anything at all. The names are in the fact, and they are
    // shown as the fact gives them.
    //
    // The one word *not* shown is `class` or `typename`: the fact records the parameter names and not their keywords,
    // and printing `class` for a `typename` would be a guess dressed as a fact. An **unnamed** parameter is an empty
    // entry (its slot is kept so arguments pair with names by position — see `template_parameters_in`), and a name
    // the reader cannot write is not shown at all.
    let named: Vec<&str> = fact
        .parameters()
        .iter()
        .filter(|name| !name.is_empty())
        .map(|name| name.as_str())
        .collect();
    // **Only when the declaration is the template.** A *member* of a class template carries the class's parameters in
    // this field — the member-list builder fills them so a use's arguments can be paired — so printing them as the
    // member's own said "`std::pair::second` — a variable template over `_T1`, `_T2`" (reported, with a screenshot): a
    // member of a template is not a template, and the field cannot tell the two apart. The field *paired with the
    // kind* can: a **class** whose fact carries parameters is the template, because a member's parameters are the
    // class's and a member is never `DeclKind::Type` with a definition of its own. `std::vector` is a class template
    // declared in `std`, and both halves belong on the card — "a type template over `_Ty`, `_Alloc`, in `std`".
    let is_the_template_itself = matches!(fact.kind, DeclKind::Type) && fact.definition;
    // **A local of a function template is not a template.** Its fact has no scope and carries its function's
    // parameters (the member-list builder fills them), and the sentence said "`x` — a variable template over `T`" about
    // a variable declared inside a function body. `fact.local` is the fact that tells the two apart.
    if !named.is_empty() && !fact.local && (fact.scope.is_none() || is_the_template_itself) {
        words.push_str(&format!(" template over `{}`", named.join("`, `")));
    }

    // **The prose's types go through the same renderer as the card's** — `docs/hover-render.md`'s contract, and the
    // reason it is not a style choice: a fact records the spelling the *file* wrote (`std::vector<std::string> &`, with
    // the space the declarator needed), and the prose printed it as-is while the card below it printed
    // `std::vector<std::string>&`. Two spellings of one type in one popup is a reader asking which is the type.
    //
    // `a_type` parses the spelling and prints it from the model, so the qualifiers, the references and the arguments
    // come out the way every other type in the card does. `const char * const` → `const char*` is the same normalization
    // the card has had since the renderer landed.
    match (written_type, written_returns) {
        // **A typedef of a class records its own name as its type**, so "a type of type `T`" said nothing that the
        // code block does not say better. The alias's target is only prose when it is a different spelling.
        (Some(_), _) if is_a_lambda => {}
        (Some(written), _) if written.trim() != fact.name.as_str() => {
            words.push_str(&format!(" of type `{}`", a_prose_type(written)))
        }
        (Some(_), _) => {}
        (None, Some(written)) => words.push_str(&format!(" returning `{}`", a_prose_type(written))),
        (None, None) => {}
    }

    if !fact.bases().is_empty() {
        words.push_str(&format!(" derived from `{}`", fact.bases().join("`, `")));
    }

    if fact.local {
        words.push_str(", declared in a function body");
    }

    if let Some(scope) = &fact.scope {
        words.push_str(&format!(", in `{scope}`"));
    }

    words
}

/// **The text a fact's offsets are offsets into** — which is not always the file's own text.
///
/// A fact about a declaration in **another file** carries that file's offsets: the index maps a cooked reading back
/// into the file it stands in before it stores anything, so the VFS copy is the right ruler. A fact about a
/// declaration in **the file being viewed** does not — it comes from the view's own tree, whose offsets are the
/// **rendering's**, because the rendering is what the parser was handed.
///
/// So the rendering's own text answers for the viewed file, and that is not a workaround: it is what the declaration
/// looked like to the reader that produced the fact.
fn the_text_a_facts_offsets_are_in<'a>(
    session: &'a Session<DiskFiles>,
    view: Option<&'a FileView>,
    file: &std::path::Path,
) -> Option<&'a str> {
    match view {
        Some(view) if is_the_viewed_file(view, file) => Some(&view.source),
        _ => session.files().held(file).map(|held| &*held.text),
    }
}

/// **The type a `using` declaration introduces**, when the declaration is `using ns::Type;`.
///
/// `using nlohmann::json;` is a using-declaration, not an alias with `=`; the fact builder files it as `Other`, and
/// the card then said "a declaration, declared in a function body" about a name every reader uses as a type. The
/// declaration's own text is the only place the target is written down. A function/variable using-declaration is
/// rejected because its target is not a type.
fn a_using_declarations_type(
    session: &Session<DiskFiles>,
    view: &FileView,
    file: &std::path::Path,
    fact: &DeclFact,
) -> Option<String> {
    let text = the_text_a_facts_offsets_are_in(session, Some(view), file)?;
    let declaration = text.get(fact.range.start_offset..fact.range.end_offset())?;
    let rest = declaration.trim().strip_prefix("using ")?;
    if rest.starts_with("namespace ") || rest.contains('=') {
        return None;
    }
    let target = rest.trim().trim_end_matches(';').trim();
    if target.is_empty() || target.contains('(') {
        return None;
    }
    let Known::Yes(found) = session.definition_by_name(target, &view.path) else {
        return None;
    };
    session
        .index()
        .definition_fact(&found)
        .is_some_and(|fact| fact.kind == DeclKind::Type)
        .then(|| target.to_string())
}

/// Is this the file the view is of?
///
/// **Compared through the crate's one normaliser, and on both sides.** The two spellings reach here from different
/// journeys — one from the session's own file list, one out of an index that stored it — and on Windows they differ
/// in the drive letter's case and the separator: `d:/…/main.cpp` against `D:\…\main.cpp`. Comparing a normalised
/// path against a raw one is never equal, and the branch that depends on this then answers as if the fact were about
/// some other file. Measured: a popup read `#include <vector>` where the declaration was.
fn is_the_viewed_file(view: &FileView, file: &std::path::Path) -> bool {
    normalize_path(&view.path, cfg!(windows)) == normalize_path(file, cfg!(windows))
}

/// The `#define` line a macro fact points at, body included.
fn definition_line(
    session: &Session<DiskFiles>,
    view: &FileView,
    file: &std::path::Path,
    name_offset: usize,
    body_range: Option<SourceRange>,
) -> RenderedText {
    // **The text the offsets are into**, not simply the file's — see [`the_text_a_facts_offsets_are_in`]: a macro
    // fact about the viewed file carries the rendering's offsets, and its `#define` line is the rendering's line.
    // **A macro fact's offsets are the FILE's, so this is the one place that must slice the file's own text.**
    //
    // The declaration path wants the rendering (a `DeclFact` about the viewed file is translated into it), but a
    // macro has no rendering: `#define STD std::` exists only in the file, and the cook is what removes it. Slicing
    // the rendering with the file's offsets landed in the middle of `main` — measured, hovering `STD` answered with a
    // screenful of the function body instead of the directive.
    let text = if is_the_viewed_file(view, file) {
        view.written_text().unwrap_or(&view.source)
    } else {
        match the_text_a_facts_offsets_are_in(session, Some(view), file) {
            Some(text) => text,
            None => {
                return RenderedText {
                    text: format!(
                        "<the macro is defined in an unreadable file: {}>",
                        file.display()
                    ),
                };
            }
        }
    };
    let name_offset = name_offset.min(text.len());

    // The name's range is the name; the body's range (when there is one) is everything after the parameters, and
    // it is stored precisely so that a consumer does not have to search for the end of the directive.
    let end = body_range.map_or(name_offset, |body| body.end_offset());
    let line_end = text[name_offset..]
        .find('\n')
        .map_or(text.len(), |offset| name_offset + offset);
    let end = end.max(line_end.min(text.len()));

    // The directive's own `#define` keyword is before the name, and the fact does not record it: taking the line's
    // start is honest — it is the directive — where inventing the keyword would not be.
    let line_start = text[..name_offset]
        .rfind('\n')
        .map_or(0, |offset| offset + 1);

    RenderedText {
        text: text[line_start..end].trim_end().to_string(),
    }
}

/// `file.h:12` — where something is, as a client can follow.
/// **A template parameter's card, from the binding the file's scopes hold.** The summary files declarations; a
/// template parameter is not one, so every fact query below answers nothing. The binding still says what it is and
/// which declaration introduced it — which is exactly what a reader hovering `Elements` in `impl<0, Elements...>`
/// is asking.
/// **A name declared in the unit a header is read in.** The unit's prefix — every header the including source read
/// before the include — can declare the types the header uses without including them. This asks the chosen unit, not
/// the header: `definitions` from the unit answers `BOOL`, and a `-D`/header macro is answered at the include line.
fn hover_of_the_headers_unit(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<String> {
    let unit = session.header_context_of(&view.path)?;
    // **The whole qualified spelling, not just the member.** `ns::member` is a question about `member` *in* `ns`;
    // asking for the bare member answers some other same-spelled declaration in scope, which is a wrong card. The
    // qualified lookup is also what lets a genuinely unknown namespace answer nothing instead of a stranger.
    let (name, _) = sema::resolve::qualified_name_at(&view.root, offset.get())?;

    // A type or value the unit's index declares. The menu is the unit's, not the header's.
    if let Known::Yes(found) = session.definitions_by_name(&name, &unit)
        && let Some(first) = found
            .found
            .iter()
            .find(|definition| {
                session
                    .definition_fact(definition)
                    .is_some_and(|fact| fact.scope.is_none())
            })
            .or_else(|| found.found.first())
    {
        return Some(declaration_markdown(session, view, first, None));
    }

    // A macro defined before the include line in that unit. `macro_markdown` shows its body and documentation.
    let site = session
        .header_context_sites(&view.path)
        .into_iter()
        .find(|site| site.includer == unit)?;
    let at = site.at?;
    let unit_view = session.view_of_the_rendering_now(&unit)?;
    if let Known::Yes(found) = session.macro_at_a_file_offset(
        &unit_view,
        file::coordinates::FileOffset::new(at.start_offset),
    ) {
        return Some(macro_markdown(
            session,
            &unit_view,
            &found,
            Some(file::coordinates::FileOffset::new(at.start_offset)),
        ));
    }

    // **A macro from a prefix header the index has not reached through the unit.** The name is still a macro in
    // that compilation; look for a definition in a file the unit's closure reaches.
    let closure = session.index().include_closure(&unit);
    for file in session.index().files_defining_macro(&name) {
        let normalized = normalize_path(&file, cfg!(windows));
        if !closure.contains(&normalized) {
            continue;
        }
        let Some(fact) = session.index().summary(&file).and_then(|summary| {
            summary
                .macros
                .iter()
                .find(|macro_fact| macro_fact.name == name)
                .cloned()
        }) else {
            continue;
        };
        return Some(macro_markdown(
            session,
            view,
            &ProjectMacro { file, fact },
            None,
        ));
    }
    None
}

/// **A macro the compile command defines** — `-DFEATURE`. The card names the command-line definition because there
/// is no line in the project to point at.
fn hover_of_a_compiler_macro(
    session: &Session<DiskFiles>,
    view: &FileView,
    in_the_file: file::coordinates::FileOffset,
) -> Option<String> {
    // The command line can define a name where the rendering has no token at all (`#ifdef FEATURE_ENABLED`), so the
    // spelling comes from the written file; the reading offset only says where the program is.
    let named = word_in_the_file(view, in_the_file);
    if named.is_empty() {
        return None;
    }
    // **A header's own configuration may not have resolved yet; the unit that reads it may already know.** Both are
    // asked because the card is about the compilation, not about which of the two lookups answered.
    let found = session.command_line_macro(&view.path, &named).or_else(|| {
        session
            .header_context_of(&view.path)
            .and_then(|unit| session.command_line_macro(&unit, &named))
    })?;
    let (name, value) = found;
    let said = match value {
        Some(value) => format!("-D{name}={value}"),
        None => format!("-D{name}"),
    };
    Some(format!(
        "`{name}` — defined by the compilation command (`{said}`), not by a `#define` in a file"
    ))
}

/// The template-parameter card over published snapshot inputs: the scope tree says the parameter, and
/// `snapshot.file` supplies the declaration's line index for the `Declared in` location.
fn hover_of_a_template_parameter_in_snapshot(
    snapshot: &cpp_code_analysis::db::CppSnapshot,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<String> {
    let Known::Yes(binding) = sema::resolve::definition_at(&view.scopes, &view.root, offset.get())
    else {
        return None;
    };
    if binding.kind != BindingKind::TemplateParameter {
        return None;
    }
    let name = binding.name.identifier_text()?;
    let in_the_file = view.file_offset_of(offset)?;
    let declaring = snapshot.file(snapshot.file_id_for_path(&view.path)?)?;
    let where_it_is = match util::position_in_file(&declaring, in_the_file.get()) {
        Some(position) => format!(
            "`{}:{}:{}`",
            declaring
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| declaring.path.display().to_string()),
            position.line + 1,
            position.character + 1
        ),
        None => format!(
            "`{}`",
            declaring
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| declaring.path.display().to_string())
        ),
    };
    Some(format!(
        "`{name}` — a template parameter\n\nDeclared in {where_it_is}"
    ))
}

fn hover_of_a_template_parameter(
    session: &Session<DiskFiles>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Option<String> {
    let Known::Yes(binding) = sema::resolve::definition_at(&view.scopes, &view.root, offset.get())
    else {
        return None;
    };
    if binding.kind != BindingKind::TemplateParameter {
        return None;
    }
    let name = binding.name.identifier_text()?;
    Some(format!(
        "`{name}` — a template parameter\n\nDeclared in {}",
        where_clause(
            session,
            Some(view),
            &view.path,
            binding.name_range.start_offset
        )
    ))
}

fn where_clause(
    session: &Session<DiskFiles>,
    view: Option<&FileView>,
    file: &std::path::Path,
    offset: usize,
) -> String {
    let name = file
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.display().to_string());

    // **A declaration fact's offset is already the declaring file's** — the summary is mapped into the file, and a
    // probe on `test_cpp/src/templates.cpp` shows `name_range` slicing the file's own text. The only caller whose
    // offset comes from the cooked reading is the template-parameter card, which passes the view and has its binding
    // range mapped first. Mapping a fact's offset again through the view is what reported `Declared in` at the
    // **use** line: `05_annotations.cpp:12:7` for a variable declared at `9:16`.
    //
    // The line index must be the **declaring file's**: a plain view of the written text carries `written_text()` of
    // `None` and no line index of its own.
    let in_the_file = view
        .and_then(|view| view.file_offset_of(file::coordinates::ReadingOffset::new(offset)))
        .map(|at| at.get())
        .unwrap_or(offset);
    let asked = session
        .files()
        .held(file)
        .and_then(|declaring| util::position_in_file(declaring, in_the_file));

    match asked {
        Some(position) => format!("`{name}:{}:{}`", position.line + 1, position.character + 1),
        None => format!("`{name}`"),
    }
}

fn code_block(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }

    // A fence longer than any run inside the declaration: a C++ file can hold a raw string containing three
    // backticks, and a hover that ended early would show the rest of the answer as prose.
    let fence = "`".repeat(3.max(longest_backtick_run(text) + 1));
    format!("{fence}cpp\n{text}\n{fence}\n")
}

/// The longest run of backticks in `text`, which is what a fence has to be longer than.
fn longest_backtick_run(text: &str) -> usize {
    text.split(|character| character != '`')
        .map(str::len)
        .max()
        .unwrap_or(0)
}

struct RenderedText {
    text: String,
}

pub struct HoverCapabilities;

impl RegisterCapabilities for HoverCapabilities {
    fn register_capabilities(server_capabilities: &mut ServerCapabilities, _: &ClientCapabilities) {
        server_capabilities.hover_provider = Some(HoverProviderCapability::Simple(true));
    }
}

/// **What a position-dependent standard macro means**, for the card that cannot show a value.
///
/// `__LINE__` expands to the line it stands on, so there is nothing to print beside it the way `__cplusplus` prints
/// `202302L` — but "predefined by the compiler" with no explanation is a card that says nothing, and no card at all
/// is what a reader reported for `__LINE__`. The five names are [cpp.predefined]'s, and the wording is the standard's.
fn a_standard_macro_meaning(word: &str) -> Option<&'static str> {
    Some(match word {
        "__LINE__" => "the line number of the line it stands on",
        "__FILE__" => "the name of the file it stands in",
        "__DATE__" => "the date this translation unit was compiled",
        "__TIME__" => "the time this translation unit was compiled",
        "__COUNTER__" => "a number one higher each time it is written",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_code_analysis::CompilerConfig;
    use cpp_code_analysis::MemoryFiles;
    use cpp_code_analysis::OpenDocuments;
    use cpp_code_analysis::SessionFiles;
    use cpp_code_analysis::WatchFilter;
    use cpp_code_analysis::file;
    use cpp_parser::CppParser;
    use cpp_parser::ParserConfig;

    /// **An expansion is a block of lines, not a wall of `\\`** — measured on neovim's `kvec.h`, where
    /// `kvi_ensure_more_space`'s six-line body arrived as one line in a code span.
    #[test]
    fn an_expansion_is_dedented_and_loses_its_splices() {
        let expanded = "  do { \\\n    if ((v).capacity < (v).size) { \\\n      kvi_resize((v), (v).capacity); \\\n    } \\\n  } while (0)";
        assert_eq!(
            the_expansion_as_lines(expanded),
            "do {\n  if ((v).capacity < (v).size) {\n    kvi_resize((v), (v).capacity);\n  }\n} while (0)"
        );
    }

    /// **A macro's documentation is the comment directly above it**, and a blank line ends the attachment.
    #[test]
    fn the_comment_above_a_define_is_the_macros_documentation() {
        let text = "/// Drop last n items.\n///\n/// @param[out] v the vector.\n#define kv_drop(v, n) ((v).size -= (n))\n";
        let comment = file::view::doc_comment_before(text, 60)
            .expect("the comment is directly above the directive");
        assert!(comment.contains("Drop last n items."), "{comment}");
        assert!(comment.contains("@param[out] v the vector."), "{comment}");

        let separated = "/// Not this one.\n\n#define kv_drop(v, n) ((v).size -= (n))\n";
        assert!(
            file::view::doc_comment_before(separated, 20).is_none(),
            "a blank line between the comment and the directive ends the attachment"
        );
    }
    /// **A position-dependent standard macro says what it is**, because it has no value to show.
    ///
    /// `__cplusplus` had a card ("predefined by the compiler … as `202302L`") and `__LINE__` had none: the valued
    /// table is the standard's own, and these five are not in it. Measured with `inspect hover` on
    /// `int f() { return __LINE__; }`.
    #[test]
    fn a_position_dependent_standard_macro_explains_itself() {
        for (word, expected) in [
            ("__LINE__", "the line number of the line it stands on"),
            ("__FILE__", "the name of the file it stands in"),
            ("__DATE__", "the date this translation unit was compiled"),
            ("__TIME__", "the time this translation unit was compiled"),
            ("__COUNTER__", "a number one higher each time it is written"),
        ] {
            assert_eq!(
                a_standard_macro_meaning(word),
                Some(expected),
                "`{word}` is explained rather than left as a bare `predefined`"
            );
        }
        assert_eq!(
            a_standard_macro_meaning("__cplusplus"),
            None,
            "the valued one is not here"
        );
        assert_eq!(
            a_standard_macro_meaning("Widget"),
            None,
            "and neither is an ordinary name"
        );
    }

    /// **An enumerator's value, counted the way a compiler counts it.**
    ///
    /// Reported from an editor: hovering `OPR_MUL` in an `enum class BinOpr { OPR_ADD = 1, OPR_MUL, … }` showed
    /// nothing, and the report asked for the number beside it. The number is not in the fact — it is a function of the
    /// enumerators written before it — so this reads the sequence out of the file's own tree.
    #[test]
    fn an_enumerators_value_is_counted_from_the_ones_before_it() {
        let text = "enum class Kind { A = 1, B, C = 0x10, D, E = 100, F };\n";
        let tree = CppParser::parse(text, ParserConfig::default());
        let files = MemoryFiles::new().with_file("/p/a.cpp", text);
        let mut session = Session::with_config(
            "/p",
            SessionFiles::new(OpenDocuments::new(), files),
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.load("/p/a.cpp");
        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/a.cpp"))
            .expect("a view");
        let _ = tree;

        for (name, expected) in [
            ("A", 1),
            ("B", 2),
            ("C", 16),
            ("D", 17),
            ("E", 100),
            ("F", 101),
        ] {
            let offset = text.find(&format!(" {name}")).expect("the fixture") + 1;
            assert_eq!(
                enumerator_value(&view, offset),
                Some(expected),
                "`{name}` counts from the enumerators before it"
            );
        }

        // **A non-literal initialiser is not guessed at**: `1 << 4` is a value this layer does not evaluate, and the
        // answer is `None` rather than a number nobody computed.
        let shifted = "enum class S { A = 1 << 4, B };\n";
        let files = MemoryFiles::new().with_file("/p/s.cpp", shifted);
        let mut session = Session::with_config(
            "/p",
            SessionFiles::new(OpenDocuments::new(), files),
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.load("/p/s.cpp");
        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/s.cpp"))
            .expect("a view");
        let offset = shifted.find(" A").expect("the fixture") + 1;
        assert_eq!(enumerator_value(&view, offset), None);
    }

    /// **Hovering an imported module names its interface unit.** A module name is not a declaration, so the ordinary
    /// program hover returns nothing; without this card every `import math;` had no popup at all.
    #[test]
    fn an_import_names_its_module_interface() {
        let source = "import math;\n";
        let files = MemoryFiles::new().with_file("/p/a.cpp", source).with_file(
            "/p/math.cppm",
            "export module math;\nexport int answer();\n",
        );
        let mut session = Session::with_config(
            "/p",
            SessionFiles::new(OpenDocuments::new(), files),
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([
            std::path::PathBuf::from("/p/a.cpp"),
            std::path::PathBuf::from("/p/math.cppm"),
        ]);
        session.load("/p/a.cpp");
        session.index_everything();
        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/a.cpp"))
            .expect("a view");
        let at = source.find("math").expect("the module name");
        let card = module_import_hover(&session, &view, file::coordinates::ReadingOffset::new(at))
            .expect("the import names its interface");
        let HoverContents::Markup(markup) = card.contents else {
            panic!("the module card is markdown");
        };
        assert!(markup.value.contains("math"), "{}", markup.value);
        assert!(markup.value.contains("math.cppm"), "{}", markup.value);
    }

    /// **A module declaration's hover is the module, not a declaration lookup.** `export module
    /// geometry:shapes;` declares no C++ name the program query can reach; the card names the module, its unit
    /// kind and its file, and attaches the comment above the declaration as its documentation.
    #[test]
    fn a_module_declaration_shows_the_comment_above_it() {
        let source = "\
// Geometry shapes: the rectangle this partition exports.
export module geometry:shapes;
";
        let files = MemoryFiles::new().with_file("/p/geometry_shapes.cppm", source);
        let mut session = Session::with_config(
            "/p",
            SessionFiles::new(OpenDocuments::new(), files),
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([std::path::PathBuf::from("/p/geometry_shapes.cppm")]);
        session.load("/p/geometry_shapes.cppm");
        session.index_everything();
        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/geometry_shapes.cppm"))
            .expect("a view");
        let in_the_file = source.find("geometry:shapes").expect("the module name");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(in_the_file))
            .expect("the declaration is in the rendering");
        let card = module_declaration_hover(&view, at).expect("the declaration names its module");
        let HoverContents::Markup(markup) = card.contents else {
            panic!("the module card is markdown");
        };
        assert!(markup.value.contains("geometry:shapes"), "{}", markup.value);
        assert!(
            markup.value.contains("interface partition"),
            "{}",
            markup.value
        );
        assert!(
            markup.value.contains("Geometry shapes: the rectangle"),
            "{}",
            markup.value
        );
        assert!(
            markup.value.contains("geometry_shapes.cppm"),
            "{}",
            markup.value
        );
    }

    /// **A partition import's hover reads the rendering's colon.** The name node is `area`; its `:` is one byte
    /// before the range, and taking that byte from the file's own text instead of the rendering missed it whenever
    /// a comment stood above the import — the card said `area` with no interface unit, for an import the jump itself
    /// resolved to `geometry_area.cppm`.
    #[test]
    fn a_partition_import_names_its_module_interface() {
        let source =
            "// a comment the rendering drops\n\nexport module geometry;\nexport import :area;\n";
        let files = MemoryFiles::new()
            .with_file("/p/geometry.cppm", source)
            .with_file(
                "/p/geometry_area.cppm",
                "export module geometry:area;\nexport double rect_area();\n",
            );
        let mut session = Session::with_config(
            "/p",
            SessionFiles::new(OpenDocuments::new(), files),
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([
            std::path::PathBuf::from("/p/geometry.cppm"),
            std::path::PathBuf::from("/p/geometry_area.cppm"),
        ]);
        session.load("/p/geometry.cppm");
        session.index_everything();
        let view = session
            .view_of_the_rendering_now(std::path::Path::new("/p/geometry.cppm"))
            .expect("a view");
        let in_the_file = source.find("area").expect("the partition name");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(in_the_file))
            .expect("the import is in the rendering");
        let card =
            module_import_hover(&session, &view, at).expect("the partition names its interface");
        let HoverContents::Markup(markup) = card.contents else {
            panic!("the module card is markdown");
        };
        assert!(markup.value.contains("geometry:area"), "{}", markup.value);
        assert!(
            markup.value.contains("geometry_area.cppm"),
            "{}",
            markup.value
        );
    }

    /// **A return type read as a macro's name is corrected from the names that are not macros.**
    ///
    /// The shape is `wincon.h`'s: `WINBASEAPI WINBOOL WINAPI SetConsoleOutputCP(UINT)`, where the two macro names
    /// are defined by a *different* header (the includer's), so the file's own text cannot expand them. The grammar
    /// takes the last name of the specifier sequence — the rule that fixes `_NODISCARD _CONSTEXPR20 reference
    /// back()` — which is `WINAPI`, and the card said "a function returning `WINAPI`" (reported from an editor).
    /// The index knows both names are macros, so the type left after dropping them is `WINBOOL`.
    #[test]
    fn a_return_type_that_is_a_macros_name_is_read_without_the_macros() {
        let definition = "#define WINBASEAPI __declspec(dllimport)\n#define WINAPI __attribute__((__stdcall__))\n";
        let declaration = "#include \"defs.h\"\nWINBASEAPI WINBOOL WINAPI SetConsoleOutputCP(UINT wCodePageID);\n";
        let files = MemoryFiles::new()
            .with_file("/p/defs.h", definition)
            .with_file("/p/wincon.h", declaration)
            .with_file("/p/main.cpp", "#include \"wincon.h\"\n");
        let mut session = Session::with_config(
            "/p",
            SessionFiles::new(OpenDocuments::new(), files),
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([std::path::PathBuf::from("/p/main.cpp")]);
        session.load("/p/wincon.h");
        session.index_everything();
        while session.pending_work() > 0 {
            session.advance(64);
        }

        let summary = session
            .index()
            .summary(std::path::Path::new("/p/wincon.h"))
            .expect("the summary");
        let fact = summary
            .declarations
            .iter()
            .find(|declaration| &*declaration.name == "SetConsoleOutputCP")
            .expect("the declaration")
            .clone();
        let written_returns = session
            .index()
            .returns_spelling_of(&fact)
            .map(|spelled| spelled.to_string());
        let corrected = the_type_the_macros_leave(
            &session,
            std::path::Path::new("/p/wincon.h"),
            &fact,
            written_returns.as_deref().unwrap_or_default(),
        );
        assert_eq!(
            corrected.as_deref(),
            Some("WINBOOL"),
            "the two macro names drop out and the type that is left is `WINBOOL` (the fact said {written_returns:?})"
        );

        // **And a name that is not a macro is left alone.** `std::size_t` has no definers, so the card keeps the
        // fact's spelling rather than reconstructing anything. The fixture is a display copy, which has no arena, so
        // its return type is the computed value — exactly the shape `set_the_written_returns` produces.
        let other = DeclFact {
            returns: DeclaredType::Computed(std::sync::Arc::new(sema::types::parse_type_spelling(
                "std::size_t",
            ))),
            ..fact.clone()
        };
        assert_eq!(
            the_type_the_macros_leave(
                &session,
                std::path::Path::new("/p/wincon.h"),
                &other,
                "std::size_t"
            ),
            None
        );
    }
    /// **中文表和英文表用的是同一组 key。**
    ///
    /// 一张译文表最容易出的错不是翻译错，而是 key 拼错或漏了 —— 那样 rust-i18n 会安静地回落成英文，看起来像
    /// "翻译没生效"。所以这条测试比较两张表在 `keyword` 和 `command` 两节里的 key。
    ///
    /// **It reads the two files and does not switch the process-wide locale.** An earlier version called
    /// `rust_i18n::set_locale("zh-CN")` and back, which raced every other test in this binary that renders a
    /// translated name: `a_documented_function_is_rendered_as_blocks` renders `@note`, and while the locale was
    /// Chinese it saw `注意`. The tables are the files; comparing them needs no global.
    #[test]
    fn the_chinese_table_has_the_same_keys_as_english() {
        let english = include_str!("../../../locales/en.yml");
        let chinese = include_str!("../../../locales/zh-CN.yml");

        /// `keyword.constexpr`-style keys, from the two sections both tables share.
        fn keys(text: &str) -> Vec<String> {
            let mut section = String::new();
            let mut keys = Vec::new();
            for line in text.lines() {
                let trimmed = line.trim_end();
                if trimmed.is_empty() || trimmed.trim_start().starts_with('#') {
                    continue;
                }
                if !trimmed.starts_with(' ') {
                    section = trimmed.strip_suffix(':').unwrap_or_default().to_string();
                    continue;
                }
                if !matches!(section.as_str(), "keyword" | "command") {
                    continue;
                }
                if let Some((name, _)) = trimmed.trim_start().split_once(": ") {
                    keys.push(format!("{section}.{}", name.trim()));
                }
            }
            keys.sort();
            keys
        }

        /// The value a key is given, without its YAML quotes.
        fn value_of(text: &str, key: &str) -> Option<String> {
            let (section, name) = key.split_once('.')?;
            let mut in_section = false;
            for line in text.lines() {
                let trimmed = line.trim_end();
                if trimmed.is_empty() || trimmed.trim_start().starts_with('#') {
                    continue;
                }
                if !trimmed.starts_with(' ') {
                    in_section = trimmed.strip_suffix(':') == Some(section);
                    continue;
                }
                if in_section
                    && let Some((written, value)) = trimmed.trim_start().split_once(": ")
                    && written.trim() == name
                {
                    return Some(value.trim().trim_matches('"').to_string());
                }
            }
            None
        }

        let english_keys = keys(english);
        assert!(
            english_keys.contains(&"keyword.constexpr".to_string())
                && english_keys.contains(&"command.param".to_string()),
            "the extractor finds the sampled keys: {} key(s)",
            english_keys.len()
        );
        assert_eq!(
            english_keys,
            keys(chinese),
            "the two tables must name the same keys, or a missing one falls back to English silently"
        );

        for key in ["keyword.constexpr", "command.param"] {
            let english = value_of(english, key).expect("the key is in the English table");
            let chinese = value_of(chinese, key).expect("the key is in the Chinese table");
            assert_ne!(english, chinese, "`{key}` has a translation");
            assert!(
                chinese.contains("**`") || chinese.contains("**"),
                "the Chinese value is vocabulary, not a key: {chinese:?}"
            );
        }
    }

    /// **The two vocabularies answer, and the file they live in is the one that was embedded.**
    ///
    /// `rust-i18n` answers a missing key with the key itself, so "the popup says `keyword.constexpr`" and "the popup
    /// is empty" are the two failure modes this test is written to catch. Both tables are read from
    /// `locales/en.yml` at build time — the point of the whole arrangement is that the text is *data*, so a test
    /// that only called `t!` directly would not prove the file was found.
    #[test]
    fn a_keyword_and_a_doc_command_explain_themselves() {
        let tree = CppParser::parse("constexpr int f(int value);\n", ParserConfig::default());
        let root = tree.get_red_root();
        let token = root
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .find(|token| token.text() == "constexpr")
            .expect("the fixture writes it");

        let keyword =
            vocabulary::keyword_hover(&token).expect("`constexpr` is in the keyword table");
        assert!(
            keyword.contains("constexpr"),
            "the popup names the word it is about: {keyword}"
        );
        assert!(
            !keyword.starts_with("keyword."),
            "and it is text, not the key that was not found: {keyword}"
        );

        let command = vocabulary::command_hover("param").expect("`@param` is in the command table");
        assert!(command.contains("@param"), "{command}");

        // **A command is a word in a comment**, and only in a *documentation* comment.
        let text = "/// @param value the value\n// @param not documentation\nint f(int value);\n";
        let at = text.find("@param").expect("the fixture") + 3;
        assert_eq!(
            doc_command_at(text, at).as_deref(),
            Some("param"),
            "a cursor inside `@param` in a `///` line"
        );
        let end = text.find("@param").expect("the fixture") + "@param".len();
        assert_eq!(
            doc_command_at(text, end).as_deref(),
            Some("param"),
            "and a cursor just past it, which is where a keystroke leaves it"
        );

        // `rfind`, because `//` occurs inside the `///` line as well — a `find` would land there and pass for the
        // wrong reason.
        let plain = text.rfind("// @param").expect("the fixture") + "// @param".len();
        assert_eq!(
            doc_command_at(text, plain),
            None,
            "a `//` comment is prose with an `@` in it"
        );
    }
    #[test]
    fn a_fence_cannot_be_closed_by_the_declaration_it_quotes() {
        // A declaration holding a raw string with three backticks in it: the block has to be fenced with more.
        let block = code_block("const char* s = R\"(```)\";");
        assert!(block.starts_with("````cpp\n"));
        assert!(block.ends_with("````\n"));
    }

    /// An expression quoted in a line of markdown: one line, and bounded.
    ///
    /// Both halves matter in a popup: a newline inside a single pair of backticks ends the markdown *span*, so the
    /// rest of the answer would be rendered as prose, and an unbounded quote would push the declaration itself out
    /// of the popup the reader opened.
    #[test]
    fn an_expression_is_collapsed_to_one_bounded_line() {
        assert_eq!(inline("scale(1,\n     2)"), "scale(1, 2)");
        assert_eq!(inline("  spaced   out  "), "spaced out");

        let long = "a".repeat(MAX_INLINE_CHARS + 20);
        let shown = inline(&long);
        assert_eq!(shown.chars().count(), MAX_INLINE_CHARS);
        assert!(shown.ends_with('…'), "the cut is visible: {shown}");

        // Exactly at the bound nothing is cut: an elision of nothing would be a lie.
        let exact = "b".repeat(MAX_INLINE_CHARS);
        assert_eq!(inline(&exact), exact);
    }

    #[test]
    fn nothing_is_shown_for_an_empty_declaration() {
        assert_eq!(code_block(""), "");
    }
}
/// **The documentation above a declaration an index fact names** — with the coordinate seam crossed.
///
/// Two coordinate systems meet here and only one of them is obvious. A `DeclFact` comes from the index, and the index
/// is built from a file's **cooked reading** — the program a compiler sees, with comments removed. So
/// `fact.range.start_offset` is an offset in the *rendering*, while the comment it documents is in the text the
/// **reader wrote**, and the two differ by exactly what the cook deleted. `Session::documentation` parses the written
/// text and looks the offset up there, so it has to be given a file offset: the signature path crosses that seam
/// (see `Session::signatures_at`, which says the same thing about `declared_at`), and this path did not — the
/// documented declaration's hover carried no comment at all, on a file whose comment sits right above it.
fn documentation_of_a_fact(
    session: &Session<DiskFiles>,
    view: &FileView,
    file: &std::path::Path,
    offset: usize,
) -> Option<String> {
    // **The offset is the file's**, because the view the caller holds is the file's own text — `hover` answers from
    // `view_of_the_file` now (see the note at its call). This used to ask `session.view(file)` for the rendering and map
    // the offset through `file_offset_of`, and that was the *only* place a hover queued a cook: on a file whose
    // rendering had been evicted the documentation disappeared, and the next hover paid for the render.
    documentation_markdown(session, view, file, offset)
}

/// **An enumerator's documentation, including Doxygen's trailing `///<` form.**
///
/// The parser's `documentation_of` deliberately attaches only leading comments: a trailing comment is a sibling
/// after the declaration it documents. Enumerators are where that spelling is common, so read the two positions
/// from the written stream (never the rendering, which has no comments). A leading comment still uses the same
/// text reader as a macro definition; a trailing one is accepted only for an actual comment token on the
/// enumerator's own line, after its name.
fn documentation_of_an_enumerator(
    session: &Session<DiskFiles>,
    file: &std::path::Path,
    name_end: usize,
) -> Option<String> {
    let written = session.written_file(file)?;
    let source = written.tokens.source.as_ref();
    // `doc_comment_before` discards the offset's own line; pass the name's end so a name at column 0 still leaves
    // that line in the prefix, and the comment line directly above it is read.
    let leading = file::view::doc_comment_before(source, name_end)
        .and_then(|comment| documentation_text_from_the_lines(&comment));
    let line_end = source[name_end..]
        .find('\n')
        .map_or(source.len(), |at| name_end + at);
    let trailing = written
        .tokens
        .tokens
        .iter()
        .filter(|token| {
            token.range.start_offset >= name_end
                && token.range.start_offset < line_end
                && matches!(
                    token.kind,
                    CppTokenKind::LineComment | CppTokenKind::BlockComment
                )
        })
        .find_map(|token| {
            source
                .get(token.range.start_offset..token.range.end_offset())
                .and_then(trailing_documentation_text)
        });
    match (leading, trailing) {
        (Some(leading), Some(trailing)) => Some(format!("{leading}\n\n{trailing}")),
        (leading, trailing) => leading.or(trailing),
    }
}

/// A trailing Doxygen comment (`///< …`, `//!< …`, `/**< … */`) as markdown; ordinary trailing comments are not
/// documentation and get no popup text.
fn trailing_documentation_text(comment: &str) -> Option<String> {
    let trimmed = comment.trim();
    let text = if let Some(rest) = trimmed
        .strip_prefix("///<")
        .or_else(|| trimmed.strip_prefix("//!<"))
    {
        rest.trim()
    } else {
        let rest = trimmed
            .strip_prefix("/**<")
            .or_else(|| trimmed.strip_prefix("/*!<"))?;
        rest.trim_end().strip_suffix("*/")?.trim()
    };
    (!text.is_empty()).then(|| render_documentation(text))
}

/// **The comment a project writes above a function, rendered as the popup shows it.**
///
/// The fixture is the shape from the screenshot that started this: a `@brief` and two `@param`s, one of them
/// running onto a second line as real code does. Before this, markdown joined every line and the popup read as one
/// paragraph with the tags still in it.
#[test]
fn a_documented_function_is_rendered_as_blocks() {
    let rendered = render_documentation(
        "@brief Prints a message with a preceding newline.\n\
             @param message The message to print after a newline.\n\
             @param count The number of times to print the message\n\
             after a newline.\n\
             @return whether anything was written\n\
             @note the stream is flushed",
    );

    assert_eq!(
        rendered,
        "Prints a message with a preceding newline.\n\n\
             - **`message`** — The message to print after a newline.\n\
             - **`count`** — The number of times to print the message after a newline.\n\
             - **Returns** — whether anything was written\n\
             - **Note** — the stream is flushed",
        "brief is prose, the commands are one list, and a continuation line belongs to its item"
    );
}

/// **A command this crate does not know is kept as written**, and `\brief` is the same command as `@brief`.
///
/// The alternative — dropping what a table does not name — silently removes an author's structure, which is a
/// worse popup than the run-on paragraph this renderer replaced.
#[test]
fn an_unknown_command_stays_in_the_text() {
    let rendered = render_documentation(
        "\\brief One line.\n@precondition the file is open\n@param[in] p a pointer",
    );
    assert!(rendered.contains("One line."), "{rendered}");
    assert!(
        !rendered.contains("@brief") && !rendered.contains("\\brief"),
        "a command this table knows is not shown as a tag: {rendered}"
    );
    assert!(
        rendered.contains("@precondition the file is open"),
        "an unknown one is kept, tag and text together: {rendered}"
    );
    assert!(
        rendered.contains("- **`p`** (in) — a pointer"),
        "and a parameter's direction is kept beside its name: {rendered}"
    );
}

/// **`@c` and `@p` are the word they annotate**, not a tag the reader has to decode.
///
/// `stringfwd.h` documents `std::string` with `/// A string of @c char`; the card showed the tag. Both spellings of a
/// Doxygen command are accepted, and only the one word after the tag is set as code — the sentence continues normally.
#[test]
fn a_c_command_is_the_word_it_names() {
    let rendered = render_documentation(
        "A string of @c char, and of \\c wchar_t.\n@note Use @p string instead.",
    );
    assert!(
        rendered.contains("A string of `char`, and of `wchar_t`."),
        "the word is code and the sentence continues: {rendered}"
    );
    assert!(
        rendered.contains("Use `string` instead."),
        "`@p` is the same rendering: {rendered}"
    );
    assert!(
        !rendered.contains("@c") && !rendered.contains("\\c") && !rendered.contains("@p"),
        "no tag survives: {rendered}"
    );
}

///
/// **The offset a `::` points at** — the segment after the operator, or the same offset when the cursor is elsewhere.
///
/// A hover is about a *name*, and a name is an identifier; `std::meta::f` has three of them and two operators between
/// them. Without this, a cursor on an operator found no name at all and fell through to "the type of the expression
/// around it", which for a call is the return type — a card about the function that never mentions the function (see
/// the caller).
fn past_a_scope_operator(
    root: &CppSyntaxNode,
    offset: file::coordinates::ReadingOffset,
) -> file::coordinates::ReadingOffset {
    let Some(operator) = token_at(root, offset.get()) else {
        return offset;
    };
    if CppTokenKind::from(operator.kind()) != CppTokenKind::Scope {
        return offset;
    }
    let mut token = operator.next_token();
    while let Some(next) = token {
        if !is_trivia(CppTokenKind::from(next.kind())) {
            return file::coordinates::ReadingOffset::new(usize::from(next.text_range().start()));
        }
        token = next.next_token();
    }
    offset
}
/// **A cursor on `::` asks about the segment it introduces**, not about the expression around it.
#[test]
fn a_scope_operator_points_at_the_segment_it_introduces() {
    let source = "void f() { std::meta::eval(); }\n";
    let parsed = CppParser::parse(source, ParserConfig::default());
    assert_eq!(parsed.get_errors(), [], "the fixture parses");
    let root = parsed.get_red_root();
    let at = |needle: &str| {
        file::coordinates::ReadingOffset::new(source.find(needle).expect("the fixture writes it"))
    };

    // The first `::` introduces `meta`, the second `eval`.
    let meta = past_a_scope_operator(&root, at("::meta"));
    assert_eq!(
        &source[meta.get()..meta.get() + 4],
        "meta",
        "the operator before `meta` points at `meta`"
    );
    let eval = past_a_scope_operator(&root, at("::eval"));
    assert_eq!(
        &source[eval.get()..eval.get() + 4],
        "eval",
        "the operator before `eval` points at `eval`"
    );

    // Everything else is left where it was, including the name itself.
    let name = at("std");
    assert_eq!(past_a_scope_operator(&root, name).get(), name.get());
    let inside = at("eval");
    assert_eq!(past_a_scope_operator(&root, inside).get(), inside.get());
}

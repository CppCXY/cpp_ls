//! # `textDocument/inlayHint` — the parameter names an editor draws inside the code
//!
//! ```text
//! scale(3, 0.5)        what the file says
//! scale(count: 3, factor: 0.5)   what the reader sees, with two hints drawn between the tokens
//! ```
//!
//! A hint is text the editor *draws*, not text in the file, and that is what makes the bar for one high: it sits
//! in the middle of the line the user is reading, and nothing distinguishes a wrong hint from the code around it.
//! So the analysis answers with names it read off the callee's own declaration ([`Session::inlay_hints`]), and this
//! layer renders them — `count:` with a space after it — and refuses to invent anything the analysis did not say.
//!
//! # Types too, since the analysis grew one
//!
//! ```text
//! auto n = count();        auto n: int = count();
//! for (auto& item : v)      for (auto& item: std::string& : v)
//! auto [a, b] = pair;       auto [a: int, b: double] = pair
//! auto f() { return 1; }    auto f() -> int { return 1; }
//! ```
//!
//! The first version of this handler refused them, and it was right to at the time: nothing deduced `auto`, and a
//! `std::vector<int>` was not an instantiated type. Both are answered now (`Session::type_hints`, which asks the same
//! reader the hover does), so the refusal became a gap. What is still refused is a **lambda parameter**'s type (needs the
//! call sites) and a **lambda's deduced return** (its type is unnamed and the deduction starts from a binding) — see
//! `docs/worklog.md`.
//!
//! # Offsets in, positions out
//!
//! The analysis answers in **byte offsets**, like every other query, and the protocol asks in lines and columns.
//! The conversion is the VFS's line index — the same one every position in this server comes from — and it happens
//! here, at the edge, where the wire format lives.
//!
//! The requested range arrives the same way and is converted in the other direction. It is the client's *visible*
//! area rather than a promise: a range whose end is past the end of the file is ordinary (the viewport can extend
//! past the last line), so the ends are clamped rather than refused, and a start past the end simply selects no
//! calls.

use cpp_code_analysis::file;
use cpp_code_analysis::{FileView, ParameterHint, VfsFile};
use cpp_parser::SourceRange;
use lsp_types::{
    ClientCapabilities, InlayHint, InlayHintKind, InlayHintLabel, InlayHintParams,
    InlayHintServerCapabilities, OneOf, ServerCapabilities,
};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_query};
use crate::util::{offset_at_position, position_in_file, uri_to_file_path};

pub async fn on_inlay_hint(
    context: ServerContextSnapshot,
    params: InlayHintParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Vec<InlayHint>> {
    let uri = params.text_document.uri;
    let requested = params.range;

    // **The readiness policy for a hint is "provisional, then refresh".** Hints carry no incomplete flag, so this
    // request does not wait: it answers from the current index, and the pump sends `workspace/inlayHint/refresh` after
    // a drain. The writer owns the file's text and summary (`didOpen`, the update queue); a request never takes the
    // write lock, catches a file up or cooks one.
    //
    // The old `settle` wait was removed for that reason, and the empty block that replaced it is gone too: it claimed
    // to prepare the file while doing nothing. A hint whose callee is not read yet is **skipped**, not wrong.
    let _ = &uri;

    snapshot_query(context.analysis(), cancel_token, move |session| {
        let path = uri_to_file_path(&uri)?;
        // **The file's own tokens, deliberately, and this is not the fallback it looks like.**
        //
        // The analysis does not need this file's macros to name a call's parameters: the names come from the
        // *callee's* declaration, which is in another file and unaffected by anything typed here. Measured on a
        // 31-line file with four `#include`s: the same question yields **4 hints on either reading**, so asking for
        // the rendering would buy nothing and cost a render plus a parse of the file at every keystroke.
        //
        // It also keeps the two coordinate systems apart by construction. A hint's offset comes back in *this*
        // view's coordinates and is placed with the file's line index — which is the same thing exactly when the
        // view is the file's own tokens. Asking for a rendering here would silently move every hint by however many
        // lines the directives had taken out, which is the mistake the hover handler had.
        let view = session.view_of_the_file(&path)?;
        let held = session.files().held(&view.path)?;

        // **Answered from what is known, rather than withheld until everything is.**
        //
        // This used to return `None` while any file was queued, on the reasoning that a callee in a file nobody has
        // read yet resolves to nothing. That reasoning is right about the *cause* and wrong about the *remedy*: an
        // unresolved callee is **skipped** by `parameter_hints`, so an index still filling gives fewer hints and
        // never a wrong one — the same trade [`Session::classified_names`] makes in its own words.
        //
        // Withholding instead made the feature disappear. An edit re-queues the file, and the client asks for hints
        // immediately afterwards: measured, the queue is non-empty for **~48 ms** after a keystroke, and a person
        // typing is inside that window at every stroke. So the hints vanished exactly while they were being written
        // — which is what the report said, in those words. What makes the incomplete answer repairable is the
        // refresh the pump sends when the queue drains, not a refusal here.
        let visible = visible_range(&view, requested)?;
        // **The project's hint switches are read once per request.** A category that is off costs no query at all;
        // the type walk is skipped when every type category is off, and each answer is filtered before placement.
        let inlay = session.project_config().config.inlay.clone();
        if !inlay.enabled() {
            return Some(Vec::new());
        }
        let max_length = inlay.max_length();

        // **The two heaviest calls in a request, timed apart.** A report of "inlay hints are slow" cannot say which
        // of them went to the index; this line does, and the view's own parse above is the third number.
        let mut hints = if inlay.parameter_names() {
            session.inlay_hints(&view, visible)
        } else {
            Vec::new()
        };
        let mut types = if inlay.types() || inlay.template_arguments() || inlay.enum_values() {
            session.type_hints(&view, visible)
        } else {
            Vec::new()
        };
        hints.retain_mut(|hint| clip_label(&mut hint.name, max_length));
        types.retain_mut(|hint| {
            let wanted = match hint.kind {
                cpp_code_analysis::TypeHintKind::TemplateArgument => inlay.template_arguments(),
                cpp_code_analysis::TypeHintKind::EnumValue => inlay.enum_values(),
                _ => inlay.types(),
            };
            wanted && clip_label(&mut hint.label, max_length)
        });

        Some(
            hints
                .into_iter()
                .filter_map(|hint| inlay_hint_of(held, hint))
                .chain(
                    types
                        .into_iter()
                        .filter_map(|hint| type_hint_of(held, hint)),
                )
                .collect(),
        )
    })
    .await
}

/// **Shorten a rendered label without splitting a character.** `max_length` is the project's preference; zero means
/// no limit. The ellipsis is part of the limit, so a label of `n` bytes becomes at most `n` characters.
fn clip_label(label: &mut String, max_length: usize) -> bool {
    if max_length == 0 || label.chars().count() <= max_length {
        return true;
    }
    let keep = max_length.saturating_sub(1);
    *label = label.chars().take(keep).collect::<String>() + "…";
    true
}

/// The client's visible range, as offsets in this file.
///
/// Clamped rather than refused at the ends: a viewport can extend past the last line, and a client that asked
/// about the end of a file is asking about whatever is there. An end that cannot be placed is the end of the file,
/// and a start that cannot be placed is the end of the file too — so nothing is selected, which is the true answer
/// for a range that begins past what the file holds.
fn visible_range(view: &FileView, range: lsp_types::Range) -> Option<SourceRange> {
    let len = view.source.len();
    let start =
        offset_at_position(view, range.start).unwrap_or(file::coordinates::ReadingOffset::new(len));
    let end =
        offset_at_position(view, range.end).unwrap_or(file::coordinates::ReadingOffset::new(len));

    (start <= end).then(|| SourceRange::new(start.get(), end.get() - start.get()))
}

/// One hint, as the protocol's position and label — or `None` when the position cannot be placed.
///
/// A function of its own rather than a closure in the handler, because the two decisions worth testing directly are
/// here: what the label says, and that a position the file cannot place produces **no** hint rather than one at a
/// guessed place. No tooltip is set: the analysis answers with a name and a position, and a tooltip saying
/// "parameter" would be a sentence with nothing in it.
pub fn inlay_hint_of(file: &VfsFile, hint: ParameterHint) -> Option<InlayHint> {
    let position = position_in_file(file, hint.offset)?;

    Some(InlayHint {
        position,
        // The colon is this layer's punctuation: the analysis says which parameter the argument lands in, and the
        // wire format decides how that is written.
        label: InlayHintLabel::String(format!("{}:", hint.name)),
        kind: Some(InlayHintKind::PARAMETER),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        // The hint is drawn *in front of* the argument, so the space belongs after it: `count: 3`.
        padding_right: Some(true),
        data: None,
    })
}

/// **One type hint**, as the protocol's position and label.
///
/// The punctuation differs by shape and that is deliberate: a variable's type goes where a type would be written
/// (`auto n: int`), while a deduced return goes where a trailing return type would (`auto f() -> int`). Both are drawn
/// with no padding on the left — the label carries its own space — and the editor's font makes them look like the code.
pub fn type_hint_of(file: &VfsFile, hint: cpp_code_analysis::TypeHint) -> Option<InlayHint> {
    let position = position_in_file(file, hint.offset)?;
    let label = match hint.kind {
        cpp_code_analysis::TypeHintKind::Auto
        | cpp_code_analysis::TypeHintKind::StructuredBinding
        | cpp_code_analysis::TypeHintKind::LambdaParameter => format!(": {}", hint.label),
        cpp_code_analysis::TypeHintKind::DeducedReturn => format!(" -> {}", hint.label),
        cpp_code_analysis::TypeHintKind::TemplateArgument => format!("<{}>", hint.label),
        // The label already carries `= 0`; one space is what separates it from the enumerator's name.
        cpp_code_analysis::TypeHintKind::EnumValue => format!(" {}", hint.label),
    };
    Some(InlayHint {
        position,
        label: InlayHintLabel::String(label),
        kind: Some(InlayHintKind::TYPE),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        padding_right: Some(true),
        data: None,
    })
}

/// Nothing is resolved lazily: every hint this server sends is complete, so the client is told there is no
/// `inlayHint/resolve` to call.
pub struct InlayHintCapabilities;

impl RegisterCapabilities for InlayHintCapabilities {
    fn register_capabilities(server_capabilities: &mut ServerCapabilities, _: &ClientCapabilities) {
        server_capabilities.inlay_hint_provider = Some(OneOf::Right(
            InlayHintServerCapabilities::Options(lsp_types::InlayHintOptions {
                resolve_provider: Some(false),
                ..Default::default()
            }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::inlay_hint_of;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, ParameterHint, Session, SessionFiles,
        WatchFilter,
    };

    /// A file held by a session, so that its line index is the one the VFS built — the same one every position in
    /// this server comes from.
    fn a_held_file(text: &str) -> (Session<MemoryFiles>, std::path::PathBuf) {
        let files = MemoryFiles::new().with_file("/p/a.cpp", text);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.load("/p/a.cpp");
        (session, std::path::PathBuf::from("/p/a.cpp"))
    }

    /// **A type hint is drawn where a type would be written** — `: int` after a name, ` -> int` after a parameter
    /// list — and a position the file cannot place produces nothing at all.
    #[test]
    fn a_type_hint_becomes_a_labelled_hint_where_a_type_would_be_written() {
        use super::type_hint_of;
        use cpp_code_analysis::{TypeHint, TypeHintKind};

        let text = "auto n = 1;\nauto f() { return 1; }\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let variable = type_hint_of(
            file,
            TypeHint {
                offset: text.find('n').expect("the fixture") + 1,
                label: "int".to_string(),
                kind: TypeHintKind::Auto,
            },
        )
        .expect("the offset is in the file");
        match &variable.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, ": int"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert_eq!(variable.kind, Some(lsp_types::InlayHintKind::TYPE));

        let returned = type_hint_of(
            file,
            TypeHint {
                offset: text.find("()").expect("the fixture") + 2,
                label: "int".to_string(),
                kind: TypeHintKind::DeducedReturn,
            },
        )
        .expect("the offset is in the file");
        match &returned.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, " -> int"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }

        assert!(
            type_hint_of(
                file,
                TypeHint {
                    offset: text.len() + 5,
                    label: "int".to_string(),
                    kind: TypeHintKind::Auto,
                },
            )
            .is_none(),
            "a position past the end of the file produces no hint"
        );
    }

    /// **The new categories are drawn as code, not as sentences.** A template-argument hint is written inside the
    /// call's `<…>`; an enumerator's value is written where an initializer would be.
    #[test]
    fn template_and_enum_hints_are_written_where_the_code_would_write_them() {
        use super::type_hint_of;
        use cpp_code_analysis::{TypeHint, TypeHintKind};

        let text = "make_pair(1, 2.0); enum E { A };
";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let template = type_hint_of(
            file,
            TypeHint {
                offset: text.find('(').expect("the fixture"),
                label: "T = int, U = double".to_string(),
                kind: TypeHintKind::TemplateArgument,
            },
        )
        .expect("the offset is in the file");
        match &template.label {
            lsp_types::InlayHintLabel::String(label) => {
                assert_eq!(label, "<T = int, U = double>")
            }
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }

        let value = type_hint_of(
            file,
            TypeHint {
                offset: text.find(';').expect("the fixture"),
                label: "= 0".to_string(),
                kind: TypeHintKind::EnumValue,
            },
        )
        .expect("the offset is in the file");
        match &value.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, " = 0"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
    }

    /// A label longer than the project's limit is shortened at a character boundary; zero means no limit.
    #[test]
    fn a_long_label_is_shortened_without_splitting_a_character() {
        use super::clip_label;

        let mut label = "const std::vector<std::string>&".to_string();
        assert!(clip_label(&mut label, 0));
        assert_eq!(label, "const std::vector<std::string>&");

        assert!(clip_label(&mut label, 12));
        assert_eq!(label, "const std::…");
        assert_eq!(label.chars().count(), 12);

        let mut short = "int".to_string();
        assert!(clip_label(&mut short, 8));
        assert_eq!(short, "int");
    }

    /// The label is the name and a colon, the kind is `Parameter`, and the padding is on the side the argument is
    /// on; a position the file cannot place produces nothing at all.
    #[test]
    fn a_parameter_hint_becomes_a_labelled_hint_at_the_argument() {
        let text = "int x = scale(3);\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let hint = inlay_hint_of(
            file,
            ParameterHint {
                offset: text.find('3').expect("the fixture"),
                name: "count".to_string(),
            },
        )
        .expect("the offset is in the file");

        assert_eq!(hint.position.line, 0);
        assert_eq!(hint.position.character, 14, "the hint sits on the argument");
        match &hint.label {
            lsp_types::InlayHintLabel::String(text) => assert_eq!(text, "count:"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert_eq!(hint.kind, Some(lsp_types::InlayHintKind::PARAMETER));
        assert_eq!(
            hint.padding_right,
            Some(true),
            "the space goes after the colon"
        );

        // A hint past the end of the file is dropped rather than placed at the end: a name drawn in the wrong
        // place is worse than no name.
        assert!(
            inlay_hint_of(
                file,
                ParameterHint {
                    offset: text.len() + 10,
                    name: "count".to_string(),
                }
            )
            .is_none()
        );
    }
}

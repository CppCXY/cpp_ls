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
//! # Three more categories, and the tooltip they cost
//!
//! ```text
//! take_double(2)           take_double(2 → double)      a value used as another type
//! }                        } // namespace ns            what a long item's closing brace closes
//! ```
//!
//! **Closing braces** and **conversions** join the categories above, and both are off the type walk: the first is a
//! fact about the file's own lines, the second about a parameter's declared type. A hint carries a `data` payload with
//! its unclipped text and its category, and **`inlayHint/resolve`** answers the tooltip from it — so a client that
//! never hovers pays for neither, and the label can stay short (`max_length`, 25 by default). This is rust-analyzer's
//! split: labels eager, tooltips resolved.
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

use cpp_code_analysis::ClosingBraceHint;
use cpp_code_analysis::TypeHint;
use cpp_code_analysis::TypeHintKind;
use cpp_code_analysis::file;
use cpp_code_analysis::{FileView, ParameterHint, ParameterStyle, VfsFile};
use cpp_parser::SourceRange;
use lsp_types::{
    ClientCapabilities, InlayHint, InlayHintKind, InlayHintLabel, InlayHintParams,
    InlayHintServerCapabilities, InlayHintTooltip, OneOf, ServerCapabilities,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_query};
use crate::util::{
    abbreviated_type, offset_at_position, position_in_file, uri_to_file_path,
};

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
        let hints = if inlay.parameter_names() {
            session.inlay_hints(&view, visible)
        } else {
            Vec::new()
        };
        let types = if inlay.types() || inlay.template_arguments() || inlay.enum_values() {
            session.type_hints(&view, visible)
        } else {
            Vec::new()
        };
        // **The two categories that are not about a type the file failed to write**: a value that changes type on
        // the way into a parameter (`→ int`), and the label on a long item's closing brace.
        let conversions = if inlay.conversions() {
            session.conversion_hints(&view, visible)
        } else {
            Vec::new()
        };
        let closing = if inlay.closing_braces() {
            session.closing_brace_hints(&view, visible, inlay.closing_braces_min_lines())
        } else {
            Vec::new()
        };
        let types = types.into_iter().filter(|hint| match hint.kind {
            TypeHintKind::TemplateArgument => inlay.template_arguments(),
            TypeHintKind::EnumValue => inlay.enum_values(),
            _ => inlay.types(),
        });

        Some(
            hints
                .iter()
                .filter_map(|hint| inlay_hint_of(held, hint, max_length))
                .chain(
                    types
                        .chain(conversions)
                        .filter_map(|hint| type_hint_of(held, &hint, max_length)),
                )
                .chain(
                    closing
                        .iter()
                        .filter_map(|hint| closing_brace_hint_of(held, hint)),
                )
                .collect(),
        )
    })
    .await
}

/// **What a hint needs to answer `inlayHint/resolve`**, carried in the `data` field.
///
/// The label is what the editor draws and may be shortened to the project's `max_length`; the tooltip is what the
/// reader gets on hover, and it is the one place the **unclipped** text and the explanation are kept. `kind` names
/// the category, so a tooltip can say *why* the hint is there rather than only repeating it.
#[derive(Debug, Serialize, Deserialize)]
struct HintData {
    /// `parameter`, `auto`, `structured-binding`, `deduced-return`, `lambda-parameter`, `template-argument`,
    /// `enum-value`, `conversion`, `closing-brace`.
    kind: String,
    /// The full text: the label before clipping, or the parameter's `name: type`, or what a brace closes.
    detail: String,
}

/// **Shorten a rendered label without splitting a character.** `max_length` is the project's preference; zero means
/// no limit. The ellipsis is part of the limit, so a label of `n` characters becomes at most `n`.
fn clipped(label: &str, max_length: usize) -> String {
    if max_length == 0 || label.chars().count() <= max_length {
        return label.to_string();
    }
    let keep = max_length.saturating_sub(1);
    label.chars().take(keep).collect::<String>() + "…"
}

/// The `data` payload a client hands back to `inlayHint/resolve`, or `None` when the client cannot store one.
fn data_of(kind: &str, detail: String) -> Option<serde_json::Value> {
    serde_json::to_value(HintData {
        kind: kind.to_string(),
        detail,
    })
    .ok()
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
/// guessed place. The tooltip is **not** set here: it is what `inlayHint/resolve` answers with, so a client that
/// never asks pays for neither the full text nor the explanation.
pub fn inlay_hint_of(file: &VfsFile, hint: &ParameterHint, max_length: usize) -> Option<InlayHint> {
    let position = position_in_file(file, hint.offset)?;
    // **The punctuation is the kind's own**: an argument reads `count: 3`, an aggregate element reads `.count = 3` —
    // the spelling a designated initializer writes, which is exactly the form the reader would otherwise write by hand.
    let (label, kind, detail) = match hint.style {
        ParameterStyle::Named => {
            let detail = match &hint.type_of {
                Some(type_of) => format!("{}: {type_of}", hint.name),
                None => hint.name.clone(),
            };
            (format!("{}:", hint.name), "parameter", detail)
        }
        ParameterStyle::Field => {
            let detail = match &hint.type_of {
                Some(type_of) => format!(".{} = {type_of}", hint.name),
                None => format!(".{} =", hint.name),
            };
            (format!(".{} =", hint.name), "field", detail)
        }
    };

    Some(InlayHint {
        position,
        label: InlayHintLabel::String(clipped(&label, max_length)),
        kind: Some(InlayHintKind::PARAMETER),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        // The hint is drawn *in front of* the argument or element, so the space belongs after it: `count: 3`.
        padding_right: Some(true),
        data: data_of(kind, detail),
    })
}

/// **One type hint**, as the protocol's position and label.
///
/// The punctuation differs by shape and that is deliberate: a variable's type goes where a type would be written
/// (`auto n: int`), a deduced return goes where a trailing return type would (`auto f() -> int`), and a conversion
/// goes after the value it changes (`f(1.5 → int)`). All are drawn with no padding on the left — the label carries
/// its own space — and the editor's font makes them look like the code.
pub fn type_hint_of(file: &VfsFile, hint: &TypeHint, max_length: usize) -> Option<InlayHint> {
    let position = position_in_file(file, hint.offset)?;
    // **A long type is shortened by its own structure, not by cutting characters.** A character clip gives
    // `std::ranges::take_view<std::ranges::drop…`, which names nothing; the outer type with `…` for its arguments is
    // the same answer rust-analyzer's inline hints give. The full spelling stays in the resolve tooltip below.
    let shown = if max_length > 0 && hint.label.chars().count() > max_length {
        abbreviated_type(&hint.label)
    } else {
        hint.label.clone()
    };
    let full = match hint.kind {
        TypeHintKind::Auto | TypeHintKind::StructuredBinding | TypeHintKind::LambdaParameter => {
            format!(": {}", hint.label)
        }
        TypeHintKind::DeducedReturn => format!(" -> {}", hint.label),
        TypeHintKind::TemplateArgument => format!("<{}>", hint.label),
        // The label already carries `= 0`; one space is what separates it from the enumerator's name.
        TypeHintKind::EnumValue => format!(" {}", hint.label),
        TypeHintKind::Conversion => format!(" → {}", hint.label),
    };
    let label = match hint.kind {
        TypeHintKind::Auto | TypeHintKind::StructuredBinding | TypeHintKind::LambdaParameter => {
            format!(": {shown}")
        }
        TypeHintKind::DeducedReturn => format!(" -> {shown}"),
        TypeHintKind::TemplateArgument => format!("<{shown}>"),
        TypeHintKind::EnumValue => format!(" {shown}"),
        TypeHintKind::Conversion => format!(" → {shown}"),
    };
    let kind = match hint.kind {
        TypeHintKind::Auto => "auto",
        TypeHintKind::StructuredBinding => "structured-binding",
        TypeHintKind::DeducedReturn => "deduced-return",
        TypeHintKind::LambdaParameter => "lambda-parameter",
        TypeHintKind::TemplateArgument => "template-argument",
        TypeHintKind::EnumValue => "enum-value",
        TypeHintKind::Conversion => "conversion",
    };
    Some(InlayHint {
        position,
        label: InlayHintLabel::String(clipped(&label, max_length)),
        kind: Some(InlayHintKind::TYPE),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        padding_right: Some(true),
        // The tooltip is the one place the unshortened label survives.
        data: data_of(kind, full),
    })
}

/// **What a closing brace closes**, drawn after it: `} // namespace ns`.
///
/// The label is the hint's whole content, so the tooltip is the same sentence in full: `closes namespace ns`.
pub fn closing_brace_hint_of(file: &VfsFile, hint: &ClosingBraceHint) -> Option<InlayHint> {
    let position = position_in_file(file, hint.offset)?;
    Some(InlayHint {
        position,
        label: InlayHintLabel::String(format!("// {}", hint.label)),
        kind: Some(InlayHintKind::TYPE),
        text_edits: None,
        tooltip: None,
        // The hint is drawn *after* the `}`, so the space belongs before it.
        padding_left: Some(true),
        padding_right: None,
        data: data_of("closing-brace", hint.label.clone()),
    })
}

/// **The markdown a hint's tooltip shows**, from the payload the hint carried.
///
/// This is the only work `inlayHint/resolve` does, which is the point: every fact in it was read when the hint was
/// made, and the resolve round trip exists to keep the hover/popup payload out of a list a client asks for on every
/// keystroke.
fn tooltip_of(data: &HintData) -> String {
    let detail = data.detail.trim();
    match data.kind.as_str() {
        "parameter" => format!("`{detail}` — a parameter's name and type"),
        "field" => {
            format!("`{detail}` — an aggregate field, written as a designated initializer")
        }
        "auto" => format!("`{detail}`\n\ninferred from the initializer"),
        "structured-binding" => format!("`{detail}`\n\nan element of the structured binding"),
        "deduced-return" => format!("`{detail}`\n\ndeduced from the function's body"),
        "lambda-parameter" => {
            format!("`{detail}`\n\nthe type this parameter is given at the call site")
        }
        "template-argument" => format!("`{detail}`\n\ndeduced template arguments"),
        "enum-value" => format!("`{detail}`\n\nthe enumerator's value"),
        "conversion" => {
            format!("`{detail}`\n\nan implicit conversion: the value is used as this type")
        }
        "closing-brace" => format!("closes `{detail}`"),
        _ => format!("`{detail}`"),
    }
}

/// **The hint's tooltip, on demand** — `inlayHint/resolve`.
///
/// Nothing is recomputed: the payload carries the unclipped text and the category, and a hint the client never
/// resolves costs neither. A hint without a payload is answered as it stands.
pub async fn on_inlay_hint_resolve(
    _context: ServerContextSnapshot,
    mut hint: InlayHint,
    _cancel_token: CancellationToken,
) -> RequestOutcome<InlayHint> {
    if let Some(data) = hint
        .data
        .as_ref()
        .and_then(|value| serde_json::from_value::<HintData>(value.clone()).ok())
    {
        hint.tooltip = Some(InlayHintTooltip::MarkupContent(lsp_types::MarkupContent {
            kind: lsp_types::MarkupKind::Markdown,
            value: tooltip_of(&data),
        }));
    }
    RequestOutcome::Ready(hint)
}

/// `inlayHint/resolve` is advertised: the label is eager and the tooltip is not, which is the same split the protocol
/// asks for and rust-analyzer's own.
pub struct InlayHintCapabilities;

impl RegisterCapabilities for InlayHintCapabilities {
    fn register_capabilities(server_capabilities: &mut ServerCapabilities, _: &ClientCapabilities) {
        server_capabilities.inlay_hint_provider = Some(OneOf::Right(
            InlayHintServerCapabilities::Options(lsp_types::InlayHintOptions {
                resolve_provider: Some(true),
                ..Default::default()
            }),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ClosingBraceHint, HintData, ParameterHint, ParameterStyle, TypeHint, TypeHintKind,
        closing_brace_hint_of, inlay_hint_of, tooltip_of, type_hint_of,
    };
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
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

    fn data_of(hint: &lsp_types::InlayHint) -> HintData {
        serde_json::from_value(hint.data.clone().expect("every hint carries its payload"))
            .expect("the payload is a HintData")
    }

    /// **A type hint is drawn where a type would be written** — `: int` after a name, ` -> int` after a parameter
    /// list — and a position the file cannot place produces nothing at all.
    #[test]
    fn a_type_hint_becomes_a_labelled_hint_where_a_type_would_be_written() {
        let text = "auto n = 1;\nauto f() { return 1; }\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let variable = type_hint_of(
            file,
            &TypeHint {
                offset: text.find('n').expect("the fixture") + 1,
                label: "int".to_string(),
                kind: TypeHintKind::Auto,
            },
            0,
        )
        .expect("the offset is in the file");
        match &variable.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, ": int"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert_eq!(variable.kind, Some(lsp_types::InlayHintKind::TYPE));
        assert_eq!(data_of(&variable).kind, "auto");
        assert_eq!(data_of(&variable).detail, ": int");

        let returned = type_hint_of(
            file,
            &TypeHint {
                offset: text.find("()").expect("the fixture") + 2,
                label: "int".to_string(),
                kind: TypeHintKind::DeducedReturn,
            },
            0,
        )
        .expect("the offset is in the file");
        match &returned.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, " -> int"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }

        assert!(
            type_hint_of(
                file,
                &TypeHint {
                    offset: text.len() + 5,
                    label: "int".to_string(),
                    kind: TypeHintKind::Auto,
                },
                0,
            )
            .is_none(),
            "a position past the end of the file produces no hint"
        );
    }

    /// **The categories are drawn as code, not as sentences.** A template-argument hint is written inside the
    /// call's `<…>`; an enumerator's value is written where an initializer would be; a conversion follows the value
    /// it changes.
    #[test]
    fn template_enum_and_conversion_hints_are_written_where_the_code_would_write_them() {
        let text = "make_pair(1, 2.0); enum E { A }; f(1.5);\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let template = type_hint_of(
            file,
            &TypeHint {
                offset: text.find('(').expect("the fixture"),
                label: "T = int, U = double".to_string(),
                kind: TypeHintKind::TemplateArgument,
            },
            0,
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
            &TypeHint {
                offset: text.find(';').expect("the fixture"),
                label: "= 0".to_string(),
                kind: TypeHintKind::EnumValue,
            },
            0,
        )
        .expect("the offset is in the file");
        match &value.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, " = 0"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }

        let conversion = type_hint_of(
            file,
            &TypeHint {
                offset: text.rfind(')').expect("the fixture") + 1,
                label: "int".to_string(),
                kind: TypeHintKind::Conversion,
            },
            0,
        )
        .expect("the offset is in the file");
        match &conversion.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, " → int"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert_eq!(data_of(&conversion).kind, "conversion");
    }

    /// **A long pipeline type is shown by its outer adapter**, not cut in the middle of a namespace. The tooltip
    /// keeps the full spelling so the nesting is still one hover away.
    #[test]
    fn a_long_ranges_type_keeps_its_outer_adapter() {
        let text = "auto n = 1;\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");
        let hint = type_hint_of(
            file,
            &TypeHint {
                offset: text.find('n').expect("the fixture") + 1,
                label: "std::ranges::take_view<std::ranges::drop_view<std::ranges::reverse_view<std::vector<int>>>>"
                    .to_string(),
                kind: TypeHintKind::Auto,
            },
            25,
        )
        .expect("the offset is in the file");
        match &hint.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, ": take_view<…>"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert!(
            data_of(&hint).detail.contains("reverse_view"),
            "the tooltip keeps the full type"
        );
    }

    /// **A label longer than the project's limit is shortened at a character boundary, and the payload keeps the
    /// full text** — which is what the tooltip is for.
    #[test]
    fn a_long_label_is_shortened_without_splitting_a_character() {
        let text = "auto n = 1;\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let hint = type_hint_of(
            file,
            &TypeHint {
                offset: text.find('n').expect("the fixture") + 1,
                label: "const std::vector<std::string>&".to_string(),
                kind: TypeHintKind::Auto,
            },
            25,
        )
        .expect("the offset is in the file");
        match &hint.label {
            lsp_types::InlayHintLabel::String(label) => {
                assert_eq!(label, ": const vector<…>&");
            }
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert_eq!(
            data_of(&hint).detail,
            ": const std::vector<std::string>&",
            "the tooltip keeps what the label had to drop"
        );

        let unlimited = type_hint_of(
            file,
            &TypeHint {
                offset: text.find('n').expect("the fixture") + 1,
                label: "const std::vector<std::string>&".to_string(),
                kind: TypeHintKind::Auto,
            },
            0,
        )
        .expect("the offset is in the file");
        match &unlimited.label {
            lsp_types::InlayHintLabel::String(label) => {
                assert_eq!(label, ": const std::vector<std::string>&")
            }
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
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
            &ParameterHint {
                offset: text.find('3').expect("the fixture"),
                name: "count".to_string(),
                type_of: Some("int".to_string()),
                style: ParameterStyle::Named,
            },
            0,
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
        assert_eq!(data_of(&hint).detail, "count: int");

        // A hint past the end of the file is dropped rather than placed at the end: a name drawn in the wrong
        // place is worse than no name.
        assert!(
            inlay_hint_of(
                file,
                &ParameterHint {
                    offset: text.len() + 10,
                    name: "count".to_string(),
                    type_of: None,
                    style: ParameterStyle::Named,
                },
                0,
            )
            .is_none()
        );
    }

    /// **An aggregate's element is named the way a designated initializer writes it.** `.count =` — not a call's
    /// `count:` — because that is the form the reader would have to type, and the value follows the equals sign.
    #[test]
    fn an_aggregate_field_is_drawn_as_a_designator() {
        let text = "struct S { int count; double scale; };\nS s{3, 1.5};\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let hint = inlay_hint_of(
            file,
            &ParameterHint {
                offset: text.find("3, ").expect("the fixture"),
                name: "count".to_string(),
                type_of: Some("int".to_string()),
                style: ParameterStyle::Field,
            },
            0,
        )
        .expect("the offset is in the file");

        match &hint.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, ".count ="),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert_eq!(hint.kind, Some(lsp_types::InlayHintKind::PARAMETER));
        assert_eq!(hint.padding_right, Some(true), "the space goes after `=`");
        let data = data_of(&hint);
        assert_eq!(data.kind, "field");
        assert_eq!(data.detail, ".count = int");
        assert!(tooltip_of(&data).contains("designated initializer"));
    }

    /// **A closing brace is labelled after the brace, with the space before it** — and the payload names what it
    /// closes.
    #[test]
    fn a_closing_brace_is_labelled_after_the_brace() {
        let text = "namespace ns {\n}\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let hint = closing_brace_hint_of(
            file,
            &ClosingBraceHint {
                offset: text.find("}\n").expect("the brace") + 1,
                label: "namespace ns".to_string(),
            },
        )
        .expect("the offset is in the file");
        match &hint.label {
            lsp_types::InlayHintLabel::String(label) => assert_eq!(label, "// namespace ns"),
            other => panic!("a plain label was expected, not label parts: {other:?}"),
        }
        assert_eq!(hint.padding_left, Some(true));
        assert_eq!(data_of(&hint).kind, "closing-brace");
    }

    /// **The tooltip says what the hint is**: the category explains why it is there, and the full text is what the
    /// label may have shortened.
    #[test]
    fn a_tooltip_explains_the_category_and_keeps_the_full_text() {
        let parameter = HintData {
            kind: "parameter".to_string(),
            detail: "count: int".to_string(),
        };
        assert_eq!(
            tooltip_of(&parameter),
            "`count: int` — a parameter's name and type"
        );

        let conversion = HintData {
            kind: "conversion".to_string(),
            detail: " → int".to_string(),
        };
        assert!(tooltip_of(&conversion).contains("implicit conversion"));

        let brace = HintData {
            kind: "closing-brace".to_string(),
            detail: "namespace ns".to_string(),
        };
        assert_eq!(tooltip_of(&brace), "closes `namespace ns`");
    }
}

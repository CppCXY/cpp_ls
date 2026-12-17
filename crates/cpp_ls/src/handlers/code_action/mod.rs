//! # `textDocument/codeAction` — the fixes this server knows how to make
//!
//! A **framework of one provider per kind of fix**, rather than a match on the diagnostics a client
//! happened to send. The actions worth having are **request-driven** — a question about the cursor,
//! answered with an edit — and a diagnostic is one input to that question rather than its owner.
//!
//! ```text
//! FixContext    the cursor: the session, the view, the offset, and the client's range
//!   name_at_the_cursor   the identifier there, by the lexer's own reading
//!   resolves             does the name resolve here? (the index's answer, not a guess)
//!   after_the_includes   where a new `#include` goes
//!   insert_at            the one edit most fixes are: insert text at a position
//! providers     one function each, offered in the order below
//!   include_fix          `source.include` — the header that declares an unresolved name
//!   module_conversions   `#include` ↔ module/header-unit `import`
//!   module_scaffolding   create a module interface wrapper or an implementation unit
//! ```
//!
//! Adding a provider is one function and one line in the builder (`fixes_of_named_at`); nothing about the protocol,
//! the capability or the dispatch changes. That is the whole point of the shape.

use crate::handlers;
use crate::util;
use cpp_code_analysis::DeclKind;
use cpp_code_analysis::FileProvider;
use cpp_code_analysis::HeaderTarget;
use cpp_code_analysis::ImportTarget;
use cpp_code_analysis::IncludeForm;
use cpp_code_analysis::check;
use cpp_code_analysis::check::{FixData, FixEdit};
use cpp_code_analysis::file;
use cpp_code_analysis::include;
use cpp_code_analysis::module_name_occurrences;
use cpp_code_analysis::normalize_path;
use cpp_code_analysis::{FileView, Known, Session, VfsFile};
use cpp_parser::SourceRange;
use lsp_types::{
    ClientCapabilities, CodeAction, CodeActionKind, CodeActionOrCommand, CodeActionParams,
    CodeActionProviderCapability, CreateFile, CreateFileOptions, Diagnostic,
    DocumentChangeOperation, Position, Range, ResourceOp, ServerCapabilities, TextEdit, Uri,
    WorkspaceEdit,
};
use std::collections::HashSet;
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_query};
use crate::util::uri_to_file_path;

pub async fn on_code_action(
    context: ServerContextSnapshot,
    params: CodeActionParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Vec<CodeActionOrCommand>> {
    let uri = params.text_document.uri;
    let position = params.range.start;
    // **The names the client is asking about**, from the diagnostics it sent with the request. A `missing-include`
    // finding underlines the whole declaration while its name is one token inside it, so a lift-arrow pressed anywhere
    // in that range has to be told which name the finding meant.
    let wanted: Vec<String> = params
        .context
        .diagnostics
        .iter()
        .filter_map(named_by_a_diagnostic)
        .collect();
    // The diagnostics carry a **compact repair recipe**. This layer turns it into text from the current file and
    // then into positions; no check context is rebuilt and no tree is walked.
    let diagnostics = params.context.diagnostics;
    let only = params.context.only;

    snapshot_query(context.analysis(), cancel_token, move |session| {
        let path = uri_to_file_path(&uri)?;
        let written = session.tokens_of(&path)?;
        let held = session.files().held(&path)?;
        let in_the_file = util::file_offset_at_position_in_written(&written, position)?;
        let view = session.view(&path)?;
        let offset =
            view.reading_offset_of(file::coordinates::FileOffset::new(in_the_file.get()))?;

        let mut fixes = fixes_from_diagnostics(&diagnostics, held, &uri, only.as_deref());
        let mut requested = fixes_of_named_at(session, &view, offset, Some(in_the_file), &wanted);
        if let Some(kinds) = only.as_deref().filter(|kinds| !kinds.is_empty()) {
            requested.retain(|action| action_is_requested(action, kinds));
        }
        fixes.extend(requested);

        Some(
            fixes
                .into_iter()
                .map(CodeActionOrCommand::CodeAction)
                .collect(),
        )
    })
    .await
}

/// **Does a request-driven action have a kind the client asked for?** `refactor` accepts
/// `refactor.rewrite`, while `quickfix` does not accept a `refactor.*` action.
fn action_is_requested(action: &CodeAction, kinds: &[CodeActionKind]) -> bool {
    if kinds.is_empty() {
        return true;
    }
    let Some(kind) = action.kind.as_ref() else {
        return true;
    };
    let kind = kind.as_str();
    kinds.iter().any(|wanted| {
        let wanted = wanted.as_str();
        wanted.is_empty()
            || kind == wanted
            || kind
                .strip_prefix(wanted)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

/// **The quick fixes carried by the diagnostics the client sent**, plus one `source.fixAll` when there is more than
/// one of them.
///
/// `data` is the compact recipe the rule wrote while it had the evidence. The edit is generated here from the
/// current text and that recipe — no check context, no tree walk, no index.
fn fixes_from_diagnostics(
    diagnostics: &[Diagnostic],
    held: &VfsFile,
    uri: &Uri,
    only: Option<&[CodeActionKind]>,
) -> Vec<CodeAction> {
    let wants_quick_fix = only.is_none_or(|kinds| {
        kinds.is_empty()
            || kinds
                .iter()
                .any(|kind| kind.as_str().is_empty() || kind.as_str().starts_with("quickfix"))
    });
    let wants_fix_all = only.is_none_or(|kinds| {
        kinds.is_empty()
            || kinds
                .iter()
                .any(|kind| kind.as_str().is_empty() || kind.as_str().starts_with("source.fixAll"))
    });

    let mut actions = Vec::new();
    let mut all_edits: Vec<TextEdit> = Vec::new();
    let mut seen_actions: HashSet<String> = HashSet::new();
    let mut seen_edits: HashSet<String> = HashSet::new();
    let mut fix_count = 0usize;

    for diagnostic in diagnostics {
        let Some(data) = &diagnostic.data else {
            continue;
        };
        let Ok(data) = serde_json::from_value::<FixData>(data.clone()) else {
            continue;
        };
        // The client sends the diagnostic back; a `data` naming a different rule is not this finding's.
        let named_by_the_diagnostic = match &diagnostic.code {
            Some(lsp_types::NumberOrString::String(name)) => name == data.code().name(),
            _ => false,
        };
        if !named_by_the_diagnostic {
            continue;
        }
        let Some(fix) = check::fix(&held.text, &data) else {
            continue;
        };
        let Some(edits) = text_edits(held, &fix.edits) else {
            continue;
        };
        let key = format!(
            "{}\u{1f}{:?}",
            fix.title,
            edits
                .iter()
                .map(|edit| (edit.range.start, edit.range.end, &edit.new_text))
                .collect::<Vec<_>>()
        );
        if seen_actions.insert(key) {
            fix_count += 1;
            if wants_quick_fix {
                actions.push(CodeAction {
                    title: fix.title.clone(),
                    kind: Some(CodeActionKind::QUICKFIX),
                    diagnostics: Some(vec![diagnostic.clone()]),
                    edit: Some(workspace_edit(uri, edits.clone())),
                    command: None,
                    is_preferred: Some(fix.preferred),
                    disabled: None,
                    data: None,
                });
            }
        }
        for edit in edits {
            let key = format!(
                "{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}",
                edit.range.start.line,
                edit.range.start.character,
                edit.range.end.line,
                edit.range.end.character,
                edit.new_text
            );
            if seen_edits.insert(key) {
                all_edits.push(edit);
            }
        }
    }

    // **A batch edit is only valid when its edits do not overlap.** Two findings on nested ranges — `braces` on an
    // outer `if` and again on its inner branch — each have a correct single fix, but applying both as one edit list
    // would apply the inner replacement to text the outer one already replaced. In that case the individual actions
    // stay and `source.fixAll` is not offered.
    let can_fix_all = fix_count > 1 && !edits_overlap(&all_edits);
    if wants_fix_all && can_fix_all {
        actions.push(CodeAction {
            title: format!("Fix all: apply {fix_count} quick fixes"),
            kind: Some(CodeActionKind::SOURCE_FIX_ALL),
            diagnostics: None,
            edit: Some(workspace_edit(uri, all_edits)),
            command: None,
            is_preferred: None,
            disabled: None,
            data: None,
        });
    }

    actions
}

/// **Do any two edits touch the same text?** — the condition under which one `source.fixAll` cannot be built.
fn edits_overlap(edits: &[TextEdit]) -> bool {
    let mut sorted: Vec<&TextEdit> = edits.iter().collect();
    sorted.sort_by_key(|edit| (edit.range.start.line, edit.range.start.character));
    sorted.windows(2).any(|pair| {
        let previous_end = (pair[0].range.end.line, pair[0].range.end.character);
        let next_start = (pair[1].range.start.line, pair[1].range.start.character);
        next_start < previous_end
    })
}

/// The protocol's edits for a rule's byte ranges, or `None` if the client's file cannot place one.
fn text_edits(held: &VfsFile, edits: &[FixEdit]) -> Option<Vec<TextEdit>> {
    let mut converted = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = edit.range.start_offset;
        let end = edit.range.end_offset();
        if start > end
            || end > held.text.len()
            || !held.text.is_char_boundary(start)
            || !held.text.is_char_boundary(end)
        {
            return None;
        }
        converted.push(TextEdit {
            range: Range::new(
                util::position_in_file(held, start)?,
                util::position_in_file(held, end)?,
            ),
            new_text: edit.new_text.clone(),
        });
    }
    Some(converted)
}

/// One document's edit, in the shape the rest of this module uses.
fn workspace_edit(uri: &Uri, edits: Vec<TextEdit>) -> WorkspaceEdit {
    WorkspaceEdit {
        changes: None,
        document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
            lsp_types::TextDocumentEdit {
                text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: None,
                },
                edits: edits.into_iter().map(lsp_types::OneOf3::Left).collect(),
            },
        ])),
        change_annotations: None,
    }
}

/// What a fix provider is given: the cursor, and the few questions every provider asks about it.
pub struct FixContext<'a, F: FileProvider + Clone> {
    pub session: &'a Session<F>,
    pub view: &'a FileView,
    pub offset: file::coordinates::ReadingOffset,
    /// The same position in the file the reader wrote. Raw text — includes and imports — lives at these offsets.
    pub file_offset: Option<file::coordinates::FileOffset>,
}

impl<F: FileProvider + Clone> FixContext<'_, F> {
    /// The file's written text, read through the session's overlay.
    pub fn raw_source(&self) -> Option<String> {
        self.session.text(&self.view.path)
    }

    /// The identifier at the cursor, read off the text around it — `None` on punctuation and whitespace.
    ///
    /// From the text rather than from a token because the cursor may sit **between** two characters: a client sends the
    /// position of the caret, which at the end of a name is just past its last character. Walking out from the offset in
    /// both directions answers that without deciding which side the caret "belongs" to.
    pub fn name_at_the_cursor(&self) -> Option<&str> {
        let source: &str = &self.view.source;
        let bytes = source.as_bytes();
        let offset = self.offset.get();
        if offset > bytes.len() {
            return None;
        }
        let is_identifier_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
        let mut start = offset;
        while start > 0 && is_identifier_byte(bytes[start - 1]) {
            start -= 1;
        }
        let mut end = offset;
        while end < bytes.len() && is_identifier_byte(bytes[end]) {
            end += 1;
        }
        if start == end || bytes[start].is_ascii_digit() {
            return None;
        }
        source.get(start..end)
    }

    /// Does the name at the cursor resolve here? A name that does needs no include.
    pub fn resolves(&self) -> bool {
        matches!(
            self.session.definitions(self.view, self.offset),
            Known::Yes(_)
        )
    }

    /// The position just after the file's **last top-level `import`** — or after its module declaration when it has no
    /// imports, or the top of the file when it has neither.
    ///
    /// A module import is not an `#include`: [module.unit] puts the imports after the module declaration, and inserting
    /// one into the include block (which is what [`FixContext::after_the_includes`] answers) produces a file that does
    /// not compile.
    pub fn after_the_module_imports(&self) -> Position {
        let mut last: Option<usize> = None;
        for (number, line) in self.view.source.lines().enumerate() {
            let trimmed = line.trim_start();
            let imports = trimmed.starts_with("import ") && trimmed.ends_with(';');
            let declares_a_module = (trimmed.starts_with("module ")
                || trimmed.starts_with("export module "))
                && trimmed.ends_with(';');
            if imports || declares_a_module {
                last = Some(number);
            }
        }
        match last {
            Some(number) => Position {
                line: (number + 1) as u32,
                character: 0,
            },
            None => Position {
                line: 0,
                character: 0,
            },
        }
    }

    /// The position just after the file's **last** `#include`, or the top of the file when there is none.
    ///
    /// After the last one rather than alphabetically among them: this is a line the user will read, and a new include
    /// appended to the block is the shape every C++ editor produces. A file with no includes gets it at line 0.
    pub fn after_the_includes(&self) -> Position {
        let mut last = None;
        for (number, line) in self.view.source.lines().enumerate() {
            if line.trim_start().starts_with("#include") {
                last = Some(number);
            }
        }
        match last {
            Some(number) => Position {
                line: (number + 1) as u32,
                character: 0,
            },
            None => Position {
                line: 0,
                character: 0,
            },
        }
    }

    /// One action whose whole edit is **inserting `text` at a position** — the shape most fixes take.
    pub fn insert_at(
        &self,
        title: String,
        kind: CodeActionKind,
        at: Position,
        text: String,
    ) -> Option<CodeAction> {
        let uri: Uri = util::path_to_uri(&self.view.path)?;
        Some(CodeAction {
            title,
            kind: Some(kind),
            diagnostics: None,
            edit: Some(WorkspaceEdit {
                changes: None,
                document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
                    lsp_types::TextDocumentEdit {
                        text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                            uri: uri.clone(),
                            version: None,
                        },
                        edits: vec![lsp_types::OneOf3::Left(TextEdit {
                            range: Range { start: at, end: at },
                            new_text: text,
                        })],
                    },
                ])),
                change_annotations: None,
            }),
            command: None,
            is_preferred: Some(false),
            disabled: None,
            data: None,
        })
    }
}

const MODULE_INTERFACE_EXTENSIONS: &[&str] = &["cppm", "ixx", "mpp", "ccm", "cxxm"];
const HEADER_EXTENSIONS: &[&str] = &["h", "hh", "hpp", "hxx", "h++", "inl", "ipp", "tcc"];

/// **`source.include`'s module siblings**: replace an include with the import that makes it a module, convert a
/// resolved header to a header-unit import (and back), and let a header become a module interface with a wrapper
/// file.
fn module_conversions<F: FileProvider + Clone>(context: &FixContext<'_, F>) -> Vec<CodeAction> {
    let Some(file_offset) = context.file_offset else {
        return Vec::new();
    };
    let Some(source) = context.raw_source() else {
        return Vec::new();
    };
    if let Known::Yes(header) = context.session.header_at(context.view, file_offset) {
        include_to_import(context, &source, &header)
    } else {
        header_unit_import_to_include(context, &source, file_offset.get())
    }
}

/// **`#include` at the cursor → an import.**
///
/// A module interface that is the included file itself (or that includes it) gives the import its module name. With
/// no module in the picture the conversion is the header-unit import the same header name can be imported as. A
/// conditional include is refused by [`Session::header_at`] — placing an import inside the branch is a different
/// edit, not this one.
fn include_to_import<F: FileProvider + Clone>(
    context: &FixContext<'_, F>,
    source: &str,
    header: &HeaderTarget,
) -> Vec<CodeAction> {
    let index = context.session.index();
    let current_module = index
        .summary(&context.view.path)
        .and_then(|summary| summary.modules.module.as_deref());
    let target_summary = index.summary(&header.resolved);
    let moduleish = target_summary.is_some_and(|summary| summary.modules.module.is_some())
        || extension_of(&header.resolved)
            .is_some_and(|extension| MODULE_INTERFACE_EXTENSIONS.contains(&extension.as_str()));
    let mut module_targets: Vec<(String, Option<String>)> = Vec::new();
    if let Some(summary) = target_summary {
        if summary.modules.is_interface {
            if let Some(module) = summary.modules.module.as_deref() {
                module_targets.push((
                    module.to_string(),
                    summary.modules.partition.as_deref().map(str::to_string),
                ));
            }
        } else if summary.modules.module.is_some() {
            // The file is an implementation unit; including it is not fixed by a primary import.
            return Vec::new();
        }
    }

    if !moduleish {
        let case_insensitive = context.session.files().provider().is_case_insensitive();
        let current = normalize_path(&context.view.path, case_insensitive);
        let mut pending = index.includers_of(&header.resolved);
        let mut seen: HashSet<std::path::PathBuf> = HashSet::new();
        while let Some(includer) = pending.pop() {
            if !seen.insert(includer.clone()) {
                continue;
            }
            if let Some(summary) = index.summary(&includer)
                && summary.modules.is_interface
                && normalize_path(&summary.path, case_insensitive) != current
                && let Some(module) = summary.modules.module.as_deref()
            {
                module_targets.push((
                    module.to_string(),
                    summary.modules.partition.as_deref().map(str::to_string),
                ));
            }
            pending.extend(index.includers_of(&includer));
        }
        module_targets.sort();
        module_targets.dedup();
    }

    let mut actions = Vec::new();
    let had_module_candidates = moduleish || !module_targets.is_empty();
    for (module, partition) in module_targets {
        let import = match partition {
            Some(partition) if current_module == Some(module.as_str()) => {
                format!("import :{partition};")
            }
            Some(_) => continue,
            None if current_module == Some(module.as_str()) => continue,
            None => format!("import {module};"),
        };
        if let Some(action) = replace_include(context, source, header, &import) {
            actions.push(action);
        }
    }

    if !had_module_candidates {
        let import = match header.form {
            IncludeForm::Angle => format!("import <{}>;", header.spelling),
            IncludeForm::Quote => format!("import \"{}\";", header.spelling),
            IncludeForm::Macro => String::new(),
        };
        if !import.is_empty()
            && let Some(action) = replace_include(context, source, header, &import)
        {
            actions.push(action);
        }
    }
    actions
}

/// Replace one include directive with `import`, placing a module import after the module declaration when the
/// include was in the global module fragment.
fn replace_include<F: FileProvider + Clone>(
    context: &FixContext<'_, F>,
    source: &str,
    header: &HeaderTarget,
    import: &str,
) -> Option<CodeAction> {
    let module_declared = module_name_occurrences(source)
        .iter()
        .any(|occurrence| occurrence.is_declaration);
    let edits = if module_declared {
        let insertion = module_import_insertion(source)?;
        if header.range.start_offset == insertion {
            vec![(header.range, import.to_string())]
        } else {
            vec![
                (header.range, String::new()),
                (
                    SourceRange::new(insertion, 0),
                    line_at(source, insertion, import),
                ),
            ]
        }
    } else {
        vec![(header.range, import.to_string())]
    };
    action_with_edits(
        context,
        format!("Convert this `#include` to `{import}`"),
        CodeActionKind::REFACTOR_REWRITE,
        edits,
    )
}

/// **A header-unit import under the cursor → `#include`**, the reverse of [`include_to_import`] for a header with
/// no module interface. A re-export is refused: `#include` cannot re-export a header, so the conversion would drop
/// a promise the module made to its importers.
fn header_unit_import_to_include<F: FileProvider + Clone>(
    context: &FixContext<'_, F>,
    source: &str,
    at: usize,
) -> Vec<CodeAction> {
    let Some(import) = cpp_code_analysis::import_declarations_in_source(source)
        .into_iter()
        .find(|declaration| {
            declaration.range.start_offset <= at && at < declaration.range.end_offset()
        })
    else {
        return Vec::new();
    };
    if import.is_reexport {
        return Vec::new();
    }
    let ImportTarget::HeaderUnit { name, is_angle } = &import.target else {
        return Vec::new();
    };
    let include = if *is_angle {
        format!("#include <{name}>")
    } else {
        format!("#include \"{name}\"")
    };

    let module_declared = module_name_occurrences(source)
        .iter()
        .any(|occurrence| occurrence.is_declaration);
    let edits = if module_declared {
        match include_insertion_for_module(source) {
            Some(insertion) => vec![
                (import.range, String::new()),
                (
                    SourceRange::new(insertion, 0),
                    line_at(source, insertion, &include),
                ),
            ],
            // A module unit with no global fragment: the include needs one, so the conversion adds it.
            None => vec![
                (import.range, String::new()),
                (SourceRange::new(0, 0), format!("module;\n{include}\n")),
            ],
        }
    } else {
        vec![(import.range, include.clone())]
    };
    action_with_edits(
        context,
        format!("Replace this header-unit import with `{include}`"),
        CodeActionKind::REFACTOR_REWRITE,
        edits,
    )
    .into_iter()
    .collect()
}

/// **Where an import goes in a module file** — the start of the line after the module declaration.
fn module_import_insertion(source: &str) -> Option<usize> {
    let declaration = module_name_occurrences(source)
        .into_iter()
        .find(|occurrence| occurrence.is_declaration)?;
    let name_end = declaration
        .module_range
        .or(declaration.partition_range)?
        .end_offset();
    let semicolon = name_end + source.get(name_end..)?.find(';')? + 1;
    Some(end_of_line(source, semicolon))
}

/// **Where an `#include` goes in a module file**: after the file's last global-fragment include, or after `module;`
/// when it has none. `None` when the file has no global module fragment.
fn include_insertion_for_module(source: &str) -> Option<usize> {
    let declaration = module_name_occurrences(source)
        .into_iter()
        .find(|occurrence| occurrence.is_declaration)?;
    let name_start = declaration
        .module_range
        .or(declaration.partition_range)?
        .start_offset;
    let declaration_line = source[..name_start]
        .rfind('\n')
        .map_or(0, |newline| newline + 1);
    let mut after_fragment = None;
    let mut last_include = None;
    let mut offset = 0;
    for line in source.split_inclusive('\n') {
        let end = offset + line.len();
        if offset >= declaration_line {
            break;
        }
        let code = line.trim().split("//").next().unwrap_or("").trim_end();
        let compact = code
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect::<String>();
        if compact == "module;" {
            after_fragment = Some(end);
            last_include = None;
        } else if after_fragment.is_some()
            && code
                .strip_prefix('#')
                .is_some_and(|rest| rest.trim_start().starts_with("include"))
        {
            last_include = Some(end);
        }
        offset = end;
    }
    after_fragment.map(|after| last_include.unwrap_or(after))
}

fn end_of_line(source: &str, at: usize) -> usize {
    source
        .get(at..)
        .and_then(|rest| rest.find('\n'))
        .map_or(source.len(), |newline| at + newline + 1)
}

/// A line to insert at `at`, with a leading newline when `at` is in the middle of an existing line.
fn line_at(source: &str, at: usize, text: &str) -> String {
    let mut out = String::new();
    if at > 0 && !source[..at].ends_with('\n') {
        out.push('\n');
    }
    out.push_str(text);
    out.push('\n');
    out
}

/// **The action's own edit**, placed through the file's line index.
fn action_with_edits<F: FileProvider + Clone>(
    context: &FixContext<'_, F>,
    title: String,
    kind: CodeActionKind,
    edits: Vec<(SourceRange, String)>,
) -> Option<CodeAction> {
    let held = context.session.files().held(&context.view.path)?;
    let uri = util::path_to_uri(&context.view.path)?;
    let mut placed = Vec::with_capacity(edits.len());
    for (range, new_text) in edits {
        placed.push(TextEdit {
            range: Range::new(
                util::position_in_file(held, range.start_offset)?,
                util::position_in_file(held, range.end_offset())?,
            ),
            new_text,
        });
    }
    Some(CodeAction {
        title,
        kind: Some(kind),
        diagnostics: None,
        edit: Some(workspace_edit(&uri, placed)),
        command: None,
        is_preferred: Some(false),
        disabled: None,
        data: None,
    })
}

/// **`refactor.rewrite`: create a companion module file** — a module implementation unit, or a wrapper interface
/// for a header. The edit creates the file and fills it; the build file that must add the unit is outside this
/// server's reach.
fn module_scaffolding<F: FileProvider + Clone>(context: &FixContext<'_, F>) -> Vec<CodeAction> {
    let path = &context.view.path;
    let Some(summary) = context.session.index().summary(path) else {
        return Vec::new();
    };
    if !util::is_inside(path, context.session.root()) {
        return Vec::new();
    }
    let mut actions = Vec::new();

    if summary.modules.is_interface
        && extension_of(path)
            .is_some_and(|extension| MODULE_INTERFACE_EXTENSIONS.contains(&extension.as_str()))
        && let Some(module) = summary.modules.module.as_deref()
        && !context.session.index().summaries().any(|other| {
            other.modules.module.as_deref() == Some(module)
                && other.modules.partition.as_deref() == summary.modules.partition.as_deref()
                && !other.modules.is_interface
        })
        && let Some(counterpart) =
            handlers::switch_source_header::the_counterpart_of(context.session, path)
        && !file_exists(context.session, &counterpart)
    {
        let content = match summary.modules.partition.as_deref() {
            Some(partition) => format!("module {module}:{partition};\nimport :{partition};\n"),
            None => format!("module {module};\n"),
        };
        let name = counterpart
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| counterpart.display().to_string());
        if let Some(action) = create_file_action(
            format!("Create implementation unit `{name}` for module `{module}`"),
            &counterpart,
            content,
        ) {
            actions.push(action);
        }
    }

    if summary.modules.module.is_none()
        && extension_of(path)
            .is_some_and(|extension| HEADER_EXTENSIONS.contains(&extension.as_str()))
        && let Some(module) = module_name_for_header(path)
        && !interface_file_exists(context.session, path, &module)
    {
        let header = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let new_path = path.with_file_name(format!("{module}.cppm"));
        let content = format!(
            "module;\n#include \"{header}\"\nexport module {module};\n\n// Add export declarations or move declarations here to export them.\n"
        );
        if let Some(action) = create_file_action(
            format!("Create module interface `{module}` for `{header}`"),
            &new_path,
            content,
        ) {
            actions.push(action);
        }
    }
    actions
}

fn create_file_action(
    title: String,
    path: &std::path::Path,
    content: String,
) -> Option<CodeAction> {
    let uri = util::path_to_uri(path)?;
    let create = DocumentChangeOperation::Op(ResourceOp::Create(CreateFile {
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
    Some(CodeAction {
        title,
        kind: Some(CodeActionKind::REFACTOR_REWRITE),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Operations(vec![create, edit])),
            change_annotations: None,
        }),
        command: None,
        is_preferred: Some(false),
        disabled: None,
        data: None,
    })
}

fn file_exists<F: FileProvider + Clone>(session: &Session<F>, path: &std::path::Path) -> bool {
    path.exists()
        || session.index().summary(path).is_some()
        || session.files().provider().read(path).is_some()
}

fn extension_of(path: &std::path::Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
}

/// A header's stem made into a module name: separators and characters an identifier cannot carry become `_`, and
/// a leading digit gets one too.
fn module_name_for_header(path: &std::path::Path) -> Option<String> {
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

fn interface_file_exists<F: FileProvider + Clone>(
    session: &Session<F>,
    path: &std::path::Path,
    module: &str,
) -> bool {
    let Some(directory) = path.parent() else {
        return true;
    };
    MODULE_INTERFACE_EXTENSIONS
        .iter()
        .any(|extension| file_exists(session, &directory.join(format!("{module}.{extension}"))))
}

/// **Every fix this server offers at a cursor**, in the order a client may show them.
///
/// Only the tests call this now — the server asks [`fixes_of_named`] with the names a diagnostic named — so
/// it is compiled for them and not for the binary.
#[cfg(test)]
pub fn fixes_of<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
) -> Vec<CodeAction> {
    fixes_of_named(session, view, offset, &[])
}

///
/// Two sources decide "which name is this about", and neither is enough alone: a cursor in the middle of a declaration
/// is not on the name, and a client may send no diagnostics at all (a lightbulb with no squiggle in view). A name from
/// either is a name to offer an include for.
#[cfg(test)]
pub fn fixes_of_named<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    wanted: &[String],
) -> Vec<CodeAction> {
    let file_offset = view.file_offset_of(offset);
    fixes_of_named_at(session, view, offset, file_offset, wanted)
}

/// [`fixes_of_named`] with the cursor's position in the **written** file, which the caller may know more
/// accurately than the rendering's span table — a cursor on an `#include` line has no token of its own in the
/// rendering.
fn fixes_of_named_at<F: FileProvider + Clone>(
    session: &Session<F>,
    view: &FileView,
    offset: file::coordinates::ReadingOffset,
    file_offset: Option<file::coordinates::FileOffset>,
    wanted: &[String],
) -> Vec<CodeAction> {
    let context = FixContext {
        session,
        view,
        offset,
        file_offset,
    };
    let mut fixes = Vec::new();
    fixes.extend(include_fix(&context, wanted));
    fixes.extend(create_definition(&context));
    fixes.extend(implement_pure_virtuals(&context));
    fixes.extend(module_conversions(&context));
    fixes.extend(module_scaffolding(&context));
    // The next provider is one line: `fixes.extend(expand_macro_fix(&context));`
    fixes
}

/// **`source.create-definition`** — a declared member function with no definition gets one written.
///
/// ```text
/// struct Shape { double area() const; };   ->   double Shape::area() const
///                                               {
///                                               }
/// ```
///
/// The target is the **other half of the pair** (`switchSourceHeader`'s rule) when the session holds it, and this file
/// otherwise — the two places a reader would look. The edit is an insertion at the end of the file, which is where a
/// definition goes in the shape this server is willing to produce: it does not know the project's ordering
/// conventions, and guessing them writes code into the middle of somebody's file.
///
/// Nothing is offered for a member already defined anywhere the index holds, or for a pure virtual, whose body belongs
/// to a derived class. See [`cpp_code_analysis::definition`] for exactly what is and is not answered.
fn create_definition<F: FileProvider + Clone>(fix: &FixContext<'_, F>) -> Option<CodeAction> {
    let missing = fix.session.missing_definition_at(fix.view, fix.offset)?;
    let (target, in_file) = the_file_of_a_definition(fix, missing.is_a_template)?;
    let held = fix.session.files().held(&target)?;
    let text = &held.text;
    let at = util::position_in_file(held, text.len())?;
    // A definition wants its own lines: one blank line before it, and a newline after it.
    let separator = if text.is_empty() || text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let new_text = format!("{separator}{}\n", missing.text());
    let uri: Uri = util::path_to_uri(&target)?;
    Some(CodeAction {
        title: format!(
            "Create definition of `{}` in {in_file}",
            missing.qualified_name
        ),
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri,
                        version: None,
                    },
                    edits: vec![lsp_types::OneOf3::Left(TextEdit {
                        range: Range { start: at, end: at },
                        new_text,
                    })],
                },
            ])),
            change_annotations: None,
        }),
        command: None,
        is_preferred: Some(false),
        disabled: None,
        data: None,
    })
}

/// **Where a definition goes, and what a title calls it** — the other half of the pair when the session holds it, this
/// file otherwise.
///
/// A **template's** member always goes to this file: a `.cpp` cannot compile
/// `template <class T> void Box<T>::put(T value) { }` without an explicit instantiation nobody writes, so a `.cpp` for
/// one is a file that will not link — and a language server that suggests it is teaching a mistake.
fn the_file_of_a_definition<F: FileProvider + Clone>(
    fix: &FixContext<'_, F>,
    is_a_template: bool,
) -> Option<(std::path::PathBuf, String)> {
    let here = fix.view.path.clone();
    if is_a_template {
        return Some((
            here,
            "this file (a template's members are defined in the header)".to_string(),
        ));
    }
    // **A `.cpp` nobody has read is not a target**: the client does not know its contents, so an edit into it would be
    // an edit into a version that may not be the one on disk.
    let paired = handlers::switch_source_header::the_counterpart_of(fix.session, &here)
        .filter(|candidate| *candidate != here)
        .filter(|candidate| fix.session.files().held(candidate).is_some());
    match paired {
        Some(paired) => {
            let name = paired
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("the paired file")
                .to_string();
            Some((paired, name))
        }
        None => Some((here, "this file".to_string())),
    }
}

/// **`source.implement-pure-virtuals`** — a derived class gets the definitions of what it has not implemented.
///
/// ```text
/// struct Shape { virtual void draw(int w) const = 0; virtual double area() = 0; };
/// struct Circle : Shape { void draw(int w) const override; };      cursor on `Circle`
/// ->  void Circle::draw(int w) const { }   (not: it is already written)
///     double Circle::area() { }
/// ```
///
/// The signatures come from the **base's declarations** (`DeclFact::parameter_list`, `returns`, and the `const`/`&`
/// bits), because the derived class never wrote them; the qualified names are the derived class's, because that is what
/// an override's definition is. A class whose pure virtuals are all overridden gets no action.
fn implement_pure_virtuals<F: FileProvider + Clone>(fix: &FixContext<'_, F>) -> Option<CodeAction> {
    let (class, is_a_template) = the_class_at_the_cursor(fix)?;
    let missing = fix.session.pure_virtuals_of(fix.view, &class);
    if missing.is_empty() {
        return None;
    }
    let (target, in_file) = the_file_of_a_definition(fix, is_a_template)?;
    let held = fix.session.files().held(&target)?;
    let text = &held.text;
    let at = util::position_in_file(held, text.len())?;
    let separator = if text.is_empty() || text.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    let body = missing
        .iter()
        .map(|one| one.text())
        .collect::<Vec<_>>()
        .join("\n\n");
    let new_text = format!("{separator}{body}\n");
    let uri: Uri = util::path_to_uri(&target)?;
    let count = missing.len();
    let functions = if count == 1 {
        "pure virtual function"
    } else {
        "pure virtual functions"
    };
    Some(CodeAction {
        title: format!("Implement {count} {functions} of `{class}` in {in_file}"),
        kind: Some(CodeActionKind::QUICKFIX),
        diagnostics: None,
        edit: Some(WorkspaceEdit {
            changes: None,
            document_changes: Some(lsp_types::DocumentChanges::Edits(vec![
                lsp_types::TextDocumentEdit {
                    text_document: lsp_types::OptionalVersionedTextDocumentIdentifier {
                        uri,
                        version: None,
                    },
                    edits: vec![lsp_types::OneOf3::Left(TextEdit {
                        range: Range { start: at, end: at },
                        new_text,
                    })],
                },
            ])),
            change_annotations: None,
        }),
        command: None,
        is_preferred: Some(false),
        disabled: None,
        data: None,
    })
}

/// **The class the cursor names** — its own name when the cursor is on a class, and the scope of the member it is on
/// otherwise — with whether that class is a template.
fn the_class_at_the_cursor<F: FileProvider + Clone>(
    fix: &FixContext<'_, F>,
) -> Option<(String, bool)> {
    let in_the_file = fix.view.file_offset_of(fix.offset)?.get();
    let summary = fix.session.index().summary(&fix.view.path)?;
    let fact = summary
        .declarations
        .iter()
        .find(|fact| fact.name_range.start_offset == in_the_file)?;
    let class = match fact.kind {
        DeclKind::Type => fact.name.to_string(),
        DeclKind::Function => fact.scope.clone()?.to_string(),
        _ => return None,
    };
    let is_a_template = summary.declarations.iter().any(|declared| {
        declared.kind == DeclKind::Type
            && declared.name == class
            && !declared.parameters().is_empty()
    });
    Some((class, is_a_template))
}
/// **The name a diagnostic is about**, from the `data` this server attached to it.
///
/// One rule owns this shape at the moment — `missing-include`, whose finding underlines a whole declaration and names
/// one type inside it. A diagnostic with no data, or data that is not `{"name": …}`, contributes nothing.
fn named_by_a_diagnostic(diagnostic: &Diagnostic) -> Option<String> {
    let data = diagnostic.data.as_ref()?;
    data.get("name")
        .and_then(|name| name.as_str())
        .filter(|name| !name.is_empty())
        .map(|name| name.to_string())
}

/// **`source.include`: the header or module that declares a name this file cannot see** — the fix the
/// `missing-include` finding exists for.
///
/// Offered when the name does not resolve here, which includes the cursor case and the diagnostic case: `wanted` carries
/// the names a `missing-include` finding named (see [`named_by_a_diagnostic`]), and the cursor supplies one when the
/// client sent no diagnostics.
///
/// # The spelling is the one a compiler will find
///
/// A header under one of this file's include directories is spelled **relative to that directory** —
/// `#include "widgets/widget.h"`, not the absolute path the first version wrote, which compiles only on the machine
/// that produced it and only because the path happens to exist. A header under no include directory falls back to a
/// path relative to the including file, which is what a quoted `#include` searches first.
///
/// # A module is not a header
///
/// When the candidate file is a module interface (`.cppm`, or the interface unit of a module), the fix is
/// `import <name>;` — placed after the module's own declaration and imports rather than in the include block.
fn include_fix<F: FileProvider + Clone>(
    context: &FixContext<'_, F>,
    wanted: &[String],
) -> Vec<CodeAction> {
    let mut names: Vec<String> = Vec::new();
    if !context.resolves()
        && let Some(name) = context.name_at_the_cursor()
    {
        names.push(name.to_string());
    }
    for name in wanted {
        if !names.contains(name)
            && !matches!(
                context.session.index().definition(name, &context.view.path),
                Known::Yes(_)
            )
        {
            names.push(name.clone());
        }
    }
    if names.is_empty() {
        return Vec::new();
    }

    // **The unfiltered lookup, deliberately.** `files_declaring` is the *visible* set, and a header that is not yet
    // included is exactly the one this fix exists to offer — it would answer nothing for the only case that matters.
    // `every_fact_named` gives the files that declare the spelling, and the reader picks the header they mean.
    //
    // A bounded list: a name declared in fifty headers would be a menu of fifty, which is a different problem from the
    // one this solves. The first few are what a reader picks from.
    const MOST_OFFERED: usize = 5;
    let include_paths = context.session.config_for(&context.view.path).include_paths;
    let mut offered: Vec<std::path::PathBuf> = Vec::new();
    let mut fixes = Vec::new();
    for name in &names {
        // **The candidates, best first.** A name declared in `vector`, `bits/stl_vector.h` and `debug/vector` is not
        // three equally good answers: the file named after the name is the header a reader means, and a long path is
        // the spelling an editor showed instead (the report: a standard header offered as
        // `../../../mingw/w64devkit/lib/gcc/x86_64-w64-mingw32/16.2.0/include/c++/vector`). Sorting is by that
        // order — named for it, then shallowest, then the path itself so the list is stable.
        let mut candidates: Vec<std::path::PathBuf> = context
            .session
            .index()
            .every_fact_named(name)
            .into_iter()
            .map(|(file, _)| file)
            .filter(|file| *file != context.view.path)
            .collect();
        candidates.sort_by_key(|file| {
            let named_for_it = !file
                .file_stem()
                .is_some_and(|stem| stem.to_string_lossy().eq_ignore_ascii_case(name));
            (
                named_for_it,
                file.components().count(),
                normalised_text(file),
            )
        });
        candidates.dedup();
        for file in candidates {
            if offered.contains(&file) {
                continue;
            }
            offered.push(file.clone());
            if offered.len() > MOST_OFFERED {
                break;
            }
            // **A module interface is imported, not included.** The name it declares is exported, and adding an
            // `#include` for a `.cppm` would not even compile.
            if let Some(module) = the_module_of(context, &file) {
                let at = context.after_the_module_imports();
                if let Some(fix) = context.insert_at(
                    format!("add `import {module};` for `{name}`"),
                    CodeActionKind::QUICKFIX,
                    at,
                    format!("import {module};\n"),
                ) {
                    fixes.push(fix);
                }
                continue;
            }
            let (spelling, angle) =
                the_include_spelling_and_form(&file, &context.view.path, &include_paths);
            let written = if angle {
                format!("#include <{spelling}>")
            } else {
                format!("#include \"{spelling}\"")
            };
            if let Some(fix) = context.insert_at(
                format!("add `{written}` for `{name}`"),
                CodeActionKind::QUICKFIX,
                context.after_the_includes(),
                format!("{written}\n"),
            ) {
                fixes.push(fix);
            }
        }
    }
    fixes
}

/// **The module a file declares**, when it declares one — `report` for `export module report;`.
///
/// An implementation unit (`module report;`) counts: importing the module is what brings the declarations the file's
/// interface exported, and the implementation unit is the file the facts came from in exactly that case.
fn the_module_of<F: FileProvider + Clone>(
    context: &FixContext<'_, F>,
    file: &std::path::Path,
) -> Option<String> {
    let summary = context.session.index().summary(file)?;
    let module = summary.modules.module.as_deref()?;
    // A file that declares a module but no interface for it — a partition or an implementation unit whose interface
    // the index does not hold — is still importable by name; the analysis is not in a position to be surer than the
    // text.
    (!module.is_empty()).then(|| module.to_string())
}

/// **The spelling and whether it is an angle include** — the pair a quick fix needs, because `#include <vector>` and
/// `#include "vector"` are not the same instruction to a compiler.
///
/// # The order, and why it is not the old one
///
/// 1. **An include directory**, and the **longest** one that holds the header: a toolchain's
///    `…/include/c++/16.2.0` spells `<vector>`, and a project's `include/` spells `"widgets/widget.h"`. The directory's
///    own `is_system` decides the form — the field exists for exactly this question.
/// 2. **The common ancestor with the asking file**, as a plain path — `include/widgets/widget.h`, not
///    `../include/widgets/widget.h`. A `..` spelling is what an editor showed for a standard header
///    (`../../../mingw/w64devkit/lib/gcc/…/vector`), which is a path that says nothing about the include path a
///    compiler already has, and is wrong the moment the project moves.
/// 3. The absolute path, which compiles on this machine and nowhere else.
///
/// Both sides are compared **normalized** — case-insensitively, with `/`, and without the `\\?\` prefix Windows puts on
/// a canonical path. Without that, a header the index spells `\\?\C:\…` never matched an include directory spelled
/// `C:\…`, and every fix fell through to the `..` form.
pub fn the_include_spelling_and_form(
    header: &std::path::Path,
    asking: &std::path::Path,
    include_paths: &[include::config::IncludePath],
) -> (String, bool) {
    let header_normal = normalised_text(header);

    // **The longest matching directory**, so `…/include/c++/16.2.0/bits` wins over `…/include/c++/16.2.0` for a
    // header that is in both — the shorter spelling is the one a compiler's search reaches first.
    let mut best: Option<(usize, String, bool)> = None;
    for path in include_paths {
        let directory = normalised_text(&path.directory);
        let directory = directory.trim_end_matches('/');
        if directory.is_empty() {
            continue;
        }
        let prefix = format!("{directory}/");
        let Some(relative) = header_normal.strip_prefix(&prefix) else {
            continue;
        };
        if relative.is_empty() {
            continue;
        }
        let longer = best
            .as_ref()
            .is_none_or(|(length, _, _)| directory.len() > *length);
        if longer {
            best = Some((directory.len(), relative.to_string(), path.is_system));
        }
    }
    if let Some((_, spelling, is_system)) = best {
        return (spelling, is_system);
    }

    // **No `..`**: the common ancestor with the file, which is the spelling a project that puts its root on the
    // include path writes.
    if let Some(relative) = the_common_ancestors_relative(header, asking) {
        return (relative, false);
    }
    (header_normal, false)
}

/// A path as text two sides can be compared by: lower case, `/` separators, and no `\\?\` prefix.
fn normalised_text(path: &std::path::Path) -> String {
    let text = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    text.strip_prefix("//?/")
        .map(str::to_string)
        .unwrap_or(text)
}

/// **`header` relative to the deepest directory it shares with `asking`** — `include/widgets/widget.h` for
/// `/p/include/widgets/widget.h` asked from `/p/src/use.cpp`, and `None` when only the drive is shared.
fn the_common_ancestors_relative(
    header: &std::path::Path,
    asking: &std::path::Path,
) -> Option<String> {
    let header_text = normalised_text(header);
    let asking_text = normalised_text(asking);
    let mut header_parts: Vec<&str> = header_text.split('/').collect();
    let header_file = header_parts.pop()?;
    let asking_parts: Vec<&str> = asking_text.split('/').collect();
    let shared = header_parts
        .iter()
        .zip(asking_parts.iter())
        .take_while(|(left, right)| left == right)
        .count();
    if shared < 2 {
        // The drive (or the leading empty component of a POSIX path) alone says nothing.
        return None;
    }
    let mut relative: Vec<&str> = header_parts[shared..].to_vec();
    relative.push(header_file);
    (!relative.is_empty()).then(|| relative.join("/"))
}

pub struct CodeActionCapabilities;

impl RegisterCapabilities for CodeActionCapabilities {
    fn register_capabilities(server: &mut ServerCapabilities, _client: &ClientCapabilities) {
        server.code_action_provider = Some(CodeActionProviderCapability::Simple(true));
    }
}

#[cfg(test)]
mod tests {
    use cpp_code_analysis::include;
    use std::path::PathBuf;

    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };

    use super::*;

    #[test]
    fn request_only_filters_request_driven_actions_by_kind() {
        let action = CodeAction {
            title: "rewrite".to_string(),
            kind: Some(CodeActionKind::REFACTOR_REWRITE),
            ..Default::default()
        };
        assert!(action_is_requested(&action, &[CodeActionKind::REFACTOR]));
        assert!(action_is_requested(
            &action,
            &[CodeActionKind::REFACTOR_REWRITE]
        ));
        assert!(!action_is_requested(&action, &[CodeActionKind::QUICKFIX]));
        assert!(action_is_requested(&action, &[]));
    }

    fn a_project(use_cpp: &str) -> Session<MemoryFiles> {
        let files = MemoryFiles::new()
            .with_file("/p/base.h", "struct Widget {\n    int size;\n};\n")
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
        session
    }

    /// **The fix that exists because the name does not resolve**: the header that declares it.
    ///
    /// The lookup is deliberately the **unfiltered** one — a header that is not yet included is invisible to a
    /// visibility-filtered query, which is exactly the case this action exists for.
    #[test]
    fn an_unresolved_name_offers_the_header_that_declares_it() {
        let source = "void f(Widget w) {\n    (void)w;\n}\n";
        let session = a_project(source);
        let path = PathBuf::from("/p/use.cpp");
        let view = session
            .view_of_the_rendering_now(&path)
            .expect("the file cooks");
        let at = source.find("Widget").expect("the fixture names it");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");

        let fixes = fixes_of(&session, &view, at);
        assert_eq!(fixes.len(), 1, "one header declares it: {fixes:?}");
        assert!(fixes[0].title.contains("base.h"), "{:?}", fixes[0].title);

        // The edit is an insertion at the top of the file, because the file has no includes to append to.
        let edit = fixes[0]
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("the action carries an edit");
        let lsp_types::DocumentChanges::Edits(edits) = edit else {
            panic!("expected text edits");
        };
        let lsp_types::OneOf3::Left(insert) = &edits[0].edits[0] else {
            panic!("expected a plain text edit");
        };
        assert_eq!(
            insert.range.start, insert.range.end,
            "an insertion, not a replacement"
        );
        assert!(insert.new_text.contains("base.h"), "{:?}", insert.new_text);
    }

    /// And a name that **does** resolve offers nothing: the action is only a fix while the name is broken.
    #[test]
    fn a_name_that_resolves_offers_nothing() {
        let source = "#include \"base.h\"\nvoid f(Widget w) {\n    (void)w;\n}\n";
        let session = a_project(source);
        let path = PathBuf::from("/p/use.cpp");
        let view = session
            .view_of_the_rendering_now(&path)
            .expect("the file cooks");
        let at = source.find("Widget").expect("the fixture names it");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");

        assert!(
            fixes_of(&session, &view, at).is_empty(),
            "a name that resolves is not a missing include"
        );
    }
    /// **The spelling is one a compiler will find** — relative to an include directory, not an absolute path.
    ///
    /// The first version wrote the header's absolute path, which compiles on the machine that produced it and only
    /// because the file happens to exist there. A project's `-I` directory is what a quoted include is resolved against,
    /// so the fix spells `widgets/widget.h` for a header under `include/`.
    #[test]
    fn an_include_is_spelled_relative_to_the_include_directory() {
        let (spelling, _) = the_include_spelling_and_form(
            std::path::Path::new("/p/include/widgets/widget.h"),
            std::path::Path::new("/p/src/use.cpp"),
            &[include::config::IncludePath::user("/p/include")],
        );
        assert_eq!(spelling, "widgets/widget.h");

        // **With no include directory**, relative to the deepest directory the two share — `include/widgets/widget.h`,
        // not `../include/widgets/widget.h`. The report that changed this: a standard header was offered as
        // `../../../mingw/w64devkit/lib/gcc/x86_64-w64-mingw32/16.2.0/include/c++/vector`, a spelling that says nothing
        // about the include path a compiler already has.
        let (relative, _) = the_include_spelling_and_form(
            std::path::Path::new("/p/include/widgets/widget.h"),
            std::path::Path::new("/p/src/use.cpp"),
            &[],
        );
        assert_eq!(relative, "include/widgets/widget.h");
    }

    /// **A system include directory is angle-included**, and the index's canonical spelling of the header does not stop
    /// the match: `\\?\C:\…\vector` against `C:\…` is one file, and the old comparison (raw text, case-sensitive) made
    /// every such header fall through to a `..` path.
    #[test]
    fn a_system_include_directory_spells_an_angle_include() {
        let include = include::config::IncludePath {
            directory: PathBuf::from("C:\\toolchain\\include\\c++\\16"),
            is_system: true,
        };
        let (spelling, angle) = the_include_spelling_and_form(
            std::path::Path::new("\\\\?\\C:\\toolchain\\include\\c++\\16\\vector"),
            std::path::Path::new("C:\\project\\src\\use.cpp"),
            &[include],
        );
        assert_eq!(spelling, "vector");
        assert!(angle, "a system directory is reached with angle brackets");
    }

    /// **The longest matching directory wins** — a header in `…/include/c++/16/bits/` is spelled `stl_vector.h` from
    /// there, not `bits/stl_vector.h` from the parent, because that is the directory a compiler's search reaches first.
    #[test]
    fn the_longest_include_directory_decides_the_spelling() {
        let parent = include::config::IncludePath::user("/t/include/c++/16");
        let child = include::config::IncludePath::user("/t/include/c++/16/bits");
        let (spelling, angle) = the_include_spelling_and_form(
            std::path::Path::new("/t/include/c++/16/bits/stl_vector.h"),
            std::path::Path::new("/p/src/use.cpp"),
            &[parent, child],
        );
        assert_eq!(spelling, "stl_vector.h");
        assert!(!angle, "a user directory is quoted");
    }

    /// **A module interface is imported, not included** — `import report;`, placed after the module declaration.
    ///
    /// The candidate file is a `.cppm`, and `#include "report.cppm"` would not compile. The import goes after the
    /// module's own line rather than into the include block, which is where [module.unit] puts it.
    #[test]
    fn a_module_interface_offers_an_import_and_places_it_after_the_declaration() {
        let use_cpp = "export module app;\n\nexport void f(Report& report);\n";
        let mut memory = MemoryFiles::new();
        memory = memory
            .with_file(
                "/p/report.cppm",
                "export module report;\nexport struct Report {};\n",
            )
            .with_file("/p/use.cpp", use_cpp);
        let session = Session::with_config(
            "/p",
            SessionFiles::new(OpenDocuments::new(), memory),
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        let mut session = session;
        session.add_project_files([PathBuf::from("/p/report.cppm"), PathBuf::from("/p/use.cpp")]);
        session.index_everything();
        let path = PathBuf::from("/p/use.cpp");
        let view = session
            .view_of_the_rendering_now(&path)
            .expect("the file cooks");
        let at = use_cpp.find("Report").expect("the fixture names it");
        let at = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");

        let fixes = fixes_of_named(&session, &view, at, &["Report".to_string()]);
        let import = fixes
            .iter()
            .find(|fix| fix.title.contains("import report"))
            .unwrap_or_else(|| panic!("an `import report;` is offered: {fixes:?}"));
        let edit = import
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("the action carries an edit");
        let lsp_types::DocumentChanges::Edits(edits) = edit else {
            panic!("expected text edits");
        };
        let lsp_types::OneOf3::Left(insert) = &edits[0].edits[0] else {
            panic!("expected a plain text edit");
        };
        assert_eq!(
            insert.range.start.line, 1,
            "the import goes after `export module app;`, not into an include block: {:?}",
            insert.range
        );
        assert!(insert.new_text.contains("import report;"), "{insert:?}");
    }

    /// **A declared member with no definition** offers the definition, written into the paired `.cpp`.
    #[test]
    fn a_missing_definition_is_offered_into_the_paired_file() {
        let files = MemoryFiles::new()
            .with_file(
                "/p/shape.h",
                "struct Shape {\n    double area(int w, int h) const;\n};\n",
            )
            .with_file("/p/shape.cpp", "#include \"shape.h\"\n");
        let session = a_session(files, ["/p/shape.h", "/p/shape.cpp"]);
        let view = session.view("/p/shape.h").expect("the header is cooked");
        let at = view.written_text().unwrap().find("area").unwrap();
        let reading = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");
        let fixes = fixes_of(&session, &view, reading);
        let action = fixes
            .iter()
            .find(|action| action.title.contains("Shape::area"))
            .unwrap_or_else(|| panic!("no definition fix among {fixes:?}"));
        assert!(action.title.contains("shape.cpp"), "{}", action.title);
        let edit = action
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("an edit");
        let lsp_types::DocumentChanges::Edits(edits) = edit else {
            panic!("one text edit");
        };
        let lsp_types::OneOf3::Left(edit) = &edits[0].edits[0] else {
            panic!("a plain text edit");
        };
        assert_eq!(
            edit.new_text,
            "\ndouble Shape::area(int w, int h) const\n{\n}\n"
        );
        assert_eq!(edits[0].text_document.uri.as_str(), "file:///p/shape.cpp");
    }

    /// **A member the index sees defined** is not offered again.
    #[test]
    fn a_defined_member_offers_nothing() {
        let files = MemoryFiles::new()
            .with_file("/p/shape.h", "struct Shape {\n    double area();\n};\n")
            .with_file(
                "/p/shape.cpp",
                "#include \"shape.h\"\ndouble Shape::area() { return 0; }\n",
            );
        let session = a_session(files, ["/p/shape.h", "/p/shape.cpp"]);
        let view = session.view("/p/shape.h").expect("the header is cooked");
        let at = view.written_text().unwrap().find("area").unwrap();
        let reading = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");
        let fixes = fixes_of(&session, &view, reading);
        assert!(
            !fixes
                .iter()
                .any(|action| action.title.contains("Shape::area")),
            "`area` is defined: {fixes:?}"
        );
    }

    /// **A template's member stays in the header** — a `.cpp` definition of a template member does not link, so the
    /// edit goes to the file the cursor is in and the title says why.
    #[test]
    fn a_template_members_definition_goes_to_this_file() {
        let files = MemoryFiles::new()
            .with_file(
                "/p/box.h",
                "template <class T>\nstruct Box {\n    void put(T value);\n};\n",
            )
            .with_file("/p/box.cpp", "#include \"box.h\"\n");
        let session = a_session(files, ["/p/box.h", "/p/box.cpp"]);
        let view = session.view("/p/box.h").expect("the header is cooked");
        let at = view.written_text().unwrap().find("put").unwrap();
        let reading = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");
        let fixes = fixes_of(&session, &view, reading);
        let action = fixes
            .iter()
            .find(|action| action.title.contains("Box::put"))
            .unwrap_or_else(|| panic!("no definition fix among {fixes:?}"));
        assert!(
            action.title.contains("this file") && action.title.contains("template"),
            "{}",
            action.title
        );
        let edit = action
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("an edit");
        let lsp_types::DocumentChanges::Edits(edits) = edit else {
            panic!("one text edit");
        };
        assert_eq!(
            edits[0].text_document.uri.as_str(),
            "file:///p/box.h",
            "a template's member is defined where it is declared"
        );
    }

    /// **A derived class that implements only some of the pure virtuals** gets the rest, written from the base's own
    /// signatures.
    #[test]
    fn the_missing_pure_virtuals_are_implemented() {
        let files = MemoryFiles::new()
            .with_file(
                "/p/shapes.h",
                "struct Shape {\n    virtual void draw(int w) const = 0;\n    virtual double area() = 0;\n};\nstruct Circle : Shape {\n    void draw(int w) const override;\n};\n",
            )
            .with_file("/p/shapes.cpp", "#include \"shapes.h\"\n");
        let session = a_session(files, ["/p/shapes.h", "/p/shapes.cpp"]);
        let view = session.view("/p/shapes.h").expect("the header is cooked");
        let at = view.written_text().unwrap().find("Circle").unwrap();
        let reading = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the class name is in the rendering");
        let fixes = fixes_of(&session, &view, reading);
        let action = fixes
            .iter()
            .find(|action| action.title.contains("pure virtual"))
            .unwrap_or_else(|| panic!("no pure-virtual fix among {fixes:?}"));
        assert!(
            action.title.contains("1 pure virtual function of `Circle`"),
            "{}",
            action.title
        );
        let edit = action
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("an edit");
        let lsp_types::DocumentChanges::Edits(edits) = edit else {
            panic!("one text edit");
        };
        let lsp_types::OneOf3::Left(edit) = &edits[0].edits[0] else {
            panic!("a plain text edit");
        };
        assert_eq!(
            edit.new_text, "\ndouble Circle::area()\n{\n}\n",
            "`draw` is already written, and `area`'s signature comes from `Shape`"
        );
    }

    /// **A class whose pure virtuals are all implemented** offers nothing.
    #[test]
    fn a_concrete_class_offers_no_pure_virtuals() {
        let files = MemoryFiles::new()
            .with_file(
                "/p/shapes.h",
                "struct Shape {\n    virtual void draw() = 0;\n};\nstruct Circle : Shape {\n    void draw() override;\n};\n",
            )
            .with_file("/p/shapes.cpp", "#include \"shapes.h\"\n");
        let session = a_session(files, ["/p/shapes.h", "/p/shapes.cpp"]);
        let view = session.view("/p/shapes.h").expect("the header is cooked");
        let at = view.written_text().unwrap().find("Circle").unwrap();
        let reading = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the class name is in the rendering");
        let fixes = fixes_of(&session, &view, reading);
        assert!(
            !fixes
                .iter()
                .any(|action| action.title.contains("pure virtual")),
            "`Circle` implements `draw`: {fixes:?}"
        );
    }

    /// **No paired `.cpp`**: the definition goes to the file being edited, and the title says so — a file the session
    /// does not hold is a file whose contents the client may not know.
    #[test]
    fn without_a_paired_file_the_definition_goes_to_this_file() {
        let files =
            MemoryFiles::new().with_file("/p/shape.h", "struct Shape {\n    double area();\n};\n");
        let session = a_session(files, ["/p/shape.h"]);
        let view = session.view("/p/shape.h").expect("the header is cooked");
        let at = view.written_text().unwrap().find("area").unwrap();
        let reading = view
            .reading_offset_of(file::coordinates::FileOffset::new(at))
            .expect("the name is in the rendering");
        let fixes = fixes_of(&session, &view, reading);
        let action = fixes
            .iter()
            .find(|action| action.title.contains("Shape::area"))
            .unwrap_or_else(|| panic!("no definition fix among {fixes:?}"));
        assert!(action.title.contains("this file"), "{}", action.title);
        let edit = action
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("an edit");
        let lsp_types::DocumentChanges::Edits(edits) = edit else {
            panic!("one text edit");
        };
        assert_eq!(edits[0].text_document.uri.as_str(), "file:///p/shape.h");
    }

    fn diagnostic_for(data: FixData) -> Diagnostic {
        Diagnostic {
            range: Range::new(Position::new(0, 0), Position::new(0, 1)),
            code: Some(lsp_types::NumberOrString::String(
                data.code().name().to_string(),
            )),
            data: Some(serde_json::to_value(data).expect("a recipe")),
            ..Diagnostic::default()
        }
    }

    /// **The small `data` identity becomes a protocol edit** — the code action rebuilds the check context and asks
    /// the named rule for the edit, rather than receiving a serialised one.
    #[test]
    fn a_finding_identity_becomes_a_quick_fix() {
        let source = "void f() {\n    int* pointer = NULL;\n    (void)pointer;\n}\n";
        let session = a_session(
            MemoryFiles::new().with_file("/p/a.cpp", source),
            ["/p/a.cpp"],
        );
        let path = PathBuf::from("/p/a.cpp");
        let held = session.files().held(&path).expect("the file is held");
        let uri = util::path_to_uri(&path).expect("a URI");
        let start = source.find("NULL").expect("the fixture names it");
        let diagnostic = diagnostic_for(FixData::UseNullptr {
            start,
            end: start + 4,
        });
        let actions = fixes_from_diagnostics(&[diagnostic], held, &uri, None);
        assert_eq!(actions.len(), 1, "{actions:?}");
        assert_eq!(
            actions[0].kind.as_ref().map(CodeActionKind::as_str),
            Some("quickfix")
        );
        let lsp_types::DocumentChanges::Edits(edits) = actions[0]
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("an edit")
        else {
            panic!("one text edit");
        };
        let lsp_types::OneOf3::Left(edit) = &edits[0].edits[0] else {
            panic!("a text edit");
        };
        assert_eq!(edit.new_text, "nullptr");
    }

    /// **More than one repair also offers `source.fixAll`**, with the edits deduplicated.
    #[test]
    fn more_than_one_fix_offers_source_fix_all() {
        let source = "\
void f(int count) {
    int* pointer = NULL;
    if (count) {
        return;
    }
}
";
        let session = a_session(
            MemoryFiles::new().with_file("/p/a.cpp", source),
            ["/p/a.cpp"],
        );
        let path = PathBuf::from("/p/a.cpp");
        let held = session.files().held(&path).expect("the file is held");
        let uri = util::path_to_uri(&path).expect("a URI");
        let null = source.find("NULL").expect("the fixture names it");
        let count = source.rfind("count)").expect("the condition names it");
        let first = diagnostic_for(FixData::UseNullptr {
            start: null,
            end: null + 4,
        });
        let second = diagnostic_for(FixData::ImplicitBool {
            start: count,
            end: count + 5,
        });
        let actions = fixes_from_diagnostics(&[first, second], held, &uri, None);
        let all = actions
            .iter()
            .find(|action| {
                action
                    .kind
                    .as_ref()
                    .is_some_and(|kind| kind.as_str() == "source.fixAll")
            })
            .expect("a fix-all action");
        assert_eq!(actions.len(), 3, "{actions:?}");
        let lsp_types::DocumentChanges::Edits(edits) = all
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("an edit")
        else {
            panic!("one text edit");
        };
        assert_eq!(edits[0].edits.len(), 2);

        // A client that asks only for `source.fixAll` still gets it, even though no quick-fix action is built.
        let only_all = fixes_from_diagnostics(
            &[
                diagnostic_for(FixData::UseNullptr {
                    start: null,
                    end: null + 4,
                }),
                diagnostic_for(FixData::ImplicitBool {
                    start: count,
                    end: count + 5,
                }),
            ],
            held,
            &uri,
            Some(&[CodeActionKind::SOURCE_FIX_ALL]),
        );
        assert_eq!(only_all.len(), 1, "{only_all:?}");
    }

    /// **A target whose range no longer holds what the finding saw is refused** by the rule's re-read.
    #[test]
    fn a_stale_fix_is_not_offered() {
        let session = a_session(
            MemoryFiles::new().with_file("/p/a.cpp", "abc\n"),
            ["/p/a.cpp"],
        );
        let path = PathBuf::from("/p/a.cpp");
        let held = session.files().held(&path).expect("the file is held");
        let uri = util::path_to_uri(&path).expect("a URI");
        let diagnostic = diagnostic_for(FixData::UseNullptr { start: 0, end: 3 });
        assert!(fixes_from_diagnostics(&[diagnostic], held, &uri, None).is_empty());
    }

    #[test]
    fn overlapping_edits_have_no_fix_all() {
        let first = TextEdit {
            range: Range::new(Position::new(0, 0), Position::new(0, 2)),
            new_text: "x".to_string(),
        };
        let second = TextEdit {
            range: Range::new(Position::new(0, 1), Position::new(0, 3)),
            new_text: "y".to_string(),
        };
        assert!(edits_overlap(&[first, second]));
    }

    /// A session over a set of in-memory files, indexed.
    fn a_session(
        files: MemoryFiles,
        paths: impl IntoIterator<Item = &'static str>,
    ) -> Session<MemoryFiles> {
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        session.add_project_files(paths.clone());
        for path in &paths {
            session.load(path);
            session.want_cooked_reading(path);
        }
        session.index_everything();
        session
    }

    fn actions_at<F: FileProvider + Clone>(
        session: &Session<F>,
        path: &std::path::Path,
        at: usize,
    ) -> Vec<CodeAction> {
        let view = session
            .view_of_the_rendering_now(path)
            .expect("the file has a rendering");
        let context = FixContext {
            session,
            view: &view,
            offset: file::coordinates::ReadingOffset::new(0),
            file_offset: Some(file::coordinates::FileOffset::new(at)),
        };
        let mut actions = module_conversions(&context);
        actions.extend(module_scaffolding(&context));
        actions
    }

    fn a_text_edit(action: &CodeAction) -> Option<&TextEdit> {
        let lsp_types::DocumentChanges::Edits(documents) =
            action.edit.as_ref()?.document_changes.as_ref()?
        else {
            return None;
        };
        let lsp_types::OneOf3::Left(edit) = documents.first()?.edits.first()? else {
            return None;
        };
        Some(edit)
    }

    fn a_created_file(action: &CodeAction) -> Option<(String, String)> {
        let lsp_types::DocumentChanges::Operations(operations) =
            action.edit.as_ref()?.document_changes.as_ref()?
        else {
            return None;
        };
        let mut uri = None;
        let mut text = None;
        for operation in operations {
            match operation {
                DocumentChangeOperation::Op(ResourceOp::Create(create)) => {
                    uri = Some(create.uri.as_str().to_string());
                }
                DocumentChangeOperation::Edit(edit) => {
                    if let Some(lsp_types::OneOf3::Left(edit)) = edit.edits.first() {
                        text = Some(edit.new_text.clone());
                    }
                }
                _ => {}
            }
        }
        Some((uri?, text?))
    }

    /// **An include of a header a module interface includes becomes that module's import.**
    #[test]
    fn an_include_of_a_module_wrapper_header_becomes_an_import() {
        let source = "#include \"widget.h\"\nint use = 1;\n";
        let files = MemoryFiles::new()
            .with_file("/p/widget.h", "struct Widget { int size; };\n")
            .with_file(
                "/p/widget.cppm",
                "export module widget;\n#include \"widget.h\"\n",
            )
            .with_file("/p/use.cpp", source);
        let session = a_session(files, ["/p/widget.h", "/p/widget.cppm", "/p/use.cpp"]);
        let path = PathBuf::from("/p/use.cpp");
        let at = source.find("widget.h").expect("the include names it");
        let view = session
            .view_of_the_rendering_now(&path)
            .expect("the rendering exists");
        assert!(
            view.reading_offset_of(file::coordinates::FileOffset::new(at))
                .is_some(),
            "a client cursor on the include line maps into the rendering"
        );
        let actions = actions_at(&session, &path, at);
        let action = actions
            .iter()
            .find(|action| action.title.contains("import widget;"))
            .unwrap_or_else(|| panic!("a module import is offered: {actions:?}"));
        let edit = a_text_edit(action).expect("a text edit");
        assert_eq!(edit.new_text, "import widget;");
    }

    /// **A header with no module interface becomes a header-unit import** — and that import can be converted back.
    #[test]
    fn a_header_without_a_module_converts_to_a_header_unit_import_and_back() {
        let include = "#include \"plain.h\"\nint use = 1;\n";
        let files = MemoryFiles::new()
            .with_file("/p/plain.h", "int plain();\n")
            .with_file("/p/use.cpp", include);
        let session = a_session(files, ["/p/plain.h", "/p/use.cpp"]);
        let path = PathBuf::from("/p/use.cpp");
        let at = include.find("plain.h").expect("the include names it");
        let actions = actions_at(&session, &path, at);
        let action = actions
            .iter()
            .find(|action| action.title.contains("import \"plain.h\";"))
            .unwrap_or_else(|| panic!("a header-unit import is offered: {actions:?}"));
        assert_eq!(
            a_text_edit(action).expect("a text edit").new_text,
            "import \"plain.h\";"
        );

        let source = "import \"plain.h\";\nint use = 1;\n";
        let files = MemoryFiles::new()
            .with_file("/p/plain.h", "int plain();\n")
            .with_file("/p/use.cpp", source);
        let session = a_session(files, ["/p/plain.h", "/p/use.cpp"]);
        let at = source.find("plain.h").expect("the import names it");
        let actions = actions_at(&session, &path, at);
        let action = actions
            .iter()
            .find(|action| action.title.contains("#include \"plain.h\""))
            .unwrap_or_else(|| panic!("a `#include` is offered: {actions:?}"));
        assert_eq!(
            a_text_edit(action).expect("a text edit").new_text,
            "#include \"plain.h\""
        );
    }

    #[test]
    fn a_module_files_include_conversion_is_placed_after_the_module_declaration() {
        let source = "export module m;\nint before;\n#include \"plain.h\"\n";
        let files = MemoryFiles::new()
            .with_file("/p/plain.h", "int plain();\n")
            .with_file("/p/m.cppm", source);
        let session = a_session(files, ["/p/plain.h", "/p/m.cppm"]);
        let at = source.find("plain.h").expect("the include names it");
        let actions = actions_at(&session, std::path::Path::new("/p/m.cppm"), at);
        let action = actions
            .iter()
            .find(|action| action.title.contains("import \"plain.h\";"))
            .unwrap_or_else(|| panic!("a header-unit import is offered: {actions:?}"));
        let lsp_types::DocumentChanges::Edits(documents) = action
            .edit
            .as_ref()
            .and_then(|edit| edit.document_changes.as_ref())
            .expect("the action replaces and inserts")
        else {
            panic!("expected text edits");
        };
        let edits = &documents[0].edits;
        assert_eq!(
            edits.len(),
            2,
            "the include is removed and the import inserted"
        );
        assert!(
            edits.iter().any(|edit| matches!(
                edit,
                lsp_types::OneOf3::Left(edit)
                    if edit.new_text == "import \"plain.h\";\n"
                        && edit.range.start.line == 1
                        && edit.range.start.character == 0
            )),
            "the import goes after the module declaration: {edits:?}"
        );
    }

    /// **A header becomes a module interface file**: the wrapper keeps the include in the global module fragment
    /// and declares the module named after the header's stem.
    #[test]
    fn a_header_offers_a_module_interface_file() {
        let files = MemoryFiles::new()
            .with_file("/p/widget.h", "struct Widget { int size; };\n")
            .with_file("/p/other.cpp", "int other;\n");
        let session = a_session(files, ["/p/widget.h", "/p/other.cpp"]);
        let actions = actions_at(&session, std::path::Path::new("/p/widget.h"), 0);
        let action = actions
            .iter()
            .find(|action| action.title.contains("Create module interface `widget`"))
            .unwrap_or_else(|| panic!("a module interface is offered: {actions:?}"));
        let (uri, text) = a_created_file(action).expect("the file is created with its text");
        assert!(uri.ends_with("/p/widget.cppm"), "{uri}");
        assert_eq!(
            text,
            "module;\n#include \"widget.h\"\nexport module widget;\n\n// Add export declarations or move declarations here to export them.\n"
        );
    }

    /// **A module interface offers the implementation unit it lacks**, including the explicit partition import a
    /// partition implementation needs because it has no implicit import of its interface.
    #[test]
    fn an_interface_offers_an_implementation_unit() {
        let files = MemoryFiles::new().with_file(
            "/p/widget.cppm",
            "export module widget;\nexport int value();\n",
        );
        let session = a_session(files, ["/p/widget.cppm"]);
        let actions = actions_at(&session, std::path::Path::new("/p/widget.cppm"), 0);
        let action = actions
            .iter()
            .find(|action| {
                action
                    .title
                    .contains("Create implementation unit `widget.cpp`")
            })
            .unwrap_or_else(|| panic!("an implementation unit is offered: {actions:?}"));
        let (uri, text) = a_created_file(action).expect("the file is created with its text");
        assert!(uri.ends_with("/p/widget.cpp"), "{uri}");
        assert_eq!(text, "module widget;\n");

        // An implementation unit with another file name is still an implementation of this module.
        let files = MemoryFiles::new()
            .with_file("/p/widget.cppm", "export module widget;\n")
            .with_file("/p/widget_impl.cpp", "module widget;\n");
        let session = a_session(files, ["/p/widget.cppm", "/p/widget_impl.cpp"]);
        let actions = actions_at(&session, std::path::Path::new("/p/widget.cppm"), 0);
        assert!(
            !actions
                .iter()
                .any(|action| action.title.contains("Create implementation unit")),
            "a module that already has an implementation is not given a second: {actions:?}"
        );

        let files = MemoryFiles::new().with_file(
            "/p/widget-part.cppm",
            "export module widget:part;\nexport int part();\n",
        );
        let session = a_session(files, ["/p/widget-part.cppm"]);
        let actions = actions_at(&session, std::path::Path::new("/p/widget-part.cppm"), 0);
        let action = actions
            .iter()
            .find(|action| action.title.contains("Create implementation unit"))
            .unwrap_or_else(|| panic!("a partition implementation is offered: {actions:?}"));
        let (uri, text) = a_created_file(action).expect("the file is created with its text");
        assert!(uri.ends_with("/p/widget-part.cpp"), "{uri}");
        assert_eq!(text, "module widget:part;\nimport :part;\n");
    }
}

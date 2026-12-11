//! **Include Cleaner, conservative phase**: a direct `#include` is reported only when nothing this file reaches
//! through it is used.
//!
//! The rule is deliberately weaker than clangd's strict IWYU mode. It marks a direct include used when a used
//! declaration's file is that include or is reachable through it; therefore removing a reported header cannot break
//! a transitive dependency. Strict/transitive diagnostics and missing-include insertion are later phases.
//!
//! # What it reads
//!
//! * the file's `FileSummary::includes`, with their resolved paths and guards;
//! * the names the file uses, from the same semantic classification the highlighter draws;
//! * a target declaration's file, by **one visibility query per distinct spelling**, never one per use.
//!
//! # Why it is opt-in
//!
//! `[diagnostics] include_cleaner = true`. It is a file-level cross-check rather than a syntax rule, and a header
//! that is unused in one configuration can be required by another. The conservative rule is safe about transitive
//! dependencies but still says nothing about a project that uses includes for configuration side effects.

use super::missing_include;
use crate::ProjectIndex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use cpp_parser::SourceRange;

use crate::semantic::{self, Provenance};
use crate::{FactGuard, Known};

use super::{Check, CheckContext, DiagnosticCode, Fix, FixData, FixEdit};

pub struct IncludeCleaner;

/// One direct include eligible for the unused check.
struct Candidate {
    path: PathBuf,
    range: SourceRange,
    spelling: String,
}

impl Check for IncludeCleaner {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::UnusedInclude];

    fn check(context: &mut CheckContext<'_>) {
        if !context.include_cleaner || context.is_c() {
            return;
        }
        // A header has no single translation unit; the source-file version is the one whose include set is its own.
        if context.path != context.visible_from {
            return;
        }

        let Some(candidates) = candidates(context) else {
            return;
        };
        if candidates.is_empty() {
            return;
        }
        let Some(targets) = used_targets(context) else {
            return;
        };

        let direct: HashMap<PathBuf, usize> = candidates
            .iter()
            .enumerate()
            .map(|(index, include)| (include.path.clone(), index))
            .collect();
        let mut used = HashSet::new();
        let mut providers: HashMap<PathBuf, Option<usize>> = HashMap::new();
        for target in targets {
            if target == context.path {
                continue;
            }
            if let Some(index) = direct.get(&target) {
                used.insert(*index);
                continue;
            }
            if let Some(index) = provider_for(context, &direct, &target, &mut providers) {
                used.insert(index);
            }
        }

        for (index, include) in candidates.iter().enumerate() {
            if used.contains(&index) {
                continue;
            }
            let (start, end) = line_range(context.written, include.range);
            context.add_in_the_file_with_fix(
                DiagnosticCode::UnusedInclude,
                include.range,
                include.spelling.clone(),
                t!(
                    "`%{spelling}` is included here, but no name this file uses is declared in it or in what it includes",
                    spelling = include.spelling
                ),
                FixData::RemoveInclude { start, end },
            );
        }
    }

    fn fix(written: &str, data: &FixData) -> Option<Fix> {
        let FixData::RemoveInclude { start, end } = data else {
            return None;
        };
        if start > end
            || *end > written.len()
            || !written.is_char_boundary(*start)
            || !written.is_char_boundary(*end)
        {
            return None;
        }
        Some(Fix::quick(
            "Remove the unused include",
            vec![FixEdit::new(SourceRange::new(*start, end - start), "")],
        ))
    }
}

/// The direct includes eligible for the conservative check.
fn candidates(context: &CheckContext<'_>) -> Option<Vec<Candidate>> {
    let index = context.index();
    let mut out = Vec::new();
    for include in &context.summary.includes {
        if !matches!(include.guard, FactGuard::Unconditional) || include.is_next {
            continue;
        }
        let Some(path) = include.resolved.as_deref() else {
            continue;
        };
        if !is_ours(context, path) || !is_self_contained(index, path) {
            continue;
        }
        if is_associated(context.path, path) || has_iywu_keep(context.written, include.range) {
            continue;
        }
        // A header with no declarations, macros or includes is a side-effect switch (`config.h`, an assert header):
        // there is nothing for this rule to count, and removing it is not this rule's decision.
        let Some(summary) = index.summary(path) else {
            continue;
        };
        if summary.declarations.is_empty()
            && summary.macros.is_empty()
            && summary.includes.is_empty()
        {
            continue;
        }
        out.push(Candidate {
            path: path.to_path_buf(),
            range: include.range,
            spelling: include.spelling.to_string(),
        });
    }
    Some(out)
}

/// Every file a used name is declared in. `None` means the file contains a macro use whose definition is not
/// settled; the conservative rule then reports nothing rather than risk removing the header that defines it.
fn used_targets(context: &CheckContext<'_>) -> Option<HashSet<PathBuf>> {
    let mut targets = HashSet::new();
    if !macro_targets(context, &mut targets) {
        return None;
    }
    let mut by_spelling: HashMap<String, Vec<PathBuf>> = HashMap::new();

    for name in semantic::classified_names(context.index(), context.view) {
        if name.declaration {
            continue;
        }
        // `classified_names` reads the rendering; the file is what a range in `data` and an include are in.
        let range = context.file_range(name.range);
        let Some(spelling) = context.written.get(range.start_offset..range.end_offset()) else {
            continue;
        };
        match name.provenance {
            Provenance::Macro => {
                let environment = context.index().macro_environment(spelling, context.path);
                let Known::Yes(candidate) = environment.at(range.start_offset) else {
                    return None;
                };
                if is_ours(context, candidate.file()) {
                    targets.insert(candidate.file().to_path_buf());
                }
            }
            Provenance::Found => {
                let files = by_spelling.entry(spelling.to_string()).or_insert_with(|| {
                    context
                        .index()
                        .visible_declaration_files(spelling, context.path)
                });
                // A member's bare spelling can be declared by every class with that member (`value`, `size`,
                // `begin`). One candidate file is evidence; several are not, and a conservative cleaner keeps the
                // include rather than guessing which class the object had.
                if matches!(
                    name.kind,
                    semantic::NameKind::Property | semantic::NameKind::Method
                ) && files.len() > 1
                {
                    continue;
                }
                for file in files {
                    if is_ours(context, file) {
                        targets.insert(file.clone());
                    }
                }
            }
            Provenance::DeclaredHere | Provenance::Held | Provenance::Builtin => {}
        }
    }
    Some(targets)
}

/// **Macros used by the written file**, which the cooked rendering no longer contains: a macro invocation is
/// expanded before the tree the checks see, so the text is the only place its name survives.
///
/// `macro_names_in_force` is one walk per file, not one per name; a spelling that is in that set and appears in the
/// text is then asked at its own offset. A macro whose definition is conditional makes the whole answer uncertain,
/// and this returns `false` so the rule reports nothing rather than removing the header that might define it.
fn macro_targets(context: &CheckContext<'_>, targets: &mut HashSet<PathBuf>) -> bool {
    let names = context.index().macro_names_in_force(context.path);
    if names.is_empty() {
        return true;
    }
    let mut environments: HashMap<String, _> = HashMap::new();
    let text = context.written;
    let mut at = 0;
    while at < text.len() {
        let Some(character) = text.get(at..).and_then(|rest| rest.chars().next()) else {
            break;
        };
        if !is_an_identifier_start(character) {
            at += character.len_utf8();
            continue;
        }
        let start = at;
        at += character.len_utf8();
        while let Some(next) = text.get(at..).and_then(|rest| rest.chars().next()) {
            if !is_an_identifier_continue(next) {
                break;
            }
            at += next.len_utf8();
        }
        let spelling = &text[start..at];
        if !names.contains(spelling) {
            continue;
        }
        let environment = environments
            .entry(spelling.to_string())
            .or_insert_with(|| context.index().macro_environment(spelling, context.path));
        let Known::Yes(candidate) = environment.at(start) else {
            return false;
        };
        if is_ours(context, candidate.file()) {
            targets.insert(candidate.file().to_path_buf());
        }
    }
    true
}

fn is_an_identifier_start(character: char) -> bool {
    character == '_' || character.is_ascii_alphabetic()
}

fn is_an_identifier_continue(character: char) -> bool {
    character == '_' || character.is_ascii_alphanumeric()
}

/// **The first direct include on a path upward from `target`** — the conservative "which include brings this in".
fn provider_for(
    context: &CheckContext<'_>,
    direct: &HashMap<PathBuf, usize>,
    target: &Path,
    providers: &mut HashMap<PathBuf, Option<usize>>,
) -> Option<usize> {
    if let Some(cached) = providers.get(target) {
        return *cached;
    }
    let mut queue = VecDeque::from([target.to_path_buf()]);
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut answer = None;
    while let Some(path) = queue.pop_front() {
        for includer in context.index().includers_of(&path) {
            if let Some(index) = direct.get(&includer) {
                answer = Some(*index);
                break;
            }
            if seen.insert(includer.clone()) {
                queue.push_back(includer);
            }
        }
        if answer.is_some() {
            break;
        }
    }
    providers.insert(target.to_path_buf(), answer);
    answer
}

fn is_ours(context: &CheckContext<'_>, path: &Path) -> bool {
    // The same spelling rule `missing-include` uses: Windows hands a path back with either separator, and a
    // case-insensitive filesystem must not turn one spelling into "not the project's".
    missing_include::is_ours(context, path)
}

fn is_self_contained(index: &ProjectIndex, path: &Path) -> bool {
    index
        .summary(path)
        .is_some_and(|summary| summary.guards.visit_once || summary.guards.own_guard.is_some())
}

fn is_associated(current: &Path, included: &Path) -> bool {
    !is_a_header(current) && is_a_header(included) && current.file_stem() == included.file_stem()
}

fn is_a_header(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("h" | "hh" | "hpp" | "hxx" | "inl" | "ipp" | "tpp" | "inc")
    )
}

fn has_iywu_keep(written: &str, range: SourceRange) -> bool {
    let (start, end) = line_range(written, range);
    let line = written.get(start..end).unwrap_or_default();
    line.contains("IWYU pragma: keep") || line.contains("IWYU pragma: always_keep")
}

/// The whole line holding the directive, including its newline — what removing an include removes.
fn line_range(written: &str, range: SourceRange) -> (usize, usize) {
    let start = written
        .get(..range.start_offset)
        .and_then(|before| before.rfind('\n'))
        .map_or(0, |at| at + 1);
    let end = written
        .get(range.end_offset()..)
        .and_then(|after| after.find('\n'))
        .map_or(written.len(), |at| range.end_offset() + at + 1);
    (start, end)
}

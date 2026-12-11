//! `readability-else-after-return`, from clang-tidy: **an `else` whose `if` branch returns does not need to be an `else`.**
//!
//! ```cpp
//! if (!ready) return;      // the early return
//! else      { start(); }   // this check says: drop the `else` and unindent
//! ```
//!
//! Flat is easier to read than nested, and the early return exists precisely to make the rest of the function flat. The rule
//! is a hint because a deliberate symmetry (`if (x) return a; else return b;`) is a legitimate style.
//!
//! # How it is found
//!
//! Over an `if` whose then-branch **leaves the function on every path** and which has an `else`.
//!
//! The first version asked only whether the branch *contained* a `return`, and that is a false positive on the
//! commonest shape a C program writes:
//!
//! ```c
//! if (at < 0x20) {
//!     if (!sb_addf(out, "\\u%04x", at)) {
//!         return 0;                      // returns on *one* path
//!     }
//! }
//! else if (!sb_append_char(out, at)) {   // reported, and dropping the `else` would not compile
//!     return 0;
//! }
//! ```
//!
//! Measured on a C project of six files: that was the only finding at `--min-severity=hint`, on correct code, and
//! acting on it is a syntax error. The rule is about *early* returns, so the branch has to actually leave the
//! function before the `else` is redundant.

use cpp_parser::CppAstNode;
use cpp_parser::CppIfStat;
use cpp_parser::CppStat;
use cpp_parser::CppTokenKind;
use cpp_parser::SourceRange;
use cpp_parser::source_range;

use super::{Check, CheckContext, DiagnosticCode, Fix, FixData, FixEdit};

pub struct ElseAfterReturn;

/// **The recipe for removing the `else` and putting its branch on a line at the `if`'s indentation.**
///
/// The edit is deliberately smaller than "unindent the block": it deletes the keyword and the whitespace before the
/// branch, leaving the branch's own braces and body alone. That preserves the scope the `else` introduced and is
/// valid for both a block and a single statement. A comment between `else` and the branch is not touched — the
/// action is not offered rather than risking a comment being deleted.
fn the_else_removal_data(
    context: &CheckContext<'_>,
    statement: &CppIfStat,
    branch: SourceRange,
) -> Option<FixData> {
    // The keyword is a **token of the statement**, not a word to search the file for. The parser's else-branch node
    // sometimes begins at `else` and sometimes at the branch itself; the token is in the statement's stream either
    // way, and the first one after the then-branch is this `if`'s.
    let then_end = usize::from(statement.get_then_branch()?.syntax().text_range().end());
    let branch_end = branch.end_offset();
    let else_token = statement
        .syntax()
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| {
            CppTokenKind::from(token.kind()) == CppTokenKind::ElseKeyword
                && usize::from(token.text_range().start()) >= then_end
                && usize::from(token.text_range().start()) <= branch_end
        })?;
    let at = context
        .file_range(source_range(else_token.text_range()))
        .start_offset;
    let branch = context.file_range(branch);
    let block_start = if branch.start_offset > at + "else".len() {
        branch.start_offset
    } else {
        let after = context
            .written
            .get(at + "else".len()..branch.end_offset())?;
        at + "else".len() + whitespace_len(after)
    };
    let between = context.written.get(at + "else".len()..block_start)?;
    if !between.trim().is_empty() {
        return None;
    }
    // Take the horizontal space before `else` with it: `} else {` becomes `}\n    {`, not `} \n    {`.
    let mut remove_from = at;
    while remove_from > 0 {
        let previous = context.written[..remove_from].chars().next_back()?;
        if !matches!(previous, ' ' | '\t') {
            break;
        }
        remove_from -= previous.len_utf8();
    }
    let if_start = context
        .file_range(source_range(statement.syntax().text_range()))
        .start_offset;
    let line_start = context
        .written
        .get(..if_start)?
        .rfind('\n')
        .map_or(0, |at| at + 1);
    let indent = context
        .written
        .get(line_start..if_start)
        .unwrap_or_default();
    if !indent.trim().is_empty() {
        return None;
    }
    Some(FixData::ElseAfterReturn {
        remove_start: remove_from,
        block_start,
        indent: indent.to_string(),
    })
}

fn whitespace_len(text: &str) -> usize {
    text.len() - text.trim_start().len()
}

/// **Does every path through this statement leave the function?**
///
/// Only the shapes that certainly do: a `return`, a `throw`, a block whose **last** statement does, and an `if`
/// whose branches both do. Everything else — a loop that may end, a `switch` with a `break`, a call that might
/// return — is `false`, and a `false` here only costs a finding whose advice would have been wrong.
fn leaves_the_function(statement: &CppStat) -> bool {
    match statement {
        CppStat::ReturnStat(_) | CppStat::ThrowStat(_) => true,
        CppStat::CompoundStat(block) => block
            .get_stats()
            .last()
            .is_some_and(|last| leaves_the_function(&last)),
        CppStat::IfStat(if_statement) => {
            let then_leaves = if_statement
                .get_then_branch()
                .is_some_and(|branch| leaves_the_function(&branch));
            let else_leaves = if_statement
                .get_else_branch()
                .and_then(|branch| branch.get_stat())
                .is_some_and(|branch| leaves_the_function(&branch));
            then_leaves && else_leaves
        }
        _ => false,
    }
}

impl Check for ElseAfterReturn {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::ElseAfterReturn];

    fn check(context: &mut CheckContext<'_>) {
        for statement in context.own::<CppIfStat>().collect::<Vec<_>>() {
            let Some(else_branch) = statement.get_else_branch() else {
                continue;
            };
            let Some(then_branch) = statement.get_then_branch() else {
                continue;
            };
            // **The tree, typed.** The question is "does this branch return", and the parser's own AST answers it in one
            // query — `descendants::<CppReturnStat>()`. It used to be `node_text(..).contains("return")`, which is true of a
            // branch that only mentions the word: a comment, a string, a `return` inside a nested lambda, or a variable named
            // `returns`. The typed query cannot see any of those.
            //
            // **Every path, not any path** — see the module documentation: `if (a) { if (b) return; } else …` contains a
            // return and is not a branch that returns.
            if !leaves_the_function(&then_branch) {
                continue;
            }

            // **A compile-time `if` keeps its `else`.** `if constexpr (…) A else B` and `if consteval A else B` are one
            // construct with two branches chosen by the compiler, and the chain form is how they are read: the
            // `else if constexpr` ladder of a type-dispatch function is a table, not nesting to be flattened, and
            // `if consteval { … } else { … }` is the shape the language gave that question. Dropping the `else` would
            // still compile and would read worse — which is the whole test this hint has to pass. Measured: five
            // findings on `constexpr.cpp`, `containers.cpp` and `templates.cpp` of the C++ corpus, none of them
            // something to act on.
            //
            // The question is the parser's, not this rule's: `is_constexpr`/`is_consteval` read the statement's own
            // leading tokens, so a comment that mentions the word is not this and there is no text to slice here.
            if statement.is_constexpr() || statement.is_consteval() {
                continue;
            }
            let range = source_range(else_branch.syntax().text_range());
            let message = t!(
                "this branch returns, so the `else` nests what does not need nesting — drop it and unindent"
            );
            let fix = the_else_removal_data(context, &statement, range);
            if let Some(fix) = fix {
                context.add_with_fix(
                    DiagnosticCode::ElseAfterReturn,
                    range,
                    "else".to_string(),
                    message,
                    fix,
                );
            } else {
                context.add(
                    DiagnosticCode::ElseAfterReturn,
                    range,
                    "else".to_string(),
                    message,
                );
            }
        }
    }

    fn fix(written: &str, data: &FixData) -> Option<Fix> {
        let FixData::ElseAfterReturn {
            remove_start,
            block_start,
            indent,
        } = data
        else {
            return None;
        };
        if remove_start > block_start
            || *block_start > written.len()
            || !written.is_char_boundary(*remove_start)
            || !written.is_char_boundary(*block_start)
        {
            return None;
        }
        Some(Fix::quick(
            "Remove the `else`",
            vec![FixEdit::new(
                SourceRange::new(*remove_start, block_start - remove_start),
                format!("\n{indent}"),
            )],
        ))
    }
}

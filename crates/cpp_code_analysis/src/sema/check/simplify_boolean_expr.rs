//! `readability-simplify-boolean-expr`, from clang-tidy: **a comparison against `true` is the value itself.**
//!
//! ```cpp
//! if (ready == true)  start();    // this check says: if (ready)
//! if (ready == false) stop();     // …and: if (!ready)
//! return ready ? true : false;    // …and: return ready;
//! ```
//!
//! A judgement rather than a law — the explicit comparison is sometimes the clearer sentence — which is why it is a hint.
//! It is worth a rule because the *inverted* form (`if (!ready == false)`) is the shape of real confusion.
//!
//! # How it is found
//!
//! Over an `if`'s condition whose text ends in `== true` or `== false` (and the mirrored `true ==`). Text rather than a
//! parsed comparison on purpose: the shape is the spelling, and a spelling this simple needs no tree to read. A condition
//! with a comment inside it, or split across lines, is still the same sentence to a reader — the check reads the condition's
//! text with whitespace collapsed by `trim` only at the ends, and reports the whole condition.

use cpp_parser::CppAstNode;
use cpp_parser::CppIfStat;
use cpp_parser::CppTernaryExpr;
use cpp_parser::SourceRange;
use cpp_parser::source_range;

use super::{Check, CheckContext, DiagnosticCode, Fix, FixData, FixEdit};

pub struct SimplifyBooleanExpr;

impl Check for SimplifyBooleanExpr {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::SimplifyBooleanExpr];

    fn check(context: &mut CheckContext<'_>) {
        // **A conditional expression with `true` and `false` as its branches is the same sentence** — `return ready ?
        // true : false;` says `return ready;` — and the module note lists it beside the `if (ready == true)` forms. The
        // loop below only walks `if` statements, so that shape could never be reported; the corpus asked for it and
        // went silent (`corpus/findings/flow.cpp`).
        for ternary in context.own::<CppTernaryExpr>().collect::<Vec<_>>() {
            let written = context
                .node_written_text(ternary.syntax())
                .unwrap_or_else(|| context.node_text(ternary.syntax()));
            let Some((collapsed, simplified)) = ternary_simplification(written) else {
                continue;
            };
            let range = context.file_range(source_range(ternary.syntax().text_range()));
            context.add_with_fix(
                DiagnosticCode::SimplifyBooleanExpr,
                source_range(ternary.syntax().text_range()),
                collapsed.clone(),
                t!(
                    "`%{collapsed}` picks a literal from a condition — write `%{simplified}`",
                    collapsed = collapsed,
                    simplified = simplified
                ),
                FixData::SimplifyTernary {
                    start: range.start_offset,
                    end: range.end_offset(),
                },
            );
        }

        for statement in context.own::<CppIfStat>().collect::<Vec<_>>() {
            let Some(condition) = statement.get_condition() else {
                continue;
            };
            // **The file's spelling, whitespace collapsed** — not the rendering's, whose spacing is the renderer's
            // business and not the reader's. Reading `node_text` here made the rule depend on a space the renderer
            // happened to write: when it stopped (`ready==true`), the rule went silent and this file's own test failed
            // with "the file produced []". `node_written_text` maps the condition's range back into the file; the
            // fallback is the rendering, for a condition that came out of another file's macro.
            let written = context
                .node_written_text(condition.syntax())
                .unwrap_or_else(|| context.node_text(condition.syntax()));
            let collapsed = written.split_whitespace().collect::<Vec<_>>().join(" ");
            let against_a_literal = ["== true", "== false", "true ==", "false =="]
                .iter()
                .any(|spelling| collapsed.contains(spelling));
            if !against_a_literal {
                continue;
            }
            let range = context.file_range(source_range(condition.syntax().text_range()));
            context.add_with_fix(
                DiagnosticCode::SimplifyBooleanExpr,
                source_range(condition.syntax().text_range()),
                collapsed.clone(),
                {
                    let expression = collapsed
                        .replace("== true", "")
                        .replace("== false", "")
                        .trim()
                        .to_string();
                    t!(
                        "`%{collapsed}` compares against a literal that is already the value — write the expression, or its negation: `if (%{expression})` or `if (!(%{expression}))`",
                        collapsed = collapsed,
                        expression = expression
                    )
                },
                FixData::SimplifyIf {
                    start: range.start_offset,
                    end: range.end_offset(),
                },
            );
        }
    }

    fn fix(written: &str, data: &FixData) -> Option<Fix> {
        match data {
            FixData::SimplifyTernary { start, end } => {
                let text = written.get(*start..*end)?;
                let (_, simplified) = ternary_simplification(text)?;
                Some(Fix::quick(
                    format!("Write `{simplified}`"),
                    vec![FixEdit::new(
                        SourceRange::new(*start, end - start),
                        simplified,
                    )],
                ))
            }
            FixData::SimplifyIf { start, end } => {
                let text = written.get(*start..*end)?;
                let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let simplified = simplified_against_a_literal(&collapsed)?;
                let replacement =
                    if collapsed.trim().starts_with('(') && collapsed.trim().ends_with(')') {
                        format!("({simplified})")
                    } else {
                        simplified
                    };
                Some(Fix::quick(
                    format!("Write `{replacement}`"),
                    vec![FixEdit::new(
                        SourceRange::new(*start, end - start),
                        replacement,
                    )],
                ))
            }
            _ => None,
        }
    }
}

/// **The simplified spelling of `condition ? true : false`**, with the collapsed original for the message.
fn ternary_simplification(written: &str) -> Option<(String, String)> {
    let collapsed = written.split_whitespace().collect::<Vec<_>>().join(" ");
    let question = collapsed.find('?')?;
    let (condition, branches) = (
        collapsed[..question].trim(),
        collapsed[question + 1..].trim(),
    );
    let colon = branches.find(':')?;
    let (then, otherwise) = (branches[..colon].trim(), branches[colon + 1..].trim());
    let simplified = match (then, otherwise) {
        ("true", "false") => condition.to_string(),
        ("false", "true") => format!("!({condition})"),
        _ => return None,
    };
    Some((collapsed, simplified))
}

/// **The condition the comparison is really asking**, or `None` when the spelling is not one simple operand against a
/// literal.
///
/// The rule's message already names the shape; the fix is stricter on purpose. `ready == true` is exactly `ready`, but
/// `a && b == true` is not `a && b` (the comparison binds tighter), and rewriting it by deleting the suffix would
/// change the program. Only one whitespace-free operand on the other side is repaired.
fn simplified_against_a_literal(collapsed: &str) -> Option<String> {
    let collapsed = without_the_outer_parentheses(collapsed.trim());
    let (left, right) = collapsed.split_once(" == ")?;
    let (operand, negate) = match (left.trim(), right.trim()) {
        ("true", expression) => (expression, false),
        ("false", expression) => (expression, true),
        (expression, "true") => (expression, false),
        (expression, "false") => (expression, true),
        _ => return None,
    };
    if operand.is_empty()
        || operand.chars().any(char::is_whitespace)
        || operand
            .chars()
            .any(|character| matches!(character, '&' | '|' | '?' | ';' | ','))
    {
        return None;
    }
    Some(if negate {
        format!("!({operand})")
    } else {
        operand.to_string()
    })
}

/// **Strip parentheses that wrap the whole expression**, and only those.
///
/// `(ready == true)` is the same condition as `ready == true`, but `(a) && (b == true)` is not `a) && (b == true`.
/// The depth walk stops at the first close that would leave characters after it, which is exactly the difference.
fn without_the_outer_parentheses(mut text: &str) -> &str {
    loop {
        let bytes = text.as_bytes();
        if bytes.first() != Some(&b'(') || bytes.last() != Some(&b')') {
            return text;
        }
        let mut depth = 0usize;
        let mut wraps = true;
        for (at, character) in text.char_indices() {
            match character {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && at + 1 != text.len() {
                        wraps = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !wraps || depth != 0 {
            return text;
        }
        text = text[1..text.len() - 1].trim();
    }
}

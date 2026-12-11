//! `readability-braces-around-statements`, from clang-tidy: **a body that is one statement should be a block.**
//!
//! ```cpp
//! if (ready) start();            // this check says: { start(); }
//! if (ready) { start(); }        // …and this is what it wants
//! ```
//!
//! The rule the C++ world argues about, and the reason it is worth a diagnostic rather than a taste: `if (a) if (b) f();
//! else g();` binds the `else` to the *inner* `if`, which is the shape of more real bugs than any other one-line style
//! question. clang-tidy's name is kept so a reader can look the rule up.
//!
//! # How it is found
//!
//! Over an `if` whose then-branch text does not begin with `{`. The `for`/`while`/`do`/`else` bodies are the same question
//! and the same walk, and the first version covers the `if` because that is the one the dangling-`else` bug lives in.

use cpp_parser::CppAstNode;
use cpp_parser::CppIfStat;
use cpp_parser::SourceRange;
use cpp_parser::source_range;

use super::{Check, CheckContext, DiagnosticCode, Fix, FixData, FixEdit};

pub struct BracesAroundStatements;

impl Check for BracesAroundStatements {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::BracesAroundStatements];

    fn check(context: &mut CheckContext<'_>) {
        for statement in context.own::<CppIfStat>().collect::<Vec<_>>() {
            let Some(then_branch) = statement.get_then_branch() else {
                continue;
            };
            // **`trim_start` on the slice**, not a `String`: a branch's span includes the whitespace between the `)` and the
            // statement itself — the cook collapses runs of it but does not remove the separator — so the leading space is
            // real and skipping it is a slice operation. (This is also the correction to "trim is meaningless here": for a
            // *node* it is not, for a token it would be.)
            let written = context.node_text(then_branch.syntax()).trim_start();
            if written.starts_with('{') {
                continue;
            }
            let range = context.file_range(source_range(then_branch.syntax().text_range()));
            context.add_with_fix(
                DiagnosticCode::BracesAroundStatements,
                source_range(then_branch.syntax().text_range()),
                written.to_string(),
                t!(
                    "a body that is one statement should be a block — `if (…) { … }` — because `if (a) if (b) f(); else g();`  binds the `else` to the inner `if`"
                ),
                FixData::Braces {
                    start: range.start_offset,
                    end: range.end_offset(),
                },
            );
        }
    }

    fn fix(written: &str, data: &FixData) -> Option<Fix> {
        let FixData::Braces { start, end } = data else {
            return None;
        };
        let body = written.get(*start..*end)?;
        if body.trim_start().starts_with('{') {
            return None;
        }
        Some(Fix::quick(
            "Wrap the body in braces",
            vec![FixEdit::new(
                SourceRange::new(*start, end - start),
                format!("{{ {body} }}"),
            )],
        ))
    }
}

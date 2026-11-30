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
use cpp_parser::source_range;

use super::{Check, CheckContext, DiagnosticCode};

pub struct ElseAfterReturn;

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
            context.add(
                DiagnosticCode::ElseAfterReturn,
                source_range(else_branch.syntax().text_range()),
                "else".to_string(),
                "this branch returns, so the `else` nests what does not need nesting — drop it and unindent".to_string(),
            );
        }
    }
}

//! **`keyword-macro`**: a `#define` whose name is a C++ keyword.
//!
//! ```cpp
//! #if defined(int)
//! #define int EMIT WARNING C4005      // ill-formed: `int` is a keyword, not a name a macro may take
//! #endif
//! ```
//!
//! # Why a rule exists for a program that cannot be written
//!
//! Because real headers write it on purpose. MSVC's STL has a header of these checks — `xkeycheck.h`, included by
//! `<format>`, `<string>` and the rest through `yvals_core.h` — whose whole job is to turn *a keyword macroized by the
//! user* into warning C4005, and it does it with exactly the shape above: the keyword's name, `#define`d to a
//! replacement list that makes the compiler print the warning, inside `#if defined(<keyword>)`.
//!
//! A reader that fails to decide that condition then **applies** the definition, and the rendering stops being the
//! program: `int value = 1;` cooks to `EMIT WARNING C4005 value = 1;`, syntax errors appear on lines nobody wrote, and
//! an editor asking what is at the cursor gets an answer about text that does not exist. That is the failure this rule
//! explains after the fact — the expansion itself is refused where it is used (`KeywordsAreNotMacros`), so the reader
//! sees the program and this warning rather than neither.
//!
//! # C is not this rule's language
//!
//! `<stdbool.h>` defines `bool` as `_Bool`, and C's `true` and `false` are macros too. All of that is legal and is what
//! a C compiler expands, so a C file is not asked.
//!
//! # Only the file's own, live definitions
//!
//! The same two conditions `macro-redefined` applies, for the same reasons: a header's definition is the header's
//! business (and reporting it here would put one finding on every file that includes `<format>`), and a definition
//! behind a condition nobody took is not a definition at all — `fact_in_force` is `Known`-valued, and `Unknown` keeps
//! the fact out rather than inventing a finding.

use crate::index::environment::fact_in_force;
use crate::summary::MacroFact;
use cpp_parser::a_keyword_name;

use super::{Check, CheckContext, DiagnosticCode};

/// **`keyword-macro`** — see the module documentation.
pub struct KeywordMacro;

impl Check for KeywordMacro {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::KeywordMacro];

    fn check(context: &mut CheckContext<'_>) {
        // **C is exempt**: see the module documentation. `context.is_c()` is the file's own language, worked out from
        // its name and the project's configuration — not the language of the header the fact came from.
        if context.is_c() {
            return;
        }
        let seed = context.index().macros();
        let offending: Vec<&MacroFact> = context
            .summary
            .macros
            .iter()
            .filter(|fact| fact.kind.is_definition())
            .filter(|fact| a_keyword_name(&fact.name))
            .filter(|fact| fact_in_force(seed, context.summary, fact))
            .filter(|fact| !context.a_dead_branch_holds(fact.range.start_offset))
            .collect();
        for fact in offending {
            context.add_in_the_file(
                DiagnosticCode::KeywordMacro,
                fact.range,
                fact.name.to_string(),
                t!(
                    "`%{name}` is a keyword: a macro with this name is ill-formed, and a C++ unit never expands it",
                    name = fact.name
                ),
            );
        }
    }
}

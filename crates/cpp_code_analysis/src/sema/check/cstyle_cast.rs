//! **`cstyle-cast`** — a cast written in the C style, `(Widget*)p`, where C++ has four named casts to say which conversion
//! is meant.
//!
//! # Why this reads the tree
//!
//! A C-style cast is a `CastExpr` that **opens with its `(`** and names a type: `(Widget*)p`. The named casts are different
//! shapes (`static_cast<…>(…)` opens with its keyword and carries a template-argument list), and a functional cast (`int(x)`)
//! is a call. So the question is structural, and it cannot produce a finding that is not a cast.
//!
//! Before this, the rule paired `(` with `)` in the file's raw text. That needed three separate defences against things that
//! look like a cast and are not — a preprocessor condition, a parameter list, a template-argument list — and each of those
//! defences was added because the census found the false positive it fixes (813, then 376, then 285 findings on one real
//! project). The tree has none of those shapes: a cast the preprocessor skipped is not in the tree, and a `(` in a parameter
//! list is a `ParameterList` node.
//!
//! # Why the spelling is the last thing computed
//!
//! Measured on a 4000-function file with five casts each: the rule took **35 ms** of a ~600 ms pull, and the two string
//! operations in it were the reason — the type's spelling was built for **every** cast (to test it against `void` and to fill
//! the message), and the opening token was found by trimming each token's text. `CppCastExpr::is_a_c_style_cast` and
//! `CppTypeId::is_void` are the typed questions, and the spelling is built once, after both, only when the finding is reported.
//!
//! The walk is `context.own::<CppCastExpr>()` — **this file's own text** — where `root.syntax().descendants()` also visited the
//! headers inlined into the rendering: a cast in `<string>` is not this file's code to report on.

use cpp_parser::CppAstNode;
use cpp_parser::CppCastExpr;
use cpp_parser::CppExpr;
use cpp_parser::SourceRange;
use cpp_parser::source_range;
use cpp_parser::subtree_text_spaced;

use super::{Check, CheckContext, DiagnosticCode, Fix, FixData, FixEdit};
use crate::Known;
use crate::index::types::ComputedType;
use crate::sema::types::parse_type_spelling;

/// **`cstyle-cast`** — see the module documentation.
pub struct CStyleCast;

impl Check for CStyleCast {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::CStyleCast];

    fn check(context: &mut CheckContext<'_>) {
        // **Not a rule in C**, and the answer lives with the code rather than here: `DiagnosticCode::is_cpp_only` marks
        // this one, `run_check` skips it before it walks anything, and `CheckContext::push` would drop it anyway. A
        // second early return here would be a second place to forget when the next C++-only rule is added.
        for cast in context.own::<CppCastExpr>().collect::<Vec<_>>() {
            // **The `(` is what makes it the C style**: a named cast opens with its keyword, and a functional cast is a call.
            if !cast.is_a_c_style_cast() {
                continue;
            }
            // **The `TypeId` is the type the cast names.** A named cast carries a template-argument list instead, and a
            // functional cast is a call — neither has one.
            let Some(type_id) = cast.get_type_id() else {
                continue;
            };
            // **A cast to `void` is not a conversion**, and the message would name a spelling that does not exist:
            // `(void)expression` is how C++ says "evaluate this and discard the result", and there is no
            // `static_cast<void>(…)` in the language this rule was borrowed from. Every C++ codebase writes it, including
            // the macro that made this finding on `preprocessor.cpp` of the C++ corpus.
            if type_id.is_void() {
                continue;
            }
            // **The spelling, once**, for the range that is reported and for the two sentences.
            let written = subtree_text_spaced(type_id.syntax());
            let written = written.trim();
            if written.is_empty() {
                continue;
            }
            // **An Ascend C address-space cast is not a C-style cast to rewrite.** `(__gm__ float*)x` is how a
            // global-memory pointer is made from a `GM_ADDR`/host pointer; `static_cast` does not move a pointer
            // between address spaces, so the alternative the message would propose does not exist. The rule stays
            // on for the other casts in the same file (`(int)n` still reports); only a cast whose written type names
            // an Ascend C memory space — `__gm__`, `__ubuf__`, `__cbuf__`, `__fbuf__`, `__ca__`, `__cb__`, `__cc__` —
            // is left alone, and only in an Ascend C unit.
            if context.ascend_c && names_an_ascend_memory_space(written) {
                continue;
            }
            let range = context.file_range(source_range(cast.syntax().text_range()));
            let fix = the_cast_data(context, range, written, cast.get_operand());
            let removes_const = matches!(
                fix,
                Some(FixData::CStyleCast {
                    const_cast: true,
                    ..
                })
            );
            let message = if removes_const {
                t!(
                    "this C-style cast removes `const` from `%{written}`; `static_cast<%{written}>(…)` cannot do \
                     that — write `const_cast<%{written}>(…)`",
                    written = written
                )
            } else {
                t!(
                    "this is a C-style cast to `%{written}` — the four named casts say which conversion is meant, and \
                     `static_cast<%{written}>(…)` is almost always the one",
                    written = written
                )
            };
            if let Some(fix) = fix {
                context.add_with_fix(
                    DiagnosticCode::CStyleCast,
                    source_range(cast.syntax().text_range()),
                    t!("(%{written})", written = written),
                    message,
                    fix,
                );
            } else {
                context.add(
                    DiagnosticCode::CStyleCast,
                    source_range(cast.syntax().text_range()),
                    t!("(%{written})", written = written),
                    message,
                );
            }
        }
    }

    fn fix(written: &str, data: &FixData) -> Option<Fix> {
        let FixData::CStyleCast {
            start,
            end,
            type_start,
            type_end,
            operand_start,
            operand_end,
            const_cast,
        } = data
        else {
            return None;
        };
        let type_text = written.get(*type_start..*type_end)?.trim();
        let operand = written.get(*operand_start..*operand_end)?.trim();
        if type_text.is_empty() || operand.is_empty() {
            return None;
        }
        let named = if *const_cast {
            format!("const_cast<{type_text}>")
        } else {
            format!("static_cast<{type_text}>")
        };
        Some(Fix::quick(
            format!("Use `{named}`"),
            vec![FixEdit::new(
                SourceRange::new(*start, end - start),
                format!("{named}({operand})"),
            )],
        ))
    }
}

/// **The named-cast repair, only where the spelling cannot change which conversion is meant.**
///
/// A C-style cast also spells `const_cast`, `reinterpret_cast` and `dynamic_cast`; rewriting `(int*)p` as
/// `static_cast<int*>(p)` is ill-formed when the cast removes `const`. This therefore offers two safe shapes:
///
/// * a direct top-level `const` removal (`const int* -> int*`, `const int& -> int&`) becomes `const_cast`;
/// * a **simple numeric type** (`(int)n`, `(double)x`) becomes `static_cast`.
///
/// Everything else keeps the diagnostic and gets no action rather than a wrong edit. A pointer cast that does not
/// remove `const` could still be a `reinterpret_cast`, so it is not guessed at here.
fn the_cast_data(
    context: &CheckContext<'_>,
    file: SourceRange,
    written: &str,
    expression: Option<CppExpr>,
) -> Option<FixData> {
    let simple = is_a_simple_numeric_type(written);
    let const_cast = !simple
        && expression
            .as_ref()
            .and_then(|expression| {
                let Known::Yes((source, _)) = context.type_of(expression.syntax()) else {
                    return None;
                };
                removes_const(&parse_type_spelling(written), &source).then_some(())
            })
            .is_some();
    if !const_cast && !simple {
        return None;
    }
    let original = context.written.get(file.start_offset..file.end_offset())?;
    // `(T)expr`: the first `)` closes the type. A simple numeric type has no nested parentheses, and this function
    // only runs for one.
    let close = original.find(')')?;
    let after = original.get(close + 1..)?;
    let operand_start = file.start_offset + close + 1 + (after.len() - after.trim_start().len());
    if after.trim().is_empty() {
        return None;
    }
    Some(FixData::CStyleCast {
        start: file.start_offset,
        end: file.end_offset(),
        type_start: file.start_offset + 1,
        type_end: file.start_offset + close,
        operand_start,
        operand_end: file.end_offset(),
        const_cast,
    })
}

/// **Does the target remove a direct `const` from the source?** — the one C-style cast whose named spelling is
/// `const_cast` rather than `static_cast`.
///
/// Only one level is considered: `const int* -> int*` and `const int& -> int&` are the shapes a reader writes and
/// `const_cast` is exactly the cast for them. A nested `const int** -> int**` is not offered at all: `const_cast` is
/// not the safe spelling there, and this rule would rather say nothing than be wrong about a pointer depth.
fn removes_const(target: &ComputedType, source: &ComputedType) -> bool {
    let (target, source) = match (target, source) {
        (ComputedType::Pointer(target), ComputedType::Pointer(source)) => (target, source),
        (
            ComputedType::Reference { to: target, .. },
            ComputedType::Reference { to: source, .. },
        ) => (target, source),
        _ => return false,
    };
    let ComputedType::Qualified(qualified) = source.as_ref() else {
        return false;
    };
    qualified.is_const
        && !target.is_const()
        && without_const(target) == without_const(&qualified.of)
}

fn without_const(type_of: &ComputedType) -> ComputedType {
    match type_of {
        ComputedType::Qualified(qualified) => without_const(&qualified.of),
        other => other.clone(),
    }
}

/// The arithmetic types a `static_cast` reproduces exactly. Deliberately a whitelist: a class, a pointer, an
/// elaborated type or a typedef each has a cast that may not be `static_cast`, and the rule says nothing then.
fn is_a_simple_numeric_type(written: &str) -> bool {
    let written = written.trim();
    matches!(
        written,
        "bool"
            | "char"
            | "signed char"
            | "unsigned char"
            | "short"
            | "short int"
            | "unsigned short"
            | "unsigned short int"
            | "int"
            | "signed"
            | "signed int"
            | "unsigned"
            | "unsigned int"
            | "long"
            | "long int"
            | "unsigned long"
            | "unsigned long int"
            | "long long"
            | "long long int"
            | "unsigned long long"
            | "unsigned long long int"
            | "float"
            | "double"
            | "long double"
    )
}

/// **Does a cast's written type name an Ascend C memory space?** — the seven address-space qualifiers the parser
/// knows. Word-wise so `__gm__ float*` and `(__gm__float*)` both answer.
fn names_an_ascend_memory_space(written: &str) -> bool {
    written
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .any(|word| {
            matches!(
                word,
                "__gm__" | "__ubuf__" | "__cbuf__" | "__fbuf__" | "__ca__" | "__cb__" | "__cc__"
            )
        })
}

//! **A condition that cannot be decided on one side is still decided by the other.**
//!
//! `#if A || B` is true when `B` is true whatever `A` turns out to be, and `#if A && B` is false when `B` is false
//! whatever `A` turns out to be. Answering `Unknown` for the whole expression is *not* the conservative choice: the
//! cook treats an undecidable region as not compiled, so a definition inside it is lost, and every `#if` in the wild
//! that tests a compiler builtin next to a version check — hedley's
//!
//! ```c
//! #if (JSON_HEDLEY_HAS_BUILTIN(__builtin_expect_with_probability) && !defined(JSON_HEDLEY_PGI_VERSION)) \
//!     || JSON_HEDLEY_GCC_VERSION_CHECK(9,0,0) || JSON_HEDLEY_MCST_LCC_VERSION_CHECK(1,25,10)
//! ```
//!
//! — sent the walk down the branch the compiler does not take. Measured on nlohmann/json: `JSON_HEDLEY_LIKELY` and
//! `JSON_HEDLEY_UNLIKELY` were never defined, 95 of its 126 test files reported syntax errors at every `CHECK` in a
//! `TEST_CASE`, and no amount of parser work could have fixed them (`docs/worklog.md`).
//!
//! `__has_builtin(never_a_builtin)` is the unknown side here: the cook has no table of builtins, so it answers
//! `Unknown`, which is the truth — and it is the same answer the compiler's own builtins get.

use cpp_parser::LexerConfig;
use cpp_parser::lex;
use cpp_toolchain::directive;
use cpp_toolchain::macros::MacroTable;
use cpp_toolchain::preprocess::cooked::cook_with;

/// The significant tokens of a cooked text — what a reader would call "what survived".
fn cooked(source: &str) -> String {
    let (tokens, _) = lex(source, &LexerConfig::default());
    let nothing_defined = MacroTable::new();
    cook_with(source, &tokens, &nothing_defined).render().text
}

/// **`Unknown || 1` is 1** — the right side settles it, and a declaration in that branch survives.
#[test]
fn an_unknown_or_a_known_true_takes_the_branch() {
    let text = cooked(
        "#if __has_builtin(never_a_builtin) || 1\nint taken;\n#else\nint skipped;\n#endif\n",
    );
    assert!(text.contains("taken"), "{text}");
    assert!(!text.contains("skipped"), "{text}");
}

/// **`Unknown && 0` is 0** — the same rule with the other operator.
#[test]
fn an_unknown_and_a_known_false_does_not_take_the_branch() {
    let text = cooked(
        "#if __has_builtin(never_a_builtin) && 0\nint taken;\n#else\nint skipped;\n#endif\n",
    );
    assert!(!text.contains("taken"), "{text}");
    assert!(text.contains("skipped"), "{text}");
}

/// **Two unknowns stay unknown**, and the `#else` branch is the one a reader sees — the conservatism that was there
/// before is kept where nothing settles the answer. It is a policy, not a proof: the region *may* be compiled, and the
/// cook says so by leaving it out rather than by guessing a value for a builtin it has no table of.
#[test]
fn unknown_with_unknown_takes_the_else_branch() {
    let text = cooked(
        "#if __has_builtin(never_a_builtin) && __has_builtin(also_never_a_builtin)\nint taken;\n#else\nint skipped;\n#endif\n",
    );
    assert!(!text.contains("taken"), "{text}");
    assert!(text.contains("skipped"), "{text}");
}

/// **An undefined `#ifdef` is an exact answer; an undefined `#if` expression is a guess.**
///
/// `#ifdef NAME` and `#ifndef NAME` ask whether a name is defined. C's undefined-is-zero rule is not involved, so the
/// branch is exact even when the name is absent. `#if NAME` is the other case: the evaluator assumed zero, and a
/// consumer that paints inactive regions must not paint that span. `defined(NAME)` is a definedness question again.
#[test]
fn an_undefined_ifdef_is_exact_but_an_undefined_if_is_a_guess() {
    let source = "\
#ifdef UNDEF
int a;
#endif
#if UNDEF
int b;
#endif
#if defined(ALSO_UNDEF)
int c;
#endif
";
    let (tokens, _) = lex(source, &LexerConfig::default());
    let stream = cook_with(source, &tokens, &MacroTable::new());
    assert_eq!(
        stream.assumed_undefined, 1,
        "only `#if UNDEF` used the undefined-is-zero rule"
    );
    assert!(
        !stream.inactive.is_empty(),
        "the dead branches are still recorded"
    );
}

/// **A dead range is the code, not the directives around it — and not the comment after `#endif`.**
///
/// The directive range includes its terminator and the trivia that follows it. Using that range for a grey span put
/// the comment block below an `#endif` — and the declaration after it — into the inactive region. Only the ordinary
/// tokens the branch dropped are marked now.
#[test]
fn a_dead_range_does_not_include_directives_or_trailing_comments() {
    let source = "\
#ifdef UNDEF
int dead;
#endif
// a comment after the endif
void live() {}
";
    let (tokens, _) = lex(source, &LexerConfig::default());
    let stream = cook_with(source, &tokens, &MacroTable::new());
    assert_eq!(stream.inactive.len(), 1, "{:?}", stream.inactive);
    let span = &stream.inactive[0];
    let covered = |at: usize| span.start_offset <= at && at < span.end_offset();
    let dead = source.find("int dead;").expect("the dead statement");
    assert!(covered(dead), "the statement the branch dropped is painted");
    let directive = source.find("#endif").expect("the directive");
    assert!(!covered(directive), "the directive itself is not");
    let comment = source.find("// a comment").expect("the trailing comment");
    assert!(!covered(comment), "nor the comment after it");
    let live = source.find("void live").expect("the live declaration");
    assert!(!covered(live), "nor the live code after that");
}

/// **The hedley shape**, which is what the rule was written for: a builtin question, a version check as a known
/// truth, and the definitions after it.
#[test]
fn the_hedley_shape_defines_what_it_guards() {
    let text = cooked(
        "#define HAS_BUILTIN(x) __has_builtin(x)\n\
         #define GNUC_AT_LEAST(a,b,c) ((16 * 1000000) >= ((a) * 1000000) + ((b) * 1000) + (c))\n\
         #if HAS_BUILTIN(__builtin_expect_with_probability) || GNUC_AT_LEAST(9,0,0)\n\
         #define LIKELY(x) __builtin_expect(!!(x), 1)\n\
         #endif\n\
         int probe = LIKELY(1);\n",
    );
    assert!(text.contains("__builtin_expect"), "{text}");
    assert!(!text.contains("LIKELY("), "{text}");
}

/// **A probe turns the unknown into the compiler's answer.**
///
/// The tests above state what a cook with no compiler does — `Unknown`, so the else branch. This is the other half:
/// when a probe answers `__has_builtin(__builtin_expect)`, the `#if` takes the branch the compiler takes, without any
/// table in the preprocessor claiming to know what a compiler supports.
#[test]
fn a_probe_answer_decides_the_branch() {
    use cpp_toolchain::FeatureProbe;
    use cpp_toolchain::preprocess::cooked::cook_with_file_and_features;

    struct Answers;
    impl FeatureProbe for Answers {
        fn answer(&self, operator: &str, operand: &str) -> Option<i128> {
            (operator == "__has_builtin" && operand == "__builtin_expect").then_some(1)
        }
    }

    let source = "#if __has_builtin(__builtin_expect)\nint taken;\n#else\nint skipped;\n#endif\n";
    let (tokens, _) = lex(source, &LexerConfig::default());
    let nothing_defined = MacroTable::new();
    let text = cook_with_file_and_features(source, &tokens, &nothing_defined, None, Some(&Answers))
        .render()
        .text;

    assert!(text.contains("taken"), "{text}");
    assert!(!text.contains("skipped"), "{text}");
}

/// **`defined(int)` is a parsed condition, and it is false.** The operand of `defined` is a *name*, and a keyword is
/// one: requiring an identifier made MSVC`s `xkeycheck.h` — `#if defined(int)` / `#define int EMIT WARNING C4005` —
/// an unparsable condition, whose region is then `Unknown` and whose branch is taken. The rendering of every file that
/// included `<format>` cooked `int` into `EMIT WARNING C4005`.
#[test]
fn defined_of_a_keyword_parses_and_is_false() {
    use cpp_toolchain::condition::{ConditionExpr, NoMacros, Value, eval, parse_condition};

    let (tokens, _) = lex("defined(int)", &LexerConfig::default());
    let tokens = directive::to_tokens("defined(int)", &tokens);
    let expression = parse_condition(&tokens).expect("a keyword is a name for `defined`");
    assert!(
        matches!(&expression, ConditionExpr::Defined(name) if name.as_ref() == "int"),
        "{expression:?}"
    );
    assert_eq!(eval(&expression, &NoMacros), Value::Known(0));
}

/// **`#ifdef int` is a well-formed directive with a name**, not `Directive::Other` — the same rule one spelling along.
#[test]
fn ifdef_accepts_a_keyword_name() {
    use cpp_toolchain::directive::{Directive, scan_directives};

    let (tokens, _) = lex("#ifdef int\n#endif\n", &LexerConfig::default());
    let directives = scan_directives("#ifdef int\n#endif\n", &tokens);
    assert!(
        directives.iter().any(|spanned| matches!(
            &spanned.directive,
            Directive::Ifdef { name, .. } if name.as_ref() == "int"
        )),
        "{directives:?}"
    );
}

/// **Microsoft integer suffixes are numbers in a condition.** The CRT's headers define `LLONG_MAX` as
/// `9223372036854775807i64` and `ULLONG_MAX` as `0xffffffffffffffffui64`, and Windows SDK conditions ask about those
/// values. `cpp_parser` lexes a literal carrying one of those suffixes as a user-defined literal; the conditional
/// evaluator has to read the known Microsoft suffixes as values rather than leaving the whole expression unknown.
#[test]
fn microsoft_integer_suffixes_are_values_in_conditions() {
    let text = cooked(
        r#"
#if 127i8 == 127 && 32767i16 == 32767 && 2147483647i32 == 2147483647 && \
    9223372036854775807i64 == 9223372036854775807 && \
    255ui8 == 255 && 65535ui16 == 65535 && \
    4294967295ui32 == 4294967295 && \
    18446744073709551615ui64 == 18446744073709551615
int suffix_values;
#else
int suffix_values_rejected;
#endif

#define MS_MAXINT 9223372036854775807i64
#define MS_MANTISSA_BITS 53
#if ((((MS_MAXINT >> (MS_MANTISSA_BITS / 4)) >> (MS_MANTISSA_BITS / 4)) >> (MS_MANTISSA_BITS / 4)) \
    >> (MS_MANTISSA_BITS - (3 * (MS_MANTISSA_BITS / 4)))) > 0
int macro_condition;
#else
int macro_condition_rejected;
#endif
"#,
    );

    assert!(text.contains("suffix_values"), "{text}");
    assert!(!text.contains("suffix_values_rejected"), "{text}");
    assert!(text.contains("macro_condition"), "{text}");
    assert!(!text.contains("macro_condition_rejected"), "{text}");
}

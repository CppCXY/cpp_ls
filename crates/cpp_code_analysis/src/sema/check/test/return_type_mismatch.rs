//! **`return-type-mismatch`** — a `return` whose expression does not convert to the function's written return type.
//!
//! Two shapes are reported: an expression that does not convert, and a bare `return;` from a function that is not
//! `void`. Everything else is either the conversion question's `Unknown` or a shape the rule does not judge at all — a
//! class that may have a conversion constructor, a value returned from a `void` function, an `auto` return type — and
//! a check that reported on `Unknown` would be reporting about code it cannot see.

use super::{assert_reported, assert_silent_about, codes_of};
use crate::DiagnosticCode;

/// **The two reported shapes**: a value that does not convert, and no value where one is promised.
#[test]
fn the_two_reported_shapes_are_a_bad_value_and_a_bare_return() {
    let a_string_for_an_int = codes_of("int count() { return \"three\"; }\n");
    assert_reported(
        &a_string_for_an_int,
        DiagnosticCode::ReturnTypeMismatch,
        "a `const char*` does not convert to the `int` this function returns",
    );

    let a_bare_return = codes_of("int value() { return; }\n");
    assert_reported(
        &a_bare_return,
        DiagnosticCode::ReturnTypeMismatch,
        "`return;` gives nothing to a function declared to return `int`",
    );
}

/// **A `void` function is legal in both spellings**: `return;` expects nothing, and `return f();` where `f` returns
/// `void` is the ordinary early exit.
#[test]
fn a_void_function_returns_nothing() {
    let bare = codes_of("void stop() { return; }\n");
    assert_silent_about(
        &bare,
        DiagnosticCode::ReturnTypeMismatch,
        "`void` expects no value, and `return;` gives none",
    );

    let a_call = codes_of("void helper() {}\nvoid forward() { return helper(); }\n");
    assert_silent_about(
        &a_call,
        DiagnosticCode::ReturnTypeMismatch,
        "a `void` expression returned from a `void` function is legal C++",
    );
}

/// **A deduced type is a deduction question, and an arithmetic conversion is still a conversion.**
#[test]
fn a_deduced_type_or_a_converting_value_is_quiet() {
    let deduced = codes_of("auto make() { return 1; }\n");
    assert_silent_about(
        &deduced,
        DiagnosticCode::ReturnTypeMismatch,
        "`auto` means the return type is deduced, not compared",
    );

    let same = codes_of("int same() { return 1; }\n");
    assert_silent_about(
        &same,
        DiagnosticCode::ReturnTypeMismatch,
        "an `int` where an `int` is declared is the same type",
    );

    let narrows = codes_of("int narrows() { return 1.5; }\n");
    assert_silent_about(
        &narrows,
        DiagnosticCode::ReturnTypeMismatch,
        "`double` to `int` is an arithmetic conversion, which the type relation answers `Yes` to",
    );
}

/// **The conversions this layer refuses to decide are silent**: a class value against an integer could be a
/// conversion operator the model never reads, and reporting it would be a finding about unseen code.
#[test]
fn a_class_value_is_not_judged_against_an_integer() {
    let source = "\
struct Widget { int size; };
Widget make();
int f() {
    Widget w = make();
    return w;
}
";
    assert_silent_about(
        &codes_of(source),
        DiagnosticCode::ReturnTypeMismatch,
        "a `Widget` may have a conversion operator, so `Widget` to `int` is `Unknown`",
    );

    let a_bool = codes_of("int count() { bool ready = true; return ready; }\n");
    assert_silent_about(
        &a_bool,
        DiagnosticCode::ReturnTypeMismatch,
        "`bool` to `int` is an arithmetic conversion, not a mismatch",
    );
}

/// **A calling convention is not part of the return type.** `void JNICALL f(void) { return; }` returns nothing, and
/// the word is the compiler's: measured on sqlite's JNI binding (`ext/jni/src/c/sqlite3-jni.c`), where the header
/// defining `JNICALL` is absent, every `return;` in such a function was reported as a value that does not convert to
/// `void JNICALL` — a type nothing writes.
#[test]
fn a_calling_convention_is_not_part_of_the_return_type() {
    let source = "void JNICALL cleanup(int x) { (void)x; return; }\n";
    assert_silent_about(
        &codes_of(source),
        DiagnosticCode::ReturnTypeMismatch,
        "the function returns `void`, whatever its convention",
    );
}

/// **A node whose kind is an operator is not a name read**, whatever its text says — and a macro-expanded node
/// carries the *argument`s* range, so its text is not its own.
///
/// Measured on sqlite (`src/util.c:452`): `return N<0 ? 0 : U(*a) - U(*b);` with `U(x)` defined as `table[x]` was
/// typed as `const unsigned char*` — the type of `a` — and reported against an `int` return. The name arm took the
/// node because its *slice* read `"a"`; the kind (`TernaryExpr`) is what the expansion did not corrupt.
#[test]
fn a_macro_expanded_ternary_is_judged_by_its_arms_not_its_text() {
    let source = "\
#define U(x) table[x]
static unsigned char table[256];
static int same(const unsigned char *a, const unsigned char *b, int n)
{
    return n<0 ? 0 : U(*a) - U(*b);
}
";
    assert_silent_about(
        &codes_of(source),
        DiagnosticCode::ReturnTypeMismatch,
        "both arms are `int`, so the conditional is an `int`",
    );
}

/// **A `co_return` converts nothing.** The parser files it as a return statement, so this rule read
/// `auto produce(int value) -> Task { co_return value; }` as `return value;` from a function declared to return `Task`.
/// The value of a `co_return` goes to `promise_type::return_value`, and the function's declared type is the coroutine
/// handle type — no conversion is asked of anything. Measured on the corpus (`corpus/clean/coroutines.cpp`), which is
/// correct C++ and was reported.
#[test]
fn a_co_return_is_not_a_conversion() {
    let coroutine = codes_of("auto produce(int value) -> Task { co_return value; }\n");
    assert_silent_about(
        &coroutine,
        DiagnosticCode::ReturnTypeMismatch,
        "the coroutine promise owns what a `co_return` produces",
    );

    let ordinary = codes_of("int f() { return \"text\"; }\n");
    assert_reported(
        &ordinary,
        DiagnosticCode::ReturnTypeMismatch,
        "a plain `return` is still judged",
    );
}

/// **A function template`s head is not its return type.** The head comes out of the declaration`s text, and a
/// `template <class T>` written before `auto f() -> T` was counted as part of the return type — the message said
/// `template <class T> [[nodiscard]] auto`, and this rule compared that spelling, so a template function whose `return`
/// does not convert was silent. Measured on `C:\Users\zc\Desktop\cpp_template` (`corpus/findings/templates.cpp`).
#[test]
fn a_function_template_is_judged_by_its_trailing_return_type() {
    let codes = codes_of(
        "template <class T>\n[[nodiscard]] auto wrong_return(T value) -> int {\n    static_cast<void>(value);\n    return \"text\";\n}\n",
    );
    assert_reported(
        &codes,
        DiagnosticCode::ReturnTypeMismatch,
        "the `int` after the arrow is the declared type",
    );
}

//! **`keyword-macro`** — a `#define` whose name is a C++ keyword. Ill-formed, and what MSVC's `xkeycheck.h` writes on
//! purpose inside `#if defined(int)`.

use super::{assert_reported, assert_silent_about, codes_in, codes_of};
use crate::DiagnosticCode;

/// **The shape MSVC's STL writes** — `#define int EMIT WARNING C4005` — is reported, because the definition is in
/// force and the name is a keyword.
#[test]
fn a_keyword_macro_is_reported_in_a_cpp_file() {
    let codes = codes_of("#define int EMIT WARNING C4005\n");
    assert_reported(
        &codes,
        DiagnosticCode::KeywordMacro,
        "`int` is a keyword, so a macro with that name is ill-formed",
    );
}

/// **C is not this rule's language**: `<stdbool.h>` defines `bool` as `_Bool`, and that is a macro a C compiler expands.
#[test]
fn a_keyword_macro_is_not_reported_in_a_c_file() {
    // The language is the file`s own, worked out from the extension by the session`s configuration.
    let codes = codes_in(&[("/p/a.c", "#define bool _Bool\nbool value;\n")], "/p/a.c");
    assert_silent_about(
        &codes,
        DiagnosticCode::KeywordMacro,
        "C's `<stdbool.h>` defines `bool`, and the expansion is what a C compiler does",
    );
}

/// **A definition in a branch nobody took is not a definition** — the same condition `macro-redefined` applies.
#[test]
fn a_keyword_macro_in_a_dead_branch_is_not_reported() {
    let codes = codes_of("#if 0\n#define int NEVER_TAKEN\n#endif\n");
    assert_silent_about(
        &codes,
        DiagnosticCode::KeywordMacro,
        "the branch is not compiled, so the definition is not in force",
    );
}

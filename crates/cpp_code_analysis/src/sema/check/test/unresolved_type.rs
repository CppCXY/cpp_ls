//! **`unresolved-type`** — a type spelling nothing this file can see declares.
//!
//! The rule's whole value is its conservatism: a finding says "the program does not build", so every shape where the
//! name could exist without this layer seeing it has to be silent — a template parameter, a dependent spelling, a
//! macro, and a file whose own includes this layer could not find.

use super::{assert_reported, assert_silent_about, codes_in_family, codes_of};
use crate::DiagnosticCode;
use crate::ProjectLanguage;

/// **A type nothing declares is reported.** `Widget w;` in a file with no `Widget` anywhere.
#[test]
fn a_type_nothing_declares_is_reported() {
    let codes = codes_of("Widget w;\n");
    assert_reported(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`Widget` is not declared anywhere",
    );
}

/// **A type this file declares is not.** The rule asks about the file's own names first, and its declarations are
/// visible to itself.
#[test]
fn a_type_the_file_declares_is_silent() {
    let codes = codes_of("struct Widget { int size; };\nWidget w;\n");
    assert_silent_about(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`Widget` is declared in the same file",
    );
}

/// **A template parameter is not a missing type**, and neither is a dependent spelling: `T` and
/// `typename Container::value_type` are names the instantiation supplies.
#[test]
fn template_parameters_and_dependent_spellings_are_silent() {
    let codes = codes_of(
        "template <class T, class Container>\nvoid f(T value, typename Container::value_type other) {\n  static_cast<void>(value);\n  static_cast<void>(other);\n}\n",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`T` is a parameter and `Container::value_type` is dependent",
    );
}

/// **A pack expansion is dependent** — `std::tuple<Ts...>` names a pack the instantiation supplies.
#[test]
fn a_pack_expansion_is_silent() {
    let codes = codes_of(
        "template <class... Ts>\nvoid f(std::tuple<Ts...> values) {\n  static_cast<void>(values);\n}\n",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`Ts...` is a pack the instantiation supplies",
    );
}

/// **A non-type template parameter used as an array bound** is a value, not a type name.
#[test]
fn a_non_type_template_parameter_is_silent() {
    let codes = codes_of("template <std::size_t N>\nstruct A {\n  char characters[N];\n};\n");
    assert_silent_about(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`N` is a template parameter",
    );
}

/// **An Ascend C memory-space qualifier is not a type name.**
///
/// `__gm__ T *` is a pointer to `T` in global memory. The qualifier is a bare token in the specifier sequence, but
/// the declaration's parameter spelling keeps it, and the type rule used to ask the index to declare `__gm__` —
/// reported on every `GlobalTensor` method in the toolkit's `kernel_operator.h`.
#[test]
fn an_ascend_memory_space_qualifier_is_silent() {
    let codes = codes_in_family(
        &[(
            "/p/kernel_operator.h",
            "template <typename T> struct GlobalTensor {\n    __gm__ T *address;\n    void Set(__gm__ T *buffer);\n};\n",
        )],
        "/p/kernel_operator.h",
        ProjectLanguage::AscendC,
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`__gm__` is a qualifier, not a type the toolkit must declare",
    );
}

/// **A macro is not a type.** `MYTYPE` is defined here, so the lookup knows nothing about it and must not report it.
#[test]
fn a_macro_spelling_is_silent() {
    let codes = codes_of("#define MYTYPE int\nMYTYPE value = 0;\n");
    assert_silent_about(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`MYTYPE` is a macro",
    );
}

/// **A file whose include could not be found says nothing** — the include may declare the type, and this layer never
/// read it. Reporting here would be reporting this layer's reach, not the file.
#[test]
fn a_file_with_an_unresolved_include_is_silent() {
    let codes = codes_of("#include \"nothing_here.h\"\nWidget w;\n");
    assert_silent_about(
        &codes,
        DiagnosticCode::UnresolvedType,
        "`nothing_here.h` was not found, so `Widget` may come from it",
    );
}

//! **MSVC extensions** — what `cl.exe` accepts and a Windows project's headers are written with.

use crate::common;
use crate::common::assert_all_parse;
use cpp_parser::CppDeclaration;
use cpp_parser::ParserConfig;

const CONSTRUCTS: &[(&str, &str)] = &[
    ("__declspec", "__declspec(dllexport) void f();"),
    (
        "__declspec on a class",
        "class __declspec(dllexport) S { };",
    ),
    ("__cdecl", "void __cdecl f();"),
    ("__stdcall", "void __stdcall f();"),
    ("__fastcall", "void __fastcall f();"),
    ("__forceinline", "__forceinline void f();"),
    ("__int64", "__int64 big = 0;"),
    (
        "__int8 and friends",
        "__int8 a = 0; __int16 b = 0; __int32 c = 0;",
    ),
    ("__m128", "__m128 v = { 0 };"),
    (
        "__uuidof",
        "void f(void* p) { auto id = __uuidof(p); (void)id; }",
    ),
    (
        "__super",
        "struct B { void f(); }; struct D : B { void g() { __super::f(); } };",
    ),
    ("a __ptr32 pointer", "void f(int __ptr32* p);"),
    ("__sptr and __uptr", "void f(int __sptr* p, int* __uptr q);"),
    ("__based", "void f(int __based(p)* q);"),
    ("__asm block", "void f() { __asm { mov eax, 1 } }"),
    ("bare __asm", "void f() { __asm mov eax, 1; }"),
];

#[test]
fn every_msvc_extension_parses_without_an_error() {
    assert_all_parse("MSVC", CONSTRUCTS);
}

/// **`__asm` is MSVC's construct, and both of its forms are statements.** The braced payload is a block; the
/// traditional form has no brackets at all and its operands are everything up to the statement's `;`. The feature
/// used to be GNU's alone, so an MSVC configuration read `__asm` as an identifier and reported the operands as
/// separate statements (three errors on `__asm mov eax, 1;`).
#[test]
fn msvc_asm_forms_are_statements() {
    use cpp_parser::{CppSyntaxKind, Dialect, ParserConfig};

    let tree = common::parse_with_directives(
        "void f() { __asm { mov eax, 1 } __asm mov eax, 1; }\n",
        ParserConfig::default().with_dialect(Dialect::Msvc),
    );

    assert!(tree.get_errors().is_empty(), "{:?}", tree.get_errors());
    assert!(
        tree.get_red_root()
            .descendants()
            .any(|node| { CppSyntaxKind::from(node.kind()) == CppSyntaxKind::AsmStat }),
        "the payload is an asm statement"
    );
}

/// **The MSVC constructs that used to be gaps** — structured exception handling and `__interface`.
///
/// ```text
///   __try { } __except (1) { }     a block and a handler, like `try`/`catch` — the filter is an expression
///   __try { } __finally { }        the other handler, with no filter at all
///   __interface I : IUnknown { };  a class key spelled as an identifier: name, base clause, body
/// ```
///
/// All three are written by every Windows driver and by MSVC's own headers. `__try`, `__except` and `__interface`
/// are identifiers rather than keywords, so each is recognised by its spelling — the reading `catch` already gets.
#[test]
fn the_msvc_gaps_are_named() {
    assert_all_parse(
        "MSVC gaps",
        &[
            ("__try/__except", "void f() { __try { } __except (1) { } }"),
            ("__try/__finally", "void f() { __try { } __finally { } }"),
            (
                "__interface",
                "__interface I : IUnknown { virtual void f() = 0; };",
            ),
        ],
    );
}

/// **A definition whose head and first parameter are both `::`-qualified** — MSVC's `vccorlib.h` writes every `Guid`
/// member that way:
///
/// ```cpp
/// inline bool ::Platform::Guid::Equals(::Platform::Guid __guidArg) { … }
/// ```
///
/// The specifier sequence joined the whole qualified name into the type (`starts_an_out_of_class_member` only knew a
/// leading *identifier*), so the declarator named nothing and the `(` was read as a direct-initialiser — which failed
/// at the parameter's own `::` and cost the declaration. Measured before: 11 errors in `vccorlib.h` on the sweep, and
/// after: none (`docs/worklog.md`).
///
/// The check is on the **shape of the declaration**, not on the error count alone: a declaration read as a
/// type-plus-initialiser can be error-free in the shapes where the initializer parses, and the parameter list is what a
/// reader loses. (`CppDeclaration::get_name_text` answers the *first* segment of a qualified declarator — `Platform`
/// here — which is a property of that accessor and not of this fix; the analysis layer's fact says `Equals` in
/// `::Platform::Guid`, measured with `inspect facts`.)
#[test]
fn a_definition_whose_head_is_globally_qualified_keeps_its_parameter_list() {
    use cpp_parser::CppAstNode;

    let text = "inline bool ::Platform::Guid::Equals(::Platform::Guid g) { return true; }\n";
    let tree = common::parse_with_directives(text, ParserConfig::default());
    assert!(
        tree.get_errors().is_empty(),
        "the definition parses: {:?}",
        tree.get_errors()
    );
    let declarations: Vec<String> = tree
        .get_red_root()
        .descendants()
        .filter_map(CppDeclaration::cast)
        .map(|declaration| declaration.syntax().text().to_string())
        .collect();
    assert!(
        declarations
            .iter()
            .any(|text| text.contains("Equals(::Platform::Guid g)")),
        "the parameter list belongs to the declaration: {declarations:?}"
    );
}

/// **A template-id as the first segment of an out-of-class name.** The `::` comes after `<…>`, not after the
/// identifier, so a lookahead that stopped at `<` never saw the qualifier and left the whole name in the type.
#[test]
fn a_template_id_qualified_definition_keeps_its_declarator() {
    use cpp_parser::{CppAstNode, CppSyntaxKind};

    let text = "template <typename T>\nstd::size_t Widget<T>::compute(const T* p) { return 0; }\n";
    let tree = common::parse_with_directives(text, ParserConfig::default());
    assert!(
        tree.get_errors().is_empty(),
        "the definition parses: {:?}",
        tree.get_errors()
    );
    let declarations: Vec<String> = tree
        .get_red_root()
        .descendants()
        .filter_map(CppDeclaration::cast)
        .map(|declaration| declaration.syntax().text().to_string())
        .collect();
    assert!(
        declarations
            .iter()
            .any(|text| text.contains("Widget<T>::compute(const T* p)")),
        "the declarator keeps the qualified name and its parameter list: {declarations:?}"
    );
    let root = tree.get_red_root();
    let specifiers: Vec<String> = root
        .descendants()
        .filter(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::DeclSpecifierSeq)
        .map(|node| node.text().to_string())
        .collect();
    assert!(
        specifiers.iter().any(|text| text.trim() == "std::size_t"),
        "the return type is the whole specifier: {specifiers:?}"
    );
    assert!(
        specifiers
            .iter()
            .all(|text| !text.contains("Widget<T>::compute")),
        "the qualified declarator is not part of the type: {specifiers:?}"
    );
    assert!(
        root.descendants().any(|node| {
            CppSyntaxKind::from(node.kind()) == CppSyntaxKind::Declarator
                && node
                    .text()
                    .to_string()
                    .contains("Widget<T>::compute(const T* p)")
        }),
        "a Declarator owns the qualified name: {:?}",
        declarations
    );
}

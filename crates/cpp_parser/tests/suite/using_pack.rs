//! **A pack expansion of a using-declaration** — `using Bases::id...;`, C++26's form.
//!
//! The report this file answers: every parameter and local written below such a declaration had no hover at all. The
//! read failed at the `...` and the recovery took the class body with it, so the declaration after the `using` was
//! filed **inside** the struct — and every scope below it lost its bindings.
//!
//! The shape is three characters longer than the one the branch above it already read (`using ns::f;`), which is why
//! it went unnoticed: the window that reads a qualified name as **one** name matched, and then the `;` it expected was
//! a `...`.

use crate::common;
use cpp_parser::CppSyntaxTree;
use cpp_parser::{CppSyntaxKind, ParserConfig};

/// How many nodes of a kind the tree holds.
fn count_of(tree: &CppSyntaxTree, kind: CppSyntaxKind) -> usize {
    tree.get_red_root()
        .descendants()
        .filter(|node| CppSyntaxKind::from(node.kind()) == kind)
        .count()
}

/// **The declaration parses, and so does everything after it.** A parse that reports nothing is the only result this
/// shape may have — a silent recovery is what hid the defect.
#[test]
fn a_using_pack_expansion_parses_cleanly() {
    let source = "\
template <class... Bases>
struct Combined : Bases... {
    using Bases::id...;
    using Bases::Bases...;
};

int probe() {
    int value = 1;
    return value;
}
";
    let tree = common::parse_with_directives(source, ParserConfig::default());

    assert_eq!(
        tree.to_source_text(),
        source,
        "the parse must stay lossless"
    );
    assert_eq!(tree.get_errors(), [], "this is legal C++");

    assert_eq!(
        count_of(&tree, CppSyntaxKind::UsingDecl),
        2,
        "both `using` declarations are read as one"
    );
}

/// **A declaration below the pack expansion is at file scope, not inside the struct.** The failure mode was not a
/// diagnostic — it was a silent nesting: `probe` was a member of `Combined`, so nothing after the `using` had the
/// scope it was written in.
#[test]
fn the_declaration_after_it_is_not_swallowed_by_the_struct() {
    let source = "\
template <class... Bases>
struct Combined : Bases... {
    using Bases::id...;
};

int probe() {
    int value = 1;
    return value;
}
";
    let tree = common::parse_with_directives(source, ParserConfig::default());

    let probe = tree
        .get_red_root()
        .descendants()
        .find(|node| {
            CppSyntaxKind::from(node.kind()) == CppSyntaxKind::Declaration
                && node
                    .text()
                    .to_string()
                    .trim_start()
                    .starts_with("int probe")
        })
        .expect("`probe` is a declaration of its own");

    let mut parent = probe.parent();
    while let Some(node) = parent {
        assert!(
            !matches!(
                CppSyntaxKind::from(node.kind()),
                CppSyntaxKind::StructDef | CppSyntaxKind::ClassDef
            ),
            "`probe` is swallowed by the struct above it: `{}`",
            node.text()
        );
        parent = node.parent();
    }
}

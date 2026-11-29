//! **What a template parameter is called** — the name a hover card's head renders with.
//!
//! `std::size_t... I` is a non-type parameter whose name is written **after** its type, and the first name in the
//! parameter's subtree is the type's `std`. The card rendered `template <class Function, class Tuple, ... std>`, so
//! the parameter was `std` and the pack's dots stood where its type should be.

use cpp_parser::{
    CppAstNode, CppDeclaration, CppParser, CppTemplateDecl, CppTranslationUnit, ParserConfig,
};

/// The names of the template parameters of the file's first declaration.
fn parameter_names(source: &str) -> Vec<String> {
    let tree = CppParser::parse(source, ParserConfig::default());
    assert_eq!(tree.get_errors(), [], "the fixture must parse cleanly");
    let unit = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
    let declaration = unit
        .get_declarations()
        .next()
        .expect("a declaration at file scope");
    let head = declaration
        .child::<CppTemplateDecl>()
        .expect("the declaration is a template");
    head.get_param_list()
        .expect("a template parameter list")
        .get_params()
        .map(|parameter| {
            parameter
                .get_name()
                .map(|name| name.get_name_text().to_string())
                .unwrap_or_default()
        })
        .collect()
}

/// **A non-type parameter names itself after its type.** The shape from the report: `std::size_t... I`.
#[test]
fn a_non_type_parameter_names_itself_after_its_type() {
    assert_eq!(
        parameter_names(
            "template <class Function, class Tuple, std::size_t... I>\nvoid walk(Function, Tuple, std::index_sequence<I...>);\n"
        ),
        ["Function", "Tuple", "I"]
    );
}

/// **A type parameter still names itself first** — before its default, and before the names in that default.
#[test]
fn a_type_parameter_and_a_default_still_name_themselves_first() {
    assert_eq!(
        parameter_names(
            "template <typename Alloc = std::allocator<int>, class... Args>\nvoid build(Alloc, Args...);\n"
        ),
        ["Alloc", "Args"]
    );
}

/// **A non-type parameter with a default names itself before the default's own names.** `int N = sizeof(T)` is `N`,
/// and `T` is the default's question.
#[test]
fn a_non_type_parameter_with_a_default_names_itself() {
    assert_eq!(
        parameter_names("template <class T, int N = sizeof(T)>\nvoid fill(int (&values)[N]);\n"),
        ["T", "N"]
    );
}

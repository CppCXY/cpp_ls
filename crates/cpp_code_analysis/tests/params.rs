//! Parameter facts are the CST-side input to overload ranking; these tests pin that no parameter list text is parsed.

use cpp_code_analysis::index::params::parameter_facts_of;
use cpp_code_analysis::index::types::TypeStore;
use cpp_code_analysis::sema::overload::parameters_in_facts;
use cpp_parser::{CppAstNode, CppParam, CppParamList, CppParser, ParserConfig};

fn facts(
    source: &str,
) -> (
    cpp_parser::CppSyntaxTree,
    Vec<cpp_code_analysis::index::params::ParameterFact>,
) {
    let tree = CppParser::parse(source, ParserConfig::default());
    let list = tree
        .get_red_root()
        .descendants()
        .find_map(CppParamList::cast)
        .expect("a parameter list");
    (tree, parameter_facts_of(&list))
}

#[test]
fn parameter_types_come_from_each_cpp_param() {
    let (tree, mut facts) = facts("void f(int a, std::pair<int, int> p, double... rest);\n");
    let mut types = TypeStore::new();
    for fact in &mut facts {
        let node = fact
            .declaration
            .to_node_from_root(&tree.get_red_root())
            .expect("the parameter node");
        let parameter = CppParam::cast(node).expect("typed parameter");
        fact.type_of = types.intern_spelling(&parameter.get_type_text());
    }
    let (parameters, variadic) = parameters_in_facts(&facts, &types, false);
    assert_eq!(parameters, vec!["int", "std::pair<int, int>", "double"]);
    assert!(variadic);
}

#[test]
fn a_c_style_ellipsis_is_reported_by_the_list_flag() {
    let (_tree, facts) = facts("void f(const char* format, ...);\n");
    let mut types = TypeStore::new();
    let mut facts = facts;
    facts[0].type_of = types.intern_spelling("const char*");
    let (parameters, variadic) = parameters_in_facts(&facts, &types, true);
    assert_eq!(parameters, vec!["const char*"]);
    assert!(variadic);
}

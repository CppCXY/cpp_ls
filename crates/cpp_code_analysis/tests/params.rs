//! Parameter facts are the CST-side input to overload ranking; these tests pin that no parameter list text is parsed.
//!
//! **The lowering is structural, and these tests say so**: a parameter's type comes from its own `CppParam` — the
//! specifier sequence plus the declarator the tree already separates — is interned as a `Type`, and is resolved back
//! to a `ComputedType` by `parameters_in_facts`. The assertions are on the **structure** (a class name, a template
//! argument count, a reference to a parameter), not on a spelling the fact would have had to record.

use cpp_code_analysis::cache::summary::DeclaredType;
use cpp_code_analysis::index::params::parameter_facts_of;
use cpp_code_analysis::index::types::{ComputedType, PrimaryType, TypeStore};
use cpp_code_analysis::sema;
use cpp_code_analysis::sema::overload::parameters_in_facts;
use cpp_parser::{CppAstNode, CppParam, CppParamList, CppParser, ParserConfig};

/// One declaration's parameter list, lowered into a fresh store — the way
/// `sema::declarations::DeclarationFacts::fact_for` lowers it.
fn lowered(source: &str) -> (TypeStore, Vec<ComputedType>, bool) {
    let tree = CppParser::parse(source, ParserConfig::default());
    let root = tree.get_red_root();
    let list = root
        .descendants()
        .find_map(CppParamList::cast)
        .expect("a parameter list");
    let mut facts = parameter_facts_of(&list);
    let mut types = TypeStore::new();
    for fact in &mut facts {
        let node = fact
            .declaration
            .to_node_from_root(&root)
            .expect("the parameter node");
        let parameter = CppParam::cast(node).expect("typed parameter");
        let written = sema::types::type_of_a_parameter(&parameter)
            .expect("a parameter has a type this layer can read");
        fact.type_of = DeclaredType::Stored(types.intern_type(&written));
    }
    let (parameters, variadic) = parameters_in_facts(&facts, &types, list.is_variadic());
    (types, parameters, variadic)
}

#[test]
fn parameter_types_come_from_each_cpp_param() {
    let (_types, parameters, variadic) =
        lowered("void f(int a, std::pair<int, int> p, double... rest);\n");
    assert_eq!(parameters.len(), 3, "one type per parameter");
    assert!(
        matches!(
            &parameters[0],
            ComputedType::Primary(PrimaryType::Int)
        ),
        "`int a` is an `int`, and the name is not part of it: {:?}",
        parameters[0]
    );
    assert_eq!(
        parameters[1].class_name(),
        Some("std::pair"),
        "`std::pair<int, int> p` is the class `std::pair` with two arguments: {:?}",
        parameters[1]
    );
    assert_eq!(
        parameters[1].arguments().len(),
        2,
        "neither the name nor the comma split the arguments"
    );
    assert!(
        matches!(
            &parameters[2],
            ComputedType::Primary(PrimaryType::Double)
        ),
        "a pack is ranked by its element type: {:?}",
        parameters[2]
    );
    assert!(variadic, "a pack parameter makes the list variadic");
}

#[test]
fn a_c_style_ellipsis_is_reported_by_the_list_flag() {
    let (_types, parameters, variadic) = lowered("void f(const char* format, ...);\n");
    assert_eq!(
        parameters.len(),
        1,
        "the trailing ellipsis is not a parameter"
    );
    assert!(
        matches!(
            &parameters[0],
            ComputedType::Pointer(pointee)
                if matches!(&**pointee, ComputedType::Qualified(qualified) if qualified.is_const)
        ),
        "`const char* format` is a pointer to a const `char`: {:?}",
        parameters[0]
    );
    assert!(variadic, "the list-level `...` is the caller's flag");
}

/// **A parameter written with the declaration's template parameter is structured as one** — the step
/// `sema::declarations::fact_for` performs before interning, pinned on the computation side.
#[test]
fn a_parameter_written_with_a_template_parameter_is_structured_as_one() {
    let tree = CppParser::parse("void f(T&& value);\n", ParserConfig::default());
    let root = tree.get_red_root();
    let list = root
        .descendants()
        .find_map(CppParamList::cast)
        .expect("a parameter list");
    let mut facts = parameter_facts_of(&list);
    let node = facts[0]
        .declaration
        .to_node_from_root(&root)
        .expect("the parameter node");
    let parameter = CppParam::cast(node).expect("typed parameter");
    let written = sema::types::type_of_a_parameter(&parameter).expect("a parameter type");
    let written = sema::types::with_template_parameters(written, &["T".to_string()]);
    let mut types = TypeStore::new();
    facts[0].type_of = DeclaredType::Stored(types.intern_type(&written));

    let (parameters, variadic) = parameters_in_facts(&facts, &types, false);
    assert_eq!(parameters.len(), 1);
    assert!(
        matches!(
            &parameters[0],
            ComputedType::Reference { to, rvalue: true }
                if matches!(&**to, ComputedType::TemplateParameter(name) if name == "T")
        ),
        "`T&&` is a reference to the template parameter, not to a class called `T`: {:?}",
        parameters[0]
    );
    assert!(!variadic, "`T&&` is not a pack");
}

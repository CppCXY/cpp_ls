//! **Parameters as facts, built from the CST once.**
//!
//! A declaration's parameters are not text. The tree already has a `CppParam` for each one, the parameter's name, its
//! declarator, its default-value initializer and whether it is a pack. This module turns those nodes into storage
//! facts; no query may parse a parameter list again.
//!
//! The type of a parameter is a [`TypeId`] in the target schema. Until the CST type-lowering lands it is
//! [`TypeId::NONE`]; the field is deliberately an ID rather than a spelling, so adding the lowering is not a schema
//! change to every consumer.
use cpp_parser::CppAstNode;
use cpp_parser::CppInitializer;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::CppSyntaxId;
use cpp_parser::CppTokenKind;
use smol_str::SmolStr;

use super::types::TypeId;

/// **One parameter, as the CST declares it.** The declaration/default are `SyntaxId`s, not text; a default value can
/// be any expression (`std::map<int, int>{…}`, a lambda call, `sizeof(T) * 2`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParameterFact {
    pub name: Option<SmolStr>,
    /// The `Parameter` node itself. Resolving it gives the source spelling and the declaration's own ranges.
    pub declaration: CppSyntaxId,
    /// The initializer expression after `=`, when one is written.
    pub default_value: Option<CppSyntaxId>,
    /// A parameter pack / ellipsis parameter.
    pub pack: bool,
    /// Filled by the CST type lowering; `NONE` until that phase lands.
    pub type_of: TypeId,
}

/// **Read every parameter from a real `CppParamList`.** This is the only reader a fact builder calls.
pub fn parameter_facts_of(list: &CppParamList) -> Vec<ParameterFact> {
    list.get_params().map(fact_of).collect()
}

fn fact_of(parameter: CppParam) -> ParameterFact {
    let default_value = parameter
        .get_default_value()
        .map(|initializer: CppInitializer| CppSyntaxId::from_node(initializer.syntax()));

    ParameterFact {
        name: parameter.get_name_text().map(SmolStr::from),
        declaration: CppSyntaxId::from_node(parameter.syntax()),
        default_value,
        pack: parameter
            .syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Ellipsis),
        type_of: TypeId::NONE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_parser::{CppParser, ParserConfig};

    fn parameters(source: &str) -> Vec<ParameterFact> {
        let tree = CppParser::parse(source, ParserConfig::default());
        let list = tree
            .get_red_root()
            .descendants()
            .find_map(CppParamList::cast)
            .expect("a parameter list");
        parameter_facts_of(&list)
    }

    #[test]
    fn names_defaults_and_packs_come_from_the_tree() {
        let facts =
            parameters("void f(int a, std::map<int, int> m = {{1, 2}}, auto... rest, ...);\n");
        assert_eq!(
            facts.len(),
            3,
            "the trailing ellipsis is a token, not a CppParam"
        );
        assert_eq!(facts[0].name.as_deref(), Some("a"));
        assert!(facts[0].default_value.is_none());
        assert_eq!(facts[1].name.as_deref(), Some("m"));
        assert!(
            facts[1].default_value.is_some(),
            "a braced default is an initializer node, not a string"
        );
        assert_eq!(facts[2].name.as_deref(), Some("rest"));
        assert!(facts[2].pack);
        assert_eq!(
            facts[2].type_of,
            TypeId::NONE,
            "until the type lowering lands"
        );
    }

    #[test]
    fn an_unnamed_parameter_keeps_its_node() {
        let facts = parameters("void f(int);\n");
        assert_eq!(facts.len(), 1);
        assert!(facts[0].name.is_none());
        assert!(!facts[0].declaration.get_range().is_empty());
    }
}

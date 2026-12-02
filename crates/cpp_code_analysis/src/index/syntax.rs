//! **Syntax handles that can cross a fact boundary.**
//!
//! A fact must not store text for a default argument, a requires-clause or a declarator: the CST already has the node,
//! and re-parsing the text is a second grammar. This module is the resolution layer for the handle that replaces the
//! text.
//!
//! The stored handle is the parser's [`CppSyntaxId`] — `(kind, TextRange)` — and a resolver is the tree it belongs to:
//!
//! ```text
//!   fact: SyntaxId  ──► FileSyntax (root + generation) ──► CppSyntaxNode
//!                                                          ├─ CppParam
//!                                                          ├─ CppInitializer
//!                                                          └─ CppRequiresClause
//! ```
//!
//! A resolver never parses. If the tree is not available the answer is `None`; the caller must report `Unknown`, not
//! manufacture a fragment.
use std::path::Path;

use cpp_parser::CppAstNode;
use cpp_parser::CppInitializer;
use cpp_parser::CppParam;
use cpp_parser::CppRequiresClause;
use cpp_parser::CppSyntaxId;
use cpp_parser::CppSyntaxNode;

/// The stored syntax handle. Kept as an alias so the rest of the refactor can speak `SyntaxId` without wrapping a
/// transparent value.
pub type SyntaxId = CppSyntaxId;

/// **A tree a `SyntaxId` can be resolved against.** The implementation is a parsed file and its generation; it does
/// not own the tree, so a fact cannot accidentally keep a file alive.
pub trait SyntaxResolver {
    fn resolve_syntax(&self, id: SyntaxId) -> Option<CppSyntaxNode>;

    fn resolve_parameter(&self, id: SyntaxId) -> Option<CppParam> {
        CppParam::cast(self.resolve_syntax(id)?)
    }

    fn resolve_initializer(&self, id: SyntaxId) -> Option<CppInitializer> {
        CppInitializer::cast(self.resolve_syntax(id)?)
    }

    fn resolve_requires(&self, id: SyntaxId) -> Option<CppRequiresClause> {
        CppRequiresClause::cast(self.resolve_syntax(id)?)
    }
}

/// A parsed file's root, as a resolver. The generation/content check belongs to the caller that owns the file.
pub struct FileSyntax<'a> {
    path: &'a Path,
    root: &'a CppSyntaxNode,
}

impl<'a> FileSyntax<'a> {
    pub fn new(path: &'a Path, root: &'a CppSyntaxNode) -> FileSyntax<'a> {
        FileSyntax { path, root }
    }

    pub fn path(&self) -> &Path {
        self.path
    }
}

impl SyntaxResolver for FileSyntax<'_> {
    fn resolve_syntax(&self, id: SyntaxId) -> Option<CppSyntaxNode> {
        id.to_node_from_root(self.root)
    }
}

/// Resolve one parameter against a root without constructing a resolver, for the callers that already have the node.
pub fn resolve_parameter(root: &CppSyntaxNode, id: SyntaxId) -> Option<CppParam> {
    CppParam::cast(id.to_node_from_root(root)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_parser::{CppParamList, CppParser, ParserConfig};

    #[test]
    fn a_parameter_id_resolves_to_the_typed_node() {
        let tree = CppParser::parse(
            "void f(int a, std::map<int, int> m = {{1, 2}});\n",
            ParserConfig::default(),
        );
        let root = tree.get_red_root();
        let list = root
            .descendants()
            .find_map(CppParamList::cast)
            .expect("a parameter list");
        let parameter = list.get_params().next().expect("the first parameter");
        let id = CppSyntaxId::from_node(parameter.syntax());
        let resolved = resolve_parameter(&root, id).expect("resolves");
        assert_eq!(resolved.get_name_text().as_deref(), Some("a"));

        let resolver = FileSyntax::new(Path::new("/p/a.cpp"), &root);
        assert_eq!(resolver.path(), Path::new("/p/a.cpp"));
        assert!(resolver.resolve_parameter(id).is_some());
    }

    #[test]
    fn a_default_initializer_resolves_without_text() {
        let tree = CppParser::parse(
            "void f(std::map<int, int> m = {{1, 2}});\n",
            ParserConfig::default(),
        );
        let root = tree.get_red_root();
        let list = root
            .descendants()
            .find_map(CppParamList::cast)
            .expect("a parameter list");
        let initializer = list
            .get_params()
            .next()
            .and_then(|parameter| parameter.get_default_value())
            .expect("the default");
        let id = CppSyntaxId::from_node(initializer.syntax());
        assert!(
            FileSyntax::new(Path::new("/p/a.cpp"), &root)
                .resolve_initializer(id)
                .is_some()
        );
    }
}

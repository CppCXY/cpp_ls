//! Expression nodes.
//!
//! C++ expressions form a deep nesting of *forms* rather than a single `Expr` node kind with an
//! operator field: `a + b` is a `BinaryExpr` whose children are two expressions, `f(x)` is a
//! `CallExpr` whose first child is the callee. That makes the tree easy to walk structurally, which
//! is what an editor wants — "give me everything inside this call's arguments" is a child query, not
//! a re-parse.
//!
//! [`CppExpr`] is the sum type over all of them. Its `cast` is what makes
//! [`CppAstNode::child`] work for expressions, so every node kind that can appear in expression
//! position has to be listed there.

use super::CppCompoundStat;
use super::CppParamList;
use super::CppTemplateArgList;
use crate::syntax;
use crate::{
    CppSyntaxNode,
    kind::{CppKind, CppSyntaxKind, CppTokenKind},
    syntax::traits::{CppAstChildren, CppAstNode, CppAstToken},
};

use super::{CppDeclaration, CppDeclarator, CppRequiresExpr, CppTypeId};
use crate::syntax::node::token::{CppLiteralToken, CppNameToken, CppOperatorToken};

/// Any expression.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CppExpr {
    LiteralExpr(CppLiteralExpr),
    NameExpr(CppNameExpr),
    ParenExpr(CppParenExpr),
    UnaryExpr(CppUnaryExpr),
    BinaryExpr(CppBinaryExpr),
    TernaryExpr(CppTernaryExpr),
    CallExpr(CppCallExpr),
    IndexExpr(CppIndexExpr),
    MemberExpr(CppMemberExpr),
    /// `(int)x` and the named casts — see [`CppCastExpr`].
    CastExpr(CppCastExpr),
    InitListExpr(CppInitListExpr),
    DesignatedInitExpr(CppDesignatedInitExpr),
    LambdaExpr(CppLambdaExpr),
    ThisExpr(CppThisExpr),
    /// A C11 generic selection — `_Generic(x, int: "int", default: "other")`.
    GenericSelectionExpr(CppGenericSelectionExpr),
    /// A `new` expression: `new T(1)`.
    NewExpr(CppNewExpr),
    /// A `throw` expression: `throw x`, `throw`.
    ThrowExpr(CppThrowExpr),
    /// `sizeof(T)` and `sizeof value`.
    SizeofExpr(CppSizeofExpr),
    /// `typeid(T)`.
    TypeidExpr(CppTypeidExpr),
    /// A fold expression: `(args + ...)`.
    FoldExpr(CppFoldExpr),
    /// A pack expansion: `args...`.
    PackExpansionExpr(CppPackExpansionExpr),
    /// **Pack indexing** (C++26): `pack...[index]`.
    PackIndexingExpr(CppPackIndexingExpr),
    /// A requires-expression: a question about a type.
    RequiresExpr(CppRequiresExpr),
    /// **A reflection** (C++26, P2996): `^^T` — a `std::meta::info` representing `T`.
    ReflectExpr(CppReflectExpr),
    /// **A splice** (C++26, P2996): `[: r :]` — where a reflection stands, what it represents stands.
    SpliceExpr(CppSpliceExpr),
    /// An expression the parser could not classify, kept so the tree stays lossless.
    ErrorNode(CppUnknownExpr),
}

impl CppAstNode for CppExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        match self {
            CppExpr::LiteralExpr(node) => node.syntax(),
            CppExpr::NameExpr(node) => node.syntax(),
            CppExpr::ParenExpr(node) => node.syntax(),
            CppExpr::UnaryExpr(node) => node.syntax(),
            CppExpr::BinaryExpr(node) => node.syntax(),
            CppExpr::TernaryExpr(node) => node.syntax(),
            CppExpr::CallExpr(node) => node.syntax(),
            CppExpr::IndexExpr(node) => node.syntax(),
            CppExpr::MemberExpr(node) => node.syntax(),
            CppExpr::CastExpr(node) => node.syntax(),
            CppExpr::InitListExpr(node) => node.syntax(),
            CppExpr::DesignatedInitExpr(node) => node.syntax(),
            CppExpr::LambdaExpr(node) => node.syntax(),
            CppExpr::ThisExpr(node) => node.syntax(),
            CppExpr::ErrorNode(node) => node.syntax(),
            CppExpr::GenericSelectionExpr(node) => node.syntax(),
            CppExpr::NewExpr(node) => node.syntax(),
            CppExpr::ThrowExpr(node) => node.syntax(),
            CppExpr::SizeofExpr(node) => node.syntax(),
            CppExpr::TypeidExpr(node) => node.syntax(),
            CppExpr::FoldExpr(node) => node.syntax(),
            CppExpr::PackExpansionExpr(node) => node.syntax(),
            CppExpr::PackIndexingExpr(node) => node.syntax(),
            CppExpr::RequiresExpr(node) => node.syntax(),
            CppExpr::ReflectExpr(node) => node.syntax(),
            CppExpr::SpliceExpr(node) => node.syntax(),
        }
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::LiteralExpr
                | CppSyntaxKind::IdentifierExpr
                | CppSyntaxKind::NameExpr
                | CppSyntaxKind::ParenExpr
                | CppSyntaxKind::UnaryExpr
                | CppSyntaxKind::BinaryExpr
                | CppSyntaxKind::TernaryExpr
                | CppSyntaxKind::CallExpr
                | CppSyntaxKind::IndexExpr
                | CppSyntaxKind::MemberExpr
                | CppSyntaxKind::ArrowExpr
                | CppSyntaxKind::CastExpr
                | CppSyntaxKind::InitListExpr
                | CppSyntaxKind::DesignatedInitExpr
                | CppSyntaxKind::LambdaExpr
                | CppSyntaxKind::ClosureExpr
                | CppSyntaxKind::ThisExpr
                | CppSyntaxKind::GenericSelectionExpr
                | CppSyntaxKind::NewExpr
                | CppSyntaxKind::ThrowExpr
                | CppSyntaxKind::SizeofExpr
                | CppSyntaxKind::TypeidExpr
                | CppSyntaxKind::FoldExpr
                | CppSyntaxKind::PackExpansionExpr
                | CppSyntaxKind::PackIndexingExpr
                | CppSyntaxKind::RequiresExpr
                | CppSyntaxKind::ReflectExpr
                | CppSyntaxKind::SpliceExpr
                | CppSyntaxKind::ErrorNode
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        match CppSyntaxKind::from(syntax.kind()) {
            CppSyntaxKind::LiteralExpr => CppLiteralExpr::cast(syntax).map(CppExpr::LiteralExpr),
            CppSyntaxKind::IdentifierExpr | CppSyntaxKind::NameExpr => {
                CppNameExpr::cast(syntax).map(CppExpr::NameExpr)
            }
            CppSyntaxKind::ParenExpr => CppParenExpr::cast(syntax).map(CppExpr::ParenExpr),
            CppSyntaxKind::UnaryExpr => CppUnaryExpr::cast(syntax).map(CppExpr::UnaryExpr),
            CppSyntaxKind::BinaryExpr => CppBinaryExpr::cast(syntax).map(CppExpr::BinaryExpr),
            CppSyntaxKind::TernaryExpr => CppTernaryExpr::cast(syntax).map(CppExpr::TernaryExpr),
            CppSyntaxKind::CallExpr => CppCallExpr::cast(syntax).map(CppExpr::CallExpr),
            CppSyntaxKind::IndexExpr => CppIndexExpr::cast(syntax).map(CppExpr::IndexExpr),
            CppSyntaxKind::MemberExpr | CppSyntaxKind::ArrowExpr => {
                CppMemberExpr::cast(syntax).map(CppExpr::MemberExpr)
            }
            CppSyntaxKind::CastExpr => CppCastExpr::cast(syntax).map(CppExpr::CastExpr),
            CppSyntaxKind::InitListExpr => CppInitListExpr::cast(syntax).map(CppExpr::InitListExpr),
            CppSyntaxKind::DesignatedInitExpr => {
                CppDesignatedInitExpr::cast(syntax).map(CppExpr::DesignatedInitExpr)
            }
            CppSyntaxKind::LambdaExpr | CppSyntaxKind::ClosureExpr => {
                CppLambdaExpr::cast(syntax).map(CppExpr::LambdaExpr)
            }
            CppSyntaxKind::ThisExpr => CppThisExpr::cast(syntax).map(CppExpr::ThisExpr),
            CppSyntaxKind::GenericSelectionExpr => {
                CppGenericSelectionExpr::cast(syntax).map(CppExpr::GenericSelectionExpr)
            }
            CppSyntaxKind::NewExpr => CppNewExpr::cast(syntax).map(CppExpr::NewExpr),
            CppSyntaxKind::ThrowExpr => CppThrowExpr::cast(syntax).map(CppExpr::ThrowExpr),
            CppSyntaxKind::SizeofExpr => CppSizeofExpr::cast(syntax).map(CppExpr::SizeofExpr),
            CppSyntaxKind::TypeidExpr => CppTypeidExpr::cast(syntax).map(CppExpr::TypeidExpr),
            CppSyntaxKind::FoldExpr => CppFoldExpr::cast(syntax).map(CppExpr::FoldExpr),
            CppSyntaxKind::PackExpansionExpr => {
                CppPackExpansionExpr::cast(syntax).map(CppExpr::PackExpansionExpr)
            }
            CppSyntaxKind::PackIndexingExpr => {
                CppPackIndexingExpr::cast(syntax).map(CppExpr::PackIndexingExpr)
            }
            CppSyntaxKind::RequiresExpr => CppRequiresExpr::cast(syntax).map(CppExpr::RequiresExpr),
            CppSyntaxKind::ReflectExpr => CppReflectExpr::cast(syntax).map(CppExpr::ReflectExpr),
            CppSyntaxKind::SpliceExpr => CppSpliceExpr::cast(syntax).map(CppExpr::SpliceExpr),
            CppSyntaxKind::ErrorNode => CppUnknownExpr::cast(syntax).map(CppExpr::ErrorNode),
            _ => None,
        }
    }
}

/// A `new` expression: `new T(1)`, `new T[4]`, `new (buffer) T`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppNewExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppNewExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::NewExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// A `throw` expression: `throw x;`, `throw;`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppThrowExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppThrowExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ThrowExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// A `sizeof` expression: `sizeof(T)`, `sizeof value`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppSizeofExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppSizeofExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::SizeofExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// A `typeid` expression: `typeid(T)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTypeidExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTypeidExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TypeidExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// A pack expansion: `args...`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppPackExpansionExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppPackExpansionExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::PackExpansionExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// **Pack indexing**: `pack...[index]` (C++26, P2662).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppPackIndexingExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppPackIndexingExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::PackIndexingExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// An expression that can name something: the left-hand side of an assignment, and the target of a
/// "go to definition".
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CppVarExpr {
    NameExpr(CppNameExpr),
    IndexExpr(CppIndexExpr),
    MemberExpr(CppMemberExpr),
}

impl CppAstNode for CppVarExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        match self {
            CppVarExpr::NameExpr(node) => node.syntax(),
            CppVarExpr::IndexExpr(node) => node.syntax(),
            CppVarExpr::MemberExpr(node) => node.syntax(),
        }
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::IdentifierExpr
                | CppSyntaxKind::NameExpr
                | CppSyntaxKind::IndexExpr
                | CppSyntaxKind::MemberExpr
                | CppSyntaxKind::ArrowExpr
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        match CppSyntaxKind::from(syntax.kind()) {
            CppSyntaxKind::IdentifierExpr | CppSyntaxKind::NameExpr => {
                CppNameExpr::cast(syntax).map(CppVarExpr::NameExpr)
            }
            CppSyntaxKind::IndexExpr => CppIndexExpr::cast(syntax).map(CppVarExpr::IndexExpr),
            CppSyntaxKind::MemberExpr | CppSyntaxKind::ArrowExpr => {
                CppMemberExpr::cast(syntax).map(CppVarExpr::MemberExpr)
            }
            _ => None,
        }
    }
}

impl From<CppVarExpr> for CppExpr {
    fn from(expr: CppVarExpr) -> Self {
        match expr {
            CppVarExpr::NameExpr(node) => CppExpr::NameExpr(node),
            CppVarExpr::IndexExpr(node) => CppExpr::IndexExpr(node),
            CppVarExpr::MemberExpr(node) => CppExpr::MemberExpr(node),
        }
    }
}

/// A literal: number, character, string, boolean or `nullptr`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppLiteralExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppLiteralExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::LiteralExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppLiteralExpr {
    pub fn get_literal_token(&self) -> Option<CppLiteralToken> {
        self.token()
    }

    /// The literal as written, including any suffix. No interpretation: whether `1'000` is 1000 or
    /// something else is the semantic layer's business.
    pub fn get_literal_text(&self) -> Option<String> {
        self.get_literal_token()
            .map(|it| it.get_literal_text().to_string())
    }

    pub fn is_null_literal(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| {
                matches!(
                    token.kind(),
                    CppKind::Token(CppTokenKind::NullptrKeyword)
                        | CppKind::Token(CppTokenKind::NullptrLiteral)
                )
            })
    }

    pub fn is_bool_literal(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| {
                matches!(
                    token.kind(),
                    CppKind::Token(CppTokenKind::TrueKeyword)
                        | CppKind::Token(CppTokenKind::FalseKeyword)
                        | CppKind::Token(CppTokenKind::BoolLiteral)
                )
            })
    }
}

/// A name used as an expression: `foo`, `ns::foo`, `Foo<int>`, `operator+`.
///
/// This is also the node the parser produces for a *type* name, because without a symbol table the
/// two are the same shape. A consumer that needs to tell them apart has to look at the parent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppNameExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppNameExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::IdentifierExpr | CppSyntaxKind::NameExpr
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppNameExpr {
    /// The identifier this name refers to.
    ///
    /// For a qualified name (`ns::foo`) this is the *first* identifier, and for
    /// [`CppNameExpr::get_last_name_token`] the last. Both are useful: the first is what the name
    /// starts with, the last is the entity being named.
    pub fn get_name_token(&self) -> Option<CppNameToken> {
        self.token()
    }

    pub fn get_last_name_token(&self) -> Option<CppNameToken> {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .filter_map(CppNameToken::cast)
            .last()
    }

    pub fn get_name_text(&self) -> Option<String> {
        self.get_name_token()
            .map(|it| it.get_name_text().to_string())
    }

    /// The whole name as written, without whitespace: `std::vector<int>`.
    ///
    /// Taken from the node's text rather than from its direct tokens, because a template-id carries
    /// a `TemplateArgumentList` *node*: walking tokens alone would drop `<int>` and report plain
    /// `std::vector` for a name that is not plain at all.
    pub fn get_qualified_name(&self) -> String {
        self.syntax()
            .text()
            .to_string()
            .chars()
            .filter(|it| !it.is_whitespace())
            .collect()
    }

    /// **The qualified name without its trailing template argument list** — `std::vector<int>` is `std::vector`.
    ///
    /// The typed answer the type layer asks for: the argument list is a child node of this name, so it is skipped
    /// structurally instead of cutting the text at a `<` that may belong to a nested name.
    pub fn get_qualified_name_without_arguments(&self) -> String {
        let mut out = String::new();
        for element in self.syntax().children_with_tokens() {
            match element {
                rowan::NodeOrToken::Node(node) => {
                    if CppSyntaxKind::from(node.kind()) == CppSyntaxKind::TemplateArgumentList {
                        continue;
                    }
                    out.push_str(&node.text().to_string());
                }
                rowan::NodeOrToken::Token(token) => out.push_str(token.text()),
            }
        }
        out.chars().filter(|it| !it.is_whitespace()).collect()
    }

    /// **The trailing template argument list of this name**, when it writes one.
    pub fn get_template_arguments(&self) -> Option<CppTemplateArgList> {
        self.syntax()
            .children()
            .filter_map(CppTemplateArgList::cast)
            .last()
    }

    /// **The last identifier token whose text is `spelling`**, when the name writes one.
    ///
    /// A destructor's `~C` and an operator's `operator+` have no identifier equal to their spelling, and a caller that wants a
    /// range to highlight falls back to the node's own — which is the answer a member row with no label needs.
    pub fn get_identifier_token(&self, spelling: &str) -> Option<CppNameToken> {
        self.syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .filter_map(CppNameToken::cast)
            .filter(|token| token.get_name_text() == spelling)
            .last()
    }

    /// Is this a qualified name (`ns::foo`)?
    pub fn is_qualified(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::Scope))
    }

    /// The template argument lists in this name, for `Foo<int>`.
    pub fn get_template_arg_lists(&self) -> CppAstChildren<CppTemplateArgList> {
        self.children()
    }
}

/// A parenthesized expression. Also what the parser produces for an `if`/`while`/`switch`
/// condition, so check the parent before assuming it is an expression.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppParenExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppParenExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ParenExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppParenExpr {
    /// The expression inside the parentheses.
    pub fn get_expr(&self) -> Option<CppExpr> {
        self.child()
    }

    /// A declaration inside the parentheses, for `if (Foo* p = f())`.
    pub fn get_declaration(&self) -> Option<CppDeclaration> {
        self.child()
    }
}

/// **A cast**: `(int)x`, `(Widget*)p`, and the C++ named casts, which the parser also builds as `CastExpr`.
///
/// # Why this type exists at all
///
/// It did not, and the omission was silent: `CppExpr`'s `can_cast` had no `CastExpr` kind, so
/// [`CppCallExpr::get_args`] — which is `children::<CppExpr>()` — **dropped every cast from an argument list**.
/// `three((int)x, 2, 3)` then counted two arguments, and `argument-count` reported a call that passes three as
/// "needs 3 argument(s) and this call passes fewer". Measured on neovim's `arglist.c`
/// (`do_arg_all((int)eap->line2, eap->forceit, eap->cmdidx == CMD_drop)`) — the one remaining finding in that file
/// after the language and parser fixes, and a false one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppCastExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppCastExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::CastExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppCastExpr {
    /// What is being cast.
    pub fn get_operand(&self) -> Option<CppExpr> {
        self.children::<CppExpr>().next()
    }

    /// The type it is cast to, when the parser recorded one: `(int)` in `(int)x`, and no type for
    /// `static_cast<int>(x)` — that spelling carries a template-argument list instead.
    pub fn get_type_id(&self) -> Option<CppTypeId> {
        self.child()
    }

    /// **Is this the C-style spelling** — `(T)expr`, which opens with its `(`?
    ///
    /// The named casts open with their keyword (`static_cast<…>`), so the first non-trivia token is the whole difference — and
    /// asking it here is what keeps a caller from trimming every token's text to find it.
    pub fn is_a_c_style_cast(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .find(|token| !syntax::is_trivia(CppTokenKind::from(token.kind())))
            .is_some_and(|token| CppTokenKind::from(token.kind()) == CppTokenKind::LeftParen)
    }
}

/// A unary expression: `-x`, `!flag`, `*ptr`, `&var`, `++i`, `i++`.
///
/// Prefix and postfix forms share this type; `is_prefix` tells them apart, which matters because
/// only the prefix form has the operator before its operand in the token stream.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppUnaryExpr {
    syntax: CppSyntaxNode,
}
impl CppAstNode for CppUnaryExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::UnaryExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppUnaryExpr {
    pub fn get_operator_token(&self) -> Option<CppOperatorToken> {
        self.token()
    }

    pub fn get_operator_text(&self) -> Option<String> {
        self.get_operator_token()
            .map(|it| it.get_operator_text().to_string())
    }

    /// The operand.
    pub fn get_operand(&self) -> Option<CppExpr> {
        self.child()
    }

    /// Is the operator written before its operand?
    /// **Is this a `delete` expression** — `delete p;` or `delete[] p;`?
    ///
    /// The keyword is a token of the unary expression, so the question is a token kind rather than the first token's text.
    pub fn is_delete(&self) -> bool {
        self.token_by_kind(CppTokenKind::DeleteKeyword).is_some()
    }

    pub fn is_prefix(&self) -> bool {
        let Some(operator) = self
            .syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .find(|token| !syntax::node::traits::is_trivia(token.kind().into()))
        else {
            return true;
        };
        let Some(operand) = self.get_operand() else {
            return true;
        };
        operator.text_range().start() < operand.syntax().text_range().start()
    }
}

/// A binary expression: `a + b`, `x == y`, `a && b`, and the member-access forms.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppBinaryExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppBinaryExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::BinaryExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppBinaryExpr {
    /// The left operand.
    pub fn get_lhs(&self) -> Option<CppExpr> {
        self.children().next()
    }

    /// The right operand.
    pub fn get_rhs(&self) -> Option<CppExpr> {
        self.children().nth(1)
    }

    pub fn get_operator_token(&self) -> Option<CppOperatorToken> {
        self.token()
    }

    pub fn get_operator_text(&self) -> Option<String> {
        self.get_operator_token()
            .map(|it| it.get_operator_text().to_string())
    }

    /// **The fold this binary expression writes**, when it writes one — `(values + ...)`.
    ///
    /// A fold's second operand is a `FoldExpr` node rather than an expression, so `get_rhs()` answers `None` for the shape and
    /// a caller would take it for a malformed expression.
    pub fn get_fold(&self) -> Option<CppFoldExpr> {
        self.children::<CppFoldExpr>().next()
    }
}

/// A fold's `...` — `(values + ...)`, `(… && predicates)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppFoldExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppFoldExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::FoldExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// A conditional expression: `cond ? a : b`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTernaryExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTernaryExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TernaryExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTernaryExpr {
    pub fn get_condition(&self) -> Option<CppExpr> {
        self.children().next()
    }

    pub fn get_then_expr(&self) -> Option<CppExpr> {
        self.children().nth(1)
    }

    pub fn get_else_expr(&self) -> Option<CppExpr> {
        self.children().nth(2)
    }
}

/// A function call: `f(x)`, `obj.method(x)`, `T{}`.
///
/// The callee is the first child expression, which is what a "go to definition" on a call site has
/// to resolve.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppCallExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppCallExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::CallExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppCallExpr {
    /// What is being called.
    pub fn get_callee(&self) -> Option<CppExpr> {
        self.children().next()
    }

    /// The argument list, if the parser wrapped the arguments in one.
    pub fn get_arg_list(&self) -> Option<CppArgList> {
        self.child()
    }

    /// The arguments, in order.
    ///
    /// The parser does not create an `ArgList` node: the arguments are direct children of the call,
    /// after the callee and between the parentheses. `get_arg_list` is kept for grammars that do
    /// wrap them, and this handles both so callers do not have to know which they are looking at.
    pub fn get_args(&self) -> Vec<CppExpr> {
        if let Some(list) = self.get_arg_list() {
            return list.get_args().collect();
        }

        self.children::<CppExpr>().skip(1).collect()
    }

    /// **Does this call expand a pack?** — `sum_head(rest...)`.
    ///
    /// A call whose argument is a pack expression passes however many arguments the pattern says, which is not a fact
    /// about the text and not a number a checker can compare against a declaration's parameter count. The evidence is
    /// the parser's own `PackExpansionExpr`.
    ///
    /// **The call's own subtree, not `get_args`**: `sum_head(rest...)` names the expansion as a direct child of the
    /// call, and it is not one of the expression kinds `get_args` accepts — measured, the arguments came back empty and
    /// the arity check reported "passes fewer" for a call that passes a whole pack. A nested lambda's expansion inside
    /// an argument would count too, which is the silence direction: no arity is claimed about a call whose count is not
    /// a fact about the text.
    pub fn has_a_pack_expansion(&self) -> bool {
        self.syntax()
            .descendants()
            .any(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::PackExpansionExpr)
    }
}

/// An argument list: `(a, b, c)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppArgList {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppArgList {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::ArgumentList | CppSyntaxKind::CallArgList
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppArgList {
    pub fn get_args(&self) -> CppAstChildren<CppExpr> {
        self.children()
    }
}

/// An index expression: `arr[i]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppIndexExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppIndexExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::IndexExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppIndexExpr {
    /// What is being indexed.
    pub fn get_object(&self) -> Option<CppExpr> {
        self.children().next()
    }

    /// The subscript.
    pub fn get_index(&self) -> Option<CppExpr> {
        self.children().nth(1)
    }

    /// **Is this a member access rather than a subscript?** — `a.b` and `a->b` are `IndexExpr` nodes as well (measured:
    /// `s.c_str` is `IndexExpr "s.c_str"`), and the `.`/`->` token is what tells them from `a[i]`.
    pub fn is_a_member_access(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| {
                matches!(
                    CppTokenKind::from(token.kind()),
                    CppTokenKind::Dot | CppTokenKind::Arrow
                )
            })
    }

    /// **Is this a subscript rather than a member access?** — `v[i]`. The two are one node kind, and the operator decides.
    pub fn is_a_subscript(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::LeftBracket)
    }

    /// **The member's name**, when this is a member access — `c_str` for `s.c_str`. `None` for a subscript.
    pub fn get_member_name(&self) -> Option<CppNameToken> {
        if !self.is_a_member_access() {
            return None;
        }
        // **The member is a token of this node**, measured: `s.c_str` is `IndexExpr > [IdentifierExpr s, Token(c_str)]`. The
        // last name token written after the operator is the member.
        let mut after_the_operator = false;
        let mut found = None;
        for element in self.syntax().children_with_tokens() {
            let Some(token) = element.into_token() else {
                continue;
            };
            match CppTokenKind::from(token.kind()) {
                CppTokenKind::Dot | CppTokenKind::Arrow => after_the_operator = true,
                _ if after_the_operator => {
                    if let Some(name) = CppNameToken::cast(token) {
                        found = Some(name);
                    }
                }
                _ => {}
            }
        }
        found
    }
}

/// A member access: `obj.member` or `ptr->member`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppMemberExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppMemberExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(kind, CppSyntaxKind::MemberExpr | CppSyntaxKind::ArrowExpr)
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppMemberExpr {
    /// The object whose member is accessed.
    pub fn get_object(&self) -> Option<CppExpr> {
        self.children().next()
    }

    /// The member name.
    pub fn get_member_name(&self) -> Option<CppNameToken> {
        self.token()
    }

    /// Is this `->` rather than `.`?
    pub fn is_arrow(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::Arrow))
    }
}

/// A braced initializer list: `{1, 2, 3}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppInitListExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppInitListExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::InitListExpr
                | CppSyntaxKind::TableArrayExpr
                | CppSyntaxKind::TableEmptyExpr
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppInitListExpr {
    /// The elements, in order.
    pub fn get_elements(&self) -> CppAstChildren<CppExpr> {
        self.children()
    }

    /// The designated initializers (`.field = v`, `[i] = v`).
    pub fn get_designators(&self) -> CppAstChildren<CppDesignatedInitExpr> {
        self.children()
    }

    /// **The type the construction names** — `std::array<int, 3>` for `std::array<int, 3>{}`.
    ///
    /// The head is a name expression written before the braces (measured: `InitListExpr > [IdentifierExpr, …]`), and it is
    /// what a caller substituting a return type reads.
    pub fn get_constructed_type(&self) -> Option<CppNameExpr> {
        self.children::<CppNameExpr>().next()
    }

    pub fn is_empty(&self) -> bool {
        self.get_elements().next().is_none()
    }
}

/// A designated initializer: `.field = value` or `[index] = value`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppDesignatedInitExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppDesignatedInitExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::DesignatedInitExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppDesignatedInitExpr {
    /// The field or index designator.
    pub fn get_designator(&self) -> Option<CppNameToken> {
        self.token()
    }

    /// The initializing value.
    pub fn get_value(&self) -> Option<CppExpr> {
        self.child()
    }
}

/// A lambda: `[capture](params) -> ret { body }`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppLambdaExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppLambdaExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(kind, CppSyntaxKind::LambdaExpr | CppSyntaxKind::ClosureExpr)
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppLambdaExpr {
    pub fn get_param_list(&self) -> Option<CppParamList> {
        self.child()
    }

    pub fn get_body(&self) -> Option<CppCompoundStat> {
        self.child()
    }

    pub fn get_trailing_return_type(&self) -> Option<CppTypeId> {
        syntax::node::traits::first_child_of_kind(
            self.syntax(),
            &[CppSyntaxKind::TrailingReturnType],
        )
        .and_then(CppTypeId::cast)
    }

    /// **The capture list** — the `[` … `]` written before the parameter list.
    ///
    /// A lambda with no capture list (`[]() {}` writes an empty one) still has the node; `None` means the tree has no list at
    /// all, which is a malformed lambda rather than an empty capture set.
    pub fn get_captures(&self) -> Option<CppLambdaCaptureList> {
        self.child()
    }

    /// The parameters, when the lambda writes a list. `[]`  has none: the list is optional in the grammar.
    pub fn get_params(&self) -> Option<CppParamList> {
        self.get_param_list()
    }
}

/// A lambda's capture list: `[a, &b, value = counter + 10]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppLambdaCaptureList {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppLambdaCaptureList {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::LambdaCaptureList
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppLambdaCaptureList {
    /// Every capture, in the order written.
    pub fn get_captures(&self) -> CppAstChildren<CppLambdaCapture> {
        self.children()
    }

    /// Captures nothing — `[]`.
    pub fn is_empty(&self) -> bool {
        self.get_captures().next().is_none()
    }
}

/// One capture: `x`, `&x`, `this`, `*this`, `=`, `&`, `...args`, or `x = expr`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppLambdaCapture {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppLambdaCapture {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::LambdaCapture
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppLambdaCapture {
    /// **The captured name**, when the capture names one.
    ///
    /// `None` for the two default captures (`[=]`, `[&]`) and for `[this]`/`[*this]`, which capture the object rather than a
    /// name — ask [`CppLambdaCapture::is_this`] for those.
    pub fn get_name(&self) -> Option<CppNameToken> {
        self.token()
    }

    pub fn get_name_text(&self) -> Option<String> {
        self.get_name().map(|name| name.get_name_text().to_string())
    }

    /// **The initializer of an init-capture** — `counter + 10` for `[value = counter + 10]`.
    ///
    /// `None` for every other capture, whose value is the enclosing variable's.
    pub fn get_initializer(&self) -> Option<CppExpr> {
        self.child()
    }

    /// Captured by reference — `[&x]`, and the `[&]` default.
    pub fn is_by_reference(&self) -> bool {
        self.token_by_kind(CppTokenKind::Ampersand).is_some()
    }

    /// Captures the object — `[this]` or `[*this]`.
    pub fn is_this(&self) -> bool {
        self.token_by_kind(CppTokenKind::ThisKeyword).is_some()
    }

    /// **Captures everything** — `[=]` or `[&]` with no name after the sigil.
    pub fn captures_everything(&self) -> bool {
        self.get_name().is_none() && !self.is_this()
    }

    /// A pack capture — `[...args = values]` or `[args...]`.
    pub fn is_pack_expansion(&self) -> bool {
        self.token_by_kind(CppTokenKind::Ellipsis).is_some()
    }
}

/// `this`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppThisExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppThisExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ThisExpr || kind == CppSyntaxKind::IdentifierExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        // `this` is parsed as an identifier expression when it is not the whole expression, so this
        // only casts when the token really is `this`.
        let is_this = syntax
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::ThisKeyword));
        (Self::can_cast(syntax.kind().into()) && is_this).then_some(Self { syntax })
    }
}

/// **C11's generic selection** — `_Generic(expr, type: value, …, default: value)`.
///
/// Its own expression kind rather than an `ErrorNode`, because everything that walks expressions has to see it:
/// `CppCallExpr::get_args` filters its children through [`CppExpr::cast`], so a selection the cast did not know was
/// dropped from a call's argument list — `strlen(TYPE_NAME(x))` counted **zero** arguments for `strlen`, which takes
/// one, and `argument-count` reported five of those calls on a nine-file C corpus.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppGenericSelectionExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppGenericSelectionExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::GenericSelectionExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// An expression the parser could not classify.
///
/// Exists so that [`CppExpr::cast`] is total over the kinds the parser can emit in expression
/// position: an `ErrorNode` is still an expression as far as an editor is concerned, and a caller
/// walking a broken file should not have to special-case it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppUnknownExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppUnknownExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ErrorNode
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// A `declarator` seen through an expression: the parser reuses `Declarator` inside expressions in a
/// few places (parenthesized declarators), and this lets callers reach it.
pub type CppExprDeclarator = CppDeclarator;

/// **A reflection** (C++26, P2996): `^^T` — a value of type `std::meta::info` that represents `T`.
///
/// The operand is a type-id, a template or concept name, or an id-expression; the standard decides which by lookup,
/// and this node keeps whichever the parser read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppReflectExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppReflectExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ReflectExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppReflectExpr {
    /// What is reflected: a type-id, a name, or a template-id.
    pub fn get_operand(&self) -> Option<CppSyntaxNode> {
        self.syntax.children().next()
    }
}

/// **A splice** (C++26, P2996): `[: r :]` — where the reflection `r` stands, the entity it represents stands.
///
/// Written as an expression (`[: r :]`), after `typename` in a type, and after a member access (`d.[: r :]`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppSpliceExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppSpliceExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::SpliceExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppSpliceExpr {
    /// The reflection the splice applies.
    pub fn get_operand(&self) -> Option<CppSyntaxNode> {
        self.syntax.children().next()
    }
}

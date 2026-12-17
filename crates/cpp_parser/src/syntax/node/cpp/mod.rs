//! Declaration, type and module nodes.

use crate::syntax;
use crate::{
    CppSyntaxNode,
    kind::{CppKind, CppSyntaxKind, CppTokenKind},
    syntax::traits::{CppAstChildren, CppAstNode, CppAstToken},
};

use super::{CppKeywordToken, CppNameToken, CppPunctuationToken, CppStat};

mod expr;
mod modules;
mod stat;

pub use expr::*;
pub use modules::*;
pub use stat::*;

// ============================================================================
// Root
// ============================================================================

/// The root of a parsed file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTranslationUnit {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTranslationUnit {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TranslationUnit
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTranslationUnit {
    /// Every top-level declaration and directive, in order.
    ///
    /// Namespaces are *not* included: `namespace ns { ... }` is a [`CppNamespaceDecl`], a different
    /// node kind, so iterate [`CppTranslationUnit::get_namespaces`] for those.
    pub fn get_declarations(&self) -> CppAstChildren<CppDeclaration> {
        self.children()
    }

    /// Every top-level namespace definition, in order.
    pub fn get_namespaces(&self) -> CppAstChildren<CppNamespaceDecl> {
        self.children()
    }

    pub fn get_module_decl(&self) -> Option<CppModuleDecl> {
        self.child()
    }
}

// ============================================================================
// Declarations
// ============================================================================

/// One declaration: `specifiers declarators ;`, a function definition, a class, a namespace, ...
///
/// A single type rather than one per declaration form, because the forms differ only in which child
/// nodes are present. Use the `get_*` accessors — or [`CppDeclaration::kind_name`] — to see which.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppDeclaration {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppDeclaration {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    /// Narrow on purpose, unlike [`CppDeclaration::cast`].
    ///
    /// `can_cast` is what [`CppAstChildren`](crate::syntax::traits::CppAstChildren) uses on every step
    /// of an iteration, so widening it would put every `using` directive — including
    /// `using namespace std;`, which declares nothing — into
    /// [`CppTranslationUnit::get_declarations`].
    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::Declaration
    }

    /// Wider than [`CppDeclaration::can_cast`]: it also accepts a `using` alias, which declares a name
    /// but has a shape that is not `specifiers declarators` and therefore its own node kind.
    ///
    /// This is the same asymmetry [`CppEnumDef`] has — a deliberate cast target that is not reachable
    /// by iterating children — and it exists because the two questions differ. "List this file's
    /// declarations" should not be polluted by directives; "what declaration does this comment
    /// document?" must not miss `/// Doc.` in front of `using Point = shapes::Point;`.
    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        // **A `typedef` is a declaration too**: it declares a name, and its declarator layer is the same as any other's. It was
        // excluded for one reason — a `descendants::<CppDeclaration>` walk would then visit it — and the walk uses `can_cast`,
        // which stays narrow, so the exclusion never bought anything.
        matches!(
            CppSyntaxKind::from(syntax.kind()),
            CppSyntaxKind::Declaration | CppSyntaxKind::UsingDecl | CppSyntaxKind::TypedefDecl
        )
        .then_some(Self { syntax })
    }
}

impl CppDeclaration {
    /// The `decl-specifier-seq`: the type and the specifiers.
    pub fn get_decl_specifiers(&self) -> Option<CppDeclSpecifierSeq> {
        self.child()
    }

    /// **Is this the `typedef` form of a declaration?** — `typedef struct { … } Object;`.
    ///
    /// The parser produces two spellings of it: a `TypedefDecl` node of its own, and a general `Declaration` whose specifiers
    /// begin with the keyword. Both declare the same name, and this is the one question that answers for both.
    pub fn is_a_typedef(&self) -> bool {
        CppSyntaxKind::from(self.syntax().kind()) == CppSyntaxKind::TypedefDecl
            || self
                .get_decl_specifiers()
                .is_some_and(|specifiers| specifiers.has_keyword(CppTokenKind::TypedefKeyword))
    }

    /// Every `init-declarator`. A declaration of several entities has several of these.
    pub fn get_init_declarators(&self) -> CppAstChildren<CppInitDeclarator> {
        self.children()
    }

    /// The first `init-declarator`, which is the one every declaration has.
    pub fn get_init_declarator(&self) -> Option<CppInitDeclarator> {
        self.child()
    }

    /// **The type this declaration writes for the declarator named `name`** — `int*` for the `a` of `int* a, b;`, and `int`
    /// for its `b`.
    ///
    /// A declaration carries one specifier sequence and one or more declarators, and each declarator has its own pointer,
    /// reference and array parts. Answering "what type does this declaration give this name" without slicing the
    /// declaration's text is what this accessor exists for; it is the question a `return` of a local asks.
    pub fn get_type_text_of(&self, name: &str) -> Option<String> {
        let base = self
            .get_decl_specifiers()
            .map(|specifiers| specifiers.get_type_text())
            .unwrap_or_default();
        for declarator in self.get_init_declarators() {
            let declares_it = declarator
                .get_name()
                .is_some_and(|written| written.get_name_text() == name);
            if !declares_it {
                continue;
            }
            let mut the_type = base.clone();
            if let Some(declarator) = declarator.get_declarator() {
                the_type.push_str(&declarator.get_type_suffix());
            }
            let the_type = the_type.trim().to_string();
            if !the_type.is_empty() {
                return Some(the_type);
            }
        }
        None
    }

    /// The name this declaration introduces, if it has one.
    ///
    /// Four places a name can live, and they are tried in order:
    ///
    /// * a class, struct, union or enum definition — the name is on the definition node;
    /// * a namespace — same;
    /// * everything else — the name is the first declarator's;
    /// * a **forward declaration** — `class Widget;` — has no declarator at all, and the name is the type
    ///   written beside the class-like keyword. See [`CppDeclaration::elaborated_type_name`].
    ///
    /// Taken from the first declarator, which is what almost every caller wants. A declaration of
    /// several entities (`int a, b;`) has more — use `get_init_declarators` for those.
    pub fn get_name(&self) -> Option<CppNameToken> {
        // A `using` alias: the name comes before the `=`, so it is the first `NameExpr` child. The
        // target is a second one, nested inside a `TypeId`, which is why this is the *child* search
        // rather than a descendant one.
        if CppSyntaxKind::from(self.syntax.kind()) == CppSyntaxKind::UsingDecl {
            return syntax::node::traits::first_child_of_kind(
                self.syntax(),
                &[CppSyntaxKind::NameExpr],
            )
            .and_then(CppNameExpr::cast)
            .and_then(|name| name.get_name_token());
        }

        // **A class-like specifier names the declaration only when it is a definition.** `struct S { … };` declares
        // `S`, and the name lives on the definition node. But the *elaborated* spelling — `struct S x;`,
        // `struct S *(lines[2]) = …` — is a **type** written in the specifier sequence, not a declaration of `S`,
        // and the name this declaration introduces is the declarator's. Without the body test the elaborated form
        // won: `static struct S *(lines[2]) = { 0 };` reported `S`, so every consumer that asks a declaration for
        // its name — scopes, the fact builder, a hover — was told the variable was a type it only mentions.
        if let Some(class) = self.get_class_def()
            && class.get_body().is_some()
            && let Some(name) = class.get_name()
        {
            return Some(name);
        }

        if let Some(enum_def) = self.get_enum_def()
            && let Some(name) = enum_def.get_name()
        {
            return Some(name);
        }

        // A forward declaration — `class Widget;` — names the class through its *specifier*: there is no
        // declarator, and the keyword and the name are all the declaration has. It is the elaborated-type-
        // specifier spelling, so the name to report is the type written after the keyword.
        //
        // Checked after the declarator, not before: `class Widget x;` declares the *variable* `x` and mentions
        // `Widget` as its type, and the declarator is the answer there.
        if let Some(declarator) = self.get_init_declarator()
            && let Some(name) = declarator.get_name()
        {
            return Some(name);
        }

        // **A constructor is a bare `Declarator`, not an `InitDeclarator`.** Its declaration has no
        // `decl-specifier-seq` — there is no return type to write — so the grammar puts the name straight under the
        // declaration:
        //
        // ```text
        // Name(const int f);      Declaration > Declarator > NameExpr, ParameterList
        // void set(const int v);  Declaration > DeclSpecifierSeq, InitDeclarator > Declarator
        // ```
        //
        // Without this arm the name is not found and `get_name_text` answers `None` for a declaration that plainly
        // has one — which `sema::scopes`' `is_unnamed_declaration` reads as *"this is a call statement, not a
        // declaration"* and skips entirely. Measured on the pair above: the constructor's parameters were bound
        // **nowhere**, so they were missing from completion and uncoloured by semantic tokens, while the member
        // function's beside them were both right.
        if let Some(declarator) = self.child::<CppDeclarator>()
            && let Some(name) = declarator.get_name()
            && !name.get_text().is_empty()
        {
            return Some(name);
        }

        // **A constructor's declaration wraps a declaration.** The grammar reads the name, the parameter list and the
        // member-initializer list as one declaration, then reopens a declaration around the body with
        // `CompleteMarker::precede` — so the node this is asked about has no declarator of its own and the name lives
        // one level down:
        //
        // ```text
        // Declaration            ← the wrapper, which this is asked about
        //   Declaration          ← the declaration proper: Declarator, MemberInitializer
        //   CompoundStat         ← the body `precede` wrapped it with
        // ```
        //
        // Without this the wrapper has no name, `get_name_text` answers `None`, and `sema::scopes`'
        // `is_unnamed_declaration` reads that as *"this is a call statement, not a declaration"* and skips the whole
        // thing: measured, the tree held only `TranslationUnit` and `Class` — no function scope at all — so a
        // constructor's parameters were bound nowhere and neither its member-initializer list nor its body could see
        // them.
        if let Some(wrapped) = self.child::<CppDeclaration>()
            && let Some(name) = wrapped.get_name()
            && !name.get_text().is_empty()
        {
            return Some(name);
        }

        // **A constructor whose name the specifier sequence holds.** `explicit A(int x) : x_(x) {}` parses
        // `explicit A` as the specifiers — the declarator is `(int x)` and names nothing — so every arm above answers
        // `None` for a declaration that plainly has a name: no fact was made for it (`inspect facts` on
        // `struct A { explicit A(int x); }` listed none), and `missing-return` read it as a function with a return type
        // and reported "declared to return `` and its body has no `return`".
        //
        // The name is the sequence's **last** name, and it is the declaration's own when nothing in the sequence is a
        // type: `explicit`, `inline`, `constexpr`, `virtual` and `friend` are specifiers. Guarded by the parameter
        // list, because only a function-shaped declaration names itself this way (`A A;` writes its name in the
        // declarator and never reaches here).
        if self.get_param_list().is_some()
            && let Some(specifiers) = self.get_decl_specifiers()
            && specifiers.get_builtin_type().is_none()
            && let Some(name) = specifiers
                .descendants::<CppNameExpr>()
                .last()
                .and_then(|name| name.get_name_token())
        {
            return Some(name);
        }

        self.elaborated_type_name()
    }

    /// The class name of an elaborated type specifier: the `Widget` of `class Widget;`.
    ///
    /// `None` for every declaration whose specifiers are not a class-like keyword followed by a name, which is
    /// what keeps this from answering for `class { ... } x;` — an unnamed class with a declarator — or for
    /// `int x;`.
    fn elaborated_type_name(&self) -> Option<CppNameToken> {
        let specifiers = self.get_decl_specifiers()?;

        let builtin = specifiers.get_builtin_type();
        let has_class_keyword = builtin
            .as_ref()
            .is_some_and(|builtin| builtin.is_class_like());
        if !has_class_keyword {
            return None;
        }

        specifiers
            .get_type_name()
            .and_then(|name| name.get_name_token())
    }

    /// The text of the declared name.
    pub fn get_name_text(&self) -> Option<String> {
        self.get_name().map(|it| it.get_name_text().to_string())
    }

    /// A class name without its template arguments — `Box<T>` is `Box`.
    ///
    /// For comparing a constructor's last segment with its class's name: `Box<T>::Box` and `Box` are the same class,
    /// and a comparison of the spellings would say otherwise.
    fn without_template_arguments(written: &str) -> &str {
        match written.find('<') {
            Some(at) => written[..at].trim_end(),
            None => written,
        }
    }

    /// **Is this declaration a constructor or a destructor** — the two functions that promise no return?
    ///
    /// Asked of the **name**, not of the specifier sequence. `explicit A(int x) : x_(x) {}`, `virtual ~A() {}` and
    /// `constexpr C(int x) : x_(x) {}` all carry specifiers (`explicit`, `virtual`, `constexpr` — and the first and
    /// third keep the constructor's own name there), so a rule that asked "does this declaration write a specifier
    /// sequence" answered *"yes: a function returning"* for every one of them. Measured: `missing-return` reported all
    /// three as *"this function is declared to return `` and its body has no `return`"*.
    pub fn promises_no_return(&self) -> bool {
        // **A destructor writes `~` before its name**, wherever the parser kept the name — so the tokens before the
        // first `(` of the declaration are what say it. A `~` inside the body (`p->~T()`) is after that paren and
        // cannot be read here.
        let tilde = self
            .syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .take_while(|token| CppTokenKind::from(token.kind()) != CppTokenKind::LeftParen)
            .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Tilde);
        if tilde {
            return true;
        }

        // **A constructor's last segment is its class's name** — `A::A`, `ns::A::A`, `Box<T>::Box`. The *qualified*
        // spelling is the declarator's name node when the declaration writes one (an out-of-class definition), and the
        // declared name otherwise (an in-class `explicit A(int)`).
        let written = self
            .get_declarator()
            .or_else(|| self.child::<CppDeclarator>())
            .and_then(|declarator| declarator.child::<CppNameExpr>())
            .map(|name| name.get_qualified_name())
            .filter(|name| !name.trim().is_empty())
            .or_else(|| self.get_name_text());
        let Some(written) = written else {
            return false;
        };
        let written = written.trim();
        let segments: Vec<&str> = written
            .split("::")
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect();
        let last = segments
            .last()
            .map(|part| Self::without_template_arguments(part));
        let before = segments
            .len()
            .checked_sub(2)
            .map(|at| Self::without_template_arguments(segments[at]));
        if let (Some(last), Some(before)) = (last, before)
            && last == before
        {
            return true;
        }

        // Inside a class, its own name is the constructor's.
        let enclosing = syntax::node::traits::typed_ancestors::<CppClassDef>(self.syntax())
            .next()
            .and_then(|class| class.get_name_text());
        match (enclosing, last) {
            (Some(class), Some(last)) => Self::without_template_arguments(class.trim()) == last,
            _ => false,
        }
    }

    /// The declarator this declaration writes.
    ///
    /// Constructors, destructors, and conversion operators that begin with their own name use a nested head
    /// declaration, so the lookup is allowed one or more direct declaration wrappers but never descendants of the
    /// body.
    pub fn get_declarator(&self) -> Option<CppDeclarator> {
        self.get_init_declarator()
            .and_then(|init| init.get_declarator())
            .or_else(|| self.child())
            .or_else(|| {
                self.children::<CppDeclaration>()
                    .find_map(|declaration| declaration.get_declarator())
            })
    }

    /// The initializer of the first `init-declarator`, if it has one.
    pub fn get_initializer(&self) -> Option<CppInitializer> {
        self.get_init_declarator()?.get_initializer()
    }

    /// The function body, if this declaration is a function definition.
    ///
    /// The body is a direct child of the declaration, not of the declarator: `int f() { ... }` is one
    /// declaration whose last init-declarator is followed by a block.
    pub fn get_body(&self) -> Option<CppCompoundStat> {
        self.child()
    }

    /// **The parameter list this declaration writes**, when it declares a function.
    ///
    /// Asked of the **declarator**, not of the declaration's subtree: a function's body is a child of the declaration, so
    /// `descendants()` over the declaration reaches every lambda in that body and answers *their* parameters as well — measured,
    /// `auto f(int a) { auto g = [](int b) { … }; }` answered two parameters for `f`. [`CppDeclaration::get_declarator`]
    /// also handles the direct head wrapper used by a constructor, destructor, or conversion operator.
    pub fn get_param_list(&self) -> Option<CppParamList> {
        self.get_declarator()
            .and_then(|declarator| declarator.get_param_list())
    }

    /// The class, struct, union or enum this declaration defines, if any.
    pub fn get_class_def(&self) -> Option<CppClassDef> {
        self.get_decl_specifiers()?.get_class_def()
    }

    /// The enum this declaration defines, if any.
    ///
    /// A scoped enum (`enum class E`) is parsed as a single `BuiltinType` specifier rather than as an
    /// `EnumDef`, because `class` belongs to the same specifier as `enum` — so the search has to be
    /// by *shape* rather than by direct child. [`CppEnumDef::can_cast`] accepts both node kinds, and
    /// only a node that actually has a body counts as a definition; an elaborated type specifier
    /// (`enum E x;`) has no body and yields `None`.
    pub fn get_enum_def(&self) -> Option<CppEnumDef> {
        self.get_decl_specifiers()?
            .syntax()
            .descendants()
            .filter_map(CppEnumDef::cast)
            .find(|it| it.get_body().is_some())
    }

    pub fn get_namespace_decl(&self) -> Option<CppNamespaceDecl> {
        self.child()
    }

    /// The template head, if this declaration is templated.
    pub fn get_template_decl(&self) -> Option<CppTemplateDecl> {
        self.child()
    }

    /// Is this a function definition (a declarator with a parameter list plus a body)?
    pub fn is_function_def(&self) -> bool {
        self.get_body().is_some() && self.get_declarator().is_some_and(|it| it.is_function())
    }

    /// Is this declaration exported? (`export` is a token, so this is a token test, not a node test.)
    pub fn is_exported(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::ExportKeyword))
    }

    /// Which of the declaration forms this is, for diagnostics and tests.
    ///
    /// A namespace is not one of the answers: `namespace ns { ... }` is a `NamespaceDecl` node, not
    /// a `Declaration`, so it never reaches here — ask the translation unit for namespaces.
    pub fn kind_name(&self) -> &'static str {
        // A `using` alias is its own node kind, reached through `CppDeclaration::cast` for consumers
        // that ask "what does this document?" rather than by iterating declarations. It is an alias
        // for the same reason `using A = B;` is, so it reports the same word.
        if CppSyntaxKind::from(self.syntax.kind()) == CppSyntaxKind::UsingDecl {
            "alias"
        } else if self.get_enum_def().is_some() {
            "enum"
        } else if self.get_class_def().is_some() {
            "class"
        } else if self.get_declarator().is_some_and(|it| it.is_function()) {
            // A parameter list is what makes a declaration a function — a body is only what makes it
            // a *definition*, and `void reset();` is a function declaration.
            "function"
        } else if self.get_decl_specifiers().is_some_and(|it| it.is_alias()) {
            "alias"
        } else {
            "variable"
        }
    }
}

/// The `decl-specifier-seq` of a declaration.
///
/// Deliberately flat: C++ allows the specifiers in almost any order and repeats them freely
/// (`long long unsigned int`), so anything more structured would invent an order the language does
/// not have. Consumers ask for what they want — the base type, the qualifiers, whether it is
/// `static` — through the accessors here.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppDeclSpecifierSeq {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppDeclSpecifierSeq {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::DeclSpecifierSeq
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppDeclSpecifierSeq {
    /// **Is the type `void`** — `void f()`, `(void)x`?
    pub fn is_void(&self) -> bool {
        self.has_keyword(CppTokenKind::VoidKeyword)
    }

    /// **Is the type deduced from the initialiser or the returns?** — `auto`, `auto&`, `decltype(auto)`.
    ///
    /// A function declared with one of these promises nothing about what it returns, which is why `missing-return` asks this
    /// rather than comparing a spelling against `"auto"`.
    pub fn is_deduced_return_type(&self) -> bool {
        self.has_keyword(CppTokenKind::AutoKeyword)
            || self.has_keyword(CppTokenKind::DecltypeKeyword)
    }

    /// The built-in type specifier, if the type is a fundamental one (`int`, `const char`, ...).
    pub fn get_builtin_type(&self) -> Option<CppBuiltinType> {
        self.child()
    }

    /// The user-written type name, if the type is a name (`Foo`, `std::vector<int>`).
    ///
    /// Two spellings reach here: a **plain** name is a `NameExpr` child, while a **template-id**
    /// (`std::vector<int>`) is wrapped — in a `NamedType` when it is a plain name and a `TemplateType` when it
    /// carries template arguments. Both are "the name the user wrote", so both are accepted, and the wrapper is
    /// read for either kind: this reader's question is the name, not whether the type was a template-id.
    pub fn get_type_name(&self) -> Option<CppNameExpr> {
        if let Some(name) = self.child::<CppNameExpr>() {
            return Some(name);
        }

        let wrapped = syntax::node::traits::first_child_of_kind(
            self.syntax(),
            &[CppSyntaxKind::TemplateType, CppSyntaxKind::NamedType],
        )?;
        wrapped.children().find_map(CppNameExpr::cast)
    }

    /// **The type-constraint written before a deduced placeholder** — the `std::integral` of
    /// `template <std::integral auto N>` and the `C<T>` of `template <C<T> auto M>`.
    ///
    /// A constrained non-type parameter is written as a **type-constraint followed by `auto`**, and the grammar
    /// records both in the parameter's specifier sequence:
    ///
    /// ```text
    /// DeclSpecifierSeq "std::integral auto"
    ///   NamedType "std::integral"
    ///   BuiltinType "auto"
    /// ```
    ///
    /// The sequence's lowered type is the placeholder, so the constraint is not recoverable from the type and
    /// [`CppDeclSpecifierSeq::get_type_name`] does not say it is one. This returns the `NamedType`/`TemplateType`
    /// child that directly precedes an `auto` builtin, and `None` for every other sequence — `typename T`, `int N`,
    /// the placeholder alone (`auto x`), and a `decltype(auto)` parameter. It is deliberately narrow: a name is a
    /// constraint only when a placeholder follows it.
    pub fn get_type_constraint(&self) -> Option<CppSyntaxNode> {
        // The last name before the placeholder is the constraint: a specifier sequence may carry a macro or a
        // qualifier between the two, and `const std::integral auto` still writes one name in front of the `auto`.
        let mut before_the_auto = None;
        for child in self.syntax().children_with_tokens() {
            let Some(node) = child.into_node() else {
                continue;
            };
            match CppSyntaxKind::from(node.kind()) {
                CppSyntaxKind::NamedType | CppSyntaxKind::TemplateType => {
                    before_the_auto = Some(node);
                }
                CppSyntaxKind::BuiltinType if writes_auto(&node) => return before_the_auto,
                _ => {}
            }
        }
        None
    }

    /// The class-like definition this specifier sequence defines, if any.
    pub fn get_class_def(&self) -> Option<CppClassDef> {
        self.child()
    }

    pub fn get_enum_def(&self) -> Option<CppEnumDef> {
        self.child()
    }

    /// The `=` of a `using Alias = type;`.
    pub fn is_alias(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::Assign))
    }

    /// Is one of these keywords present in the specifier sequence?
    /// **The attribute lists written in this specifier sequence** — `[[maybe_unused]] int x;` inside a class body puts the
    /// list here (measured), while at file scope it is a sibling of the declaration.
    pub fn get_attribute_lists(&self) -> CppAstChildren<CppAttributeList> {
        self.children()
    }

    /// Does this declaration say the attribute named `name` — `maybe_unused`, `nodiscard`?
    pub fn has_attribute(&self, name: &str) -> bool {
        self.get_attribute_lists().any(|list| list.has_a_name(name))
    }

    pub fn has_keyword(&self, kind: CppTokenKind) -> bool {
        // **The keyword may sit in a specifier node of its own.** Measured: `static int x` is
        // `DeclSpecifierSeq > [StaticSpec > Token(StaticKeyword), BuiltinType > Token(IntKeyword)]`, so a question about the
        // *sequence's* keywords has to mean its subtree, not its direct children — a direct scan answered `false` for every
        // `static` (which made a static local look automatic) and for `auto` inside a builtin type.
        self.syntax()
            .descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == kind.into())
    }

    pub fn is_const(&self) -> bool {
        self.has_keyword(CppTokenKind::ConstKeyword)
    }

    pub fn is_static(&self) -> bool {
        self.has_keyword(CppTokenKind::StaticKeyword)
    }

    pub fn is_virtual(&self) -> bool {
        self.has_keyword(CppTokenKind::VirtualKeyword)
    }

    /// The text of the whole specifier sequence, trivia removed.
    ///
    /// Useful for presenting a type to a user without building a type model first. Walks the whole
    /// subtree, because the type itself is a child node (`BuiltinType`, `TemplateType`), not a token
    /// of this node.
    pub fn get_type_text(&self) -> String {
        syntax::node::traits::subtree_text_spaced(self.syntax())
    }
}

/// **Does this `BuiltinType` write the `auto` placeholder?** — `auto` (and GNU's `__auto_type`, the same keyword
/// kind), but not `decltype(auto)`, whose first token is the `decltype` keyword.
///
/// Asked by [`CppDeclSpecifierSeq::get_type_constraint`], which is the only caller: a name is a *constraint* only
/// when the placeholder follows it, so the placeholder has to be told apart from every other builtin.
fn writes_auto(builtin: &CppSyntaxNode) -> bool {
    builtin
        .children_with_tokens()
        .filter_map(|child| child.into_token())
        .find(|token| {
            !matches!(
                CppTokenKind::from(token.kind()),
                CppTokenKind::Whitespace | CppTokenKind::Newline
            )
        })
        .is_some_and(|token| token.kind() == CppKind::Token(CppTokenKind::AutoKeyword))
}

/// A built-in type specifier: `int`, `const char`, `decltype(x)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppBuiltinType {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppBuiltinType {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::BuiltinType
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppBuiltinType {
    /// The keyword, if the specifier is a single keyword.
    pub fn get_keyword(&self) -> Option<CppKeywordToken> {
        self.token()
    }

    pub fn get_type_text(&self) -> String {
        syntax::node::traits::subtree_text_spaced(self.syntax())
    }

    /// Is this specifier a class-like keyword — `class`, `struct`, `union` or `enum`?
    ///
    /// Asked by callers that need to tell an **elaborated type specifier** — `class Widget;`, where the keyword
    /// names a kind of type and the name after it is the type — from every other use of those keywords, where a
    /// body or a base clause follows and the keyword is the head of a definition.
    pub fn is_class_like(&self) -> bool {
        matches!(
            self.syntax()
                .children_with_tokens()
                .next()
                .and_then(|element| element.into_token())
                .map(|token| token.kind()),
            Some(CppKind::Token(CppTokenKind::ClassKeyword))
                | Some(CppKind::Token(CppTokenKind::StructKeyword))
                | Some(CppKind::Token(CppTokenKind::UnionKeyword))
                | Some(CppKind::Token(CppTokenKind::EnumKeyword))
        )
    }
}

/// The `type-id` of a cast, `sizeof`, parameter or template argument.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTypeId {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTypeId {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::TypeId | CppSyntaxKind::TrailingReturnType
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTypeId {
    /// **Is this type spelled `void`** — `(void)expr`, the cast that discards its operand?
    pub fn is_void(&self) -> bool {
        self.get_decl_specifiers()
            .is_some_and(|specifiers| specifiers.has_keyword(CppTokenKind::VoidKeyword))
    }

    pub fn get_decl_specifiers(&self) -> Option<CppDeclSpecifierSeq> {
        self.child()
    }

    pub fn get_type_text(&self) -> String {
        let text = self.syntax().text().to_string();
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

/// A `declarator`: the part that names the entity, possibly wrapped in pointers, references, arrays,
/// function parameter lists and template argument lists.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppDeclarator {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppDeclarator {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::Declarator
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppDeclarator {
    /// The declared name.
    ///
    /// Found among the child nodes rather than the direct tokens: a qualified or templated name
    /// (`ns::Foo<int>`) is itself a node, so the identifier is one level down.
    ///
    /// **A parenthesised declarator keeps it further down still** — `int (*f)(int)` is `Declarator > Declarator >
    /// NameExpr`, and the parentheses exist precisely to bind the operators to that name rather than to the
    /// function's. A walk that stopped at the first level answered `None` for every shape the language uses to
    /// declare a function pointer: measured on `int (*f)(int);`, `int (&f)(void);` and neovim's
    /// `static char *(names[3]) = …` — three declarations that plainly name something and that
    /// `sema::scopes::is_unnamed_declaration` read as *"a call statement, not a declaration"*.
    pub fn get_name(&self) -> Option<CppNameToken> {
        if let Some(name) = self.token().or_else(|| {
            self.child::<CppNameExpr>()
                .and_then(|it| it.get_name_token())
        }) {
            return Some(name);
        }

        // A nested declarator names the same entity: the group holds the declarator, and the operators the grammar
        // put in front of it decorate that one name.
        self.child::<CppDeclarator>()?.get_name()
    }

    pub fn get_name_text(&self) -> Option<String> {
        self.get_name().map(|it| it.get_name_text().to_string())
    }

    /// **The pointer and reference types this declarator writes**, its nested declarators' included.
    ///
    /// `int* p` is `Declarator > Declarator > PointerType` (measured), so a one-level search finds nothing; a declaration's own
    /// type parts are the chain of `PointerType`/`ReferenceType`/`RValueReferenceType` nodes under it.
    pub fn get_pointer_types(&self) -> Vec<CppPointerType> {
        let mut found = Vec::new();
        let mut current = Some(self.clone());
        while let Some(declarator) = current {
            for child in declarator.syntax().children() {
                if let Some(pointer) = CppPointerType::cast(child) {
                    found.push(pointer);
                }
            }
            current = declarator.child::<CppDeclarator>();
        }
        found
    }

    /// Is this the declarator of a **reference** — `int& r`, `int&& rr`?
    pub fn is_a_reference(&self) -> bool {
        self.get_pointer_types()
            .iter()
            .any(|pointer| pointer.is_reference())
    }

    /// Is this the declarator of a **pointer** — `int* p`? A pointer-to-a-reference is not a C++ type, so the two answers
    /// cannot both be true for one declarator in practice; the reference is checked first by the callers that care.
    pub fn is_a_pointer(&self) -> bool {
        self.get_pointer_types()
            .iter()
            .any(|pointer| !pointer.is_reference())
    }

    /// **The declarator's type parts, without its name**: `*`, `&`, `&&`, `[3]`, in source order.
    ///
    /// What a type spelling needs from a declarator. The name is the declarator's own and not part of the type, and the
    /// parameter list of a function declarator is a signature rather than a type.
    pub fn get_type_suffix(&self) -> String {
        let mut out = String::new();
        for element in self.syntax().children_with_tokens() {
            match element {
                rowan::NodeOrToken::Node(child) => match CppSyntaxKind::from(child.kind()) {
                    // `CppPointerType` covers all three of `*`, `&` and `&&`.
                    CppSyntaxKind::PointerType
                    | CppSyntaxKind::ReferenceType
                    | CppSyntaxKind::RValueReferenceType => {
                        if let Some(pointer) = CppPointerType::cast(child) {
                            out.push_str(&pointer.get_operator_text());
                        }
                    }
                    CppSyntaxKind::ArrayType => {
                        if let Some(array) = CppArrayType::cast(child) {
                            out.push_str(&array.get_type_text());
                        }
                    }
                    // **A nested declarator is where a pointer lives**: `int* p` is `Declarator > Declarator > PointerType`,
                    // measured, so the outer level has to hand the question down rather than answer nothing.
                    CppSyntaxKind::Declarator => {
                        if let Some(inner) = CppDeclarator::cast(child) {
                            out.push_str(&inner.get_type_suffix());
                        }
                    }
                    _ => {}
                },
                rowan::NodeOrToken::Token(token) => match token.kind() {
                    CppKind::Token(CppTokenKind::Star)
                    | CppKind::Token(CppTokenKind::Ampersand)
                    | CppKind::Token(CppTokenKind::LogicalAnd) => {
                        out.push_str(token.text());
                    }
                    _ => {}
                },
            }
        }
        out
    }

    /// The full spelling of this declarator including the name, trivia removed.
    pub fn get_declarator_text(&self) -> String {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .filter(|token| !syntax::node::traits::is_trivia(token.kind().into()))
            .map(|token| token.text().to_string())
            .collect::<Vec<_>>()
            .join("")
            .chars()
            .filter(|it| !it.is_whitespace())
            .collect()
    }

    /// The parameter list, if this declarator declares a function.
    ///
    /// # The parenthesised declarator, whose list is a **sibling**
    ///
    /// `void (foo) (int a, char *b);` parses as
    ///
    /// ```text
    /// InitDeclarator  "(foo) (int a, char *b)"
    ///   Declarator    "(foo)"
    ///     Declarator  "foo"
    ///   ParameterList "(int a, char *b)"      <- beside the declarator, not inside it
    /// ```
    ///
    /// so the direct-child search found nothing and the declaration read as a function with **no** parameters. Lua
    /// writes its whole public API that way (`LUA_API void (lua_setfield) (lua_State *L, int idx, const char *k);`),
    /// and the measurements were: a `Function` fact with no `parameter_list` (the hover card printed `lua_setfield(…)`
    /// and no inlay hint was placed), and its parameters filed as **file-scope variables**.
    ///
    /// The guard is the `*`: `void (*bar)(int a);` has the same node shape and is a *variable* declared as a function
    /// pointer, whose list belongs to the pointed-to type rather than to `bar`. A parenthesised declarator with a
    /// pointer or a reference inside it is that shape, and it keeps answering `None`.
    pub fn get_param_list(&self) -> Option<CppParamList> {
        self.child().or_else(|| {
            let parent = self.syntax().parent()?;
            if CppSyntaxKind::from(parent.kind()) != CppSyntaxKind::InitDeclarator {
                return None;
            }
            if self.is_a_pointer() || self.is_a_reference() {
                return None;
            }
            parent.children().find_map(CppParamList::cast)
        })
    }

    /// The trailing return type after `->`, if this declarator has one.
    ///
    /// The returned node is the `TypeId` inside the `TrailingReturnType` wrapper, so its text is the
    /// type as written (`int*`) and does not include the `->`.
    pub fn get_trailing_return_type(&self) -> Option<CppTypeId> {
        let wrapper = syntax::node::traits::first_child_of_kind(
            self.syntax(),
            &[CppSyntaxKind::TrailingReturnType],
        );

        match wrapper {
            Some(wrapper) => wrapper.children().find_map(CppTypeId::cast),
            // A grammar that puts the `TypeId` directly under the declarator is still understood.
            None => {
                syntax::node::traits::first_child_of_kind(self.syntax(), &[CppSyntaxKind::TypeId])
                    .and_then(CppTypeId::cast)
            }
        }
    }

    /// The first pointer/reference operator, if any.
    pub fn get_pointer_type(&self) -> Option<CppPointerType> {
        self.child()
    }

    /// Is this a function declarator?
    ///
    /// True when there is a parameter list or a trailing return type. This is the test that decides
    /// whether a following `{` is a function body or a brace initializer.
    pub fn is_function(&self) -> bool {
        self.get_param_list().is_some() || self.get_trailing_return_type().is_some()
    }

    /// Is this an array declarator?
    pub fn is_array(&self) -> bool {
        self.get_array_type().is_some()
    }

    pub fn get_array_type(&self) -> Option<CppArrayType> {
        self.child()
    }

    /// The structured binding this declarator introduces, if it is one: the `[a, b]` of
    /// `auto [a, b] = pair;`.
    ///
    /// Two shapes reach here, because the `&` of `auto& [k, v]` is an abstract declarator and the
    /// pattern comes after it: the `StructuredBinding` is either a child of this declarator or a
    /// child of the `InitDeclarator` beside it. Both are searched, so a caller asking "is this a
    /// binding?" gets one answer rather than having to know which spelling produced the node.
    pub fn get_structured_binding(&self) -> Option<CppStructuredBinding> {
        if let Some(binding) = self.child::<CppStructuredBinding>() {
            return Some(binding);
        }

        self.syntax()
            .parent()
            .and_then(|parent| {
                syntax::node::traits::first_child_of_kind(
                    &parent,
                    &[CppSyntaxKind::StructuredBinding],
                )
            })
            .and_then(CppStructuredBinding::cast)
    }

    /// Is this a structured binding declarator?
    pub fn is_structured_binding(&self) -> bool {
        self.get_structured_binding().is_some()
    }

    /// The names a structured binding introduces. Empty for an ordinary declarator.
    pub fn get_binding_names(&self) -> Vec<CppNameToken> {
        self.get_structured_binding()
            .map(|binding| binding.get_names().collect())
            .unwrap_or_default()
    }
}

/// A structured binding's name list: the `[a, b]` of `auto [a, b] = pair;`.
///
/// The names are `NameExpr` children rather than declarators, because that is the node a name
/// reference gets — so "which names does this declaration introduce?" is one query over one kind.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppStructuredBinding {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppStructuredBinding {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::StructuredBinding
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppStructuredBinding {
    /// The identifiers bound, in order.
    ///
    /// A pack expansion (`[... xs]`) contributes the names it names and nothing for the `...`: what it
    /// expands to is a semantic question, and a syntactic layer that guessed would be wrong for every
    /// pack whose size is not yet known.
    pub fn get_names(&self) -> impl Iterator<Item = CppNameToken> {
        self.syntax()
            .descendants()
            .filter_map(CppNameExpr::cast)
            .filter_map(|name| name.get_name_token())
    }

    /// The names as text.
    pub fn get_name_texts(&self) -> Vec<String> {
        self.get_names()
            .map(|name| name.get_name_text().to_string())
            .collect()
    }

    /// How many names the pattern binds.
    pub fn len(&self) -> usize {
        self.get_names().count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Is any of the names a pack expansion (`...`)?
    pub fn is_pack_expansion(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::Ellipsis))
    }
}

/// An `init-declarator`: a declarator plus an optional initializer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppInitDeclarator {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppInitDeclarator {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::InitDeclarator
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppInitDeclarator {
    pub fn get_declarator(&self) -> Option<CppDeclarator> {
        self.child()
    }

    pub fn get_name(&self) -> Option<CppNameToken> {
        // A structured binding has no single name: `auto [a, b] = pair;` declares two. The declarator
        // is where the pattern lives, so this answers with the first of them rather than with the
        // rendered pattern, and [`CppDeclarator::get_binding_names`] is the accessor for all of them.
        if let Some(binding) = self.get_structured_binding() {
            return binding.get_names().next();
        }

        self.get_declarator()?.get_name()
    }

    /// **The `requires`-clause written after the declarator**, when the declaration has one.
    ///
    /// `void constrained(int x) const requires (x > 0) {}` is an `InitDeclarator` holding the declarator (with its
    /// `const`) and a `RequiresClause` after it, so the clause is this node's sibling rather than part of the declarator.
    pub fn get_requires_clause(&self) -> Option<CppRequiresClause> {
        self.child()
    }

    pub fn get_initializer(&self) -> Option<CppInitializer> {
        self.child()
    }

    /// The structured binding this init-declarator introduces, in either spelling.
    ///
    /// `auto [a, b] = pair;` puts the pattern directly under the init-declarator, while
    /// `auto& [k, v] = map;` puts it inside the declarator, after the `&`. This is the one place that
    /// knows both, so a caller asking "is this a binding?" gets one answer.
    pub fn get_structured_binding(&self) -> Option<CppStructuredBinding> {
        if let Some(binding) = self.child::<CppStructuredBinding>() {
            return Some(binding);
        }

        self.get_declarator()?.get_structured_binding()
    }

    pub fn is_structured_binding(&self) -> bool {
        self.get_structured_binding().is_some()
    }
}

/// What follows `=`, or a brace-or-equal initializer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppInitializer {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppInitializer {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::Initializer
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppInitializer {
    /// The initializing expression, if it is an expression rather than a braced list.
    pub fn get_expr(&self) -> Option<CppExpr> {
        self.child()
    }

    /// The braced initializer list, if this is `{...}`.
    pub fn get_init_list(&self) -> Option<CppInitListExpr> {
        self.child()
    }
}

/// A pointer or reference operator in a declarator.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppPointerType {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppPointerType {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::PointerType
                | CppSyntaxKind::ReferenceType
                | CppSyntaxKind::RValueReferenceType
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppPointerType {
    pub fn is_rvalue_reference(&self) -> bool {
        CppSyntaxKind::from(self.syntax().kind()) == CppSyntaxKind::RValueReferenceType
    }

    pub fn is_reference(&self) -> bool {
        matches!(
            CppSyntaxKind::from(self.syntax().kind()),
            CppSyntaxKind::ReferenceType | CppSyntaxKind::RValueReferenceType
        )
    }

    /// The `*`, `&` or `&&` this pointer type is written with.
    ///
    /// Asked by **token kind**, which is what the grammar guarantees: the token *class* is a lexer's classification, and a
    /// `*` is an operator rather than punctuation — a `CppPunctuationToken` cast of it answers `None`.
    pub fn get_operator_text(&self) -> String {
        for kind in [
            CppTokenKind::Star,
            CppTokenKind::Ampersand,
            CppTokenKind::LogicalAnd,
        ] {
            if let Some(token) = self.token_by_kind(kind) {
                return token.get_text().to_string();
            }
        }
        String::new()
    }

    pub fn get_operator_token(&self) -> Option<CppPunctuationToken> {
        self.token()
    }
}

/// An array declarator: `arr[10]`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppArrayType {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppArrayType {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ArrayType
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppArrayType {
    /// The array bound, if it is written. `int a[]` has none.
    pub fn get_size_expr(&self) -> Option<CppExpr> {
        self.child()
    }

    /// The array part of a spelling — `[3]`, `[]`, `[N + 1]` — with trivia dropped, so a type reads `int[3]`.
    pub fn get_type_text(&self) -> String {
        syntax::node::traits::subtree_text(self.syntax())
    }
}

/// **Append a spelling to a type being composed**, with a space only where two word-like tokens would otherwise merge.
///
/// The one rule a token walk needs to produce `const std::string&` and `int*` from the same code: `unsigned` `char` keeps the
/// space, `int` `*` does not, and `std` `::` does not either.
fn push_a_spelling(out: &mut String, spelling: &str) {
    let word_like = |character: char| character.is_alphanumeric() || character == '_';
    if out.chars().next_back().is_some_and(word_like)
        && spelling.chars().next().is_some_and(word_like)
    {
        out.push(' ');
    }
    out.push_str(spelling);
}

/// A trailing return type: the `-> Widget` of `auto make() -> Widget`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTrailingReturnType {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTrailingReturnType {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TrailingReturnType
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTrailingReturnType {
    /// The type after the arrow.
    pub fn get_type_id(&self) -> Option<CppTypeId> {
        self.child()
    }
}

/// A `friend` declaration: `friend class B;`, `friend void f();`, `friend std::ostream& operator<<(…);`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppFriendDecl {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppFriendDecl {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::FriendDecl
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppFriendDecl {
    /// The declaration the `friend` introduces — `friend class B;` wraps `class B;`.
    pub fn get_declaration(&self) -> Option<CppDeclaration> {
        self.child()
    }

    /// **The name this friendship grants** — `B` for `friend class B;`, `f` for `friend void f();`.
    pub fn get_name_text(&self) -> Option<String> {
        self.get_declaration()?.get_name_text()
    }
}

/// One entry of a constructor's member-initializer list: `: v(s)`, `: v{s}`, `: Base(args)`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppMemberInitializer {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppMemberInitializer {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::MemberInitializer
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppMemberInitializer {
    /// The member (or base) this initialises.
    pub fn get_name(&self) -> Option<CppNameToken> {
        self.child::<CppNameExpr>()?.get_name_token()
    }

    pub fn get_name_text(&self) -> Option<String> {
        self.get_name().map(|name| name.get_name_text().to_string())
    }

    /// **The expression it initialises with** — `s` in `: v(s)`, and the braced element in `: v{s}`.
    pub fn get_argument(&self) -> Option<CppExpr> {
        if let Some(list) = self.child::<CppArgList>() {
            return list.get_args().next();
        }
        if let Some(braced) = self.child::<CppInitListExpr>() {
            return braced.get_elements().next();
        }
        self.children::<CppExpr>().next()
    }
}

/// A requires-expression: `requires (T value) { value.size(); }` — a **question** about a type, not a definition.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppRequiresExpr {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppRequiresExpr {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::RequiresExpr
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

/// A `requires`-clause: `requires (x > 0)`, `requires std::integral<T>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppRequiresClause {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppRequiresClause {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::RequiresClause
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppRequiresClause {
    /// The clause **as the file spells it**, keyword included — what a card prints after a signature.
    pub fn get_clause_text(&self) -> String {
        syntax::node::traits::subtree_text_spaced(self.syntax())
    }

    /// **The condition the clause states**, as the typed expression the grammar built — `None` when the clause holds
    /// no expression this layer can name.
    ///
    /// The condition is a *logical-or-expression* ([temp.pre]), and the expression grammar reads it into its own nodes
    /// (`BinaryExpr` for `C<T> && C2<T>`, `NameExpr` for `C<T>`, `UnaryExpr` for `!C<T>`). This accessor is the one a
    /// reader uses: it hands over that node rather than a string, so no caller has to re-parse the clause's spelling.
    /// A `requires`-expression (`requires { … }`) is itself an expression node — see [`CppRequiresExpr`] — and is
    /// returned as such; the layer that decides constraints refuses it because it asks whether statements compile
    /// rather than stating a condition.
    pub fn get_condition(&self) -> Option<CppExpr> {
        self.syntax().children().find_map(CppExpr::cast)
    }
}

/// An attribute list: `[[maybe_unused]]`, `[[nodiscard("why")]]`, `[[gnu::always_inline]]`.
///
/// The layer names it so that a caller can ask **whether a declaration says an attribute** instead of searching the text in
/// front of it — and so that the walk over several lists (`[[a]] [[b]] int x;`) is a sibling walk rather than a string scan.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppAttributeList {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppAttributeList {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::AttributeList
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppAttributeList {
    /// **Is this the C++26 annotation list** — `[[= expression, = expression]]`?
    ///
    /// Annotations share the `[[…]]` spelling and therefore this node, but they are not attributes with names:
    /// each item is an expression. The first three non-trivia tokens are what tells the two apart, and every
    /// consumer that asks "which attribute is this" has to ask this question before reading names.
    pub fn is_annotation(&self) -> bool {
        let mut tokens = self
            .syntax()
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| !syntax::node::traits::is_trivia(token.kind().into()))
            .map(|token| CppTokenKind::from(token.kind()));
        matches!(
            (tokens.next(), tokens.next(), tokens.next()),
            (
                Some(CppTokenKind::LeftBracket),
                Some(CppTokenKind::LeftBracket),
                Some(CppTokenKind::Assign),
            )
        )
    }

    /// Every name the list writes — `maybe_unused` for `[[maybe_unused]]`, and both halves of `[[gnu::always_inline]]`.
    ///
    /// The identifiers are the list's own tokens; a namespace prefix (`gnu::`) is a name of its own, which is what a caller
    /// matching a whole attribute spelling needs to see.
    pub fn get_names(&self) -> Vec<String> {
        // An annotation's operands are names in the program, not attribute names. `[[= maybe_unused]]` names a
        // variable, and `has_attribute("maybe_unused")` must not decorate the declaration as if it wrote the
        // attribute.
        if self.is_annotation() {
            return Vec::new();
        }
        self.syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| token.kind() == CppKind::Token(CppTokenKind::Identifier))
            .map(|token| token.text().to_string())
            .collect()
    }

    /// Does the list name this attribute?
    pub fn has_a_name(&self, name: &str) -> bool {
        self.get_names().iter().any(|known| known == name)
    }
}

/// A function parameter list, including its parentheses.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppParamList {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppParamList {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ParameterList
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppParamList {
    pub fn get_params(&self) -> CppAstChildren<CppParam> {
        self.children()
    }

    /// **Does the list write the C-style `...`** — `void f(...)` and `void f(int, ...)` alike?
    ///
    /// The ellipsis is a **token of the list**, written between the parentheses and after every parameter, so this
    /// asks the list's own direct children. A **parameter pack** is the other spelling of `...` and is *not* this:
    /// `T... rest` and `Args&&... args` put the marker inside the `Parameter` node, and [`CppParam`] records it as
    /// the parameter's own pack bit. The two are different syntax, and a consumer that needs "accepts any number of
    /// arguments" combines this bit with the parameters' pack flags.
    pub fn is_variadic(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::Ellipsis))
    }
}

/// One function parameter.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppParam {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppParam {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::Parameter
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppParam {
    pub fn get_decl_specifiers(&self) -> Option<CppDeclSpecifierSeq> {
        self.child()
    }

    pub fn get_declarator(&self) -> Option<CppDeclarator> {
        self.child()
    }

    /// The parameter name. Unnamed parameters (`void f(int)`) have none.
    ///
    /// **A pack declarator has no direct name on this tree**: `T... rest` puts the name inside the pack expansion, so
    /// the declarator search answers `None` while the name is still there. The fallback is the last name before the
    /// default initializer — the same rule as a non-type template parameter.
    pub fn get_name(&self) -> Option<CppNameToken> {
        if let Some(name) = self
            .get_declarator()
            .and_then(|declarator| declarator.get_name())
        {
            return Some(name);
        }
        // **Only a pack needs the fallback.** A function-pointer parameter's nested parameters are `CppParam`s too;
        // letting one search its subtree names the inner `ctx` as a parameter of the outer declaration.
        let pack = self
            .syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Ellipsis);
        if !pack {
            return None;
        }
        let default = self
            .get_default_value()
            .map(|initializer| initializer.syntax().text_range().start());
        let names: Vec<CppNameExpr> = self
            .syntax()
            .descendants()
            .filter_map(CppNameExpr::cast)
            .collect();
        names
            .iter()
            .rev()
            .find(|name| default.is_none_or(|default| name.syntax().text_range().end() <= default))
            .and_then(CppNameExpr::get_name_token)
    }

    /// **The parameter's spelling with runs of whitespace collapsed**, for a one-line signature label. This is a
    /// parser-owned display helper; callers do not split the node text themselves.
    pub fn one_line_text(&self) -> String {
        syntax::node::traits::subtree_text_spaced(self.syntax())
    }

    /// The parameter's name as text, for comparing one name against another.
    pub fn get_name_text(&self) -> Option<String> {
        self.get_name().map(|name| name.get_name_text().to_string())
    }

    /// **Is this parameter a pack** — `T... rest`, `Args&&... args`? The ellipsis is the parameter's own token; a
    /// C-style variadic list puts a different one on the `ParameterList` (see [`CppParamList::is_variadic`]).
    pub fn is_pack(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::Ellipsis))
    }

    /// **The type name of a pack parameter** — `E` for `E...`, `Args` for `Args&&... args`. A typed getter for a
    /// shape whose specifier sequence can also be a bare token.
    pub fn get_pack_type_name(&self) -> Option<String> {
        if !self.is_pack() {
            return None;
        }
        if let Some(name) = self
            .get_decl_specifiers()
            .and_then(|specifiers| specifiers.get_type_name())
        {
            return Some(name.get_qualified_name_without_arguments());
        }
        self.get_decl_specifiers()
            .and_then(|specifiers| {
                specifiers
                    .syntax()
                    .descendants_with_tokens()
                    .filter_map(|element| element.into_token())
                    .filter_map(CppNameToken::cast)
                    .next()
            })
            .map(|token| token.get_name_text().to_string())
    }

    /// **Is this parameter written `auto`** — the placeholder of a generic lambda (`[](auto v) { … }`)?
    ///
    /// Asked by **token kind**, and of the tokens written **before the declarator**, because that is where a type goes: the
    /// parameter's own `auto` is a token beside the declarator rather than inside a specifier node (measured:
    /// `Parameter "auto v" > [Declarator "v"]`, with `auto` a token child), so a `DeclSpecifierSeq` search alone would miss
    /// it.
    pub fn is_auto(&self) -> bool {
        // **The keyword lives inside the builtin type**, not as a direct token of the specifier sequence: measured,
        // `Parameter > [DeclSpecifierSeq > BuiltinType > Token(AutoKeyword), Declarator]`. `has_keyword` asks the specifier's
        // own children and therefore misses it, which is why this asks the builtin type's keyword.
        self.get_decl_specifiers()
            .and_then(|specifiers| specifiers.get_builtin_type())
            .and_then(|builtin| builtin.get_keyword())
            .is_some_and(|keyword| {
                keyword.get_keyword_kind() == CppKind::Token(CppTokenKind::AutoKeyword)
            })
    }

    /// **The type this parameter is written with**, as the file spells it: `const std::string&` for
    /// `const std::string& name`, `int*` for `int* p`, `int` for `int`.
    ///
    /// Composed from the tree — the specifier sequence's own type text and the declarator's pointer, reference and array
    /// parts — rather than by cutting the parameter's text at its name. The cut is wrong for a name that occurs in the type as
    /// well (`int int_`), and it has to decide what to do with a default value and a pack expansion.
    pub fn get_type_text(&self) -> String {
        let mut the_type = String::new();
        for element in self.syntax().children_with_tokens() {
            match element {
                rowan::NodeOrToken::Node(child) => {
                    // **The declarator's type parts and then nothing**: what follows a declarator is a default value or a
                    // trailing qualifier, neither of which is the type.
                    if let Some(declarator) = CppDeclarator::cast(child.clone()) {
                        // **A parameter that is a function pointer** — `void (*xCleanup)(ctx*, void*)` — is a declarator
                        // whose nested one holds the `*` and whose `ParameterList` sibling holds the signature.
                        // `get_type_suffix` answers only the operators, so the spelling came out `void*` and every call
                        // through such a parameter was compared against the wrong type: measured on sqlite
                        // (`src/prepare.c`), `xCleanup(db, pPtr)` was reported as passing a `void *` where `void` is
                        // declared.
                        if let Some(parameters) = declarator.get_param_list() {
                            let operators = declarator.get_type_suffix();
                            push_a_spelling(&mut the_type, &format!("({operators})"));
                            push_a_spelling(
                                &mut the_type,
                                &syntax::node::traits::subtree_text_spaced(parameters.syntax()),
                            );
                            break;
                        }
                        the_type.push_str(&declarator.get_type_suffix());
                        break;
                    }
                    if let Some(specifiers) = CppDeclSpecifierSeq::cast(child) {
                        push_a_spelling(&mut the_type, &specifiers.get_type_text());
                    }
                }
                rowan::NodeOrToken::Token(token) => {
                    if !syntax::node::traits::is_trivia(token.kind().into()) {
                        push_a_spelling(&mut the_type, token.text());
                    }
                }
            }
        }
        the_type.trim().to_string()
    }

    pub fn get_default_value(&self) -> Option<CppInitializer> {
        self.child()
    }
}

// ============================================================================
// Class-like definitions
// ============================================================================

/// A class, struct or union definition: `class Foo : public Bar { ... };`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppClassDef {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppClassDef {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::ClassDef | CppSyntaxKind::StructDef | CppSyntaxKind::UnionDef
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppClassDef {
    /// The class name. Anonymous classes have none.
    pub fn get_name(&self) -> Option<CppNameToken> {
        self.child::<CppNameExpr>()
            .and_then(|it| it.get_name_token())
    }

    pub fn get_name_text(&self) -> Option<String> {
        self.get_name().map(|it| it.get_name_text().to_string())
    }

    pub fn is_struct(&self) -> bool {
        CppSyntaxKind::from(self.syntax().kind()) == CppSyntaxKind::StructDef
    }

    pub fn is_union(&self) -> bool {
        CppSyntaxKind::from(self.syntax().kind()) == CppSyntaxKind::UnionDef
    }

    /// The body, including its access specifier sections.
    pub fn get_body(&self) -> Option<CppClassBody> {
        self.child()
    }

    /// The base classes.
    pub fn get_base_specifiers(&self) -> CppAstChildren<CppBaseSpecifier> {
        self.children()
    }
}

/// The `{ ... }` of a class definition.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppClassBody {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppClassBody {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::ClassBody
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppClassBody {
    /// The member declarations of the class.
    pub fn get_members(&self) -> CppAstChildren<CppDeclaration> {
        self.children()
    }

    /// The access specifier sections: `public:`, `private:`, `protected:`.
    pub fn get_access_specifiers(&self) -> Vec<CppAccessSpecifier> {
        self.syntax()
            .children()
            .filter_map(CppAccessSpecifier::cast)
            .collect()
    }
}

/// An access specifier section header: `public:`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppAccessSpecifier {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppAccessSpecifier {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::PublicAccess
                | CppSyntaxKind::PrivateAccess
                | CppSyntaxKind::ProtectedAccess
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppAccessSpecifier {
    pub fn get_keyword(&self) -> Option<CppKeywordToken> {
        self.token()
    }
}

/// A base class in a class definition's base clause.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppBaseSpecifier {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppBaseSpecifier {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::BaseSpecifier
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppBaseSpecifier {
    pub fn get_name(&self) -> Option<CppNameExpr> {
        self.child()
    }

    pub fn is_virtual(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::VirtualKeyword))
    }

    pub fn get_access(&self) -> Option<CppAccessSpecifier> {
        self.child()
    }
}

/// An enum definition: `enum class Color : int { Red, Green };`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppEnumDef {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppEnumDef {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        matches!(
            kind,
            CppSyntaxKind::EnumDef | CppSyntaxKind::EnumClassDef | CppSyntaxKind::BuiltinType
        )
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppEnumDef {
    /// The `{ ... }` body holding the enumerators, if this really is an enum definition.
    ///
    /// This is what separates `enum class E { ... }` from an elaborated type specifier such as
    /// `enum E x;`: both are `BuiltinType` nodes, and only one of them defines anything.
    pub fn get_body(&self) -> Option<CppSyntaxNode> {
        self.syntax()
            .children()
            .find(|it| CppSyntaxKind::from(it.kind()) == CppSyntaxKind::CompoundStat)
    }

    /// The `enum` keyword, if this node really is an enum.
    pub fn get_enum_keyword(&self) -> Option<CppKeywordToken> {
        self.syntax()
            .descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .filter_map(CppKeywordToken::cast)
            .find(|it| it.get_keyword_kind() == CppKind::Token(CppTokenKind::EnumKeyword))
    }

    /// The enum's name.
    ///
    /// **Written between the keyword and the body**, and read there rather than searched for in the subtree: the
    /// subtree also holds the enumerators, and an initializer's identifiers are the first `NameExpr` in it as soon as
    /// one enumerator is written in terms of another. Measured on `src/nvim/state_defs.h`:
    ///
    /// ```c
    /// enum { MODE_NORMAL = 0x01, …, MAP_ALL_MODES = 0xff, REPLACE_FLAG = 0x100,
    ///        MODE_REPLACE = REPLACE_FLAG | MODE_INSERT, … };
    /// ```
    ///
    /// The first `NameExpr` below the node is the `REPLACE_FLAG` of `MODE_REPLACE`'s initializer, so the enumeration
    /// was named `REPLACE_FLAG` — one *type* fact at that use, and **every enumerator filed inside a scope named
    /// after it**: `MODE_INSERT` came out as `variable in REPLACE_FLAG`, and go-to-definition from `mouse.c` answered
    /// `NotDeclaredHere`. The same defect in a two-line fixture: `enum { A = 1, B = A };` named the enum `A` after
    /// `B`'s initializer.
    ///
    /// `enum class E` is one specifier whose `class` belongs to the `enum`, so the walk skips the scope keyword; a
    /// `:` (the underlying type) or the `{` before any identifier means the enumeration is anonymous.
    pub fn get_name(&self) -> Option<CppNameToken> {
        self.get_enum_keyword()?;
        let mut past_the_keyword = false;
        for element in self.syntax().descendants_with_tokens() {
            let Some(token) = element.into_token() else {
                continue;
            };
            match token.kind() {
                CppKind::Token(CppTokenKind::EnumKeyword) => past_the_keyword = true,
                CppKind::Token(CppTokenKind::ClassKeyword | CppTokenKind::StructKeyword)
                    if past_the_keyword => {}
                CppKind::Token(CppTokenKind::Identifier) if past_the_keyword => {
                    return CppNameToken::cast(token);
                }
                CppKind::Token(CppTokenKind::LeftBrace | CppTokenKind::Colon)
                    if past_the_keyword =>
                {
                    return None;
                }
                _ => {}
            }
        }
        None
    }

    /// Is this a scoped enum (`enum class` / `enum struct`)?
    pub fn is_scoped(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| {
                matches!(
                    token.kind(),
                    CppKind::Token(CppTokenKind::ClassKeyword)
                        | CppKind::Token(CppTokenKind::StructKeyword)
                )
            })
    }

    /// Every enumerator, in order.
    ///
    /// The enumerators live inside the body node rather than directly under the enum, so this walks
    /// one level down instead of using `children()` — which is why it needs `first_child_of_kind`
    /// rather than `child::<N>()`: the body is a `CompoundStat`, the same kind a block statement
    /// uses, so there is no distinct type to ask for.
    pub fn get_enumerators(&self) -> impl Iterator<Item = CppEnumerator> {
        syntax::node::traits::first_child_of_kind(self.syntax(), &[CppSyntaxKind::CompoundStat])
            .into_iter()
            .flat_map(|body| CppAstChildren::<CppEnumerator>::new(&body))
    }
}

/// One enumerator: `Red` or `Green = 2`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppEnumerator {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppEnumerator {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::EnumeratorDecl
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppEnumerator {
    pub fn get_name(&self) -> Option<CppNameToken> {
        self.token()
    }

    pub fn get_value_expr(&self) -> Option<CppExpr> {
        self.child()
    }
}

// ============================================================================
// Namespaces and templates
// ============================================================================

/// A namespace definition or an alias: `namespace a { ... }`, `namespace fs = std::filesystem;`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppNamespaceDecl {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppNamespaceDecl {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::NamespaceDecl
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppNamespaceDecl {
    pub fn get_name(&self) -> Option<CppNameExpr> {
        self.child()
    }

    /// **The name this namespace declares** — `ns` for `namespace ns { … }`, the last segment for `namespace a::b { … }`.
    ///
    /// `None` for the unnamed namespace, which declares none.
    pub fn get_name_text(&self) -> Option<String> {
        let name = self.get_name()?;
        Some(name.syntax().text().to_string().trim().to_string())
    }

    /// Everything declared inside the namespace, in order.
    ///
    /// The sum type rather than [`CppDeclaration`], because a namespace body holds more than plain
    /// declarations: `template <...> class Grid { ... };` is a `TemplateDecl` at this level, and
    /// asking for `CppDeclaration` alone silently drops every template in the namespace.
    ///
    /// `namespace ns { ... }` holds a `CompoundStat` body, because a namespace body is
    /// grammatically a block and C++ makes declarations a kind of statement. This walks one level
    /// down so callers do not have to.
    pub fn get_declarations(&self) -> impl Iterator<Item = CppStat> {
        self.get_body()
            .into_iter()
            .flat_map(|body| body.get_stats())
    }

    /// The body block, if this is a definition rather than an alias.
    pub fn get_body(&self) -> Option<CppCompoundStat> {
        self.child()
    }

    /// Is this `namespace name = target;`?
    pub fn is_alias(&self) -> bool {
        self.syntax()
            .children_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| token.kind() == CppKind::Token(CppTokenKind::Assign))
    }
}

/// A template head: `template <typename T, int N>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTemplateDecl {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTemplateDecl {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TemplateDecl
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTemplateDecl {
    pub fn get_param_list(&self) -> Option<CppTemplateParamList> {
        self.child()
    }

    /// Is this `template <>` — an explicit specialization?
    pub fn is_explicit_specialization(&self) -> bool {
        self.get_param_list().is_none()
    }
}

/// A template parameter list, including its angle brackets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTemplateParamList {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTemplateParamList {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TemplateParameterList
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTemplateParamList {
    pub fn get_params(&self) -> CppAstChildren<CppTemplateParam> {
        self.children()
    }
}

/// One template parameter.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTemplateParam {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTemplateParam {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TemplateParameter
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTemplateParam {
    pub fn get_decl_specifiers(&self) -> Option<CppDeclSpecifierSeq> {
        self.child()
    }

    /// The parameter's name — `T` in `typename T`, `N` in `int N`, `Args` in `class... Args`.
    ///
    /// **Two shapes, one question.** A non-type parameter is a declaration and names itself through its declarator
    /// (`int N`); a type parameter has no declarator at all — `typename T` is a specifier holding `T` as a name — so the
    /// declarator search answered `None` for every type parameter, and a hover rendered
    /// `template <typename T, typename Alloc = int>` as `template <typename, typename = int>`. The fallback is the
    /// **first** name in the subtree: the parameter's own name precedes its default's (`typename Alloc = std::allocator<T>`
    /// names `Alloc` first), and `T` in that default is a different question.
    ///
    /// **A non-type parameter names itself *after* its type**, and the first name in its subtree is the type's:
    /// `std::size_t... I` has no declarator in this tree, so the first name is `std` and the hover rendered a
    /// template head of `template <class Function, class Tuple, ... std>` — the parameter was `std`, with the pack's
    /// dots where its type should be. The name is therefore the **last** name **before a default**: `std::size_t... I`
    /// names `I`, `int N = sizeof(T)` names `N`, and `T` is the default's question.
    pub fn get_name(&self) -> Option<CppNameToken> {
        if let Some(name) = self
            .get_declarator()
            .and_then(|declarator| declarator.get_name())
        {
            return Some(name);
        }
        let names: Vec<CppNameExpr> = self
            .syntax()
            .descendants()
            .filter_map(CppNameExpr::cast)
            .collect();
        if !self.is_type_param() {
            let start = syntax::node::traits::source_range(self.syntax().text_range()).start_offset;
            let written = self.syntax().text().to_string();
            let default = written.find('=').map(|at| start + at);
            let before_the_default = names.iter().rev().find(|name| {
                default.is_none_or(|default| {
                    syntax::node::traits::source_range(name.syntax().text_range()).end_offset()
                        <= default
                })
            });
            if let Some(name) = before_the_default {
                return name.get_name_token();
            }
        }
        names.first().and_then(|name| name.get_name_token())
    }

    pub fn get_declarator(&self) -> Option<CppDeclarator> {
        self.child()
    }

    /// Is this `typename T` / `class T`?
    ///
    /// **Searched as a subtree**: the keyword is inside the parameter's `DeclSpecifierSeq`
    /// (`TemplateParameter > DeclSpecifierSeq > TypenameType > TypenameKeyword`), not a direct token of it — so the
    /// child-token search answered `false` for every type parameter, and a hover that asked it rendered
    /// `template <typename T, typename Alloc = int>` as `template <T, Alloc = int>`. Measured with `inspect hover`
    /// on a fixture. `concept` is a type parameter's keyword too, in a constrained one.
    pub fn is_type_param(&self) -> bool {
        self.syntax()
            .descendants_with_tokens()
            .filter_map(|it| it.into_token())
            .any(|token| {
                matches!(
                    token.kind(),
                    CppKind::Token(CppTokenKind::TypenameKeyword)
                        | CppKind::Token(CppTokenKind::ClassKeyword)
                )
            })
    }
}

/// **A template-id written as a type** — `std::vector<int>`, `Box<T>`.
///
/// The wrapper exists so the type layer does not have to find "the list that belongs to this name" by scanning
/// descendants: the name and its trailing argument list are direct children of this node.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTemplateType {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTemplateType {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TemplateType
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTemplateType {
    pub fn get_name(&self) -> Option<CppNameExpr> {
        self.child()
    }

    pub fn get_template_arguments(&self) -> Option<CppTemplateArgList> {
        self.child().or_else(|| {
            self.get_name()
                .and_then(|name| name.get_template_arguments())
        })
    }

    /// The name token when the parser wrote a bare identifier (`E` in `E...`) rather than a `NameExpr`.
    pub fn get_name_token(&self) -> Option<CppNameToken> {
        self.syntax()
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .filter_map(CppNameToken::cast)
            .last()
    }
}

/// A template argument list, including its angle brackets.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTemplateArgList {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTemplateArgList {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TemplateArgumentList
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTemplateArgList {
    pub fn get_args(&self) -> CppAstChildren<CppTemplateArg> {
        self.children()
    }
}

/// One template argument: a type or a constant expression.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CppTemplateArg {
    syntax: CppSyntaxNode,
}

impl CppAstNode for CppTemplateArg {
    fn syntax(&self) -> &CppSyntaxNode {
        &self.syntax
    }

    fn can_cast(kind: CppSyntaxKind) -> bool {
        kind == CppSyntaxKind::TemplateArgument
    }

    fn cast(syntax: CppSyntaxNode) -> Option<Self> {
        Self::can_cast(syntax.kind().into()).then_some(Self { syntax })
    }
}

impl CppTemplateArg {
    pub fn get_type_id(&self) -> Option<CppTypeId> {
        self.child()
    }

    pub fn get_expr(&self) -> Option<CppExpr> {
        self.child()
    }

    /// **Is this argument a pack expansion** — `Args...`? A typed question, so consumers do not test a spelling for
    /// a trailing `...`.
    pub fn get_pack_expansion(&self) -> Option<CppPackExpansionExpr> {
        self.syntax()
            .descendants()
            .find_map(CppPackExpansionExpr::cast)
    }

    /// **Does this argument write a pack expansion** — `Args...`? The ellipsis is a token in a type argument, not
    /// always a `PackExpansionExpr`, so both shapes are asked.
    /// **The name of the pack this argument expands** — `E` for `E...`. A typed getter, so the analysis layer
    /// does not scan descendants for a `CppNameExpr`.
    pub fn get_pack_name(&self) -> Option<String> {
        if !self.has_pack_expansion() {
            return None;
        }
        let type_id = self.get_type_id()?;
        let specifiers = type_id.get_decl_specifiers()?;
        if let Some(name) = specifiers.get_type_name() {
            return Some(name.get_qualified_name_without_arguments());
        }
        specifiers
            .syntax()
            .children()
            .find_map(CppTemplateType::cast)
            .and_then(|template| template.get_name_token())
            .map(|token| token.get_name_text().to_string())
    }

    pub fn has_pack_expansion(&self) -> bool {
        // **Only the argument's own type expansion counts.** `enable_if_t<(sizeof...(Rest) != 0), T>` mentions a
        // pack inside `sizeof...`, but the argument is `T`, not an expansion; a subtree scan answered `true` for it
        // and the guide was skipped. The parser writes the expansion's ellipsis directly beside the type (`E...`),
        // so direct children are the whole question.
        let an_ellipsis = |node: &CppSyntaxNode| {
            node.children_with_tokens()
                .filter_map(|element| element.into_token())
                .any(|token| token.kind() == CppTokenKind::Ellipsis.into())
        };
        self.syntax()
            .children()
            .any(|child| CppPackExpansionExpr::can_cast(child.kind().into()) || an_ellipsis(&child))
            || an_ellipsis(self.syntax())
    }
}

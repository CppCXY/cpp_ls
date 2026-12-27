//! Inlay hints: what the file does not write and a reader still needs.
//!
//! # Two kinds of hint, and both are answerable
//!
//! An inlay hint is text the editor draws **in** the code — not part of the file, and not editable by accident — so the
//! bar for one is higher than for a popup: it sits in the middle of the line the user is reading. Two are worth that.
//!
//! ```text
//! a parameter's name    `scale(3, 0.5)`          →  `scale(count: 3, factor: 0.5)`   the callee's declaration
//!                                                                                     writes the names
//! a deduced type        `auto n = count();`      →  `auto n: int = count();`         the initializer's type
//!                       `for (auto& x : v)`      →  `for (auto& x: std::string& : v)` the range's element
//!                       `auto [a, b] = pair;`    →  `auto [a: int, b: double] = pair` each name's element
//!                       `auto f() { return 1; }` →  `auto f() -> int { return 1; }`   the deduced return
//! ```
//!
//! The first version of this module said the type column was *not* answerable — "the analysis has no type system, nothing
//! deduces `auto`". It grew one (`type_at` deduces from the initializer, a range's element, a structured binding, and
//! since the class-template deduction of `6e6ed31` a braced initialisation's arguments), so that paragraph became a gap
//! instead of a boundary. [`type_hints`] is the second half, and it asks the **same** reader the hover asks: one
//! implementation of "what type is this", because two would eventually disagree in front of a user.
//!
//! What is still not hinted, and why:
//!
//! * **a lambda's deduced return** — its type is unnamed and `deduced_returns_of` starts from a binding a lambda does
//!   not have;
//! * **a type written already** — `int n = 1;` needs no `int:` in front of it, and the hint would be noise.
//!
//! **A generic lambda's parameter is hinted now** — `[](auto &&x)` passed to a function that calls it with `*this`
//! gets `x: Foo&` — and that one breaks the "this layer holds one file" rule the paragraph above used to state: the
//! type comes from the callee's body, in the callee's file, which is why the deduction is a [`Session`] question and
//! this module only asks it ([`lambda_parameter_hints`]).
//!
//! [`Session`]: crate::Session
//!
//! See `docs/worklog.md` for the two that remain.
//!
//! # What makes a hint *useful* rather than noise
//!
//! Every argument of every call in the requested range could carry a name, which is what makes an editor's screen
//! unreadable. Three refusals keep the answer to the ones a reader cannot already see:
//!
//! * **the argument already says it** — `scale(count, factor)` needs no `count:` in front of `count`;
//! * **the callee is not a function this analysis can name** — a function pointer, a template parameter, an
//!   overload set nothing resolves: a hint would be a guess about which parameter list applies;
//! * **the position has no parameter** — a variadic tail, an argument past the declared parameters, an unnamed
//!   parameter. Hints are placed **by position**, so a parameter that has no name breaks the alignment for
//!   everything after it; see `crate::sema::scopes::parameters_of`.

use crate::BindingKind;
use crate::DeclKind;
use crate::file;
use crate::file::SyntaxAnalysis;
use crate::index;
use crate::sema;
use cpp_parser::CppClassDef;
use cpp_parser::CppDeclSpecifierSeq;
use cpp_parser::CppDeclaration;
use cpp_parser::CppDeclarator;
use cpp_parser::CppEnumDef;
use cpp_parser::CppInitDeclarator;
use cpp_parser::CppInitListExpr;
use cpp_parser::CppInitializer;
use cpp_parser::CppLambdaExpr;
use cpp_parser::CppNamespaceDecl;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::CppReturnStat;
use cpp_parser::CppSyntaxElement;
use cpp_parser::CppTokenKind;
use cpp_parser::is_trivia;
use cpp_parser::typed_descendants;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use cpp_parser::{CppSyntaxKind, CppSyntaxNode, SourceRange, source_range};

use crate::index::project::{Callee, aggregate_fields_of, callee_of_a_call, member_access_class};
use crate::index::types::ComputedType;
use crate::sema::call_syntax::{arguments_of, parameter_list_has_a_pack, parameter_list_of};
use crate::sema::convert::Conversion;
use crate::sema::scopes::parameters_of;
use crate::{FileView, Known, ProjectIndex};
use cpp_parser::CppAstNode;
use cpp_parser::CppAstToken;

/// **How a name hint is drawn** — a parameter's name (`count:`) or an aggregate field's designator (`.count =`).
///
/// The two call for different punctuation and different tooltips: a parameter is named at a call, a field at a brace
/// list that would otherwise need `{.count = 1}` written out. The analysis knows which is which; the LSP layer knows
/// what to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParameterStyle {
    /// A call argument: `count:` before the value.
    Named,
    /// An aggregate's braced element: `.count =` before the value.
    Field,
}

/// One parameter name, at the argument it belongs to.
///
/// The label is the *caller's* business — this protocol-less layer says which parameter a position is in, and the
/// LSP layer decides that it is drawn as `count:` with a space after it. A hint carrying a rendering would put a
/// wire format's punctuation in the crate that has no wire format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterHint {
    /// The argument's own start, in the file the request is about.
    pub offset: usize,
    /// The parameter's name, as the callee's declaration spells it.
    pub name: String,
    /// **The parameter's declared type, as the declaration spells it** — what the hint's tooltip answers with
    /// (`count: int`). `None` when the declaration was read from a tree that writes no type node, which is an empty
    /// tooltip rather than a guessed one.
    pub type_of: Option<String>,
    /// Whether the name is a parameter's (`count:`) or an aggregate field's (`.count =`).
    pub style: ParameterStyle,
}

/// **A type the file does not write**, at the place it would be written.
///
/// The label is the *caller's* business, like [`ParameterHint`]'s: this layer says which type and where it belongs, and
/// the LSP layer decides that it is drawn after the name with a colon in front of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeHint {
    /// Where the hint is drawn: the end of the name (or of `]` for a structured binding).
    pub offset: usize,
    /// The type, as the analysis spells it: `int`, `const int&`, `std::pair<int, double>`.
    pub label: String,
    /// Which of the three shapes asked for it — a consumer may draw them differently.
    pub kind: TypeHintKind,
}

/// The shapes a [`TypeHint`] can be about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeHintKind {
    /// `auto n = …` — the type the initializer gives it.
    Auto,
    /// `auto [a, b] = …` — the element each name binds.
    StructuredBinding,
    /// `auto f(…) { … }` — the return type the body deduces.
    DeducedReturn,
    /// **A generic lambda's parameter** — `[](auto &&x) {}` passed to a callable that calls it: the type the
    /// argument at the call site gives `x`, which is not visible in this file at all. Drawn like [`Auto`] (`: T`),
    /// and it is a *parameter's* type rather than a variable's.
    ///
    /// [`Auto`]: TypeHintKind::Auto
    LambdaParameter,
    /// **A deduced template argument at a call** — `make_pair<T = int, U = double>(…)`. The label is one or more
    /// `T = type` pairs, without the surrounding `<>`; the LSP layer adds that punctuation, as it does the colon for
    /// the other categories.
    TemplateArgument,
    /// **An enumerator's value** — `Red = 0`, `Blue = 6`. The label carries the `=` and is drawn after the name.
    EnumValue,
    /// **A value used where another type is expected** — `f(1.5)` for `void f(int)` draws `1.5 → int`. The label is
    /// the type the value converts *to*, drawn after the expression; only a conversion that actually happens (and
    /// that this layer can name) is hinted, so an identity or an unknown relation stays silent.
    Conversion,
}

/// **What a closing brace closes**, at the offset just after it — `} // namespace ns`.
///
/// A hint about the file's own lines rather than about a type, which is why it is not a [`TypeHint`]: the LSP layer
/// draws it as `// <label>` and adds no punctuation of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosingBraceHint {
    /// Just past the `}` — the position a label is written at.
    pub offset: usize,
    /// `namespace ns`, `class Widget`, `enum Color`, `draw()` — what the brace closes.
    pub label: String,
}

/// **The types a file does not write, in `range`.**
///
/// `type_at` answers the type of the expression at a byte offset (the session's `type_at`, which is the one reader of
/// that question), and `returns_at` answers the return type a declaration's fact records — a function's *written* `auto`
/// is replaced by the deduced spelling there, which is why this does not need a second inference.
///
/// Three refusals, each the same shape as [`parameter_hints`]'s:
///
/// * **the answer is `auto` or empty** — the deduction declined, and printing `auto` where the file already says it is
///   worse than nothing;
/// * **the position is not in `range`** — a hint outside the viewport is work the client throws away;
/// * **the declaration is not an `auto` one** — a written type is already on the line.
pub fn type_hints<F, G>(
    syntax: &SyntaxAnalysis,
    range: SourceRange,
    mut type_at: F,
    mut returns_at: G,
) -> Vec<TypeHint>
where
    F: FnMut(usize) -> Option<String>,
    G: FnMut(usize) -> Option<String>,
{
    let mut hints: Vec<TypeHint> = Vec::new();

    for node in syntax.type_nodes() {
        let kind = CppSyntaxKind::from(node.kind());
        match kind {
            // **`auto n = …` and a range-for's `auto`, which is the same node.** The specifier sequence is a sibling of
            // the declaration that holds the declarator, so the question "was this written `auto`" is asked of the
            // declaration rather than of the declarator.
            CppSyntaxKind::InitDeclarator => {
                // A structured binding is its own shape below; the declarator here holds the names — **a level
                // deeper than a child**, measured: `InitDeclarator > Declarator > StructuredBinding`. The children test
                // never fired, so the range-for's `auto` drew the element type on top of the per-name hint and a reader
                // saw `name: const std::string` twice.
                if node.descendants().any(|child| {
                    CppSyntaxKind::from(child.kind()) == CppSyntaxKind::StructuredBinding
                }) {
                    continue;
                }
                if !contains(range, node.text_range().start().into())
                    || !writes_auto_in_the_declaration(node)
                {
                    continue;
                }
                let Some(name) = the_name_of_a_declarator(node) else {
                    continue;
                };
                let at = usize::from(name.text_range().end());
                if !contains(range, at) {
                    continue;
                }
                if let Some(mut label) = type_at(usize::from(name.text_range().start()))
                    && is_a_type_spelling(&label)
                {
                    // **The declarator's own `&` is part of the binding's type, and a range-for's element deduction
                    // drops it.** `type_at` answers the element's type — `Widget` — because the element is reached by
                    // `operator*`, which returns a reference; the `auto&` that says how the loop binds it is the
                    // declarator's. Measured: `for (auto& w : ws)` drew `: Widget` while `auto& r = w;` drew
                    // `: Widget&` — the same declaration shape, answered by two paths, and only one of them added it.
                    // `const` is the same question: `const auto& w` is `const Widget&`, and the element is not const.
                    if let Some(reference) = the_reference_a_declarator_writes(node)
                        && !label.ends_with('&')
                    {
                        label.push_str(reference);
                    }
                    if the_declaration_writes_const(node) && !label.starts_with("const") {
                        label = format!("const {label}");
                    }
                    hints.push(TypeHint {
                        offset: at,
                        label,
                        kind: TypeHintKind::Auto,
                    });
                }
            }
            // **`auto [a, b] = …`** — each name binds one element, and each is asked separately: `a: int, b: double`
            // is what a reader of the line needs, and one label for the whole list would have to invent a notation for
            // "the pair's two halves".
            CppSyntaxKind::StructuredBinding => {
                if !contains(range, node.text_range().start().into()) {
                    continue;
                }
                for name in node.children() {
                    if CppSyntaxKind::from(name.kind()) != CppSyntaxKind::NameExpr {
                        continue;
                    }
                    let at = usize::from(name.text_range().end());
                    if !contains(range, at) {
                        continue;
                    }
                    if let Some(label) = type_at(usize::from(name.text_range().start()))
                        && is_a_type_spelling(&label)
                    {
                        hints.push(TypeHint {
                            offset: at,
                            label,
                            kind: TypeHintKind::StructuredBinding,
                        });
                    }
                }
            }
            // **A lambda with no written return type** — `[](int v) { return v * 10; }` is an `int`, and the
            // deduction for it already exists (`a_lambdas_return_type`, which a *call* of the lambda uses). The hint goes
            // where the trailing `-> T` would be written: just before the body, after the specifiers.
            CppSyntaxKind::LambdaExpr => {
                if !contains(range, node.text_range().start().into()) {
                    continue;
                }
                let Some(body) = node
                    .children()
                    .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::CompoundStat)
                else {
                    continue;
                };
                // **The file's own answer wins.** `[](int v) noexcept -> int { … }` states the type; a hint that repeated
                // it would be noise, and one that disagreed with it would be a lie.
                if node
                    .descendants_with_tokens()
                    .filter_map(|element| element.into_token())
                    .take_while(|token| token.text_range().start() < body.text_range().start())
                    .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Arrow)
                {
                    continue;
                }
                let at = usize::from(body.text_range().start());
                if !contains(range, at) {
                    continue;
                }
                if let Some(label) = sema::declarations::a_lambdas_return_type(node, &[])
                    && is_a_type_spelling(&label)
                {
                    hints.push(TypeHint {
                        offset: at,
                        label,
                        kind: TypeHintKind::DeducedReturn,
                    });
                }
            }
            // **`auto f(…)`** — the return type the body deduces, drawn after the parameter list where a trailing
            // return type would be written.
            CppSyntaxKind::Declaration | CppSyntaxKind::FunctionDef => {
                if !contains(range, node.text_range().start().into()) {
                    continue;
                }
                // **The declarator, however the declaration wraps it**: `auto one() { … }` is
                // `Declaration > [DeclSpecifierSeq "auto", InitDeclarator > Declarator > [NameExpr, ParameterList]]`,
                // and a direct-child search for `Declarator` found the `InitDeclarator` and stopped. Bounded to the
                // declarator's subtree, a `ParameterList` is a *function* declarator's — an expression's argument list
                // is an `ArgumentList`, a different kind.
                let Some(declarator) = node.children().find(|child| {
                    matches!(
                        CppSyntaxKind::from(child.kind()),
                        CppSyntaxKind::Declarator | CppSyntaxKind::InitDeclarator
                    )
                }) else {
                    continue;
                };
                let Some(list) = declarator.descendants().find(|child| {
                    CppSyntaxKind::from(child.kind()) == CppSyntaxKind::ParameterList
                }) else {
                    continue;
                };
                if !writes_auto_in_the_declaration(node) {
                    continue;
                }
                // **A trailing return type is already written.** `auto f() -> int` states the type after the `)`, so a
                // hint would print the line twice — the same refusal the lambda branch above makes, with the same test.
                // Measured on `corpus/findings/templates.cpp`: `auto use_them() -> int` showed the written `-> int`
                // *and* a second one from the hint.
                if declarator
                    .descendants_with_tokens()
                    .filter_map(|element| element.into_token())
                    .filter(|token| token.text_range().start() >= list.text_range().end())
                    .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Arrow)
                {
                    continue;
                }
                // **After the specifiers, where a trailing return type would go.** `const`, `noexcept` and the ref
                // qualifiers are written *inside* the declarator, after its parameter list
                // (`Declarator "f() const noexcept"`), so the list's end drew the hint between `)` and `const` — the
                // editor showed `auto f() -> int const noexcept`. The place a trailing return type is written is the
                // body's start when there is one, and the end of the declarator — just before the `;` — otherwise.
                let at = match node
                    .children()
                    .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::CompoundStat)
                {
                    Some(body) => usize::from(body.text_range().start()),
                    None => usize::from(declarator.text_range().end()),
                };
                if !contains(range, at) {
                    continue;
                }
                let Some(name) = the_name_of_a_declarator(node) else {
                    continue;
                };
                if let Some(label) = returns_at(usize::from(name.text_range().start()))
                    && is_a_type_spelling(&label)
                {
                    hints.push(TypeHint {
                        offset: at,
                        label,
                        kind: TypeHintKind::DeducedReturn,
                    });
                }
            }
            _ => {}
        }
    }

    hints
}

/// **Was this declaration written with `auto`** — in its specifier sequence, however it is nested?
///
/// The specifiers are a sibling of the declarator's parent (`Declaration > [DeclSpecifierSeq, InitDeclarator]`), and a
/// range-for's are inside the for statement's own declaration; walking the ancestors of the node asked about is what makes
/// both the same question.
fn writes_auto_in_the_declaration(node: &CppSyntaxNode) -> bool {
    // **The node's own specifiers first**: an `InitDeclarator`'s are its parent declaration's, while a `Declaration` or
    // `FunctionDef` that is asked about *is* the declaration — the walk from `ancestors()` alone missed `auto one()`.
    let own = node
        .children()
        .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::DeclSpecifierSeq);
    let enclosing = node.ancestors().take(4).find_map(|ancestor| {
        ancestor
            .children()
            .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::DeclSpecifierSeq)
    });
    own.or(enclosing).into_iter().any(|specifiers| {
        specifiers.descendants().any(|child| {
            let kind = CppSyntaxKind::from(child.kind());
            // **`auto` arrives as a `BuiltinType`** whose token is `AutoKeyword` (the grammar's own table) — the
            // `AutoType` kind exists for another shape. Both are the placeholder and both mean the same; asking only
            // for `AutoType` matched nothing, and every `auto` in the file went unhinted.
            kind == CppSyntaxKind::AutoType
                || (kind == CppSyntaxKind::BuiltinType && child.text().to_string().trim() == "auto")
        })
    })
}

/// **The reference a declarator writes** — `&`, `&&`, or nothing.
///
/// The declarator's own operators are the part a deduction from the initializer does not carry: `auto& r = w` may be
/// answered `Widget&` by the type layer already, while a range-for's element is answered as the element's own type and
/// the `&` that binds it has to come from here.
fn the_reference_a_declarator_writes(node: &CppSyntaxNode) -> Option<&'static str> {
    let declarator = node
        .children()
        .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::Declarator)?;
    let suffix = CppDeclarator::cast(declarator)?.get_type_suffix();
    if suffix.contains("&&") {
        Some("&&")
    } else if suffix.contains('&') {
        Some("&")
    } else {
        None
    }
}

/// **Does the declaration this declarator belongs to write `const`?**
///
/// A binding's `const` is the declaration's, not the deduced element's: `for (const auto& w : ws)` binds a
/// `const Widget&`, and the element type the range answers with is a plain `Widget`.
fn the_declaration_writes_const(node: &CppSyntaxNode) -> bool {
    node.ancestors()
        .take(4)
        .filter_map(|ancestor| {
            ancestor
                .children()
                .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::DeclSpecifierSeq)
        })
        .any(|specifiers| {
            specifiers
                .text()
                .to_string()
                .split_whitespace()
                .any(|word| word == "const")
        })
}

/// The name a declarator declares — its innermost `NameExpr`, which is the identifier a reader sees.
fn the_name_of_a_declarator(node: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    let name = node
        .descendants()
        .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::NameExpr)?;
    if name.text().to_string().trim().is_empty() {
        return None;
    }
    Some(name)
}

/// **Is this spelling a type a reader can use** — not the placeholder, not empty?
///
/// `auto` is the word the file already wrote: printing it in a hint says the analysis declined while looking like an
/// answer. `Display` of a deduced type never carries it, so this is a guard against a caller whose answer was the
/// placeholder's spelling.
fn is_a_type_spelling(label: &str) -> bool {
    let label = label.trim();
    !label.is_empty()
        && label != "auto"
        && !label.contains("auto")
        && !names_only_implementation_machinery(label)
}

/// **Does this spelling name a header's implementation rather than a type a reader can write?**
///
/// `auto pair = std::make_pair(1, 2.0)` was answered
/// `pair<__decay_and_strip<_T1>::__type, __decay_and_strip<_T2>::__type>` — the *declaration's* return spelling, with
/// its own template parameters unsubstituted. A hint exists to show a type a reader could write down, and that is
/// not one: the markers below are libstdc++'s `decltype` machinery, and printing them is worse than silence. The real
/// fix is to substitute the call's deduced arguments into the return type; until then the hint is dropped.
fn names_only_implementation_machinery(label: &str) -> bool {
    const MACHINERY: [&str; 6] = [
        // libstdc++'s `decltype` plumbing.
        "__decay_and_strip",
        "__decay_t",
        "__remove_reference_t",
        "__type_identity_t",
        "::__type",
        // MSVC's, measured on the same shape: `auto pair = std::make_pair(1, 2.0)` answered
        // `pair<_Unrefwrap_t<int>, _Unrefwrap_t<double>>` in a `<utility>` closure.
        "_Unrefwrap_t",
    ];
    MACHINERY.iter().any(|marker| label.contains(marker))
}

/// **A member call's parameter shapes, from the declaration itself.**
///
/// A hint needs the *names* a declaration writes, and those do not change with a class's template arguments:
/// `std::vector<int>::insert` and `std::vector<char>::insert` declare the same `position` and `value`. What used to be
/// slow was the way the member was *found* — `members_of` on an instantiated container walks its base chain and
/// substitutes every member's type — and a hint never needed that walk. `member_fact` answers by the qualified name
/// `<class>::<member>` first, and only walks bases when the name is not the class's own: the right candidate, and the
/// first one, which is all a hint has to show.
///
/// This is why the standard library needed no special case. The old check (`a_standard_library_member_call`) refused
/// every member call whose object's class started with `std::`, as a way of avoiding that walk; the walk was the
/// problem, not the library. A std header is a header, and its facts are as readable as any other file's.
fn member_call_parameter_shapes(
    shapes: &sema::declarations::ShapeTable,
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
    call: &CppSyntaxNode,
) -> Option<Vec<ParameterShape>> {
    let callee = call.children().next()?;
    let access = sema::resolve::member_access_of(&callee)?;
    let Known::Yes((object_type, _)) = index::project::type_of_expression(
        index,
        &mut |_: &Path| None,
        &view.scopes,
        &view.root,
        &view.path,
        &access.object,
        0,
    ) else {
        return None;
    };
    // The class a member question is asked with: a reference, a qualifier and one pointer are transparent.
    let class = member_access_class(&object_type)?;
    let Known::Yes((fact, file)) = index::project::member_fact(
        shapes,
        index,
        &view.scopes,
        &view.root,
        &view.path,
        &class,
        &access.member,
        None,
    ) else {
        return None;
    };
    let parameters = index.parameter_facts_of(&file, &fact);
    (!parameters.is_empty()).then(|| shapes_of_facts(index, &parameters))
}

/// **Is this call written `object.member(…)` / `object->member(…)`?**
///
/// The shape, not the class: a member call is answered from its declaration's fact (see
/// [`member_call_parameter_shapes`]), and the callee being a member access is what says so.
fn is_a_member_call(call: &CppSyntaxNode) -> bool {
    call.children()
        .next()
        .is_some_and(|callee| sema::resolve::member_access_of(&callee).is_some())
}

/// **One parameter, as a hint needs it**: the name a label draws and the type a tooltip answers with.
///
/// `None` in the outer option is an unnamed parameter — the position is still real, which is why the list keeps it.
type ParameterShape = Option<(String, Option<String>)>;

/// **The parameters a call through a *class* hands its arguments** — see [`constructor_parameter_shapes`].
///
/// A constructor's own type is the class, and the shape a reader needs is the same as any call's: the parameter's
/// name and the type it was declared with. Read from the **fact** ([`ParameterFact::type_of`]) because the class is
/// usually in a header and the hint must not wait for that header's rendering.
fn shapes_of_facts(
    index: &dyn crate::index::project::TypeIndex,
    facts: &[index::params::ParameterFact],
) -> Vec<ParameterShape> {
    facts
        .iter()
        .map(|parameter| {
            let name = parameter.name.as_ref()?.to_string();
            let type_of = index
                .parameter_type(parameter)
                .map(|known| known.to_string());
            Some((name, type_of))
        })
        .collect()
}

/// **The parameters of a written list, with the types the list writes** — the tree-side counterpart of
/// [`shapes_of_facts`]. `CppParam::get_type_text` is the same reader the return-type deduction uses, so a
/// parameter's `const Widget&` is one spelling rather than a base specifier plus a promise about the declarator.
fn shapes_of_list(list: &CppSyntaxNode) -> Vec<ParameterShape> {
    parameters_of(list)
        .into_iter()
        .map(|(parameter, declared)| {
            let (name, _) = declared?;
            let type_of = CppParam::cast(parameter).map(|parameter| parameter.get_type_text());
            Some((
                name.text(),
                type_of.filter(|written| !written.trim().is_empty()),
            ))
        })
        .collect()
}

/// **The call was written by the reader, not synthesized by a macro body.**
///
/// A hint is drawn in front of a token the reader can see. A call inside a macro's expansion reports at the
/// invocation, where its argument is not written at all, so its parameter label would land on the macro name or
/// another token of the call site. The callee is the token whose provenance decides this: an argument the reader
/// passed into the macro is genuinely theirs, while the callee the body supplies is the expansion's.
fn a_call_the_reader_wrote(view: &FileView, call: &CppSyntaxNode) -> bool {
    call.children()
        .next()
        .is_some_and(|callee| view.was_written_as_source(source_range(callee.text_range())))
}

/// **The parameter names for the calls in `range`** — what an editor draws as inlay hints.
///
/// `range` is the visible range a client asked about, in the file's own coordinates. Hints are placed at the
/// arguments themselves, and an argument is hinted only when it is inside the range: a hint outside the visible
/// area is work the client throws away.
///
/// # The files this reads
///
/// A call's parameter names are in the **callee's** file, which is usually not the file the cursor is in: `f(1)`
/// in a `.cpp` is declared in a header. The names come from the declaration's *scope* rather than from a text
/// reading of its parameter list, so the declaring file has to be parsed — and `view_of` is how, with the file
/// being edited already in hand so that a same-file call costs nothing. Each declaring file is parsed **once per
/// request** however many calls reach it, which is the whole reason for the map below.
pub fn parameter_hints<F>(
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
    syntax: &SyntaxAnalysis,
    range: SourceRange,
    mut view_of: F,
) -> Vec<ParameterHint>
where
    F: FnMut(&Path) -> Option<FileView>,
{
    let mut hints = Vec::new();

    // Declaring files, parsed once each: a file with twenty calls into it is parsed once, not twenty times.
    let mut declaring: HashMap<PathBuf, FileView> = HashMap::new();
    // **One memo for the whole answer, and the declaration tables inside it.** `callee_of_a_call` used to build a
    // fresh `TypeMemo` and a fresh `ShapeTable` per call, so a file whose calls name the same variables (`channel`,
    // `proc`, …) re-resolved every one of them from scratch and re-walked the file's declarations for each. Measured
    // on `channel.c`: four calls at **160 ms each**, on every request; the whole answer was 904 ms.
    let types = index::project::TypeMemo::sharing(view.shapes());

    for call in syntax.calls_in(range) {
        if !a_call_the_reader_wrote(view, &call) {
            continue;
        }
        // **A call with nothing to hint cannot produce a hint, and resolving it is the expensive part.**
        //
        // The containment test below is the one that decides whether any hint is emitted for an argument — and it ran
        // *after* the callee was resolved. Measured on `EmmyLuaCodeStyle` with `CPPLS_TRACE_INLAY=1`: `inlayHint` spent
        // **80 ms** in this loop for **nine** hints, and the fourteen calls that did resolve accounted for ~14 ms of
        // it; the rest was the calls that resolve to nothing and were thrown away one line later. A hint is drawn at
        // an argument, so "is any argument inside the requested range" is the cheapest sufficient test, and it is
        // available before any lookup.
        let Some(arguments) = arguments_of(&call) else {
            continue;
        };
        let asked_about = arguments
            .iter()
            .any(|argument| contains(range, argument.text_range().start().into()));
        if !asked_about {
            continue;
        }

        // **Where a hint's milliseconds go**, when asked. One line per call separates them, and a
        // repeated callee spelling is visible in it.
        // **Printed before the resolution, not only after it.** A call that never finishes never reaches the report
        // below — measured: `inlayHint` on `containers.cpp` sat in one call for sixteen seconds and a gigabyte, and the
        // last line the trace had printed was the call *before* it. This line is what names it.

        // **The parameters of the call's declaration** — a function's own, or, when the callee names a **class**, the
        // constructor's. `Widget(3, 4)` is a temporary of `Widget`: the class's scope holds fields, but the class also
        // *declares constructors*, and a constructor declares parameters. Reported from `EmmyLuaCodeStyle`:
        // `LuaParser(file, std::move(luaLexer.GetTokens()))` showed no hints at all — the constructor branch is what
        // answers there, and the function branch below is unchanged for every other call.
        // **The declaration's own parameters, then a callable object's `operator()`, then a lambda's own list.** The
        // order matters: a *free function* call resolves in the first branch, and only a callee that names no
        // function at all — a variable — reaches the others. The other order would read a function's **return** type
        // and hint its `operator()`'s parameters for a call the function itself declares.
        // **A callee that names no function is a variable, and there are two kinds**: an object of a class that
        // declares `operator()`, and a closure — which has no name for its type and is in no index, so its own
        // parameter list beside the declaration is the only evidence.
        let a_variables_call = || {
            callable_object_parameter_shapes(index, view, &call, arguments.len())
                .or_else(|| a_lambdas_parameter_shapes(view, &call, arguments.len()))
        };
        let written = call
            .children()
            .next()
            .map(|callee| callee.text().to_string())
            .unwrap_or_default();
        let constructed =
            constructor_parameter_shapes(index, view, &written, arguments.len(), false);
        let names = constructed.or_else(|| {
            // **A member call is answered from its declaration's fact first.** No member list, no type substitution:
            // the parameter names are the declaration's, and a std header's declaration is as readable as a
            // project's. See `member_call_parameter_shapes` — this is the path the old `std::` check was hiding. A
            // class the fact lookup cannot place (a `this` call, a type only the buffer knows) falls through to the
            // general resolution below, which answers the way it always did.
            if is_a_member_call(&call)
                && let Some(shapes) =
                    member_call_parameter_shapes(types.shapes(), index, view, &call)
            {
                return Some(shapes);
            }
            let Known::Yes(callee) = callee_of_a_call(
                &types,
                types.shapes(),
                index,
                &mut |_: &Path| None,
                &view.scopes,
                &view.root,
                &view.path,
                &call,
            ) else {
                // No declaration, or none this layer can place: the parameter list is unknown, and a hint naming the
                // wrong parameter is a wrong answer printed into the code.
                return a_variables_call();
            };

            let names = parameter_shapes_for(view, &callee, &mut declaring, &mut view_of);

            let variables = a_variables_call();
            names.or(variables)
        });
        let Some(names) = names else {
            continue;
        };
        // The arguments were read before the callee: they are what decides whether this call is worth resolving.
        for (argument, shape) in arguments.iter().zip(names.iter()) {
            // A parameter with no name breaks the alignment for every parameter *after* it rather than shifting
            // them up: see `parameters_of`. Nothing is hinted for a position nothing declares.
            let Some((name, type_of)) = shape else {
                continue;
            };

            if !contains(range, argument.text_range().start().into()) {
                continue;
            }

            // The argument already spells the parameter, so the hint would repeat the line back at the reader.
            if argument.text().to_string().trim() == name {
                continue;
            }

            hints.push(ParameterHint {
                offset: argument.text_range().start().into(),
                name: name.clone(),
                type_of: type_of.clone(),
                style: ParameterStyle::Named,
            });
        }
    }

    hints
}

/// **What an Ascend C kernel launch says** — the names of the `<<<blockDim, l2ctrl, stream>>>` configuration, and
/// the kernel's own parameter names at the argument list after it.
///
/// A launch is not a call: the triple-chevron group is an execution configuration (`kernel<<<blockDim, l2ctrl,
/// stream>>>(arguments)`), holds three positions that are not declared anywhere a reader can jump to, and the current
/// parameter-name walk only knows `CallExpr`. The three words are Ascend C's own: `blockDim` is the number of AI Core
/// blocks the kernel runs on, `l2ctrl` is reserved (`nullptr`) and `stream` is the aclrtStream that orders the work.
/// The arguments after the group are the kernel call's; their parameter names come from the kernel declaration, the
/// same question a function call asks when the callee resolves to a parameter list.
///
/// Only the Ascend C caller invokes this (CUDA's `<<<grid, block, shared, stream>>>` names differ). The three
/// configuration hints carry no invented type.
pub fn ascend_launch_hints<F>(
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
    syntax: &SyntaxAnalysis,
    range: SourceRange,
    mut view_of: F,
) -> Vec<ParameterHint>
where
    F: FnMut(&Path) -> Option<FileView>,
{
    const CONFIGURATION: [&str; 3] = ["blockDim", "l2ctrl", "stream"];
    let mut hints = Vec::new();
    let mut declaring: HashMap<PathBuf, FileView> = HashMap::new();
    let types = index::project::TypeMemo::sharing(view.shapes());

    for launch in syntax.launches_in(range) {
        // **The launch node's children are `[callee, configuration ArgumentList, arguments…]`.** The parser appends
        // the call arguments after `>>>` directly to the launch node, without a second ArgumentList wrapper.
        let mut children = launch.children();
        let Some(_callee) = children.next() else {
            continue;
        };
        let Some(configuration) = children.next() else {
            continue;
        };
        if CppSyntaxKind::from(configuration.kind()) != CppSyntaxKind::ArgumentList {
            continue;
        }
        for (at, argument) in configuration.children().enumerate() {
            let Some(name) = CONFIGURATION.get(at) else {
                break;
            };
            let offset = usize::from(argument.text_range().start());
            if contains(range, offset) {
                hints.push(ParameterHint {
                    offset,
                    name: (*name).to_string(),
                    type_of: None,
                    style: ParameterStyle::Named,
                });
            }
        }

        // **The arguments after `>>>` are the kernel call's.** An ArgumentList wrapper is accepted too, for the
        // shape a parser that groups call arguments could produce.
        let arguments: Vec<CppSyntaxNode> = match children.next() {
            Some(child) if CppSyntaxKind::from(child.kind()) == CppSyntaxKind::ArgumentList => {
                child.children().collect()
            }
            Some(child) => std::iter::once(child).chain(children).collect(),
            None => Vec::new(),
        };
        let Some(first) = arguments.first() else {
            continue;
        };
        if !contains(range, first.text_range().start().into()) {
            continue;
        }
        let Known::Yes(callee) = callee_of_a_call(
            &types,
            types.shapes(),
            index,
            &mut |_: &Path| None,
            &view.scopes,
            &view.root,
            &view.path,
            &launch,
        ) else {
            continue;
        };
        let Some(names) = parameter_shapes_for(view, &callee, &mut declaring, &mut view_of) else {
            continue;
        };
        for (argument, shape) in arguments.iter().zip(names.iter()) {
            let Some((name, type_of)) = shape else {
                continue;
            };
            let offset = usize::from(argument.text_range().start());
            if contains(range, offset) {
                hints.push(ParameterHint {
                    offset,
                    name: name.clone(),
                    type_of: type_of.clone(),
                    style: ParameterStyle::Named,
                });
            }
        }
    }
    hints
}

/// **What a call through an *object* hands its arguments** — the parameter names of the class's `operator()`.
///
/// `std::views::filter(numbers, pred)` calls a function-like object: `filter` is a `std::ranges::views::_Filter`
/// variable, so [`callee_of_a_call`] finds a *variable* and there is no function declaration to read a parameter
/// list from — the call had no hints at all. Reported from an editor with the `views` adaptors, where every call is
/// this shape.
///
/// The type of the callee is the class, and the class declares `operator()`; its parameters are the answer, read from
/// the **fact** (`DeclFact::parameter_list`) so a header need not be rendered first. Only an **exact** arity match is
/// accepted: `_Filter` declares `operator()(_Range&&, _Pred&&)` and nothing else, so the one-argument closure form
/// `views::filter(pred)` — which really goes through the adaptor-closure base's pack — must keep its silence rather
/// than label the predicate `__r`.
fn callable_object_parameter_shapes(
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
    call: &CppSyntaxNode,
    passed: usize,
) -> Option<Vec<ParameterShape>> {
    let callee = call.children().next()?;
    let Known::Yes((type_of, _)) = index::project::type_of_expression(
        index,
        &mut |_: &Path| None,
        &view.scopes,
        &view.root,
        &view.path,
        &callee,
        0,
    ) else {
        return None;
    };
    // A *free function* has a type too — its return type — and naming it here would read a called object that is
    // not one. The callable shape is a class, which is what `class_name` says.
    let class = type_of.class_name()?;
    let Known::Yes(list) =
        index::project::members_of(index, &view.scopes, &view.root, &view.path, class)
    else {
        return None;
    };
    let mut best: Option<Vec<ParameterShape>> = None;
    for member in &list.members {
        let Some(fact) = index.member_fact(member) else {
            continue;
        };
        if fact.name != "operator()" {
            continue;
        }
        let names = shapes_of_facts(
            index,
            &index.parameter_facts_of(&index.member_path(member)?, &fact),
        );
        if names.is_empty() {
            continue;
        }
        if names.len() != passed {
            continue;
        }
        if best.is_none() {
            best = Some(names);
        }
    }
    best
}

/// **What a call of a variable that holds a lambda hands its arguments** — the lambda's own parameter names.
///
/// ```cpp
/// auto by_value = [counter]() mutable { return ++counter; };
/// by_value();                                     // nothing is written after the name
/// auto initialised = [value = counter + 10]() -> int { return value; };
/// initialised();
/// ```
///
/// The callee names a *variable*, so there is no function declaration and no class with an `operator()` either — a
/// closure type is unnamed and is in no index. The lambda's parameter list is in the tree, in the declaration's own
/// initialiser, and it is the only answer: reported from an editor on a file of lambdas, where **every** call through
/// one of them was unhinted (`by_ref()`, `empty()`, `by_value()`, `template_lambda(4)`, `capture_pack(1, 2, 3)` …).
///
/// The arity has to match, and a **pack** takes any count from its position on: `[](auto... args)` is one parameter and
/// any number of arguments, which is what `capture_pack(1, 2, 3)` passes.
fn a_lambdas_parameter_shapes(
    view: &FileView,
    call: &CppSyntaxNode,
    passed: usize,
) -> Option<Vec<ParameterShape>> {
    let callee = call.children().next()?;
    // A member call is its receiver's question (`w.f(…)`), and a qualified name is not a variable of this file.
    if sema::check::member_access_above(&callee).is_some() {
        return None;
    }
    let at = usize::from(callee.text_range().start());
    let Known::Yes(binding) = sema::resolve::definition_at(&view.scopes, &view.root, at) else {
        return None;
    };
    if binding.kind != BindingKind::Variable {
        return None;
    }
    // **The declaration this name is in**, and the lambda its initialiser holds. The declarator is asked for by the
    // binding's own name range, so a declaration of two lambdas on one line answers for the right one.
    let declarator = sema::types::declarator_declaring(&view.root, binding.name_range)?;
    let holder = declarator.parent()?;
    let lambda = typed_descendants::<CppLambdaExpr>(&holder).next()?;
    let list = lambda.get_params()?;
    let names = shapes_of_list(list.syntax());
    let a_pack = parameter_list_has_a_pack(&list);
    if names.len() != passed && !(a_pack && names.len() < passed) {
        return None;
    }
    Some(names)
}

/// The parameter names of the declaration a call names, or `None` when they cannot be read.
/// **The parameter names a call of a class hands its arguments** — the constructor's, chosen by the argument count.
///
/// `Widget(3, 4)` names a type, and a type's scope holds its *fields*: reading that scope would label `3` with some
/// member's name, which is why this layer used to refuse a call of a class outright. The right answer is one step
/// further: the class declares **constructors**, each with its own parameters, and the one that can take this many
/// arguments is the one being called. `EmmyLuaCodeStyle`'s `LuaParser(file, std::move(luaLexer.GetTokens()))` is the
/// shape — two arguments and a constructor taking two parameters.
///
/// The list is read from the **fact** (`DeclFact::parameter_list`), because the class is usually declared in a header
/// and the hint must not wait for that header's rendering. When several constructors can take the arguments, the one
/// with the fewest parameters wins: `Widget(Source&, Tokens&)` beats `Widget(Source&, Tokens&, int extra = 0)` for a
/// two-argument call, and a constructor with defaults beyond the call's arity is not chosen over an exact one.
///
/// `None` for a class that writes no constructor at all — aggregate initialization names no parameters, and a field's
/// name is not one.
fn constructor_parameter_shapes(
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
    written: &str,
    passed: usize,
    // **A braced list is list-initialization**, where an `initializer_list` constructor is considered first and takes
    // the whole list as one argument. A parenthesized call cannot choose one that way.
    list_initialization: bool,
) -> Option<Vec<ParameterShape>> {
    // A qualified spelling names the class by its last segment: `ns::Widget(1, 2)`, and a `const Widget` declarator
    // names it by its last word.
    let written = written.trim();
    let written = written.split_whitespace().last().unwrap_or(written);
    let name = written.rsplit("::").next().unwrap_or(written).trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_')
    {
        return None;
    }
    let Known::Yes(found) = index.definitions(name, &view.path) else {
        return None;
    };
    let mut best: Option<Vec<ParameterShape>> = None;
    for declaration in &found.found {
        let Some(fact) = index.definition_fact(declaration) else {
            continue;
        };
        // A constructor is filed under its class's name, in the class's own scope.
        if fact.kind != DeclKind::Function || fact.name != name {
            continue;
        }
        let Some(scope) = fact.scope.as_deref() else {
            continue;
        };
        if scope.rsplit("::").next().map(str::trim) != Some(name) {
            continue;
        }
        let Some(file) = index.definition_path(declaration) else {
            continue;
        };
        let parameters = index.parameter_facts_of(&file, &fact);
        let names = shapes_of_facts(index, &parameters);
        if names.is_empty() {
            continue;
        }
        // **An `initializer_list` constructor consumes the whole brace list**, and a per-element hint would name the
        // list itself at its first element: `std::vector<int> v{1, 2, 3}` used to label `1` with `__l:`, or — worse —
        // match a three-parameter constructor and label `1, 2, 3` with names the language never gives them. Measured:
        // a class declaring both `V(std::initializer_list<int>)` and `V(int, int, int)` answered `n:`, `value:`,
        // `extra:` for `V v{1, 2, 3}`, while the language calls the list constructor. There is no way to draw "this
        // element belongs to a list argument", so the construction is not hinted at all.
        //
        // The question is asked of the fact's **own declared type**, not of [`ProjectIndex::parameter_type`]: a
        // parameter written `std::initializer_list<int>` may not resolve — a header this project has not indexed, or
        // a fixture's stub — while its spelling still says what the constructor takes.
        if list_initialization
            && parameters.first().is_some_and(|parameter| {
                parameter
                    .type_of
                    .computed()
                    .is_some_and(|declared| declared.to_string().contains("initializer_list"))
            })
        {
            return None;
        }
        if names.len() < passed {
            continue;
        }
        if best.as_ref().is_none_or(|known| names.len() < known.len()) {
            best = Some(names);
        }
    }
    best
}

fn parameter_shapes_for<F>(
    view: &FileView,
    callee: &Callee,
    declaring: &mut HashMap<PathBuf, FileView>,
    view_of: &mut F,
) -> Option<Vec<ParameterShape>>
where
    F: FnMut(&Path) -> Option<FileView>,
{
    // The file being edited is already parsed, and a same-file call is the common case.
    let declared_in = if callee.file == view.path {
        view
    } else {
        if !declaring.contains_key(&callee.file) {
            declaring.insert(callee.file.clone(), view_of(&callee.file)?);
        }

        declaring.get(&callee.file).expect("just inserted")
    };

    let list = parameter_list_of(declared_in, callee.name_offset)?;
    let names = shapes_of_list(&list);

    (!names.is_empty()).then_some(names)
}

/// Every call in the tree whose own start is inside `range`.
///
/// The **start** decides, not the whole extent: a call that begins above the visible area and ends inside it is
/// still the call the reader is looking at, and one that begins inside and ends below is drawn from its first
/// line. What matters is that the arguments — which is where the hints go — are inside, and each is checked
/// against the range on its own.
/// Is an offset inside a range?
fn contains(range: SourceRange, offset: usize) -> bool {
    offset >= range.start_offset && offset <= range.end_offset()
}

/// **Deduced template arguments at a call** — `make_pair<T = int, U = double>(1, 2.0)`.
///
/// `callee` answers the call's template parameter names, the parameter types as the declaration spells them, and where
/// the hint belongs (the end of the callee name); `argument_type` answers each argument's type. A parameter type that is
/// exactly a template parameter, however many `const`/`&`/`*` spell it, binds that parameter to the argument's type.
/// A parameter type this layer cannot match (`std::pair<T, U>`) yields no binding for that position rather than a
/// guess, and a call with no binding at all gets no hint.
pub fn template_argument_hints<C, A>(
    syntax: &SyntaxAnalysis,
    view: &FileView,
    range: SourceRange,
    mut callee: C,
    mut argument_type: A,
) -> Vec<TypeHint>
where
    C: FnMut(&CppSyntaxNode) -> Option<(usize, Vec<String>, Vec<String>)>,
    A: FnMut(&CppSyntaxNode) -> Option<String>,
{
    let mut hints = Vec::new();
    for call in syntax.calls_in(range) {
        if !a_call_the_reader_wrote(view, &call) {
            continue;
        }
        let Some((at, names, parameter_types)) = callee(&call) else {
            continue;
        };
        if names.is_empty() {
            continue;
        }
        let Some(arguments) = arguments_of(&call) else {
            continue;
        };
        let mut deduced: Vec<(String, String)> = Vec::new();
        for (parameter, argument) in parameter_types.iter().zip(arguments.iter()) {
            let Some(name) = a_template_parameter_in(parameter, &names) else {
                continue;
            };
            let Some(argument_type) = argument_type(argument) else {
                continue;
            };
            let argument_type = argument_type.trim();
            if !is_a_type_spelling(argument_type) {
                continue;
            }
            if !deduced.iter().any(|(known, _)| known == name) {
                deduced.push((name.to_string(), argument_type.to_string()));
            }
        }
        if deduced.is_empty() {
            continue;
        }
        let label = deduced
            .into_iter()
            .map(|(name, argument)| format!("{name} = {argument}"))
            .collect::<Vec<_>>()
            .join(", ");
        hints.push(TypeHint {
            offset: at,
            label,
            kind: TypeHintKind::TemplateArgument,
        });
    }
    hints
}

/// **The template parameter a written parameter type binds**, if it is one: `T`, `const T&`, `T&&` and `T*` all bind
/// `T`; `std::pair<T, U>` binds neither.
fn a_template_parameter_in<'a>(parameter: &str, names: &'a [String]) -> Option<&'a str> {
    let mut written = parameter.trim();
    loop {
        let shorter = written
            .strip_prefix("const ")
            .or_else(|| written.strip_prefix("volatile "))
            .or_else(|| written.strip_suffix('&'))
            .or_else(|| written.strip_suffix('*'))
            .map(str::trim);
        match shorter {
            Some(shorter) if shorter != written => written = shorter,
            _ => break,
        }
    }
    names
        .iter()
        .find(|name| name.as_str() == written)
        .map(String::as_str)
}

/// **An enumerator's value, for each enumeration in `range`** — `Red = 0`, `Green = 5`, `Blue = 6`.
///
/// The label is drawn after the name, where an initializer would be written, and only where the value is known. The
/// analysis folds it (`sema::constant`), so an enumerator written `= 1 << 4` or `= Other + 1` is answered by the same
/// reader a hover uses, not by a second scanner in this layer. An enumerator whose value cannot be folded gets no hint
/// rather than a guessed number.
pub fn enum_value_hints<V>(
    syntax: &SyntaxAnalysis,
    range: SourceRange,
    mut value_at: V,
) -> Vec<TypeHint>
where
    V: FnMut(usize) -> Option<i64>,
{
    let mut hints = Vec::new();
    for node in syntax.enums().iter().cloned() {
        let Some(enumeration) = CppEnumDef::cast(node) else {
            continue;
        };
        let Some(body) = enumeration.get_body() else {
            continue;
        };
        if !contains(range, enumeration.syntax().text_range().start().into()) {
            continue;
        }
        // **An enumeration whose body includes a file is not folded here.** Its enumerators come from that include
        // (the X-macro pattern), and the file's own tree has no names to fold; answering `ColourCount = 1` after
        // `ColourFirst` is a wrong number, not a missing one. The rendering path is the one that can see the
        // included enumerators, and until it does this enumeration gets no value hints.
        if body.text().to_string().contains("#include") {
            continue;
        }
        for enumerator in enumeration.get_enumerators() {
            // **An enumerator that already writes its value says it.** `Green = 4` gets no `= 4` hint: the hint is
            // for the value the language supplies, and this one is on the line.
            if enumerator.get_value_expr().is_some() {
                continue;
            }
            let Some(name) = enumerator.get_name() else {
                continue;
            };
            let start = usize::from(name.syntax().text_range().start());
            let at = usize::from(name.syntax().text_range().end());
            if !contains(range, start) || !contains(range, at) {
                continue;
            }
            if let Some(value) = value_at(start) {
                hints.push(TypeHint {
                    offset: at,
                    label: format!("= {value}"),
                    kind: TypeHintKind::EnumValue,
                });
            }
        }
    }
    hints
}

/// **A generic lambda's parameter type, for each `auto` parameter in `range`.**
///
/// `[](auto &&x) {}` is a template whose parameter has no type until a call gives it one, and this file holds no call
/// — the closure's type is decided at the call site the lambda is an **argument** of. `deduce` answers for one
/// parameter, and `None` is the ordinary answer: see
/// [`Session::a_generic_lambdas_parameter_type`](crate::Session::a_generic_lambdas_parameter_type) for the four rules
/// that decide when a call site can be read at all.
///
/// The hint goes where a parameter's type is written — after the name, inside the `(…)` — and only for a parameter
/// **written `auto`**: one with a type already says it. A parameter with no name (`[](auto) {}`) gets none, because
/// there is nothing to attach a label to.
pub fn lambda_parameter_hints<H>(
    syntax: &SyntaxAnalysis,
    range: SourceRange,
    mut deduce: H,
) -> Vec<TypeHint>
where
    H: FnMut(&CppSyntaxNode) -> Option<String>,
{
    let mut hints = Vec::new();
    for node in syntax.lambdas() {
        if !contains(range, node.text_range().start().into()) {
            continue;
        }
        let Some(list) = node.descendants().find_map(|child| {
            use cpp_parser::CppAstNode as _;
            CppParamList::cast(child)
        }) else {
            continue;
        };
        for parameter in list.get_params() {
            if !parameter.is_auto() {
                continue;
            }
            // **The last identifier is the name**, and a parameter without one has no place for a label: the tokens
            // before it are the type (`auto`, `auto&&`), and a default value or a pack comes after.
            let Some(name) = CppAstNode::syntax(&parameter)
                .descendants_with_tokens()
                .filter_map(|element| element.into_token())
                .filter(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Identifier)
                .last()
            else {
                continue;
            };
            let at = usize::from(name.text_range().end());
            if !contains(range, at) {
                continue;
            }
            if let Some(label) = deduce(CppAstNode::syntax(&parameter))
                && is_a_type_spelling(&label)
            {
                hints.push(TypeHint {
                    offset: at,
                    label,
                    kind: TypeHintKind::LambdaParameter,
                });
            }
        }
    }
    hints
}

/// **The parameters a brace-initialised class hands its elements** — `Widget{3, 4}` is a constructor call too.
///
/// `W w{3, 4}` and `auto w = W{3, 4}` write no parenthesis, so [`parameter_hints`]' walk over `CallExpr` never sees
/// them: the initializer is an `InitListExpr`, and the class is either the node's head (`W{…}`) or the declaration's
/// specifier (`W w{…}`). The constructor is chosen by the element count — the same rule a parenthesised construction
/// uses — and a class that declares none (an aggregate) gets no hint: a field's name is not a parameter.
pub fn braced_parameter_hints(
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
    syntax: &SyntaxAnalysis,
    range: SourceRange,
) -> Vec<ParameterHint> {
    let mut hints = Vec::new();
    for node in syntax.braced() {
        // **A brace list a macro wrote is not a brace list the reader wrote.** Its elements all map to the
        // invocation's first byte, so `.ga_len =` and every following field label landed outside the macro name
        // (observed on neovim's `GA_EMPTY_INIT_VALUE`). That is the same provenance rule as a call: a hint goes
        // only in front of source tokens the reader can see and edit.
        if !view.was_written_as_source(source_range(node.text_range())) {
            continue;
        }
        if CppSyntaxKind::from(node.kind()) != CppSyntaxKind::InitListExpr {
            continue;
        }
        // A construction writes a head (`Widget{…}`) and an inner brace list. The inner list is the one whose
        // elements are hinted; the head is not a list. The first token is the question, not the node's whole text:
        // `to_string` here was copying every token and then discarding them for one `starts_with`.
        if !begins_with_a_brace(node) {
            continue;
        }
        let Some(list) = CppInitListExpr::cast((*node).clone()) else {
            continue;
        };
        // `{.x = 1}` writes its field names already.
        if list.get_designators().next().is_some() {
            continue;
        }
        let Some(target) = the_initializer_target(node, index, view) else {
            continue;
        };
        // **An array's own braces are element braces, not field braces.** `Field xs[] = {{1, 2}}` has an outer
        // list that initialises the array: naming Field's fields there put `.aaa =` on the inner `{`. The inner
        // list is the Field, and it gets its own field hints when the loop reaches it.
        if the_array_element(&target).is_some() {
            continue;
        }
        let class = target.to_string();
        let elements = element_starts(node);
        // **A constructor's parameters first, an aggregate's fields after.** A class with a matching constructor is
        // initialised by it. One without a constructor is an aggregate, whose elements go to its data members in
        // declaration order — and those are drawn as `.number =`, the spelling a designated initializer writes, not as
        // a call's `number:`. `aggregate_fields_of` answers `None` for a class that is not an aggregate.
        let (shapes, style) =
            match constructor_parameter_shapes(index, view, &class, elements.len(), true) {
                Some(shapes) => (shapes, ParameterStyle::Named),
                None => {
                    let Some(fields) =
                        aggregate_fields_of(index, &view.scopes, &view.root, &view.path, &class)
                    else {
                        continue;
                    };
                    // **A data member written as an array is storage, not a field one element initialises.**
                    // `std::array array{6, 7, 8}` initialises the elements of the class's array member, and naming
                    // that member (libstdc++'s `_M_elems`) in front of `6` would claim the reader wrote
                    // `. _M_elems = 6`, which is not what the list means. The same holds for any aggregate with an
                    // array member, so this is a structural refusal rather than a standard-library name.
                    // **A brace list is not always one element per field.** C++17 brace elision lets
                    // `Outer{1, 2, 3}` fill `inner.a`, `inner.b`, `tail`, and a nested aggregate's braced form
                    // writes its own braces. A positional hint for the outer field would then be a designated
                    // initializer the language does not accept (`.inner = 1`). When a field is itself an array or
                    // an aggregate, the mapping from elements to fields is not positional, so this list gets no
                    // field hints at all — silence is better than a wrong `.field =`.
                    if fields.iter().any(|(_, written)| {
                        let written = written.trim();
                        written.ends_with(']')
                            || written.starts_with("typename ")
                            || aggregate_fields_of(
                                index,
                                &view.scopes,
                                &view.root,
                                &view.path,
                                written,
                            )
                            .is_some()
                    }) {
                        continue;
                    }
                    let shapes = fields
                        .into_iter()
                        .map(|(name, written)| Some((name, Some(written))))
                        .collect();
                    (shapes, ParameterStyle::Field)
                }
            };
        for (at, shape) in elements.iter().zip(shapes.iter()) {
            let Some((name, type_of)) = shape else {
                continue;
            };
            if !contains(range, *at) {
                continue;
            }
            hints.push(ParameterHint {
                offset: *at,
                name: name.clone(),
                type_of: type_of.clone(),
                style,
            });
        }
    }
    hints
}

/// **The type whose braces `node` is** — a declaration's own type, an array's element, a nested field's type, or
/// the type a designated initializer names.
///
/// The target is a structural type rather than a spelling so arrays are followed before a class is looked up:
/// `Field xs[] = {{1, 2}}` has an array target on the outer list and a `Field` target on the inner one. Resolving
/// from the declaration's specifier sequence alone cannot tell those apart, and labelled the first array element
/// as the declared type's first field.
fn the_initializer_target(
    node: &CppSyntaxNode,
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
) -> Option<ComputedType> {
    let parent = node.parent()?;
    match CppSyntaxKind::from(parent.kind()) {
        CppSyntaxKind::Initializer => {
            let declarator_holder = parent.parent().filter(|parent| {
                CppSyntaxKind::from(parent.kind()) == CppSyntaxKind::InitDeclarator
            })?;
            let declaration = declarator_holder.parent()?;
            let specifiers = declaration.children().find(|child| {
                CppSyntaxKind::from(child.kind()) == CppSyntaxKind::DeclSpecifierSeq
            })?;
            let declarator = declarator_holder
                .descendants()
                .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::Declarator)
                .and_then(CppDeclarator::cast)?;
            let name = declarator.get_name()?;
            Some(sema::types::type_of_declaration(
                &specifiers,
                Some(declarator.syntax()),
                source_range(name.get_range()),
                true,
            ))
        }
        CppSyntaxKind::InitListExpr => {
            // The construction's own list (`Widget{…}`): the head names the type.
            if !begins_with_a_brace(&parent) {
                return the_construction_head(&parent, view);
            }
            let outer = the_initializer_target(&parent, index, view)?;
            // A brace list directly under another list is one positional element. Arrays make that element
            // unambiguous; for an aggregate the positional field is read only through the fields that precede it.
            if let Some(element) = the_array_element(&outer) {
                return Some(element);
            }
            let class = outer.class_name()?;
            let fields = aggregate_fields_of(index, &view.scopes, &view.root, &view.path, class)?;
            let at = usize::from(node.text_range().start());
            let position = element_starts(&parent)
                .iter()
                .position(|start| *start == at)?;
            // Brace elision makes a position-to-field mapping a guess once an earlier field is itself an array or
            // aggregate: `Outer{1, 2, 3}` fills the nested aggregate's fields through the outer list. Only the
            // fields that are scalar in front of this one make the position the field's own.
            for (_, written) in fields.iter().take(position) {
                let before = sema::types::parse_type_spelling(written);
                if the_array_element(&before).is_some() || before.class_name().is_some() {
                    return None;
                }
            }
            let (_, written) = fields.get(position)?;
            Some(sema::types::parse_type_spelling(written))
        }
        CppSyntaxKind::DesignatedInitExpr => {
            let enclosing = parent.parent()?;
            let outer = if CppSyntaxKind::from(enclosing.kind()) == CppSyntaxKind::InitListExpr {
                if !begins_with_a_brace(&enclosing) {
                    the_construction_head(&enclosing, view)?
                } else {
                    the_initializer_target(&enclosing, index, view)?
                }
            } else {
                return None;
            };
            let start = usize::from(parent.text_range().start());
            let end = the_assign_offset(&parent)?;
            let designator = view.source.get(start..end)?.trim();
            apply_designators(outer, designator, index, view)
        }
        _ => None,
    }
}

/// Is the first non-trivia token of this subtree a `{`? A brace list starts with one; a constructed list
/// (`Widget{…}`) starts with its type's first token. Reading the token kind avoids copying the whole subtree to
/// ask a one-character question.
fn begins_with_a_brace(node: &CppSyntaxNode) -> bool {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| !is_trivia(CppTokenKind::from(token.kind())))
        .is_some_and(|token| CppTokenKind::from(token.kind()) == CppTokenKind::LeftBrace)
}

/// The type spelling before the brace of a constructed list, sliced from the rendering rather than copied through
/// the node's whole text. `parent.text().to_string()` here copied every element of `Widget{1, 2}` only to find the
/// head before `{`.
fn the_construction_head(node: &CppSyntaxNode, view: &FileView) -> Option<ComputedType> {
    let brace = node
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| CppTokenKind::from(token.kind()) == CppTokenKind::LeftBrace)?
        .text_range()
        .start();
    let start = node.text_range().start();
    let head = view
        .source
        .get(usize::from(start)..usize::from(brace))?
        .trim();
    Some(sema::types::parse_type_spelling(head))
}

/// The byte offset of the `=` that ends a designator (`.field =`, `[index] =`), without copying the initializer's
/// value or its nested text.
fn the_assign_offset(node: &CppSyntaxNode) -> Option<usize> {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Assign)
        .map(|token| usize::from(token.text_range().start()))
}

/// **The element type an array carries** — through a qualifier, and only an array, not a pointer.
fn the_array_element(target: &ComputedType) -> Option<ComputedType> {
    match target {
        ComputedType::Array { of, .. } => Some((**of).clone()),
        ComputedType::Qualified(qualified) => the_array_element(&qualified.of),
        _ => None,
    }
}

/// **Follow `.field` and `[index]` steps in a designated initializer to the type of the nested list.**
fn apply_designators(
    mut target: ComputedType,
    designator: &str,
    index: &dyn crate::index::project::TypeIndex,
    view: &FileView,
) -> Option<ComputedType> {
    let mut rest = designator.trim();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('.') {
            let name: String = after
                .chars()
                .take_while(|character| character.is_alphanumeric() || *character == '_')
                .collect();
            if name.is_empty() {
                return None;
            }
            let class = target.class_name()?;
            let fields = aggregate_fields_of(index, &view.scopes, &view.root, &view.path, class)?;
            let (_, written) = fields.into_iter().find(|(field, _)| field == &name)?;
            target = sema::types::parse_type_spelling(&written);
            rest = after[name.len()..].trim_start();
        } else if rest.starts_with('[') {
            let close = rest.find(']')?;
            target = the_array_element(&target)?;
            rest = rest[close + 1..].trim_start();
        } else {
            return None;
        }
    }
    Some(target)
}

/// **One start offset per braced element** — the place a name hint is drawn in front of.
///
/// The elements are not all nodes: `{1, 2.0}` parses `1` as a bare token and `2.0` as a `LiteralExpr`, so
/// `InitListExpr::get_elements` would miss the first. The braces and the separators are tokens too, and they are not
/// elements.
fn element_starts(list: &CppSyntaxNode) -> Vec<usize> {
    let mut starts = Vec::new();
    for element in list.children_with_tokens() {
        let at = match element {
            CppSyntaxElement::Node(node) => Some(usize::from(node.text_range().start())),
            CppSyntaxElement::Token(token) => {
                let kind = CppTokenKind::from(token.kind());
                (!is_trivia(kind)
                    && !matches!(
                        kind,
                        CppTokenKind::LeftBrace | CppTokenKind::RightBrace | CppTokenKind::Comma
                    ))
                .then(|| usize::from(token.text_range().start()))
            }
        };
        if let Some(at) = at {
            starts.push(at);
        }
    }
    starts
}

/// **What each closing brace of an item closes** — `} // namespace ns` for the items at least `min_lines` long.
///
/// rust-analyzer's `closingBraceHints`, and the reason it is a budget rather than a preference is the same here: the
/// label earns its place only when the eye has lost the opening line. Functions, namespaces, classes, structs, unions
/// and enums are labelled; a plain block (`if`, a loop, a lambda's body) has no name to give and is skipped.
pub fn closing_brace_hints(
    view: &FileView,
    syntax: &SyntaxAnalysis,
    range: SourceRange,
    min_lines: usize,
) -> Vec<ClosingBraceHint> {
    let mut hints = Vec::new();
    for node in syntax.closing() {
        let kind = CppSyntaxKind::from(node.kind());
        let (body, label) =
            match kind {
                CppSyntaxKind::NamespaceDecl => {
                    let Some(namespace) = CppNamespaceDecl::cast((*node).clone()) else {
                        continue;
                    };
                    let Some(body) = namespace.get_body() else {
                        continue;
                    };
                    let Some(name) = namespace.get_name_text() else {
                        continue;
                    };
                    (body.syntax().clone(), format!("namespace {name}"))
                }
                CppSyntaxKind::ClassDef | CppSyntaxKind::StructDef | CppSyntaxKind::UnionDef => {
                    let Some(class) = CppClassDef::cast((*node).clone()) else {
                        continue;
                    };
                    let Some(body) = class.get_body() else {
                        continue;
                    };
                    let Some(name) = class.get_name_text() else {
                        continue;
                    };
                    let keyword = if class.is_struct() {
                        "struct"
                    } else if class.is_union() {
                        "union"
                    } else {
                        "class"
                    };
                    (body.syntax().clone(), format!("{keyword} {name}"))
                }
                CppSyntaxKind::EnumDef | CppSyntaxKind::EnumClassDef => {
                    let Some(enumeration) = CppEnumDef::cast((*node).clone()) else {
                        continue;
                    };
                    let Some(body) = enumeration.get_body() else {
                        continue;
                    };
                    let Some(name) = enumeration
                        .get_name()
                        .map(|name| name.get_name_text().to_string())
                    else {
                        continue;
                    };
                    (body, format!("enum {name}"))
                }
                CppSyntaxKind::Declaration | CppSyntaxKind::FunctionDef => {
                    let Some(body) = node.children().find(|child| {
                        CppSyntaxKind::from(child.kind()) == CppSyntaxKind::CompoundStat
                    }) else {
                        continue;
                    };
                    if !node.descendants().any(|child| {
                        CppSyntaxKind::from(child.kind()) == CppSyntaxKind::ParameterList
                    }) {
                        continue;
                    }
                    let Some(name) = the_name_of_a_declarator(node) else {
                        continue;
                    };
                    (body, format!("{}()", name.text().to_string().trim()))
                }
                _ => continue,
            };
        // **The `}` token's own end, not the body node's.** Trivia — the newline after the brace — belongs to the
        // node, so a node's end placed the label on the *following* line: measured on the test project as `41:1`
        // for a brace written at the end of line 40.
        let Some(end) = body
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| CppTokenKind::from(token.kind()) == CppTokenKind::RightBrace)
            .map(|token| usize::from(token.text_range().end()))
            .last()
        else {
            continue;
        };
        // **The range is the reading's; the answer is the file's** — see the coordinate note in `type_hints`.
        if !contains(range, end.saturating_sub(1)) {
            continue;
        }
        let start = usize::from(node.text_range().start());
        let (Some(start), Some(end)) = (
            view.file_offset_of(file::coordinates::ReadingOffset::new(start)),
            the_file_end_of(view, end),
        ) else {
            continue;
        };
        let (start, end) = (start.get(), end);
        let written = view.written_text().unwrap_or(&view.source);
        if end <= start || end > written.len() {
            continue;
        }
        // **A comment already on the line is the label.** `} // namespace ns` written by hand needs no second copy:
        // the hint exists for the brace a reader has lost, not to annotate code that annotates itself.
        let line_end = written[end..]
            .find('\n')
            .map_or(written.len(), |at| end + at);
        let rest = written[end..line_end].trim();
        if rest.contains("//") || rest.starts_with("/*") {
            continue;
        }
        if written[start..end].matches('\n').count() < min_lines {
            continue;
        }
        hints.push(ClosingBraceHint { offset: end, label });
    }
    hints.sort_by_key(|hint| hint.offset);
    hints
}
/// **Where a reading offset ends in the file**, including the last byte.
///
/// The mapping between a rendering and the file it was cooked from is a table of spans, and its **end** offset is
/// one past the last span: a `}` that closes the file maps to nothing and the hint vanished. The last byte maps, so
/// the answer is one past it.
fn the_file_end_of(view: &FileView, in_the_reading: usize) -> Option<usize> {
    view.file_offset_of_end(file::coordinates::ReadingOffset::new(in_the_reading))
        .map(|placed| placed.get())
}

/// **A value used where another type is expected** — an implicit conversion the reader cannot see, drawn after the
/// expression as `→ T`.
///
/// The two sides come from different queries, which is why they are closures: the argument's type is `type_at` on the
/// expression, and the parameter's is the callee's [`ParameterFact`] — a `ComputedType` on both sides, so nothing
/// parses a spelling to compare. Only a conversion the relation names as [`Conversion::Implicit`] is hinted: `Same`
/// is invisible by definition, and `Unknown`/`Refused` are not this layer's to report.
pub fn conversion_hints<A, P>(
    syntax: &SyntaxAnalysis,
    view: &FileView,
    range: SourceRange,
    mut argument_type: A,
    mut parameters: P,
) -> Vec<TypeHint>
where
    A: FnMut(&CppSyntaxNode) -> Option<ComputedType>,
    P: FnMut(&CppSyntaxNode) -> Option<Vec<Option<ComputedType>>>,
{
    let mut hints = Vec::new();
    for call in syntax.calls_in(range) {
        if !a_call_the_reader_wrote(view, &call) {
            continue;
        }
        let Some(targets) = parameters(&call) else {
            continue;
        };
        let Some(arguments) = arguments_of(&call) else {
            continue;
        };
        for (argument, target) in arguments.iter().zip(targets.iter()) {
            let Some(target) = target else {
                continue;
            };
            if !contains(range, usize::from(argument.text_range().start())) {
                continue;
            }
            let Some(source) = argument_type(argument) else {
                continue;
            };
            if !an_implicit_conversion(&source, target) {
                continue;
            }
            hints.push(TypeHint {
                offset: usize::from(argument.text_range().end()),
                label: target.to_string(),
                kind: TypeHintKind::Conversion,
            });
        }
    }
    hints
}

/// **Does `source` become `target` implicitly, without already being it?** — the condition every conversion hint
/// asks, wherever the value stands.
fn an_implicit_conversion(source: &ComputedType, target: &ComputedType) -> bool {
    source != target
        && the_type_after_binding(source) != the_type_after_binding(target)
        && sema::convert::conversion_to(source, target, None, |_| None) == Conversion::Implicit
}

/// **The type a value keeps after a reference binding or a top-level qualifier** — the comparison a conversion hint
/// must make.
///
/// The conversion relation is deliberately broader than a hint: it answers "can this value be used there", and
/// `Widget` can be used where `Widget&` is expected and `info&` where `info` is. Those are reference bindings, not
/// conversions whose spelling changed. Reading them as implicit conversions put `Widget → Widget&` after every
/// reference argument and `info& → info` after `vector::operator[]`. A hint is only useful when the type the reader
/// sees differs from the type the declaration asks for; references and top-level `const` are what the declaration's
/// own spelling already says.
fn the_type_after_binding(type_of: &ComputedType) -> &ComputedType {
    match type_of {
        ComputedType::Reference { to, .. } => the_type_after_binding(to),
        ComputedType::Qualified(qualified) => the_type_after_binding(&qualified.of),
        other => other,
    }
}

/// **The value an `=` introduces** — an expression node, or a bare literal token the parser writes without one.
enum TheInitializer {
    Expression(CppSyntaxNode),
    Literal { kind: CppTokenKind, end: usize },
}

/// **A bare literal's type** — the token kind is the standard's answer, because there is no node to ask.
///
/// `double d = 2` writes `2` as a token directly under the init-declarator; the conversion `int → double` is exactly
/// what a reader is missing there. Strings are deliberately absent: a string literal's array type would make
/// `const char* s = "x"` a decay hint on every line, which is noise rather than information.
fn the_literal_type(kind: CppTokenKind) -> Option<ComputedType> {
    let spelling = match kind {
        CppTokenKind::IntegerLiteral => "int",
        CppTokenKind::FloatingLiteral => "double",
        CppTokenKind::CharLiteral => "char",
        _ => return None,
    };
    Some(sema::types::parse_type_spelling(spelling))
}

/// **A value converted by the declaration it is written in** — `int x = 1.5;` and `return 1.5;` in an `int`
/// function, the two places besides a call argument where C++ converts without a word.
///
/// The target is read from the **written type**, because that is what the reader sees and what the language used:
/// `get_type_text_of` for a variable's own declarator (`int*` for `int* a, b;` vs `int` for `b`), and the specifier
/// sequence for a function's return type. The source is the expression's structural type, as it is at a call.
///
/// A brace list is not read: `int x{1.5}` is ill-formed (list-initialization refuses the narrowing), and `Point p{1,
/// 2.0}` is a constructor or aggregate the brace hints already name. Direct-initialization `int x(1.5)` is a call of
/// a builtin and is not a conversion this layer can place.
pub fn declaration_conversion_hints<E>(
    view: &FileView,
    syntax: &SyntaxAnalysis,
    range: SourceRange,
    mut expression_type: E,
) -> Vec<TypeHint>
where
    E: FnMut(&CppSyntaxNode) -> Option<ComputedType>,
{
    let mut hints = Vec::new();

    // **`int x = 1.5;`** — the initializer that is an assignment, not a brace list and not a call. The parser writes
    // the value in two shapes: an `Initializer` node (`= 1.5`), or — for a bare literal — a **token** directly under
    // the init-declarator (`= 2`), with no node at all. Both are read here, because the second is the common one.
    for declarator in syntax
        .type_nodes()
        .iter()
        // **`can_cast`, not a named kind**, for the same reason the enum bucket asks it: the cast target is the
        // contract, and a wrapper that accepts a second spelling would otherwise lose those declarations silently.
        .filter(|node| CppInitDeclarator::can_cast(CppSyntaxKind::from(node.kind())))
        .cloned()
        .filter_map(CppInitDeclarator::cast)
    {
        let Some(declaration) = declarator
            .syntax()
            .parent()
            .filter(|parent| CppSyntaxKind::from(parent.kind()) == CppSyntaxKind::Declaration)
            .and_then(CppDeclaration::cast)
        else {
            continue;
        };
        if writes_auto_in_the_declaration(declaration.syntax()) {
            continue;
        }
        let mut after_assign = false;
        let mut value = None;
        for element in declarator.syntax().children_with_tokens() {
            match element {
                CppSyntaxElement::Token(token) => {
                    let kind = CppTokenKind::from(token.kind());
                    if kind == CppTokenKind::Assign {
                        after_assign = true;
                    } else if after_assign && !is_trivia(kind) {
                        value = Some(TheInitializer::Literal {
                            kind,
                            end: usize::from(token.text_range().end()),
                        });
                        break;
                    }
                }
                CppSyntaxElement::Node(node) if after_assign => {
                    // An `Initializer` is a wrapper: its child is the expression, unless it is a brace list — and a
                    // brace list is not a conversion (see the note above).
                    let (held, is_a_list) = match CppInitializer::cast(node.clone()) {
                        Some(initializer) => (
                            initializer
                                .get_expr()
                                .map(|expression| expression.syntax().clone()),
                            initializer.get_init_list().is_some(),
                        ),
                        None => (Some(node.clone()), false),
                    };
                    if is_a_list {
                        break;
                    }
                    let Some(held) = held else {
                        break;
                    };
                    value = Some(TheInitializer::Expression(held));
                    break;
                }
                CppSyntaxElement::Node(_) => {}
            }
        }
        let Some(value) = value else {
            continue;
        };
        let (at, source) = match value {
            TheInitializer::Expression(expression) => {
                let Some(source) = expression_type(&expression) else {
                    continue;
                };
                (usize::from(expression.text_range().end()), source)
            }
            TheInitializer::Literal { kind, end } => {
                let Some(source) = the_literal_type(kind) else {
                    continue;
                };
                (end, source)
            }
        };
        let Some(name) = declarator
            .get_name()
            .map(|name| name.get_name_text().to_string())
        else {
            continue;
        };
        let Some(written) = declaration.get_type_text_of(&name) else {
            continue;
        };
        let target = sema::types::parse_type_spelling(&written);
        if !contains(range, at) || !an_implicit_conversion(&source, &target) {
            continue;
        }
        hints.push(TypeHint {
            offset: at,
            label: target.to_string(),
            kind: TypeHintKind::Conversion,
        });
    }

    // **`return 1.5;` in a function returning `int`** — the declaration's return type against the value.
    for statement in typed_descendants::<CppReturnStat>(&view.root) {
        let Some(expression) = statement.get_expr() else {
            continue;
        };
        // **The nearest function that declares a return type — and a lambda is not one.** A lambda's return type is
        // deduced from its body, so the `return` inside `[](int x, int y) { return x + y; }` must not be compared with
        // the enclosing function's `void`: `→ void` would be a conversion the language never makes. The walk stops at
        // the lambda, and the deduced-return hint is the one that answers there.
        let mut function = None;
        for ancestor in statement.syntax().ancestors() {
            let kind = CppSyntaxKind::from(ancestor.kind());
            if kind == CppSyntaxKind::LambdaExpr {
                break;
            }
            if matches!(
                kind,
                CppSyntaxKind::FunctionDef | CppSyntaxKind::Declaration
            ) && ancestor
                .children()
                .any(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::CompoundStat)
            {
                function = Some(ancestor);
                break;
            }
        }
        let Some(function) = function else {
            continue;
        };
        if writes_auto_in_the_declaration(&function) {
            continue;
        }
        let Some(specifiers) = function.children().find_map(CppDeclSpecifierSeq::cast) else {
            continue;
        };
        let written = specifiers.get_type_text();
        if written.trim().is_empty() {
            continue;
        }
        let target = sema::types::parse_type_spelling(&written);
        let Some(source) = expression_type(expression.syntax()) else {
            continue;
        };
        let at = usize::from(expression.syntax().text_range().end());
        if !contains(range, at) || !an_implicit_conversion(&source, &target) {
            continue;
        }
        hints.push(TypeHint {
            offset: at,
            label: target.to_string(),
            kind: TypeHintKind::Conversion,
        });
    }

    hints
}

#[cfg(test)]
mod tests {
    use super::{is_a_type_spelling, names_only_implementation_machinery};

    /// **A deduced type that names a header's machinery is not shown.** The spelling is what a *declaration* wrote;
    /// a reader cannot write `__decay_and_strip<_T1>::__type`, and a hint that prints it is noise.
    #[test]
    fn implementation_machinery_is_not_a_type_a_reader_can_write() {
        assert!(names_only_implementation_machinery(
            "pair<__decay_and_strip<_T1>::__type, __decay_and_strip<_T2>::__type>"
        ));
        assert!(names_only_implementation_machinery("__decay_t<int>"));
        // MSVC's spelling of the same machinery, measured on `<utility>`: `auto pair = std::make_pair(1, 2.0)`
        // answered `pair<_Unrefwrap_t<int>, _Unrefwrap_t<double>>`.
        assert!(names_only_implementation_machinery(
            "pair<_Unrefwrap_t<int>, _Unrefwrap_t<double>>"
        ));
        assert!(!names_only_implementation_machinery(
            "std::pair<int, double>"
        ));
        assert!(!names_only_implementation_machinery(
            "std::__cxx11::basic_string<char>"
        ));

        assert!(is_a_type_spelling("std::pair<int, double>"));
        assert!(!is_a_type_spelling("pair<__decay_and_strip<_T1>::__type>"));
        assert!(!is_a_type_spelling("auto"));
    }
}

//! **A condition written in a template's signature, decided** — the `enable_if` idiom and the traits it asks about.
//!
//! ```cpp
//! template <typename T>
//! typename std::enable_if<std::is_integral<T>::value, std::string>::type describe(T);
//! ```
//!
//! Two declarations of `describe` differ only in that condition, so *which* one a reader's `describe(1.5)` calls is the
//! question `textDocument/definition` has to answer — and until this module existed the answer was the first declaration
//! the scope happened to bind, for either call.
//!
//! # The condition is a tree, not a spelling
//!
//! Everything this module decides is read from the **typed CST the grammar built**: a `requires`-clause hands over its
//! condition expression ([`CppRequiresClause::get_condition`]), `enable_if<…>` hands over its first template argument
//! ([`the_condition_of_node`]), and the operators, the literals and the trait calls are the nodes the expression
//! grammar already made — `BinaryExpr` for `&&`/`||`, `UnaryExpr` for `!`, `NameExpr` with a `TemplateArgumentList`
//! for `std::is_integral<T>`. Nothing is split, re-lexed or re-parsed here: a condition that cannot be decided from
//! the tree answers [`None`], and no spelling is read back.
//!
//! The **arguments** are structured too: a trait argument is read with the type layer's own reader
//! ([`crate::sema::types::type_of_a_type_id`]) and the caller's template bindings are [`ComputedType`]s, so
//! `is_same<T, char>` is a comparison of two types rather than of two spellings.
//!
//! # What it decides, and what it refuses
//!
//! The condition is a **constant expression over types**, and this is not a compiler: it knows the fundamental traits by
//! name ([`Trait`]), the operators `!`, `&&` and `||`, and the three spellings a trait's answer is written with
//! (`::value`, `{}`, `_v`). Everything else — a user's own trait, a `requires` clause, a trait of a template parameter
//! that nothing has bound — answers [`None`], meaning *this layer cannot tell*, and a caller must keep the candidate
//! rather than delete it. Deleting on "unknown" is how a reader loses the overload their program actually chose.

use crate::index::types::ComputedType;
use crate::sema::types::{type_of_a_type_id, with_template_parameters};
use cpp_parser::CppAstNode;
use cpp_parser::CppAstToken;
use cpp_parser::CppBinaryExpr;
use cpp_parser::CppCallExpr;
use cpp_parser::CppExpr;
use cpp_parser::CppInitListExpr;
use cpp_parser::CppLiteralExpr;
use cpp_parser::CppNameExpr;
use cpp_parser::CppParenExpr;
use cpp_parser::CppRequiresClause;
use cpp_parser::CppSyntaxElement;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::CppTemplateArg;
use cpp_parser::CppTemplateArgList;
use cpp_parser::CppTemplateParamList;
use cpp_parser::CppTokenKind;
use cpp_parser::CppUnaryExpr;
use smol_str::SmolStr;

/// **The fundamental traits this layer can answer** — the ones whose answer follows from the type's shape alone.
///
/// Deliberately short: each is a property of a builtin type that needs no declaration to decide, and adding a name here
/// is claiming to know what the standard library's own definition says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Trait {
    Integral,
    FloatingPoint,
    Arithmetic,
    Pointer,
    Void,
    Signed,
    Unsigned,
    Reference,
    Const,
    Volatile,
    Array,
    Function,
}

impl Trait {
    fn named(name: &str) -> Option<Trait> {
        Some(match name {
            "is_integral" => Trait::Integral,
            "is_floating_point" => Trait::FloatingPoint,
            "is_arithmetic" => Trait::Arithmetic,
            "is_pointer" => Trait::Pointer,
            "is_void" => Trait::Void,
            "is_signed" => Trait::Signed,
            "is_unsigned" => Trait::Unsigned,
            "is_reference" => Trait::Reference,
            "is_const" => Trait::Const,
            "is_volatile" => Trait::Volatile,
            "is_array" => Trait::Array,
            "is_function" => Trait::Function,
            _ => return None,
        })
    }

    /// **The answer the trait gives about a structured type**, or `None` when the type is one this layer cannot place.
    ///
    /// # What the shape alone can answer
    ///
    /// ```text
    /// the scalar          int, double, void …        is_integral, is_floating_point, is_arithmetic, is_void
    /// the sign            unsigned int, int          is_signed, is_unsigned
    /// the decorators      int*   int&   const int    is_pointer, is_reference, is_const, is_volatile
    ///                     int[4] int(int)             is_array, is_function
    /// ```
    ///
    /// The decorators are read off the structure, in the order the language means them: a **reference** is the
    /// outermost `&`, the **qualifiers that belong to the object itself** are the ones written outside any pointer
    /// (`const int*` is a pointer to a const `int` and is **not** const, `int* const` is), and the outermost pointer,
    /// array or function is what `*`, `[…]` and `(…)` state. The scalar underneath all of them is what the fundamental
    /// traits are a property of.
    ///
    /// **The one thing that is still a name** is the scalar's own: `int`, `unsigned long long`, `size_t` are matched
    /// against the type model's builtin spelling. That is the type's identity in this layer, not the condition's
    /// spelling — no part of the condition is re-read to obtain it.
    ///
    /// **`is_class` and `is_enum` are not here**, and the refusal is the honest answer rather than an omission: a name
    /// is a class, an enum or a typedef, and only a symbol table says which. `is_class<std::string>` answered `false`
    /// would delete the overload the program chose; answered `true` it would delete the other. So would `is_base_of`
    /// and `is_convertible`, which are relations between two types rather than a property of one type.
    fn of(self, written: &ComputedType) -> Option<bool> {
        // **The outermost decorations, from the outside in.** A reference is transparent to every question below it;
        // a qualifier counts only while nothing derived has been crossed, because `const int*` is a pointer whose
        // pointee is const rather than a const pointer.
        let mut current = written;
        let mut reference = false;
        let mut topmost_const = false;
        let mut topmost_volatile = false;
        loop {
            match current {
                ComputedType::Reference { to, .. } => {
                    reference = true;
                    current = to;
                }
                ComputedType::Qualified(qualified) => {
                    topmost_const |= qualified.is_const;
                    topmost_volatile |= qualified.is_volatile;
                    current = &qualified.of;
                }
                _ => break,
            }
        }
        // **The one derived type the file wrote around the scalar** — `*`, `[…]`, `(…)`, or a pack's `...`.
        let mut pointer = false;
        let mut array = false;
        let mut function = false;
        let mut pack = false;
        match current {
            ComputedType::Pointer(to) => {
                pointer = true;
                current = to;
            }
            ComputedType::Array { of, .. } => {
                array = true;
                current = of;
            }
            ComputedType::Function(_) => function = true,
            ComputedType::Pack(of) => {
                pack = true;
                current = of;
            }
            _ => {}
        }
        // **The scalar underneath every decoration**, which is the part the fundamental traits are asked about.
        let mut base = current;
        loop {
            match base {
                ComputedType::Pointer(to) | ComputedType::Pack(to) => base = to,
                ComputedType::Reference { to, .. } => base = to,
                ComputedType::Qualified(qualified) => base = &qualified.of,
                ComputedType::Array { of, .. } => base = of,
                ComputedType::Function(function) => base = &function.returns,
                // **C's record tag is transparent to the trait question** — `std::integral<struct S>` asked the
                // scalar under the keyword, which is the name; the tag is `sema::convert`'s evidence, not a shape.
                ComputedType::ElaboratedRecord { of, .. } => base = of,
                _ => break,
            }
        }
        let scalar = match base {
            ComputedType::Builtin(spelling) => Some(spelling.as_str()),
            // **A name with no arguments is a scalar this layer can place** — `size_t`, `std::size_t`, `ptrdiff_t`
            // are the standard's names for builtin types. A name *with* arguments is a class template, which is not.
            ComputedType::Named(named) if named.arguments.is_empty() => Some(named.name.as_str()),
            _ => None,
        };
        // **A name nothing has bound is not evidence of anything.** The convention that names a template parameter
        // is one capital letter (T, U, V) is what separates "a type nobody bound" from "a type the program named" —
        // the first is *cannot tell*. A decorated type with an array or function shape is not a bare parameter, which
        // is why the convention is asked only when the scalar is the whole type: `T[4]` is an array whatever `T` is.
        let a_parameter_by_convention = |name: &str| {
            name.len() == 1 && name.chars().all(|character| character.is_ascii_uppercase())
        };
        let unknown = !array
            && !function
            && !pack
            && match base {
                ComputedType::TemplateParameter(_)
                | ComputedType::Auto
                | ComputedType::DecltypeAuto => true,
                ComputedType::Named(named) if named.arguments.is_empty() => {
                    a_parameter_by_convention(&named.name)
                }
                ComputedType::Named(_) => false,
                ComputedType::Builtin(name) => name.starts_with("decltype") || name == "auto",
                _ => false,
            };

        // The scalar shape, read once, for the traits that are a property of it.
        let integral = scalar.is_some_and(|scalar| {
            !array
                && !function
                && !pack
                && matches!(
                    scalar,
                    "char"
                        | "signed char"
                        | "unsigned char"
                        | "short"
                        | "unsigned short"
                        | "int"
                        | "unsigned int"
                        | "unsigned"
                        | "long"
                        | "unsigned long"
                        | "long long"
                        | "unsigned long long"
                        | "bool"
                        | "wchar_t"
                        | "char8_t"
                        | "char16_t"
                        | "char32_t"
                        | "size_t"
                        | "ptrdiff_t"
                        | "std::size_t"
                )
        });
        let floating = scalar.is_some_and(|scalar| {
            !array && !function && !pack && matches!(scalar, "float" | "double" | "long double")
        });
        let signed = integral
            && scalar.is_some_and(|scalar| {
                !scalar.starts_with("unsigned") && !matches!(scalar, "bool" | "unsigned")
            });

        // The decorators answer for **any** type, known or not: `std::string&` is a reference whichever class
        // `string` is. The scalar traits cannot answer for a name this layer cannot place.
        match self {
            Trait::Reference => return Some(reference),
            Trait::Const => return (!unknown).then_some(topmost_const),
            Trait::Volatile => return (!unknown).then_some(topmost_volatile),
            Trait::Array => return (!unknown).then_some(array),
            Trait::Function => return (!unknown).then_some(function),
            _ => {}
        }
        if unknown {
            return None;
        }
        Some(match self {
            Trait::Integral => integral && !pointer && !reference,
            Trait::FloatingPoint => floating && !pointer && !reference,
            Trait::Arithmetic => (integral || floating) && !pointer && !reference,
            Trait::Pointer => pointer && !reference,
            Trait::Void => scalar == Some("void") && !pointer && !reference && !array && !function,
            Trait::Signed => signed,
            Trait::Unsigned => integral && !signed,
            // Answered above, before the scalar was needed.
            Trait::Reference | Trait::Const | Trait::Volatile | Trait::Array | Trait::Function => {
                unreachable!("answered before the scalar")
            }
        })
    }
}

/// **Decide a condition**, with the template parameters bound to the types a call deduced.
///
/// `condition` is the typed expression node a caller got from [`the_condition_of_node`] or
/// [`a_requires_clause_node`]. `bindings` is `[("T", int)]` for `describe(41)`: the call's argument types are what
/// the template parameter stands for, in order. `None` means *cannot tell* — an unbound parameter, a trait this
/// layer does not know, a condition that is not one it reads.
pub fn satisfies(condition: &CppSyntaxNode, bindings: &[(SmolStr, ComputedType)]) -> Option<bool> {
    let mut no_concepts = |_: &str| -> Option<(SmolStr, CppSyntaxNode)> { None };
    satisfies_inside(condition, bindings, &mut no_concepts, 0)
}

/// **The `enable_if` condition, found through the declaration's typed name nodes.** The condition is the first
/// template argument of `enable_if<…>`/`enable_if_t<…>`, handed over as the typed expression node it was written as.
///
/// No declaration text is scanned: the name is a `CppNameExpr`, its arguments are a `CppTemplateArgList`, and the first
/// argument is the node this returns. An argument that is a pure type (`enable_if<int, …>`, which is not a condition
/// this layer reads) answers `None` rather than being turned into a spelling and tried.
pub fn the_condition_of_node(declaration: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    let name = declaration.descendants().find_map(|node| {
        let name = CppNameExpr::cast(node)?;
        // The name's **own last segment**, read from its tokens: `std::enable_if<…>::type` answers `enable_if`, and a
        // function merely called `describe` answers nothing.
        matches!(
            the_name_a_trait_call_writes(&name)?.as_str(),
            "enable_if" | "enable_if_t"
        )
        .then_some(name)
    })?;
    let list = name
        .syntax()
        .descendants()
        .find_map(CppTemplateArgList::cast)?;
    let first = list.get_args().next()?;
    the_condition_in_a_template_argument(&first)
}

/// **The condition a template argument writes**, as the typed node the grammar built.
///
/// A template argument is `TemplateArgument > TypeId > … > NameExpr` when the grammar read it as a type
/// (`enable_if<std::is_integral<T>::value, …>`) and `TemplateArgument > InitListExpr` when it read it as a value
/// (`enable_if<std::is_integral<T>{}, …>`). The condition is the expression node inside it. An argument with no
/// expression — `enable_if<int, …>` — states no condition this layer reads, and answers `None`.
fn the_condition_in_a_template_argument(argument: &CppTemplateArg) -> Option<CppSyntaxNode> {
    if let Some(expression) = argument.get_expr() {
        return Some(expression.syntax().clone());
    }
    let type_id = argument.get_type_id()?;
    type_id
        .syntax()
        .descendants()
        .find(|node| CppExpr::cast(node.clone()).is_some())
}

/// **The condition a `RequiresClause` states**, as the typed expression the grammar built.
///
/// ```cpp
/// template <typename T> requires std::is_integral_v<T>
///                       ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^
/// ```
///
/// Read from the **node**, not from the declaration's text: the clause and the declaration that follows it are
/// separated by nothing but a newline, so a text scan cannot tell `requires is_integral_v<T>` from `requires
/// is_integral_v<T> std::string describe(T)`. The grammar knows, and this is that knowledge.
///
/// `None` when the clause holds a **requires-expression** (`requires { … }`), which asks whether statements compile
/// rather than stating a condition this layer could decide.
pub fn a_requires_clause_node(clause: &CppRequiresClause) -> Option<CppSyntaxNode> {
    let condition = clause.get_condition()?;
    (!matches!(condition, CppExpr::RequiresExpr(_))).then(|| condition.syntax().clone())
}

/// **The concept a declaration's template parameter names**, if it names one.
///
/// ```cpp
/// template <integral T> std::string describe(T);          // `integral` here
/// ```
///
/// A constraint that is a *name* has no expression in the declaration to evaluate, so this answers the name and the
/// caller finds the definition. `None` for the ordinary `typename T` / `class T` / `auto`, which name no concept.
///
/// The parameter list is read from the `TemplateParameterList` node, and the concept is the **type name written before
/// the parameter's own name** — `integral` in `template <integral T>`. The grammar may put the declared name in a
/// declarator of its own (`TemplateParameter > [DeclSpecifierSeq "integral", Declarator "T"]`) or in the specifier
/// sequence beside the concept (`DeclSpecifierSeq > [NamedType "integral", NamedType "T"]`), so the name that is not
/// the parameter's is the answer. Nothing is split, and a parameter whose specifier is a builtin (`int N`), a scoped
/// name (`std::size_t... I`) or a placeholder (`auto`) names no concept and is skipped.
pub fn a_concept_name(declaration: &CppSyntaxNode) -> Option<String> {
    let template = declaration
        .children()
        .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::TemplateDecl)?;
    let list = template.children().find_map(CppTemplateParamList::cast)?;
    for parameter in list.get_params() {
        // `typename T`, `class T`, `concept C`, and the template-template parameters name no concept constraint.
        if parameter.is_type_param() {
            continue;
        }
        let Some(specifiers) = parameter.get_decl_specifiers() else {
            continue;
        };
        let declared = parameter
            .get_name()
            .map(|name| SmolStr::new(name.get_name_text()));
        for child in specifiers.syntax().children() {
            // The type the parameter is written with — `integral` in `integral T`. A plain name is a `NamedType` and a
            // template-id a `TemplateType`, and the name inside either is what the concept is called.
            if !matches!(
                CppSyntaxKind::from(child.kind()),
                CppSyntaxKind::NamedType | CppSyntaxKind::TemplateType
            ) {
                continue;
            }
            let Some(name) = child.children().find_map(CppNameExpr::cast) else {
                continue;
            };
            let written = name.get_qualified_name();
            // The parameter's own name can sit in this same sequence — see the two shapes above.
            if declared.as_deref() == Some(written.as_str()) {
                continue;
            }
            if matches!(written.as_str(), "auto" | "decltype(auto)" | "decltype")
                || !is_a_name(&written)
            {
                continue;
            }
            return Some(written);
        }
    }
    None
}

/// **Decide a condition, expanding the concepts it names** — [`satisfies`] with a way to look a concept up.
///
/// `expand` answers `(parameter, body)` for a concept name: `signed_integral` → `("T", <the node of
/// `integral<T> && is_signed_v<T>`>)`. The body is evaluated with the parameter bound to the argument the concept was
/// applied to, and a body that names another concept recurses the same way. Nothing is substituted into a spelling:
/// the binding is a [`ComputedType`], the same currency [`satisfies`] compares in.
///
/// The depth is bounded because a concept may name itself (`concept X = X<T>`), and a walk that trusted the text would
/// never end.
pub fn satisfies_with(
    condition: &CppSyntaxNode,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
) -> Option<bool> {
    satisfies_inside(condition, bindings, expand, 0)
}

/// How many concepts deep one condition is expanded. A concept that composes three others is the deepest shape in the
/// standard library's own headers, and the bound exists for the self-referential spelling rather than for a real one.
const MAX_CONCEPT_DEPTH: usize = 8;

fn satisfies_inside(
    condition: &CppSyntaxNode,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    match CppExpr::cast(condition.clone())? {
        CppExpr::BinaryExpr(binary) => a_binary_answer(&binary, bindings, expand, depth),
        CppExpr::UnaryExpr(unary) => a_unary_answer(&unary, bindings, expand, depth),
        CppExpr::ParenExpr(paren) => a_parenthesised_answer(&paren, bindings, expand, depth),
        CppExpr::LiteralExpr(literal) => a_literal_answer(&literal),
        CppExpr::NameExpr(name) => a_name_answer(name, bindings, expand, depth),
        CppExpr::CallExpr(call) => a_called_name_answer(&call, bindings, expand, depth),
        CppExpr::InitListExpr(list) => a_braced_name_answer(&list, bindings, expand, depth),
        _ => None,
    }
}

/// **`a && b`, `a || b`** — the operator is the node's own token, so nothing is split and no precedence is guessed.
///
/// Both operands are decided, even when the left one already fixes the answer, because a verdict of `None` on either
/// side is the caller's signal to keep the candidate: `false && <cannot tell>` is not `false` to a caller who would
/// delete a declaration on it.
fn a_binary_answer(
    binary: &CppBinaryExpr,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    let operator = CppTokenKind::from(binary.get_operator_token()?.syntax().kind());
    let (left, right) = match operator {
        CppTokenKind::LogicalAnd => (binary.get_lhs()?, binary.get_rhs()?),
        CppTokenKind::LogicalOr => (binary.get_lhs()?, binary.get_rhs()?),
        _ => return None,
    };
    let left = satisfies_inside(left.syntax(), bindings, expand, depth)?;
    let right = satisfies_inside(right.syntax(), bindings, expand, depth)?;
    Some(match operator {
        CppTokenKind::LogicalOr => left || right,
        _ => left && right,
    })
}

/// **`!a`** — the prefix `!` only; a postfix operator is not a condition.
fn a_unary_answer(
    unary: &CppUnaryExpr,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    if CppTokenKind::from(unary.get_operator_token()?.syntax().kind()) != CppTokenKind::LogicalNot
        || !unary.is_prefix()
    {
        return None;
    }
    Some(!satisfies_inside(
        unary.get_operand()?.syntax(),
        bindings,
        expand,
        depth,
    )?)
}

/// **`(a)`** — the parentheses are the grammar's, so their only meaning here is the expression inside.
fn a_parenthesised_answer(
    paren: &CppParenExpr,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    satisfies_inside(paren.get_expr()?.syntax(), bindings, expand, depth)
}

/// **`true` / `false`** — the literal's own token kind, not its spelling.
fn a_literal_answer(literal: &CppLiteralExpr) -> Option<bool> {
    match CppTokenKind::from(literal.get_literal_token()?.syntax().kind()) {
        CppTokenKind::TrueKeyword => Some(true),
        CppTokenKind::FalseKeyword => Some(false),
        _ => None,
    }
}

/// **`[std::]trait<T>`** — a name whose template arguments are the trait's.
fn a_name_answer(
    name: CppNameExpr,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    let call = a_trait_call(&name)?;
    a_trait_calls_answer(&call, bindings, expand, depth)
}

/// **`[std::]trait<T>()`** — the same call, written with an empty argument list.
fn a_called_name_answer(
    call: &CppCallExpr,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    if !call.get_args().is_empty() {
        return None;
    }
    let CppExpr::NameExpr(name) = call.get_callee()? else {
        return None;
    };
    let call = a_trait_call(&name)?;
    a_trait_calls_answer(&call, bindings, expand, depth)
}

/// **`[std::]trait<T>{}`** — the braced spelling of the answer; only the empty braces mean the trait's value.
fn a_braced_name_answer(
    list: &CppInitListExpr,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    let name = list.get_constructed_type()?;
    // The braced list is a child node of the construction (`InitListExpr > [NameExpr, InitListExpr "{}"]`), and a
    // non-empty one is a value being built rather than the trait's answer.
    let braces = list.syntax().children().find_map(CppInitListExpr::cast)?;
    if !braces.is_empty() || braces.get_designators().next().is_some() {
        return None;
    }
    let call = a_trait_call(&name)?;
    a_trait_calls_answer(&call, bindings, expand, depth)
}

/// **One trait or concept application** — `[std::]name<A…>`, however its answer was spelled.
struct TraitCall {
    /// The last `::` segment of the name, without the `_v` suffix: `std::is_integral_v` answers `is_integral`.
    name: SmolStr,
    /// The template arguments as the typed nodes the grammar built.
    arguments: Vec<CppTemplateArg>,
}

/// The trait a name expression applies, when it applies one.
fn a_trait_call(name: &CppNameExpr) -> Option<TraitCall> {
    let arguments = name.get_template_arg_lists().next()?.get_args().collect();
    Some(TraitCall {
        name: the_name_a_trait_call_writes(name)?,
        arguments,
    })
}

/// **The trait's own name** — the last `::` segment before the template argument list, without the `_v` suffix.
///
/// Read from the name node's **direct tokens**, not from its text: the argument list is a child node, and the tokens
/// after it (`::value`) belong to the answer's spelling rather than to the trait's name. `std::is_integral<T>::value`
/// therefore answers `is_integral`, `std::is_integral_v<T>` answers `is_integral`, and `is_same_v<T, char>` answers
/// `is_same`.
fn the_name_a_trait_call_writes(name: &CppNameExpr) -> Option<SmolStr> {
    let mut last: Option<SmolStr> = None;
    for element in name.syntax().children_with_tokens() {
        match element {
            CppSyntaxElement::Node(node) => {
                if CppTemplateArgList::can_cast(node.kind().into()) {
                    break;
                }
            }
            CppSyntaxElement::Token(token) => {
                if CppTokenKind::from(token.kind()) == CppTokenKind::Identifier {
                    last = Some(SmolStr::new(token.text()));
                }
            }
        }
    }
    let last = last?;
    Some(SmolStr::new(
        last.strip_suffix("_v").unwrap_or(last.as_str()),
    ))
}

/// **The answer one trait or concept application gives**, with its argument read as a structured type.
fn a_trait_calls_answer(
    call: &TraitCall,
    bindings: &[(SmolStr, ComputedType)],
    expand: &mut dyn FnMut(&str) -> Option<(SmolStr, CppSyntaxNode)>,
    depth: usize,
) -> Option<bool> {
    // **`std::is_same<A, B>`** — the one trait with two arguments, and the one every `!is_same<T, char>` needs. Both
    // arguments are read as **structured types** and compared by the type layer's own equality rule, which is the
    // canonical spelling (see the `sema::types` module: two spellings that mean one type are two answers here). That
    // is one conversion per argument and not a parse of the condition — the comparison is between the two types the
    // arguments denote, after the caller's bindings have been applied structurally.
    if call.name == "is_same" {
        let left = the_type_of_a_trait_argument(call.arguments.first()?, bindings)?;
        let right = the_type_of_a_trait_argument(call.arguments.get(1)?, bindings)?;
        return Some(left.to_string() == right.to_string());
    }
    // Every other trait this layer knows takes exactly one type; a call with another arity is not one it reads.
    if call.arguments.len() != 1 {
        return None;
    }
    let argument = the_type_of_a_trait_argument(&call.arguments[0], bindings)?;
    if let Some(trait_) = Trait::named(&call.name) {
        return trait_.of(&argument);
    }

    // **A concept the caller knows** — `integral<T>` inside another concept's body. Expanded with its own parameter
    // bound to this argument's type, then decided.
    if depth >= MAX_CONCEPT_DEPTH {
        return None;
    }
    let (parameter, body) = expand(&call.name)?;
    let mut extended = Vec::with_capacity(bindings.len() + 1);
    extended.push((parameter, argument));
    extended.extend_from_slice(bindings);
    satisfies_inside(&body, &extended, expand, depth + 1)
}

/// **The type a trait argument writes**, with the condition's template parameters replaced by what the caller bound
/// them to.
///
/// The argument is a template argument node (`TemplateArgument > TypeId > …`), read with the type layer's own reader.
/// The binding is applied structurally: a name the caller bound is marked as a template parameter
/// ([`with_template_parameters`]) and [`ComputedType::substituted`] replaces it — no spelling is parsed and no store
/// is touched.
fn the_type_of_a_trait_argument(
    argument: &CppTemplateArg,
    bindings: &[(SmolStr, ComputedType)],
) -> Option<ComputedType> {
    let type_id = argument.get_type_id()?;
    let written = type_of_a_type_id(type_id.syntax())?;
    let names: Vec<&SmolStr> = bindings.iter().map(|(name, _)| name).collect();
    let marked = with_template_parameters(written, &names);
    Some(ComputedType::from(&marked).substituted(bindings))
}

/// An identifier as this layer spells one: letters, digits and `_`, starting with a letter or `_`.
fn is_a_name(word: &str) -> bool {
    !word.is_empty()
        && word
            .chars()
            .next()
            .is_some_and(|first| first.is_alphabetic() || first == '_')
        && word
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_')
}

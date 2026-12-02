//! **The syntax of a call and of a declaration's parameter list** — read once, by the four layers that need it.
//!
//! A call's arguments, a declaration's `( … )`, its text as one line: three questions with nothing semantic in them,
//! and every layer above the tree asks at least one of them. The index asks what a call was given (to choose an
//! overload), the declaration reader asks where a function's parameters are, the signature popup asks for the list as
//! one line with the byte spans a client bolds, and the inlay layer asks for the names to put against the arguments.
//!
//! They live here, below all four, because the alternative is what this file replaces: five `pub(crate)` helpers in
//! `inlay` — a *feature* module — imported by the index, by `sema::declarations`, and by the completion layer. A
//! feature module that the index depends on is a dependency pointing the wrong way, and it is invisible while the two
//! share a crate. The questions are about the syntax tree, the tree is `cpp_parser`'s, and this is the one place in
//! this crate that reads it for its shape alone.
//!
//! Nothing here decides anything: each function answers `None` for the shapes a reader cannot place (a macro's
//! arguments, a list with no parameter), and every caller turns that into its own kind of silence.

use cpp_parser::CppDeclarator;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::token_at;
use cpp_parser::{CppAstNode, CppSyntaxKind, CppSyntaxNode};

use crate::FileView;
use crate::sema::scopes::parameters_of;

/// **Parameter names from the CST list itself**, slot for slot.
pub(crate) fn parameter_names_of_list(list: &CppParamList) -> Vec<Option<String>> {
    parameters_of(list.syntax())
        .into_iter()
        .map(|(_, declared)| declared.map(|(name, _)| name.text()))
        .collect()
}

/// **A parameter list with a pack expansion**, read from its tokens.
pub(crate) fn parameter_list_has_a_pack(list: &CppParamList) -> bool {
    list.syntax()
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .any(|token| {
            cpp_parser::CppTokenKind::from(token.kind()) == cpp_parser::CppTokenKind::Ellipsis
        })
}

/// The names of a declaration's parameters, from its CST-derived facts.
/// **The names from the summary arena, else from the raw fact's build-time copy.** The latter exists only for a
/// fact that has not been inserted through `ProjectIndex`; it is removed with that copy.
pub(crate) fn parameter_names_of_fact(
    fact: &crate::DeclFact,
    indexed: &[crate::index::params::ParameterFact],
) -> Option<Vec<Option<String>>> {
    if !indexed.is_empty() {
        return parameter_names_of_facts(indexed);
    }
    parameter_names_of_facts(fact.parameter_facts())
}

pub(crate) fn parameter_names_of_facts(
    facts: &[crate::index::params::ParameterFact],
) -> Option<Vec<Option<String>>> {
    if facts.is_empty() {
        return None;
    }
    Some(
        facts
            .iter()
            .map(|fact| fact.name.as_ref().map(ToString::to_string))
            .collect(),
    )
}

/// **The parameter list node a declarator owns.** The fact builder calls this; no synthetic text parse.
pub(crate) fn parameter_list_node(declarator: &CppSyntaxNode) -> Option<CppParamList> {
    the_param_list_rising(declarator)
}

/// The declaration's **own** parameter list: the one belonging to the declarator the named at `offset` is a name
/// of.
///
/// The innermost `Declarator` ancestor, and *its* `ParameterList` child — not the nearest parameter list up the
/// tree. The difference is the whole correctness of the reading: a variable declared inside a function body has
/// the enclosing function's parameter list above it, and a function returning a function pointer
/// (`void (*f(int a))(int b)`) has two in the same declaration. The declarator the name is a name *of* is the one
/// whose list says what the name's parameters are, and it is found the way the scope builder finds a declaration's
/// name (`sema::scopes::declared_name`) — the same relationship, read from the other end.
pub(crate) fn parameter_list_of(view: &FileView, offset: usize) -> Option<CppSyntaxNode> {
    let token = token_at(&view.root, offset)?;

    let declarator = token
        .parent_ancestors()
        .find(|node| CppDeclarator::can_cast(node.kind().into()))?;

    // **The innermost declarator that answers, then the ones around it.** A name inside a parenthesised declarator
    // (`void (foo) (int a);`) is in a declarator with no list of its own — the list is beside the declarator one
    // level up — so the search rises until one answers. See [`the_param_list_rising`].
    Some(the_param_list_rising(&declarator)?.syntax().clone())
}

/// **The parameter list of the declaration this declarator is part of**, found by rising through the declarators
/// around it.
///
/// The *innermost* declarator that answers wins, which is the relationship [`parameter_list_of`]'s note states: for
/// `void (*f(int a))(int b)` the list that belongs to the name `f` is the innermost one. A **parenthesised**
/// declarator has no list of its own — `void (foo) (int a);` puts it beside the declarator one level up — so the walk
/// rises until one answers, and it cannot borrow a *function's* list for a local variable: a local's declarator has no
/// declarator ancestor above it (the body is a sibling of the declarator, not a parent).
fn the_param_list_rising(declarator: &CppSyntaxNode) -> Option<CppParamList> {
    let mut current = Some(declarator.clone());
    while let Some(node) = current {
        let typed = CppDeclarator::cast(node.clone())?;
        // **The list first, then the guard**: `int *f(int a)` is a function returning a pointer, and its list is a
        // direct child of the declarator that carries the `*` — asking the pointer question first would refuse every
        // function whose return type ends in `*` or `&`.
        if let Some(list) = typed.get_param_list() {
            return Some(list);
        }
        // **A declarator with a `*` or `&` inside it is not a function's own name.** `void (*cb)(int a)` is a
        // *function-pointer type*: the list beside it belongs to the pointed-to type, not to `cb`, so the rise stops
        // here. Measured: without this, `cb(1)` was hinted with the type's own `a` — the test
        // `a_call_through_a_function_pointer_is_not_hinted` is exactly that shape.
        if typed.is_a_pointer() || typed.is_a_reference() {
            return None;
        }
        current = node
            .parent()
            .filter(|parent| CppDeclarator::can_cast(parent.kind().into()));
    }
    None
}

/// **A parameter list as one display line**, built from its `CppParam` nodes. It never re-parses the list; each
/// parameter's source text is collapsed only for the label.
pub(crate) fn render_parameter_list(list: &CppParamList) -> String {
    let mut out = String::from("(");
    for (at, (parameter, _)) in parameters_of(list.syntax()).into_iter().enumerate() {
        if at > 0 {
            out.push_str(", ");
        }
        out.push_str(
            &CppParam::cast(parameter.clone())
                .map(|parameter| parameter.one_line_text())
                .unwrap_or_else(|| parameter.text().to_string()),
        );
    }
    if list.is_variadic() && !out.ends_with("...") {
        if out != "(" {
            out.push_str(", ");
        }
        out.push_str("...");
    }
    out.push(')');
    out
}

/// The **text** of that list, as the file writes it — `(_Ty* _First, size_type _Count)`, parentheses included.
///
/// One function for the two readers that want the spelling rather than the nodes: a declaration's fact
/// ([`crate::sema::declarations::parameter_list_at`], which is what a completion shows beside a name) and anything
/// that has to print a signature without walking it.
pub(crate) fn parameter_list_text(declarator: &CppSyntaxNode) -> Option<String> {
    // **The declarator's reading, rising through the declarators around it** — the direct-child search agrees for
    // every ordinary function and finds nothing for a parenthesised declarator, whose list is a *sibling*:
    // `LUA_API void (lua_setfield) (lua_State *L, …)` parses as `InitDeclarator (Declarator "(lua_setfield)",
    // ParameterList …)`. Measured before this: `lua_setfield` was a `Function` fact with no `parameter_list`, so its
    // card printed `lua_setfield(…)` and no inlay hint was placed — Lua writes its whole public API that way.
    let list = the_param_list_rising(declarator)?;

    Some(render_parameter_list(&list))
}

/// The argument expressions of a call, in order.
///
/// The call's children **after the callee**, which is the shape the grammar keeps for every call it can read —
/// `f(1)`, `ns::g(1)`, `f<int>(2)`, `(f)(3)`, `f(4)(5)`, `W{}.go(6)`: the template arguments and the qualifier are
/// inside the callee's own node, so the arguments are siblings of it and the commas between them are tokens rather
/// than children.
///
/// `None` for the one shape that is not a list of expressions: a call whose arguments could not be read — a
/// macro's arguments, which the parser keeps as a balanced token group in an `ArgumentList` child. There is no
/// expression there to put a name against, and a hint on a raw token would be a guess about where an argument
/// begins.
pub(crate) fn arguments_of(call: &CppSyntaxNode) -> Option<Vec<CppSyntaxNode>> {
    let mut children = call.children();
    children.next()?; // the callee

    let arguments: Vec<CppSyntaxNode> = children.collect();

    let unread = arguments
        .iter()
        .any(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::ArgumentList);

    (!arguments.is_empty() && !unread).then_some(arguments)
}

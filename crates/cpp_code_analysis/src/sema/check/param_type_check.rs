//! **`param-type-check`**: an argument whose type does not convert to the parameter it is passed for.
//!
//! ```cpp
//! void takes_a_number(int);
//!
//! takes_a_number(1);        // fine
//! takes_a_number("one");    // a string where an int is declared
//! ```
//!
//! # One callee, declared here — and an overload set, judged one candidate at a time
//!
//! Two restrictions, and both are about not inventing problems:
//!
//! ```text
//!   one function of that name in this file       a name that denotes an **overload set** is a call whose meaning
//!                                               is the language's resolution, and a check with a rule of its own
//!                                               would be wrong about every overload it did not pick
//!   the parameters come from **this file's tree**    see [`super::parameter_spellings_of`] for what reading
//!                                               `DeclFact::parameters` instead cost — 119 findings on 200 MSVC headers
//! ```
//!
//! **A member call is the exception, and it is the ordinary case in the standard library.** A member's parameters
//! come from the index (`members_of`, with the class's arguments substituted), and the library writes every
//! mutator twice — `push_back(const _Ty&)` and `push_back(_Ty&&)` — so "several declarations, say nothing" was
//! silence on nearly every member call there is. What replaces choosing is the rule this check has always had:
//! a finding needs **every** candidate to disagree. One candidate that takes the argument, or one this layer
//! cannot compare, and nothing is said.
//!
//! # `Known::No` and nothing else
//!
//! [`Type::convertible_to`](crate::sema::types::Type::convertible_to) is the crate's single answer to "can a value
//! of this type be used where that one is declared", and it is `Known`-valued: a class with a conversion
//! constructor, a template, a type from a header nobody read all answer `Unknown`, and **`Unknown` reports
//! nothing**. A conversion this layer cannot see is not a conversion the program does not have.

use super::a_class_can_be_built_from;
use super::a_literal_zero;
use super::a_spelling_of;
use super::callee_name_of;
use super::is_a_function_definition;
use super::member_access_above;
use super::name_declared_by;
use super::parameter_spellings_of;
use crate::DeclKind;
use crate::Known;
use crate::sema;
use cpp_parser::CppAstNode;
use cpp_parser::CppCallExpr;
use cpp_parser::CppNamespaceDecl;
use cpp_parser::CppSyntaxNode;
use cpp_parser::source_range;
use cpp_parser::subtree_text_spaced;

use super::{Check, CheckContext, DiagnosticCode};

/// **`param-type-check`** — see the module documentation.
pub struct ParamTypeCheck;

impl Check for ParamTypeCheck {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::ParamTypeCheck];

    fn check(context: &mut CheckContext<'_>) {
        // **The functions of this file that are declared exactly once**, by name. A name declared twice is an
        // overload set, and an overload set is not this check's question — see the module documentation. The
        // `Option` is the whole of that rule: `None` means "more than one declaration", and the call loop below
        // skips those names without asking anything else.
        // **The name a definition answers to is the name the *call* must write**, and a definition inside a namespace
        // needs its namespace: `techniques::describe(41)` and `techniques_app::describe(const Shape&)` are two different
        // functions, and a table keyed by the bare name compared the first against the second's parameter. Measured on the
        // project this layer is measured on: two findings, both against a definition the call does not name.
        let mut by_name: std::collections::HashMap<
            String,
            Option<(Vec<String>, Vec<CandidateParameter>)>,
        > = std::collections::HashMap::new();
        // **This file's own functions** - see CheckContext::own_syntax_nodes.
        for function in context
            .own_syntax_nodes()
            .filter(is_a_function_definition)
            .collect::<Vec<_>>()
        {
            let Some(name) = name_declared_by(&function) else {
                continue;
            };
            // **The name is not part of the type**, and `parameter_spellings_of` answers the type itself:
            // `CppParam::get_type_text` composes it from the specifier sequence and the declarator's pointer, reference and
            // array parts, so there is no name to strip. (This used to strip one from a spelling, which reported the same
            // call when the parameter was unnamed and stayed silent when it was named.)
            // **Read once, here.** The declaration layer records parameters as spellings; this is the boundary where
            // they become the parsed types the conversion question takes, so the conversion itself never parses.
            let parameters: Vec<CandidateParameter> = parameter_spellings_of(&function)
                .into_iter()
                .map(|written| CandidateParameter::from_spelling(&written))
                .collect();
            let namespaces = enclosing_namespaces(&function);
            match by_name.entry(name) {
                std::collections::hash_map::Entry::Occupied(mut e) => {
                    // **A second declaration of one name is an overload set** — see the module documentation. `None`
                    // is the mark, and the call loop below skips those names without asking anything else.
                    e.insert(None);
                }
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(Some((namespaces, parameters)));
                }
            }
        }

        // **This file's own calls**, typed, over this file's own text — see `CheckContext::own`. Collected before
        // the loop because a finding needs `&mut context` while the iterator holds `&context`.
        for call in context.own::<CppCallExpr>().collect::<Vec<_>>() {
            let Some(callee) = call.get_callee() else {
                continue;
            };
            let callee_expression = callee.clone();
            let callee = callee.syntax().clone();
            let call = call.syntax().clone();
            let Some(name) = callee_name_of(&callee_expression) else {
                continue;
            };

            // **A member call is checked against the member.** `members_of` has already substituted the class's
            // arguments into its members — `push_back(T value)` on a `std::vector<int>` is `(int value)` — and
            // `parameters_in` strips the parameter name, so the comparison is the same one the free-function path
            // makes. Without this, a member call was skipped by the `by_name` lookup below: a member of a class is a
            // **declaration**, and that table is built from this file's function **definitions**.
            if let Some(access) = member_access_above(&callee) {
                let parameters = member_parameter_lists(context, &access);
                if !parameters.is_empty() {
                    check_the_arguments(context, &call, &access.member, &parameters);
                }
                continue;
            }

            // **Exactly one declaration, or nothing is said.** The table above holds this file's function *definitions* — the
            // rule that keeps an overload set out of a comparison about one parameter list. But a function declared once in a
            // header and called here has exactly one parameter list too, and that is the most common shape in a project, so a
            // name the table does not hold is asked of the index before this check gives up.
            // **A qualified call names a function in that scope, and nowhere else.** `techniques::describe(41)` must not
            // be compared against `techniques_app::describe(const Shape&)`, which is what a table keyed by the bare name
            // did — measured on the project this layer is measured on, two findings against a definition the call does not
            // name.
            let written_callee = subtree_text_spaced(&callee);
            let qualifier = written_callee
                .rfind("::")
                .map(|at| written_callee[..at].trim().to_string());
            let parameters: Vec<CandidateParameter> = match by_name.get(name.as_str()) {
                Some(Some((namespaces, parameters))) => {
                    if !a_qualifier_names_the_namespaces(qualifier.as_deref(), namespaces) {
                        continue;
                    }
                    parameters.clone()
                }
                // A name declared twice in this file is an overload set: not this check's question.
                Some(None) => continue,
                None => match the_index_declares_one(context, name.as_str()) {
                    Some(parameters) => parameters,
                    None => {
                        // **A call through a function pointer.** `int (*callback)(int)` called with `"text"` names
                        // no function declaration — the callee is a **variable** whose type *is* the signature — so
                        // both tables above answer nothing and the call went unchecked. The model answers the
                        // variable's type, and its parameters are already `Type`s: they are the conversion question's
                        // own input, and only the spelling the message quotes is written at this boundary.
                        //
                        // A type this cannot write — a template parameter, a pack, a nested function type — skips the
                        // call rather than guessing at a spelling.
                        if let Some(parameters) = a_function_pointer_signature(context, &callee)
                            && let Some(parameters) = parameters
                                .iter()
                                .map(CandidateParameter::from_type)
                                .collect::<Option<Vec<_>>>()
                        {
                            check_the_arguments(
                                context,
                                &call,
                                &name,
                                std::slice::from_ref(&parameters),
                            );
                        }
                        continue;
                    }
                },
            };
            check_the_arguments(context, &call, &name, std::slice::from_ref(&parameters));
        }
    }
}

/// **Every parameter list a member of that name is declared with** — with the class's arguments substituted by
/// `members_of`.
///
/// A list rather than one, because **an overload set is the ordinary case**: MSVC's `std::vector` writes
/// `void push_back(const _Ty& _Val)` *and* `void push_back(_Ty&& _Val)`, and the earlier version of this function
/// answered "several members, so nothing to say" — which is how `anotherVec.push_back("123131")` on a
/// `std::vector<int>` was never reported. What the set needs is not a choice between the candidates (that is
/// overload resolution, and a check with a rule of its own would be wrong about every candidate it did not pick)
/// but the rule [`check_the_arguments`] applies: a finding needs **every** candidate to disagree.
///
/// `parameters_in` strips each parameter's name, so what comes back is comparable with a type spelling. A member
/// with no parameter list — a field — is not a candidate: it is not a call.
fn member_parameter_lists(
    context: &CheckContext<'_>,
    access: &sema::resolve::MemberAccess,
) -> Vec<Vec<CandidateParameter>> {
    let Known::Yes((a_type, _)) = context.type_of(&access.object) else {
        return Vec::new();
    };
    let Known::Yes(list) = context
        .model
        .members_of_computed(&crate::index::types::ComputedType::from(&a_type))
    else {
        return Vec::new();
    };
    list.members
        .iter()
        .filter(|member| context.model.member_name(member) == access.member)
        .filter_map(|member| context.model.member_parameter_list(member))
        .map(|written| {
            sema::overload::parameters_in(&written)
                .0
                .iter()
                .map(|parameter| CandidateParameter::from_spelling(parameter))
                .collect()
        })
        .collect()
}

/// **One candidate parameter, read once at this boundary** — the spelling the declaring file wrote (the finding
/// quotes it, and C's string-literal rule reads it) and the [`Type`](sema::types::Type) the conversion question
/// takes.
///
/// The declaration layer records parameters as spellings (`DeclFact::parameter_list`), so this is where a candidate
/// crosses from text into structure. Parsing happens **once per candidate**, before any argument is compared, rather
/// than once per comparison; the conversion core never parses. `tagged_record` is the C tag the spelling carries
/// (`struct point`), the one piece of written metadata a `Type` cannot keep.
#[derive(Clone)]
struct CandidateParameter {
    written: String,
    type_of: sema::types::Type,
    tagged_record: Option<String>,
}

impl CandidateParameter {
    /// **From the spelling a declaration records** — parsed exactly once.
    fn from_spelling(written: &str) -> Self {
        Self {
            written: written.to_string(),
            type_of: sema::types::parse_type_spelling(written),
            tagged_record: sema::convert::tagged_record_in(written).map(str::to_string),
        }
    }

    /// **From a type the model already holds** — the function-pointer signature's parameters.
    ///
    /// The spelling is written only because the finding quotes it, and it is written by [`a_spelling_of`], which
    /// never writes a C tag; so there is no tag metadata to carry here.
    fn from_type(type_of: &sema::types::Type) -> Option<Self> {
        Some(Self {
            written: a_spelling_of(type_of)?,
            type_of: type_of.clone(),
            tagged_record: None,
        })
    }
}

/// **One call's arguments against every declaration the name has** — the comparison both paths make.
///
/// # The rule for more than one declaration
///
/// A finding needs **every** candidate to disagree, which is the rule this check has always been documented with
/// and the one the member path had no way to apply: one candidate whose parameter takes the argument (`Yes`), or
/// one this layer cannot compare (`Unknown`), makes the call something a check must not describe. `No`, `No`, `No`
/// is the only shape that reports — and the message quotes the **first** candidate, because the reader's question
/// is what the declaration they are looking at says, not a list.
fn check_the_arguments(
    context: &mut CheckContext<'_>,
    call: &CppSyntaxNode,
    name: &str,
    candidates: &[Vec<CandidateParameter>],
) {
    // **The typed accessor, not `children()`.** A simple argument is a **token** in this grammar — a string literal is
    // one — so a walk over the argument list's child *nodes* comes out empty and this comparison never ran. `get_args`
    // is what `argument-count` uses for the same reason.
    let Some(call) = CppCallExpr::cast(call.clone()) else {
        return;
    };

    for (at, argument) in call.get_args().iter().enumerate() {
        let Known::Yes((from, _)) = context.type_of(argument.syntax()) else {
            continue;
        };

        // **`0` is the null pointer constant**, and it converts to every pointer type — the same exemption
        // `assign-type-check` keeps. Without it the argument met a `void *` parameter as a number against a
        // pointer (which the relation refuses) and a correct `takes_void_star(0)` was reported.
        if a_literal_zero(argument.syntax()) {
            continue;
        }

        // **The candidates that can take an argument in this position.** A list with fewer parameters is a call
        // the arity check owns, not a disagreement about this one.
        let mut disagreed_with: Option<&str> = None;
        let mut every_candidate_disagrees = true;
        for parameters in candidates {
            let Some(parameter) = parameters.get(at) else {
                continue;
            };
            // **A parameter that is a template parameter accepts anything.** `const _Ty&` for `push_back`, `T&&`,
            // `_Ty2*`: what each takes is decided by the call, and there is nothing to compare an argument against.
            // The relation below answers `No` for every such target — it names a type nothing declares — and that
            // refusal is not this layer's to report. The check is structural (`Type::TemplateParameter`) plus the
            // naming convention on a `Named`; it is asked of the parsed parameter before any comparison.
            if sema::convert::names_a_template_parameter_for_a_check(&parameter.type_of) {
                every_candidate_disagrees = false;
                break;
            }
            // **C's string-literal rule** — the same one the other two rules ask, see
            // [`CheckContext::a_string_literal_in_a_char_pointer_position`]: a literal is `char[]` in C, so a
            // `char *` parameter takes it exactly.
            if context
                .a_string_literal_in_a_char_pointer_position(argument.syntax(), &parameter.written)
            {
                every_candidate_disagrees = false;
                break;
            }
            // **The class case, through the shared facility** — see `sema::convert`. It asks the type relation
            // first and the index only for the class question, so a class nobody has read answers `Unknown` and
            // stays quiet, and **only a definite refusal counts**: a candidate that could take the argument, or one
            // this layer cannot compare, keeps its place. The parameter was parsed once when the candidates were
            // built, and the C tag is the metadata read from the same spelling at that boundary.
            if !sema::convert::conversion_to(
                &from,
                &parameter.type_of,
                parameter.tagged_record.as_deref(),
                context.language.family(),
                |class| a_class_can_be_built_from(context, class, &from),
            )
            .is_refused()
            {
                every_candidate_disagrees = false;
                break;
            }
            disagreed_with.get_or_insert(parameter.written.as_str());
        }
        let Some(parameter) = disagreed_with else {
            continue;
        };
        if !every_candidate_disagrees {
            continue;
        }

        context.add(
            DiagnosticCode::ParamTypeCheck,
            source_range(argument.syntax().text_range()),
            name.to_string(),
            format!(
                "this passes `{}` where `{parameter}` is declared for `{name}`",
                context
                    .source
                    .get(
                        argument.syntax().text_range().start().into()
                            ..argument.syntax().text_range().end().into()
                    )
                    .unwrap_or_default()
                    .trim()
            ),
        );
    }
}

/// **The namespaces a declaration is written inside**, outermost first.
fn enclosing_namespaces(node: &CppSyntaxNode) -> Vec<String> {
    let mut namespaces: Vec<String> = node
        .ancestors()
        .filter(|ancestor| CppNamespaceDecl::can_cast(ancestor.kind().into()))
        .filter_map(|namespace| {
            CppNamespaceDecl::cast(namespace.clone())
                .and_then(|namespace| namespace.get_name_text())
        })
        .collect();
    namespaces.reverse();
    namespaces
}

/// **Does the qualifier a call wrote name these namespaces?**
///
/// `None` for an unqualified call, which may name any of them. A qualified one names a scope, and the declaration is
/// that function only when the chain it is written in is the chain the call ends with: `techniques::describe` does not
/// name `techniques_app::describe`.
fn a_qualifier_names_the_namespaces(qualifier: Option<&str>, namespaces: &[String]) -> bool {
    let Some(qualifier) = qualifier else {
        return true;
    };
    if namespaces.is_empty() {
        return false;
    }
    qualifier == namespaces.join("::")
        || qualifier.ends_with(&format!("::{}", namespaces.join("::")))
}

/// **The one parameter list the index has for a name**
/// declared in a header and called here.
///
/// `None` when the index knows no such function, knows several (an overload set, which this check declines), or when the
/// declaration has no parameter list to compare against.
fn the_index_declares_one(
    context: &CheckContext<'_>,
    name: &str,
) -> Option<Vec<CandidateParameter>> {
    // **The file's own summary first, then the index.** The summary holds what this file declares; `definitions` answers for
    // the rest of the project. A name declared once in either is one parameter list; several is an overload set, which this
    // check declines to resolve.
    let mut written: Vec<String> = context
        .summary
        .declarations
        .iter()
        .filter(|fact| fact.kind == DeclKind::Function && fact.name == name)
        .filter_map(|fact| fact.parameter_list().map(str::to_string))
        .collect();
    if written.is_empty()
        && let Known::Yes(definitions) = context.index().definitions(name, context.path)
    {
        written = definitions
            .found
            .iter()
            .filter_map(|definition| {
                let fact = context.index().definition_fact(definition)?;
                (fact.kind == DeclKind::Function)
                    .then(|| fact.parameter_list().map(str::to_string))
                    .flatten()
            })
            .collect();
    }
    written.dedup();
    if written.len() != 1 {
        return None;
    }
    // **Read once, at this boundary** — the same crossing from the recorded spelling to the conversion's input as
    // the file's own parameters. `parameters_in` strips each parameter's name.
    Some(
        sema::overload::parameters_in(&written[0])
            .0
            .iter()
            .map(|parameter| CandidateParameter::from_spelling(parameter))
            .collect(),
    )
}

/// **The parameter types of a function pointer**, when the callee's type is one.
///
/// `int (*callback)(int)` is a *variable*, so no table of functions holds it and `by_name` cannot answer — the
/// signature is the variable's own type. A pointer to anything else, a `Named` this layer has not resolved, and
/// `Unknown` all answer `None`, which leaves the call unchecked rather than guessed at.
fn a_function_pointer_signature(
    context: &CheckContext<'_>,
    callee: &CppSyntaxNode,
) -> Option<Vec<sema::types::Type>> {
    let Known::Yes((type_of, _)) = context.type_of(callee) else {
        return None;
    };
    let mut type_of = &type_of;
    while let sema::types::Type::Qualified { of, .. } = type_of {
        type_of = of;
    }
    // **Two shapes, because the model answers both**: `Pointer { to: Function }` is the type this is looking for, and
    // a bare `Function` is what the declaration reader answers for `int (*callback)(int)` — measured, and the reason
    // the first version of this function returned `None` for the case it was written for. The parameter list is the
    // same either way, and that is all a call needs.
    if let sema::types::Type::Pointer { to } = type_of {
        type_of = to;
    }
    match type_of {
        sema::types::Type::Function { parameters, .. } => Some(parameters.clone()),
        _ => None,
    }
}

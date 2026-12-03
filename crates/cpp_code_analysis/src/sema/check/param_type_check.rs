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
//!   the parameters come from the declaration's **type**, not from `DeclFact::parameters`
//!                                               that field is the *template* parameter list; reading it reported
//!                                               119 findings on 200 MSVC headers
//! ```
//!
//! **Every candidate parameter is a structured type.** A function this file defines has its parameter lowered from the
//! `CppParam` node; a declaration the index holds resolves the type from its [`ParameterFact`]s, and a member applies
//! its instantiation's substitution and its class's aliases structurally — so nothing below this boundary parses a
//! spelling. The written form survives for two display-only jobs: the message quotes it, and C's tag metadata
//! (`struct point`) is read from it, since a `Type` cannot say whether its name was tagged.
//!
//! [`ParameterFact`]: crate::index::params::ParameterFact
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
use crate::DeclKind;
use crate::Known;
use crate::sema;
use cpp_parser::CppAstNode;
use cpp_parser::CppCallExpr;
use cpp_parser::CppDeclaration;
use cpp_parser::CppNamespaceDecl;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::CppSyntaxNode;
use cpp_parser::source_range;
use cpp_parser::subtree_text_spaced;
use std::path::Path;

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
            // **Read once, here.** The parameter's type is lowered from its own node — the tree separates the type
            // from the name, so there is nothing to strip — and the conversion question takes the value, so the
            // conversion never parses. `written` is what the finding quotes and where C's tag metadata is read.
            let parameters: Vec<CandidateParameter> = candidates_of_a_function(&function);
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
            // arguments into its members — `push_back(T value)` on a `std::vector<int>` is `(int value)` — and the
            // row's substitution is applied to the parameter's **type** here, so the comparison is the same one the
            // free-function path makes. Without this, a member call was skipped by the `by_name` lookup below: a
            // member of a class is a **declaration**, and that table is built from this file's function
            // **definitions**.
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
/// The parameters come from the member's **facts** — the same list `parameter_facts_of` resolves through a summary,
/// a cooked reading or the synthetic arena — and each type is resolved structurally. A member with no parameter list —
/// a field — is not a candidate: it is not a call.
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
    let index = context.index();
    list.members
        .iter()
        .filter(|member| context.model.member_name(member) == access.member)
        .filter_map(|member| {
            let fact = index.member_fact(member)?;
            let file = index.member_path(member)?;
            let parameters: Vec<CandidateParameter> = index
                .parameter_facts_of(file, fact)
                .iter()
                .filter_map(|parameter| CandidateParameter::from_a_member(index, member, fact, parameter))
                .collect();
            (!parameters.is_empty()).then_some(parameters)
        })
        .collect()
}

/// **The candidates a function definition's own parameter nodes give** — the file's own text, read once.
fn candidates_of_a_function(function: &CppSyntaxNode) -> Vec<CandidateParameter> {
    let Some(parameters) = CppDeclaration::cast(function.clone())
        .and_then(|declaration| declaration.get_param_list())
    else {
        return Vec::new();
    };
    candidates_of_a_list(&parameters)
}

/// **Every candidate parameter of one CST list**, lowered from each `CppParam` node.
fn candidates_of_a_list(parameters: &CppParamList) -> Vec<CandidateParameter> {
    parameters
        .children::<CppParam>()
        .filter_map(|parameter| CandidateParameter::from_a_node(&parameter))
        .collect()
}

/// **One candidate parameter, read once at this boundary** — the spelling the declaring file wrote (the finding
/// quotes it, and C's tag metadata reads it) and the [`Type`](sema::types::Type) the conversion question takes.
///
/// The type is **lowered structurally**: from the parameter's own `CppParam` when the tree is in hand, or from the
/// [`crate::index::params::ParameterFact`] a summary or a cooked reading filed — which holds a
/// [`DeclaredType`](crate::cache::summary::DeclaredType) and resolves through the one store. No spelling is parsed:
/// `written` exists for the message and for the C tag (`struct point`), the one piece of written evidence a `Type`
/// cannot carry.
#[derive(Clone)]
struct CandidateParameter {
    written: String,
    type_of: sema::types::Type,
    tagged_record: Option<String>,
}

impl CandidateParameter {
    /// **From a parameter node this file's own tree holds** — the type is lowered from the same node the spelling is
    /// printed from, so the two cannot disagree about what was declared.
    fn from_a_node(parameter: &CppParam) -> Option<Self> {
        let type_of = sema::types::type_of_a_parameter(parameter)?;
        let written = parameter.get_type_text();
        Some(Self {
            tagged_record: sema::convert::tagged_record_in(&written).map(str::to_string),
            written,
            type_of,
        })
    }

    /// **From a parameter fact** — a summary's, a cooked reading's, or the synthetic arena's. The fact's type is
    /// resolved by [`crate::ProjectIndex::parameter_type`] and the spelling by
    /// [`crate::ProjectIndex::parameter_spelling`], both read-only; the C tag is the metadata read from that spelling.
    fn from_fact(
        index: &crate::ProjectIndex,
        parameter: &crate::index::params::ParameterFact,
    ) -> Option<Self> {
        let type_of = index.parameter_type(parameter)?.to_sema_type();
        let written = index.parameter_spelling(parameter)?;
        Some(Self {
            tagged_record: sema::convert::tagged_record_in(&written).map(str::to_string),
            written: written.to_string(),
            type_of,
        })
    }

    /// **From a member row**, which may carry its class's instantiation.
    ///
    /// `std::vector<int>::push_back` declares `T value`, and what the call faces is `int` — so the substitution the row
    /// carries is applied **structurally** to the type ([`crate::index::types::ComputedType::substituted`]) and, for
    /// the message and the C tag only, to the spelling as text. That is the computation twin of
    /// [`crate::ProjectIndex::member_parameter_list`], which the display layer already had.
    fn from_a_member(
        index: &crate::ProjectIndex,
        member: &crate::ProjectMember,
        fact: &crate::DeclFact,
        parameter: &crate::index::params::ParameterFact,
    ) -> Option<Self> {
        let mut type_of = index.parameter_type(parameter)?;
        let mut written = index.parameter_spelling(parameter)?;
        if let Some(substitution) = &member.substitution {
            // **The class's own aliases first, then its parameters** — the order the textual rewrite runs in.
            // `void push_back(const value_type&)` with `using value_type = _Tp;` becomes `const _Tp&` and then
            // `const int&`, and the conversion question is asked of that.
            for (name, target) in &substitution.alias_bindings {
                type_of = type_of.replacing(name, &target.substituted(&substitution.bindings));
            }
            type_of = type_of.substituted(&substitution.bindings);
            written = smol_str::SmolStr::new(substitution.applied_to_spelling(&written, fact));
        }
        Some(Self {
            tagged_record: sema::convert::tagged_record_in(&written).map(str::to_string),
            written: written.to_string(),
            type_of: type_of.to_sema_type(),
        })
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
            // `char *` parameter takes it exactly. The target is the candidate's **type**, asked structurally.
            if context.a_string_literal_in_a_char_pointer_position(argument.syntax(), &parameter.type_of)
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
    //
    // **The parameter facts, not the parameter list's text.** A summary's fact resolves through this file's own
    // arena; an index definition's through the file that filed it. Two declarations of one name are compared by their
    // facts, so "the same signature twice" is still one candidate and two different signatures are an overload set.
    let index = context.index();
    let mut found: Vec<(&Path, &crate::DeclFact)> = context
        .summary
        .declarations
        .iter()
        .filter(|fact| fact.kind == DeclKind::Function && fact.name == name)
        .filter(|fact| !index.parameter_facts_of(context.path, fact).is_empty())
        .map(|fact| (context.path, fact))
        .collect();
    if found.is_empty()
        && let Known::Yes(definitions) = index.definitions(name, context.path)
    {
        for definition in &definitions.found {
            let Some(fact) = index.definition_fact(definition) else {
                continue;
            };
            if fact.kind != DeclKind::Function {
                continue;
            }
            let Some(file) = index.definition_path(definition) else {
                continue;
            };
            if index.parameter_facts_of(file, fact).is_empty() {
                continue;
            }
            found.push((file, fact));
        }
    }
    // **One signature, however many declarations state it.** A declaration and its definition name one function, and
    // their facts may be two objects describing the same list.
    let mut lists: Vec<&[crate::index::params::ParameterFact]> = Vec::new();
    for (file, fact) in &found {
        let facts = index.parameter_facts_of(file, fact);
        if !lists.contains(&facts) {
            lists.push(facts);
        }
    }
    if lists.len() != 1 {
        return None;
    }
    Some(
        lists[0]
            .iter()
            .filter_map(|parameter| CandidateParameter::from_fact(index, parameter))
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

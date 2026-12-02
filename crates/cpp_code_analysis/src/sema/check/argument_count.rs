//! **`argument-count`**: a call that passes more arguments than the callee takes, or fewer than it needs.
//!
//! ```cpp
//! int scale(int count, double factor);
//!
//! scale(1, 2.0);        // fine
//! scale(1);             // one argument for two parameters
//! scale(1, 2.0, 3);     // three for two
//! ```
//!
//! # Only a callee this file declares, and that is a fact about the analysis rather than a choice
//!
//! The parameter list of a function declared **here** is in this file's tree, and this check reads it there. For a
//! callee declared elsewhere the honest answer would need that file's tree, which a check is not given — see
//! [`CheckContext`]'s note on why it is handed a model and not a session — so a call into a header is **not
//! judged at all**, however wrong it looks.
//!
//! The field that looks like it would answer this — [`DeclFact::parameters`](crate::DeclFact::parameters) — must
//! not be used: it is the **template** parameter list (its own documentation says "a partial spelling of the
//! template parameters"), and the check this one replaces was measured reading it: on 200 MSVC headers it reported
//! **119 findings**, every one of them a function whose `parameters` was empty and whose real parameters were in
//! the tree all along.
//!
//! # `...`, defaults, and the two directions
//!
//! ```text
//!   too many     only when the callee is not variadic
//!   too few      only below the number of parameters that have no default
//! ```
//!
//! A default is recognised by the `=` the declaration writes, which is the only evidence in the tree — this crate
//! does not evaluate default arguments, so a parameter with one counts as satisfied whether or not the argument
//! could be formed. Erring that way is the direction to err in: a default that cannot be used is the compiler's
//! complaint, and this layer's job is to be quiet when it is not sure.

use super::callee_name_of;
use super::function_definitions;
use super::member_access_above;
use super::name_declared_by;
use crate::BindingKind;
use crate::DeclKind;
use crate::Known;
use crate::file;
use crate::sema;
use cpp_parser::CppAstNode;
use cpp_parser::CppCallExpr;
use cpp_parser::CppDeclaration;
use cpp_parser::CppParamList;
use cpp_parser::CppTokenKind;
use cpp_parser::source_range;

use super::{Check, CheckContext, DiagnosticCode};

/// **`argument-count`** — see the module documentation.
pub struct ArgumentCount;

/// What a callee declared in this file says about how it may be called.
#[derive(Clone)]
struct Callee {
    /// The parameters that have no default — a call below this many is missing arguments.
    required: usize,
    /// How many parameters are written, defaults included — a call above this many passes too many.
    written: usize,
    /// The declaration ends in `...`, so any number of arguments above `required` is allowed.
    variadic: bool,
    /// **The parameter types**, in order, with the parameter names dropped — what the overload resolver ranks a call
    /// against. `f(int)` and `f(const char*)` are `["int"]` and `["const char*"]`; `f(int n)` is `["int"]`.
    parameters: Vec<String>,
}

impl Check for ArgumentCount {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::ArgumentCount];

    fn check(context: &mut CheckContext<'_>) {
        let callees = callees_in_this_file(context);

        // **The typed layer's own call node**, with its own accessors: `get_callee` and `get_args`. Both were being
        // guessed at before, and both guesses were wrong for this grammar — measured with `cpp_dump`, `scale(1, 2, 3)`
        // is
        //
        // ```text
        //   CallExpr   IdentifierExpr "scale"   "("   LiteralExpr 1   ","   LiteralExpr 2   ","   LiteralExpr 3   ")"
        // ```
        //
        // — there is **no `ArgumentList` node** for a simple call, so `children().find(kind == ArgumentList)` never
        // matched and this check reported nothing at all, in any file, for as long as it has existed.
        for call in context.own::<CppCallExpr>().collect::<Vec<_>>() {
            let Some(callee) = call.get_callee() else {
                continue;
            };
            // **A member call is not a free function of that name.** Resolving the member needs the
            // object's type, which is a different question with its own false positives; until that
            // answer is trusted here, staying silent is the direction this module documents.
            if let Some(access) = member_access_above(callee.syntax()) {
                judge_a_member_call(context, &call, &access);
                continue;
            }

            // The **last name written** is what a declaration can be found by: `scale` in `scale(1)`, `scale` in
            // `w.scale(1)`, and the last of them in `ns::scale(1)`.
            let Some(name) = callee_name_of(&callee) else {
                continue;
            };
            // **A name that is also a type is a constructor call.** Measured on EmmyLuaCodeStyle: `NameStyleRule(
            // NameStyleType::SnakeCase)` — **one** argument — was reported as "needs 2 argument(s) and this call passes
            // fewer", sixteen times, because the name is a class and a *function* fact of that name with two parameters
            // is in the index. Which constructor a call means is overload resolution among constructors, which this
            // check does not do; a name that names a type is silence rather than a wrong arity.
            //
            // Asked before **both** ways of finding a callee, because a function defined in this file takes the first
            // path and the index's facts are never consulted for it — the first version of this guard sat in the index
            // path and the fixture that reproduces the defect passed straight through it.
            if names_a_type(context, &name) {
                continue;
            }

            // **A name this file binds to something that is not a function is not a free function of that name.**
            // `auto [increment, copy] = instance.make_incrementer(); … copy()` was reported as "`copy` needs 2
            // argument(s) and this call passes fewer" — the index's `copy`-shaped function (two parameters) was
            // judged, while the name in this file is a **structured binding** holding the second lambda of a
            // `std::pair`. The scopes are the authority on what a name in this file means, so they are asked before
            // the index is: a call through a variable is a call of *that object*, and its arity is a question about
            // a lambda or a `std::function`, which this check does not resolve.
            if let Known::Yes(binding) = sema::resolve::definition_at(
                context.scopes(),
                context.tree(),
                usize::from(callee.syntax().text_range().start()),
            ) && binding.kind != BindingKind::Function
            {
                continue;
            }

            // **This file first, and the index too** — a callee declared here is read from the tree, which is where
            // its `...` is; one declared in another file is a **fact** the cook already produced —
            // `DeclFact::parameter_list`, the field whose own documentation says it is stored *"because a query holds
            // one file and the parameters are written in another"*. Both are needed, and the reason is a default:
            //
            // ```text
            //   LuaParser.h    void LuaExpectedError(std::string_view, LuaTokenKind expectedToken = 0);
            //   LuaParser.cpp  void LuaParser::LuaExpectedError(std::string_view, LuaTokenKind expectedToken) { … }
            // ```
            //
            // A definition may not repeat the default, so the definition alone says two arguments are required — and
            // judged against it, every `LuaExpectedError(message)` in the file is one short. Eight of them were
            // underlined on `EmmyLuaCodeStyle`. The declarations name one signature, so the call is legal if *any* of
            // them can take it: see [`the_most_permissive_arity`].
            let declared = the_most_permissive_arity(
                callees.get(name.as_str()).cloned().unwrap_or_default(),
                callees_from_the_index(context, &name),
            );
            if declared.is_empty() {
                continue;
            }

            // The arguments as the typed layer counts them — for `scale(1, 2, 3)`, three.
            let passed = call.get_args().len();

            // **A call that expands a pack passes an arity nothing here can count.** `sum_head(rest...)` is one
            // argument to `get_args` — sometimes none, because the expansion is not an expression — and the count is
            // whatever the pack holds at instantiation. The evidence is the parser's `PackExpansionExpr`, so a literal
            // `...` in a string is not this.
            if call.has_a_pack_expansion() {
                continue;
            }

            // **Which declaration this call means, if one of them is the language's answer.** `One` is a candidate
            // that fits, so the arity below cannot fire against it. `None` is the only arity report that is a fact
            // about the program — nothing in view takes this shape — and it is reported against the **nearest**
            // declaration, so a message can still say "too many" or "too few" about something real. `Ambiguous` is
            // the language's own answer, and it is silence.
            let declared = match declared.as_slice() {
                [only] => only,
                several => {
                    // The engine answers with a parsed `Type` and the file it came from; the resolver ranks spellings,
                    // which is the same information in the form both the file half and the index half of this check
                    // have. An `Unknown` travels with its reason rather than becoming "no type".
                    let types: Vec<Known<String>> = call
                        .get_args()
                        .iter()
                        .map(|argument| match context.type_of(argument.syntax()) {
                            Known::Yes((a_type, _)) => Known::Yes(a_type.to_string()),
                            Known::No => Known::No,
                            Known::Unknown(reason) => Known::Unknown(reason),
                        })
                        .collect();
                    let candidates: Vec<sema::overload::Candidate> = several
                        .iter()
                        .map(|callee| {
                            sema::overload::Candidate::new(
                                callee.parameters.clone(),
                                callee.variadic,
                                callee.parameters.join(", "),
                            )
                        })
                        .collect();

                    match sema::overload::choose(&types, &candidates) {
                        sema::overload::Choice::One(chosen) => &several[chosen],
                        sema::overload::Choice::None => match closest(several, passed) {
                            Some(closest) => closest,
                            None => continue,
                        },
                        sema::overload::Choice::Ambiguous => continue,
                    }
                }
            };

            if !declared.variadic && passed > declared.written {
                context.add(
                    DiagnosticCode::ArgumentCount,
                    source_range(call.get_range()),
                    name.clone(),
                    at_most(&name, declared.written),
                );
            } else if passed < declared.required {
                context.add(
                    DiagnosticCode::ArgumentCount,
                    source_range(call.get_range()),
                    name.clone(),
                    at_least(&name, declared.required),
                );
            }
        }
    }
}

/// **Every function this file declares, by the name a call would write.** See [`Callee`].
///
/// Built once per check run: a file with a hundred calls and one declaration should read the declaration once, and
/// the map is what makes the cost the calls rather than the calls times the declarations.
fn callees_in_this_file(
    context: &CheckContext<'_>,
) -> std::collections::HashMap<String, Vec<Callee>> {
    let mut callees: std::collections::HashMap<String, Vec<Callee>> =
        std::collections::HashMap::new();

    // **The shared predicate**, and the parameters through the typed layer: measured, a file-scope definition is a
    // `Declaration` whose parameter list is a **grandchild** (`InitDeclarator > Declarator > ParameterList`), so a
    // filter on `FunctionDef` found nothing and a `children()` lookup for the parameter list found nothing either.
    // This check had therefore never judged a function of the file it was checking — the same defect shape as the
    // three before it, and the reason `super::function_definitions` exists.
    for node in function_definitions(context) {
        let Some(parameters) = CppDeclaration::cast(node.clone())
            .and_then(|declaration| declaration.descendants::<CppParamList>().next())
            .map(|parameters| parameters.syntax().clone())
        else {
            continue;
        };
        let Some(name) = name_declared_by(&node) else {
            continue;
        };

        let mut written = 0usize;
        let mut required = 0usize;
        let mut variadic = false;
        let mut spellings: Vec<String> = Vec::new();
        for parameter in parameters.children() {
            // **Read from the tokens**, not from the parameter's text: a `...` is a token, an `=` is a different
            // token, and a default value that happens to hold an `=` — `int n = a == b` — is a string of tokens
            // rather than a substring to search. Counting text is how this layer produced its one false positive,
            // and the fix everywhere has been the same.
            let kinds: Vec<CppTokenKind> = parameter
                .descendants_with_tokens()
                .filter_map(|element| element.into_token())
                .map(|token| token.kind().into())
                .collect();

            if kinds.contains(&CppTokenKind::Ellipsis) {
                variadic = true;
                continue;
            }
            written += 1;
            // **A default is the `=` the declaration writes** — see the module documentation for why nothing more
            // is asked of it.
            if !kinds.contains(&CppTokenKind::Assign) {
                required += 1;
            }
            // **The parameter's own text.** `spelling_of` is for the declarator and expression nodes a declaration's
            // name is read from, and answers `None` for a parameter node — measured: two overloads of `f` with
            // different arities produced two candidates whose parameter lists were both **empty**, so the dedupe below
            // kept one of them and every call was judged against it. `text()` is the node's own source text.
            let written_as = parameter.text().to_string();
            spellings.push(sema::overload::a_type_without_its_name(&written_as));
        }

        // **A `...` is a token of the list, not a parameter *node*.** `int count, ...` has one child (`int count`) and
        // the ellipsis beside it, so a loop over the children never set `variadic` — and a variadic callee *defined in
        // this file* was judged as taking exactly its named parameters. Measured: the corpus's `__VA_OPT__` macro
        // expands to `(c23_sum_impl)(count, 1, 2, 3)`, and the rule said "`c23_sum_impl` takes 1 argument(s) and this
        // call passes more" about `static int c23_sum_impl(int count, ...)`. The prototype path never showed it,
        // because a prototype's list reaches this rule as the declaration's *text*.
        let variadic = variadic
            || parameters
                .descendants_with_tokens()
                .filter_map(|element| element.into_token())
                .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Ellipsis);

        // **`(void)` is C's spelling of *no parameters*, and it is not one parameter of type `void`.** Counting it as
        // one made every `int f(void);` in a C project a function that needs an argument: measured on a nine-file C
        // corpus, `f(void)` called as `f()` produced **two** findings on one line — *"takes 1 argument(s) and this
        // call passes fewer"* from here, and *"is not declared"* from another reader. The rule is the language's: a
        // parameter list of exactly one unnamed `void` declares nothing.
        if written == 1 && spellings.len() == 1 && spellings[0].trim() == "void" {
            written = 0;
            required = 0;
            spellings.clear();
        }

        // A declaration and its definition name the same function; the same list twice is one candidate, not an
        // ambiguous call to something nobody overloaded.
        let declared = callees.entry(name).or_default();
        if !declared.iter().any(|known| known.parameters == spellings) {
            declared.push(Callee {
                required,
                written,
                variadic,
                parameters: spellings,
            });
        }
    }

    callees
}

/// **One candidate per signature, at the most permissive arity any declaration of it allows.**
///
/// A function is declared more than once — a header and its source — and the *declarations* are not equal: a default
/// argument is written once, in one of them, and the definition may not repeat it. The signature is the same
/// (`parameters` is its types), so the call's legal arity is the most permissive answer among them:
///
/// ```text
///   required   the minimum — a default in any declaration makes the argument optional for all of them
///   written    the maximum — a `...` or an extra parameter widens what may be passed
///   variadic   either — the widest the signature was ever declared
/// ```
///
/// Measured on `EmmyLuaCodeStyle`: `LuaExpectedError`'s second parameter is defaulted in `LuaParser.h` only, and eight
/// calls were reported as one argument short until the two halves were merged.
fn the_most_permissive_arity(mut here: Vec<Callee>, also: Vec<Callee>) -> Vec<Callee> {
    for candidate in also {
        match here
            .iter_mut()
            .find(|known| known.parameters == candidate.parameters)
        {
            Some(known) => {
                known.required = known.required.min(candidate.required);
                known.written = known.written.max(candidate.written);
                known.variadic |= candidate.variadic;
            }
            None => here.push(candidate),
        }
    }
    here
}

fn at_most(name: &str, written: usize) -> String {
    t!(
        "`%{name}` takes %{written} argument(s) and this call passes more",
        name = name,
        written = written
    )
    .to_string()
}

/// **A callee the index knows** — its declaration is in another file, and its parameter list is a **fact**.
///
/// `DeclFact::parameter_list` is `(_Ty* _First, size_type _Count)`: parentheses, defaults, `...` and all, and it is
/// stored rather than read when wanted *"because a query holds one file and the parameters are written in
/// another"* — the sentence this function is an implementation of.
///
/// **One declaration or nothing.** Two declarations of one name are an overload set, and which of them a call
/// resolves to is overload resolution: picking one would report an arity against the wrong signature, so this
/// answers `None` for the whole set — the same rule [`super::a_class_can_be_built_from`] follows for constructors.
///
/// `None` as well for a declaration that is not a function, for one whose parameter list the reading could not
/// reach, and for a name the index does not hold at all.
fn callees_from_the_index(context: &CheckContext<'_>, name: &str) -> Vec<Callee> {
    // **Every fact of that name the file can see, not the index's one chosen declaration.** A declaration and its
    // definition are one entity and the lookup answers with the entity's best fact — but for this rule the two
    // disagree, and the disagreement is the whole defect: a default argument is written in the *declaration* and may
    // not be repeated in the definition, so the fact that is "best" for a jump (`LuaParser.cpp`'s definition) says two
    // arguments are required while the header's declaration (`LuaParser.h`) says one is optional. Measured on
    // `EmmyLuaCodeStyle`: eight `LuaExpectedError(message)` calls reported against a header that defaults the second.
    //
    // Visibility is the closure's, not the project's: a same-named function in a file this one cannot include is not
    // a candidate for its call.
    let visible = context.index().include_closure(context.path);
    let mut callees: Vec<Callee> = Vec::new();
    for (file, fact) in context.index().every_fact_named(name) {
        if fact.kind != DeclKind::Function {
            continue;
        }
        let normalized = file::paths::normalize_path(&file, cfg!(windows));
        if !visible.contains(&normalized) {
            continue;
        }
        let Some(parameters) = fact.parameter_list() else {
            continue;
        };
        let facts = context.index().parameter_facts_of(&file, fact);
        let callee = if facts.is_empty() {
            the_callee_in(parameters)
        } else {
            the_callee_in_facts(facts, context.index().types(), parameters)
        };
        let Some(callee) = callee else {
            continue;
        };
        // **The same signature declared twice is one candidate at the most permissive arity** — see
        // [`the_most_permissive_arity`].
        callees = the_most_permissive_arity(callees, vec![callee]);
    }
    callees
}

/// **One candidate out of the CST parameter facts.** Type spellings come from the type store; nothing is parsed.
fn the_callee_in_facts(
    facts: &[crate::index::params::ParameterFact],
    types: &crate::index::types::TypeStore,
    parameter_list: &str,
) -> Option<Callee> {
    let mut written = 0usize;
    let mut required = 0usize;
    let mut variadic = has_an_ellipsis(parameter_list);
    let mut spellings: Vec<String> = Vec::new();
    for parameter in facts {
        if parameter.pack {
            variadic = true;
            continue;
        }
        let spelling = types.spelling(parameter.type_of)?;
        if spelling.trim().is_empty() {
            return None;
        }
        written += 1;
        if parameter.default_value.is_none() {
            required += 1;
        }
        spellings.push(spelling.to_string());
    }
    if written == 1 && spellings.len() == 1 && spellings[0].trim() == "void" {
        written = 0;
        required = 0;
        spellings.clear();
    }
    Some(Callee {
        required,
        written,
        variadic,
        parameters: spellings,
    })
}

/// **One candidate out of a `parameter_list` spelling** — the text side of [`callees_from_the_index`].
fn the_callee_in(parameters: &str) -> Option<Callee> {
    // **The parameters, split by the parser rather than by a comma walk.** This list is a `DeclFact`'s text, so
    // there is no tree to ask for the declaration itself — but the text can be parsed as one synthetic declaration,
    // which makes `std::pair<int, int>`, a function-pointer parameter and `bool ok = 1 < 2` one parameter each. The
    // old walk treated every `<` as a template bracket and never closed it in a comparison, so it could swallow the
    // parameters after the default.
    let written_parameters = sema::call_syntax::parameters_in_a_written_list(parameters)?;

    let mut written = 0usize;
    let mut required = 0usize;
    // **The C-style `...` is a token, not a `CppParam`**, so the synthetic tree does not hand it back as a parameter.
    // The whole list is checked for it with the same literal guard the old text walk used.
    let mut variadic = has_an_ellipsis(parameters);
    let mut spellings: Vec<String> = Vec::new();
    for parameter in written_parameters.into_iter().map(|(_, text)| text) {
        let parameter = parameter.trim();
        if parameter.is_empty() {
            continue;
        }
        // **A pack is a `...` that is not the whole parameter** — `Args&&... args` and the C-style `...` alike. The
        // file-scope half asks the tokens; this half has only text, and the token half's literal guard would need a
        // lexer, so a `"..."` default is the one false positive this leaves. It is stated here rather than hidden.
        if has_an_ellipsis(parameter) {
            variadic = true;
            continue;
        }
        written += 1;
        // A default is the `=` the declaration writes.
        if !parameter.contains('=') {
            required += 1;
        }
        // The type, with any default and any parameter name dropped — see `a_type_without_its_name`.
        let without_default = parameter.split('=').next().unwrap_or(parameter).trim();
        spellings.push(sema::overload::a_type_without_its_name(without_default));
    }

    // **`(void)` is the C spelling of *no parameters*** — the same rule the token half applies, and it has to be
    // applied here too or a declaration read from **another file** keeps the wrong arity: `int f(void);` answered one
    // parameter, so a call `f()` in a file that merely includes the header was reported as passing too few.
    if written == 1 && spellings.len() == 1 && spellings[0].trim() == "void" {
        written = 0;
        required = 0;
        spellings.clear();
    }

    Some(Callee {
        required,
        written,
        variadic,
        parameters: spellings,
    })
}

/// **The candidate to blame when none is viable**: the one whose arity is nearest the call's, so a message about a
/// call that fits nothing can still say "too many" or "too few" about a real declaration.
fn closest(candidates: &[Callee], passed: usize) -> Option<&Callee> {
    candidates.iter().min_by_key(|callee| {
        if passed > callee.written {
            passed - callee.written
        } else {
            callee.required.saturating_sub(passed)
        }
    })
}

fn at_least(name: &str, required: usize) -> String {
    t!(
        "`%{name}` needs %{required} argument(s) and this call passes fewer",
        name = name,
        required = required
    )
    .to_string()
}
/// **Is there a `...` in this parameter that the language would call one?**
///
/// The parameter list of a declaration in another file arrives as text, so this is a scan rather than a token walk —
/// and the one thing a scan gets wrong is an ellipsis written inside a literal. `void log(const char* dots = "...")`
/// is not variadic, and `standardese`'s own `Args... args` is. Quotes are tracked with a backslash escape and no
/// attempt at raw strings: a raw string holding an odd number of quotes is the one case this misreads, and it errs
/// towards calling the callee variadic, which is the quiet direction.
fn has_an_ellipsis(parameter: &str) -> bool {
    let bytes = parameter.as_bytes();
    let mut at = 0usize;
    let mut quoted: Option<u8> = None;

    while at < bytes.len() {
        let byte = bytes[at];
        match quoted {
            Some(quote) => {
                if byte == b'\\' {
                    at += 2;
                    continue;
                }
                if byte == quote {
                    quoted = None;
                }
            }
            None => {
                if byte == b'"' || byte == b'\'' {
                    quoted = Some(byte);
                } else if parameter[at..].starts_with("...") {
                    return true;
                }
            }
        }

        at += 1;
    }

    false
}

/// **Is this name a type as well as a function?** — see the guard that calls this.
fn names_a_type(context: &CheckContext<'_>, name: &str) -> bool {
    let Known::Yes(definitions) = context.index().definitions(name, context.path) else {
        return false;
    };
    definitions
        .found
        .iter()
        .any(|definition| definition.fact.kind != DeclKind::Function)
}

/// **A member call, judged against the member it names.**
///
/// The guard above used to skip every member call, because `_session.Run(…)` was being judged against a free `Run()` and
/// reported 19 times on a real project. Skipping was the right *direction* and the wrong *answer*: the member is
/// resolvable — `member_access_at` gives the object, the object's type gives the member list, and the member gives the
/// parameter list — so the call can be judged instead of ignored.
///
/// Any overload that accepts this many arguments answers it; only when none does is the closest reported, which is the
/// same rule the free-function path uses.
fn judge_a_member_call(
    context: &mut CheckContext<'_>,
    call: &CppCallExpr,
    access: &sema::resolve::MemberAccess,
) {
    let Known::Yes((a_type, _)) = context.type_of(&access.object) else {
        return;
    };
    let class = a_type.to_string();

    // **The class's own declarations first, the base walk only if they do not name it.**
    //
    // `members_of` answers the reader's question — everything that can be written after `.`, inherited included —
    // and building it walks the base chain: measured on the realistic fixture, a call of `size()` on
    // `std::map<std::string, int>` spent **186 ms** of the first pass building 132 members to find one that its base
    // declares. A member the class writes itself needs none of that, which is the ordinary case in a project's own
    // code; an inherited one still takes the old path, so no call is judged differently — only cheaper when the class
    // in front of it is the one that declares the name.
    let mut members: Vec<Callee> = Vec::new();
    // **A using-declaration makes the own path incomplete.** `using HidingBase::value;` is a fact of kind `Other`
    // under this name, and its whole point is that the base's declarations of the name are callable here too: the
    // own-members path below answered with the derived `value()` alone and reported `hiding.value(1)` as "takes 0
    // argument(s)" — about the corpus fixture `variadic_inheritance.cpp`, which compiles. So a re-exposed name takes
    // the full list, which walks the bases.
    let mut re_exposed = false;
    if let Known::Yes(own) = context.model.own_members_of(&class) {
        for (_, fact) in &own {
            if fact.name != access.member {
                continue;
            }
            if fact.kind == DeclKind::Other {
                re_exposed = true;
                continue;
            }
            let Some(parameters) = fact.parameter_list() else {
                continue;
            };
            if let Some(callee) = the_callee_in(parameters) {
                members.push(callee);
            }
        }
    }
    if members.is_empty() || re_exposed {
        let Known::Yes(list) = context.model.members_of(&class) else {
            return;
        };
        members = list
            .members
            .iter()
            .filter(|member| member.fact.name == access.member)
            .filter_map(|member| member.fact.parameter_list())
            .filter_map(the_callee_in)
            .collect();
    }
    if members.is_empty() {
        return;
    }

    let passed = call.get_args().len();
    if members
        .iter()
        .any(|member| member.variadic || (passed >= member.required && passed <= member.written))
    {
        return;
    }
    let Some(declared) = closest(&members, passed) else {
        return;
    };

    let name = access.member.clone();
    context.add(
        DiagnosticCode::ArgumentCount,
        source_range(call.get_range()),
        name.clone(),
        if passed > declared.written {
            at_most(&name, declared.written)
        } else {
            at_least(&name, declared.required)
        },
    );
}

#![allow(dead_code)]
//! **Function template argument deduction** — what `T` is, given the call.
//!
//! ```cpp
//! template <typename T> void f(T value);
//! f(1);                     // T is int, and every question about this call is a question about `f(int)`
//! ```
//!
//! A template is not a function until it is instantiated, and the call is what instantiates it. The resolver in
//! [`crate::sema::overload`] ranks **types**, so a template candidate has to arrive at it already substituted —
//! that is what this module produces: the template arguments, in the order the template declares them, which
//! [`ComputedType::substituted`] turns into the parameter types the call is really facing.
//!
//! # The subset, and why it is small on purpose
//!
//! ```text
//! deduced     `T`                 the parameter is exactly the parameter
//!             `const T&` / `T&&`  the same type seen through a reference and a cv-qualifier
//!             `T*` / `T&` / `T[]` a shape the argument has and the parameter names
//!             `T` twice           if both agree, once; if they disagree, not at all — the call does not compile
//! refused     anything else       `T::value_type`, a pack. Each is a real rule of the language and each needs a
//!                                 unifier that this module does not have; refusing gives the caller a candidate it
//!                                 can rank as `Unranked`, which is the quiet direction, instead of a substitution that
//!                                 is wrong for some calls and right for others
//! ```
//!
//! # Why the types are structured
//!
//! A deduction is a comparison of two **types**, not of two spellings: `T*` against `int *` is the same question as
//! `T*` against `int*`, and the old spelling split had to normalise whitespace to say so. The parameter side arrives
//! structurally (a declaration's facts materialize a [`ComputedType`], with the declaration's own template parameters
//! marked as [`ComputedType::TemplateParameter`] by `with_template_parameters`), and the argument side is what the
//! inference engine already worked out. Nothing here parses a spelling, and a substitution is
//! [`ComputedType::substituted`].
//!
//! # Why a failure is `None` and not a partial answer
//!
//! A substitution is used to *rank* a call and, in signature help, to *show* a reader what the callee's parameters are.
//! A half-deduced template would show `f(int, T)` for a call whose second parameter is `double`, which is worse than
//! showing `f(T, T)` — the reader of the second can see that the analysis did not deduce, and the reader of the first
//! cannot.

use std::collections::HashMap;

use crate::index::types::ComputedType;
use crate::sema::symbol::Known;

/// **The template arguments a call fixes**, in the order the template declares them.
///
/// `None` when any declared parameter stays unbound, when two deductions of one parameter disagree, or when the call
/// gives too few arguments to reach every parameter that mentions one.
pub(crate) fn deduce(
    names: &[String],
    parameters: &[ComputedType],
    arguments: &[Known<ComputedType>],
) -> Option<Vec<ComputedType>> {
    deduce_seeded(names, parameters, arguments, &[], HashMap::new())
}

/// **The template arguments a call fixes, given what the call wrote** — [`deduce`] with the explicit `<…>` list already
/// bound.
///
/// The explicit list is the half a call states outright: in `std::make_unique<Resource>(1)` the `_Tp` in
/// `__unique_ptr_t<_Tp>` is `Resource` before any argument is looked at, and what is left to deduce is the pack. Read
/// as an argument-only question, every parameter of that candidate stayed unbound — `_Tp` because nothing wrote it,
/// `_Args` because the pack's element is not a parameter the old loop could split — the substitution was refused, and
/// the candidate ranked `Unranked`. That is what made `make_unique` ambiguous between its three visible overloads and
/// left `auto unique = std::make_unique<Resource>(1);` with no type.
///
/// A name the call wrote but the declaration does not have is ignored: the two are paired by position, and a longer
/// written list is a call this module cannot read rather than a deduction to guess at.
pub(crate) fn deduce_with_written(
    names: &[String],
    parameters: &[ComputedType],
    arguments: &[Known<ComputedType>],
    written: &[ComputedType],
) -> Option<Vec<ComputedType>> {
    let mut bound: HashMap<String, ComputedType> = HashMap::new();
    let mut fixed: Vec<String> = Vec::new();
    for (name, value) in names.iter().zip(written) {
        bound.insert(name.clone(), value.clone());
        fixed.push(name.clone());
    }
    deduce_seeded(names, parameters, arguments, &fixed, bound)
}

/// **A declaration's parameter type with a deduction applied** — the substitution step after [`deduce`], structural.
///
/// `deduced` is in `names` order, which is what [`deduce`] answers with, so the pairing is positional and no text is
/// involved: [`ComputedType::substituted`] replaces each [`ComputedType::TemplateParameter`] by the type the call
/// fixed for it.
pub(crate) fn substituted(
    type_of: &ComputedType,
    names: &[String],
    deduced: &[ComputedType],
) -> ComputedType {
    let bindings: Vec<(smol_str::SmolStr, ComputedType)> = names
        .iter()
        .cloned()
        .map(smol_str::SmolStr::from)
        .zip(deduced.iter().cloned())
        .collect();
    type_of.substituted(&bindings)
}

/// The deduction itself, with a set of names already fixed.
fn deduce_seeded(
    names: &[String],
    parameters: &[ComputedType],
    arguments: &[Known<ComputedType>],
    // **The names the call wrote**, which are fixed rather than deduced: `f<long>(1)` states `T`, and the argument's
    // `int` converts to it instead of disagreeing with it. They are a list of their own rather than "whatever is already
    // bound", because a name bound by an *earlier argument* must still agree with the next one.
    fixed: &[String],
    mut bound: HashMap<String, ComputedType>,
) -> Option<Vec<ComputedType>> {
    let is_fixed = |name: &str| fixed.iter().any(|written| written == name);
    if names.is_empty() {
        return None;
    }

    for (parameter, argument) in parameters.iter().zip(arguments) {
        let Known::Yes(argument) = argument else {
            // Nothing is known about this argument, so this parameter cannot bind anything. A later parameter may still
            // bind it — `f(T, const T&)` called with an unknown and an `int` is a deduction this can make.
            continue;
        };

        let parameter = the_shape_of(parameter);
        let argument = the_shape_of(argument);

        // **A reference and a cv-qualifier are not part of the deduced shape**, which is why both sides are peeled
        // first: `const T&` against a `std::string` argument is the question `T` against `std::string`.
        match bind_inside(&mut bound, parameter, argument, names, &is_fixed) {
            Some(_) => {}
            // A parameter that names no template parameter in a way this can split binds nothing.
            None => return None,
        }
    }

    // Every declared parameter must have a value: a substitution missing one is not an instantiation.
    let mut deduced = Vec::with_capacity(names.len());
    for name in names {
        deduced.push(bound.get(name.as_str())?.clone());
    }
    Some(deduced)
}

/// **Bind whatever template parameters `parameter` names, matching its shape against `argument`.**
///
/// `Some(true)` when something was bound (or was already fixed), `Some(false)` when this parameter mentions no template
/// parameter, and `None` when a name was bound twice with two different meanings — `f(T, T)` called with `int` and
/// `long` does not compile, and the analysis should not pretend it does.
fn bind_inside(
    bound: &mut HashMap<String, ComputedType>,
    parameter: &ComputedType,
    argument: &ComputedType,
    names: &[String],
    is_fixed: &dyn Fn(&str) -> bool,
) -> Option<bool> {
    // **The parameter is exactly a template parameter.** The whole of the commonest case.
    if let ComputedType::TemplateParameter(name) = parameter
        && names.iter().any(|known| known == name.as_str())
    {
        if is_fixed(name) {
            return Some(true);
        }
        return bind(bound, name, argument).then_some(true);
    }

    // **C's record tag is not part of a deduced shape** — [`the_shape_of`] peels a whole argument, and this covers
    // the interior of `Pointer { ElaboratedRecord }`: `struct T *` against an `int *` is the question `T` against
    // `int`, exactly as it was when the reader dropped the keyword.
    if let ComputedType::ElaboratedRecord { of, .. } = parameter {
        return bind_inside(bound, of, argument, names, is_fixed);
    }
    if let ComputedType::ElaboratedRecord { of, .. } = argument {
        return bind_inside(bound, parameter, of, names, is_fixed);
    }

    match (parameter, argument) {
        // **A bare name has no arguments to pair**, so it is not a shape this can bind inside; two of them are the
        // same question rather than a deduction.
        (ComputedType::Named(_), ComputedType::Named(_)) => Some(false),
        // A name is not a shape: two different class templates are not unified, and the arguments are paired
        // positionally only when the names agree.
        (ComputedType::Generic(written), ComputedType::Generic(found)) => {
            if written.name != found.name || written.arguments.len() != found.arguments.len() {
                Some(false)
            } else {
                let mut any = false;
                for (parameter, argument) in written.arguments.iter().zip(found.arguments.iter()) {
                    any |= bind_inside(bound, parameter, argument, names, is_fixed)?;
                }
                Some(any)
            }
        }
        (ComputedType::Pointer(written), ComputedType::Pointer(found)) => {
            bind_inside(bound, written, found, names, is_fixed)
        }
        (
            ComputedType::Reference {
                to: written,
                rvalue: written_rvalue,
            },
            ComputedType::Reference {
                to: found,
                rvalue: found_rvalue,
            },
        ) if written_rvalue == found_rvalue => bind_inside(bound, written, found, names, is_fixed),
        (
            ComputedType::Array {
                of: written,
                extent: written_extent,
            },
            ComputedType::Array {
                of: found,
                extent: found_extent,
            },
        ) if written_extent == found_extent => bind_inside(bound, written, found, names, is_fixed),
        (ComputedType::Pack(written), ComputedType::Pack(found)) => {
            bind_inside(bound, written, found, names, is_fixed)
        }
        (
            ComputedType::Qualified(written),
            ComputedType::Qualified(found),
        ) if written.is_const == found.is_const && written.is_volatile == found.is_volatile => {
            bind_inside(bound, &written.of, &found.of, names, is_fixed)
        }
        (
            ComputedType::Function(written),
            ComputedType::Function(found),
        ) if written.parameters.len() == found.parameters.len() => {
            let mut any = bind_inside(bound, &written.returns, &found.returns, names, is_fixed)?;
            for (parameter, argument) in written.parameters.iter().zip(found.parameters.iter()) {
                any |= bind_inside(bound, parameter, argument, names, is_fixed)?;
            }
            Some(any)
        }
        // Everything else mentions no template parameter this can split, or has a shape the argument does not. Either
        // way nothing is bound, and the caller's own arity of answers is unchanged: a name left unbound is a refusal.
        _ => Some(false),
    }
}

/// Bind one name, and refuse a second deduction that disagrees — `f(T, T)` called with `int` and `long` does not
/// compile, and the analysis should not pretend it does.
fn bind(bound: &mut HashMap<String, ComputedType>, name: &str, argument: &ComputedType) -> bool {
    match bound.get(name) {
        Some(known) => known == argument,
        None => {
            bound.insert(name.to_string(), argument.clone());
            true
        }
    }
}

/// A type without the reference and cv-qualifiers a call does not choose on — the same normalisation the resolver
/// ranks with, kept here so that a deduction and a rank agree about what two types are. C's record tag is peeled
/// too: `struct point` and `point` are one type to the language, and the tag is `sema::convert`'s evidence rather
/// than a shape a deduction binds against.
fn the_shape_of(type_of: &ComputedType) -> &ComputedType {
    let mut shape = type_of;
    loop {
        shape = match shape {
            ComputedType::Reference { to, .. } => to,
            ComputedType::Qualified(qualified) if qualified.is_const || qualified.is_volatile => {
                &qualified.of
            }
            ComputedType::ElaboratedRecord { of, .. } => of,
            other => return other,
        };
    }
}

/// **The template parameters a declaration owns**, read from the text before it.
///
/// A heuristic, and stated as one — the same one `signature.rs` grew for the same reason:
/// `DeclFact` has no template header, so the nearest `template` before the declaration's name is
/// the only evidence there is. The answer is **names**, not types: it is the key set the structured deduction above
/// binds, and it travels with a declaration rather than with a type.
pub fn template_parameters_before(source: &str, name_offset: usize) -> Vec<String> {
    let before = &source[..name_offset.min(source.len())];
    let Some(at) = before.rfind("template") else {
        return Vec::new();
    };
    let header = &before[at..];
    let Some(open) = header.find('<') else {
        return Vec::new();
    };
    let Some(close) = header[open..].find('>') else {
        return Vec::new();
    };
    if header[open + close..].contains(';') {
        return Vec::new();
    }
    let inside = &header[open + 1..open + close];

    let mut names = Vec::new();
    let mut depth = 0i32;
    let mut part = String::new();
    for character in inside.chars() {
        match character {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                if let Some(name) = the_name_in(&part) {
                    names.push(name);
                }
                part.clear();
                continue;
            }
            _ => {}
        }
        part.push(character);
    }
    if let Some(name) = the_name_in(&part) {
        names.push(name);
    }
    names
}

/// The last identifier of one `template` parameter, which is its name: `typename T` → `T`, `int N` → `N`.
fn the_name_in(parameter: &str) -> Option<String> {
    let without_default = parameter.split('=').next().unwrap_or(parameter);
    let identifier = without_default
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .rfind(|word| !word.is_empty())?;
    Some(identifier.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sema;

    /// The tests' own notation for a type — a product path never parses a spelling, but a fixture says `int` more
    /// readably than a constructor tree would. The declaration's template parameter names are applied, because that is
    /// what the fact builder does before a type reaches a deduction.
    fn a_type(spelling: &str) -> ComputedType {
        let parsed = sema::types::parse_type_spelling(spelling);
        let parsed =
            sema::types::with_template_parameters(parsed, &["T", "U", "N", "_Tp", "_Args"]);
        ComputedType::from(&parsed)
    }

    fn yes(spelling: &str) -> Known<ComputedType> {
        Known::Yes(a_type(spelling))
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    fn parameters(values: &[&str]) -> Vec<ComputedType> {
        values.iter().map(|value| a_type(value)).collect()
    }

    #[test]
    fn the_parameter_that_is_just_the_parameter_is_the_commonest_case() {
        assert_eq!(
            deduce(&names(&["T"]), &parameters(&["T"]), &[yes("int")]),
            Some(vec![a_type("int")])
        );
    }

    #[test]
    fn a_reference_and_a_cv_qualifier_are_the_same_type_seen_two_ways() {
        assert_eq!(
            deduce(
                &names(&["T"]),
                &parameters(&["const T&"]),
                &[yes("std::string")]
            ),
            Some(vec![a_type("std::string")])
        );
    }

    #[test]
    fn a_shape_is_carried_by_the_argument_and_the_name_is_what_is_inside_it() {
        assert_eq!(
            deduce(&names(&["T"]), &parameters(&["T*"]), &[yes("int*")]),
            Some(vec![a_type("int")])
        );
    }

    #[test]
    fn a_name_deduced_twice_has_to_agree() {
        assert_eq!(
            deduce(
                &names(&["T"]),
                &parameters(&["T", "T"]),
                &[yes("int"), yes("int")]
            ),
            Some(vec![a_type("int")]),
            "two deductions that agree are one deduction"
        );
        assert_eq!(
            deduce(
                &names(&["T"]),
                &parameters(&["T", "T"]),
                &[yes("int"), yes("long")]
            ),
            None,
            "and two that disagree do not compile, so this analysis should not pretend they do"
        );
    }

    #[test]
    fn an_argument_nothing_is_known_about_binds_nothing_and_a_later_one_can_still_bind_it() {
        assert_eq!(
            deduce(
                &names(&["T"]),
                &parameters(&["T", "const T&"]),
                &[
                    Known::Unknown(sema::symbol::UnknownReason::DependentName),
                    yes("int")
                ],
            ),
            Some(vec![a_type("int")]),
            "the second parameter still fixes T"
        );
    }

    #[test]
    fn a_name_that_stays_unbound_is_a_refusal_and_not_a_guess() {
        assert_eq!(
            deduce(&names(&["T"]), &parameters(&["T*"]), &[yes("int")]),
            None,
            "`int` is not a `T*`"
        );
        assert_eq!(
            deduce(&names(&["T"]), &parameters(&["int"]), &[yes("int")]),
            None,
            "a parameter that names no template parameter deduces nothing"
        );
    }

    #[test]
    fn a_single_level_template_id_is_deduced_by_what_surrounds_the_name() {
        // The structural walk pairs a class template's arguments positionally, so a one-level template-id is a shape
        // like any other: `vector<T>` against `vector<int>` binds `T` to `int`. The first version of this test
        // asserted a refusal here, which was wrong about what this can do.
        assert_eq!(
            deduce(
                &names(&["T"]),
                &parameters(&["std::vector<T>"]),
                &[yes("std::vector<int>")]
            ),
            Some(vec![a_type("int")])
        );
    }

    /// **The explicit `<…>` list is a deduction, not a decoration.** `std::make_unique<Resource>(1)` states `_Tp` and
    /// leaves the pack; without the seed every name stayed unbound, the substitution was refused, and the candidate
    /// ranked `Unranked` — which made the three visible `make_unique` overloads tie.
    #[test]
    fn a_written_template_argument_is_bound_before_the_arguments_are_read() {
        assert_eq!(
            deduce_with_written(
                &names(&["_Tp", "_Args"]),
                &parameters(&["_Args&&"]),
                &[yes("int")],
                &[a_type("Resource")],
            ),
            Some(vec![a_type("Resource"), a_type("int")]),
            "`_Tp` comes from the call's own `<Resource>`; `_Args` from the argument"
        );

        // A written name the declaration does not have is ignored rather than guessed at.
        assert_eq!(
            deduce_with_written(
                &names(&["T"]),
                &parameters(&["T"]),
                &[yes("int")],
                &[a_type("long"), a_type("extra")],
            ),
            Some(vec![a_type("long")]),
            "the first written argument is the first template parameter's"
        );
    }

    #[test]
    fn a_shape_the_argument_does_not_have_is_refused_rather_than_approximated() {
        assert_eq!(
            deduce(
                &names(&["T"]),
                &parameters(&["std::vector<T>"]),
                &[yes("std::map<int, int>")]
            ),
            None,
            "`std::map<int, int>` does not name `std::vector`, so nothing binds and the answer is no"
        );
    }
}

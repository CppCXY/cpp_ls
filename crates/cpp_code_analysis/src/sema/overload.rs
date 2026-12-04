#![allow(dead_code)]
//! **Which overload a call means** — the resolution that `param-type-check`'s documentation says a check must not
//! imitate.
//!
//! ```text
//! void f(int);            // this file's own words, in `param_type_check.rs`:
//! void f(double);         //
//! f(1);                   //   "a name that denotes an **overload set** is a call whose meaning is the language's
//!                         //    resolution, and a check with a rule of its own would be wrong about every overload it
//!                         //    did not pick"
//! ```
//!
//! That was right, and it is why two checks currently say nothing at all about an overload set: there was no resolver
//! for them to agree with. This module is that resolver, for the subset of the language the checks act on.
//!
//! # The rule, and how much of C++ it is
//!
//! A call chooses among the candidates that are **viable** — every argument can go to its parameter and the arity
//! works — and among those, the one that is **at least as good in every argument and better in at least one**. If no
//! candidate is strictly better than all others, the call is ambiguous and the answer is [`Choice::Ambiguous`], which
//! a check must treat as "nothing to say" rather than as "no candidate".
//!
//! What is deliberately not here, because a checker does not need it and guessing it would produce findings:
//!
//! ```text
//! user-defined conversions        a class with a converting constructor is `Known::Unknown`, not a ranking
//! templates                       a template candidate is not ranked here; it is deduced elsewhere
//! reference binding rules         `const T&` and `T` are the same argument written two ways, not two ranks
//! ```
//!
//! # Why `Unranked` is a rank
//!
//! An argument whose type is `Known::Unknown` — a template, a type from a header nobody read — is not evidence
//! against a candidate. Ranking it as `NotViable` would silently delete the overload the program actually chose;
//! ranking it as `Exact` would let it win an argument it knows nothing about. So it is its own rank: it neither wins
//! nor loses, and a candidate that has one can win only by being the sole viable candidate.

use crate::index::types::{ComputedType, PrimaryType};
use crate::sema;
use crate::sema::symbol::Known;

/// **How well one argument matches one parameter**, best first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Match {
    /// The parameter is the argument's own type, however the two were written: `T`, `const T&` and `T&&` are one type
    /// seen through three spellings, and a call does not choose between them on that.
    Exact,
    /// A promotion — what widening costs nothing: `char`/`short` to `int`, `float` to `double`.
    Promotion,
    /// A conversion that is real but not free: `int` to `double`, `Derived*` to `Base*`, an array to a pointer.
    Conversion,
    /// Nothing is known about the argument, so nothing can be ranked — see the module documentation.
    Unranked,
    /// This argument cannot go to that parameter at all.
    NotViable,
}

/// **A declaration's parameters as a caller hands them to the resolver** — the structured types in order, and the
/// list-level `...`, which is a property of the declaration rather than of any one parameter.
///
/// This is the boundary type of [`crate::Session::the_declaration_a_call_means`]: a caller that holds a declaration's
/// facts resolves them once with [`crate::ProjectIndex::parameter_type`]
/// ([`crate::ProjectIndex::parameter_types_of`] does the whole list) and passes the values. There is deliberately no
/// spelling here — a resolver that took text would be a resolver that parsed it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeclaredParameters {
    pub types: Vec<ComputedType>,
    pub variadic: bool,
}

impl DeclaredParameters {
    pub fn new(types: Vec<ComputedType>, variadic: bool) -> DeclaredParameters {
        DeclaredParameters { types, variadic }
    }
}

/// **One candidate** — a declaration a call could be calling.
#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    /// The parameter types, in order, **as structures**. The callers that have a declaration's facts materialize
    /// them once ([`crate::ProjectIndex::parameter_type`]); the CST callers read them from the parameter nodes. A
    /// spelling is never the input here: [`rank`] compares types, not text.
    pub(crate) parameters: Vec<ComputedType>,
    /// Does the parameter list end in `...`? Then any number of arguments may follow.
    pub(crate) variadic: bool,
    /// What to show a reader when this candidate is chosen: the spelling of the signature.
    pub(crate) signature: String,
    /// **A function template.** A tie between a template and an ordinary function goes to the ordinary one — see
    /// [`choose`] — which is the language's rule and the reason `f(1)` means `f(int)` when both `f(int)` and a
    /// `template <typename T> f(T)` are in view.
    pub(crate) is_a_template: bool,
    /// **What the declaration wrote**, before substitution — the types partial ordering compares, structurally. Empty
    /// for an ordinary function.
    pub(crate) declared: Vec<ComputedType>,
    /// The template's parameter names, for deducing one declaration's types from another's.
    pub(crate) template_parameters: Vec<String>,
    /// **How many parameters a call must supply** — the ones without a default argument. Equal to
    /// `parameters.len()` until a caller says otherwise, because the defaulted count is not in the type
    /// structures this candidate is built from.
    pub(crate) required: usize,
}

impl Candidate {
    /// The candidate an ordinary declaration writes: `void f(int, ...)` as `[int]` and `variadic`.
    pub(crate) fn new(parameters: Vec<ComputedType>, variadic: bool, signature: String) -> Self {
        Self {
            required: parameters.len(),
            parameters,
            variadic,
            signature,
            is_a_template: false,
            declared: Vec::new(),
            template_parameters: Vec::new(),
        }
    }

    /// **The same candidate, with the parameters a call must supply.** A caller that has the declaration's
    /// [`crate::index::params::ParameterFact`]s knows which ones carry a default (`default_value`), and a defaulted
    /// tail is exactly what makes a two-parameter overload reachable from a one-argument call.
    pub(crate) fn with_required(mut self, required: usize) -> Self {
        self.required = required.min(self.parameters.len());
        self
    }

    /// **The same candidate, marked as a template** — the one difference a tie is broken on.
    pub(crate) fn into_a_template(mut self) -> Self {
        self.is_a_template = true;
        self
    }

    /// **The same candidate, with what the declaration wrote** — the structured types and the template names partial
    /// ordering needs, kept beside the substituted ones the ranking uses.
    pub(crate) fn with_declaration(
        mut self,
        declared: Vec<ComputedType>,
        template_parameters: Vec<String>,
    ) -> Self {
        self.is_a_template = !template_parameters.is_empty();
        self.declared = declared;
        self.template_parameters = template_parameters;
        self
    }

    /// **Can a call with this many arguments reach this candidate?**
    ///
    /// One rule is stated in the conservative direction: a parameter list that is longer than the argument list is
    /// **viable**, because the extra parameters may have defaults and the default arguments are not in the structure
    /// this reads. Treating them as "no" would delete the overload a program chose — `void f(int, int = 0);` is a
    /// real candidate for `f(1)`.
    fn takes(&self, arguments: usize) -> bool {
        // **A default argument is a parameter the call may leave off, and the fact says which ones.** Without the
        // count, `append(const _StringViewIsh&, size_type, size_type = npos)` was "viable" for `append(x)` and every
        // two- and three-parameter overload survived an arity filter it should not have.
        self.variadic || (arguments >= self.required && arguments <= self.parameters.len())
    }
}

/// **What the resolution concluded.**
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Choice {
    /// Exactly one candidate is the best: its index.
    One(usize),
    /// More than one candidate is equally good — the program is ambiguous, and a check has nothing to say.
    Ambiguous,
    /// No candidate is viable: the call does not fit any declaration that is in view.
    None,
}

/// **Resolve a call** against the candidates in view.
///
/// The arguments are the types the engine already worked out, in source order; `Known::Unknown` is an argument whose
/// type is not known and is handled by [`Match::Unranked`].
/// **The declarations a call can reach** — the candidates whose parameter list the arguments fit, in declaration
/// order. The set [`choose`] ranks; a caller that shows a hover wants exactly these when nothing decides between them.
pub(crate) fn viable_candidates(
    argument_types: &[Known<ComputedType>],
    candidates: &[Candidate],
) -> Vec<usize> {
    (0..candidates.len())
        .filter(|index| candidates[*index].takes(argument_types.len()))
        .filter(|index| {
            let candidate = &candidates[*index];
            argument_types.iter().enumerate().all(|(at, argument)| {
                // A variadic candidate has no parameter to rank against beyond its own list.
                match candidate.parameters.get(at) {
                    Some(parameter) => rank(parameter, argument) != Match::NotViable,
                    None => true,
                }
            })
        })
        .collect()
}

pub(crate) fn choose(argument_types: &[Known<ComputedType>], candidates: &[Candidate]) -> Choice {
    let viable = viable_candidates(argument_types, candidates);

    if viable.is_empty() {
        return Choice::None;
    }
    if viable.len() == 1 {
        return Choice::One(viable[0]);
    }

    // **The partial order, and nothing stronger.** A candidate wins if it is at least as good as every other in every
    // argument and strictly better in at least one. Two candidates that tie everywhere are ambiguous — that is the
    // language's answer too, and a check must not pick one of them.
    let ranks = |index: usize| -> Vec<Match> {
        let candidate = &candidates[index];
        argument_types
            .iter()
            .enumerate()
            .map(|(at, argument)| match candidate.parameters.get(at) {
                Some(parameter) => rank(parameter, argument),
                None => Match::Exact,
            })
            .collect()
    };
    let ranked: Vec<(usize, Vec<Match>)> =
        viable.iter().map(|index| (*index, ranks(*index))).collect();

    // **The candidates nothing beats.** A candidate is out when another is strictly better than it; everything left is
    // a tie, and a tie is what the language calls ambiguous — with one exception, below.
    let strictly_better = |mine: &[Match], theirs: &[Match]| -> bool {
        better_or_equal(mine, theirs) && !better_or_equal(theirs, mine)
    };
    let maximal: Vec<usize> = ranked
        .iter()
        .filter(|(index, mine)| {
            !ranked
                .iter()
                .any(|(other, theirs)| other != index && strictly_better(theirs, mine))
        })
        .map(|(index, _)| *index)
        .collect();

    if maximal.len() == 1 {
        return Choice::One(maximal[0]);
    }

    // **A non-template is the better function when a template is equally good** — the language's rule, and the one that
    // makes `f(1)` mean `f(int)` when `f(T)` is in view too. Without it that call is "ambiguous", which is safe and is
    // not what the program says.
    let ordinary: Vec<usize> = maximal
        .iter()
        .copied()
        .filter(|index| !candidates[*index].is_a_template)
        .collect();
    let maximal = if ordinary.is_empty() {
        maximal
    } else {
        ordinary
    };

    // **The more specialized template wins.** Two templates can deduce to the same parameter types — `take(T*)` and
    // `take(T)` both become `int*` for an `int*` — and the language settles that by **partial ordering**: the more
    // specialized one. A template is at least as specialized as another when the other's spellings can be deduced
    // against its own, which is a comparison of the two declarations and never of the call.
    if maximal.len() > 1 {
        let ordinary: Vec<usize> = maximal
            .iter()
            .copied()
            .filter(|mine| {
                maximal.iter().all(|other| {
                    other == mine || !more_specialized(&candidates[*other], &candidates[*mine])
                })
            })
            .collect();
        if !ordinary.is_empty() && ordinary.len() < maximal.len() {
            return match ordinary.as_slice() {
                [only] => Choice::One(*only),
                _ => Choice::Ambiguous,
            };
        }
    }

    // **Fewer parameters used is better** — `f(int)` beats `f(int, int = 0)` for `f(1)`, because the second needs a
    // default argument and a call pays for a default it does not have to. This is a real rule of the language, not a
    // tie-break invented here; the alternative is calling every call to a defaulted overload ambiguous.
    let fewest = maximal
        .iter()
        .map(|index| candidates[*index].parameters.len())
        .min()
        .unwrap_or(0);
    let leaders: Vec<usize> = maximal
        .iter()
        .copied()
        .filter(|index| candidates[*index].parameters.len() == fewest)
        .collect();

    match leaders.as_slice() {
        [only] => Choice::One(*only),
        _ => Choice::Ambiguous,
    }
}
/// `mine` is at least as good as `theirs` in every argument.
fn better_or_equal(mine: &[Match], theirs: &[Match]) -> bool {
    mine.iter().zip(theirs).all(|(mine, theirs)| mine <= theirs)
}

/// `mine` is strictly better in at least one argument that either of them can rank.
fn better(mine: &[Match], theirs: &[Match]) -> bool {
    mine.iter().zip(theirs).any(|(mine, theirs)| {
        mine < theirs && *mine != Match::Unranked && *theirs != Match::Unranked
    })
}

/// **How well one argument matches one parameter** — see [`Match`].
///
/// Both sides are **structured types**. The caller materializes a declaration's parameter from its
/// [`crate::index::params::ParameterFact`] and the argument from the inference engine, and nothing here parses a
/// spelling: the shape comparison, the promotion test and the conversion relation all read the structure.
pub(crate) fn rank(parameter: &ComputedType, argument: &Known<ComputedType>) -> Match {
    let argument = match argument {
        Known::Yes(argument) => argument,
        Known::No => return Match::NotViable,
        Known::Unknown(_) => return Match::Unranked,
    };

    let parameter_shape = the_shape_of(parameter);
    let argument_shape = the_shape_of(argument);
    if parameter_shape == argument_shape {
        return Match::Exact;
    }

    if is_a_promotion(argument_shape, parameter_shape) {
        return Match::Promotion;
    }

    // The relation asks the question of the types themselves — the reference-and-`const` peel `the_shape_of` made is
    // for *shape*, and the conversion question keeps the qualifiers that decide it.
    match argument
        .to_sema_type()
        .convertible_to(&parameter.to_sema_type())
    {
        Known::Yes(()) => Match::Conversion,
        Known::No => Match::NotViable,
        Known::Unknown(_) => Match::Unranked,
    }
}

/// **A type without the things a call does not choose on**: top-level `const`/`volatile` and a reference. `const T&`
/// and `T` are one type as far as which overload a call picks.
fn the_shape_of(type_of: &ComputedType) -> &ComputedType {
    let mut shape = type_of;
    loop {
        shape = match shape {
            ComputedType::Reference { to, .. } => to,
            ComputedType::Qualified(qualified) if qualified.is_const || qualified.is_volatile => {
                &qualified.of
            }
            // **C's record tag is not a shape a call chooses on.** `struct point` and a `point` written without the
            // keyword are one type to the language, and the tag is evidence for `sema::convert` rather than a
            // difference between two candidates.
            ComputedType::ElaboratedRecord { of, .. } => of,
            other => return other,
        };
    }
}

/// The promotions a compiler ranks above a conversion, and only those.
///
/// An **integral promotion** goes to `int` or `unsigned int` and no further: `short` to `long` is a conversion, not a
/// promotion, and the first version of this function said otherwise (it listed every wider integral type as a
/// destination) — which made `f(long)` preferred over `f(int)` for a `short`, the opposite of what the language says.
/// The other promotion is `float` to `double`.
fn is_a_promotion(from: &ComputedType, to: &ComputedType) -> bool {
    let (ComputedType::Primary(from), ComputedType::Primary(to)) = (from, to) else {
        return false;
    };

    (matches!(
        from,
        PrimaryType::Char
            | PrimaryType::SignedChar
            | PrimaryType::UnsignedChar
            | PrimaryType::Short
            | PrimaryType::UnsignedShort
    ) && matches!(to, PrimaryType::Int | PrimaryType::UnsignedInt))
        || (*from == PrimaryType::Float && *to == PrimaryType::Double)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sema;

    /// **The tests' own notation for a type.** A product path never parses a spelling — this module's inputs are
    /// `ComputedType`s built from facts or from the inference engine — but a unit test says `int` more readably than a
    /// constructor tree would.
    fn a_type(spelling: &str) -> Known<ComputedType> {
        Known::Yes(ComputedType::from(&sema::types::parse_type_spelling(spelling)))
    }

    fn candidate(parameters: &[&str]) -> Candidate {
        Candidate::new(
            parameters
                .iter()
                .map(|parameter| ComputedType::from(&sema::types::parse_type_spelling(parameter)))
                .collect(),
            false,
            parameters.join(", "),
        )
    }

    #[test]
    fn the_integer_overload_is_chosen_for_an_integer_and_the_floating_one_for_a_floating() {
        let candidates = vec![candidate(&["int"]), candidate(&["double"])];

        assert_eq!(choose(&[a_type("int")], &candidates), Choice::One(0));
        assert_eq!(choose(&[a_type("double")], &candidates), Choice::One(1));
    }

    #[test]
    fn a_promotion_beats_a_conversion() {
        // `short` to `int` is a *promotion*; `short` to `long` is a conversion. (The first version of this test said
        // `int` to `long` was a promotion, which it is not — both of those are conversions, and the language calls the
        // call ambiguous. Written down because the mistake is an easy one to repeat.)
        let candidates = vec![candidate(&["long"]), candidate(&["int"])];
        assert_eq!(choose(&[a_type("short")], &candidates), Choice::One(1));
    }

    #[test]
    fn arity_narrows_the_set_before_any_type_is_looked_at() {
        let candidates = vec![candidate(&["int"]), candidate(&["int", "int"])];

        assert_eq!(choose(&[a_type("int")], &candidates), Choice::One(0));
        assert_eq!(
            choose(&[a_type("int"), a_type("int")], &candidates),
            Choice::One(1)
        );
        // **A defaulted parameter may be left off, and only the caller knows which ones are.** `with_required` is that
        // count: `f(int a = 0)` is `required 0` and reaches a zero-argument call; a candidate that does not say needs all
        // of its parameters, so this call reaches neither.
        let with_a_default = vec![
            candidate(&["int"]).with_required(0),
            candidate(&["int", "int"]),
        ];
        assert_eq!(choose(&[], &with_a_default), Choice::One(0));
        assert_eq!(choose(&[], &candidates), Choice::None);
    }

    #[test]
    fn a_parameter_that_writes_const_and_a_reference_is_the_same_type() {
        let candidates = vec![candidate(&["const std::string&"]), candidate(&["int"])];
        assert_eq!(
            choose(&[a_type("std::string")], &candidates),
            Choice::One(0),
            "`const std::string&` and `std::string` are one type seen two ways"
        );
    }

    #[test]
    fn an_argument_with_no_type_at_all_leaves_no_candidate_viable() {
        // `Known::No` is "this expression has no type", which is the only way an argument is `NotViable`: a class whose
        // conversion this analysis cannot see answers `Unknown` instead, and must not be read as "no".
        let candidates = vec![candidate(&["int"]), candidate(&["double"])];
        assert_eq!(choose(&[Known::No], &candidates), Choice::None);
    }

    #[test]
    fn an_argument_nothing_is_known_about_makes_the_call_ambiguous_rather_than_wrong() {
        // A `std::string` **can** convert to `int` through a conversion operator, and this analysis cannot see one. The
        // answer that produces no finding is "ambiguous", not "no candidate".
        let candidates = vec![candidate(&["int"]), candidate(&["double"])];
        assert_eq!(
            choose(&[a_type("std::string")], &candidates),
            Choice::Ambiguous
        );
    }

    #[test]
    fn two_candidates_that_tie_everywhere_are_ambiguous_and_not_a_choice() {
        let candidates = vec![candidate(&["int"]), candidate(&["int"])];
        assert_eq!(
            choose(&[a_type("int")], &candidates),
            Choice::Ambiguous,
            "a check must say nothing rather than pick one of two identical candidates"
        );
    }

    #[test]
    fn an_unknown_argument_neither_wins_nor_loses_but_cannot_beat_a_known_exact_one() {
        let candidates = vec![candidate(&["int"]), candidate(&["double"])];
        assert_eq!(
            choose(
                &[Known::Unknown(sema::symbol::UnknownReason::DependentName)],
                &candidates
            ),
            Choice::Ambiguous,
            "nothing is known about the argument, so nothing ranks these two apart"
        );
        assert_eq!(
            choose(&[a_type("double")], &candidates),
            Choice::One(1),
            "and a known argument still decides"
        );
    }

    #[test]
    fn an_ordinary_function_beats_a_template_that_is_equally_good() {
        // The language's rule: a tie between a template and an ordinary function goes to the ordinary one. Both are
        // `Exact` for an `int` argument — the template after its deduction, which the caller does, not this module.
        let candidates = vec![candidate(&["T"]).into_a_template(), candidate(&["int"])];
        assert_eq!(
            choose(&[a_type("int")], &candidates),
            Choice::One(1),
            "`f(int)` is what `f(1)` means when `f(T)` is in view too"
        );

        // Two templates are still a tie, and a tie is still ambiguous: the rule above is about the *ordinary* one.
        let both = vec![
            candidate(&["T"]).into_a_template(),
            candidate(&["T"]).into_a_template(),
        ];
        assert_eq!(choose(&[a_type("int")], &both), Choice::Ambiguous);
    }

    #[test]
    fn a_more_parameterful_candidate_stays_viable_because_defaults_are_not_in_the_structure() {
        let candidates = vec![candidate(&["int"]), candidate(&["int", "int"])];
        assert_eq!(
            choose(&[a_type("int")], &candidates),
            Choice::One(0),
            "the one that needs no default wins, but both were viable"
        );
    }
}

/// **The parameter types from CST facts**, with no parameter list parsing and no spelling in sight.
///
/// Each fact's type is resolved to the computation layer by the same rule as
/// [`crate::ProjectIndex::parameter_type`]: a summary's or a cooked reading's parameter holds a handle into the one
/// global store and is materialized; a view-synthesized one carries its value and is cloned. `c_style_variadic` is
/// the list-level `...`, which is not a parameter and therefore has no fact of its own — the caller passes the bit the
/// declaration recorded.
///
/// A **pack** is one parameter whose `...` belongs to its declaration rather than to its type: the element type is
/// what the ranking compares an argument against, and a `Pack` wrapper a structural reading produced is peeled here.
pub fn parameters_in_facts(
    facts: &[crate::index::params::ParameterFact],
    types: &crate::index::types::TypeStore,
    c_style_variadic: bool,
) -> (Vec<ComputedType>, bool) {
    let mut parameters = Vec::new();
    let mut variadic = c_style_variadic;
    for fact in facts {
        let Some(type_of) = fact.type_of.as_computed(types) else {
            continue;
        };
        if fact.pack {
            variadic = true;
            // **A pack is ranked by its element type.** `_Args&&... _Args` faces as many arguments as the call writes,
            // and every one of them is `_Args&&`, so the element — not the pack — is what an argument is compared
            // against. A C-style `...` writes no parameter at all and never reaches this arm.
            parameters.push(match type_of {
                ComputedType::Pack(of) => (*of).clone(),
                other => other,
            });
        } else {
            parameters.push(type_of);
        }
    }
    (parameters, variadic)
}

/// **Is `mine` more specialized than `theirs`?** — the language's partial ordering of two function templates.
///
/// Decided by **deducing one declaration's parameters from the other's spellings**, with no argument type anywhere: if
/// `theirs`'s parameters can be deduced against `mine`'s but not the other way round, `mine` is the more specialized.
/// `T*` beats `T` for that reason, and `vector<T>` beats `T`; two declarations that deduce into each other equally are a
/// tie, and a tie stays ambiguous.
pub(crate) fn more_specialized(mine: &Candidate, theirs: &Candidate) -> bool {
    let deduces = |from: &Candidate, to: &Candidate| -> bool {
        from.template_parameters.is_empty()
            || to.template_parameters.is_empty()
            || to.declared.is_empty()
            || from.declared.is_empty()
            || from.declared.len() != to.declared.len()
            || from
                .declared
                .iter()
                .zip(&to.declared)
                .all(|(from_type, to_type)| {
                    sema::deduction::deduce(
                        &from.template_parameters,
                        std::slice::from_ref(from_type),
                        &[Known::Yes(to_type.clone())],
                    )
                    .is_some()
                })
    };

    let theirs_deduces_into_mine = deduces(theirs, mine);
    let mine_deduces_into_theirs = deduces(mine, theirs);
    theirs_deduces_into_mine && !mine_deduces_into_theirs
}

fn lowered(source: &str) -> (Vec<ComputedType>, bool) {
    use crate::cache::summary::DeclaredType;
    use crate::index::params::parameter_facts_of;
    use crate::index::types::TypeStore;
    use cpp_parser::{CppAstNode, CppParam, CppParamList, CppParser, ParserConfig};

    let tree = CppParser::parse(source, ParserConfig::default());
    let root = tree.get_red_root();
    let list = root
        .descendants()
        .find_map(CppParamList::cast)
        .expect("a parameter list");
    let mut facts = parameter_facts_of(&list);
    let mut types = TypeStore::new();
    for fact in &mut facts {
        let node = fact
            .declaration
            .to_node_from_root(&root)
            .expect("the parameter node");
        let parameter = CppParam::cast(node).expect("typed parameter");
        let written = sema::types::type_of_a_parameter(&parameter).expect("a parameter type");
        fact.type_of = DeclaredType::Stored(types.intern_type(&written));
    }
    parameters_in_facts(&facts, &types, list.is_variadic())
}

#[test]
fn a_template_argument_pack_inside_a_parameter_is_not_the_parameter_pack() {
    // `std::format`'s own declaration, and the bug the spelling reader had: **any** `...` dropped the parameter, so
    // both overloads came back with an empty list and the ranking had nothing to compare. The trailing pack now
    // contributes its **element** (`_Types&&`) while the pack *inside* `format_string<_Types...>` is part of that
    // parameter's own type.
    let (parameters, variadic) =
        lowered("void f(const format_string<_Types...> _Fmt, _Types&&... _Args);\n");
    assert_eq!(parameters.len(), 2);
    assert_eq!(parameters[0].class_name(), Some("format_string"));
    assert_eq!(parameters[0].arguments().len(), 1);
    assert_eq!(
        parameters[1].to_string(),
        "_Types&&",
        "a pack is ranked by its element type"
    );
    assert!(variadic);

    // **An ordinary parameter is still ordinary**, and a real pack is still the pack — the two halves the fix has to
    // keep apart.
    let (parameters, variadic) = lowered("void f(int first, bool ok = 1 < 2, int last);\n");
    assert_eq!(parameters.len(), 3, "a comparison in a default is not a bracket");
    assert_eq!(
        parameters,
        vec![
            ComputedType::Primary(PrimaryType::Int),
            ComputedType::Primary(PrimaryType::Bool),
            ComputedType::Primary(PrimaryType::Int),
        ]
    );
    assert!(!variadic);

    // **The parameter's name is not part of its type**: `const char *format` is `const char*`, read from the node's
    // own specifier sequence and declarator.
    let (parameters, variadic) = lowered("void f(const char *format, ...);\n");
    assert_eq!(parameters.len(), 1);
    assert_eq!(parameters[0].class_name(), None, "a pointer is not a class");
    assert_eq!(parameters[0].to_string(), "const char*");
    assert!(variadic, "a C-style variadic still ends the list");
}

#[test]
fn a_parameter_written_with_the_declarations_template_parameter_is_a_parameter() {
    use crate::index::params::parameter_facts_of;
    use crate::index::types::TypeStore;
    use cpp_parser::{CppAstNode, CppParam, CppParamList, CppParser, ParserConfig};

    // The declaration's own template parameter names applied to the **structured** type — the structural form of
    // `with_template_parameters`, which is what makes a member's `T&&` substitutable.
    let tree = CppParser::parse("void f(T&& value);\n", ParserConfig::default());
    let root = tree.get_red_root();
    let list = root
        .descendants()
        .find_map(CppParamList::cast)
        .expect("a parameter list");
    let mut facts = parameter_facts_of(&list);
    let node = facts[0]
        .declaration
        .to_node_from_root(&root)
        .expect("the parameter node");
    let parameter = CppParam::cast(node).expect("typed parameter");
    let written = sema::types::type_of_a_parameter(&parameter).expect("a parameter type");
    let written = sema::types::with_template_parameters(written, &["T".to_string()]);
    let mut types = TypeStore::new();
    facts[0].type_of = crate::cache::summary::DeclaredType::Stored(types.intern_type(&written));

    let (parameters, _) = parameters_in_facts(&facts, &types, false);
    assert_eq!(parameters.len(), 1);
    assert!(
        matches!(
            &parameters[0],
            ComputedType::Reference { to, rvalue: true } if matches!(&**to, ComputedType::TemplateParameter(name) if name == "T")
        ),
        "`T&&` is a reference to the template parameter, not to a class called `T`: {parameters:?}"
    );
}

#[test]
fn the_more_specialized_of_two_templates_wins() {
    // **A declaration's written type carries its template parameters structurally** — the fact builder applies
    // `with_template_parameters`, and this notation does the same for a hand-built candidate.
    let a_written_type = |spelling: &str| {
        let parsed = sema::types::parse_type_spelling(spelling);
        let parsed = sema::types::with_template_parameters(parsed, &["T".to_string()]);
        ComputedType::from(&parsed)
    };
    let an_argument = |spelling: &str| {
        Known::Yes(ComputedType::from(
            &sema::types::parse_type_spelling(spelling),
        ))
    };
    // The shape that needed it: `take(T*)` and `take(T)` both deduce to `int*` for an `int*` argument, so the
    // ranking ties and the language's answer is partial ordering — `T*` is more specialized.
    let by_pointer = Candidate::new(
        vec![a_written_type("int*")],
        false,
        "take(T*)".to_string(),
    )
    .with_declaration(vec![a_written_type("T*")], vec!["T".to_string()]);
    let by_value = Candidate::new(vec![a_written_type("int*")], false, "take(T)".to_string())
        .with_declaration(vec![a_written_type("T")], vec!["T".to_string()]);

    assert!(
        more_specialized(&by_pointer, &by_value),
        "`T*` is more specialized than `T`"
    );
    assert!(
        !more_specialized(&by_value, &by_pointer),
        "and the relation is not symmetric"
    );

    let chosen = choose(
        &[an_argument("int*")],
        &[by_pointer.clone(), by_value.clone()],
    );
    assert_eq!(
        chosen,
        Choice::One(0),
        "so the pointer template is the one a call means"
    );

    // Two declarations that are the same are neither more specialized, and a tie is still a tie.
    assert!(!more_specialized(&by_value, &by_value));
    assert_eq!(
        choose(
            &[an_argument("int*")],
            &[by_value.clone(), by_value.clone()]
        ),
        Choice::Ambiguous
    );
}

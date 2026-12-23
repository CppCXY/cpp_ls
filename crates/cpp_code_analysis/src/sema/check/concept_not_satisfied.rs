//! **`concept-not-satisfied`** — an argument whose type does not satisfy the concept its parameter is constrained by.
//!
//! ```cpp
//! template <std::integral T>
//! T twice(T value);
//!
//! twice("text");      // `const char*` is not `std::integral`
//! ```
//!
//! # What this decides, and what it deliberately leaves alone
//!
//! Concept satisfaction in general is the language's most expensive question: a `requires`-expression can name any
//! expression, and deciding it means instantiating templates. What this check does is the part that is **decidable
//! from the type alone** and that a reader meets constantly — the standard library's *type* concepts, whose meaning
//! is a property of the type and nothing else:
//!
//! ```text
//!   std::integral, std::signed_integral, std::unsigned_integral    an integer builtin (not a pointer, not a class)
//!   std::floating_point                                            float, double, long double
//!   std::same_as<A, B>                                             the same type
//!   std::convertible_to<From, To>                                  convertible, through the crate's one answer
//! ```
//!
//! Everything else is **silence**: a user-written concept, a `requires` clause, a constraint this file cannot read, a
//! type the analysis cannot work out. That is not a gap to be apologised for but the rule every check here follows —
//! a finding is a claim, and a claim about a concept nobody evaluated would be a guess dressed as an error.
//!
//! # Where the constraint is read from
//!
//! From the declaration's **`template <…>` head**, in one of two places: this file's tree when the declaration is
//! here, and the **summary** when it is not — `DeclFact::constraint_facts` is the head's other half, stored beside the
//! parameter names for exactly this question. It is a [`ConstraintFact`](crate::ConstraintFact): the concept's name
//! and its arguments, lowered from the head's own `CppTemplateParam` nodes when the fact was built. An argument is a
//! [`ConstraintArgument`](crate::ConstraintArgument) — a type, or the written text of a value — and the concepts this
//! check decides ask about types, so a value argument leaves their question unanswered rather than answered with a
//! fake type. Nothing here splits a spelling or parses a type back out of one. The constrained index is then found by
//! matching the type parameter's name against the parameter list's spellings, so `T value` and `const T& value` are
//! both "the parameter `T` constrains".
//!
//! Two declarations of a name are an **overload set** and are skipped: which overload's constraint applies is
//! overload resolution, and a check that guessed would be reporting on a declaration the call may not use.

use super::callee_name_of;
use crate::ConstraintArgument;
use crate::ConstraintFact;
use crate::DeclKind;
use crate::Known;
use crate::index::types::ComputedType;
use crate::sema;
use cpp_parser::source_range;
use cpp_parser::{CppAstNode, CppCallExpr};

use super::{Check, CheckContext, DeclarationSource, DiagnosticCode};

/// **`concept-not-satisfied`** — see the module documentation.
pub struct ConceptNotSatisfied;

impl Check for ConceptNotSatisfied {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::ConceptNotSatisfied];

    fn check(context: &mut CheckContext<'_>) {
        // **The declarations, as facts.** This file's are in its summary, and everything else is in the index — one
        // question, one shape, and no walk of two trees that could disagree.
        //
        // `DeclFact::constraint_facts` is aligned with the *parameters*, so the answer is `constraints[at]` and
        // nothing has to be re-derived here: the pairing of a template parameter with the function parameter it
        // constrains was decided where the tree was (see `declared_constraints_with`).
        //
        // One declaration per name: a name declared twice is an overload set, and which overload's constraint
        // applies is overload resolution — not a question a check answers by position.
        for call in context.own::<CppCallExpr>().collect::<Vec<_>>() {
            let Some(callee) = call.get_callee() else {
                continue;
            };
            let Some(name) = callee_name_of(&callee) else {
                continue;
            };
            let Some(constraints) = constraints_of_a_declaration(context, &name) else {
                continue;
            };
            // **The concepts, resolved once per call from the structured facts.** The vector owns its argument
            // types, so the borrow of `context` that `constraints` holds ends before the finding below needs
            // `&mut context`. Nothing is split or parsed: a fact already carries the concept's name and its
            // [`ComputedType`] arguments.
            let concepts: Vec<Option<Concept>> = constraints
                .iter()
                .map(|constraint| constraint.as_ref().and_then(Concept::from_fact))
                .collect();

            for (at, argument) in call.get_args().iter().enumerate() {
                let Some(concept) = concepts.get(at).and_then(Option::as_ref) else {
                    continue;
                };
                let Known::Yes((passed, _)) = context.type_of(argument.syntax()) else {
                    continue;
                };
                // **A template parameter is not a type this can judge.** `_Tp&&` is whatever the caller instantiates,
                // so every concept answers "not known" rather than "not satisfied": measured on libstdc++'s
                // `<compare>`, `_Tp&&` was reported as not satisfying `std::floating_point`. The question is asked of
                // the `ComputedType` — structurally for `TemplateParameter`, by the naming convention on a `Named` — not of a
                // spelling written back out of it.
                if sema::convert::names_a_template_parameter_for_a_check(&passed) {
                    continue;
                }
                if concept.is_satisfied_by(&passed, context) != Some(false) {
                    continue;
                }

                context.add(
                    DiagnosticCode::ConceptNotSatisfied,
                    source_range(argument.syntax().text_range()),
                    name.clone(),
                    t!(
                        "`%{passed}` does not satisfy `%{concept}`, which constrains the parameter this argument is \
                         passed for",
                        passed = passed.to_string(),
                        concept = concept.spelling()
                    ),
                );
            }
        }
    }
}

/// **The constraints of the one declaration of `name`**, from this file's summary or from the index.
///
/// `None` for a name this file declares twice, for one the index holds twice, and for one with no constrained
/// parameter — the three cases where the honest answer is that no constraint applies to a call.
fn constraints_of_a_declaration(
    context: &CheckContext<'_>,
    name: &str,
) -> Option<Vec<Option<ConstraintFact>>> {
    let mut own: Option<Vec<Option<ConstraintFact>>> = None;
    let mut own_declarations = 0;
    for fact in context
        .declarations(DeclarationSource::Cooked)
        .unwrap_or_default()
    {
        if fact.name != name || fact.parameter_list().is_none() {
            continue;
        }
        own_declarations += 1;
        own = Some(fact.constraint_facts().to_vec());
    }
    match own_declarations {
        0 => {}
        1 => return own,
        _ => return None,
    }

    let index = context.model.index();
    let declared = index.files_declaring(name, context.path);
    let mut elsewhere: Option<Vec<Option<ConstraintFact>>> = None;
    let mut elsewhere_declarations = 0;
    for found in &declared {
        if found.fact.parameter_list().is_none() {
            continue;
        }
        elsewhere_declarations += 1;
        elsewhere = Some(found.fact.constraint_facts().to_vec());
    }
    match elsewhere_declarations {
        1 => elsewhere,
        _ => None,
    }
}
/// **The concepts this check can decide** — a closed set, and that is the point: a name outside it is a concept this
/// layer knows nothing about, and answering `None` is what keeps the check silent about it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Concept {
    /// `std::integral`, `std::signed_integral`, `std::unsigned_integral`.
    Integral,
    /// `std::floating_point`.
    FloatingPoint,
    /// `std::same_as<A, B>` — the constraint's first written type argument, as the head lowered it.
    SameAs(ComputedType),
    /// `std::convertible_to<From, To>` — the constraint's first written type argument.
    ConvertibleTo(ComputedType),
    /// `std::derived_from<B>` — decided through the index, which is where a class's bases are.
    DerivedFrom(ComputedType),
    /// **The object family**: `std::default_initializable`, `move_constructible`, `copy_constructible`,
    /// `movable`, `copyable`, `semiregular`, `regular`.
    ///
    /// A class's answer needs its constructors and its assignment operators, which this layer does not read — so the
    /// only type it can answer *definitely* about is a **reference**, which satisfies none of them (`copyable<int&>`
    /// is false for the same reason `std::copyable` asks for an object type). A value type answers `None`.
    NeedsAnObjectType(&'static str),
}

impl Concept {
    /// **Which concept a [`ConstraintFact`] names** — the last segment the head read, with or without `std::`.
    ///
    /// The fact is already the head's own answer: `sema::types` lowered the constrained parameter's `NamedType` or
    /// `TemplateType` into a [`ConstraintFact`] and kept the concept's name and arguments. So this is a match on
    /// that name, not the old split of a spelling — `std::derived_from<std::vector<int>>` used to answer a concept
    /// called `vector<int>>` when the scope was taken before the arguments were cut, and there is no spelling here
    /// to cut in the wrong order.
    ///
    /// **`same_as`, `convertible_to` and `derived_from` ask about a type**, so they read the first argument only
    /// when it is a [`ConstraintArgument::Type`]. A value argument — `SomeConcept<42>`, or the syntactically
    /// possible `std::same_as<42>` — makes the question unanswerable and the answer is `None`, which keeps the
    /// check silent. It is not read as a type: a made-up type would be a claim about a type the file never wrote.
    /// The integral/floating/object concepts take no argument in the forms they decide, so they ignore the
    /// arguments as they always did.
    fn from_fact(constraint: &ConstraintFact) -> Option<Concept> {
        let first_type_argument = || match constraint.arguments.first()? {
            ConstraintArgument::Type(argument) => Some(argument.clone()),
            ConstraintArgument::Value(_) => None,
        };

        match constraint.concept.as_str() {
            "integral" | "signed_integral" | "unsigned_integral" => Some(Concept::Integral),
            "floating_point" => Some(Concept::FloatingPoint),
            "same_as" => Some(Concept::SameAs(first_type_argument()?)),
            "convertible_to" => Some(Concept::ConvertibleTo(first_type_argument()?)),
            "derived_from" => Some(Concept::DerivedFrom(first_type_argument()?)),
            "default_initializable"
            | "move_constructible"
            | "copy_constructible"
            | "movable"
            | "copyable"
            | "semiregular"
            | "regular" => Some(Concept::NeedsAnObjectType(
                match constraint.concept.as_str() {
                    "default_initializable" => "std::default_initializable",
                    "move_constructible" => "std::move_constructible",
                    "copy_constructible" => "std::copy_constructible",
                    "movable" => "std::movable",
                    "copyable" => "std::copyable",
                    "semiregular" => "std::semiregular",
                    _ => "std::regular",
                },
            )),
            _ => None,
        }
    }

    fn spelling(&self) -> String {
        match self {
            Concept::Integral => "std::integral".to_string(),
            Concept::FloatingPoint => "std::floating_point".to_string(),
            Concept::SameAs(other) => format!("std::same_as<{other}>"),
            Concept::ConvertibleTo(other) => format!("std::convertible_to<{other}>"),
            Concept::DerivedFrom(other) => format!("std::derived_from<{other}>"),
            Concept::NeedsAnObjectType(spelling) => spelling.to_string(),
        }
    }

    /// `Some(false)` only when the type **definitely** does not satisfy it; `Some(true)` and `None` both keep the
    /// check quiet, and `None` is what every type the analysis cannot work out answers.
    fn is_satisfied_by(&self, passed: &ComputedType, context: &CheckContext<'_>) -> Option<bool> {
        match self {
            Concept::Integral => Some(is_an_integer(passed)),
            Concept::FloatingPoint => Some(is_a_floating_point(passed)),
            Concept::SameAs(declared) => {
                // **Structural equality** — the fact carried the argument as a type, so `same_as` is `==` on the
                // two [`ComputedType`]s. The conversion relation is still asked first, because a pair it refuses is
                // definitely not the same type either, and that is a cheaper answer than comparing the trees.
                match passed.convertible_to(declared) {
                    Known::No => Some(false),
                    Known::Yes(()) => Some(passed == declared),
                    Known::Unknown(_) => None,
                }
            }
            Concept::DerivedFrom(base) => derives_from(context, passed, base),
            Concept::NeedsAnObjectType(_) => {
                // **A reference satisfies none of them**, and that is the whole of what this answers: a value type needs
                // its constructors, which this layer does not read. Asked of the type's **variant** — a reference is
                // `ComputedType::Reference`, and `passed.to_string().contains('&')` was a second reader of that fact, one that
                // answered "not an object" for any spelling that happened to carry an `&` (a `decltype(x) &`, a template
                // argument named one) and "an object" for an array, which is not copyable either way.
                match passed {
                    ComputedType::Reference { .. } => Some(false),
                    // An array and a function are not object types either, and this layer cannot decide them: saying
                    // nothing is the direction every arm here takes when it would be guessing.
                    ComputedType::Array { .. } => None,
                    _ => Some(true),
                }
            }
            Concept::ConvertibleTo(target) => {
                // **The concept's argument is the `ComputedType` the fact carries.** The conversion below takes that
                // value, not a spelling: the old form parsed the argument once here and the check's own type had
                // already been parsed, which is a second reader of the same question. C's tag is part of the type
                // now, so nothing is read beside it.
                match passed.convertible_to(target) {
                    // The class case goes through the shared facility, exactly as `param-type-check` asks it — a
                    // class nobody has read answers `Unknown` there and stays quiet here.
                    Known::No => Some(false),
                    Known::Yes(()) => Some(true),
                    Known::Unknown(_) => Some(!matches!(
                        sema::convert::conversion_to(passed, target, None, |_| None),
                        sema::convert::Conversion::Refused
                    )),
                }
            }
        }
    }
}

/// **The spelling of a type that is a plain name** — `Some("int")` for `ComputedType::Primary`, `Some("size_t")` for a
/// `ComputedType::Named` with no arguments; `None` for a pointer, a reference, an array, a function or a pack.
///
/// The **tree's own reading**, not a scan for `*` and `&`: `ComputedType` has a variant for each of those, and asking the
/// string whether it contains an asterisk is a second reader of the same fact — one that disagrees with the first
/// the day a type is spelled `decltype(p)` or `int (*)(int)`.
fn plain_type_spelling(passed: &ComputedType) -> Option<String> {
    match passed {
        ComputedType::Primary(primary) => Some(primary.spelling().to_string()),
        ComputedType::Named(name) => Some(name.to_string()),
        _ => None,
    }
}

/// **Is this type one of the language's integer types?**
///
/// `std::integral` is true for the builtin integer types and their standard spellings, and false for a pointer, a
/// reference, an enumeration and a class — which is what this answers, from the type's own shape and then from the
/// names the standard gives the same types (`size_t`, `int64_t`).
fn is_an_integer(passed: &ComputedType) -> bool {
    let Some(spelling) = plain_type_spelling(passed) else {
        return false;
    };

    matches!(
        spelling.as_str(),
        "bool"
            | "char"
            | "signed char"
            | "unsigned char"
            | "wchar_t"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "short"
            | "short int"
            | "signed short"
            | "signed short int"
            | "unsigned short"
            | "unsigned short int"
            | "int"
            | "signed"
            | "signed int"
            | "unsigned"
            | "unsigned int"
            | "long"
            | "long int"
            | "signed long"
            | "signed long int"
            | "unsigned long"
            | "unsigned long int"
            | "long long"
            | "long long int"
            | "signed long long"
            | "signed long long int"
            | "unsigned long long"
            | "unsigned long long int"
            | "size_t"
            | "ptrdiff_t"
            | "intptr_t"
            | "uintptr_t"
            | "int8_t"
            | "int16_t"
            | "int32_t"
            | "int64_t"
            | "uint8_t"
            | "uint16_t"
            | "uint32_t"
            | "uint64_t"
    )
}

fn is_a_floating_point(passed: &ComputedType) -> bool {
    let Some(spelling) = plain_type_spelling(passed) else {
        return false;
    };
    matches!(spelling.as_str(), "float" | "double" | "long double")
}

/// **Is `derived` a class derived from `base`?** — through the index, which is where a class's bases are recorded.
///
/// `base` is the `ComputedType` the constraint's own argument lowered to, so the name this compares is read off the
/// type (`bare_name`, the class's own name without scope or arguments) and never parsed out of a spelling. A base
/// whose type has no name — a builtin, a function — can match no class, and the walk then answers the same way it
/// always did: `Some(false)` once every class on the way was read, `None` as soon as one was not.
///
/// `None` when the walk cannot answer: a class nobody has described, a chain deeper than the bound. `Some(false)`
/// only when every class on the way was read and none of them is the base — which is what makes a builtin or a
/// pointer a definite `false` without asking anything.
fn derives_from(
    context: &CheckContext<'_>,
    derived: &ComputedType,
    base: &ComputedType,
) -> Option<bool> {
    let (name, arguments): (&str, &[ComputedType]) = match derived {
        ComputedType::Named(name) => (name.as_str(), &[]),
        ComputedType::Generic(generic) => (generic.name.as_str(), &generic.arguments),
        // A builtin, a pointer, a reference, an array: none of them is a class, and `derived_from` needs one.
        _ => return Some(false),
    };
    if !arguments.is_empty() {
        // `derived_from<B> vector<int>` asks whether the *instantiation* derives from `B`; the index is keyed by the
        // template's own name, and guessing here would be a claim about a type nobody instantiated.
        return None;
    }

    let index = context.model.index();
    // **The base's own name, read from its type.** `std::vector<int>` answers `vector`, exactly what the old
    // `the_class_name(&str)` cut out of the constraint spelling — but from the structured argument the fact carries.
    let base = base.bare_name().map(the_class_name);

    let mut waiting = vec![name.to_string()];
    let mut seen = std::collections::HashSet::new();
    let mut answered = true;

    while let Some(class) = waiting.pop() {
        if !seen.insert(class.clone()) {
            continue;
        }
        if Some(the_class_name(&class)) == base {
            return Some(true);
        }

        let declared = index.files_declaring(&class, context.path);
        let mut found = None;
        let mut declarations = 0;
        for visible in &declared {
            if visible.fact.kind != DeclKind::Type {
                continue;
            }
            declarations += 1;
            found = Some(&visible.fact);
        }
        let (true, 1) = (answered, declarations) else {
            answered = false;
            continue;
        };
        let Some(fact) = found else {
            answered = false;
            continue;
        };

        for written in fact.bases() {
            // **A base clause is the base's *name***: the fact stores it as one (`shape.bases` is the `CppBaseSpecifier`'s
            // name node, written as the reader spelled it), so there is no access keyword to strip. What it may carry is
            // template arguments and a scope — `std::vector<int>` — and this question is about the class's own name, which
            // is what [`the_class_name`] leaves. Splitting on whitespace, which this did, took `Base>` from
            // `conditional_t<true, X, Base>` and then looked up a class with that name.
            waiting.push(the_class_name(written).to_string());
        }
    }

    answered.then_some(false)
}

/// **A class's own name** — `ns::B<int>` → `B`.
///
/// The template arguments and the scope are not part of the identity this question asks about: a base clause writes
/// `std::vector<int>` and the constraint writes `std::derived_from<vector<int>>`, and both name the class `vector`.
fn the_class_name(written: &str) -> &str {
    let name = written.trim();
    let name = name.split('<').next().unwrap_or(name).trim();
    name.rsplit("::").next().unwrap_or(name).trim()
}

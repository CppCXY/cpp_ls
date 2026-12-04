//! **`concept-not-satisfied`** — an argument whose type does not satisfy the concept its parameter is constrained by.
//!
//! Only the concepts whose meaning is a property of the type are decided — `std::integral`, `std::floating_point`,
//! `std::derived_from`, and the "object" family, which answers about references alone. A user-written concept, a
//! constraint this layer cannot read and a name with two declarations are all silent: a finding is a claim, and a claim
//! about a concept nobody evaluated would be a guess.

use super::{assert_reported, assert_silent_about, codes_of};
use crate::DiagnosticCode;

/// **`const char*` is not `std::integral`**, and the call that does satisfy the constraint stays quiet.
#[test]
fn an_argument_that_does_not_satisfy_integral_is_reported() {
    let codes = codes_of(
        "template <std::integral T>\nT twice(T value) { return value + value; }\n\n\
         int f() {\n    twice(2);\n    twice(\"text\");\n    return 0;\n}\n",
    );
    assert_reported(
        &codes,
        DiagnosticCode::ConceptNotSatisfied,
        "`twice(\"text\")` passes a `const char*`",
    );
}

/// **An integer is not a `std::floating_point`**, and a `float` is — the concept is answered from the type's own shape.
#[test]
fn an_integer_is_not_a_floating_point() {
    let wrong = codes_of(
        "template <std::floating_point T>\nT half(T value) { return value; }\n\n\
         int f() {\n    half(1);\n    return 0;\n}\n",
    );
    assert_reported(
        &wrong,
        DiagnosticCode::ConceptNotSatisfied,
        "`int` is not `std::floating_point`",
    );

    let right = codes_of(
        "template <std::floating_point T>\nT half(T value) { return value; }\n\n\
         int f() {\n    float x = 1.0f;\n    half(x);\n    return 0;\n}\n",
    );
    assert_silent_about(
        &right,
        DiagnosticCode::ConceptNotSatisfied,
        "`float` is a floating-point type",
    );
}

/// **`std::derived_from` is answered from the base clauses**: a class that names the base is silent, and one that names
/// nothing — or a builtin, which has no bases at all — is reported.
#[test]
fn a_class_that_does_not_derive_from_the_base_is_reported() {
    let codes = codes_of(
        "struct Base { virtual ~Base(); };\nstruct Derived : public Base { };\nstruct Plain { };\n\n\
         template <std::derived_from<Base> T>\nvoid handle(T& value);\n\n\
         void f(Derived d, Plain p, int n) {\n    handle(d);\n    handle(p);\n    handle(n);\n}\n",
    );
    assert_reported(
        &codes,
        DiagnosticCode::ConceptNotSatisfied,
        "`Plain` and `int` derive from nothing, while `Derived` derives from `Base`",
    );
}

/// **A user-written concept is silence** — its meaning is a `requires`-expression this layer does not evaluate.
#[test]
fn a_user_written_concept_is_silent() {
    let codes = codes_of(
        "template <class T>\nconcept Small = sizeof(T) <= 4;\n\n\
         template <Small T>\nT keep(T value) { return value; }\n\n\
         int f() {\n    keep(1.0);\n    return 0;\n}\n",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::ConceptNotSatisfied,
        "`Small` is not a concept this layer evaluates",
    );
}

/// **An overload set is not judged**: which overload's constraint applies is overload resolution, so two declarations
/// of the name keep the check quiet.
#[test]
fn an_overload_set_is_silent() {
    let codes = codes_of(
        "template <std::integral T>\nvoid pick(T value);\ntemplate <std::integral T>\nvoid pick(T value, int extra);\n\n\
         void f() {\n    pick(\"text\");\n}\n",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::ConceptNotSatisfied,
        "two declarations are an overload set",
    );
}

/// **`std::same_as` compares the argument's type structurally** — the constraint's argument is a `ComputedType` the
/// fact carries, so `same_as<int>` is satisfied by `int` and refused by `long` (which converts, but is not the same
/// type).
#[test]
fn same_as_compares_the_type_the_constraint_names() {
    let codes = codes_of(
        "template <std::same_as<int> T>\nT keep(T value);\n\n\
         int f() {\n    int number = 0;\n    long wide = 0;\n    keep(number);\n    keep(wide);\n    return 0;\n}\n",
    );
    assert_eq!(
        codes
            .iter()
            .filter(|code| **code == DiagnosticCode::ConceptNotSatisfied)
            .count(),
        1,
        "`keep(number)` is the same type and silent; `keep(wide)` is not: {codes:?}"
    );
}

/// **`std::convertible_to` asks the crate's one conversion relation** — an arithmetic widening converts and stays
/// silent, while a pointer to an `int` does not and is reported. The constraint's argument is the `ComputedType` the
/// fact holds; nothing is parsed at the call site.
#[test]
fn convertible_to_uses_the_conversion_relation() {
    let codes = codes_of(
        "template <std::convertible_to<int> T>\nT take(T value);\n\n\
         int f() {\n    double real = 1.0;\n    const char* text = \"x\";\n    take(real);\n    take(text);\n    return 0;\n}\n",
    );
    assert_eq!(
        codes
            .iter()
            .filter(|code| **code == DiagnosticCode::ConceptNotSatisfied)
            .count(),
        1,
        "`double` converts to `int`; `const char*` does not: {codes:?}"
    );
}

/// **An "object" concept over a value type is silence**: a class's answer needs its constructors, which this layer does
/// not read, so only a reference is definitely not an object type.
#[test]
fn an_object_concept_over_a_value_type_is_silent() {
    let codes = codes_of(
        "template <std::copyable T>\nT copy_of(T value) { return value; }\n\n\
         int f(int n) {\n    copy_of(n);\n    return 0;\n}\n",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::ConceptNotSatisfied,
        "a value type is not answered about",
    );
}

/// **A value argument makes a type concept's question unanswerable**, and the check stays silent.
///
/// `template <SomeConcept<42> T>` is a user-written concept, so it was silent before this arm existed. The case that
/// pins the new representation is `std::same_as<42>`: it is a concept this check decides, and its first argument is
/// a **value**, not a type. There is no type to compare `int` against, so the honest answer is "not known" — the old
/// representation handed the check a fake type *named* `42` to compare against instead of no type at all.
#[test]
fn a_value_argument_is_not_a_type_to_compare() {
    let codes = codes_of(
        "template <SomeConcept<42> T>\nvoid take(T value);\n\n\
         template <std::same_as<42> U>\nvoid keep(U value);\n\n\
         int f() {\n    int number = 0;\n    take(1.0);\n    keep(number);\n    return 0;\n}\n",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::ConceptNotSatisfied,
        "`SomeConcept<42>` is not evaluated, and `same_as<42>` asks about a value",
    );
}

//! **The one question three checks ask**: can a value of this type be used where that type is expected?
//!
//! `assign-type-check`, `param-type-check` and `return-type-mismatch` each assembled the answer
//! themselves, which is how one of them lost a step without the others noticing. That work belongs
//! here, done once.
//!
//! # The one rule that must not be lost
//!
//! `Unknown` is a real answer, and a check that reports on it is a check a reader learns to ignore. A class nobody has read,
//! a template parameter, a dependent type — all of those are `Unknown`, and all of them are silent.

use crate::Known;
use crate::sema;
use cpp_parser::features;

/// **What it takes to use a value of one type where another is expected.**
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Conversion {
    /// The same type.
    Same,
    /// A standard conversion: arithmetic widening, an array to a pointer, `T&` to `const T&`.
    Implicit,
    /// A class target that a constructor could build the value into.
    NeedsABuild,
    /// **No conversion exists.** The only arm a check reports on.
    Refused,
    /// Not this layer's to guess: an unread class, a template parameter, a dependent type.
    Unknown,
}

impl Conversion {
    /// **Is this a refusal?** — the one question a check asks of the answer.
    pub fn is_refused(self) -> bool {
        self == Conversion::Refused
    }
}

/// **Is this a pointer, through any qualifiers?** — `const char*`, `T* const`, `T*`.
fn a_pointer(type_of: &sema::types::Type) -> bool {
    match type_of {
        sema::types::Type::Pointer { .. } => true,
        sema::types::Type::Qualified { of, .. } => a_pointer(of),
        // An array decays to a pointer in an assignment to a scalar; `bool b = array;` is the same conversion.
        sema::types::Type::Array { .. } => true,
        _ => false,
    }
}

/// **A written parameter without its reference and top-level `const`** — `const std::string&` → `std::string`.
///
/// `Type::class_name()` answers `None` for `Reference { to: Named(..) }`, which is how the class question was never asked at
/// all: the parameter parsed to a reference, the class name came back empty, and the index was skipped. Every caller that
/// wants to ask about the class behind a parameter needs this first, so it lives here rather than in each check.
pub fn strip_references(parameter: &str) -> &str {
    let mut written = parameter.trim();
    while let Some(rest) = written.strip_prefix("const ") {
        written = rest.trim();
    }
    while let Some(rest) = written.strip_suffix('&') {
        written = rest.trim();
    }
    written
}

/// **Can a value of `from` be used where the parameter written `written` is expected?**
///
/// `written` is the **spelling** the declaring file wrote, not a parsed type: the class question needs the name under the
/// reference, and a pointer is a different question from a reference to the same type.
///
/// `family` is the language **this file** is compiled as, which the checks know per file — a project mixes C and C++,
/// and a header's language is the language of the source that compiles it (see
/// [`cpp_toolchain::include::config::CompilerConfig::language_for`]). `None` is "not told", and it takes the same
/// path as C++: only what is certain in both languages is refused.
///
/// `is_a_record` answers "is this name a struct/class this project declares?", and it is the second half of the C
/// rule below: **in C a record is nobody else's type** — there is no inheritance, no converting constructor and no
/// overload, so `struct first` and `struct second` are two types and `struct point *` is not an `int *`. The
/// question goes to the index because a *name* is not a type: `typedef int point;` makes the two above the same,
/// so a refusal needs evidence rather than a difference of spelling.
pub fn conversion(
    from: &sema::types::Type,
    written: &str,
    family: Option<features::Family>,
    answer_the_class_question: impl FnOnce(&str) -> Option<bool>,
) -> Conversion {
    let target = sema::types::parse_type_spelling(written);

    // **A pointer converts to `bool`/`_Bool`.** The relation is about the classes and arithmetic the type algebra
    // knows; a scalar-to-bool conversion is a standard conversion in both languages, and `const char *defs[…];
    // bool has = defs[i];` is ordinary C (neovim's `tui.c`). Reporting it refused was a false positive on every
    // capability lookup of that shape.
    if matches!(
        &target,
        sema::types::Type::Builtin { spelling }
            if spelling == "bool" || spelling == "_Bool"
    ) && a_pointer(from)
    {
        return Conversion::Implicit;
    }

    // **A record written with its tag is a type of its own, in C.** `struct point *` and `struct first` say "a
    // record" in the language's own syntax, and C has no inheritance, no converting constructor and no overload:
    // what is not that record does not convert. The evidence is the *spelling*, because a name alone is not a type
    // — `typedef int point;` makes a name a builtin in disguise, and the index cannot tell the two apart (a summary
    // records both as `DeclKind::Type`). A parameter written `point *` after such a typedef therefore stays
    // `Unknown`, which is the safe direction.
    //
    // A `void *` is exempt on the source side: C converts it to any object pointer (`int *p = malloc(n)`), and
    // refusing that would be a false positive on the commonest allocation in the language.
    if family == Some(features::Family::C)
        && let Some(record) = a_tagged_record(written)
        && !the_value_is_that_record(from, &record)
    {
        return Conversion::Refused;
    }

    // **The relation first.** It is exact for arithmetic, pointers and plain names, and it is the only half that knows about
    // `const` and references at all.
    match from.convertible_to(&target) {
        Known::Yes(()) => return Conversion::Implicit,
        Known::No => return Conversion::Refused,
        Known::Unknown(_) => {}
    }

    // **The class case**, which the relation cannot answer: it lives in the type algebra and never sees a constructor.
    let bare = sema::types::parse_type_spelling(strip_references(written));
    let Some(class) = bare.class_name().filter(|class| !class.is_empty()) else {
        return Conversion::Unknown;
    };
    // **A parameter written as a *template parameter* is not a class to ask about.** `template <typename _Ty2> T
    // value_or(_Ty2&&)` — the standard library's own spelling — names a type that the *call* decides, so there is nothing
    // to check an argument against. Measured on a C++ project: `number.value_or(0)` reported *"this passes `0` where
    // `_Ty2&&` is declared for `value_or`"*, and the class question below answered `Some(false)` for `_Ty2` — a name no
    // file declares — which turned "cannot tell" into a refusal.
    //
    // The convention is what makes this readable without a symbol table: one capital letter (`T`, `U`, `V`), or the
    // library's underscore-prefixed form (`_Ty2`, `_Up`, `_Elem`). A program's own class is spelled otherwise, and answering
    // `Unknown` for one of these costs a diagnostic rather than producing a false one.
    if names_a_template_parameter(class) {
        return Conversion::Unknown;
    }
    match answer_the_class_question(class) {
        Some(true) => Conversion::NeedsABuild,
        Some(false) => Conversion::Refused,
        None => Conversion::Unknown,
    }
}

/// **The record a spelling writes with its tag** — `struct point *` and `union value` answer the name; everything
/// else answers `None`.
///
/// C's own syntax: `struct`/`union` before a name is a tag, and no typedef can write one. `enum` is deliberately not
/// here — an enumeration *is* an arithmetic type in C, and `enum colour c = 3;` is ordinary code.
fn a_tagged_record(written: &str) -> Option<String> {
    let mut words = written
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty());
    while let Some(word) = words.next() {
        if matches!(word, "struct" | "union") {
            return words.next().map(str::to_string);
        }
    }
    None
}

/// **Is this value that record?** — through any qualifiers, pointers and array bounds, because `struct point **` and
/// `struct point[4]` are still made of `struct point`.
///
/// A `void` pointee answers `true`: C converts `void *` to any object pointer, so `struct point *p = malloc(n);` is
/// correct and the tag rule must not report it.
fn the_value_is_that_record(type_of: &sema::types::Type, record: &str) -> bool {
    match type_of {
        sema::types::Type::Qualified { of, .. } => the_value_is_that_record(of, record),
        sema::types::Type::Named { name, .. } => {
            name == record || name.rsplit("::").next() == Some(record)
        }
        sema::types::Type::Pointer { to } => {
            matches!(&**to, sema::types::Type::Builtin { spelling } if spelling == "void")
                || the_value_is_that_record(to, record)
        }
        sema::types::Type::Array { of, .. } => the_value_is_that_record(of, record),
        _ => false,
    }
}
/// Is this spelling the convention for a template parameter — `T`, `Ts`, `_Ty2`, `_Up`?/// **Is this spelling a template parameter, as a check sees one?** — the class rule applied to a whole type.
///
/// `_Tp&&` and `const _U&` are the same question as `_Tp`, and a check that asks it of a *type* rather than of a
/// class has to strip the operators first: a parameter is never a reference or a pointer, and the spelling around it
/// is what the drop is.
pub(crate) fn names_a_template_parameter_for_a_check(spelled: &str) -> bool {
    let bare = spelled
        .trim()
        .trim_start_matches("const ")
        .trim_end_matches(['&', '*', ' ']);
    names_a_template_parameter(bare)
}

fn names_a_template_parameter(class: &str) -> bool {
    let mut characters = class.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if class.len() == 1 {
        return first.is_ascii_uppercase();
    }
    // `_Ty2`, `_Up`, `_Elem`: an underscore, a capital, and a name. The standard libraries spell their parameters this
    // way and a project's classes do not.
    first == '_'
        && characters
            .next()
            .is_some_and(|second| second.is_ascii_uppercase())
}

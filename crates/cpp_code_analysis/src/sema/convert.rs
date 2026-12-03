//! **The one question three checks ask**: can a value of this type be used where that type is expected?
//!
//! `assign-type-check`, `param-type-check` and `return-type-mismatch` each assembled the answer
//! themselves, which is how one of them lost a step without the others noticing. That work belongs
//! here, done once.
//!
//! **The question is asked of two parsed types** ([`conversion_to`]). The declaration layers record spellings — a
//! summary's `parameter_list`, a return type written in a header — so each caller parses its target once at its own
//! boundary and passes the [`Type`](sema::types::Type); this module never parses the same spelling again. The one
//! piece of written evidence a parsed type cannot carry is C's tag (`struct point`), which crosses the boundary as
//! explicit metadata ([`tagged_record_in`]) rather than as a second reading of the text.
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

/// **The type a reference or a qualifier is about** — `const std::string&` → `std::string`.
///
/// This is the structural form of the old `strip_references` string helper. A reference binds to its referent and a
/// qualifier belongs to the type it was written on, so both are transparent to the class question: `const Widget&`
/// asks about `Widget`, and `Widget*` deliberately keeps its pointer (a pointer is a different question from a
/// reference to the same type, and `class_name()` answers `None` for it).
fn the_referent(type_of: &sema::types::Type) -> &sema::types::Type {
    match type_of {
        sema::types::Type::Reference { to, .. } | sema::types::Type::Qualified { of: to, .. } => {
            the_referent(to)
        }
        other => other,
    }
}

/// **Can a value of `from` be used where the parsed `target` is expected?**
///
/// `target` is a [`Type`](sema::types::Type), not a spelling: nothing in this function parses a string, and the
/// class question reads the type's structure ([`the_referent`]) rather than trimming a written form. A caller that
/// holds only a spelling parses it **once, at its own boundary**, and passes the parsed value here.
///
/// `tagged_record` is the one piece of **written metadata** a `Type` does not carry: the name after `struct`/`union`
/// when the target was written with C's tag syntax (`struct point *` answers `Some("point")`). It is read from the
/// CST or the written spelling at the caller's boundary — [`tagged_record_in`] is that reader — because a `Named`
/// type cannot say whether its name was tagged, and `typedef int point;` makes the tag the only evidence that the
/// name is a record. A C++ target passes whatever it read; this function consults the metadata only in C.
///
/// `family` is the language **this file** is compiled as, which the checks know per file — a project mixes C and C++,
/// and a header's language is the language of the source that compiles it (see
/// [`cpp_toolchain::include::config::CompilerConfig::language_for`]). `None` is "not told", and it takes the same
/// path as C++: only what is certain in both languages is refused.
///
/// `answer_the_class_question` answers "could a constructor of this class build the value?", and it is the second
/// half of the C rule below: **in C a record is nobody else's type** — there is no inheritance, no converting
/// constructor and no overload, so `struct first` and `struct second` are two types and `struct point *` is not an
/// `int *`. The question goes to the index because a *name* is not a type: `typedef int point;` makes the two above
/// the same, so a refusal needs evidence rather than a difference of spelling.
pub fn conversion_to(
    from: &sema::types::Type,
    target: &sema::types::Type,
    tagged_record: Option<&str>,
    family: Option<features::Family>,
    answer_the_class_question: impl FnOnce(&str) -> Option<bool>,
) -> Conversion {
    // **A pointer converts to `bool`/`_Bool`.** The relation is about the classes and arithmetic the type algebra
    // knows; a scalar-to-bool conversion is a standard conversion in both languages, and `const char *defs[…];
    // bool has = defs[i];` is ordinary C (neovim's `tui.c`). Reporting it refused was a false positive on every
    // capability lookup of that shape.
    if matches!(
        target,
        sema::types::Type::Builtin { spelling }
            if spelling == "bool" || spelling == "_Bool"
    ) && a_pointer(from)
    {
        return Conversion::Implicit;
    }

    // **A record written with its tag is a type of its own, in C.** `struct point *` and `struct first` say "a
    // record" in the language's own syntax, and C has no inheritance, no converting constructor and no overload:
    // what is not that record does not convert. The evidence is the *tag*, which is why it arrives as metadata:
    // a name alone is not a type — `typedef int point;` makes a name a builtin in disguise, and the index cannot
    // tell the two apart (a summary records both as `DeclKind::Type`). A parameter written `point *` after such a
    // typedef therefore stays `Unknown`, which is the safe direction.
    //
    // A `void *` is exempt on the source side: C converts it to any object pointer (`int *p = malloc(n)`), and
    // refusing that would be a false positive on the commonest allocation in the language.
    if family == Some(features::Family::C)
        && let Some(record) = tagged_record
        && !the_value_is_that_record(from, record)
    {
        return Conversion::Refused;
    }

    // **The relation first.** It is exact for arithmetic, pointers and plain names, and it is the only half that knows about
    // `const` and references at all.
    match from.convertible_to(target) {
        Known::Yes(()) => return Conversion::Implicit,
        Known::No => return Conversion::Refused,
        Known::Unknown(_) => {}
    }

    // **The class case**, which the relation cannot answer: it lives in the type algebra and never sees a constructor.
    let bare = the_referent(target);
    // **A template parameter is not a class to ask about.** `Type::TemplateParameter` is the structural answer: the
    // declaration's own template parameter list said so. `template <typename _Ty2> T value_or(_Ty2&&)` — the
    // standard library's own spelling — names a type that the *call* decides, so there is nothing to check an
    // argument against. Measured on a C++ project: `number.value_or(0)` reported *"this passes `0` where `_Ty2&&`
    // is declared for `value_or`"*, and the class question below answered `Some(false)` for `_Ty2` — a name no file
    // declares — which turned "cannot tell" into a refusal.
    if matches!(bare, sema::types::Type::TemplateParameter { .. }) {
        return Conversion::Unknown;
    }
    let Some(class) = bare.class_name() else {
        return Conversion::Unknown;
    };
    // **A `Named` that merely looks like a template parameter keeps the convention.** The type store does not carry
    // the template parameter list at this boundary, so a name spelled the way the standard libraries spell their
    // parameters — one capital letter (`T`, `U`, `V`), or the underscore-prefixed form (`_Ty2`, `_Up`, `_Elem`) — is
    // read as one. This is a **name check on [`Type::class_name`](sema::types::Type::class_name)**, never a type
    // parse: the spelling was parsed once at the boundary, and what is left here is the class name a `Named` carries.
    // A program's own class is spelled otherwise, and answering `Unknown` for one of these costs a diagnostic rather
    // than producing a false one.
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
/// This is **boundary metadata**, not part of [`Type`](sema::types::Type): C's own syntax writes `struct`/`union`
/// before a name as a tag, and no typedef can write one, so the word is the evidence the type algebra cannot keep.
/// A caller reads it here **once**, from the CST or from the written spelling it already holds, and hands it to
/// [`conversion_to`]; the conversion core never scans a string.
///
/// `enum` is deliberately not here — an enumeration *is* an arithmetic type in C, and `enum colour c = 3;` is
/// ordinary code.
pub(crate) fn tagged_record_in(written: &str) -> Option<&str> {
    let mut words = written
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty());
    while let Some(word) = words.next() {
        if matches!(word, "struct" | "union") {
            return words.next();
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
/// **Is this type a template parameter, as a check sees one?** — the structural answer plus the naming convention.
///
/// `_Tp&&` and `const _U&` are the same question as `_Tp`, and a check that asks it of a *type* peels the operators
/// first: a parameter is never a reference or a pointer, so anything wrapped around one is the same parameter.
///
/// [`Type::TemplateParameter`](sema::types::Type::TemplateParameter) is the structural answer — the declaration's own
/// parameter list said so. A `Named` that is spelled the convention's way (`T`, `_Ty2`) is still recognised by its
/// **class name**, which is a name check and not a type parse; see [`conversion_to`] for why that convention is kept.
pub(crate) fn names_a_template_parameter_for_a_check(type_of: &sema::types::Type) -> bool {
    match type_of {
        sema::types::Type::TemplateParameter { .. } => true,
        sema::types::Type::Pointer { to }
        | sema::types::Type::Reference { to, .. }
        | sema::types::Type::Qualified { of: to, .. } => names_a_template_parameter_for_a_check(to),
        other => other.class_name().is_some_and(names_a_template_parameter),
    }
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

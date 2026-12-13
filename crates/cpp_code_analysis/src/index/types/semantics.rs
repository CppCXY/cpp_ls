//! **The semantic questions a computed type answers** — conversion, decay, qualifiers, dependence and substitution.
//!
//! [`ComputedType`] is the crate's one type definition. This module holds the questions the old semantic type enum
//! used to answer, moved here so they operate on the value the facts actually carry: a conversion check, an
//! array-to-pointer decay, the class a type names, the `const`/`volatile` words written on it, and the template
//! substitution a member read out of a class template needs.
//!
//! ```text
//! convertible_to          can a value of this type initialise that one?
//! decay                   what a value of this type is when it is used
//! qualifiers              the const/volatile words written on the object
//! depends_on_a_parameter  does only instantiation finish this type?
//! substituted             this type with a class template's arguments written in
//! ```
//!
//! The structural walks (`class_name`, `arguments`, `pointee`, `replacing`) live beside the enum in
//! [`super::compute`]; this module is the relation and the rewrite, which are the operations that used to make the
//! second type enum worth having.
use super::GenericType;
use std::sync::Arc;

use crate::index::types::{ComputedType, FunctionType, PrimaryType, QualifiedType};
use crate::sema;
use crate::sema::symbol::Known;
use crate::sema::types::TypeSubstitutions;

/// **The qualifiers written on a type** — `const`, `volatile`, or both.
///
/// The two are separate bits because they are separate questions: `volatile` says every access is an observable side
/// effect, `const` says assignment is not allowed, and a member list can hold `f()`, `f() const` and `f() volatile` at
/// once. Kept apart from [`ComputedType::Qualified`], which is the `is_const`/`is_volatile` shape the computed value
/// stores.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Qualifiers {
    is_const: bool,
    is_volatile: bool,
}

impl Qualifiers {
    pub const NONE: Qualifiers = Qualifiers {
        is_const: false,
        is_volatile: false,
    };
    pub const CONST: Qualifiers = Qualifiers {
        is_const: true,
        is_volatile: false,
    };
    pub const VOLATILE: Qualifiers = Qualifiers {
        is_const: false,
        is_volatile: true,
    };

    /// The qualifier a single word spells, if it is one.
    pub fn of_a_word(word: &str) -> Option<Qualifiers> {
        match word {
            "const" => Some(Qualifiers::CONST),
            "volatile" => Some(Qualifiers::VOLATILE),
            _ => None,
        }
    }

    /// Both, in either order — `const volatile` and `volatile const` are one type.
    pub fn with(self, other: Qualifiers) -> Qualifiers {
        Qualifiers {
            is_const: self.is_const || other.is_const,
            is_volatile: self.is_volatile || other.is_volatile,
        }
    }

    pub fn is_const(self) -> bool {
        self.is_const
    }

    pub fn is_volatile(self) -> bool {
        self.is_volatile
    }

    pub fn is_none(self) -> bool {
        !self.is_const && !self.is_volatile
    }

    /// **The words when they lead the type** — `"const "`, `"volatile "`, `"const volatile "`, or nothing.
    pub fn leading_words(self) -> &'static str {
        match (self.is_const, self.is_volatile) {
            (true, true) => "const volatile ",
            (true, false) => "const ",
            (false, true) => "volatile ",
            (false, false) => "",
        }
    }

    /// **The words when they trail it** — `" const"`, `" volatile"`, `" const volatile"`, or nothing.
    pub fn trailing_words(self) -> &'static str {
        match (self.is_const, self.is_volatile) {
            (true, true) => " const volatile",
            (true, false) => " const",
            (false, true) => " volatile",
            (false, false) => "",
        }
    }
}

/// **The keyword a C record type is written with** — `struct point`, `union value`.
///
/// C's tag syntax is the one piece of a type's written form that the name alone cannot recover: a `typedef` can make
/// `point` a builtin in disguise, and only the keyword says that the name denotes a record. It is carried on the type
/// ([`ComputedType::ElaboratedRecord`]) rather than passed beside it, so a query that materializes a fact's type still
/// has the evidence and no consumer reads a spelling for it.
///
/// `enum` is deliberately **not** here: an enumeration is an arithmetic type in C, and `enum colour c = 3;` is
/// ordinary code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecordTag {
    /// `struct point`
    Struct,
    /// `union value`
    Union,
}

impl RecordTag {
    /// The keyword this tag is written with.
    pub fn word(self) -> &'static str {
        match self {
            RecordTag::Struct => "struct",
            RecordTag::Union => "union",
        }
    }

    /// **The record tag a written word introduces** — `struct`/`union`, and nothing else.
    ///
    /// `class`, `enum` and `typename` are elaborated specifiers too, and none of them is a C record tag: a `class` is
    /// C++, an `enum` is arithmetic in C, and `typename` is a disambiguator.
    pub fn of_a_word(word: &str) -> Option<RecordTag> {
        match word {
            "struct" => Some(RecordTag::Struct),
            "union" => Some(RecordTag::Union),
            _ => None,
        }
    }
}

/// **A pointee without its qualifiers**, and whether it had any — the shape a pointer-conversion question asks.
///
/// `const char*` is a pointer to a *qualified* `char`, and the qualification is the whole difference between that and
/// `char*`: the first converts to the second and not the other way. Nothing else about a pointee is peeled here.
fn a_pointee_without_its_qualifiers(type_of: &ComputedType) -> (&ComputedType, bool) {
    let mut current = type_of;
    let mut qualified = false;
    while let ComputedType::Qualified(of) = current {
        qualified = true;
        current = &of.of;
    }
    (current, qualified)
}

/// **Does this type write a C record's tag anywhere in it?** — the cheap test that keeps the relation below from
/// rebuilding a type that carries none, which is nearly every type in a C++ project.
fn has_an_elaborated_record(type_of: &ComputedType) -> bool {
    match type_of {
        ComputedType::ElaboratedRecord { .. } => true,
        ComputedType::Generic(generic) => generic.arguments.iter().any(has_an_elaborated_record),
        ComputedType::Pointer(to) | ComputedType::Pack(to) => has_an_elaborated_record(to),
        ComputedType::Reference { to, .. } => has_an_elaborated_record(to),
        ComputedType::Qualified(qualified) => has_an_elaborated_record(&qualified.of),
        ComputedType::Array { of, .. } => has_an_elaborated_record(of),
        ComputedType::Function(function) => {
            has_an_elaborated_record(&function.returns)
                || function.parameters.iter().any(has_an_elaborated_record)
        }
        ComputedType::Primary(_)
        | ComputedType::Named(_)
        | ComputedType::TemplateParameter(_)
        | ComputedType::Value(_) => false,
    }
}

/// **This type with C's record tags stripped** — the shape the conversion relation compares.
///
/// The tag is evidence about *what a name denotes*, not a different structure: `struct point` and `point` are one
/// shape to the conversion relation. The one consumer that needs the tag — C's record rule — reads it *before* asking
/// this relation, in [`crate::sema::convert::conversion_to`].
///
/// Only called when [`has_an_elaborated_record`] is true, so a type with no tag is never rebuilt.
fn without_elaborated_records(type_of: &ComputedType) -> ComputedType {
    match type_of {
        ComputedType::ElaboratedRecord { of, .. } => without_elaborated_records(of),
        ComputedType::Value(_) => type_of.clone(),
        ComputedType::Generic(generic) => ComputedType::Generic(Arc::new(GenericType {
            name: generic.name.clone(),
            arguments: generic
                .arguments
                .iter()
                .map(without_elaborated_records)
                .collect(),
        })),
        ComputedType::Pointer(to) => {
            ComputedType::Pointer(Arc::new(without_elaborated_records(to)))
        }
        ComputedType::Reference { to, rvalue } => ComputedType::Reference {
            to: Arc::new(without_elaborated_records(to)),
            rvalue: *rvalue,
        },
        ComputedType::Array { of, extent } => ComputedType::Array {
            of: Arc::new(without_elaborated_records(of)),
            extent: extent.clone(),
        },
        ComputedType::Function(function) => ComputedType::Function(Arc::new(FunctionType {
            returns: Arc::new(without_elaborated_records(&function.returns)),
            parameters: function
                .parameters
                .iter()
                .map(without_elaborated_records)
                .collect(),
        })),
        ComputedType::Pack(of) => ComputedType::Pack(Arc::new(without_elaborated_records(of))),
        ComputedType::Qualified(qualified) => ComputedType::Qualified(Arc::new(QualifiedType {
            of: Arc::new(without_elaborated_records(&qualified.of)),
            is_const: qualified.is_const,
            is_volatile: qualified.is_volatile,
        })),
        ComputedType::Primary(_) | ComputedType::Named(_) | ComputedType::TemplateParameter(_) => {
            type_of.clone()
        }
    }
}

impl ComputedType {
    /// **A written builtin spelling as the computation layer holds it.** A primary this layer models answers a
    /// [`PrimaryType`]; a spelling outside that set — a compiler extension such as `__int128`, or the empty spelling
    /// of a deduced type — has no primary variant and is kept as a name, so its display is unchanged.
    pub fn builtin(spelling: impl AsRef<str>) -> ComputedType {
        let spelling = spelling.as_ref();
        match PrimaryType::from_spelling(spelling) {
            Some(primary) => ComputedType::Primary(primary),
            None => ComputedType::Named(spelling.trim().into()),
        }
    }

    /// The qualifiers this type was written with, when it was written with any.
    pub fn qualifiers(&self) -> Qualifiers {
        match self {
            ComputedType::Qualified(qualified) => {
                let mut qualifiers = Qualifiers::NONE;
                if qualified.is_const {
                    qualifiers = qualifiers.with(Qualifiers::CONST);
                }
                if qualified.is_volatile {
                    qualifiers = qualifiers.with(Qualifiers::VOLATILE);
                }
                qualifiers
            }
            ComputedType::Reference { to, .. } => to.qualifiers(),
            _ => Qualifiers::NONE,
        }
    }

    /// **Is the object this type describes `volatile`** — the same rule as [`ComputedType::is_const`], and a
    /// separate bit because `volatile int` is neither a const object nor an unqualified one.
    pub fn is_volatile(&self) -> bool {
        match self {
            ComputedType::Qualified(qualified) => qualified.is_volatile,
            ComputedType::Reference { to, .. } => to.is_volatile(),
            _ => false,
        }
    }

    /// **Is this `bool`** — the type a condition already is, and therefore not a conversion of anything.
    ///
    /// Asked through the qualifiers on purpose: `bool const flag = …; if (flag)` converts nothing.
    pub fn is_bool(&self) -> bool {
        match self {
            ComputedType::Primary(primary) => *primary == PrimaryType::Bool,
            ComputedType::Qualified(qualified) => qualified.of.is_bool(),
            _ => false,
        }
    }

    /// Is this one of the arithmetic primaries, possibly under a qualifier?
    pub fn is_arithmetic(&self) -> bool {
        match self {
            ComputedType::Primary(primary) => primary.is_arithmetic(),
            ComputedType::Qualified(qualified) => qualified.of.is_arithmetic(),
            _ => false,
        }
    }

    /// **What an expression of this type is when it is *used*** — the two conversions C++ applies before almost every
    /// operator: an lvalue-to-rvalue conversion, which drops the top-level reference, and an array-to-pointer decay.
    ///
    /// The decay is **one level**: `int[2][3]` decays to `int[3]*`, not `int**`. A qualifier survives the decay,
    /// because the thing it qualifies does: `const int arr[4]` used as a value is a pointer to a const `int`.
    pub fn decay(&self) -> ComputedType {
        match self {
            ComputedType::Reference { to, .. } => to.decay(),
            ComputedType::Array { of, .. } => ComputedType::Pointer(Arc::clone(of)),
            ComputedType::Qualified(qualified) => {
                ComputedType::Qualified(Arc::new(QualifiedType {
                    of: Arc::new(qualified.of.decay()),
                    is_const: qualified.is_const,
                    is_volatile: qualified.is_volatile,
                }))
            }
            other => other.clone(),
        }
    }

    /// **Can a value of this type initialise one of `target`?**
    ///
    /// The one relation the two type checks are made of — `int x = "three";` is an assignment and `f("three")` is a
    /// parameter, and both are the same question asked at a different place. `Known::Yes` and `Known::No` are answers;
    /// `Known::Unknown` is the absence of one, and a check reports only a definite `No`.
    ///
    /// What it answers:
    ///
    /// ```text
    ///   identical after decay                  -> Yes     `int` to `int`, `const char*` to `const char*`
    ///   arithmetic to arithmetic               -> Yes     `double` to `int`, `char` to `long`
    ///   array or function to pointer           -> Yes     `int[4]` to `int*`
    ///   pointer to arithmetic, or the reverse  -> No      `const char*` to `int`
    ///   any object pointer to `void*`          -> Yes     `int*` to `void*`, `Widget*` to `void*`
    ///   a pointer that drops `const` into it   -> No      `const char*` to `void*`
    ///   `void*` to an object pointer           -> Unknown C converts it and C++ does not; the language is not known here
    ///   anything to `void`, or `void` to it    -> No      no object has type `void`
    ///   anything named, or a template parameter-> Unknown `S` may have a converting constructor
    ///   pointer to a different pointee         -> Unknown `Derived*` to `Base*` is a real conversion
    ///   a reference target                     -> the referent's question     `const int&` asked as `int`
    /// ```
    pub fn convertible_to(&self, target: &ComputedType) -> Known<()> {
        use crate::sema::symbol::Known;

        // **C's record tags are not part of the relation.** `struct point` and `point` are one shape here — the tag is
        // evidence about what the name denotes, and [`crate::sema::convert::conversion_to`] reads it before asking
        // this question. Stripping the wrapper keeps the relation's answers exactly what they were when the
        // declaration reader dropped the keyword, and the guard avoids rebuilding the many types that carry none.
        let from_without_tags;
        let from = if has_an_elaborated_record(self) {
            from_without_tags = without_elaborated_records(self);
            &from_without_tags
        } else {
            self
        };
        let from = from.decay();
        let target_without_tags;
        let target = if has_an_elaborated_record(target) {
            target_without_tags = without_elaborated_records(target);
            &target_without_tags
        } else {
            target
        };
        // **A pointer does not bind to a non-const lvalue reference.** The peel below judges a reference by its
        // referent, which is right for values and wrong for a pointer: `void println(ostream& __os)` called with a
        // string literal is not a conversion to `ostream` at all, because the temporary a converting constructor could
        // build cannot bind to a non-const reference. A **`const`** reference is left alone: there a temporary may be
        // built, which is a class's constructors' question and not this relation's.
        if let ComputedType::Reference {
            to: referent,
            rvalue: false,
        } = target
            && matches!(from, ComputedType::Pointer(_))
            && matches!(
                &**referent,
                ComputedType::Named(_) | ComputedType::Generic(_)
            )
        {
            return Known::No;
        }
        // **The target is not decayed**: array-to-pointer is a conversion the *source* undergoes; the destination of
        // an initialisation keeps whatever shape it was written with.
        //
        // **A reference binds to its referent**, so the question is the one about the referent. A `const char*`
        // argument against `const int&` is the same mistake as against `int`.
        let to = match target {
            ComputedType::Reference { to, .. } => &**to,
            other => other,
        };

        // **Identical is always convertible**, before anything else is asked.
        if &from == to {
            return Known::Yes(());
        }

        // **`void` is not a value.** An object cannot have it, so nothing converts *to* it and it converts to
        // nothing — written before the arithmetic rule, which would otherwise call `void` an arithmetic type.
        if from.is_void() || to.is_void() {
            return Known::No;
        }

        match (&from, to) {
            // The standard conversions between arithmetic types, which are unconditional.
            (a, b) if a.is_arithmetic() && b.is_arithmetic() => Known::Yes(()),

            // Array-to-pointer and function-to-pointer. `decay` already did this, so a pair that arrives here with
            // one side an array did not come through `decay` — kept for a caller that built the types by hand.
            (ComputedType::Array { .. } | ComputedType::Function(_), ComputedType::Pointer(_)) => {
                Known::Yes(())
            }

            // **A pointer and a number are not interconvertible here.**
            (ComputedType::Pointer(_), b) if b.is_arithmetic() => Known::No,
            (a, ComputedType::Pointer(_)) if a.is_arithmetic() => Known::No,

            // **Two pointers to different *builtin* pointees do not convert.** Class-to-class stays `Unknown` (a
            // derived pointer converts), and a `void` pointee is decided by the arm below.
            (ComputedType::Pointer(from_pointee), ComputedType::Pointer(to_pointee)) => {
                let (from_core, from_qualified) = a_pointee_without_its_qualifiers(from_pointee);
                let (to_core, to_qualified) = a_pointee_without_its_qualifiers(to_pointee);
                let is_void = |type_of: &ComputedType| {
                    matches!(type_of, ComputedType::Primary(PrimaryType::Void))
                };
                if is_void(to_core)
                    && !is_void(from_core)
                    && !matches!(from_core, ComputedType::Function(_))
                {
                    // **`T*` to `void*` is a standard conversion** — and it is the conversion `malloc`, `free`,
                    // `memcpy`, `qsort` and every generic container in C is written with. The one thing a `void*`
                    // can get wrong is **dropping `const`**. A **function pointer** stays `Unknown`: the standard does
                    // not convert one to `void*`, POSIX does.
                    if from_qualified && !to_qualified {
                        Known::No
                    } else {
                        Known::Yes(())
                    }
                } else if is_void(from_core) || is_void(to_core) {
                    // **`void*` to `T*`** — C converts it implicitly and C++ needs a cast. This relation does not
                    // know which language it is answering for, so it declines.
                    Known::Unknown(sema::symbol::UnknownReason::UnknownType(Box::from(
                        "a conversion through `void*` is not decided here",
                    )))
                } else if from_core == to_core {
                    // **Qualification is the one difference that converts**: `char*` → `const char*` is implicit, the
                    // other direction is not (it drops the `const`).
                    if from_qualified && !to_qualified {
                        Known::No
                    } else {
                        Known::Yes(())
                    }
                } else if let (
                    ComputedType::Array {
                        of: from_element, ..
                    },
                    ComputedType::Array { of: to_element, .. },
                ) = (from_core, to_core)
                {
                    // **Two arrays are one shape only when their elements are.** There is no array covariance.
                    let (from_element, _) = a_pointee_without_its_qualifiers(from_element);
                    let (to_element, _) = a_pointee_without_its_qualifiers(to_element);
                    if matches!(from_element, ComputedType::Primary(_))
                        && matches!(to_element, ComputedType::Primary(_))
                    {
                        Known::No
                    } else {
                        Known::Unknown(sema::symbol::UnknownReason::UnknownType(Box::from(
                            "a conversion between two arrays of named elements is not decided here",
                        )))
                    }
                } else if matches!(from_core, ComputedType::Primary(_))
                    && matches!(to_core, ComputedType::Primary(_))
                {
                    // **Both pointees builtin, or no answer.** A `Named` pointee is a class *or an alias this layer
                    // has not substituted*, and comparing it with a builtin is a guess about a name rather than
                    // about a type.
                    Known::No
                } else {
                    Known::Unknown(sema::symbol::UnknownReason::UnknownType(Box::from(
                        "a conversion between two class pointers is a hierarchy question",
                    )))
                }
            }

            _ => Known::Unknown(sema::symbol::UnknownReason::UnknownType(Box::from(
                "a conversion between these two types is not decided by their shapes",
            ))),
        }
    }

    /// Is this a template parameter, or does it *contain* one anywhere?
    ///
    /// The predicate a caller uses to tell "the answer is not known yet" from "the answer is not here": a type
    /// holding a template parameter is one that only instantiation can finish, and this analysis does not instantiate.
    pub fn depends_on_a_parameter(&self) -> bool {
        match self {
            ComputedType::TemplateParameter(_) => true,
            ComputedType::Value(_) => false,
            ComputedType::Generic(generic) => generic
                .arguments
                .iter()
                .any(ComputedType::depends_on_a_parameter),
            ComputedType::Pointer(to) | ComputedType::Pack(to) => to.depends_on_a_parameter(),
            ComputedType::Reference { to, .. } | ComputedType::ElaboratedRecord { of: to, .. } => {
                to.depends_on_a_parameter()
            }
            ComputedType::Qualified(qualified) => qualified.of.depends_on_a_parameter(),
            ComputedType::Array { of, .. } => of.depends_on_a_parameter(),
            ComputedType::Function(function) => {
                function.returns.depends_on_a_parameter()
                    || function
                        .parameters
                        .iter()
                        .any(ComputedType::depends_on_a_parameter)
            }
            ComputedType::Primary(_) | ComputedType::Named(_) => false,
        }
    }

    /// **This type with the template parameters in `substitutions` replaced** — the one operation that makes a
    /// member of a class template answerable.
    ///
    /// `std::vector<T>::size_type` with `T = int` is `std::size_t`, and the substitution is by **name**: the
    /// parameters of a class template are a fixed list, the arguments are written at the use, and the pairing between
    /// them is positional. This is not instantiation — no body is re-read, no overload is chosen, no dependent name
    /// is resolved.
    ///
    /// * a parameter that appears **inside an expression** (`T::value_type`, `decltype(sizeof(T))`) is substituted as
    ///   a name and not evaluated;
    /// * a **dependent** name (`typename T::value_type`) has nothing to substitute *into* until `T` is known, and
    ///   this returns it unchanged — see [`ComputedType::depends_on_a_parameter`];
    /// * a **partial** substitution is the ordinary case: `std::pair<T, int>` with `T` unknown substitutes the
    ///   `int`, which is what makes `second` answerable and `first` not.
    pub fn substituted<N: AsRef<str>>(
        &self,
        substitutions: &TypeSubstitutions<'_, N>,
    ) -> ComputedType {
        match self {
            // **A name that is in the parameter list *is* the parameter**, and this arm is why the substitution can be
            // done at all for a member read out of a header: `template <class _Ty> struct vector { _Ty& front; };`
            // writes `_Ty` and spells it exactly like a class name — what makes it a parameter is the list it was
            // declared in.
            ComputedType::Named(name) => substitutions
                .get(name)
                .cloned()
                .unwrap_or_else(|| self.clone()),
            ComputedType::Value(_) => self.clone(),
            // **A template-template parameter is the *head* of a generic, not one of its arguments.** The alias
            // `template <template <typename> class C, typename T> using MadeOf = C<T>;` parses `C<T>` as a generic
            // named `C`, and the pairing `C = Store` has to replace that head: the textual substitution this
            // replaced used to rewrite the name in the spelling, and reading the tree structurally means doing the
            // same here — the binding is the type `Store<int>` once these arguments are appended.
            ComputedType::Generic(generic) => {
                if let Some(concrete) = substitutions.get(generic.name.as_str()) {
                    let arguments: Vec<ComputedType> = generic
                        .arguments
                        .iter()
                        .map(|argument| argument.substituted(substitutions))
                        .collect();
                    return match concrete {
                        ComputedType::Named(name) => ComputedType::named(name.clone(), arguments),
                        ComputedType::Generic(head) => {
                            ComputedType::Generic(Arc::new(GenericType {
                                name: head.name.clone(),
                                arguments: head
                                    .arguments
                                    .iter()
                                    .cloned()
                                    .chain(arguments)
                                    .collect(),
                            }))
                        }
                        // A parameter paired with something that is not a template has no head to put the
                        // arguments on; the honest answer is what it was paired with.
                        concrete => concrete.clone(),
                    };
                }
                ComputedType::Generic(Arc::new(GenericType {
                    name: generic.name.clone(),
                    arguments: generic
                        .arguments
                        .iter()
                        .map(|argument| argument.substituted(substitutions))
                        .collect(),
                }))
            }
            ComputedType::TemplateParameter(name) => substitutions
                .get(name)
                .cloned()
                .unwrap_or_else(|| self.clone()),
            ComputedType::Pointer(to) => {
                ComputedType::Pointer(Arc::new(to.substituted(substitutions)))
            }
            ComputedType::Reference { to, rvalue } => ComputedType::Reference {
                to: Arc::new(to.substituted(substitutions)),
                rvalue: *rvalue,
            },
            ComputedType::Array { of, extent } => ComputedType::Array {
                of: Arc::new(of.substituted(substitutions)),
                extent: extent.clone(),
            },
            ComputedType::Function(function) => ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(function.returns.substituted(substitutions)),
                parameters: function
                    .parameters
                    .iter()
                    .map(|parameter| parameter.substituted(substitutions))
                    .collect(),
            })),
            ComputedType::Pack(of) => ComputedType::Pack(Arc::new(of.substituted(substitutions))),
            ComputedType::Qualified(qualified) => {
                ComputedType::Qualified(Arc::new(QualifiedType {
                    of: Arc::new(qualified.of.substituted(substitutions)),
                    is_const: qualified.is_const,
                    is_volatile: qualified.is_volatile,
                }))
            }
            // **The tag stays where it was written.** Substituting a name inside `struct point` is not the ordinary
            // case (a record's name is not a template parameter), and keeping the wrapper is the structural rule.
            ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.substituted(substitutions)),
            },
            ComputedType::Primary(_) => self.clone(),
        }
    }
}

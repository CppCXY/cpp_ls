//! **What a type is**, as a shape rather than as a spelling.
//!
//! Everything around this module used to speak about types in `String`s: a declaration recorded the type it was
//! written with, a member access asked a class by the spelling it read, and the inference layer built answers by
//! cutting and pasting those strings (`pointee_type_name`, `element_type_name`, `auto_substituted`). That works
//! while a type is one word and comes apart the moment it is not — and it comes apart **silently**, because the
//! failure mode is a `String` that looks like a type and is not one:
//!
//! ```text
//! std::map<std::string, int>   handed to a class query whole              → nothing declares `std::map<std::string, int>`
//! _Cont>                       a template argument whose cut went wrong   → nothing declares `_Cont>`
//! const [[nodiscard]] …        attributes and specifiers left in          → not a type at all
//! ```
//!
//! # The shape is modelled, the spelling is carried
//!
//! ```text
//! Type::Builtin { spelling }          `int`, `unsigned long long`, `bool`
//! Type::Named { name, arguments }     `Widget`, `std::vector<int>`, `T`
//! Type::TemplateParameter { name }    `T` in a context where nothing has said what it stands for
//! Type::ElaboratedRecord { tag, of }  `struct point`, `union value` — C's tag, kept on the type
//! Type::Pointer { to }                `Widget*`
//! Type::Reference { to, rvalue }      `Widget&`, `Widget&&`
//! Type::Array { of, extent }          `int[4]`, `int[]`
//! Type::Function { returns, … }       `int(int)`, `int (*)(int)`
//! Type::Pack { of }                   `Args...`
//! Type::Qualified { of, .. }              `const Widget`, `volatile int`
//! ```
//!
//! Three of those exist for reasons worth stating, because each replaced a bug rather than a gap:
//!
//! * **`Named` carries a name without its arguments** and the arguments beside it, which is the one distinction a
//!   member query needs: `std::vector<int>` is a *type*, `std::vector` is the *class* whose members it has, and a
//!   query handed the first answered "nothing declares it" — true, and useless.
//! * **`Builtin` is separate from `Named`** so that `int` is not a class called `int`. Reading it as a name made a
//!   member access on an `int` ask the index for a class by that name and report *"not declared here"*, which a
//!   reader takes as "this class is missing" rather than "this is not a class".
//! * **`Qualified` is a wrapper** rather than a flag, because a qualifier belongs to the type it is written on:
//!   `const Widget*` and `Widget* const` are the same three words in two places and two different types, and only
//!   the position tells them apart.
//!
//! The **spelling** is kept for two reasons, and "why not intern everything" is the obvious question:
//!
//! * a consumer shows the type to a user, and the answer must be *what the file wrote* — `std::size_t` and
//!   `unsigned long long` are one type and two different things to read, and this layer is not entitled to rewrite
//!   a file's own spelling;
//! * an **alias** is a name, not a definition: `using Int = int;` makes `Int` a type whose structure this layer does
//!   not have unless it resolves the alias, which is the index's job and a separate question.
//!
//! So the structure is what is *modelled* — enough to ask "what does this type name", "what does a `*` do to it",
//! "what are its template arguments" — and the spelling is what is *carried*. Equality is by spelling, which is the
//! honest rule for a layer that does not resolve aliases: two spellings that mean one type are two answers here.
//!
//! # The two ways in
//!
//! ```text
//! type_of_declaration(specifiers, declarator, name)   the syntax: what a declaration wrote
//! parse_type_spelling("std::vector<int>")             the text: what a `DeclFact` recorded on disk
//! ```
//!
//! Both are needed and neither can replace the other: a declaration in the file being edited has syntax and no
//! need of a spelling, while a declaration the *index* holds is a `String` whose file is not even open. The parser
//! guarantees exactly one thing — [`Type::class_name`] — because everything else it could get wrong is recoverable
//! and a wrong class name is not.
//!
//! # What this deliberately does not do
//!
//! No alias resolution, no template instantiation, no `typedef` chasing, no overload resolution. Each of those is a
//! query against the index and belongs where the index is; this module is the shape they are asked about. What it
//! *does* offer towards them is [`Type::substituted`], which pairs a class template's parameters with the arguments
//! a use wrote — the operation an instantiation would start from, and the one that makes
//! `std::vector<T>::size_type` answerable once `T` is known.

use crate::sema;
use cpp_parser::CppArrayType;
use cpp_parser::CppDeclaration;
use cpp_parser::CppDeclarator;
use cpp_parser::CppInitDeclarator;
use cpp_parser::CppNameExpr;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::CppPointerType;
use cpp_parser::CppTemplateParam;
use cpp_parser::CppTypeId;
use cpp_parser::SourceRange;
use cpp_parser::source_range;
use cpp_parser::subtree_text_spaced;
use cpp_parser::typed_descendants;
use std::fmt;
use std::sync::Arc;

use cpp_parser::CppAstNode;
use cpp_parser::{CppSyntaxKind, CppSyntaxNode};

/// **The first two non-whitespace characters of a node's text**, or `None` when there are fewer.
///
/// `node.text().to_string().trim_start().starts_with("(*")` copied the whole declarator — a type with template
/// arguments can be hundreds of bytes — to compare two characters, once per function declaration of every file. The
/// question is answered from the tree's own chunks here, with no string at all.
fn first_two_written(node: &CppSyntaxNode) -> Option<(char, char)> {
    let text = node.text();
    let mut offset = 0u32;
    let mut first = None;
    while offset < u32::from(text.len()) {
        let ch = text.char_at(offset.into())?;
        offset += ch.len_utf8() as u32;
        if ch.is_whitespace() {
            continue;
        }
        match first {
            None => first = Some(ch),
            Some(f) => return Some((f, ch)),
        }
    }
    None
}

/// **The node's text, trimmed, in one allocation.** `text().to_string().trim().to_string()` copied the node twice for
/// every declaration that reads a written spelling, and the second copy is only needed when there is something to trim.
fn written_trimmed(node: &CppSyntaxNode) -> String {
    let text = node.text().to_string();
    let trimmed = text.trim();
    if trimmed.len() == text.len() {
        text
    } else {
        trimmed.to_owned()
    }
}

/// A type inside a type, **shared rather than owned**.
///
/// Every compound type is a tree, and inference walks that tree constantly: a `substituted`, a `decay`, a
/// `pointee`, a `class_name` — each one asks about the inside of a type and each one produces a new type. With an
/// owned child (`TypeOf`) every one of those is a **deep clone of a tree**, so asking "what is `std::map<K,
/// V>::value_type`" clones the whole spelling of `K` and `V` to look at it, and a chain of member accesses clones
/// it once per link. The cost is invisible in a test with three identifiers and dominant in a header where the
/// same type is asked about a thousand times.
///
/// [`Arc`] makes the clone a refcount bump, and it buys three things that matter more than the atomic:
///
/// ```text
/// 1. a sub-type can be handed out        `fn inner(&self) -> TypeOf<Type>` returns a handle, not a copy
/// 2. one spelling is one allocation      `std::string` built a thousand times is one allocation, not a thousand
/// 3. nothing is mutated through it       `Arc` has no `get_mut` in safe code, so a type is a value
/// ```
///
/// The third is not a consolation prize: a type that could be mutated in place is a cache key that can change
/// under a map, and this layer hashes types. It is [`Arc`] rather than `Rc` because the index is shared between
/// the LSP's reader threads — a type crossing a thread boundary is the ordinary case here, not an exotic one.
pub type TypeOf = Arc<Type>;

/// **A type, as a shape.** See the module documentation for why the spelling is carried beside it.
/// **The qualifiers written on a type** — `const`, `volatile`, or both.
///
/// A wrapper on [`Type::Qualified`] recorded only *that* a type was qualified, so every spelling came out `const`:
/// `volatile S v; auto x = v;` typed `x` as `const S`, and `int f() volatile` was read as a `const` member function —
/// a different overload (`docs/worklog.md` P1-3). The two are separate bits because they are separate
/// questions: `volatile` says every access is an observable side effect, `const` says assignment is not allowed, and a
/// member list can hold `f()`, `f() const` and `f() volatile` at once.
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
/// ([`Type::ElaboratedRecord`]) rather than passed beside it, so a query that materializes a fact's type still has
/// the evidence and no consumer reads a spelling for it.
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
    /// `class`, `enum` and `typename` are elaborated specifiers too, and none of them is a C record tag: a `class`
    /// is C++, an `enum` is arithmetic in C, and `typename` is a disambiguator.
    pub fn of_a_word(word: &str) -> Option<RecordTag> {
        match word {
            "struct" => Some(RecordTag::Struct),
            "union" => Some(RecordTag::Union),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Type {
    /// A builtin: `int`, `void`, `unsigned long long`, `decltype(auto)`.
    Builtin {
        spelling: String,
    },
    /// A name, with the template arguments it was written with — `Widget`, `std::vector<int>`, `T`.
    ///
    /// Declared separately from [`Type::TemplateParameter`] because the difference is a *fact about the context*
    /// rather than about the text: `T` inside `template <class T> class vector` is a parameter, and `T` in a file
    /// that has a `struct T` is a class. This variant is the reading that does not know yet; a caller that has the
    /// template parameter list in hand says so, and [`Type::TemplateParameter`] is that answer.
    Named {
        name: String,
        arguments: Vec<Type>,
    },
    /// A template parameter written where nothing has said what it stands for: the `T` of a template body.
    TemplateParameter {
        name: String,
    },
    /// **A C record written with its tag**: `struct point`, `union value`.
    ///
    /// The keyword is the evidence that a name denotes a record rather than a `typedef` of something else, and that
    /// evidence is not recoverable from [`Type::Named`] — `typedef int point;` writes one. The wrapper is
    /// **transparent to the type relation and to class questions** (`struct point` and `point` are one shape to
    /// everything except display), and the one consumer that reads the tag is the C conversion rule in
    /// [`crate::sema::convert`].
    ///
    /// `enum` is not one of these: see [`RecordTag`].
    ElaboratedRecord {
        tag: RecordTag,
        of: TypeOf,
    },
    Pointer {
        to: TypeOf,
    },
    Reference {
        to: TypeOf,
        /// `&&` rather than `&`. Kept apart because it is the one difference deduction turns on — see
        /// `a_forwarding_reference_is_not_deduced`, which is the rule this field exists for.
        rvalue: bool,
    },
    Array {
        of: TypeOf,
        /// `Some(4)` for `int[4]`, `None` for `int[]`.
        extent: Option<usize>,
    },
    /// A function type: what it returns, and how many parameters it takes.
    Function {
        returns: TypeOf,
        parameters: Vec<Type>,
    },
    /// A `pack`: `Args...` — a template parameter that stands for several arguments.
    Pack {
        of: TypeOf,
    },
    /// **A qualified type**: `const Widget`, `volatile int`.
    ///
    /// A wrapper rather than a flag on every variant, because a qualifier belongs to *the type it is written on*
    /// and the position is the whole of its meaning: `const Widget*` is a pointer to a const Widget and
    /// `Widget* const` is a const pointer, the same words in a different place, and the operators between them are
    /// what tells the two apart. A wrapper is also the shape a peel can build at the moment it knows which type the
    /// qualifier was written on, which is exactly when it reads it.
    Qualified {
        of: TypeOf,
        qualifiers: Qualifiers,
    },
}

/// **A pointee without its qualifiers**, and whether it had any — the shape a pointer-conversion question asks.
///
/// `const char*` is a pointer to a *qualified* `char`, and the qualification is the whole difference between that and
/// `char*`: the first converts to the second and not the other way. Nothing else about a pointee is peeled here.
fn a_pointee_without_its_qualifiers(type_of: &TypeOf) -> (&Type, bool) {
    let mut current: &Type = type_of;
    let mut qualified = false;
    while let Type::Qualified { of, .. } = current {
        qualified = true;
        current = of;
    }
    (current, qualified)
}

/// **Does this type write a C record's tag anywhere in it?** — the cheap test that keeps the relation below from
/// rebuilding a type that carries none, which is nearly every type in a C++ project.
fn has_an_elaborated_record(type_of: &Type) -> bool {
    match type_of {
        Type::ElaboratedRecord { .. } => true,
        Type::Named { arguments, .. } => arguments.iter().any(has_an_elaborated_record),
        Type::Pointer { to } | Type::Pack { of: to } => has_an_elaborated_record(to),
        Type::Reference { to, .. } | Type::Qualified { of: to, .. } => has_an_elaborated_record(to),
        Type::Array { of, .. } => has_an_elaborated_record(of),
        Type::Function {
            returns,
            parameters,
        } => has_an_elaborated_record(returns) || parameters.iter().any(has_an_elaborated_record),
        Type::Builtin { .. } | Type::TemplateParameter { .. } => false,
    }
}

/// **This type with C's record tags stripped** — the shape the conversion relation compares.
///
/// The tag is evidence about *what a name denotes*, not a different structure. Before [`Type::ElaboratedRecord`]
/// existed the declaration reader dropped the keyword before a type ever reached the algebra, so the relation is kept
/// exactly as it was by removing the wrapper here rather than teaching every arm about it. The one consumer that
/// needs the tag — C's record rule — reads it *before* asking this relation, in
/// [`crate::sema::convert::conversion_to`].
///
/// Only called when [`has_an_elaborated_record`] is true, so a type with no tag is never rebuilt.
fn without_elaborated_records(type_of: &Type) -> Type {
    match type_of {
        Type::ElaboratedRecord { of, .. } => without_elaborated_records(of),
        Type::Named { name, arguments } => Type::Named {
            name: name.clone(),
            arguments: arguments.iter().map(without_elaborated_records).collect(),
        },
        Type::Pointer { to } => Type::Pointer {
            to: Arc::new(without_elaborated_records(to)),
        },
        Type::Reference { to, rvalue } => Type::Reference {
            to: Arc::new(without_elaborated_records(to)),
            rvalue: *rvalue,
        },
        Type::Array { of, extent } => Type::Array {
            of: Arc::new(without_elaborated_records(of)),
            extent: *extent,
        },
        Type::Function {
            returns,
            parameters,
        } => Type::Function {
            returns: Arc::new(without_elaborated_records(returns)),
            parameters: parameters.iter().map(without_elaborated_records).collect(),
        },
        Type::Pack { of } => Type::Pack {
            of: Arc::new(without_elaborated_records(of)),
        },
        Type::Qualified { of, qualifiers } => Type::Qualified {
            of: Arc::new(without_elaborated_records(of)),
            qualifiers: *qualifiers,
        },
        Type::Builtin { .. } | Type::TemplateParameter { .. } => type_of.clone(),
    }
}

impl Type {
    pub fn builtin(spelling: impl Into<String>) -> Type {
        Type::Builtin {
            spelling: spelling.into(),
        }
    }

    pub fn named(name: impl Into<String>) -> Type {
        Type::Named {
            name: name.into(),
            arguments: Vec::new(),
        }
    }

    /// **The class this type names**, for a caller about to ask a class question — a member list, a base chain.
    ///
    /// This is the method the whole module exists for. `std::vector<int>` is a *type* and `std::vector` is the
    /// *class* whose members it has; a query that was handed the first and wanted the second answered "nothing
    /// declares `std::vector<int>`" — which is true and useless.
    ///
    /// `None` for a type that names no class: a builtin, a pointer (the caller decays first — see
    /// [`Type::decay`]), an array, a function, a template parameter. A reference **is** transparent here: C++ says
    /// `r.size` on a `Widget&` is a member of `Widget`, and the reference is the binding's business, not the
    /// member's.
    pub fn class_name(&self) -> Option<&str> {
        match self {
            Type::Named { name, .. } if !name.is_empty() => Some(name),
            // A reference and a qualifier are both **transparent** to this question, and C++ is why: a member of a
            // `Widget&` is a member of `Widget`, and a member of a `const Widget` is a member of `Widget` — you
            // cannot assign to it, which is a fact about assignment and not about the class.
            Type::Reference { to, .. } | Type::Qualified { of: to, .. } => to.class_name(),
            // **C's tag is transparent too.** `struct point` and `point` name one record, and a member question goes
            // to the name; the tag is evidence about what the name *is*, which `sema::convert` reads, not a
            // different class.
            Type::ElaboratedRecord { of, .. } => of.class_name(),
            _ => None,
        }
    }

    /// The type's template arguments, when it has a name to hang them on.
    pub fn arguments(&self) -> &[Type] {
        match self {
            Type::Named { arguments, .. } => arguments,
            Type::Reference { to, .. } | Type::Qualified { of: to, .. } => to.arguments(),
            Type::ElaboratedRecord { of, .. } => of.arguments(),
            _ => &[],
        }
    }

    /// **Is the object this type describes `const`** — the question an overload choice asks.
    ///
    /// A qualifier and a reference are both looked through, and a pointer is not: `const Widget&` is a const object,
    /// `Widget&` is not, `const Widget*` is a *pointer* (which can be reassigned) to a const `Widget`. That is the
    /// same rule [`Type::class_name`] states for the class, and for the same reason: the qualifier belongs to the
    /// type it was written on.
    ///
    /// Measured on the type layer's own answers: `const std::string& s; s[0]` was answered `char&` where a compiler
    /// answers `const char&`, because the member list holds both `reference operator[]` and
    /// `const_reference operator[] const` and the choice was by name and arity only.
    pub fn is_const(&self) -> bool {
        match self {
            Type::Qualified { qualifiers, .. } => qualifiers.is_const(),
            Type::Reference { to, .. } => to.is_const(),
            _ => false,
        }
    }

    /// **Is the object this type describes `volatile`** — the same rule as [`Type::is_const`], and a separate bit
    /// because `volatile int` is neither a const object nor an unqualified one (`docs/worklog.md` P1-3).
    pub fn is_volatile(&self) -> bool {
        match self {
            Type::Qualified { qualifiers, .. } => qualifiers.is_volatile(),
            Type::Reference { to, .. } => to.is_volatile(),
            _ => false,
        }
    }

    /// The qualifiers this type was written with, when it was written with any.
    pub fn qualifiers(&self) -> Qualifiers {
        match self {
            Type::Qualified { qualifiers, .. } => *qualifiers,
            Type::Reference { to, .. } => to.qualifiers(),
            _ => Qualifiers::NONE,
        }
    }

    /// **What an expression of this type is when it is *used*** — the two conversions C++ applies before almost
    /// every operator.
    ///
    /// * an **lvalue-to-rvalue** conversion, which drops the top-level reference: `Widget& w` used as a value is a
    ///   `Widget`, and a member access on it is a member of `Widget` either way;
    /// * an **array-to-pointer** decay: `int arr[4]` used as a value is an `int*`, which is why `arr[0]` and
    ///   `p[0]` are the same question.
    ///
    /// Functions decay to function pointers, which is spelled rather than modelled — see [`Type::Function`], whose
    /// callers are a call (`f()`) and an address-of (`&f`), and neither of them needs the pointer.
    ///
    /// This is deliberately **not** applied by the reader: a declaration's type is what the declaration wrote
    /// (`int arr[4]` is an array), and the decay belongs to the use. A layer that decayed at the declaration
    /// would report `arr` as `int*`, which is a different declaration than the one the file has.
    /// # The decay is **one level**, and that is the rule rather than a simplification
    ///
    /// `int[2][3]` decays to a pointer to the element of the *outer* array, which is itself an array: `int[2]*`. An
    /// implementation that decayed the element too would answer `int**`, a different type — and the difference
    /// shows in what a subscript on it gives. It also shares the element rather than copying it, which is what
    /// [`Arc`] is there for.
    pub fn decay(&self) -> Type {
        match self {
            Type::Reference { to, .. } => to.decay(),
            Type::Array { of, .. } => Type::Pointer { to: Arc::clone(of) },
            // **A qualifier survives the decay**, because the thing it qualifies does: `const int arr[4]` used as a
            // value is a pointer to a const `int`. Dropping it here would make `const` disappear from exactly the
            // types a `auto p = &arr;` deduces.
            Type::Qualified { of, qualifiers } => Type::Qualified {
                of: Arc::new(of.decay()),
                qualifiers: *qualifiers,
            },
            other => other.clone(),
        }
    }

    /// **Can a value of this type initialise one of `target`?**
    ///
    /// The one relation the two type checks are made of — `int x = "three";` is an assignment and `f("three")` is a
    /// parameter, and both are the same question asked at a different place. Written once here so that they cannot
    /// disagree, which is the rule this crate keeps having to relearn: one question, one implementation.
    ///
    /// # Only what is certain
    ///
    /// `Known::Yes` and `Known::No` are answers; `Known::Unknown` is the absence of one, and a check reports only a
    /// definite `No` — see `sema::check`'s contract. So this relation is deliberately **partial**: it answers for the
    /// conversions the standard makes unconditionally and refuses to guess at everything that needs more of the
    /// program than two types.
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
    ///
    /// # Why a class is never an answer
    ///
    /// `std::string s = "x";` is a conversion *constructor* and `int n = widget;` may be a conversion *operator*, and
    /// neither is visible in the two types: the first needs the class's constructors and the second needs its
    /// members. Answering either from the spellings alone is the invented finding the check layer exists to avoid —
    /// and `std::string s = "x";` is the most ordinary line in modern C++.
    pub fn convertible_to(&self, target: &Type) -> sema::symbol::Known<()> {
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
        // build cannot bind to a non-const reference. Left `Unknown`, the overload ranking kept
        // `println(ostream&)` as a candidate for `println("…")` and the hover offered it as the call's meaning.
        // A **`const`** reference is left alone: there a temporary may be built, which is a class's constructors'
        // question and not this relation's.
        if let Type::Reference {
            to: referent,
            rvalue: false,
        } = target
            && matches!(from, Type::Pointer { .. })
            && matches!(**referent, Type::Named { .. })
        {
            return Known::No;
        }
        // **The target is not decayed**, and that is the whole of a measured false positive: MSVC's
        // `__msvc_formatter.hpp` declares `_CharT _Fill[]`, whose type is an **array** of a template parameter, and
        // decaying the target turned it into `_CharT*` — so `int` met "a pointer" and the relation answered `No` for
        // a pair it cannot decide at all. Array-to-pointer is a conversion the *source* undergoes; the destination
        // of an initialisation keeps whatever shape it was written with.
        //
        // **A reference binds to its referent**, so the question is the one about the referent. `void
        // push_back(const _Ty&)` instantiated at `int` declares `const int&`, and a `const char*` argument against
        // it is the same mistake as against `int` — but this relation had no arm for a `Reference` on the right and
        // answered `Unknown`, which is why `anotherVec.push_back("123131")` on a `std::vector<int>` was never
        // reported while the same mistake against a by-value `int` parameter was. Nothing is invented by the peel:
        // binding a value to a reference of a type it does not convert to is exactly what the language rejects.
        let to = match target {
            Type::Reference { to, .. } => &**to,
            other => other,
        };

        // **Identical is always convertible**, before anything else is asked: a spellings-equal pair needs no rule,
        // and this is what makes `int` to `int` and a pointer to its own type answer `Yes` rather than falling into
        // the "different pointee" case below.
        if &from == to {
            return Known::Yes(());
        }

        // **`void` is not a value.** An object cannot have it, so nothing converts *to* it and it converts to
        // nothing — written before the arithmetic rule, which would otherwise call `void` an arithmetic type and
        // answer `Yes` for `void x = 1;`.
        if from.is_void() || to.is_void() {
            return Known::No;
        }

        match (&from, to) {
            // The standard conversions between arithmetic types, which are unconditional.
            (a, b) if a.is_arithmetic() && b.is_arithmetic() => Known::Yes(()),

            // Array-to-pointer and function-to-pointer. `decay` already did this, so a pair that arrives here with
            // one side an array did not come through `decay` — kept for a caller that built the types by hand.
            (Type::Array { .. } | Type::Function { .. }, Type::Pointer { .. }) => Known::Yes(()),

            // **A pointer and a number are not interconvertible here.** A literal `0` is, and that is a fact about
            // the *value* rather than about the type this relation is handed — so it is `Unknown`'s neighbour rather
            // than its case: a caller that knows the initialiser was the literal `0` does not ask.
            (Type::Pointer { .. }, b) if b.is_arithmetic() => Known::No,
            (a, Type::Pointer { .. }) if a.is_arithmetic() => Known::No,

            // **Two pointers to different *builtin* pointees do not convert.** This one is decided by the shapes, which
            // is why it belongs here: no class hierarchy is involved, so `const char*` cannot become `FILE*` — and the
            // relation's silence made every pointer-taking overload a candidate for every pointer argument. Measured on
            // `std::println("…")`: `println(ostream&)` (a pointer does not bind to a non-const reference — the rule
            // above) and `println(FILE*)` (this rule) were offered as meanings of the call, while the one overload that
            // takes a format string was one candidate among three. Class-to-class stays `Unknown` (a derived pointer
            // converts), and a `void` pointee is decided by the arm below.
            (Type::Pointer { to: from_pointee }, Type::Pointer { to: to_pointee }) => {
                let (from_core, from_qualified) = a_pointee_without_its_qualifiers(from_pointee);
                let (to_core, to_qualified) = a_pointee_without_its_qualifiers(to_pointee);
                let is_void = |type_of: &Type| matches!(type_of, Type::Builtin { spelling } if spelling == "void");
                if is_void(to_core)
                    && !is_void(from_core)
                    && !matches!(from_core, Type::Function { .. })
                {
                    // **`T*` to `void*` is a standard conversion** — C11 6.3.2.3p1 and [conv.ptr] both say so — and
                    // it is the conversion `malloc`, `free`, `memcpy`, `qsort` and every generic container in C is
                    // written with: `takes_void_star(&number)` is correct code. The relation answered `Unknown` here,
                    // which was safe and left the one thing a `void*` can get wrong unreported: **dropping `const`**.
                    // `const char *p` into a `void *` is a discarded qualifier in both languages, and every compiler
                    // warns about it; measured on a C project of twenty-five files, `takes_void_star(constant)` was
                    // the one defect of its file that nothing reported.
                    //
                    // A **function pointer** stays `Unknown`: the standard does not convert one to `void*`, POSIX
                    // does, and a project using the second is not making a mistake.
                    if from_qualified && !to_qualified {
                        Known::No
                    } else {
                        Known::Yes(())
                    }
                } else if is_void(from_core) || is_void(to_core) {
                    // **`void*` to `T*`** — the other direction — is the language's own C/C++ split: C converts it
                    // implicitly and C++ needs a cast. This relation does not know which language it is answering
                    // for, so it declines; `int *p = malloc(n)` is left alone in a C file, as it must be.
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
                    Type::Array {
                        of: from_element, ..
                    },
                    Type::Array { of: to_element, .. },
                ) = (from_core, to_core)
                {
                    // **Two arrays are one shape only when their elements are.** `int (*)[4]` does not convert to
                    // `double (*)[4]` in either language — there is no array covariance — and the relation answered
                    // `Unknown` for every such pair because the two pointees are both `Array` and it compared their
                    // *names*. Measured on a C project: `double (*pointer)[4] = &int_values;` was silent, and gcc
                    // refuses it.
                    let (from_element, _) = a_pointee_without_its_qualifiers(from_element);
                    let (to_element, _) = a_pointee_without_its_qualifiers(to_element);
                    if matches!(from_element, Type::Builtin { .. })
                        && matches!(to_element, Type::Builtin { .. })
                    {
                        Known::No
                    } else {
                        Known::Unknown(sema::symbol::UnknownReason::UnknownType(Box::from(
                            "a conversion between two arrays of named elements is not decided here",
                        )))
                    }
                } else if matches!(from_core, Type::Builtin { .. })
                    && matches!(to_core, Type::Builtin { .. })
                {
                    // **Both pointees, or no answer.** A `No` here says "these two builtins are different types", and
                    // that is the only pair this relation can decide: a `Named` pointee is a class *or an alias this
                    // layer has not substituted*, and comparing it with a builtin is a guess about a name rather than
                    // about a type. Measured on `test_cpp`'s `strings.cpp`: `std::string_view::data()` answered
                    // `const value_type*` (its class declares `using const_pointer = const value_type*;`), so every
                    // `std::from_chars(text.data(), …)` was reported as *"this passes `text.data()` where
                    // `const char*` is declared"* — a false `param-type-check` on a call that is correct.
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

    /// Is this spelling one of the arithmetic types?
    /// **Is this `bool`** — the type a condition already is, and therefore not a conversion of anything.
    ///
    /// Asked through the qualifiers on purpose: `bool const flag = …; if (flag)` converts nothing, and the rule that
    /// asks this used to compare the *spelling* with `"bool"`, which a qualified type spells `bool const`.
    pub fn is_bool(&self) -> bool {
        match self {
            Type::Builtin { spelling } => spelling.as_str() == "bool",
            Type::Qualified { of, .. } => of.is_bool(),
            _ => false,
        }
    }

    pub fn is_arithmetic(&self) -> bool {
        match self {
            Type::Builtin { spelling } => !matches!(spelling.as_str(), "void" | "decltype(auto)"),
            Type::Qualified { of, .. } => of.is_arithmetic(),
            _ => false,
        }
    }

    /// Is this `void` — the incomplete type no object can have?
    pub fn is_void(&self) -> bool {
        match self {
            Type::Builtin { spelling } => spelling == "void",
            Type::Qualified { of, .. } => of.is_void(),
            _ => false,
        }
    }

    /// The type a `*` on this one gives: the pointee, for a pointer or an array — **as a shared handle**, because
    /// the pointee is already an allocation inside this type and a caller asking for it is looking at it rather
    /// than taking it away.
    ///
    /// `None` for everything else, **including a reference**: a reference has no `operator*`, and the reason a
    /// caller wants a pointee is to apply one. `Type::Reference` is seen through by [`Type::class_name`] and
    /// [`Type::decay`], where C++ does see through it, and not here, where it does not. Nor for a `Named` type that
    /// has an `operator*` of its own — that needs the class's members and therefore the index. A caller that gets
    /// `None` has an ill-formed `*` **or** a class this layer cannot look inside, and those are the same answer at
    /// this level.
    pub fn pointee(&self) -> Option<TypeOf> {
        match self {
            Type::Pointer { to } | Type::Array { of: to, .. } => Some(Arc::clone(to)),
            // **A qualifier is transparent here too**, and C++ is again why: `*p` on a `const Widget*` gives a
            // `const Widget`, which is the pointee. Only the operators are peeled.
            Type::Qualified { of, .. } => of.pointee(),
            _ => None,
        }
    }

    /// Is this a template parameter, or does it *contain* one anywhere?
    ///
    /// The predicate a caller uses to tell "the answer is not known yet" from "the answer is not here": a type
    /// holding a template parameter is one that only instantiation can finish, and this analysis does not
    /// instantiate. It is a fact about the type rather than about a position, which is what makes it cheap enough
    /// to ask before every index query.
    pub fn depends_on_a_parameter(&self) -> bool {
        match self {
            Type::TemplateParameter { .. } => true,
            Type::Named { arguments, .. } => arguments.iter().any(Type::depends_on_a_parameter),
            Type::Pointer { to }
            | Type::Reference { to, .. }
            | Type::Pack { of: to }
            | Type::Qualified { of: to, .. }
            | Type::ElaboratedRecord { of: to, .. } => to.depends_on_a_parameter(),
            Type::Array { of, .. } => of.depends_on_a_parameter(),
            Type::Function {
                returns,
                parameters,
            } => {
                returns.depends_on_a_parameter()
                    || parameters.iter().any(Type::depends_on_a_parameter)
            }
            Type::Builtin { .. } => false,
        }
    }

    /// **This type with the template parameters in `substitutions` replaced** — the one operation that makes a
    /// member of a class template answerable.
    ///
    /// `std::vector<T>::size_type` with `T = int` is `std::size_t`, and the substitution is by **name**: the
    /// parameters of a class template are a fixed list, the arguments are written at the use, and the pairing
    /// between them is positional. This is not instantiation — no body is re-read, no overload is chosen, no
    /// dependent name is resolved — and the limits are worth stating rather than discovering:
    ///
    /// * a parameter that appears **inside an expression** (`T::value_type`, `decltype(sizeof(T))`) is
    ///   substituted as a name and not evaluated: the first is answered because it is a named type, the second is
    ///   not a type at all and was refused when it was read;
    /// * a **dependent** name (`typename T::value_type`) has nothing to substitute *into* until `T` is known, and
    ///   this returns it unchanged — see [`Type::depends_on_a_parameter`], which is how a caller avoids asking a
    ///   question whose answer this cannot be;
    /// * a **partial** substitution is the ordinary case: `std::pair<T, int>` with `T` unknown substitutes the
    ///   `int`, which is what makes `second` answerable and `first` not.
    pub fn substituted<N: AsRef<str>>(&self, substitutions: &TypeSubstitutions<'_, N>) -> Type {
        match self {
            // **A name that is in the parameter list *is* the parameter**, and this arm is why the substitution can
            // be done at all for a member read out of a header. A template parameter is not a kind of type that a
            // reader can recognise from the text: `template <class _Ty> struct vector { _Ty& front; };` writes
            // `_Ty` and spells it exactly like a class name, because at that point it *is* one — what makes it a
            // parameter is the list it was declared in, and that list belongs to the class rather than to the
            // member. So the pairing is asked, by name, and an empty list means the name is an ordinary class.
            //
            // A class genuinely called `_Ty`, used inside a class template whose parameters are named `_Ty`, would
            // be substituted wrongly. That is not a readable program (the parameter hides the class inside its own
            // body — C++ would resolve it to the parameter too), so this is the language's rule rather than a
            // guess, and getting it wrong in the other direction costs every member of every standard container.
            Type::Named { name, arguments } => {
                if arguments.is_empty()
                    && let Some(argument) = substitutions.get(name)
                {
                    return argument.clone();
                }

                Type::Named {
                    name: name.clone(),
                    arguments: arguments
                        .iter()
                        .map(|argument| argument.substituted(substitutions))
                        .collect(),
                }
            }
            Type::TemplateParameter { name } => substitutions
                .get(name)
                .cloned()
                .unwrap_or_else(|| self.clone()),
            Type::Pointer { to } => Type::Pointer {
                to: Arc::new(to.substituted(substitutions)),
            },
            Type::Reference { to, rvalue } => Type::Reference {
                to: Arc::new(to.substituted(substitutions)),
                rvalue: *rvalue,
            },
            Type::Array { of, extent } => Type::Array {
                of: Arc::new(of.substituted(substitutions)),
                extent: *extent,
            },
            Type::Function {
                returns,
                parameters,
            } => Type::Function {
                returns: Arc::new(returns.substituted(substitutions)),
                parameters: parameters
                    .iter()
                    .map(|parameter| parameter.substituted(substitutions))
                    .collect(),
            },
            Type::Pack { of } => Type::Pack {
                of: Arc::new(of.substituted(substitutions)),
            },
            Type::Qualified { of, qualifiers } => Type::Qualified {
                of: Arc::new(of.substituted(substitutions)),
                qualifiers: *qualifiers,
            },
            // **The tag stays where it was written.** Substituting a name inside `struct point` is not the ordinary
            // case (a record's name is not a template parameter), and keeping the wrapper is the structural rule:
            // the keyword is part of how the type was written, not of the name it was written on.
            Type::ElaboratedRecord { tag, of } => Type::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.substituted(substitutions)),
            },
            Type::Builtin { .. } => self.clone(),
        }
    }
    /// **This type with one name in it replaced** — `value_type&` with `value_type` = `char` is `char&`.
    ///
    /// The companion of [`Type::substituted`], and the difference is what is being replaced: that one replaces a
    /// *template parameter* by the argument a use paired with it, this one replaces a name by whatever that name
    /// turned out to mean. Both walk the same structure for the same reason — spellings cannot be edited as text —
    /// and the walk is the whole point here: `value_type&` is not a bare name, so a reader that only ever looked at
    /// whole spellings stopped one step short of the answer.
    ///
    /// Measured, in MSVC's `<xstring>`: `back()` returns `reference`, which is `value_type&`, which is `_Ty&`,
    /// which is `char&` for a `std::string`. Every step is a member alias of the same class, and every step after
    /// the first is the **base** of a type rather than the whole of it.
    ///
    /// The operators around the name stay where they are, which is the language's rule: `value_type&` with
    /// `value_type` = `_Ty*` is `_Ty*&` — a reference to a pointer — and dropping either would answer a different
    /// type. A name carrying template arguments of its own (`value_type<int>`) is deliberately **not** replaced:
    /// the arguments would have to be substituted into the replacement, and a member alias of a class this walk is
    /// about is not a template in any case it exists for.
    pub fn replacing(&self, name: &str, with: &Type) -> Type {
        match self {
            Type::Named {
                name: found,
                arguments,
            } if arguments.is_empty() && found == name => with.clone(),
            Type::Named {
                name: found,
                arguments,
            } => Type::Named {
                name: found.clone(),
                arguments: arguments
                    .iter()
                    .map(|argument| argument.replacing(name, with))
                    .collect(),
            },
            Type::TemplateParameter { .. } | Type::Builtin { .. } => self.clone(),
            Type::Pointer { to } => Type::Pointer {
                to: Arc::new(to.replacing(name, with)),
            },
            Type::Reference { to, rvalue } => Type::Reference {
                to: Arc::new(to.replacing(name, with)),
                rvalue: *rvalue,
            },
            Type::Array { of, extent } => Type::Array {
                of: Arc::new(of.replacing(name, with)),
                extent: *extent,
            },
            Type::Function {
                returns,
                parameters,
            } => Type::Function {
                returns: Arc::new(returns.replacing(name, with)),
                parameters: parameters
                    .iter()
                    .map(|parameter| parameter.replacing(name, with))
                    .collect(),
            },
            Type::Pack { of } => Type::Pack {
                of: Arc::new(of.replacing(name, with)),
            },
            Type::Qualified { of, qualifiers } => Type::Qualified {
                of: Arc::new(of.replacing(name, with)),
                qualifiers: *qualifiers,
            },
            // The tag travels with the name it was written on — see [`Type::substituted`].
            Type::ElaboratedRecord { tag, of } => Type::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.replacing(name, with)),
            },
        }
    }
}

impl fmt::Display for Type {
    /// The type **as a file would write it**, which is what a consumer shows: the spelling each part was read
    /// with, put back together in the order the syntax wrote it.
    /// This is a writer for a human, not a parser's inverse: `int* const` and `const int*` differ by which side
    /// the `const` was on, and that difference is in the spelling of the parts rather than in the shape. Where
    /// this layer *does* know better than the source — a class named by a template's arguments — it still writes
    /// what the source wrote, because a consumer comparing the answer against the file is the ordinary case.
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::Builtin { spelling } => write!(out, "{spelling}"),
            Type::TemplateParameter { name } => write!(out, "{name}"),
            Type::Named { name, arguments } => {
                write!(out, "{name}")?;
                if !arguments.is_empty() {
                    write!(out, "<")?;
                    for (at, argument) in arguments.iter().enumerate() {
                        if at > 0 {
                            write!(out, ", ")?;
                        }
                        write!(out, "{argument}")?;
                    }
                    write!(out, ">")?;
                }
                Ok(())
            }
            // **The tag is written back**, because that is what the file wrote: the relation treats `struct point`
            // and `point` as one shape, while a hover or a message is owed the file's own spelling. `of` is a base,
            // so a pointer written around it (`struct point*`) comes out as the same words in the same order.
            Type::ElaboratedRecord { tag, of } => write!(out, "{} {of}", tag.word()),
            Type::Pointer { to } => write!(out, "{to}*"),
            Type::Reference { to, rvalue } => {
                if *rvalue {
                    write!(out, "{to}&&")
                } else {
                    write!(out, "{to}&")
                }
            }
            Type::Array { of, extent } => match extent {
                Some(size) => write!(out, "{of}[{size}]"),
                None => write!(out, "{of}[]"),
            },
            // **A pointer or an array in the return position needs its parentheses**, and they go around the
            // *declarator* rather than around the whole type: `void (*)(int)` is a pointer to a function, while
            // `(void*)(int)` and `void*(int)` read as a function returning a pointer — the one mistake this reader
            // is written not to make. The language's rule is that a declarator's operators bind in the order they are
            // parenthesised, so writing the shape back has to put the parentheses in the same place.
            Type::Function {
                returns,
                parameters,
            } => {
                match &**returns {
                    pointer @ Type::Pointer { .. } => write!(out, "{}", pointer.as_a_declarator())?,
                    array @ Type::Array { .. } => write!(out, "{}", array.as_a_declarator())?,
                    other => write!(out, "{other}")?,
                }
                write!(out, "(")?;
                for (at, parameter) in parameters.iter().enumerate() {
                    if at > 0 {
                        write!(out, ", ")?;
                    }
                    write!(out, "{parameter}")?;
                }
                write!(out, ")")
            }
            Type::Pack { of } => write!(out, "{of}..."),
            // `const Widget`, in the position the file wrote it — which is what makes `const Widget*` and
            // `Widget* const` two different answers here rather than one.
            Type::Qualified { of, qualifiers }
                if matches!(**of, Type::Pointer { .. } | Type::Array { .. }) =>
            {
                write!(out, "{of}{}", qualifiers.trailing_words())
            }
            Type::Qualified { of, qualifiers } => {
                write!(out, "{}{of}", qualifiers.leading_words())
            }
        }
    }
}

impl Type {
    /// **This type written the way a declarator writes it** — the shape `void (*)(int)` needs, and nothing else
    /// does.
    ///
    /// A pointer or an array in the return position of a function type is the one place this layer has to write
    /// parentheses: `void*(int)` reads as a function *returning* a pointer, which is a different type. The
    /// parentheses go around the **declarator** rather than around the type — `void (*)(int)`, not `(void*)(int)` —
    /// because that is where a name would stand, and a type read out of a declaration is that declaration with the
    /// name taken out. `void (*)(int)` is `void (*F)(int)` minus the `F`.
    ///
    /// # Why the base goes on the left and the operators on the right
    ///
    /// Because that is the order a declaration writes them, and the shape holds them the other way round:
    /// `Pointer { to: Builtin("void") }` has the `void` innermost. So the operators are collected on the way down —
    /// `*` for a pointer, `[4]` for an array — and the base is written when the bottom is reached, in front of
    /// them. A writer that emitted each level as it met it produced `(*void)(int)`.
    fn as_a_declarator(&self) -> String {
        let mut suffix = String::new();
        let mut qualified = false;
        let mut current = self;

        loop {
            match current {
                Type::Pointer { to } => {
                    suffix.push('*');
                    current = to;
                }
                Type::Array { of, extent } => {
                    suffix.push('[');
                    if let Some(size) = extent {
                        suffix.push_str(&size.to_string());
                    }
                    suffix.push(']');
                    current = of;
                }
                // `void* const`: the qualifier is written after what it qualifies, which is why it is part of the
                // operator run rather than of the base.
                Type::Qualified { of, .. }
                    if matches!(**of, Type::Pointer { .. } | Type::Array { .. }) =>
                {
                    qualified = true;
                    current = of;
                }
                _ => break,
            }
        }

        // **The parentheses go around the operators, not around the base**: `void (*)(int)` is `void (*F)(int)` with
        // the `F` left out, and `(void*)(int)` — what wrapping the whole thing gives — puts the `void` inside them.
        format!(
            "{current} ({suffix}{})",
            if qualified { " const" } else { "" }
        )
    }
}

/// What a set of template parameter names stands for, by name — the map [Type::substituted] reads.
///
/// A newtype over slices rather than a `HashMap`, because of how it is built and used: a class template's
/// parameters are a short list in declaration order, the caller has just read them, and linear search over four
/// names is faster than hashing them. It also makes the *pairing* explicit — the names and the arguments are two
/// lists that must line up — which is the thing a bug here would get wrong.
#[derive(Debug, Clone, Copy)]
pub struct TypeSubstitutions<'a, N: AsRef<str> = String> {
    names: &'a [N],
    arguments: &'a [Type],
    /// **What a parameter with no argument stands for** — the declaration's own default, already parsed and already
    /// substituted with the arguments the use wrote, so `template <class T, class U = T>` and `twice<float>` give
    /// `U` the meaning `float`. Empty when the caller has no defaults, which is every caller that has no declaration
    /// in hand.
    defaults: &'a [Type],
}

impl<'a, N: AsRef<str>> TypeSubstitutions<'a, N> {
    pub fn new(names: &'a [N], arguments: &'a [Type]) -> TypeSubstitutions<'a, N> {
        TypeSubstitutions {
            names,
            arguments,
            defaults: &[],
        }
    }

    /// **[`TypeSubstitutions::new`] that falls back to the parameter's own default** for a use that wrote fewer
    /// arguments than the declaration has parameters — `std::vector<int>` is `vector<_Ty, _Alloc>` with `_Alloc`
    /// defaulted, and `twice<float>` writes one argument for two.
    pub fn with_defaults(
        names: &'a [N],
        arguments: &'a [Type],
        defaults: &'a [Type],
    ) -> TypeSubstitutions<'a, N> {
        TypeSubstitutions {
            names,
            arguments,
            defaults,
        }
    }

    /// What `name` stands for, if this map says.
    ///
    /// A parameter with **no** argument is mapped to nothing rather than to itself: `std::vector` written without
    /// arguments is not a `std::vector<T>` whose `T` happens to be called `T`, and answering the parameter name
    /// would be answering with a placeholder as if it were a type. A parameter with a **default** stands for the
    /// default, unless the default is the parameter itself (a spelling this layer cannot expand).
    pub fn get(&self, name: &str) -> Option<&Type> {
        let at = self.names.iter().position(|parameter| {
            let parameter = parameter.as_ref();
            !parameter.is_empty() && parameter == name
        })?;
        if let Some(argument) = self.arguments.get(at) {
            return Some(argument);
        }
        let default = self.defaults.get(at)?;
        let stands_for_itself = default
            .class_name()
            .is_some_and(|class| class == name && default.arguments().is_empty());
        (!stands_for_itself).then_some(default)
    }

    /// **The arguments the call passed, in the order they were written.**
    ///
    /// A *pack* has no single substitution — `template <typename... Values>` with `sum_of(1, 2.5)` pairs `Values` with the
    /// first argument — so a reader that needs the whole list (the type of a fold expression, which is what `+` widens all
    /// of them to) asks for it here rather than going through [`TypeSubstitutions::get`].
    pub fn arguments(&self) -> &'a [Type] {
        self.arguments
    }
}

/// **A substitution the caller owns** — the same pairing as [`TypeSubstitutions`], with the lists held rather than
/// borrowed.
///
/// The two exist because they are built in two different places, and the difference is lifetime rather than taste:
/// a caller that has the names and the arguments **in hand** (a query holding an argument list it just read) passes
/// slices and borrows nothing; a caller that had to *ask* for the names (a member lookup, whose parameter list is
/// the declaring file's) has a `Vec` of its own and needs a map that outlives the call. Making one type do both
/// would mean every caller allocating, and the ordinary case here is a class that is not a template at all.
#[derive(Debug, Clone, Default)]
pub struct TypeBindings {
    names: Vec<String>,
    arguments: Vec<Type>,
}

impl TypeBindings {
    /// The pairing of a class template's parameters with the arguments a use wrote.
    ///
    /// The pairing is **positional**, and a mismatch in length is not an error to report: `std::vector` written
    /// without arguments has no argument for `_Ty`, and a parameter with nothing to stand for stays itself. See
    /// [`TypeBindings::is_empty`] for the ordinary case.
    pub fn new(names: Vec<String>, arguments: Vec<Type>) -> TypeBindings {
        TypeBindings { names, arguments }
    }

    /// Nothing to substitute — an ordinary class, or a class template written without arguments.
    ///
    /// Asked before anything else by a caller about to walk a member's type, because it is the common case by a wide
    /// margin and because a substitution that changes nothing is work whose result a reader would have to compare to
    /// be sure of.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() || self.arguments.is_empty()
    }

    /// **The arguments the use wrote**, in the order the class declares its parameters.
    ///
    /// A caller that has only a *spelling* of the class (`std::map`, from a member's `scope`) can rebuild it with them —
    /// `std::map<std::string, LuaTokenKind, …>` — which is what a qualifier inside the member's own return type needs in
    /// order to resolve: `_Tree<_Tmap_traits<_Kty, _Ty, …>>` names parameters that only the arguments can stand for.
    /// See `what_a_call_has`, which is the first caller.
    pub fn arguments(&self) -> &[Type] {
        &self.arguments
    }

    pub fn as_substitutions(&self) -> TypeSubstitutions<'_> {
        TypeSubstitutions::new(&self.names, &self.arguments)
    }

    /// `written` with every parameter in this map replaced — the whole reason the map exists.
    ///
    /// Takes and returns a `Type` rather than a spelling because the spellings are exactly what cannot be
    /// substituted textually: `_Ty&` and `_Ty*` and `std::vector<_Ty>` all contain the same four characters, and
    /// replacing them by text would also rewrite a class actually called `_Ty&` — or, in a real header, `_Ty` inside
    /// a longer identifier.
    pub fn applied_to(&self, written: &Type) -> Type {
        if self.is_empty() {
            return written.clone();
        }

        written.substituted(&self.as_substitutions())
    }
}

/// **Read a type out of the spelling a `DeclFact` records.**
///
/// # Why a spelling parser exists at all, when the syntax is the better source
///
/// Because two layers of this crate do not have the syntax, and cannot get it cheaply:
///
/// ```text
/// a declaration the index holds      `DeclFact::type_of` is a handle into the global type store; the class it
///                                     names is materialized without a tree, because the declaring file need not be open
/// a type written as a template arg    `std::map<std::string, int>` arrives as text inside a name node
/// ```
///
/// So this is the **inverse of [`Type::Display`]**, and it is deliberately a *reading* rather than a validator:
/// it takes the spelling, peels the operators off the outside in, and answers with the shape. What it cannot
/// recognise becomes a [`Type::Named`] holding the spelling — which is what makes it usable on the shapes this
/// layer does not model, and is why [`Type::class_name`] is the question a caller should ask rather than
/// inspecting the variants.
///
/// # The one thing it must get right
///
/// [`Type::class_name`]. Everything else here is recoverable — a caller that gets `Type::Named("int")` instead of
/// `Type::Builtin` loses nothing it was going to ask about — while a **class name** that is wrong sends a member
/// query to a class that does not exist. So the peeling is written around that: the trailing declarator operators
/// come off first (they are written last), then the array extents, then the name and its arguments.
///
/// # What it does not do
///
/// Qualifiers (`const`, `volatile`) are **dropped**, from the front and from the back: they change what may be
/// assigned to a type and not which class it is, and this layer models no assignment. A spelling whose parts this
/// parser splits differently from how it was written still answers the same class — see the tests, which pin the
/// round trip for the shapes a fact actually records.
/// **`auto` and `decltype(auto)` are placeholders, not names.**
///
/// [`parse_type_spelling`] has no context for them: `auto` is not one of the language's builtin words it knows, so a
/// spelling `auto&` becomes a reference to a class *named* `auto`. The storage layer has kinds for the placeholders
/// ([`crate::index::types::TypeKind::Auto`]), and `auto` is never a class a file can declare, so the name is rewritten
/// here before a fact's type is interned. This is the same normalization [`crate::index::types::TypeStore::intern_type`]
/// applies to a parser-built `Type::Builtin { spelling: "auto" }`.
pub fn without_placeholders_written_as_names(written: Type) -> Type {
    match written {
        Type::Named { name, arguments } if arguments.is_empty() && name.trim() == "auto" => {
            Type::builtin("auto")
        }
        Type::Named { name, arguments }
            if arguments.is_empty() && name.trim() == "decltype(auto)" =>
        {
            Type::builtin("decltype(auto)")
        }
        // **`decltype(auto)` reads as a function type to the spelling parser** — it ends in `)`, and
        // `split_trailing_parameters` sees `decltype` with one parameter, `auto`. It is the other placeholder, not a
        // function, so the shape the parser produced is put back.
        Type::Function {
            returns,
            parameters,
        } if parameters.len() == 1
            && matches!(&*returns, Type::Builtin { spelling } if spelling.trim() == "decltype")
            && matches!(&parameters[0], Type::Builtin { spelling } if spelling.trim() == "auto") =>
        {
            Type::builtin("decltype(auto)")
        }
        Type::Named { name, arguments } => Type::Named {
            name,
            arguments: arguments
                .into_iter()
                .map(without_placeholders_written_as_names)
                .collect(),
        },
        Type::Pointer { to } => Type::Pointer {
            to: Arc::new(without_placeholders_written_as_names((*to).clone())),
        },
        Type::Reference { to, rvalue } => Type::Reference {
            to: Arc::new(without_placeholders_written_as_names((*to).clone())),
            rvalue,
        },
        Type::Array { of, extent } => Type::Array {
            of: Arc::new(without_placeholders_written_as_names((*of).clone())),
            extent,
        },
        Type::Function {
            returns,
            parameters,
        } => Type::Function {
            returns: Arc::new(without_placeholders_written_as_names((*returns).clone())),
            parameters: parameters
                .into_iter()
                .map(without_placeholders_written_as_names)
                .collect(),
        },
        Type::Pack { of } => Type::Pack {
            of: Arc::new(without_placeholders_written_as_names((*of).clone())),
        },
        Type::Qualified { of, qualifiers } => Type::Qualified {
            of: Arc::new(without_placeholders_written_as_names((*of).clone())),
            qualifiers,
        },
        // A tag is not a placeholder: `struct auto` is not a spelling, and what it wraps is normalized like any
        // other name.
        Type::ElaboratedRecord { tag, of } => Type::ElaboratedRecord {
            tag,
            of: Arc::new(without_placeholders_written_as_names((*of).clone())),
        },
        builtin @ (Type::Builtin { .. } | Type::TemplateParameter { .. }) => builtin,
    }
}

/// **A parsed type with the declaration's template parameters marked as such.**
///
/// [`parse_type_spelling`] reads a spelling with no scope around it, so a bare `T` comes back as a class *named* `T`.
/// A stored member type written `T&` has to substitute when a member list instantiates the class, and
/// [`Type::substituted`] only replaces [`Type::TemplateParameter`] — so the names the declaration itself lists are
/// rewritten here, before the type is interned or converted to [`crate::index::types::ComputedType`].
///
/// This is a **construction-edge** step: the input is the written spelling of one declaration, and its parameter list
/// is in hand. A name with arguments (`T<int>`) is left alone, because a type parameter takes no arguments unless the
/// parameter is a template-template parameter, which this layer does not model.
pub fn with_template_parameters<N: AsRef<str>>(written: Type, parameters: &[N]) -> Type {
    let names_a_parameter =
        |name: &str| !parameters.is_empty() && parameters.iter().any(|one| one.as_ref() == name);
    match written {
        Type::Named { name, arguments } if arguments.is_empty() && names_a_parameter(&name) => {
            Type::TemplateParameter { name }
        }
        Type::Named { name, arguments } => Type::Named {
            name,
            arguments: arguments
                .into_iter()
                .map(|argument| with_template_parameters(argument, parameters))
                .collect(),
        },
        Type::Pointer { to } => Type::Pointer {
            to: Arc::new(with_template_parameters_of(&to, parameters)),
        },
        Type::Reference { to, rvalue } => Type::Reference {
            to: Arc::new(with_template_parameters_of(&to, parameters)),
            rvalue,
        },
        Type::Array { of, extent } => Type::Array {
            of: Arc::new(with_template_parameters_of(&of, parameters)),
            extent,
        },
        Type::Function {
            returns,
            parameters: written_parameters,
        } => Type::Function {
            returns: Arc::new(with_template_parameters_of(&returns, parameters)),
            parameters: written_parameters
                .into_iter()
                .map(|parameter| with_template_parameters(parameter, parameters))
                .collect(),
        },
        Type::Pack { of } => Type::Pack {
            of: Arc::new(with_template_parameters_of(&of, parameters)),
        },
        Type::Qualified { of, qualifiers } => Type::Qualified {
            of: Arc::new(with_template_parameters_of(&of, parameters)),
            qualifiers,
        },
        // See [`Type::substituted`]: a tag written before a name stays before whatever that name became.
        Type::ElaboratedRecord { tag, of } => Type::ElaboratedRecord {
            tag,
            of: Arc::new(with_template_parameters_of(&of, parameters)),
        },
        builtin @ (Type::Builtin { .. } | Type::TemplateParameter { .. }) => builtin,
    }
}

/// [`with_template_parameters`] through a shared child.
fn with_template_parameters_of<N: AsRef<str>>(written: &Type, parameters: &[N]) -> Type {
    with_template_parameters(written.clone(), parameters)
}

pub fn parse_type_spelling(written: &str) -> Type {
    // **A calling convention is not part of the type.** `void JNICALL` is a `void`-returning function with a
    // convention, and the compiler reads the word and not a type. Measured on sqlite`s JNI binding, where the
    // header that defines `JNICALL` is absent: every `return;` in such a function was reported as a value that does
    // not convert to `void JNICALL` — a type no file writes.
    if let Some(without) = without_a_calling_convention(written) {
        return parse_type_spelling(&without);
    }
    // **The qualifiers written last come off first, and they are kept.** `Widget* const` is a pointer with a
    // `const` *after* the operator, so peeling the `*` before the `const` would look for one at a position where it
    // is not — the spelling would end in `const` and the operator would end up inside the name.
    //
    // They are **wrapped, not dropped**, and that is a measured correction: `char const*` is how MSVC's CRT headers
    // spell a pointer to a const `char` (`strspn(_In_z_ char const* _Str, …)`), and dropping the word made it a
    // pointer to a **non-const** `char` — so `const char *strfrmt` did not convert to `char const*` and every
    // `strcmp`/`strspn`/`strlen` call in Lua 5.5.0 was reported as a `param-type-check` finding, plus one
    // `assign-type-check` for `const char *sep = luaL_optlstring(…)` (8 false positives, 2026-11-20).
    let (trailing, rest) = strip_trailing_qualifiers(written.trim());
    let parsed = parse_type_spelling_without_a_trailing_qualifier(rest);
    match trailing.is_none() {
        true => parsed,
        false => Type::Qualified {
            of: Arc::new(parsed),
            qualifiers: trailing,
        },
    }
}

/// [`parse_type_spelling`] with the trailing qualifiers already peeled — the body that reads the operators.
fn parse_type_spelling_without_a_trailing_qualifier(written: &str) -> Type {
    let trimmed = written.trim();

    // **A compiler builtin is not a class with an odd name.**
    //
    // `enable_if_t<__is_constructible(_Ty, _Args...), _Ty>` reaches this reader as a spelling, and before this the
    // head of it — `__is_constructible` — was read as a class name, so the first argument of `enable_if_t` was a
    // class rather than a `bool` and everything after it followed from that. A trait is a `bool` whether or not its
    // value was decided; a type-producing builtin answers with a type; and the ones this layer recognises but will
    // not answer for keep the spelling they had, which is what they did before. See [`crate::sema::builtins`].
    //
    // Only the compiler's own names are consulted: in a type position `std::is_same<_Ty, _Uty>` is the **class** the
    // library defines, and reading it as a `bool` would be a wrong answer shaped exactly like a right one.
    if let Some((builtin, arguments)) = sema::builtins::split_a_builtin_spelling(trimmed) {
        match sema::builtins::answer(builtin, &arguments) {
            sema::builtins::Answer::Boolean(_) | sema::builtins::Answer::UndecidedBoolean => {
                return Type::builtin("bool");
            }
            sema::builtins::Answer::Type(type_of) => return type_of,
            sema::builtins::Answer::Unmodelled => {}
        }
    }
    if trimmed.is_empty() {
        return Type::builtin("void");
    }

    // **`typename` is a disambiguator, not part of a type.**
    //
    // `using element_type = typename __shared_ptr<_Tp>::element_type;` records exactly that spelling, and the word made
    // the name a class called `typename __shared_ptr<_Tp>` — so the nested lookup that follows answered
    // `NotDeclaredHere` and `std::shared_ptr<T>`'s `element_type` never resolved. Measured through `inspect members` on a
    // fixture shaped like libstdc++: the arrow through a `shared_ptr` reached no pointee, and a hover on
    // `p->identifier()` said "`shared_ptr<Resource>` has no member `identifier`".
    let trimmed = trimmed
        .strip_prefix("typename ")
        .map(str::trim_start)
        .unwrap_or(trimmed);

    // **A pointer to an array** — `double (*)[4]`, the spelling a declarator writes for `&array` and for a parameter
    // of that type. The `*` is **inside parentheses**, so the trailing-operator peel below cannot see it, and the
    // array peel would take `[4]` as an extent of a head named `double (*)` — a type nobody declares. The pointer
    // binds *last*: the type is a pointer to `double[4]`.
    //
    // Measured on a C corpus: `double (*pointer)[4] = &values;` was silent because neither side of the comparison
    // was a type this layer could read.
    if let Some(pointer) = trimmed.find("(*)") {
        let head = trimmed[..pointer].trim();
        let rest = trimmed[pointer + 3..].trim();
        if !head.is_empty() && rest.starts_with('[') {
            return Type::Pointer {
                to: Arc::new(parse_type_spelling(&format!("{head}{rest}"))),
            };
        }
    }

    // **Array extents, from the right.** `int[4]` is an array of four; `int[2][3]` is an array of two arrays of
    // three, and the *last* bracket pair belongs to the innermost array — so peeling from the right builds the
    // nesting in the order the type was written.
    if trimmed.ends_with(']')
        && let Some((element, extent)) = split_trailing_extent(trimmed)
    {
        return Type::Array {
            of: Arc::new(parse_type_spelling(element)),
            extent,
        };
    }

    // **The declarator operators, outside in.** A trailing `*` is a pointer *to* whatever is on its left; `&&`
    // before `&` before `*`, because that is the order they can be written in and the longer token must win.
    //
    // Each strip is tested by **matching on the stripped value**, not by `strip_suffix(..).map(..) && !empty`: that
    // form parses as `strip_suffix('*').map(str::trim_end && !rest.is_empty())` — the `&&` binds into the closure —
    // so the strip is never taken and the operator ends up inside the *name* (`Widget*` read as a class called
    // `Widget*`, which is a member query against a class that does not exist). Written this way there is nothing
    // for the precedence to get wrong.
    for (operator, rvalue) in [("&&", true), ("&", false)] {
        if let Some(rest) = trimmed.strip_suffix(operator).map(str::trim_end)
            && !rest.is_empty()
        {
            return Type::Reference {
                to: Arc::new(parse_type_spelling(rest)),
                rvalue,
            };
        }
    }

    if let Some(rest) = trimmed.strip_suffix('*').map(str::trim_end)
        && !rest.is_empty()
    {
        return Type::Pointer {
            to: Arc::new(parse_type_spelling(rest)),
        };
    }

    // **A function type**: `int(int, double)`. Recognised by a parameter list at the very end whose opening
    // parenthesis belongs to the base rather than to a declarator — which is the whole of the difference between
    // `int f(int)` and `int(int)`: the first has a name between the two, and a spelling a fact records has none.
    if trimmed.ends_with(')')
        && let Some((returns, parameters)) = split_trailing_parameters(trimmed)
        && !returns.is_empty()
        && !returns.contains('(')
    {
        return Type::Function {
            returns: Arc::new(parse_type_spelling(returns)),
            parameters: parameters
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(parse_type_spelling)
                .collect(),
        };
    }

    // **The base, and the qualifier written on it.** `const` is kept as a wrapper around whatever it qualifies
    // rather than dropped, because it is part of the type a reader is shown and part of what `auto` deduces:
    // `const auto& r = x` is a `const int&`, and a layer that answered `int&` would have lost the one word the
    // declaration was written to add.
    let (qualifier, record_tag, base) = split_leading_qualifiers(trimmed);
    if base.is_empty() {
        return Type::builtin("void");
    }

    let qualified = match base.find('<') {
        Some(at) if base.ends_with('>') => {
            let name = base[..at].trim_end().to_string();
            let arguments = base[at + 1..base.len() - 1]
                .split_arguments()
                .into_iter()
                .map(|argument| parse_type_spelling(&argument))
                .collect();
            Type::Named { name, arguments }
        }
        // **A builtin is not a class**, and the difference is not cosmetic: `int` as a `Named` type answers
        // `Type::class_name` with `int`, so a member access on an `int` would send the index looking for a class
        // called `int` and report "not declared here" — which a reader takes as "this class is missing" rather
        // than "this is not a class". The words are the language's own list, and a builtin spelled in several
        // words (`unsigned long long`) is on it as one spelling.
        _ if is_a_builtin(base) => Type::builtin(base),
        // Anything else is a name this layer cannot place — a dependent name, a macro that expands to a type — and
        // carrying it as a name is what makes it usable by a caller that resolves names.
        _ => Type::Named {
            name: base.to_string(),
            arguments: Vec::new(),
        },
    };

    // **C's tag is kept on the type.** `struct point` and `union value` wrote a record's keyword, and a `Type` that
    // dropped it could not tell the name from a `typedef` of an `int` — see [`RecordTag`].
    let qualified = match record_tag {
        Some(tag) => Type::ElaboratedRecord {
            tag,
            of: Arc::new(qualified),
        },
        None => qualified,
    };

    match qualifier.is_none() {
        true => qualified,
        false => Type::Qualified {
            of: Arc::new(qualified),
            qualifiers: qualifier,
        },
    }
}

/// `int[4]` → `("int", Some(4))`, and `int[]` → `("int", None)` — the **last** extent, from the right.
///
/// From the right because the last bracket pair is the one that applies to the whole type on its left:
/// `int[2][3]` is an array of two of `int[3]`, so the outer peel takes `[3]` and leaves `int[2]` to the recursion.
fn split_trailing_extent(written: &str) -> Option<(&str, Option<usize>)> {
    let mut depth = 0isize;

    for (index, character) in written.char_indices().rev() {
        match character {
            ']' => depth += 1,
            '[' => {
                depth -= 1;
                if depth == 0 {
                    let element = written[..index].trim_end();
                    if element.is_empty() {
                        return None;
                    }
                    let inside = written[index + 1..written.len() - 1].trim();
                    return Some((element, inside.parse().ok()));
                }
            }
            _ => {}
        }
    }

    None
}

/// `int(int, double)` → `("int", "int, double")`, when the closing parenthesis is the last thing written.
///
/// The **first** `(` at depth zero opens it, because a return type can hold parentheses of its own
/// (`int (*)(int)` is a pointer, and has been peeled above by the time this runs).
fn split_trailing_parameters(written: &str) -> Option<(&str, &str)> {
    let mut depth = 0isize;

    for (index, character) in written.char_indices().rev() {
        match character {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    let returns = written[..index].trim_end();
                    let parameters = &written[index + 1..written.len() - 1];
                    return Some((returns, parameters));
                }
            }
            _ => {}
        }
    }

    None
}

/// Is this spelling one of the language's own type words?
///
/// The set is every word a builtin can be spelled with **and the combinations**: `unsigned long long` and
/// `long double` are builtins whose spelling is several words, so the test is on the whole spelling. Nothing here is
/// a keyword this layer handles earlier for another reason (`auto`, `decltype`) — those are read as the placeholders
/// they are before this function is reached.
pub(crate) fn is_a_builtin(spelling: &str) -> bool {
    matches!(
        spelling,
        "void"
            | "bool"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "wchar_t"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "signed"
            | "unsigned"
            | "short int"
            | "long int"
            | "long long"
            | "long long int"
            | "long double"
            | "unsigned short"
            | "unsigned int"
            | "unsigned long"
            | "unsigned long long"
            | "unsigned short int"
            | "unsigned long int"
            | "unsigned long long int"
            | "signed short"
            | "signed int"
            | "signed long"
            | "signed long long"
            | "signed short int"
            | "signed long int"
            | "signed long long int"
            | "signed char"
            | "unsigned char"
    )
}

/// The spelling with its **trailing** qualifiers removed: `Widget* const` → `Widget*`.
///
/// Trailing only, because the leading ones are handled where the base is read ([`without_qualifiers`]) and doing
/// both in one place would have to know whether the qualifier it is looking at belongs to the type or to the
/// pointer — which is the question the *position* answers and nothing else does.
/// **A spelling split into the qualifier it ends with and the type under it** — `Widget* const` → `(Some("const"),
/// "Widget*")`, `char const` → `(Some("const"), "char")`, `Widget` → `(None, "Widget")`.
///
/// The qualifier is *returned* rather than dropped: a trailing `const` on a pointee is the difference between a
/// pointer to a `const char` and a pointer to a `char`, and [`parse_type_spelling`] is what decides conversions.
fn strip_trailing_qualifiers(written: &str) -> (Qualifiers, &str) {
    let mut end = written.trim_end();
    let mut stripped = Qualifiers::NONE;

    loop {
        let Some(word) = end.split_whitespace().next_back() else {
            return (stripped, end);
        };
        let Some(qualifier) = Qualifiers::of_a_word(word) else {
            return (stripped, end);
        };
        if word.len() == end.len() {
            return (stripped, end);
        }
        // **Every word, not the last one**: `Widget const volatile` has two, and recording only the last made the
        // first one vanish (`docs/worklog.md` P1-3).
        stripped = stripped.with(qualifier);
        end = end[..end.len() - word.len()].trim_end();
    }
}

/// A spelling split into the **qualifier it leads with**, the **C record tag it leads with**, and the type
/// underneath — `const struct point` → `(Some("const"), Some(RecordTag::Struct), "point")`.
///
/// The elaborated keywords are stepped over: `class`, `enum` and `typename` say how a name is disambiguated and are
/// **not** reported, because none of them is a C record tag. `struct` and `union` **are** reported — they are the
/// one written evidence that the name denotes a record rather than a `typedef` of something else — and a qualifier is
/// reported because it is part of the type.
fn split_leading_qualifiers(written: &str) -> (Qualifiers, Option<RecordTag>, &str) {
    let mut rest = written.trim();
    let mut qualifier = Qualifiers::NONE;
    let mut record_tag: Option<RecordTag> = None;

    while let Some(word) = rest.split_whitespace().next() {
        if word.len() == rest.len() {
            break;
        }
        match Qualifiers::of_a_word(word) {
            // **Both, in either order** — `const volatile S` and `volatile const S` are one type, and the second word
            // used to be dropped (`docs/worklog.md` P1-3).
            Some(found) => qualifier = qualifier.with(found),
            None => {
                // **A C record's keyword is kept** — `struct point` says the name is a record, and a typedef can
                // write the same name without saying it. `class` and `enum` are C++'s or arithmetic; `enum` is
                // deliberately not a record tag.
                if let Some(tag) = RecordTag::of_a_word(word) {
                    record_tag = Some(tag);
                } else if !matches!(word, "class" | "enum" | "typename") {
                    break;
                }
            }
        }
        rest = rest[word.len()..].trim_start();
    }

    (qualifier, record_tag, rest.trim_end())
}

/// Split a template argument list on the commas that are **not** inside a nested list.
///
/// A trait rather than a function so it can be written where it reads best — `.split_arguments()` on the string —
/// and because it is the one splitting rule in this module: `std::map<std::string, int>` is two arguments and
/// `std::vector<std::pair<int, int>>` is one.
trait ArgumentSplit {
    fn split_arguments(&self) -> Vec<String>;
}

impl ArgumentSplit for str {
    fn split_arguments(&self) -> Vec<String> {
        let mut arguments = Vec::new();
        let mut depth = 0isize;
        let mut start = 0usize;

        for (index, character) in self.char_indices() {
            match character {
                '<' => depth += 1,
                '>' => depth -= 1,
                ',' if depth == 0 => {
                    arguments.push(self[start..index].trim().to_string());
                    start = index + 1;
                }
                _ => {}
            }
        }

        let last = self[start..].trim();
        if !last.is_empty() {
            arguments.push(last.to_string());
        }

        arguments
    }
}

/// **The names a template parameter list introduces**, in declaration order — `["_Ty", "_Alloc"]` for
/// `<class _Ty, class _Alloc = allocator<_Ty>>`.
///
/// # Why this is the half that was missing
///
/// [`Type::substituted`] pairs a parameter list with the arguments a use wrote, and it has existed since the model
/// did. What did not exist was anybody to hand it the names: a class template's parameters are written **once**, at
/// the declaration, and every use of the template says only what it passes. So a member's own recorded type keeps
/// saying `_Ty` — `std::vector<int>::reference` is declared `_Ty&` and *is* `int&` — and the layer answered about a
/// type called `_Ty`, which no class would be found for.
///
/// # What a parameter looks like, and the one cut that matters
///
/// ```text
/// <class _Ty>                     → `_Ty`
/// <class _Alloc = allocator<_Ty>> → `_Alloc`      the default is a *value* for the parameter, not its name
/// <int N>                         → `N`           a non-type parameter is a name too, and substituting it is the
///                                                 same textual operation — `std::array<int, N>` with `N = 4`
/// <typename... Args>              → `Args`        a pack, whose arguments are several instead of one
/// ```
///
/// So the name is everything before the first `=` (a default argument) — **not** the first word, because a
/// constrained parameter (`template <SomeConcept T>`) has words in front of the name that are not it. Taking the
/// **last** identifier before the `=` gets every shape above right and is what this does.
pub fn template_parameter_names(list: &CppSyntaxNode) -> Vec<String> {
    template_parameters_in(list)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

/// **Each template parameter's name and the constraint written in front of it** — `("T", "std::integral")` for
/// `template <std::integral T>`, and `("U", "")` for an unconstrained one.
///
/// One walk for both answers, because they are one question with two consumers: [`template_parameter_names`] wants
/// the names alone, and the concept check needs the constraint beside the name — "this argument does not satisfy what
/// the declaration asked of its parameter" cannot be answered by either half on its own.
///
/// The constraint is what stands **before** the name, with `class`/`typename`/`template` and any `...` taken off, so
/// `class... Ts` is unconstrained and `std::integral T` is `std::integral`.
pub fn template_parameters_in(list: &CppSyntaxNode) -> Vec<(String, String)> {
    template_parameters_with_defaults(list)
        .into_iter()
        .map(|(name, constraint, _)| (name, constraint))
        .collect()
}

/// **Each template parameter's default argument**, in the same order, empty string for a parameter that has none.
///
/// Separate from the names so that the fact can carry a parallel list — see [`crate::DeclFact::parameter_defaults`].
pub fn template_parameter_defaults(list: &CppSyntaxNode) -> Vec<String> {
    template_parameters_with_defaults(list)
        .into_iter()
        .map(|(_, _, default)| default.unwrap_or_default())
        .collect()
}

/// **Each template parameter's name, constraint and default** — `("_Alloc", "", Some("allocator<_Ty>"))`.
///
/// # Why the default is kept
///
/// A use writes fewer arguments than the declaration has parameters all the time: `std::vector<int>` is
/// `vector<_Ty, allocator<int>>`, and `std::map<Key, Value>` is four parameters. Without the default, a member whose
/// type names the second parameter answers a spelling that has no meaning at the use site — measured on
/// `auto lineStartOffset = _lineOffsetVec[line]`: the chain reached `_Alloc_traits::reference` →
/// `allocator_traits<_Alloc>::reference` and stopped at `_Alloc::value_type&`, because `_Alloc` had no argument and
/// its default (`std::allocator<std::size_t>`) was not in the fact. `twice<float>` answering `U` is the same gap.
///
/// The default is written in the **same parameter names** as the declaration (`_Alloc = allocator<_Ty>`), so a
/// substitution that uses it has to substitute *into* it as well — see
/// [`substituted_spelling_with_defaults`].
pub fn template_parameters_with_defaults(
    list: &CppSyntaxNode,
) -> Vec<(String, String, Option<String>)> {
    let mut found = Vec::new();

    for parameter in list.children() {
        if !CppTemplateParam::can_cast(parameter.kind().into()) {
            continue;
        }

        let written = parameter.text().to_string();
        let before_a_default = written.split('=').next().unwrap_or(&written);

        // **The name is the last *identifier* before the default**, read from the **tokens** rather than from the
        // text. Splitting the text took "the last word", and for an **unnamed** parameter that word is the keyword
        // that introduces it: `template <typename, typename> class vector;` recorded `["typename", "typename"]` — two
        // "names" no body can mention, and a list that then *won* the choice of which declaration's parameters a
        // substitution used (see `is_a_parameter_name`, which had to be written to reject exactly that). A keyword is
        // not an identifier to the lexer, so the token stream answers what the text could not.
        let mut name: Option<String> = None;
        for token in parameter
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
        {
            let kind = cpp_parser::CppTokenKind::from(token.kind());
            // The default argument starts here, and everything after it is a *value* rather than the parameter's
            // name — `class _Alloc = allocator<_Ty>` must not answer `_Ty`.
            if kind == cpp_parser::CppTokenKind::Assign {
                break;
            }
            if kind == cpp_parser::CppTokenKind::Identifier {
                name = Some(token.text().to_string());
            }
        }

        let default = default_of(&written);

        // **An unnamed parameter keeps its slot.** Arguments are paired with names **by position**, so dropping the
        // entry would move every later name one argument to the left: `template <typename, class T>` would
        // substitute the *first* argument for `T`, and a `pair<int, long>` would answer `pair<int, int>`. The empty
        // string is a name no spelling can equal, which is exactly what a parameter with no name is.
        let Some(name) = name else {
            found.push((String::new(), String::new(), default));
            continue;
        };

        // Everything before the name, minus the spellings that are not a constraint.
        let before = before_a_default
            .rfind(&name)
            .map(|at| before_a_default[..at].trim())
            .unwrap_or("");
        let mut constraint = before.to_string();
        loop {
            let mut trimmed = constraint.trim().trim_end_matches("...").trim().to_string();
            for keyword in ["class", "typename", "template", "struct"] {
                if let Some(rest) = trimmed.strip_prefix(keyword) {
                    trimmed = rest.trim().to_string();
                }
            }
            trimmed = trimmed.trim().to_string();
            if trimmed == constraint || trimmed.is_empty() {
                constraint = trimmed;
                break;
            }
            constraint = trimmed;
        }

        // A pack whose name came first (`Ts...`) leaves nothing in front, and so does an unconstrained parameter.
        found.push((name, constraint, default));
    }

    found
}

/// **The default argument written for a template parameter**, if one is — `allocator<_Ty>` for
/// `class _Alloc = allocator<_Ty>`.
///
/// The first `=` at **angle depth zero**: a non-type default may be an expression (`= 4`, `= sizeof(T)`), and a type
/// default may contain its own `>` (`= std::greater<>`), which is what the depth counter is for. A constraint cannot
/// contain a `=` at that depth, so the first one is the default's boundary.
fn default_of(parameter: &str) -> Option<String> {
    let bytes = parameter.as_bytes();
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate() {
        match byte {
            b'<' => depth += 1,
            b'>' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => {
                let default = parameter[at + 1..].trim();
                return (!default.is_empty()).then(|| default.to_string());
            }
            _ => {}
        }
    }
    None
}

/// **The declarator that declares the name at `range`** — the innermost one whose text holds it.
///
/// Innermost, because a declaration holds the declarators of what it declares *and* of the parameters it takes:
/// `void f(Widget* p)` has a `Declarator` for `f` whose text contains `p`, and the one that declares `p` is the
/// parameter's own. The shortest match is the innermost, and it is also the only one whose specifiers are the
/// *parameter's* specifiers.
///
/// # Why this descends instead of walking the tree
///
/// It used to be `root.descendants()`, filtered by "a declaration kind that contains this name and holds a
/// declarator somewhere in its subtree" — **two nested walks of the whole tree per question**, asked once per
/// declaration whose type the model reads. Every node whose range contains the name is on **one chain** — the
/// ancestors of the token the name is written in — so the innermost is the deepest, and descending into the child
/// that contains the name finds it in O(depth × children) visits. The subtree scan the old filter did is only needed
/// for a node that does not hold its declarator directly, which is the rare shape rather than the common one. The
/// answers are the same, including the one that is `None`: a node with a declarator *somewhere* but none it can name
/// directly is the node the old code chose, and it answered `None` rather than looking further outward.
///
/// **What it is worth, measured.** On the four-file audit of `EmmyLuaCodeStyle` this is **1 958 ms → 1 895 ms** —
/// small, and it was *not* what made the inference slow: the 5 923 ms a profile attributed to this area was the
/// engine re-asking the same declarations because its recursion had no memo (see
/// [`crate::index::project::type_of_expression_memoed`]). The descent is kept as the smaller walk with the same
/// answers rather than as a fix for a measured defect.
pub fn declarator_declaring(root: &CppSyntaxNode, name: SourceRange) -> Option<CppSyntaxNode> {
    // **The outermost declarator that declares this name**, which is the one under the declaration or under its
    // `InitDeclarator` — not a search for the shortest one containing the name, and the difference is every
    // function pointer and every array: `typedef void (*Callback)(int);` nests `(* Callback)(int)`, `(* Callback)`
    // and `* Callback`, and the *innermost* of those is `* Callback` — whose reader answers `void*` with the
    // parameter list lost. The whole declarator is what holds the whole type; the name is found inside it by
    // [`type_of_declaration`], which descends to the node whose direct child is the name.
    //
    // This is the same shape the reader's own tests use, and it is not a coincidence: the declaration is where a
    // type is written down.

    // **One descent, and the chain it leaves behind.** Every node whose range holds the name is an ancestor of the
    // token the name is written in, so the innermost one is the deepest node the descent reaches.
    let mut chain: Vec<CppSyntaxNode> = Vec::new();
    let mut current = root.clone();
    loop {
        chain.push(current.clone());
        let next = current.children().find(|child| {
            let own = child.text_range();
            usize::from(own.start()) <= name.start_offset
                && usize::from(own.end()) >= name.end_offset()
        });
        match next {
            Some(child) => current = child,
            None => break,
        }
    }

    // **Deepest first**, which is the old `min_by_key(span)`: the nodes that can hold the name are all on the chain,
    // and the one with the shortest span is the one furthest down it.
    for node in chain.iter().rev() {
        // **Three more kinds declare a name than the one called `Declaration`.** `typedef` and `using` are
        // their own nodes, and a **parameter** is a `Parameter` — so a search for `Declaration` alone found
        // none of them: a function-pointer typedef came back with no type at all, and `void f(Widget* p)`'s
        // `p` was read from the *function's* declaration, which is why a parameter answered `UnknownType`
        // while the same spelling declared at the top of a body worked.
        // **The three declaring forms and a parameter.** `CppDeclaration::cast` accepts exactly `Declaration`, `TypedefDecl`
        // and `UsingDecl`; its narrower `can_cast` is what the descendant walks ask, and this site needs the wider question.
        if CppDeclaration::cast(node.clone()).is_none() && !CppParam::can_cast(node.kind().into()) {
            continue;
        }
        let own = node.text_range();
        if usize::from(own.start()) > name.start_offset
            || usize::from(own.end()) < name.end_offset()
        {
            continue;
        }

        // **The declarator that reaches *this* name, not the declaration's first one.** A declaration may declare
        // several names — `unsigned long long integers[6], hash = 0;` — and each is its own `InitDeclarator` under the
        // one `Declaration`. Taking the first was the bug: `hash`'s type was read from `integers[6]`'s declarator, so
        // redis's `dictFingerprint` was reported as returning `unsigned long long[6]` from `return hash;`
        // (`src/dict.c:1156`, `docs/worklog.md`). The range test is the same one the descent above uses.
        let holds_the_name = |child: &CppSyntaxNode| {
            let own = child.text_range();
            usize::from(own.start()) <= name.start_offset
                && usize::from(own.end()) >= name.end_offset()
        };
        let init = node.children().find(|child| {
            CppInitDeclarator::can_cast(child.kind().into()) && holds_the_name(child)
        });
        let declarator = init
            .as_ref()
            .and_then(|init| {
                init.children().find(|child| {
                    CppDeclarator::can_cast(child.kind().into()) && holds_the_name(child)
                })
            })
            .or_else(|| {
                node.children().find(|child| {
                    CppDeclarator::can_cast(child.kind().into()) && holds_the_name(child)
                })
            });
        if declarator.is_some() {
            return declarator;
        }

        // **A node that holds a declarator somewhere but none it can name directly is the node this function used
        // to choose — and it answered `None`.** Keeping that answer rather than looking further outward is what
        // makes this rewrite equivalent; the scan is here only for that shape, so the common case never pays it.
        if node
            .descendants()
            .any(|inner| CppDeclarator::can_cast(inner.kind().into()))
        {
            return None;
        }
    }

    None
}
/// **Read a declared type from a declaration's syntax** — the specifier sequence plus the declarator around a name.
///
/// # Why both halves are needed
///
/// A C++ type is written in two places and neither is complete on its own:
///
/// ```text
/// const Widget* const p;      the specifiers say `const Widget`   the declarator says `* const  p`
/// int (*cb)(int);             the specifiers say `int`            the declarator says `(* cb)(int)`
/// ```
///
/// The specifier sequence holds the *base* type and its leading qualifiers; the declarator holds everything that
/// wraps it — pointers, references, arrays, a parameter list — nested inside one another in a way that has to be
/// walked from the name **outward**. So this takes the two nodes and the name's own span (which is how the
/// parameters of a function pointer are told from the parameters of the function being declared, the same
/// distinction [`crate::scopes::parameters_of`] makes).
///
/// # What it does with what it cannot read
///
/// A node it has no rule for contributes its **own spelling** as a [`Type::Named`], which is the honest reading of
/// "the file wrote this here and this layer does not know what shape it is" — and it is what makes the answer
/// usable in the cases this layer does not model (`decltype(x)`, `auto`, an attribute, a macro that expands to a
/// type). A caller that needs to know the difference asks [`Type::class_name`], which answers only for a name.
pub fn type_of_declaration(
    specifiers: &CppSyntaxNode,
    declarator: Option<&CppSyntaxNode>,
    name: SourceRange,
    // **Does this declaration declare an object?** See [`type_of_declaration_named`], which is where the question is
    // answered; this wrapper exists only because most callers do not need to say which name is being declared.
    declares_an_object: bool,
) -> Type {
    type_of_declaration_named(specifiers, declarator, name, None, declares_an_object)
}

/// **The same question, told which name is being declared.**
///
/// A definition written out of line puts the declarator's **qualified name** in the specifier sequence:
///
/// ```text
/// std::map<std::string, LuaTokenKind, std::less<>> LuaLexer::LuaReserved = { … };
///                                                   ^^^^^^^^^ the declarator's name
/// ```
///
/// so "the last name in the specifiers is the type" reads the *name* as the type — measured on that line, the fact
/// recorded `type_of: Some("LuaLexer::LuaReserved")`, and every member lookup on it answered "no member `find`". The
/// declared name is what tells the two apart, and a caller that has it (the fact builder does, from its binding)
/// hands it over.
pub fn type_of_declaration_named(
    specifiers: &CppSyntaxNode,
    declarator: Option<&CppSyntaxNode>,
    name: SourceRange,
    declared_name: Option<&str>,
    // **Does this declaration declare an object** (a variable, a field, a parameter) rather than a type or a function?
    // It decides one question the tree cannot: a `ParamList` at the name's own level is the declaration's
    // **parameter list** for a function, and the **constructor call** for an object — `LuaParser p(file,
    // std::move(x));` is the shape, and reading its list as a parameter list answered the *function* type
    // `LuaParser(file, std::move)` where the object's type was asked for. Measured on the CodeStyle project: the
    // fact said `LuaParser` and the expression engine said `LuaParser(file, std::move)`, so `p.HasError()` reported
    // that the class was out of the index.
    declares_an_object: bool,
) -> Type {
    let base = read_specifiers_named(specifiers, declared_name, name);

    // **A base with no spelling has nothing for a declarator to be applied to.** `priority[]` of the unnamed class
    // type above is not `[]`, it is an array of a type this layer cannot spell — so wrapping it in an `Array`
    // would write `[]`, which is a different answer rather than a shorter one. The empty spelling goes back as it
    // came, and the fact records no type at all.
    if base.to_string().is_empty() {
        return base;
    }

    let Some(declarator) = declarator else {
        return base;
    };

    // **The name's own range, found in the declarator.** The range a caller passes is the one the *model* has — a
    // binding's `name_range`, which for a qualified declarator (`ns::Inner a`) or a pointer (`Widget* p`) may not
    // line up with a syntax node at all — so the declarator's own reading is the one the walk below uses.
    let name = declared_name_range(declarator).unwrap_or(name);

    // The node the wrapping starts from: the declarator whose direct child is the name. Everything outside it is
    // written *around* the name and is therefore part of the type — see [`wrap`].
    let inner = declarator_holding_the_name(declarator, name);

    // **A pointer-to-function declarator keeps its parameter list one level up.** `int (*fp)(int)` is
    // `InitDeclarator > [Declarator "(*fp)", ParameterList "(int)"]` — the list belongs to the *pointer*, and the
    // walk above is handed the declarator alone, so the type came back as `int*` and a call through `fp` had no
    // return type to read. Measured: `auto through_pointer = fp(3);` answered unknown while the declaration is
    // plainly a function pointer.
    let the_base = base.clone();
    let wrapped = wrap(base, declarator, &inner, name, declares_an_object);
    let pointer_to_function = declarator.text().to_string().trim_start().starts_with("(*")
        || declarator.text().to_string().trim_start().starts_with("(&");
    if pointer_to_function
        && let Some(parent) = declarator.parent()
        && let Some(list) = parent
            .children()
            .find(|child| CppParamList::can_cast(child.kind().into()))
    {
        // **The pointer is to the function, not the function of the pointer**: `int (*fp)(int)` is
        // `Pointer { to: Function { returns: int } }`, and wrapping the pointer itself made it a function *returning*
        // `int*` — which is a different type and a different call.
        let function = Type::Function {
            returns: Arc::new(the_base),
            parameters: read_parameters(&list),
        };
        return if matches!(first_two_written(declarator), Some(('(', '&'))) {
            Type::Reference {
                to: Arc::new(function),
                rvalue: false,
            }
        } else {
            Type::Pointer {
                to: Arc::new(function),
            }
        };
    }
    wrapped
}

/// **The structured type a parameter declares** — `int n` → `int`, `const std::string& name` → `const std::string&`,
/// `T&& rest` → `T&&`, `char *text` → `char*`.
///
/// The parameter's own node is the anchor: a `CppParam` is a specifier sequence plus a declarator, exactly the two
/// halves [`type_of_declaration`] reads, and the declarator's operators (`*`, `&`, `&&`, `[]`, `(int)`) are applied
/// around the name by that reader. The parameter's **name is not part of the type**, so nothing has to be stripped
/// from a spelling — the tree already separates the two.
///
/// `declares_an_object` is `true`: a `ParamList` at the name's own level is what the declarator wraps, not a
/// function's parameter list — see [`type_of_declaration_named`] for the object/function distinction.
///
/// `None` for a parameter with no specifier sequence at all (an unreadable one), or one whose base type has the empty
/// spelling — this layer's way of saying "a type nobody can name". A caller that gets `None` records
/// [`DeclaredType::None`](crate::cache::summary::DeclaredType) rather than inventing a spelling.
pub fn type_of_a_parameter(parameter: &CppParam) -> Option<Type> {
    let specifiers = parameter.get_decl_specifiers()?;
    let declarator = parameter.get_declarator();
    let written = type_of_declaration(
        specifiers.syntax(),
        declarator.as_ref().map(CppAstNode::syntax),
        source_range(parameter.get_range()),
        true,
    );
    (!written.to_string().trim().is_empty()).then_some(written)
}

/// **The structured type a type-id writes** — `T`, `char`, `int*`, `const std::string&`, `int[4]`, `int(int)`.
///
/// A type-id is where the grammar puts a type that is not a declaration's own: a template argument
/// (`is_same<T, char>`), a cast's target, a `new` expression's allocation. Its shape is one
/// [`cpp_parser::CppDeclSpecifierSeq`] child plus the operators written around it, and the operators sit one level
/// down in two places depending on whether the type wrote a name:
///
/// ```text
/// int*                  TypeId > [DeclSpecifierSeq "int", Declarator "*"]      the operators are in a declarator
/// int[4]                TypeId > [DeclSpecifierSeq "int", ArrayType "[4]"]    … or directly, with no name
/// int(int)              TypeId > [DeclSpecifierSeq "int", FunctionType "(int)"]
/// ```
///
/// So this reads the specifiers once and then applies each wrapping child, **without parsing a spelling** — the
/// declaration path ([`type_of_declaration`]) needs a name to anchor a declarator, and a type-id has none.
///
/// `None` for a type-id with no specifier sequence (an unparsable one) or one whose base type is the empty
/// spelling, which is this layer's way of saying "a type nobody can name" — see [`type_of_declaration_named`].
pub fn type_of_a_type_id(type_id: &CppSyntaxNode) -> Option<Type> {
    let specifiers = type_id
        .children()
        .find(|child| cpp_parser::CppDeclSpecifierSeq::can_cast(child.kind().into()))?;
    let mut wrapped = read_specifiers(&specifiers);
    if wrapped.to_string().is_empty() {
        return None;
    }
    for child in type_id.children() {
        if CppDeclarator::can_cast(child.kind().into()) {
            // A declarator carries every operator written around a name — `*`, `&`, `&&`, `[4]`, `(int)` — and the
            // declaration reader already walks it outside in. A type-id has no name, so its own range is the anchor.
            wrapped = type_of_declaration(
                &specifiers,
                Some(&child),
                source_range(child.text_range()),
                false,
            );
        } else if CppArrayType::can_cast(child.kind().into()) {
            wrapped = Type::Array {
                of: Arc::new(wrapped),
                extent: array_extent(&child),
            };
        } else if CppParamList::can_cast(child.kind().into()) {
            wrapped = Type::Function {
                returns: Arc::new(wrapped),
                parameters: read_parameters(&child),
            };
        }
    }
    Some(wrapped)
}

/// **The range of the identifier a declarator declares** — its first `NameExpr`, which is the name.
///
/// First and not last, and the order is the opposite of the one `parameters_of` uses for a good reason: a
/// declarator's own name is written **before** everything that belongs to what it declares — a parameter list
/// (`f(int x)`), an array extent (`arr[N]`), an initializer (`x = f()`). So the first name in a declarator is the
/// declared one, and every name after it belongs to something else.
fn declared_name_range(declarator: &CppSyntaxNode) -> Option<SourceRange> {
    typed_descendants::<CppNameExpr>(declarator)
        .next()
        .map(|child| source_range(child.get_range()))
}

/// The specifier sequence's contribution: the base type, with its leading `const`/`volatile` kept.
///
/// **Attributes and declaration specifiers are dropped**, and that is the bug this function was written for: the
/// old spelling-based reader answered `const [[nodiscard]] constexpr size_type` for a return type, because it
/// stripped a list of known keywords from text rather than reading the syntax. Here the only nodes that contribute
/// are the ones that *are* the type — a builtin, a name, a `decltype`, and an elaborated keyword, whose
/// `struct`/`union` tag is kept on the type itself — and everything else (`const`, `volatile`, storage class,
/// `constexpr`, attributes) is dropped because it is not part of what the type is *called*.
///
/// # Why the builtin words are gathered rather than taken from the first node
///
/// `unsigned long long` parses as **three** `BuiltinType` nodes — one per word — so reading the first gives
/// `unsigned`, which is a different type from the one the file wrote. They are joined in the order they appear,
/// which is the order the words are written in, and that is the whole rule: a builtin type's name *is* its words.
///
/// The qualifiers are dropped rather than modelled, and the reason is the same one [`Type`] gives for keeping
/// spellings: this layer does not resolve aliases, so `const Int` and `Int` are already two names for one type, and
/// a `const` on the base would be a third axis no query here asks about.
/// Is this builtin specifier's text a **`typeof`/`decltype` spelling** — C23's, GNU's, or C++'s own?
fn is_a_typeof_spelling(word: &str) -> bool {
    let name = word.split('(').next().unwrap_or(word).trim();
    matches!(
        name,
        "typeof"
            | "typeof_unqual"
            | "__typeof__"
            | "__typeof"
            | "__decltype"
            | "decltype"
            | "__typeof_unqual__"
    )
}

/// The type a `typeof(…)`/`decltype(…)` specifier denotes, when its payload is a **type-id**.
///
/// `None` when the payload is an expression — `typeof(value)` — because that answer needs the semantic model and this
/// reader is given a tree and nothing else.
fn the_type_a_typeof_names(node: &CppSyntaxNode) -> Option<Type> {
    // The payload is the node inside the parentheses; a type-id is written as a TypeId holding a
    // DeclSpecifierSeq, which is the node this reader understands.
    let payload = node.descendants().find(|child| {
        CppTypeId::can_cast(child.kind().into())
            || cpp_parser::CppDeclSpecifierSeq::can_cast(child.kind().into())
    })?;
    let specifiers = if cpp_parser::CppDeclSpecifierSeq::can_cast(payload.kind().into()) {
        payload
    } else {
        payload
            .children()
            .find(|child| cpp_parser::CppDeclSpecifierSeq::can_cast(child.kind().into()))?
    };
    let read = read_specifiers_named(&specifiers, None, source_range(specifiers.text_range()));
    // An elaborated name keeps its keyword on the type: `struct point` reaches this reader as a specifier sequence
    // holding BuiltinType "struct" and NamedType "point", and the answer is `Type::ElaboratedRecord` around `point`
    // — the class question sees through it, and C's conversion rule reads the tag. A payload that resolved to
    // nothing is not an answer.
    (!read.to_string().trim().is_empty()).then_some(read)
}
pub(crate) fn read_specifiers(specifiers: &CppSyntaxNode) -> Type {
    read_specifiers_named(specifiers, None, source_range(specifiers.text_range()))
}

/// **Does this specifier sequence deduce the type it declares?** — see the note at the top of
/// [`read_specifiers_named`] for the measurement and for why the `typeof` family is asked here.
///
/// The first **significant** token is the whole question. A keyword kind answers it for `auto` and `decltype`; the
/// contextual spellings are compared here because no kind exists for them, and `__auto_type` is GNU's `auto`
/// (`__auto_type x = f();` is the shape that appears in the macro bodies of real C headers).
fn specifiers_deduce_the_type(specifiers: &CppSyntaxNode) -> bool {
    use cpp_parser::CppTokenKind;
    let first = specifiers.descendants_with_tokens().find_map(|element| {
        let token = element.into_token()?;
        match CppTokenKind::from(token.kind()) {
            CppTokenKind::Whitespace
            | CppTokenKind::Newline
            | CppTokenKind::LineComment
            | CppTokenKind::BlockComment => None,
            _ => Some(token),
        }
    });
    let Some(first) = first else {
        return false;
    };
    match CppTokenKind::from(first.kind()) {
        // **`decltype`, and the whole `typeof` family, are one keyword kind already.** The lexer maps `typeof`,
        // `typeof_unqual`, `__typeof__` and `__typeof` to [`CppTokenKind::DecltypeKeyword`], so this is a question
        // about a **kind** rather than about a spelling — and it is asked here, once, instead of in every rule that
        // reads a type.
        CppTokenKind::DecltypeKeyword => true,
        // **`auto` keeps its spelling**: it is the marker the deduction path reads (`is_a_deduced_type`), and a
        // declaration that answered "no type" instead lost its deduction — measured, two session tests went red when
        // this arm included `AutoKeyword`.
        _ => false,
    }
}

/// [`read_specifiers`], with the name the declaration declares — see [`type_of_declaration_named`].
pub(crate) fn read_specifiers_named(
    specifiers: &CppSyntaxNode,
    declared_name: Option<&str>,
    // Where the declared name is, so that a specifier which *is* that name (an out-of-line definition's
    // `LuaLexer::LuaReserved`) is told apart from a type that merely ends the same way (`std::any any`).
    declared_range: SourceRange,
) -> Type {
    // **A specifier that *deduces* the type declares no written type**, and the answer is the empty spelling — the
    // one [`type_of_declaration_named`] returns before wrapping a declarator, which records `type_of: None`.
    //
    // The construct is not a type and never was: `auto` and `decltype(…)` are keywords whose kind the lexer knows,
    // while the `typeof` family is C23's and GNU's (`typeof`, `typeof_unqual`, `__typeof__`, `__typeof`,
    // `__auto_type`) and is **contextual** — a C++ file may name a variable `typeof` — so no keyword kind exists for
    // it, and the word is asked in this one place rather than in every rule that reads a type.
    //
    // Measured on libuv 1.53.1's Windows build (`docs/c-support.md` §7): the declaration
    // `__typeof__ ((void)0, *__atomic_exchange_ptr) v = (VAL);` inside GCC's `atomic_exchange_explicit` recorded
    // `type_of: Some("void")` — the `BuiltinType` inside the `typeof`'s own argument won the walk below — and
    // `assign-type-check` then reported `v`'s initialisation as a conversion "from `int` to `void`", twice over a
    // name no reader wrote. A deduced type is the case the rule's own documentation says is not its question.
    if specifiers_deduce_the_type(specifiers) {
        return Type::Builtin {
            spelling: String::new(),
        };
    }

    let mut builtin: Vec<String> = Vec::new();
    // The **last** name in the sequence, and the last unmodelled node — see the two notes below.
    let mut named: Option<Type> = None;
    let mut spelling = None;
    // Was a class-like **body** written here without a name in front of it? See the answer below.
    let mut an_unnamed_body = false;
    // Was an **elaborated keyword** (`struct`, `class`, `union`, `enum`) written here? See the `BuiltinType` arm.
    let mut elaborated = false;
    // **Which C record tag**, when the keyword was `struct`/`union` — see [`RecordTag`]. `class` and `enum` are
    // elaborated too and are not record tags.
    let mut record_tag: Option<RecordTag> = None;
    // Was a **`const`** written in the sequence, before the type's name? See the end of this function.
    let mut qualifiers_written = Qualifiers::NONE;

    for child in specifiers.children_with_tokens() {
        let Some(node) = child.into_node() else {
            continue;
        };

        match CppSyntaxKind::from(node.kind()) {
            // The words of a builtin, in order — see the note above about `unsigned long long`.
            CppSyntaxKind::BuiltinType => {
                let word = written_trimmed(&node);
                if word.is_empty() {
                    continue;
                }
                // **An elaborated keyword is not a type, and this is where it was being taken for one.** The
                // grammar reads `struct exarg` as **two** nodes —
                //
                // ```text
                // DeclSpecifierSeq "struct exarg"
                //   BuiltinType "struct"
                //   NamedType "exarg"
                // ```
                //
                // — so `builtin` was non-empty and won the answer below, while `named` held the only spelling
                // anything looks up. Measured: `typedef struct exarg exarg_T;` recorded `type_of: Some("struct")`,
                // the alias's target (which a cross-file lookup reads out of that field) was `struct`, and
                // `exarg_T` — the receiver of thousands of member questions in neovim — answered a member list of
                // zero. `unsigned long long` is unaffected: those words *are* the type.
                // **A C record's keyword is evidence, and it is kept.** `struct point` and `typedef int point;` write
                // the same name and mean different things, so the tag travels on the type ([`RecordTag`]) instead
                // of being dropped here. `class` and `enum` are elaborated specifiers too and are *not* C record
                // tags: a class is C++, and an enumeration is an arithmetic type.
                if let Some(tag) = RecordTag::of_a_word(&word) {
                    elaborated = true;
                    record_tag = Some(tag);
                } else if word == "class" || word == "enum" {
                    elaborated = true;
                } else if is_a_typeof_spelling(&word) {
                    // **`typeof(struct point)` *is* the type it names.** The payload of a `typeof`/`decltype` specifier
                    // is a type-id when the language allows one (C23's `typeof`, GNU's `__typeof__`), and the spelling
                    // is not: without this the fact recorded `typeof(struct point)`, which no scope and no member list
                    // has ever heard of. Measured on a nine-file C corpus: `origin.x` and `other_pointer->x` answered
                    // nothing, and `copy` recorded `typeof(value)` as its own type.
                    //
                    // An **expression** payload (`typeof(value)`) still needs the semantic model, which the fact builder
                    // does not have — it keeps its spelling here and the query path resolves it.
                    match the_type_a_typeof_names(&node) {
                        Some(denoted) => named = Some(denoted),
                        None => builtin.push(word),
                    }
                } else {
                    builtin.push(word);
                }
            }
            // A name: `Widget`, `std::vector<int>`, `T`, and the dependent form `typename T::value_type`. A plain
            // name is a `NamedType` and a template-id a `TemplateType` — see [`CppSyntaxKind::NamedType`].
            CppSyntaxKind::NamedType
            | CppSyntaxKind::TemplateType
            | CppSyntaxKind::TypenameType
            | CppSyntaxKind::QualifiedType => {
                // **The declarator's own qualified name is not a type.** An out-of-line definition writes it in the
                // specifier sequence — `std::map<std::string, LuaTokenKind> LuaLexer::LuaReserved = { … }` — and taking
                // "the last name" as the type recorded `LuaLexer::LuaReserved`. It is recognisable without guessing: the
                // spelling ends with `::` and the name being declared, and a *type* never does.
                let written = node.text().to_string();
                let written = written.trim();
                // **A declarator's qualified name, not a type that happens to end the same way.** The range is what
                // tells the two apart: `LuaLexer::LuaReserved` ends exactly where the declared name ends, while
                // `std::any any` writes the type *before* the name, one space short. Without the range the guard also
                // dropped `std::pair`, `std::string` … — every declaration whose type's last segment was its own name —
                // and an empty specifier sequence answered `void`: measured, `std::any any = 1;` hovered as `void any;`
                // and `type_at(any)` answered `void`.
                let is_the_declared_name = declared_name.is_some_and(|name| {
                    usize::from(node.text_range().end()) == declared_range.end_offset()
                        && written
                            .strip_suffix(name)
                            .is_some_and(|prefix| prefix.ends_with("::"))
                });
                if !is_the_declared_name && let Some(found) = read_named(&node) {
                    named = Some(found);
                }
            }
            // **`auto` and `decltype` are types this layer does not model**, and each is a spelling a caller
            // resolves elsewhere: `auto` is the placeholder the inference layer substitutes into, and
            // `decltype(x)` is an expression this layer would have to type to know. Keeping the spelling is what
            // lets the caller recognise them.
            CppSyntaxKind::AutoType | CppSyntaxKind::DecltypeType => {
                let written = written_trimmed(&node);
                if !written.is_empty() && named.is_none() {
                    named = Some(Type::named(written));
                }
            }
            // Not part of what the type is called. Qualifiers, attributes, storage class, `constexpr`, `inline`,
            // `friend` — a caller that needs to know a declaration was `static` or `friend` asks the declaration.
            //
            // **Except `const` and `volatile`, which are part of the type they are written on** — see the end of this
            // function. `volatile` used to be in the list below, which is how `volatile S v;` became `const S`: the
            // word was skipped and the answer was then built as if every qualified type were a `const` one
            // (`docs/worklog.md` P1-3).
            CppSyntaxKind::ConstQual => {
                qualifiers_written = qualifiers_written.with(Qualifiers::CONST);
            }
            CppSyntaxKind::VolatileQual => {
                qualifiers_written = qualifiers_written.with(Qualifiers::VOLATILE);
            }
            CppSyntaxKind::RestrictQual
            | CppSyntaxKind::Attribute
            | CppSyntaxKind::AttributeList
            | CppSyntaxKind::FriendDecl
            | CppSyntaxKind::StaticSpec
            | CppSyntaxKind::ExternSpec
            | CppSyntaxKind::ThreadLocalSpec
            | CppSyntaxKind::MutableSpec
            | CppSyntaxKind::RegisterSpec
            | CppSyntaxKind::InlineSpec
            | CppSyntaxKind::VirtualSpec
            | CppSyntaxKind::ExplicitSpec
            | CppSyntaxKind::ConstexprSpec
            | CppSyntaxKind::NoexceptSpec
            | CppSyntaxKind::AlignasSpec => {}
            // **An elaborated specifier whose class body is here**: `struct Widget { … }` is a definition, and the
            // type it declares is named by the `NameExpr` inside it — which the arms above do **not** return,
            // because the name is a *child* of this node rather than a sibling of it:
            //
            // ```text
            // DeclSpecifierSeq "struct Plain { int d; }"
            //   StructDef "struct Plain { int d; }"
            //     NameExpr "Plain"          <- the tag, one level down
            //     ClassBody "{ int d; }"
            // ```
            //
            // Reading it here is what makes `struct Plain { int d; } plain;` type `plain` as `Plain`; before, the
            // whole sequence was an *anonymous* body to this function, so the fact carried no type at all and
            // `plain.d` could not be answered. And for a `typedef`, the tag is what the members are filed under
            // (`typedef struct Tag { int d; } Alias;` files `d` under `Tag`), so the alias's target has to be the
            // tag rather than the definition's text.
            //
            // **Unless there is no name**, and then this is the only thing in the sequence that says anything at
            // all: `static const struct { unsigned char left; unsigned char right; } priority[] = …` is an
            // **unnamed** class type, and this layer cannot spell it. The answer is the empty spelling below and
            // *not* `void` — see the note there.
            CppSyntaxKind::ClassDef
            | CppSyntaxKind::StructDef
            | CppSyntaxKind::UnionDef
            | CppSyntaxKind::EnumDef
            | CppSyntaxKind::EnumClassDef => {
                let tag = node
                    .children()
                    .filter(|child| CppNameExpr::can_cast(child.kind().into()))
                    .map(|child| written_trimmed(&child))
                    .find(|written| !written.is_empty());
                match tag {
                    // Assigned rather than only filled when empty: a tag is a name of the declaration's own, and
                    // the "last name wins" rule below is exactly the one that should apply to it.
                    Some(tag) => {
                        // **A definition writes its keyword too.** `struct point { … } origin;` carries the
                        // keyword on the definition node rather than as a sibling `BuiltinType`, and `origin` is
                        // still a `struct point` — so the tag is read from the node's own kind. `class` and `enum`
                        // definitions are not C record tags.
                        record_tag = match CppSyntaxKind::from(node.kind()) {
                            CppSyntaxKind::StructDef => Some(RecordTag::Struct),
                            CppSyntaxKind::UnionDef => Some(RecordTag::Union),
                            _ => record_tag,
                        };
                        named = Some(Type::named(tag));
                    }
                    None => an_unnamed_body = true,
                }
            }
            // **Anything else is not a type's name**, and the rule is the converse of the one above: what a file
            // writes in a specifier sequence that this layer has no rule for is a *keyword* far more often than it
            // is a type. Measured, the fallback that used to stand here produced `friend constexpr
            // iter_difference_t` for a friend declaration — a spelling that is not a type and cannot resolve. So a
            // node with no rule is kept only as a **last resort**, for the file that writes something this layer
            // does not model and would otherwise answer `void` for.
            _ => {
                let written = written_trimmed(&node);
                if !written.is_empty() && spelling.is_none() {
                    spelling = Some(Type::named(written));
                }
            }
        }
    }

    // **A `const` written before the type's name stays with it.** This function used to drop it, with the argument
    // that "this layer does not resolve aliases, so `const Int` and `Int` are already two names for one type" — and
    // that argument is true about *lookup*, which is what [`base_type_name`] and [`Type::class_name`] strip
    // qualifiers for. It is false about the two questions a **declaration's recorded type** answers: whether a value
    // converts to it (`const char*` accepts a string literal and `char*` does not, which is where a production
    // project's `static constexpr const char* Name = "…";` was reported as "does not convert to `char*`"), and what
    // a reader is shown — the hover on that declaration said `char*`, which is not the type the file wrote.
    //
    // **The last name wins**, and the shape the rule exists for is a macro standing where a specifier goes: the
    // grammar reads `_EXPORT_STD extern "C++" __PURE_APPDOMAIN_GLOBAL _CRTDATA2_IMPORT istream cin;` as one
    // specifier sequence holding three names, and the type is the **last** of them. No C++ type is spelled as two
    // unqualified names in a row — `unsigned long` is two *keywords*, and a keyword is not a `NameExpr` — so the
    // count is the whole rule.
    //
    // Measured, and it is what made `std::cin` unanswerable: MSVC's `<iostream>` declares `cin` twice, and a reader
    // that took the first name recorded `__PURE_APPDOMAIN_GLOBAL` where the cooked reading of the same line recorded
    // `istream`, so the two declarations disagreed about the type and neither answered.
    let answer = if !builtin.is_empty() {
        Type::builtin(builtin.join(" "))
    } else if let Some(named) = named {
        // **The tag wraps the name it was written before.** `struct point` is one type whose written keyword has to
        // survive the fact boundary — see [`RecordTag`] — and the wrapper is transparent to lookup and to the
        // conversion relation, so only its display and C's record rule read it.
        match record_tag {
            Some(tag) => Type::ElaboratedRecord {
                tag,
                of: Arc::new(named),
            },
            None => named,
        }
    } else if (an_unnamed_body || elaborated) && spelling.is_none() {
        // **A class body nothing named is a type, and it has no spelling here.** `void` is not "no answer": it is a
        // *different type*, and recording it made `static const struct { … } priority[];` answer `void[]` — measured
        // on the `LuaLexer.cpp` fixture this was written for, and the hover then printed the wrong signature instead
        // of the file's own text. The empty spelling is what [`declared_type_of`] reads as "no type to name", which
        // is the honest answer for a spelling a compiler would print as `struct { … }` and this layer does not model.
        //
        // **An elaborated keyword with no name after it is the same answer**, and it is the leftover half of the
        // `BuiltinType` note above: `struct` where an unexpanded macro should have named the type. Returning `void`
        // would claim a type the file never wrote.
        return Type::builtin("");
    } else {
        spelling.unwrap_or_else(|| Type::builtin("void"))
    };
    match qualifiers_written.is_none() {
        true => answer,
        false => Type::Qualified {
            of: Arc::new(answer),
            qualifiers: qualifiers_written,
        },
    }
}

/// **Where the argument list that ends this spelling starts**, if one does.
///
/// `std::vector<int>` → the `std::vector` cut; `A<B<int>>` → the `A` cut (the brackets nest, so the first `<` is the
/// one whose partner is the last character); `Base<T>::reference` → `None`, because the list is not at the end and
/// what follows it is part of the name; `Foo<int>::Bar<int>` → the `Bar` cut, which is the group that ends the
/// spelling.
///
/// A byte scan with a depth counter, which is enough: the text is a type spelling, and a `<` inside a *string* is not
/// a shape a type has.
fn trailing_template_id(written: &str) -> Option<usize> {
    let bytes = written.as_bytes();
    if bytes.last() != Some(&b'>') {
        return None;
    }

    // **The group that closes at the last byte**, not the first group written: the openings are stacked, so the one
    // popped when the depth falls to zero *and the bracket is the last character* is the answer.
    let mut depth = 0usize;
    let mut openings: Vec<usize> = Vec::new();
    for (at, byte) in bytes.iter().enumerate() {
        match byte {
            b'<' => {
                depth += 1;
                openings.push(at);
            }
            b'>' => {
                if depth == 0 {
                    // Unbalanced: not a template-id, and the name keeps its spelling.
                    return None;
                }
                depth -= 1;
                let opening = openings.pop()?;
                if depth == 0 && at + 1 == bytes.len() {
                    return Some(opening);
                }
            }
            _ => {}
        }
    }

    None
}

/// A name **without** its arguments, and the arguments beside it: `std::vector<int>` is the class `std::vector`
/// with one argument.
///
///
/// The parser folds a whole qualified name — qualifiers, the template argument list and all — into **one
/// `NameExpr`**, so its text is `std::vector<int>` and the argument list is a *child* of it. So the two readings a
/// caller needs come from one node, and the cut between them is the first `<`:
///
/// ```text
/// what a class question asks        `std::vector`     what has members
/// what a consumer shows             `std::vector<int>`  [`Type::Display`] writes it back
/// ```
///
/// Keeping the arguments **out** of the name rather than in it is what makes [`Type::class_name`] a field read
/// instead of a second parse, and what makes a type with arguments compare unequal to the same class without them —
/// `std::vector` and `std::vector<int>` are different types, and a `std::vector` written as a template argument is
/// not a vector of nothing.
///
/// The arguments are read from their own child rather than by parsing the text, because an argument's text can
/// contain commas and parentheses that a splitter would get wrong.
fn read_named(node: &CppSyntaxNode) -> Option<Type> {
    let written = written_trimmed(node);
    if written.is_empty() {
        return None;
    }

    // **The argument list has to be the *end* of the spelling.** Cutting at the first `<` took `Base<T>::reference`
    // as the class `Base<T>` — the `::reference` vanished, so a `typedef typename _Base::reference reference;`
    // recorded a type that names a class rather than the alias it is, and a hover on the variable deduced from it
    // printed the class. A template-id is a spelling that **ends** in its argument list; a qualified name with one in
    // the middle is not one, and this layer's model has no place to keep it, so the whole spelling stays the name.
    let trailing = trailing_template_id(&written);
    let (name, arguments) = match trailing {
        Some(at) => {
            let wanted = written[at..].trim().to_string();
            let list = node
                .descendants()
                .filter(|child| {
                    CppSyntaxKind::from(child.kind()) == CppSyntaxKind::TemplateArgumentList
                })
                // **The last list whose text is the group that ends the spelling** — `Foo<int>::Bar<int>` has two
                // identical-looking lists and only the second one is the type's own.
                .filter(|list| list.text().to_string().trim() == wanted)
                .last()
                .map(|list| read_template_arguments(&list))
                .unwrap_or_default();
            (written[..at].trim_end().to_string(), list)
        }
        None => (written, Vec::new()),
    };

    if name.is_empty() {
        return None;
    }

    Some(Type::Named { name, arguments })
}

/// The types written in a template argument list, in order.
///
/// Three shapes, and each is a different answer rather than a different syntax:
///
/// * a **type** (`std::vector<int>`) is read as one;
/// * a **non-type argument** (`std::array<int, 4>`) is a value, and this layer models no values — so it is read as
///   the name of what was written, which is what makes `std::array<int, 4>` ask about `std::array` and not about
///   `std::array<int, 4>`;
/// * a **pack expansion** (`std::tuple<Args...>`) is a parameter standing for several arguments, which is a shape
///   of its own because substituting into it is not substituting into a name.
pub(crate) fn read_template_arguments(list: &CppSyntaxNode) -> Vec<Type> {
    let mut arguments = Vec::new();

    for child in list.children() {
        let kind = CppSyntaxKind::from(child.kind());

        // A pack expansion is written as an argument ending in `...` — the parser gives it a node of its own, and
        // a spelling that ends in the ellipsis is the reading that does not depend on which node it chose.
        let text = child.text().to_string();
        let trimmed = text.trim();
        if trimmed.ends_with("...") {
            let inner = trimmed.trim_end_matches('.').trim();
            arguments.push(Type::Pack {
                of: Arc::new(Type::named(inner)),
            });
            continue;
        }

        match kind {
            CppSyntaxKind::TemplateArgument => {
                arguments.push(read_argument(&child));
            }
            _ => arguments.push(Type::named(trimmed)),
        }
    }

    arguments
}

/// One template argument: its type if it writes one, and its own spelling otherwise.
fn read_argument(node: &CppSyntaxNode) -> Type {
    // `typename T::type` is a dependent name: the parser wraps it, and the `typename` keyword is a claim that what
    // follows is a type. The name is what this layer can carry.
    for child in node.children_with_tokens() {
        let Some(inner) = child.into_node() else {
            continue;
        };

        match CppSyntaxKind::from(inner.kind()) {
            // Both wrappers: a written type name is what this arm is for, and a plain name is a `NamedType` while a
            // template-id is a `TemplateType`.
            CppSyntaxKind::TemplateType | CppSyntaxKind::NamedType => {
                if let Some(found) = read_named(&inner) {
                    return found;
                }
            }
            CppSyntaxKind::BuiltinType => {
                return Type::builtin(inner.text().to_string().trim());
            }
            _ => {}
        }
    }

    Type::named(node.text().to_string().trim())
}

/// Does this node's span **contain the start** of that range?
///
/// The weaker test, and the right one for walking *down* a declarator: a declarator's span ends at its own last
/// child, and for `* p` that is the `NameExpr`'s end — except in the shapes where a trailing space puts the end one
/// byte past the name and an extent or a parameter list puts it further. Asking whether the node's span contains
/// the name **whole** is therefore the wrong question on the way down (`* p`'s inner declarator ends where the name
/// does, so it does not "cover" it), while asking whether it contains the name's *start* is exactly the question
/// every level of the chain answers yes to.
fn reaches(node: &CppSyntaxNode, range: SourceRange) -> bool {
    let own = node.text_range();
    usize::from(own.start()) <= range.start_offset && usize::from(own.end()) >= range.start_offset
}

/// The declarator **whose direct child is the name** — the bottom of the chain, where wrapping starts.
///
/// A declarator tree puts the name at the bottom: `* p` is a `Declarator` holding a `Declarator` holding the
/// `PointerType`, and a `NameExpr` holding `p`. This is the node whose *direct* child is that name, and finding it
/// is the whole of the walk below.
///
/// # Why the descent is by the name's *start*
///
/// Because a declarator's span is not required to contain the name whole. `* p`'s inner declarator spans `"* "` —
/// `(6, 8)` — while the name is `(8, 9)`: the end is one byte short, so a descent that asked "does this child
/// contain the name" would refuse the very node it is looking for and stop at the outer one, which is the shape
/// that read `Widget* p` as `Widget`.
fn declarator_holding_the_name(declarator: &CppSyntaxNode, name: SourceRange) -> CppSyntaxNode {
    let mut node = declarator.clone();

    loop {
        let next = node
            .children()
            .filter(|child| CppDeclarator::can_cast(child.kind().into()))
            .find(|child| reaches(child, name));

        match next {
            Some(child) => node = child,
            None => return node,
        }
    }
}

/// **Wrap `base` in everything the declarator wrote around the name** — from the outside in.
///
/// # Why the outside comes first
///
/// Because that is the order the type is built in, and the parentheses are what make it so. Without them a
/// declarator reads left to right and the operators apply in the order they are met: `Widget* p` is a pointer to
/// `Widget`, and iterating the levels from the name outwards gets that right by accident. With them the reading
/// flips: `int (*p)[4]` is a pointer to an array, and `typedef void (*Callback)(int)` is a pointer to a function —
/// while the same tokens without parentheses (`int *p[4]`, `void *Callback(int)`) are an array of pointers and a
/// function returning a pointer. A walk that started at the name produced `void*(int)` for the third of those:
/// **a function returning a pointer, which is the type the file did not write**.
///
/// # The rule at one level
///
/// ```text
/// a child Declarator            the way further in: recurse, then apply this level's operators to the result
/// no child Declarator           the name is here: apply this level's operators to the base
/// ```
///
/// and "this level's operators" are its children that are not that declarator — `PointerType`, `ReferenceType`,
/// `ArrayType`, `ParameterList`. The chain always ends at a level whose child *is* the name, because that is what
/// [`declarator_holding_the_name`] descended to; the `innermost` argument is only the stop condition.
///
/// A `ParameterList` is an operator like the others, and that is the whole of the difference between a function and
/// a pointer to one: `int f(int)` has the list at the level holding `f`, while `int (*f)(int)` has it at the level
/// *outside* the parentheses, so the pointer is applied first and the list wraps the pointer.
fn wrap(
    base: Type,
    outermost: &CppSyntaxNode,
    innermost: &CppSyntaxNode,
    name: SourceRange,
    // **Is the declared thing an object?** See [`type_of_declaration_named`]: an object's parameter list at the
    // name's own level is its **constructor call**, not its type.
    declares_an_object: bool,
) -> Type {
    /// One operator at one level, applied to the type read so far.
    ///
    /// `None` for a node that is not an operator, which is most of them: a `NameExpr`, a `DeclSpecifierSeq`, an
    /// initializer, an attribute. The caller loops rather than matching, because a level can hold more than one
    /// operator (`int (*p)[4]`), and the order among them is the order they are written in.
    ///
    /// `reserve_the_list` is false exactly for the level that holds the name of an **object** — that level's
    /// parameter list is the constructor call, and wrapping it would answer the function type.
    fn apply(wrapped: &Type, node: &CppSyntaxNode, reserve_the_list: bool) -> Option<Type> {
        // **The three pointer kinds are one node type**: `*`, `&` and `&&` are a `CppPointerType`, and the reference questions are
        // its own — the `&&` used to be read from the node's text.
        if let Some(pointer) = CppPointerType::cast(node.clone()) {
            return Some(if pointer.is_reference() {
                Type::Reference {
                    to: Arc::new(wrapped.clone()),
                    rvalue: pointer.is_rvalue_reference(),
                }
            } else {
                Type::Pointer {
                    to: Arc::new(wrapped.clone()),
                }
            });
        }
        if CppArrayType::can_cast(node.kind().into()) {
            return Some(Type::Array {
                of: Arc::new(wrapped.clone()),
                extent: array_extent(node),
            });
        }
        if CppParamList::can_cast(node.kind().into()) {
            // **An object's own parameter list is its constructor call**, not its type — see
            // [`type_of_declaration_named`]. The flag is false only at the level that holds the name, so
            // `int (*fp)(int)` (a list at the *pointer*'s level) still wraps into a function type.
            if !reserve_the_list {
                return None;
            }
            return Some(Type::Function {
                returns: Arc::new(wrapped.clone()),
                parameters: read_parameters(node),
            });
        }
        // **A nested declarator that is not the way down is an operator wrapper.**
        //
        // The tree keeps the derived-type part of a declaration in a declarator of its own: `Widget* w` has the star inside an
        // inner `Declarator` holding a `PointerType`, while the **name** sits at the outer level. [`at_level`] walks only the
        // declarators that *reach the name*, and it treats everything else as an ordinary child — which is right for a `NameExpr`
        // and wrong for this, so the star was never applied and `Widget* w` read as `Widget`. Measured: four type tests and three
        // semantic ones failed on it.
        //
        // Recursing here applies the wrapper's own operators, in the order they are written, to what has been read so far — which
        // is what [`at_level`] would have done with them had they been written one level up.
        if !CppDeclarator::can_cast(node.kind().into()) {
            return None;
        }
        let mut wrapped = wrapped.clone();
        for inner in node.children() {
            // A nested declarator is an operator wrapper and never the name's own level: a parameter list it
            // holds belongs to a pointer (or a reference), so it always wraps into a function type.
            if let Some(next) = apply(&wrapped, &inner, true) {
                wrapped = next;
            }
        }
        Some(wrapped)
    }

    /// The type of one declarator level, given the type the level **inside** it produced.
    ///
    /// `inside` is the specifiers' type when this is the level holding the name, and `None` when the level inside
    /// this one is still to be read — which is why the parameter is an `Option` and why the operators are applied
    /// whether or not it is `Some`: a level that wraps nothing yet still *has* operators to contribute, and
    /// skipping them because the inner answer had not arrived yet is how `Widget* p` came back as `Widget`.
    fn at_level(
        level: &CppSyntaxNode,
        name: SourceRange,
        inside: Option<Type>,
        base: &Type,
        declares_an_object: bool,
        innermost: &CppSyntaxNode,
    ) -> Type {
        // **The way down is not an operator**, and this is the rule rather than a special case: the operators of a
        // declaration are the nodes that are *not* on the path from the type to the name. Without the filter,
        // `(*p)`'s only child is `*p` and the pointer would be applied twice.
        let mut wrapped = inside.unwrap_or_else(|| base.clone());
        for child in level.children() {
            // **Only a `Declarator` can be the way down**, and the test is its kind rather than "does it contain the
            // name". The containment test is true of a `ParameterList` and an `ArrayType` as well — they are written
            // after the name and their spans reach past it — so using it skipped exactly the operators this function
            // exists to apply, which is how `void (*Callback)(int)` came back as `void*(int)`.
            if CppDeclarator::can_cast(child.kind().into()) && reaches(&child, name) {
                continue;
            }
            // **The level that holds the name owns its list.** An object's list there is its constructor call, so
            // the list is reserved for no one; every other level's list belongs to a pointer and wraps.
            let at_the_name = level.text_range() == innermost.text_range();
            if let Some(next) = apply(&wrapped, &child, !(declares_an_object && at_the_name)) {
                wrapped = next;
            }
        }

        wrapped
    }

    // The levels from the outside in, **found by the descent that already exists** rather than by a climb:
    // [`declarator_holding_the_name`] walks from the outermost declarator to the one holding the name, one strict
    // narrowing step at a time, and the path it takes *is* the list of levels. Writing the walk a second time here
    // — upwards — is what produced an eight-gigabyte allocation, because `ancestors()` can answer with the node it
    // was asked about and a loop that walks it never advances.
    let mut levels: Vec<CppSyntaxNode> = vec![outermost.clone()];
    let mut current = outermost.clone();
    while current.text_range() != innermost.text_range() {
        let Some(down) = current
            .children()
            .filter(|child| CppDeclarator::can_cast(child.kind().into()))
            .find(|child| reaches(child, name))
        else {
            break;
        };
        levels.push(down.clone());
        current = down;
    }

    // Applied **outside in**, and that direction is the whole of the difference between a function and a pointer to
    // one. Read the levels from the name outwards and each one is something done *to* what is inside it — that is
    // what the parentheses are for, and it is why a member's own type is a function of the level nearest the name
    // rather than of the outermost one:
    //
    // ```text
    // int (*f(int))(int)   `f`    → call it with an int            → `int(*)(int)(int)`'s inner part
    //                      `*f`   → dereference that               → `int(*)(int)`
    //                      `(*f)(int)` → call *that* with an int   → `int`
    // ```
    //
    // so iterating **innermost first** builds the type the declaration wrote, and iterating outermost first builds
    // `void*(int)` for `void (*cb)(int)` — a function returning a pointer where the file wrote a pointer to a
    // function. Measured: five tests failed on that one inversion, and the two about arrays failed on it as well
    // (`int (*p)[4]` came back as a function).
    let mut wrapped: Option<Type> = None;
    for level in levels.iter().rev() {
        wrapped = Some(at_level(
            level,
            name,
            wrapped,
            &base,
            declares_an_object,
            innermost,
        ));
    }

    wrapped.unwrap_or(base)
}

/// The `[4]` of an array declarator, when it is a number this layer can read.
///
/// `None` for `[]` **and** for `[N]` — a size that is a name is a value this layer does not have, and the extent
/// of an array is not a question any query here asks. It is recorded so that a consumer showing the type can write
/// it back.
fn array_extent(node: &CppSyntaxNode) -> Option<usize> {
    let text = node.text().to_string();
    let inside = text
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim();
    inside.parse().ok()
}

/// The parameters of a `ParameterList`, as types — for a function type's shape.
pub(crate) fn read_parameters(list: &CppSyntaxNode) -> Vec<Type> {
    let mut parameters = Vec::new();

    for parameter in list.children() {
        if !CppParam::can_cast(parameter.kind().into()) {
            continue;
        }

        let specifiers = parameter
            .children()
            .find(|child| cpp_parser::CppDeclSpecifierSeq::can_cast(child.kind().into()));
        let declarator = parameter
            .children()
            .find(|child| CppDeclarator::can_cast(child.kind().into()));

        let Some(specifiers) = specifiers else {
            continue;
        };

        // A parameter with no declarator (`void f(int)`) declares no name: the whole of it is the type.
        match declarator {
            Some(declarator) => {
                // **A parameter written without a name is all type** — `void take(ctx*)`. The declarator holds the
                // pointer and no name at all, and the fallback took the `*` for a *name* and stripped it: measured,
                // `void take(ctx*)` read the parameter as `ctx`, so a call through a function pointer whose signature
                // is `(ctx*, void*)` was compared against `(ctx, void)` and a correct call was reported.
                let Some(named) = typed_descendants::<CppNameExpr>(&declarator).next() else {
                    let written = format!(
                        "{} {}",
                        subtree_text_spaced(&specifiers),
                        CppDeclarator::cast(declarator.clone())
                            .map(|typed| typed.get_type_suffix())
                            .unwrap_or_default()
                    );
                    parameters.push(parse_type_spelling(written.trim()));
                    continue;
                };
                let name = source_range(named.get_range());
                // A parameter is an object: a list of its own is the constructor call of a default argument
                // shape, not a function type.
                parameters.push(type_of_declaration(
                    &specifiers,
                    Some(&declarator),
                    name,
                    true,
                ));
            }
            None => parameters.push(read_specifiers(&specifiers)),
        }
    }

    parameters
}
/// **Is this written type one the compiler deduces?** — `auto`, and every spelling of it: `auto&`, `const auto&`,
/// `auto&&`, `decltype(auto)`, and an `auto*`.
///
/// The decorations are part of the *deduction*, not part of a type: `const`, `volatile`, `&`, `&&` and `*` are what
/// `auto` is being deduced **from**, so a comparison against exactly `"auto"` treats `auto&` as a written type. That
/// is how `auto& config = configs.emplace_back(…)` was once underlined as "initialised with a value that does not
/// convert to `auto&`", and how a hover card for `auto& syntaxTree` printed no type at all while the inlay hint beside
/// it drew `LuaSyntaxTree&`.
///
/// **One function, because two layers ask it**: the assignment check ("may I judge this conversion?") and the hover
/// card ("is the written type the whole answer, or is there a deduced one to show?"). Two spellings of the same rule
/// is how one of them ends up out of date.
pub fn is_a_deduced_type(written: &str) -> bool {
    let cleaned: String = written
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    let cleaned = cleaned
        .replace("const", "")
        .replace("volatile", "")
        .trim_end_matches(['&', '*'])
        .to_string();
    cleaned == "auto" || cleaned == "decltype(auto)"
}

/// **A type spelling with some names replaced by what they stand for** — whole words only.
///
/// This is the spelling-level twin of [`Type::substituted`], and it exists for the one step that has no `Type` to
/// work with: an **alias template**'s target. `template <class _Test, class _Ty> using enable_if_t = typename
/// enable_if<_Test, _Ty>::type;` is stored as the spelling after the `=`, and `enable_if_t<int, double>` has to become
/// `typename enable_if<int, double>::type` before anything can be looked up in it. The target is text at that point —
/// it is what the file wrote — so the substitution is text too.
///
/// Whole words, because `_Ty` is a prefix of `_Ty2` and a substring replacement would rewrite a name the alias never
/// mentioned. An identifier that is not one of `names` is left alone, which is the ordinary case: the target's own
/// `enable_if` and its `typename` are not parameters.
pub fn substituted_spelling<N: AsRef<str>, A: AsRef<str>>(
    written: &str,
    names: &[N],
    arguments: &[A],
) -> String {
    substituted_spelling_from(written, names, arguments)
}

/// **[`substituted_spelling`] that falls back to the parameter's own default** — the step a use that writes fewer
/// arguments than the declaration has parameters needs.
///
/// `_Alloc` has no argument in `std::vector<int>`, and its default is `allocator<int>`: a member whose type says
/// `_Alloc::value_type` cannot be resolved from the use alone, and answering `_Alloc::value_type&` is a spelling that
/// has no meaning where the reader is standing. Measured on `lineStartOffset`: with the default it is
/// `allocator<int>::value_type&` → `int&`; without it the chain stopped one hop short.
///
/// The default is written in **the declaration's own parameter names** (`_Alloc = allocator<_Ty>`), so it is itself
/// substituted with the same arguments before it is used. A default that names its own parameter is left alone —
/// that is a spelling this layer cannot expand, and expanding it would not terminate.
pub fn substituted_spelling_with_defaults<N: AsRef<str>, D: AsRef<str>, A: AsRef<str>>(
    written: &str,
    names: &[N],
    defaults: &[D],
    arguments: &[A],
) -> String {
    if names.is_empty() {
        return written.to_string();
    }

    let mut replacements: Vec<String> = Vec::with_capacity(names.len());
    for (at, name) in names.iter().enumerate() {
        let name = name.as_ref();
        let written_argument = arguments
            .get(at)
            .map(AsRef::as_ref)
            .filter(|argument| !argument.is_empty());
        let replacement = match written_argument {
            Some(argument) => argument.to_string(),
            None => defaults
                .get(at)
                .map(AsRef::as_ref)
                .map(str::trim)
                .filter(|default| !default.is_empty() && *default != name && !name.is_empty())
                // **Substituted as it is read**, because a default is written in the same parameter names:
                // `_Alloc = allocator<_Ty>` has to become `allocator<int>` before it can stand for `_Alloc`.
                .map(|default| substituted_spelling(default, names, arguments))
                .unwrap_or_default(),
        };
        replacements.push(replacement);
    }

    substituted_spelling_from(written, names, &replacements)
}

/// The walk itself: replace whole words that are one of `names` with the replacement at the same position, and leave
/// everything else alone. An **empty** replacement means "keep the word" — the parameter had neither an argument nor
/// a default, which is the state the caller must not turn into an erasure.
fn substituted_spelling_from<N: AsRef<str>, R: AsRef<str>>(
    written: &str,
    names: &[N],
    replacements: &[R],
) -> String {
    // **A use may write fewer arguments than the class declares parameters, and that is not a refusal.**
    //
    // `std::vector<MarkEvent>` writes one argument for a class declared with two parameters (`_Ty`, `_Alloc`), because
    // the second has a default. Requiring equal lengths made this return the spelling unchanged, and the chain it
    // broke was measured end to end on a real project: `events[Pos].U` answered `Unknown(NotDeclaredHere("_Ty"))`
    // because `std::vector<MarkEvent>::operator[]`'s `_Ty&` was never substituted.
    //
    // The pairing is the language's own — the arguments fill the parameters *in order* — so a parameter with a written
    // argument is substituted and the rest keep the spelling the declaration gave them (or their default, when the
    // caller has one — see [`substituted_spelling_with_defaults`]).
    if names.is_empty() || replacements.is_empty() {
        return written.to_string();
    }

    let mut out = String::with_capacity(written.len());
    let mut word = String::new();

    let flush = |word: &mut String, out: &mut String| {
        if word.is_empty() {
            return;
        }

        // **A name after `::` is a member, not a parameter and not an alias.** `typename _Mybase::const_iterator`
        // names a member of `_Mybase`, and the *alias* named in that spelling is `_Mybase` — the word after the `::`
        // is a name the class on the left declares, and replacing it is a different question with a wrong answer.
        //
        // Measured on `std::map`: the alias pass expands `const_iterator` into `typename _Mybase::const_iterator` and
        // then replaces *that* spelling's own tail again on the next pass, so a base's dependent return type came out
        // as `typename Tree<…>::typename Tree<…>::typename _Mybase::const_iterator` — a spelling no compiler reads.
        if out.ends_with("::") {
            out.push_str(word);
            word.clear();
            return;
        }

        // **A parameter with no replacement keeps the declaration's own spelling.** The pairing is by position, and a
        // use may write fewer arguments than the declaration has parameters (`std::vector<_Ty, _Alloc>` used as
        // `std::vector<int>`), so the lookup must not assume the two lists are the same length — indexing with the
        // parameter's position was an out-of-bounds read waiting for the first use that omitted an argument.
        match names
            .iter()
            .position(|name| {
                let name = name.as_ref();
                !name.is_empty() && name == word
            })
            .and_then(|at| replacements.get(at))
            .filter(|replacement| !replacement.as_ref().is_empty())
        {
            Some(replacement) => out.push_str(replacement.as_ref()),
            None => out.push_str(word),
        }
        word.clear();
    };

    for character in written.chars() {
        if character.is_alphanumeric() || character == '_' {
            word.push(character);
            continue;
        }

        flush(&mut word, &mut out);
        out.push(character);
    }
    flush(&mut word, &mut out);

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_parser::CppDeclSpecifierSeq;
    use cpp_parser::CppDeclarator;
    use cpp_parser::CppNameExpr;
    use cpp_parser::source_range;
    use cpp_parser::typed_descendants;
    use cpp_parser::{CppParser, ParserConfig};

    use crate::Known;

    /// **A `Named` pointee is not a refusal** — a class's own alias is not a type this relation can compare.
    ///
    /// Reported from an editor: `std::from_chars(text.data(), text.data() + text.size(), parsed)` on a
    /// `std::string_view` was flagged *"this passes `text.data()` where `const char*` is declared"*. `data()` is
    /// declared `const_pointer data() const`, the class writes `using const_pointer = const value_type*;`, and the
    /// spelling arrived here as a pointer to **`value_type`** — an alias this layer had not substituted. Comparing it
    /// with `char*` answered `No`, and every such call was reported.
    ///
    /// Two builtins still disagree, which is the case this arm exists for: `char*` is not `int*`.
    #[test]
    fn a_named_pointee_is_not_a_refusal() {
        let from = parse_type_spelling("const value_type*");
        let to = parse_type_spelling("const char*");
        assert!(
            matches!(from.convertible_to(&to), Known::Unknown(_)),
            "an unresolved alias in a pointer is not a refusal: {from:?} -> {to:?}"
        );
        assert!(
            matches!(
                parse_type_spelling("char*").convertible_to(&parse_type_spelling("int*")),
                Known::No
            ),
            "two builtin pointees that differ are still a refusal"
        );
    }

    /// **A parameter inside a template-id is still a parameter.**
    ///
    /// Reported from an editor: hovering `box.query(1)` on a `Box<int>` answered `std::optional<V> query(int key)` —
    /// the class's own spelling. The substitution chain was verified up to this function (`substituted_members`
    /// logged `base "Box"`, `names ["V"]`, `arguments ["int"]`), so the rewrite itself is the last link: `V` here sits
    /// between `<` and `>`, and a word rule that needs whitespace around a name would leave it alone.
    #[test]
    fn a_parameter_inside_a_template_id_is_substituted() {
        let names = vec!["V".to_string()];
        let arguments = vec!["int".to_string()];
        for (written, expected) in [
            ("std::optional<V>", "std::optional<int>"),
            ("const V&", "const int&"),
            ("std::vector<V>", "std::vector<int>"),
            ("V*", "int*"),
            (
                "std::optional<V> query(int key)",
                "std::optional<int> query(int key)",
            ),
        ] {
            assert_eq!(
                substituted_spelling(written, &names, &arguments),
                expected,
                "`{written}`"
            );
        }
    }

    /// The type of `name`, read the way a query reads it — see [`type_of_declarator`].
    ///
    /// The **last** declaration of that name, because every fixture declares before it uses and the question these
    /// tests ask is about the declaration's own type.
    fn type_of(source: &str, name: &str) -> Type {
        type_of_declarator(source, name)
    }

    fn written(source: &str, name: &str) -> String {
        type_of(source, name).to_string()
    }

    /// The type of `name` read the way **a query reads it**: the specifier sequence, the declarator, and the range
    /// of the name the declarator declares.
    ///
    /// The **shortest** declarator containing the name is the one that declares it: a declaration holds the
    /// declarators of what it declares *and* of the parameters it takes, and both contain the name — so a search
    /// that took the first would answer about `g` when the question was about `value`.
    fn type_of_declarator(source: &str, name: &str) -> Type {
        let tree = CppParser::parse(source, ParserConfig::default());
        let root = tree.get_red_root();

        let declared = root
            .descendants()
            .filter(|child| CppDeclarator::can_cast(child.kind().into()))
            .filter(|child| {
                typed_descendants::<CppNameExpr>(child)
                    .any(|inner| inner.syntax().text().to_string().trim() == name)
            })
            .min_by_key(|child| {
                usize::from(child.text_range().end()) - usize::from(child.text_range().start())
            })
            .unwrap_or_else(|| panic!("{name} is declared in {source:?}"));

        let specifiers = declared
            .ancestors()
            .find_map(|node| {
                node.children()
                    .find(|child| CppDeclSpecifierSeq::can_cast(child.kind().into()))
            })
            .unwrap_or_else(|| panic!("{name} has a specifier sequence in {source:?}"));

        type_of_declaration(
            &specifiers,
            Some(&declared),
            source_range(declared.text_range()),
            // The test helper asks "what type does this declaration write", not "what is this object" — a
            // declaration whose own list is its type (a function, a typedef) must keep it.
            false,
        )
    }

    #[test]
    fn a_builtin_is_its_words_in_order() {
        assert_eq!(written("int x;", "x"), "int");
        assert_eq!(
            written("unsigned long long big;", "big"),
            "unsigned long long"
        );
        assert_eq!(written("char c;", "c"), "char");
    }

    /// **C's tag is part of the type.** `struct point` and `union value` write a keyword that tells a record from a
    /// `typedef` of something else. The CST reader keeps it on the type — as `Type::ElaboratedRecord` — rather than
    /// dropping it, so a fact that crosses the `TypeStore` and the conversion question both have it and neither reads
    /// a spelling for it.
    #[test]
    fn a_c_record_keeps_its_tag_on_the_type() {
        let pointed = type_of("struct point *p;", "p");
        assert_eq!(pointed.to_string(), "struct point*");
        let Type::Pointer { to } = &pointed else {
            panic!("`struct point *p` is a pointer: {pointed:?}");
        };
        assert!(
            matches!(
                &**to,
                Type::ElaboratedRecord { tag: RecordTag::Struct, of }
                    if of.class_name() == Some("point")
            ),
            "the pointer's pointee is the elaborated record: {to:?}"
        );
        assert_eq!(pointed.class_name(), None, "a pointer names no class");

        let value = type_of("union value v;", "v");
        assert_eq!(value.to_string(), "union value");
        assert!(
            matches!(
                value,
                Type::ElaboratedRecord {
                    tag: RecordTag::Union,
                    ..
                }
            ),
            "a union writes its own tag: {value:?}"
        );
        assert_eq!(
            value.class_name(),
            Some("value"),
            "the tag is transparent to the class question"
        );

        // **The spelling parser and the tree agree**, so a type that crossed a fact boundary and came back is the
        // same shape.
        assert_eq!(parse_type_spelling(&pointed.to_string()), pointed);
        assert_eq!(parse_type_spelling("union value"), value);

        // **An `enum` is not a record tag** — it is an arithmetic type in C, and `enum colour c = 3;` is ordinary
        // code — so the reader reports the name alone.
        assert_eq!(written("enum colour c = 3;", "c"), "colour");
        assert!(!matches!(
            parse_type_spelling("colour"),
            Type::ElaboratedRecord { .. }
        ));

        // **A typedef use writes no keyword** and stays unelaborated; the alias target may carry the record.
        let typedef_use = type_of("typedef struct point point;\npoint p;", "p");
        assert!(
            matches!(typedef_use, Type::Named { .. }),
            "a typedef use writes no keyword: {typedef_use:?}"
        );
        assert_eq!(
            type_of("typedef struct point point;", "point").to_string(),
            "struct point",
            "the alias's target is the elaborated record the definition named"
        );
    }

    /// **The pointer lives in the declarator and the base in the specifiers**, and the two have to be joined in
    /// the right order — outermost operator nearest the type.
    ///
    /// **`const Widget*` is a pointer to a `const Widget`, and the `const` is part of the answer.** This expectation
    /// used to be `Widget*`, because the specifier reader dropped qualifiers on the argument that they say nothing
    /// about *which class* a spelling names — true for a member lookup, false for the type a declaration records: it
    /// made `static constexpr const char* Name = "…";` a `char*`, and a string literal "does not convert" to that.
    /// `Type::class_name` remains transparent to the qualifier, so lookups are unaffected.
    #[test]
    fn a_pointer_and_a_reference_are_read_out_of_the_declarator() {
        assert_eq!(written("Widget* p;", "p"), "Widget*");
        assert_eq!(written("Widget** pp;", "pp"), "Widget**");
        assert_eq!(written("Widget& r;", "r"), "Widget&");
        assert_eq!(written("Widget&& rr;", "rr"), "Widget&&");
        assert_eq!(written("const Widget* q;", "q"), "const Widget*");
    }

    /// **A name is read without its template arguments and with them.** The class question wants the first, the
    /// type a consumer shows is the second, and both come from one node.
    #[test]
    fn a_name_keeps_its_arguments_and_offers_its_class() {
        let found = type_of("std::vector<int> v;", "v");
        assert_eq!(found.to_string(), "std::vector<int>");
        assert_eq!(found.class_name(), Some("std::vector"));
        assert_eq!(found.arguments().len(), 1);
        assert_eq!(found.arguments()[0].to_string(), "int");

        let nested = type_of("std::map<std::string, int> m;", "m");
        assert_eq!(nested.class_name(), Some("std::map"), "{nested}");
        assert_eq!(nested.arguments().len(), 2, "{nested}");

        // **The bug this was written for**: the whole spelling handed to a class query. `_Cont>` and
        // `std::vector<int>` are not class names, and a query given one answers "nothing declares it".
        let no_arguments = type_of("std::vector<int> v;", "v");
        assert_ne!(no_arguments.class_name(), Some("std::vector<int>"));
    }

    /// An array's extent is kept, and an array **decays** to a pointer when it is used — which is the difference
    /// between what a declaration says and what an expression of it is.
    #[test]
    fn an_array_keeps_its_extent_and_decays_when_used() {
        let array = type_of("int arr[4];", "arr");
        assert_eq!(array.to_string(), "int[4]");
        assert_eq!(array.decay().to_string(), "int*");
        assert_eq!(array.class_name(), None);

        let unknown = type_of("int arr[];", "arr");
        assert_eq!(unknown.to_string(), "int[]");
    }

    /// A reference **decays to what it refers to**, which is what makes `Widget& w; w.size` a member of `Widget`.
    #[test]
    fn a_reference_decays_to_what_it_refers_to() {
        let reference = type_of("Widget& r;", "r");
        assert_eq!(reference.decay().to_string(), "Widget");
        assert_eq!(
            reference.class_name(),
            Some("Widget"),
            "a class question sees through it"
        );
    }

    /// A `*` on a pointer gives the pointee, and on anything else gives nothing — a class with an `operator*` needs
    /// the index, and an ill-formed `*` needs a diagnostic this layer does not write.
    #[test]
    fn a_pointee_is_read_out_of_a_pointer() {
        assert_eq!(
            type_of("Widget* p;", "p")
                .pointee()
                .map(|found| found.to_string()),
            Some("Widget".to_string())
        );
        assert_eq!(type_of("int x;", "x").pointee(), None);
    }

    /// **A function's type is what it returns and what it takes**, and the parameters of a function *pointer*
    /// belong to the pointer's pointee rather than to the declaration.
    #[test]
    fn a_function_type_keeps_its_parameters() {
        let found = type_of("int f(int a, double b);", "f");
        assert_eq!(found.to_string(), "int(int, double)");
    }

    /// **A template parameter is a name nothing has defined yet**, which is a different answer from a class of the
    /// same spelling — and a caller tells them apart by what it knows, not by the text.
    #[test]
    fn a_parameter_in_a_template_body_is_read_as_a_name() {
        let found = type_of("template <class T> void f(T value) { }", "value");
        assert_eq!(found.to_string(), "T");
        assert_eq!(
            found.class_name(),
            Some("T"),
            "the text is a name either way"
        );

        let parameter = Type::TemplateParameter {
            name: "T".to_string(),
        };
        assert!(parameter.depends_on_a_parameter());
        assert!(!Type::named("Widget").depends_on_a_parameter());
    }

    /// **A name after `::` is a member, not a parameter and not an alias.**
    ///
    /// The alias pass expands a name into the spelling its declaration wrote, and the spelling it produces can end in
    /// a member name — `using const_iterator = typename _Mybase::const_iterator;`. Replacing that tail again on the
    /// next pass is what made a base's dependent return type come out as
    /// `typename _Tree<…>::typename _Tree<…>::typename _Mybase::const_iterator`, measured on `std::map`'s `find`.
    #[test]
    fn a_name_after_a_scope_operator_is_not_substituted() {
        let names = vec!["const_iterator".to_string(), "_Mybase".to_string()];
        let replacements = vec![
            "typename _Mybase::const_iterator".to_string(),
            "Tree<int>".to_string(),
        ];
        assert_eq!(
            substituted_spelling("typename _Mybase::const_iterator", &names, &replacements),
            "typename Tree<int>::const_iterator",
            "the `const_iterator` after the `::` is the member the qualifier declares, and the qualifier is the \
             alias that gets substituted"
        );
        // **…and the qualifier itself is still substituted**, which is the half the pass exists for.
        assert_eq!(
            substituted_spelling("_Mybase::value_type", &names, &replacements),
            "Tree<int>::value_type",
            "the alias in front of the `::` is what the pass expands"
        );
    }

    /// **Substitution is by name and by position** — the operation that makes a member of `std::vector<T>`
    /// answerable once the use says what `T` is.
    #[test]
    fn a_parameter_is_substituted_by_name() {
        let names = vec!["T".to_string(), "Alloc".to_string()];
        let arguments = vec![Type::builtin("int"), Type::named("std::allocator<int>")];
        let substitutions = TypeSubstitutions::new(&names, &arguments);

        let reference = Type::Reference {
            to: Arc::new(Type::TemplateParameter {
                name: "T".to_string(),
            }),
            rvalue: false,
        };
        assert_eq!(reference.substituted(&substitutions).to_string(), "int&");

        let pair = Type::Named {
            name: "std::pair".to_string(),
            arguments: vec![
                Type::TemplateParameter {
                    name: "T".to_string(),
                },
                Type::TemplateParameter {
                    name: "Alloc".to_string(),
                },
            ],
        };
        assert_eq!(
            pair.substituted(&substitutions).to_string(),
            "std::pair<int, std::allocator<int>>"
        );

        // A parameter with no argument stays itself rather than becoming nothing: a `std::vector` written without
        // arguments is not a vector of nothing.
        let none = TypeSubstitutions::new(&names, &[]);
        assert_eq!(
            Type::TemplateParameter {
                name: "T".to_string()
            }
            .substituted(&none)
            .to_string(),
            "T"
        );
    }

    /// A type that holds a parameter anywhere is one only instantiation can finish — the predicate a caller uses
    /// before spending an index query on it.
    #[test]
    fn a_type_that_holds_a_parameter_says_so() {
        assert!(
            Type::Pointer {
                to: Arc::new(Type::TemplateParameter {
                    name: "T".to_string()
                })
            }
            .depends_on_a_parameter()
        );

        assert!(
            Type::Named {
                name: "std::vector".to_string(),
                arguments: vec![Type::TemplateParameter {
                    name: "T".to_string()
                }],
            }
            .depends_on_a_parameter()
        );

        assert!(!Type::named("std::vector<int>").depends_on_a_parameter());
    }

    /// **Attributes and declaration specifiers are not part of a type.** The old reader answered
    /// `const [[nodiscard]] constexpr size_type` for a return type, because it stripped a list of keywords from
    /// text; the syntax says which nodes are the type, and everything else is dropped.
    ///
    /// **`const` is not in that list.** It is a cv-qualifier and part of the type it is written on, which is why
    /// `static const int count` records `const int`; `constexpr`, `static` and an attribute are not types at all.
    #[test]
    fn attributes_and_specifiers_are_not_part_of_the_type() {
        assert_eq!(written("static const int count = 1;", "count"), "const int");
        assert_eq!(written("constexpr int size = 2;", "size"), "int");
        assert_eq!(written("[[nodiscard]] int f();", "f"), "int()");
    }

    /// **A macro standing where a specifier goes is not the type** — the **last** name in the sequence is.
    ///
    /// The shape is MSVC's, and it is not a corner: `<iostream>` declares `cin` as
    /// `_EXPORT_STD extern "C++" __PURE_APPDOMAIN_GLOBAL _CRTDATA2_IMPORT istream cin;`, which the grammar reads as
    /// a specifier sequence holding three names. A reader that took the first recorded
    /// `__PURE_APPDOMAIN_GLOBAL` where the cooked reading of the same line recorded `istream` — so the two
    /// declarations of `cin` disagreed about the type and **neither answered**: `std::cin`, `std::cin.read` and a
    /// completion after `std::cin.` all had nothing to say.
    #[test]
    fn the_last_name_in_a_specifier_sequence_is_the_type() {
        assert_eq!(
            written(
                "extern \"C++\" __PURE_APPDOMAIN_GLOBAL _CRTDATA2_IMPORT istream cin;",
                "cin"
            ),
            "istream"
        );
        // And the ordinary single-name case is unaffected.
        assert_eq!(written("Widget w;", "w"), "Widget");
    }

    /// **A spelling read back into a shape**, which is what the index path needs: a `DeclFact` records the type as
    /// text, and a member query needs the *class* in it.
    ///
    /// The one thing pinned here is [`Type::class_name`], because everything else a wrong reading loses is
    /// recoverable and a wrong class name is not: it sends a member query to a class that does not exist.
    #[test]
    fn a_spelling_is_read_back_into_the_class_it_names() {
        let class_of = |written: &str| {
            parse_type_spelling(written)
                .class_name()
                .map(str::to_string)
        };
        assert_eq!(class_of("Widget"), Some("Widget".to_string()));
        assert_eq!(
            class_of("std::vector<int>"),
            Some("std::vector".to_string())
        );
        assert_eq!(
            class_of("std::map<std::string, int>"),
            Some("std::map".to_string()),
            "the commas inside the argument list are not the type's own"
        );
        assert_eq!(
            class_of("Widget*"),
            None,
            "a pointer names no class — decay first"
        );
        assert_eq!(class_of("const Widget&"), Some("Widget".to_string()));
        assert_eq!(class_of("Widget&&"), Some("Widget".to_string()));
        assert_eq!(
            class_of("const Widget* const"),
            None,
            "the `const` on either side does not make it a class"
        );
        assert_eq!(
            class_of("std::vector<std::pair<int, int>>&"),
            Some("std::vector".to_string())
        );
        // **A builtin is not a class**, which is why `parse_type_spelling` carries the language's own list of words:
        // reading `int` as a name would make a member access on an `int` ask the index for a class called `int` and
        // report "nothing declares it" — which a reader takes as "this class is missing" rather than "this is not a
        // class at all".
        assert_eq!(class_of("int"), None);
    }

    /// **The operators come off in the order they were written**, which is the order that makes the last one the
    /// outermost.
    #[test]
    fn a_spelling_peels_its_operators_outside_in() {
        let pointed = parse_type_spelling("Widget*");
        assert!(
            matches!(pointed, Type::Pointer { .. }),
            "a trailing `*` is a pointer, whatever it is written after: {pointed:?}"
        );
        assert_eq!(pointed.to_string(), "Widget*");
        assert_eq!(parse_type_spelling("Widget**").to_string(), "Widget**");
        assert_eq!(parse_type_spelling("Widget&").to_string(), "Widget&");
        assert_eq!(parse_type_spelling("Widget&&").to_string(), "Widget&&");

        // A reference to a pointer and a pointer to a reference are the same spelling read from the two ends, and
        // the difference is which end was peeled first: the last operator written is the outermost one.
        let reference_to_pointer = parse_type_spelling("Widget*&");
        assert!(
            matches!(reference_to_pointer, Type::Reference { .. }),
            "the outermost operator is the one written last: {reference_to_pointer:?}"
        );
        // **A reference is not a pointer**, and the two questions are deliberately different: `pointee` answers
        // "what does a `*` give", which a reference has no operator for, while `decay` and `class_name` see through
        // it because C++ does.
        assert!(
            reference_to_pointer.pointee().is_none(),
            "`*` on a reference is not the pointer it refers to"
        );
        // A reference to a *class*, which is the shape a member access is written on, does see through.
        assert_eq!(
            parse_type_spelling("Widget&").class_name(),
            Some("Widget"),
            "a member access on a reference is a member of what it refers to"
        );

        // Arrays nest from the right: `int[2][3]` is two arrays of three, so peeling `[3]` leaves `int[2]` for the
        // recursion and the *outer* type is the `[2]`.
        let nested = parse_type_spelling("int[2][3]");
        assert_eq!(nested.to_string(), "int[2][3]");
        assert_eq!(
            nested.decay().to_string(),
            "int[2]*",
            "an array decays to a pointer to its element, and the element here is itself an array"
        );
    }

    /// **A function type keeps what it takes.** `int(int, double)` is what a `DeclFact::returns` records for a
    /// function, and reading it back must not lose the parameters — a call query asks how many there are.
    #[test]
    fn a_function_spelling_keeps_its_parameters() {
        let found = parse_type_spelling("int(int, double)");
        assert_eq!(found.to_string(), "int(int, double)");

        let Type::Function {
            returns,
            parameters,
        } = &found
        else {
            panic!("a parameter list at the end is a function type: {found:?}");
        };
        assert_eq!(returns.to_string(), "int");
        assert_eq!(parameters.len(), 2);
    }

    /// **A sub-type is shared, not copied.** This is the property the [`Arc`] is there for, and it is worth a test
    /// because the failure is invisible: an owned child still *works*, it just clones a whole tree every time a
    /// query looks inside a type.
    ///
    /// `Arc::ptr_eq` is the check that cannot pass by accident: two equal types built separately are two
    /// allocations, so a `pointee` that answered with a fresh one would fail here.
    #[test]
    fn a_sub_type_is_handed_out_shared_rather_than_copied() {
        let pointee: TypeOf = Arc::new(Type::named("Widget"));
        let pointer = Type::Pointer {
            to: Arc::clone(&pointee),
        };

        let handed_out = pointer.pointee().expect("a pointer has a pointee");
        assert!(
            Arc::ptr_eq(&handed_out, &pointee),
            "the pointee is the same allocation, not a copy of it"
        );

        // A clone of a compound type shares its children rather than copying them down.
        let cloned = pointer.clone();
        let Type::Pointer { to } = &cloned else {
            panic!("a clone of a pointer is a pointer");
        };
        assert!(Arc::ptr_eq(to, &pointee));
    }

    /// **A reference target is judged by its referent**, which is where the standard library's signatures live.
    ///
    /// `void push_back(const _Ty&)` instantiated at `int` declares `const int&`, and this relation had no arm for a
    /// `Reference` on the right: a `const char*` against it fell through to `Unknown`, and a check that reports only
    /// a definite `No` said nothing — measured on a `std::vector<int>`, `push_back("123131")` was silent while the
    /// same mistake against a by-value `int` parameter was reported.
    ///
    /// The two answers below are the whole rule: binding to a reference is the conversion to the referent, so a
    /// string where an `int` is expected is `No`, and an `int` where an `int` is expected is `Yes`.
    #[test]
    fn a_reference_target_is_judged_by_its_referent() {
        let a_string = parse_type_spelling("const char[7]");
        let an_int_reference = parse_type_spelling("const int&");
        assert!(
            matches!(a_string.convertible_to(&an_int_reference), Known::No),
            "a string literal does not bind to a `const int&`: {:?}",
            a_string.convertible_to(&an_int_reference)
        );

        let an_int = parse_type_spelling("int");
        assert!(
            matches!(an_int.convertible_to(&an_int_reference), Known::Yes(())),
            "an `int` binds to a `const int&`: {:?}",
            an_int.convertible_to(&an_int_reference)
        );

        // And the rule is about the **referent's** class, not about references in general: a `std::string`
        // parameter may have a converting constructor, so the answer stays `Unknown` rather than becoming `No`.
        let a_string_target = parse_type_spelling("const std::string&");
        assert!(
            matches!(a_string.convertible_to(&a_string_target), Known::Unknown(_)),
            "a class with a conversion constructor is not this layer's answer: {:?}",
            a_string.convertible_to(&a_string_target)
        );
    }

    /// **A pointer does not bind to a non-const reference, and two pointers to different builtin pointees do not
    /// convert** — the two rules that stopped `println(ostream&)` and `println(FILE*)` from being offered as the
    /// meaning of `println("…")`.
    ///
    /// Each direction is pinned, because the rules are about what the language refuses and an over-wide `No` would
    /// silence a real call: a `const` class reference stays `Unknown` (a converting constructor may build a temporary),
    /// a class-to-class pointer stays `Unknown` (a derived pointer converts), and `void*` stays `Unknown`.
    #[test]
    fn a_pointer_does_not_bind_to_a_non_const_reference_or_to_another_pointers_class() {
        let string_pointer = parse_type_spelling("const char*");
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("std::ostream&")),
                Known::No
            ),
            "a pointer cannot bind to a non-const reference"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("const std::ostream&")),
                Known::Unknown(_)
            ),
            "a const reference may bind to a temporary a constructor builds"
        );
        // **A `Named` pointee is a class *or a typedef this layer has not substituted*, and the two are
        // indistinguishable here.** `FILE` is an opaque struct's typedef and `value_type` is `char`; one is a
        // refusal and the other is the same type as `char*`. Answering `No` for both is what reported every
        // `std::from_chars(text.data(), …)` on a `std::string_view` as an error, so the algebra says `Unknown` and
        // leaves the class question to the layer that can ask the index — see `sema::convert`.
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("FILE*")),
                Known::Unknown(_)
            ),
            "a pointer to a named type is not this relation's answer"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("int*")),
                Known::No
            ),
            "two different builtin pointees do not convert"
        );
        assert!(
            matches!(
                parse_type_spelling("char*").convertible_to(&parse_type_spelling("const char*")),
                Known::Yes(())
            ),
            "adding a qualification is a conversion"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("char*")),
                Known::No
            ),
            "dropping one is not"
        );
        assert!(
            matches!(
                parse_type_spelling("Foo*").convertible_to(&parse_type_spelling("Widget*")),
                Known::Unknown(_)
            ),
            "two class pointers are a hierarchy question"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("void*")),
                Known::No
            ),
            "`const char*` into a `void*` drops the `const`, which is not a conversion in either language"
        );
        assert!(
            matches!(
                parse_type_spelling("char*").convertible_to(&parse_type_spelling("void*")),
                Known::Yes(())
            ),
            "an object pointer converts to `void*`: that is what `memcpy` and `qsort` are written with"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("const void*")),
                Known::Yes(())
            ),
            "…and so does a pointer to const data, into a pointer to const void"
        );
    }

    /// **A pointer to a const builtin converts to a pointee written `char const`** — the MSVC spelling the CRT
    /// headers use (`char const* _Str`) against a project's `const char *` (`lstrlib.c`'s `strfrmt`).
    ///
    /// Reported from a real project: seven `param-type-check` findings in Lua 5.5.0 (`strcmp`, `strspn`, `strlen`)
    /// and one `assign-type-check` (`const char *sep = luaL_optlstring(...)`), every one of them a pair a compiler
    /// accepts. The declaration reader and `parse_type_spelling` must agree about where the `const` is.
    #[test]
    fn a_pointer_to_const_converts_to_a_char_const_pointer() {
        let source = "static const char *getformat(const char *strfrmt) { return strfrmt; }";
        let from = type_of(source, "strfrmt");
        let to = parse_type_spelling("char const*");
        assert_eq!(
            from, to,
            "`const char*` and `char const*` are one type: {from:?} vs {to:?}"
        );
        assert!(
            matches!(from.convertible_to(&to), Known::Yes(())),
            "and it converts to itself: {from:?} -> {to:?}"
        );
    }
}

#[cfg(test)]
mod deducing_specifiers {
    //! **A specifier that deduces the type declares no written type** — `auto`, `decltype(…)`, and the `typeof`
    //! family (`typeof`, `typeof_unqual`, `__typeof__`, `__typeof`, `__auto_type`).
    //!
    //! Measured on libuv 1.53.1's Windows build (`docs/c-support.md` §7): GCC's `atomic_exchange_explicit` expands a
    //! declaration of the shape
    //!
    //! ```c
    //! __typeof__ ((void)0, *__atomic_exchange_ptr) __atomic_exchange_val = (VAL);
    //! ```
    //!
    //! and the reader below spelled that type `void` — the `BuiltinType` inside the `typeof`'s own argument won the
    //! walk — so `assign-type-check` reported the initialisation as a conversion "from `int` to `void`" on a name the
    //! reader never wrote. The regression these tests pin is the **type**, which is the layer that was wrong.

    use super::*;
    use cpp_parser::{CppDeclSpecifierSeq, CppParser, ParserConfig};

    /// The type the first declaration in `source` spells, as the fact would record it.
    fn read(source: &str) -> String {
        let tree = CppParser::parse(source, ParserConfig::default());
        let root = tree.get_red_root();
        let specifiers = root
            .descendants()
            .find_map(CppDeclSpecifierSeq::cast)
            .unwrap_or_else(|| panic!("{source} writes a specifier sequence"));
        read_specifiers(specifiers.syntax()).to_string()
    }

    #[test]
    fn a_deducing_specifier_spells_no_type() {
        for source in [
            "decltype(x) y = 1;",
            "__typeof__ ((void)0, *p) v = 1;",
            "__typeof__(p) v = 1;",
            "__typeof v = 1;",
            "typeof(p) v = 1;",
            "typeof_unqual(p) v = 1;",
        ] {
            assert_eq!(
                read(source),
                "",
                "{source} declares a deduced type, so there is no written type to record"
            );
        }
    }

    /// And `auto` keeps the spelling that says "deduce me" — the rest of the layer reads that answer.
    #[test]
    fn auto_keeps_its_spelling() {
        assert_eq!(read("auto x = 1;"), "auto");
        assert_eq!(read("const auto& r = x;"), "const auto");
    }

    #[test]
    fn a_written_type_is_still_read() {
        assert_eq!(read("int x = 1;"), "int");
        assert_eq!(
            read("struct point p = {0};"),
            "struct point",
            "C's tag is part of the type, not a spelling to be stripped"
        );
        assert_eq!(read("unsigned long n = 0;"), "unsigned long");
    }
}

/// **The words a calling convention is written with.** The compiler's own headers put one on the declaration's line,
/// so it arrives *inside* the return or the parameter spelling: `void JNICALL sqlite3_x(…)`, `int WINAPI f(…)`.
///
/// A project's macro may expand to any of them, and a macro header that is absent leaves the word itself here — which
/// is the measured case: sqlite's `ext/jni/src/c/sqlite3-jni.c` includes `jni.h`, the header is not installed, and
/// every `return;` in a `void JNICALL` function was a finding about a type nothing writes.
const CALLING_CONVENTIONS: &[&str] = &[
    "JNICALL",
    "JNIEXPORT",
    "WINAPI",
    "APIENTRY",
    "CALLBACK",
    "PASCAL",
    "STDMETHODCALLTYPE",
    "STDMETHODVCALLTYPE",
    "__stdcall",
    "__cdecl",
    "__fastcall",
    "__thiscall",
    "__vectorcall",
    "__pascal",
    "__clrcall",
];

/// **The spelling without the calling-convention words**, when it had one — `None` otherwise.
fn without_a_calling_convention(written: &str) -> Option<String> {
    let words: Vec<&str> = written.split_whitespace().collect();
    if words.len() < 2 || !words.iter().any(|word| CALLING_CONVENTIONS.contains(word)) {
        return None;
    }
    let kept: Vec<&str> = words
        .into_iter()
        .filter(|word| !CALLING_CONVENTIONS.contains(word))
        .collect();
    (!kept.is_empty()).then(|| kept.join(" "))
}

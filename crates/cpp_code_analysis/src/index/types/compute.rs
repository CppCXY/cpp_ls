//! **The computed type** — what a query works on, separate from the index's compact storage.
//!
//! [`TypeStore`](super::TypeStore) is append-only and written only by the indexing side. A query must not intern a
//! temporary type into it: that would put a write lock on the path every hover, completion and inlay request takes,
//! and the whole point of the read side is that many readers can run at once.
//!
//! So a fact stores a [`TypeId`](super::TypeId), and a query materializes the small amount it needs into this type:
//!
//! ```text
//!   storage                          computation
//!   TypeKind, 16 bytes               ComputedType, 32 bytes
//!   IDs, arena-owned names           SmolStr names, Arc children
//!   immutable after indexing         owned by the request / SemanticModel
//! ```
//!
//! # The primary forms
//!
//! A builtin is not a name with an odd spelling: `int` is the language's own type, and a class can never be it. So the
//! computation layer holds the **primary** it denotes ([`PrimaryType`]) rather than the word the file happened to
//! write. The store still keeps the written spelling for display; the mapping happens once, at the storage boundary.
//!
//! A concrete name is one of two shapes, and the difference is structural: a name with no template arguments is
//! [`ComputedType::Named`], a name with arguments is [`ComputedType::Generic`]. Comparing names is a comparison of the
//! `SmolStr`, not of a rendered spelling, and the arguments are children a walk reaches without re-reading text.
//!
//! The large variants are boxed (`Generic`, `Function`, `Qualified`) so the enum stays 32 bytes. A `SmolStr` is a
//! small copy from the store's name table; a long name shares its `Arc<str>` with the store. The result is cheap to
//! build and cheap to clone, and it owns no borrow of the index.
use std::fmt;
use std::sync::Arc;

use smol_str::SmolStr;

use crate::sema::types::{Qualifiers, RecordTag, Type};

/// **One of the language's own fundamental types.**
///
/// The set is the primary types a C or C++ declaration can spell. The aliases a source may write instead — `short
/// int`, `signed`, `unsigned long int` — are not separate identities here: they denote one of these primaries, and
/// [`PrimaryType::from_spelling`] is the one table that says which. `auto` and `decltype(auto)` are primaries too:
/// they are placeholders the type layer must recognize structurally (see [`ComputedType::is_a_placeholder`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PrimaryType {
    Void,
    Bool,
    Char,
    SignedChar,
    UnsignedChar,
    Short,
    UnsignedShort,
    Int,
    UnsignedInt,
    Long,
    UnsignedLong,
    LongLong,
    UnsignedLongLong,
    Float,
    Double,
    LongDouble,
    WChar,
    Char8,
    Char16,
    Char32,
    Auto,
    DecltypeAuto,
}

impl PrimaryType {
    /// The canonical spelling a display consumer is shown — `int`, `unsigned long long`, `decltype(auto)`.
    pub const fn spelling(self) -> &'static str {
        match self {
            PrimaryType::Void => "void",
            PrimaryType::Bool => "bool",
            PrimaryType::Char => "char",
            PrimaryType::SignedChar => "signed char",
            PrimaryType::UnsignedChar => "unsigned char",
            PrimaryType::Short => "short",
            PrimaryType::UnsignedShort => "unsigned short",
            PrimaryType::Int => "int",
            PrimaryType::UnsignedInt => "unsigned int",
            PrimaryType::Long => "long",
            PrimaryType::UnsignedLong => "unsigned long",
            PrimaryType::LongLong => "long long",
            PrimaryType::UnsignedLongLong => "unsigned long long",
            PrimaryType::Float => "float",
            PrimaryType::Double => "double",
            PrimaryType::LongDouble => "long double",
            PrimaryType::WChar => "wchar_t",
            PrimaryType::Char8 => "char8_t",
            PrimaryType::Char16 => "char16_t",
            PrimaryType::Char32 => "char32_t",
            PrimaryType::Auto => "auto",
            PrimaryType::DecltypeAuto => "decltype(auto)",
        }
    }

    /// **The primary a written builtin spelling denotes** — a table lookup at a construction edge, never a parse of a
    /// type.
    ///
    /// The standard's alternative spellings are folded into the primary they mean: `short int` and `signed short` are
    /// [`PrimaryType::Short`], `signed` alone is [`PrimaryType::Int`], `unsigned` is
    /// [`PrimaryType::UnsignedInt`]. An implementation-specific type word (`__int128`, `_Float16`, `_Atomic int`,
    /// the empty spelling a deduction writes) is not one of these primaries and answers `None`; the caller keeps it as
    /// a [`ComputedType::Named`] so its spelling still displays.
    pub fn from_spelling(spelling: &str) -> Option<PrimaryType> {
        Some(match spelling.trim() {
            "void" => PrimaryType::Void,
            "bool" | "_Bool" => PrimaryType::Bool,
            "char" => PrimaryType::Char,
            "signed char" => PrimaryType::SignedChar,
            "unsigned char" => PrimaryType::UnsignedChar,
            "short" | "short int" | "signed short" | "signed short int" => PrimaryType::Short,
            "unsigned short" | "unsigned short int" => PrimaryType::UnsignedShort,
            "int" | "signed" | "signed int" => PrimaryType::Int,
            "unsigned" | "unsigned int" => PrimaryType::UnsignedInt,
            "long" | "long int" | "signed long" | "signed long int" => PrimaryType::Long,
            "unsigned long" | "unsigned long int" => PrimaryType::UnsignedLong,
            "long long" | "long long int" | "signed long long" | "signed long long int" => {
                PrimaryType::LongLong
            }
            "unsigned long long" | "unsigned long long int" => PrimaryType::UnsignedLongLong,
            "float" => PrimaryType::Float,
            "double" => PrimaryType::Double,
            "long double" => PrimaryType::LongDouble,
            "wchar_t" => PrimaryType::WChar,
            "char8_t" => PrimaryType::Char8,
            "char16_t" => PrimaryType::Char16,
            "char32_t" => PrimaryType::Char32,
            "auto" => PrimaryType::Auto,
            "decltype(auto)" => PrimaryType::DecltypeAuto,
            _ => return None,
        })
    }

    /// Is this one of the integral primaries? `bool`, the character types and every signed/unsigned integer count;
    /// `void` and the floating types do not.
    pub const fn is_integral(self) -> bool {
        matches!(
            self,
            PrimaryType::Bool
                | PrimaryType::Char
                | PrimaryType::SignedChar
                | PrimaryType::UnsignedChar
                | PrimaryType::Short
                | PrimaryType::UnsignedShort
                | PrimaryType::Int
                | PrimaryType::UnsignedInt
                | PrimaryType::Long
                | PrimaryType::UnsignedLong
                | PrimaryType::LongLong
                | PrimaryType::UnsignedLongLong
                | PrimaryType::WChar
                | PrimaryType::Char8
                | PrimaryType::Char16
                | PrimaryType::Char32
        )
    }

    /// Is this `float`, `double` or `long double`?
    pub const fn is_floating_point(self) -> bool {
        matches!(
            self,
            PrimaryType::Float | PrimaryType::Double | PrimaryType::LongDouble
        )
    }

    /// Is this a value a number converts to — the integral and floating primaries, but not `void` and not a
    /// placeholder?
    pub const fn is_arithmetic(self) -> bool {
        self.is_integral() || self.is_floating_point()
    }

    /// Is this one of the unsigned primaries? `bool` counts as unsigned for the sign question; a plain `char`'s
    /// signedness is implementation-defined and is treated as signed, which is the answer the previous spelling test
    /// gave it.
    pub const fn is_unsigned(self) -> bool {
        matches!(
            self,
            PrimaryType::UnsignedChar
                | PrimaryType::UnsignedShort
                | PrimaryType::UnsignedInt
                | PrimaryType::UnsignedLong
                | PrimaryType::UnsignedLongLong
                | PrimaryType::Bool
        )
    }

    /// Is this a placeholder whose type the compiler deduces — `auto` or `decltype(auto)`?
    pub const fn is_a_placeholder(self) -> bool {
        matches!(self, PrimaryType::Auto | PrimaryType::DecltypeAuto)
    }
}

/// **A name with template arguments** — `std::vector<int>`, `std::pair<int, double>`. The name is a cooked copy from
/// the storage name table and the arguments are computed children, shared through `Arc` by the enum.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct GenericType {
    pub name: SmolStr,
    pub arguments: Box<[ComputedType]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FunctionType {
    pub returns: Arc<ComputedType>,
    pub parameters: Box<[ComputedType]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QualifiedType {
    pub of: Arc<ComputedType>,
    pub is_const: bool,
    pub is_volatile: bool,
}

/// **A type a query can work on without touching the index.** Names are copied from the store's `SmolStr` table;
/// children are shared through `Arc`, so a substitution or a member walk copies a pointer rather than a tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ComputedType {
    /// A fundamental type the language names: `int`, `unsigned long long`, `bool`, `auto`, `decltype(auto)`.
    Primary(PrimaryType),
    /// A concrete name without template arguments: `Widget`, `std::string`, `T::value_type`.
    Named(SmolStr),
    /// A concrete name with template arguments: `std::vector<int>`, `std::pair<int, int>`.
    Generic(Arc<GenericType>),
    /// `T` / `_Ty` — a declaration's own template parameter, which a substitution replaces.
    TemplateParameter(SmolStr),
    /// **A C record written with its tag** — `struct point`, `union value`. The tag is display and C-conversion
    /// evidence; the shape is the type underneath, so every structural question looks through it.
    ElaboratedRecord {
        tag: RecordTag,
        of: Arc<ComputedType>,
    },
    Pointer(Arc<ComputedType>),
    Reference {
        to: Arc<ComputedType>,
        rvalue: bool,
    },
    Array {
        of: Arc<ComputedType>,
        extent: Option<u64>,
    },
    Function(Arc<FunctionType>),
    Pack(Arc<ComputedType>),
    Qualified(Arc<QualifiedType>),
}

impl ComputedType {
    /// **A name and, if it has any, its template arguments.** Empty arguments mean a plain [`ComputedType::Named`];
    /// a non-empty list means a [`ComputedType::Generic`]. This is the one constructor that decides the distinction,
    /// so a caller never has to choose the variant by hand.
    pub fn named(name: impl Into<SmolStr>, arguments: Vec<ComputedType>) -> ComputedType {
        let name = name.into();
        if arguments.is_empty() {
            ComputedType::Named(name)
        } else {
            ComputedType::Generic(Arc::new(GenericType {
                name,
                arguments: arguments.into_boxed_slice(),
            }))
        }
    }

    /// **The name this type is made of, without its template arguments** — `std::vector` for both
    /// `std::vector` and `std::vector<int>`. `None` for a fundamental type, a function, or a placeholder.
    pub fn name(&self) -> Option<&str> {
        match self {
            ComputedType::Named(name) => Some(name.as_str()),
            ComputedType::Generic(generic) => Some(generic.name.as_str()),
            ComputedType::TemplateParameter(name) => Some(name.as_str()),
            _ => None,
        }
    }

    /// The class this type names, looking through a reference or a qualifier. A pointer is not transparent.
    pub fn class_name(&self) -> Option<&str> {
        match self {
            ComputedType::Named(name) => Some(name.as_str()),
            ComputedType::Generic(generic) => Some(generic.name.as_str()),
            ComputedType::Reference { to, .. } => to.class_name(),
            ComputedType::Qualified(qualified) => qualified.of.class_name(),
            // **C's tag is transparent to a class question** — `struct point` names the record `point`.
            ComputedType::ElaboratedRecord { of, .. } => of.class_name(),
            _ => None,
        }
    }

    /// **The name this type is made of, seen through every operator a name lookup does not care about** — `Fn&&`,
    /// `const Fn*` and `Fn[4]` all answer `Fn`; a primary answers its canonical spelling.
    ///
    /// The question a caller asks when it has a *spelling* in mind (`this parameter names the callee's `Fn`) but a
    /// structured type in hand: comparing the name is a string comparison, while deciding where the name is is a
    /// structural walk — this method, which is the one place that walk lives.
    pub fn bare_name(&self) -> Option<&str> {
        match self {
            // **A placeholder names no type** — the same answer `auto` gave when it was its own variant.
            ComputedType::Primary(primary) if primary.is_a_placeholder() => None,
            ComputedType::Primary(primary) => Some(primary.spelling()),
            ComputedType::Named(name) | ComputedType::TemplateParameter(name) => Some(name.as_str()),
            ComputedType::Generic(generic) => Some(generic.name.as_str()),
            ComputedType::Pointer(to) | ComputedType::Pack(to) => to.bare_name(),
            ComputedType::Reference { to, .. } => to.bare_name(),
            ComputedType::Array { of, .. } => of.bare_name(),
            ComputedType::Qualified(qualified) => qualified.of.bare_name(),
            ComputedType::ElaboratedRecord { of, .. } => of.bare_name(),
            ComputedType::Function(_) => None,
        }
    }

    /// The template arguments written on the type, looking through a reference or a qualifier.
    pub fn arguments(&self) -> &[ComputedType] {
        match self {
            ComputedType::Generic(generic) => &generic.arguments,
            ComputedType::Reference { to, .. } => to.arguments(),
            ComputedType::Qualified(qualified) => qualified.of.arguments(),
            ComputedType::ElaboratedRecord { of, .. } => of.arguments(),
            _ => &[],
        }
    }

    pub fn is_const(&self) -> bool {
        match self {
            ComputedType::Qualified(qualified) => qualified.is_const,
            ComputedType::Reference { to, .. } => to.is_const(),
            ComputedType::ElaboratedRecord { of, .. } => of.is_const(),
            _ => false,
        }
    }

    pub fn pointee(&self) -> Option<&ComputedType> {
        match self {
            ComputedType::Pointer(to) => Some(to),
            _ => None,
        }
    }

    /// Is this exactly `void`? The C spelling of an empty parameter list, and the answer to "is there a value here".
    pub fn is_void(&self) -> bool {
        matches!(self, ComputedType::Primary(PrimaryType::Void))
    }

    /// **Is this the `auto`/`decltype(auto)` placeholder**, however it was written around — `auto`, `auto&`,
    /// `const auto*`?
    ///
    /// A placeholder is not a type a query can answer with: `auto copy_of() const { … }` records `auto`, and what the
    /// call has is what its body returns. See [`crate::sema::types::is_a_deduced_type`], the spelling-level twin.
    pub fn is_a_placeholder(&self) -> bool {
        match self {
            ComputedType::Primary(primary) => primary.is_a_placeholder(),
            ComputedType::Pointer(to) | ComputedType::Pack(to) => to.is_a_placeholder(),
            ComputedType::Reference { to, .. } => to.is_a_placeholder(),
            ComputedType::Qualified(qualified) => qualified.of.is_a_placeholder(),
            ComputedType::ElaboratedRecord { of, .. } => of.is_a_placeholder(),
            _ => false,
        }
    }

    /// **What this value costs outside its own slot**, for the session's memory report: the boxed node, the names
    /// that fell out of a `SmolStr`, and the children (each of which may be shared through an `Arc`).
    ///
    /// An estimate in the same style as [`crate::MemoryReport`]: live bytes, not the allocator's high-water mark.
    pub fn heap_bytes(&self) -> usize {
        use std::mem::size_of;
        let text = |name: &SmolStr| name.len();
        size_of::<ComputedType>()
            + match self {
                ComputedType::Primary(_) => 0,
                ComputedType::Named(name) | ComputedType::TemplateParameter(name) => text(name),
                ComputedType::Generic(generic) => {
                    size_of::<GenericType>()
                        + text(&generic.name)
                        + generic
                            .arguments
                            .iter()
                            .map(ComputedType::heap_bytes)
                            .sum::<usize>()
                }
                ComputedType::Pointer(to) | ComputedType::Pack(to) => to.heap_bytes(),
                ComputedType::Reference { to, .. } => to.heap_bytes(),
                ComputedType::Array { of, .. } => of.heap_bytes(),
                ComputedType::ElaboratedRecord { of, .. } => of.heap_bytes(),
                ComputedType::Function(function) => {
                    size_of::<FunctionType>()
                        + function.returns.heap_bytes()
                        + function
                            .parameters
                            .iter()
                            .map(ComputedType::heap_bytes)
                            .sum::<usize>()
                }
                ComputedType::Qualified(qualified) => {
                    size_of::<QualifiedType>() + qualified.of.heap_bytes()
                }
            }
    }

    /// **The parser-facing form**, for the transition period. This is a conversion, not a parse: the structure is
    /// already known and only its representation changes. Queries should prefer the `ComputedType` methods; this
    /// exists because the current type engine still speaks `sema::types::Type`.
    pub fn to_sema_type(&self) -> Type {
        match self {
            ComputedType::Primary(primary) => Type::Builtin {
                spelling: primary.spelling().to_string(),
            },
            ComputedType::Named(name) => Type::Named {
                name: name.to_string(),
                arguments: Vec::new(),
            },
            ComputedType::Generic(generic) => Type::Named {
                name: generic.name.to_string(),
                arguments: generic.arguments.iter().map(Self::to_sema_type).collect(),
            },
            ComputedType::TemplateParameter(name) => Type::TemplateParameter {
                name: name.to_string(),
            },
            ComputedType::ElaboratedRecord { tag, of } => Type::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.to_sema_type()),
            },
            ComputedType::Pointer(to) => Type::Pointer {
                to: Arc::new(to.to_sema_type()),
            },
            ComputedType::Reference { to, rvalue } => Type::Reference {
                to: Arc::new(to.to_sema_type()),
                rvalue: *rvalue,
            },
            ComputedType::Array { of, extent } => Type::Array {
                of: Arc::new(of.to_sema_type()),
                extent: extent.map(|extent| extent as usize),
            },
            ComputedType::Function(function) => Type::Function {
                returns: Arc::new(function.returns.to_sema_type()),
                parameters: function.parameters.iter().map(Self::to_sema_type).collect(),
            },
            ComputedType::Pack(of) => Type::Pack {
                of: Arc::new(of.to_sema_type()),
            },
            ComputedType::Qualified(qualified) => {
                let mut qualifiers = Qualifiers::NONE;
                if qualified.is_const {
                    qualifiers = qualifiers.with(Qualifiers::CONST);
                }
                if qualified.is_volatile {
                    qualifiers = qualifiers.with(Qualifiers::VOLATILE);
                }
                Type::Qualified {
                    of: Arc::new(qualified.of.to_sema_type()),
                    qualifiers,
                }
            }
        }
    }

    /// **This type with one name in it replaced** — the structural twin of
    /// [`crate::sema::types::Type::replacing`], and the computation layer's step for a class's own **aliases**.
    ///
    /// A member of `std::vector` is declared `void push_back(const value_type&)` with `using value_type = _Tp;` in
    /// the class, so substituting `_Tp` by `int` alone leaves the word `value_type`. This replaces that name — bare,
    /// with no arguments of its own — wherever it stands, and leaves the operators around it where they are, which is
    /// the same rule the `Type` version follows.
    pub fn replacing(&self, name: &str, with: &ComputedType) -> ComputedType {
        match self {
            ComputedType::Named(found) if found == name => with.clone(),
            ComputedType::Named(_) => self.clone(),
            ComputedType::Generic(generic) => ComputedType::Generic(Arc::new(GenericType {
                name: generic.name.clone(),
                arguments: generic
                    .arguments
                    .iter()
                    .map(|argument| argument.replacing(name, with))
                    .collect(),
            })),
            ComputedType::Primary(_) | ComputedType::TemplateParameter(_) => self.clone(),
            ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.replacing(name, with)),
            },
            ComputedType::Pointer(to) => {
                ComputedType::Pointer(Arc::new(to.replacing(name, with)))
            }
            ComputedType::Reference { to, rvalue } => ComputedType::Reference {
                to: Arc::new(to.replacing(name, with)),
                rvalue: *rvalue,
            },
            ComputedType::Array { of, extent } => ComputedType::Array {
                of: Arc::new(of.replacing(name, with)),
                extent: *extent,
            },
            ComputedType::Function(function) => ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(function.returns.replacing(name, with)),
                parameters: function
                    .parameters
                    .iter()
                    .map(|parameter| parameter.replacing(name, with))
                    .collect(),
            })),
            ComputedType::Pack(of) => ComputedType::Pack(Arc::new(of.replacing(name, with))),
            ComputedType::Qualified(qualified) => {
                ComputedType::Qualified(Arc::new(QualifiedType {
                    of: Arc::new(qualified.of.replacing(name, with)),
                    is_const: qualified.is_const,
                    is_volatile: qualified.is_volatile,
                }))
            }
        }
    }

    /// **Apply one instantiation's template bindings without touching the store.** The result is another
    /// `ComputedType`; no `TypeId` is interned and no spelling is parsed. This is the computation-layer substitution
    /// the member view is built on.
    pub fn substituted(&self, bindings: &[(SmolStr, ComputedType)]) -> ComputedType {
        match self {
            ComputedType::TemplateParameter(name) => bindings
                .iter()
                .find(|(parameter, _)| parameter == name)
                .map_or_else(|| self.clone(), |(_, concrete)| concrete.clone()),
            ComputedType::Primary(_) | ComputedType::Named(_) => self.clone(),
            ComputedType::Generic(generic) => ComputedType::Generic(Arc::new(GenericType {
                name: generic.name.clone(),
                arguments: generic
                    .arguments
                    .iter()
                    .map(|argument| argument.substituted(bindings))
                    .collect(),
            })),
            ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.substituted(bindings)),
            },
            ComputedType::Pointer(to) => ComputedType::Pointer(Arc::new(to.substituted(bindings))),
            ComputedType::Reference { to, rvalue } => ComputedType::Reference {
                to: Arc::new(to.substituted(bindings)),
                rvalue: *rvalue,
            },
            ComputedType::Array { of, extent } => ComputedType::Array {
                of: Arc::new(of.substituted(bindings)),
                extent: *extent,
            },
            ComputedType::Function(function) => ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(function.returns.substituted(bindings)),
                parameters: function
                    .parameters
                    .iter()
                    .map(|parameter| parameter.substituted(bindings))
                    .collect(),
            })),
            ComputedType::Pack(of) => ComputedType::Pack(Arc::new(of.substituted(bindings))),
            ComputedType::Qualified(qualified) => {
                ComputedType::Qualified(Arc::new(QualifiedType {
                    of: Arc::new(qualified.of.substituted(bindings)),
                    is_const: qualified.is_const,
                    is_volatile: qualified.is_volatile,
                }))
            }
        }
    }
}

impl From<&Type> for ComputedType {
    /// **The computation-layer form of a semantic `Type`.** No store lookup and no spelling parse: every variant is
    /// converted from the structure the query already holds.
    fn from(value: &Type) -> ComputedType {
        match value {
            Type::Builtin { spelling } => ComputedType::from_builtin_spelling(spelling),
            Type::Named { name, arguments } => ComputedType::named(
                name.as_str(),
                arguments.iter().map(ComputedType::from).collect(),
            ),
            Type::TemplateParameter { name } => ComputedType::TemplateParameter(name.into()),
            Type::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(ComputedType::from(&**of)),
            },
            Type::Pointer { to } => ComputedType::Pointer(Arc::new(ComputedType::from(&**to))),
            Type::Reference { to, rvalue } => ComputedType::Reference {
                to: Arc::new(ComputedType::from(&**to)),
                rvalue: *rvalue,
            },
            Type::Array { of, extent } => ComputedType::Array {
                of: Arc::new(ComputedType::from(&**of)),
                extent: extent.map(|extent| extent as u64),
            },
            Type::Function {
                returns,
                parameters,
            } => ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(ComputedType::from(&**returns)),
                parameters: parameters.iter().map(ComputedType::from).collect(),
            })),
            Type::Pack { of } => ComputedType::Pack(Arc::new(ComputedType::from(&**of))),
            Type::Qualified { of, qualifiers } => {
                ComputedType::Qualified(Arc::new(QualifiedType {
                    of: Arc::new(ComputedType::from(&**of)),
                    is_const: qualifiers.is_const(),
                    is_volatile: qualifiers.is_volatile(),
                }))
            }
        }
    }
}

impl ComputedType {
    /// **A builtin spelling as the computation layer holds it.** A primary this layer models answers a
    /// [`PrimaryType`]; a spelling outside that set — a compiler extension such as `__int128`, or the empty spelling
    /// of a deduced type — has no primary variant and is kept as a name, so its display is unchanged.
    fn from_builtin_spelling(spelling: &str) -> ComputedType {
        match PrimaryType::from_spelling(spelling) {
            Some(primary) => ComputedType::Primary(primary),
            None => ComputedType::Named(SmolStr::new(spelling.trim())),
        }
    }
}

impl fmt::Display for ComputedType {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ComputedType::Primary(primary) => write!(out, "{}", primary.spelling()),
            ComputedType::Named(name) | ComputedType::TemplateParameter(name) => {
                write!(out, "{name}")
            }
            ComputedType::Generic(generic) => {
                write!(out, "{}<", generic.name)?;
                for (at, argument) in generic.arguments.iter().enumerate() {
                    if at > 0 {
                        write!(out, ", ")?;
                    }
                    write!(out, "{argument}")?;
                }
                write!(out, ">")
            }
            // **The tag is written back**, which is what a display consumer quotes; the shape is what every other
            // consumer reads.
            ComputedType::ElaboratedRecord { tag, of } => write!(out, "{} {of}", tag.word()),
            ComputedType::Pointer(to) => write!(out, "{to}*"),
            ComputedType::Reference { to, rvalue } => {
                write!(out, "{to}{}", if *rvalue { "&&" } else { "&" })
            }
            ComputedType::Array { of, extent } => {
                write!(out, "{of}[")?;
                if let Some(extent) = extent {
                    write!(out, "{extent}")?;
                }
                write!(out, "]")
            }
            ComputedType::Function(function) => {
                write!(out, "{}(", function.returns)?;
                for (at, parameter) in function.parameters.iter().enumerate() {
                    if at > 0 {
                        write!(out, ", ")?;
                    }
                    write!(out, "{parameter}")?;
                }
                write!(out, ")")
            }
            ComputedType::Pack(of) => write!(out, "{of}..."),
            ComputedType::Qualified(qualified) => {
                let mut separators = Vec::new();
                if qualified.is_const {
                    separators.push("const");
                }
                if qualified.is_volatile {
                    separators.push("volatile");
                }
                if separators.is_empty() {
                    write!(out, "{}", qualified.of)
                } else {
                    write!(out, "{} {}", separators.join(" "), qualified.of)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn a_computed_type_stays_within_the_agreed_budget() {
        assert!(
            size_of::<ComputedType>() <= 32,
            "ComputedType is {} bytes",
            size_of::<ComputedType>()
        );
    }

    /// The primary forms are the language's own types, and the display is the same word a reader wrote for the
    /// canonical spelling.
    #[test]
    fn a_primary_type_is_one_of_the_languages_own_types() {
        assert_eq!(
            ComputedType::Primary(PrimaryType::Int).to_string(),
            "int"
        );
        assert_eq!(
            ComputedType::Primary(PrimaryType::UnsignedLongLong).to_string(),
            "unsigned long long"
        );
        assert_eq!(
            ComputedType::Primary(PrimaryType::DecltypeAuto).to_string(),
            "decltype(auto)"
        );
        assert!(ComputedType::Primary(PrimaryType::Void).class_name().is_none());
        assert_eq!(
            ComputedType::Primary(PrimaryType::Float).bare_name(),
            Some("float")
        );
        assert!(!PrimaryType::Void.is_arithmetic());
        assert!(PrimaryType::Bool.is_integral());
        assert!(PrimaryType::Double.is_floating_point());
        assert!(
            ComputedType::Primary(PrimaryType::Auto).is_a_placeholder(),
            "`auto` is a primary, not a name"
        );
    }

    /// A name with no arguments is `Named`; `name()` and `class_name()` answer it, and there is nothing to walk.
    #[test]
    fn a_name_without_arguments_is_named() {
        let value = ComputedType::named("std::string", Vec::new());
        assert!(matches!(value, ComputedType::Named(_)));
        assert_eq!(value.to_string(), "std::string");
        assert_eq!(value.class_name(), Some("std::string"));
        assert_eq!(value.name(), Some("std::string"));
        assert!(value.arguments().is_empty());
    }

    /// A name with arguments is `Generic`; the arguments are children, and display writes them comma-separated.
    #[test]
    fn a_name_with_arguments_is_generic() {
        let value = ComputedType::named(
            "std::pair",
            vec![
                ComputedType::Primary(PrimaryType::Int),
                ComputedType::Primary(PrimaryType::Double),
            ],
        );
        assert!(matches!(value, ComputedType::Generic(_)));
        assert_eq!(value.to_string(), "std::pair<int, double>");
        assert_eq!(value.class_name(), Some("std::pair"));
        assert_eq!(value.name(), Some("std::pair"));
        assert_eq!(value.arguments().len(), 2);
        assert_eq!(value.arguments()[0].to_string(), "int");
    }

    /// **The distinction is structural, not a spelling.** A bare `std::vector` and a `std::vector<int>` are different
    /// values, and only the second one walks an argument list.
    #[test]
    fn generic_and_named_are_different_shapes() {
        let bare = ComputedType::named("std::vector", Vec::new());
        let concrete = ComputedType::named(
            "std::vector",
            vec![ComputedType::Primary(PrimaryType::Int)],
        );
        assert!(matches!(bare, ComputedType::Named(_)));
        assert!(matches!(concrete, ComputedType::Generic(_)));
        assert_ne!(bare, concrete);
        assert_eq!(bare.class_name(), concrete.class_name());
        assert!(bare.arguments().is_empty());
        assert_eq!(concrete.arguments().len(), 1);
    }

    /// A dependent parameter is its own variant, and a substitution replaces it structurally.
    #[test]
    fn a_template_parameter_is_its_name() {
        let parameter = ComputedType::TemplateParameter(SmolStr::new("T"));
        assert_eq!(parameter.to_string(), "T");
        assert_eq!(parameter.bare_name(), Some("T"));
        assert!(parameter.class_name().is_none());
        assert_eq!(
            parameter
                .substituted(&[(SmolStr::new("T"), ComputedType::Primary(PrimaryType::Int))])
                .to_string(),
            "int"
        );
    }

    /// The operator forms keep the spellings display always produced.
    #[test]
    fn the_operator_forms_keep_their_spellings() {
        let point = ComputedType::ElaboratedRecord {
            tag: RecordTag::Struct,
            of: Arc::new(ComputedType::named("point", Vec::new())),
        };
        assert_eq!(point.to_string(), "struct point");
        assert_eq!(
            ComputedType::Pointer(Arc::new(point)).to_string(),
            "struct point*"
        );
        assert_eq!(
            ComputedType::Reference {
                to: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                rvalue: true,
            }
            .to_string(),
            "int&&"
        );
        assert_eq!(
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: Some(4),
            }
            .to_string(),
            "int[4]"
        );
        assert_eq!(
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: None,
            }
            .to_string(),
            "int[]"
        );
        assert_eq!(
            ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                parameters: vec![
                    ComputedType::Primary(PrimaryType::Int),
                    ComputedType::Primary(PrimaryType::Double),
                ]
                .into_boxed_slice(),
            }))
            .to_string(),
            "int(int, double)"
        );
        assert_eq!(
            ComputedType::Pack(Arc::new(ComputedType::TemplateParameter(SmolStr::new("T"))))
                .to_string(),
            "T..."
        );
        assert_eq!(
            ComputedType::Qualified(Arc::new(QualifiedType {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                is_const: true,
                is_volatile: true,
            }))
            .to_string(),
            "const volatile int"
        );
    }

    /// **Display is the agreed spellings**, including the empty argument list and the comma-space between arguments.
    #[test]
    fn display_writes_the_agreed_spellings() {
        let spelling = |value: ComputedType| value.to_string();
        assert_eq!(spelling(ComputedType::Primary(PrimaryType::Int)), "int");
        assert_eq!(
            spelling(ComputedType::named(
                "std::vector",
                vec![ComputedType::Primary(PrimaryType::Int)],
            )),
            "std::vector<int>"
        );
        assert_eq!(
            spelling(ComputedType::named(
                "std::pair",
                vec![
                    ComputedType::Primary(PrimaryType::Int),
                    ComputedType::Primary(PrimaryType::Int),
                ],
            )),
            "std::pair<int, int>"
        );
        assert_eq!(
            spelling(ComputedType::TemplateParameter(SmolStr::new("T"))),
            "T"
        );
        assert_eq!(
            spelling(ComputedType::Pointer(Arc::new(ComputedType::ElaboratedRecord {
                tag: RecordTag::Struct,
                of: Arc::new(ComputedType::named("point", Vec::new())),
            }))),
            "struct point*"
        );
    }

    /// **The builtin aliases fold into their primary, and the ambiguous spellings are recorded here.** The store keeps
    /// the written spelling; the computation layer carries the identity. An implementation-specific word is not a
    /// primary and is kept as a name so its display survives.
    #[test]
    fn a_written_builtin_maps_to_its_primary_or_stays_a_name() {
        let short_int = ComputedType::from(&Type::builtin("short int"));
        assert_eq!(short_int, ComputedType::Primary(PrimaryType::Short));
        assert_eq!(short_int.to_string(), "short", "the canonical spelling");

        assert_eq!(
            ComputedType::from(&Type::builtin("unsigned")),
            ComputedType::Primary(PrimaryType::UnsignedInt)
        );
        assert_eq!(
            ComputedType::from(&Type::builtin("decltype(auto)")),
            ComputedType::Primary(PrimaryType::DecltypeAuto)
        );
        assert_eq!(
            ComputedType::from(&Type::builtin("auto")),
            ComputedType::Primary(PrimaryType::Auto)
        );

        let extension = ComputedType::from(&Type::builtin("__int128"));
        assert_eq!(extension, ComputedType::Named(SmolStr::new("__int128")));
        assert_eq!(extension.to_string(), "__int128", "the spelling survives");
        assert_eq!(
            ComputedType::from(&Type::builtin("")),
            ComputedType::Named(SmolStr::new(""))
        );
    }

    #[test]
    fn the_parser_bridge_preserves_the_shape() {
        let value = ComputedType::Pointer(Arc::new(ComputedType::Reference {
            to: Arc::new(ComputedType::named(
                "std::vector",
                vec![ComputedType::Primary(PrimaryType::Int)],
            )),
            rvalue: false,
        }));
        let parser = value.to_sema_type();
        assert_eq!(parser.to_string(), value.to_string());
        assert!(
            matches!(parser, Type::Pointer { .. }),
            "the outer operator is kept"
        );
    }

    #[test]
    fn a_boxed_named_type_renders_and_answers_members() {
        let value = ComputedType::named(
            "std::vector",
            vec![ComputedType::Primary(PrimaryType::Int)],
        );
        assert_eq!(value.to_string(), "std::vector<int>");
        assert_eq!(value.class_name(), Some("std::vector"));
        assert_eq!(value.arguments().len(), 1);
        assert_eq!(value.arguments()[0].to_string(), "int");
    }

    #[test]
    fn a_semantic_type_converts_without_the_store() {
        let value = Type::Named {
            name: "std::vector".to_string(),
            arguments: vec![Type::Pointer {
                to: Arc::new(Type::builtin("int")),
            }],
        };
        assert_eq!(ComputedType::from(&value).to_string(), "std::vector<int*>");
    }

    #[test]
    fn a_computed_type_substitutes_without_the_store() {
        let value = ComputedType::named(
            "std::pair",
            vec![
                ComputedType::TemplateParameter(SmolStr::new("T")),
                ComputedType::Pointer(Arc::new(ComputedType::TemplateParameter(SmolStr::new("T")))),
            ],
        );
        let concretely = value.substituted(&[(
            SmolStr::new("T"),
            ComputedType::Primary(PrimaryType::Int),
        )]);
        assert_eq!(concretely.to_string(), "std::pair<int, int*>");
    }

    /// **`replacing` still replaces a bare name and keeps the operators**, including inside a generic's arguments.
    #[test]
    fn replacing_a_name_keeps_the_shape() {
        let value = ComputedType::Reference {
            to: Arc::new(ComputedType::named(
                "std::vector",
                vec![ComputedType::named("value_type", Vec::new())],
            )),
            rvalue: false,
        };
        let replaced = value.replacing(
            "value_type",
            &ComputedType::Primary(PrimaryType::Int),
        );
        assert_eq!(replaced.to_string(), "std::vector<int>&");
    }
}

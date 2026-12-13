//! **The computed type** — the immutable value a fact carries and a query works on.
//!
//! There is no storage-side type arena. A declaration's syntax is lowered to this type once at the construction
//! edge, and the value travels with the fact through the index, a cooked reading, a request, and the cache:
//!
//! ```text
//!   declaration's syntax             ComputedType, 32 bytes
//!   specifiers + declarator          SmolStr names, Arc children
//!   read once at indexing            immutable, cheap to clone
//! ```
//!
//! A query never interns a temporary type and never parses a spelling to recover one.
//!
//! # The primary forms
//!
//! A builtin is not a name with an odd spelling: `int` is the language's own type, and a class can never be it. So the
//! computation layer holds the **primary** it denotes ([`PrimaryType`]) rather than the word the file happened to
//! write. There is no written-spelling side table: the mapping happens once, at the construction edge.
//!
//! A concrete name is one of two shapes, and the difference is structural: a name with no template arguments is
//! [`ComputedType::Named`], a name with arguments is [`ComputedType::Generic`]. Comparing names is a comparison of the
//! `SmolStr`, not of a rendered spelling, and the arguments are children a walk reaches without re-reading text.
//!
//! The large variants are boxed (`Generic`, `Function`, `Qualified`) so the enum stays 32 bytes. A `SmolStr` holds a
//! short name inline or shares a long one, and children are shared through `Arc`. The result is cheap to build and
//! cheap to clone, and it owns no borrow of the index.
use std::fmt;
use std::mem::size_of;
use std::sync::Arc;

use smol_str::SmolStr;

use super::semantics::RecordTag;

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
    /// GCC's `__int128` — a builtin integer with no standard spelling.
    Int128,
    /// `unsigned __int128`.
    UnsignedInt128,
    /// GCC's `_Float16`.
    Float16,
    /// GCC's `_Float32`.
    Float32,
    /// GCC's `_Float64`.
    Float64,
    /// GCC's `_Float128` / `__float128`.
    Float128,
    /// GCC's `__bf16`.
    BFloat16,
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
            PrimaryType::Int128 => "__int128",
            PrimaryType::UnsignedInt128 => "unsigned __int128",
            PrimaryType::Float16 => "_Float16",
            PrimaryType::Float32 => "_Float32",
            PrimaryType::Float64 => "_Float64",
            PrimaryType::Float128 => "_Float128",
            PrimaryType::BFloat16 => "__bf16",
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
            "__int128" | "__int128_t" => PrimaryType::Int128,
            "unsigned __int128" | "__uint128_t" => PrimaryType::UnsignedInt128,
            "_Float16" | "__fp16" => PrimaryType::Float16,
            "_Float32" => PrimaryType::Float32,
            "_Float64" => PrimaryType::Float64,
            "_Float128" | "__float128" => PrimaryType::Float128,
            "__bf16" => PrimaryType::BFloat16,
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
                | PrimaryType::Int128
                | PrimaryType::UnsignedInt128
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
            PrimaryType::Float
                | PrimaryType::Double
                | PrimaryType::LongDouble
                | PrimaryType::Float16
                | PrimaryType::Float32
                | PrimaryType::Float64
                | PrimaryType::Float128
                | PrimaryType::BFloat16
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
                | PrimaryType::UnsignedInt128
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

/// **The bound an array type was written with**, as the declaration gave it.
///
/// Carrying the dimension rather than only a number is what keeps a *name* from being lost at the reader: `Point
/// points[COUNT]` used to record "some array of `Point`" and count as zero, and a layout question then had to find
/// the declaration's spelling again in the file's tree and evaluate `COUNT` there. The three states are the three
/// things a declaration can write:
///
/// ```text
/// int a[];              Unspecified   a flexible array member — no storage of its own
/// int a[4];             Literal(4)    a bound that is a value
/// int a[COUNT];         Written("COUNT")            a macro or enumerator
/// int a[('z'-'a'+1)];   Written("('z'-'a'+1)")      a constant expression
/// int a[N];             Written("N")                a template argument
/// ```
///
/// A `Written` dimension is *evaluated* where it stands by the consumer that needs a number
/// ([`crate::sema::layout`]'s caller, through the macro/enumerator lookup); nothing here decides its value.
///
/// The text is boxed **only** so [`ComputedType`] keeps its 32-byte budget — `SmolStr` is 24 bytes, and putting one
/// inline beside the element `Arc` would grow every type value in every fact, member row and cache record. A written
/// bound is the rare case; a literal or flexible array costs nothing.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ArrayExtent {
    /// `int a[]` — the declaration states no bound (a flexible array member, or an unspecified array parameter).
    Unspecified,
    /// `int a[4]` — a bound the reader could evaluate from the declaration alone.
    Literal(u64),
    /// `int a[COUNT]` — a bound that is a name or a constant expression, kept as the file wrote it.
    Written(Box<SmolStr>),
}

impl ArrayExtent {
    /// **The dimension `written` names** — `COUNT`, or `('z' - 'a' + 1)` — kept for the consumer that evaluates it.
    pub fn written(written: impl Into<SmolStr>) -> Self {
        Self::Written(Box::new(written.into()))
    }

    /// Does this array state a bound at all? `false` only for `int a[]`.
    pub fn is_specified(&self) -> bool {
        !matches!(self, Self::Unspecified)
    }

    /// **What this dimension costs outside its own slot** — the boxed `SmolStr` a written bound owns.
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Written(written) => size_of::<SmolStr>() + written.len(),
            Self::Unspecified | Self::Literal(_) => 0,
        }
    }
}

/// The dimension as a file writes it **inside the brackets** — `4`, `COUNT`, or nothing for `[]`.
///
/// The brackets belong to the array, which is why this writer is the extent's and not the type's; `[4]`, `[COUNT]`
/// and `[]` are what [`ComputedType`]'s own `Display` puts around it.
impl fmt::Display for ArrayExtent {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unspecified => Ok(()),
            Self::Literal(extent) => write!(out, "{extent}"),
            Self::Written(written) => write!(out, "{written}"),
        }
    }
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
    /// **A non-type template argument** — the `3` in `std::array<int, 3>`, or a value template parameter's argument.
    /// It is not a type; it appears only inside a [`GenericType`]'s argument list. Boxed to keep the enum's 32-byte
    /// budget (the same reason [`ArrayExtent::Written`] boxes its text).
    Value(Box<SmolStr>),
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
    /// **An array, with the bound the declaration wrote.** `of` is the element type and `extent` keeps the
    /// dimension structurally — see [`ArrayExtent`], which is what makes `Point points[COUNT]` different from
    /// `Point points[]` without the fact having to remember a spelling.
    Array {
        of: Arc<ComputedType>,
        extent: ArrayExtent,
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
    ///
    /// `None` for the empty spelling a deduced or unnamed declaration records: that is "no type to name", not a
    /// class whose name is empty.
    pub fn class_name(&self) -> Option<&str> {
        match self {
            ComputedType::Named(name) if !name.is_empty() => Some(name.as_str()),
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
            ComputedType::Named(name) | ComputedType::TemplateParameter(name) => {
                Some(name.as_str())
            }
            ComputedType::Generic(generic) => Some(generic.name.as_str()),
            ComputedType::Value(_) => None,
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

    /// The type a `*` on this one gives: the pointee of a pointer or the element of an array, seen through a
    /// qualifier — **as a shared handle**, because the pointee is already an allocation inside this type.
    ///
    /// `None` for everything else, **including a reference**: a reference has no `operator*`, and the reason a caller
    /// wants a pointee is to apply one. A `Named` type with an `operator*` of its own needs the class's members and
    /// therefore the index, which is the same answer at this level.
    pub fn pointee(&self) -> Option<&ComputedType> {
        match self {
            ComputedType::Pointer(to) | ComputedType::Array { of: to, .. } => Some(to),
            // **A qualifier is transparent here too**: `*p` on a `const Widget*` gives a `const Widget`.
            ComputedType::Qualified(qualified) => qualified.of.pointee(),
            _ => None,
        }
    }

    /// Is this `void` — the incomplete type no object can have? A qualifier is looked through; nothing else is.
    pub fn is_void(&self) -> bool {
        match self {
            ComputedType::Primary(PrimaryType::Void) => true,
            ComputedType::Qualified(qualified) => qualified.of.is_void(),
            _ => false,
        }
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
        let text = |name: &SmolStr| name.len();
        size_of::<ComputedType>()
            + match self {
                ComputedType::Primary(_) => 0,
                ComputedType::Value(written) => size_of::<SmolStr>() + written.len(),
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
                ComputedType::Array { of, extent } => of.heap_bytes() + extent.heap_bytes(),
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

    /// **This type with one name in it replaced** — the structural twin of
    /// [`ComputedType::replacing`], and the computation layer's step for a class's own **aliases**.
    ///
    /// A member of `std::vector` is declared `void push_back(const value_type&)` with `using value_type = _Tp;` in
    /// the class, so substituting `_Tp` by `int` alone leaves the word `value_type`. This replaces that name — bare,
    /// with no arguments of its own — wherever it stands, and leaves the operators around it where they are, which is
    /// the same rule the `ComputedType` version follows.
    pub fn replacing(&self, name: &str, with: &ComputedType) -> ComputedType {
        match self {
            ComputedType::Named(found) if found == name => with.clone(),
            ComputedType::Named(_) | ComputedType::Value(_) => self.clone(),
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
            ComputedType::Pointer(to) => ComputedType::Pointer(Arc::new(to.replacing(name, with))),
            ComputedType::Reference { to, rvalue } => ComputedType::Reference {
                to: Arc::new(to.replacing(name, with)),
                rvalue: *rvalue,
            },
            ComputedType::Array { of, extent } => ComputedType::Array {
                of: Arc::new(of.replacing(name, with)),
                extent: extent.clone(),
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
    pub fn substituted_by_bindings(&self, bindings: &[(SmolStr, ComputedType)]) -> ComputedType {
        match self {
            ComputedType::TemplateParameter(name) => bindings
                .iter()
                .find(|(parameter, _)| parameter == name)
                .map_or_else(|| self.clone(), |(_, concrete)| concrete.clone()),
            ComputedType::Primary(_) | ComputedType::Named(_) | ComputedType::Value(_) => {
                self.clone()
            }
            ComputedType::Generic(generic) => {
                // The template-template rule, as [`ComputedType::substituted`] states it for the borrowed form.
                if let Some((_, concrete)) = bindings
                    .iter()
                    .find(|(parameter, _)| parameter.as_str() == generic.name.as_str())
                {
                    let arguments: Vec<ComputedType> = generic
                        .arguments
                        .iter()
                        .map(|argument| argument.substituted_by_bindings(bindings))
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
                        concrete => concrete.clone(),
                    };
                }
                ComputedType::Generic(Arc::new(GenericType {
                    name: generic.name.clone(),
                    arguments: generic
                        .arguments
                        .iter()
                        .map(|argument| argument.substituted_by_bindings(bindings))
                        .collect(),
                }))
            }
            ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.substituted_by_bindings(bindings)),
            },
            ComputedType::Pointer(to) => {
                ComputedType::Pointer(Arc::new(to.substituted_by_bindings(bindings)))
            }
            ComputedType::Reference { to, rvalue } => ComputedType::Reference {
                to: Arc::new(to.substituted_by_bindings(bindings)),
                rvalue: *rvalue,
            },
            ComputedType::Array { of, extent } => ComputedType::Array {
                of: Arc::new(of.substituted_by_bindings(bindings)),
                extent: extent.clone(),
            },
            ComputedType::Function(function) => ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(function.returns.substituted_by_bindings(bindings)),
                parameters: function
                    .parameters
                    .iter()
                    .map(|parameter| parameter.substituted_by_bindings(bindings))
                    .collect(),
            })),
            ComputedType::Pack(of) => {
                ComputedType::Pack(Arc::new(of.substituted_by_bindings(bindings)))
            }
            ComputedType::Qualified(qualified) => {
                ComputedType::Qualified(Arc::new(QualifiedType {
                    of: Arc::new(qualified.of.substituted_by_bindings(bindings)),
                    is_const: qualified.is_const,
                    is_volatile: qualified.is_volatile,
                }))
            }
        }
    }
}

impl fmt::Display for ComputedType {
    /// The type **as a file would write it**, which is what a consumer shows: the canonical spelling each part was
    /// read with, put back together in the order the syntax wrote it.
    ///
    /// This is a writer for a human, not a parser's inverse: `int* const` and `const int*` differ by which side the
    /// `const` was on, and that difference is in the shape rather than in a text. A qualified pointer or array writes
    /// its qualifier **after** the operator run, because that is the position the file wrote it in; a pointer or
    /// array in a function's return position gets the declarator's parentheses, because `void*(int)` would read as a
    /// function returning a pointer.
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ComputedType::Primary(primary) => write!(out, "{}", primary.spelling()),
            ComputedType::Named(name) | ComputedType::TemplateParameter(name) => {
                write!(out, "{name}")
            }
            ComputedType::Value(written) => write!(out, "{written}"),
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
            ComputedType::Array { of, extent } => write!(out, "{of}[{extent}]"),
            // **A pointer or an array in the return position needs its parentheses**, and they go around the
            // *declarator* rather than around the whole type: `void (*)(int)` is a pointer to a function, while
            // `void*(int)` reads as a function returning a pointer.
            ComputedType::Function(function) => {
                match &*function.returns {
                    pointer @ ComputedType::Pointer(_) => {
                        write!(out, "{}", pointer.as_a_declarator())?
                    }
                    array @ ComputedType::Array { .. } => {
                        write!(out, "{}", array.as_a_declarator())?
                    }
                    other => write!(out, "{other}")?,
                }
                write!(out, "(")?;
                for (at, parameter) in function.parameters.iter().enumerate() {
                    if at > 0 {
                        write!(out, ", ")?;
                    }
                    write!(out, "{parameter}")?;
                }
                write!(out, ")")
            }
            ComputedType::Pack(of) => write!(out, "{of}..."),
            // `const Widget`, in the position the file wrote it — which is what makes `const Widget*` and
            // `Widget* const` two different answers here rather than one.
            ComputedType::Qualified(qualified)
                if matches!(
                    &*qualified.of,
                    ComputedType::Pointer(_) | ComputedType::Array { .. }
                ) =>
            {
                let mut words = Vec::new();
                if qualified.is_const {
                    words.push("const");
                }
                if qualified.is_volatile {
                    words.push("volatile");
                }
                write!(out, "{} {}", qualified.of, words.join(" "))
            }
            ComputedType::Qualified(qualified) => {
                let mut words = Vec::new();
                if qualified.is_const {
                    words.push("const");
                }
                if qualified.is_volatile {
                    words.push("volatile");
                }
                if words.is_empty() {
                    write!(out, "{}", qualified.of)
                } else {
                    write!(out, "{} {}", words.join(" "), qualified.of)
                }
            }
        }
    }
}

impl ComputedType {
    /// **This type written the way a declarator writes it** — the shape `void (*)(int)` needs, and nothing else
    /// does.
    ///
    /// The operators are collected on the way down — `*` for a pointer, `[4]` for an array — and the base is written
    /// when the bottom is reached, in front of them. The parentheses go around the operators, not around the base:
    /// `void (*)(int)` is `void (*F)(int)` with the `F` left out.
    fn as_a_declarator(&self) -> String {
        let mut suffix = String::new();
        let mut qualified = false;
        let mut current = self;

        loop {
            match current {
                ComputedType::Pointer(to) => {
                    suffix.push('*');
                    current = to;
                }
                ComputedType::Array { of, extent } => {
                    suffix.push_str(&format!("[{extent}]"));
                    current = of;
                }
                // `void* const`: the qualifier is written after what it qualifies, which is why it is part of the
                // operator run rather than of the base.
                ComputedType::Qualified(qualified_type)
                    if matches!(
                        &*qualified_type.of,
                        ComputedType::Pointer(_) | ComputedType::Array { .. }
                    ) =>
                {
                    qualified = true;
                    current = &qualified_type.of;
                }
                _ => break,
            }
        }

        format!(
            "{current} ({suffix}{})",
            if qualified { " const" } else { "" }
        )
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
        assert_eq!(ComputedType::Primary(PrimaryType::Int).to_string(), "int");
        assert_eq!(
            ComputedType::Primary(PrimaryType::UnsignedLongLong).to_string(),
            "unsigned long long"
        );
        assert_eq!(
            ComputedType::Primary(PrimaryType::DecltypeAuto).to_string(),
            "decltype(auto)"
        );
        assert!(
            ComputedType::Primary(PrimaryType::Void)
                .class_name()
                .is_none()
        );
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
        let concrete =
            ComputedType::named("std::vector", vec![ComputedType::Primary(PrimaryType::Int)]);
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
                .substituted_by_bindings(&[(
                    SmolStr::new("T"),
                    ComputedType::Primary(PrimaryType::Int)
                )])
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
                extent: ArrayExtent::Literal(4),
            }
            .to_string(),
            "int[4]"
        );
        assert_eq!(
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: ArrayExtent::Unspecified,
            }
            .to_string(),
            "int[]"
        );
        assert_eq!(
            ComputedType::Array {
                of: Arc::new(ComputedType::named("Point", Vec::new())),
                extent: ArrayExtent::written("COUNT"),
            }
            .to_string(),
            "Point[COUNT]",
            "a written dimension survives Display as the file wrote it"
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
            spelling(ComputedType::Pointer(Arc::new(
                ComputedType::ElaboratedRecord {
                    tag: RecordTag::Struct,
                    of: Arc::new(ComputedType::named("point", Vec::new())),
                }
            ))),
            "struct point*"
        );
    }

    /// **The builtin aliases fold into their primary, and the ambiguous spellings are recorded here.** The
    /// construction edge carries the identity; an implementation-specific word is not a primary and is kept as a name
    /// so its display survives.
    #[test]
    fn a_written_builtin_maps_to_its_primary_or_stays_a_name() {
        let short_int = ComputedType::builtin("short int");
        assert_eq!(short_int, ComputedType::Primary(PrimaryType::Short));
        assert_eq!(short_int.to_string(), "short", "the canonical spelling");

        assert_eq!(
            ComputedType::builtin("unsigned"),
            ComputedType::Primary(PrimaryType::UnsignedInt)
        );
        assert_eq!(
            ComputedType::builtin("decltype(auto)"),
            ComputedType::Primary(PrimaryType::DecltypeAuto)
        );
        assert_eq!(
            ComputedType::builtin("auto"),
            ComputedType::Primary(PrimaryType::Auto)
        );

        let extension = ComputedType::builtin("__int128");
        assert_eq!(extension, ComputedType::Primary(PrimaryType::Int128));
        assert_eq!(extension.to_string(), "__int128", "the spelling survives");
        assert_eq!(
            ComputedType::builtin("_Float16"),
            ComputedType::Primary(PrimaryType::Float16)
        );
        assert_eq!(
            ComputedType::builtin("unsigned __int128"),
            ComputedType::Primary(PrimaryType::UnsignedInt128)
        );
        assert_eq!(
            ComputedType::builtin(""),
            ComputedType::Named(SmolStr::new(""))
        );
    }

    /// **The one spelling parser round-trips the shapes a fact carries.** Its input is text that genuinely crossed
    /// the display/external boundary; its output is the same structure `Display` writes back. The template-parameter
    /// case is pinned through `with_template_parameters`, because a bare `T` is a name to a parser with no scope.
    #[test]
    fn parse_type_spelling_round_trips_the_shapes_a_fact_carries() {
        use crate::sema::types::{parse_type_spelling, with_template_parameters};

        for value in [
            ComputedType::Primary(PrimaryType::Int),
            ComputedType::Primary(PrimaryType::UnsignedLongLong),
            ComputedType::Primary(PrimaryType::DecltypeAuto),
            ComputedType::named("std::string", Vec::new()),
            ComputedType::named(
                "std::pair",
                vec![
                    ComputedType::Primary(PrimaryType::Int),
                    ComputedType::Primary(PrimaryType::Double),
                ],
            ),
            ComputedType::Pointer(Arc::new(ComputedType::Primary(PrimaryType::Int))),
            ComputedType::Reference {
                to: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                rvalue: true,
            },
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: ArrayExtent::Literal(4),
            },
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: ArrayExtent::Unspecified,
            },
            // **A dimension that is a name is part of the type**, not a spelling that has to be recovered from the
            // declaration: `int[COUNT]` must display and parse back as `[COUNT]`, not as `[]`.
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: ArrayExtent::written("COUNT"),
            },
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: ArrayExtent::written("('z' - 'a' + 1)"),
            },
            ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(ComputedType::Primary(PrimaryType::Void)),
                parameters: vec![ComputedType::Primary(PrimaryType::Int)].into_boxed_slice(),
            })),
            ComputedType::ElaboratedRecord {
                tag: RecordTag::Struct,
                of: Arc::new(ComputedType::named("point", Vec::new())),
            },
            ComputedType::Pack(Arc::new(ComputedType::Primary(PrimaryType::Int))),
            ComputedType::Qualified(Arc::new(QualifiedType {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                is_const: true,
                is_volatile: false,
            })),
        ] {
            let parsed = parse_type_spelling(&value.to_string());
            assert_eq!(
                parsed, value,
                "`{}` parsed back to a different shape",
                value
            );
            assert_eq!(parsed.to_string(), value.to_string());
        }

        let parameter = ComputedType::TemplateParameter(SmolStr::new("T"));
        let parsed = with_template_parameters(parse_type_spelling("T"), &["T"]);
        assert_eq!(parsed, parameter);
        assert_eq!(parsed.to_string(), parameter.to_string());
    }

    #[test]
    fn a_boxed_named_type_renders_and_answers_members() {
        let value =
            ComputedType::named("std::vector", vec![ComputedType::Primary(PrimaryType::Int)]);
        assert_eq!(value.to_string(), "std::vector<int>");
        assert_eq!(value.class_name(), Some("std::vector"));
        assert_eq!(value.arguments().len(), 1);
        assert_eq!(value.arguments()[0].to_string(), "int");
    }

    #[test]
    fn a_generic_type_renders_its_arguments() {
        let value = ComputedType::named(
            "std::vector",
            vec![ComputedType::Pointer(Arc::new(ComputedType::Primary(
                PrimaryType::Int,
            )))],
        );
        assert_eq!(value.to_string(), "std::vector<int*>");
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
        let concretely = value.substituted_by_bindings(&[(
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
        let replaced = value.replacing("value_type", &ComputedType::Primary(PrimaryType::Int));
        assert_eq!(replaced.to_string(), "std::vector<int>&");
    }
}

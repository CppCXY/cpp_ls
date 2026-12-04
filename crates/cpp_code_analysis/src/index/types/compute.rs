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
//! The large variants are boxed (`Named`, `Function`, `Qualified`) so the enum stays 32 bytes. A `SmolStr` is a small
//! copy from the store's name table; a long name shares its `Arc<str>` with the store. The result is cheap to build
//! and cheap to clone, and it owns no borrow of the index.
use std::fmt;
use std::sync::Arc;

use smol_str::SmolStr;

use crate::sema::types::{Qualifiers, RecordTag, Type};

/// A name and its arguments — boxed inside [`ComputedType::Named`] so the enum's inline size stays small.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NamedType {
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
    Builtin(SmolStr),
    Named(Arc<NamedType>),
    TemplateParameter(SmolStr),
    Auto,
    DecltypeAuto,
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
    pub fn named(name: impl Into<SmolStr>, arguments: Vec<ComputedType>) -> ComputedType {
        ComputedType::Named(Arc::new(NamedType {
            name: name.into(),
            arguments: arguments.into_boxed_slice(),
        }))
    }

    /// The class this type names, looking through a reference or a qualifier. A pointer is not transparent.
    pub fn class_name(&self) -> Option<&str> {
        match self {
            ComputedType::Named(named) => Some(named.name.as_str()),
            ComputedType::Reference { to, .. } => to.class_name(),
            ComputedType::Qualified(qualified) => qualified.of.class_name(),
            // **C's tag is transparent to a class question** — `struct point` names the record `point`.
            ComputedType::ElaboratedRecord { of, .. } => of.class_name(),
            _ => None,
        }
    }

    /// **The name this type is made of, seen through every operator a name lookup does not care about** — `Fn&&`,
    /// `const Fn*` and `Fn[4]` all answer `Fn`; a builtin answers its spelling.
    ///
    /// The question a caller asks when it has a *spelling* in mind (`this parameter names the callee's `Fn`) but a
    /// structured type in hand: comparing the name is a string comparison, while deciding where the name is is a
    /// structural walk — this method, which is the one place that walk lives.
    pub fn bare_name(&self) -> Option<&str> {
        match self {
            ComputedType::Builtin(name) | ComputedType::TemplateParameter(name) => Some(name.as_str()),
            ComputedType::Named(named) => Some(named.name.as_str()),
            ComputedType::Pointer(to) | ComputedType::Pack(to) => to.bare_name(),
            ComputedType::Reference { to, .. } => to.bare_name(),
            ComputedType::Array { of, .. } => of.bare_name(),
            ComputedType::Qualified(qualified) => qualified.of.bare_name(),
            ComputedType::ElaboratedRecord { of, .. } => of.bare_name(),
            ComputedType::Auto | ComputedType::DecltypeAuto | ComputedType::Function(_) => None,
        }
    }

    /// The template arguments written on the type, looking through a reference or a qualifier.
    pub fn arguments(&self) -> &[ComputedType] {
        match self {
            ComputedType::Named(named) => &named.arguments,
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

    /// **Is this the `auto` placeholder**, however it was written around — `auto`, `auto&`, `const auto*`?
    ///
    /// A placeholder is not a type a query can answer with: `auto copy_of() const { … }` records `auto`, and what the
    /// call has is what its body returns. See [`crate::sema::types::is_a_deduced_type`], the spelling-level twin.
    pub fn is_a_placeholder(&self) -> bool {
        match self {
            ComputedType::Auto | ComputedType::DecltypeAuto => true,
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
                ComputedType::Builtin(name) | ComputedType::TemplateParameter(name) => text(name),
                ComputedType::Named(named) => {
                    size_of::<NamedType>()
                        + text(&named.name)
                        + named
                            .arguments
                            .iter()
                            .map(ComputedType::heap_bytes)
                            .sum::<usize>()
                }
                ComputedType::Auto | ComputedType::DecltypeAuto => 0,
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
            ComputedType::Builtin(spelling) => Type::Builtin {
                spelling: spelling.to_string(),
            },
            ComputedType::Named(named) => Type::Named {
                name: named.name.to_string(),
                arguments: named.arguments.iter().map(Self::to_sema_type).collect(),
            },
            ComputedType::TemplateParameter(name) => Type::TemplateParameter {
                name: name.to_string(),
            },
            ComputedType::Auto => Type::Builtin {
                spelling: "auto".to_string(),
            },
            ComputedType::DecltypeAuto => Type::Builtin {
                spelling: "decltype(auto)".to_string(),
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
            ComputedType::Named(found) if found.arguments.is_empty() && found.name == name => {
                with.clone()
            }
            ComputedType::Named(found) => ComputedType::named(
                found.name.clone(),
                found
                    .arguments
                    .iter()
                    .map(|argument| argument.replacing(name, with))
                    .collect(),
            ),
            ComputedType::Builtin(_)
            | ComputedType::TemplateParameter(_)
            | ComputedType::Auto
            | ComputedType::DecltypeAuto => self.clone(),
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
            ComputedType::Builtin(_) | ComputedType::Auto | ComputedType::DecltypeAuto => {
                self.clone()
            }
            ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
                tag: *tag,
                of: Arc::new(of.substituted(bindings)),
            },
            ComputedType::Named(named) => ComputedType::named(
                named.name.clone(),
                named
                    .arguments
                    .iter()
                    .map(|argument| argument.substituted(bindings))
                    .collect(),
            ),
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
            Type::Builtin { spelling } => ComputedType::Builtin(spelling.into()),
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

impl fmt::Display for ComputedType {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ComputedType::Builtin(name) | ComputedType::TemplateParameter(name) => {
                write!(out, "{name}")
            }
            ComputedType::Named(named) => {
                if named.arguments.is_empty() {
                    write!(out, "{}", named.name)
                } else {
                    write!(out, "{}<", named.name)?;
                    for (at, argument) in named.arguments.iter().enumerate() {
                        if at > 0 {
                            write!(out, ", ")?;
                        }
                        write!(out, "{argument}")?;
                    }
                    write!(out, ">")
                }
            }
            ComputedType::Auto => write!(out, "auto"),
            ComputedType::DecltypeAuto => write!(out, "decltype(auto)"),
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

    #[test]
    fn the_parser_bridge_preserves_the_shape() {
        let value = ComputedType::Pointer(Arc::new(ComputedType::Reference {
            to: Arc::new(ComputedType::named(
                "std::vector",
                vec![ComputedType::Builtin(SmolStr::new("int"))],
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
            vec![ComputedType::Builtin(SmolStr::new("int"))],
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
                to: Arc::new(Type::Builtin {
                    spelling: "int".to_string(),
                }),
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
            ComputedType::Builtin(SmolStr::new("int")),
        )]);
        assert_eq!(concretely.to_string(), "std::pair<int, int*>");
    }
}

//! **Types as the index stores them**: a hash-consed graph of handles, not a spelling per declaration.
//!
//! [`sema::types::Type`](crate::sema::types::Type) is the parser-facing shape. This module is the *storage* shape:
//! the same information, but shared through an append-only store, so a declaration can hold an eight-byte
//! `Option<TypeId>` instead of a 24-byte `SmolStr` that every consumer has to parse again.
//!
//! ```text
//!   one source spelling  ->  TypeStore                     ->  TypeId
//!   std::vector<int>         one node, one name, one ID       0x0000_0017
//!   std::vector<int>         the same node and ID             0x0000_0017
//! ```
//!
//! # What is shared, and what is not
//!
//! [`TypeId`] is a **process-local handle**, not a durable identifier. A summary that is written to disk keeps its
//! own local type table; importing that summary into a store rewrites the local IDs to store IDs. The design and
//! the migration order are in `docs/type-system-redesign.md`.
//!
//! The store interns the *shape* and the *source spelling*. It deliberately does not resolve aliases or instantiate
//! templates: those are index queries, and doing them here would make the cache depend on the whole project while
//! it is still being built.

use std::collections::HashMap;
use std::fmt;

use crate::sema::types::Type;

/// A handle to one node in a [`TypeStore`].
///
/// Four bytes, `Copy`, and meaningful only with the store that produced it. A [`TypeRef`] keeps the two together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeId(u32);

impl TypeId {
    /// The index into the store's node vector. Public for diagnostics and tests; consumers should prefer
    /// [`TypeRef`].
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The handle for the `index`th node, used by a decoder that is rebuilding a store.
    pub fn from_index(index: usize) -> TypeId {
        TypeId(u32::try_from(index).expect("a type store with more than u32::MAX nodes"))
    }
}

impl fmt::Display for TypeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// A handle to one interned spelling in a [`TypeStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NameId(u32);

impl NameId {
    pub fn index(self) -> usize {
        self.0 as usize
    }

    pub fn from_index(index: usize) -> NameId {
        NameId(u32::try_from(index).expect("a name store with more than u32::MAX names"))
    }
}

/// **The structural shape of one type.** The spelling lives on [`TypeNode`], because the same shape may have been
/// written two ways and a reader is owed the one in their file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum TypeKind {
    /// `int`, `unsigned long long`, `bool` — the spelling is the name ID.
    Builtin(NameId),
    /// `Widget`, `std::vector<int>`, `T` before the context says it is a parameter.
    Named {
        name: NameId,
        arguments: Box<[TypeId]>,
    },
    /// `T` inside a template body.
    TemplateParameter(NameId),
    /// `auto` as a placeholder. Deduced types are interned as their result, not as this.
    Auto,
    /// `decltype(auto)`, which is a placeholder with different deduction rules from `auto`.
    DecltypeAuto,
    Pointer(TypeId),
    Reference {
        to: TypeId,
        /// `&&` rather than `&`; a forwarding reference is a deduction question, not a display detail.
        rvalue: bool,
    },
    Array {
        of: TypeId,
        /// `Some(4)` for `int[4]`, `None` for `int[]`.
        extent: Option<u64>,
    },
    Function {
        returns: TypeId,
        parameters: Box<[TypeId]>,
    },
    Pack(TypeId),
    Qualified {
        of: TypeId,
        qualifiers: crate::sema::types::Qualifiers,
    },
}

/// One node: the shape and the spelling the source wrote, when it wrote one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeNode {
    pub kind: TypeKind,
    /// **The source spelling, kept for display.** `None` for a node the store synthesized (a substitution result, a
    /// test), whose [`TypeRef::display`] is reconstructed from the shape.
    pub spelling: Option<NameId>,
}

/// The interning key. Two nodes with the same shape **and** the same spelling are one node; two spellings of one
/// structural type stay distinct so a hover can show what the file wrote.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TypeKey {
    kind: TypeKind,
    spelling: Option<NameId>,
}

/// **An append-only name table.** `NameId` is four bytes and a lookup is one hash; the strings live here once.
///
/// The table is deliberately small: no removal, no refcount, no generation. A `TypeStore` is rebuilt with the index
/// generation it belongs to, and a summary's names are imported into it once.
#[derive(Default)]
pub struct NameInterner {
    names: Vec<Box<str>>,
    ids: HashMap<Box<str>, NameId>,
}

impl NameInterner {
    pub fn intern(&mut self, spelling: &str) -> NameId {
        if let Some(id) = self.ids.get(spelling) {
            return *id;
        }
        let id = NameId::from_index(self.names.len());
        let boxed: Box<str> = spelling.into();
        self.names.push(boxed.clone());
        self.ids.insert(boxed, id);
        id
    }

    pub fn name(&self, id: NameId) -> Option<&str> {
        self.names.get(id.index()).map(|name| &**name)
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

/// **The type graph of one index generation**, hash-consed and append-only.
#[derive(Default)]
pub struct TypeStore {
    nodes: Vec<TypeNode>,
    interned: HashMap<TypeKey, TypeId>,
    names: NameInterner,
}

impl TypeStore {
    pub fn new() -> TypeStore {
        TypeStore::default()
    }

    /// The number of distinct types interned so far.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The name table, for a consumer that has to print a `name` field or build a new node.
    pub fn names(&self) -> &NameInterner {
        &self.names
    }

    /// The name table, mutably — the entry point for a decoder or a synthetic node.
    pub fn names_mut(&mut self) -> &mut NameInterner {
        &mut self.names
    }

    /// **Intern one already-structured node.** `spelling` is the source spelling when there is one; `None` asks
    /// [`TypeRef::display`] to reconstruct it.
    pub fn intern(&mut self, kind: TypeKind, spelling: Option<&str>) -> TypeId {
        let spelling = spelling.map(|spelling| self.names.intern(spelling));
        let key = TypeKey {
            kind: kind.clone(),
            spelling,
        };
        if let Some(id) = self.interned.get(&key) {
            return *id;
        }
        let id = TypeId::from_index(self.nodes.len());
        self.nodes.push(TypeNode { kind, spelling });
        self.interned.insert(key, id);
        id
    }

    /// **Convert the parser's type into the store.** Every child is interned first, so the graph is a DAG rather
    /// than a tree with repeated spellings.
    pub fn intern_type(&mut self, written: &Type) -> TypeId {
        let spelling = written.to_string();
        let kind = match written {
            Type::Builtin { spelling } if spelling.trim() == "auto" => TypeKind::Auto,
            Type::Builtin { spelling } if spelling.trim() == "decltype(auto)" => {
                TypeKind::DecltypeAuto
            }
            Type::Builtin { spelling } => TypeKind::Builtin(self.names.intern(spelling.trim())),
            Type::Named { name, arguments } => TypeKind::Named {
                name: self.names.intern(name),
                arguments: arguments
                    .iter()
                    .map(|argument| self.intern_type(argument))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            },
            Type::TemplateParameter { name } => {
                TypeKind::TemplateParameter(self.names.intern(name))
            }
            Type::Pointer { to } => TypeKind::Pointer(self.intern_type(to)),
            Type::Reference { to, rvalue } => TypeKind::Reference {
                to: self.intern_type(to),
                rvalue: *rvalue,
            },
            Type::Array { of, extent } => TypeKind::Array {
                of: self.intern_type(of),
                extent: extent.map(|extent| extent as u64),
            },
            Type::Function {
                returns,
                parameters,
            } => TypeKind::Function {
                returns: self.intern_type(returns),
                parameters: parameters
                    .iter()
                    .map(|parameter| self.intern_type(parameter))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            },
            Type::Pack { of } => TypeKind::Pack(self.intern_type(of)),
            Type::Qualified { of, qualifiers } => TypeKind::Qualified {
                of: self.intern_type(of),
                qualifiers: *qualifiers,
            },
        };
        self.intern(kind, Some(&spelling))
    }

    /// **The entry point for a spelling that came from outside the syntax** — a cache record, a CLI argument, a
    /// test. Parsing remains one call, at this boundary; consumers below use [`TypeId`].
    pub fn intern_spelling(&mut self, spelling: &str) -> TypeId {
        let parsed = crate::sema::types::parse_type_spelling(spelling);
        self.intern_type(&parsed)
    }

    /// The node a handle names, or `None` for a handle from a different store.
    pub fn node(&self, id: TypeId) -> Option<&TypeNode> {
        self.nodes.get(id.index())
    }

    /// A store-plus-handle pair, the read API used by everything above this module.
    pub fn type_ref(&self, id: TypeId) -> Option<TypeRef<'_>> {
        self.node(id).map(|_| TypeRef { store: self, id })
    }

    pub fn spelling(&self, id: TypeId) -> Option<&str> {
        let node = self.node(id)?;
        node.spelling.and_then(|spelling| self.names.name(spelling))
    }
}

/// **A type handle with the store that gives it meaning.** The borrow is what makes it impossible to use an ID
/// from one generation in another.
#[derive(Clone, Copy)]
pub struct TypeRef<'a> {
    store: &'a TypeStore,
    id: TypeId,
}

impl<'a> TypeRef<'a> {
    pub fn id(self) -> TypeId {
        self.id
    }

    pub fn kind(self) -> &'a TypeKind {
        &self.store.nodes[self.id.index()].kind
    }

    /// The spelling the file wrote, if this node has one.
    pub fn spelling(self) -> Option<&'a str> {
        self.store.spelling(self.id)
    }

    /// **How a reader sees the type.** The source spelling when there is one; otherwise a rendering of the shape,
    /// used for a node a substitution or a test synthesized.
    pub fn display(self) -> String {
        if let Some(spelling) = self.spelling() {
            return spelling.to_string();
        }
        self.render()
    }

    /// The class this type names, if it names one. A reference and a qualifier are transparent; a pointer is not.
    pub fn class_name(self) -> Option<&'a str> {
        match self.kind() {
            TypeKind::Named { name, .. } => self.store.names.name(*name),
            TypeKind::Reference { to, .. } | TypeKind::Qualified { of: to, .. } => {
                self.store.type_ref(*to)?.class_name()
            }
            _ => None,
        }
    }

    /// The template arguments written on the type, looking through a reference or a qualifier.
    pub fn arguments(self) -> &'a [TypeId] {
        match self.kind() {
            TypeKind::Named { arguments, .. } => arguments,
            TypeKind::Reference { to, .. } | TypeKind::Qualified { of: to, .. } => {
                self.store.type_ref(*to).map_or(&[], TypeRef::arguments)
            }
            _ => &[],
        }
    }

    /// The pointee of a pointer. A reference is a binding, not a pointer; a caller that wants through either asks
    /// [`TypeRef::decay`] first.
    pub fn pointee(self) -> Option<TypeRef<'a>> {
        match self.kind() {
            TypeKind::Pointer(to) => self.store.type_ref(*to),
            _ => None,
        }
    }

    /// Is the object this type describes `const`? A qualifier and a reference are looked through; a pointer is not.
    pub fn is_const(self) -> bool {
        match self.kind() {
            TypeKind::Qualified { qualifiers, .. } => qualifiers.is_const(),
            TypeKind::Reference { to, .. } => self
                .store
                .type_ref(*to)
                .is_some_and(|inner| inner.is_const()),
            _ => false,
        }
    }

    fn render(self) -> String {
        match self.kind() {
            TypeKind::Builtin(name) | TypeKind::TemplateParameter(name) => self
                .store
                .names
                .name(*name)
                .unwrap_or("<unknown>")
                .to_string(),
            TypeKind::Named { name, arguments } => {
                let name = self.store.names.name(*name).unwrap_or("<unknown>");
                if arguments.is_empty() {
                    name.to_string()
                } else {
                    let arguments = arguments
                        .iter()
                        .filter_map(|argument| self.store.type_ref(*argument))
                        .map(TypeRef::render)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{name}<{arguments}>")
                }
            }
            TypeKind::Auto => "auto".to_string(),
            TypeKind::DecltypeAuto => "decltype(auto)".to_string(),
            TypeKind::Pointer(to) => self.store.type_ref(*to).map_or_else(
                || "<unknown>*".to_string(),
                |inner| format!("{}*", inner.render()),
            ),
            TypeKind::Reference { to, rvalue } => self.store.type_ref(*to).map_or_else(
                || "<unknown>&".to_string(),
                |inner| format!("{}{}", inner.render(), if *rvalue { "&&" } else { "&" }),
            ),
            TypeKind::Array { of, extent } => self.store.type_ref(*of).map_or_else(
                || "<unknown>[]".to_string(),
                |inner| match extent {
                    Some(extent) => format!("{}[{extent}]", inner.render()),
                    None => format!("{}[]", inner.render()),
                },
            ),
            TypeKind::Function {
                returns,
                parameters,
            } => {
                let returns = self
                    .store
                    .type_ref(*returns)
                    .map_or_else(|| "<unknown>".to_string(), TypeRef::render);
                let parameters = parameters
                    .iter()
                    .filter_map(|parameter| self.store.type_ref(*parameter))
                    .map(TypeRef::render)
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{returns}({parameters})")
            }
            TypeKind::Pack(of) => self.store.type_ref(*of).map_or_else(
                || "<unknown>...".to_string(),
                |inner| format!("{}...", inner.render()),
            ),
            TypeKind::Qualified { of, qualifiers } => self.store.type_ref(*of).map_or_else(
                || "<unknown>".to_string(),
                |inner| format!("{}{}", qualifiers.leading_words(), inner.render()),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sema::types::{Qualifiers, Type};
    use std::sync::Arc;

    #[test]
    fn the_same_spelling_is_one_node() {
        let mut store = TypeStore::new();
        let first = store.intern_spelling("std::vector<int>");
        let second = store.intern_spelling("std::vector<int>");

        assert_eq!(first, second);
        assert_eq!(
            store.len(),
            2,
            "int and the vector<int> node; vector itself is not a separate node"
        );
    }

    #[test]
    fn two_spellings_of_one_shape_are_two_nodes() {
        let mut store = TypeStore::new();
        let size_t = store.intern_spelling("std::size_t");
        let unsigned = store.intern_spelling("unsigned long long");

        assert_ne!(size_t, unsigned);
        assert_eq!(store.type_ref(size_t).unwrap().display(), "std::size_t");
        assert_eq!(
            store.type_ref(unsigned).unwrap().display(),
            "unsigned long long"
        );
    }

    #[test]
    fn a_named_type_keeps_its_class_and_arguments() {
        let mut store = TypeStore::new();
        let vector = store.intern_spelling("std::vector<int>");
        let reference = store.type_ref(vector).expect("interned");

        assert_eq!(reference.class_name(), Some("std::vector"));
        assert_eq!(reference.arguments().len(), 1);
        assert_eq!(
            store
                .type_ref(reference.arguments()[0])
                .expect("argument")
                .display(),
            "int"
        );
    }

    #[test]
    fn a_qualified_pointer_keeps_the_qualifier_where_it_was_written() {
        let mut store = TypeStore::new();
        let pointer_to_const = store.intern_spelling("const Widget*");
        let const_pointer = store.intern_spelling("Widget* const");

        assert_ne!(pointer_to_const, const_pointer);
        assert!(
            !store.type_ref(pointer_to_const).unwrap().is_const(),
            "the pointee is const, not the pointer"
        );
        assert!(
            store.type_ref(const_pointer).unwrap().is_const(),
            "the pointer itself is const"
        );
    }

    #[test]
    fn a_synthetic_node_renders_without_a_spelling() {
        let mut store = TypeStore::new();
        let int = store.intern_spelling("int");
        let pointer = store.intern(TypeKind::Pointer(int), None);

        assert_eq!(store.type_ref(pointer).unwrap().display(), "int*");
    }

    #[test]
    fn a_source_spelling_is_displayed_even_when_the_shape_is_synthetic() {
        let mut store = TypeStore::new();
        let int = store.intern_spelling("int");
        let alias = store.intern(
            TypeKind::Qualified {
                of: int,
                qualifiers: Qualifiers::CONST,
            },
            Some("cint"),
        );

        assert_eq!(store.type_ref(alias).unwrap().display(), "cint");
        assert!(store.type_ref(alias).unwrap().is_const());
    }

    #[test]
    fn converting_a_parser_type_returns_the_same_id_as_the_spelling_entry() {
        let parsed = Type::Function {
            returns: Arc::new(Type::builtin("int")),
            parameters: vec![Type::builtin("int"), Type::builtin("double")],
        };
        let mut store = TypeStore::new();
        let from_syntax = store.intern_type(&parsed);
        let from_spelling = store.intern_spelling("int(int, double)");

        assert_eq!(from_syntax, from_spelling);
        assert_eq!(
            store.type_ref(from_syntax).unwrap().display(),
            "int(int, double)"
        );
    }
}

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

use std::fmt;

use rustc_hash::FxHashMap;
use smol_str::SmolStr;

use crate::sema::types::{RecordTag, Type};

pub mod compute;
pub use compute::{ComputedType, FunctionType, GenericType, PrimaryType, QualifiedType};

/// A handle to one node in a [`TypeStore`].
///
/// Four bytes, `Copy`, and meaningful only with the store that produced it. A [`TypeRef`] keeps the two together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeId(u32);

impl TypeId {
    /// The sentinel a fact uses for "no type". Zero is a valid node, so the reserved value is the top of the
    /// `u32` range and a store never hands it out.
    pub const NONE: TypeId = TypeId(u32::MAX);

    /// The index into the store's node vector. Public for diagnostics and tests; consumers should prefer
    /// [`TypeRef`].
    pub fn index(self) -> usize {
        self.0 as usize
    }

    /// The raw value, for a codec that writes it beside the summary's type table.
    pub fn raw(self) -> u32 {
        self.0
    }

    /// A value read back from a codec; `u32::MAX` is [`TypeId::NONE`].
    pub fn from_raw(raw: u32) -> TypeId {
        TypeId(raw)
    }

    /// The handle for the `index`th node, used by a decoder that is rebuilding a store.
    pub fn from_index(index: usize) -> TypeId {
        assert!(
            index < u32::MAX as usize,
            "a type store with more than u32::MAX - 1 nodes"
        );
        TypeId(u32::try_from(index).expect("a type index that fits in u32"))
    }

    /// Is this the sentinel rather than a node?
    pub fn is_none(self) -> bool {
        self == TypeId::NONE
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

/// A handle to one interned argument list. Keeping the list out of [`TypeKind`] is what makes a named type fit in
/// eight payload bytes — see the size assertion in the tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ArgsId(u32);

impl ArgsId {
    /// The empty list, which every argument-free type shares.
    pub const EMPTY: ArgsId = ArgsId(u32::MAX);

    pub fn index(self) -> Option<usize> {
        (self != ArgsId::EMPTY).then_some(self.0 as usize)
    }

    pub fn from_index(index: usize) -> ArgsId {
        assert!(
            index < u32::MAX as usize,
            "more argument lists than u32 can hold"
        );
        ArgsId(index as u32)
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
        arguments: ArgsId,
    },
    /// `T` inside a template body.
    TemplateParameter(NameId),
    /// `auto` as a placeholder. Deduced types are interned as their result, not as this.
    Auto,
    /// `decltype(auto)`, which is a placeholder with different deduction rules from `auto`.
    DecltypeAuto,
    /// **A C record written with its tag** — `struct point`, `union value`. The tag is what tells a record's name
    /// from a `typedef` of something else; see [`crate::sema::types::RecordTag`].
    ElaboratedRecord {
        tag: RecordTag,
        of: TypeId,
    },
    Pointer(TypeId),
    Reference {
        to: TypeId,
        /// `&&` rather than `&`; a forwarding reference is a deduction question, not a display detail.
        rvalue: bool,
    },
    Array {
        of: TypeId,
        /// The extent, or [`UNKNOWN_EXTENT`] for `int[]`. A sentinel rather than `Option<u64>` keeps this variant
        /// inside the same eight payload bytes as the others.
        extent: u64,
    },
    Function {
        returns: TypeId,
        parameters: ArgsId,
    },
    Pack(TypeId),
    Qualified {
        of: TypeId,
        qualifiers: crate::sema::types::Qualifiers,
    },
}

/// The extent written for `int[]`, and the value [`TypeKind::Array`] uses when the source wrote no bound.
pub const UNKNOWN_EXTENT: u64 = u64::MAX;

/// One node: the shape of the type. The spelling is a parallel table in [`TypeStore`], so this stays 16 bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TypeNode {
    pub kind: TypeKind,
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
#[derive(Debug, Default)]
pub struct NameInterner {
    names: Vec<SmolStr>,
    ids: FxHashMap<SmolStr, NameId>,
}

impl NameInterner {
    pub fn intern(&mut self, spelling: &str) -> NameId {
        if let Some(id) = self.ids.get(spelling) {
            return *id;
        }
        let id = NameId::from_index(self.names.len());
        let name = SmolStr::new(spelling);
        self.names.push(name.clone());
        self.ids.insert(name, id);
        id
    }

    pub fn name(&self, id: NameId) -> Option<&str> {
        self.names.get(id.index()).map(|name| &**name)
    }

    /// A `SmolStr` copy for a computed type: short names are inline, long names share the `Arc<str>`.
    pub fn smol(&self, id: NameId) -> Option<SmolStr> {
        self.name(id).map(SmolStr::new)
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

/// **The type graph of one index generation**, hash-consed and append-only.
#[derive(Debug, Default)]
pub struct TypeStore {
    nodes: Vec<TypeNode>,
    spellings: Vec<Option<NameId>>,
    arguments: Vec<Box<[TypeId]>>,
    argument_ids: FxHashMap<Box<[TypeId]>, ArgsId>,
    interned: FxHashMap<TypeKey, TypeId>,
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
        self.nodes.push(TypeNode { kind });
        self.spellings.push(spelling);
        self.interned.insert(key, id);
        id
    }

    /// **Convert the parser's type into the store.** Every child is interned first, so the graph is a DAG rather
    /// than a tree with repeated spellings.
    pub fn intern_type(&mut self, written: &Type) -> TypeId {
        self.intern_type_written_as(written, None)
    }

    /// [`TypeStore::intern_type`] with **the source spelling kept as the node's display spelling**.
    ///
    /// A file writes `const char *` and a hover is owed those characters; rendering the parsed shape instead answers
    /// `const char*`. The structure is the same either way, and only the top node's spelling is kept — children are
    /// reached from the source spelling when it is printed, so the canonical spelling of each child is what a
    /// synthesized child would show anyway.
    ///
    /// `source` is a **spelling, never a parse**: a construction edge that already has the structured [`Type`] — a
    /// parameter read from its own `CppParam`, for instance — passes the written form it printed from the same node so
    /// that a display consumer quotes the file, while computation reads the structure. No consumer below this edge
    /// parses the spelling back.
    pub fn intern_type_written_as(&mut self, written: &Type, source: Option<&str>) -> TypeId {
        let spelling = source.map_or_else(|| written.to_string(), str::to_string);
        let kind = match written {
            // **The placeholders are storage kinds of their own** — the computation layer folds them back into
            // [`PrimaryType::Auto`]/[`PrimaryType::DecltypeAuto`]. The one spelling-to-primary table lives in
            // `compute`; this is a construction-edge lookup, not a parse.
            Type::Builtin { spelling } => match PrimaryType::from_spelling(spelling) {
                Some(PrimaryType::Auto) => TypeKind::Auto,
                Some(PrimaryType::DecltypeAuto) => TypeKind::DecltypeAuto,
                _ => TypeKind::Builtin(self.names.intern(spelling.trim())),
            },
            Type::Named { name, arguments } => {
                let name = self.names.intern(name);
                let arguments = arguments
                    .iter()
                    .map(|argument| self.intern_type(argument))
                    .collect();
                TypeKind::Named {
                    name,
                    arguments: self.intern_arguments(arguments),
                }
            }
            Type::TemplateParameter { name } => {
                TypeKind::TemplateParameter(self.names.intern(name))
            }
            Type::ElaboratedRecord { tag, of } => TypeKind::ElaboratedRecord {
                tag: *tag,
                of: self.intern_type(of),
            },
            Type::Pointer { to } => TypeKind::Pointer(self.intern_type(to)),
            Type::Reference { to, rvalue } => TypeKind::Reference {
                to: self.intern_type(to),
                rvalue: *rvalue,
            },
            Type::Array { of, extent } => TypeKind::Array {
                of: self.intern_type(of),
                extent: extent.map_or(UNKNOWN_EXTENT, |extent| extent as u64),
            },
            Type::Function {
                returns,
                parameters,
            } => {
                let returns = self.intern_type(returns);
                let parameters = parameters
                    .iter()
                    .map(|parameter| self.intern_type(parameter))
                    .collect();
                TypeKind::Function {
                    returns,
                    parameters: self.intern_arguments(parameters),
                }
            }
            Type::Pack { of } => TypeKind::Pack(self.intern_type(of)),
            Type::Qualified { of, qualifiers } => TypeKind::Qualified {
                of: self.intern_type(of),
                qualifiers: *qualifiers,
            },
        };
        self.intern(kind, Some(&spelling))
    }

    /// **Intern one argument sequence**, so two `std::vector<int>` nodes share the same argument list as well as the
    /// same name. An empty sequence is [`ArgsId::EMPTY`] and costs no arena slot.
    pub fn intern_arguments(&mut self, arguments: Vec<TypeId>) -> ArgsId {
        if arguments.is_empty() {
            return ArgsId::EMPTY;
        }
        let arguments: Box<[TypeId]> = arguments.into_boxed_slice();
        if let Some(id) = self.argument_ids.get(&arguments) {
            return *id;
        }
        let id = ArgsId::from_index(self.arguments.len());
        self.arguments.push(arguments.clone());
        self.argument_ids.insert(arguments, id);
        id
    }

    pub fn arguments(&self, id: ArgsId) -> &[TypeId] {
        id.index()
            .and_then(|at| self.arguments.get(at))
            .map_or(&[], |arguments| arguments)
    }

    /// **The entry point for a spelling that came from outside the syntax** — a cache record, a CLI argument, a
    /// test. Parsing remains one call, at this boundary; consumers below use [`TypeId`]. The spelling itself is kept
    /// as the node's display value, so a caller that recorded `const char *` is shown those characters.
    pub fn intern_spelling(&mut self, spelling: &str) -> TypeId {
        let parsed = crate::sema::types::parse_type_spelling(spelling);
        let parsed = crate::sema::types::without_placeholders_written_as_names(parsed);
        self.intern_type_written_as(&parsed, Some(spelling))
    }

    /// **Intern a type a declaration wrote**, with the declaration's own template parameter names marked as
    /// [`TypeKind::TemplateParameter`], and the written spelling kept for display.
    ///
    /// The spelling is the file's, so this is a construction-edge parse — the one place the fact builder hands a
    /// written type to the store. `parameters` is the fact's own template-parameter list: without it a member written
    /// `T&` would be stored as a class *named* `T`, and instantiating the class would never substitute it.
    pub fn intern_a_declared_type<N: AsRef<str>>(
        &mut self,
        spelling: &str,
        parameters: &[N],
    ) -> TypeId {
        let parsed = crate::sema::types::parse_type_spelling(spelling);
        let parsed = crate::sema::types::without_placeholders_written_as_names(parsed);
        let parsed = crate::sema::types::with_template_parameters(parsed, parameters);
        self.intern_type_written_as(&parsed, Some(spelling))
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
        self.spellings
            .get(id.index())
            .and_then(|spelling| *spelling)
            .and_then(|spelling| self.names.name(spelling))
    }

    /// **Build the computation-side type for one handle.** No mutation: a query can call this while other readers
    /// use the same store, and the result owns its names (or shares their long backing strings) and its children.
    pub fn materialize(&self, id: TypeId) -> Option<ComputedType> {
        let node = self.node(id)?;
        Some(match &node.kind {
            // **A stored builtin is the primary it spells.** The node keeps the file's spelling for `TypeRef::display`;
            // the computation layer works with the primary identity, and a spelling outside the language's primary set
            // (a compiler extension) has no primary to answer, so it stays a name.
            TypeKind::Builtin(name) => {
                let name = self.names.smol(*name)?;
                match PrimaryType::from_spelling(&name) {
                    Some(primary) => ComputedType::Primary(primary),
                    None => ComputedType::Named(name),
                }
            }
            TypeKind::Named { name, arguments } => {
                let name = self.names.smol(*name)?;
                let arguments = self
                    .arguments(*arguments)
                    .iter()
                    .filter_map(|argument| self.materialize(*argument))
                    .collect::<Vec<_>>();
                ComputedType::named(name, arguments)
            }
            TypeKind::TemplateParameter(name) => {
                ComputedType::TemplateParameter(self.names.smol(*name)?)
            }
            TypeKind::Auto => ComputedType::Primary(PrimaryType::Auto),
            TypeKind::DecltypeAuto => ComputedType::Primary(PrimaryType::DecltypeAuto),
            TypeKind::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
                tag: *tag,
                of: std::sync::Arc::new(self.materialize(*of)?),
            },
            TypeKind::Pointer(to) => {
                ComputedType::Pointer(std::sync::Arc::new(self.materialize(*to)?))
            }
            TypeKind::Reference { to, rvalue } => ComputedType::Reference {
                to: std::sync::Arc::new(self.materialize(*to)?),
                rvalue: *rvalue,
            },
            TypeKind::Array { of, extent } => ComputedType::Array {
                of: std::sync::Arc::new(self.materialize(*of)?),
                extent: (*extent != UNKNOWN_EXTENT).then_some(*extent),
            },
            TypeKind::Function {
                returns,
                parameters,
            } => ComputedType::Function(std::sync::Arc::new(FunctionType {
                returns: std::sync::Arc::new(self.materialize(*returns)?),
                parameters: self
                    .arguments(*parameters)
                    .iter()
                    .filter_map(|parameter| self.materialize(*parameter))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            })),
            TypeKind::Pack(of) => ComputedType::Pack(std::sync::Arc::new(self.materialize(*of)?)),
            TypeKind::Qualified { of, qualifiers } => {
                ComputedType::Qualified(std::sync::Arc::new(QualifiedType {
                    of: std::sync::Arc::new(self.materialize(*of)?),
                    is_const: qualifiers.is_const(),
                    is_volatile: qualifiers.is_volatile(),
                }))
            }
        })
    }

    /// **Collect every node reachable from `ids` into a self-contained table.** Children always have lower IDs than
    /// the nodes that name them, because interning is post-order, so a decoder can import entries in ascending ID
    /// order without a second topological sort.
    pub fn export(&self, ids: impl IntoIterator<Item = TypeId>) -> TypeTable {
        let mut seen = FxHashMap::<u32, ()>::default();
        let mut pending: Vec<TypeId> = ids.into_iter().collect();
        let mut entries: Vec<EncodedType> = Vec::new();
        while let Some(id) = pending.pop() {
            if id.is_none() || seen.insert(id.0, ()).is_some() {
                continue;
            }
            let Some(node) = self.node(id) else {
                continue;
            };
            let kind = match &node.kind {
                TypeKind::Builtin(name) => {
                    EncodedTypeKind::Builtin(self.names.name(*name).unwrap_or_default().to_string())
                }
                TypeKind::Named { name, arguments } => {
                    let arguments = self.arguments(*arguments).to_vec();
                    pending.extend(arguments.iter().copied());
                    EncodedTypeKind::Named {
                        name: self.names.name(*name).unwrap_or_default().to_string(),
                        arguments: arguments.iter().map(|id| id.0).collect(),
                    }
                }
                TypeKind::TemplateParameter(name) => EncodedTypeKind::TemplateParameter(
                    self.names.name(*name).unwrap_or_default().to_string(),
                ),
                TypeKind::Auto => EncodedTypeKind::Auto,
                TypeKind::DecltypeAuto => EncodedTypeKind::DecltypeAuto,
                TypeKind::ElaboratedRecord { tag, of } => {
                    pending.push(*of);
                    EncodedTypeKind::ElaboratedRecord {
                        tag: *tag,
                        of: of.0,
                    }
                }
                TypeKind::Pointer(to) => {
                    pending.push(*to);
                    EncodedTypeKind::Pointer(to.0)
                }
                TypeKind::Reference { to, rvalue } => {
                    pending.push(*to);
                    EncodedTypeKind::Reference {
                        to: to.0,
                        rvalue: *rvalue,
                    }
                }
                TypeKind::Array { of, extent } => {
                    pending.push(*of);
                    EncodedTypeKind::Array {
                        of: of.0,
                        extent: *extent,
                    }
                }
                TypeKind::Function {
                    returns,
                    parameters,
                } => {
                    let parameters = self.arguments(*parameters).to_vec();
                    pending.push(*returns);
                    pending.extend(parameters.iter().copied());
                    EncodedTypeKind::Function {
                        returns: returns.0,
                        parameters: parameters.iter().map(|id| id.0).collect(),
                    }
                }
                TypeKind::Pack(of) => {
                    pending.push(*of);
                    EncodedTypeKind::Pack(of.0)
                }
                TypeKind::Qualified { of, qualifiers } => {
                    pending.push(*of);
                    EncodedTypeKind::Qualified {
                        of: of.0,
                        is_const: qualifiers.is_const(),
                        is_volatile: qualifiers.is_volatile(),
                    }
                }
            };
            entries.push(EncodedType {
                id: id.0,
                spelling: self.spelling(id).map(str::to_string),
                kind,
            });
        }
        entries.sort_by_key(|entry| entry.id);
        TypeTable { entries }
    }

    /// **Import a summary's local table into this store**, returning the old-ID to store-ID map.
    ///
    /// Entries are sorted by their local ID; a child therefore always precedes the node that names it.
    pub fn import(&mut self, table: &TypeTable) -> FxHashMap<u32, TypeId> {
        use crate::sema::types::Qualifiers;
        let mut map = FxHashMap::<u32, TypeId>::default();
        for entry in &table.entries {
            let child = |map: &FxHashMap<u32, TypeId>, id: u32| {
                map.get(&id).copied().unwrap_or(TypeId::NONE)
            };
            let kind = match &entry.kind {
                EncodedTypeKind::Builtin(name) => TypeKind::Builtin(self.names.intern(name)),
                EncodedTypeKind::Named { name, arguments } => {
                    let arguments = arguments.iter().map(|id| child(&map, *id)).collect();
                    TypeKind::Named {
                        name: self.names.intern(name),
                        arguments: self.intern_arguments(arguments),
                    }
                }
                EncodedTypeKind::TemplateParameter(name) => {
                    TypeKind::TemplateParameter(self.names.intern(name))
                }
                EncodedTypeKind::Auto => TypeKind::Auto,
                EncodedTypeKind::DecltypeAuto => TypeKind::DecltypeAuto,
                EncodedTypeKind::ElaboratedRecord { tag, of } => TypeKind::ElaboratedRecord {
                    tag: *tag,
                    of: child(&map, *of),
                },
                EncodedTypeKind::Pointer(to) => TypeKind::Pointer(child(&map, *to)),
                EncodedTypeKind::Reference { to, rvalue } => TypeKind::Reference {
                    to: child(&map, *to),
                    rvalue: *rvalue,
                },
                EncodedTypeKind::Array { of, extent } => TypeKind::Array {
                    of: child(&map, *of),
                    extent: *extent,
                },
                EncodedTypeKind::Function {
                    returns,
                    parameters,
                } => {
                    let parameters = parameters.iter().map(|id| child(&map, *id)).collect();
                    TypeKind::Function {
                        returns: child(&map, *returns),
                        parameters: self.intern_arguments(parameters),
                    }
                }
                EncodedTypeKind::Pack(of) => TypeKind::Pack(child(&map, *of)),
                EncodedTypeKind::Qualified {
                    of,
                    is_const,
                    is_volatile,
                } => {
                    let mut qualifiers = Qualifiers::NONE;
                    if *is_const {
                        qualifiers = qualifiers.with(Qualifiers::CONST);
                    }
                    if *is_volatile {
                        qualifiers = qualifiers.with(Qualifiers::VOLATILE);
                    }
                    TypeKind::Qualified {
                        of: child(&map, *of),
                        qualifiers,
                    }
                }
            };
            let id = self.intern(kind, entry.spelling.as_deref());
            map.insert(entry.id, id);
        }
        map
    }

    /// **What the store costs**, in the same lower-bound style as [`crate::MemoryReport`]: live nodes, live names,
    /// argument-list payloads, and the maps' table entries. Spare capacity is not counted.
    pub fn accounting(&self) -> TypeAccounting {
        let argument_payload = self
            .arguments
            .iter()
            .map(|arguments| arguments.len() * size_of::<TypeId>())
            .sum::<usize>();
        TypeAccounting {
            types: self.nodes.len(),
            names: self.names.len(),
            argument_lists: self.arguments.len(),
            bytes: self.nodes.len() * size_of::<TypeNode>()
                + self.spellings.len() * size_of::<Option<NameId>>()
                + self.arguments.len() * size_of::<Box<[TypeId]>>()
                + argument_payload
                + self.argument_ids.len() * size_of::<(Box<[TypeId]>, ArgsId)>()
                + self.interned.len() * size_of::<(TypeKey, TypeId)>()
                + self
                    .names
                    .names
                    .iter()
                    .map(|name| name.len())
                    .sum::<usize>()
                + self.names.ids.len() * size_of::<(SmolStr, NameId)>(),
        }
    }
}

/// **One type as a summary writes it** — local IDs, names as strings, argument lists inline. The process-local
/// [`TypeStore`] is rebuilt from a table when the summary is loaded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeTable {
    pub entries: Vec<EncodedType>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedType {
    pub id: u32,
    pub spelling: Option<String>,
    pub kind: EncodedTypeKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EncodedTypeKind {
    Builtin(String),
    Named {
        name: String,
        arguments: Vec<u32>,
    },
    TemplateParameter(String),
    Auto,
    DecltypeAuto,
    ElaboratedRecord {
        tag: RecordTag,
        of: u32,
    },
    Pointer(u32),
    Reference {
        to: u32,
        rvalue: bool,
    },
    Array {
        of: u32,
        extent: u64,
    },
    Function {
        returns: u32,
        parameters: Vec<u32>,
    },
    Pack(u32),
    Qualified {
        of: u32,
        is_const: bool,
        is_volatile: bool,
    },
}

impl TypeTable {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The written spelling of a local table entry, when the encoder kept one.
    pub fn spelling_for(&self, id: u32) -> Option<&str> {
        self.entries
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.spelling.as_deref())
    }

    /// **A self-contained table for the nodes reachable from `ids`.** Children are pulled in, so a decoder importing
    /// the result can resolve every handle a fact holds; IDs keep their local values, because the importer builds its
    /// own map from them.
    ///
    /// Used when one parse's table is split across the files it read: a cooked reading travels and is cached per
    /// file, so each file's record carries only its own facts' types.
    pub fn export(&self, ids: impl IntoIterator<Item = TypeId>) -> TypeTable {
        let by_id: FxHashMap<u32, &EncodedType> =
            self.entries.iter().map(|entry| (entry.id, entry)).collect();
        let mut seen = FxHashMap::<u32, ()>::default();
        let mut pending: Vec<u32> = ids.into_iter().map(TypeId::raw).collect();
        let mut entries = Vec::new();
        while let Some(id) = pending.pop() {
            if id == TypeId::NONE.raw() || seen.insert(id, ()).is_some() {
                continue;
            }
            let Some(entry) = by_id.get(&id) else {
                continue;
            };
            match &entry.kind {
                EncodedTypeKind::Named { arguments, .. } => pending.extend(arguments.iter().copied()),
                EncodedTypeKind::Pointer(to)
                | EncodedTypeKind::Pack(to)
                | EncodedTypeKind::ElaboratedRecord { of: to, .. }
                | EncodedTypeKind::Qualified { of: to, .. }
                | EncodedTypeKind::Reference { to, .. }
                | EncodedTypeKind::Array { of: to, .. } => pending.push(*to),
                EncodedTypeKind::Function {
                    returns,
                    parameters,
                } => {
                    pending.push(*returns);
                    pending.extend(parameters.iter().copied());
                }
                EncodedTypeKind::Builtin(_)
                | EncodedTypeKind::TemplateParameter(_)
                | EncodedTypeKind::Auto
                | EncodedTypeKind::DecltypeAuto => {}
            }
            entries.push((*entry).clone());
        }
        entries.sort_by_key(|entry| entry.id);
        TypeTable { entries }
    }

    /// The encoded table's heap cost: entries, spelling strings, named and function argument vectors.
    pub fn heap_bytes(&self) -> usize {
        self.entries.len() * size_of::<EncodedType>()
            + self
                .entries
                .iter()
                .map(|entry| {
                    entry.spelling.as_ref().map_or(0, String::len)
                        + match &entry.kind {
                            EncodedTypeKind::Named { name, arguments } => {
                                name.len() + arguments.len() * size_of::<u32>()
                            }
                            EncodedTypeKind::Function { parameters, .. } => {
                                parameters.len() * size_of::<u32>()
                            }
                            EncodedTypeKind::Builtin(name)
                            | EncodedTypeKind::TemplateParameter(name) => name.len(),
                            _ => 0,
                        }
                })
                .sum::<usize>()
    }
}

/// The store's contribution to the session's memory report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TypeAccounting {
    pub types: usize,
    pub names: usize,
    pub argument_lists: usize,
    pub bytes: usize,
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
            // **C's tag is transparent to a class question** — `struct point` names the record `point`.
            TypeKind::ElaboratedRecord { of, .. } => self.store.type_ref(*of)?.class_name(),
            _ => None,
        }
    }

    /// The template arguments written on the type, looking through a reference or a qualifier.
    pub fn arguments(self) -> &'a [TypeId] {
        match self.kind() {
            TypeKind::Named { arguments, .. } => self.store.arguments(*arguments),
            TypeKind::Reference { to, .. }
            | TypeKind::Qualified { of: to, .. }
            | TypeKind::ElaboratedRecord { of: to, .. } => {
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
                let arguments = self.store.arguments(*arguments);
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
            // **The tag is written back** for a node that has no source spelling of its own; one that has a spelling
            // is displayed from it, so the file's own characters win.
            TypeKind::ElaboratedRecord { tag, of } => self.store.type_ref(*of).map_or_else(
                || format!("{} <unknown>", tag.word()),
                |inner| format!("{} {}", tag.word(), inner.render()),
            ),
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
                |inner| match *extent {
                    UNKNOWN_EXTENT => format!("{}[]", inner.render()),
                    extent => format!("{}[{extent}]", inner.render()),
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
                let parameters = self.store.arguments(*parameters);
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
    use crate::sema::types::{Qualifiers, RecordTag, Type};
    use std::mem::size_of;
    use std::sync::Arc;

    /// **The storage shape stays small.** `Named` is the variant that used to push `TypeKind` to 32 bytes; its
    /// argument list lives in the store's arena, so the enum is one tag plus eight payload bytes.
    #[test]
    fn a_stored_type_materializes_without_touching_the_store() {
        let mut store = TypeStore::new();
        let stored = store.intern_spelling("std::vector<const Widget*>");
        let before = store.len();
        let computed = store.materialize(stored).expect("materialized");
        assert_eq!(computed.to_string(), "std::vector<const Widget*>");
        assert_eq!(computed.class_name(), Some("std::vector"));
        assert_eq!(store.len(), before, "materializing interned nothing");
    }

    #[test]
    fn a_type_table_exports_the_nodes_one_fact_needs() {
        // The unit read parses every file as one program and then splits the facts per file; each file's record has
        // to carry the nodes its own handles reach, children included, and nothing else.
        let mut store = TypeStore::new();
        let int = store.intern_spelling("int");
        let vector = store.intern_spelling("std::vector<int>");
        let full = store.export([vector]);
        assert_eq!(full.entries.len(), 2, "the node and its argument");

        let subset = full.export([vector]);
        assert_eq!(
            subset.entries.len(),
            2,
            "a subset by a parent still brings its children"
        );
        let only_the_argument = full.export([int]);
        assert_eq!(only_the_argument.entries.len(), 1);
        assert_eq!(only_the_argument.entries[0].id, int.raw());
    }

    #[test]
    fn a_declared_template_parameter_is_stored_as_one() {
        // A fact's type is written by a declaration that also lists its template parameters; without that list a
        // member's `const T&` is a class called `T` and instantiating the class would never substitute it.
        let mut store = TypeStore::new();
        let written = store.intern_a_declared_type("const T&", &[SmolStr::new("T")]);
        let computed = store.materialize(written).expect("materialized");
        assert_eq!(computed.to_string(), "const T&");
        let substituted = computed.substituted(&[(
            SmolStr::new("T"),
            ComputedType::Primary(PrimaryType::Int),
        )]);
        assert_eq!(substituted.to_string(), "const int&");
    }

    #[test]
    fn a_type_table_round_trips_every_node_a_fact_needs() {
        let mut store = TypeStore::new();
        let written = store.intern_spelling("std::vector<const Widget*>");
        let table = store.export([written]);
        assert!(!table.is_empty());

        let mut loaded = TypeStore::new();
        let mapping = loaded.import(&table);
        let restored = mapping[&written.0];
        assert_eq!(
            loaded.type_ref(restored).unwrap().display(),
            "std::vector<const Widget*>"
        );
        assert_eq!(
            loaded.type_ref(restored).unwrap().class_name(),
            Some("std::vector")
        );
    }

    /// **C's record tag crosses the store and the record that carries it.** The tag is written on the declaration, so
    /// a fact's handle has to materialize it back — a `ComputedType` for the queries and a `Type` for the conversion
    /// question — and the table a summary exports has to bring it along. Dropping it at either boundary is what would
    /// turn `struct point *` into a name a `typedef` could also spell.
    #[test]
    fn a_c_record_tag_survives_the_store_and_the_table() {
        let mut store = TypeStore::new();
        let written = store.intern_spelling("struct point *");
        let computed = store.materialize(written).expect("materialized");
        assert_eq!(computed.to_string(), "struct point*");
        let parser = computed.to_sema_type();
        assert!(
            matches!(
                parser,
                Type::Pointer { ref to }
                    if matches!(
                        **to,
                        Type::ElaboratedRecord {
                            tag: RecordTag::Struct,
                            ..
                        }
                    )
            ),
            "the tag survives materialization: {parser:?}"
        );

        let value = store.intern_spelling("union value");
        assert_eq!(
            store.materialize(value).expect("materialized").to_string(),
            "union value",
            "a union writes its own keyword"
        );

        // **The table a summary writes is the same shape.** Export, import into a fresh store, and read it back:
        // both records must answer their tag from the imported nodes.
        let table = store.export([written, value]);
        let mut loaded = TypeStore::new();
        let mapping = loaded.import(&table);
        assert_eq!(
            loaded
                .materialize(mapping[&written.raw()])
                .expect("restored")
                .to_string(),
            "struct point*"
        );
        assert_eq!(
            loaded
                .materialize(mapping[&value.raw()])
                .expect("restored")
                .to_string(),
            "union value"
        );
    }

    #[test]
    fn a_type_kind_is_sixteen_bytes() {
        assert_eq!(size_of::<TypeKind>(), 16);
        assert_eq!(size_of::<TypeNode>(), 16);
    }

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

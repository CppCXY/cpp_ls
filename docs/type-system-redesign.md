# Type system and Fact storage redesign

Status: design, branch `refactor-type`.

This document is the contract for the refactor. It records the current problem, the target representation, the
serialization boundary, and the order in which the code moves. It deliberately separates **the type store** (Phase 1)
from **changing `DeclFact`** (Phase 2+): the type engine is useful before any stored fact changes shape, and a
500-call-site refactor must not start with a broken build.

## 1. What is wrong today

`sema::types::Type` is already a discriminated union:

```rust
enum Type {
    Builtin { spelling },
    Named { name, arguments },
    TemplateParameter { name },
    Pointer { to },
    Reference { to, rvalue },
    Array { of, extent },
    Function { returns, parameters },
    Pack { of },
    Qualified { of, qualifiers },
}
```

The index throws that shape away at the persistence boundary:

```rust
DeclFact {
    type_of: Option<SmolStr>,
    returns: Option<SmolStr>,
    // ...
}

DeclDetail {
    parameters: Vec<String>,
    parameter_defaults: Vec<String>,
    parameter_list: Option<SmolStr>,
    // ...
}
```

Consequences:

* every declaration pays for a type spelling, even when thousands of declarations share one type;
* every consumer parses the same spelling again (`parse_type_spelling` is spread across queries, checks, hover,
  completion and inlay);
* type equality is string equality, so two spellings of one structural type are not shared;
* `DeclFact` is 160 bytes and `DeclDetail` is 264 bytes; the detail box and its strings are paid per fact;
* `SmolStr`'s inline capacity is good for identifiers but wrong for `std::vector<...>` spellings.

Measured shape before this design: 486,783 declarations over 1,761 files, `DeclFact` 424 bytes before the detail box
and 160 bytes after it; `DeclDetail` is 264 bytes when present. The summary is the dominant memory consumer.

## 2. Goals and non-goals

Goals:

1. One canonical, immutable type graph per index generation.
2. A type is parsed **once**, when the file is read; queries use handles.
3. Repeated types share storage; repeated names share storage.
4. Type identity is structural (plus source spelling for display), not string comparison.
5. `DeclFact` and `DeclDetail` become compact and cache-friendly.
6. Summaries remain self-contained on disk; type handles are not persisted as process addresses or global IDs.
7. The migration is incremental and each phase keeps the workspace green.

Non-goals for the first pass:

* alias resolution inside the type store (that remains an index query);
* full C++ template instantiation (substitution remains a query over the store);
* replacing expression storage (`requires`-clauses, default argument expressions) with a full expression IR;
* changing the parser's `Type` grammar in the same commit.

## 3. Core representation

The new module is `crates/cpp_code_analysis/src/index/types/`.

```rust
pub struct TypeId(u32);
pub struct NameId(u32);

pub struct TypeStore {
    nodes: Vec<TypeNode>,
    interned: HashMap<TypeKey, TypeId>,
    names: NameInterner,
}

pub struct TypeNode {
    pub kind: TypeKind,
    /// The spelling the source used, when one exists.
    pub spelling: Option<NameId>,
}

pub struct ArgsId(u32);

pub enum TypeKind {
    Builtin(NameId),
    Named { name: NameId, arguments: ArgsId },
    TemplateParameter(NameId),
    Auto,
    DecltypeAuto,
    Pointer(TypeId),
    Reference { to: TypeId, rvalue: bool },
    Array { of: TypeId, extent: u64 },       // UNKNOWN_EXTENT is the `int[]` sentinel
    Function { returns: TypeId, parameters: ArgsId },
    Pack(TypeId),
    Qualified { of: TypeId, qualifiers: Qualifiers },
}
```

Design rules:

* **`TypeId` is 4 bytes**, not an `Arc` pointer. A fact pays 8 bytes for two optional handles.
* **`ArgsId` and an argument arena** for children: a `Box<[TypeId]>` is sixteen bytes before the enum tag, which
  made `TypeKind` 32 bytes because of `Named` alone. The arena keeps the enum at **16 bytes**; the same argument
  sequence is interned once and shared by every type that names it.
* **Spelling lives in a parallel table**, not on `TypeNode`, for the same reason: `TypeNode` stays 16 bytes.
* **`NameInterner` uses `SmolStr` and `rustc_hash::FxHashMap`**: most names fit inline, and the map is an internal
  cache rather than a DoS-facing table.
* **`NameInterner` owns the strings.** `TypeStore` hands out `NameId`; facts eventually store name IDs too.
* **Append-only.** Nodes are never mutated. A file edit creates a new summary and a new generation; old handles
  either die with the generation or are dropped with the index.
* **Hash-consed.** Interning key is `(TypeKind, Option<NameId>)`; the same structure and spelling produce one ID.
* **Spelling is part of identity.** `std::size_t` and `unsigned long long` may be structurally equivalent, but the
  source spelling is what a hover must display. Alias resolution is a separate query, not a rewrite at intern time.
* **No AST inside facts.** A `DeclFact` stores handles; `TypeRef` is the read API, borrowing the store.

## 4. The read API

Consumers should not pattern-match `TypeKind` and walk the store themselves.

```rust
pub struct TypeRef<'a> {
    store: &'a TypeStore,
    id: TypeId,
}

impl TypeRef<'_> {
    pub fn kind(&self) -> &TypeKind;
    pub fn display(&self) -> String;
    pub fn class_name(&self) -> Option<&str>;
    pub fn arguments(&self) -> &[TypeId];
    pub fn pointee(&self) -> Option<TypeRef<'_>>;
    pub fn is_const(&self) -> bool;
    pub fn substituted(&self, parameters: &[NameId], arguments: &[TypeId]) -> TypeRef<'_>;
}
```

`TypeRef` keeps the store and handle together. A caller cannot accidentally use an ID from another store, and a
function that needs to return a derived type does so through `TypeStore::intern_*`, not by allocating an AST.

`SemanticModel` will hold `&TypeStore` alongside its existing resolver and `TypeMemo`; the model remains the
request-scoped owner of derived-answer caches. The store itself is owned by `ProjectIndex`, because it survives
individual requests and must be shareable across reader threads.

## 5. Fact storage

### 5.1 Phase 2 shape

```rust
pub struct DeclFact {
    pub name: NameId,
    pub scope: Option<NameId>,
    pub kind: DeclKind,
    pub flags: FactFlags,
    pub type_of: Option<TypeId>,
    pub returns: Option<TypeId>,
    pub range: SourceRange,
    pub name_range: SourceRange,
    pub detail: Option<DetailId>,
}
```

`FactFlags` packs:

```text
enumerator        local             exported          definition
split_by_a_directive                clean             guard
access
```

`DeclKind` and `Access` are `#[repr(u8)]`; booleans do not each occupy a byte after alignment.

Target: 48–56 bytes for the common fact, down from 160.

### 5.2 Detail as a side table

`Option<Box<DeclDetail>>` is eight bytes **plus one allocation per fact with detail**, and puts the detail far from
the fact. `FileSummary` gets a parallel detail store:

```rust
pub struct FileSummary {
    pub facts: Vec<DeclFact>,
    pub details: Vec<Option<Box<DeclDetail>>>,
    // ...
}
```

A fact holds a `DetailId` (or no detail). Ordinary variables, enumerators and fields pay four bytes, not a pointer
and not a 264-byte record. Detail records stay contiguous for the declarations that need them.

### 5.3 Structured parameter lists

`DeclDetail.parameter_list` is a string today because the declaration is often in another file and the consumer
needs names and types. Store the structure instead:

```rust
pub struct Parameter {
    pub name: Option<NameId>,
    pub type_id: TypeId,
    pub default: Option<ExpressionId>,
}

pub struct DeclDetail {
    pub parameters: Box<[Parameter]>,
    pub parameter_types: Box<[TypeId]>,
    pub bases: Box<[BaseSpec]>,
    pub pattern: Option<TypeId>,
    pub requires_clause: Option<ExpressionId>,
    // ...
}
```

Rendering a signature becomes a walk over `Parameter` and `TypeRef::display`. A `parameter_list` spelling can be
kept only as a display fallback for a construct whose structure is incomplete; it is no longer the primary storage.

## 6. Serialization

`TypeId` is a process-local handle and must never be written to disk directly. Each `FileSummary` carries a local
type table:

```rust
pub struct FileSummary {
    pub types: TypeTable,       // local IDs -> encoded nodes
    pub facts: Vec<DeclFact>,   // local TypeId values
    // ...
}
```

Write path:

1. syntax -> `Type` -> `TypeStore` (in memory);
2. build a compact `TypeTable` for the summary and assign local IDs;
3. write facts with local `TypeId` values;
4. write the table before the facts.

Read path:

1. decode `TypeTable`;
2. import each node into the global `TypeStore` (deduplicating);
3. rewrite the summary's facts to global IDs;
4. insert the summary.

This gives self-contained cache entries and cross-file deduplication after load. It also means type IDs never have
to be stable across process restarts, which is the property a global interner cannot honestly offer. Bump
`FORMAT_VERSION` and `CODEC_VERSION`; old entries are unreachable rather than decoded into a different type model.

## 7. Migration phases

### Phase 1 — type store only (no fact changes)

* implement `TypeId`, `TypeKind`, `TypeNode`, `TypeStore`, `NameInterner`, `TypeRef`;
* conversion from `sema::types::Type`;
* `display`, `class_name`, `arguments`, `pointee`, `is_const`;
* tests for interning, spelling preservation, structural equality and ID stability;
* no `DeclFact` edits and no query migrations.

### Phase 2 — additive facts

* add `type_of_id` / `returns_id` beside the existing fields;
* add `FileSummary.types` and the codec table;
* populate both representations;
* add `MemoryReport` counters: type nodes, intern hits, bytes saved, facts with types;
* keep every existing consumer working from the old fields.

### Phase 3 — migrate hot consumers

In order:

1. `type_of` / `type_at`;
2. `members_of` / `class_name` / argument substitution;
3. alias resolution;
4. completion;
5. hover and inlay;
6. diagnostics and checks.

Each step deletes one class of `parse_type_spelling` calls. The type store becomes the only input; string parsing
remains only at external boundaries (CLI spellings, tests, malformed cache migration).

### Phase 4 — remove the old storage

* `DeclFact.type_of` / `returns` become `Option<TypeId>`;
* `DeclDetail.parameter_list` becomes structured `Parameter` values;
* pack flags, add the detail side table;
* update the codec and bump versions;
* remove the compatibility accessors;
* run the memory probe and the full test suite.

## 8. Risks and decisions

* **Alias identity.** The store interns the spelling and the structure; it does not resolve aliases. `using Int =
  int;` creates an alias declaration, and a consumer that needs the target asks the index. This keeps the type store
  a pure cache and avoids cycles during indexing.
* **Generation lifetime.** The store is append-only per index generation. A file edit drops the summaries that
  depended on it and creates new nodes; facts from dropped summaries must not keep old IDs alive. The index
  generation is the boundary, not a reference count per node.
* **Thread safety.** `TypeStore` is immutable after a drain / behind the same lock as the index. `TypeId` is a
  plain integer and can cross reader threads; `TypeRef` borrows the store and cannot outlive a request.
* **Name interning.** Names are far more repetitive than types (`_Tp`, `size`, `std`). They use the same
  append-only interner, but IDs are not persisted globally; the summary name table is local.
* **Cache duplication.** A long type is written once per summary's type table, not once per fact. Cross-file
  duplication is resolved when the summary is imported.
* **No big-bang.** The old string fields remain until every consumer has an ID path. The codec version is the
  switch that prevents a half-migrated cache from being read.

## 9. First implementation slice

Phase 1 lands only `index::types`:

```text
TypeId / NameId
TypeKind / TypeNode
TypeStore / NameInterner / TypeKey
TypeRef
Type -> TypeStore conversion
display / class_name / arguments / pointee / is_const
unit tests
```

`DeclFact`, `DeclDetail`, the codec and every query remain untouched in that slice. The next slice starts by
measuring interning on a real standard-library closure before adding a single field to a fact.

## 10. Storage and computation are two different jobs

The two layers are deliberate, and they are not two semantic models:

```text
index::types::TypeKind / TypeId      storage: 16-byte nodes, append-only, writer-only
index::types::ComputedType            computation: <=32 bytes, owned by a request/model
sema::types::Type                     parser bridge: the syntax-facing construction format
```

`TypeId` is assigned only while indexing. A query must never call `intern*`: the store is read-only for readers, which
is what keeps hover, completion and inlay on different threads from serializing on a write lock.

A query materializes what it needs:

```rust
let computed: ComputedType = index.types().materialize(fact.type_of_id())?;
```

`ComputedType`:

* is at most 32 bytes (`size_of` is asserted);
* copies names from the store as `SmolStr` — short names inline, long names share the store's `Arc<str>`;
* shares children through `Arc`, so substitution and member walks are pointer copies;
* owns no borrow of the index and writes nothing;
* is cached by the request's `SemanticModel`, not by the global index.

`Named`, `Function` and `Qualified` are boxed inside `ComputedType` so the enum stays in the budget. `sema::types::Type`
is the parser bridge; Phase 3 makes `ComputedType` the query-facing type and reduces `sema::types::Type` to
construction/conversion (or removes it).

## 11. Progress

**Phase 1 — done.** `index::types` has the store, handles, interning, spelling-preserving `TypeRef` and tests.
No consumer changed.

**Phase 2a — done.** `ProjectIndex` owns a `TypeStore`; `DeclFact` carries `type_of_id` / `returns_id`
(with `TypeId::NONE` as the transition sentinel), and `ProjectIndex::insert_at` interns every non-empty spelling once.
`TypeKind` and `TypeNode` are 16 bytes.

**Phase 2b — done.** `FileSummary` carries a local `TypeTable`; `summary_codec` writes and reads it with
`CODEC_VERSION` 43. Fact IDs are written; when a fact has a handle its per-fact spelling is omitted and the decoder
restores it from the table. `ProjectIndex::insert_at` imports the table and rewrites the IDs to store handles. The
round trip is covered by
`a_cached_summary_remaps_its_type_ids_on_insert`. `TypeStore::materialize` builds `ComputedType` without mutation;
`ComputedType` is asserted to be <= 32 bytes. The memory report has `types`, `type_names`, `type_argument_lists` and
`type_store_bytes`.

**Phase 3 — started.**

* `ProjectIndex::computed_type_of` is the first read-side bridge from a fact handle to `ComputedType`; the
  namespace-alias member query uses it before the transition string.
* `SemanticModel` owns a request-scoped `computed` cache, keyed by `TypeId`; `materialize` is called at most once per
  handle per request, and the cache is dropped with the model.
* `ComputedType` is asserted to be <= 32 bytes and materialization is asserted not to change `TypeStore::len()`.
* `the_type_of_a_fact` centralizes the fact-to-parser bridge: an indexed fact converts its handle, a binding-built fact
  falls back to the spelling parser. The member `element_type` and two type-inference paths use it.
* `DeclDetail`'s `bases`, `parameters`, `constraints` and `parameter_defaults` are `Vec<SmolStr>`; the substitution
  APIs (`substituted_spelling`, `TypeSubstitutions`, deduction) are generic over `AsRef<str>`, so the storage type
  reaches them without a heap `String` copy.
* `DeclFact.type_of` / `returns` are now `Option<Arc<str>>` rather than `Option<SmolStr>`: the fact is sixteen
  bytes smaller and a clone shares the string instead of copying it. `serde`'s `rc` feature keeps the existing JSON
  shape. A size test pins the transition fact under 176 bytes.
* `DeclDetail` now carries `parameter_type_ids`: `insert_at` parses the parameter list once, interns each type and
  includes those handles in the summary's `TypeTable`; the codec writes and reads them, and insertion remaps them.
  The string `parameter_list` remains for display and as the transition fallback. Template-argument hints now materialize
  `parameter_type_ids` from the store instead of parsing the list.

Still to do:

* migrate the bulk of `class_name` / `members_of` / `type_at` to `ComputedType` and delete their
  `parse_type_spelling` calls;
* remove the fact strings and shrink `DeclFact` to the target shape;
* add the summary type-table size to `summary_bytes` and its display;
* remove `sema::types::Type` as a public query type.

The two ID fields add eight bytes to a fact until Phase 4 removes the strings; that is a deliberate temporary cost,
not the target shape.

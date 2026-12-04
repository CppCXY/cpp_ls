# Type, fact, and member identity redesign

**This document replaces the earlier type-system redesign in this file.** The earlier plan kept
string spellings in facts and gradually moved readers to `ComputedType`; that perpetuated the
`TypeId -> string -> parse` round trip and left `ProjectMember` owning a large `DeclFact`. This plan
starts from identity and ownership instead.

## 1. The three layers

### 1.1 Storage layer

The storage layer owns immutable data and small handles into it:

```text
FileId        a run-local VFS file identity
PathId        a persistable path identity (only for on-disk records)
DeclFactId    an identity for one immutable DeclFact in one fact arena
TypeId        an identity for one type in one TypeStore
ParamsId      an identity for one parameter list in one ParamsStore
SyntaxId      a CST node identity, valid with the tree it came from
```

Rules:

- A handle is valid only with the arena/store that issued it.
- A `TypeId` is never useful on its own. It must be resolved through its owning `TypeStore`.
- A `DeclFactId` is never useful on its own. It must be resolved through its owning fact arena.
- No second/local `TypeStore` is created for a computed result. A local store would make
  `TypeId(3)` alias the global `TypeId(3)`.
- Persisted records never store run-local `FileId`/`DeclFactId`/`TypeId` as if they were stable
  across runs. They store their own relative keys and are rebound on load.

### 1.2 Computing layer

The computing layer works on materialized values:

```text
ComputedType      an owned, structured type; names are cooked, children are shared
ResolvedMember    a member row whose types are computed, not spelled
```

`ComputedType` is produced from storage exactly once per request:

```text
TypeId + TypeStore -> ComputedType
```

It is then passed through inference, overload ranking, conversion checks, member lookup, alias
substitution, and so on. There is **no** `TypeId -> spelling -> parse` step in this layer.

### 1.3 Display layer

Only the final presentation boundary turns a type into text:

```rust
computed.to_string()
```

Hover, completion labels, signature help, and diagnostics messages are display consumers. They may
keep a `String`; they may not feed it back into type resolution.

## 2. Identity of facts

### 2.1 `DeclFactId`

`DeclFact` remains immutable. Its identity is the pair:

```rust
struct FactRef {
    file: FileId,
    fact: DeclFactId,
}
```

- `DeclFactId` is local to a fact arena.
- The owning arena is the file's fact arena, reachable from `ProjectIndex`.
- `ProjectIndex::fact(FactRef) -> &DeclFact` is the only resolver.
- A fact arena is append-only for the lifetime of the index entry. A re-read replaces the whole
  file entry, so old `FactRef`s never observe a mixture of old and new facts.

A row built from a view the index has not read yet — a buffer between the client's edit and the pump's
re-read — has no file arena to point into. The index mints an entry for it in its view-fact table
(`ProjectIndex::intern_a_view_fact`), so the row still names a real `FactRef`: the rule is the same one,
"constructors mint references through the index, never guess ids", applied to a fact that exists only in that
view.

`FileId` is minted by the session's VFS. The index does not mint comparable IDs on its own.

### 2.2 Persisted facts

The cache is keyed by path/content, because `FileId` and `DeclFactId` are run-local. A persisted
summary stores its facts in file order. On load:

1. the path is interned into the session's VFS (`FileId`);
2. the decoded facts form a fresh fact arena;
3. local indices are rebound to `DeclFactId`s in that arena.

If a stable on-disk path identity is wanted later, it is a `PathId` table in the cache, never the
run-local `FileId`.

## 3. `DeclFact`

`DeclFact` stores only identities and structural syntax handles:

```rust
struct DeclFact {
    name: SmolStr,
    kind: DeclKind,
    scope: Option<SmolStr>,
    type_of: DeclaredType,
    returns: DeclaredType,
    parameters: ParamsId,
    variadic_parameters: bool,
    template_parameters: Box<[SmolStr]>,
    parameter_defaults: Box<[SmolStr]>,
    requires_clause: Option<SyntaxId>,
    default_argument: Option<SyntaxId>,
    range: SourceRange,
    name_range: SourceRange,
    ...
}
```

The two type fields are one enum, because a fact holds either kind of answer:

```rust
enum DeclaredType {
    None,
    Stored(TypeId),              // valid only in the one global TypeStore
    Computed(Arc<ComputedType>), // a query-synthesized value; NO TypeId exists
}
```

There is no `type_of: Option<Arc<str>>` and no `returns: Option<Arc<str>>`. There is also **no second
`TypeStore` and no arena tag**: `Stored` is always a handle into the one global store, and `Computed` is a
value for which no `TypeId` is invented — an ID from a second store would silently alias the global one.

A type that is needed for display is materialized:

```rust
index.computed_type_of(fact)   // -> Option<ComputedType>
```

A fact with no written type has `DeclaredType::None`. A fact built from a temporary/view arena or synthesized
by a query carries `DeclaredType::Computed` — the value the query already has — rather than a handle into a
store that does not travel with it; it never gets a local store.

## 4. `ProjectMember`

`ProjectMember` is a small row:

```rust
struct ProjectMember {
    /// Which immutable declaration this row names.
    fact: FactRef,

    /// This instantiation's substitutions. Empty for a non-template member.
    substitution: Option<Arc<MemberSubstitution>>,

    /// The class whose own declaration filed this row.
    declared_in: DeclFactId,     // or a qualified-name id, see below

    depth: usize,
    ambiguous: bool,
}
```

It does **not** store:

```text
PathBuf
DeclFact by value
substituted DeclFact copies
type/return strings
```

`declared_in` is a fact reference as well, not a path or a copied fact. The qualified spelling is
produced only at display.

### 4.1 Reading a member

The row is resolved through the index and the model:

```rust
impl SemanticModel<'_> {
    fn member_type(&self, member: &ProjectMember) -> Option<ComputedType>;
    fn member_returns(&self, member: &ProjectMember) -> Option<ComputedType>;
    fn member_parameters(&self, member: &ProjectMember) -> Option<&ParamsStore>;
}
```

The base type is materialized from the fact arena's `TypeStore`, then the member substitution is
applied structurally:

```rust
base.substituted(&substitution.bindings)
```

No spelling is parsed.

### 4.2 Substitution

```rust
struct MemberSubstitution {
    bindings: Vec<(SmolStr, ComputedType)>,
    /// One written instantiation per substitution applied to the row, oldest first. A `DeclFact` still carries its
    /// parameter list and type spellings as text until the type lowering lands, so the display edge applies this
    /// pairing to those spellings instead of rewriting the fact.
    stages: Vec<MemberSubstitutionStage>,
}
```

- A substitution belongs to one row, not to a whole `MemberList`.
- `MemberList` merging/`extend` preserves each row's substitution.
- Composition of two substitutions is a new `MemberSubstitution`; facts are never rewritten. The composed
  `bindings` take the newest meaning for a name both mention, and the stages stay in the order the rewrites ran —
  the older instantiation first.
- `MemberSubstitution` lives in the request (`SemanticModel` cache) or in a `Arc` owned by the row.
  It never enters a summary or the cache.

`ProjectMember` rows can be merged from different bases with different substitutions; this is why
the substitution cannot be a field on `MemberList`.

### 4.3 Caching

`SemanticModel` owns the per-request caches:

```text
computed_types: BTreeMap<(FileId, TypeId), ComputedType>
member_types:   HashMap<(FactRef, SubstitutionId?), ComputedType>
members:        HashMap<ComputedType, MemberList>
```

Keys use `FileId`/`TypeId` pairs so two files' local handles cannot collide. The index owns no
substituted member cache and no recomputation cache.

## 5. File and path identities

Runtime structures use `FileId`:

```text
ProjectMember.fact.file
ProjectDefinition.file
Candidate.file
ProjectIndex queries that return a location
```

Persistent records keep paths or a persisted `PathId`:

```text
FileSummary cache key
cooked-reading cache key
module/import records
```

`ProjectIndex` receives the path↔`FileId` mapping from the session/VFS at insertion time. It does
not create a parallel file-id namespace.

## 6. Parameters

`ParameterFact` is the single parameter representation:

```rust
struct ParameterFact {
    name: Option<SmolStr>,
    declaration: SyntaxId,
    default_value: Option<SyntaxId>,
    pack: bool,
    type_of: DeclaredType,
}
```

**The list-level `...` is not a parameter fact.** `void f(int, ...)` writes one `CppParam` and a `...` beside it,
`void f(...)` writes no parameter at all, and `T... rest` writes the marker *inside* the parameter — so the C-style
marker is the list's token (`CppParamList::is_variadic`) and the pack is `ParameterFact::pack`. The list-level answer
is stored on the declaration as `DeclFact::variadic_parameters`, read from the same `CppParamList` at construction,
rather than as a bit in `ParamsStore`: a fact does not always have a store that travels with it (a view fact's list is
in the index's synthetic arena, and `facts_with_their_types` clears the handle), and it must not depend on a handle to
represent `(...)`, whose parameter list is empty. A consumer that needs "accepts a variable number of arguments" ORs the
two facts; neither is derived from a spelling.

A parameter's type is the same [`DeclaredType`](#3-declfact) a fact's own types use: a summary's or a cooked
reading's parameter holds `Stored` (lowered from its own `CppParam` node at construction), and a parameter a query
synthesized from a view holds `Computed` — no `TypeId` is invented and no second store is minted.
`ProjectIndex::parameter_type` is the resolver both kinds share; it answers a `ComputedType`, and nothing below it
parses a parameter list.

`FileSummary.parameters: ParamsStore`; `DeclFact.parameters: ParamsId`.
`DeclDetail.parameter_facts` is deleted. The builder produces the `ParamsStore` and the fact builder
receives it; no build-time duplicate is retained.

The other two owners of a `ParamsId` follow the same rule. A cooked reading carries its own
`CookedFile.parameters: ParamsStore` beside its own `TypeTable`, imported at `insert_cooked`, because the
rendering's facts name handles in the rendering's table. A fact a query synthesized — a buffer's member
before the pump has read it, a generated member — has no summary and therefore no store; the index's
synthetic fact arena carries its `ParameterFact` list beside the fact, keyed by the `FactRef` it minted, and
that is a list rather than a second `ParamsStore` because there is no id space for it to collide with.
`ProjectIndex::parameter_facts_of`/`parameter_facts_at` are the only resolvers; between them they ask the
synthetic arena, the owning summary, and the cooked reading.

## 7. Constants and constraints

`constant.rs` evaluates a CST token sequence (`value_of_tokens`). A macro body, which is not a CST
node in this crate, is lexed at the boundary; it is never parsed as a declaration.

`constraint.rs` reads:

- a `RequiresClause` through `CppRequiresClause` token accessors;
- `enable_if`/`enable_if_t` through `CppNameExpr` + `CppTemplateArgList`;
- the condition expression through typed CST nodes.

Text splitting and trait-string parsers are deleted. A condition that cannot be decided from the
typed tree returns `None`; it is not re-parsed from a spelling.

## 8. Forbidden patterns

The following are review blockers:

```text
CppParser::parse(fragment, ParserConfig::default())
fact.type_of as a string used by computation
fact.returns as a string used by computation
PathBuf in ProjectMember/ProjectDefinition/Candidate
a second TypeStore for a computed/substituted type
mutating a DeclFact owned by a summary or cached member list
list-level substitution applying to members from different bases
```

## 9. Migration phases

### Phase 1: identity plumbing

- Add `FactRef`/`DeclFactId` and the per-file fact arena.
- Add the session VFS path↔`FileId` mapping used by `ProjectIndex`.
- Change `ProjectMember`, `ProjectDefinition`, `Candidate` to store `FactRef`/`FileId`, not
  `PathBuf`/`DeclFact`.
- Keep display adapters until consumers are migrated.

### Phase 2: member views

- `ProjectMember` stores `FactRef + substitution + declared_in + depth + ambiguous`.
- Remove all `member.fact` field access. Members are read through `SemanticModel`.
- `substituted_members` attaches `MemberSubstitution`; it does not clone or rewrite `DeclFact`.
- `SemanticModel` caches materialized `ComputedType`s by `(FileId, TypeId)`.

### Phase 3: types

- Delete `DeclFact.type_of`/`returns` strings and the codec's spelling fields.
- All computation consumers use `ComputedType`; display converts at the edge.
- `ProjectIndex::type_spelling_of` is removed from computation and kept only if a display caller
  genuinely has no model.

### Phase 4: parameters and remaining text

- Delete `DeclDetail.parameter_facts` and the codec fields that exist only for it.
- Delete the remaining `constant`/`constraint` string boundaries.
- Add a guard test that no fragment parser or type-string round trip remains.

## 10. Acceptance

```text
cargo test --workspace
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

plus static guards:

```text
no ParserConfig::default() parse outside whole-file entry points
no `DeclFact.type_of` / `DeclFact.returns` strings
no `PathBuf` in ProjectMember/ProjectDefinition/Candidate
no second TypeStore
```

Each phase boundary must be green. Within a phase, intermediate commits may be red.

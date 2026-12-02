# Type system and Fact storage redesign

Status: **redesign in progress**, branch `refactor-type`.

This document supersedes the earlier incremental version. That version treated `DeclFact`'s strings as a compatibility
transition and tried to keep every intermediate commit green. Both premises were wrong:

* a type string kept "for the transition" becomes an API, and every workaround built on it survives longer than the
  type store;
* a rewrite that must stay green at every step is a rewrite of the workarounds rather than of the model.

The contract below is stricter. Facts contain **IDs**, not type text, parameter text, or default-argument text.
The CST is the only syntax reader. The parser is never called on a fragment with `ParserConfig::default()`.

## 1. What is actually wrong

The type store is not the main problem. The main problem is that the project has two sources of truth for syntax:

```text
real CST  ──► fact strings ──► parse the string again ──► another tree
```

The second tree is built from a fragment, with a default configuration, and then its offsets are mapped back to the
first tree's text. This is what the current code does in:

```text
sema::call_syntax::parameter_names_from_text
sema::call_syntax::parameters_in_a_written_list
sema::call_syntax::tidy_list_text
sema::constant::tokens_of
sema::constraint::*                 (top-level text splitting)
```

Concrete examples:

```rust
let text = format!("void __hint{parameter_list};");
let tree = CppParser::parse(&text, ParserConfig::default());
```

```rust
let tree = CppParser::parse(written, ParserConfig::default());
```

The default configuration is not the project's language. It loses:

* `CppLanguageLevel` (C++17/20/23, C vs C++);
* `ProjectLanguage` (CUDA, Ascend, Unreal conventions);
* `Dialect` and `dialect_was_named`;
* the lexer configuration;
* the macro facts and symbol table of the file;
* file boundaries and the parse generation.

Even when the same text happens to parse the same way, the work is wrong:

1. **It is a second parser.** The real CST already has the parameter nodes, declarations, default expressions and
   requires-clauses. The fragment parse reconstructs a lossy copy.
2. **It loses the AST.** `CppParam`, `CppInitializer`, `CppRequiresClause` and the typed expression nodes are gone;
   only strings and a generic syntax tree remain.
3. **It loses positions.** The stored parameter list is tidied text, not file text. The synthetic tree's offsets are
   into the tidied string; mapping them back to a source range through a hand-written byte map is fragile for
   comments, CRLF, multi-byte characters and nested parameter lists.
4. **It cannot represent a default argument.** A default is an expression, not a string:
   `= std::map<int, int>{1, 2}`, `= [] { return 1; }()`, `= sizeof(T) * 2`. Storing it as text forces a third parse
   and makes it impossible to type or evaluate without guessing.
5. **It cannot represent a requires-clause.** The constraint language is a syntax tree, and the current
   `top_level_split`/`contains("<")` logic is a text parser for a grammar that is already parsed.

The consequence is visible in the storage shape:

```rust
DeclFact {
    type_of: Option<Arc<str>>,
    returns: Option<Arc<str>>,
    // ...
}

DeclDetail {
    bases: Vec<SmolStr>,
    parameters: Vec<SmolStr>,
    parameter_defaults: Vec<SmolStr>,
    parameter_list: Option<SmolStr>,
    parameter_type_ids: Box<[TypeId]>,
    parameter_names: Box<[Option<SmolStr>]>,
    // ...
}
```

`parameter_names`, `parameter_type_ids` and a `parameter_list` string can coexist only because the real parameter
facts were never designed. Adding more fields to this shape is not migration; it is accumulating workarounds.

## 2. Invariants

These are non-negotiable. A change that violates one is rejected even if it makes a test pass.

1. **The parser parses whole files/translation units, not source fragments.** A synthetic `void __hint(...)` parse is
   forbidden outside parser tests. There is no `CppParser::parse` on a fact's type, parameter list, default argument
   or constraint text in production code.
2. **`ParserConfig` comes from the project.** A parse of a file uses the file's `LanguageConfig`, macros, symbols,
   dialect, family and lexer settings. `ParserConfig::default()` in a production path is a bug; tests may use it only
   for a self-contained source string.
3. **Facts store identities, not syntax text.**
   * types → `TypeId`;
   * names → `NameId`;
   * parameters → `ParamsId` (an arena) and `ParameterFact`;
   * expressions/defaults/constraints/declarations → `SyntaxId` (or a typed `AstPtr` while live);
   * source positions → `SourceRange`.
4. **A `SyntaxId` is resolved against a tree generation.** It is `(kind, TextRange, generation)` and is only valid
   for the file content it was made from. A cache entry whose content hash/generation differs is invalid; it is never
   repaired by reparsing a fragment.
5. **The type store is read-only during queries.** It is append-only while indexing. Query-time substitution creates
   `ComputedType`, never `intern`.
6. **Strings in the type/name stores are canonical spellings only.** A fact does not own a duplicate type spelling,
   parameter text or default text.
7. **No test-only compatibility API survives as production code.** If a field exists for an old cache, the codec
   version is bumped and the old entry is discarded.

## 3. The ID model

```text
NameId(u32)      interned spelling, 4 bytes
TypeId(u32)      TypeStore node, 4 bytes
ParamsId(u32)    parameter arena entry, 4 bytes
DetailId(u32)    DeclDetail side-table entry, 4 bytes
SyntaxId         CppSyntaxId: kind + TextRange, plus generation externally
```

`NONE = u32::MAX` for every optional handle. IDs are process-local within one index generation and are rebased when a
summary is imported. They are never persisted as global IDs.

### 3.1 TypeId

`TypeStore` keeps the compact graph already implemented:

```rust
TypeKind {
    Builtin(NameId),
    Named { name: NameId, arguments: ArgsId },
    TemplateParameter(NameId),
    Auto,
    DecltypeAuto,
    Pointer(TypeId),
    Reference { to: TypeId, rvalue: bool },
    Array { of: TypeId, extent: u64 },
    Function { returns: TypeId, parameters: ArgsId },
    Pack(TypeId),
    Qualified { of: TypeId, qualifiers: Qualifiers },
}
```

`TypeKind` is 16 bytes; `TypeNode` is 16 bytes; argument lists live in an `ArgsId` arena. The store is immutable
after the index drain. `ComputedType` (≤32 bytes, `SmolStr` names, `Arc` children) is the query-side materialization.

**Type construction must be from CST nodes, not from `parse_type_spelling`.** The parser's typed nodes
(`CppDeclSpecifierSeq`, `CppDeclarator`, `CppTypeId`, `CppPointerType`, `CppArrayType`, `CppTrailingReturnType`) can be
lowered directly into `TypeKind`. `parse_type_spelling` remains only at external boundaries: CLI input, tests, and a
malformed cache migration that is immediately re-read.

### 3.2 SyntaxId

Use the existing `CppSyntaxId`/`CppSyntaxNodePtr` machinery:

```rust
pub struct SyntaxId {
    kind: CppKind,
    range: TextRange,
    generation: u64,
}
```

* `CppSyntaxId::from_node` gives `(kind, range)`.
* `CppSyntaxId::to_node_from_root` resolves against the real tree.
* A typed `AstPtr` is the live form: `CppParam`, `CppInitializer`, `CppRequiresClause`, `CppExpr`.
* The cache stores only `SyntaxId` (kind + range); it never stores a red node or a `&CppSyntaxNode`.
* Resolution API:

```rust
pub trait SyntaxResolver {
    fn resolve(&self, file: &Path, id: SyntaxId) -> Option<CppSyntaxNode>;
    fn resolve_param(&self, file: &Path, id: SyntaxId) -> Option<CppParam>;
    fn resolve_initializer(&self, file: &Path, id: SyntaxId) -> Option<CppInitializer>;
    fn resolve_requires(&self, file: &Path, id: SyntaxId) -> Option<CppRequiresClause>;
}
```

If the tree is not available, the answer is `Unknown`/`None`. The query does **not** parse the stored fragment to
manufacture a tree.

### 3.3 NameId

`NameInterner` is a store-local `Vec<SmolStr>` plus `FxHashMap<SmolStr, NameId>`. A fact's `name` and `scope` are
`NameId`s. Displaying a name asks the store; a long name is one shared allocation in the name table, not one per
fact.

### 3.4 ParamsId and ParameterFact

Parameters live in a side arena, not in `DeclFact`:

```rust
pub struct ParameterFact {
    pub name: Option<NameId>,
    pub type_of: TypeId,
    pub declarator: SyntaxId,       // the Parameter node in the real CST
    pub default_value: Option<SyntaxId>, // the Initializer expression, if any
    pub pack: bool,                 // parameter pack / ellipsis
    flags: ParamFlags,
}
```

There is no `text`, no `type_of: String`, no `parameter_list: String`. A parameter's source spelling is read from
its `SyntaxId` range when a signature is rendered; the type is the `TypeId`; the default is the `SyntaxId` of the
initializer.

`ParameterFact` is produced by the **summary builder** from `CppParamList`:

```text
CppParamList
  └─ CppParam
       ├─ CppDeclSpecifierSeq / CppDeclarator → TypeStore::lower_cpp_type → TypeId
       ├─ CppNameToken                          → NameInterner → NameId
       ├─ CppInitializer                        → CppSyntaxId   → SyntaxId
       └─ CppSyntaxId of the Parameter node
```

`CppParam::get_type_text()` is not the source of a `TypeId`; it is a debugging helper. The lowering reads the typed
nodes so pointer/reference/array/function shapes are structural, not re-parsed.

## 4. Fact storage, v2

### 4.1 DeclFact

```rust
pub struct DeclFact {
    pub name: NameId,
    pub scope: NameId,             // NONE for file scope
    pub kind: DeclKind,
    pub flags: FactFlags,          // local, definition, exported, enumerator, split-by-directive, clean
    pub type_of: TypeId,           // variables and aliases; NONE otherwise
    pub returns: TypeId,           // functions; NONE otherwise
    pub parameters: ParamsId,      // NONE when there is no parameter list
    pub detail: DetailId,          // NONE when there are no rare fields
    pub declaration: SyntaxId,     // the declaration/declarator node
    pub name_range: SourceRange,
}
```

No `String`, no `SmolStr`, no `Option<Arc<str>>`, no `Option<Box<DeclDetail>>`.

`FactFlags` is a `u16`/`u32` bit set. `range` is derivable from `declaration` but `name_range` is kept because it is
the hot key for navigation and rename.

### 4.2 DeclDetail side table

`DeclDetail` is no longer boxed per fact; it is a row in a side table:

```rust
pub struct DeclDetail {
    pub in_namespace: Option<NameId>,
    pub returns_in_the_class: Option<TypeId>,
    pub bases: Box<[TypeId]>,
    pub template_parameters: Box<[TemplateParameterFact]>,
    pub constraints: Box<[SyntaxId]>,
    pub requires_clause: Option<SyntaxId>,
    pub pattern: Option<TypeId>,
    pub reflection: Option<ReflectionFact>,
}

pub struct TemplateParameterFact {
    pub name: NameId,
    pub default: Option<SyntaxId>,  // an expression, not a string
}
```

`DetailId` is an index into `Vec<Option<Box<DeclDetail>>>` or a flat arena. A fact without any detail pays four
bytes, not eight for a box and not a heap allocation.

### 4.3 Parameter arena

`ParamsId` indexes a `ParamsStore`:

```rust
pub struct ParamsStore {
    entries: Vec<Box<[ParameterFact]>>,
    ids: FxHashMap<Box<[ParameterFact]>, ParamsId>,
}
```

Parameters are compared structurally; a declaration with the same parameter list in two files shares one entry.
The arena is built only during indexing. Queries get `&[ParameterFact]`.

### 4.4 What is deliberately absent

```text
type_of: String / SmolStr / Arc<str>     absent
returns: String / SmolStr / Arc<str>     absent
parameter_list: String                   absent
parameters: Vec<String>                  absent
parameter_defaults: Vec<String>          absent
parameter_names: Vec<Option<SmolStr>>    absent
text: String                             absent
```

Source text remains only in the VFS/cooked rendering and in the parser's tree. A fact that needs a spelling asks the
`NameId`/`TypeStore` or resolves a `SyntaxId`; there is nothing to reparse.

## 5. Syntax-derived features

### 5.1 Parameters and signatures

The signature popup is built from the declaration's `ParamsId`:

* parameter names → `NameId`;
* parameter types → `TypeId` (render with `ComputedType`);
* default arguments → `SyntaxId` resolved to `CppInitializer` (or omitted if the file is unavailable);
* parameter spans → the `SyntaxId` ranges in the real source; the label is composed from source slices at those
  ranges, not from a stored `parameter_list` and not from a synthetic tree.

The old string functions are deleted:

```text
parameter_names_from_text
parameters_in_a_written_list
tidy_list_text
```

Callers move as follows:

| caller | new source |
| --- | --- |
| `signature` | `CppParamList` nodes / `ParameterFact` |
| `overload::parameters_in` | `&[ParameterFact]` |
| `argument_count` | parameter facts + `pack` flag |
| `missing_include` | parameter `TypeId`s |
| `inlay` / `completion` | `ParameterFact.name` |
| `member_facts` | `ParameterFact` |

### 5.2 Constant evaluation

`constant.rs` must not parse a constant expression from a string:

```text
old:  written: &str → CppParser::parse(written, default) → tokens → evaluator
new:  CppExpr / SyntaxId → resolve → CppExpr nodes / real token stream → evaluator
```

The evaluator accepts a typed expression (`CppExpr`) or a `CppSyntaxNode` from the CST. It never manufactures a
translation unit. Default arguments use the same path: `ParameterFact.default_value` is a `SyntaxId`, resolved to
`CppInitializer` and evaluated from the tree.

### 5.3 Constraints and requires-clauses

`constraint.rs`/`requires` evaluation is a CST/AST walk:

```text
old:  condition: &str → top_level_split/contains('<') → string trait parser
new:  CppRequiresClause / CppConstraint expression → typed AST walk → trait evaluation
```

`DeclDetail.constraints` and `requires_clause` hold `SyntaxId`s. The trait evaluator matches `CppExpr` variants
(`!`, `&&`, `||`, `CppCallExpr`, `CppBinaryExpr`, type arguments) rather than splitting text.

### 5.4 No `parse_type_spelling` in facts or checks

Type lowering from CST:

```text
CppDeclSpecifierSeq + CppDeclarator
    → TypeStore::lower_cpp_type
    → TypeId
```

`parse_type_spelling` is allowed only for:

* CLI/tool input;
* test fixtures written as strings;
* an external API that explicitly accepts a spelling.

It is not called from `DeclFact`, `DeclDetail`, `constant`, `constraint`, `signature`, `inlay`, `completion`,
`overload`, or any diagnostic.

## 6. Serialization and generations

A summary record contains local tables:

```text
NameTable      NameId -> spelling
TypeTable      local TypeId -> EncodedType
ParamsTable    local ParamsId -> [ParameterFact with local TypeId/SyntaxId]
DetailTable    local DetailId -> DeclDetail with local handles
SyntaxTable    local SyntaxId -> kind + range
```

Facts reference local IDs, never process-global IDs. On decode:

1. verify codec version;
2. verify every `SyntaxId`'s file content hash/generation;
3. import names/types/params/details into the destination stores;
4. rebase all local IDs;
5. reject the summary if a `SyntaxId` cannot be validated (do not parse a fragment to repair it).

`CODEC_VERSION` is bumped for every schema change. There is no compatibility branch that reconstructs a missing
string.

## 7. Workarounds to delete, not port

Delete these functions and their tests that assert string behavior:

```text
sema::call_syntax::parameter_names_from_text
sema::call_syntax::parameters_in_a_written_list
sema::call_syntax::tidy_list_text
sema::constant::tokens_of
constraint.rs' top_level_split and text-level trait parser
```

Delete these fields/APIs:

```text
DeclFact::type_of (string)
DeclFact::returns (string)
DeclDetail::parameter_list
DeclDetail::parameter_names
DeclDetail::parameter_type_ids (replaced by ParameterFact)
DeclDetail::parameters / parameter_defaults as strings
DeclDetail::bases as strings
```

Delete these call patterns:

```text
CppParser::parse(&format!("void __hint…"), ParserConfig::default())
CppParser::parse(parameter_list, ParserConfig::default())
CppParser::parse(written, ParserConfig::default())   // constant/constraint
parse_type_spelling(fact.type_of)
```

A CI guard should fail if `CppParser::parse` appears in `cpp_code_analysis/src` outside:

* `FileView::parse` / the session's whole-file parser;
* `cpp_parser` tests;
* an explicit external-input boundary with a comment naming it.

## 8. Migration plan

Intermediate commits may be red. This is a branch rewrite, not a sequence of production hot patches. Each *merge
point* must be green:

### Phase 0 — foundations

* add `SyntaxId`/resolver and generation tracking around `CppSyntaxId`;
* add `ParamsStore`, `ParameterFact`, `DetailStore` skeletons;
* add codec v-next with local tables;
* add tests that resolve typed CST nodes.

### Phase 1 — parameter facts

* build `ParameterFact` in the summary builder from `CppParamList`;
* store parameter `TypeId`s built from CST;
* migrate signature, inlay, completion, argument-count, overload, missing-include;
* delete the three call_syntax functions;
* merge point: full tests green, no synthetic parameter parse.

### Phase 2 — type identities

* lower types from CST into `TypeStore` at fact-build time;
* remove `type_of`/`returns` strings;
* migrate all readers to `TypeId` / `ComputedType` / `type_spelling_of` from the store only;
* merge point: no `parse_type_spelling` in production fact paths.

### Phase 3 — expressions and constraints

* store default initializers and requires-clauses as `SyntaxId`;
* rewrite constant evaluator over `CppExpr`/real CST tokens;
* rewrite constraint evaluator over the typed AST;
* delete text splitters;
* merge point: no fragment parse in constant/constraint.

### Phase 4 — fact layout

* move `DeclDetail` to a side table (`DetailId`);
* move parameters to `ParamsId`;
* pack flags, shrink `DeclFact` to the target schema;
* update codec and memory report;
* merge point: size/benchmark gates.

### Phase 5 — remove the old model

* delete `sema::types::Type` as a public query type (keep only parser lowering if needed);
* delete remaining compatibility accessors;
* delete `parse_type_spelling` from analysis except external boundaries;
* run the repository-wide no-reparse guard.

**It is accepted that intermediate commits do not pass all tests.** Compile errors and test failures are expected
while a caller migration is in flight. The branch is merged only at a phase boundary, with the full suite and clippy
green.

## 9. Tests and measurements

Required regression tests:

1. **Configuration parity**: the same declaration with a CUDA/Unreal/C++23 config produces parameter/type facts from
   the real tree; no default-config synthetic parse exists.
2. **Complex default**: `void f(std::map<int, int> m = {{1, 2}});` stores a `SyntaxId`; resolving it yields a
   `CppInitializer` whose expression can be evaluated.
3. **Constraint**: `requires requires(T t) { t.size(); }` stores a `SyntaxId` and evaluates through typed AST nodes.
4. **Signature spans**: a parameter list with comments/CRLF/multibyte text produces spans that slice the real source
   text correctly.
5. **Cache**: `SyntaxId` generation/content-hash mismatch invalidates the summary; no fragment parse occurs.
6. **Memory**: `DeclFact` size, `ParameterFact` arena bytes, no per-fact type strings, type dedup.
7. **No-reparse guard**: source grep fails on forbidden `CppParser::parse` call sites.

## 10. Open decisions to settle before Phase 1

1. **`SyntaxId` representation**: keep `(CppKind, TextRange)` plus an external generation, or add a compact
   `SyntaxId { file: SyntaxFileId, start: u32, len: u32, kind: u16 }` to fit in 12/16 bytes. The latter is preferable
   for `ParameterFact` and default expressions.
2. **`AstPtr`**: a typed `rowan` pointer is cheap live but not serializable; confirm that persisted data uses
   `SyntaxId` and live query caches use `AstPtr`.
3. **Template parameter defaults**: `SyntaxId` of the default expression plus a `TypeId` for its lowered type, or
   `SyntaxId` only until evaluation.
4. **Constraint evaluation**: a typed constraint AST or direct `CppRequiresClause` walking; do not introduce a
   second grammar.
5. **`SyntaxFileId`**: one per VFS file/generation; a `SyntaxId` must be resolvable without a path string in the hot
   path.

## 11. Current state (superseded pieces)

**Phase 0 started.** `index::params::ParameterFact` now stores a parameter's `CppSyntaxId` declaration, its optional
default-initializer `SyntaxId`, its pack flag and its name; `parameter_facts_of(&CppParamList)` builds the list from
the CST. The parser's `CppParam::get_name` now handles pack declarations without borrowing the names of a function
pointer's nested parameters. `index::syntax` now defines `SyntaxId` (the parser's `CppSyntaxId`), a `SyntaxResolver` for a parsed file and typed
`resolve_parameter` / `resolve_initializer` / `resolve_requires`; the tests round-trip a parameter and a braced default
initializer without any text parse. `build_facts` now returns `BuiltFacts { facts, guards, parameters, types }`: the builder lowers each `CppParam` type,
interns the parameter list and clears the build-time detail copy before the summary is filed. `ParamsStore`/`ParamsId`
now exist and hash-cons equal parameter lists; `ProjectIndex` owns one and exposes
`parameters()`. `FileSummary` now carries the local `ParamsStore`; `DeclFact::parameters` is a local `ParamsId`, the
index builder interns each detail's facts, and `summary_codec` writes the table (CODEC_VERSION 46). `DeclDetail`
still keeps a copy for raw facts outside the index; removing it is the next step. Parameter types are lowered from
each `CppParam` (`get_type_text`) into the summary's `TypeTable`. `ProjectIndex::parameter_facts_of` additionally
maps a cooked fact with a different arena to the source summary's declaration by name range. A signature whose declaration has no rendering now falls back to `view_of_the_file`, i.e. a **full parse of that
file with the session's config**; the synthetic `void __hint(...)` fact fallback is deleted. The signature label is
built from `CppParam` nodes via `CppParam::one_line_text`, and `parameter_names_from_text`,
`parameters_in_a_written_list` and `tidy_list_text` are all deleted from the analysis crate. `constant.rs` now
lexes its expression with `cpp_parser::lex` and `LexerConfig`, not `CppParser::parse(..., ParserConfig::default())`;
its internal evaluator takes the CST's own tokens through `value_of_tokens`, and only the public spelling boundary
calls the lexer. `CppRequiresClause::get_condition_text` exposes the clause condition token-by-token, and the overload
filter uses that typed accessor instead of stripping `requires` from the declaration text. `the_condition_of_node`
finds `enable_if`/`enable_if_t` through `CppNameExpr` and takes its first `CppTemplateArg`; the old string scanner
`the_condition_of`/`the_enable_if_argument` is deleted. The check layer now reads `type_of`/`returns` through
`ProjectIndex::type_spelling_of`/`returns_spelling_of` in `abstract_class_instantiated`, `assign_type_check`,
`missing_return`, `redefinition` and `unused`, so those consumers no longer depend on the transition string fields.
The session's definition, completion, queries, semantic alias walk and sizeof/alias path read the same helpers; the
index's own alias, member, deduction, substituted and completion machinery now does the same. The remaining direct
field readers are the build-time intern bridge in `macro_walk`, the public `render::an_item`/`a_line` wrappers, and
tests. `render::an_item_with`/`a_line_with` take a type-spelling resolver and are what the hover uses; the wrappers
exist only until the fields are deleted. `build_facts` now interns every fact's `type_of`/`returns` into its
`BuiltFacts` type store, so `ProjectIndex::insert_at` no longer has a string-to-ID bridge in `macro_walk`; the codec
writes raw spellings until the fields are deleted (CODEC_VERSION 48). `missing_include` and
`unresolved_type` read parameter TypeIds through that resolver; the text reader is now only the fallback for a fact
whose arena produced no type spelling at all. `parameter_types_in_a_written_list` is deleted: template-argument hints
materialize `ParameterFact.type_of` from the store, and no longer fill `parameter_type_ids` by parsing the list.
`DeclDetail::parameter_type_ids` and its codec bytes are deleted; the parameter arena is the only type source
(CODEC_VERSION 47)., and `argument_count` now reads counts, defaults and
type spellings from the parameter facts/type store instead of `parameters_in_a_written_list` when they exist. The
completion template-parameter filter and the overload tie-break (`the_one_the_arguments_select`) use
`parameters_in_facts`, so their normal indexed path no longer parses the list. The pack element type is read from the
fact (the `...` is stripped from the CST type spelling), and an integration test pins the overload input to
`CppParam` nodes. `TypeId` is present as `NONE` until the CST
type lowering lands. `DeclDetail` now carries the facts, `summary_codec`
writes/read them (CODEC_VERSION 45), and inlay/completion name consumers use them. `parameter_names_from_text` is
deleted: names come from `ParameterFact`, from `parameter_names_of_list(&CppParamList)`, or are unavailable; there is
no synthetic name parse. The remaining synthetic reader is the parameter-span/type path (`parameters_in_a_written_list`,
`parameter_types_in_a_written_list`), which the next phase removes.

The type store in `index/types/` is a valid foundation:

* `TypeKind`/`TypeNode` 16 bytes, `ArgsId` arena;
* `TypeTable` and local-ID import/export;
* `ComputedType` ≤32 bytes and request-scoped cache;
* `TypeId`/`TypeRef` read APIs.

The following pieces are **not** the target and will be removed:

* `DeclFact.type_of` / `returns` as strings;
* `DeclDetail.parameter_list`, `parameter_names`, `parameter_type_ids`;
* `sema::types::Type` as a public query type;
* all synthetic parameter/constant/constraint parsing.

No new code may build on those fields or functions. The next commit starts Phase 0/1 from the model above.


## Cache layer versus computation layer (the corrected boundary)

The index/cache layer is the only owner of stored identities: `DeclFact`,
`TypeId`, `ParamsId`, and the project-wide `TypeStore`. A `TypeId` is valid only
inside the store that issued it, so there is exactly one store for stored facts.
Creating a second, local `TypeStore` for a substituted member is forbidden: its
`TypeId(3)` would silently alias the global `TypeId(3)`.

`SemanticModel` is the computation layer's per-request home. It already owns
`computed: RefCell<BTreeMap<TypeId, ComputedType>>` and the member-list cache; a
substitution cache belongs there too, because the model is discarded after one
file's request. The index must not cache substituted member lists or
substitution results. `SemanticModel::members_of` now calls
`project::members_of_inner` directly, so the model's `members` memo is the only
cache on that path; the index's project-wide `member_lists` remains for callers
that ask the index itself.

A template substitution is a property of **one member in one instantiation**,
not of the class list: base walks merge members with different substitutions
(`Base<int>::value` and `Base<double>::value` can be in one list). The index's
cached list is never rewritten. `substituted_members` now builds a fresh view
for the request: each member's fact is cloned, its spellings are substituted,
and the spelling-derived `TypeId`s are cleared because they describe the
unsubstituted spelling. A `MemberSubstitution { bindings: Vec<(SmolStr,
ComputedType)> }` is attached to each row on the computed path, so the
calculation layer can later materialize the same substitution from structure.
`ProjectMember` also keeps the unsubstituted `source_type_of_id` /
`source_returns_id`; `SemanticModel::computed_type_of_member` materializes that
handle and applies the bindings with `ComputedType::substituted`. No second `TypeStore` is created, so no `TypeId` can
alias another store's entry; the resolved values are display/transition data
until `SemanticModel` materializes `ComputedType`.

The computation layer consumes materialized `ComputedType`s. Converting a
`TypeId` to a string and parsing that string again is a bug in the boundary, not
a shortcut: the string exists only at the display/API edge (`hover`,
completion labels, diagnostics messages). `ComputedType::substituted` applies
template bindings recursively without interning a `TypeId` or parsing a
spelling; the per-member substitution view is built on that operation.
`ComputedType::from(&Type)` is the same boundary in the other direction: the
semantic `Type` a query already holds becomes a `ComputedType` structurally, so
the member query can take `ComputedType` rather than re-parsing a spelling.
`SemanticModel::members_of_computed` is that computation-side entry point; the
first caller is `param_type_check`. Its answers are memoised in
`computed_members: HashMap<ComputedType, …>`, so a computed-type query does not
stringify the class to consult the cache. On a miss it calls
`substituted_members_for`, which takes the class name and arguments from
`ComputedType` directly instead of splitting a class spelling.

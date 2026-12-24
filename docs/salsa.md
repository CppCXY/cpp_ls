# Salsa as the analysis computation core

This is the living direction for the Salsa migration. Update it whenever the ownership boundary or the migration
inventory changes; do not let old comments in the source describe a design that has already been removed.

## Direction

Salsa is the single store for analysis inputs and derived answers. There must not be a second state centre in a
large `ProjectIndex`, a `Mutex<HashMap<...>>` cache, or a `Session` map that duplicates a Salsa input.

The migration is **not** "wrap `ProjectIndex` in a Salsa input". Existing structures may keep their names and most
method names as facades, but a facade owns no query state: it borrows or holds the database (or its snapshot) and
delegates to inputs and tracked queries. Once a domain is migrated, its old field, cache, invalidation hook and
fallback are deleted in the same slice.

The temporary outer `RwLock<Option<Session>>` may stay while facades still need a mutable controller. Removing it
is the last step, not the first: a snapshot boundary is useful only after requests no longer depend on mutable
index caches.

## What to copy from rust-analyzer

rust-analyzer's architecture is the reference model: a few client-supplied inputs in `base-db` (file text, source
roots, crate graph, cfg), and everything else computed by queries over them. Its useful invariants are:

- **Inputs are facts, derived data is queried.** File text + configuration/project graph are ground state; parse,
  item trees, module maps and type inference are derived. Build-system specifics are lowered by the loader before
  entering the database.
- **Derived data is split by granularity.** An `ItemTree` abstracts one file's declarations, `DefMap` holds one
  crate's module tree, and body/type inference is per body. Editing a function body does not invalidate global
  module data. Do not make one mutable global index with manual invalidation.
- **Stable IDs, not paths/offsets, are query keys.** FileIds and interned IDs survive edits; paths belong to the
  controller/VFS.
- **Snapshots are requests.** `AnalysisHost` applies input deltas; `Analysis` is an immutable Salsa snapshot used by
  a request. Input changes bump the revision, and long-running queries are cancelled. Never hold a snapshot across
  an update.
- **Global answer = query composition, not a shared mutable table.** A project-wide result can be a tracked query
  returning an immutable `Arc<...>`; what is forbidden is a `Mutex<HashMap<...>>` cache owned by the domain with
  hand-written invalidation. Watch for aggregate queries that read every file: they are expensive to invalidate.

References to rust-analyzer's own documentation and implementation:
[Architecture](https://rust-analyzer.github.io/book/contributing/architecture.html) and
[`base-db` inputs](https://github.com/rust-lang/rust-analyzer/blob/master/crates/base-db/src/lib.rs).

## Finding references without a mutable global NameIndex

Reference search needs **use-site occurrences**, not only declarations. rust-analyzer's `ide-db/search.rs` describes
the standard IDE trick: first run a fast textual search to get a superset of candidate identifiers, then confirm
each candidate with precise name resolution. It restricts the search scope by visibility/module/crate, and uses
scope-local checks for locals. Source:
[`ide-db/search.rs`](https://rust-lang.github.io/rust-analyzer/src/ide_db/search.rs.html).

For C++, the Salsa-shaped equivalent is:

1. **Per-file occurrence summary** — a tracked query over the file (or its parsed/rendered view) returns the
   identifier occurrences, macro names, include spellings and ranges. This is immutable and memoized per file.
2. **Candidate set** — for a requested name, gather candidate `(FileId, range)` from per-file occurrence summaries
   (or fast text search restricted to a visibility/include scope). This aggregation may be a tracked query returning
   an immutable `Arc<[...]>`; it is a *derived result*, not a mutable index field.
3. **Precise confirmation** — for each candidate, run the semantic resolution query for that file/context and keep
   only occurrences resolving to the requested declaration. The expensive per-file confirmation is what Salsa
   memoizes; editing an unrelated body does not redo it.

The global candidate list is cheap to rebuild from per-file name sets; the semantic confirmation is not. That split
is the important design. A single `references(name) -> Vec<Location>` query that scans and resolves every file on
each call would be too coarse, while a mutable `NameIndex` with locks and manual `forget`/`add` is what we are
removing.

### CodeLens cost guard

CodeLens currently has a cheap anchor phase (`textDocument/codeLens` needs only the file summary) and a lazy resolve
phase (`codeLens/resolve` asks the reference query for each visible lens). The reference-query redesign must keep
that split: do not pay for reference confirmation while producing anchors. `code_lens_probe.rs` (and the measured
latency tests) must be rerun after moving names/references; if resolving a lens becomes disproportionately expensive,
make the count opt-in or skip resolve, rather than paying per keystroke. Do not remove the lens before measuring:
the new design's per-file memoized occurrence data can make repeated resolves cheaper than the old global cache.

## Three kinds of state

1. **Inputs** — facts supplied by the controller: source text, per-file configuration, summaries, cooked readings,
   unit/include closure, macro environment, compiler facts loaded from disk, and explicit "new version" values.
2. **Tracked queries** — pure derived answers: tokens, parsed views, rendering summaries, definitions, visibility,
   macro walks, member lists, types, completion snapshots, diagnostics.
3. **Controller state** — IO, redb persistence, include-cycle resolution, workspace discovery, scheduling, file
   watching, cancellation, and deciding when an input is published.

Queries may read inputs and other queries. Queries must not read the filesystem, write redb, mutate an input,
schedule work, or take a feature's own cache lock. Cyclic include graphs and order-dependent macro environments are
controller inputs, not recursive Salsa queries.

## Facade rule

Existing `ProjectIndex` / `SummaryStore` / `Session` methods may remain as compatibility wrappers, for example:

```text
ProjectIndex (temporary facade)
    summary(path)       -> file_summary(db, FileSummaryInput)
    definitions(name, f)-> definitions(db, name, source_file)
    insert(summary)     -> publish a new FileSummaryInput
```

A facade may hold only:

- a database handle or a short-lived snapshot;
- identifiers/handles of inputs;
- no `HashMap` of summaries, answers, names or member lists;
- no `Mutex` memo caches and no `changed`/`declaration_revision` fields;
- no dirty sets or publisher queues. Those belong to the controller/single writer, never to the legacy domain type.

A borrowed return (`&FileSummary`) is possible only when the facade can borrow the database for that call. If the
only handle is a shared host behind a mutex, return an `Arc`/owned value instead of taking a lock inside a getter
or keeping a shadow copy.

## Current foundation (as of commit 06414032 plus the in-progress summary work)

Already migrated:

- `SourceFileInput` -> `line_index`, `tokens_of`, `directives`, `written_file`
- `RenderingInput` -> `parsed_rendering` (`ParsedView`) and `rendering_summary`
- `MacroEnvironmentInput` -> `macro_environment`
- `CppDatabaseHost` / `CppSnapshot` / `RootDatabase`
- server read paths do not write Salsa inputs; update publishes dirty source and rendering inputs;
- standalone rendering also uses its Salsa host after the old rendering LRU removal;
- rendering input values are bounded (32 live files); old values are cleared, not accumulated;
- previous old caches deleted: `Session.views`, `rendering_views`, `written_tokens`, `written_directives`,
  `rendering_summaries`, `macro_environments`, `renderings`, `open_renderings`, and the corresponding LRU builders.

Completed summary slice:

- `FileSummaryInput` / `file_summary` is the **only** summary store; `ProjectIndex.summaries` and its borrowed
  accessor (`summary_ref` / `summary_borrowed`) are deleted;
- `ProjectIndex::summary(path)` returns `Arc<FileSummary>` from the Salsa query and `summaries()` /
  `all_summaries()` return owned Arcs from the same source;
- `ProjectIndex` insert/forget publish/forget `FileSummaryInput`s directly into the shared Session Salsa host;
- borrowed fact-return APIs that blocked deletion were converted to owned values: workspace-symbol `Hit`,
  `resolve()`, `every_fact_named()`, and `VisibleDeclaration.fact`; visibility/concept helpers clone facts instead of
  returning references into a temporary Arc;
- `TranslationUnit::walk` still takes borrowed summary/text &str lookups, so closure callers keep valid Arcs in
  local maps (`units`, `store`, `views`) for the duration of the walk.

In progress / do not mistake for finished:

- cooked readings are shared `Arc<CookedFile>` values and `insert_a_reading` publishes one
  `CookedReadingInput` per `(path, program)` into the shared Salsa host; replacement updates the same input,
  budget eviction / forget removes all inputs for the path. `CppSnapshot::cooked_readings(path)` returns those
  handles and `cooked_reading` is a tracked query. The old `ProjectIndex.cooked` map still owns the same Arcs
  while cooked-related queries are migrated.
- names now derive from Salsa: `macro_definition_names` per summary; `FileNamePostings` per summary/cooked
  reading (`summary_name_postings` / `cooked_name_postings`); interned `NameKey` with
  `summary_postings_named` / `cooked_postings_named`. `name_postings`, `scope_postings`, `every_fact_named`,
  `distinct_names`, visible-declaration narrowing and workspace-symbol search all consume these Salsa queries
  (workspace search builds its lowercase spelling map from per-file Salsa postings on demand).
- the `ProjectIndex.names` field, its `NameIndex` updates, all named/scoped/spelling readers, and the legacy
  `NameIndex` type/tests are deleted. Only `Posting` identity/lowercase helpers remain from that module;
  `NameIndexCost` stays as a zero-valued report placeholder until Salsa memo/input memory is accounted.
- `ProjectIndex.unit_closures` is deleted: module unit closures are `UnitClosureInput` values in the shared host,
  read by the `unit_closure` tracked query (`CppSnapshot::unit_closure_input`). Visibility walks still keep their
  own Mutex cache for now and are still cleared when a unit closure changes; the closure data itself is explicit
  Salsa state.
- per-root compile-command macros are `RootMacrosInput` in the shared host, read by the `root_macros` tracked
  query (`CppSnapshot::root_macros_input`); `ProjectIndex.root_macros` Mutex is deleted. `install_root_macros`
  replaces the input and still clears the remaining visible/macro answer caches.
- the macro-names-in-force answer cache moved out of its `ProjectIndex.macro_names` Mutex into per-file
  `MacroNamesInput` values in the shared host, read through `macro_names_in_force` (`CppSnapshot::macro_names_input`).
  The host keeps one input handle per path and an active/contributors entry so invalidation can still drop by
  contributor; this is storage migration (answers are still computed by the macro walk), not yet a pure Salsa
  tracked computation. Macro walk/environment and visibility answer caches remain to be converted.
- `ProjectIndex.macro_environments` and `ProjectIndex.macro_states_at` Mutex caches are also gone: the computed
  per-(file,name) `MacroWalkInput` and per-(file,offset) `MacroStateInput` live in the shared host and are read
  through `macro_walk_environment` / `macro_state_at` tracked queries. Host entries keep contributors and active
  state for exact invalidation and bounded clearing; the walk computation itself is still in the controller-side
  ProjectIndex method.
- visibility walks (`CachedWalk`) now live in per-root `VisibilityWalkInput`s in the shared host and are read
  through the `visibility_walk` tracked query (`CppSnapshot::visibility_walk_input`). The `ProjectIndex.visibility`
  Mutex is deleted; host entries are invalidated by unit-closure/root-macro changes and keep the same stamp /
  fingerprint validation. The walk computation itself is still performed by the controller-side
  `visible_files_with_modules` until it is rewritten as a pure query.
- guard verdicts now live in `GuardAnswerInput` values keyed by `(file, offset, region)`, read via the
  `guard_answer` tracked query (`CppSnapshot::guard_answer_input`). `ProjectIndex.guard_answers` Mutex is deleted;
  host active entries preserve bounded clearing and per-file invalidation. The guard verdict computation remains
  in the controller-side environment path until macro/visibility queries are pure.
- condition/include visibility answers now live in `VisibilityAnswerInput` values keyed by `(file, region)`, read via
  the `visibility_answer` tracked query (`CppSnapshot::visibility_answer_input`). The
  `ProjectIndex.visibility_answers` Mutex is deleted; host active entries preserve targeted file invalidation and
  full clearing.
- definition answers now live in `DefinitionAnswerInput` values keyed by `(name, normalized visible_from)`, read
  through the `definition_answer` tracked query (`CppSnapshot::definition_answer_input`). The
  `ProjectIndex.definition_answers` Mutex is deleted; host active entries preserve the 4096-entry clearing policy
  and the precise "answers citing this file" invalidation (keys are collected from a snapshot, then deactivated).
- type answers now live in `TypeAnswerInput` values keyed by the `u64` expression key, read via the `type_answer`
  tracked query (`CppSnapshot::type_answer_input`). The `ProjectIndex.type_answers` Mutex is deleted; host active
  entries preserve the 8192-entry clearing policy and per-file key deactivation for answers citing that file.
- member-list answers now live in `MemberListInput` values keyed by `(class, asking path)` (with the existing
  empty-path fallback), read via the `member_list_answer` tracked query. The `ProjectIndex.member_lists` Mutex is
  deleted; host active entries preserve the 96-entry clearing policy, `read_at` freshness, and contributor-based
  per-file deactivation. `CachedMemberList` remains the immutable answer value.
- completion snapshots now live in `CompletionNamesInput` values keyed by normalized root, read via the
  `completion_names_answer` tracked query (`CppSnapshot::completion_names_input`). `ProjectIndex.completion_names`
  Mutex is deleted; host active entries keep the bounded snapshot policy and preserve the rule that a root keeps
  its own snapshot while snapshots of other roots citing the edited file are dropped.
- requested guard-answer bundles now live in `AnsweredGuardsInput` values keyed by normalized root, read via the
  `answered_guards` tracked query (`CppSnapshot::answered_guards_input`). The `ProjectIndex.answered_guards` Mutex
  is deleted; `stamp` / contributors / answer-map validation is unchanged and host active entries cap at 8 roots.
- there are no Salsa `definitions` / visibility / member / type queries yet.

Known temporary compromises which must be removed, not extended:

- `AnalysisState.update` serializes updates with an update-only mutex; queries do not take it.
- `Session` still has the outer `RwLock<Option<Session>>`.
- pending staging maps for renderings/macro environments exist until publication.
- `ProjectIndex` still owns its answer caches (`definition_answers`, `visibility_answers`, `type_answers`,
  `member_lists`, macro walk caches, ...). They are the next migration targets, not permanent architecture.

## Migration inventory

Each row is removed only after its replacement is real and tested:

| Domain | Current owner/cache | Target | Delete after switch |
| --- | --- | --- | --- |
| summaries | **done** — Salsa `FileSummaryInput` / `file_summary` | owned Arc readers + owned `Hit`/`VisibleDeclaration` facts | map and borrowed accessors deleted |
| names/definitions | `names`, `definition_answers`, `declaration_shapes`, revision fields | interned-name + `definitions` tracked query | all manual `forget_*_answer` hooks |
| visibility/macros | `visibility`, `visibility_answers`, `guard_answers`, `macro_names`, `macro_states_at`, `macro_environments`, `walking` | queries over explicit unit/environment inputs | walk mutexes and counters |
| members/types | `member_lists`, `type_answers`, `type_hits/misses` | tracked member/type queries keyed by interned type + file | `member_lists`, `type_answers` |
| completion | `completion_names`, `unit_closures`, `refinement_asks` | tracked completion query / controller input | manual revision-keyed maps |
| cooked readings | `ProjectIndex.cooked` + disk cache | immutable cooked input/query, disk persistence outside | in-memory map and budget bookkeeping as query cache |
| session lock | `RwLock<Option<Session>>` | request-scoped Salsa snapshot + single writer | the lock and gate-like staging |

## Rules for every migration slice

1. Classify data as input, tracked query, or controller state before touching it.
2. Publish a new input/query; switch all callers to it.
3. Delete the old field/cache and its invalidation code in the same change. No dual-write or fallback after switch.
4. Do not add dirty sets, locks or accessor methods to a legacy type to make it cooperate. The controller owns
   publication; queries never mutate inputs.
5. Use `Arc` identity for big immutable values (rendering, summary, environment) instead of deep equality or copies.
6. Keep output order deterministic (file id / offset), never HashMap iteration order exposed to LSP output.
7. Keep snapshots short-lived: in Salsa 0.29 a cloned database blocks input writes until dropped.
8. Bound large memoized values. A Salsa input cannot be dropped; clear its value or use bounded tracked query/LRU
   policy rather than retaining every historical rendering/summary.
9. Update this document with the changed state before closing a migration slice.
10. Verify with `cargo test --release -p cpp_code_analysis --lib`, `cargo test --release -p cpp_ls --test suite`, the
    `cpp_inspect --cook diagnostics` check on the N3 project, and the stable latency benchmark before claiming a slice
    complete.

## Current audit notes

- The summary facade is now Salsa-only: there is no shadow summary map. The old API's borrowed-return
  (`Hit<'a>`, `resolve` returning `&DeclFact`, `every_fact_named`, `VisibleDeclaration<'a>`) was made owned so that
  the temporary Arc from the Salsa query never has a reference escape its scope.
- `ProjectIndex::summary()` and insert/forget take the shared Salsa host mutex and make a short-lived snapshot.
  Never call them while already holding that mutex: the two current direct `Session` host-lock scopes (renderings
  and macro-environment put) must not gain summary queries inside them. A long-lived `CppSnapshot` elsewhere still
  blocks input writes; keep snapshots request-scoped.
- A single summary lookup now takes a host lock, clones a database snapshot, and queries `file_summary`. This is
  a correctness bridge, not automatically a speed win for hot loops; measure before claiming latency improvement.

## Next slices

0. **Visibility / macro-walk boundary** (the next slice): publish explicit unit inputs from the controller for
   include edges, module imports/re-exports and condition/guard facts; tracked queries return immutable
   `VisibleFiles` / visibility verdicts keyed by (source file, context/unit). Include-order and cycle handling stay
   in the controller that builds the unit input. Once `visible_files_with_modules`, `the_visible_walk`,
   `visibility_answers` and `guard_answers` read Salsa results, definitions can be a pure query composition over
   the Salsa name postings and the visibility query; then delete `definition_answers` and
   `forget_declaration_answers_*`. Visibility answers must retain the conditional/import-only distinctions and the
   order used by declaration lists.
1. **Per-file declaration/occurrence queries**: derive per-file declaration and occurrence summaries from Salsa
   inputs, and derive name lookups/definitions by composing them. Do not rebuild one global mutable `NameIndex` on
   every edit. Once the query answers are in place, delete `NameIndex`, `definition_answers`, and their manual
   `add`/`remove`/forget hooks. Reference search uses the two-phase candidate + semantic-confirmation design above.
2. **Visibility / macro walks**, then **members/types**, then **completion**.
3. **Cooked readings / disk cache**: separate persistence from in-memory query values.
4. **Session lock**: request-scoped `CppSnapshot` ownership, single writer; remove the outer lock only after the
   project index is no longer a mutable cache holder.

The short version: keep names for compatibility, keep state only in Salsa, and delete the old caches as soon as the
facade starts answering from Salsa.

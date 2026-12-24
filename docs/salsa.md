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
- first pure workspace query: `WorkspaceFilesInput` is an ordered `Arc<Vec<FileSummaryInput>>` maintained by the
  host on summary insertion/forget, and `workspace_files_defining_macro(db, workspace, NameKey)` is a pure tracked
  query over it and the per-file `macro_definition_names` query. `ProjectIndex::files_defining_macro` now calls
  that query directly with no write-on-read cache.
- `files_defining_any_macro` also composes the pure workspace query per requested name and only uses the host
  snapshot for the query call; it releases that snapshot before ordering/returning summaries. This preserved the
  old ordering while avoiding per-file host lookups.
- a direct pure any-name query now backs that method: `NameSetKey` interns the requested name set and
  `workspace_files_defining_any_macro(db, workspace_files, NameSetKey)` returns ordered `FileSummaryInput`s in a
  single Salsa query without controller-side union/ordering scans.
- `WorkspaceFileMapInput` mirrors the normalized path -> `FileSummaryInput` table; `include_closure(db, map,
  PathKey)` is a pure tracked query for transitive `#include` reachability over it. `ProjectIndex::include_closure`
  now calls this query. It is the condition-free include part of visibility; module/guard walk still remains in
  the controller.
- `include_closure_from` now composes the same pure query per root and unions the result; its old controller-side
  graph traversal is deleted.
- `WorkspaceCookedMapInput` is maintained by the host whenever cooked readings change (path -> readings sorted by
  reading id). `workspace_every_fact_named(db, workspace_files, workspace_cooked, NameKey)` is a pure tracked query
  over summaries and current cooked readings; `ProjectIndex::every_fact_named` now calls it directly.
- `workspace_name_postings`, `workspace_scope_postings` (with interned `ScopeKey`) and `workspace_distinct_names`
  are pure tracked queries over the same workspace summary+cooked input maps; `name_postings`, `scope_postings`
  and `distinct_names` now call them instead of controller-side host loops.
- `WorkspaceFilesInput` now also publishes each file's sequence id and normalized path alongside its summary input.
  `workspace_postings_for_name` / `workspace_postings_for_scope` are pure tracked queries producing sorted,
  deduplicated `Posting`s for summaries and cooked readings; `postings_for_name` and `postings_for_scope` now use
  them. Cooked lookups use the published normalized path (not `summary.path`, whose spelling can differ).
- `workspace_symbol_spellings` is a pure tracked query building the lowercase spelling buckets over the same
  workspace summary+cooked inputs; `symbol_spellings` now clones its result instead of looping host snapshots.
- the mutable `ProjectIndex.walk_inputs` digest map is deleted. `summary_walk_inputs(FileSummaryInput)` is now a
  pure tracked query computing the include/guard/macro/module digest from the summary input; fingerprint
  validation looks it up through a short snapshot instead of reading a controller-updated map.
- the mutable `ProjectIndex.included_by` reverse-include map and its insert/forget edge maintenance are deleted.
  `workspace_included_by(db, WorkspaceFileMapInput)` is a pure tracked query returning normalized target ->
  sorted direct includers; `includers_of`, `dependents_of` and table accounting now read that query result.
- `workspace_dependents_of(db, WorkspaceFileMapInput, PathKey)` is now also a pure tracked query computing the
  transitive reverse-include BFS (depth 128) with the original breadth-first order; `dependents_of` no longer runs
  the controller-side loop.
- **first pure macro-evaluator query (direction confirmed)**: the evaluator state machine is now source-parameterized
  (`MacroWalkSources`; `ProjectIndex::macro_candidates_with` / `include_visibility_with` / `fact_reach_with`) and
  takes summaries + module interfaces through a callback/map instead of `ProjectIndex` methods.
  `workspace_certain_in_translation_unit` is a pure query for the unconditional include set; `DefaultMacrosInput`
  publishes the project default macro table; `workspace_macro_names_in_force(db, workspace, root_macros,
  default_macros, overrides, PathKey)` is a pure tracked query running the full macro state machine. `macro_names_in_force`
  now calls it; the old `MacroNamesInput` cache storage (host map, put/forget methods, invalidation calls) is deleted.
- the same evaluator now backs all three macro queries: `workspace_macro_state_at(..., PathKey, offset)` (using
  `Collecting::Nothing`) replaces `macros_at` and its `MacroStateInput` cache; `workspace_macro_environment(...,
  root, NameKey)` (using `Collecting::Name`) replaces `macro_environment` and its `MacroWalkInput` cache. Both host
  macro caches plus `put_macro_*`/`forget_macro_*` invalidation infrastructure are deleted.
- **pure visibility walk complete**: the parameterized evaluator now also runs `Collecting::Visibility`.
  `workspace_certain_in_translation_unit`, `workspace_module_interfaces`,
  `workspace_private_fragment_only_files` and the new `UnitClosuresInput` table feed the module frontier;
  `workspace_visibility_walk(...)` runs the include walk + module frontier + sequence sorting and returns
  `VisibilityWalkResult { seen, files }`. `visible_files_with_modules`, `visible_files` and `the_visible_walk` now use
  this query. The host `visibility_walks` cache, `VisibilityWalkInput`, `CachedWalk`, `VisibilityWalkEntry`,
  `put_visibility_walk`/`forget_visibility_walks_containing`, cached-walk helpers, and old controller wrappers
  (`the_remembered_walk`, `walk_the_module_edges`, `add_the_closures_behind_the_imports`,
  `visible_in_order_of`, `private_fragment_only_files`) are deleted. No fingerprint/stamp validation remains on
  the visibility path; Salsa tracks the input dependencies.
- the `ProjectIndex.declaration_shapes` map is deleted; `DeclarationShapeInput` values are host-managed per path
  (persisting across forget, as before), and `declaration_shape_of` is their tracked getter. Insert compares the
  previous input shape instead of a mutable map.
- the `ProjectIndex.cooked_shapes` map is deleted; `CookedShapeInput` values are host-managed per
  `(normalized path, reading id)` with `cooked_shape_of` tracked getter, preserving the semantic-shape comparison
  for recooked readings.
- the `ProjectIndex.module_interfaces` map is deleted. `workspace_module_interfaces` is a pure tracked query over
  the workspace summary inputs plus `ModuleInterfaceOverridesInput` (manual `record_module_interface` records);
  summary interfaces take precedence, and inserting a summary clears manual records declaring that path.
  `interface_unit_of` now returns owned `Option<String>` because its answer comes from a query result.
- there are no Salsa `definitions` / visibility / member / type queries yet.

Known temporary compromises which must be removed, not extended:

- After the answer-cache migration, `ProjectIndex` read paths may still compute a missing answer and write it back as
  a host Salsa input. That removes the old Mutexes and centralizes storage, but it is not a pure query: a read still
  mutates an input. Converting each answer computation into a tracked function (or deleting it when a pure query
  already exists) is the next architectural step.
- `Session` still has the outer `RwLock<Option<Session>>`.
- pending staging maps for renderings/macro environments exist until publication.
- `ProjectIndex.cooked`, summary/cooked caches, and the host input tables coexist until the remaining per-key answer
  inputs are replaced by true tracked computation and the old caches are deleted.
- controller hand-off state remains in `ProjectIndex`: `cooked_order`, `forgotten_readings`, `refinement_asks`,
  `walking`, `synthetic_facts`, `view_paths`; these are queues/scheduling/request arenas rather than query answers.

## Migration inventory

| Domain | Current state | Next |
| --- | --- | --- |
| summaries | **done** — Salsa `FileSummaryInput` / `file_summary`; old map and borrowed accessors deleted | none |
| names | **done** — per-file Salsa postings, interned `NameKey`, workspace symbol search and visibility narrowing via Salsa; production `NameIndex` deleted | none |
| cooked readings | `Arc<CookedFile>` published as `CookedReadingInput` per `(path, program)`; budget eviction deactivates host entries | `ProjectIndex.cooked` map still drives live readers; replace with Salsa query inputs |
| macro/visibility answers | macro names/environments/states, visibility walks/answers, guard answers, answered-guard bundles now in host Salsa inputs read by tracked getters | computation is still controller-side with write-on-read; convert to pure tracked queries |
| definitions/types/members/completion | definition/type/member-list/completion snapshots in host Salsa inputs read by tracked getters; old Mutex fields deleted | computation still controller-side/write-on-read; convert to pure tracked queries and remove manual invalidation hooks |
| visibility/unit closure inputs | unit closures and root macros are Salsa inputs; include-order/guard evaluation still controller-side | explicit unit/visibility query model |
| reference search | Salsa posting candidate path exists; two-phase text/name candidate + semantic confirmation design documented above | move remaining NameIndex-era helpers into tracked occurrence queries; benchmark CodeLens resolve |
| session lock | `RwLock<Option<Session>>` remains | final request-scoped `CppSnapshot` ownership + single writer rewrite |

## Rules for every migration slice

1. Classify data as input, tracked query, or controller state before touching it.
2. Publish a new input/query; switch all callers to it.
3. Delete the old field/cache and its invalidation code in the same change. No dual-write or fallback after switch.
4. Do not add dirty sets, locks or accessor methods to a legacy type to make it cooperate. The controller owns
   publication; queries never mutate inputs.
5. Use `Arc` identity for big immutable values (rendering, summary, environment) instead of deep equality or copies.
6. Keep output order deterministic (file id / offset), never HashMap iteration order exposed to LSP output.
7. Keep snapshots short-lived: in Salsa 0.29 a cloned database blocks input writes until dropped.
8. Bound large memoized values. A Salsa input cannot be dropped; clear its value by deactivating a reusable input
   handle rather than minting a fresh handle for every key.
9. Update this document with the changed state before closing a migration slice.
10. Verify with `cargo test --release -p cpp_code_analysis --lib`, `cargo test --release -p cpp_ls --test suite`, the
    `cpp_inspect --cook diagnostics` check on the N3 project, and the stable latency benchmark before claiming a slice
    complete.

## Current audit notes

- The summary facade is Salsa-only: there is no shadow summary map. Borrowed-return APIs (`Hit<'a>`, `resolve` returning
  `&DeclFact`, `every_fact_named`, `VisibleDeclaration<'a>`) were made owned so a temporary Arc from a Salsa query
  cannot escape its scope.
- `ProjectIndex::summary()` and insert/forget take the shared Salsa host mutex and make a short-lived snapshot. Never
  call them while already holding that mutex. A long-lived `CppSnapshot` elsewhere blocks input writes; keep snapshots
  request-scoped.
- A single Salsa lookup takes a host lock, clones a database snapshot, and queries the tracked function. This is a
  correctness bridge, not automatically a speed win for hot loops; measure before claiming latency improvement.
- `answered_guards_of` and other code that must compute a fingerprint after a query release the host guard before
  calling `ProjectIndex` helpers that lock the host again. Preserve that no-reentrant-host-lock rule when converting
  the remaining getters.

## Next slices

1. **Pure visibility / macro query computation**: rewrite `visible_files_with_modules` and its guard/macro state as
   tracked functions over explicit unit inputs; delete the write-on-read host input caches and their invalidation
   hooks. Once visibility is pure, make `definitions()` a pure query composition over name postings and visibility;
   delete definition/type/member/completion answer-input caches.
2. **Cooked input storage cleanup**: make `CookedReadingInput` the only cooked store, delete `ProjectIndex.cooked`
   map and its budget bookkeeping, and publish/retire inputs entirely from the controller/update path.
3. **Reference search / CodeLens**: build on pure per-file occurrence queries, keep two-phase candidate + semantic
   confirmation, then run `code_lens_probe` and latency suite before deciding whether CodeLens resolve counts stay
   on by default.
4. **Session lock**: request-scoped `CppSnapshot` ownership, single writer; remove the outer lock only after
   ProjectIndex no longer owns mutable answer caches.

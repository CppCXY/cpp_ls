# Salsa as the analysis computation core

This is the living direction for the Salsa migration. Update it whenever the ownership boundary or the migration
inventory changes; do not let old comments in the source describe a design that has already been removed.

## Direction

**Design correction (see [the redesign review](salsa-redesign-review.md)).** The `ProjectIndex::from_snapshot` /
`with_read_index` path created during the snapshot-handler pass is a wrong workaround: it makes a second database
handle and a transient host copy on the same worker. Salsa database clones are parallel handles sharing one storage,
not permission to create another database facade for a query. Read queries must take one request-scoped
`&CppSnapshot`/`&RootDatabase`; a workaround ledger and removal order live in the review.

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
  handles and `cooked_reading` is a tracked query. `CookedReadingsInput` carries per-path `Readings` metadata;
  `ProjectIndex.cooked` map and its `cooked_bytes` field are deleted.
- names now derive from Salsa: `macro_definition_names` per summary; `FileNamePostings` per summary/cooked
  reading (`summary_name_postings` / `cooked_name_postings`); interned `NameKey` with
  `summary_postings_named` / `cooked_postings_named`. `name_postings`, `scope_postings`, `every_fact_named`,
  `distinct_names`, visible-declaration narrowing and workspace-symbol search all consume these Salsa queries
  (workspace search builds its lowercase spelling map from per-file Salsa postings on demand).
- the `ProjectIndex.names` field, its `NameIndex` updates, all named/scoped/spelling readers, and the legacy
  `NameIndex` type/tests are deleted. Only `Posting` identity/lowercase helpers remain from that module;
  `NameIndexCost` stays as a zero-valued report placeholder until Salsa memo/input memory is accounted.
- unit closures, root/default compile-command macros and module interface overrides are explicit Salsa inputs
  (`UnitClosureInput`/`UnitClosuresInput`, `RootMacrosInput`, `DefaultMacrosInput`, `ModuleInterfaceOverridesInput`).
  The old unit-closure/root-macro/macro-name/macro-environment/macro-state host answer caches are all deleted; pure
  macro/visibility queries read the explicit inputs directly.
- the earlier `visibility_walks`, `guard_answers` and `visibility_answers` host-input caches are all **deleted**:
  pure `workspace_visibility_walk` and `workspace_macro_state_at` queries replaced them; `a_guard_is_taken` now asks
  `index::environment::visibility_at` directly (backed by pure `macros_at`), and the legacy
  `visible_files_by_asking_each_condition` comparison path calls it without a cache write. Their input types,
  host maps, invalidation methods and cache-only test module are gone.
- **definition answer memo removed**: `DefinitionAnswerInput`, host storage, `put_definition_answer`,
  `forget_definition_answers_keys`, `clear_definition_answers`, entry collection and per-file invalidation are
  deleted; `definitions()` now calls `definitions_inner()` directly and relies on the pure visibility/macro/posting
  Salsa queries underneath. The host `definition_answers` cache and its 4096 cap are gone (a dedicated pure
  `definitions` tracked query is still a future optimization, not required for correctness).
- **type-answer memo removed**: `TypeAnswerInput`, host storage, put/forget/count methods, `MAX_TYPE_ANSWERS`, the
  cross-request type cache reads/writes in `type_of`, `type_cache_stats` counters, and all type-answer invalidation
  hooks are deleted. Type inference now uses the request-local `TypeMemo` over the pure visibility/posting queries.
- **member-list answer memo removed**: `MemberListInput`, `CachedMemberList`, host storage, put/forget/cache-count
  methods and memory accounting are deleted. `members_of` now recomputes from the pure visibility/postings queries;
  a dedicated pure member-list tracked query remains a future optimization.
- **completion snapshot memo removed**: `CompletionNamesInput`, `CachedCompletionNames`, host storage and
  put/forget/invalidation methods are deleted; `completion_visible_declarations` now rebuilds its owned names from
  the visibility/postings queries on each call.
- **`ProjectIndex.cooked` map removed**: per-path cooked `Readings` metadata (`on_its_own`, program readings,
  `last`, `program_reader`) now lives in host `CookedReadingsInput` values keyed by normalized path, read through
  the `cooked_readings_state` tracked getter. `cooked_reading` / `cooked_declarations` return owned `Arc<CookedFile>`
  / `Vec<DeclFact>`; `Readings` is an immutable Salsa value. The duplicate `cooked_bytes` field is also removed —
  memory accounting and budget eviction derive bytes from active cooked states. The remaining cooked budget order
  queue, `forgotten_readings` and eviction counter are controller scheduling state, not answer caches.
- **workspace identity tables moved to Salsa**: `WorkspaceIdentityInput` publishes `order`, `sequence`,
  `next_sequence`, `by_path`/`by_id` FileId tables as one immutable `WorkspaceIdentity` value (host updated on
  `register_file_id` / `insert_at`); `file_id_of`, `path_of`, `resolve`, `the_reading_for`, summary order iteration,
  memory accounting and `visible_declarations_upto` read it through the snapshot. The ProjectIndex fields
  `order` / `sequence` / `next_sequence` / `file_ids` are deleted. The maps inside `WorkspaceIdentity` are shared
  `Arc`s copied lazily only for the touched table when the host publishes a new identity value.
- **refinement request is explicit result**: `ProjectIndex::refinement_misses(name, visible_from)` is a pure
  result; `ask_for_refinement`, `take_refinement_asks` and the `ProjectIndex.refinement_asks` Mutex are deleted.
  `Session::definition` / `Session::definitions` call `want_refinement` for those paths after a qualified
  `NotDeclaredHere`. The pump no longer drains a ProjectIndex queue. Session-facing callers use the public
  `Session::definition_by_name` / `definitions_by_name` / `kind_of_by_name` facade, which collects
  `refinement_misses` into `want_refinement`; direct `ProjectIndex` lookups remain pure/no-queue (internal
  sema/index helpers use the pure path).

- **answered-guard bundle memo removed**: `AnsweredGuardsInput`/`Value`/`Entry`, host storage, install/read helpers
  and the session's pre-collection/install pass are deleted; guard checks call pure `visibility_at` → `macros_at`.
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
- answered-guard bundle cache also removed: `certain_declarations` now checks each guard through
  `a_guard_is_taken` → `visibility_at` → pure `macros_at` (Salsa memoized per file/offset); session/semantic no
  longer pre-collects questions or installs an answered-guard map. `answered_guards` host storage,
  `AnsweredGuardsInput`/`Value`/`Entry`, `put_answered_guards`, `answered_guards_of` and `install_answered_guards`
  are deleted, and `a_guard_is_taken` no longer accepts an answered-map override.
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
- controller scheduling state remains in `ProjectIndex`: `cooked_budget`, `cooked_order`, `cooked_evictions`,
  `forgotten_readings`, `walking`, `synthetic_facts`, `view_paths`; these are queues/scheduling/request arenas rather
  than query answers. `refinement_asks` is deleted (Session now calls `want_refinement` from explicit results).

## Step 4 started: database-snapshot request path

**Status: the code below exists but is not an acceptable completed design.** It was written against a dormant Salsa
host (the Session and ProjectIndex used different hosts), and the `from_snapshot` helpers it relies on are W1–W6 of
[the workaround ledger](salsa-redesign-review.md). Do not extend these helpers; remove them in the redesign order.

- `CppSnapshot::file_id_for_path` / `view_of` / `view` read the published identity and rendering inputs without a
  Session read lock; `parsed_rendering` supplies the `FileView`.
- `outline_of_view(&FileView)` is the pure outline computation (the Session method delegates to it).
- `AnalysisState::query_snapshot` runs a request closure from a Salsa snapshot on the compute pool without acquiring
  `AnalysisState.inner`; `snapshot_database_query` adds the same cancellation handling as `snapshot_query`.
- `textDocument/documentSymbol` tries this snapshot path first. If no published rendering is available it falls back
  to the existing Session query path, preserving the old cook-on-request contract while the warm path no longer
  waits on the Session read lock.
- `CppSnapshot` now also exposes the VFS-shaped source (`file`), `written_file` and `folding_ranges`, plus
  `selection_chain_of_view` as a free function. `textDocument/foldingRange` and `textDocument/selectionRange` use
  the same snapshot-first/fallback pattern.
- `FormatterInput` publishes the configured formatter program from the update boundary; `CppSnapshot` reads it
  through `formatting_formatter`. `textDocument/formatting` and `rangeFormatting` read text + formatter from the
  snapshot first and fall back to the Session path when no snapshot input is published.
- `CppSnapshot::inactive_regions` reads exact inactive spans from the published rendering; the inactive-regions
  publisher checks the snapshot first and only takes the Session read lock when it must ask for a missing rendering.
- `CppSnapshot::summary` and `module_interfaces` expose published summary/include facts and the pure interface-unit
  map. `module_imports_from_snapshot` maps module import names to file links purely; `textDocument/documentLink`
  uses this snapshot path, falling back to Session only when a module import needs the file-system module scanner.
- A transient `ProjectIndex::from_snapshot` (backed by a private host snapshot copy) lets pure index queries run
  from a request snapshot; `CppSnapshot::symbols_matching` uses it for `workspace/symbol`, with placement from
  snapshot sources and fallback to Session when the read index cannot answer.
- Snapshot definition helpers (`definition_by_name`, `definition_parts`, `all_summaries`) feed snapshot versions of
  `typeHierarchy/supertypes` and `subtypes`; `CppSnapshot::definitions_at` runs `definitions_across_files` over the
  transient snapshot index and snapshot views, so `prepareTypeHierarchy` also takes the snapshot path first.
- `textDocument/implementation` scans snapshot summaries/definitions through `CppSnapshot::definitions_at` and
  `all_summaries`; its response locations are positioned from snapshot sources, with the old Session path as fallback.
- `textDocument/documentHighlight` answers local-variable highlights from the snapshot view; symbol highlights
  (which need the Session reference pipeline) still fall back to the Session path.
- `CodeLensConfigInput` publishes the `codeLens.enable` setting from the update boundary; the code-lens anchor
  list reads snapshot view/summary/source + that setting. Lens resolve now runs `places_of_in_snapshot` over
  snapshot summaries/references and converts locations from snapshot sources; missing/unknown cases fall back.
- `callHierarchy/prepare` and `callHierarchy/outgoingCalls` use `CppSnapshot::definitions_at` plus snapshot
  `returns_spelling_of`/sources. `incomingCalls` now answers global/free functions from snapshot name-level
  references and snapshot views; class-scoped names still use the Session reference pipeline.
- The transient snapshot `ProjectIndex` now inherits the published default-macros table, and
  `CppSnapshot::with_read_index` exposes a scoped call for index-level query helpers without returning the transient
  facade.
- Snapshot name-level reference search exists for global/free symbols (no enclosing-class filter): it resolves
  declarations via `definitions_at`, searches through `with_read_index`, and filters function locals from snapshot
  views. `documentHighlight` uses it when the cursor is not in a class; class-scoped symbol highlights still fall back.
- `CppSnapshot::symbol_references_of` runs the index symbol-reference query with a snapshot-backed `FileProvider`
  (Mutex-wrapped snapshot because Salsa's database clone is not `Sync`). `textDocument/references` uses a snapshot
  fast path for non-macro symbols, including class-scoped ones where snapshot `type_at` resolves the receiver.
  `CppSnapshot::macro_references_at_written` answers macro references from the same snapshot provider, so the
  normal references request no longer needs the Session read on the snapshot path; cases with unread/unavailable
  files and unresolved/ambiguous `type_at` answers still fall back.
- `textDocument/typeDefinition` uses snapshot `type_at` + `definitions_by_name` for type/value queries. Snapshot
  `members_of` runs the pure member list + template substitution when Unreal generation is disabled; member-access
  type lookup therefore takes the snapshot path too. Unreal-generated members still fall back to Session.
- `textDocument/definition` has a guarded snapshot path for an unambiguous single declaration: includes, module
  imports, macro uses and documentation links still go to the Session path; ambiguous/narrowed/multi-candidate cases
  also fall back. `CppSnapshot::header_at` is the include check used by the guard.
- `CppSnapshot` carries `WorkspaceStatus` (root + pending count), published at the update boundary. The
  prepareRename pending notice now reads it from the snapshot without taking the Session lock. prepareRename's
  module/partition occurrence scan is a pure source helper and uses snapshot written tokens; symbol range preparation
  uses snapshot definitions/view. Macro rename preparation still falls back to Session. `textDocument/rename`
  now edits symbols (including locals) from the snapshot using snapshot status/root, definitions, and name-level
  references; macro renames now use snapshot macro references, snapshot status/root and snapshot sources too.
  Module/partition renames still use the Session edit path.
- `CppSnapshot::macro_signature_at` / `signatures_at` answer signature help (including documentation from
  snapshot written files) with the transient snapshot index. `textDocument/signatureHelp` now takes this path
  first; pending work or an unresolved signature falls back to Session.

## Migration inventory

| Domain | Current state | Next |
| --- | --- | --- |
| summaries | **done** — Salsa `FileSummaryInput` / `file_summary`; old map and borrowed accessors deleted | none |
| names | **done** — per-file Salsa postings, interned `NameKey`, workspace symbol search and visibility narrowing via Salsa; production `NameIndex` deleted | none |
| cooked readings | **done** — `CookedReadingInput` per `(path, program)` plus `CookedReadingsInput` per path for `Readings` metadata; `ProjectIndex.cooked` map and `cooked_bytes` removed; budget eviction deactivates inputs | remaining order queue / evictions counter are controller scheduling state |
| macro/visibility answers | **done** — pure Salsa queries for macro names/environments/states and full visibility walk; old macro/visibility/guard/answered-guard host caches deleted; guard checks use pure `visibility_at` → `macros_at` | none |
| definitions/types/members/completion | **all host answer memos removed** — definition, type, member-list, completion and answered-guard caches deleted; computations use pure visibility/macro/posting queries (some are recomputed directly, with dedicated higher-level tracked queries left as future optimization) | none for cache migration; optional higher-level tracked query optimization |
| visibility/unit closure inputs | **done** — `UnitClosuresInput`, root/default macros, module interfaces/overrides published as Salsa inputs; include-order/guard evaluation runs in pure visibility query | none |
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

## Known gap after the snapshot handler pass

A probe (`snapshot_queries_see_the_indexed_overlay_workspace`) showed that the new snapshot summary/identity readers are
dormant in the server until the Session and its ProjectIndex share the AnalysisState Salsa host: `Session::
attach_database` used to switch only the text/rendering host, while summary and identity publication stayed in the
Session's private host. Reattaching the index and enabling snapshots made the cpp_ls suite fail in 14 snapshot handler
cases (hangs/internal errors, e.g. code lens resolve, call/type hierarchy, definition and rename), so that activation
was reverted for now. Do not remove the Session RwLock until the host-sharing probe passes AND the full cpp_ls suite
stays green with snapshot fast paths actually active.

The reason to redo rather than patch this state is recorded in [the redesign review](salsa-redesign-review.md):
`CppDatabaseHost::from_snapshot` created another Salsa handle and a copied host facade on the request worker, and the
read methods still lock the controller host. Start with one shared host and pass the request `&CppSnapshot` through
the query layer; do not add another handle/copy to bridge the gap.

## Single-host construction (W1 done)

The shared host is now established at construction: `AnalysisState::build_session` calls
`Session::open_with_config_file_and_database`, and `Session::attach_database` is deleted. A request snapshot now sees
the indexed identities and summaries published by the writer (`snapshot_reads_see_the_indexed_overlay_workspace`).
The old snapshot-handler fast paths still contain W2–W6, but they are active again: the observed deadlock was
`CppDatabaseHost::put_default_macros` writing to a transient host even when the macro table was unchanged. It now
compares the value and skips that write; the full cpp_ls suite is green with snapshot handlers enabled. Do not delete
the outer Session `RwLock` yet.

## 2026-12-26 post-audit status

The code and evidence are in [salsa-migration-audit.md](salsa-migration-audit.md) (working-tree audit note) and the
migration report. Fixed since the audit: evicted-rendering liveness, Eq/backdating for 39 of 40 tracked queries,
content-based publication of the workspace tables, the immortal NameSetKey leak, snapshot line-index reuse,
default-macro publication moved out of read queries, duplicate workspace-id registration fast paths, and a
per-request snapshot FileProvider cache. Still open: first-registration WorkspaceIdentity COW, the remaining W6
host-lock read methods, the 13 snapshot_query fallbacks (hover/completion/inlay/semantic tokens/code action/
diagnostics/file context are still Session-only), and the outer W8 RwLock. Note that this document's older
"Step 4 started" sections below are historical and superseded by the review/audit.

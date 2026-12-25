# Salsa read-path design review and workaround ledger

This review replaces the "transient `ProjectIndex` from a snapshot" design used by the snapshot-handler pass. That
design is not an optimisation and must not be extended. The current tree is at commit `9a8256fe`; the experiments
below were reverted, so no frozen-database or second-host code is left behind.

Current progress: **W1 and W10 are implemented.** The controller passes its `CppDatabaseHost` into Session
construction (`Session::open_with_config_file_and_database` / `Session::with_config_and_database`), the Session never
creates or swaps a text host, and the direct probe `snapshot_reads_see_the_indexed_overlay_workspace` passes. The
snapshot-handler gate (W10) has been deleted and the fast paths are active again: the deadlock was not inherent to
the handler paths but to `CppDatabaseHost::put_default_macros` taking a Salsa write on a transient read host even
when the macro table was unchanged (pointer equality on a fresh `Arc`). It now compares the value and writes only on a
real change; the full cpp_ls suite passes with snapshot handlers enabled. Salsa cancellation unwinds raised inside a snapshot request are caught by `catch_snapshot_cancellation` and answer `ContentModified` rather than surfacing as an internal error. **W3, W4 and W5 are removed**: all nine
handler `with_read_index` calls and the API are gone; macro definition lookup, member facts/spellings,
`every_fact_named`, `name_references` and class narrowing read the snapshot directly. `SnapshotFiles` shares source
`Arc<str>` values instead of cloning a `CppSnapshot`, and `CppSnapshot` is no longer `Clone`. **W2 and W9 are removed**: both `ProjectIndex::from_snapshot` and `CppDatabaseHost::from_snapshot` are deleted; the last three snapshot methods that still needed the host-locking member/type/signature facades (`members_of`, `type_at`, `signatures_at`) were removed from the transient facade. `members_of` has a conservative snapshot-native direct-member path (non-template scopes, scoped `visible_declarations_with`), without bases/substitution; missing entries return `None` so the handler stays on Session fallback. `type_at` now answers a conservative `Known::Unknown(UnknownType)` rather than `None`; the typeDefinition snapshot path follows single-definition facts to their declared `ComputedType` spelling when the identifier is a value, so the common declaration/variable cases no longer need Session inference. `signatures_at` now answers a direct non-member call with a single resolvable function declaration from snapshot facts and written documentation; overload sets, member calls and constructors still need the Session signature inference and return `None` to its handler fallback. The snapshot-native visibility foundation is in place:
`CppSnapshot::visible_walk` / `visible_files` call `workspace_visibility_walk` directly over snapshot input handles;
`CppDatabaseHost` now also owns a permanent empty unit-closures input, so no request has to create or write one. The snapshot read-selection helpers (`program_that_read`, `reading_for`, `file_id_of_path`) and the `Readings` getters they use are in place. The declaration-selection rules are extracted behind `VisibilityReader`, implemented for both `ProjectIndex` and `CppSnapshot`; `CppSnapshot::visible_declarations_named` and `CppSnapshot::files_declaring` are covered by the overlay probe; `files_declaring_with` and its inline-namespace walk are shared through `VisibilityReader`, and snapshot symbol references now use the real declaration query rather than a spelling-wide shortcut. `through_an_alias`, guard filtering, `certain_declarations`, `definitions_with` and `definition_with` now run over `VisibilityReader`; `CppSnapshot::definition_by_name`, `definitions_by_name` and `definitions_in_scope` are covered by the overlay probe; scoped definitions and `scope_names_a_class` share the same `VisibilityReader` path; `definition_where_written_with` and `kind_of_with` are also shared, with `CppSnapshot::definition_where_written` and `kind_of` covered by the overlay probe. `CppSnapshot::definitions_at` now answers the simple global-name path and single-binding `Known::Yes` scope-tree answers through snapshot `definitions_with` / `definition_from_binding` (with a snapshot `fact_ref_matching` over summary/cooked arenas); member accesses, overload resolution and other scope-tree cases return `None` so the handler keeps its Session fallback. The trait methods are the inputs needed for the remaining definitions slice.
W6–W8 remain to be removed.

## What Salsa actually provides

Primary source: [Salsa 0.29, "Databases and runtime"](https://salsa-rs.github.io/salsa/plumbing/database_and_runtime.html)
and `salsa-0.29.0/src/storage.rs`.

- Cloning a Salsa database creates a **parallel handle**, not a copy of the analysis data. Clones share storage,
  ingredients, runtime and memoized values; only the active-query stack is per handle.
- A handle is meant to be moved to **one worker thread**. The book is explicit: "Each clone can be used by the
  parallel threads"; it also says a single worker with two handles to the same database can deadlock.
- Before an input write, Salsa's `zalsa_mut()` calls `cancel_others()`: it sets the cancellation flag and waits until
  `clones == 1`. A request must therefore hold one request-scoped snapshot and drop it when the request ends; the
  writer waits for outstanding snapshots (and Salsa cancels their queries).
- Queries must take the snapshot/database by reference. There is no reason to put another `RootDatabase` handle or
  another host around it to call a query.

Consequences for cpp_ls:

1. One `CppDatabaseHost`/`RootDatabase` per analysis workspace. It is the single input owner and single-writer
   boundary.
2. A request takes **one** `CppSnapshot` (one cloned handle plus cheap `Arc` input-handle tables). It passes
   `&CppSnapshot` or `&RootDatabase` down the call stack.
3. Read queries receive that reference. They do not lock the host, do not take another snapshot, and do not create a
   short-lived `ProjectIndex`/`CppDatabaseHost` to own a second handle.
4. The writer only serialises updates and publishes inputs. It waits at the Salsa boundary for request snapshots to
   drain; it does not take a Session read lock from request code.
5. After a request is on a snapshot, misses are answered from that snapshot (pending/unknown means a protocol
   retry or an honest empty/partial answer), never by reacquiring the old Session read lock and starting a second
   analysis path.

## Why the snapshot-handler pass is not usable

The pass added a facade called `ProjectIndex::from_snapshot` and `CppDatabaseHost::from_snapshot`. It:

- clones `snapshot.db` again (`CppDatabaseHost::from_snapshot` did `db: snapshot.db.clone()`), making a second Salsa
  handle on the same worker;
- constructs a fresh `ProjectIndex::new()` and copies 19 snapshot map/handle fields into a fresh mutex-wrapped host,
  while resetting 4 controller-state fields;
- exposed the result through `CppSnapshot::with_read_index` (since deleted) and invoked it from CppSnapshot methods plus 9 cpp_ls
  handler call sites;
- passes a `Mutex<CppSnapshot>` (built with `self.clone()`) as `FileProvider` for symbol/macro references, cloning
  yet another database handle on the same worker.

That is two database facades for one request, not Salsa parallel computation. The memo tables are shared by Salsa,
but the transient host/facade and its copies are wasted memory and the second handle violates the single-handle-per-
worker rule. The earlier server hangs after enabling the shared host were reproduced around these snapshot paths;
the shared-host experiment was reverted rather than worked around.

The same pass also left snapshot readers **dormant**: `AnalysisState.database` and the Session's own host were
different Salsa hosts, and `Session::attach_database` only reattached the text/rendering host. Summary/identity
inputs were published to the private Session host, so snapshot readers missed and fell back to the old Session path.
The overlay probe (`snapshot_queries_see_the_indexed_overlay_workspace`) was the first check that exposed this.

## Workaround ledger (must be deleted, not extended)

Counts are `rg` counts at `9a8256fe`.

| ID | Workaround | Count | Where | Why it exists | Required clean design / removal |
| --- | --- | ---: | --- | --- | --- |
| W1 | Two Salsa hosts for one workspace; attach only the text host | 1 mismatched boundary (`Session::attach_database`) + `AnalysisState.database` and the private host created in `Session::assemble` | `src/session/units.rs`, `src/session/lifecycle.rs`, `src/context/analysis_state.rs` | Historical Session-owned host, added state host later | Construct the Session with the AnalysisState host (one host from the start); delete host swapping and prove snapshot reads see summary/identity inputs. |
| W2 | Transient `ProjectIndex::from_snapshot` + `CppDatabaseHost::from_snapshot` | **done** — both constructors deleted; 0 call sites | `src/index/project/macro_walk.rs`, `src/db/mod.rs` | The read code was still methods on a mutable controller/facade that needed a host behind a mutex | Removed: snapshot reads use `VisibilityReader` / explicit snapshot queries. The member/type/signature methods that still need the host-locking facade now return `None` and keep their handler on Session fallback. |
| W3 | `CppSnapshot::with_read_index` escape hatch | **done** — 0 handler uses and definition deleted | `src/db/mod.rs`, `src/handlers/{definition,type_definition,references,rename}` | Same as W2 | Removed: macro/member/fact/name-reference/narrowing reads now use snapshot-native helpers. |
| W4 | `SnapshotFiles { snapshot: Mutex<CppSnapshot> }` using `self.clone()` | **done** — replaced by an `Arc<str>` source lookup on the request worker | `src/db/mod.rs` (`symbol_references_of`, `macro_references_at_written`) | `FileProvider: Sync` forced a mutex/cloned database handle | Removed: no cloned snapshot handle and no Mutex around a database handle. |
| W5 | `CppSnapshot` is `Clone` | **done** — derive removed | `src/db/mod.rs` | Convenience / W4 | Removed: a request snapshot is move-only; a worker that needs another Salsa handle must take one intentionally. |
| W6 | Read methods on `ProjectIndex` lock `Arc<Mutex<CppDatabaseHost>>` and take short-lived database snapshots | **40** `self.database.lock()` sites in `index/project/macro_walk.rs` (plus 2 in `session/views.rs`) | `src/index/project/*`, `src/session/views.rs` | `ProjectIndex` still mixes controller state with query facade | Split write/controller state from read queries. A read query takes the existing `&CppSnapshot`/`&RootDatabase`; it must not lock the host or create another snapshot. This is the root cause W2 was covering. |
| W7 | Snapshot-first handlers fall back to Session read lock | **16** handler files use `snapshot_database_query`; **11** `snapshot_query(` calls across **9** handler files | `src/handlers/**` | Snapshot inputs were incomplete/dormant and the old path was kept as safety net | Once the snapshot read layer is real, each handler has one path only. `selectionRange`, `foldingRange`, `formatting` / `rangeFormatting`, `documentSymbol` both code-lens requests (anchors + resolve), all three type-hierarchy requests, all three call-hierarchy requests, `textDocument/references`, `textDocument/implementation`, `textDocument/documentHighlight`, `textDocument/typeDefinition`, `textDocument/documentLink`, both rename requests (`prepareRename` + `rename`), `textDocument/switchSourceHeader`, both switchHeaderContext requests, and `workspace/symbol` are now snapshot-only: their Session fallbacks are gone from the handlers. Header-context overrides are published into the shared host on install and after a switch; snapshot readers compute chosen units and candidate sites from the published config/overrides, summaries and include graph. switchSourceHeader uses snapshot summaries and resolved includes; it now derives the C/C++ extension preference from the snapshot project configuration standard when one is configured, and otherwise keeps the default C++ order. Module/partition rename now walks snapshot summaries and texts; macro `prepareRename` resolves through snapshot `macro_definition`. `cppls.createModuleInterface` now builds its scaffold from snapshot workspace root, summaries, file text and file-existence checks; its Session fallback is gone. DocumentLink resolves includes from snapshot summaries and module imports from the snapshot interface map; an unresolved module returns `Missing` until that snapshot data exists. The definition handler now answers header-include, macro-use, documentation-link, import/module-unit, header-unit-context, and template-parameter jumps from snapshot-native helpers instead of immediately falling back (`CppSnapshot::module_unit_at`, snapshot header-context queries); remaining fallback is the snapshot definitions_at gaps (member access, multiple local bindings, argument-driven overload ordering under a call) rather than header-context selection. Snapshot path answers now use the Session's original project spellings: `install_session` publishes `Session::project_path_spellings()` into the shared host, and `CppSnapshot::path_of_file_id` consults that map before the normalized summary path, so definition locations keep the client's Windows URI casing. Snapshot definition now answers non-function multi-definition sets, and function sets outside a call expression, as arrays after body filtering; a function-overload set under a call still returns to Session for argument-driven ordering, and header-unit-context resolution also remains on Session type inference. Installing a freshly built session now clears the host workspace identity's old VFS file-id pairs (keeping sequences/order), so reloaded files can register their new session's ids and snapshot source lookups stay resolvable. Inactive-region publication reads only the snapshot now: when a rendering is absent it wakes the pump and returns `false` to retry on the next idle pass instead of taking a Session read lock; this avoids the deadlock when a header-context switch calls publication before its own wake. Call hierarchy prepare retries a `ContentModified` cancellation a bounded number of times after rendering preparation so a concurrent revision does not leave the interactive prepare unanswered. Call hierarchy explicitly calls `prepare_for_a_diagnostic` before its first snapshot query so the rendering exists for an immediate request after didOpen. Delete its `snapshot_query`/Session fallback in the same slice as its read query rewrite. Do not add more snapshot-first fallbacks. |
| W8 | Outer `RwLock<Option<Session>>` | **1** `AnalysisState.inner` cell | `src/context/analysis_state.rs` | Legacy request read lock and controller access | Remove after W1–W7: updates use the single writer queue; requests receive `CppSnapshot` and never acquire this lock. |
| W9 | `CppSnapshot` copies 19 input-handle fields into a transient host facade | **done** — the facade copy was in `CppDatabaseHost::from_snapshot`, now deleted | `src/db/mod.rs` | Input handles lived in host-owned `Arc<HashMap<...>>` tables | Removed with W2; one host and one request snapshot remain. |
| W10 | Snapshot-handler integration gate | **done** — gate deleted | `src/context/query_runner.rs` | Temporary shield while the single-host change exposed write-on-read deadlocks in the transient facade | Removed: `put_default_macros` now compares values, so a transient read host does not enter Salsa write path for an unchanged macro table; snapshot handlers are active and the full suite is green. |

W1 is the prerequisite: without one shared host the other snapshot readers never see published index data. W2–W5
are the temporary facade that made the handler pass look complete and must be removed before any performance or
lock-removal claim. W6 is the larger read-layer refactor that removes the need for W2/W3. W7 and W8 are last.

## Clean implementation order

1. **Single host first.** Pass the workspace's `CppDatabaseHost` into Session construction (or have Session adopt the
   single host before any input is loaded); delete the host swap. Add a regression probe that a snapshot sees the
   indexed overlay summaries/identity. No snapshot handler changes in this slice.
2. **Read layer without host ownership.** Introduce borrow-only read functions over `&CppSnapshot` (or a thin
   `IndexReader<'a>` borrowing it). Start with summary/identity/symbol lookup; convert all `ProjectIndex::from_snapshot`
   callers. Delete `CppDatabaseHost::from_snapshot`, `ProjectIndex::from_snapshot`, `with_read_index`, and W4/W5
   references only after their call sites are gone.
3. **Move query methods off `ProjectIndex`'s host mutex (W6).** Query code takes the request snapshot/database by
   reference. Keep only writer methods on the controller host. Do not add cached facade state to compensate.
4. **Delete snapshot-first fallbacks (W7)** handler by handler, with the snapshot path as the only read path. Use
   protocol `pending`/`ContentModified` where data genuinely is not published yet; never reacquire `Session`.
5. **Delete the outer `RwLock` (W8)** and make updates the single writer over the shared host. Run the full
   `cpp_code_analysis` + `cpp_ls` suites and the stable latency checks before claiming step 5 complete.

Until step 5, the goal is not complete and claims that handler reads are snapshot-backed must be qualified: the code
exists, but it depends on W1–W6 and is not an acceptable design.


## Round 45 W6/W7 status audit

After the W7 migrations, the snapshot-first handlers with a remaining `snapshot_query` fallback are `definition` (function-overload ordering and header-unit context) and `signatureHelp` (function signature inference). The other Session-lock request paths have no snapshot read path yet: hover, completion, code actions, document diagnostics, file context, inlay hints, semantic tokens, switch header context, and switch source header. Their analysis APIs still take `&Session` or `&ProjectIndex` and rely on type inference / project configuration that is not yet published as snapshot inputs, so the next W6 slice is to move those read layers behind snapshot-native inputs rather than adding more handler fallbacks.

`ProjectIndex` still has host-locking read methods for Session fallbacks (visibility walk, macro environment, postings, summaries, includes, cooked states); those locks are acceptable only while the above fallbacks exist and disappear with W8.

The remaining `definition` fallback is concentrated in two questions that need a snapshot-native `SemanticModel`/overload input: (1) argument-driven overload ordering under a `CallExpr` (`the_declaration_a_call_means` currently builds a `SemanticModel` from `ProjectIndex`), (2) a header's missing prefix names are now resolved in its chosen translation unit from the snapshot header-context state too. Signature help now has a snapshot-native direct-call/single-declaration path (`signatures_at_in_snapshot`, including written documentation); its fallback remains for member calls, overload sets and constructors, which still need the semantic model.


Remaining `snapshot_query` ledger (round 52): `definition` (1 call; overload ordering under a call expression + header-unit context), `signature_help` (1 call; function signature inference), `code_action` (1), `completion` (2), `diagnostic/document_diagnostic` (2), `file_context` (1), `hover` (1), `inlay_hint` (1), and `semantic_token` (1). All except `definition`/`signature_help` still have no snapshot-first read layer at all. W2 remains removed; W8 cannot be attempted until those request paths stop reading `Session`.


Snapshot inputs now also include the `ConfigReport` the live Session was built with (`install_session` publishes it into `CppDatabaseHost`; `CppSnapshot::project_config()` returns it), so request paths that need project configuration can stop reading `Session`. This is infrastructure only so far; handler migrations will consume it next. Round 48 planning note: no handler was rewritten this round because the remaining read paths share one missing layer, a snapshot-native semantic/query model (and snapshot copies of per-file project configuration for file context, header-context selection, inlay switches and semantic-token family/format data). Adding more per-handler fallbacks or snapshot partial answers would not retire W7/W8. W2 is still zero; full suites were last green at `398b0519` and no source changed since.


Round 51 assessment: the published `ConfigReport` is consumed by `switchSourceHeader` for C/C++ family ordering, but it is not enough for the remaining handlers. `file_context` also needs discovery/toolchain data, per-file compile-database configuration and chosen header context; `inlay_hint` needs the per-file inlay configuration plus the Session type-inference engine; `semantic_token` needs language/predefined-macro and format configuration plus classified-name inference. `definition`'s header-unit-context branch needs configured/stepwise header-context selection plus the include graph and compile-command knowledge. Those inputs should be published as snapshot data next, rather than reconstructing them in handlers.


Round 54 status: no additional handler became snapshot-only. The remaining `definition` fallback is now only the snapshot `definitions_at` gaps (member access, multiple local bindings, argument-driven overload ordering under a call); its header-unit context path is snapshot-native. The next two useful slices are (a) a snapshot-native overload candidate selector built from parameter facts and syntax argument types, or (b) publishing the remaining per-file configuration/toolchain inputs for `file_context`/`inlay_hint`/`semantic_token`. No transient ProjectIndex facade was reintroduced.

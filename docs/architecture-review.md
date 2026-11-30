# Architecture review: cooked readings, checks, and the edit path

This review follows the `test_module` and Neovim `channel.c` investigations. It records what the codebase does
today, which invariants are broken, and a phased plan. The subject is not one bug: it is the boundary between a
file's **raw summary** and its **cooked reading**, and which layer is allowed to answer a query from which one.

## 1. Executive summary

The analysis has two readings of a file:

```text
raw summary      the file's own text, macros unexpanded
cooked reading   the compiler's view: includes, directives and macros applied
```

Both are necessary. A macro definition, an `#include` edge and an inactive branch belong to the raw text; a type
written by a macro, a namespace opened by a macro and the declarations of an included header belong to the cooked
reading. The current code frequently lets **availability decide the reading** instead of the question:

```text
cooked reading present  -> answer from it
cooked reading absent   -> silently answer from the raw summary
```

That fallback is what made Neovim's `Array` disappear:

```c
typedef kvec_t(Object) Array;   // defs.h
```

`Array` is a typedef of a macro invocation. The raw summary has no `Array` fact; the cooked reading does. Once a
re-keyed summary dropped the cooked reading and the session kept its "already asked to cook" mark, the pump never
built it again. The index then saw only unrelated `Array` variables in `winnt.h`/`apiset.h`, answered
`Unknown(ConditionalCompilation)`, and the semantic layer emitted no token. The result was a white `Array`.

The recent fixes are **containment**, not the final architecture:

| Commit | What it closed | What remains |
| --- | --- | --- |
| `f74802a9` | removed the 512-entry cooked cap; checks read cooked declarations; cook invalidates the diagnostics memo | unbounded cooked memory; only two checks migrated; no cooked-closure gate |
| `9e479b5e` | hover waits for an edited file's replacement cooked reading | completion/semantic/inlay use their own provisional paths |
| `b802b12a` | a re-keyed summary records dropped readings and clears the session's "asked" marks | the underlying summary re-key remains heuristic and can be expensive |

## 1.1 Implementation status

The first three phases have started; the plan below is kept as the contract, not as a claim that all of it is done.

| Item | Status | Commit |
| --- | --- | --- |
| P1 explicit declaration sources | **Done** — `Raw`/`Cooked`/`Required`; checks migrated; borrow-based findings | `0e05fb5a` |
| P2 open-file program/closure schedule | **Done** — focused first, then every other open document, one program per idle turn; background tabs wait 10 s and are deferred by any edit | `f89885b7` |
| P3 cooked byte budget | **Done** — 256 MB default, byte-accounted eviction, forgotten-reading asks, metrics | `c097e612` |
| P3 soak/regression | **Done for the cache mechanics** — 64-file budget test, macro-typedef edit regression and protocol semantic-token test | `768a0835`, `959c002e` |
| P3 configuration | **Done** — `[index] cooked_budget_mb` in `.cppls.toml`; zero is rejected with a warning | `a87e0969` |
| P6 structural fallbacks | **Done** — signatures, argument-count candidates and missing-include parameter types use the synthetic declaration | this change |
| P4 cooked-closure diagnostics gate | **Pending** | — |
| P5 unified request readiness | **Done** — `ReadPurpose`/`Readiness`; requests are read-only; hover/completion/semantic/inlay state their policy | `f89885b7` |

## 2. What is wrong today

### 2.1 Checks do not share one declaration contract

`CheckContext` now has:

```rust
pub fn declarations(&self) -> &[DeclFact] {
    self.cooked.unwrap_or(&self.summary.declarations)
}
```

But only `missing-include` and `unresolved-type` use it. These checks still read raw declarations directly:

- `assign_type_check`
- `concept_not_satisfied`
- `redefinition`
- `pure_virtual_not_overridden`
- `undefined_field`
- `unused`
- `ue_specifier`
- `use_after_free` (partially)

Some of them genuinely need raw text (macro definitions, include facts, condition guards). The problem is that
there is no explicit contract; each rule decides. A fix applied to one rule does not protect the next one, which is
exactly how the same bug family reappears.

The eventual API should distinguish:

```text
context.raw()       facts about the written text
context.cooked()    facts the compiler would see
context.declarations(purpose)
```

and a check should have to state which one it is asking for. Silent `unwrap_or(raw)` hides a missing reading.

### 2.2 `is_closure_ready` means "summaries are read", not "checks are trustworthy"

`Session::is_closure_ready` asks whether every unconditional file in the closure has a **summary**. A file can have
a summary and no cooked reading. Diagnostics then run checks while their cooked facts are absent:

```text
is_closure_ready = true
cooked readings  = missing
        |
        v
raw fallback in checks
        |
        v
missing-include / unresolved-type false positives
```

The new `declaration_revision` in the diagnostics memo makes a cook invalidate the memo, so the final answer can
recover. It does not stop the provisional wrong answer from being published first. In the direct protocol probe on
`channel.c`, the `Dict` false positive existed at 20 seconds and disappeared by 45 seconds. That is better than the
old permanent answer, but still not a correct readiness gate.

### 2.3 The full unit read is now scheduled for open files

`want_the_closure_cooked` still covers a file's direct includes and only a bounded number of levels beyond them
(64 and 24). That is the fast first answer for headers.

The server's focused-program read at load uses the three-phase `gather_a_unit_read` / `read_the_program` /
`commit_a_program` path, and the schedule now walks **all open documents**, focused first and then the others one
per idle turn. The focused file and a module dependency wait one second after typing stops; a **background tab waits
ten seconds**, and any edit or focus change resets that clock. A program read captures the session revision and its
commit is discarded when the revision moved, so a read already in flight cannot file a stale closure. The chosen root
and priority are in the server log.

What remains is the non-open file and `Session::advance`'s direct unit path; neither is needed for an open editor
buffer, and the depth fast path remains a latency optimization rather than the only answer.

### 2.4 The cooked cap is now a byte budget

`MAX_COOKED_FILES` and its LRU were deleted, then P3 added a **256 MB byte budget** with insertion-order eviction,
byte accounting, eviction metrics and the forgotten-reading handshake. A miss is a re-cook rather than a raw
fallback, so correctness no longer depends on an entry surviving.

The earlier program-read measurements remain the warning:

```text
8 files opened    951 MB private
19 files opened 5 037 MB private
```

Those numbers came mainly from whole-program reads, not only cooked declarations, so they are not a direct
prediction. They are a warning that the byte budget needs the same kind of measurement; the 64-file budget test now
pins the mechanics.

### 2.5 Diagnostics memo invalidation is global

`the_state_of_a_pull` now includes `ProjectIndex::declaration_revision()`. That is a global counter: any file's
cook invalidates the memo for every file. It fixes the stale-retry bug, but a large edit wave will re-run many
pulls that did not change. The key should be per file and per relevant closure:

```text
file's summary key
file's cooked reading epoch
closure's cooked reading epoch
configuration / rule set
```

### 2.6 The declaration-source contract is now explicit

P1 added `DeclarationSource::{Raw,Cooked,Required}` and migrated every declaration-reading check. `Required` checks
withhold when there is no cooked reading instead of silently reading the raw summary. `CheckContext` now stores
findings in a `RefCell`, so a check can iterate borrowed declarations and add a finding without cloning the list.

The remaining work in this area is policy, not borrow mechanics: the `Cooked` source is still a deliberate
best-available fallback for non-type questions, and each check must be reviewed for whether it should be `Cooked` or
`Required` as the type surface grows.

### 2.7 A summary re-key can still drop cooked state

`b802b12a` fixed the permanent loss: a re-keyed summary dropped its cooked readings, but `cooked_or_wanted` still
contained the path, so `want_the_closure_cooked` skipped it. The index now records dropped readings and the session
clears the asks in both the insert path and the closure pass.

The remaining question is **why the summary was re-keyed at all on an editing path**. The current answer is
defensive. If this happens routinely, every edit can throw away cooked readings and re-cook them; that needs a
measurement and, if avoidable, a structural fix rather than another compensating set.

### 2.8 Request readiness is one contract now

`AnalysisState::wait_for_a_readable(path, purpose, budget, cancel)` and `ReadPurpose`/`Readiness` are the one table
the read handlers share:

| Request | Wait | Not ready |
| --- | --- | --- |
| hover | bounded wait for the unconditional closure and this file's cooked reading | answer provisionally from what is there |
| completion | no wait; only the file's summary is checked | `isIncomplete: true`, client re-asks |
| semantic tokens | no wait; the file and closure summaries are checked | `null`, refreshed after a drain |
| inlay hints | no wait | provisional list, refreshed after a drain |

No branch takes the write lock, calls `catch_up`, `prepare` or `cook`. Hover used to do `prepare_for_a_read` +
`catch_up`, which meant a read request could build the index; those calls are gone, and `didOpen`/the update queue/pump
own that work. The protocol-level test
`a_macro_declared_type_survives_a_body_edit_over_the_protocol` exercises the hover/Array shape through the same
readiness path.

Diagnostics are a different question: they can still publish provisional findings before the cooked closure exists.
That is P4, not the read contract.

### 2.9 The signature fallback now uses the parser, not a comma walk

The fallback signature (a declaration whose rendering is not built) used to split a tidied parameter list on
top-level commas. That is a text parser beside a CST, and it was vulnerable to comparisons inside default arguments,
nested template brackets, function-pointer parameter lists and macro-generated parameters.

P6 replaced it with `sema::call_syntax::parameters_in_a_written_list`, which parses one synthetic declaration —
`void __hint(…);` — and returns the parameter nodes and their spans. The helper has fixtures for
`bool ok = 1 < 2`, `std::map<int, int> values = {}` and `int (*callback)(int a, int b)`.

Other type-string scanners remain (`overload::a_type_without_its_name`, argument-count spellings). They are type
normalisation rather than parameter splitting, and the next one that grows a bracket walk should get the same
treatment.

### 2.10 Test and deployment gaps

- The real Neovim failure was not caught by the suite; it needed a protocol probe on a 482-file program.
- Nine tests are `#[ignore]`d, some for known correctness defects.
- The VSCode extension spawns a **bundled** server. During this investigation the extension was running a binary
  from before the fixes; code on disk was green while the editor was not. That is an operational failure mode, not
  a test failure.
- `docs/open-questions.md` and `docs/worklog.md` contain a large amount of historical evidence. Some entries are
  already fixed but are not marked as such; some current invariants are only in code comments.

## 3. Implementation plan

The plan is ordered so each phase removes a class of failure rather than one reproduction.

### Phase 0 — One deployable server

Goal: never diagnose code that the editor is not running.

- Add a release/version marker to the server and a startup log line with the binary path and hash.
- Make the VSCode/Zed/nvim packaging steps copy or verify the server artifact.
- Add a protocol smoke test that asserts the running server's build timestamp/hash.
- Document the exact binary used by each client in the editor setup section.

Acceptance:

```text
the server log names the same artifact the editor launched
the reported hash is the one built from the current checkout
```

### Phase 1 — One declaration contract — **done (`0e05fb5a`)**

Goal: make raw/cooked selection a query contract, not a fallback.

- Introduce a `FactSource` (or equivalent) used by `CheckContext`:
  ```text
  Raw        facts about the written text
  Cooked     facts of the compiler's reading
  Required   cooked, or refuse to answer
  ```
- Keep `summary` available for raw-only facts (`includes`, `macros`, guards).
- Migrate every declaration-reading check to state its source.
- For a `Required` check with no cooked reading, **withhold the finding** rather than silently reading raw.
- Add a lint/test that rejects new `context.summary.declarations` uses in type-oriented checks.
- Replace the per-pull `.to_vec()` copy by storing findings in a `RefCell` and calling `add` with `&self`; this is
  done, and the checks now iterate borrowed declarations without cloning them.

Acceptance:

- every check declares `Raw`, `Cooked` or `Required`;
- a file with a macro-declared typedef produces no `missing-include` or `unresolved-type` finding;
- no check clones a full declaration list per pull;
- tests pin both the missing-cooked and present-cooked cases.

### Phase 2 — Complete the cooked closure on the writer — **done**

Done: the server no longer disables focused-program reads after the initial load. The schedule walks focused first,
then every other open document, one program per idle turn. A focused file or module dependency is read after a one
second pause; a background tab only after **ten seconds** with no edits, and any edit/focus resets that clock. A
directive edit clears the edited root's unit; a body edit uses the per-file cook and does not pay for a program read.
The server logs the chosen root's priority and discards a commit whose session revision moved.

Remaining: wire `read_a_looked_at_unit` into `Session::advance` for batch/test callers, and decide whether the 64/24
depth fast path can be removed once the program read always covers the open file. Neither blocks an editor buffer:
the server pump schedules every open document.

Goal: stop depending on which files a request happened to name.

- Wire the unit-read path into the pump for the files a reader has open, using the existing `read_the_unit`
  preparation/commit split.
- Replace the two depth budgets with a single policy:
  - read the open file's translation unit once;
  - keep the per-file cook as a fast first answer for headers;
  - on a miss that requires a cooked declaration, ask the writer to read the unit, never cook from a read request.
- Record which program produced each cooked reading and make the "which reading" selection explicit in queries.
- Ensure a unit read is idempotent and does not re-cook a file for every open document.

Acceptance:

- an open `channel.c` has `defs.h`, `helpers.h.generated.h` and the generated `keysets_defs.h` facts available
  without a hover naming them;
- `Array` is classified after an edit even when the edit does not touch a directive;
- a test opens two files and asserts one unit read per root, not one per file.

### Phase 3 — Memory budget with correct misses — **done for the cache**

Done: a 256 MB default byte budget, insertion-order eviction, maintained byte accounting, an eviction counter,
`forgotten_readings` on every drop, and the session-side clearing of the "already asked to cook" marks in both the
insert path and the closure pass. `cooked` misses are re-cooked; they do not silently fall back to raw. The 64-file
population test pins the bound and the forgotten-path handshake.

Remaining: a resident-set measurement with repeated edits on a standard-library-heavy project (the mechanical bound
and forgotten-path handshake are tested). The budget is project-configurable with `[index] cooked_budget_mb`; a
value of `0` is rejected with a warning. The protocol test
`handshake::features::a_macro_declared_type_survives_a_body_edit_over_the_protocol` pins the end-to-end answer.

Goal: keep the 512-entry problem fixed without unbounded growth.

- Add a **byte** budget for the cooked map (and a separate budget for program readings).
- On eviction, record the path as "unread" and clear the same ask marks currently used by
  `ProjectIndex::take_forgotten_readings`.
- On a query that needs an evicted reading, ask the writer for a re-cook; do not fall back to raw for a
  cooked-required question.
- Add `cooked_bytes`, `cooked_files`, `cooked_hits`, `cooked_misses`, `cooked_recooks` to the memory report.
- Make the budget configurable; default it from the measured closure size, not from a hardcoded file count.
- Add a soak test with a large standard-library closure and a bounded resident set.

Acceptance:

- repeated edits of `channel.c` do not grow private bytes without bound;
- evicting a cooked reading never changes a type answer from `Type` to `Unknown` permanently;
- the memory report attributes the cooked map.

### Phase 4 — Diagnostics trust and memo scope

Goal: no provisional false findings on a healthy closure.

- Replace `is_closure_ready` in the checks gate with a **cooked-closure** condition, or with a per-check
  `Required` condition.
- Make the diagnostics state per file:
  ```text
  summary key
  cooked epoch for the file
  cooked epoch for the closure
  rule configuration
  ```
- If a `Required` check cannot run, publish `checks_withheld` (or no checks) and let the refresh publish the final
  answer; never publish the raw-fallback answer.
- Add a test that reads diagnostics before and after the closure cook and asserts the second answer is clean and
  the first is withheld, not wrong.

Acceptance:

- `channel.c` diagnostics are either withheld or correct; no intermediate `Dict` false positive;
- a cook that does not change another file's facts does not invalidate that file's memo.

### Phase 5 — Request readiness policy — **done**

Goal: one read-only contract for hover/completion/semantic/inlay.

`AnalysisState::wait_for_a_readable` and `ReadPurpose`/`Readiness` implement the table in §2.8. Hover no longer calls
`prepare_for_a_read` or `catch_up`; completion marks a list incomplete when the file's summary is not current;
semantic tokens return `null` when the closure is not ready; inlay hints are explicitly provisional and refreshed by
the pump.

Acceptance:

- no request path calls `catch_up`, `read_the_modules` or `cook`;
- `readiness_policies_are_the_ones_the_handlers_describe` pins the no-session states;
- the existing protocol fixtures for hover, completion, semantic tokens and inlay still pass.

### Phase 6 — Structural fallbacks instead of scanners — **done**

- The signature fallback now calls `sema::call_syntax::parameters_in_a_written_list`, one synthetic-declaration
  parse shared with `parameter_names_from_text`.
- `argument_count::the_callee_in` uses the same helper, with the whole-list ellipsis guard for the C-style `...`
  that the parser keeps as a token rather than a parameter.
- `missing_include::types_this_declaration_uses` uses it for parameter types, falling back to the old comma split only
  when the spelling cannot be parsed.
- `overload::parameters_in` uses it for ranking spellings, keeping the old walk as the fallback for a declaration the
  synthetic parse cannot read.
- Fixtures cover a comparison in a default argument, a template with a comma, a function-pointer parameter, and a
  C-style ellipsis.

### Phase 7 — Regression coverage and docs

- Add a real-project protocol test for the exact shape:
  ```text
  open a file whose type comes from a macro-generated typedef
  wait for the closure
  edit a function body
  assert the semantic token and the type survive
  ```
- Add the same fixture for hover, completion and diagnostics.
- Add a startup/memory test that keeps a large closure and edits repeatedly.
- Reconcile `docs/open-questions.md` and `docs/worklog.md` with the fixed/unfixed state; this review is the
  summary, not a replacement for the measured history.

## 4. Priority order

1. Phase 0 (deployment correctness) — otherwise every later result is unverifiable.
2. Phase 1 (declaration contract) — removes the recurring raw/cooked bug family.
3. Phase 2 (complete closure on the writer) — removes dependence on request order.
4. Phase 3 (memory budget) — makes the unbounded removal safe.
5. Phase 4 (diagnostics trust) — removes provisional false findings.
6. Phase 5 (request policy) — makes behavior consistent across clients.
7. Phase 6/7 — heuristic and coverage debt.

## 5. Explicit non-goals

- Reinstating a fixed cooked-file count. The problem was not the number; it was that a miss answered from the wrong
  reading.
- Putting catch-up or cooking into completion/hover/semantic/inlay requests. The writer owns index mutation.
- Making every request wait for the whole project. Readiness is closure-scoped and budgeted.
- Treating `activeParameter`, a diagnostics code, or a syntax token as a substitute for a declaration fact.

## 6. Verification gate

Every phase must pass:

```text
cargo test --release --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
```

and the protocol check on a real C project:

```text
open a file with a macro-generated typedef
wait until the closure is cooked
assert the type token and the hover
edit a function body
assert they return without a restart
assert diagnostics contain no missing-include for a typedef in an included header
```

The current checkout is at the containment stage: `f74802a9`, `9e479b5e`, `b802b12a`. This plan starts after those,
not before them.

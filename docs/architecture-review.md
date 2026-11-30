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

### 2.3 The full unit read is still outside the pump

`want_the_closure_cooked` covers a file's direct includes and only a bounded number of levels beyond them:

```text
COOK_ONE_LEVEL_FURTHER  64 files
COOK_TWO_LEVELS_FURTHER 24 files
```

The complete `read_the_unit`/`read_a_looked_at_unit` path exists, but `read_a_looked_at_unit` is explicitly not
wired into the pump. A declaration deeper than the budgeted levels is absent until some request names the file. On
a real project that produces answers that depend on which files happened to be opened first.

### 2.4 Removing the cooked cap made memory correctness depend on never evicting

`MAX_COOKED_FILES` and its LRU were deleted. The cooked map is now unbounded, and `Readings` already allows one
`CookedFile` per file per program. That buys correctness for `Array` but moves the failure mode to memory. The
codebase already has a measured precedent for this:

```text
8 files opened    951 MB private
19 files opened 5 037 MB private
```

Those numbers came mainly from whole-program reads, not only cooked declarations, so they are not a direct
prediction. They are a warning that "keep every reading" is not a viable end state.

The right model is not a fixed file count. It is:

```text
a byte budget for cooked readings
an eviction that marks the file as unread
a miss that rebuilds only the reading the question needs
```

Correctness must not depend on an entry having survived.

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

### 2.6 Migrated checks clone every declaration, every pull

`missing-include` and `unresolved-type` do:

```rust
let declarations = context.declarations().to_vec();
```

The clone exists because `context.add` needs `&mut CheckContext` while the declaration slice borrows it. It is two
copies of the file's facts on every diagnostics pull. On `channel.c` that is hundreds of `DeclFact` values, on
every keystroke. The context should split the borrowed facts from the mutable findings, or expose an iterator over
owned handles that does not clone the facts.

### 2.7 Raw/cooked state can be lost by a summary re-key, and the ask survives

`b802b12a` addressed the concrete failure: a re-keyed summary dropped its cooked readings, but
`cooked_or_wanted` still contained the path, so `want_the_closure_cooked` skipped it. The fix records dropped
readings in `ProjectIndex` and clears the asks in both the insert path and the closure pass.

The remaining question is **why the summary was re-keyed at all on a body edit**. The current answer is defensive
rather than explanatory. If this happens routinely, every edit can throw away cooked readings and re-cook
them. That needs a measurement and, if it is avoidable, a structural fix rather than another compensating set.

### 2.8 Request paths still have different readiness policies

The current state is intentionally uneven:

| Request | Readiness | On absence |
| --- | --- | --- |
| hover | waits for the closure, then waits for the edited file's cooked reading | may still answer from raw after the budget |
| semantic tokens | returns `null` until the closure's summaries are ready | client refreshes |
| completion | no closure wait; may return a provisional incomplete list | client re-asks |
| inlay hints | no cooked wait | may be empty until the next refresh |
| diagnostics | checks once summaries are ready | may publish provisional findings |

The rule "read requests must not write" is correct and should stay. The missing piece is a **read-only readiness
contract** that every request can state in one place, instead of each handler inventing its own wait.

### 2.9 String-level heuristics remain

The signature fallback parameter spans were implemented by splitting a tidied parameter list on top-level commas.
That is a text parser beside a CST. It is vulnerable to:

- `operator<` and comparisons inside default arguments;
- nested `>`/`>>` in template arguments;
- macro-generated parameters;
- comments and line continuations.

The codebase already has a synthetic-declaration parse (`parameter_names_from_text`) that can answer this shape
structurally. The fallback should reuse one CST-based helper, not grow another scanner.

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

### Phase 1 — One declaration contract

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
- Remove the `.to_vec()` in `missing-include` and `unresolved-type` by splitting `CheckContext` into borrowed facts
  and mutable findings (or a `RefCell<Vec<Finding>>` with a narrow API).

Acceptance:

- every check declares `Raw`, `Cooked` or `Required`;
- a file with a macro-declared typedef produces no `missing-include` or `unresolved-type` finding;
- no check clones a full declaration list per pull;
- tests pin both the missing-cooked and present-cooked cases.

### Phase 2 — Complete the cooked closure on the writer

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

### Phase 3 — Memory budget with correct misses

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

### Phase 5 — Request readiness policy

Goal: one read-only contract for hover/completion/semantic/inlay.

- Add `AnalysisState::wait_for_a_readable(path, purpose, budget)`:
  - summaries for the closure;
  - cooked reading for the current file;
  - no writes from a request.
- Define per request:
  ```text
  hover      waits; may answer from the current reading after the budget
  completion returns incomplete; client re-asks
  semantic   returns null until ready; refresh on drain
  inlay      returns current hints; refresh on drain
  diagnostics withheld until Required facts exist
  ```
- Keep module/interface queueing in the writer and `didOpen`/`didChange`; no request triggers a write.
- Add a protocol fixture that edits a file, immediately requests hover/semantic/completion and asserts the
  documented behavior for each, not only the final state.

Acceptance:

- no request path calls `catch_up`, `read_the_modules` or `cook` (grep test);
- an edit makes `Array` recover without a restart;
- the client receives a refresh after every cook that changes the answer.

### Phase 6 — Structural fallbacks instead of scanners

- Replace the signature fallback text splitter with the existing synthetic-declaration parse (or a shared CST
  helper).
- Audit other type-string rescans; where the CST can answer, prefer it.
- Keep `SmolStr` for stored spellings and avoid re-materialising type strings on every lookup.

Acceptance:

- signature spans are correct for `operator<`, nested templates and default arguments;
- no new hand-written type-string parser without a fixture.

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

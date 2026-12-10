# The compute executor

**Status: decided (2026-12-11).** This document is the contract for replacing the rayon index pool with one
CPU executor owned by the server. It is written before the code because the decision is about ownership, not about a
library: which threads run analysis, with which stack, in which order, and who collects the memory they release.

The short version:

**Implementation status (2026-12-11).** The module, the `Session` handle, the switch of the index wave and of the
server's updates/queries/program reads/records onto it, the removal of rayon, and the allocator sweep are in. The
first shape of helping was a deadlock — a waiter would run another caller's job while holding the session read lock —
found as hangs in the handshake suite and fixed by giving every scope its own queue (see §3.2); the second was a tool's
main thread overflowing its small stack because it helped with a file's parse, fixed by helping only on a pool worker. The working-set trim,
the byte-budgeted wave and the load's live/RSS/peak logging are the next step; §5 and §8 are written for both.

- **One CPU executor, the `compute` module of `cpp_code_analysis`, owned by the process that runs the analysis** (the
  server, or a tool). It is the only place analysis runs; tokio keeps I/O, timers and orchestration.
- **One stack size.** 16 MiB for every job, because tree walks are recursion over trees whose depth the grammar does
  not bound. 2 MiB async threads run no analysis.
- **Priorities, not thread counts.** Interactive work (a request, a commit that a request is waiting behind) outranks
  background work (the index wave, a program read, the per-file records). A background wave runs as one job per file,
  so the worst wait an interactive job can meet is one file, not one worker's whole batch.
- **rayon is removed, not wrapped.** Its global static pool cannot be sized per tool, cannot be joined, cannot be
  enumerated for the allocator, and has no priority. The two features used here — scoped spawns and work stealing —
  are the ones this document specifies for the new pool.
- **Memory is a lifecycle, not a call.** The allocator sweep only sees the heaps of the threads that call it, so it
  moves onto the pool (the only threads that now allocate); and the load ends by *shrinking the working set* (the
  read-ahead and the caches that only a request will use), not only by returning pages.

## 1. What the server runs today, and why it asks for this

Measured and read on 2026-12-10, at `630233ec`:

| Venue | Created by | Stack | What runs there |
| --- | --- | --- | --- |
| tokio worker | `tokio::runtime::Builder::new_multi_thread()` in `crates/cpp_ls/src/bin/cpp_ls.rs`, no `thread_stack_size` | 2 MiB | `block_in_place` inside `AnalysisState::update`: commits, cooks, queueing |
| tokio blocking pool | the same runtime (default cap 512, no stack size) | 2 MiB | `run_blocking` (a permit per query): every request's read-only query; `spawn_blocking` **without a permit**: `read_a_program`, `persist_the_unit_records` |
| rayon pool | `index_pool()` in `crates/cpp_code_analysis/src/index/store.rs`, a `OnceLock` inside the analysis library, `num_threads = available_parallelism()`, stack 16 MiB | 16 MiB | `prepare_a_slice`, the per-file summary build of an index wave; `visit_index_workers` |

Six facts that follow from that table:

1. **The CPU is spread over three schedulers with two stack sizes.** The 16 MiB stack exists only for the per-file
   summary build; the biggest single piece of work — a program read — runs on a 2 MiB blocking thread
   (`read_a_program`), and every request's semantic query runs on another 2 MiB blocking thread. The parser's
   `MAX_RECURSION_DEPTH = 128` bounds *bracket recursion* only; it is not a bound on tree depth (a left-associative
   chain of `a, b, c, …` is a loop in the grammar and a chain in the tree), and every tree walk — `build_scopes_with`,
   `build_facts`, type resolution — is recursion over that tree.
2. **`mi_collect` collects the calling thread's heap only.** mimalloc's `mi_collect(force)` is
   `mi_heap_collect(mi_prim_get_default_heap(), force)` (`heap.c`): it is per-thread, not process-wide. The
   `finish_the_load` sweep visits the rayon workers and one blocking thread, but the allocations that make the peak —
   the program rendering, the whole-program rowan tree, the per-file records — are made on **blocking threads that are
   not visited**, and freed into **those** heaps. The collection returns the small heaps; the big ones stay.
3. **Two of the three paths are uncapped.** `run_blocking` takes a semaphore permit; `read_a_program` and
   `persist_the_unit_records` are plain `spawn_blocking`, so a program read, a record slice, a wave's parsers and a
   request can all run at once. `block_in_place` also makes tokio spawn a replacement worker, so the process can own
   more threads than the machine has cores.
4. **The wave's granularity is a chunk, not a file.** The rayon scope spawns `workers` tasks; each task pulls files
   from a shared cursor until the wave is done. A request submitted afterwards waits for a whole task, which can be
   hundreds of milliseconds or more.
5. **The wave has no byte budget.** `PreparedWave.prepared` is a `Vec<(PathBuf, Prepared)>` holding every summary of
   the wave (and, when the cook kept one, its rendering). `Prepared::heap_bytes()` exists, but the only budget that
   uses it bounds `prefetched`, not the wave. `0dbf7655` widened the cold wave to every core — throughput up, peak up.
6. **The load ends without shrinking the working set.** `finish_the_load` collects pages; it does not drop what the
   load filled. The session keeps up to 256 MiB of rendering **views** (`RENDERING_VIEW_BYTES`), 64 MiB of renderings,
   64 MiB of file views and 256 MiB of cooked readings on top of summaries and the index. Those are live pages, not
   free pages, and `trim_the_read_ahead` trims only `prefetched`.

The measurements this document is accountable to, on LLVM 23.1.7 (the `E:\corpora` corpus; 51 041 project files,
53 066 summaries): the whole tree cold-indexes in **15.7 min** (`llvm/lib` 4.5 min, `clang/lib` 6.3 min) after the
recovery fix in `44675dc4`, and the process's resident memory after the load is measured in gigabytes while the
session reports a small fraction of that in live tables.

## 2. Goals and non-goals

**Goals.**

- One place where CPU work runs, with one stack size, one concurrency bound and one priority order.
- A request never waits behind a batch; it waits behind at most one file.
- Every thread that allocates a large transient is enumerable, so the allocator can be asked to return its pages.
- The load's memory peak is bounded by a budget, and the load ends by *shrinking* what only a request would use.
- Deterministic tests: a pool with one worker (or an inline one) answers identically to the parallel one.
- Shutdown: the pool can be joined with a grace period; no analysis thread outlives the server.
- Delete rayon and the `block_in_place`/`spawn_blocking`-for-CPU paths; the analysis library creates no threads.

**Non-goals (for this change).**

- Parallelising the serial commit or the name index. The parallel fraction is the per-file summary; this document
  does not claim a large speed-up from more threads.
- A tree-depth budget in the grammar. It is the right follow-up for "no stack is a bound" and is listed in §8, but it
  changes what the parser accepts; it is not part of moving the executor.
- Changing tokio for I/O, the watcher, the client loop, or the request protocol.

## 3. The design: the `compute` module

### 3.1 A module of the analysis crate

`crates/cpp_code_analysis/src/compute`, with no dependencies of its own. The executor is the analysis's: `Session`
takes a `Compute` handle, every caller that depends on the analysis can reach the type, and the tools (`cpp_inspect`,
`cpp_check`) choose their own worker count through the same handle. A module rather than a crate because the only
consumer of the type is the analysis and its callers — and because a library must not own a **process-wide** scheduler
with no way to opt out: a tool that wants one thread, or a test that wants determinism, says so with
`Compute::inline`, which is what `Session` starts with (the rayon pool it replaces was a `OnceLock` inside the
library, created by whichever crate first indexed anything).

```rust
pub struct Compute(Arc<Pool>);            // Clone + Send + Sync
impl Compute {
    pub fn pool(workers: usize, stack_bytes: usize) -> Compute;
    pub fn inline() -> Compute;           // no threads; jobs run on the caller
    pub fn workers(&self) -> usize;
    pub fn run<R: Send + 'static>(&self, priority: Priority, job: impl FnOnce() -> R + Send + 'static) -> Job<R>;
    pub fn scope<'s, R>(&self, body: impl FnOnce(&Scope<'s>) -> R + 's) -> R;
    pub fn for_each_worker(&self, f: impl Fn() + Sync + Send);
    pub fn shutdown(self, grace: std::time::Duration);
}

pub struct Scope<'s>(...);                // Sync
impl<'s> Scope<'s> {
    pub fn spawn(&self, job: impl FnOnce() + Send + 's);
}

pub struct Job<R>(...);                   // Future<Output = R>, and `wait()` for a synchronous caller
pub enum Priority { Interactive, Background }
```

- **`Priority`** is the only scheduling policy. `Interactive`: a request's query, an update or commit, the gather
  half of a program read. `Background`: the index wave's per-file prepares, a program read's parse, the records, the
  cooks. Workers take an interactive job before a background one.
- **`run`** is the unit for a single piece of work (a query, a commit, a program read). `Job<R>` implements `Future`
  by registering the `Waker` in the job's slot (no tokio dependency, no thread waiting on a channel): the async side
  writes `compute.run(...).await`, the synchronous side writes `job.wait()`.
- **`scope`** is the borrowing form, and the reason the analysis API does not have to change: `prepare_a_slice` reads
  `&SummaryStore`, so its jobs must borrow it. Jobs spawned into a scope are lifetime-erased but sound by the same
  argument rayon uses: the scope does not return until every job it spawned has finished, including jobs spawned by
  jobs through the same `&Scope`.
- **`for_each_worker`** runs a closure once on every worker thread (and once inline). Its first client is the
  allocator: `mi_collect(true)` is per-thread, so the sweep has to visit each thread that allocated.
- **`inline`** is the default. A session with no pool runs every job on the calling thread, in order: tests, tools that
  only answer one question, and any environment that must not spawn threads get determinism for free. The server
  replaces it with `Compute::pool`.

### 3.2 The pool

- `workers` threads, each named `cpp-compute-{index}`, spawned with `stack_size(stack_bytes)`; the default is
  `available_parallelism() - 1` (one core left for the editor and the I/O reactor), minimum 1.
- One mutex, two `VecDeque`s and a `Condvar`. A worker pops from `Interactive` until it is empty, then `Background`;
  when both are empty it waits. There is no per-worker queue and no work stealing between workers: the work here is a
  flat map over independent files, and a single queue is what makes priority and the byte budget exact.
- **Helping.** A **worker** that waits for a scope runs *that scope's own queued jobs* — nothing else. This is the
  one scheduling rule beyond priority, and it is what makes `prepare_a_wave`-inside-`update_session` safe: the wave
  holds the session's read lock while its scope is open, and the files it helps with are the scope's, which take no
  session lock. Running *any* queued job there would be the deadlock this design had: the waiter, holding the read
  lock, would run a commit (a write) or a query (a second read) and wait for a lock its own thread holds. A scope's
  jobs therefore live in the scope's queue, not in the pool's global queues; a worker takes them only when both global
  queues are empty, and a worker waiting in `Scope::wait` takes them from its own queue first. The handshake suite
  found the first version of this (a waiter lent a worker to another caller's job) as a hang; the regression test in
  §7 is that shape.
  A caller that is **not** a pool worker does not help at all: a tool's main thread has a small stack, and the parse
  of one file is the recursion the pool's 16 MiB stack exists for. `cpp_check --index` on the LLVM tree died with a
  main-thread stack overflow while the waiting tool thread helped; §7's plain-thread test is that shape.
- **Panic.** A job runs under `catch_unwind`; the payload is stored and the worker survives. A scope resumes the
  panic on the thread that called `scope` after its jobs have finished; an awaited `Job` resumes it in the poll.
- **Cancellation** is cooperative inside the job, as it is today: the server's request closure already holds a
  `CancellationToken` and checks it. The pool does not preempt a running job; the wave and the record slices check
  the session revision between files. A queued job that is no longer wanted still runs and its answer is dropped —
  dropping a `Job` must therefore be cheap and must not be relied on to stop work.
- **Shutdown.** `shutdown(grace)` stops accepting, drops the queued jobs, waits up to `grace` for the running ones,
  and joins the threads. The server calls it after the LSP loop ends; a job that outlives the grace is what
  `shutdown_timeout` already accepts for the runtime.

### 3.3 Why not rayon

rayon is a good work-stealing pool, and none of what we need from a pool is its speciality: the tasks are independent
files, not nested parallel algorithms. What we do need, and what rayon does not give us:

- a pool a tool or a test can configure (rayon's global pool is a process-wide `OnceLock`, created by whichever crate
  first uses it; `cpp_inspect` and `cpp_ls` cannot choose different sizes);
- priority between a request and a background wave;
- a thread set the allocator can be swept over (`visit_index_workers` is a workaround for a property the pool does not
  have: a `rayon::scope` runs the closure on the calling thread, so the "pool's threads" are not even the only threads
  the pool's jobs ran on);
- shutdown and join;
- a stack size that applies to **all** analysis, not only the one stage rayon covers.

The scoped spawn that `prepare_a_slice` needs is the only nontrivial part, and it is the part this document specifies
in §3.1–§3.2 (lifetime erasure + a scope counter + helping). About 300 lines with tests, against a dependency whose
semantics we would otherwise have to reason about anyway.

## 4. How the server uses it

`AnalysisState` owns a `Compute` (created by `run_ls` from the configuration, cloned into every session) and every
CPU path becomes a job:

| Today | After |
| --- | --- |
| `AnalysisState::update` → `block_in_place` | take the async gate, then `compute.run(Interactive, move ‖ { lock; f })` and await |
| `run_blocking` / `query_blocking` → `spawn_blocking` + permit | `compute.run(Interactive, move ‖ { let session = inner.read(); f(&session) })` and await; the permit semaphore is deleted (the pool is the bound) |
| `read_a_program`: `spawn_blocking(read_the_program)` | `compute.run(Background, move ‖ materials.read_the_program())`; gather and commit are `Interactive` jobs |
| `persist_the_unit_records`: `spawn_blocking` | `compute.run(Background, …)` |
| pump: `run_blocking("prepare a wave")` → rayon inside the library | an interactive `compute.run` whose closure calls `session.prepare_background_wave`; inside, `prepare_closure` submits one job per file to the session's compute with `scope(…)`, and the waiting worker helps with them |
| pump: `update_session("index slice")` | `compute.run(Interactive, …)` |
| `finish_the_load`: `spawn_blocking(visit_index_workers(mi_collect))` | `compute.for_each_worker(‖ mi_collect(true))` + the same on the main thread |

The analysis library gets one new field, not a new scheduler:

- `Session::with_compute(self, compute: Compute) -> Self` stores the handle; `Session::assemble` stores
  `Compute::inline()`. `prepare_a_slice` uses `self.compute.scope(Background, …)`; `prepare_wave_with(workers)` loses
  its `workers` parameter — the scope submits one job per file and the pool decides how many run, and the "leave a
  core for the editor" heuristic disappears because interactive jobs already outrank the wave.
- Tools call `session.with_compute(Compute::pool(n, STACK))` before indexing; `cpp_inspect --index` and `cpp_check`
  do, so their measurements stay comparable. Everything else (single questions, fixtures) keeps `inline`.

Two rules for job authors, stated once here because they are what keeps the pool from deadlocking:

1. A job may `scope` and may spawn into that scope; it must not block waiting on another `Job` it submitted with
   `run`. If a job needs a result, it computes it inline or spawns it into its scope and waits for the scope.
2. Only the async side awaits `Job`s; the synchronous side uses `Job::wait`.

The first rule is enforced by helping (§3.2) for the scoped case and not provided for the `run` case; the alternative
would be a second class of deadlock for a pattern the codebase does not need.

### 4.1 The priority split

The pump's work is submitted in the smallest pieces that make sense:

- **Interactive**: the LSP request's query; `AnalysisState::update` (a commit, a cook that a request is waiting for);
  the gather and commit halves of a program read. These are short and a request is behind them.
- **Background**: the per-file prepares of a wave; `read_the_program` (seconds); the per-file record slices; the
  refined/second-pass cooks. These are long and nobody is waiting.

A background scope submits one job per file, so an interactive job that arrives during a 51 000-file wave is picked
between two files. That is the property the rayon chunk granularity did not have, and it replaces
`default_index_workers`/`all_index_workers` with one number: the pool size.

## 5. Memory: the lifecycle this change makes possible

Moving CPU onto one pool is what makes the allocator sweep correct; it is also what makes the working set trimable.

1. **The sweep visits the threads that allocated.** `finish_the_load` calls `compute.for_each_worker(‖ unsafe {
   mi_collect(true) })` and the same once on the calling thread. Every large transient now lives on a pool thread, and
   the heaps that hold the program read's freed segments are visited. (mimalloc purges the freed pages after its
   `purge_delay`, but only for a heap that is collected; a thread that allocated the peak and went idle never collects
   on its own.)
2. **The load ends by shrinking the working set.** A new `Session::trim_the_load_working_set()` drops the read-ahead
   (`prefetched`), the rendering views, the renderings, and the cooked readings of files nobody has open, keeping the
   summaries and the index. The view/render budgets are lowered while the load runs (a `[compute] load_cache_mb`
   budget), because during the load they are filled by a program read and used by nobody; a request that asks for one
   of those files re-cooks it. This is live memory, not fragmentation: the 256 MiB rendering-view budget alone is
   larger than the session's reported tables.
3. **The wave is bounded by bytes.** A wave is built from `Prepared::heap_bytes` as well as from file count: the
   prepares are submitted until the sum of what is in flight plus what is prepared reaches a budget
   (`[compute] wave_budget_mb`, default the pool size × a per-file estimate), then the wave commits and the next one
   starts. The current "room" is a file count, and the cold start makes it large.
4. **The peak has one name: the program read.** `read_the_program` builds the whole closure's renderings and one
   parse of the program. It is not parallel and it is the largest live allocation of the load. The design does not
   change it here; it is measured first (`mi_process_info` current/peak RSS at the stage boundaries, the load's
   `LoadIndicator` stages already exist), and the follow-ups (a closure size bound, `skip_bodies` for the unit parse
   with its measured capability cost, or splitting the unit) are chosen from that measurement, not from a guess.
5. **Metrics to record at each load stage**: `MemoryReport::total()` (live), `mi_process_info` current RSS and peak
   RSS, and the pool's queue depth. The first two answer "is the difference live, retained, or peak"; the
   `finish_the_load` log line gains all three.

## 6. What is deleted

- `rayon` from `crates/cpp_code_analysis/Cargo.toml` and the workspace lock; `index_pool`, `visit_index_workers`,
  `PARALLEL_WORKERS`, `WORKER_STACK` in `index/store.rs`; `default_index_workers`/`all_index_workers`.
- `AnalysisState::blocking` (the `block_in_place` helper), every CPU `spawn_blocking` call in `analysis_state.rs`, and
  the `blocking_permits` semaphore.
- `Session::prepare_wave_with`'s `workers` parameter and its call sites.
- The 16 MiB/2 MiB split: `DEFAULT_STACK_BYTES` is one constant in `compute`, and tokio's threads never run analysis.

## 7. Tests

The module's own suite:

- **priority**: with one worker and a blocker holding it, queue a background job and an interactive one; the
  interactive one runs first.
- **scope**: a scope's jobs borrow a local; the scope does not return before they finish; a job spawned from inside a
  job through the same scope is waited for.
- **helping**: a pool with one worker, a job that opens a scope and spawns into it, completes; the regression test
  where a second caller's job wants the lock the first one holds — the waiter must run its own scope's jobs and
  nothing else (the deadlock the handshake suite found); and a plain (non-worker) caller, whose scope jobs must all
  run on pool threads (the tool's stack overflow).
- **panic**: a panicking job does not kill the worker; the scope/`await` resumes the panic; the pool still answers.
- **inline**: `Compute::inline()` runs jobs in order on the caller, `for_each_worker` runs once, and the answers equal
  the pool's.
- **shutdown**: queued jobs are dropped, a running job is given the grace, threads are joined.
- **`for_each_worker`**: visits every worker exactly once (an `AtomicUsize` + thread names).
- **many jobs**: 10 000 `run`s complete and the results arrive.

Integration:

- the existing workspace suite, unchanged, with sessions on `inline`;
- one test with a **two-worker** pool for the session's wave (`prepare_background_wave`), asserting the same summaries
  as inline — the parallel path is otherwise only exercised by the server;
- the server's `worst_write_hold` and the handshake suite, which already assert latency contracts.

## 8. Follow-ups this document sets up but does not do

- **A tree-depth budget** in the indexer/sema (or iterative walks), so 16 MiB is margin rather than the only bound.
- **The program read's peak**: measured split of rendering/tree/facts, then a bound or a split read.
- **The serial commit**: batch inserts and pre-reserved tables, measured against `worst_write_hold`.
- **A `[compute]` configuration section**: `workers`, `stack_mb`, `wave_budget_mb`, `load_cache_mb`, with the defaults
  above; documented in `docs/configuration.md`.

## 8.1 Measured on 2026-12-11

16 logical cores, Windows, `cargo build --release`. Baseline from `44675dc4`: the whole LLVM tree (51 041 files,
53 066 summaries) in 15.7 min with the tool pump.

| Run | Set | Wall | Peak RSS | Terminal RSS | Live tables |
| --- | --- | --- | --- | --- | --- |
| Server, the build's own compile database | 3 650 TUs → 8 459 summaries | 117.8 s | 3 266 MB | 1 565 MB | 851 MB |
| Tool pump, whole-tree scan (`cpp_check --index`) | 50 483 files | 729.4 s (12.2 min) | 5 237 MB* | — (the process exits) | — |
| Server, the same scan as a configured database | 50 483 files / 51 881 summaries | 1 514.4 s (25.2 min) | 6 349 MB | 4 351 MB | 2 383 MB |

\* `cpp_check` does not install mimalloc, so its numbers are the system allocator's and are not comparable with the
server's.

The tool pump is the shape the 15.7 min baseline measured: **12.2 min for 50 483 files, −23 %** (14.4 ms per file
against 18.5 ms), with peak RSS 5.2 GB in the tool's allocator. Terminal memory is the server's: after its scan load
the process holds **4 351 MB resident** (unchanged 5 s and 20 s after the load, so it is a steady state) while the
session's live tables are **2 383 MB** — the index itself (vfs 755 MB, summaries 1 356 MB, index tables 152 MB,
declarations 4.17 M). The remaining ~2 GB is not a live cache the trim can drop; where it goes is the next
measurement, not an assumption. The compile-database load (the shape a real client causes) sits at 1 565 MB terminal
against 851 MB live.

The server's scan run is slower than the tool's on the same set because the two run different loops: the server commits
48-file waves under the write lock and persists each summary, and its longest write hold was 2 064 ms against the tool
pump's single pass. That wave cycle — not the executor — is the subject of the next measurement. The first version of
this code also **stack-overflowed the tool's main thread** when a non-worker caller helped with its scope's parses; the
rule is now "a worker helps with its own scope, a plain thread waits", and §7 has the regression test.

### Where the parallelism actually goes (2026-12-11, second measurement)

The executor is not the limiter. A synthetic project (1 280 files, 300 declarations each, eight includes per unit)
indexed in **7.01 s on one worker and 0.61 s on fifteen — 11.5×** over an in-memory provider, and 8.27 s → 0.79 s —
10.5× — over the disk. The engine scales; the full LLVM load uses **4.6–5.6 cores**, and the reason is the server's
pump:

- the pump alternates one prepare with a **20 ms write-lock commit** (`COMMIT_MS`), and its wave size is steered by
  that commit's hold, which sits *at* the 30 ms target on a real project: 151 waves, 67 of them under 40 files, where
  fifteen workers cannot be filled (30 files/s against 85 for a 240-file wave);
- it prepared **13 179 entries for 8 459 files** — the read-ahead trim drops the newest prepared includes (32 MB) and
  a later wave prepares them again;
- setting the wave to a fixed 240 was **worse** (1 014 waves, 166 s): the commit consumed the prefetched front at
  ~8 files per 20 ms, then the queue reached files the prepare had not covered and paid a parse under the write lock.
  The coupling is a pipeline problem, not a constant, and it is the next work: overlap the prepare of the next slice
  with the commit of this one, and size the prepare by the pool instead of by the commit's hold.

What was serial on the cooking path is now one job per file: **rendering a slice's cooks** and **decoding its stored
cooked records** each ran a whole batch in one job (100–350 ms per record), and both now go through
`map_on_the_pool`, which is one scope item per file with the answers in the slice's order.

## 9. Acceptance

- `cargo tree -i rayon` prints nothing; the `compute` module is the only executor; no analysis code runs on a
  tokio thread.
- The whole-tree LLVM load (51 041 files) is **no slower** than 15.7 min cold; `llvm/lib` stays near 4.5 min and
  `clang/lib` near 6.3 min.
- Query p95 during a background load is lower than the chunk-granularity baseline (measured with the existing
  request-timing log), and `worst_write_hold` does not grow.
- Peak RSS and post-load RSS both fall; the log reports live / RSS / peak at each stage, and the post-load gap
  between RSS and live is explained by the allocator's retained pages rather than by live caches.
- `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check` and the
  short-path lint are green at every commit of the migration.

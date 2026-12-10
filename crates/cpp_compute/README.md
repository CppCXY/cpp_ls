# cpp_compute

The CPU executor of `cpp_ls`: one pool, one stack size, and a priority order between a request and the index.

Every CPU-bound analysis job runs here — a request's query, an update, an index wave's per-file prepares, a program
read, a cook. `cpp_code_analysis` takes a `Compute` handle and creates no threads itself, so a test or a
single-question tool runs inline and the server runs the pool.

- [`docs/compute.md`](../../docs/compute.md) — the design, its measurements and the migration.

The pool is a mutex, two queues, a condition variable and the standard library's threads; the crate has no
dependencies.

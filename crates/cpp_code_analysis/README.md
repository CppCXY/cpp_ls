# cpp_code_analysis

[![crates.io](https://img.shields.io/crates/v/cpp_code_analysis.svg)](https://crates.io/crates/cpp_code_analysis)
[![docs.rs](https://img.shields.io/docsrs/cpp_code_analysis.svg)](https://docs.rs/cpp_code_analysis)

The semantic analysis layer behind `cpp_ls`. It indexes declarations across files, resolves names and types, analyzes
modules, answers completion and navigation queries, and runs diagnostics. Parsing and preprocessing are provided by
`cpp_parser` and `cpp_toolchain`.

The main entry point is `Session`. It owns the project files, configuration, index and cache, and exposes the
queries the language server and tools call. Position-based queries use a cooked reading (includes expanded, inactive
branches removed, macros expanded); questions about macros use the written source.

## Modules

```text
index      cross-file declarations, members, definitions, calls, modules and visibility
sema       scopes, types, declarations, constraints, layouts, checks and inference
session    project lifecycle, request queries, diagnostics, completion and module graph
cache      summary format, cache database and serialized units
workspace  artifact dependency graph and load API for summaries, renderings and programs
compute    job scheduling for analysis work
file       file views, token storage and coordinate conversion
```

Queries return `Known::Yes`, `Known::No` or `Known::Unknown(reason)`. The reason is part of the public API so an
incomplete answer is never confused with a definite negative. Cache formats are versioned with the crate; summaries
written by an incompatible version are rebuilt rather than reused.

## Testing

```bash
cargo test -p cpp_code_analysis
```

The integration tests run from one target (`tests/suite.rs`) over `tests/suite/`. Some tests are marked `#[ignore]`
and can be run explicitly.

## Documentation

- [`docs/cpp-support.md`](../../docs/cpp-support.md) — language support and diagnostics.
- [`docs/c-support.md`](../../docs/c-support.md) — C support and diagnostics.
- [`docs/modules.md`](../../docs/modules.md) — C++20 modules.
- [`docs/configuration.md`](../../docs/configuration.md) — project configuration.

## License

MIT — see [LICENSE](../../LICENSE).

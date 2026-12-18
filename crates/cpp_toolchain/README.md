# cpp_toolchain

[![crates.io](https://img.shields.io/crates/v/cpp_toolchain.svg)](https://crates.io/crates/cpp_toolchain)
[![docs.rs](https://img.shields.io/docsrs/cpp_toolchain.svg)](https://docs.rs/cpp_toolchain)

The toolchain and preprocessing layer under `cpp_code_analysis`. It answers what a compiler's inputs say: which
compiler and flags a project uses, where an include resolves, which macros are active, and what a file looks like
after preprocessing. It does not resolve names or types.

## What it handles

- **Project files** — `.cppls.toml`, `compile_commands.json`, CMake's `build_database.json`, response files and
  compiler discovery.
- **Include resolution** — compiler system headers, configured paths, library directories and a bounded tail-match
  fallback.
- **Preprocessing** — directives, macros, conditionals, include guards, inactive regions and macro environments.
- **Cooked readings** — a file with includes applied, inactive branches removed and macros expanded, together with
  spans back to the original file.
- **Compiler declarations** — declaration-only headers for common GCC, Clang, MSVC and clang-cl builtins.

## Layout

```text
project      configuration, build databases, compiler discovery
include      compiler include search and include resolution
preprocess   macro environment, directives, conditions and cooked readings
builtins     compiler-provided declaration fragments
paths        file providers and path identities
token        tokens and trivia used by the preprocessor
hash         cache-key hashing
```

## Testing

```bash
cargo test -p cpp_toolchain
```

The suite has one test target over `tests/suite/`. Compiler-comparison tests run when a C or C++ compiler is
available and are skipped otherwise.

## See also

- [`docs/configuration.md`](../../docs/configuration.md) — project configuration, build databases and limits.
- [`docs/cpp-support.md`](../../docs/cpp-support.md) and [`docs/c-support.md`](../../docs/c-support.md) — language
  support.
- [`cpp_code_analysis`](../cpp_code_analysis) — the analysis layer above this crate.

## License

MIT — see [LICENSE](../../LICENSE).

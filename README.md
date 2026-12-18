# cpp_ls

[![Rust](https://github.com/CppCXY/cpp_ls/actions/workflows/build.yml/badge.svg?branch=main)](https://github.com/CppCXY/cpp_ls/actions/workflows/build.yml)
[![Test](https://github.com/CppCXY/cpp_ls/actions/workflows/test.yml/badge.svg?branch=main)](https://github.com/CppCXY/cpp_ls/actions/workflows/test.yml)
[![crates.io](https://img.shields.io/crates/v/cpp_ls.svg)](https://crates.io/crates/cpp_ls)
[![downloads](https://img.shields.io/crates/d/cpp_ls.svg)](https://crates.io/crates/cpp_ls)
[![docs.rs](https://img.shields.io/docsrs/cpp_ls.svg)](https://docs.rs/cpp_ls)
[![license](https://img.shields.io/crates/l/cpp_ls.svg)](#license)

A language server for C, C++, CUDA and Ascend C, implemented in Rust. The parser, preprocessor, index, semantic
engine and LSP server are all in this repository; there is no clangd, libclang or compiler daemon.

cpp_ls reads each translation unit as the compiler's preprocessor sees it: includes expanded, active conditionals
selected, macros expanded and C++20 modules resolved from source. A compilation database makes the flags exact when
one exists; a project can also be analyzed with `.cppls.toml`, a discovered compiler, or no configuration at all.
The compiler supplies include paths, predefined macros and the dialect; its answers are cached, and language queries
are answered by the Rust analysis without invoking it.

## Installation

```bash
cargo install cpp_ls
cpp_ls --help
```

## Features

- **Navigation** — completion, hover, signature help, definition, type definition, implementation, references,
  rename, document highlights, call and type hierarchies, document and workspace symbols.
- **Editing** — diagnostics, code actions, inlay hints, semantic tokens, CodeLens, folding, selection ranges and
  document links. Diagnostics support both pull and push delivery and can be enabled or disabled by code.
- **Header contexts** — a header is analyzed in the context of a translation unit that includes it.
  `textDocument/headerContext` lists the candidate contexts, `textDocument/switchHeaderContext` selects one, and
  `cppls/fileContext` reports the active compiler, flags and environment.
- **Formatting** — `clang-format` from `PATH` by default, or the built-in `cpp_formatter`.
- **Format strings** — `printf`, `scanf`, `std::format` and `fmt` literals are parsed for highlighting, hover and
  completion.
- **Documentation comments** — Doxygen commands and Rust-style intra-doc links are completed and linked to the
  declarations they name.
- **C++20 modules** — source-level resolution without BMIs or PCMs, module diagnostics, and editor workflows for
  module and partition renames, include/import conversion, module interface creation and implementation-unit
  scaffolding. See [`docs/modules.md`](docs/modules.md).

The complete feature and diagnostic tables are in [`docs/cpp-support.md`](docs/cpp-support.md) and
[`docs/c-support.md`](docs/c-support.md).

### C++20 modules

Module units, partitions, header units, re-exports, private module fragments and conditional imports are resolved
from source. The server reports duplicate interfaces, import cycles, invalid implementation imports, module or
partition name mismatches, misplaced exports and header-unit errors. `cpp_inspect modules` prints the module/import
graph.

Editor support includes renaming module and partition names across declarations and imports, converting `#include`
to named-module or header-unit imports and back, generating a module interface wrapper from a header with
`cppls.createModuleInterface`, and creating a missing implementation unit as a code action. See
[`docs/modules.md`](docs/modules.md) for the full support statement and limits.

### Language support

| Language | Coverage |
| --- | --- |
| C | C89 through C23, common GNU and MSVC extensions. C23 `#embed` is not supported. |
| C++ | C++11 through C++26, including C++20 modules, C++26 static reflection and contracts syntax, and GNU, MSVC and clang-cl extensions. |
| CUDA | `.cu`/`.cuh` files, `<<<...>>>` launch syntax and CUDA toolkit headers. |
| Ascend C | CCE qualifiers and sections, CANN header discovery and AI Core kernel checks. |

C++26 static reflection and contracts syntax is parsed; reflection evaluation and contract enforcement are not
executed. See [`docs/cpp-support.md`](docs/cpp-support.md) and [`docs/c-support.md`](docs/c-support.md) for the
construct-by-construct reference.

## Configuration

No configuration is required. When a project needs one, `.cppls.toml` in the workspace root can set the language
standard, include paths, defines, per-path and per-target rules, external libraries, diagnostics, inlay hints and
formatting. A `compile_commands.json` or CMake's module-aware `build_database.json` supplies exact per-file flags when
available. See [`docs/configuration.md`](docs/configuration.md) for all keys, compiler discovery and include
resolution.

Only the first workspace folder is analyzed. If the client cannot register file watches, the server starts a native
watcher for that folder; set `[workspace] native_watch = false` to disable it.

## Editor setup

- **VS Code** — install [`vscode-cppls`](https://github.com/CppCXY/VSCode-Cppls). It starts `cpp_ls` and connects the
  editor features described above.
- **Neovim** — copy the reference [`cpp_ls.lua`](https://github.com/CppCXY/nvim-lspconfig/blob/master/lsp/cpp_ls.lua)
  into your `lsp/` directory (for example `~/.config/nvim/lsp/cpp_ls.lua` on Unix or
  `~/AppData/Local/nvim/lsp/cpp_ls.lua` on Windows), enable it with `vim.lsp.enable('cpp_ls')`, and make sure
  `cpp_ls` is on `PATH`.
- **Zed** — install [`Zed-Cppls`](https://github.com/CppCXY/Zed-Cppls).
- Any other LSP client can start `cpp_ls` over stdio. Use `cpp_ls --communication tcp` for TCP.

## Crates and tools

| Component | Purpose |
| --- | --- |
| [`cpp_ls`](crates/cpp_ls/README.md) | LSP transport, request handlers, configuration and the server binary. |
| [`cpp_check`](crates/cpp_check/README.md) | Workspace-wide batch checks using the same session and diagnostics as the server. |
| [`cpp_inspect`](crates/cpp_inspect/README.md) | JSON command interface for querying one project without an editor. |
| [`cpp_formatter`](crates/cpp_formatter/README.md) | Formatter library and `cppfmt` binary, configured with `.clang-format` settings. |
| [`cpp_code_analysis`](crates/cpp_code_analysis/README.md) | Index, scopes, type inference, modules, completions and diagnostics. |
| [`cpp_toolchain`](crates/cpp_toolchain/README.md) | Build descriptions, compiler discovery, include resolution, the preprocessor and cooked readings. |
| [`cpp_parser`](crates/cpp_parser/README.md) | Lossless C and C++ parser over preprocessed text. |

## Development

```bash
cargo test --release --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all
```

The repository contains unit, integration and real-project test suites. Tests that require large projects or
standard-library headers are marked `#[ignore]`; run them explicitly with `cargo test --release -- --ignored`.
Ignored test sources document any environment variables they need.

## Documentation

- [`docs/cpp-support.md`](docs/cpp-support.md) — C++ language support, LSP features and diagnostics.
- [`docs/c-support.md`](docs/c-support.md) — the same reference for C.
- [`docs/modules.md`](docs/modules.md) — C++20 module support, editor features and boundaries.
- [`docs/configuration.md`](docs/configuration.md) — `.cppls.toml`, build databases, compiler discovery and limits.
- [`docs/cpp-check.md`](docs/cpp-check.md) — running checks over a workspace.
- [`docs/inspect.md`](docs/inspect.md) — the `cpp_inspect` command protocol.
- [`CHANGELOG.md`](CHANGELOG.md) — release history.

## Limitations

- cpp_ls is not a compiler. Diagnostics and type information aim to answer editor questions; compiler-exact overload
  resolution and heavy template metaprogramming are not fully supported.
- CUDA device-side semantics are not modeled, and Ascend C checks are editor checks rather than a CANN compiler.
- The built-in formatter is a fallback, not a byte-compatible implementation of clang-format.
- C++26 reflection evaluation and contract enforcement are not executed.

## AI assistance

Implementation and review are AI-assisted. DeepSeekV4.1-1017 was the primary implementation model before
2026-12-14, and DeepSeekV4.1-1214 since then. Other models, including Maicode2, Gemini 4, Claude 5.5 Sonnet and
GPT-6.1, contributed review and feedback. Design decisions and final review remain with the maintainers.

## License

MIT. See [`LICENSE`](LICENSE).

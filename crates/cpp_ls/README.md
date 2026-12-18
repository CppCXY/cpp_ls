# cpp_ls

[![crates.io](https://img.shields.io/crates/v/cpp_ls.svg)](https://crates.io/crates/cpp_ls)
[![docs.rs](https://img.shields.io/docsrs/cpp_ls.svg)](https://docs.rs/cpp_ls)

A language server for C, C++, CUDA and Ascend C. The binary contains the LSP transport, request handlers and
configuration; parsing, preprocessing, indexing and semantic analysis are provided by `cpp_parser`,
`cpp_toolchain` and `cpp_code_analysis`.

```bash
cargo install cpp_ls
cpp_ls
```

## Options

| Flag | Default | Meaning |
| --- | --- | --- |
| `--communication` | `stdio` | `stdio` or `tcp` |
| `--ip` | `127.0.0.1` | TCP listen address; only with `--communication tcp` |
| `--port` | `5007` | TCP port |
| `--log-level` | `info` | `error`, `warn`, `info`, `debug` or `trace` |
| `--log-path` | `none` | Log file path, or `none` |
| `--config` | none | A `.cppls.toml` outside the workspace root |
| `--editor` | automatic | Force editor mode: `vscode`, `intellij` or `neovim` |

Run `cpp_ls --help` for the authoritative list.

## Features

The server implements completion, hover, signature help, definitions, references, rename, document and workspace
symbols, call and type hierarchies, code actions, inlay hints, semantic tokens, CodeLens, folding, selection ranges,
diagnostics, formatting and document links. C++20 module support includes module/partition rename, include/import
conversion, module interface creation and implementation-unit scaffolding.

Server extension methods include `textDocument/switchSourceHeader`, `cppls/fileContext`, `textDocument/headerContext`,
`textDocument/switchHeaderContext` and `cppls/memoryReport`. Inactive regions are published through
`textDocument/inactiveRegions` to clients that request them. `cppls.createModuleInterface` is available through
`workspace/executeCommand`.

The language server and configuration are documented in:

- [`docs/cpp-support.md`](../../docs/cpp-support.md) — C++ language support, LSP features and diagnostics.
- [`docs/c-support.md`](../../docs/c-support.md) — C support and diagnostics.
- [`docs/modules.md`](../../docs/modules.md) — C++20 module support.
- [`docs/configuration.md`](../../docs/configuration.md) — `.cppls.toml`, build databases and compiler discovery.

The root [README](../../README.md) lists the other tools in the workspace, including `cpp_inspect` and `cpp_check`.

## Testing

```bash
cargo test --release -p cpp_ls --tests
cargo test --release -p cpp_ls --tests -- --ignored
```

The tests run from one target (`tests/suite.rs`) over `tests/suite/`. Some tests that read large standard-library
headers are marked `#[ignore]` and can be run with `--ignored`.

## License

MIT — see [LICENSE](../../LICENSE).

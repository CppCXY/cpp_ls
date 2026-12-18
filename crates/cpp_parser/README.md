# cpp_parser

[![crates.io](https://img.shields.io/crates/v/cpp_parser.svg)](https://crates.io/crates/cpp_parser)
[![docs.rs](https://img.shields.io/docsrs/cpp_parser.svg)](https://docs.rs/cpp_parser)

A lossless C and C++ parser over preprocessed text. The result is a [rowan](https://github.com/rust-analyzer/rowan)
CST with error recovery and typed accessors. The parser handles syntax; preprocessing and semantic analysis live in
the crates above it.

```rust
use cpp_parser::{CppParser, ParserConfig};

let tree = CppParser::parse("struct S { int n; };", ParserConfig::default());
assert!(tree.get_errors().is_empty());
let unit = tree.get_unit();
```

## Scope

- C++11 through C++26, C23, CUDA, and common GNU, MSVC and Clang extensions.
- Static reflection, contracts and pack indexing syntax for C++26.
- Lossless trees: every token and trivia item appears in order, including syntax errors.
- Documentation comments (`///`, `//!`, `/**`, `/*!`) have their own token vocabulary.

The parser does not expand macros, remove inactive branches, resolve names or types, or incrementally reparse a
tree. It receives preprocessed text; `cpp_toolchain` owns preprocessing, and `cpp_code_analysis` owns meaning.

The crate ships `cpp_dump` for inspecting a parse:

```bash
cargo run -p cpp_parser --bin cpp_dump -- file.cpp --tree
cargo run -p cpp_parser --bin cpp_dump -- file.cpp --errors-only
```

## Layout

```text
lexer         tokens, trivia and documentation comments
parser        event stream, checkpoints and recovery
grammar       C, C++ and extension grammar rules
syntax        typed nodes and accessors over the CST
symbols       macro bodies and macro environments by position
parser_error  parse errors
text          line indexes, byte offsets and source ranges
kind          syntax kinds and token kinds
```

## Testing

```bash
cargo test -p cpp_parser
```

The tests are one target (`tests/suite.rs`) over the files in `tests/suite/`. `tests/suite/gaps.rs` lists known
unsupported constructs. Losslessness and tree invariants are covered by `tests/suite/lossless.rs` and
`tests/suite/invariants.rs`.

See [`docs/cpp-support.md`](../../docs/cpp-support.md) and [`docs/c-support.md`](../../docs/c-support.md) for the
construct-by-construct language reference.

## License

MIT — see [LICENSE](../../LICENSE).

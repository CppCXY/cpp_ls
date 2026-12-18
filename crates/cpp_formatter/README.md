# cpp_formatter

[![crates.io](https://img.shields.io/crates/v/cpp_formatter.svg)](https://crates.io/crates/cpp_formatter)
[![docs.rs](https://img.shields.io/docsrs/cpp_formatter.svg)](https://docs.rs/cpp_formatter)

A C++ formatter configured with clang-format's option names and presets. It is built on `cpp_parser`'s syntax tree,
preserves every token and comment, and is available as a library and as the `cppfmt` binary.

```bash
cargo run -p cpp_formatter --bin cppfmt -- -style=Google file.cpp
cargo run -p cpp_formatter --bin cppfmt -- -i file.cpp
cargo run -p cpp_formatter --bin cppfmt -- -style=file -dump-config
```

## What it supports

- The seven clang-format presets (LLVM, Google, Chromium, Mozilla, WebKit, Microsoft, GNU) and `-style=file`
  discovery of `.clang-format`.
- Spacing, indentation, brace placement, include sorting, comment alignment, macro-body layout and short
  functions on one line.
- `// clang-format off` / `on` regions and `DisableFormat`.
- `-i`/`--in-place`, `-style=...`, `-fallback-style=...`, `-dump-config` and `-output-replacements-xml`.

It does **not** wrap or reflow lines; options that require wrapping have no effect. Some options, such as
`AllowShortFunctionsOnASingleLine`, can still join a short construct onto one line.
The language server uses clang-format by default and only runs this formatter when `[format] formatter` selects
`cpp_formatter`, `cpp_format` or `cppfmt`. See
[`docs/configuration.md`](../../docs/configuration.md) for the server setting.

## Testing

```bash
cargo test -p cpp_formatter
```

The suite has one test target over `tests/suite/`, covering construct families, layout cases and style-option
parsing.

## License

MIT — see [LICENSE](../../LICENSE).

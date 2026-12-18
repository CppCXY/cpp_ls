# cpp_inspect

[![crates.io](https://img.shields.io/crates/v/cpp_inspect.svg)](https://crates.io/crates/cpp_inspect)
[![docs.rs](https://img.shields.io/docsrs/cpp_inspect.svg)](https://docs.rs/cpp_inspect)

Ask the C/C++ analysis one question about a project and get a JSON answer, without an editor. The tool is intended
for scripts, editor integrations and other programs. `caps` lists the available commands, and `batch` answers many
questions in one process.

```bash
cargo install cpp_inspect
```

```bash
cpp_inspect --project path/to/project --file src/main.cpp hover --needle value
cpp_inspect --project path/to/project --file src/main.cpp --cook diagnostics
cpp_inspect --project path/to/project modules --text
cpp_inspect --fixture "a.cpp=struct Widget { int size() const { return 1; } };" --needle size hover
cpp_inspect caps
```

A single-command success is one JSON object:

```json
{"schema":1,"ok":true,"command":"hover","answer":{"at":80,"where":"2:31","markdown":"..."}}
```

A failure has `ok:false` and an `error` object. `--text` prints the human rendering instead of JSON. In batch mode
each request is answered on its own stdout line, with the command named in every successful response and the
responses following request order. The tool writes
its database to `inspect.db` in the project cache, separate from the language server's database, so it can run beside
an editor.

The protocol, command list and answer shapes are documented in [`docs/inspect.md`](../../docs/inspect.md).

## Testing

```bash
cargo test -p cpp_inspect
```

## License

MIT — see [LICENSE](../../LICENSE).

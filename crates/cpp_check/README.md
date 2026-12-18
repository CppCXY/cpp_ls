# cpp_check

Run the language server's checks over a C or C++ workspace. `cpp_check` uses the same session, project configuration,
compiler discovery, cooked readings and diagnostics as `cpp_ls`, so a finding reported here is the finding the editor
reports.

```bash
cargo build --release -p cpp_check

cpp_check                          # current directory, warning and above
cpp_check path/to/project
cpp_check --min-severity=hint path/to/project
cpp_check --json path/to/project
cpp_check --code=use-after-free,dangling-return path/to/project
cpp_check --headers path/to/project
cpp_check --file src/a.cpp --file src/b.cpp path/to/project
cpp_check --files-from changed.txt path/to/project
cpp_check --index path/to/project
```

## What it checks

Findings come from `cpp_code_analysis`'s diagnostic registry. `cpp_check` adds no rules of its own. It is not a
compiler: compiler errors remain the compiler's authority, while the useful checks here are the workspace-wide and
lifetime rules a single translation unit cannot answer.

- `--min-severity` defaults to `warning`; `--code` and `--skip-code` select rules by their diagnostic codes.
- `--file` and `--files-from` choose a file set while `ROOT` still supplies the compile database and configuration.
- `--index` reads the whole project first, which is required for project-wide rules such as `missing-include`.
- `--headers` checks headers on their own as well as translation units.
- A run exits `1` when at least one finding meets the selected severity, `0` when none does, and `2` when the run
  cannot start.

The complete option list, exit behavior and limits are in [`docs/cpp-check.md`](../../docs/cpp-check.md).

## Testing

```bash
cargo test -p cpp_check
```

## See also

- [`docs/cpp-check.md`](../../docs/cpp-check.md) — usage and limits.
- [`cpp_code_analysis`](../cpp_code_analysis) — the engine that implements the checks.

## License

MIT — see [LICENSE](../../LICENSE).

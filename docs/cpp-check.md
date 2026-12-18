# `cpp_check`

`cpp_check` runs the language server's checks over a project without an editor. It uses the same session, project
configuration, compiler discovery, cooked readings and diagnostic rules as `cpp_ls`, so a finding here is the same
finding the editor reports.

```bash
cpp_check                          # current directory, warning and above
cpp_check path/to/project
cpp_check --min-severity=hint path/to/project
cpp_check --json path/to/project
cpp_check --code=use-after-free,dangling-return path/to/project
cpp_check --skip-code=braces-around-statements path/to/project
cpp_check --headers path/to/project
cpp_check --file src/a.cpp --file src/b.cpp path/to/project
cpp_check --files-from changed.txt path/to/project
cpp_check --index path/to/project
```

Build the binary with `cargo build --release -p cpp_check` or run it with
`cargo run --release -p cpp_check -- ...`.

## Options

| Option | Meaning |
| --- | --- |
| `ROOT` | Project root; defaults to the current directory. It supplies the compile database, flags and `.cppls.toml`. |
| `--file PATH` | Check only this file. Repeatable; the project still comes from `ROOT`. |
| `--files-from PATH` | Read file names from a list, one per line. Blank lines and `#` comments are ignored; relative paths are relative to the current directory. |
| `--min-severity` | `hint`, `warning` (default) or `error`. |
| `--code CODE` | Only these diagnostic codes; repeatable or comma-separated. |
| `--skip-code CODE` | Exclude these codes. |
| `--headers` | Check headers on their own in addition to translation units. |
| `--max-files N` | Stop after N files. |
| `--exclude TEXT` | Skip paths containing this text; repeatable. |
| `--index` | Read the whole project before checking. Required for project-wide rules such as `missing-include`. |
| `--json` | Print one JSON object. |
| `--quiet` | Omit progress lines. |
| `--time` | Print stage timings. |

Exit status is `1` when at least one finding meets `--min-severity`, `0` when none does, and `2` when the run cannot
start (for example, a missing directory, no sources or an unknown rule name).

## How it runs

For every checked file, `cpp_check` opens the file in the analysis session, reads its summary, cooks its translation
unit and asks the same `Session::diagnostics` the editor uses. Include closures are shared across files in one run.
A header is normally checked through the translation units that include it; `--headers` checks headers on their own as
well.

`--index` is opt-in because reading a whole project costs time. Project-wide rules need it: `missing-include`,
`pure-virtual-not-overridden` and workspace-level uses look at files the current translation unit does not include.
Named file sets (`--file` or `--files-from`) are the faster mode for checking a change and still use the project's
compile database and configuration.

A file whose include closure cannot be resolved receives only the checks that do not need the missing headers. Files
whose checks were withheld because the project was still being read are counted in the summary; run again for them.
The output is the analysis's own findings, not a compiler's verdict: a rule that cannot decide reports nothing, and
`--min-severity=error` means "what this layer can prove", not "what the compiler would accept".

See [`cpp-support.md`](cpp-support.md#diagnostics) for the rule list and [`configuration.md`](configuration.md) for
project settings and limits.

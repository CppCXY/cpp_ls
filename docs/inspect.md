# `cpp_inspect`

`cpp_inspect` answers questions about a C or C++ project from the command line and prints one JSON object per answer.
It is intended for scripts, editor integrations and other tools that need the analysis without an editor session.

```bash
cpp_inspect --project <root> --file src/main.cpp hover --needle value
cpp_inspect --project <root> --file src/main.cpp --cook diagnostics
cpp_inspect --project <root> modules --text
cpp_inspect --fixture "a.cpp=struct Widget { int size() const { return 1; } };" --needle size hover
cpp_inspect caps
```

`--text` prints the human rendering instead of JSON. Verbose output never goes to stdout: timing, logs and help go to
stderr.

## Output format

A successful answer has this shape:

```json
{"schema":1,"ok":true,"command":"hover","answer":{"at":80,"where":"2:31","markdown":"..."}}
```

A failure replaces `command` and `answer` with an error:

```json
{"schema":1,"ok":false,"error":{"code":"failed","message":"..."}}
```

| Field | Meaning |
| --- | --- |
| `schema` | Protocol version. It changes when the envelope shape changes, not when a command is added. |
| `ok` | `true` for an answer, `false` for a failure. |
| `command` | The command that answered. Present on successful answers, including batch responses. |
| `answer` | The command-specific value. |
| `error` | On failure, an object with `code` and `message`. |

Exit status is `0` when an answer was produced, `2` for a command that could not run, and `3` when the worker thread
panicked.

## `caps`

`cpp_inspect caps` prints the command list as JSON: command names, summaries, whether a position is required, argument
names and types, and the global options. Use it as the discovery entry point for an agent or a script.

## Commands

| Command | Answer | Position |
| --- | --- | --- |
| `type` | `at`, `where`, and either `type` or `unknown` | yes |
| `hover` | `at`, `where`, `markdown` | yes |
| `define` | `at`, `where`, the chosen declaration (`picked`) and all candidates (`found`) | yes |
| `members` | `class`, `count`, `members`, `unlisted` | `--class` |
| `macro` | the macro in force (name, file, line, function-like) or `unknown` | yes |
| `complete` | `at`, `where`, `scope`, `prefix`, `count`, `items` | yes |
| `facts` | `file`, `matched`, `total`, `facts` | — |
| `inlay` | `file`, `parameters`, `types` | — |
| `diagnostics` | `file`, `reading`, `unplaced`, `findings`; needs `--cook` | — |
| `summary` | `file`, `key`, `includes`, `declarations`, `macros`, `cooked_reading` | — |
| `tree` | `at`, `where`, `ancestors` | yes |
| `grep` | `pattern`, `nodes` | `PATTERN` |
| `inactive` | `file`, `exact`, `assumed_undefined`, `regions` | — |
| `rendering` | `file`, `bytes`, `from`, `to`, `text` | — |
| `format` | `format_version`, `reading_fingerprint` | — |
| `stats` | `text` (session counters) | — |
| `sweep` | `database`, `not_in_the_database`, findings by code and by file | — |
| `modules` | `complete`, `pending_files`, `pending_units`, `files` with imports | — |
| `caps` | protocol, commands, globals | — |
| `batch` | one response per input line | — |

A position is `--at <byte>`, `--needle <text>` (with `--occurrence`, `--last` and `--shift`), or `--line`/`--col`.
`--col` is a 1-based byte column. Answers that use a position also carry `at` and `where` (`line:column`).
`rendering` accepts `--at` and `--limit` to slice the cooked text.

## Batch mode

`cpp_inspect batch` reads newline-delimited JSON requests on stdin and writes one response per line:

```json
{"command":"hover","file":"a.cpp","at":80}
{"command":"members","class":"std::shared_ptr<int>","limit":5}
{"command":"diagnostics","file":"a.h","cook":true}
```

Each request is parsed by the same command-line grammar as a direct invocation, so argument names, defaults and
errors are identical. A session is reused while the project, file, mode and database do not change. Requests and
responses are matched by line order, and every successful response names its command:

```json
{"schema":1,"ok":true,"command":"hover","answer":{...}}
```

A malformed request returns a failure object for that line and processing continues.

## Project and fixture modes

- `--project DIR --file PATH` — ask about a file in a project. Cross-file answers use the project index. `modules` can
  choose a source file itself when `--file` is omitted.
- `--index` — index every project file. This is slower and is needed only for questions about project-wide breadth.
- `--all-files` — with `--index`, use every source file under the root rather than only the file named by `--file`.
- `--cook` — build the cooked reading (includes expanded, inactive branches removed, macros expanded). Diagnostics
  require it; many declaration questions do not.
- `--fixture name=text` or `name=@path` — write a temporary project, answer from it and remove it. `--keep` keeps it
  and prints the root on stderr.
- `--time` — print stage timings to stderr.
- `--db NAME` — use a different database name inside the project cache.

Fixtures are written to disk so they follow the same reading path as real files.

## Database

`cpp_inspect` stores its summaries in `inspect.db` under the project's cache directory, not in the server's
`cache.redb`. The separate database lets the tool run beside an editor without sharing a cache generation.

## `sweep`

`sweep` cooks and diagnoses the project's source files and groups findings by code. `--file` names the session file.
The command seeds every project source; `--code` limits the findings to named codes and `--including` limits files by
a path substring. `--limit` bounds the findings listed per file (default 12).

```bash
cpp_inspect --project <root> --file src/main.cpp sweep
cpp_inspect --project <root> --file src/main.cpp sweep --code unresolved-call-or-receiver --including src/
```

## `modules`

`modules` reads project summaries and prints module units, partitions and their module, partition and header-unit
imports. It implies a full project index. `--file` is optional, and `--including` filters files by path substring.

Each import carries `kind` (`module`, `partition` or `header-unit`), `resolved` when a file is known, `reexport`,
`private`, `conditional` and `at`. `complete`, `pending_files` and `pending_units` report whether indexing is still in
progress. Unresolved header units are absent from the graph and remain diagnostics.

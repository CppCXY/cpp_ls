# Project lints

`lint/` contains checks for this repository's own conventions, implemented as standard-library Python scripts. They
run in CI and in the pre-commit hook; each has a `check` mode that prints `file:line: ...` and exits non-zero on a
violation.

| Rule | Script |
| --- | --- |
| Short paths | `lint/short_paths.py` |

## Short paths

The house style is stated in the root `Cargo.toml`: a path is written with the shortest name that still resolves.
`unused_qualifications` in `[workspace.lints.rust]` catches the case where the shorter name is already in scope. This
script catches the other case: the path's first segment was never imported, so the shorter name does not resolve.

```text
crate::module::Item    ->  use crate::module;        module::Item
cpp_parser::Item       ->  use cpp_parser::Item;     Item
super::…::Item         ->  use super::…::Item;       Item
self::Item             ->  self:: is the current module: delete it
```

Roots are keywords (`crate`, `self`, `super`) or workspace crates, discovered from `crates/*/Cargo.toml` and
`tools/*/Cargo.toml`.

The script leaves these alone:

- `use` declarations, comments, strings and rustdoc links.
- `$crate::...` and paths inside a `macro_rules!` body, where rewriting could change meaning.
- Paths whose first segment is in the current lexical module's scope. The short name either resolves to the same item
  (rustc reports it) or to a different item (the qualification is needed); the script does not perform name resolution.

## Running it

```bash
python lint/short_paths.py check                      # every Rust file in the tree
python lint/short_paths.py check crates/cpp_ls        # one directory, or files
python lint/short_paths.py check --since origin/main  # only changed files
python lint/short_paths.py fix crates/cpp_ls          # rewrite, then verify
python lint/test_short_paths.py                       # tests for the rule
```

`fix` imports the first segment once per lexical module scope, strips `self::`, and rewrites executable code only. If
two paths need the same short name in one scope, it reports them and leaves both. It then runs
`cargo check --workspace --all-targets` and restores every changed file if the check fails. `--no-verify` skips that
guard. Run `cargo fmt` after using the fixer.

## Adding a rule

Each rule is one standard-library Python script with `check` and optional `fix` modes, tests beside it, a line in the
table above, and a hook in `.pre-commit-config.yaml`. A rule belongs here only when rustc and clippy do not already
cover it.

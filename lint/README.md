# Project lints

`lint/` holds the checks that are **this project's own rules** — the ones neither rustc nor clippy
states, because they are about how this tree is written rather than about a mistake the language
forbids. Standard-library Python, no build step: a file here runs in CI and in a pre-commit hook
as `python lint/<rule>.py check`.

| Rule | Script | `check` |
| --- | --- | --- |
| `crate::` paths in code | `lint/crate_paths.py` | `python lint/crate_paths.py check` |

## The crate-path rule

The house style is stated in the root `Cargo.toml`: *a path is written with the shortest name that
still resolves* — `CppSyntaxKind`, not `cpp_parser::CppSyntaxKind`. `[workspace.lints.rust]`
`unused_qualifications = "warn"` enforces the general rule, and it is exact for it: it fires only
when the shorter spelling names the same item, so an ambiguous name is never flagged and a variant
keeps its `Enum::`.

It cannot enforce the `crate::` half, and that is why this script exists. `unused_qualifications`
fires when the short name is **already in scope**; the case that accumulates is the opposite one —
`crate::walk::discover_with(…)` where `walk` was never imported, so nothing shorter resolves and
rustc says nothing. The rule for `crate::` is therefore stated separately:

> Code does not write `crate::…`. It imports the name once — `use crate::walk;`,
> `use crate::summary::DeclDetail;` — and writes `walk::discover_with`, `DeclDetail`.

The check reads every `*.rs` under the tree, blanks comments and strings (offsets preserved),
ignores `use` declarations, and reports each remaining `crate::` occurrence by `file:line`. Two
exceptions are deliberate, and both are about meaning rather than spelling:

* **`$crate::…`** is the metavariable, not the keyword: it names the *defining* crate inside a
  `macro_rules!` body and cannot be imported.
* **A `macro_rules!` body** is skipped. A bare `crate::` there resolves where the macro is
  *expanded*, not where it is written, so rewriting it to a `use` in this file would change the
  meaning — `$crate` is the spelling that means the definer, and this rule has nothing to say
  about it.

Rustdoc links (`[`crate::walk::the_projects_filter`]`) are comments and are left alone; they are
read by rustdoc, not by the compiler.

## Running it

```bash
python lint/crate_paths.py check              # every *.rs in the repo, for CI
python lint/crate_paths.py check crates/cpp_ls   # one directory
python lint/crate_paths.py fix crates/cpp_ls     # rewrite, then verify
python lint/test_crate_paths.py               # the rule's own tests
```

`fix` imports the first segment once per lexical module scope and rewrites only executable code —
never a `use`, a comment, a string, or a macro body. It then runs
`cargo check --workspace --all-targets` and **restores every changed file** if that fails, so a
failed fix is a no-op rather than a half-edited tree. `--no-verify` skips the guard for a fast
local experiment. Read the diff: the fixer is a convenience, the check is the rule.

CI runs `check` in the `lint` job of `.github/workflows/test.yml`, and the pre-commit hook in
`.pre-commit-config.yaml` runs the same command, so a violation is caught before it is committed.

## Adding a rule

Each rule is one standard-library script with a `check` mode that prints `file:line: …` and exits
non-zero on a violation, a unit test beside it that imports the script by path, and a line in the
table above plus a hook in `.pre-commit-config.yaml`. Rules are about **how this tree is written** —
anything rustc or clippy already decides belongs to them, not here.

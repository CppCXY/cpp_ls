# C++ modules

cpp_ls resolves C++20 modules from source. It does not compile module units, produce or consume BMIs/PCMs, or link
modules. This page lists the supported forms, resolution rules, diagnostics and editor features; configuration is in
[`configuration.md`](configuration.md) and the language reference is [`cpp-support.md`](cpp-support.md).

## Language forms

| Form | Example |
| --- | --- |
| Primary module interface unit | `export module m;` |
| Module implementation unit | `module m;` |
| Module partition interface unit | `export module m:part;` |
| Module partition implementation unit | `module m:part;` |

Global module fragments (`module;`), private module fragments (`module : private;`), exported declarations,
`export { ... }` blocks and `export namespace` regions are recognized and indexed.

Import forms:

- `import M;` and `export import M;`
- `import :part;` and `export import :part;`
- `import <header>;` and `export import <header>;`
- `import "header";` and `export import "header";`

## Resolution

- **Named modules** resolve from the project index first, then from the module name and file naming conventions
  (`.cppm`, `.ixx`, `.ccm`, `.cxxm` and related extensions), then from a module manifest when present.
- **Partitions** resolve against the module declared by the importing file. A partition can be imported only from
  inside its module. A partition implementation unit has no implicit import of its partition interface and must write
  `import :part;`.
- **Header units** use the same include search as `#include`. An unresolved header unit is reported explicitly.
- **Conditional imports** keep their preprocessor guard and source position; imports in inactive branches do not
  contribute to resolution or visibility.
- **Standard modules** `std` and `std.compat` are found from the toolchain's module source: libstdc++'s `bits/std.cc`,
  MSVC's `modules/std.ixx`, libc++'s module files, and `libc++.modules.json` when present. No BMI is read.

## Visibility and macro environment

A module unit owns its macro environment. An `import` carries declarations, not macro state; an `#include` still
follows textual include semantics. Includes in the global module fragment stay in the global module.

An imported module's declarations are visible only through its interface. The visibility walk follows re-exported
module, partition and header-unit edges; a plain `import` remains local to the unit that writes it. A primary module
implementation unit sees its primary interface; a partition implementation unit must import its partition explicitly.
A private module fragment is a boundary for both declarations and imports.

Visibility and reachability are separate. Files included by a module interface, and files in its rendered translation
unit closure, remain reachable for understanding exported declarations, but their unexported namespace names are not
names an importer can write. Class members are reachable through a resolved class, and an exported using-declaration
re-exports the declaration it names even when that declaration is written in an included header. Other names in that
header remain private.

## Diagnostics

- `module-interface-duplicate` — more than one primary interface unit declares a module.
- `module-import-cycle` — module imports form a cycle.
- `module-import-implementation` — an import resolves only to an implementation unit.
- `module-name-mismatch` — a file named for one module declares another.
- `module-partition-mismatch` — a partition import finds a unit that does not declare that partition, or appears where
  no module is declared.
- `module-export-misplaced` — `export` in an implementation unit, after `module : private;`, or before the module
  declaration.
- `module-header-unit-not-found` — a header-unit import whose header no include search finds.
- `module-header-unit-is-module` — a header-unit import resolves to a module interface or implementation unit.

A named module that no project file declares may live outside the project; this is reported as a note rather than an
error. Module diagnostics use the same `[diagnostics]` configuration as other rules.

## Editor features

- Module-name completion after `import` and `module`.
- Hover, go-to-definition and document links for module declarations, imports and module names.
- Semantic tokens for module/import keywords and module names, including when an ordinary variable has the same
  spelling as a keyword.
- References and CodeLens counts that include files importing a module interface.
- **Module and partition rename** updates declarations and imports across the project. The search reads written source
  with preprocessor directives masked, so imports in inactive branches are included. Module and partition ranges are
  kept separate. Renames are source-text changes: they do not rename files, include paths, build-system entries or
  BMIs. A rename is refused while indexing is pending, when a project file cannot be read or held, for a file outside
  the project root, for an invalid dotted name, or when the new module or partition is already declared.
- **Include/import conversion** is offered at a resolved, unconditional `#include`. If the included file is a module
  interface, or a module interface includes it, the action offers `import module;` (or `import :partition;` inside the
  same module); otherwise it offers a header-unit import. A plain header-unit import can be converted back to
  `#include`; `export import` is not converted because an include cannot re-export. Conditional includes are left
  alone.
- **Implementation-unit scaffolding** is offered as a `refactor.rewrite` code action on a module interface without an
  implementation unit. It creates the missing source file and never overwrites an existing one. A primary interface
  produces `module m;`; a partition interface produces `module m:part;` followed by `import :part;`.
- `cppls.createModuleInterface` creates a module interface wrapper from a header; see below.
- `cpp_inspect modules` (alias `module-graph`) reports the project's module/import graph; see [`inspect.md`](inspect.md).

### `cppls.createModuleInterface`

The command is advertised in `executeCommandProvider` and invoked with `workspace/executeCommand`:

```json
{
  "command": "cppls.createModuleInterface",
  "arguments": [{ "uri": "file:///src/widget.h" }]
}
```

The first argument may be a URI string, `{ "uri": "..." }` or `{ "textDocument": { "uri": "..." } }`. The server
applies the result with `workspace/applyEdit` and returns a JSON result containing `uri`, `path`, `applied` (or
`null` when the client did not answer the apply request) and `failure` when the client supplied a reason.

The command creates `<module>.cppm` beside the header, deriving the module name from the sanitized header stem. The
header remains in the global module fragment:

```cpp
module;
#include "widget.h"
export module widget;

// Add export declarations or move declarations here to export them.
```

The command does not guess which names to export. It refuses a non-header, a file that is already a module unit, a
header outside the project, and a header that already has a module interface beside it. It does not edit build files
or add the new file to a build target.

## Limits

- No compilation, linking, BMI/PCM production, or compiler-exact module diagnostics.
- No reading of prebuilt BMIs or module metadata from build databases (`provides`/`requires`, BMI paths,
  `visible-sets`). Module resolution is source-based.
- No module-aware incremental invalidation; edit invalidation follows the include graph and its directive environment.
- Visibility and reachability follow the rules above; exhaustive coverage of every dependent-name reachability rule is
  not claimed.
- Module and partition renames and scaffolding edit source files only. File renames, include paths, build-system
  entries and module build outputs are outside the server's edits.
- The module graph inspector is built from summaries. Unresolved header units are absent from the graph and remain
  diagnostics; a non-zero `pending_*` count means indexing was still in progress when the answer was produced.
- The generated module interface wrapper needs explicit `export` or `export using` declarations before importers can
  name the header's declarations.
- File creation through workspace edits requires a client that supports `workspace.workspaceEdit` resource operations
  and `documentChanges`.

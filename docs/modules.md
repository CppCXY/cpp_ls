# C++ modules

This is the support statement for C++20 modules. The general language and LSP tables are in
[`cpp-support.md`](cpp-support.md); configuration and build-database handling are in
[`configuration.md`](configuration.md).

cpp_ls reads module **source** and uses it as a semantic index. It does not compile module units, produce
or consume BMIs/PCMs, or link modules. The limits of the source-level model are listed under
[Boundaries](#boundaries).

## Supported syntax

The four module-unit forms are parsed and indexed:

| Form | Example |
| --- | --- |
| Primary module interface unit | `export module m;` |
| Module implementation unit | `module m;` |
| Module partition interface unit | `export module m:part;` |
| Module partition implementation unit | `module m:part;` |

Global module fragments (`module;`) and private module fragments (`module : private;`) are recognized and
recorded. `export` declarations, `export { ... }` blocks and `export namespace` regions are indexed with
an exported flag.

These import forms are recognized:

- `import M;` and `export import M;`
- `import :part;` and `export import :part;`
- `import <header>;` and `export import <header>;`
- `import "header";` and `export import "header";`

## Resolution

- **Named modules** resolve from the project index first, then from module naming conventions (including
  `.cppm`, `.ixx`, `.ccm` and related extensions), and then from a module manifest when one exists.
- **Partitions** resolve against the module declared by the importing file. A partition can be imported
  only from inside its own module. A partition implementation unit has no implicit import of its
  partition interface and must write `import :part;`.
- **Header units** use the same include search as `#include`. A miss is reported as an explicit
  `UnknownHeaderUnit`-style outcome, never as an empty header.
- **Conditional imports** carry their preprocessor guard and source position. Imports in inactive
  branches do not contribute to resolution or visibility.
- **Standard modules** `std` and `std.compat` are found from the toolchain's module source (libstdc++'s
  `bits/std.cc`, MSVC's `modules/std.ixx`, libc++'s module files, and `libc++.modules.json` when present).
  This is source discovery, not BMI discovery.

## Macros, visibility and reachability

A module unit owns its macro environment. An `import` edge carries declarations, not macro state; an
`#include` edge still follows textual include semantics. The global module fragment keeps its includes
in the global module.

An imported module's declarations are visible only through its interface. The visibility walk follows
re-exported module, partition and header-unit edges; a plain `import` remains local to the unit that
writes it. A primary module implementation unit implicitly sees its primary interface unit. A private
module fragment (`module : private;`) is a boundary for both declarations and imports: nothing after it
reaches an importer.

Visibility and reachability are separate. Files included by a module interface, and files in its rendered
translation-unit closure, remain reachable for understanding exported declarations, but their unexported
namespace names do not become names an importer can write. Class-member reachability is modelled
explicitly; coverage of every dependent-name reachability rule is not claimed. An exported
using-declaration re-exports the declaration it names even when that declaration is written in an
included header, so type and member queries can follow it; the header's other names remain private.

## Diagnostics

The module-semantics check reports:

- `module-interface-duplicate` — more than one primary interface unit declares a module.
- `module-import-cycle` — a module interface imports a module that reaches it again.
- `module-import-implementation` — an import resolves only to an implementation unit.
- `module-name-mismatch` — a file found by the naming convention declares a different module.
- `module-partition-mismatch` — a partition import finds a unit that does not declare that partition,
  or appears where no module is declared.
- `module-export-misplaced` — `export` in an implementation unit, after `module : private;`, or before
  the module declaration.
- `module-header-unit-not-found` — a header-unit import whose header no include search finds. The message
  lists the search locations it tried.
- `module-header-unit-is-module` — a header-unit import resolves to a file that is actually a module
  interface or implementation unit.

A module that no project file declares may live outside the project; that is reported as a note, not as a
hard error.

## Editor features

- Module-name completion after `import` and `module`.
- Hover, go-to-definition and document links for module declarations, module/partition imports and module
  names.
- Semantic tokens for module/import keywords and module names, including when an ordinary variable shares
  the keyword's spelling.
- References and code-lens counts that include files importing a module interface.
- **Module and partition rename** updates declarations and imports across the project. The search reads
  written source with preprocessor directives masked, so imports in inactive branches are included.
  Module and partition ranges are kept separate. Renames are source-text only: they do not rename files,
  include paths, build-system entries or BMIs. A rename is refused while indexing is pending, when a
  project file cannot be read or is not held, for a file outside the project root, for an invalid dotted
  name, or when the new module/partition is already declared.
- **Include/import conversion** is offered at a resolved, unconditional `#include`. If the included file is
  a module interface or a module interface includes it, the action offers `import module;` (or
  `import :partition;` from inside the same module); otherwise it offers a header-unit import. A plain
  header-unit import can be converted back to `#include`; `export import` is not converted because an
  include cannot carry the re-export. Conditional includes are left alone.
- **Implementation-unit scaffolding** is offered as a `refactor.rewrite` code action on a module interface
  that has no implementation unit. It creates the missing paired source file and never overwrites an
  existing one. A primary interface produces `module m;`; a partition interface produces `module m:part;`
  followed by `import :part;`.
- `cpp_inspect modules` (alias `module-graph`) reports the project's module/import graph; see
  [`inspect.md`](inspect.md).
- **`cppls.createModuleInterface`** is the server command that creates a module interface wrapper from a
  header; see below.

### `cppls.createModuleInterface`

The command is advertised in `executeCommandProvider` and invoked with `workspace/executeCommand`:

```json
{
  "command": "cppls.createModuleInterface",
  "arguments": [{ "uri": "file:///src/widget.h" }]
}
```

The first argument may be a URI string, `{ "uri": "..." }`, or
`{ "textDocument": { "uri": "..." } }`. The server applies the result with `workspace/applyEdit` and
answers a JSON result containing `uri`, `path`, `applied` (or `null` when the client did not answer the
apply request) and `failure` when the client gave a reason.

The command creates `<module>.cppm` beside the header, deriving the module name from the sanitized header
stem. It keeps the header in the global module fragment:

```cpp
module;
#include "widget.h"
export module widget;

// Add export declarations or move declarations here to export them.
```

The wrapper does not guess which names to export. The command refuses a non-header, a file that is
already a module unit, a header outside the project, and a header that already has a module interface
beside it. It does not edit CMake/build files or add the new file to a build target. The header wrapper is
created only by this command; it is not a code action.

## Boundaries

- No compilation, linking, BMI/PCM production, or compiler-exact module diagnostics.
- No reading of prebuilt BMIs or build-database module metadata (`provides`/`requires`, BMI paths,
  `visible-sets`). Module resolution is source-based.
- No module-aware incremental invalidation. Edit invalidation follows the include graph and its directive
  environment.
- Visibility and reachability follow the rules described above; exhaustive coverage of every
  dependent-name reachability rule is not claimed.
- Module/partition rename and file scaffolding change source files only; file renames, include paths,
  build-system entries and module build outputs are outside the server's edits.
- The module graph inspector is built from summaries. Unresolved header units are absent from the graph
  and remain diagnostics; a non-zero `pending_*` count means indexing was still in progress.
- The generated module interface wrapper needs explicit `export` or `export using` declarations before
  importers can name the header's declarations.
- File creation via workspace edits requires a client that supports `workspace.workspaceEdit` resource
  operations and `documentChanges`.

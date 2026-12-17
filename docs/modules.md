# C++ modules

This is the support statement for C++20 modules. The general language and LSP tables are in
[`cpp-support.md`](cpp-support.md); configuration and build-database handling are in
[`configuration.md`](configuration.md).

The short version: cpp_ls reads module **source** and uses it as a semantic index. It recognises the
standard unit shapes and import forms, resolves project modules and the standard library's source
modules, and exposes module names through the editor. It does **not** compile module units, produce
or consume BMIs, or link modules. Several of the standard's visibility and re-export rules are still
implemented as approximations; this document names them rather than presenting the current state as
complete language support.

## 1. Current support

### Unit syntax and declarations

The parser and `ModuleInfo` distinguish the four module-unit forms:

| Form | Example |
| --- | --- |
| Primary module interface unit | `export module m;` |
| Module implementation unit | `module m;` |
| Module partition interface unit | `export module m:part;` |
| Module partition implementation unit | `module m:part;` |

Global module fragments (`module;`) and private module fragments (`module : private;`) are recognised
and recorded in `ModuleInfo`. `export` declarations, `export { ... }` and `export namespace` regions
are indexed with an `exported` flag. See
[`crates/cpp_code_analysis/src/sema/module_info.rs`](../crates/cpp_code_analysis/src/sema/module_info.rs).

### Import forms and resolution

The following declaration forms are parsed and recorded:

- `import M;`
- `export import M;`
- `import :part;`
- `export import :part;`
- `import <header>;`
- `export import <header>;`
- `import "header";`

`ModuleInfo` and `ModuleGraph` keep the target kind and the re-export flag. Module names are resolved
from the project index first, then through naming conventions (dotted names as paths, with the usual
`.cppm`, `.ixx`, `.ccm` and related extensions), and through a manifest when one describes the module.
Header units use the same include search as `#include`. A miss is reported as one of several explicit
states (`UnknownModule`, `UnknownPartition`, `UnknownHeaderUnit`, ...), never as an empty module.

The standard-library modules `std` and `std.compat` are found from the toolchain's module source:
libstdc++'s `bits/std.cc`, MSVC's `modules/std.ixx`, and libc++'s `.cppm` files, including
`libc++.modules.json` when present. This is source discovery, not BMI discovery: the source unit is
read as a program to obtain its exported declarations.

### Macro model

Module units own their macro environment. An `import` edge carries declarations and no macro state;
an `#include` edge inside a module still carries ordinary textual include semantics. The global module
fragment retains include semantics above the module declaration. This distinction is covered by
`crates/cpp_code_analysis/tests/suite/module_semantics.rs`.

### Visibility

The visibility walk follows module, partition and header-unit imports, and applies the `exported` flag
to declarations that are in view through an import. Module implementation units implicitly see the
primary interface unit. Partitions and implementation units are kept distinct so that an `import m;`
never resolves to an implementation unit or a partition.

The current walk is deliberately broader than the standard in several places:

- A `ModuleReading` stored in a summary currently records only the imported names and resolved paths.
  The re-export flag is not part of that record, so a plain `import` and an `export import` are not
  distinguished when a module's interface is traversed for an importer. See
  [`crates/cpp_code_analysis/src/cache/summary.rs`](../crates/cpp_code_analysis/src/cache/summary.rs).
- Files included by a module interface are kept in importer visibility so that exported
  `using`/namespace declarations can be resolved against them. That makes declarations from those
  headers visible more widely than the export rules allow.
- A module's rendered translation-unit closure is treated as visible to its importers. This makes a
  file seen only inside the module (and a type reached for member information) nameable from the
  importer.

These are approximations chosen in the direction of offering a name rather than hiding one. They are
the main reason module completions can occasionally offer names a compiler would reject.

### Program reads

An imported module interface can be read as a full translation unit, so declarations, members and
types come from the module's own environment rather than from `#include`-only summaries. `import std;`
and project modules use this path. The program's rendering and facts are cached; a completed per-file
record pass is marked so later sessions do not repeat it. See
[`crates/cpp_code_analysis/src/session/units.rs`](../crates/cpp_code_analysis/src/session/units.rs).

### Editor features

The server currently provides:

- module-name completion after `import` and `module`;
- hover on module names, module declarations and import declarations;
- go-to-definition and document links for module and partition imports;
- semantic tokens for module/import keywords and module names;
- a code action that adds an `import` (rather than an `#include`) for a name declared by a module
  interface;
- information diagnostics for a module or partition the project cannot name, with toolchain-specific
  guidance where the compiler was identified;
- references and code-lens counts that include files importing a module interface.

Module-name/partition **rename** and larger module refactorings are not implemented yet.

## 2. Known gaps and roadmap

### P0 — module-semantics correctness

1. **Preserve and honour re-exports.** Store the import kind and re-export flag in `ModuleReading`,
   including module, partition and header-unit imports. The visibility walk should follow a plain
   import only for the importing unit itself; only an `export import` should make that dependency's
   names visible to importers of the module. This is the first implementation milestone.
2. **Separate visibility from reachability.** A type needed to understand an exported declaration is
   reachable without every declaration in the file that defines it becoming a name the importer can
   write. This is required before the included-header/unit-closure approximation can be removed
   without losing standard-library completions.
3. **Enforce private module fragments.** `module : private;` is recorded as a flag but is not a
   boundary in the summary or in visibility. Declarations after it must not be exported to importers,
   and an `export` inside it should be diagnosed.
4. **Partition implementation units.** Add the implicit import from a partition implementation unit
   to its partition interface unit. The current implicit import covers only the primary module
   interface. See
   [`crates/cpp_code_analysis/src/index/project/macro_walk.rs`](../crates/cpp_code_analysis/src/index/project/macro_walk.rs).
5. **Conditional imports.** An `import` inside a preprocessor condition is currently treated as
   unconditional. It should be evaluated like a guarded `#include` (or explicitly reported as the
   approximation it is).
6. **Module-specific diagnostics.** Add checks for duplicate primary interfaces, import cycles,
   importing an implementation unit, partition/module-name mismatches, invalid `export` placement,
   and unresolved header units.

### P1 — build-system and BMI integration

- Read the module metadata that CMake's build database carries (`provides`, `requires`, BMI paths and
  `visible-sets`). Today only the compiler arguments are read; see
  [`configuration.md`](configuration.md#the-two-database-formats).
- Recognise compiler module arguments and map module names to prebuilt BMIs where no source interface
  is available (`/reference`, `/ifcSearchDir`, `-fmodule-file`, `-fprebuilt-module-path`, ...).
- Wire module dependencies into incremental invalidation. The module graph has reverse-edge queries
  (`importers_of`, `dependents_of`), while the session's edit-invalidation entry point currently
  walks the include graph's reverse edges. Module interface and partition changes should have an
  explicit invalidation path.

### P2 — editor workflows

- Rename a module or partition and update its imports.
- Convert `#include` to `import` (and back when a header is not importable), create a module interface
  from a header, and generate an implementation unit.
- Add header-unit diagnostics to the same quality as named-module diagnostics.
- Expose the module/import graph as a navigable view or an inspector command.

## 3. Non-goals

- Compiling or linking modules, producing compiler BMIs, and agreeing with a compiler's module-related
  diagnostics. See the "supported" definition in [`cpp-support.md`](cpp-support.md#what-supported-means-in-this-document).
- Guessing a module's names when only an opaque BMI exists. The honest state is "unknown"; the P1
  work is to recognise that state from build metadata, not to invent declarations.

## 4. Implementation map

| Concern | Where |
| --- | --- |
| Unit kinds, fragments, import targets | `crates/cpp_code_analysis/src/sema/module_info.rs` |
| Import resolution, standard-module manifests, module graph | `crates/cpp_code_analysis/src/sema/modules.rs` |
| Summary record and re-export/cached module shape | `crates/cpp_code_analysis/src/cache/summary.rs`, `summary_codec.rs` |
| Visibility walk and exported-bit filtering | `crates/cpp_code_analysis/src/index/project/macro_walk.rs` |
| Program reads and module-interface scheduling | `crates/cpp_code_analysis/src/session/units.rs` |
| Module LSP queries | `crates/cpp_code_analysis/src/session/queries.rs`, `crates/cpp_ls/src/handlers/` |

## 5. Tests

- `crates/cpp_code_analysis/tests/suite/module_info.rs` — unit kinds, fragments, import forms,
  re-export parsing.
- `crates/cpp_code_analysis/tests/suite/module_semantics.rs` — macro isolation, global fragment,
  graph-level re-export edges.
- `crates/cpp_code_analysis/tests/suite/modules.rs` — resolution outcomes, partitions, standard
  modules, visibility and module notes.
- `crates/cpp_ls/tests/suite/module_implementation.rs` and the handshake tests — interface-to-
  implementation navigation and background module reads.

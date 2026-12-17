# C++ modules

This is the support statement for C++20 modules. The general language and LSP tables are in
[`cpp-support.md`](cpp-support.md); configuration and build-database handling are in
[`configuration.md`](configuration.md).

The short version: cpp_ls reads module **source** and uses it as a semantic index. It recognises the
standard unit shapes and import forms, resolves project modules and the standard library's source
modules, and exposes module names through the editor. It does **not** compile module units, produce
or consume BMIs, or link modules. Some of the standard's visibility and reachability rules are still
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

`ModuleInfo`, `ModuleGraph` and the summarised `ModuleReading` keep the target kind and the re-export
flag. Module names are resolved from the project index first, then through naming conventions (dotted
names as paths, with the usual `.cppm`, `.ixx`, `.ccm` and related extensions), and through a manifest
when one describes the module.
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

The visibility walk follows the imports a unit writes and applies the `exported` flag to declarations
that are in view through an import. When it crosses into another module, it follows that module's
module, partition and header-unit edges only when they are `export import`; a plain `import` stays
with the unit that writes it. A primary module implementation unit (`module m;`) implicitly sees the
primary interface unit; a partition implementation unit (`module m:part;`) has a partition and therefore
no implicit import — it must write `import :part;` for its partition interface. Partitions and
implementation units are kept distinct so that an `import m;` never resolves to an implementation unit
or a partition.

A private module fragment (`module : private;`) is a boundary: declarations, imports and includes after
it do not reach an importer. The fragment's start offset is kept in the summary, declarations after it
are not marked exported, and files reachable only through the fragment's includes are removed from the
unit closure an importer receives.

Visibility and reachability are separate. Files included by a module interface, and files in its
rendered translation-unit closure, remain in the reachable file set so that exported declarations can
be understood, but their unexported namespace names do not become names an importer can write. A class
whose name is visible keeps its members available for member lookup even when the header that declares
them was included by the module. Closure files are marked import-reachable when added, and an
`#include` in a module's translation unit inherits the same marking unless another route already made
the file include-visible.

The split is currently explicit for class-member reachability; it is not a full model of every
dependent-name reachability rule.

**Imports are selected by their preprocessor conditions.** A module, partition or header-unit import
carries its conditional guard and its source offset in the summary. The root walk evaluates it in the
same source-order stream as macros and includes, so a `#define` before the import decides whether it is
active; a downstream module edge is evaluated against the walk's macro state before it is followed.
An import in an inactive branch no longer contributes to visibility.

### Module diagnostics

The module-semantics check reports the structural mistakes a C++ compiler rejects:

- `module-interface-duplicate` — more than one primary interface unit declares a module.
- `module-import-cycle` — a module interface imports a module that reaches it again.
- `module-import-implementation` — an import resolves only to an implementation unit, primary or
  partition.
- `module-name-mismatch` — a file found by the module naming convention declares a different module.
- `module-partition-mismatch` — a partition import finds a unit that does not name that partition, or
  appears where no module is declared.
- `module-export-misplaced` — `export` in an implementation unit, after `module : private;`, or before
  the module declaration.
- `module-header-unit-not-found` — a header-unit import whose header no include search finds.

The scanner supplies import resolutions the index cannot: a file that exists but declares another module
is a code mistake, while a module nothing in the project declares may live outside the project and is
still only a note (`module-note`).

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
- semantic tokens for module/import keywords and module names, even when a variable in the file shares
  the keyword's spelling;
- a code action that adds an `import` (rather than an `#include`) for a name declared by a module
  interface;
- information diagnostics for a module or partition the project cannot name, with toolchain-specific
  guidance where the compiler was identified;
- references and code-lens counts that include files importing a module interface.

Module-name/partition **rename** and larger module refactorings are not implemented yet.

## 2. Known gaps and roadmap

### P0 — module-semantics correctness

Re-export flags are carried by module, partition and header-unit edges in `ModuleReading`; the
visibility walk follows them only across an `export import`, and visibility and reachability are split
for imported translation-unit files. Private module fragments, conditional imports and the module
diagnostics above are implemented. No P0 semantic-correctness item remains open.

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
| Module diagnostics | `crates/cpp_code_analysis/src/sema/check/module_semantics.rs`, `session/diagnostics.rs` |
| Module LSP queries | `crates/cpp_code_analysis/src/session/queries.rs`, `crates/cpp_ls/src/handlers/` |

## 5. Tests

- `crates/cpp_code_analysis/tests/suite/module_info.rs` — unit kinds, fragments, import forms,
  re-export parsing.
- `crates/cpp_code_analysis/tests/suite/module_semantics.rs` — macro isolation, global fragment,
  graph-level re-export edges.
- `crates/cpp_code_analysis/tests/suite/modules.rs` — resolution outcomes, partitions, standard
  modules, module notes and plain-import versus re-export visibility, including after a module
  program read; the implicit-import boundary between primary and partition implementation units; and
  private module fragment visibility, conditional imports and module diagnostics.
- `crates/cpp_code_analysis/src/session/tests/closure.rs` and `names.rs` — reachable members of a
  visible class, while unexported names from a module's included headers stay private.
- `crates/cpp_ls/tests/suite/module_implementation.rs` and the handshake tests — interface-to-
  implementation navigation and background module reads.

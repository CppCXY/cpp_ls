# Changelog

All notable changes to `cpp_ls` are recorded here. The format follows [Keep a Changelog](https://keepachangelog.com/),
and the project adheres to [Semantic Versioning](https://semver.org/).

## [0.7.1] - UnRelease

### Added

- **Legacy file encodings.** `[workspace] fallback_encoding` names a WHATWG encoding (`gbk`, `shift_jis`,
  `windows-1252`, …) for local source files that are not valid UTF-8. Files are still read as UTF-8 first; LSP
  buffers are always UTF-8 and are not re-decoded. `cpp_inspect` and `cpp_check` read local files through the same
  fallback.

### Fixed

- **Unscoped enumerator completion.** An unscoped enumerator declared at file scope, including one in an included
  header, is offered by unqualified completion. It was already resolved by hover and definition; completion filed it
  under its enumeration and looked only at declarations whose scope was the file.
- **Array and nested aggregate inlay hints.** A declared array's outer braces are the array's elements, not its
  element type's fields, so `Field xs[] = {{}}` no longer draws `.aaa =` on the inner brace. Explicit nested braces
  are followed to the element or field type and name that type's fields inside the inner braces.
- **Nested designator completion.** A `.` inside nested initializer braces resolves the array element or designated
  field type instead of falling back to the names in scope: `Field xs[] = {{ .| }}` lists `Field`'s fields, and
  `.inner = { .| }` lists the type of `inner`.
- **Not Auto Format On Save**: Code is no longer formatted on autosave; it now depends on your editor settings.

### Performance

- **Inlay hint brace classification.** Nested aggregate hints now inspect the first non-trivia token kind and slice
  only the type head or designator they need, instead of allocating a node's entire text for `starts_with` checks.


## [0.7.0] - 2026-12-18

### Added

- **C++20 module semantics.** Imported modules now expose only exported declarations. Re-exported module, partition
  and header-unit edges are followed; private module fragments, conditional imports and implicit-import rules are
  enforced. Visibility and reachability are separate: declarations named by exported using-declarations and members
  of reachable classes stay reachable for type and member queries, while unexported ambient names in included headers
  do not become importable names.
- **Module diagnostics.** Added `module-interface-duplicate`, `module-import-cycle`, `module-import-implementation`,
  `module-name-mismatch`, `module-partition-mismatch`, `module-export-misplaced`, `module-header-unit-not-found` and
  `module-header-unit-is-module`.
- **Module editor workflows.** Rename module and partition names across declarations and imports; convert `#include`
  to named-module or header-unit imports and back; create a module interface wrapper with the
  `cppls.createModuleInterface` command; generate a missing implementation unit as a code action. `cpp_inspect modules`
  reports the summary-based module graph.
- **Function-try-block parsing.** A function-try-block is represented as one declaration with its handler sequence.
- **Compiler builtins and clang-cl.** clang-cl is recognized as a toolchain dialect. Implicit declarations for common
  GCC, Clang, MSVC and clang-cl builtin functions take part in type inference and overload checking.
- **C++26 reflection parsing.** Added parsing for annotation operands, `consteval` block declarations, spliced
  declarations and bare type splices in type-only positions.
- **Workspace load API.** `cpp_code_analysis::workspace` provides an explicit dependency graph for loading summaries,
  renderings and program units through `Need`, `ArtifactKey`, `LoadPlan` and `Workspace`.
- **Ascend C inlay hints.** `kernel<<<blockDim, l2ctrl, stream>>>(args)` names its three launch-configuration
  positions and takes the kernel's parameter names from the kernel declaration (the `parameter_names` category).
- **Ascend C vocabulary.** The SIMD, SIMT, Cube/Vector and launch-bound qualifiers (`__simd_vf__`, `__simt_vf__`,
  `__mix__`, `__launch_bounds__`, …) now complete and hover in an Ascend C project.

### Changed

- **Reading model.** Preprocessor directives are read from source and masked before parsing; written, directive and
  cooked readings are separate. Request paths use written tokens and rendered views with mapped ranges, replacing the
  raw buffer-view pipeline and the parser's own preprocessor-directive grammar.
- **Workspace loading.** Summary, rendering and program reads are scheduled as artifacts in the dependency graph.
  Completion loads members through the same graph, and a program records the interface unit it was read for.

### Fixed

- **Enumerator value hint position.** The hint for an enumerator without a trailing comma was mapped through the
  rendering by its start and landed on the next line (after the brace); end-position type hints now map with the
  reading's end, so `S_MTE3` gets `= 22` on its own line.
- **Template arguments of a class template's member.** Calls such as `xGm.SetGlobalBuffer(...)` and
  `sumLocal.SetValue(...)` no longer show a deduced `<T = …>` hint: the member is not a function template, and only a
  declaration's own `template <…>` parameters are deduced.
- **Ascend C C-style casts.** `cstyle-cast` no longer reports a cast to an Ascend C memory-space type
  (`(__gm__ float*)x`); `static_cast` cannot change the address space. Other casts still report.
- **Ascend C qualifiers.** `__simd_vf__`, `__simd_callee__`, `__simt_vf__`, `__simt_callee__`, `__mix__`, `__cube__`,
  `__vector__`, `__aicpu__`, `__forceinline__`, `__noinline__`, `__launch_bounds__`, `__maxnreg__` and
  `__schedmode__` were parsed but missing from completion and hover.
- **Qualified out-of-class definitions.** Template-id declarators such as `std::size_t Widget<T>::compute(...)`
  are no longer swallowed into the declaration specifier sequence. That misparse created a phantom `size_t`
  function fact and made hover on `std::size_t` display the wrong declaration.
- **Completion budget.** A completion list cut by the 1000-item budget now reports `isIncomplete`, so a client asks
  again with the typed prefix instead of filtering only the truncated page.
- **`cpp_inspect` protocol.** `caps` now lists the `rendering` command; batch success answers include the same
  `command` field as single answers, and the protocol description no longer names a `query` field that was never
  emitted. Rendering in batch mode now binds `at` to the cooked rendering rather than the written-file position.
- **Library implementation files.** `[[library]] headers_only` now defaults to true and, when set to false, also
  indexes implementation files under the library root. Previously the key was accepted but had no effect.
- **Module navigation.** Import definition, hover and document links resolve through rendered offsets; hover on an
  import names its interface; module declarations show name, unit kind, file and comment. Signature help for a module
  interface can fall back to the stored parameter list when candidate offsets do not match the rendering. Module
  interfaces are queued before their summaries are indexed, and an already queued interface no longer causes repeated
  scheduling.
- **Exported using-declarations.** Declarations named by exported using-declarations are now reachable through their
  target facts. This restores member and static-member completion through aliases such as `nlohmann::json`; using-alias
  targets inside conditional class bodies resolve correctly, and `cpp_inspect` reads imported module programs so its
  answers match the server.
- **Hover.** Lambda variables show their capture, parameters, qualifiers and return type; macro expansion text is
  restored and large undecided overload sets are shortened; a resolved declaration wins over an uninvoked function-like
  or conditional macro. Declaration locations use the declaration file's coordinates, annotation operands resolve,
  and names in inactive regions are labeled.
- **Completion.** Qualified names are resolved through using-directives; using-directive arguments offer only
  namespace names and the directive form is offered as a snippet; the synthetic directive binding is no longer
  offered as a variable. Case-insensitive prefix matching handles typed uppercase initials, and C files no longer
  receive C++ keywords.
- **Inlay hints.** Reference bindings are no longer annotated as conversions; conversion hints are mapped to the
  correct file positions after rendering.
- **Parser declarations and templates.** Fixed template declarations in statement blocks, `__extension__` before
  using-declarations, trailing declarator specifiers on class definitions, casts to builtin character types and GNU
  `__int128`, template-parameter restoration across rollback, duplicate parameter declarations, qualified
  template-parameter names, dependent qualified-member comparison, and parenthesized template-id plus concept-id
  parsing.
- **Name resolution and inference.** Inline and unnamed namespaces resolve for navigation and inlay hints; constraints
  are read from the typed AST so qualified constraints such as `n::A<T>` bind their parameter; template deduction
  strips cv qualifiers; function-type parameter lists keep nested commas; scoped-enumerator membership, lambda-valued
  variables and immediately invoked lambdas are classified correctly. Constrained template parameters bind their names,
  semantic-token ranges follow written coordinates, readonly modifiers propagate to uses, and `#include_next` origins
  are preserved.
- **C and C++ requests.** Completion, hover, selection and header jumps use the file's own language instead of
  re-parsing it as C++; completion follows the selected language.
- **C++26 headers and typing.** Reflection calls, pack indexing and member-pointer template arguments parse in the
  GCC 16.2 C++26 libstdc++ headers; the `std` namespace from `<bits/utility.h>` is no longer leaked into later
  headers. `std::define_static_array` produces a `std::span<const T>` result, so `size()` and indexing resolve.
- **Layout.** A base class with an unresolved layout is no longer treated as empty; the layout is withheld instead of
  reporting incorrect sizes and alignments.
- **Preprocessing.** A macro binding remains in force until a later `#undef`, and macro-opened scopes and split
  declarations are read from the preprocessor's written view.

### Performance

- **Analysis requests.** Requests reuse the file's parse and share one shape table; inlay hints walk the tree once;
  alias and operator substitutions stay structural; declaration tables are threaded through queries, and a file view
  owns its syntax analysis.
- **Cache and module loading.** Deep `ComputedType` trees (up to 8192 nodes) are kept in stored program facts, so the
  standard module is no longer re-read on every start. Per-file record warming is recorded per program, and allocator
  pages are returned after program reads. Opening a file queues only the module interfaces it imports rather than
  every module interface in the project.
- **Lookup and semantic tokens.** Written token and directive readings are cached; written spans are resolved by
  binary search; inline-namespace lookup examines candidates for the requested name instead of scanning declarations;
  semantic tokens reuse cached tokens and classify predefined macros from the token stream.

### Documentation

- Rewrote the README, reference documentation and contributor guides for configuration, C and C++ support, modules,
  `cpp_check` and `cpp_inspect`; completed the diagnostic and option tables and removed stale links.

## [0.6.1] - 2026-12-11

### Added

- **Include Cleaner.** `unused-include` reports a direct include whose closure contributes nothing this file uses and
  carries a removal fix. It is enabled with `[diagnostics] include_cleaner = true`.
- **Fixable style diagnostics.** Style findings carry compact repair recipes and code actions, including
  `use-nullptr`, `use-override`, `use-auto`, `braces-around-statements`, `simplify-boolean-expr`, `else-after-return`,
  `unused`, `missing-return`, `cstyle-cast` and `implicit-bool-conversion`.
- **Localized diagnostics.** Check diagnostics built with format strings and Unreal diagnostics now use the selected
  locale.

### Changed

- **Analysis executor.** Analysis jobs run on one CPU compute executor instead of a global rayon pool. Cook renders and
  decodes per file, and the index reuses a worker pool with a wider cold-start wave.
- **Parser lookahead.** Template-id and qualified-name lookahead are bounded, and angle-bracket matching runs in one
  pass.

### Fixed

- Static members resolve through a type alias.
- Hover presents using-declarations as types and stops inventing template aliases.
- Members of `std::pair` behind a `std::map` iterator are available.
- A const-removing C-style cast is offered as `const_cast`, and iterator aliases keep their own names.
- A template-id qualifier keeps its declarator.

### Performance

- The loader reports its stages and returns allocator pages after loading. Parallel indexing and cooking use the
  shared compute pool.

## [0.6.0]

- **Refactor Type System**

- **Enhance Inlayhint Support**

- **Switch Header Context** (`cppls.switchHeaderContext`, also on the editor's right-click menu). A header has no
  compilation of its own: the server resolves which translation unit interprets it (`[header_context]`, the source
  beside it, or the include graph), and this command lets the reader choose among those units. The file is then
  analysed in the chosen unit's environment — its macros, include paths and language — so diagnostics, inlay hints,
  semantic tokens and inactive regions all follow, and `Auto` returns to the project's own resolution. The requests are
  the extension methods `textDocument/headerContext` and `textDocument/switchHeaderContext`; a server too old for them
  is reported as a warning, not a failed command.

### Fixed

- **A broken file no longer turns into a 30 000-deep tree.** The recovery for a failed expression statement — and for
  any statement rule that gave up part-way — *detached* its node instead of ending it, and the tree builder balances a
  detached node at the end of the stream, so every statement written after it became a **child**: one level of depth
  per failure. A file of 30 177 failed lines (`libcxxabi/test/DemangleTestCases.inc`, an array-initialiser fragment
  parsed as a translation unit) came out **29 928 deep**, deep enough that the scope walk overflowed its 16 MiB stack
  and took the whole-tree index down with it. The node now ends at the cursor, which is what the missing-`;` path
  already did. Measured after the fix: the whole LLVM tree (51 041 files) indexes in 15.7 min instead of crashing.

- **`argument-count` no longer reports a standard-library function as taking zero parameters.** A program read is one
  parse, and its facts were split by file without the parameter table they were issued against — so every function a
  unit filed from a header answered an empty list, and `std::lexicographical_compare(first, last, first2, last2, pred)`
  was underlined as *"takes 0 argument(s) and this call passes more"*. The split now rebuilds each file's table from
  the parameter lists its declarations use, the lookup asks a cooked reading before requiring a summary, and the unit
  record's version moved so a cache written before the fix is rebuilt rather than believed.

## [0.5.0]

### Removed

- **The global allocator's byte counter.** `cpp_ls` installed a `Counting` wrapper around `MiMalloc` so
  `CPPLS_TRACE_ALLOCS` could report a stage's *held* bytes; every allocation and free in every release paid a relaxed
  atomic load for a trace that was off by default. The binary now installs `MiMalloc` directly, and the counter, its
  module (`cpp_code_analysis::alloc`), the `CPPLS_TRACE_ALLOCS` and `CPPLS_LIVE_CEILING_MB` variables and every
  `[memory]` line it fed are gone. What remains is `CPPLS_TRACE_MEMORY`, the session's own table estimate
  (`Session::memory_report`) — a measurement of what the analysis holds, not of the process. The pump and query traces
  the counter had been gating are now `CPPLS_TRACE_PUMP` and `CPPLS_TRACE_QUERY`.
- **The dead `perf-probe` feature.** Its only driver was `tests/allocation_probe.rs`, deleted with the other probes in
  `2dc17c8d`; every mark recorded a counter nothing incremented. The feature, `cache/perf.rs`, its marks and the
  `mimalloc-safe` dev-dependency are gone.

### Fixed

- **A typedef of a class shows its declaration, across lines.** The card's generated alias line had no type spelling to
  use for an anonymous class body, fell back to the source, and collapsed it to one line — neovim's `lcs_chars_T` was a
  single 200-character row. The fallback now keeps the declaration's own line breaks and strips `///<` comments, so the
  card reads as the file does. `typedef struct { … } T;` also no longer renders as `using T = T;`: its recorded target
  is its own name, and the source `typedef` line is the only spelling that carries the body.
- **An alias is priced as the type it names.** `typedef int64_t Integer;` answered `size 1 byte(s)` — the empty-class
  rule — because an alias has no members and the layout never looked through it. A type alias with no member list is now
  sized by its target (`Integer` 8 bytes, alignment 8), and a member spelled with an alias uses that target's size.
- **A statement's semicolon stays on its block's line.** The formatter put the `;` after a closing brace on a line of
  its own: neovim's `TEXTLOCK_WRAP({ … });` expanded to `}` / `;` because the macro's own body writes `code;` and the
  argument is a block. The `;` is now part of the brace's line (`};`), which is also what `struct S { … };` and a lambda
  statement write.
- **A header declaration reaches the file that includes it when the tool cooks.** `cpp_inspect --cook` asked for
  `Session::cook`, which renders the requested file alone: neovim's `api/vim.c` therefore had no `typebuf` (declared
  in `globals.h` by `EXTERN typebuf_T typebuf INIT(…)` after `macros_defs.h`/`input_defs.h`), and `define` answered
  `NotDeclaredHere`. The tool now performs the same unit read the server pump does (`Session::read_the_unit`), which
  files each declaration under the file that wrote it; `define typebuf` lands in `globals.h:575`, and `api/vim.c`,
  `window.c`, `ui.c` and `ex_docmd.c` diagnose cleanly. The parser-shape heuristic intended to paper over this was
  withdrawn — it accepted `EXTERN typebuf_T …` without include evidence, which C does not.
- **A completion on an open file no longer asks the pump for the file it already has.** The completion handler called
  `AnalysisState::prepare` on every request; that path takes the analysis read lock to find out the file is open, so
  while the pump held it for a program read a one-line edit cost **1609 ms**, and the first completion after the edit
  took **1857 ms**. An open buffer is already in the provider chain, and the completion's own `catch_up` rebuilds the
  summary the edit dropped; `prepare_for_completion` answers from `OpenDocuments` without the lock. Measured over the
  wire on neovim's `channel.c`: before the fix the post-edit requests were 476 / 708 / 1857 / 762 / 95 / 93 ms; after
  it, 91–702 ms with the steady ones **90–110 ms**, and `prepare` is 0 ms on every request.
- **A completion asks the current buffer's rendering for a name its own tree cannot bind, without cooking in the
  request.** `kvec_t(int64_t) ids` is an expression statement to the raw parser and an anonymous struct to the
  preprocessor, so `ids.` listed nothing and `ids` itself was missing after a fresh insertion. The editable view still
  supplies the position and the ordinary answer; when that answer has no item beginning with the typed word, the
  handler asks the **cached** current rendering. If the edit's rendering has not landed yet, the ordinary list is
  returned with `isIncomplete` set — the pump builds it, the next request answers — instead of holding the analysis
  while it renders a translation unit (the shape that made a workspace reload show 235 files forever). Measured over
  the wire on neovim's `channel.c`: `ids.` lists `capacity`, `items`, `size`; `ids` completes itself; `KV_` at an
  incomplete `kvec_t(int64_t) ifd3 = KV_` lists `KV_INITIAL_VALUE`.
- **A macro argument's token maps to its own rendering occurrence, not the previous one.** neovim's `ids.items`
  inside `DICT_OBJ(...)` has no preserved written span (the argument was substituted into a macro body), so the
  reverse start-offset walk answered with the `ids` of a `for` loop ten lines above and the hover said the type was
  unknown. The mapping now prefers a span whose `written` range contains the offset, and otherwise matches the
  spelling plus its surrounding context (`ids.` before, `[` after); `ids.items` hovers as `int64_t*`.
- **A member of a macro-declared local is resolved through the rendering.** `kvec_t(int64_t) ids = …` is an
  anonymous struct after the preprocessor and an expression statement before it, so the plain reading had no binding
  for `ids` and the hover said `` `ids` has no member `size` ``. A card that is a failed member lookup (or a
  conditional-macro card) is now re-asked against the rendering, where the struct's members are; the card reads
  `size_t size`, declared at the declaration's line.
- **A self-identical conditional macro does not hide the type it names.** neovim's `map_defs.h` writes
  `#ifdef __NetBSD__ / #define uint64_t uint64_t / #endif`; `uint64_t` hovered as "a macro whose `#define` is inside
  a conditional block" on Windows. A pass-through macro is skipped, and the standard fixed-width typedefs have their
  own card (`uint64_t` — the 64-bit unsigned integer type from `<stdint.h>`).
- **Macros complete while their declaration is still being typed.** `kvec` before `kvec_t(int64_t) ids` is an
  expression statement to the parser until the `(`, so the declaration-shaped name query offered none of `kvec.h`'s
  macros. Ordinary code completion now includes the file's own and its direct includes' macros, filtered by the
  prefix like every other name; `kvec`, `KV_I` and `KV_INI` all keep the candidate.
- **An assignment is not the condition of a following conditional.** `m = ptr ? a : b` was parsed as
  `(m = ptr) ? a : b`, so `assign-type-check` compared `ptr`'s pointer type against `m`'s `int` — neovim's
  `ex_getln.c:3055` was reported for a valid expression. The conditional's condition now stops above the assignment
  family and the assignment is folded after it, right-associatively, including `>>=` and a braced right-hand side.
- **A conditional branch's `static` is not the definition's.** main.c's `#ifdef MAKE_LIB` branches merge `nvim_main`
  and `main` into one declaration; the `#else` side was read as an old-style parameter list, and walking it for
  modifiers found a body-local `static`. `nvim_main` was drawn as `static int nvim_main` although the source and the
  preceding declaration both say `int`. The modifier walk now stops at `OldStyleParameterList`, and the fact is
  `modifiers = 0`. `FORMAT_VERSION` 62 → 63.
- **A pointer converts to `bool`.** `assign-type-check` treated the scalar-to-`_Bool` conversion as no conversion at
  all, so neovim's `bool setrgbf = tui->ti.defs[kTerm_set_rgb_foreground];` (a `const char *`) was reported twice.
  A pointer (through qualifiers, or an array that decays) into `bool`/`_Bool` is now an implicit conversion in both
  C and C++.
- **A C enumerator is visible across files, and its card reads its own enum's value.** In C an enumerator is an
  ordinary name in the enclosing scope; the index filed `EVENT_BUFADD` with `scope: auto_event` and the in-scope
  lookup dropped it as if the enum were a class. A `.c` file now keeps unscoped enumerators (`enum class` keeps the
  C++ scoped exclusion), so `EVENT_BUFADD` jumps to `auevents_enum.generated.h`. The card also walked the *caller's*
  tree at the header's offset and printed `= 3`; it now counts in the declaring file and prints `EVENT_BUFADD = 0`,
  "an enumerator of `auto_event`".
- **An alias cycle no longer overflows the stack.** `operator_returns_of` followed the first declaration of a name,
  whatever its kind: `typedef struct proc { … } Proc;` plus a variable `Proc proc;` made it follow `Proc` → the
  variable's `type_of` → `Proc` forever. Opening neovim's `channel.c` (`proc->status`) killed the server's worker with
  a stack overflow in both `undefined-field` and `param-type-check`. Only a `DeclKind::Type` declaration may be the
  alias arm now; `channel.c` diagnoses cleanly.
- **Stale generated placeholders shadowed 92 declarations.** neovim's real declaration of `api_free_luaref` is
  `build/include/lua/executor.h.generated.h:26`, and `cstr_as_string`'s is
  `build/include/api/private/helpers.h.generated.h:26`; this checkout also had 92 two-byte
  `build/src/nvim/auto/**/*.generated.h` placeholders (CRLF, from 2026-10-28) earlier in the compile command's include
  path, so both the compiler and the analysis saw only calls and reported implicit declarations. The placeholders were
  moved to `build/stale-auto-20261124`; the real generated headers now resolve, `cstr_as_string` hovers as
  `String cstr_as_string(const char* str)`, and the diagnostic is gone. This is not a case of C accepting the call:
  MinGW GCC 15.1 under `-std=gnu99` rejects an implicit function declaration outright, and this checkout has no
  `buffer_updates.c.obj` — a fresh compile of that translation unit fails until the stale generated-header directory
  is cleaned or regenerated. The cross-translation-unit fallback tried in the previous commit was a workaround for the
  same artifact and has been removed.
- **`__FILE__` answers the compile command's spelling, and `#line N "name"` is applied.** `__FILE__` used to be the
  empty literal in every rendering and `#line` was parsed and then dropped: a file whose command writes `src/a.cpp`
  now expands it to `"src/a.cpp"`, and a `#line` changes the line and file the following lines report. A GNU line
  marker (`# 100 "x.c"`), a `#line` whose number or name is a macro, and a `#line` in force at a hover card's use are
  read as well, and a condition may ask the two names (`#if __LINE__`, `#elif`, `#ifdef`, `defined`); `__LINE__`
  written directly in a run also answers its own line now, where it used to answer the run's first line.
  `context_hash` folds the spelling, so `FORMAT_VERSION` moved 57 → 58.
- **An elaborated `struct bits` no longer declares a type of its own.** `struct bits make_bits(...)`, `struct bits
  value;` and a `struct bits` parameter use the tag as a type, but the scope builder bound the bodyless class as a
  declaration in that file: a `bits` type with no members shadowed the header's definition, so `members_of("bits")`
  answered 0 and `pointer->three` reported no member while the header's summary held all four. The same held for
  `enum Color pick(void);`, where a jump on `Color` landed on the function. A tag is now bound only when its
  declaration introduces nothing else (`struct bits;`, `class Widget;`). `FORMAT_VERSION` 59 → 60.
- **Parser: the compiler-extension spellings missing from the vendor grammar.** `__alignof__` and
  `__typeof_unqual__` lex as their keywords; `_Atomic` (C11) is a type specifier in both spellings and a qualifier
  after `*`; Clang's `_Nullable`/`_Nonnull`/`_Null_unspecified` are consumed instead of becoming a parameter's name;
  `_Decimal32/64/128`, `_Float32x/64x` and `__float80` are types for a GNU target; and MSVC's `__asm` is a statement
  in both its braced and its traditional brace-less form. GNU nested functions are read in a GNU C configuration,
  `__auto_type` is the `auto` keyword, and `__based`/`__sptr`/`__uptr` are read where they are written.
  `_Complex`/`__complex__` are type spellings, so a file-scope `_Complex double z;` is one declaration whose recorded
  type is `_Complex double`, not a macro followed by a separate `double z;`.
- **GNU's `__label__` declares labels, not variables.** `__label__ done, again;` binds each name in the label
  namespace, so the facts are labels (`Other`, no type) — the same kind a `done:` line produces — instead of variables
  whose type is `__label__`.
- **A diagnostic is never drawn on a branch the cook did not compile.** Checks read the file's own summary, which
  keeps every `#if` branch; `include-not-found` already asked the guard layer, but that layer answers `Unknown` for a
  name the macro walk does not know. Every finding now passes one more filter in `CheckContext::push`: the cook's
  inactive regions, in the file's own coordinates. Measured on neovim's `os/fs.c`, the four dead-branch includes
  (`<sys/acl.h>`, `<sys/access.h>`, `<sys/xattr.h>`, `<sys/uio.h>`) and one dead `unused` variable went silent, while
  live findings in `buffer.c`, `window.c`, `tui.c` and `api/vim.c` were unchanged.
- **Neovim's core structs price their layout.** Three separate reasons kept `buffer_defs.h` cards at "not
  computed", and each is now answered. The member budget was 64 — smaller than `file_buffer` (253 data members),
  `window_S` (161) and `winopt_T` (68); `wininfo_S` has only seven members but one of them is a `winopt_T`, so the
  whole card was silent. The standard fixed-width typedefs (`int64_t`, `uint32_t`, `size_t`, …) were unsized because
  their definitions live in the compiler's `stdint.h`, which is not a project summary. And an array of anything but a
  builtin — `lpos_T startpos[NSUBEXP]`, `fmark_T b_namedm[NMARKS]`, `sctx_T wo_script_ctx[kWinOptCount]` — was
  unsized unless its dimension was a literal; a dimension that is a macro, an enumerator or a constant expression
  (`NMARKS` is `('z' - 'a' + 1)`) is now evaluated, and a flexible array has zero extent. Measured on the nine
  `buffer_defs.h` structs, six now compute: `wininfo_S` **1816**, `diffblock_S` 104, `diffline_change_S` 128,
  `matchitem` 472 (plus the two that already did and `frame_S` 64). Those numbers were checked against the project's
  compiler, which also caught the union bug below: `Callback` had been treated as a union because its `data` member
  is one, so `winopt_T` was 1752 instead of 1720 and `wininfo_S` 1848 instead of 1816. The class keyword now comes
  from the brace that opens the class's own body, and an anonymous union member (`union { … } data;`) is recognized
  from the parent's written text. The budget is 256 and `file_buffer`'s card costs
  about 1.2 s of layout on top of its cold cook. The remaining three (`file_buffer`, `window_S`, `tabpage_S`) are
  withheld for one reason only: a member whose type is **generated by a macro** — `ScopeDictDictItem` /
  `ChangedtickDictItem` (`TV_DICTITEM_STRUCT`), `MarkTree` (`PMap`/`Map`) and `WinConfig`'s `VirtText` (`kvec_t`) —
  and those types have no fields in any summary to price.
- **A struct of `_BitInt` bitfields has a layout.** `_BitInt(N)` is sized from the measured rule (1/2/4/8 bytes up to
  64 bits, then multiples of eight, alignment 8 above 8 bytes), and bitfields are placed by the Itanium/GCC x64
  storage-unit rules instead of withholding the whole class: the `:` and its literal width are read from the member's
  own file text, the card prints `(bits a..b)`, and `struct bits { unsigned _BitInt(3) three : 3; … }` now reports
  `size 6 byte(s), alignment 2` with offsets 0/2/4/5 — measured against gcc. A width that is a macro, an MSVC
  bitfield (whose ABI differs), and unnamed bitfields still withhold the layout rather than guess.
- **The `__has_*` operators are asked of the compiler.** `__has_builtin`, `__has_feature`, `__has_extension`,
  `__has_attribute` and `__has_declspec_attribute` were `Unknown`, so their branches took the else arm. A
  `CompilerFeatureProbe` renders the question as a tiny translation unit and runs the project's compiler over it
  (GNU/Clang spelling; MSVC stays `Unknown`), caching by operator, operand, language and standard; measured on a
  MinGW project, `#if __has_builtin(__builtin_expect)` now renders the taken branch. `__has_include` still belongs to
  the include search, and a compiler that does not have the operator still answers `Unknown` rather than `0`.
  `FORMAT_VERSION` 60 → 61 (both changes alter which declarations a stored reading holds).

## [0.4.0]

### Added

- **`build_database.json`** — CMake 3.31's module-aware build database (`CMAKE_EXPORT_BUILD_DATABASE`, Ninja generators)
  is read as a compilation database, next to `compile_commands.json`: same per-file arguments, plus `work-directory`
  resolution and the `baseline-arguments` + `local-arguments` split. A directory that has both is read as
  `compile_commands.json`, which describes the build that ran. See
  [`docs/configuration.md`](docs/configuration.md#build-databases).

### Fixed

- **A type is spelled from its declarator, not from the shape written back.** `int (*table[3])(int);` was recorded as
  `int ([3]*)(int)`; a `typedef` of a function pointer kept its parameter *names* (`int (*)(int left, int right)`), so a
  consumer comparing spellings read a different type. Both now come from the declarator's own text —
  `int (*[3])(int)` and `int (*)(int, int)`.
- **A function returning a function pointer records the pointer it returns**: `int (*maker(int a))(int b);` answers
  `returns int (*)(int b)` rather than `int`.
- **`void (lua_setfield) (…)` and the other parenthesised declarators** — a declarator keeps its own suffixes now, so a
  function returning a function pointer is a *function* (`int (*maker(int a))(int b);` was a variable of type
  `int(int)*`), and a typedef of a pointer (`typedef struct StackValue *StkId;`) is followed for a member access
  (`s->val`).


## [0.1.0] — 2026-10-29

The first release. A C and C++ language server written from scratch in Rust — parser, preprocessor, semantic
analysis and the protocol layer are all in this repository, with no clangd, no compiler daemon and no
`compile_commands.json` requirement.

### Language support

- **Preprocessor first**: macros are expanded, conditional compilation is resolved for the branches actually in force,
  and `#include`s are inlined; the resulting *rendering* is what gets parsed, which is why a file that has never
  compiled still resolves.
- **C, C++ and CUDA**: `.h` is C++ and the language is read through its preprocessor; the grammar covers C++11 through
  C++26, including static reflection and contracts, which are read without a feature bit
  ([`docs/cpp-support.md`](docs/cpp-support.md)). CUDA is a special toolchain case — `.cu`/`.cuh`, `<<<…>>>` launch
  blocks and the CUDA keywords, configured with a `[cuda]` section — rather than a first-class target.
- **Coroutines**: `co_await`, `co_yield` and `co_return` are parsed, typed (`co_await` answers what `await_resume`
  returns), hovered and exempted from the missing-return rule.

### Editor features

```
completion · hover · signature help · go to definition / type definition / implementation · references
document highlight · rename · call hierarchy · document and workspace symbols · folding · selection range
formatting · inlay hints · semantic tokens · code actions · diagnostics · #include links
```

- **Semantic tokens** cover names, types, keywords, doc commands, and — for VS Code, through the four contributed
  token types — format strings: specifiers, arguments, conversions and escapes.
- **Format strings** are understood for `printf`/`std::format`-style calls: completion inside a format string,
  hover on a specifier, and the colouring above.
- **Formatting** is clang-format-compatible in configuration (`.clang-format` and the seven presets) and works on a
  document or a range.
- **Inlay hints**: deduced types for `auto` and structured bindings, parameter names at a call.
- **Diagnostics**, pull-based (`textDocument/diagnostic`), 26 codes:

  ```
  errors    syntax-error  include-not-found  macro-redefined  undefined-field  undefined-name  redefinition
            argument-count  param-type-check  assign-type-check  return-type-mismatch  missing-return
            access-invisible  concept-not-satisfied  assignment-in-condition  unnecessary-branch
  style     cstyle-cast  use-auto  use-nullptr  use-override  braces-around-statements  else-after-return
            simplify-boolean-expr  macro-parentheses  implicit-bool-conversion
  notes     unused  module-note
  ```

### Configuration

- `.cppls.toml` for the project's own settings, and `compile_commands.json` for the exact compiler flags; both are
  documented in [`docs/configuration.md`](docs/configuration.md). None is required for a project of plain sources.
- Diagnostics can be enabled and disabled by code.

[0.1.0]: https://github.com/CppCXY/cpp_ls/releases/tag/v0.1.0

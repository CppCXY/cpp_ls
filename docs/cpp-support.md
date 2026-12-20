# C++ support

This document covers the C++ language support: what cpp_ls parses, what its semantic layer answers, which LSP
features are available and which diagnostics it reports. Configuration is in [`configuration.md`](configuration.md),
and the parallel C reference is [`c-support.md`](c-support.md).

cpp_ls parses C++11 through C++26, including modules, static reflection and contracts syntax, and resolves names,
types, members and call targets through its own index. It is not a compiler and does not claim compiler-exact
acceptance or diagnostics; parser and analysis coverage are described below and known parser gaps are represented by
tests in
[`crates/cpp_parser/tests/suite/gaps.rs`](../crates/cpp_parser/tests/suite/gaps.rs).

## Language identification

| Item | Rule |
| --- | --- |
| Source extensions | `cpp`, `cc`, `cxx`, `c++`, `cppm`, `ixx` |
| Header extensions | `h`, `hh`, `hpp`, `hxx`, `h++`, `ipp`, `inl`, `tpp`, `tcc`; plus extensions configured in `[workspace] source_extensions` |
| `.h` files | Belong to whichever language includes them. Read on their own, they default to C++. |
| `-std=` | Overrides the extension: `c++11` through `c++23`, and `gnu++...`, are C++; `c...` is C. |
| Standards | C++11 and later; there is no separate C++98/03 mode |
| Files | Compilation database entries and the project scan; `[workspace] exclude` and `source_extensions` adjust the scan |
| CUDA | `.cu` and `.cuh` files, `nvcc` builds, and `[compile.cuda]` for projects without a database |
| Ascend C | CCE qualifiers and sections, `[compile.ascend]`, and the Ascend toolkit's headers |
| Extra extensions | `[workspace] source_extensions` adds extensions to the default source list |

## Standards and features

Each language feature is enabled by `-std=` or `[compile].standard`, except where noted.

| Standard | Constructs |
| --- | --- |
| C++11 | raw strings, `auto`, lambdas, rvalue references, variadic and alias templates, attributes, `static_assert`, `alignas`/`alignof`, `thread_local`, `nullptr`, scoped enumerations, range `for` |
| C++14 | generic lambdas, variable templates, binary literals, digit separators, return type deduction |
| C++17 | structured bindings, `if constexpr`, fold expressions, inline variables, CTAD, nested namespaces, standard attributes |
| C++20 | concepts and `requires`, modules, coroutines, designated initializers, `<=>`, `using enum`, `char8_t`, `consteval`, `constinit` |
| C++23 | deducing `this`, `if consteval`, multidimensional subscript, static call operators and subscripts, `#elifdef`/`#elifndef` |
| C++26 | static reflection, pack indexing and contracts (see below) |
| GNU | statement expressions, `__typeof__`, `__attribute__`, builtins, `asm`, `__restrict__` |
| MSVC / clang-cl | `__declspec`, `__int64`, SEH keywords, calling conventions, `_STD_BEGIN`-style macro prefixes |
| Compiler builtins | implicit declarations for common GCC, Clang, MSVC and clang-cl functions; their types and arity take part in inference |
| CUDA | `__global__`/`__device__`/`__host__`, `<<<...>>>` launches, vector types such as `float4` and `dim3` |

Function-try-blocks are parsed as one function declaration with its handler sequence.

C++26 and C23 `#embed` are not supported. C++26 reflection markers have no meaning in earlier standards, so they are
parsed regardless of `-std=`. `contract_assert` is a keyword only under C++26 (and MSVC `/std:c++latest`); `pre` and
`post` are context-sensitive. Pack indexing `pack...[i]` is recognized without an earlier reading.

### C++26 static reflection

| Form | Support |
| --- | --- |
| `^^T`, `^^Widget::x`, `^^::`, `^^decltype(x)` | A `ReflectExpr` whose type is `std::meta::info`. |
| `[: r :]` | An expression splice. |
| `typename [: r :]` | A type splice in any type position, including base specifiers. |
| `[: r :]` in a type-only position | A bare type splice. In an ambiguous template argument position, `typename` is required. |
| `typename [: r :](...)`, `typename [: r :]{...}`, `typename [: r :]<int>` | A splice in expression position, a temporary or functional cast, and a splice specialization. |
| `d.[: r :]`, `p->[: r :]` | A member splice. It has no written name, so member lookup and `undefined-field` are not applied to it. |
| `[: r :](...)` | A splice used as a callee. |
| `template for (constexpr auto e : r) ...` | An expansion statement; the contained range-for is read normally. |
| `[[= r, = expression]]` | Annotation operands are parsed as expressions; the list is not an attribute name. |
| `consteval { ... }` | Parsed as a declaration with a compound-statement body. |
| `typename [: r :] name{...};` | A spliced declaration declares `name` in its enclosing scope. Its recorded type is empty. |

Reflection expressions have the type `std::meta::info`. The semantic layer does not evaluate reflection:
`std::meta` functions resolve only when the project's headers declare them, a splice's result type is not computed,
and annotation values and `consteval` block effects are not executed. Consequently, members generated by
`std::meta::define_aggregate` are not added to a class, and `std::meta::define_static_array` is typed as
`std::span<const T>` so its results can be used with `size()` and subscripting.

The compiler's `<meta>` header is read only when the compile command enables reflection, such as GCC's
`-std=c++26 -freflection`; without that, the header's reflection section is inactive.

### C++26 contracts

| Form | Position | Support |
| --- | --- | --- |
| `pre(cond)` | After a function's parameter list and qualifiers, before its body | A precondition specifier. |
| `post(cond)` | The same place | A postcondition specifier. |
| `post(name: cond)` | The same place | A postcondition naming the return value. |
| `contract_assert(cond);` | A body statement | A contract assertion. |

Contracts are accepted on declarations, definitions, constructors (before the member-initializer list) and lambdas.
Attributes may appear on either side of the parentheses: `pre [[likely]] (x >= 0)` and
`post(r [[maybe_unused]] : r >= 0)`. The predicate is an ordinary expression.

Contracts are not evaluated and no violation mode is modeled. The result name in `post(r: ...)` is not bound as a
variable. The placement checks `contract-on-virtual-function` and `contract-on-defaulted-function` are reported. See
[Diagnostics](#diagnostics).

## Preprocessing

| Ability | Support |
| --- | --- |
| `#include` | Angle and quote forms; search paths from the database, configuration and compiler; tail matching as a fallback. |
| `#define` / `#undef` | Object-like, function-like and variadic macros; `#`, `##`, `__VA_OPT__`; definitions and undefinitions are tracked by position. |
| Conditionals | `#if`/`#elif`/`#else`/`#endif`, `#ifdef`/`#ifndef`, C++23 `#elifdef`/`#elifndef`; constant expressions are evaluated. |
| Modules | `module`, `import` and `export` are parsed and indexed; standard modules resolve to the toolchain's module source. See [`modules.md`](modules.md). |
| Predefined macros | `__cplusplus` follows the selected standard; compiler markers such as `_MSC_VER`, `__GNUC__` and `__clang__` follow the selected compiler. |
| Macro environment | The macros in force at each position are recorded and consulted by hover, completion, references and rename. |

## Semantic analysis

| Ability | Support |
| --- | --- |
| Scopes | Namespaces (including anonymous, inline and aliases), classes, enumerations, functions, blocks, lambdas, handlers, `for` init-statements and structured bindings. |
| Types | Built-in types, pointers, lvalue and rvalue references, arrays, function pointers, qualifiers, `typedef` and alias templates, class template specializations, `decltype`, `auto` and `char8_t`. |
| Template deduction | Function template arguments through `T`, `const T&`, `T*`, `T[]` and a one-level template-id; explicit arguments, parameter packs, partial ordering and class-template member substitution. |
| Overload resolution | Viable candidates ranked by per-argument conversion, template-versus-non-template tie-breaks, deleted candidates excluded. |
| Type inference | `auto`, `auto&&`, `auto*`, `decltype`, function return types and common factory results. |
| Members | Inherited and access-controlled members, `static` members and `using` declarations; class-template substitution; `unique_ptr`/`shared_ptr` element type through `->`. |
| Calls | Argument count and types, variadic and defaulted parameters, return types, object types and `operator()`. |
| Concepts | `requires` expressions, concept definitions and constraint checking. |
| Coroutines | `co_await`, `co_yield`, `co_return`, `promise_type` and `operator co_await`. |
| Constants | `#if`, array extents, enumerator values and `if constexpr` conditions. |
| Index | Cross-file declarations, the include graph, member caches and the summary cache; declaration modifiers are stored on indexed facts. |

## LSP features

| Feature | Support |
| --- | --- |
| `cppls/fileContext` | The compiler and how it was discovered, standard, command line, compilation database, include paths, command-line macros, and the active translation-unit context for a header. |
| `textDocument/headerContext` | Lists the translation units that can supply a header's context and the one currently in use. |
| `textDocument/switchHeaderContext` | Selects one of those contexts, or returns to automatic resolution. |
| `textDocument/completion` | Names in scope, members after `.`, `->` or `::` (including through aliases and using-directives), macros, keywords and include names; sorted by proximity; snippets; `completionItem/resolve`. |
| `textDocument/hover` | Declaration signature and type, documentation, macro expansion, memory layout for a class and lambda signatures. |
| `textDocument/signatureHelp` | Overload list with the active parameter. |
| `textDocument/definition` | Declaration of a macro, type, function, variable, member, enumerator or module name. |
| `textDocument/implementation` | Definitions and overriders of functions. |
| `textDocument/typeDefinition` | The definition of the type of a variable or alias. |
| `textDocument/references` | References to symbols and uses of macros; macro uses follow the macro environment. |
| `textDocument/rename` | Symbol, macro, module and partition renames; refused while indexing is pending or when the new spelling is invalid or colliding. |
| `textDocument/documentHighlight` | Occurrences of the same symbol in the current file. |
| `textDocument/documentSymbol` | The file's declaration tree, including regions excluded by `#if`. |
| `workspace/symbol` | Indexed declarations by name. |
| `callHierarchy` | Incoming and outgoing calls. |
| `textDocument/prepareTypeHierarchy`, `typeHierarchy/supertypes`, `typeHierarchy/subtypes` | Class hierarchy queries. |
| `textDocument/selectionRange` | Syntax-node chain around the cursor. |
| `textDocument/foldingRange` | Blocks, comments, `#region` ranges and `#include` runs. |
| `textDocument/documentLink` | Includes, module and partition imports. |
| `textDocument/inlayHint` | Parameter names, `auto` and deduced types, template arguments, enum values, conversions and closing-brace labels; configured by `[inlay]`. In an Ascend C unit the three `<<<…>>>` launch configuration positions are named `blockDim`, `l2ctrl`, `stream`, and the launch's arguments take the kernel declaration's parameter names. |
| `textDocument/codeLens` | Reference counts for functions, resolved lazily. |
| `textDocument/codeAction` | `source.include`, definition generation, pure-virtual implementations, module conversions, implementation-unit scaffolding, style fixes and `source.fixAll`. |
| `workspace/executeCommand` | `cppls.createModuleInterface`; see [`modules.md`](modules.md). |
| `textDocument/inactiveRegions` | Push notification of regions excluded by the current configuration, for clients that request it. |
| `textDocument/semanticTokens` | Standard token types plus Doxygen commands, variable templates, module keywords, and format-string fields. |
| `textDocument/diagnostic` | Pull diagnostics; push diagnostics are used for clients without pull support. |
| `textDocument/formatting` | Whole-file, range and save-time formatting; configured by `[format]`. |
| `workspace/didChangeConfiguration` | Reloads `.cppls.toml` and client settings. |

`textDocument/switchSourceHeader` is provided as a clangd-compatible extension method. The `source.include`,
`source.create-definition`, `source.implement-pure-virtuals` and module code actions use the current file and index
rather than a second analysis pass.

Documentation comments (`///`, `//!`, `/**`, `/*!`) are parsed for Doxygen commands, parameter names and reference
commands; those commands and Rust-style intra-doc links are completed, and the comments are rendered in hover cards.

## Diagnostics

Rules are identified by the codes below. `[diagnostics].enable` and `disable` select rules by code; `disable` wins.
Rule names not recognized by the current build are reported. The C subset is listed in
[`c-support.md`](c-support.md#diagnostics). Unreal rules require `[unreal]`; Ascend C rules require
`[compile.ascend]`.

### Errors

| Code | Meaning |
| --- | --- |
| `syntax-error` | The file does not parse. |
| `param-type-check` | An argument cannot convert to the parameter type. |
| `assign-type-check` | An assignment or initialization type does not match. |
| `deref-type-check` | `*` applied to something that is not a pointer. |
| `bitfield-width` | A bit-field is wider than its underlying type. |
| `undefined-field` | The member is not declared by the type. |
| `unresolved-call-or-receiver` | The name is not declared. |
| `redefinition` | The same entity is defined twice in one scope. |
| `argument-count` | The call passes the wrong number of arguments. |
| `return-type-mismatch` | The returned value does not convert to the return type. |
| `unresolved-type` | The type name is not declared. |
| `access-invisible` | The member is not accessible from this context. |
| `missing-return` | A function that must return a value can reach its end. |
| `concept-not-satisfied` | A constraint is not satisfied. |
| `contract-on-virtual-function` | A contract specifier on a virtual function. |
| `contract-on-defaulted-function` | A contract specifier on a function defaulted on its first declaration. |
| `override-nonexistent` | `override` on a function no base class declares. |
| `final-misplaced` | `final` on a function that is neither virtual nor overriding. |
| `final-class-derived` | A class derives from a final class. |
| `override-of-final` | A function overrides a final function. |
| `abstract-class-instantiated` | A by-value object of an abstract class is created. |
| `dangling-return` | A returned reference, pointer or view refers to something that dies at return. |
| `dangling-field` | A member borrows something that does not outlive the object. |
| `use-after-free` | Memory is read after `delete`, `free`, `reset`, `destroy_at` or a freeing call. |
| `module-interface-duplicate` | More than one primary interface declares the same module. |
| `module-import-cycle` | Module imports form a cycle. |
| `module-import-implementation` | An import resolves only to an implementation unit. |
| `module-name-mismatch` | A file named for one module declares another. |
| `module-partition-mismatch` | A partition import does not find a unit declaring that partition. |
| `module-export-misplaced` | `export` is written where the language does not allow it. |
| `module-header-unit-is-module` | A header-unit import resolves to a module unit. |
| `ue-generate-body` | A `UCLASS`/`USTRUCT` does not contain `GENERATED_BODY()`. (Unreal) |
| `ue-generated-header` | A file with reflection annotations has no generated header include, or it is not last. (Unreal) |
| `ascend-dynamic-allocation` | `new` or `delete` inside an AI Core kernel. (Ascend C) |
| `ascend-exception` | `try`/`catch`/`throw` inside an AI Core kernel. (Ascend C) |

### Warnings

| Code | Meaning |
| --- | --- |
| `unnecessary-branch` | A branch cannot run. |
| `macro-redefined` | A macro is redefined with a different body. |
| `keyword-macro` | A `#define` names a C++ keyword. |
| `include-not-found` | An `#include` cannot be resolved. |
| `missing-include` | A type is used without including a header that declares it. |
| `unused-include` | A direct include whose closure contributes nothing; enabled with `[diagnostics] include_cleaner`. |
| `assignment-in-condition` | An assignment appears inside a condition. |
| `module-header-unit-not-found` | A header-unit import cannot be resolved. |
| `cstyle-cast` | A C-style cast is used. An Ascend C cast whose type names a memory space (`__gm__`, `__ubuf__`, …) is not reported: `static_cast` cannot change the address space. |
| `macro-parentheses` | A macro body lacks its own parentheses. |
| `pure-virtual-not-overridden` | A class implements some pure virtuals but not all. |
| `ue-macro-scope` | A reflection macro is attached where the build tool does not reflect. (Unreal) |
| `ue-specifier` | An Unreal reflection specifier is unknown to the engine. (Unreal) |
| `ascend-std-type` | A standard-library container is used inside an AI Core kernel. (Ascend C) |

### Hints and information

| Code | Meaning |
| --- | --- |
| `unused` | A declaration is not read. |
| `braces-around-statements` | A single-statement branch has no braces. |
| `use-nullptr` | `0` or `NULL` is used as a null pointer. |
| `use-override` | An overriding function omits `override` or `final`. |
| `simplify-boolean-expr` | A boolean expression can be simplified. |
| `else-after-return` | An `else` follows a branch that returns. |
| `use-auto` | A declaration can be written with `auto`. |
| `implicit-bool-conversion` | An arithmetic value is converted to `bool`. |
| `ue-naming` | An Unreal declaration lacks the engine's naming prefix. (Unreal) |
| `module-note` | A note about a module's location; not a complaint. |

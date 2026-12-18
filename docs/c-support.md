# C support

C is a first-class language in cpp_ls, not a C++ mode with checks disabled. This page covers file identification,
language features, preprocessing, semantic analysis, LSP features and diagnostics. Configuration is in
[`configuration.md`](configuration.md); the C++ reference is [`cpp-support.md`](cpp-support.md).

## Language identification

| Item | Rule |
| --- | --- |
| Source extensions | `c`; files with other extensions can still be C when `-std=c...` selects C |
| Header extensions | `h` and the C/C++ header family; a header follows the language of the file that includes it |
| `-std=` | Wins over the extension: `c89`, `c99`, `c11`, `c17`, `c23`, `gnu...` are C; `c++...` is C++ |
| `-std=` values | C89 through C23, plus GNU variants |
| Files | Compilation database entries and the project scan; `[workspace] exclude` and `source_extensions` adjust the scan |
| Headers read on their own | Default to C++ because the C++ search list is wider |
| Extra extensions | `[workspace] source_extensions` adds extensions such as `cuh` for a header |

## Standards and features

Each row lists the constructs enabled by the corresponding standard. Standards are cumulative: C17 enables C99 and
C11 features as well, and C23 enables the earlier standards.

| Standard | Constructs |
| --- | --- |
| C89 | Baseline declarations, functions, structs, unions, enums and preprocessor conditionals |
| C99 | `//` comments, `long long`, `restrict`, `inline`, `_Bool`, variable-length arrays, flexible array members, compound literals, variadic macros, designated initializers |
| C11 | `_Generic`, `_Atomic`, `_Static_assert`, `_Alignas`/`_Alignof`, `_Noreturn`, anonymous `struct`/`union`, `_Thread_local` |
| C17 | C11 plus defect-report corrections; no separate syntax of its own |
| C23 | `[[attribute]]`, `nullptr`, `constexpr`, `_BitInt(N)`, `auto` type inference, enumerations with a fixed underlying type, empty initializer `{}`, `#elifdef`/`#elifndef`, `typeof`/`typeof_unqual` |
| GNU | statement expressions, label addresses, the omitted middle operand of `?:`, `asm`, nested functions, `__typeof__`/`__typeof`, `__attribute__`, builtin calls |
| MSVC | `__try`/`__except`/`__finally`, `__int8` through `__int64`, calling conventions such as `__cdecl` and `__stdcall` |

C23 `#embed` is not supported. `_BitInt(N)` is accepted under every C standard to match common compiler behavior.

## Preprocessing

| Ability | Support |
| --- | --- |
| `#include` | Angle and quote forms; search paths from the database, configuration and compiler; tail matching as a fallback. |
| `#define` / `#undef` | Object-like, function-like and variadic macros; `#`, `##`, `__VA_OPT__`; definitions and undefinitions tracked by position. |
| Conditionals | `#if`/`#elif`/`#else`/`#endif`, `#ifdef`/`#ifndef`, C23 `#elifdef`/`#elifndef`; constant expressions are evaluated. |
| `#pragma`, `_Pragma` | Recorded and otherwise ignored. |
| Predefined macros | `__STDC__` and `__STDC_VERSION__` follow the selected standard; compiler markers such as `_MSC_VER`, `_WIN32`, `__GNUC__` and `__clang__` follow the compiler. |
| Macro environment | The macros in force at each position are recorded and consulted by hover, completion, references and rename. |

## Semantic analysis

| Ability | Support |
| --- | --- |
| Scopes | Blocks, function parameters and bodies, `struct`/`union`/`enum` (including C23 fixed underlying types), `typedef` names, `goto` labels and file scope; anonymous aggregate members are promoted. |
| Types | Built-in types, pointers, arrays, function pointers, bit-fields, `typedef` chains, qualifiers, compound literals and variable-length arrays. |
| Names | Scope-chain visibility, `extern`/`static` redeclarations, `__typeof__` and macro-generated names. |
| Members | Aggregate member lists, including anonymous members, bit-fields and flexible arrays; `.` and `->` use the object or pointer type. |
| Calls | Argument count and types, variadic functions, return types and calls through function pointers. |
| Constants | `#if` expressions, array extents and enumerator values. |
| Index | Cross-file declarations, the include graph, member caches and the summary cache. |

## LSP features

Most LSP features are shared with C++. For the complete list, see the table in
[`cpp-support.md`](cpp-support.md#lsp-features). C-specific behavior is summarized here:

| Feature | C behavior |
| --- | --- |
| Completion | Names in scope, `.`/`->` members, macros, C keywords, `#include` file names; no C++ keywords or constructs. |
| Hover and signature help | Declarations, types, documentation, struct layout and macro expansion; overloads where applicable. |
| Definition, references and types | Macros, types, functions, variables and typedefs; macro uses follow the macro environment. |
| Rename and highlights | Ordinary names and macro uses; rename is refused while indexing is pending or the new spelling is invalid. |
| Symbols, hierarchy and structure | Document/workspace symbols, call hierarchy, selection and folding ranges, include document links. |
| Inlay hints and semantic tokens | Parameter names, supported deduced types, enumerator values and the configured hint categories; C semantic tokens, macro tokens and `printf`/`scanf` format fields. |
| Diagnostics and code actions | C rules listed below, pull or push delivery, and fixes for eligible C checks and `source.include`. |
| Formatting | `clang-format` or the built-in `cpp_formatter`; whole-file, range and save-time formatting. |

## Diagnostics

The following rules can fire for a file known to be C. The full registry, including C++-only rules, is in
[`cpp-support.md`](cpp-support.md#diagnostics). `[diagnostics].enable` and `disable` select rules by code.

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
| `missing-return` | A function that must return a value can reach its end. |
| `dangling-return` | A returned pointer refers to something that dies at return. |
| `use-after-free` | Memory is read after `free`, `realloc` or a freeing call. |

### Warnings

| Code | Meaning |
| --- | --- |
| `unnecessary-branch` | A branch cannot run. |
| `macro-redefined` | A macro is redefined with a different body. |
| `include-not-found` | An `#include` cannot be resolved. |
| `missing-include` | A type is used without including a header that declares it. |
| `assignment-in-condition` | An assignment appears inside a condition. |
| `macro-parentheses` | A macro body lacks its own parentheses. |

### Hints

| Code | Meaning |
| --- | --- |
| `unused` | A declaration is not read. |
| `braces-around-statements` | A single-statement branch has no braces. |
| `simplify-boolean-expr` | A boolean expression can be simplified. |
| `else-after-return` | An `else` follows a branch that returns. |

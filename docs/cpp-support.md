# C++ support

What this server understands about C++: how a file is identified as C++, which language features it reads, what the
semantic layer can answer, what each LSP feature gives, and which diagnostics exist. Configuration and the limits are in
[`configuration.md`](configuration.md); the same reference for C is [`c-support.md`](c-support.md).

## What "supported" means in this document

Three different abilities, and "the parser supports X" claims only the first:

| Ability | What it means | Where it is measured |
| --- | --- | --- |
| **Recognises the syntax** | X produces the intended tree — no error node, no fallback to another construct, lossless | `crates/cpp_parser/tests/suite/` — `gaps.rs` in particular states which constructs are read, as what node, and which are not |
| **Resolves a target** | a name, an include, a macro or a member reaches **what the compiler would reach**: the same header, the same definition, the same overload set | `docs/configuration.md` (include resolution), the analysis's own tests, and the corpus measurements in `docs/worklog.md` |
| **Matches a compiler's acceptance and diagnostics** | a file that a given compiler accepts is accepted here with the same reading, and the diagnostics agree | **not claimed.** The corpora in `docs/worklog.md` measure syntax errors against real projects, which is evidence about the second row and about gross agreement, not about diagnostics |

The known gaps are listed where they are found rather than here: `crates/cpp_parser/tests/suite/gaps.rs` carries them as
test data, so a gap that is closed becomes a test that fails if it comes back. The one C++ construct this document's own
table formerly tracked as missing, the **function-try-block** (`void f() try { } catch (...) { }`), is now represented
as one function declaration with a direct body and handler sequence.

## 1. Language identification

| Item | Rule |
| --- | --- |
| Extension | `cpp`, `cc`, `cxx`, `c++`, `cppm`, `ixx` are sources; `h`, `hh`, `hpp`, `hxx`, `h++`, `ipp`, `inl`, `tpp`, `tcc` are headers |
| `.h` | belongs to whichever language **includes** it; read on its own it is C++, because that search list is the wider one |
| `-std=` | wins over the extension: `c++11`…`c++23` and `gnu++…` are C++; `c…` is C |
| Range of standards | **C++11 and later** (there is no separate C++98/03 mode; older code is read as C++11 and usually still parses) |
| Indexed extensions | `c cc cpp cxx c++ h hh hpp hxx h++ ipp inl tpp tcc cppm ixx`, plus anything in `[workspace].source_extensions` (`cuh`, `cppm`) |
| Where files come from | `compile_commands.json` → `.cppls.toml` → the project scan; an `#include` no search path can place falls back to matching the tail of its path against the tree |
| CUDA | `.cu`/`.cuh` files and an `nvcc` build are read as CUDA; `[compile.cuda]` turns that on without a database |
| Ascend C | `__aicore__`, `__global__`, `__gm__`/`__ubuf__`/`__cbuf__`/`__fbuf__`, the `__ca__`/`__cb__`/`__cc__` memory spaces; `[compile.ascend]` turns the reading on without a compile database |

## 2. Standards and language features

Each construct is a **feature bit** opened by `-std=` or `[compile].standard`.

| Standard | Constructs accepted |
| --- | --- |
| C++11 | raw strings `R"(…)"`, `auto`, lambdas, rvalue references `&&`, variadic templates, alias templates `using`, `[[attribute]]`, `static_assert`, `alignas`/`alignof`, `thread_local`, `nullptr`, `enum class`, range `for` |
| C++14 | generic lambdas (`auto` parameters), variable templates, binary literals, digit separators `'`, return type deduction |
| C++17 | structured bindings, `if constexpr`, fold expressions, `inline` variables, class template argument deduction (CTAD), nested namespaces `a::b::c`, `[[maybe_unused]]`/`[[nodiscard]]`/`[[fallthrough]]` |
| C++20 | concepts and `requires`, modules (`module`/`import`/`export`), coroutines (`co_await`/`co_yield`/`co_return`, `operator co_await`), designated initialisers, the three-way comparison `<=>`, `using enum`, `char8_t`, `consteval`, `constinit` |
| C++23 | deducing `this` (explicit object parameters), `if consteval`, multidimensional subscript `a[i, j]`, static `operator()`/`operator[]`, `#elifdef`/`#elifndef` |
| C++26 | static reflection (`^^T`, `[: r :]`, the three splice positions), pack indexing (`pack...[i]`), contracts (`pre(…)`, `post(…)`, `contract_assert(…)`) — below |
| GNU extensions | statement expressions, `__typeof__`, `__attribute__`, `__builtin_*`, `asm`, `__restrict__` |
| Compiler functions | implicit, vendor/target-specific declarations for common GCC, Clang, MSVC and `clang-cl` builtins; their return types and arity participate in inference |
| MSVC extensions | `__declspec(...)`, `__int64`, `__try`/`__except`/`__finally`, `__cdecl`/`__stdcall`, macro prefixes such as `_STD_BEGIN`/`_STD_END` |
| CUDA | `__global__`/`__device__`/`__host__`, the `<<<…>>>` launch syntax, built-in vector types such as `float4` and `dim3` |

`#embed` and the C++26 library facilities are **not** supported; both are read as C++23 text. The C++26 language
features this server reads are treated differently, because their tokens are not the same kind of thing:

* **static reflection's** markers (`^^`, `[: r :]`) have no meaning in any earlier standard, so they are read
  unconditionally — a file that writes them is being read as C++26 whatever `-std=` says.
* **contracts** are a keyword question, and `contract_assert` is an ordinary **identifier** in C++23 and every earlier
  standard. Making it a keyword everywhere broke a valid C++23 program (`int contract_assert = 1;`), so it is a keyword
  only under `-std=c++26` (or MSVC's `/std:c++latest`, which is the newest standard this server knows). `pre(…)` and
  `post(…)` are context-sensitive and are read wherever they appear in a function declarator's tail.
* **pack indexing** (`pack...[i]`, P2662) is read because `[` after a `...` has no earlier meaning. GCC 16.2's C++26
  libstdc++ headers use it in `<bits/utility.h>`; it is a `PackIndexingExpr`, not a pack expansion followed by a
  subscript.

### C++26 static reflection (P2996)

| Form | What is read |
| --- | --- |
| `^^T`, `^^Widget::x`, `^^std::array` | a `ReflectExpr` — a value of type `std::meta::info` representing the operand (a type-id, a template or concept name, or an id-expression) |
| `[: r :]` | a `SpliceExpr` in expression position |
| `typename [: r :]` | a type splice, in the `TypenameType` node a dependent type-name uses |
| `[: r :]` in a type-only position | a bare type splice — the type after `using T =`, in a type-id, or in a base-specifier. A template argument list is ambiguous and needs the `typename` form |
| `typename [: r :]{…}`, `typename [: r :](…)` | the same type splice in **expression** position — a temporary or a functional cast of the reflected type |
| `typename [: r :]<int>` | a splice specialization: the type splice with template arguments |
| `typename [: r :]` as a base | a base-specifier read as a type-id — GCC 16.2 accepts `: public typename [: r :]` |
| `d.[: r :]`, `p->[: r :]` | a member splice; it has **no written name**, so member lookup and the undefined-field check ask nothing about it |
| `[: r :](…)` | a splice used as a callee; it is decided by its delimiters before the lambda shape check, which would otherwise take `[:` for a malformed capture list |
| `template for (constexpr auto e : r) …` | the **expansion statement** (P1306): its node is `ExpansionStat`, and the loop inside it is the ordinary `RangeForStat` |
| `[[= r ]]`, `[[= r, = expression]]` | an annotation list: every operand is parsed as an expression, so its names resolve and colour; the list is refused as an attribute name |
| `^^::` | a reflection of the global namespace — the form libstdc++'s own `<meta>` writes |
| `consteval { … }` | a `ConstevalBlock` declaration: the keyword and its `CompoundStat` body; its contents are walked, and it declares no name of its own |
| `^^` as a token | one token, not two `^`: the language has no unary `^` to pair them with, and `^` alone is still a Clang block literal |

The type of every reflection expression is `std::meta::info`, whichever operand it takes — the one expression in the
language whose type does not depend on what it names. What is **not** there is the library and the evaluation:
`std::meta`'s metafunctions (`members_of`, `type_of`, …) are ordinary undeclared names unless a project supplies a
`<meta>` header, and a splice's *type* is the entity the reflection names, which this layer does not compute — so
`auto x = [: r :];` leaves `x`'s type unknown rather than guessing. An annotation's operands are expressions and
resolve like any other names; the annotation values themselves are not evaluated. [`crates/cpp_parser/tests/suite/reflection.rs`](../crates/cpp_parser/tests/suite/reflection.rs)
pins the syntax and [`crates/cpp_code_analysis/tests/suite/reflection.rs`](../crates/cpp_code_analysis/tests/suite/reflection.rs)
pins the absence of false diagnostics.

**A type-splice declaration declares its name even though the type is not computed**: `typename[:r:] stats{};` puts
`stats` in the enclosing scope, so hover and completion find it; its recorded type is empty rather than the
reflection variable's own name. A `consteval { … }` block is parsed and its body is walked, so the declarations after
it are not lost, but its **compile-time effects are not executed**: in particular
`std::meta::define_aggregate` does not add the members it would generate, so a field such as `stats.Login` is not in
the member list and its type remains unknown.

**Verified against a compiler.** A MinGW-w64 GCC 16.2 toolchain (`-std=c++26 -freflection`, with libstdc++'s own
`<meta>`) accepts every form above, and this server's parser accepts the same files with no syntax error:

| Fixture | GCC 16.2 | this parser |
| --- | --- | --- |
| `constexpr auto r = ^^Widget;` | ok | 0 errors |
| `constexpr auto r = ^^Widget::x;` | ok | 0 errors |
| `constexpr auto r = ^^Box<int>;` | ok | 0 errors |
| `constexpr auto r = ^^decltype(x);` | ok | 0 errors |
| `constexpr auto r = ^^::Widget;` | ok | 0 errors |
| `using W = typename [: r :];` | ok | 0 errors |
| `using W = [: ^^int :];` (a type-only position) | ok | 0 errors — **added after reflex's `ctp` headers found the bare form** |
| `using B = typename [: r :]<int>;` | ok | 0 errors |
| `Widget w; w.[: r :]` | ok | 0 errors |
| `struct D : public typename [: r :] { };` | ok | 0 errors — **added after this check found the parser rejecting a `typename` base** |
| `constexpr auto r = ^^f; constexpr auto v = [: r :](1);` | ok | 0 errors — **added after this check found the lambda check taking `[:` for a capture list** |
| `typename [: ^^Widget :]{5}` (a temporary) | ok | 0 errors — **added after this check found the parser rejecting it** |
| `template for (constexpr auto e : enumerators) { … }` | ok | 0 errors — **added after this check found the `template` token left flat with no error reported** |
| `^^3` | error: `^^` cannot be applied to this operand | 0 errors (the grammar has no opinion; the analysis does not check operands) |

**The compiler's own `<meta>` is read only when the configuration says `-freflection`.** libstdc++ wraps the whole
header in `#if __glibcxx_reflection >= 202603L`, which `bits/version.h` computes from `__cplusplus > 202302L &&
__cpp_impl_reflection >= 202603L`; a compile database that carries `-freflection` (a CMake build can) makes this
layer define `__cpp_impl_reflection 202603L`, and the header's reflection half is reached. Without the flag the header's
body is a condition the analysis cannot decide, so it is kept out — `std::meta` then has no declaration to hover,
which reads as "the analysis cannot find std::meta" rather than "reflection is off".

**Measured after the header closure parses.** On the same GCC 16.2 libstdc++ with `-freflection`, the `std::meta`
names exercised by these cases — `info`, `is_type`, `nonstatic_data_members_of`, `access_context`, `substitute`,
`annotations_of` — resolve for hover and go-to-definition, and completion after `std::meta::` lists 241 names. The
reflection helper `std::is_string_literal` (in `std`, not `std::meta`, behind `#if __has_builtin(…)` in `<meta>`) still
does not appear in the program index in that measurement. The earlier failure of the whole namespace was a parser
defect: `constant_wrapper<_Left::value->*(_Right::value)>` stopped its template argument at `_Left::value`, so the rest
of `<bits/utility.h>` was read inside `_CwOperators` and its `namespace std` leaked into every following header.
On the same toolchain, `std::define_static_array(std::meta::enumerators_of(^^E))` materializes an enumeration's members;
storing the returned vector itself in a `constexpr` variable still fails at `operator new`. The materialized result is
a `std::span<const T>` (the dynamic-extent form for a vector), which is what gives the values `.size()` and
subscripting.

GCC also confirms the one type this analysis answers: `static_assert(std::is_same_v<decltype(^^Widget), std::meta::info>)`
compiles, so "a reflection has type `std::meta::info`" is the implementation's own statement and not a reading of the
proposal.

### C++26 contracts (P2900)

| Form | Where | What is read |
| --- | --- | --- |
| `pre(cond)` | after a function's parameter list and qualifiers, before the body | a `ContractSpecifier` — the caller's obligation |
| `post(cond)` | the same place | a `ContractSpecifier` — the function's guarantee |
| `post(name: cond)` | the same place | a postcondition that **names the return value**; the introducer is optional (a `void` function has no result to name) |
| `contract_assert(cond);` | a statement in a body | a `ContractAssertStat` — and it is a full keyword |

Both positions are accepted on function declarations, function definitions, constructors (before the
member-initializer list: `X(int v) pre(v > 0) : i(v) {}`) and lambdas (`[](int x) pre(x > 0) { … }`). Attributes are
read where the standard allows them, on either side of the parenthesis: `pre [[likely]] (x >= 0)`,
`post(r [[maybe_unused]] : r >= 0)`. The predicate is an ordinary expression, so a call, a comparison, a conditional
or a fold all parse.

`pre` and `post` are **context-sensitive keywords**, so `int pre = 42;`, `void post() {}` and a member named `post`
keep parsing; `contract_assert` is a full keyword (unlike them), because `assert` is a macro and the standard needed
a spelling that could not collide with one.

What is **not** there is the semantics: no contract is evaluated, no violation mode is modelled, and the standard's
ill-formed cases — a contract on a virtual function, or on the first declaration of a `= default`ed function — are
not diagnosed. The result name in `post(r: …)` is read as syntax and is not bound as a variable, so the predicate's
type is not checked against it. [`crates/cpp_parser/tests/suite/contracts.rs`](../crates/cpp_parser/tests/suite/contracts.rs)
pins the syntax.
## 3. Preprocessing

| Ability | What it does |
| --- | --- |
| `#include` | angle and quote forms; search paths from the database, the configuration or the toolchain; a header is resolved against the C++ list, with tail matching as the fallback |
| `#define` / `#undef` | object-like and function-like, variadic, `#`, `##`, `__VA_OPT__`; `#undef` is part of the history |
| Conditionals | `#if`/`#elif`/`#else`/`#endif`, `#ifdef`/`#ifndef`, C++23's `#elifdef`/`#elifndef`; expressions are evaluated as integer constants |
| Modules | `module`, `import`, `export` and `export module` are parsed and indexed as declarations; a unit is identified by the `export module` a file declares, and `import std;` is resolved to the implementation's own module source — libstdc++'s `bits/std.cc`, MSVC's `modules/std.ixx`, and libc++'s `std.cppm` as named by its `libc++.modules.json` manifest. See [`modules.md`](modules.md) for the support statement and roadmap |
| Predefined macros | `__cplusplus` follows the selected standard; the toolchain's markers (`_MSC_VER`, `_WIN32`, `__GNUC__`, `__clang__`) follow the compiler |
| Macro environment | the set of macros visible at each position is recorded, and hover, completion, references and rename ask it rather than searching the text |

## 4. Semantic analysis

This is the "understands C++" layer, and the base every completion, hover and check stands on.

| Ability | What it answers |
| --- | --- |
| Scopes | translation unit, namespaces (anonymous, inline, and **aliases** — `namespace views = ranges::views;` resolves to the scope it names), classes/structs/unions/enums (with anonymous-member promotion), functions, blocks, lambdas, `try`/`catch`, `for` init-statements, structured bindings |
| Types | built-in types, pointers/references (lvalue and rvalue)/arrays/function pointers, `const`/`volatile`, `typedef`/alias templates, class template specialisations, `decltype`, `auto`, `char8_t` |
| Template deduction | function template argument deduction (`T`, `const T&`, `T*`, `T[]`, a one-level template-id), explicit template arguments, parameter packs, partial ordering (the more specialised wins), substitution into a class template's members |
| Overload resolution | viable candidates, then a per-argument rank (Exact / Promotion / Conversion / Unranked); the template-versus-ordinary tie-break; a `= delete`d candidate is never selected; several declarations of one name are chosen between by the arguments |
| Type inference | `auto` (including `auto&&`/`auto*`), `decltype`, function return types, the return type of factories such as `std::make_unique` |
| Members | class member lists (inherited, access-controlled, `static`, `using` declarations); a class template's members substituted with the arguments; the `->` of `unique_ptr`/`shared_ptr` and kin follows `element_type` |
| Calls | argument count and types, variadic functions, default arguments as viable (a parameter list may be longer than the argument list), return type, the object type of a member call, `operator()` |
| Concepts | `requires` expressions, `concept` definitions and constraint checking (`concept-not-satisfied`) |
| Coroutines | `co_await`/`co_yield`/`co_return`, `promise_type`, `operator co_await`, and a coroutine's return type entering `auto` deduction |
| Constants | `#if`, array extents, enumerator values, `constexpr` conditions (which branch of `if constexpr` is taken) |
| The index | the cross-file declaration table, the `#include` graph, member-list caches, the summary cache (`.cppls`); modifiers (`virtual`, `override`, `final`, `constexpr`, `static`, `maybe_unused`, `= delete`, …) become **bits on the fact at index time** |

## 5. LSP features

| Feature | What it gives |
| --- | --- |
| `cppls/fileContext` | **How a file is read**: the compiler and how it was chosen, the standard, the command line and the compilation database behind it, the include paths, the command-line macros, and — for a header — the translation unit that gives it its environment, the rule that chose that unit (`[header_context]`, the source beside it, an includer, or `textDocument/switchHeaderContext`) and how many units could read it. The `cppls.showFileContext` command renders it as a page and a status-bar line. |
| `textDocument/completion` | names in scope (locals → class members → namespaces → included headers), the right of `.`/`->`/`::` by type (a **namespace alias** offers the names of its target, whether the alias is written here or in a header), macros, keywords, `#include` file names; with the range to replace, a `sortText` that is the analysis's own order (a local before a keyword before a name from a header), snippets when the client supports them, and `completionItem/resolve` for the one item being looked at |
| `textDocument/hover` | macros first, then the declaration (signature/type/scope), then the type of the expression; the comment next to the declaration comes with it, its Doxygen block commands and its inline ones (`@c`, `@p`) rendered; a class also says what it costs in memory (`sizeof`, alignment and every data member's offset); an attribute or a macro written **against** a declaration is drawn above its signature — the macro expanded, and `__inline__` as `inline` — while a macro that is a statement of its own (a blank line or a comment between it and the declaration, as `stringfwd.h`'s `_GLIBCXX_END_NAMESPACE_CXX11` is) is not; a variable whose initializer is a lambda is shown with the lambda's capture, parameter list, qualifiers and return type (and a generic lambda variable template keeps its template head), never its body |
| `textDocument/signatureHelp` | the list of overloads with `activeParameter` — the position of the argument being typed |
| `textDocument/definition` | the declaration of a macro, type, function, variable, member or enumerator, across files through the index |
| `textDocument/implementation` | a virtual function's declaration → its overriders; a function declaration → its definition |
| `textDocument/typeDefinition` | a variable or `auto` name → the definition of its type (classes, alias templates) |
| `textDocument/references` | a macro's uses **exactly** — the macro environment decides each one, including those reached under a conditional `#include` or `#if` (shown, and refused by rename); an ordinary name through the same query the code lens counts, so the number a lens shows and the places a click reveals cannot disagree |
| `textDocument/rename` + `prepareRename` | a macro's uses, an ordinary name's, or a module/partition name across the project — one `WorkspaceEdit` over the matching names; refused with the protocol's `null` while the index still has work (half a rename is a broken build), when a name would collide, or when the new spelling is not a valid identifier/module name |
| `textDocument/documentHighlight` | occurrences of the same name in the current file |
| `textDocument/documentSymbol` | the file's own declaration tree (including what `#if 0` removes), namespaces and classes nested; a range for the declaration and one for the name |
| `workspace/symbol` | the declarations the project index holds, by name |
| `callHierarchy` | incoming and outgoing calls of a function (member functions by the object's type) |
| `textDocument/prepareTypeHierarchy` + `typeHierarchy/supertypes`/`subtypes` | the class hierarchy: the class under the cursor, its bases (resolved through the index, by whole spelling and last segment), and the classes whose `bases` name it |
| `textDocument/selectionRange` | the chain of syntax nodes around the cursor |
| `textDocument/foldingRange` | brace blocks, comments, `#region`, runs of `#include` |
| `textDocument/documentLink` | the path of an `#include`, as a link to the file |
| `textDocument/inlayHint` | parameter names; `auto`/range-for/structured-binding types; deduced returns; generic lambda parameters; deduced template arguments (`make_pair<T = int, U = double>`); enumerator values (`Red = 0`). Categories and label length come from `[inlay]` |
| `textDocument/codeAction` | `source.include`: an unresolved name → an edit adding the header that declares it, chosen by the include-visibility rule; `source.create-definition`: a member function declared with no definition → the `Ret Class::method(params) const { }` written at the end of the paired `.cpp`, or of this file when there is no pair (always this file for a template class, whose members cannot be defined in a `.cpp`); `source.implement-pure-virtuals`: a derived class that has not implemented all of its base's pure virtuals → every missing `Ret Class::method(params) const { }` in one edit; module actions for `#include`↔`import` conversion and implementation-unit scaffolding; and the style rules' own fixes — `use-nullptr`, `use-override`, `use-auto`, `braces-around-statements`, `simplify-boolean-expr`, `else-after-return`, `unused`, `missing-return`, `cstyle-cast` and `implicit-bool-conversion` publish a compact recipe in `data` (ranges and offsets, no text); a code action turns that recipe into the edit from the current file, so neither a diagnostics pull nor a code action rebuilds the analysis, and `source.fixAll` applies the bytes the current text yields. A shape whose edit cannot be proved safe keeps the finding and offers no action: an `unused` initializer with a side effect, a pointer `cstyle-cast` that does not remove `const` (it could be a `reinterpret_cast`), a `missing-return` whose type is a class, and an uninitialized `use-auto`, for example. A `cstyle-cast` that removes a direct `const` gets `const_cast`, not `static_cast` |
| `workspace/executeCommand` | `cppls.createModuleInterface`: create a module interface wrapper from a header, applied with `workspace/applyEdit`; see [`modules.md`](modules.md) |
| `textDocument/semanticTokens` | the standard types plus `decorator` (Doxygen commands) and the custom `variableTemplate`; inside string literals, `std::format`/`fmt`'s `{}` fields and the `printf` family (`formatSpecifier`, `formatArgument`, `formatConversion`, `formatEscape`) |
| `textDocument/diagnostic` | **pull mode**: syntax errors plus the rules in §6 |
| `textDocument/formatting`, `rangeFormatting`, `willSaveWaitUntil` | whole-file and range formatting — clang-format from `PATH` by default (`[format] formatter`), or the built-in `cpp_formatter`, which reads the common subset of `.clang-format` (indent, column limit, brace style, short blocks on one line, …) |
| `workspace/didChangeConfiguration` | `.cppls.toml` and editor settings — see [`configuration.md`](configuration.md) |

## 6. Diagnostics

Fifty-nine codes, each with a fixed severity; `[diagnostics].disable` turns one off by name. The registry is
[`DiagnosticCode`](../crates/cpp_code_analysis/src/sema/check/diagnostic_code.rs), and the C subset is
[`c-support.md`](c-support.md) §6 — a C++-only rule is skipped for a C file rather than run and silenced.

| Code | Severity | Meaning |
| --- | --- | --- |
| `syntax-error` | Error | the text does not parse |
| `param-type-check` | Error | an argument's type cannot go to the parameter |
| `assign-type-check` | Error | an assignment or initialisation does not fit the type |
| `undefined-field` | Error | the member is not in the type (a class template's member list is a pattern and is skipped) |
| `unresolved-call-or-receiver` | Error | the name is not declared |
| `redefinition` | Error | the same entity is defined twice in one scope |
| `argument-count` | Error | the call passes the wrong number of arguments |
| `return-type-mismatch` | Error | a `return` does not fit the declared type |
| `dangling-return` | Error | a reference, pointer or view of something that dies when the function returns — a local, a temporary, or a pointer a local handed out |
| `dangling-field` | Error | a view, reference or pointer member initialised from a by-value parameter or a temporary, which do not outlive the object |
| `use-after-free` | Error | a pointer read after the memory it refers to was released — by `delete`/`free`/`destroy_at`/`reset()`, or by a call to a function whose fact says it frees that argument |
| `ue-naming` | Hint | Unreal Engine's prefix conventions — `UCLASS` → `U`/`A`, `USTRUCT` → `F`, `UENUM` → `E`, a boolean member → `b…` — **UE** (`[unreal] enable`) |
| `ue-generate-body` | Error | a `UCLASS`/`USTRUCT` whose body writes no `GENERATED_BODY()` — **UE** (`[unreal] enable`) |
| `ue-generated-header` | Error | a file with reflection annotations and no `*.generated.h` include, or one that is not the last include — **UE** (`[unreal] enable`) |
| `ue-macro-scope` | Warning | a `UPROPERTY`/`UFUNCTION` on a local, a parameter or a file-scope declaration — the build tool reflects class members only — **UE** (`[unreal] enable`) |
| `ue-specifier` | Warning | a specifier the engine does not know, which the build tool silently ignores — **UE** (`[unreal] enable`) |
| `include-not-found` | Warning | the `#include` was not found — a warning, because the search is ours rather than the compiler's |
| `missing-include` | Warning | a type is used and no include in this file declares it; the fix names the header, and the standard library is never named |
| `unused-include` | Warning | a direct include whose whole closure contributes nothing this file uses — conservative Include Cleaner, opt-in with `[diagnostics] include_cleaner`; the fix removes the line |
| `access-invisible` | Error | a member reached from somewhere that may not reach it |
| `missing-return` | Error | a function that promises a value can reach its end |
| `concept-not-satisfied` | Error | a constraint is not met |
| `contract-on-virtual-function` | Error | a contract specifier on a `virtual` function (C++26, P2900; C++29 allows it) |
| `contract-on-defaulted-function` | Error | a contract specifier on a function defaulted on its first declaration (C++26, P2900) |
| `override-nonexistent` | Error | `override` on a function that no base class declares, or outside a class definition |
| `final-misplaced` | Error | `final` on a function that is neither `virtual` nor overriding one — which the standard does not allow |
| `final-class-derived` | Error | a class deriving from a class declared `final` |
| `override-of-final` | Error | an override of a function the base declares `final` |
| `abstract-class-instantiated` | Error | a by-value object whose class still has an unoverridden `= 0` virtual function |
| `pure-virtual-not-overridden` | Warning | a class that overrides some of its base's pure virtual functions and leaves the rest — it is still abstract |
| `ascend-dynamic-allocation` | Error | `new`/`delete` inside an AI Core kernel — **Ascend C** (`[compile.ascend]`) |
| `ascend-exception` | Error | `try`/`catch`/`throw` inside an AI Core kernel — **Ascend C** (`[compile.ascend]`) |
| `ascend-std-type` | Warning | a standard-library container inside an AI Core kernel — **Ascend C** (`[compile.ascend]`) |
| `macro-redefined` | Warning | the same macro is redefined with a different body |
| `unnecessary-branch` | Warning | a branch that cannot run (`if constexpr`/`if consteval` are not reported) |
| `assignment-in-condition` | Warning | an assignment inside a condition |
| `cstyle-cast` | Warning | a C-style cast (a `(void)` cast is not reported) |
| `macro-parentheses` | Warning | a macro body without parentheses of its own |
| `unused` | Hint | a name nothing reads (tag: Unnecessary; `[[maybe_unused]]` and RAII guards are not reported) |
| `braces-around-statements` | Hint | a single-statement branch without braces |
| `use-nullptr` | Hint | `0`/`NULL` used as a null pointer |
| `use-override` | Hint | an overriding function without `override`/`final` |
| `simplify-boolean-expr` | Hint | a boolean expression that can be simplified |
| `else-after-return` | Hint | an `else` after a `return` (`if constexpr`/`if consteval` are not reported) |
| `use-auto` | Hint | a declaration that could be written `auto` |
| `implicit-bool-conversion` | Hint | an arithmetic value converted to `bool` |
| `module-note` | Information | a note about a module's position (not a complaint, no squiggle) |

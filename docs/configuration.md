# Configuration and limits

cpp_ls combines up to three sources of configuration:

1. `compile_commands.json` or `build_database.json`, when the project has a compilation database.
2. `.cppls.toml`, for settings a build database cannot express.
3. The project's compiler, used to discover include paths, predefined macros and the language dialect.

The compiler is a configuration source, not the parser. Its answers are cached, and no compiler process runs during
language queries. See [Compiler discovery](#compiler-discovery) for the selection order.

There is no CMake, Meson or other build-system integration. Build systems are consumed through the database they
export.

## Build databases

Two formats are supported:

- **`compile_commands.json`** — an array of entries with the source file, working directory and command or arguments.
  CMake, Ninja, Meson, Bazel, Bear and other tools can export it.
- **`build_database.json`** — CMake 3.31's module-aware database (`CMAKE_EXPORT_BUILD_DATABASE`, Ninja generators). It
  carries the same per-file arguments, split into baseline and local options. The `build_database_<CONFIG>.json`,
  `build_database_<LANG>.json` and `build_database_<LANG>_<CONFIG>.json` variants are also recognized.

Discovery looks in the project root and up to three directories below it. When a directory contains both formats,
`compile_commands.json` is used. `[compile] database` names a database explicitly. Response files referenced from a
command are expanded; CMake, for example, places a target's include paths in an `@CMakeFiles/...rsp` file.

The databases are read for the command of each translation unit: source, working directory, baseline/local arguments,
include paths, defines and standard. Their module metadata (`provides`, `requires`, BMI paths, `visible-sets`) is not
read. Modules are resolved from their source interfaces; see [`modules.md`](modules.md).

When no database is found, flags come from `[compile]` and `[[compile.target]]`. The compiler still supplies its
include paths and predefined macros. Tail-matching include resolution is enabled automatically in this case; see
`[compile] fuzzy_includes`.

## Compiler discovery

The compiler is selected in this order:

1. `[compile] compiler`.
2. The compiler named for the file in the compilation database.
3. `CXX`, then `CC`.
4. The platform toolchain (MSVC on Windows) when the project and environment name nothing.
5. A compiler at a conventional installation path.
6. A compiler name on `PATH` (`g++`, `clang++`, `c++`, `gcc`, `clang`, `cc`).
7. System header directories, when no compiler can be queried at all.

A candidate that is missing or does not answer is skipped. The source that supplied the compiler is recorded and
reported by `cppls/fileContext`.

## `.cppls.toml`

The project file is read from the workspace root, or from the path passed to `cpp_ls --config`. Every section and key
is optional. The snippets below show typical values; defaults are noted in the surrounding text.

### `[workspace]`

```toml
[workspace]
exclude = ["**/build/**", "third_party/**"]   # globs excluded from the project scan
source_extensions = ["cuh"]                   # extensions added to the built-in source list
native_watch = false                          # disable the server's own file watcher
fallback_encoding = "gbk"                     # decode local files that are not UTF-8
```

`source_extensions` is additive. The built-in source list already includes `c`, `cc`, `cpp`, `cxx`, `c++`, `h`, `hh`,
`hpp`, `hxx`, `h++`, `ipp`, `inl`, `tpp`, `tcc`, `cppm` and `ixx`; CUDA projects add `cu` and `cuh`, and Ascend C
projects add `cce` and `asc`.

Exclusions supplied by the client (VS Code's `files.exclude`, or `cppls.exclude`) are applied in addition to this
list. A file explicitly reached through an include can still be read. `native_watch` only matters when the client
does not register file watches itself. The server starts its own watcher in that case; set `native_watch = false` to
turn it off.

`fallback_encoding` is a fallback for **local** files only: a file is read as UTF-8 first, and only bytes that are
not valid UTF-8 are decoded with the named WHATWG encoding (`gbk`, `gb18030`, `shift_jis`, `windows-1252`, …).
Text sent by the editor over LSP is already UTF-8 and is never re-decoded. Without this key, files that are not
valid UTF-8 stay unreadable; an unknown encoding label is reported and ignored. The fallback is also used by
`cpp_inspect` and `cpp_check` when they read local project files.

### `[header_context]`

A header has no compilation of its own. The server normally uses the source beside it, or a translation unit that
includes it. This table names an explicit context:

```toml
[header_context]
"include/widget.h" = "src/widget.cpp"
```

Keys and values are relative to the workspace root or absolute. A stale path is ignored and the normal resolution
rules apply. `textDocument/switchHeaderContext` changes the context for the current session; the choice is stored
under the project cache.

### `[compile]`

```toml
[compile]
database = "build/compile_commands.json"   # either database format
compiler = "clang++"                       # name or path; "auto" or absent uses discovery
standard = "c++20"                         # project default, as written to -std=
args = ["-std=c++20", "-Iinclude"]         # replaces the database's arguments
extra_args = ["-DFEATURE=1"]               # appended after whichever arguments won
remove_args = ["-Werror"]                  # removed by exact spelling before extra_args
fuzzy_includes = true                      # true, false, or absent (on only without a database)
```

- If `args` is present, it replaces the database arguments entirely. `remove_args` is applied before `extra_args`.
- `compiler` selects whose headers, macros and dialect are used.
- `standard` overrides the language standard from the database and provides the default for targets.
- `fuzzy_includes` enables tail-matching for includes that no include path resolves. It refuses headers without a
  directory component, such as `<vector>`. When absent, it is enabled only if no compile database was found.

#### `[compile.include]`

```toml
[compile.include]
"src/legacy" = ["legacy/include"]
"*" = ["include"]
```

Adds include directories for a subtree, or for the whole project with `"*"`. Paths are relative to the workspace
root. Longest matching prefix wins, and both a specific rule and `"*"` may apply; the nearer directories come first.

#### `[[compile.target]]`

A project with several targets can describe each target's sources, includes and defines:

```toml
[[compile.target]]
name     = "app"
sources  = ["app/**", "shared/*.cpp"]
includes = ["app/include", "app/src", "shared/include"]
defines  = ["APP_STATIC", "WIN32_LEAN_AND_MEAN"]
standard = "c++20"
depends  = ["widgets"]                      # names a [[library]]
```

| Key | Meaning |
| --- | --- |
| `name` | Label used in messages. |
| `sources` | Patterns selecting the files the target describes. |
| `includes` | Include directories, relative to the project root. |
| `defines` | Preprocessor definitions, without `-D`. |
| `standard` | Target language standard. |
| `args`, `extra_args`, `remove_args` | Target-specific arguments with the same rules as `[compile]`. |
| `depends` | Libraries from `[[library]]` visible to this target. |

Patterns match paths relative to the project root. `*` matches within one path component, `**` matches any number of
components, and matching is case-insensitive. A target with no `sources` matches nothing. When a file matches several
targets, include paths and defines from every matching target are applied in order of specificity; a file that matches
none uses `[compile]` alone.

#### `[compile.cuda]`

```toml
[compile.cuda]
enable = true
toolkit = "C:/Program Files/NVIDIA GPU Computing Toolkit/CUDA/v12.4"
host_compiler = "cl"                        # cl, clang-cl, clang++, or a GCC-family driver
include = ["third_party/cutlass/include"]
args = ["-arch=sm_80"]
```

CUDA is detected automatically for an `nvcc` build. `enable` forces it for a project with `.cu` files but no
database. `toolkit` adds `<toolkit>/include` and, when present, the CCCL include directory. `host_compiler` selects
the host dialect (MSVC, clang-cl or GNU). Extra `include` directories are applied to CUDA units, and `args` is
appended to whichever flags won.

#### `[compile.ascend]`

```toml
[compile.ascend]
enable = true
toolkit = "C:/Ascend/ascend-toolkit/latest"
include = ["src/kernels/include"]
args = ["-DASCENDC_CPU_DEBUG"]
```

This enables Ascend C reading without a `ccec` entry in the database, adds the toolkit's kernel and interface include
directories, and applies the extra include paths and arguments. `args` is appended to whichever flags won.

Enabling CUDA (`[compile.cuda] enable = true`), Ascend C (`[compile.ascend] enable = true`) or Unreal
(`[unreal] enable` or `engine`) is mutually exclusive. If more than one is active, the configuration is reported as an
error and none of them is applied.

### `[index]`

```toml
[index]
cache_dir = ".cppls"     # a single directory name under the workspace root
max_files = 10000        # maximum files in the project scan
modules = true           # read module source for an imported module
cooked_budget_mb = 256   # memory budget for cooked readings; 0 is rejected
```

`modules = false` disables reading module source for `import` declarations; imported module names are then
unavailable. `cooked_budget_mb` bounds cached macro-expanded readings. Evicted readings are rebuilt on demand.

### `[[library]]`

```toml
[[library]]
name     = "widgets"
path     = "E:/SDK/widgets"      # absolute or relative to the workspace root
includes = ["include"]           # header directories under path
modules  = ["src"]               # module interface directories under path
defines  = ["WIDGETS_STATIC"]
headers_only = true              # default; false also reads implementation files under path

[[compile.target]]
name    = "app"
sources = ["src/**"]
depends = ["widgets"]
```

A library is a dependency outside the workspace. By default its headers and module interfaces are indexed; its `.cpp`
files are not. Set `headers_only = false` to walk the library root and index implementation files as well, using the
project's source extensions; this can add many files to the index and slow its first read. Its include directories and
defines are available only to targets that list it in `depends`. An empty `includes` or `modules` list uses the library
path itself.

### `[unreal]`

```toml
[unreal]
enable = true
engine = "C:/Program Files/Epic Games/UE_5.4"   # installation or Engine directory
```

Either `enable` or `engine` turns on Unreal support. `engine` may name an installation, its `Engine` directory or a
plain directory of engine headers. When it is absent, the server uses an `Engine/Source/Runtime` directory found in
the workspace or its parent. The engine setting adds the runtime module include directories, the project's
generated-header directories and a `<MODULE>_API` define for each module in a `*.uproject`. It also defines the
engine build configuration macros (`WITH_EDITOR`, `WITH_EDITORONLY_DATA`, `WITH_ENGINE`, `UE_BUILD_DEVELOPMENT`,
`UE_SERVER`, `IS_PROGRAM` and the host's `PLATFORM_*`). Explicit definitions from the compile database or
`.cppls.toml` take precedence.

The Unreal checks are `ue-naming`, `ue-generate-body`, `ue-generated-header`, `ue-macro-scope` and `ue-specifier`.
They run only when Unreal support is enabled. See [`cpp-support.md`](cpp-support.md#diagnostics) for their meanings.

### `[diagnostics]`

```toml
[diagnostics]
on_change_ms = 300         # push-diagnostics debounce for clients without pull diagnostics
enable = []                # only these codes; empty means all
disable = []               # never these codes; takes precedence over enable
include_cleaner = false    # report direct includes whose closure contributes nothing
```

`enable`, `disable` and rule names use the kebab-case codes in [`cpp-support.md`](cpp-support.md#diagnostics). An
unknown code is reported to the client. `disable` wins when a code appears in both lists. A file whose language is
known to be C skips rules that exist only for C++.

`include_cleaner = true` enables the conservative Include Cleaner check: a direct, resolved include is reported when
nothing this file uses is declared by it or its closure, and the finding carries a removal fix. Files known to be C are
skipped. The associated header, headers with `IWYU pragma: keep`, standard-library headers and headers with no
declarations are skipped.

### `[hover]`, `[inlay]` and `[code_lens]`

```toml
[hover]
enable = true

[inlay]
enable = true
parameter_names = true
types = true
template_arguments = true
enum_values = true
conversions = true
closing_braces = true
closing_braces_min_lines = 25
max_length = 25             # 0 removes the label limit

[code_lens]
enable = true
```

All inlay categories above default to true. `types` covers `auto`, structured bindings and deduced return types;
`inlay` also shows explicit template arguments, enumerator values, implicit conversions and closing-brace labels.
`parameter_names` also names an Ascend C kernel launch's `<<<…>>>` configuration (`blockDim`, `l2ctrl`, `stream`)
and the launch's arguments from the kernel declaration. `max_length` truncates labels; the full text remains
available on resolve. `code_lens` produces reference-count lenses for functions.

### `[completion]`

```toml
[completion]
max_items = 1000            # clamped to 1..20000
suggest_unincluded = true   # offer names from nearby headers this file does not include
```

`max_items` bounds the number of items in one completion response. When a list is truncated the response is marked
incomplete, so the client can request a narrower list on the next keystroke. `suggest_unincluded` offers names from a
nearby header (same directory, a configured library, or one of the file's include directories) and adds the required
`#include` or `import` when accepted. It excludes the standard library and toolchain headers.

### `[format]`

```toml
[format]
formatter = "clang-format"   # default; or "cpp_formatter", or a path
```

The formatter is `clang-format` on `PATH` by default. Any other value is treated as a program name or path. The names
`cpp_formatter`, `cpp_format` and `cppfmt` select the built-in formatter, which reads a common subset of
`.clang-format` options. The built-in formatter does not wrap or reflow lines; options that require wrapping have no
effect. An external formatter receives the text on stdin and returns the formatted text on stdout; the server passes
`--assume-filename` for the style lookup and `--lines` for range requests, and clamps the result to the requested
lines. If the configured program is unavailable, the server reports a warning and falls back to the built-in
formatter.

### `[format_strings]`

```toml
[format_strings]
enable = true
std = true                  # std::format, std::print, fmt::format, ...
printf = true               # printf, snprintf, fmt::printf, ...
scanf = true                # scanf, sscanf, ...

[format_strings.functions]
"mylib::logf" = "printf"
"mylib::log" = "std"
"mylib::trace" = { syntax = "printf", argument = 1 }   # format string is the second argument
```

Controls highlighting, hover and completion inside format strings. `functions` keys are matched against the resolved
qualified name of a call. A string value selects the syntax and uses the first argument; the table form also selects
the format-string argument index. The old format-string keys in `[format]` are still read with a warning, but
`[format_strings]` takes precedence.

### `locale`

```toml
locale = "zh-CN"
```

Selects the language of server messages, diagnostics and hover text. It overrides the client's locale. Available
catalogs are `en` and `zh-CN`; tags such as `zh_cn` are normalized.

## Validation

Configuration is parsed section by section. An unknown key fails its section, which reverts to defaults, while other
sections remain active. A file that is not valid TOML has no effect. Invalid values, unusable cache directories,
malformed globs, malformed format-string rules and conflicting project families are reported. Unknown diagnostic codes
are reported by the server. A value that cannot be used does not silently change the meaning of the rest of the file.

## Limits

| Not supported | Details |
| --- | --- |
| Build-system integration | Use a compilation database or `[compile]`/`[[compile.target]]` settings. |
| `textDocument/onTypeFormatting` | Formatting is available on demand and on save. |
| Line breaking in the built-in formatter | `cpp_formatter` adjusts spacing, indentation and local layout decisions but does not reflow lines. |
| C++26 `#embed` and C23 `#embed` | Not parsed. |
| Module linking or BMI/PCM generation | Modules are read and resolved from source only. |
| Whole-program dataflow analysis | Checks use the current file's facts and the index. |

## C and C++ in one project

The language of a file is determined by `-std=` first and its extension second. A header belongs to whichever language
includes it; a header read on its own defaults to C++ because the C++ extension list is wider. When no language is
stated, the server treats it as "not told" and does not suppress C++-only checks.

For a file compiled as C, checks that require C++ syntax or C++ style are skipped. This includes access control,
`override`/`final`, concepts, contracts, modules, Unreal and Ascend C rules, and C++ style rules such as `use-nullptr`,
`use-auto`, `use-override`, `cstyle-cast`, `implicit-bool-conversion` and `unused-include`. `[diagnostics].disable`
can turn off individual rules for either language.

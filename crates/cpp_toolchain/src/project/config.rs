//! The project's own configuration file, `.cppls.toml`.
//!
//! Everything else in this crate is *derived*: the compile database says how a project is built, the toolchain says
//! where its headers are, and the scan says which files are sources. This file is the one place a **person** says
//! something the analysis cannot work out on its own — "the build tree is not source", "this one is built with
//! `-DFEATURE=1`", "look for the database in `build/`" — and the one place a *guess* can be overridden.
//!
//! ```toml
//! [workspace]
//! exclude = ["**/build/**", "third_party/**"]     # what the analysis should not read
//! source_extensions = ["cuh", "cppm"]             # extensions beyond the engine's own list
//! fallback_encoding = "gbk"                       # decode local files that are not UTF-8
//!
//! [compile.cuda]                                  # a CUDA project: see `CudaSection`
//! enable = true                                   # read it as CUDA even without an `nvcc` in the database
//! toolkit = "C:/Program Files/NVIDIA GPU Computing Toolkit/CUDA/v12.4"
//! host_compiler = "cl"                            # the host dialect: cl (MSVC) or g++/clang++ (GNU)
//!
//! [compile.ascend]                                # an Ascend C project: see `AscendSection`
//! enable = true
//! toolkit = "C:/Ascend/ascend-toolkit/latest"
//!
//! # CUDA, Unreal and Ascend C are mutually exclusive: a project enables at most one.
//!
//! [compile]
//! database = "build/compile_commands.json"        # where the compile database is, if discovery guesses wrong
//! compiler = "clang++"                            # or a path; absent means "the toolchain discovery decides"
//! args = ["-std=c++20", "-Iinclude"]              # used **instead of** the database's flags when present
//! extra_args = ["-DFEATURE=1"]                    # added on top of whichever flags won
//! remove_args = ["-Werror"]                       # dropped from whichever flags won
//!
//! [index]
//! cache_dir = ".cppls"
//! max_files = 20000
//!
//! [diagnostics]                                   # read by the language server, not by the analysis
//! on_change_ms = 500
//!
//! [hover]
//! enable = true
//!
//! [format]                                        # how this project's files are formatted
//! formatter = "clang-format"                      # or "cpp_formatter", or a path — see `FormattingSection`
//!
//! [format_strings]                                # where this project's format strings are
//! enable = true                                   # colouring, popup and completion, all three
//! std = true                                      # `{…}` — std::format / fmt::format
//! printf = true                                   # `%…` — printf, fprintf, fmt::printf
//! scanf = true                                    # `%…` with scansets — scanf, sscanf
//!
//! [format_strings.functions]                      # our own, by the resolved qualified name
//! "mylib::logf" = "printf"
//! "mylib::log" = "std"
//! "mylib::trace" = { syntax = "printf", argument = 1 }
//! ```
//!
//! # Measured, on a project with no compile database at all
//!
//! `E:\EmmyLuaCodeStyle` — 198 C++ sources in nine CMake targets, plus a `3rd/` tree, **no
//! `compile_commands.json`** because nobody had configured it with `-DCMAKE_EXPORT_COMPILE_COMMANDS=ON`. Its
//! includes are written against each target's include directory (`#include "Session/StandardIOSession.h"` from
//! `CodeFormatServer/src/`), which is what `target_include_directories` means and what a compile database would
//! have said.
//!
//! ```text
//!                                    without .cppls.toml   with [compile] args
//!   include paths the resolver had   8                     21
//!   summaries refused by the cache   1046 of 1729          235 of 1729
//!   index time                       16.0 s                20.0 s
//! ```
//!
//! The 13 `-I` flags are the project's own layout, written out once. **The time went up because the analysis is
//! doing more**: an unresolved include refuses the whole summary (`has_unresolved_includes`), so before, the work
//! was *skipped* rather than saved — 1046 files were read, found to be unmemorable, and would be read again next
//! time.
//!
//! The 235 that remain are files reaching headers this machine genuinely does not have (MSVC's own
//! `xmmintrin.h` asks for `xmm_func.h`). That is the honest floor without a database, and it is why a
//! `compile_commands.json` is still the better answer when a project has one.
//!
//! # Where a guess sits, and where it must not
//!
//! **A person's file wins; discovery is a fallback; and no guess is load-bearing.** The order is:
//!
//! ```text
//!   [compile] args          a person said exactly what the compiler is given — and it is used *instead of* the
//!                           database's flags, so this is the override and not a hint
//!   the compile database    the compiler's own answer, per file
//!   toolchain discovery     the system's headers, from the compiler that was found
//!   inferred layout         `include_roots_above` in `crate::include` — a *narrow* rule (an ancestor directory
//!                           holding `include/`) so that the common single-target layout resolves before anyone has
//!                           written a configuration file
//! ```
//!
//! The last of those is the only guess, it is deliberately narrow, and **it does not cover the layout this project
//! has**: its include roots are *siblings* (`CodeFormatCore/include`, `LuaParser/include`) and grandchildren
//! (`3rd/asio-1.24.0/include`) of the file, not ancestors — so the rule finds nothing there and the configuration
//! file is what resolves them. A rule broad enough to find those would be searching a checkout for any directory
//! named `include`, which is the kind of guess that silently picks the wrong file. It is not written, and the
//! table above is what it costs to write thirteen paths down instead.
//!
//! # Why the parse is section-by-section
//!
//! A file a person edits will eventually have a typo in it, and the useful answer to a typo is "the key `exlude` in
//! `[workspace]` is not one I know, and here is what I did with the rest" — not "the configuration could not be
//! read, so everything is default". So the text is read into a `toml::Value` once, and then **each section is
//! decoded on its own**: a section that fails to decode is reported and left at its defaults, and every other
//! section is applied. An unknown *section* is a problem too, listed by name, because a mistyped section header is
//! the typo that would otherwise be the most silent of all.
//!
//! # Why the file is not written back
//!
//! This crate never writes the file. A configuration file belongs to the project, it is committed, it has the
//! user's comments in it — so the analysis reads it and reports what it thinks, and any future "fix my config"
//! feature has to propose a patch rather than rewrite what it did not author.

use crate::CACHE_DIRECTORY;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use encoding::label::encoding_from_whatwg_label;
use serde::Deserialize;

use crate::file::paths::FileProvider;

// **The two engine sections have modules of their own** — `[unreal]` and `[compile.cuda]` are features, not keys of
// a general configuration file, and the work each will grow (engine discovery, generated headers, the toolkit's
// layout) belongs beside its keys. Re-exported because `config::CudaSection` is the path the rest of the crate and
// the documentation already spell.
pub use super::ascend::AscendSection;
pub use super::cuda::CudaSection;
pub use super::ue::UnrealSection;

/// The name a project's configuration is conventionally found under, in the workspace root.
pub const PROJECT_CONFIG_FILE: &str = ".cppls.toml";

/// Everything `.cppls.toml` can say, after parsing.
///
/// The sections that only a language server reads ([`DiagnosticsSection`], [`HoverSection`],
/// [`FormattingSection`], [`FormatStringsSection`]) are here as **data**: this crate parses and validates one file, so
/// that two crates cannot disagree about what it says — the meaning of `diagnostics.on_change_ms` lives in the
/// server, and what lives here is the key and its type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectConfig {
    pub workspace: WorkspaceSection,
    /// **Which translation unit interprets a header** — `[header_context]`, relative path to root-relative source.
    ///
    /// A header has no compile command of its own. The default is the source with the same stem, then the unit that
    /// includes it (see `Session::the_unit_that_reads`); this section is the explicit choice for a header that
    /// belongs to several programs.
    pub header_context: BTreeMap<String, String>,
    pub compile: CompileSection,
    pub index: IndexSection,
    pub diagnostics: DiagnosticsSection,
    pub hover: HoverSection,
    /// **`[inlay]`** — which hints the editor draws, and how long a label may be. See [`InlaySection`].
    pub inlay: InlaySection,
    /// **`[code_lens]`** — is the reference count drawn over each function? See [`CodeLensSection`].
    pub code_lens: CodeLensSection,
    /// **`[format]`** — which formatter `textDocument/formatting` runs. See [`FormattingSection`].
    ///
    /// This section used to hold the **format-string** settings (`std`, `printf`, `scanf`, `functions`), which are a
    /// different question with a confusing name: one is "how is this file laid out", the other is "which literals are
    /// format strings and what is inside them". The format strings moved to [`FormatStringsSection`], and this name
    /// now belongs to the formatter. A file that still writes the old keys gets a warning naming the move — see the
    /// `"format"` arm in [`parse_config`].
    pub format: FormattingSection,
    /// **`[format_strings]`** — where this project's format strings are, read by the language server. See
    /// [`FormatStringsSection`].
    pub format_strings: FormatStringsSection,
    /// **`[completion]`** — how many items one completion may carry.
    ///
    /// ```toml
    /// [completion]
    /// max_items = 1000     # the default; raise it for a client that renders more, lower it for a slow link
    /// ```
    ///
    /// The list is a **payload** bound, not a UI one: a client renders ten rows and receives all of them, and an
    /// untruncated `std::` would be 12 867 items and megabytes of JSON per keystroke. What makes a larger number
    /// *usable* is the truncation flag: a truncated list answers `isIncomplete: true`, the client asks again on the next
    /// keystroke, and the prefix filter — which runs in the index before anything is cloned — narrows the answer
    /// exactly. Measured on the reader's project: `std::` 1000 items in 53 ms (truncated), `std::s` 167 in 7 ms,
    /// `std::st` 55, `std::str` 38, `std::string` 6 — all exact from one letter on.
    pub completion: CompletionSection,
    /// **`[[library]]`** — dependencies outside the workspace, by name. See [`LibrarySection`].
    ///
    /// ```toml
    /// [[library]]
    /// name     = "widgets"
    /// path     = "E:/SDK/widgets"
    /// includes = ["include"]
    /// ```
    ///
    /// A library is what a target's `depends` selects, and it is the only way a file **outside the workspace** becomes
    /// part of this project: its headers and `.cppm` are read by default, and `headers_only = false` also reads
    /// implementation files (see [`LibrarySection`]).
    pub libraries: Vec<LibrarySection>,
    /// **`[unreal]`** — Unreal Engine's conventions, switched on by the project rather than guessed.
    ///
    /// UE code is C++ that is not readable as ordinary C++: `UCLASS()`, `GENERATED_BODY()` and `UPROPERTY(…)` come
    /// from its headers, and its naming rules — a `UCLASS` starts with `U`, a `USTRUCT` with `F`, a `boolean` member
    /// with `b` — are conventions no ordinary C++ project follows. Turning this on is what makes the two rules that
    /// know them run, and nothing else changes: the macros are the project's headers, not this configuration.
    ///
    /// The section's own module is [`crate::project::ue`], which is where the engine discovery, the reflection
    /// annotations and the generated headers it will grow are being written.
    pub unreal: Option<UnrealSection>,
    /// **The language this project's messages are written in** — `locale = "zh-CN"`.
    ///
    /// The one key that stands alone rather than in a section, because it is a preference about the *editor*: what
    /// the diagnostics, the parse errors and the hover popups say. Read by the server at start-up and whenever the
    /// file changes; a project that names it wins over the locale the client sent at `initialize`.
    pub locale: Option<String>,
}

/// `[workspace]` — what the project is made of.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSection {
    /// Glob patterns the analysis should not read: a build tree, a vendored copy, generated sources.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Extensions **added** to the engine's own source list.
    ///
    /// Added rather than replacing, because the engine's list is what a C++ project is made of and a project that
    /// writes `source_extensions` is saying "and also these" — a CUDA `.cuh` or a module `.cppm`. Replacing the
    /// list is what `exclude` is for, one file at a time.
    #[serde(default)]
    pub source_extensions: Vec<String>,
    /// **Whether the server watches the tree itself** — `native_watch = false` turns its own watcher off.
    ///
    /// The server only watches when the **client does not** (`workspace.didChangeWatchedFiles` dynamic
    /// registration, which Neovim does not advertise), and on a very large tree the watcher is the part with the
    /// least to offer and the most to cost: a Linux kernel checkout reported **332 lost-event reports in fifty
    /// seconds** from a tree a build was writing to, and every one of them used to re-open the whole workspace.
    /// A lost-event report now reconciles with the disk instead (`Session::reconcile`: a `stat` per project file),
    /// so the cost is bounded — but a project that would rather trust its own editor, or a checkout on a filesystem
    /// whose events are noise (`inotify` over a network mount, a build directory inside the tree), can say so here.
    ///
    /// `None` is the default and means "watch", which is also what a client that watches for itself gets: the
    /// watcher is not started for a client that registered `didChangeWatchedFiles`.
    #[serde(default)]
    pub native_watch: Option<bool>,
    /// **The encoding to try when a local file is not UTF-8** — a WHATWG label such as `"gbk"`, `"shift_jis"` or
    /// `"windows-1252"`.
    ///
    /// Local files are read as UTF-8 first. Only bytes that are not valid UTF-8 are decoded with this encoding;
    /// text supplied by an editor over LSP is already UTF-8 and is never decoded here. `None` keeps files that are
    /// not valid UTF-8 unreadable, as before.
    #[serde(default)]
    pub fallback_encoding: Option<String>,
}

/// `[compile]` — how this project is built, when the discovered answer is not the right one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompileSection {
    /// The compile database to read, relative to the workspace root (or absolute).
    ///
    /// The escape hatch for discovery: a project whose `compile_commands.json` lives somewhere no convention
    /// predicts — a hand-written CMake build directory, a tool that emits it into `.cache/`.
    #[serde(default)]
    pub database: Option<PathBuf>,
    /// The compiler to use, as a name on `PATH` or a path. `"auto"` (or absent) leaves it to the discovery order.
    #[serde(default)]
    pub compiler: Option<String>,
    /// The language standard the whole project is built with, as `-std=` spells it (`"c++20"`).
    ///
    /// The project-wide default a `[[compile.target]]` inherits when it states none, and — like `args` — the
    /// person's word: it is applied ahead of what the compile database's command line says, because a build's
    /// `-std=gnu++20` is what the *build* ran rather than what the project means.
    ///
    /// This exists as its own key rather than as an `args` entry because it is the one flag nearly every project
    /// states and nearly every target restates, and writing `-std=c++20` into a list of flags hides it among the
    /// `-W`/`-O` noise. See [`TargetSection::standard`] for the per-target form.
    #[serde(default)]
    pub standard: Option<String>,
    /// The flags to compile with, **instead of** the compile database's.
    ///
    /// # What this costs, and why it is still the right default
    ///
    /// When this key is present the database's flags are ignored entirely: a project that writes `args` has said
    /// what its compilation is, and merging two sets of flags would make the result depend on their order (two
    /// `-std=` options, a `-I` before and after) in a way nobody can predict by reading the file. The cost is real
    /// — change a `target_compile_definitions` in `CMakeLists.txt` and this file has to be updated by hand — and
    /// the way out is `extra_args`, which adds to whichever flags won. It records the
    /// decision and the alternatives.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// Flags added on top of whichever set won, in this order.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Flags dropped from whichever set won, matched by their **whole** spelling (`-Werror`, `-std=c++17`).
    #[serde(default)]
    pub remove_args: Vec<String>,
    /// **`[compile.cuda]`** — what this project says about CUDA, when the discovery cannot work it out.
    ///
    /// See `cuda::CudaSection`: the toolkit's location is the one thing no compiler on the machine can answer, because
    /// `nvcc` is not installed by default and the headers it ships are not on any system path.
    #[serde(default)]
    pub cuda: Option<CudaSection>,
    /// **`[compile.ascend]`** — Huawei Ascend C, when the toolchain discovery sees only a host compiler.
    ///
    /// See [`AscendSection`]: `enable` turns the AICore grammar on, `toolkit` adds the installation's
    /// `kernel_operator.h` directories, and `args` are appended to whichever flags won.
    #[serde(default)]
    pub ascend: Option<AscendSection>,
    /// Extra include directories, by the directory they apply to; `"*"` applies to the whole project.
    ///
    /// Paths are relative to the workspace root. This exists for the project that compiles one subtree with an
    /// extra `-I` — a legacy module, a generated header directory — which is exactly the case a single project-wide
    /// configuration cannot express and a per-file database can.
    #[serde(default)]
    pub include: BTreeMap<String, Vec<String>>,
    /// **Find an `#include` by the tail of its path when no include directory could have.**
    ///
    /// `None` means "as the analysis decides", which is off — a guess must never shadow what a project stated. Set
    /// it `true` for a project whose build system cannot state its include directories at all: a Visual Studio
    /// solution, whose database CMake cannot export, or a checkout nobody has configured.
    ///
    /// See [`crate::include::fuzzy`] for the rule. It runs only after every exact candidate has failed, and it
    /// refuses a target with no directory in it (`#include <vector>`), which is what keeps it from answering a
    /// question the search path was supposed to answer.
    #[serde(default)]
    pub fuzzy_includes: Option<bool>,
    /// **The project's compilation *targets*** — see [`TargetSection`].
    ///
    /// The key that makes this file usable on a real C++ project, because a real C++ project is not one
    /// compilation: it is several, each with its own include directories and its own defines, and a single `args`
    /// list cannot describe them. Writing every target's `-I` into one list is not a simplification but a wrong
    /// answer — a header reachable only from another target's directory then resolves, and an include of
    /// `"Config.h"` picks whichever `Config.h` the search order reaches first.
    ///
    /// Spelled `[[compile.target]]`, one table per target. A file is described by the target whose `sources` match
    /// it most specifically; a file no target matches is described by `[compile]` itself.
    /// Spelled [[compile.target]] — one table per target, which is CMake's word for the thing.
    #[serde(default, rename = "target")]
    pub targets: Vec<TargetSection>,
}

/// **One compilation target** — what a build system has and one `[compile]` cannot say.
///
/// ```toml
/// [compile]
/// standard = "c++20"
/// fuzzy_includes = true
///
/// [[compile.target]]
/// name     = "CodeFormatServer"
/// sources  = ["CodeFormatServer/**"]
/// includes = ["CodeFormatServer/include", "CodeFormatServer/src", "Util/include"]
/// defines  = ["URI_STATIC_BUILD", "WIN32_LEAN_AND_MEAN"]
/// ```
///
/// # The syntax, and how much of CMake it is
///
/// Deliberately a few ideas and no more — CMake's own words where they fit, so that a person who knows
/// `target_include_directories` and `target_compile_definitions` has nothing to learn:
///
/// ```text
/// name        what to call it in a message        (CMake: the target's name)
/// sources     which files it describes           (CMake: add_executable's list, as a pattern)
/// includes    its include directories            (CMake: target_include_directories)
/// defines     its preprocessor definitions       (CMake: target_compile_definitions)
/// standard    its language standard              (CMake: CXX_STANDARD)
/// ```
///
/// **What it is not** is a build system: there are no dependencies, no sources to compile, no commands to run,
/// and nothing here can make anything happen. It describes compilations, which is all an analysis needs and all a
/// person should have to write down. Anything that must be *generated* belongs in a compile database — which is
/// what `[compile].database` is for.
///
/// # How a file finds its target
///
/// `sources` is a **pattern**, matched against the file's path relative to the root, component by component:
///
/// ```text
/// "CodeFormatServer/**"     the subtree, at any depth
/// "*/src/**"                any target's src tree
/// "Util/*.cpp"              direct children only
/// ```
///
/// `**` stands for any number of components (including none), `*` for any run of characters **within** one, and
/// everything else is literal. A pattern is matched against the whole path unless its last component is `**`.
///
/// When several targets match, the **most specific** wins — the one fixing the most literal components — and ties
/// go to the one written first. A target for `Util/**` therefore beats one for `**`, and which target describes a
/// file is decided by the file rather than by the order of the tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetSection {
    /// What to call this target in a problem message. Absent is allowed; [`TargetSection::label`] then says
    /// something a person can still act on.
    #[serde(default)]
    pub name: Option<String>,
    /// **The libraries this target uses** — names of `[[library]]` entries.
    ///
    /// A dependency is what makes a library's headers visible *to this target's files*: its include directories are
    /// prepended to the file's search path (nearest first, like the target's own), and its defines are added. A file no
    /// target describes gets the project's own paths only, which is the honest answer — `#include "widgets/widget.h"`
    /// resolves for a target that said it depends on `widgets`, and not for one that did not.
    #[serde(default)]
    pub depends: Vec<String>,
    /// Which files this target describes, as patterns relative to the project root.
    #[serde(default)]
    pub sources: Vec<String>,
    /// Its include directories, relative to the project root (or absolute).
    #[serde(default)]
    pub includes: Vec<String>,
    /// Its preprocessor definitions — `"NAME"` or `"NAME=value"`, without the `-D`.
    #[serde(default)]
    pub defines: Vec<String>,
    /// Its language standard, as `-std=` spells it (`"c++20"`). The project's is used when this is absent.
    #[serde(default)]
    pub standard: Option<String>,
    /// The target's **whole** command line, when a person wants to write it out — used *instead of* the
    /// discovered flags for the files it describes, exactly as [`CompileSection::args`] is for the project.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// Flags added on top of whichever set won for this target.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Flags dropped from whichever set won for this target.
    #[serde(default)]
    pub remove_args: Vec<String>,
}

/// `[[library]]` — **a dependency outside the workspace**, named so that a target can select it.
///
/// ```toml
/// [[library]]
/// name         = "widgets"
/// path         = "E:/SDK/widgets"      # may be outside the workspace
/// includes     = ["include"]           # searched for headers; prepended for a target that depends on it
/// modules      = ["src"]               # searched for `.cppm`
/// defines      = ["WIDGETS_STATIC"]
/// headers_only = true                  # the default: `.cpp` files of a library are not read
/// ```
///
/// # What is read
///
/// A library is used through its **headers** and its **module interfaces**. Its implementation files are not part of
/// what a depending target compiles into an analysis of *its own* code, and reading them would multiply the index by
/// every dependency's sources on every cold start. Go to Definition from a call into a library therefore lands on its
/// declaration (or an inline body in a header), never in its `.cpp`.
///
/// `headers_only = false` opts into reading the library's implementation files as well: the library root is walked
/// for the project's source extensions in addition to its header and module directories.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibrarySection {
    /// The name `[[target]].depends` refers to.
    #[serde(default)]
    pub name: String,
    /// The library's root. Absolute, or relative to the workspace root.
    #[serde(default)]
    pub path: PathBuf,
    /// Directories **under `path`** searched for headers. Empty means `path` itself.
    #[serde(default)]
    pub includes: Vec<String>,
    /// Directories **under `path`** searched for `.cppm`. Empty means `path` itself.
    #[serde(default)]
    pub modules: Vec<String>,
    /// Preprocessor definitions a depending target compiles with — `"NAME"` or `"NAME=value"`.
    #[serde(default)]
    pub defines: Vec<String>,
    /// **Read only headers and module interfaces** — the default, and the reason a library costs what it does. Set
    /// `false` to also read implementation files under the library root.
    #[serde(default = "headers_only_by_default")]
    pub headers_only: bool,
}

/// The default of [`LibrarySection::headers_only`] when the key is omitted.
fn headers_only_by_default() -> bool {
    true
}

impl Default for LibrarySection {
    fn default() -> Self {
        Self {
            name: String::new(),
            path: PathBuf::new(),
            includes: Vec::new(),
            modules: Vec::new(),
            defines: Vec::new(),
            headers_only: headers_only_by_default(),
        }
    }
}

impl LibrarySection {
    /// The root this library lives at, resolved against the workspace.
    pub fn root(&self, workspace: &Path) -> PathBuf {
        if self.path.is_absolute() {
            self.path.clone()
        } else {
            workspace.join(&self.path)
        }
    }

    /// **The directories this library's headers live in**, resolved — what a depending target gets on its search path.
    pub fn include_directories(&self, workspace: &Path) -> Vec<PathBuf> {
        let root = self.root(workspace);
        if self.includes.is_empty() {
            return vec![root];
        }
        self.includes
            .iter()
            .map(|directory| root.join(directory))
            .collect()
    }

    /// The directories searched for module interfaces — `modules`, or the root.
    pub fn module_directories(&self, workspace: &Path) -> Vec<PathBuf> {
        let root = self.root(workspace);
        if self.modules.is_empty() {
            return vec![root];
        }
        self.modules
            .iter()
            .map(|directory| root.join(directory))
            .collect()
    }
}

/// **The target that describes `file`**, for a caller that holds the list and not the section.
///
/// The same rule [`CompileSection::target_for`] applies, as a function, because the include resolver is built per
/// file from a [`CompilerConfig`](crate::CompilerConfig) and never sees the configuration file itself.
/// **Every target a configuration describes**, including the one `[compile.include]` implies.
///
/// `[compile].include` is the older, smaller spelling of the same idea — a directory and the include paths it
/// needs — and it is turned into a target here rather than read anywhere else, so that there is **one** mechanism
/// deciding which include directories a file gets. Before this it was parsed, validated, documented and never
/// applied: a project that wrote it got nothing, which is one reason a whole project's `-I` flags end up in a
/// single `args` list.
///
/// A key of `"*"` becomes the target for every file; any other key becomes that subtree's.
pub fn targets_for(section: &CompileSection) -> Vec<TargetSection> {
    let mut targets: Vec<TargetSection> = section
        .include
        .iter()
        .map(|(directory, includes)| TargetSection {
            name: Some(format!("[compile.include] {directory}")),
            sources: vec![if directory == "*" {
                "**".to_string()
            } else {
                format!("{directory}/**")
            }],
            includes: includes.clone(),
            ..TargetSection::default()
        })
        .collect();

    targets.extend(section.targets.iter().cloned());
    targets
}
pub fn target_for<'a>(
    targets: &'a [TargetSection],
    root: &Path,
    file: &Path,
) -> Option<&'a TargetSection> {
    targets
        .iter()
        .enumerate()
        .filter_map(|(order, target)| {
            target
                .describes(root, file)
                .map(|specific| (specific, std::cmp::Reverse(order), target))
        })
        .max_by_key(|(specific, order, _)| (*specific, *order))
        .map(|(_, _, target)| target)
}
impl TargetSection {
    /// What to call it when a message has to name it.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or("an unnamed target")
    }

    /// **How specifically this target describes `file`**, or `None` when it does not.
    ///
    /// The number is the count of **literal** components the pattern fixed, which is what "most specific" means to
    /// a reader: `Util/src/**` fixes two, `**` fixes none. No `sources` at all matches nothing — a target that
    /// names no files is not a target for every file.
    pub fn describes(&self, root: &Path, file: &Path) -> Option<usize> {
        let relative = file.strip_prefix(root).ok()?;
        let components: Vec<String> = relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
            .collect();

        self.sources
            .iter()
            .filter_map(|pattern| pattern_specificity(pattern, &components))
            .max()
    }
}

/// **Does `pattern` describe the path whose components are `path`**, and how specifically?
///
/// `Some(literal components fixed)` when it does, `None` when it does not. Matching is case-insensitive because a
/// path that differs only in case is the same file on the platforms this runs on, and a configuration file should
/// not be what decides otherwise.
fn pattern_specificity(pattern: &str, path: &[String]) -> Option<usize> {
    let parts: Vec<String> = pattern
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .map(|part| part.to_lowercase())
        .collect();

    if parts.is_empty() {
        return None;
    }

    /// `**` matches any number of components, including none, so the walk carries how many literal components
    /// have been fixed and takes the best of every way through.
    fn walk(parts: &[String], path: &[String], fixed: usize) -> Option<usize> {
        let Some((head, rest)) = parts.split_first() else {
            // The pattern is spent: it describes this file only if the path is spent too.
            return path.is_empty().then_some(fixed);
        };

        if head == "**" {
            return (0..=path.len())
                .filter_map(|skipped| walk(rest, &path[skipped..], fixed))
                .max();
        }

        let (component, remaining) = path.split_first()?;
        if !component_matches(head, component) {
            return None;
        }

        let fixed = if head.contains('*') { fixed } else { fixed + 1 };
        walk(rest, remaining, fixed)
    }

    walk(&parts, path, 0)
}

/// One component of a pattern against one component of a path: `*` is any run of characters.
fn component_matches(pattern: &str, component: &str) -> bool {
    let Some(star) = pattern.find('*') else {
        return pattern == component;
    };

    let (before, after) = (&pattern[..star], &pattern[star + 1..]);
    component.starts_with(before)
        && component.len() >= before.len() + after.len()
        && component.ends_with(after)
}

impl CompileSection {
    /// Is the compiler left to discovery?
    pub fn compiler_is_auto(&self) -> bool {
        match &self.compiler {
            None => true,
            Some(named) => named.eq_ignore_ascii_case("auto"),
        }
    }

    /// The compiler this file names, when it names one.
    pub fn named_compiler(&self) -> Option<&str> {
        match self.compiler.as_deref() {
            Some(named) if !self.compiler_is_auto() => Some(named),
            _ => None,
        }
    }

    /// **The target that describes `file`**, when one does.
    ///
    /// The most specific match wins and ties go to the one written first — see [`TargetSection::describes`] for
    /// what "specific" counts. A file no target matches is described by `[compile]` itself, which is what makes
    /// targets an addition rather than a replacement.
    pub fn target_for(&self, root: &Path, file: &Path) -> Option<&TargetSection> {
        self.targets
            .iter()
            .enumerate()
            .filter_map(|(order, target)| {
                target
                    .describes(root, file)
                    .map(|specific| (specific, std::cmp::Reverse(order), target))
            })
            .max_by_key(|(specific, order, _)| (*specific, *order))
            .map(|(_, _, target)| target)
    }
    /// The extra include directories that apply to a file.
    ///
    /// Longest matching prefix wins, and `"*"` applies everywhere: a project that says `"src/legacy"` means that
    /// subtree and not the project, and one that says `"*"` means all of it. Both can be true at once, and the
    /// nearer rule is the one that should be added first — the resolver searches include paths in order.
    pub fn includes_for(&self, root: &Path, file: &Path) -> Vec<PathBuf> {
        let mut chosen: Vec<(&str, &Vec<String>)> = self
            .include
            .iter()
            .filter(|(directory, _)| {
                directory.as_str() == "*" || file.starts_with(root.join(directory))
            })
            .map(|(directory, paths)| (directory.as_str(), paths))
            .collect();

        // The specific directories first, then `*`; longest prefix first among the specific ones.
        chosen
            .sort_by_key(|(directory, _)| (directory == &"*", std::cmp::Reverse(directory.len())));

        chosen
            .into_iter()
            .flat_map(|(_, paths)| paths.iter())
            .map(|directory| root.join(directory))
            .collect()
    }
}

/// `[index]` — the cache and the scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSection {
    /// The cache directory's name, relative to the workspace root.
    #[serde(default)]
    pub cache_dir: Option<String>,
    /// How many files the project scan may list.
    #[serde(default)]
    pub max_files: Option<usize>,
    /// **The byte budget for cooked readings**, in mebibytes. Absent uses the server's 256 MB default; a value of
    /// `0` is ignored with a warning because "keep no cooked reading" is not a useful state — it would make every
    /// type query a re-cook.
    ///
    /// This bounds the readings that let a macro-declared type (`typedef kvec_t(Object) Array;`) answer a query. A
    /// miss after eviction is re-cooked; the key trades memory for the latency of that re-cook.
    #[serde(default)]
    pub cooked_budget_mb: Option<usize>,
    /// **Read the interface units of the modules a file imports** — `import std;` and friends — when a request asks.
    /// Absent means on.
    ///
    /// The read is a whole program: `import std;` is 223 files and a 1.99 MB rendering, measured at **minutes** on a
    /// cold cache (the cached result serves in 264 ms). A project that uses no modules pays nothing either way, but one
    /// that does pays it once per cache invalidation — and while it runs the machine is busy, which a reader
    /// experiences as "the editor froze". This key is the honest switch for a reader who would rather not pay it: with
    /// `modules = false` the namespace is not read at all.
    #[serde(default)]
    pub modules: Option<bool>,
}

/// `[diagnostics]` — read by the language server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticsSection {
    /// How long a file's diagnostics wait for the typing to stop, in milliseconds.
    #[serde(default)]
    pub on_change_ms: Option<u64>,
    /// **Only these rules** — the codes of `DiagnosticCode`, by their kebab-case names.
    ///
    /// Empty means "whatever the defaults say", which is every rule: a project that wants three rules and nothing
    /// else lists all three here.
    #[serde(default)]
    pub enable: Vec<String>,
    /// **Not these rules**, whether or not `enable` also names them.
    ///
    /// `disable` wins, so the two can be read together as "everything except …" and "these few" without a project
    /// having to think about which section wins. A name this build does not have is reported to the user rather than
    /// ignored — a rule believed to be on and that never runs is the failure this pair exists to prevent.
    #[serde(default)]
    pub disable: Vec<String>,
    /// **The conservative Include Cleaner**, off by default.
    ///
    /// It reads the file's resolved direct includes and the symbols its own names reach; enabling it adds that pass
    /// to the diagnostics pull. It is opt-in because a header that is unused in one configuration can be required by
    /// another, and the first release only reports a header whose whole closure contributes nothing.
    #[serde(default)]
    pub include_cleaner: Option<bool>,
}

/// `[hover]` — read by the language server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HoverSection {
    #[serde(default)]
    pub enable: Option<bool>,
}

/// The label limit `[inlay]` defaults to — rust-analyzer's number, and a measurement rather than a preference: a
/// type fit for an editor's gutter is short, and a hint that pushes a line's code off the screen is not read at all.
pub const MAX_LABEL_LENGTH: usize = 25;

/// How many lines an item must span before `[inlay]` labels its closing brace — rust-analyzer's `minLines` default,
/// for the same reason: a three-line function's `}` needs no label, and a namespace's does.
pub const CLOSING_BRACES_MIN_LINES: usize = 25;

/// `[inlay]` — which inlay hints the editor draws, read by the language server.
///
/// ```toml
/// [inlay]
/// enable = true                 # the whole feature; `false` answers an empty list without querying
/// parameter_names = true        # `scale(count: 3, factor: 0.5)`
/// types = true                  # `auto n: int`, structured bindings, deduced returns
/// template_arguments = true     # `make_pair<T = int, U = double>(…)`
/// enum_values = true            # `Red = 0`
/// conversions = true            # `f(1.5)` where `f` takes an `int`: `1.5 → int`
/// closing_braces = true         # `} // namespace ns`
/// closing_braces_min_lines = 25 # only for items at least this long
/// max_length = 25               # truncate a rendered label; 0 means no limit
/// ```
///
/// **Every switch defaults to on except the two budgets' sizes**, which follow rust-analyzer's: a label longer than
/// `max_length` is truncated (the tooltip `inlayHint/resolve` answers carries the full text), and a closing-brace hint
/// waits until the item is `closing_braces_min_lines` long, because a three-line function's `}` needs no label.
///
/// The four categories that can be noisy on a real codebase — template arguments, enum values, parameter names and
/// implicit conversions — can be turned off independently; a type hint is what most readers installed the feature for
/// and stays on unless `types = false`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InlaySection {
    /// The whole feature. `Some(false)` answers an empty list without running either query.
    #[serde(default)]
    pub enable: Option<bool>,
    /// Parameter names at call sites.
    #[serde(default)]
    pub parameter_names: Option<bool>,
    /// `auto` and structured-binding types, plus deduced return types.
    #[serde(default)]
    pub types: Option<bool>,
    /// Deduced template arguments at call sites and template-ids.
    #[serde(default)]
    pub template_arguments: Option<bool>,
    /// Enumerator values (`Red = 0`).
    #[serde(default)]
    pub enum_values: Option<bool>,
    /// **Implicit conversions** — a value used where another type is expected, drawn as `→ T` after the expression.
    /// Passed to a parameter, and assigned to a declared type: the two places a reader cannot see the conversion.
    #[serde(default)]
    pub conversions: Option<bool>,
    /// `} // namespace ns`, `} // class Widget`, `} // draw()` — what a closing brace closes.
    #[serde(default)]
    pub closing_braces: Option<bool>,
    /// How many lines an item must span before its closing brace is labelled. Absent is the crate's default (25).
    #[serde(default)]
    pub closing_braces_min_lines: Option<usize>,
    /// The longest rendered label; `0` or absent means no limit. Absent is the crate's default (25), measured against
    /// the label as it will be drawn; the full text is the hint's tooltip, so truncation costs no information.
    #[serde(default)]
    pub max_length: Option<usize>,
}

impl InlaySection {
    /// Is the feature on? Absent means yes.
    pub fn enabled(&self) -> bool {
        self.enable.unwrap_or(true)
    }

    /// Are parameter-name hints on? Absent means yes.
    pub fn parameter_names(&self) -> bool {
        self.enabled() && self.parameter_names.unwrap_or(true)
    }

    /// Are type hints on? Absent means yes.
    pub fn types(&self) -> bool {
        self.enabled() && self.types.unwrap_or(true)
    }

    /// Are template-argument hints on? Absent means yes.
    pub fn template_arguments(&self) -> bool {
        self.enabled() && self.template_arguments.unwrap_or(true)
    }

    /// Are enumerator-value hints on? Absent means yes.
    pub fn enum_values(&self) -> bool {
        self.enabled() && self.enum_values.unwrap_or(true)
    }

    /// Are implicit-conversion hints on? Absent means yes.
    pub fn conversions(&self) -> bool {
        self.enabled() && self.conversions.unwrap_or(true)
    }

    /// Are closing-brace hints on? Absent means yes.
    pub fn closing_braces(&self) -> bool {
        self.enabled() && self.closing_braces.unwrap_or(true)
    }

    /// How long an item must span before its closing brace is labelled; the crate's default is 25, rust-analyzer's.
    pub fn closing_braces_min_lines(&self) -> usize {
        self.closing_braces_min_lines
            .unwrap_or(CLOSING_BRACES_MIN_LINES)
    }

    /// The label limit; the crate's default is 25 (rust-analyzer's), and `0` means no limit.
    pub fn max_length(&self) -> usize {
        self.max_length.unwrap_or(MAX_LABEL_LENGTH)
    }
}

/// `[code_lens]` — read by the language server.
///
/// ```toml
/// [code_lens]
/// enable = false        # no lens at all: no query, and no request answered
/// ```
///
/// A lens is an **annotation a reader may not want**, and the cost of one is a reference query per function in the
/// file — measured at 5 ms a lens on a real project, so a file of forty functions is 200 ms of work when it is opened
/// or saved. That is a preference about the editor rather than about the analysis, which is why it is a switch here
/// and not a change of behaviour in the engine.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeLensSection {
    /// `Some(false)` turns the lens off: the provider still advertises itself (a capability cannot be withdrawn
    /// after `initialize`), and every request then answers an empty list **without a query**.
    #[serde(default)]
    pub enable: Option<bool>,
}

/// `[completion]` — how many items one completion may carry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompletionSection {
    /// The most items one completion may answer with. Absent is the crate's own default
    /// (`ITEM_BUDGET`, 1 000).
    ///
    /// Clamped to `1..=20 000`: a client that receives twenty thousand items is being sent megabytes per keystroke, and
    /// a budget of zero would answer "there is nothing here" — a lie with no upside.
    #[serde(default)]
    pub max_items: Option<usize>,
    /// **Offer names from headers this file does not include**, with the include that makes them usable. Absent means
    /// on.
    ///
    /// Only *strongly related* files are offered — the file's own directory, a `[[library]]` the project names, or a
    /// header under one of this file's include directories — and the item carries the `#include`/`import` as an
    /// additional edit, so accepting it compiles. See `missing_include` for the rule the offer matches.
    #[serde(default)]
    pub suggest_unincluded: Option<bool>,
}

/// **`[format]` — which formatter `textDocument/formatting` runs**, read by the language server.
///
/// ```toml
/// [format]
/// formatter = "clang-format"    # the default; or "cpp_formatter" for the one in this repository; or a path
/// ```
///
/// # Why a name and not a boolean
///
/// There are now two formatters, and a second one was always going to arrive: `cpp_formatter` is this repository's
/// own and does not yet reflow lines the way clang-format does, so a project that wants clang-format's output has to
/// be able to ask for the real thing. A `use_clang_format = true` would have had to grow a third value the day the
/// second one appeared; a name is the value that already says which.
///
/// **Anything that is not one of the two built-in names is a program**, looked up in `PATH` when it is a bare name
/// (`clang-format`, `clang-format-18`) and run as written when it is a path. That is one rule instead of three, and it
/// is why a project with a private build of clang-format needs no setting beyond the path to it. The value is not
/// checked here: whether a program exists is a question about the machine, which this crate does not see — the server
/// answers it and warns the client when the answer is no.
pub const DEFAULT_FORMATTER: &str = "clang-format";

/// `[format]` — the formatter this project uses. See [`DEFAULT_FORMATTER`] for what `formatter` means and why.
///
/// ```toml
/// [format]
/// formatter = "clang-format"     # the default: found in PATH, and the client is warned when it is not there
/// formatter = "cpp_formatter"    # this repository's own formatter, no external program needed
/// formatter = "clang-format-18"  # a versioned install on PATH
/// formatter = "D:/LLVM/bin/clang-format.exe"   # a program named by path
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormattingSection {
    /// **Which formatter to run.** `None` is [`DEFAULT_FORMATTER`]; see [`FormattingSection::formatter`] for the
    /// resolved answer, which is what a caller should read.
    #[serde(default)]
    pub formatter: Option<String>,
}

impl FormattingSection {
    /// The formatter's name, program or path — [`DEFAULT_FORMATTER`] when the file said nothing, or said nothing
    /// usable.
    pub fn formatter(&self) -> &str {
        self.formatter
            .as_deref()
            .map(str::trim)
            .filter(|written| !written.is_empty())
            .unwrap_or(DEFAULT_FORMATTER)
    }
}

/// `[format_strings]` — **where this project's format strings are**, read by the language server.
///
/// ```toml
/// [format_strings]
/// enable = true          # the whole feature: the colouring inside a literal, the popup on a part of one, the
///                        # completions inside one. `false` is all three at once.
/// std = true             # `{…}` — std::format / std::print / fmt::format …
/// printf = true          # `%…` — printf, fprintf, snprintf, fmt::printf …
/// scanf = true           # `%…` with scansets — scanf, sscanf …
///
/// [format_strings.functions]     # the project's own, by the name the analysis **resolves** them to
/// "mylib::logf" = "printf"                        # printf's syntax, the format string first
/// "mylib::log" = "std"
/// "mylib::trace" = { syntax = "printf", argument = 1 }   # `trace(level, fmt, …)`
/// ```
///
/// # Why it is shaped this way
///
/// **One section named for the feature, not for one of its three faces.** It began as `[highlight]` with
/// `format_strings` / `extra_format` in it, which was wrong twice over: the same question decides a popup and a
/// completion as well as a colour, and two list keys spelled that differently could only be understood by reading
/// which one took `{}` and which took `%`. So the section is named for the strings, each grammar switch is named
/// after the grammar it switches, and **a project's own functions are one table keyed by name** — the syntax is the
/// value, so nothing has to be remembered.
///
/// **It was `[format]` until the formatter needed a section.** Two different questions were spelling the same word
/// — "how is this file laid out" and "which literals are format strings" — and the formatter's question is the one a
/// reader expects `[format]` to answer. See [`FormattingSection`].
///
/// **A table rather than a list because a wrapper has a position.** `mylib::trace(level, fmt, …)` puts the format
/// string second, and a list of names cannot say so; `{ syntax = "printf", argument = 1 }` can. A bare string is the
/// common case and means "the first argument".
///
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormatStringsSection {
    /// The whole feature. `Some(false)` turns the colouring, the popup and the completions off together.
    #[serde(default)]
    pub enable: Option<bool>,
    /// `std::format` / `print` / `println` / `format_to` … and the `fmt` library's names.
    #[serde(default)]
    pub std: Option<bool>,
    /// The C library's `printf` family, and `fmt::printf`'s.
    #[serde(default)]
    pub printf: Option<bool>,
    /// The C library's `scanf` family.
    #[serde(default)]
    pub scanf: Option<bool>,
    /// **The project's own format functions**, keyed by the qualified name the analysis resolves them to.
    ///
    /// A string value is the syntax, with the format string first: `"mylib::logf" = "printf"`. A table value says
    /// where the format string is: `"mylib::trace" = { syntax = "printf", argument = 1 }`.
    #[serde(default)]
    pub functions: BTreeMap<String, FunctionEntry>,
}

/// **One of a project's own format functions** — the syntax it takes, and which argument is the format string.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum FunctionEntry {
    /// `"mylib::logf" = "printf"` — the first argument is the format string.
    Syntax(String),
    /// `"mylib::trace" = { syntax = "printf", argument = 1 }`.
    Detailed {
        syntax: String,
        #[serde(default)]
        argument: Option<usize>,
    },
}

impl FunctionEntry {
    /// The syntax as the analysis names it, or `None` for a name this build does not have — which is reported to the
    /// user by `validate` rather than silently ignored.
    pub fn syntax(&self) -> Option<FormatSyntax> {
        let written = match self {
            FunctionEntry::Syntax(syntax) => syntax,
            FunctionEntry::Detailed { syntax, .. } => syntax,
        };
        match written.trim() {
            "std" => Some(FormatSyntax::Std),
            "printf" => Some(FormatSyntax::Printf),
            "scanf" => Some(FormatSyntax::Scanf),
            _ => None,
        }
    }

    /// Which argument holds the format string — `0` when the entry does not say.
    pub fn argument(&self) -> usize {
        match self {
            FunctionEntry::Syntax(_) => 0,
            FunctionEntry::Detailed { argument, .. } => argument.unwrap_or(0),
        }
    }
}

/// **The three grammars a format string can be written in**, as the configuration spells them.
///
/// Here rather than in the formatter so that the analysis's own vocabulary and the file's do not become one
/// thing: the file's job is to say what a person wrote, and `crate::format::FormatKind` is what the scanner reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatSyntax {
    Std,
    Printf,
    Scanf,
}

/// How bad a configuration problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// The file could not be read as TOML, or a section could not be decoded: what that section said is **not**
    /// in effect.
    Error,
    /// The file said something that is understood but unusable — a cache directory that is not a directory name, a
    /// pattern that is not a pattern. The rest of the configuration is in effect.
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigProblem {
    pub severity: Severity,
    /// One sentence, in the shape a person can act on: what was wrong, and what was done instead.
    pub message: String,
}

impl ConfigProblem {
    fn error(message: impl Into<String>) -> Self {
        ConfigProblem {
            severity: Severity::Error,
            message: message.into(),
        }
    }

    fn warning(message: impl Into<String>) -> Self {
        ConfigProblem {
            severity: Severity::Warning,
            message: message.into(),
        }
    }
}

/// A configuration file, read: what it said, where it was, and everything wrong with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigReport {
    pub config: ProjectConfig,
    /// The file this came from, when there was one.
    pub path: Option<PathBuf>,
    /// Every problem, in the order they were found. Empty is the ordinary case.
    pub problems: Vec<ConfigProblem>,
}

impl ConfigReport {
    /// The configuration a project with no file has: everything default, nothing wrong.
    pub fn none() -> Self {
        ConfigReport::default()
    }

    /// Was the file read at all?
    pub fn found(&self) -> bool {
        self.path.is_some()
    }

    /// The problems worth showing a user without being asked.
    pub fn errors(&self) -> impl Iterator<Item = &ConfigProblem> {
        self.problems
            .iter()
            .filter(|problem| problem.severity == Severity::Error)
    }
}

/// Read a project's configuration from a provider.
///
/// `explicit` is a path a caller named (a command-line `--config`); when it is `None` the conventional name in the
/// workspace root is tried. A file that is not there is **not** a problem: every project without a configuration
/// file is the ordinary case, and a report with no path says so.
pub fn load_config(
    files: &impl FileProvider,
    root: &Path,
    explicit: Option<&Path>,
) -> ConfigReport {
    let path = match explicit {
        Some(path) => path.to_path_buf(),
        None => root.join(PROJECT_CONFIG_FILE),
    };

    let Some(text) = files.read(&path) else {
        if explicit.is_some() {
            return ConfigReport {
                config: ProjectConfig::default(),
                path: None,
                problems: vec![ConfigProblem::error(format!(
                    "the configuration file {} could not be read",
                    path.display()
                ))],
            };
        }

        return ConfigReport::none();
    };

    parse_config(&text, &path)
}

/// Read a configuration file's text.
///
/// Split from [`load_config`] so that the parse can be tested without a filesystem — and because the text is the
/// only input that decides what the configuration is: a test that goes through a `MemoryFiles` asserts the same
/// thing with more moving parts.
pub fn parse_config(text: &str, path: &Path) -> ConfigReport {
    let value: toml::Value = match toml::from_str(text) {
        Ok(value) => value,
        Err(error) => {
            return ConfigReport {
                config: ProjectConfig::default(),
                path: Some(path.to_path_buf()),
                problems: vec![ConfigProblem::error(format!(
                    "{} is not valid TOML, so none of it is in effect: {error}",
                    path.display()
                ))],
            };
        }
    };

    let mut report = ConfigReport {
        config: ProjectConfig::default(),
        path: Some(path.to_path_buf()),
        problems: Vec::new(),
    };

    let Some(table) = value.as_table() else {
        report.problems.push(ConfigProblem::error(format!(
            "{} does not hold a table of sections",
            path.display()
        )));
        return report;
    };

    // Each section on its own, so that one typo cannot take the others with it.
    for (name, section) in table {
        let section = section.clone();

        match name.as_str() {
            // **[header_context]** — explicit header -> translation-unit pairs. Read by hand because the
            // section is a map rather than a struct; a value that is not a string is a configuration problem.
            "header_context" => match section.as_table() {
                Some(table) => {
                    for (header, source) in table {
                        match source.as_str() {
                            Some(source) => {
                                report
                                    .config
                                    .header_context
                                    .insert(header.clone(), source.to_string());
                            }
                            None => report.problems.push(ConfigProblem::error(format!(
                                "`[header_context] {header}` must name a source file as a string"
                            ))),
                        }
                    }
                }
                None => report.problems.push(ConfigProblem::error(
                    "`[header_context]` must be a table of header = source pairs",
                )),
            },
            "workspace" => match decode::<WorkspaceSection>(section, name) {
                Ok(decoded) => report.config.workspace = decoded,
                Err(problem) => report.problems.push(problem),
            },
            "compile" => match decode::<CompileSection>(section, name) {
                Ok(decoded) => report.config.compile = decoded,
                Err(problem) => report.problems.push(problem),
            },
            "index" => match decode::<IndexSection>(section, name) {
                Ok(decoded) => report.config.index = decoded,
                Err(problem) => report.problems.push(problem),
            },
            "diagnostics" => match decode::<DiagnosticsSection>(section, name) {
                Ok(decoded) => report.config.diagnostics = decoded,
                Err(problem) => report.problems.push(problem),
            },
            "hover" => match decode::<HoverSection>(section, name) {
                Ok(decoded) => report.config.hover = decoded,
                Err(problem) => report.problems.push(problem),
            },
            "inlay" => match decode::<InlaySection>(section, name) {
                Ok(decoded) => report.config.inlay = decoded,
                Err(problem) => report.problems.push(problem),
            },
            "code_lens" => match decode::<CodeLensSection>(section, name) {
                Ok(decoded) => report.config.code_lens = decoded,
                Err(problem) => report.problems.push(problem),
            },
            // **[format]** — which formatter the project runs. See [`FormattingSection`]. It used to hold the
            // format-string settings, so a file that writes those keys here is read the old way **and told** where
            // they went: silently ignoring them would turn a project's colouring off without saying so, and silently
            // reading them without a word would leave a file that no longer matches the documentation.
            "format" => {
                let legacy = ["enable", "std", "printf", "scanf", "functions"]
                    .into_iter()
                    .any(|key| section.get(key).is_some());
                if !legacy {
                    match decode::<FormattingSection>(section, name) {
                        Ok(decoded) => report.config.format = decoded,
                        Err(problem) => report.problems.push(problem),
                    }
                } else {
                    report.problems.push(ConfigProblem::warning(
                        "`[format]` now names the formatter (`formatter = \"clang-format\"`); the format-string \
                         settings (`enable`, `std`, `printf`, `scanf`, `functions`) moved to `[format_strings]`. \
                         They are read from here for now, and a `[format_strings]` section wins."
                            .to_string(),
                    ));
                    // **The two halves are read out of one table.** A file that moved the format strings but already
                    // wrote `formatter` is not a contradiction — it is a file half-way through the move — so the new
                    // key is taken out first and each section is decoded from what is left for it. Without this, the
                    // one key that is *in* its new home would be reported as unknown.
                    let mut strings = match section.as_table() {
                        Some(table) => table.clone(),
                        None => toml::map::Map::new(),
                    };
                    if let Some(formatter) = strings.remove("formatter") {
                        let mut only = toml::map::Map::new();
                        only.insert("formatter".to_string(), formatter);
                        match decode::<FormattingSection>(toml::Value::Table(only), "format") {
                            Ok(decoded) => report.config.format = decoded,
                            Err(problem) => report.problems.push(problem),
                        }
                    }
                    match decode::<FormatStringsSection>(toml::Value::Table(strings), "format_strings") {
                        Ok(decoded) => report.config.format_strings = decoded,
                        Err(problem) => report.problems.push(problem),
                    }
                }
            }
            "format_strings" => match decode::<FormatStringsSection>(section, name) {
                Ok(decoded) => report.config.format_strings = decoded,
                Err(problem) => report.problems.push(problem),
            },
            // **[completion]** — how many items one completion may carry. See [`CompletionSection`].
            "completion" => match decode::<CompletionSection>(section, name) {
                Ok(decoded) => report.config.completion = decoded,
                Err(problem) => report.problems.push(problem),
            },
            // **[[library]]** — a dependency outside the workspace, named so a target can select it. An array of tables
            // rather than one section with named children: a library is a thing with fields, and the order of
            // `depends` should not have to be encoded in a TOML key.
            "library" => match decode::<Vec<LibrarySection>>(section, name) {
                Ok(decoded) => report.config.libraries = decoded,
                Err(problem) => report.problems.push(problem),
            },
            // **[unreal]** — the engine's conventions, which a project switches on rather than a file's spelling
            // implying. See [`UnrealSection`].
            "unreal" => match decode::<UnrealSection>(section, name) {
                Ok(decoded) => report.config.unreal = Some(decoded),
                Err(problem) => report.problems.push(problem),
            },
            // **[locale]** — the language this project's messages are written in.
            //
            // A bare key rather than a section, because it is about the *editor*: `locale = "zh-CN"` is the same
            // kind of statement as `hover.enable = false`. A project that names it wins over the locale the client
            // sent at `initialize`, which is what a reader expects — the file in the repository is more specific
            // than the editor's global setting.
            "locale" => match section.as_str() {
                Some(locale) if !locale.trim().is_empty() => {
                    report.config.locale = Some(locale.trim().to_string());
                }
                Some(_) => report.problems.push(ConfigProblem::warning(
                    "`locale` is empty, so the language is the one the client asked for".to_string(),
                )),
                None => report.problems.push(ConfigProblem::error(
                    "`locale` holds a language tag written as a string — `locale = \"zh-CN\"` — so the value here \
                     is not in effect"
                        .to_string(),
                )),
            },
            unknown => report.problems.push(ConfigProblem::error(format!(
                "[{unknown}] is not a section this server reads (workspace, compile, index, diagnostics, hover, \
                 code_lens, completion, format, format_strings), and `locale` is the one key that stands alone, so \
                 nothing under it is in effect"
            ))),
        }
    }

    validate(&mut report);
    report
}

/// Decode one section, reporting a failure instead of failing the file.
fn decode<T>(value: toml::Value, name: &str) -> Result<T, ConfigProblem>
where
    T: for<'de> Deserialize<'de>,
{
    value.try_into::<T>().map_err(|error| {
        ConfigProblem::error(format!(
            "[{name}] could not be read, so that section keeps its defaults: {error}"
        ))
    })
}

/// The checks serde cannot make: values that are the right *type* and still unusable.
fn validate(report: &mut ConfigReport) {
    // **A project belongs to one family.** CUDA, Unreal and Ascend C each change the grammar and the project rules,
    // and a file that enables two has no single reading. This is an error rather than a precedence rule: picking one
    // silently would make the section the reader wrote disappear. None of them is applied until the file says one.
    {
        let cuda = report
            .config
            .compile
            .cuda
            .as_ref()
            .is_some_and(|section| section.enable);
        let unreal = report
            .config
            .unreal
            .as_ref()
            .is_some_and(|section| section.is_on());
        let ascend = report
            .config
            .compile
            .ascend
            .as_ref()
            .is_some_and(|section| section.enable);
        let active = [cuda, unreal, ascend].into_iter().filter(|on| *on).count();
        if active > 1 {
            report.problems.push(ConfigProblem::error(
                "more than one project family is enabled: choose one of `[compile.cuda] enable = true`, \
                 `[unreal] enable/engine`, or `[compile.ascend] enable = true`. They change the same reading, so \
                 none of them is applied until only one is on."
                    .to_string(),
            ));
            report.config.compile.cuda = None;
            report.config.unreal = None;
            report.config.compile.ascend = None;
        }
    }

    if let Some(cache_dir) = &report.config.index.cache_dir {
        let path = Path::new(cache_dir);
        let one_component = path.components().count() == 1;
        let named = matches!(
            path.components().next(),
            Some(std::path::Component::Normal(_))
        );

        if !one_component || !named {
            report.problems.push(ConfigProblem::warning(format!(
                "index.cache_dir = {cache_dir:?} is not a directory name inside the project, so the default \
                 `{}` is used instead",
                CACHE_DIRECTORY
            )));
            report.config.index.cache_dir = None;
        }
    }

    if report.config.index.max_files == Some(0) {
        report.problems.push(ConfigProblem::warning(
            "index.max_files = 0 would mean \"index nothing\", so the default is used instead"
                .to_string(),
        ));
        report.config.index.max_files = None;
    }

    if report.config.index.cooked_budget_mb == Some(0) {
        report.problems.push(ConfigProblem::warning(
            "index.cooked_budget_mb = 0 would leave every type query to a re-cook, so the default 256 MB is used \
             instead"
                .to_string(),
        ));
        report.config.index.cooked_budget_mb = None;
    }

    if let Some(written) = report.config.workspace.fallback_encoding.clone() {
        let label = written.trim();
        if label.is_empty() {
            report.problems.push(ConfigProblem::warning(
                "workspace.fallback_encoding is empty, so files that are not UTF-8 stay unreadable"
                    .to_string(),
            ));
            report.config.workspace.fallback_encoding = None;
        } else if encoding_from_whatwg_label(label).is_none() {
            report.problems.push(ConfigProblem::warning(format!(
                "workspace.fallback_encoding = {written:?} is not an encoding label this server knows, so files that \
                 are not UTF-8 stay unreadable"
            )));
            report.config.workspace.fallback_encoding = None;
        } else {
            report.config.workspace.fallback_encoding = Some(label.to_string());
        }
    }

    // The patterns are compiled by the caller that builds the filter, but a bad one is a *configuration* problem
    // and belongs in the report the user reads — so it is checked here, once, where the file is read.
    //
    // **The check is the matcher's own parser, not the filter's type.** The type that *applies* a pattern lives in the
    // analysis, where the files a change touches are decided; what a pattern must be is a property of the glob
    // grammar, and asking it here keeps this crate below the layer that applies one.
    let bad_patterns: Vec<&String> = report
        .config
        .workspace
        .exclude
        .iter()
        .filter(|pattern| glob::Pattern::new(pattern).is_err())
        .collect();

    for pattern in bad_patterns {
        report.problems.push(ConfigProblem::warning(format!(
            "workspace.exclude has {pattern:?}, which is not a path pattern, so it is ignored"
        )));
    }
    report
        .config
        .workspace
        .exclude
        .retain(|pattern| glob::Pattern::new(pattern).is_ok());

    for relative in report.config.compile.include.values().flatten() {
        if Path::new(relative).is_absolute() {
            report.problems.push(ConfigProblem::warning(format!(
                "compile.include names the absolute path {relative:?}; absolute paths in a committed file do not \
                 survive a move, and this one is used as written"
            )));
        }
    }

    // **`[format] formatter` names a program, and the empty string names nothing.** [`FormattingSection::formatter`]
    // answers the default for it, which is the right behaviour and the wrong silence: a project that wrote
    // `formatter = ""` meant something, and the one thing it cannot have meant is "clang-format".
    if report
        .config
        .format
        .formatter
        .as_deref()
        .is_some_and(|written| written.trim().is_empty())
    {
        report.problems.push(ConfigProblem::warning(format!(
            "format.formatter is empty, so the default ({DEFAULT_FORMATTER}) is used"
        )));
    }

    // **`[format_strings.functions]`: a syntax this build does not have, and a name that is not a name.**
    //
    // The section decodes without them (a `BTreeMap<String, FunctionEntry>` takes any string as a value), so this is
    // the only place that can say so — and it must, because a function listed with a syntax nobody reads is a
    // project that believes it configured something. The entries are *dropped* rather than kept: the analysis would
    // otherwise have to carry a "this one is broken" state in a type that has no room for it.
    let broken: Vec<String> = report
        .config
        .format_strings
        .functions
        .iter()
        .filter(|(_, entry)| entry.syntax().is_none())
        .map(|(name, _)| name.clone())
        .collect();
    for name in broken {
        let written = match report.config.format_strings.functions.get(&name) {
            Some(FunctionEntry::Syntax(syntax)) | Some(FunctionEntry::Detailed { syntax, .. }) => {
                syntax.clone()
            }
            None => String::new(),
        };
        report.problems.push(ConfigProblem::warning(format!(
            "format_strings.functions names {name:?} with the syntax {written:?}, which is not one this server reads \
             (std, printf, scanf), so that function is not read"
        )));
        report.config.format_strings.functions.remove(&name);
    }

    for (name, entry) in &report.config.format_strings.functions {
        if !name.contains("::") {
            report.problems.push(ConfigProblem::warning(format!(
                "format_strings.functions has {name:?}, which is not a qualified name; an unqualified entry would claim \
                 every function of that spelling in the project, including the standard library's"
            )));
        }
        if entry.argument() > 3 {
            report.problems.push(ConfigProblem::warning(format!(
                "format_strings.functions gives {name:?} the argument {}, which is past the point any format function puts \
                 its format string",
                entry.argument()
            )));
        }
    }

    if report
        .config
        .compile
        .database
        .as_ref()
        .is_some_and(|database| {
            Path::new(database)
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
        })
    {
        report.problems.push(ConfigProblem::warning(
            "compile.database walks out of the project with `..`; it is used as written"
                .to_string(),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryFiles;
    use crate::include;
    use cpp_parser::Dialect;

    fn parse(text: &str) -> ConfigReport {
        parse_config(text, Path::new("/p/.cppls.toml"))
    }

    /// **The cooked-reading budget is a project statement**, and zero is not a budget: it is reported and left at
    /// the default rather than making every type query a re-cook.
    #[test]
    fn a_cooked_budget_is_read_and_zero_is_not_a_budget() {
        assert_eq!(
            parse("[index]\ncooked_budget_mb = 64\n")
                .config
                .index
                .cooked_budget_mb,
            Some(64)
        );

        let report = parse("[index]\ncooked_budget_mb = 0\n");
        assert_eq!(report.config.index.cooked_budget_mb, None);
        assert!(
            problems(&report)
                .iter()
                .any(|problem| problem.contains("cooked_budget_mb = 0")),
            "the file is told why zero is ignored: {:?}",
            problems(&report)
        );
    }

    /// **`[format]` is read**, and a key it does not have is reported rather than silently ignored — a project that
    /// switched a grammar off, and whose key was misspelled, would otherwise never know the colouring never stopped.
    ///
    /// The table of the project's own functions is the half the old `[highlight]` could not express at all: **which
    /// argument holds the format string**. Both spellings are asserted — a bare syntax string and the table form —
    /// because both are what a person writes.
    /// **`[index] modules = false`** is read, and absent means on — the switch that keeps a project from paying the
    /// minutes-long `import std;` read after a cache invalidation.
    #[test]
    fn the_modules_switch_is_read() {
        assert_eq!(
            parse("[index]\nmodules = false\n").config.index.modules,
            Some(false)
        );
        assert_eq!(
            parse("[index]\nmodules = true\n").config.index.modules,
            Some(true)
        );
        assert_eq!(
            parse("[index]\nmax_files = 10\n").config.index.modules,
            None
        );
    }

    #[test]
    fn the_format_strings_section_is_read() {
        let report = parse(
            "[format_strings]\nenable = true\nstd = false\nprintf = false\n\n[format_strings.functions]\n\
             \"mylib::logf\" = \"printf\"\n\
             \"mylib::log\" = \"std\"\n\
             \"mylib::trace\" = { syntax = \"printf\", argument = 1 }\n",
        );

        assert_eq!(report.config.format_strings.enable, Some(true));
        assert_eq!(report.config.format_strings.std, Some(false));
        assert_eq!(report.config.format_strings.printf, Some(false));
        // **A key the section does not name keeps its default**, which is "on" — the server reads `None` that way.
        assert_eq!(report.config.format_strings.scanf, None);
        assert_eq!(
            report
                .config
                .format_strings
                .functions
                .get("mylib::logf")
                .and_then(FunctionEntry::syntax),
            Some(FormatSyntax::Printf)
        );
        assert_eq!(
            report
                .config
                .format_strings
                .functions
                .get("mylib::trace")
                .map(|entry| (entry.syntax(), entry.argument())),
            Some((Some(FormatSyntax::Printf), 1)),
            "the table form says which argument is the format string"
        );
        assert_eq!(
            report
                .config
                .format_strings
                .functions
                .get("mylib::log")
                .map(FunctionEntry::argument),
            Some(0),
            "a bare string means the first argument"
        );
        assert!(report.problems.is_empty(), "{:?}", problems(&report));

        // A project with no `[format_strings]` at all is the ordinary case: everything default, nothing wrong.
        let report = parse("[workspace]\nexclude = [\"build/**\"]\n");
        assert_eq!(
            report.config.format_strings,
            FormatStringsSection::default()
        );
        assert!(report.problems.is_empty());

        // …and a misspelled key is *this* section's problem, not the file's.
        let report = parse("[format_strings]\nprintff = false\n");
        assert_eq!(
            report.config.format_strings,
            FormatStringsSection::default()
        );
        assert_eq!(report.problems.len(), 1);
        assert!(
            report.problems[0].message.contains("[format_strings]"),
            "{:?}",
            problems(&report)
        );

        // **A syntax this build does not have is reported and the rest of the section is kept.** A function that is
        // silently never read is a project believing it configured something.
        let report = parse("[format_strings.functions]\n\"mylib::logf\" = \"printff\"\n");
        assert_eq!(report.problems.len(), 1);
        assert!(
            report.problems[0].message.contains("printff"),
            "the message names the value: {:?}",
            problems(&report)
        );
        assert!(report.problems[0].message.contains("std, printf, scanf"));
    }

    /// **`[format]` names the formatter**, and absent means the default — which the section answers, so that every
    /// caller reads one value rather than repeating `unwrap_or("clang-format")`.
    #[test]
    fn the_format_section_names_the_formatter() {
        assert_eq!(
            parse("[format]\nformatter = \"cpp_formatter\"\n")
                .config
                .format
                .formatter(),
            "cpp_formatter"
        );
        // A path is a value like any other: whether a program exists is the machine's question, not this file's.
        assert_eq!(
            parse("[format]\nformatter = \"D:/LLVM/bin/clang-format.exe\"\n")
                .config
                .format
                .formatter(),
            "D:/LLVM/bin/clang-format.exe"
        );
        // Absent, and whitespace-only, are both the default.
        assert_eq!(
            parse("[workspace]\n").config.format.formatter(),
            DEFAULT_FORMATTER
        );
        assert_eq!(
            parse("[format]\nformatter = \"   \"\n")
                .config
                .format
                .formatter(),
            DEFAULT_FORMATTER
        );
        // The section is not silent about the empty string: it is a value somebody wrote on purpose.
        let report = parse("[format]\nformatter = \"\"\n");
        assert_eq!(report.config.format.formatter(), DEFAULT_FORMATTER);
        assert_eq!(report.problems.len(), 1, "{:?}", problems(&report));
        assert!(
            report.problems[0].message.contains("clang-format"),
            "the warning names what is used instead: {:?}",
            problems(&report)
        );

        // A key the section does not have is reported, as everywhere else.
        let report = parse("[format]\nformater = \"cpp_formatter\"\n");
        assert_eq!(report.config.format, FormattingSection::default());
        assert!(
            report.problems[0].message.contains("[format]"),
            "{:?}",
            problems(&report)
        );
    }

    /// **The old home of the format-string settings is still read, and says where they went.** Silently ignoring the
    /// keys would turn a project's colouring off without a word; reading them without one would leave a file that no
    /// longer matches the documentation.
    #[test]
    fn the_old_format_keys_are_read_and_the_move_is_reported() {
        let report =
            parse("[format]\nstd = false\n\n[format.functions]\n\"mylib::logf\" = \"printf\"\n");
        assert_eq!(report.config.format_strings.std, Some(false));
        assert_eq!(report.config.format_strings.functions.len(), 1);
        assert_eq!(report.problems.len(), 1, "{:?}", problems(&report));
        assert!(
            report.problems[0].message.contains("[format_strings]"),
            "the warning names the new section: {:?}",
            problems(&report)
        );
        assert_eq!(report.config.format, FormattingSection::default());

        // **`[format_strings]` wins when both are written**, and it is the file's order that decides — `format`
        // sorts first, so the legacy keys are read and then overwritten.
        let report = parse("[format]\nstd = false\n[format_strings]\nstd = true\n");
        assert_eq!(report.config.format_strings.std, Some(true));

        // A file that writes *only* the formatter is the new shape and gets no warning.
        let report = parse("[format]\nformatter = \"cpp_formatter\"\n");
        assert!(report.problems.is_empty(), "{:?}", problems(&report));

        // **A file half-way through the move**: the format strings are still under `[format]`, and the formatter is
        // already there. Both are read, and the only problem is the one warning about the move.
        let report = parse("[format]\nformatter = \"cpp_formatter\"\nstd = false\n");
        assert_eq!(report.config.format.formatter(), "cpp_formatter");
        assert_eq!(report.config.format_strings.std, Some(false));
        assert_eq!(report.problems.len(), 1, "{:?}", problems(&report));
        assert!(
            report.problems[0].message.contains("[format_strings]"),
            "{:?}",
            problems(&report)
        );
    }

    #[test]
    fn the_ascend_section_is_read_and_applied() {
        let report = parse(
            "[compile.ascend]\n\
             enable = true\n\
             include = ['kernels/include']\n\
             args = ['-DASCENDC_CPU_DEBUG']\n",
        );
        assert_eq!(problems(&report), Vec::<String>::new());
        let ascend = report
            .config
            .compile
            .ascend
            .as_ref()
            .expect("the section is here");
        assert!(ascend.enable);
        assert_eq!(ascend.args, vec!["-DASCENDC_CPU_DEBUG"]);

        let config = ascend.applied_to(include::config::CompilerConfig::new(), Path::new("/p"));
        assert!(
            config.ascend_c(),
            "`enable` is the parser's Ascend C switch"
        );
        assert_eq!(config.language(), include::config::ProjectLanguage::AscendC);
        assert!(
            config
                .defines
                .iter()
                .any(|define| define.name.as_ref() == "ASCENDC_CPU_DEBUG"),
            "the section's -D is in the project-wide macro table: {:?}",
            config.defines
        );
        assert!(
            config
                .include_paths
                .iter()
                .any(|path| path.directory == Path::new("/p/kernels/include")),
            "the project's own kernel include: {:?}",
            config.include_paths
        );
    }

    /// **A project belongs to one family.** The three section shapes each describe how the same file is read; a file
    /// that enables two has no single reading, and silently picking one would make the other section vanish from the
    /// configuration the reader wrote.
    #[test]
    fn two_project_families_are_a_configuration_error() {
        for source in [
            "[compile.cuda]\nenable = true\n\n[unreal]\nenable = true\n",
            "[compile.cuda]\nenable = true\n\n[compile.ascend]\nenable = true\n",
            "[unreal]\nenable = true\n\n[compile.ascend]\nenable = true\n",
        ] {
            let report = parse(source);
            assert_eq!(
                report.problems.len(),
                1,
                "{source}: {:?}",
                problems(&report)
            );
            assert!(
                report.problems[0]
                    .message
                    .contains("more than one project family"),
                "{source}: {:?}",
                problems(&report)
            );
            assert!(report.config.compile.cuda.is_none());
            assert!(report.config.unreal.is_none());
            assert!(report.config.compile.ascend.is_none());
        }
    }

    #[test]
    fn the_cuda_section_is_read_and_applied() {
        // **A CUDA project with no `nvcc` on the machine** — the state this section exists for. Every key is one the
        // discovery cannot answer: where the toolkit is, which compiler the host dialect belongs to, which extra
        // directories the project's own kernels include.
        let report = parse(
            "[compile.cuda]\n\
             enable = true\n\
             toolkit = '/opt/cuda-12.4'\n\
             host_compiler = 'cl.exe'\n\
             include = ['third_party/cutlass/include']\n\
             args = ['-arch=sm_80']\n\
             [compile]\n\
             standard = 'c++20'\n",
        );
        assert_eq!(problems(&report), Vec::<String>::new());
        let cuda = report
            .config
            .compile
            .cuda
            .as_ref()
            .expect("the section is here");
        assert!(cuda.enable);
        assert_eq!(cuda.toolkit.as_deref(), Some(Path::new("/opt/cuda-12.4")));
        assert_eq!(cuda.host_compiler.as_deref(), Some("cl.exe"));
        assert_eq!(cuda.args, vec!["-arch=sm_80"]);

        // **What it does to the configuration**: the switch on, the dialect from the host compiler — `cl.exe` is
        // MSVC, whose `__int64` and `__cdecl` are the host compiler's half of a CUDA unit.
        let config = cuda.applied_to(include::config::CompilerConfig::new(), Path::new("/p"));
        assert!(config.cuda(), "`enable` is the parser's CUDA switch");
        assert_eq!(config.dialect(), Dialect::Msvc);
        assert!(
            config
                .include_paths
                .iter()
                .any(|path| path.directory == Path::new("/opt/cuda-12.4/include")),
            "the toolkit's include directory is what makes `<cuda_runtime.h>` resolve: {:?}",
            config.include_paths
        );
        assert!(
            config
                .include_paths
                .iter()
                .any(|path| path.directory == Path::new("/p/third_party/cutlass/include")),
            "and the project's own are relative to the root: {:?}",
            config.include_paths
        );
        assert!(config.extra_args.iter().any(|arg| arg == "-arch=sm_80"));
    }

    #[test]
    fn a_cuda_section_without_enable_does_not_turn_the_reading_on() {
        // `toolkit` alone says *where the headers are*, not *how to read the files*: a project may want the include
        // path for an editor that is not parsing its kernels as CUDA (a `.cu` opened as C++), and turning the grammar
        // on behind that would be a different claim. Only `enable` (or a real `nvcc`) does.
        let report = parse("[compile.cuda]\ntoolkit = '/opt/cuda'\n");
        assert_eq!(problems(&report), Vec::<String>::new());
        let cuda = report.config.compile.cuda.as_ref().expect("the section");
        let config = cuda.applied_to(include::config::CompilerConfig::new(), Path::new("/p"));
        assert!(!config.cuda(), "no `enable`, no CUDA reading");
        assert!(
            config
                .include_paths
                .iter()
                .any(|path| path.directory == Path::new("/opt/cuda/include")),
            "…but the headers are still where the project said"
        );
    }
    fn problems(report: &ConfigReport) -> Vec<String> {
        report
            .problems
            .iter()
            .map(|problem| problem.message.clone())
            .collect()
    }

    /// **[inlay]** — every category defaults to on, and each switch can be turned off by itself.
    #[test]
    fn the_inlay_section_controls_each_hint_category() {
        let defaults = parse("");
        assert!(defaults.config.inlay.enabled());
        assert!(defaults.config.inlay.parameter_names());
        assert!(defaults.config.inlay.types());
        assert!(defaults.config.inlay.template_arguments());
        assert!(defaults.config.inlay.enum_values());
        assert!(defaults.config.inlay.conversions());
        assert!(defaults.config.inlay.closing_braces());
        // **The two budgets are rust-analyzer's defaults**: a label of 25 characters, and a closing brace labelled
        // only when the item spans 25 lines.
        assert_eq!(defaults.config.inlay.max_length(), 25);
        assert_eq!(defaults.config.inlay.closing_braces_min_lines(), 25);

        let report = parse(
            "[inlay]
             enable = true
             parameter_names = false
             types = false
             template_arguments = false
             enum_values = false
             conversions = false
             closing_braces = false
             closing_braces_min_lines = 10
             max_length = 48
",
        );
        assert_eq!(problems(&report), Vec::<String>::new());
        let inlay = &report.config.inlay;
        assert!(inlay.enabled());
        assert!(!inlay.parameter_names());
        assert!(!inlay.types());
        assert!(!inlay.template_arguments());
        assert!(!inlay.enum_values());
        assert!(!inlay.conversions());
        assert!(!inlay.closing_braces());
        assert_eq!(inlay.max_length(), 48);
        assert_eq!(inlay.closing_braces_min_lines(), 10);

        // `max_length = 0` is "no limit", which is why the crate's default is a number rather than zero.
        let unlimited = parse(
            "[inlay]
max_length = 0
",
        );
        assert_eq!(problems(&unlimited), Vec::<String>::new());
        assert_eq!(unlimited.config.inlay.max_length(), 0);

        // The whole feature is a single switch, and a category can never turn it back on.
        let off = parse(
            "[inlay]
enable = false
types = true
",
        );
        assert_eq!(problems(&off), Vec::<String>::new());
        assert!(!off.config.inlay.enabled());
        assert!(!off.config.inlay.types());
        assert!(!off.config.inlay.parameter_names());

        let misspelled = parse(
            "[inlay]
parameter_name = false
",
        );
        assert_eq!(misspelled.config.inlay.parameter_names, None);
        assert!(
            misspelled
                .problems
                .iter()
                .any(|problem| problem.message.contains("[inlay]")),
            "a misspelled key is reported rather than silently enabled: {:?}",
            problems(&misspelled)
        );
    }

    #[test]
    fn an_empty_file_is_the_default_configuration() {
        let report = parse("");

        assert_eq!(report.config, ProjectConfig::default());
        assert!(report.problems.is_empty());
        assert!(report.found());
    }

    #[test]
    fn a_library_is_headers_only_unless_it_opts_out() {
        let default = parse("[[library]]\nname = \"widgets\"\npath = \"/sdk/widgets\"\n");
        assert!(problems(&default).is_empty(), "{:?}", problems(&default));
        assert!(
            default.config.libraries[0].headers_only,
            "headers_only defaults to true"
        );
        assert!(LibrarySection::default().headers_only);

        let opted_out = parse(
            "[[library]]\nname = \"widgets\"\npath = \"/sdk/widgets\"\nheaders_only = false\n",
        );
        assert!(!opted_out.config.libraries[0].headers_only);
    }

    #[test]
    fn every_key_is_read() {
        let report = parse(
            r#"
            [workspace]
            exclude = ["**/build/**", "third_party/**"]
            source_extensions = ["cuh"]

            [compile]
            database = "build/compile_commands.json"
            compiler = "clang++"
            args = ["-std=c++20", "-Iinclude"]
            extra_args = ["-DFEATURE=1"]
            remove_args = ["-Werror"]
            [compile.include]
            "src/legacy" = ["include/legacy"]

            [index]
            cache_dir = ".cache"
            max_files = 20000

            [diagnostics]
            on_change_ms = 250
            include_cleaner = true

            [hover]
            enable = false

            [code_lens]
            enable = false
            "#,
        );

        assert!(report.problems.is_empty(), "{:?}", problems(&report));
        let config = &report.config;
        assert_eq!(config.workspace.exclude, ["**/build/**", "third_party/**"]);
        assert_eq!(config.workspace.source_extensions, ["cuh"]);
        assert_eq!(
            config.compile.database.as_deref(),
            Some(Path::new("build/compile_commands.json"))
        );
        assert_eq!(config.compile.named_compiler(), Some("clang++"));
        assert_eq!(
            config.compile.args.as_deref(),
            Some(["-std=c++20".to_string(), "-Iinclude".to_string()].as_slice())
        );
        assert_eq!(config.compile.extra_args, ["-DFEATURE=1"]);
        assert_eq!(config.compile.remove_args, ["-Werror"]);
        assert_eq!(
            config.compile.include.get("src/legacy").map(Vec::len),
            Some(1)
        );
        assert_eq!(config.index.cache_dir.as_deref(), Some(".cache"));
        assert_eq!(config.index.max_files, Some(20000));
        assert_eq!(config.diagnostics.on_change_ms, Some(250));
        assert_eq!(config.diagnostics.include_cleaner, Some(true));
        assert_eq!(config.hover.enable, Some(false));
        assert_eq!(
            config.code_lens.enable,
            Some(false),
            "`[code_lens] enable = false` is a section this server reads"
        );
    }

    /// **[code_lens]** — absent means on, and a misspelled key is reported rather than silently enabled.
    #[test]
    fn a_code_lens_is_on_until_a_project_turns_it_off() {
        let on = parse("[workspace]\nexclude = []\n");
        assert_eq!(
            on.config.code_lens.enable, None,
            "a project that says nothing gets the lens: absent is not a value"
        );

        let off = parse("[code_lens]\nenable = false\n");
        assert!(off.problems.is_empty(), "{:?}", problems(&off));
        assert_eq!(off.config.code_lens.enable, Some(false));

        // A typo inside the section is a *problem*, not a silently different answer — the same rule every section has.
        let misspelled = parse("[code_lens]\nenable_lens = false\n");
        assert_eq!(
            misspelled.config.code_lens.enable, None,
            "an unknown key does not turn the lens off"
        );
        assert_eq!(misspelled.problems.len(), 1, "{:?}", problems(&misspelled));
    }

    /// **A fallback encoding is a WHATWG label, or it is not configured.** An unknown label is reported and
    /// dropped so a typo cannot turn into a silently wrong decoding; a known label is kept trimmed.
    #[test]
    fn a_workspace_fallback_encoding_must_name_a_known_encoding() {
        let known = parse("[workspace]\nfallback_encoding = \"  GBK  \"\n");
        assert_eq!(
            known.config.workspace.fallback_encoding.as_deref(),
            Some("GBK")
        );
        assert!(known.problems.is_empty(), "{:?}", problems(&known));

        let unknown = parse("[workspace]\nfallback_encoding = \"not-an-encoding\"\n");
        assert_eq!(unknown.config.workspace.fallback_encoding, None);
        assert_eq!(unknown.problems.len(), 1, "{:?}", problems(&unknown));
        assert!(
            unknown.problems[0].message.contains("fallback_encoding"),
            "{:?}",
            problems(&unknown)
        );
        assert_eq!(unknown.problems[0].severity, Severity::Warning);

        let empty = parse("[workspace]\nfallback_encoding = \"\"\n");
        assert_eq!(empty.config.workspace.fallback_encoding, None);
        assert_eq!(empty.problems.len(), 1, "{:?}", problems(&empty));
    }

    #[test]
    fn header_context_is_a_map_of_header_to_source() {
        let report = parse(
            "\
[header_context]
\"include/items.h\" = \"src/items.cpp\"
\"include/api.h\" = \"src/api.cpp\"
",
        );
        assert!(report.problems.is_empty(), "{:?}", report.problems);
        assert_eq!(
            report
                .config
                .header_context
                .get("include/items.h")
                .map(String::as_str),
            Some("src/items.cpp")
        );
        assert_eq!(
            report
                .config
                .header_context
                .get("include/api.h")
                .map(String::as_str),
            Some("src/api.cpp")
        );
    }

    #[test]
    fn auto_is_not_a_compiler() {
        let report = parse("[compile]\ncompiler = \"auto\"\n");

        assert!(report.config.compile.compiler_is_auto());
        assert_eq!(report.config.compile.named_compiler(), None);
    }

    #[test]
    fn an_unknown_section_does_not_take_the_others_with_it() {
        // The typo that would otherwise be the most silent of all: a misspelled section header.
        let report =
            parse("[workspace]\nexclude = [\"build/**\"]\n\n[compilee]\ncompiler = \"clang++\"\n");

        assert_eq!(report.config.workspace.exclude, ["build/**"]);
        assert_eq!(report.config.compile.named_compiler(), None);
        assert_eq!(report.problems.len(), 1);
        assert!(
            report.problems[0].message.contains("[compilee]"),
            "{:?}",
            problems(&report)
        );
        assert_eq!(report.problems[0].severity, Severity::Error);
    }

    #[test]
    fn an_unknown_key_in_a_section_keeps_that_section_at_its_defaults_and_says_which() {
        let report = parse("[workspace]\nexlude = [\"build/**\"]\n");

        assert!(report.config.workspace.exclude.is_empty());
        assert_eq!(report.problems.len(), 1);
        assert_eq!(report.problems[0].severity, Severity::Error);
        assert!(
            report.problems[0].message.contains("exlude"),
            "the problem names the key: {:?}",
            problems(&report)
        );
    }

    #[test]
    fn a_section_of_the_wrong_shape_is_reported() {
        let report = parse("[index]\ncache_dir = 5\n");

        assert_eq!(report.config.index.cache_dir, None);
        assert_eq!(report.problems.len(), 1);
        assert!(report.problems[0].message.contains("[index]"));
    }

    #[test]
    fn a_syntax_error_reports_the_file_and_keeps_nothing() {
        let report = parse("[workspace\nexclude = [\n");

        assert_eq!(report.config, ProjectConfig::default());
        assert_eq!(report.problems.len(), 1);
        assert!(report.problems[0].message.contains("not valid TOML"));
    }

    #[test]
    fn a_cache_directory_that_is_not_a_name_is_replaced_by_the_default() {
        for written in ["../outside", "/tmp/cppls", "a/b"] {
            let report = parse(&format!("[index]\ncache_dir = {written:?}\n"));

            assert_eq!(report.config.index.cache_dir, None, "{written}");
            assert_eq!(report.problems.len(), 1, "{written}");
            assert_eq!(report.problems[0].severity, Severity::Warning);
        }
    }

    #[test]
    fn a_pattern_that_is_not_a_pattern_is_dropped_from_the_list() {
        let report = parse("[workspace]\nexclude = [\"**/build/**\", \"**/[unclosed\"]\n");

        assert_eq!(report.config.workspace.exclude, ["**/build/**"]);
        assert_eq!(report.problems.len(), 1);
        assert_eq!(report.problems[0].severity, Severity::Warning);
        assert!(report.problems[0].message.contains("unclosed"));
    }

    #[test]
    fn an_include_a_project_names_is_relative_to_the_root_and_the_nearest_rule_wins() {
        let report = parse(
            r#"
            [compile.include]
            "*" = ["include"]
            "src/legacy" = ["include/legacy", "generated"]
            "#,
        );
        let root = Path::new("/p");

        let legacy = report
            .config
            .compile
            .includes_for(root, Path::new("/p/src/legacy/old.cpp"));
        assert_eq!(
            legacy,
            [
                PathBuf::from("/p/include/legacy"),
                PathBuf::from("/p/generated"),
                PathBuf::from("/p/include"),
            ],
            "the specific directory first, then the project-wide one"
        );

        let elsewhere = report
            .config
            .compile
            .includes_for(root, Path::new("/p/src/new/modern.cpp"));
        assert_eq!(elsewhere, [PathBuf::from("/p/include")]);
    }

    #[test]
    fn a_file_that_is_not_there_is_not_a_problem() {
        let files = MemoryFiles::new();
        let report = load_config(&files, Path::new("/p"), None);

        assert!(!report.found());
        assert!(report.problems.is_empty());
    }

    #[test]
    fn a_file_the_caller_named_must_exist() {
        // `--config x` is an instruction, not a convention: a missing one is worth saying out loud.
        let files = MemoryFiles::new();
        let report = load_config(&files, Path::new("/p"), Some(Path::new("/p/other.toml")));

        assert!(!report.found());
        assert_eq!(report.problems.len(), 1);
        assert!(report.problems[0].message.contains("other.toml"));
    }

    #[test]
    fn a_configuration_is_read_from_a_provider() {
        let files = MemoryFiles::new()
            .with_file("/p/.cppls.toml", "[workspace]\nexclude = [\"build/**\"]\n");
        let report = load_config(&files, Path::new("/p"), None);

        assert_eq!(report.path.as_deref(), Some(Path::new("/p/.cppls.toml")));
        assert_eq!(report.config.workspace.exclude, ["build/**"]);
    }
}

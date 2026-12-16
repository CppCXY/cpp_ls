//! Finding the file an `#include` names.
//!
//! # The rules, and why each one exists
//!
//! * **`#include "x.h"` searches the including file's own directory first.** That is the whole difference
//!   between the two spellings, and it is what lets a header include its own neighbours without the build
//!   system listing every directory.
//! * **`#include <x.h>` does not.** A system header that accidentally picks up a project file of the same
//!   name is a bug that is very hard to see; the standard forbids the search precisely so that it cannot
//!   happen.
//! * **User paths (`-I`) before system paths (`-isystem`).** A project overriding a system header with its
//!   own copy of the same name is a real technique, and it only works if the order is respected.
//! * **`#include_next` continues from where the current file was found**, not from the start. It exists so
//!   that a wrapper header can forward to the header it shadows, and searching from the start would find
//!   the wrapper again.
//!
//! # What a failure is
//!
//! Not an error. An unresolved include is the normal state of a file being written, of a project without a
//! compile database, and of a codebase whose dependencies are not checked out. The analysis continues
//! without the included declarations, which is worse than having them and much better than refusing to
//! analyse the file at all. [`Unresolved`] carries what was searched so that a "cannot find header" message
//! can say where it looked.

use std::path::{Path, PathBuf};

use crate::{
    config::CompilerConfig,
    directive::{Include, IncludeForm},
    paths::{FileId, FileProvider, PathInterner, join_normalized, normalize_path},
};

/// A resolved include.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub file: FileId,
    /// The path as it was found: the candidate that existed.
    pub path: PathBuf,
    /// Which directory it was found in — the entry of the search list that matched.
    ///
    /// Needed for `#include_next`, and worth keeping for a consumer that wants to distinguish a project
    /// header from a system one without re-running the search.
    pub found_in: FoundIn,
}

/// Where in the search order a file was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FoundIn {
    /// The including file's own directory.
    LocalDirectory,
    /// Index into [`CompilerConfig::include_paths`].
    SearchPath(usize),
}

/// An include that could not be resolved, and what was tried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    /// The name as written, with its delimiters removed.
    pub name: Box<str>,
    /// Every candidate path that was tried, in order.
    ///
    /// Kept because "cannot find vector" is not actionable and "looked in these four directories" is.
    pub searched: Vec<PathBuf>,
}

/// The outcome of resolving an include.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Resolved(Resolved),
    Unresolved(Unresolved),
}

impl Resolution {
    pub fn resolved(&self) -> Option<&Resolved> {
        match self {
            Resolution::Resolved(resolved) => Some(resolved),
            Resolution::Unresolved(_) => None,
        }
    }

    pub fn is_resolved(&self) -> bool {
        matches!(self, Resolution::Resolved(_))
    }
}

/// **The `include` directories above a file, nearest first** — the `-I` a compilation database would have named, for
/// a checkout that has none.
///
/// Climbs from `directory` to its ancestors and takes every one that has an `include` child. A file at
/// `CodeFormatServer/src/main.cpp` gets `CodeFormatServer/include`; a file at
/// `CodeFormatCore/src/Format/Analyzer/SpaceAnalyzer.cpp` gets `CodeFormatCore/include`.
///
/// **It does not stop at the first ancestor without one**, and the first attempt at this did — which found nothing
/// at all for this project, because the file is in `src/` and `src/include` does not exist while the answer is one
/// level up. There is no level at which the climb is "done", so the bound is what ends it.
///
/// Bounded, because the climb's length is a fact about where a checkout sits on disk — `E:\a\b\c\…` has no natural
/// end — and a session may not spend an unbounded number of probes deciding what to look at.
///
/// The **provider** is asked, not `std::fs`, so that a session over a virtual filesystem — `MemoryFiles` in every
/// test — behaves the same way, and so that a provider that caches its answers caches these too.
fn include_roots_above<F: FileProvider>(
    directory: &Path,
    name: &Path,
    case_insensitive: bool,
    files: &F,
) -> Vec<PathBuf> {
    /// How far up to look. Six covers `repo/<target>/src/<module>/<sub>`, which is as deep as this layout goes in
    /// practice, and it is small enough that a checkout at the root of a drive cannot collect unrelated trees.
    const LEVELS: usize = 6;

    let mut roots = Vec::new();
    let mut at = Some(directory);
    for _ in 0..LEVELS {
        let Some(current) = at else { break };
        let candidate = current.join("include");
        // **Ask about the *file*, not the directory.** `exists` is a question about the provider's files, and a
        // directory is not one of them: measured on a project laid out `include/` + `src/`, the climb found
        // `<root>/include` and answered "no such file", because what it asked about was the directory itself. The
        // question that matters is whether the include would be *found* there, so that is the one asked.
        let probe = join_normalized(&candidate, name, case_insensitive);
        if files.exists(&probe) {
            roots.push(candidate);
        }
        at = current.parent();
    }
    roots
}

/// Resolves includes against a provider and a configuration.
///
/// Holds a `&mut PathInterner` because resolving is the moment a file's identity is decided: the id has to
/// be minted by whoever keeps the table, and there is no useful resolution that does not produce one.
pub struct IncludeResolver<'a, F: FileProvider> {
    files: &'a F,
    config: &'a CompilerConfig,
}

impl<'a, F: FileProvider> IncludeResolver<'a, F> {
    pub fn new(files: &'a F, config: &'a CompilerConfig) -> Self {
        IncludeResolver { files, config }
    }

    /// The provider this resolver reads through.
    ///
    /// Exposed for the one caller that has to resolve something an include search cannot: a **module partition**,
    /// whose file is found by the module naming convention rather than by a search path. It needs the same provider
    /// and the same configuration, and taking them from here is what keeps one resolver per file rather than two.
    pub fn files(&self) -> &'a F {
        self.files
    }

    /// The compilation this resolver resolves against.
    pub fn config(&self) -> &'a CompilerConfig {
        self.config
    }

    /// Resolve an include written in the file at `including`.
    ///
    /// `including` is the *directory* of the file doing the including, which the caller has because only it
    /// knows how that file was itself found.
    pub fn resolve(
        &self,
        include: &Include,
        including: &Path,
        origin: Option<&FoundIn>,
        interner: &mut PathInterner,
    ) -> Resolution {
        let name = Path::new(&*include.target);
        let mut searched = Vec::new();

        // A macro target (`#include HEADER`) cannot be resolved here: its value comes from expansion, and
        // guessing is not available. Reported as unresolved with nothing searched, which is the honest
        // description — no directory could have helped.
        if include.form == IncludeForm::Macro {
            return Resolution::Unresolved(Unresolved {
                name: include.target.clone(),
                searched,
            });
        }

        // A target that is absolute skips the search entirely. Rare and legal.
        if name.is_absolute() {
            if let Some(path) = self.existing(name) {
                return Resolution::Resolved(self.resolved(
                    path,
                    FoundIn::LocalDirectory,
                    interner,
                ));
            }
            searched.push(name.to_path_buf());
            return Resolution::Unresolved(Unresolved {
                name: include.target.clone(),
                searched,
            });
        }

        // `#include_next` starts *after* the place the current file was found, so that a wrapper header
        // forwards to the header it shadows instead of finding itself.
        let mut candidates: Vec<(PathBuf, FoundIn)> = Vec::new();
        let skip_through = if include.is_next {
            origin.map(|origin| match origin {
                FoundIn::LocalDirectory => 0usize,
                FoundIn::SearchPath(index) => index + 1,
            })
        } else {
            None
        };

        if include.form == IncludeForm::Quote && skip_through.is_none() {
            candidates.push((
                join_normalized(including, name, self.case_insensitive()),
                FoundIn::LocalDirectory,
            ));
        }

        // **The `include` directories between this file and the top of its tree.**
        //
        // A compilation database names them (`-I CodeFormatServer/include`) and this project has none, which is the
        // ordinary state of a checkout nobody has configured: measured on `E:\EmmyLuaCodeStyle`, a real CMake project
        // laid out as `src/` + `include/` per target, **the closure of its `main.cpp` was 14 files instead of the
        // whole program** — `#include "Session/StandardIOSession.h"` was searched for beside `main.cpp` and in
        // MSVC's own directories, and the file is at `CodeFormatServer/include/Session/StandardIOSession.h`.
        //
        // `-I` is what the compile command would have said, and the layout that produces it is a convention rather
        // than a guess: `include/` beside `src/` is what CMake projects have, and the climb stops at the first
        // ancestor without one. A **quoted** include only, deliberately — an inferred directory must not be able to
        // shadow `<vector>`, and an angle include in this project is a system header.
        //
        // A search that finds something is a file that exists at the spelling asked for, and the summary records
        // which path won, so a wrong hit is a wrong file rather than a wrong answer about a right one — the same
        // standing every `-I` has.
        // A **quoted** include only, deliberately — an inferred directory must not be able to shadow `<vector>`, and
        // an angle include in this project is a system header. The loop below used to run for every form, which made
        // the rule in this comment false: a checkout with `include/vector` resolved `<vector>` to its own file, and
        // the inferred root was searched **before** the compile command's `-I` paths. `docs/worklog.md`
        // P1-9.
        if include.form == IncludeForm::Quote && skip_through.is_none() {
            for root in include_roots_above(including, name, self.case_insensitive(), self.files) {
                candidates.push((
                    join_normalized(&root, name, self.case_insensitive()),
                    FoundIn::LocalDirectory,
                ));
            }
        }

        for (index, include_path) in self.config.include_paths.iter().enumerate() {
            if skip_through.is_some_and(|skip| index < skip) {
                continue;
            }
            // The directory is resolved against the working directory, because a relative `-I` is relative
            // to where the compiler ran and not to any file.
            let directory = self
                .config
                .resolve_against_working_directory(&include_path.directory);
            candidates.push((
                join_normalized(&directory, name, self.case_insensitive()),
                FoundIn::SearchPath(index),
            ));
        }

        for (candidate, found_in) in candidates {
            if let Some(path) = self.existing(&candidate) {
                return Resolution::Resolved(self.resolved(path, found_in, interner));
            }
            searched.push(candidate);
        }

        // **The guess, and only after every exact candidate has failed.**
        //
        // There is no `-I` that could have found the file — a Visual Studio solution cannot export a database, and a
        // checkout nobody has configured has none — so the last thing to try is the tail of what was written against
        // the files that are under the project root. It cannot shadow a real include directory, because reaching here
        // means every one of them was already tried and answered `None`.
        //
        // Refused outright for a bare file name (`vector`, `stdio.h`): a name spelled without a directory is spelled
        // that way *because* the search path is meant to find it, and matching it against whatever same-named file is
        // under the root is the confident wrong answer this fallback must not produce. See [`fuzzy`].
        if self.config.fuzzy_includes
            && let Some(root) = &self.config.root
            && let Some(index) = fuzzy::index_for(root)
        {
            // **A quoted include with no directory is the one bare spelling that may be answered.** The compiler
            // searches the including file's own directory for it before any `-I`, and a project with no compile
            // database has no `-I` list — so `#include "LanguageServer.h"` one directory up is unresolvable, and a
            // whole class goes with it. The answer is taken only when the name is **unique** under the root, which is
            // the difference between this and the guess the refusal below is about.
            //
            // An angled include keeps the refusal: `<vector>` is spelled that way because the search path is meant
            // to find it, and a project file named `vector` is not the standard library.
            let bare_and_quoted = include.form == IncludeForm::Quote
                && !include.target.contains('/')
                && !include.target.contains('\\');
            let chosen = if bare_and_quoted {
                index.the_only_file_named(&include.target)
            } else {
                index.matching(&include.target).first().cloned()
            };
            if let Some(chosen) = chosen {
                // Recorded under `LocalDirectory` because that is what it is in effect: the answer came from where
                // the file is, not from a directory anything named. A consumer that shows `searched` shows every
                // exact place that failed, and the resolved path is the answer, so nothing is hidden by this.
                return Resolution::Resolved(self.resolved(
                    chosen,
                    FoundIn::LocalDirectory,
                    interner,
                ));
            }
        }

        Resolution::Unresolved(Unresolved {
            name: include.target.clone(),
            searched,
        })
    }

    /// **The search step that most likely found `file`** — what an `#include_next` written inside it must resume
    /// after.
    ///
    /// The walk records [`Resolved::found_in`] for every include it follows, but a summary stores only the
    /// resolved path. When that summary is read later — or re-validated by the analysis layer — the route is
    /// gone, and with it the one fact `#include_next` depends on. A file lying under an include directory is
    /// attributed to that directory;
    /// anything else is treated as having been found in its including file's directory, which is the other way
    /// a file reaches a compilation.
    ///
    /// This is an attribution, not a re-run of the search: a file under two include directories reached both as
    /// `<sub/x.h>` from the first and as `<x.h>` from the second cannot be told apart from its path alone. The
    /// common case — a compiler's own header under exactly one include directory — is exact.
    pub fn origin_of(&self, file: &Path) -> FoundIn {
        let normalized_file = normalize_path(file, self.case_insensitive());
        for (index, include_path) in self.config.include_paths.iter().enumerate() {
            let directory = self
                .config
                .resolve_against_working_directory(&include_path.directory);
            let normalized_directory = normalize_path(&directory, self.case_insensitive());
            let prefix = if normalized_directory.ends_with('/') {
                normalized_directory.clone()
            } else {
                format!("{normalized_directory}/")
            };
            if normalized_file == normalized_directory || normalized_file.starts_with(&prefix) {
                return FoundIn::SearchPath(index);
            }
        }
        FoundIn::LocalDirectory
    }

    /// The file at this path, as it should be stored, if it is there.
    ///
    /// Returns the *normalized* path so that the id's stored spelling is the same one comparison uses: a
    /// consumer displaying a file's name should not be shown `inc/../inc/a.h`.
    fn existing(&self, candidate: &Path) -> Option<PathBuf> {
        if self.files.exists(candidate) {
            return Some(candidate.to_path_buf());
        }

        // A case-insensitive filesystem was asked for a path with the wrong case. Probing every case
        // combination is not possible, so the practical fallback is to try the other common spelling of the
        // whole path — which is what happens when a project is checked out on Linux and analysed on
        // Windows, the case this exists for.
        if self.case_insensitive() {
            let lowered = normalize_path(candidate, true);
            let lowered = Path::new(&lowered);
            if self.files.exists(lowered) {
                return Some(lowered.to_path_buf());
            }
        }

        None
    }

    fn resolved(&self, path: PathBuf, found_in: FoundIn, interner: &mut PathInterner) -> Resolved {
        let file = interner.intern(&path);
        Resolved {
            file,
            path,
            found_in,
        }
    }

    fn case_insensitive(&self) -> bool {
        self.files.is_case_insensitive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::IncludePath, paths::MemoryFiles};

    /// A project tree: a local header, and two search directories holding the same name.
    fn project() -> MemoryFiles {
        MemoryFiles::new()
            .with_case_insensitive(false)
            .with_file("src/main.cpp", "")
            .with_file("src/local.h", "local")
            .with_file("user/vector", "user's vector")
            .with_file("system/vector", "system's vector")
            .with_file("system/stdio.h", "stdio")
    }

    fn config() -> CompilerConfig {
        CompilerConfig::new()
            .with_include_path("user")
            .with_system_include_path("system")
    }

    fn resolve(
        name: &str,
        form: IncludeForm,
        including: &str,
        case_insensitive: bool,
    ) -> Resolution {
        let files = project().with_case_insensitive(case_insensitive);
        let config = config();
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(case_insensitive);

        let include = Include {
            form,
            target: name.into(),
            is_next: false,
        };

        // `including` is given as a path so the test reads like the file it is describing.
        let mut resolution = resolver.resolve(&include, Path::new(including), None, &mut interner);

        // The config is a local; the resolver borrows it, so the resolution is detached before returning.
        if let Resolution::Resolved(resolved) = &mut resolution {
            resolved.path = PathBuf::from(normalize_path(&resolved.path, case_insensitive));
        }

        resolution
    }

    /// **The fuzzy fallback, which reads the disk rather than the provider.**
    ///
    /// See [`crate::include::fuzzy`]: a match is a statement about what is *there*, so the root has to be a real
    /// directory. Each test gets its own, and the process-wide index cache is cleared first because a name reused
    /// across tests would otherwise be answered from another test's tree.
    mod fuzzy_fallback {
        use crate::config;
        use crate::include::fuzzy;
        use crate::{CompilerConfig, DiskFiles, IncludeResolver};

        use super::{Include, IncludeForm, PathInterner, Resolution};

        /// A root on disk with `files` in it, and a config that points at it.
        fn project(name: &str, files: &[&str]) -> (std::path::PathBuf, CompilerConfig) {
            let root = std::env::temp_dir().join("cppls-include-fuzzy").join(name);
            let _ = std::fs::remove_dir_all(&root);
            for file in files {
                let path = root.join(file);
                std::fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
                std::fs::write(&path, "// a header\n").expect("a file");
            }
            fuzzy::forget_everything();

            let config = CompilerConfig {
                root: Some(root.clone()),
                fuzzy_includes: true,
                ..CompilerConfig::new()
            };
            (root, config)
        }

        fn resolve(name: &str, config: &CompilerConfig) -> Option<std::path::PathBuf> {
            resolve_as(name, IncludeForm::Quote, config)
        }

        fn resolve_as(
            name: &str,
            form: IncludeForm,
            config: &CompilerConfig,
        ) -> Option<std::path::PathBuf> {
            let resolver = IncludeResolver::new(&DiskFiles, config);
            let mut interner = PathInterner::new(false);
            let include = Include {
                form,
                target: name.into(),
                is_next: false,
            };
            match resolver.resolve(
                &include,
                std::path::Path::new("/nowhere"),
                None,
                &mut interner,
            ) {
                Resolution::Resolved(resolved) => Some(resolved.path),
                Resolution::Unresolved(_) => None,
            }
        }

        #[test]
        fn a_header_nothing_could_place_is_found_by_its_tail() {
            // **The case this exists for.** No `-I` names `CodeFormatServer/include`, so
            // `#include "Session/StandardIOSession.h"` was searched for beside the including file and in the
            // compiler's own directories — and the closure of a real project's `main.cpp` was 14 files instead of
            // the whole program.
            let (root, config) = project(
                "tail",
                &["CodeFormatServer/include/Session/StandardIOSession.h"],
            );

            let found = resolve("Session/StandardIOSession.h", &config).expect("found by its tail");
            assert_eq!(
                found,
                root.join("CodeFormatServer/include/Session/StandardIOSession.h")
            );
        }

        #[test]
        fn an_exact_include_directory_is_never_shadowed() {
            // **The rule that makes the fallback safe.** A file that a search path *can* place must be placed by it:
            // reaching the fallback means every exact candidate was tried and answered `None`, so a guess can never
            // take a resolution away from a directory the project named.
            let (root, mut config) =
                project("shadow", &["named/Widget.h", "elsewhere/named/Widget.h"]);
            config
                .include_paths
                .push(config::IncludePath::user(root.join("named")));

            let found = resolve("Widget.h", &config).expect("the search path found it");

            // **The same file, not the same spelling.** A resolution comes back in the resolver's own normalised
            // form — separators unified and, where the filesystem is case-insensitive, case folded — and comparing
            // that to `root.join(..)` compares how two spellings are written rather than which file they name. The
            // test that did so passed on nothing: it failed the moment the spelling changed for a reason that had
            // nothing to do with the rule under test.
            assert!(
                found.to_string_lossy().to_lowercase().replace('\\', "/")
                    == root
                        .join("named/Widget.h")
                        .to_string_lossy()
                        .to_lowercase()
                        .replace('\\', "/"),
                "the search path placed it: {found:?}"
            );

            // …and the same tree with the flag **off** resolves the tail-only spelling to nothing, which is what
            // every project without a database got before this existed.
            let strict = CompilerConfig {
                include_paths: config.include_paths.clone(),
                ..CompilerConfig::new()
            };
            assert_eq!(resolve("Session/Absent.h", &strict), None);
        }

        #[test]
        fn a_bare_angled_name_is_left_to_the_search_path() {
            // `#include <vector>` spelled without a directory is spelled that way *because* the search path is meant
            // to find it, so a miss means the path is wrong rather than that the file is elsewhere. Matching it
            // against whatever same-named file is under the root is the confident wrong answer this refuses — and
            // `c/stdio.h` is the file that makes the point: it is the **only** file named `stdio.h` under this root,
            // and the angled spelling still does not take it.
            let (_, config) = project("bare", &["a/vector", "b/vector", "c/stdio.h"]);

            assert_eq!(
                resolve_as("vector", IncludeForm::Angle, &config),
                None,
                "two files of that name are an ambiguity"
            );
            assert_eq!(
                resolve_as("stdio.h", IncludeForm::Angle, &config),
                None,
                "and even a unique one is not the standard library"
            );
        }

        /// **A quoted include with no directory, answered when the name is unique under the root.**
        ///
        /// The compiler searches the including file's own directory first and the `-I` list after it — and a project
        /// with no compile database has neither for `#include "LanguageServer.h"`, which sits one directory up from
        /// the `.cpp` that writes it. Measured on `EmmyLuaCodeStyle`: unresolved, and `LanguageServer` answered **0**
        /// members from every `.cpp` (`docs/worklog.md`). A quoted include is the project's own by
        /// convention, so one file of that name is that file.
        #[test]
        fn a_bare_quoted_include_finds_the_only_file_of_that_name() {
            let (root, config) = project(
                "bare-quoted",
                &[
                    "CodeFormatServer/src/LanguageServer.h",
                    "CodeFormatServer/src/LSP/LSPHandle.cpp",
                ],
            );

            assert_eq!(
                resolve("LanguageServer.h", &config),
                Some(root.join("CodeFormatServer/src/LanguageServer.h"))
            );
        }

        /// **Two files of that name are an ambiguity, and no answer is the honest one** — the same rule the tail
        /// matcher applies, and the reason this fallback is not simply "the first file called `config.h`".
        #[test]
        fn a_bare_quoted_include_with_two_files_of_that_name_is_unresolved() {
            let (_, config) = project(
                "bare-quoted-ambiguous",
                &["a/LanguageServer.h", "b/LanguageServer.h"],
            );

            assert_eq!(resolve("LanguageServer.h", &config), None);
        }

        #[test]
        fn the_flag_off_means_no_fallback_at_all() {
            // **The default, stated as a test.** A project that has stated how it is built must not have a guess
            // run underneath it, and a project that has said nothing gets the guess only when it asks for one.
            let (_root, config) = project("off", &["include/Session/IOSession.h"]);
            let strict = CompilerConfig {
                root: config.root.clone(),
                fuzzy_includes: false,
                ..CompilerConfig::new()
            };

            assert_eq!(resolve("Session/IOSession.h", &strict), None);
            assert!(resolve("Session/IOSession.h", &config).is_some());
        }
    }

    #[test]
    fn a_quoted_include_prefers_the_files_own_directory() {
        let resolution = resolve("local.h", IncludeForm::Quote, "src", false);

        assert_eq!(
            resolution.resolved().map(|it| it.path.as_path()),
            Some(Path::new("src/local.h"))
        );
        assert_eq!(
            resolution.resolved().map(|it| &it.found_in),
            Some(&FoundIn::LocalDirectory)
        );
    }

    #[test]
    fn a_quoted_include_falls_back_to_the_search_paths() {
        let resolution = resolve("stdio.h", IncludeForm::Quote, "src", false);

        assert_eq!(
            resolution.resolved().map(|it| it.path.as_path()),
            Some(Path::new("system/stdio.h"))
        );
        assert_eq!(
            resolution.resolved().map(|it| &it.found_in),
            Some(&FoundIn::SearchPath(1))
        );
    }

    /// **The one thing the two spellings disagree about.** An angled include must not find a file next to
    /// the including file: a system header picking up a project file of the same name is a bug the standard
    /// exists to prevent.
    #[test]
    fn an_angled_include_does_not_search_the_files_own_directory() {
        let resolution = resolve("local.h", IncludeForm::Angle, "src", false);

        assert!(
            !resolution.is_resolved(),
            "`src/local.h` exists but must not be found: {resolution:?}"
        );
        assert_eq!(
            resolution,
            Resolution::Unresolved(Unresolved {
                name: "local.h".into(),
                searched: vec![
                    PathBuf::from("user/local.h"),
                    PathBuf::from("system/local.h")
                ],
            })
        );
    }

    /// A project directory shadows a system one, which is why the order of the two lists matters.
    #[test]
    fn a_user_path_shadows_a_system_path() {
        let resolution = resolve("vector", IncludeForm::Angle, "src", false);

        assert_eq!(
            resolution.resolved().map(|it| it.path.as_path()),
            Some(Path::new("user/vector"))
        );
        assert_eq!(
            resolution.resolved().map(|it| &it.found_in),
            Some(&FoundIn::SearchPath(0))
        );
    }

    /// A failure reports where it looked, because "cannot find vector" is not actionable.
    #[test]
    fn an_unresolved_include_lists_what_was_searched() {
        let resolution = resolve("missing.h", IncludeForm::Quote, "src", false);

        match resolution {
            Resolution::Unresolved(unresolved) => {
                assert_eq!(&*unresolved.name, "missing.h");
                assert_eq!(
                    unresolved.searched,
                    vec![
                        PathBuf::from("src/missing.h"),
                        PathBuf::from("user/missing.h"),
                        PathBuf::from("system/missing.h"),
                    ]
                );
            }
            Resolution::Resolved(resolved) => panic!("expected a failure, got {resolved:?}"),
        }
    }

    /// **An inferred `include/` root serves quoted includes only, never `<…>`.**
    ///
    /// The root is a guess — `include/` beside `src/` is the CMake convention, and the closure of a project nobody
    /// has configured is otherwise a small fraction of itself — and a guess must not shadow a system header. The loop
    /// this tests ran for both forms, so a checkout with `include/vector` resolved `<vector>` to its own file (and
    /// searched that root before the compile command's `-I` paths); `docs/worklog.md` P1-9.
    #[test]
    fn an_inferred_include_root_does_not_shadow_an_angle_include() {
        let files = MemoryFiles::new()
            .with_file(
                "include/vector",
                "the project's own, and not the standard library's",
            )
            .with_file("user/vector", "what the compile command's -I names")
            .with_file("src/main.cpp", "#include <vector>\n");
        let config = config();
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        let angle = Include {
            form: IncludeForm::Angle,
            target: "vector".into(),
            is_next: false,
        };
        // **The search path wins, not the guess.** With the inferred root in the candidate list this resolves to
        // include/vector instead - the guess was searched *before* the -I directories.
        let resolution = resolver.resolve(&angle, Path::new("src"), None, &mut interner);
        assert_eq!(
            resolution
                .resolved()
                .map(|it| normalize_path(&it.path, false)),
            Some("user/vector".to_string()),
            "an angle include is answered by the search path, never by an inferred root: {resolution:?}"
        );

        // The same spelling as a quoted include is exactly what the inference is for.
        let quoted = Include {
            form: IncludeForm::Quote,
            target: "vector".into(),
            is_next: false,
        };
        let mut interner = PathInterner::new(false);
        let resolution = resolver.resolve(&quoted, Path::new("src"), None, &mut interner);
        assert_eq!(
            resolution
                .resolved()
                .map(|it| normalize_path(&it.path, false)),
            Some("include/vector".to_string()),
            "a quoted include still climbs to the inferred root"
        );
    }

    /// A macro target cannot be resolved here — its value comes from expansion — and saying so is better
    /// than searching for a file named `BOOST_VERSION_HEADER`.
    #[test]
    fn a_macro_include_is_unresolved_and_searches_nothing() {
        let resolution = resolve("BOOST_HEADER", IncludeForm::Macro, "src", false);

        assert_eq!(
            resolution,
            Resolution::Unresolved(Unresolved {
                name: "BOOST_HEADER".into(),
                searched: Vec::new(),
            })
        );
    }

    /// `#include_next` continues after the directory the current file was found in, so a wrapper header
    /// forwards to the header it shadows instead of finding itself.
    #[test]
    fn include_next_continues_past_the_current_file() {
        // A wrapper in the user path that wants the system header of the same name.
        let files = MemoryFiles::new()
            .with_file("user/vector", "the wrapper")
            .with_file("system/vector", "the real one");
        let config = config();
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        let include = Include {
            form: IncludeForm::Angle,
            target: "vector".into(),
            is_next: true,
        };

        // Found in the user path, so the search resumes at the *next* path.
        let resolution = resolver.resolve(
            &include,
            Path::new("src"),
            Some(&FoundIn::SearchPath(0)),
            &mut interner,
        );

        assert_eq!(
            resolution
                .resolved()
                .map(|it| normalize_path(&it.path, false)),
            Some("system/vector".to_string())
        );
    }

    /// Without `#include_next`, the same file resolves to the wrapper — which is the difference the
    /// directive makes and the reason it exists.
    #[test]
    fn an_ordinary_include_finds_the_wrapper() {
        let files = MemoryFiles::new()
            .with_file("user/vector", "the wrapper")
            .with_file("system/vector", "the real one");
        let config = config();
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        let include = Include {
            form: IncludeForm::Angle,
            target: "vector".into(),
            is_next: false,
        };

        let resolution = resolver.resolve(
            &include,
            Path::new("src"),
            Some(&FoundIn::SearchPath(0)),
            &mut interner,
        );

        assert_eq!(
            resolution
                .resolved()
                .map(|it| normalize_path(&it.path, false)),
            Some("user/vector".to_string())
        );
    }

    /// Two includes of one file produce one id, so the graph has one node for it however it was reached.
    #[test]
    fn two_routes_to_one_file_produce_one_id() {
        let files = project();
        let config = config();
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        let quoted = Include {
            form: IncludeForm::Quote,
            target: "stdio.h".into(),
            is_next: false,
        };
        let angled = Include {
            form: IncludeForm::Angle,
            target: "stdio.h".into(),
            is_next: false,
        };

        let first = resolver.resolve(&quoted, Path::new("src"), None, &mut interner);
        let second = resolver.resolve(&angled, Path::new("src"), None, &mut interner);

        assert_eq!(
            first.resolved().map(|it| it.file),
            second.resolved().map(|it| it.file)
        );
        assert_eq!(interner.len(), 1);
    }

    /// A relative `-I` is relative to where the compiler ran, not to any file.
    #[test]
    fn a_relative_search_path_resolves_against_the_working_directory() {
        let files = MemoryFiles::new().with_file("build/inc/a.h", "found");
        let config = CompilerConfig::new()
            .with_include_path("inc")
            .with_working_directory("build");
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        let include = Include {
            form: IncludeForm::Angle,
            target: "a.h".into(),
            is_next: false,
        };

        let resolution = resolver.resolve(&include, Path::new("src"), None, &mut interner);

        assert_eq!(
            resolution
                .resolved()
                .map(|it| normalize_path(&it.path, false)),
            Some("build/inc/a.h".to_string())
        );
    }

    /// An absolute target is used as written rather than searched for.
    ///
    /// Asserted through the *searched* list, because "absolute" and the spelling of a root are
    /// platform-specific — `/opt/inc/a.h` is not a rooted path on Windows — so a test that finds a file by
    /// absolute path is a test of the platform. What distinguishes the two cases is the list: an absolute
    /// target is tried exactly as written, so a failure names one path, while a relative one is tried
    /// against every search directory in turn.
    #[test]
    fn an_absolute_target_is_tried_only_as_written() {
        let files = project();
        let config = config();
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        // Built from the real root so the test is about absoluteness and not about separators.
        let absolute = std::env::temp_dir().join("definitely-not-here-a1b2c3.h");
        let name: Box<str> = absolute.to_string_lossy().into_owned().into();
        let include = Include {
            form: IncludeForm::Angle,
            target: name.clone(),
            is_next: false,
        };

        let resolution = resolver.resolve(&include, Path::new("src"), None, &mut interner);

        assert_eq!(
            resolution,
            Resolution::Unresolved(Unresolved {
                name,
                searched: vec![absolute],
            }),
            "the target was tried as written and nothing else was"
        );
    }

    /// A relative target *is* searched for, which is the other half of the property above.
    #[test]
    fn a_relative_target_is_searched_for() {
        let resolution = resolve("nope.h", IncludeForm::Angle, "src", false);

        match resolution {
            Resolution::Unresolved(unresolved) => assert_eq!(
                unresolved.searched,
                vec![PathBuf::from("user/nope.h"), PathBuf::from("system/nope.h")],
                "every search directory was tried"
            ),
            Resolution::Resolved(resolved) => panic!("expected a failure, got {resolved:?}"),
        }
    }

    /// A configuration with no search paths still resolves a quoted include next to the file, which is
    /// what makes a project without a compile database partly usable rather than useless.
    #[test]
    fn an_empty_configuration_still_finds_neighbours() {
        let files = MemoryFiles::new().with_file("src/a.h", "found");
        let config = CompilerConfig::new();
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        let include = Include {
            form: IncludeForm::Quote,
            target: "a.h".into(),
            is_next: false,
        };

        let resolution = resolver.resolve(&include, Path::new("src"), None, &mut interner);
        assert!(resolution.is_resolved(), "{resolution:?}");
    }

    #[test]
    fn an_include_path_with_a_trailing_separator_still_matches() {
        let files = MemoryFiles::new().with_file("user/a.h", "found");
        let config = CompilerConfig {
            include_paths: vec![IncludePath::user("user/")],
            ..CompilerConfig::default()
        };
        let resolver = IncludeResolver::new(&files, &config);
        let mut interner = PathInterner::new(false);

        let include = Include {
            form: IncludeForm::Angle,
            target: "a.h".into(),
            is_next: false,
        };

        let resolution = resolver.resolve(&include, Path::new("src"), None, &mut interner);
        assert!(resolution.is_resolved(), "{resolution:?}");
    }
}

// Where files come from, and who includes whom: compiler settings (`config`), the resolver (this module), the graph
// those resolutions form (`graph`), and the one place that asks the toolchain where its own headers are
// (`toolchain`) — which is what makes `#include <vector>` resolve at all, and therefore what makes a project's own
// files cacheable. `msvc` and `system_headers` are the two halves of the answer on a machine where no compiler can
// be asked: Microsoft's layout (measured), and the conventional directories of an operating
// system.
//
// **`paths` is not here any more**: reading a file is the *file* layer's business (`crate::paths`), and this module
// keeps a re-export so that every path written before the move still resolves. The distinction is the one that
// matters for a language server: an include search *asks* for a file, and the file layer is what *holds* one.
pub mod config;
pub mod feature;
pub mod fuzzy;
pub mod graph;
pub mod msvc;
pub mod system_headers;
pub mod toolchain;

pub use crate::paths;

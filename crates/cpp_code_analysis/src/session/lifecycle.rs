//! **The session's own state** — construction, the configuration a file is read with, and the caches' sizes.
//!
//! Moved here from `session/mod.rs` without a change.

use super::*;
use crate::FileSummary;
use crate::MacroDefinitions;
use crate::ParsedDefinitions;
use crate::completion;
use crate::compute::Compute;
use crate::effect;
use crate::index;
use crate::project;
use crate::{ascend_source_extensions, cuda_source_extensions};
use cpp_parser::features;
use cpp_toolchain::FeatureCache;

impl<F: FileProvider + Clone> Session<F> {
    /// A session with the configuration the caller already has: no compile database is read and no compiler is run.
    ///
    /// The path for a caller that knows how the project is built — a test, a build-system integration — and the
    /// only one that works over a provider that is not the disk.
    ///
    /// The project's **own** file is still read, because the two answer different questions and only one of them
    /// was given away here: `config` is what the compiler was told (the caller's, and it wins over `[compile]`),
    /// while `.cppls.toml` also says which files are the project's source and where its cache goes
    /// (`workspace.exclude`, `workspace.source_extensions`, `index.cache_dir`). A session that ignored those
    /// would analyse a different project from the one [`Session::open`] analyses.
    pub fn with_config(
        root: impl Into<PathBuf>,
        files: SessionFiles<F>,
        filter: WatchFilter,
        config: CompilerConfig,
    ) -> Session<F> {
        let root = root.into();
        // The project's own file is read here too, and by the same code: a session the caller configured still
        // analyses *this* project (`workspace.exclude`, `index.cache_dir`), and the build-system half is skipped
        // because the caller has said what the compilation is.
        let config_report = project::load_config(&files, &root, None);
        let filter = apply_project_config(filter, &config_report);

        let discovery = ProjectDiscovery {
            root: root.clone(),
            config: config_report,
            database: None,
            problems: Vec::new(),
        };

        Session::assemble(root, files, filter, config, None, discovery)
    }

    pub(crate) fn assemble(
        root: PathBuf,
        files: SessionFiles<F>,
        filter: WatchFilter,
        config: CompilerConfig,
        toolchain: Option<Toolchain>,
        discovery: ProjectDiscovery,
    ) -> Session<F> {
        let project_config = discovery.config.clone();
        let database = discovery
            .database
            .as_ref()
            .map(|database| &database.commands);
        // **The project's own statement of its standard, when the configuration file has none.**
        //
        // This is where the *seed* comes from: `compilation_environment` below builds the macro table every file's
        // cook starts from, and without a standard that table has no `__cplusplus` and no `_MSVC_LANG` — so MSVC's
        // headers, which put everything inside `#if _HAS_CXX20`, render as their fallback stub. Measured on a
        // `<ranges>` fixture whose only database entry says `/std:c++latest`: the cook of the header produced **12
        // bytes** (`#pragma once`) and zero declarations, and `std::views` did not exist — while the same header
        // cooked with the standard present was **1.8 MB and 22 345 declarations**. A project whose entries disagree
        // answers `None` (see `CompileCommands::a_unanimous_standard`), and the configuration file still wins.
        let mut config = config;
        // **The database belongs to the session's configuration.** Per-file answers are read through
        // `CompilerConfig::for_file`, so a session that kept the database only in `discovery` answered every file
        // with the project-wide defaults: a header's context named the right unit, `file_context` printed that
        // unit's command line from `discovery`, and the macros actually used to cook it came from the default table.
        // The two views disagreed, and the guarded declarations were the visible half.
        if config.database.is_none()
            && let Some(found) = discovery.database.as_ref()
        {
            config.database = Some(Arc::new(found.commands.clone()));
        }
        if config.standard.is_none()
            && let Some(standard) = database.and_then(|commands| commands.a_unanimous_standard())
        {
            config.standard = Some(standard.into());
        }
        let documents = files.overlay.clone();
        // **A CUDA project's scan takes `.cu` and `.cuh`**, and a project that is not CUDA does not: the engine's own
        // list is what a C++ project is made of, and a `.cu` in one is either a vendored file or an accident. With
        // `[compile.cuda]` (or an `nvcc` toolchain) it is the project's own source, and asking every CUDA project to
        // write `workspace.source_extensions = ["cu", "cuh"]` in its configuration file would be asking it to restate
        // what the toolchain already said.
        let mut extra_extensions = project_config.config.workspace.source_extensions.clone();
        if config.cuda() {
            extra_extensions.extend(
                cuda_source_extensions()
                    .iter()
                    .map(|extension| (*extension).to_string()),
            );
        }
        // **And an Ascend C project takes `.cce`/`.asc`**, for the same reason: the family is the project statement
        // that makes those files source rather than a vendored file with an unusual suffix.
        if config.ascend_c() {
            extra_extensions.extend(
                ascend_source_extensions()
                    .iter()
                    .map(|extension| (*extension).to_string()),
            );
        }
        // **A library's headers and module interfaces join the project's file list** by default; a library that sets
        // `headers_only = false` also contributes the source files under its root. See `LibrarySection` for the cost
        // model and why headers-only is the default.
        let from_libraries =
            library_files_to_read(&project_config.config.libraries, &root, &extra_extensions);
        let mut project = project_files(
            &files,
            &filter,
            &root,
            database,
            &extra_extensions,
            project_config
                .config
                .index
                .max_files
                .unwrap_or(MAX_PROJECT_FILES),
        );
        for file in from_libraries {
            if !project.iter().any(|held| held == &file) {
                project.push(file);
            }
        }

        // **What makes the macro environment complete: the compiler answered.**
        //
        // The flag is one claim — *a name none of the witnesses mentions is not defined* — and the witnesses are
        // the compiler's predefined names, the command line's `-D`s, and the file's own `#define`s. The second is
        // what `discovery` reads (`.cppls.toml`, `compile_commands.json`) and what
        // `toolchain::discover_with` asks the compiler with. The **first** is the compiler's own answer and exists
        // nowhere else: `_MSC_VER`, `__cplusplus` and five hundred more are built in, not written down. So the
        // claim is made whenever those macros came back, and the project's build description is a *source of
        // flags* rather than the licence for the claim.
        //
        // What it is not: a promise that every flag of the project's build is known. A build description nobody
        // can read — a `Makefile` with `-DFOO`, which no discovery in this crate parses — is a hole. The ordinary
        // such project has `-I` flags in the same file, and those are *self-reporting*: `Marked::mark_incomplete`
        // takes the claim back the moment an `#include` fails to resolve, and nothing is decided after that.
        //
        // **Measured on the workspace that asked for this** (`C:\work\one_file_project`: one `main.cpp`,
        // 2678 bytes, no build system of any kind). With the claim tied to a compile database — which is what this
        // line said before — MSVC's whole standard library was unreachable: `declarations_in("std")` was **13**,
        // every one of them from a C header that writes `namespace std` literally; `definition("std::string")`,
        // `std::cin`, `std::cout`, `std::basic_string` were all `NotDeclaredHere`; 46 of the file's identifiers had
        // no answer and 26 more were `ConditionalCompilation`; and the cooked reading of `<string>` rendered to
        // **nothing at all** (0 declarations, 0 mapped ranges). The cause is one name: `yvals_core.h` defines
        // `_STL_COMPILER_PREPROCESSOR` under `#if defined(RC_INVOKED) || defined(Q_MOC_RUN) || defined(__midl)`,
        // and MSVC's headers put *everything* inside `#if _STL_COMPILER_PREPROCESSOR` — so with `RC_INVOKED`
        // `Unknown`, nothing in the library is in force. With the claim made on the compiler's answer: **2600**
        // declarations in `std`, the three names above resolved, `<xstring>`'s 129 facts became **1631**, the
        // cooked reading of `<string>` 1000 declarations over 2000 ranges, and the identifiers with no answer fell
        // to **9**: three macro names (`stdout`, `stderr` ×2), one keyword (`static_cast`), one local, one member
        // reached through an object whose type is still unknown (`std::cin.read`), and `std::string::npos` ×3. The
        // cost is the cold read of that closure: 3.5 s → 16.5 s (warm 8.5 s), which is the price of reading four
        // megabytes of headers instead of whitespace.
        let configured = the_compilation_is_known(toolchain.as_ref());
        let mut store = SummaryStore::with_provider(root.clone(), config.clone(), files.clone())
            .with_macros(index::environment::compilation_environment(
                &config,
                toolchain.as_ref(),
                configured,
            ));
        if let Some(is_x86) = toolchain.as_ref().and_then(Toolchain::targets_x86) {
            store.index_mut().set_compiler_builtins(
                config.dialect(),
                Some(if is_x86 { "x86_64" } else { "non-x86" }),
            );
        }

        if let Some(cache_dir) = &project_config.config.index.cache_dir {
            store = store.with_cache_directory(cache_dir);
        }

        // The search path, read once. Before the struct literal rather than inside it because it borrows `config`,
        // which the literal moves.
        let headers = completion::header_index(&config, &root, project.clone());

        let mut session = Session {
            root: root.clone(),
            identity: Arc::new(()),
            changes: 0,
            config,
            toolchain,
            discovery,
            vfs: Vfs::new(files.clone()),
            files,
            documents,
            store,
            compute: Compute::inline(),
            filter,
            share_contributions: false,
            project_paths: project
                .iter()
                .map(|path| (queue_key(path), path.clone()))
                .collect(),
            project: project.clone(),
            queue: Work::default(),
            stamps: HashMap::new(),
            parsed_since_the_last_pass: Vec::new(),
            refined_on_request: std::sync::Mutex::new(HashSet::new()),
            refinement_misses: std::sync::Mutex::new(HashSet::new()),
            refined_readings: std::sync::Mutex::new(HashSet::new()),
            cooking: Cooking::default(),
            definitions: std::sync::Mutex::new(MacroDefinitions::default()),
            units: std::sync::Mutex::new(UnitTable::default()),
            walked_by_content: std::sync::Mutex::new(cache::cache_lru::Cache::new(
                MAX_WALKS_BY_CONTENT_ENTRIES,
                MAX_WALKS_BY_CONTENT_BYTES,
            )),
            units_read: HashSet::new(),
            directly_read_units: HashSet::new(),
            read_focused_programs: true,
            programs_wanted: HashSet::new(),
            units_attempted: HashMap::new(),
            checks_memo: std::sync::Mutex::new(None),
            pull_hits: std::sync::atomic::AtomicU64::new(0),
            pull_runs: std::sync::atomic::AtomicU64::new(0),
            unit_index: std::sync::Mutex::new(None),
            rendered_unit: std::sync::Mutex::new(None),
            unit_roots: std::sync::Mutex::new(HashMap::new()),

            last_edit: std::time::Instant::now(),
            directive_signatures: HashMap::new(),
            cook_persistence: std::sync::Mutex::new(HashMap::new()),

            prefetched: HashMap::new(),
            prefetched_order: VecDeque::new(),
            headers,
            macro_work: std::sync::Mutex::new(Cooking::default()),
            parsed_definitions: std::sync::Mutex::new(ParsedDefinitions::new()),
            configurations: std::sync::Mutex::new(HashMap::new()),
            config_for_file: std::sync::Mutex::new(HashMap::new()),
            macro_environments: std::sync::Mutex::new(cache::cache_lru::Cache::macro_environments()),
            surfaces: std::sync::Mutex::new(effect::Surfaces::new()),
            effects: std::sync::Mutex::new(HashMap::new()),
            renderings: std::sync::Mutex::new(cache::cache_lru::Cache::renderings()),
            open_renderings: std::sync::Mutex::new(HashMap::new()),
            feature_cache: FeatureCache::default(),
            views: std::sync::Mutex::new(cache::cache_lru::Cache::views()),
            written_tokens: std::sync::Mutex::new(cache::cache_lru::Cache::new(
                32,
                64 * 1024 * 1024,
            )),
            written_directives: std::sync::Mutex::new(cache::cache_lru::Cache::new(
                32,
                8 * 1024 * 1024,
            )),
            rendering_views: std::sync::Mutex::new(cache::cache_lru::Cache::rendering_views()),
            rendering_summaries: std::sync::Mutex::new(cache::cache_lru::Cache::new(
                RENDERING_SUMMARY_ENTRIES,
                RENDERING_SUMMARY_BYTES,
            )),
            cooking_refused: std::sync::Mutex::new(HashSet::new()),
            cooked_or_wanted: std::sync::Mutex::new(HashSet::new()),
            renderings_asked: std::sync::Mutex::new(HashSet::new()),
            focused_document: std::sync::Mutex::new(None),
            client_language: std::sync::Mutex::new(HashMap::new()),
            header_context_overrides: std::sync::Mutex::new(
                header_context::load_header_context_overrides(&root),
            ),
            stored_cooks: std::sync::atomic::AtomicUsize::new(0),
            unit_from_memory: std::sync::atomic::AtomicUsize::new(0),
            unit_from_disk: std::sync::atomic::AtomicUsize::new(0),
            unit_walked: std::sync::atomic::AtomicUsize::new(0),
            walks_by_root: std::sync::Mutex::new(HashMap::new()),
        };

        // **The cooked-reading budget the project chose.** The key is in MB because that is the unit a person
        // reasons about; the index stores bytes because that is the unit it measures. Absent leaves the index's
        // 256 MB default in place.
        if let Some(megabytes) = project_config.config.index.cooked_budget_mb {
            session
                .store
                .index_mut()
                .set_cooked_budget(megabytes.saturating_mul(1024 * 1024));
        }

        // **Every root's visibility and macro walks start from that root's own compile command.** The project-wide
        // table comes from the first database entry and is right only for that entry; a `-D` from a later entry
        // guards `#include`s and declarations the summary-based name lookups must still be able to see. The
        // environments are cheap to build once here; installing them before the first query also keeps all memoized
        // walks and macro states consistent with the same table.
        let root_macros = session
            .project
            .iter()
            .map(|path| (queue_key(path), session.compilation_macros_for(path)))
            .collect();
        session.store.index_mut().install_root_macros(root_macros);

        // The scan is the queue's **seed**, not a list to consult later: opening a project is the caller saying
        // "index this", and the order it is indexed in is the whole of what this type is for. Doing it here rather
        // than leaving it to the caller is what keeps `pending()` an honest answer from the first moment.
        for path in session.project.clone() {
            session.queue.add(path, Priority::Rest, 0);
        }

        session
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn revision(&self) -> SessionRevision {
        SessionRevision {
            session: self.identity.clone(),
            changes: self.changes,
            documents: self.documents.revision(),
        }
    }

    pub fn is_current(&self, revision: &SessionRevision) -> bool {
        self.owns_revision(revision)
            && self.changes == revision.changes
            && self.documents.revision() == revision.documents
    }

    pub fn owns_revision(&self, revision: &SessionRevision) -> bool {
        Arc::ptr_eq(&self.identity, &revision.session)
    }

    pub(crate) fn changed_input(&mut self) {
        self.changes = self
            .changes
            .checked_add(1)
            .expect("session revision overflow");
    }

    pub(crate) fn forget_refinement(&self, path: &Path) {
        self.refined_readings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&queue_key(path));
    }

    // The configuration every summary in this session is keyed against.

    /// **The configuration one file is analysed with** — its own command from the compilation database, plus its
    /// target's include directories and defines.
    ///
    /// [`Session::config`] cannot answer this and should not pretend to: a database has one entry per translation
    /// unit and a project with several targets has no single compilation, so the project-wide answer is *a*
    /// compilation rather than the project's. This is the question the include resolver asks, and the one a caller
    /// debugging "why did this file resolve that header" wants.
    pub fn config_for(&self, file: &Path) -> CompilerConfig {
        self.config().for_file(file)
    }

    /// **A file's configuration and its language, worked out once per session** — see [`Session::config_for_file`]
    /// for the field and the measurement.
    ///
    /// The same answers [`Session::config_for`] and [`CompilerConfig::language_for`] give. Both are memoized together
    /// because both were on the same path and each was the whole cost of a *cached* view: `for_file` clones the
    /// configuration and looks the file up in the database, and `language_for` looks it up **again** and re-parses
    /// `-std=` out of the command line — measured together at **132 µs per call**, which was 90 % of what a view-cache
    /// hit cost until this existed.
    ///
    /// Bounded by count, and the bound clears the whole memo: a reader meets a few dozen files, and evicting one entry
    /// at a time would buy nothing for the bookkeeping it costs.
    pub(crate) fn config_for_file(&self, file: &Path) -> Arc<PerFileConfig> {
        if let Ok(known) = self.config_for_file.lock()
            && let Some(held) = known.get(file)
        {
            return Arc::clone(held);
        }
        // **A header is configured through the unit that reads it.** Its own `for_file` can only borrow a command
        // from the same directory; the project's answer — an explicit `[header_context]`, a source beside it, or an
        // includer — carries the right include paths, defines and language. The memo is keyed by the header, so two
        // headers of one source share the result but a context change invalidates only its own entry.
        let owns_its_family = CompilerConfig::states_its_own_family(file);
        let in_the_database = self.config().is_in_the_database(file);
        let header_context = (!owns_its_family && !in_the_database)
            .then(|| self.the_unit_that_reads(file))
            .flatten()
            .filter(|root| root != file);
        // **A header whose unit is not known yet must not have its guess memoized.** The first cook after a window
        // opens can run before the include graph is read; `the_unit_that_reads` answers `None`, the header is
        // configured on its own, and the memo kept that answer after the graph arrived — so `switchHeaderContext`
        // looked like a no-op and the header stayed grey. Recomputed until a unit names it.
        let cacheable = owns_its_family || in_the_database || header_context.is_some();
        let configured_for = header_context.as_deref().unwrap_or(file);
        let config = Arc::new(self.config().for_file(configured_for));
        // **The client's language mode, when the project states none.** A header is the case this is for: its
        // family is deliberately nobody's guess (`for_file`), and "not told is not C" then lets C++-only rules fire
        // in a C project's `.h` files — 73 `cstyle-cast` findings on redis 8.x, all of them in headers
        // (`docs/c-support.md` §8). What the client said when it opened the document is a statement about the file,
        // and it is used only where the project said nothing.
        let mut language = config.language_for(file);
        // **A header takes the language of the unit the index says compiles it.** The database lists sources, so a
        // header has no entry of its own — and the project-wide default is the editor's `c++23`, which makes a C
        // header be read as C++: `_Static_assert`, `restrict` and `_Generic` are then errors or names, and every
        // C++-only rule fires. `the_unit_that_reads` is the same answer the cook uses for a header's environment:
        // breadth-first over the include graph to the file the build actually hands a compiler.
        //
        // Only a file the database does *not* name and whose extension states no family of its own (`.c`, `.cpp`,
        // `.hpp`) is asked: those are facts about the file rather than about the program it belongs to. A mixed
        // project — `a.c` and `b.cpp` in one directory — is exactly the case this exists for, and the directory's
        // alphabetically first source is not an answer to it.
        if let Some(root) = header_context.as_deref() {
            language = config.language_for(root);
        } else if !config.is_in_the_database(file)
            && !CompilerConfig::states_its_own_family(file)
            && let Some(root) = self.the_unit_that_reads(file)
            && root != *file
        {
            language = config.language_for(&root);
        }
        // **The client's language mode outranks the inference.** A header is the case this is for: with no `-std=`
        // of its own it inherits the project-wide default (`c++23` in the editor's settings), so an unconfigured C
        // project's `.h` files are read as C++ and "not told is not C" turns C++ rules on — measured on redis 8.x:
        // **73 `cstyle-cast` findings, every one in a `.h`** (`docs/c-support.md` §8). The reverse matters just as
        // much now that a header's language comes from the unit that includes it: a header a `.c` file includes
        // would be read as C even when the reader opened it as C++, and the editor's mode is a statement about the
        // document in front of them.
        //
        // The database's own command is a fact and wins: a header it names has a stated language.
        let stated = self
            .client_language
            .lock()
            .ok()
            .and_then(|said| said.get(&queue_key(file)).copied())
            .filter(|_| !config.is_in_the_database(file));
        if let Some(family) = stated {
            language = match family {
                features::Family::C => features::LanguageConfig::c(),
                // A file the configuration read as C, and the client says C++: the permissive reading accepts the
                // C++ the reader is writing without refusing the C headers it includes.
                features::Family::Cpp if language.family() != Some(features::Family::Cpp) => {
                    features::LanguageConfig::permissive()
                }
                _ => language,
            };
        }
        // **The answer goes back into the file's configuration**, so that everything reading this file agrees: the
        // parser that builds its tree (`Indexer`), the cook that renders it, and the checks. Before this the
        // session's answer and the parser's were two — a header the session had decided was C was *parsed* as C++
        // — and the syntax errors of that reading were reported on correct code.
        let config = Arc::new((*config).clone().with_language(language));
        let worked_out = Arc::new(PerFileConfig {
            language,
            family: config.language(),
            config,
        });
        if cacheable && let Ok(mut known) = self.config_for_file.lock() {
            if known.len() >= CONFIG_FOR_FILE_ENTRIES {
                known.clear();
            }
            known.insert(file.to_path_buf(), Arc::clone(&worked_out));
        }
        worked_out
    }

    /// **The macros this file's own compilation starts with** — the command line the build or the chosen header
    /// context gives it. `config_for_file` is the one place that knows which command that is (a header uses its
    /// includer), so the seed is built from the same answer rather than from the session's default.
    pub(crate) fn compilation_macros_for(&self, path: &Path) -> Marked {
        index::environment::compilation_environment(
            &self.config_for_file(path).config,
            self.toolchain(),
            true,
        )
    }

    pub fn config(&self) -> &CompilerConfig {
        &self.config
    }

    /// **The executor this session's CPU work runs on** — see [`crate::compute`].
    ///
    /// The session never creates a thread: a test or a single-question tool keeps the inline executor it was born
    /// with, and the server replaces it with the pool it owns before anything is indexed.
    pub fn compute(&self) -> &Compute {
        &self.compute
    }

    /// **Run this session's CPU work on `compute`** — the builder form for a server or a tool.
    pub fn with_compute(mut self, compute: Compute) -> Self {
        self.compute = compute;
        self
    }

    /// What the project's own configuration file said, and everything wrong with it.
    ///
    /// A report with no path is a project without a `.cppls.toml`, which is the ordinary case and not a problem.
    /// The sections a language server reads live here too — see [`Session::discovery`].
    pub fn project_config(&self) -> &ConfigReport {
        &self.discovery.config
    }

    /// **What this analysis thinks the project is** — its configuration file, its build, and
    /// everything that could not be worked out.
    ///
    /// The first question anybody asks about a wrong answer, and the reason the discovery is kept rather than
    /// consumed: "it read the wrong compilation" is diagnosable from here and from nowhere else. It is what
    /// `cpp_code_analysis`'s `discover` example prints, and what a server should log at startup.
    pub fn discovery(&self) -> &ProjectDiscovery {
        &self.discovery
    }

    pub fn toolchain(&self) -> Option<&Toolchain> {
        self.toolchain.as_ref()
    }

    pub fn compile_database(&self) -> Option<&CompileCommands> {
        self.discovery
            .database
            .as_ref()
            .map(|database| &database.commands)
    }

    pub fn documents(&self) -> &OpenDocuments {
        &self.documents
    }

    /// Every summary loaded so far — what the session currently knows, as opposed to what it will.
    pub fn index(&self) -> &ProjectIndex {
        self.store.index()
    }

    /// **What the file directs, without parsing it** — the reading a timeline walk needs, available *before* a file
    /// is indexed. See [`crate::index::FileIndexer::directive_summary`], and
    /// [`SummaryStore::directive_summary`](crate::SummaryStore::directive_summary) for why the store remembers it.
    pub fn directive_summary(&self, path: &Path) -> Option<FileSummary> {
        self.store
            .directive_summary(path)
            .map(|summary| (*summary).clone())
    }

    /// **Parse one file now, from its own text** — see [`SummaryStore::parsed_summary`]: the raw reading, whatever
    /// the index holds (after a cook it holds the *rendering's* reading).
    pub fn parsed_summary(&self, path: &Path) -> Option<FileSummary> {
        self.store.parsed_summary(path)
    }

    /// **What the session is holding** — the instrument for a report that says the server grew to gigabytes.
    ///
    /// Each field is a thing a cache *adds* to the process, and the numbers are the ones a report has to name before
    /// anything can be called a leak. Measured shape of the question this answers: a reader edited
    /// `EmmyLuaCodeStyle`'s `LuaSource.cpp` for a few minutes and the server sat at **3.3 GB** and 26% of a core.
    ///
    /// `rendering_bytes` is what every cached rendering is bounded by — its text plus one span per token, which is
    /// what the LRU's budget weighs. Its key is `(path, content hash)`, so a keystroke adds an entry; the cache is
    /// bounded, though the budget is much larger than a typical file's rendering. `summaries` and `facts` are the
    /// index, which is bounded by the project and is the part that is supposed to be large.
    /// **The summary database, when `CPPLS_CACHE_DB` turned it on** — rows and bytes.
    ///
    pub fn summary_database_sizes(&self) -> Option<cache::cache_db::DatabaseSizes> {
        self.store.summary_database_sizes()
    }

    /// **Collect and compact the summary database** — the idle step, never a query.
    pub fn collect_the_cache(&mut self) -> Option<cache::cache_db::Collected> {
        self.store.collect_the_cache()
    }

    /// Commit whatever summaries the database is holding — the end of a slice.
    pub fn flush_summaries(&self) {
        self.store.flush_summaries();
    }

    pub fn cache_sizes(&self) -> CacheSizes {
        let (renderings, rendering_bytes) = self
            .renderings
            .lock()
            .map(|known| {
                let bytes = known
                    .values()
                    .map(|rendering| rendering.weight())
                    .sum::<usize>();
                (known.len(), bytes)
            })
            .unwrap_or((0, 0));

        let summaries = self.store.index().summaries().count();
        let facts = self
            .store
            .index()
            .summaries()
            .map(|summary| summary.declarations.len())
            .sum();
        let macros = self
            .store
            .index()
            .summaries()
            .map(|summary| summary.macros.len())
            .sum();

        let (cooked_files, cooked_declarations) = self.store.index().cooked_size();
        // **Both populations**, and the split is why the number is read from two caches: a rendering view is a
        // whole unit's tree and a buffer view is a page, and a report that added only one of them would
        // understate what a reader with a big file open is paying for.
        let counted =
            |cache: &std::sync::Mutex<cache::cache_lru::Cache<ViewKey, Arc<ParsedView>>>| {
                cache
                    .lock()
                    .map(|known| (known.len(), known.weight()))
                    .unwrap_or((0, 0))
            };
        let (buffer_views, buffer_view_bytes) = counted(&self.views);
        let (rendering_views, rendering_view_bytes) = counted(&self.rendering_views);
        let (views, view_bytes) = (
            buffer_views + rendering_views,
            buffer_view_bytes + rendering_view_bytes,
        );
        CacheSizes {
            renderings,
            rendering_bytes,
            units: self.held_units().held.len(),
            summaries,
            facts,
            macros,
            cooked_files,
            cooked_declarations,
            views,
            view_bytes,
        }
    }
}

//! Deciding **when** to build a summary, and what to do with the one on disk.
//!
//! [`crate::index`] builds one summary from one file's text. This module is the layer that decides whether to ask
//! it to: it holds the project root, the compiler configuration and the provider, computes the key the file
//! currently has, and rebuilds when nothing is stored under it.
//!
//! # The three things it does, and the one it does not
//!
//! ```text
//! get(path)          the summary for the file as it is *now* — from disk, or freshly built and written
//! invalidate(path)   the work set when a file changes: it, and everything that includes it
//! stats()            how often the disk answered instead of the parser
//! ```
//!
//! What it does **not** do is watch the filesystem or schedule the work. A caller decides when to ask, which is
//! what keeps this type testable without a project on disk and free of any opinion about threads — the same
//! division [`crate::index::FileIndexer`] makes about parsing.
//!
//! # The lookup comes first
//!
//! Nothing here compares a file against a stored list of what it contained, and — the part that took a design
//! change to get right — nothing has to be *understood* before the disk is asked either:
//!
//! ```text
//! 1. read the text
//! 2. the key is (hash of that text, compilation context), and both are computable without parsing
//! 3. is a summary stored under it? then that summary is the answer, and nothing was parsed
//! 4. otherwise build it, file it under the key, and write it
//! ```
//!
//! Step 2 is only possible because the key has no macro-environment part, and [`crate::SummaryKey`] records why
//! leaving it out is sound rather than merely convenient. This is what makes a branch switch cheap: the files come
//! back with the contents the cache was built from, so their keys come back too, and the summaries are found
//! without being understood.
//!
//! The version before this one built the summary *first* and computed the key from it, because the environment
//! needed the file's own `#define`s. That made every lookup pay for a parse, so the cache saved writes and never
//! saved the thing it exists to save. [`StoreStats::rebuilt`] is the counter that says which of the two versions
//! is running: on a warm cache it stays at zero.
//!
//! # The one case that must not be cached
//!
//! A file that writes an `#include` whose target was not found says so — `resolved: None` — and *that* is a fact
//! about the filesystem rather than about the text. Storing it would produce an entry that looks valid and goes on
//! answering "unresolved" after the header appears, with nothing in the key to notice: which candidate paths exist
//! is deliberately not part of a key that has to stay computable from the text alone. So such a file is built,
//! returned, and not written; the caller is told through [`StoreStats::unstored`], and the reason is the same one
//! gives for `Unknown` being a first-class answer: a wrong entry is worse than a missing
//! one.
//!
//! The same reasoning covers the other direction — a header that appears *earlier* on a search path than the one
//! that resolved — and it is worth stating plainly, because no key of this shape can catch it: what a file's
//! includes resolve to depends on the filesystem, so **a change to which files exist is a change the key does not
//! see**. That is a job for the watcher, which knows a file was created or deleted and can invalidate the
//! directory's includers; until then, an unresolved include simply is never stored, so the common shape of the
//! problem heals on its own.

use crate::CACHE_DIRECTORY;
use crate::IndexedUnit;
use crate::MAX_INCLUDE_DEPTH;
use crate::MacroView;
use crate::Marked;
use crate::ProjectLanguage;
use crate::READING_FINGERPRINT;
use crate::RenderedUnit;
use crate::TranslationUnit;
use crate::UnitDefinitions;
use crate::Visibility;
use crate::cooked;
use crate::expansion_bindings;
use crate::file;
use crate::include;
use crate::index;
use crate::macros;
use crate::summary;
use crate::summary_codec;
use cpp_parser::IncludedMacro;
use cpp_parser::LexerConfig;
use cpp_parser::MacroBody;
use cpp_parser::MacroEnvironment;
use cpp_parser::MacroFacts;
use cpp_parser::SourceRange;
use cpp_parser::lex;
use cpp_parser::shape_of_a_body;
use cpp_parser::shape_of_a_body_at;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use cpp_parser::Dialect;

use crate::cache::cache_db::CacheKey;
use crate::cache::{SummaryKey, content_hash, fnv1a64};
use crate::file::paths::{DiskFiles, FileProvider, normalize_path};
use crate::include::config::CompilerConfig;
use crate::index::project::ProjectIndex;
use crate::index::{CookedFile, FileIndexer};
use crate::summary::{FileSummary, IncludeFact};
use crate::{IncludeForm, cache};

/// A project's summaries on disk and in memory, and the rule for when each is rebuilt.
///
/// # Why the provider is owned
///
/// Because a store that borrowed its provider could only live inside the scope that declared the borrow, and the
/// caller that needs it most — a language server, which holds one store for as long as the editor is open — has no
/// such scope: the provider and the store are both created at startup and both outlive the function that made
/// them. Providers are *handles* rather than data ([`crate::OpenDocuments`] is a lock behind an `Arc`, `DiskFiles`
/// is a unit struct), so owning one costs a pointer and a clone shares the same buffers rather than copying them.
pub struct SummaryStore<F: FileProvider = DiskFiles> {
    /// The project root. The cache lives under it, because puts it there on purpose: it
    /// travels with a checkout, so CI gets the same warm cache a developer has.
    root: PathBuf,
    /// Where the summaries are written: `<root>/.cppls`, or the directory `index.cache_dir` names.
    cache: PathBuf,
    config: CompilerConfig,
    files: F,
    index: ProjectIndex,
    stats: StoreStats,
    /// See [`SummaryStore::revision`] — the clock `index::walk_cache` keys its contributions by.
    revision: std::sync::atomic::AtomicU64,
    /// **What the unit walk decided about each file's `#define`s**, kept here because two paths build a summary and
    /// only one of them has a unit in hand.
    ///
    /// The decision itself belongs to the walk, which evaluates every guarded fact against the unit's own state —
    /// the same evaluation the cook uses, and the only one that knows what the compilation defines. Handing it over
    /// through a parameter works for the re-read (`index_includes_from`, which has the units) and **not** for
    /// [`SummaryStore::prepare`], which is the path a query takes when it needs a file *before* the re-read reaches
    /// it. A header made only of `#define`s is exactly that file: the re-read skips it (`mentions_one_of`), so
    /// without this map its summary keeps every guarded `#define` forever and a consumer decides the regions again
    /// against a different environment.
    ///
    /// Measured on `vcruntime.h`, which writes `_STL_LANG` once per branch of `#ifdef __cplusplus`: the walk takes
    /// the `_MSVC_LANG` branch and skips the `#else`'s `0L`, and a lookup over the raw facts answered `0L` — for a
    /// file the compiler reads as C++20.
    ///
    /// # Why it is behind a lock now
    ///
    /// Because the pass that fills it ([`SummaryStore::prepare_the_re_read`]) takes `&self`: it is the expensive half
    /// of the second pass and it runs under the **read** lock, beside whatever a query is doing, so that the write
    /// lock a request waits for is held for the insert and nothing else. A `#define` decision has to be visible to
    /// every summary built after it — [`SummaryStore::prepare_telling`] consults this map — so the record is made
    /// where it was always made, at the start of the pass, and the lock is what makes that legal from `&self`.
    dead_macros: std::sync::Mutex<std::collections::HashMap<String, Vec<usize>>>,
    /// **The files whose reading this store has decided needs no repair** — see
    /// [`SummaryStore::mark_the_reading_as_refined`]. A mark says the first pass's reading *is* the program's reading,
    /// which is what [`Session::is_refined`] has to report for the majority of a project, where the second pass decides
    /// nothing and rebuilds nothing.
    refined_marks: std::sync::Mutex<HashSet<String>>,
    /// **The macro environment a file's closure composes, and the witness it was built from.**
    ///
    /// `the_indexed_environment` walks the whole include closure and decides every guarded `#define` — measured
    /// **184–190 ms** for neovim's `main.c`, on a warm index, and it was being built **twice for one keystroke**: once
    /// to form the key a stored cooked record is looked up by (`the_record_environment`), once to compose the
    /// environment the rendering is made in (`Session::cooking_materials`). Neither input changes when the reader
    /// edits a function body.
    ///
    /// The witness is a closure fingerprint that **ignores the root file's own text** — the environment is built from
    /// the closure's `#define`s and the root's `#include` offsets, and the root's own facts are deliberately excluded
    /// from it (`the_indexed_environment`). So a body edit leaves the witness where it was and the entry is served;
    /// a header edit, an include edit, or a file the index has not read changes it and the environment is rebuilt.
    ///
    /// Keyed by the index's spelling and the file's context hash; bounded, because an environment is tens of
    /// thousands of entries and this is a cache of the files somebody is actually looking at.
    environments: std::sync::Mutex<
        std::collections::HashMap<
            (String, u64, u64),
            (u64, u64, std::sync::Arc<MacroEnvironment>, u64),
        >,
    >,
    /// **When each entry above was last used** — the clock that makes the cache an LRU rather than a lottery.
    ///
    /// A drain cooks hundreds of headers while one file is being typed in, and those headers' environments are never
    /// asked for again; without recency the file the reader is in would be evicted between two keystrokes by work it
    /// did not ask for.
    environment_clock: std::sync::atomic::AtomicU64,
    ///
    /// Opened on first use rather than in `with_provider`, because the cache directory is only final after
    /// `with_cache_directory` and a store that opened the wrong directory would be a store with two caches.
    summary_database: std::sync::OnceLock<Option<std::sync::Arc<cache::cache_db::SummaryCache>>>,
    /// **Which file in the cache directory the rows live in** — see [`SummaryStore::with_cache_file`].
    cache_file: &'static str,
    /// The generation a write is recorded under — bumped when the store opens, so a collection can tell this run's
    /// rows from the previous one's.
    generation: u64,
    /// **One entry per distinct include search**, for the life of the store — see
    /// [`SummaryStore::resolution_still_holds`].
    ///
    /// The key is the question, not the file: `(form, is_next, spelling, directory)`. A quoted include is relative to
    /// the including file's directory and so keeps that in the key; an angled one is not, and gives the key an empty
    /// directory, because `<vector>` asked from four hundred headers is one search.
    ///
    /// **Bounded** ([`MAX_INCLUDE_SEARCHES`]): a project with a vendored tree asks a new question for every directory
    /// it searches, and the answer is one directory probe — cheap enough that the table is cleared rather than
    /// evicted when it fills.
    include_searches: std::sync::Mutex<
        std::collections::HashMap<(IncludeForm, bool, Box<str>, PathBuf, String), Option<PathBuf>>,
    >,
    /// **What each file contributed to a walk**, shared between this store's units — see
    /// [`crate::index::walk_cache`].
    ///
    /// A field rather than a process-wide table: the contributions are keyed by this store's `revision`, so their
    /// owner is the store whose summaries they were made from. A second store over another project used to answer
    /// from the first one's table (cleared on open, which hid the bug rather than fixing it), and a
    /// [`crate::MemoryReport`] could not account for it at all.
    walk_cache: index::walk_cache::WalkCache,
    /// **The directive readings this store has been asked for** — see [`SummaryStore::directive_summary`] for why
    /// there is a table and what the key is.
    directives:
        std::sync::Mutex<std::collections::HashMap<String, (u64, std::sync::Arc<FileSummary>)>>,
}

/// **How many directive readings are remembered** — a table that is cleared when it fills, like the include
/// searches of [`SummaryStore`]. An entry is a file's `#define`/`#include`/guard facts and nothing else, so this is
/// hundreds of bytes per file and a few hundred files' worth is a bounded amount of memory.
const MAX_DIRECTIVE_READINGS: usize = 512;

/// **How many include questions are remembered** — the cache inside [`SummaryStore`], cleared when it fills.
const MAX_INCLUDE_SEARCHES: usize = 8192;

/// **The second pass, planned but not applied** — what [`SummaryStore::prepare_the_re_read`] worked out.
///
/// The split exists for the reason every other prepare/commit pair in this crate does: the pass re-parses files and
/// walks their environments, which is 150 ms per file measured, and it used to do all of it while holding the write
/// lock a request waits for. What is left for [`SummaryStore::commit_the_re_read`] is an index insert per file.
/// **What [`SummaryStore::take_the_stored_refinements`] decided**: the files it served, and the ones still to build.
///
/// Two lists rather than one because the two have different owners: the still-to-do files go to the second pass, and
/// the served ones go to the caller's **cook queue** — the facts are in the index, but a cooked record carries no
/// rendering, and `Session::view` parses one.
#[derive(Debug, Default)]
pub struct ServedRefinements {
    pub still_to_do: Vec<PathBuf>,
    /// Served from the disk: their cooked facts are in the index and their rendering is owed.
    pub served: Vec<PathBuf>,
}
pub struct ReRead {
    /// The files whose reading changed, and whether each may be written down.
    pub rebuilt: Vec<(FileSummary, bool)>,
    /// **The readings that belong to L2** — a rendering of a file in a program, filed as that file's cooked facts. A
    /// query prefers them (`ProjectIndex::the_reading_for`) while the summary stays the environment-free reading of the
    /// file's own text (design note §2.1). Committed by [`SummaryStore::commit_the_re_read`], which is the write half.
    pub cooked: Vec<(PathBuf, CookedFile)>,
    /// **Files this pass could not read yet**, because the closure they need is not in the index
    /// yet — see [`SummaryStore::a_timeline_of_its_own`].
    not_yet: Vec<PathBuf>,
}

impl ReRead {
    /// Is there nothing to apply? A caller that would take the write lock only for this can skip it.
    pub fn is_empty(&self) -> bool {
        self.rebuilt.is_empty()
    }

    /// The files whose refinement is waiting for a closure the index does not have yet.
    pub fn waiting_for_the_index(&self) -> &[PathBuf] {
        &self.not_yet
    }
}

/// More threads than this stop paying: the parse is memory-bound long before it is core-bound.
const PARALLEL_WORKERS: usize = 8;

/// The stack of an indexing worker. Larger than the default because the parser recurses on nesting depth and a
/// worker must not be the place a deeply nested header first overflows.
const WORKER_STACK: usize = 16 * 1024 * 1024;

/// **The threads index work runs on, created once.** A cold start prepares ~57 waves; spawning five threads per wave
/// paid the thread creation and stack reservation 285 times for work that is otherwise pure parsing. `rayon::scope`
/// borrows the store for the duration of one wave, so the workers outlive the wave while the borrow does not — that
/// combination is why this is a scoped pool rather than a queue of `'static` jobs.
fn index_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(4, |count| count.get());
        rayon::ThreadPoolBuilder::new()
            .num_threads(cores)
            .stack_size(WORKER_STACK)
            .thread_name(|index| format!("cppls-index-{index}"))
            .build()
            .expect("an index worker pool")
    })
}

/// **How many parsers run when a request may be waiting**: one core is left for the editor.
pub fn default_index_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |cores| cores.get())
        .saturating_sub(1)
        .clamp(1, PARALLEL_WORKERS)
}

/// **Run `work` once on every index worker thread** — what a thread-local allocator needs to give its own arenas back.
pub fn visit_index_workers(work: impl Fn() + Sync) {
    let pool = index_pool();
    pool.install(|| {
        rayon::scope(|scope| {
            for _ in 1..pool.current_num_threads() {
                scope.spawn(|_| work());
            }
            // The calling thread is one of the pool's workers, and the one that finishes if no thread could start.
            work();
        });
    });
}

/// **How many parsers run while nothing is waiting**: every core the machine has.
pub fn all_index_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |cores| cores.get())
        .clamp(1, PARALLEL_WORKERS)
}

/// `work` applied to every item, on as many threads as the machine has cores — the answers **in the order of the
/// items**, so a caller that applies them in that order gets exactly what a loop would have.
///
/// A single item (or a single core) runs on the calling thread: a thread is not worth starting for one parse. The
/// workers take the next unfinished item from a shared counter rather than a fixed share each, because the items are
/// wildly unequal (a 3 KB header beside a 400 KB one) and a fixed split leaves cores idle behind the biggest. Their
/// stacks are larger than the default, because the parser recurses on nesting depth and a worker must not be the
/// place a deeply nested header first overflows.
fn parallel_map<T, R>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R>
where
    T: Sync,
    R: Send,
{
    let workers = std::thread::available_parallelism()
        .map_or(1, |cores| cores.get())
        .min(PARALLEL_WORKERS)
        .min(items.len());

    if workers <= 1 {
        return items.iter().map(work).collect();
    }

    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<R>>> =
        items.iter().map(|_| std::sync::Mutex::new(None)).collect();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let worker = || {
                loop {
                    let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(item) = items.get(at) else {
                        break;
                    };
                    let made = work(item);
                    *slots[at]
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(made);
                }
            };

            // A thread that cannot be started leaves its share to the others: the counter is shared, so the work
            // still gets done — by the calling thread below, if by nobody else.
            let _ = std::thread::Builder::new()
                .name("cppls-index".to_string())
                .stack_size(WORKER_STACK)
                .spawn_scoped(scope, worker);
        }
    });

    slots
        .into_iter()
        .zip(items)
        .map(|(slot, item)| {
            slot.into_inner()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .unwrap_or_else(|| work(item))
        })
        .collect()
}

/// A file read, looked up and — when the disk had nothing — parsed, waiting to be put in the index.
///
/// Opaque on purpose: the only things to do with one are hand it to [`SummaryStore::commit`], or drop it.
pub struct Prepared {
    outcome: PreparedOutcome,
    with_environment: bool,
    rendering: Option<std::sync::Arc<cooked::RenderedCooked>>,
    /// **The text this was built from, by its hash** — what a commit compares the file against, because a wave is
    /// prepared and committed at two different moments and the file can be written in between.
    content_hash: Option<u64>,
}

impl Prepared {
    /// **What this holds**, for [`crate::MemoryReport`]: the summary it built (a file's declarations and its
    /// macros, all owned) and, when the cook kept one, the rendering.
    pub(crate) fn heap_bytes(&self) -> usize {
        let summary = match &self.outcome {
            PreparedOutcome::Built { summary, .. } => summary.heap_bytes(),
            _ => 0,
        };
        summary
            + self
                .rendering
                .as_ref()
                .map_or(0, |rendered| rendered.weight())
    }

    pub(crate) fn with_environment(&self) -> bool {
        self.with_environment
    }

    /// **The hash of the text this was built from** — see [`SummaryStore::the_wave_still_describes_the_file`].
    pub(crate) fn content_hash(&self) -> Option<u64> {
        self.content_hash
    }

    pub(crate) fn rendering(&self) -> Option<(u64, std::sync::Arc<cooked::RenderedCooked>)> {
        let PreparedOutcome::Built { summary, .. } = &self.outcome else {
            return None;
        };
        Some((summary.key.content_hash, self.rendering.as_ref()?.clone()))
    }
}

pub(crate) struct DetachedRead<F: FileProvider> {
    path: PathBuf,
    source: String,
    config: CompilerConfig,
    files: F,
    seed: Marked,
    key: SummaryKey,
    dead_macros: Vec<usize>,
    timeline: Option<std::sync::Arc<TranslationUnit>>,
}

impl<F: FileProvider> DetachedRead<F> {
    pub(crate) fn read(self) -> Prepared {
        let indexer = FileIndexer::new(&self.files, &self.config)
            .with_seed(&self.seed)
            .without_these_macros(&self.dead_macros);
        let (summary, cooked, rendering) = match &self.timeline {
            Some(unit) => {
                let view = unit
                    .environment_of(&self.path)
                    .expect("the captured timeline contains the file");
                let definitions = unit.definitions();
                let seed = macros::MacroTable::from_marked(&self.seed);
                let (tokens, _) = lex(&self.source, &LexerConfig::default());
                let macros = cooked::FileMacros::new(&view, &definitions, Some(&seed), true);
                let macros = expansion_bindings(&macros, &self.config, &self.path);
                let rendered = cooked::cook_with_file(
                    &self.source,
                    &tokens,
                    &macros,
                    Some(
                        self.config
                            .presumed_name_for(&self.path)
                            .unwrap_or(self.path.as_path()),
                    ),
                )
                .render();
                let indexed =
                    indexer.index_the_readings(&self.path, &self.source, &rendered, self.key);
                let summary = indexed.summary.clone();
                let rendering = indexed.rendered.clone();
                (summary, Some(CookedFile::from(indexed)), Some(rendering))
            }
            None => (
                indexer.index(&self.path, &self.source, self.key),
                None,
                None,
            ),
        };
        Prepared {
            with_environment: cooked.is_some(),
            rendering,
            content_hash: Some(self.key.content_hash),
            outcome: PreparedOutcome::Built {
                summary,
                stored: false,
                unstored_because: Some(UnstoredBecause::Rendering),
                cooked,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnstoredBecause {
    Rendering,
    UnresolvedIncludes,
}

enum PreparedOutcome {
    /// The file could not be read.
    Unreadable,
    /// The disk had the answer.
    Stored(FileSummary),
    /// The disk did not; this was parsed, and `stored` says whether it was written down.
    Built {
        summary: FileSummary,
        stored: bool,
        /// Why a built summary was not written, for the two split counters.
        unstored_because: Option<UnstoredBecause>,
        /// **The rendering's own reading**, when the summary came from one — a file read through its timeline has both
        /// layers, and the cooked one is what a query prefers (see `ProjectIndex::the_reading_for`).
        cooked: Option<CookedFile>,
    },
}

/// What the store did, so that a caller can see the cache working.
///
/// A counter rather than a log line, because the four numbers says to measure before
/// building more — build time, resident memory, cache hit rate, and the proportion of unanswerable queries —
/// all start here, and a number nobody can read is how a cache quietly stops hitting.
///
/// The first two are about **parses**, not about calls: `reused` is a file the disk answered for, `rebuilt` is a
/// file that had to be parsed, and a call that could not read the file at all is in neither. That is the
/// distinction a reader of these numbers will get wrong, and it is the one worth having: `reused` counts exactly
/// the parses the cache saved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreStats {
    /// Summaries read from disk.
    pub reused: usize,
    /// Summaries built because nothing usable was stored.
    pub rebuilt: usize,
    /// Summaries built and deliberately **not** written, because they say something about the filesystem that a
    /// key computed from the text cannot check. See the module documentation.
    pub unstored: usize,
    /// Of [`Self::unstored`], the ones read through a rendering/timeline. A rendering depends on the environment at
    /// the include site, so the text-only key cannot describe it.
    pub unstored_rendering: usize,
    /// Of [`Self::unstored`], the ones with an unconditional `#include` whose target did not resolve. Whether the
    /// target exists is a filesystem fact the key cannot check.
    pub unstored_unresolved: usize,
    /// **Refined readings the disk served** — files whose refinement this session did not rebuild. The number a warm
    /// start is judged by: see `docs/refinement.md` §3.2.
    pub stored_refinements_served: usize,
}

impl StoreStats {
    /// The fraction of files the disk answered for, or `None` when no file could be read.
    ///
    /// `None` rather than `0.0`: "nothing has been looked up yet" and "every lookup missed" are different states,
    /// and the second is the one worth a warning.
    pub fn hit_rate(&self) -> Option<f64> {
        let total = self.reused + self.rebuilt;
        (total > 0).then(|| self.reused as f64 / total as f64)
    }

    /// What happened between two readings — the cost of one call rather than of the session.
    ///
    /// A caller that wants to report "this call parsed 12 files and reused 173" has to subtract, and subtracting
    /// in every caller is how one of them ends up reporting the session's numbers as the call's. Saturating
    /// because the counters only grow: a `since` given a later reading is a caller's mistake, and answering `0`
    /// is a better failure than a panic in an editor.
    pub fn since(self, earlier: StoreStats) -> StoreStats {
        StoreStats {
            reused: self.reused.saturating_sub(earlier.reused),
            rebuilt: self.rebuilt.saturating_sub(earlier.rebuilt),
            unstored: self.unstored.saturating_sub(earlier.unstored),
            unstored_rendering: self
                .unstored_rendering
                .saturating_sub(earlier.unstored_rendering),
            unstored_unresolved: self
                .unstored_unresolved
                .saturating_sub(earlier.unstored_unresolved),
            stored_refinements_served: self
                .stored_refinements_served
                .saturating_sub(earlier.stored_refinements_served),
        }
    }
}

/// How much of a project one walk may index.
///
/// Two limits rather than one, because they bound different failures: a **file count** bounds the total work, and
/// a **depth** bounds the recursion along a chain that is long but narrow (a generated include ladder, a cycle
/// that only its guards break). Neither is a policy about what is worth analysing — that is the caller's — they are
/// what keeps a pathological project from making one call take the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncludeBudget {
    /// How many files one call may open, the entry included.
    pub max_files: usize,
    /// How far the include chain is followed from the entry, which is at depth `0`.
    pub max_depth: usize,
}

impl Default for IncludeBudget {
    /// Roomy enough that a real closure is never truncated, bounded enough to be a limit.
    ///
    /// The measured worst case is `<bits/stdc++.h>` at 359 files and a normal translation unit's closure at 185
    /// so 4096 is more than ten times the largest case anyone has measured — while a
    /// project whose include graph is that large is one a caller wants to hear about anyway, which is what
    /// [`IncludeIndex::not_indexed`] is for.
    fn default() -> Self {
        IncludeBudget {
            max_files: 4096,
            max_depth: MAX_INCLUDE_DEPTH,
        }
    }
}

/// What indexing one file's includes did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncludeIndex {
    /// Every file whose summary is now in the index, in the order the walk reached them.
    ///
    /// The entry is first, and a file appears once however many includes name it.
    pub indexed: Vec<PathBuf>,
    /// The `#include`s that resolved to nothing, so a caller can say *which* header is missing rather than that
    /// something is.
    pub unresolved: Vec<UnresolvedEdge>,
    /// Files the walk reached and did not open, with why.
    ///
    /// The field that keeps a truncated index from reading as a complete one: `indexed` says what the analysis
    /// has, and this says where it stopped. Both are needed — "there is nothing more" and "there may be more" are
    /// the two answers a consumer has to be able to tell apart.
    pub not_indexed: Vec<NotIndexed>,
    /// How many files were read a **second** time because their scopes depend on a macro body the first pass could
    /// not see — see `SummaryStore::re_read_what_a_body_changes`, which is private because the caller's question
    /// is `index_includes_from`.
    ///
    /// Reported rather than folded into `stats.rebuilt`, because it is the number that says whether this pass is
    /// cheap (33 files in MSVC's STL closure) or has run away (every file, which would mean the filter stopped
    /// filtering). The parses are counted in `stats.rebuilt` as well: they were spent.
    pub re_read: usize,
    /// What this call cost: parses the disk saved, parses that were spent, summaries deliberately not written.
    pub stats: StoreStats,
}

/// An `#include` that resolved to nothing, and where it was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedEdge {
    /// The file that writes the directive.
    pub from: PathBuf,
    /// The name between the delimiters, as written.
    pub spelling: String,
    /// The directive's span, so a caller can point at the line.
    pub range: SourceRange,
}

/// A file the walk reached but did not index, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotIndexed {
    pub path: PathBuf,
    pub reason: NotIndexedReason,
}

/// Why a reached file was not opened.
///
/// Three reasons because they have three different fixes: a budget is raised, a depth limit says the include
/// chain is longer than the walk follows, and unreadable says the filesystem changed under the walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotIndexedReason {
    /// [`IncludeBudget::max_files`] ran out.
    Budget,
    /// The chain is deeper than [`IncludeBudget::max_depth`].
    Depth,
    /// The file could not be read: it resolved a moment ago, and it is not there now.
    Unreadable,
}

impl SummaryStore<DiskFiles> {
    /// A store over a project on disk.
    pub fn open(root: impl Into<PathBuf>, config: CompilerConfig) -> SummaryStore<DiskFiles> {
        SummaryStore::with_provider(root, config, DiskFiles)
    }
}

impl<F: FileProvider> SummaryStore<F> {
    /// A store over any provider, which is what makes the whole layer testable without a filesystem.
    ///
    /// By value, and a caller that wants to keep talking to the same provider clones it first: every provider in
    /// this crate is a handle, so the clone reads the same buffers and the same disk.
    pub fn with_provider(
        root: impl Into<PathBuf>,
        config: CompilerConfig,
        files: F,
    ) -> SummaryStore<F> {
        let root = root.into();

        // A new store's own contribution table starts empty — it is the store's, not the process's (it used to be a
        // `thread_local`, then a global, and either way a store could answer from another project's walks).

        SummaryStore {
            cache: root.join(CACHE_DIRECTORY),
            root,
            config,
            files,
            index: ProjectIndex::new(),
            stats: StoreStats::default(),
            revision: std::sync::atomic::AtomicU64::new(0),
            dead_macros: std::sync::Mutex::new(std::collections::HashMap::new()),
            refined_marks: std::sync::Mutex::new(HashSet::new()),
            environments: std::sync::Mutex::new(std::collections::HashMap::new()),
            environment_clock: std::sync::atomic::AtomicU64::new(0),
            summary_database: std::sync::OnceLock::new(),
            cache_file: cache::cache_db::DATABASE_FILE,
            generation: 0,
            include_searches: std::sync::Mutex::new(std::collections::HashMap::new()),
            walk_cache: index::walk_cache::WalkCache::new(),
            directives: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    /// Put the cache under a directory with another **name** (`index.cache_dir` in `.cppls.toml`).
    ///
    /// A name, not a path: the cache is the project's, it travels with the checkout, and a caller that wants it
    /// somewhere else entirely is asking for a different feature. An empty name is ignored, because "the cache
    /// directory is the empty string" is not a directory.
    pub fn with_cache_directory(mut self, name: &str) -> Self {
        if !name.is_empty() {
            self.cache = self.root.join(name);
        }
        self
    }
    /// Where the summaries are written, which is what a caller reporting on the cache wants to print.
    pub fn cache_directory(&self) -> &Path {
        &self.cache
    }

    /// **Write the rows to another file in the cache directory** — [`cache::cache_db::DATABASE_FILE`] unless a caller
    /// says otherwise.
    ///
    /// The case is a tool that indexes a project for its own questions while an editor has the same project open: one
    /// database per writer keeps each side's `generation` its own, and a collection on one side cannot evict rows the
    /// other is using. `cpp_inspect` writes `inspect.db` beside the server's `cache.redb`.
    ///
    /// Only before the database is opened: the handle is a `OnceLock`, and a session that has answered a question has
    /// already opened it.
    pub fn with_cache_file(mut self, file_name: &'static str) -> Self {
        if !file_name.is_empty() {
            self.cache_file = file_name;
        }
        self
    }

    /// **[`SummaryStore::with_cache_file`] on a store that already exists** — for a caller that assembles the session
    /// before it knows whose database this is (see [`crate::Session::with_cache_file`]).
    ///
    /// Refused once the database has been opened: the handle is a `OnceLock`, and a second file name after the first
    /// answer would mean two databases under one store's counters.
    pub fn set_cache_file(&mut self, file_name: &'static str) {
        if file_name.is_empty() || self.summary_database.get().is_some() {
            return;
        }
        self.cache_file = file_name;
    }

    /// **The summary database, opened on first use and used always** — see [`SummaryStore::database`].
    fn summary_database(&self) -> Option<std::sync::Arc<cache::cache_db::SummaryCache>> {
        self.summary_database
            .get_or_init(|| {
                cache::cache_db::shared_named(&self.cache, self.cache_file, READING_FINGERPRINT)
            })
            .clone()
    }

    /// **The database handle itself**, for a caller that has to read or write units *without* the store.
    ///
    /// The one caller is a program read: `Session::gather_a_unit_read` gathers what a translation unit needs and
    /// then hands it a handle, because the render, the parse and the sweep — 4.9 s of the 5.09 s measured — are a pure
    /// function of the unit, its texts and the configuration, and must be payable **outside the lock every query and
    /// every keystroke goes through**. The handle is an `Arc` of a shared database ([`cache::cache_db::shared`]), so
    /// holding it costs a pointer and gives the reader exactly what the store's own wrappers give it.
    pub fn database(&self) -> Option<std::sync::Arc<cache::cache_db::SummaryCache>> {
        self.summary_database()
    }

    /// **Start a generation**, so a collection can tell this run's rows from the last one's.
    pub fn begin_generation(&mut self) {
        if let Some(database) = self.summary_database()
            && let Ok(generation) = database.begin_generation()
        {
            self.generation = generation;
        }
    }

    /// **A unit rendering the database already has**, by the closure key `Session::render_the_unit` computes.
    ///
    /// `None` is "not cached" — never an error: a record from another version decodes to nothing and the caller
    /// cooks the unit again, which is the answer for a cache that is not authoritative.
    pub fn cached_unit(&self, key: u64) -> Option<RenderedUnit> {
        self.summary_database()?.unit(key).ok().flatten()
    }

    /// **A unit's facts**, by the hash of the rendering they were read from — see [`SummaryStore::cached_unit`].
    pub fn cached_indexed_unit(&self, program: u64) -> Option<IndexedUnit> {
        self.summary_database()?
            .indexed_unit(program)
            .ok()
            .flatten()
    }

    /// Remember a unit's facts — see [`SummaryStore::cached_indexed_unit`].
    pub fn remember_indexed_unit(&self, program: u64, unit: &IndexedUnit) {
        if let Some(database) = self.summary_database() {
            let _ = database.put_indexed_unit(program, unit);
        }
    }

    /// Remember a unit rendering — see [`SummaryStore::cached_unit`].
    pub fn remember_unit(&self, key: u64, unit: &RenderedUnit) {
        if let Some(database) = self.summary_database() {
            let _ = database.put_unit(key, unit);
        }
    }

    /// **Which rendering this root produced last** — see `cache_db`'s `UNIT_ROOTS`.
    ///
    /// The walk that computes a rendering's key is 63–70 ms on the standard library's 256 files, and every session pays
    /// it once. This row is the way from the root — which a caller has before the closure exists — to that key; the
    /// rendering it names is validated against the texts of the files **it** says it was built from
    /// (`RenderedUnit::walked`), so a stale row is a miss rather than a wrong answer.
    pub fn cached_unit_root(&self, root: &str) -> Option<u64> {
        self.summary_database()?.unit_root(root).ok().flatten()
    }

    pub fn remember_unit_root(&self, root: &str, units_key: u64) {
        if let Some(database) = self.summary_database() {
            let _ = database.put_unit_root(root, units_key);
        }
    }

    /// **Collect the rows nothing references** — the idle step, never a query.
    ///
    /// A write transaction like any other, so it runs beside a reader and needs no exclusive handle. **Compaction
    /// is not here**, and the reason is worth keeping: it rewrites the file and takes `&mut`, while the handle this
    /// store holds comes from [`crate::cache_db::shared`] and is shared with every other store in the process. A
    /// collection is what stops the database growing with rows nothing references; compaction is a separate job for
    /// a moment when nobody else holds the handle.
    pub fn collect_the_cache(&mut self) -> Option<cache::cache_db::Collected> {
        self.summary_database()
            .and_then(|database| database.collect())
    }

    /// Commit whatever the database is holding — the end of a slice.
    pub fn flush_summaries(&self) {
        if let Some(database) = self.summary_database() {
            database.flush();
        }
    }

    /// Rows and bytes of the summary database, when it is in use.
    pub fn summary_database_sizes(&self) -> Option<cache::cache_db::DatabaseSizes> {
        self.summary_database()
            .and_then(|database| database.sizes())
    }

    pub fn stats(&self) -> StoreStats {
        self.stats
    }

    /// Tell the index what the **compilation** defines, so that the conditions stored in every summary can be
    /// evaluated: the compiler's predefined names (see `Toolchain::macros`) and the command line's `-D`s.
    ///
    /// Not part of the store's key, and that is the point: a summary records the *question* each `#if` asks, and
    /// the answer belongs to the compilation. The same summary is served to a session configured with `-DX` and to
    /// one that is not, and they get different answers to "was this code compiled" without either of them being
    /// re-indexed — which is what keeps `-DX` from invalidating a project's cache. See
    /// [`crate::index::environment`].
    pub fn with_macros(mut self, macros: Marked) -> Self {
        self.index = std::mem::take(&mut self.index).with_macros(macros);
        self
    }

    /// Every summary loaded so far — the project as the store currently understands it.
    pub fn index(&self) -> &ProjectIndex {
        &self.index
    }

    /// How many include searches the store is remembering — see [`MAX_INCLUDE_SEARCHES`] for the bound and
    /// [`crate::MemoryReport`] for who asks.
    pub fn include_search_count(&self) -> Option<usize> {
        self.include_searches.lock().ok().map(|held| held.len())
    }

    /// **The walk contributions this store holds** — see [`crate::index::walk_cache::WalkCache`].
    ///
    /// Exposed for the two places that are *about* the table rather than about a walk: the memory report, and the
    /// save/restore of the unit cache. A walk receives it by parameter — see [`crate::TranslationUnit::walk`] — so
    /// that the store, not a static, is what owns it.
    pub(crate) fn contributions(&self) -> &index::walk_cache::WalkCache {
        &self.walk_cache
    }

    /// **Write the sharing cache into the project's database** — the end of a run, so the next one starts warm.
    ///
    /// It used to be a `sharing.bin` beside the database: one file, written whole, decoded whole on every start. The
    /// rows now go into their own table in **one transaction**, and a row that cannot be decoded later is a miss
    /// rather than a lost entry — the same rule the summaries follow. `0` when this project has no database at all,
    /// which is a session with the cache turned off rather than a failure.
    pub(crate) fn save_the_contributions(&self) -> usize {
        let Some(database) = self.summary_database() else {
            return 0;
        };
        let entries = self.contributions().saved();
        if entries.is_empty() {
            return 0;
        }
        let encoded: Vec<(u64, Vec<u8>)> = entries
            .into_iter()
            .map(|(key, contribution)| {
                (key, index::walk_cache_codec::encode_one(key, &contribution))
            })
            .collect();
        database.put_contributions(&encoded).unwrap_or(0)
    }

    /// **Read the sharing cache back from the database** — a warm start, and nothing else.
    ///
    /// A table that cannot be read, or a row whose bytes do not decode, is a cold start: the walk is always correct
    /// without this cache, and how many entries were restored is what tells "it loaded nothing" apart from "it did
    /// not run".
    pub(crate) fn load_the_contributions(&self) -> usize {
        let Some(database) = self.summary_database() else {
            return 0;
        };
        let Ok(rows) = database.contributions() else {
            return 0;
        };
        let mut entries = Vec::with_capacity(rows.len());
        for (key, bytes) in rows {
            if let Some(contribution) = index::walk_cache_codec::decode_one(&bytes) {
                entries.push((key, contribution));
            }
        }
        let restored = entries.len();
        self.contributions().restore(entries);
        restored
    }

    /// **What the file directs, without parsing it** — see [`FileIndexer::directive_summary`](crate::index::FileIndexer::directive_summary).
    ///
    /// `None` when the file cannot be read. The indexer is built the way every summary this store builds is: the
    /// configuration, the seed the index has collected, and nothing else — a directive reading has no use for macro
    /// bodies or for a scanned include list.
    ///
    /// # Why it is remembered
    ///
    /// Because one index step asks for it **several times** and it is not free: a lex, a directive scan, an
    /// evaluation of every conditional in the file, and a filesystem search per `#include` — measured at
    /// **16 ms for a 55 KB source** on a real project. The step that read a file the reader is editing asked three
    /// times (the wave's decision, the timeline's walk, and the rendering's directive half), and the same reading
    /// came back each time because the text had not moved between them.
    ///
    /// The key is the file and **the hash of the text it was read from**, so an edit misses and the next read
    /// rescans; `env_hash` is not needed because this reading is the file's own `#define`s and `#include`s, which no
    /// other file's environment changes. Bounded: the entries are small and the table is cleared when it fills.
    pub fn directive_summary(&self, path: &Path) -> Option<std::sync::Arc<FileSummary>> {
        let source = self.files.read(path)?;
        let hash = content_hash(&source);
        let key = normalize_path(path, cfg!(windows));

        if let Ok(known) = self.directives.lock()
            && let Some((held, summary)) = known.get(&key)
            && *held == hash
        {
            return Some(std::sync::Arc::clone(summary));
        }

        let summary = std::sync::Arc::new(
            FileIndexer::new(&self.files, &self.config)
                .with_seed(self.index.macros())
                .directive_summary(path, &source),
        );
        if let Ok(mut known) = self.directives.lock() {
            if known.len() >= MAX_DIRECTIVE_READINGS {
                known.clear();
            }
            known.insert(key, (hash, std::sync::Arc::clone(&summary)));
        }

        Some(summary)
    }

    /// **Index one file the way a compiler reads it** — render it, then parse the rendering.
    ///
    /// This is the architecture's main path: the raw text is lexed once (`rendered` was produced from exactly that
    /// token stream), the rendering is parsed, and every fact's range comes back through
    /// [`crate::FileSummary::map_into_the_file`] — see [`FileIndexer::index_rendering`]. The **declarations** are not
    /// read from the file's own text, which is the point: `bits/stl_bvector.h` writes `emplace_back`'s return type as
    /// `#if __cplusplus > 201402L … reference … #else void … #endif`, and only the rendering says which one this
    /// compilation means.
    ///
    /// **Two readings of the same text, and the summary is both.** The rendering's is the declaration half; the
    /// directives (`#define`, `#include`, the conditional regions) exist only in the text, because rendering *consumes*
    /// them — so they are read from the tokens, with no second parse. See [`FileIndexer::index_the_readings`], which is
    /// what this calls.
    ///
    /// The key carries the environment the rendering was cooked under ([`SummaryKey::env_hash`]), so two translation
    /// units that define different macros get two summaries rather than one that is wrong for one of them.
    ///
    pub fn index_the_rendering(
        &mut self,
        path: &Path,
        rendered: &cooked::RenderedCooked,
        environment: Option<&dyn MacroFacts>,
    ) -> Option<&FileSummary> {
        let source = self.files.read(path)?;
        let mut key = SummaryKey::new(content_hash(&source), self.context_hash(path));
        if let Some(facts) = environment {
            key = key.with_environment(environment_hash(facts));
        }
        let indexer = FileIndexer::new(&self.files, &self.config).with_seed(self.index.macros());
        // **Both readings**, not the rendering alone — see [`FileIndexer::index_the_readings`]. A header's `#define`s
        // are what its includers expand, so a summary built from the rendering alone leaves every file after it
        // rendering with its scope-opening macros unexpanded; measured as `std::Widget` answering
        // `NotDeclaredHere` while the header that declares it was in the index.
        let indexed = indexer.index_the_readings(path, &source, rendered, key);
        let summary = indexed.summary;
        self.index.insert(summary);
        self.index.summary(path)
    }
    /// **Parse one file now, from its own text** — the *raw* summary, whatever the index happens to hold.
    ///
    /// Not the same question as [`ProjectIndex::summary`](crate::ProjectIndex::summary): the index holds what was
    /// read there and then, and once a file has been cooked it holds the **rendering's** reading (which is the right
    /// answer for "what does the compiler see" and the wrong one for "what does this file say"). This builds the
    /// raw reading from the text as it stands, with the same seed every other build in this store uses — which is
    /// what makes it comparable with [`SummaryStore::directive_summary`] field by field.
    ///
    /// Nothing is stored; a parse paid for by a caller that wants to look at it and nothing else.
    pub fn parsed_summary(&self, path: &Path) -> Option<FileSummary> {
        let source = self.files.read(path)?;
        let key = SummaryKey::new(content_hash(&source), self.context_hash(path));
        Some(
            FileIndexer::new(&self.files, &self.config)
                .with_seed(self.index.macros())
                .index(path, &source, key),
        )
    }

    /// The index, for a caller that **read a file and has something to add to it** — the cooked reading
    /// ([`crate::Session::cook`]).
    ///
    /// Narrow on purpose, and the store is still the owner: what a caller may do here is say what one file was
    /// read *as*, not replace the index or re-key the summaries. Everything the store derives from the summaries
    /// (the include graph, the visibility memo) is recomputed by the index's own `insert`, so a caller cannot get
    /// that half out of step by forgetting it.
    pub fn index_mut(&mut self) -> &mut ProjectIndex {
        &mut self.index
    }

    /// The configuration every summary in this store is keyed against.
    ///
    /// Exposed because a caller cannot always reconstruct it: the watcher asks which files would search a given
    /// directory ([`crate::index::watch`]), and only the configuration knows. Read-only, and it has to stay that
    /// way — changing it under a store would leave summaries keyed against a context that is no longer the one
    /// being asked about, which is the state [`crate::SummaryKey`] exists to make impossible.
    pub fn config(&self) -> &CompilerConfig {
        &self.config
    }

    /// The summary for `path` **as it is now**, from disk when there is one.
    ///
    /// `None` when the file cannot be read: a deleted file, a path that is not a file. That is not an error a cache
    /// should report — the caller asked about a file that is not there, and the answer is that it has nothing to
    /// say about it. A file that reads but does not parse is a different matter, and gets a summary like any other:
    /// the parser is tolerant, and a summary of a file with errors is still what a partially working editor needs.
    ///
    /// The lookup is a single `read` of the entry named by [`SummaryStore::context_hash`] and the text's hash, and
    /// it is done before anything is parsed. On a hit the file itself is read, and the stored summary is
    /// **re-checked** against the filesystem — see `resolution_still_holds` below — which is the one thing about a
    /// summary that its key cannot name. What a hit does not do is parse, search for a *new* include, or write.
    pub fn get(&mut self, path: &Path) -> Option<&FileSummary> {
        let prepared = self.prepare(path);
        self.commit(path, prepared)
    }

    /// **Is the text this wave read still the text the file has?**
    ///
    /// A wave is **prepared** and **committed** at two different moments, and a file can be written in between. The
    /// commit would then insert the summary of the old text and record where the disk is *now* — the one state
    /// reconciliation can never leave, because the stamp matches the file, so nothing asks for a re-read and the index
    /// keeps facts about text nobody has (`docs/worklog.md` P1-7). The wave carries the hash of the text it
    /// was built from for exactly this question.
    pub(crate) fn the_wave_still_describes_the_file(
        &self,
        path: &Path,
        prepared: &Prepared,
    ) -> bool {
        let Some(written) = prepared.content_hash() else {
            return false;
        };
        let Some(source) = self.files.read(path) else {
            return false;
        };
        content_hash(&source) == written
    }

    /// **Everything [`SummaryStore::get`] does that does not change the store**: read the file, hash it, ask the
    /// disk, and — when the disk has nothing — parse it and write the answer down.
    ///
    /// Split out because it is the expensive half and it is a **pure function of the file**: a summary is made from
    /// the text, the configuration and the filesystem, with no reference to what the index already holds (the
    /// macro environment left the key for that reason — see `crate::cache`). So many files can be prepared at once,
    /// and [`SummaryStore::commit`] — the half that needs `&mut self` — applied to them in whatever order the caller
    /// wants the index to see them.
    pub fn prepare(&self, path: &Path) -> Prepared {
        // **And no early include scan**, which is a whole lex of the file that nothing here reads:
        // the scan exists so that a *wave* can put a file's includes on a shared frontier while
        // this one is still being parsed ([`SummaryStore::prepare_closure`]), and a caller
        // preparing one file has no frontier to feed. The includes come out of the parse either way
        // — `summary.includes` is the same answer — so the only thing this gives up is being told
        // about them a moment sooner, and what it saves is measured per keystroke, because a
        // rebuilt summary is exactly what an edit produces.
        self.prepare_inner(path, None, None)
    }

    /// **Prepare a file through the timeline that covers it** — one read, and it is the reading a compiler takes.
    ///
    /// # What this is for
    ///
    /// A file's summary is a function of its text **and of the replacement lists of everything it includes**: MSVC's
    /// `<vector>` writes `_STD_BEGIN` and `namespace std {` is in `yvals_core.h`, and `bits/stl_bvector.h` writes a
    /// return type once per `#if` branch. A parse of the file's own bytes can answer neither. The timeline can — it is
    /// the walk that had those files in force — and it is already in hand when this is called: the session holds it
    /// for the file it was built from, which is why [`Session::advance`](crate::Session) takes a file with a held
    /// timeline out of the wave and reads it here instead.
    ///
    /// # What it changes about the key
    ///
    /// The key carries the environment ([`SummaryKey::env_hash`]), because the reading is a function of it — the same
    /// rule [`SummaryStore::index_the_rendering`] follows. So a summary written here is found again by a later run
    /// **that has the same timeline**, and never by one that does not: the entry cannot be mistaken for a reading of
    /// the file's own text, which is the defect that made a stored reading survive the macro that produced it.
    ///
    /// # What a caller claims by using it
    ///
    /// That the second pass has nothing to repair for this file. It is the same claim
    /// [`crate::Session`]'s `Step::with_the_environment` makes, and it is true for a stronger reason than it used to
    /// be: the summary *is* the rendering, so the pass's own trigger (a split or guarded declaration) is already
    /// false for it.
    pub fn prepare_with_the_timeline(&self, path: &Path, unit: &TranslationUnit) -> Prepared {
        self.prepare_inner(path, None, Some(unit))
    }

    pub(crate) fn detached_read(
        &self,
        path: &Path,
        timeline: Option<std::sync::Arc<TranslationUnit>>,
    ) -> Option<DetachedRead<F>>
    where
        F: Clone,
    {
        let path = self
            .index
            .summary(path)
            .map(|summary| summary.path.clone())
            .unwrap_or_else(|| path.to_path_buf());
        let source = self.files.read(&path)?;
        let mut key = SummaryKey::new(content_hash(&source), self.context_hash(&path));
        let timeline = timeline.filter(|unit| unit.environment_of(&path).is_some());
        if let Some(view) = timeline
            .as_ref()
            .and_then(|unit| unit.environment_of(&path))
        {
            key = key.with_environment(environment_hash(&view));
        }
        Some(DetachedRead {
            dead_macros: self.dead_macros_for(&path),
            seed: self.index.macros().clone(),
            path,
            source,
            config: self.config.clone(),
            files: self.files.clone(),
            key,
            timeline,
        })
    }

    /// [`SummaryStore::prepare`] that says what the file includes **as soon as it knows** — before the parse.
    ///
    /// A file the disk has an answer for names its includes in that answer; a file that has to be parsed has its
    /// `#include` lines scanned first ([`FileIndexer::includes_of`]), which costs a fraction of the parse and is the
    /// same answer the parse will give. Either way `includes` is called once, with the resolved targets, before the
    /// expensive part starts — which is what lets [`SummaryStore::prepare_closure`] have other cores reading those
    /// files while this one is still busy with this one.
    fn prepare_telling(&self, path: &Path, includes: &mut dyn FnMut(&[PathBuf])) -> Prepared {
        self.prepare_inner(path, Some(includes), None)
    }

    /// The one body, with the early include notification and the timeline **both optional** — see
    /// [`SummaryStore::prepare`] for what the first caller wants, and
    /// [`SummaryStore::prepare_with_the_timeline`] for the last: a file whose unit is in hand is read as the program.
    fn prepare_inner(
        &self,
        path: &Path,
        mut includes: Option<&mut dyn FnMut(&[PathBuf])>,
        timeline: Option<&TranslationUnit>,
    ) -> Prepared {
        let Some(source) = ({ self.files.read(path) }) else {
            return Prepared {
                outcome: PreparedOutcome::Unreadable,
                with_environment: false,
                rendering: None,
                content_hash: None,
            };
        };
        // **Where this file sits in the timeline**, by the spelling the walk used — a unit's frames are keyed by the
        // include graph's spelling, and asking with the session's finds nothing. See [`Session::held_units`].
        let view = timeline.and_then(|unit| {
            let spelled = self
                .index
                .summary(path)
                .map(|summary| summary.path.clone())
                .unwrap_or_else(|| path.to_path_buf());
            unit.environment_of(&spelled)
        });
        let with_environment = view.is_some();
        // **The key knows which environment the reading is under** — see [`SummaryKey::env_hash`]. Without it the
        // second pass would write over the first pass's entry and a later reader could get either one.
        let mut key = SummaryKey::new(content_hash(&source), self.context_hash(path));
        if let Some(view) = view.as_ref() {
            key = key.with_environment(environment_hash(view));
        }

        {
            // (the decode is the database's, so the two timers it fed are zero — see `note_a_prepared_file`)
            // **The database, and only the database.**
            let stored = self
                .summary_database()
                .and_then(|database| database.summary(key))
                .ok_or(());
            if let Ok(stored) = stored
                && stored.key == key
            {
                // **The second half, timed apart from the decode**: re-running the include search for every
                // `#include` of a stored summary is what makes a hit trustworthy, and it is a filesystem search per
                // include — the one part of a warm start that looks like nothing in the code and can cost seconds.
                let still_holds = self.resolution_still_holds(path, &stored);

                if still_holds {
                    if let Some(tell) = includes.as_mut() {
                        let targets: Vec<PathBuf> = stored
                            .includes
                            .iter()
                            .filter_map(|include| include.resolved.clone())
                            .collect();
                        tell(&targets);
                    }
                    return Prepared {
                        outcome: PreparedOutcome::Stored(stored),
                        with_environment,
                        rendering: None,
                        content_hash: Some(key.content_hash),
                    };
                }
            }
        }

        // The scan is what tells a *wave* that there is work to hand out; a caller with no wave does not pay it,
        // and its own parse resolves the same `#include` lines a moment later.
        let scanned = match includes.is_some() {
            true => {
                let scanned = {
                    FileIndexer::new(&self.files, &self.config)
                        .with_seed(self.index.macros())
                        .scan_includes(path, &source)
                };
                if let Some(tell) = includes.as_mut() {
                    tell(&scanned.targets());
                }
                Some(scanned)
            }
            false => None,
        };

        let indexer = FileIndexer::new(&self.files, &self.config)
            .with_seed(self.index.macros())
            // Without a scan the sweep finds the `#include`s itself. With one it is handed them, so that the
            // search is not run twice for the same file.
            .with_scanned_includes_opt(scanned.as_ref())
            // **Whatever the unit walk already decided about this file's `#define`s.** `prepare` is the path a file
            // takes when a query needs it *before* the unit's re-read reaches it — and a header made only of
            // `#define`s is exactly the file the re-read skips (`mentions_one_of`), so without this its summary
            // keeps every guarded `#define` and a consumer decides the regions again, with a different environment.
            // See [`SummaryStore::dead_macros`].
            .without_these_macros(&self.dead_macros_for(path));
        // **The reading is the rendering's when the timeline is in hand**, and the timeline is what an index step
        // already holds for this file — see [`SummaryStore::prepare_with_the_timeline`]. The raw parse stays for
        // every other caller: a wave has no unit of its own, so what it can say about a file is what the file's own
        // bytes say, and the second pass refines it.
        let rendered = match (timeline, view) {
            (Some(unit), Some(view)) => Some(self.the_rendering_of(path, &source, unit, view, key)),
            _ => None,
        };
        // Whether the summary came from a rendering, decided before the value is moved out of the option.
        let from_a_rendering = rendered.is_some();
        let (summary, cooked) = match rendered {
            Some((summary, cooked)) => (summary, Some(cooked)),
            None => (indexer.index(path, &source, key), None),
        };

        // The one rule about the filesystem: a summary that records a *failed* search must not be stored, because
        // nothing in the key would notice the header appearing. See the module documentation.
        //
        // **And a summary that describes a *rendering* is not stored either**, for the same kind of reason: the key is
        // the file's text and the compilation's context, and a rendering is a function of the text **and of the
        // environment at the point the file was included** — two translation units that read one header differently
        // produce two renderings, and one key for both cannot describe what it holds. This is the line the rule was
        // missing: `prepare_with_the_timeline` builds exactly such a summary, and writing it under the text-only key
        // leaves a row the next session reads as the file's *own* reading. The reading is still in the index and
        // answers this session; it is only the cache that must not remember it.
        let stored = !from_a_rendering && !has_unresolved_includes(&summary);
        if stored {
            //
            // A failed write is not a failed lookup: the answer is in hand and in the index. Reporting it would turn
            // a read-only checkout — a perfectly ordinary way to work — into a broken editor.
            if let Some(database) = self.summary_database() {
                database.put(key, &summary);
                // **And what the summary belongs to.** A summary no `files` row references is what a collection
                // deletes, so the pair is written together (`SummaryCache` batches both into one transaction).
                database.note_file(path, key.content_hash, key.context_hash, 0, self.generation);
            }
        }

        Prepared {
            content_hash: Some(key.content_hash),
            outcome: PreparedOutcome::Built {
                summary,
                stored,
                unstored_because: (!stored).then_some(if from_a_rendering {
                    UnstoredBecause::Rendering
                } else {
                    UnstoredBecause::UnresolvedIncludes
                }),
                cooked,
            },
            with_environment: from_a_rendering,
            rendering: None,
        }
    }

    /// **The summary of one file, read as the program reads it** — lex, render through `unit`, parse the rendering,
    /// and put the file's directives back beside it.
    ///
    ///
    /// `FileMacros` is the one type that can answer a cook's questions out of a walk — the view is a **position** in
    /// the timeline and the definitions are the `Arc` bodies its indices point into — which is why this takes the
    /// unit rather than a materialised map. See [`crate::preprocess::cooked::FileMacros`].
    fn the_rendering_of(
        &self,
        path: &Path,
        source: &str,
        unit: &TranslationUnit,
        view: MacroView<'_>,
        key: SummaryKey,
    ) -> (FileSummary, CookedFile) {
        let seed = macros::MacroTable::from_marked(self.index.macros());
        let definitions = unit.definitions();
        let (tokens, _) = lex(source, &LexerConfig::default());
        let macros = { cooked::FileMacros::new(&view, &definitions, Some(&seed), true) };
        let macros = expansion_bindings(&macros, &self.config, path);
        let rendered = {
            cooked::cook_with_file(
                source,
                &tokens,
                &macros,
                Some(self.config.presumed_name_for(path).unwrap_or(path)),
            )
            .render()
        };

        // **The directives the caller may have read already.** For a file the index cannot describe — the one a
        // reader is editing — they were read to decide whether the file could be read through a timeline at all, and
        // `directive_summary` answers from its own table, so this costs nothing when it was read before it was
        // written. See [`crate::FileIndexer::with_directives`].
        let directives = self.directive_summary(path);

        let indexed = FileIndexer::new(&self.files, &self.config)
            .with_seed(self.index.macros())
            .without_these_macros(&self.dead_macros_for(path))
            .with_directives(directives.as_deref())
            .index_the_readings(path, source, &rendered, key);
        // **Both layers from one parse**: the summary (declarations + directives, what `commit` files as L1) and the
        // cooked reading (what a program saw, filed as L2). `CookedFile::from` says which four things those are.
        let cooked = CookedFile {
            declarations: indexed.summary.declarations.clone(),
            // **And the same local parameter table**, for the same reason: `DeclFact::parameters` is a handle into it.
            parameters: indexed.summary.parameters.clone(),
            macros: indexed.summary.macros.clone(),
            diagnostics: indexed.diagnostics,
            unplaced: indexed.unplaced,
        };
        (indexed.summary, cooked)
    }

    /// Put what [`SummaryStore::prepare`] made into the index, and count it.
    ///
    /// `path` is the file it was prepared for. The answer is what [`SummaryStore::get`] answers: the summary, or
    /// `None` for a file that could not be read.
    pub fn commit(&mut self, path: &Path, prepared: Prepared) -> Option<&FileSummary> {
        match prepared.outcome {
            PreparedOutcome::Unreadable => None,
            PreparedOutcome::Stored(stored) => {
                self.stats.reused += 1;
                // Filed under the path that asked, which is not necessarily the one recorded in the entry: the key
                // names the text, so two files with the same text share an entry. See `ProjectIndex::insert_at`.
                self.index.insert_at(path, stored);
                self.index.summary(path)
            }
            PreparedOutcome::Built {
                summary,
                stored,
                unstored_because,
                cooked,
            } => {
                self.stats.rebuilt += 1;
                if !stored {
                    self.stats.unstored += 1;
                    match unstored_because {
                        Some(UnstoredBecause::Rendering) => self.stats.unstored_rendering += 1,
                        Some(UnstoredBecause::UnresolvedIncludes) => {
                            self.stats.unstored_unresolved += 1;
                        }
                        None => {}
                    }
                }

                self.index.insert(summary);
                // **The rendering's reading, filed as the file's cooked one.** A file read through its timeline (an index
                // step after an edit, a cook) has both layers; `diagnostics` answers from the cooked reading, and a query
                // prefers it. Measured as the defect where a keystroke emptied a file's findings: the summary was written
                // and the reading was not.
                if let Some(cooked) = cooked {
                    self.index.insert_cooked(path, cooked);
                }
                self.index.summary(path)
            }
        }
    }

    /// **Prepare `roots` and — while they are being prepared — the files they include, and theirs**, on every core.
    ///
    /// # What this buys
    ///
    /// [`SummaryStore::prepare_many`] can only be as wide as the list it is given, and the list a session has is
    /// short at exactly the moment it matters: a project is one `.cpp` file whose closure is a hundred and fifty
    /// headers, and the headers are not on any list until the file naming them has been parsed. So a cold start reads
    /// the closure a level at a time, and a level is often three files wide.
    ///
    /// This does not wait for the parse. A worker that takes a file **scans its `#include` lines first** and puts the
    /// targets on the shared frontier, *then* parses — so the moment the first file has been lexed the whole graph
    /// below it is being walked by every other worker, breadth first, and the width of the work is the width of the
    /// include graph rather than of the level.
    ///
    /// # What it will not do
    ///
    /// * It reads only files `wanted` accepts — a session says "not one that is already in the index" — and only as
    ///   many as `budget` allows in total, so a call has a bounded cost whatever the closure is.
    /// * It changes nothing in the store: the answers are [`Prepared`] values, and what the caller does with them
    ///   (commit them, keep them for later, drop them) is its own decision. A file prepared and never committed
    ///   cost a parse and left a cache entry, which is where it would have been anyway.
    /// * It names no order. The caller commits in the order *it* wants the index to see files in.
    ///
    /// A panic in a worker is carried out of the call and raised on the calling thread, after every worker has
    /// stopped: a worker that died holding "one file in flight" would otherwise leave the others waiting for a
    /// result that is never coming.
    pub fn prepare_closure(
        &self,
        roots: &[PathBuf],
        wanted: impl Fn(&Path) -> bool + Sync,
        budget: usize,
        workers: usize,
    ) -> Vec<(PathBuf, Prepared)> {
        use std::sync::{Condvar, Mutex};

        struct Frontier {
            waiting: std::collections::VecDeque<PathBuf>,
            seen: HashSet<String>,
            in_flight: usize,
            done: Vec<(PathBuf, Prepared)>,
            panic: Option<Box<dyn std::any::Any + Send>>,
        }

        let mut frontier = Frontier {
            waiting: std::collections::VecDeque::new(),
            seen: HashSet::new(),
            in_flight: 0,
            done: Vec::new(),
            panic: None,
        };
        for root in roots {
            if frontier.seen.insert(normalize_path(root, cfg!(windows))) {
                frontier.waiting.push_back(root.clone());
            }
        }
        let budget = budget.max(frontier.waiting.len());

        let shared = (Mutex::new(frontier), Condvar::new());
        let lock = || {
            shared
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        };

        let work = || {
            loop {
                let path = {
                    let mut frontier = lock();
                    loop {
                        if frontier.panic.is_some() {
                            break None;
                        }
                        if let Some(path) = frontier.waiting.pop_front() {
                            frontier.in_flight += 1;
                            break Some(path);
                        }
                        if frontier.in_flight == 0 {
                            break None;
                        }
                        frontier = shared
                            .1
                            .wait(frontier)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                };
                let Some(path) = path else {
                    shared.1.notify_all();
                    return;
                };

                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.prepare_telling(&path, &mut |targets| {
                        let mut frontier = lock();
                        let mut added = false;
                        for target in targets {
                            if frontier.seen.len() >= budget {
                                break;
                            }
                            if !wanted(target)
                                || !frontier.seen.insert(normalize_path(target, cfg!(windows)))
                            {
                                continue;
                            }
                            frontier.waiting.push_back(target.clone());
                            added = true;
                        }
                        drop(frontier);
                        if added {
                            shared.1.notify_all();
                        }
                    })
                }));

                let mut frontier = lock();
                frontier.in_flight -= 1;
                match outcome {
                    Ok(prepared) => frontier.done.push((path, prepared)),
                    Err(payload) => frontier.panic = Some(payload),
                }
                drop(frontier);
                shared.1.notify_all();
            }
        };

        let workers = workers.clamp(1, index_pool().current_num_threads());
        if workers <= 1 {
            work();
        } else {
            index_pool().install(|| {
                rayon::scope(|scope| {
                    for _ in 1..workers {
                        scope.spawn(|_| work());
                    }
                    // The calling thread is a worker too — and the one that finishes the job if no thread could start.
                    work();
                });
            });
        }

        let mut frontier = shared
            .0
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(payload) = frontier.panic.take() {
            std::panic::resume_unwind(payload);
        }

        frontier.done
    }

    /// [`SummaryStore::prepare`] for many files at once, on as many threads as the machine has cores.
    ///
    /// The answers are in the order of `paths`, so a caller that commits them in that order gets exactly the index
    /// it would have got one file at a time. A single file (or a single core) is prepared on the calling thread:
    /// a thread is not worth starting for one parse.
    ///
    /// The workers take the next unprepared file from a shared counter rather than a fixed share each, because the
    /// files are wildly unequal (a 3 KB header beside a 400 KB one) and a fixed split leaves cores idle behind the
    /// biggest. Their stacks are larger than the default, because the parser recurses on nesting depth and a
    /// worker must not be the place a deeply nested header first overflows.
    pub fn prepare_many(&self, paths: &[PathBuf]) -> Vec<Prepared> {
        parallel_map(paths, |path| self.prepare(path))
    }

    /// Index `entry` **and everything it includes**, so that the declarations the file can see are in the index.
    ///
    /// The one call that makes the store's cache worth having on a real project. [`SummaryStore::get`] answers for
    /// one file and records where that file's `#include`s resolved; this follows those edges until it runs out of
    /// them, asking the cache at every step. That is what turns `#include <vector>` from a line the analysis
    /// cannot follow into 185 summarised files that the next session reads in milliseconds.
    ///
    /// # It follows the *summaries*, not the syntax
    ///
    /// The traversal needs no second parse and no separate graph walk, because a summary already records the path
    /// each of its includes resolved to — see [`IncludeFact::resolved`]. So the loop is: ask the store for a file,
    /// read the resolved targets out of the answer, repeat. Every level is a cache lookup, which is also why this
    /// is cheap on the second call: the files come back from disk and no parse happens at all.
    ///
    /// The alternative — parse the translation unit twice, once to build a graph and once to index — would pay the
    /// most expensive step in the crate twice for information the first pass already had.
    ///
    /// # What it does not do
    ///
    /// * **No macro environment.** Each file is indexed on its own, so a header's conditions are decided without
    ///   the `-D`s of the translation unit that includes it. That is the expensive layer
    ///   (P3) and keeps it separate on purpose: feeding the macro environment in means the key must name it, which
    ///   invalidates every stored summary in every project.
    /// * **No scheduling and no watching.** The caller says when. A file that changes afterwards is
    ///   [`SummaryStore::invalidate`]'s question, not this one's.
    /// * **No completeness claim.** [`IncludeIndex::not_indexed`] names every file the walk reached and did not
    ///   open, with why — a budget that truncated silently would make a partial index look like a whole one, which
    ///   is the failure `Known` exists to prevent one layer up.
    ///
    /// # The budget
    ///
    /// A file count, a depth, and both are reported rather than enforced quietly. The measured worst case is
    /// `<bits/stdc++.h>` at 359 files, so the default leaves room for a project far larger than that while still
    /// bounding what one call can cost; see [`IncludeBudget::default`].
    pub fn index_includes_from(&mut self, entry: &Path, budget: IncludeBudget) -> IncludeIndex {
        let before = self.stats;
        let mut outcome = IncludeIndex::default();

        // A file reached twice is one file: `#include <vector>` written in twenty headers is twenty edges and one
        // node, and the second visit would either re-ask the cache or re-parse. The root is also the only seed.
        let mut seen: HashSet<String> = HashSet::new();
        let mut pending: Vec<(PathBuf, usize)> = vec![(entry.to_path_buf(), 0)];

        while let Some((path, depth)) = pending.pop() {
            if !seen.insert(normalize_path(&path, cfg!(windows))) {
                continue;
            }

            if outcome.indexed.len() >= budget.max_files {
                outcome.not_indexed.push(NotIndexed {
                    path,
                    reason: NotIndexedReason::Budget,
                });
                continue;
            }

            if depth > budget.max_depth {
                outcome.not_indexed.push(NotIndexed {
                    path,
                    reason: NotIndexedReason::Depth,
                });
                continue;
            }

            // Unreadable is a real case and not an error: the target resolved a moment ago, and the walk is not
            // the thing that gets to complain about the file having moved since.
            let Some(summary) = self.get(&path) else {
                outcome.not_indexed.push(NotIndexed {
                    path,
                    reason: NotIndexedReason::Unreadable,
                });
                continue;
            };

            let includes: Vec<IncludeFact> = summary.includes.clone();
            outcome.indexed.push(path.clone());

            // Reversed onto the stack so that they come off it in the order the file writes them. A stack is the
            // whole reason this walk needs no recursion, but it turns "the includes, in order" into "the includes,
            // backwards" unless the push is reversed — and the order is worth keeping: it is the order a compiler
            // reads them in, and the order a caller showing what was indexed expects to see.
            for include in includes.into_iter().rev() {
                match include.resolved {
                    Some(target) => pending.push((target, depth + 1)),
                    None => outcome.unresolved.push(UnresolvedEdge {
                        from: path.clone(),
                        spelling: include.spelling.to_string(),
                        range: include.range,
                    }),
                }
            }
        }

        // **The second pass**, and the reason it is here rather than inside the loop: a file whose scopes come out
        // of a macro body needs the files it includes to be indexed first, and the walk above cannot have that.
        // See [`SummaryStore::prepare_the_re_read`] for the filter and for what is deliberately not stored.
        let truncated = !outcome.not_indexed.is_empty();
        let indexed = outcome.indexed.clone();
        let plan = self.prepare_the_re_read(&indexed, &[], truncated, false);
        outcome.re_read = self.commit_the_re_read(plan);

        outcome.stats = self.stats.since(before);
        outcome
    }

    /// Re-read the files whose **reading depends on a macro body** the walk could not see the first time.
    ///
    /// # Why a second pass exists at all
    ///
    /// A file's scopes can depend on the replacement list of a macro it invokes, and that list is usually in a file
    /// the file *includes*: MSVC's `<vector>` writes `_STD_BEGIN` and `namespace std {` is in `yvals_core.h`, so
    /// every one of the 165 declarations that header contributes is scoped by another file's text. Building that
    /// environment needs the included file's summary, and the walk above reads a file **before** the files it
    /// includes — it cannot be otherwise, because a file's own `#include`s are a product of parsing it. So the
    /// first pass reads each file with whatever evidence the index had (usually none), and this pass re-reads the
    /// ones whose answer could have changed now that the whole closure is in hand.
    ///
    /// # Which files those are, and why that is a *sound* filter rather than a guess
    ///
    /// The candidate set is: a file whose text mentions a name the closure defines with a **structural** body
    /// (`namespace X {` or `}`, see [`cpp_parser::shape_of_a_body`]). The filter can only ever *add* work — a file
    /// that does not mention such a name cannot have a reading that depends on one, because the reading is asked at
    /// an invocation of that name — so a mention inside a comment or a string costs one re-parse and never a wrong
    /// summary. Measured on MSVC's STL: 33 of the 109 files in the closure of `<vector>`, `<string>` and `<map>`.
    ///
    /// # What is *not* written to disk
    ///
    /// A reading is only as good as the closure behind it, so a summary read under a **truncated** one is kept in
    /// memory and not stored: the walk's budget and depth limits are the caller's, they are not part of the key, and
    /// an entry written under a partial closure would be served to the next run as if the evidence had been
    /// complete. The same rule as a failed `#include`, for the same reason — see [`SummaryStore::get`] — and it is
    /// counted rather than silent.
    ///
    /// The second pass of [`SummaryStore::index_includes_from`], for a caller that indexes **file by file**.
    ///
    /// [`SummaryStore::get`] reads one file with whatever evidence the index has at that moment, and for a file
    /// whose scopes come out of a macro body the evidence is usually not there yet: MSVC's `<vector>` writes
    /// `_STD_BEGIN` and `namespace std {` is in `yvals_core.h`, which `<vector>` *includes* — and a file is read
    /// before the files it includes, because its own `#include`s are a product of parsing it. A caller that walks a
    /// closure one file at a time ([`crate::Session`]) therefore has to ask for this pass once the closure is in
    /// hand, or every reading it holds is the one from before the evidence arrived.
    ///
    /// Measured: without this, the driver answers **0/9** on MSVC's STL where the same index built by
    /// [`SummaryStore::index_includes_from`] answers 9/9 — `std::basic_string` is spelled `basic_string` at file
    /// scope when `_STD_BEGIN`'s body is not read, so the name the query asks about is not in the file.
    ///
    /// `files` are the ones this caller has just **parsed** — a summary read from the disk cache carries whatever
    /// reading it was stored with, and a file whose text did not change cannot have a different one. Returns how
    /// many were re-read.
    pub fn re_read_where_a_body_decides(
        &mut self,
        files: &[PathBuf],
        units: &[std::sync::Arc<TranslationUnit>],
    ) -> usize {
        let plan = self.prepare_the_re_read(files, units, false, true);
        self.commit_the_re_read(plan)
    }

    /// **Put what [`SummaryStore::prepare_the_re_read`] worked out into the index.**
    ///
    /// The cheap half: one `ProjectIndex::insert` per file the pass re-read, and nothing read, parsed or walked. The
    /// pair exists because of what the write lock costs — measured on this project, a slice of four files held it for
    /// **572 ms**, and the whole of that was the pass above.
    ///
    /// # What it refuses to overwrite
    ///
    /// A reading is only applied when the file's summary **is still the one the pass re-read**: the key names the
    /// text, so a key that moved means something read that file again in between — a request's `catch_up`, which
    /// builds a summary from text this plan never saw — and the newer reading is the right one. The check costs a
    /// lookup and it is what makes the split safe rather than merely fast; the file is simply left for the next pass,
    /// which will re-read it from the text it now has.
    pub fn commit_the_re_read(&mut self, plan: ReRead) -> usize {
        // **L2 first: the rendering, filed as the file's cooked reading.** The summary below is untouched by it — that
        // is the whole point of the split (design note §2.1), and the guard
        // `a_rendering_is_not_left_in_the_cache_for_the_next_session` is what fails if it is ever written over instead.
        //
        // **And written down**, because a refinement's artifact no longer has a stored summary to ride with: phase 2
        // files the rendering as the cooked reading and leaves L1 alone, so this record is the only thing a warm start
        // can serve. Measured: a served refinement is 1.2 ms against 45 ms rebuilt (`docs/refinement.md` §3.2).
        for (path, cooked) in plan.cooked {
            self.put_the_cooked_reading(&path, &cooked);
            self.index.insert_cooked(&path, cooked);
        }
        let mut re_read = 0;
        for (mut rebuilt, stored) in plan.rebuilt {
            let Some(current) = self.index.summary(&rebuilt.path).map(|summary| summary.key) else {
                continue;
            };
            // **The plan refined *this* reading.** `content_hash` and `context_hash` are what says so — the same
            // text, read for the same configuration — and a key that moved in either means something read that file
            // again in between, so the plan is left for the next pass, exactly as before.
            //
            // The key's **environment** part is *not* compared, and that is the correction: the first pass builds a
            // summary through `prepare_with_the_environment` (its key carries `env_hash`), while the re-read refines
            // that same reading towards the rendering and can only name the text and the configuration. Comparing the
            // whole key refused every re-read of a file the first pass had given an environment — silently, which is
            // how a rebuilt summary with `Widget` scoped to `std` was dropped while the index kept the raw reading.
            if current.content_hash != rebuilt.key.content_hash
                || current.context_hash != rebuilt.key.context_hash
            {
                continue;
            }
            // The reading the file is identified by is the one the index holds; the re-read changed its **content**.
            rebuilt.key = current;
            self.commit_reread(rebuilt, stored);
            re_read += 1;
        }
        re_read
    }

    /// **The closure a file is read in, as one number** — the key that makes a refined reading storable.
    ///
    /// A summary refined under its closure's macro bodies is a function of the file's text **and of every file the
    /// closure reaches**, and the reading used to be thrown away at the end of every run for exactly that reason: the
    /// cache key named the text and the configuration, and a later run could not say which environment the reading was
    /// taken under. This is that missing part — hash `(path, content_hash)` for every file in the closure, breadth-first
    /// from the file.
    ///
    /// **The root is the file itself, and it is load-bearing.** `api.h` read inside `main.cpp`'s program is a different
    /// reading from `api.h` read alone, and the closure of `api.h` is the same number in both — so a refinement is only
    /// stored when the environment it was read in is this file's own closure, and never from a unit another file roots.
    ///
    /// **A closure the index does not fully hold is still an identity.** An unresolved include, or a file the index does
    /// not have, is hashed as that state rather than refusing the whole key: measured on `EmmyLuaCodeStyle`, refusing
    /// cost **1445 of 1745** files. The state is stable, so it is the honest answer.
    pub fn the_closure_fingerprint(&self, path: &Path) -> Option<u64> {
        self.the_closure_fingerprint_of(path, true, true)
    }

    /// **The same number, with the root file's own text optionally left out.**
    ///
    /// The environment a closure composes deliberately excludes the root's own `#define`s — the renderer reads those
    /// itself, in order, from offset 0 (`the_indexed_environment`) — so the root's text is not an input to it. The
    /// environment cache is keyed by this witness, and a reader typing a function body changes the root's text and
    /// nothing else: with the text counted, every keystroke would invalidate the environment it did not change.
    ///
    /// `refuse_a_missing_summary` is the difference between the two callers: a *record key* must not be computed for
    /// a closure the index does not fully hold (a collision would serve a record for text it was not written from),
    /// while a *witness* hashes "not indexed" as a state — the environment walk skips such a file, so a file that
    /// arrives later changes the witness and the environment is rebuilt.
    fn the_closure_fingerprint_of(
        &self,
        path: &Path,
        the_root_text_counts: bool,
        refuse_a_missing_summary: bool,
    ) -> Option<u64> {
        const THE_WIDEST_CLOSURE: usize = 8192;
        /// A domain separator, so that "unresolved `x.h`" cannot collide with a path that happens to hash the same.
        const UNRESOLVED_INCLUDE: u64 = 0x8f3a_2c11_5e6b_9d07;
        /// And one for a file the index has not read, when the caller tolerates that.
        const MISSING_SUMMARY: u64 = 0x51d0_c0de_9a3b_7e21;
        let root = normalize_path(path, cfg!(windows));
        // The constant that stood here is gone: an absent summary answers `None`, not a value that collides.
        let mut seen: HashSet<String> = HashSet::new();
        let mut pending: std::collections::VecDeque<PathBuf> = std::collections::VecDeque::new();
        let mut parts: Vec<u64> = Vec::new();
        pending.push_back(path.to_path_buf());
        while let Some(next) = pending.pop_front() {
            let key = normalize_path(&next, cfg!(windows));
            if !seen.insert(key.clone()) {
                continue;
            }
            if seen.len() > THE_WIDEST_CLOSURE {
                return None;
            }
            // **The index's own spelling**, which is the normalized one — the index stores `c:/…` and a session hands
            // `C:\…`. Looked up raw, every closure past the first file was "not indexed" and every fingerprint came
            // back empty.
            let Some(summary) = self.index.summary(Path::new(&key)) else {
                // **A member the index cannot describe has no fingerprint at all.** It used to contribute a
                // constant, which made two different texts of the same unindexed header produce the *same* key —
                // and that header is exactly the file whose text just changed. A miss is correct; a collision is
                // a record served for text it was not written from.
                if refuse_a_missing_summary {
                    return None;
                }
                parts.push(fnv1a64(key.as_bytes()) ^ MISSING_SUMMARY);
                continue;
            };
            let mut bytes = Vec::with_capacity(16 + key.len());
            bytes.extend_from_slice(key.as_bytes());
            if the_root_text_counts || key != root {
                bytes.extend_from_slice(&summary.key.content_hash.to_le_bytes());
            } else {
                bytes.extend_from_slice(&0u64.to_le_bytes());
            }
            parts.push(fnv1a64(&bytes));
            for include in &summary.includes {
                match include.resolved.as_ref() {
                    Some(resolved) => pending.push_back(resolved.clone()),
                    None => parts.push(fnv1a64(include.spelling.as_bytes()) ^ UNRESOLVED_INCLUDE),
                }
            }
        }
        parts.sort_unstable();
        let mut bytes = Vec::with_capacity(parts.len() * 8);
        for part in parts {
            bytes.extend_from_slice(&part.to_le_bytes());
        }
        Some(fnv1a64(&bytes))
    }

    /// **The macro environment a file is rendered in, cached against the witness that produced it.**
    ///
    /// See the field's note: a cook needs this twice (the stored record's key and the rendering's environment) and a
    /// keystroke changes neither. `None` when the closure is not fully indexed — a caller's answer is "no environment
    /// yet", not an empty one.
    pub(crate) fn the_environment(
        &self,
        path: &Path,
    ) -> Option<(u64, std::sync::Arc<MacroEnvironment>)> {
        let key = (
            normalize_path(path, cfg!(windows)),
            self.context_hash(path),
            0,
        );
        let witness = self.the_closure_fingerprint_of(path, false, false)?;
        let tick = self
            .environment_clock
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut hit = None;
        if let Ok(mut cache) = self.environments.lock()
            && let Some(entry) = cache.get_mut(&key)
            && entry.0 == witness
        {
            entry.3 = tick;
            hit = Some((entry.1, entry.2.clone()));
        }
        if let Some(hit) = hit {
            return Some(hit);
        }
        let environment = std::sync::Arc::new(self.the_indexed_environment(path)?);
        let fingerprint = environment.fingerprint();
        if let Ok(mut cache) = self.environments.lock() {
            if cache.len() >= 8
                && !cache.contains_key(&key)
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.3)
                    .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
            cache.insert(key, (witness, fingerprint, environment.clone(), tick));
        }
        Some((fingerprint, environment))
    }

    /// The environment alone, for a caller that does not need its fingerprint.
    pub(crate) fn an_environment_of(
        &self,
        path: &Path,
    ) -> Option<std::sync::Arc<MacroEnvironment>> {
        self.the_environment(path)
            .map(|(_, environment)| environment)
    }

    /// **The environment for one file's own compilation**, not the session's default one. The seed is used
    /// directly rather than through the memo, because the memo is keyed by path and context and two compilations of
    /// one header are two different environments.
    pub(crate) fn the_environment_from(
        &self,
        path: &Path,
        seed: &Marked,
    ) -> Option<(u64, std::sync::Arc<MacroEnvironment>)> {
        // **The seed is part of the key.** One header has a different environment per unit that includes it, and
        // the memo keyed by path alone would answer the first unit's macros to the second.
        let key = (
            normalize_path(path, cfg!(windows)),
            self.context_hash(path),
            seed.fingerprint(),
        );
        let witness = self.the_closure_fingerprint_of(path, false, false)?;
        let tick = self
            .environment_clock
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut cache) = self.environments.lock()
            && let Some(entry) = cache.get_mut(&key)
            && entry.0 == witness
        {
            entry.3 = tick;
            return Some((entry.1, entry.2.clone()));
        }
        let environment = std::sync::Arc::new(self.the_indexed_environment_from(path, Some(seed))?);
        let fingerprint = environment.fingerprint();
        if let Ok(mut cache) = self.environments.lock() {
            if cache.len() >= 8
                && !cache.contains_key(&key)
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, entry)| entry.3)
                    .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
            cache.insert(key, (witness, fingerprint, environment.clone(), tick));
        }
        Some((fingerprint, environment))
    }

    /// **The environment half of a cooked record's key**: the macros in force for this file, hashed.
    ///
    /// The records keyed on [`SummaryStore::the_closure_fingerprint`] before this, which hashes the content of every
    /// file in the closure. That is stable under nothing: a header edited in its comments changes every closure that
    /// includes it and leaves every environment alone, so a record written before the edit answered nothing after it.
    /// The environment fingerprint is what a cooked reading is actually a reading *of* — measured sharing on one
    /// project: **82 translation units, 8 distinct environments**.
    ///
    /// **The refinement mark keeps the closure fingerprint**, and that is not an oversight: it is written by
    /// `mark_the_reading_as_refined` under `SummaryKey::with_environment(the_closure_fingerprint)` and read back by
    /// `the_stored_refinement_mark` the same way. Moving one of the two made the mark unfindable — measured as
    /// `a_refinement_is_served_to_the_next_session` answering `stored_refinements_served: 0`.
    fn the_record_environment(&self, path: &Path) -> Option<u64> {
        // Through the cache: a cook asks for this and then for the environment itself, and building it twice was
        // **375 ms of one keystroke's write lock** on neovim's `main.c`.
        self.the_environment(path)
            .map(|(fingerprint, _)| fingerprint)
    }

    /// **Record that the second pass found nothing to repair in a file** — the half of the cache a rebuilt summary
    /// cannot express, and the one that keeps the timelines unbuilt on a restart.
    ///
    /// A file the pass skipped is a file whose reading is already the one the program implies, so the reading can be
    /// served next time like any refinement — under its own closure key. Without this, a skipped file is re-examined on
    /// every start, and the timelines its slice needs are built every time for the few files that *do* need one.
    fn mark_the_reading_as_refined(&self, path: &Path) {
        let Some(summary) = self.index.summary(path) else {
            return;
        };
        let Some(fingerprint) = self.the_closure_fingerprint(path) else {
            return;
        };
        let mut marked = summary.clone();
        marked.key = SummaryKey::new(marked.key.content_hash, marked.key.context_hash)
            .with_environment(fingerprint);
        store_it(&self.summary_database(), path, &marked, self.generation);
        if let Ok(mut marks) = self.refined_marks.lock() {
            marks.insert(normalize_path(path, cfg!(windows)));
        }
    }

    /// **Has this store decided that a file's reading needs no repair?** — the answer the session's `is_refined` needs
    /// for a file the second pass marked rather than rebuilt, which is the ordinary case.
    pub fn is_marked_refined(&self, path: &Path) -> bool {
        self.refined_marks
            .lock()
            .is_ok_and(|marks| marks.contains(&normalize_path(path, cfg!(windows))))
    }

    /// **The refined reading of a file, when the cache already holds it for this file's own closure** — the fast path
    /// that makes a second start skip the second pass instead of redoing it.
    ///
    /// `None` means "not stored for the program as it is now", and the caller pays for the pass as before. A hit is
    /// verified the same way a normal cache hit is ([`SummaryStore::resolution_still_holds`]), because a header that
    /// moved changes the program without changing any text the key names.
    pub fn the_stored_refinement(&self, path: &Path) -> Option<FileSummary> {
        self.the_stored_refinement_reason(path).ok()
    }

    /// Why a stored refinement is not usable, named — the instrument the hit-rate measurements needed.
    fn the_stored_refinement_reason(&self, path: &Path) -> Result<FileSummary, &'static str> {
        let Some(source) = self.files.read(path) else {
            return Err("no text");
        };
        let Some(fingerprint) = self.the_closure_fingerprint(path) else {
            return Err("no fingerprint");
        };
        let key = SummaryKey::new(content_hash(&source), self.context_hash(path))
            .with_environment(fingerprint);
        let Some(database) = self.summary_database() else {
            return Err("no database");
        };
        let Some(stored) = database.summary(key) else {
            return Err("not stored");
        };
        if stored.key != key {
            return Err("key moved");
        }
        if !self.resolution_still_holds(path, &stored) {
            return Err("resolution moved");
        }
        Ok(stored)
    }

    /// **Put a refined reading the cache held into the index** — the commit half of
    /// [`SummaryStore::take_the_stored_refinements`].
    pub fn apply_a_stored_refinement(&mut self, summary: FileSummary) {
        self.commit_reread(summary, true);
    }

    /// **Write one file's cooked reading down**, keyed exactly as its refinement is.
    ///
    /// The record is the L2 answer for the file — what the *program* declares of it — and it is what makes a stored
    /// refinement servable. A summary alone cannot: it says what the file's own text declares, so serving one marked
    /// the file refined while the index held no cooked reading, and everything that answers from a reading answered
    /// `None` (traced: `cooked=false summary=true refined=true`, two `checks` fixtures lost every finding).
    ///
    /// The key is [`SummaryStore::the_closure_fingerprint`]'s: the file's content, the compilation context, and the
    /// content of its whole closure. A rendering is a function of exactly those, which is why one key serves both.
    /// **Write one file's cook with the rendering it was read from** — the record a cook *hit* is served from.
    ///
    /// The facts alone are enough for a warm start's refinement (it files them and marks the rendering owed); they are
    /// not enough for a hit, because every query that answers from a tree needs the rendering — the text and the span
    /// of every token, origins included. A per-file cook has both in hand and writes both; a program read has no
    /// per-file spans and writes the facts alone ([`SummaryStore::put_the_cooked_reading`]).
    pub fn put_the_cooked_reading_with_rendering(
        &self,
        path: &Path,
        reading: &CookedFile,
        rendered: &cooked::RenderedCooked,
    ) {
        let Some(source) = self.files.read(path) else {
            return;
        };
        let Some(fingerprint) = self.the_record_environment(path) else {
            return;
        };
        let key = CacheKey {
            content: content_hash(&source),
            config: self.context_hash(path),
            env: fingerprint,
        };
        let Some(database) = self.summary_database() else {
            return;
        };
        let bytes = summary_codec::encode_the_cooked_record(reading, Some(rendered));
        database.put_cooked_reading(key, &bytes);
    }

    /// **The cooked reading stored for `path` together with its rendering**, when the record has one.
    ///
    /// `None` for a record a program read wrote (facts only), which is the distinction a hit needs: without the
    /// rendering the file is "read" in the index and unavailable to `Session::view`. The key is validated exactly as
    /// [`SummaryStore::the_stored_cooked_reading`] validates it.
    pub fn the_stored_cooked_reading_with_rendering(
        &self,
        path: &Path,
    ) -> Option<(CookedFile, cooked::RenderedCooked)> {
        self.the_stored_cook_reason(path).ok()
    }

    /// **The bytes of a stored cook record, undecoded** — so the decode can happen outside the lock.
    ///
    /// A record is a file's whole rendering: measured at **~100–350 ms** to decode for neovim's headers, and it was
    /// being decoded under the session's read lock, so every request (and the writer's cook behind them) waited for
    /// it. The key's construction is the cheap half and the only half that needs the store; the bytes and the decode
    /// are a pure function of what comes back.
    pub fn the_stored_cook_bytes(&self, path: &Path) -> Result<Vec<u8>, &'static str> {
        let source = self.files.read(path).ok_or("no text")?;
        let fingerprint = self.the_record_environment(path).ok_or("no closure")?;
        let key = CacheKey {
            content: content_hash(&source),
            config: self.context_hash(path),
            env: fingerprint,
        };
        let database = self.summary_database().ok_or("no database")?;
        database.cooked_reading(key).ok_or("not stored")
    }

    /// **Why a stored cook is not usable, named** — the instrument a hit rate is read with: `not stored` and `no
    /// closure` are both misses, and only one of them is about the cache.
    pub fn the_stored_cook_reason(
        &self,
        path: &Path,
    ) -> Result<(CookedFile, cooked::RenderedCooked), &'static str> {
        let bytes = self.the_stored_cook_bytes(path)?;
        let (cooked, rendered) =
            summary_codec::decode_the_cooked_record(&bytes).map_err(|_| "undecodable")?;
        let rendered = rendered.ok_or("no rendering")?;
        Ok((cooked, rendered))
    }
    /// **The record a per-file cook writes, prepared and not written** — what the split of a program read needs.
    ///
    /// The two halves are apart because of a measurement: a program read commits **460** per-file records, and the
    /// **environment fingerprint** each key needs costs ~39 ms (it builds the file's whole closure). Under the writer
    /// that was **17.9 s of held analysis**, so every request in flight waited for it — measured on neovim's `ui.c`,
    /// whose program is 460 files. Preparing here (a read lock is enough) and writing in the commit leaves the writer
    /// with the encode-and-insert half, **394 ms** for the same 460.
    pub fn prepare_a_cooked_record(
        &self,
        path: &Path,
        reading: &CookedFile,
    ) -> Option<(CacheKey, Vec<u8>)> {
        let source = self.files.read(path)?;
        let fingerprint = self.the_record_environment(path)?;
        let key = CacheKey {
            content: content_hash(&source),
            config: self.context_hash(path),
            env: fingerprint,
        };
        let database = self.summary_database()?;
        // **A record with a rendering is not replaced by one without.** Both write the same key, and the program read
        // — which has no per-file spans to keep — runs *after* the cooks that do. Without this, every full record was
        // overwritten by a facts-only one, and the next session's hit answered `no rendering` for all of them
        // (measured: 67 of 70 misses in a warm run). The kind byte is at a fixed offset, so the test is a byte and not
        // a decode.
        const KIND_AT: usize = 8 + 4;
        if database
            .cooked_reading(key)
            .is_some_and(|existing| existing.get(KIND_AT) == Some(&1))
        {
            return None;
        }
        Some((key, summary_codec::encode_the_cooked_reading(reading)))
    }

    /// **Write a record [`SummaryStore::prepare_a_cooked_record`] prepared.**
    pub fn put_a_cooked_record(&self, key: CacheKey, bytes: &[u8]) {
        if let Some(database) = self.summary_database() {
            database.put_cooked_reading(key, bytes);
        }
    }

    /// **The per-file cooked reading stored for `path`** — prepare and write in one call, the shape the per-file cook
    /// and every caller that has one file uses.
    pub fn put_the_cooked_reading(&self, path: &Path, reading: &CookedFile) {
        if let Some((key, bytes)) = self.prepare_a_cooked_record(path, reading) {
            self.put_a_cooked_record(key, &bytes);
        }
    }

    /// **The cooked reading stored for `path`, when it is still the reading for this text and this closure.**
    ///
    /// The read half of [`SummaryStore::put_the_cooked_reading`], and the same validation as a summary's: the key is
    /// recomputed and compared, so a record written for another text, another configuration or another closure is a
    /// miss rather than a wrong answer. `resolution_still_holds` is asked as well, because a record's paths were
    /// resolved against a filesystem that may have moved under it.
    pub fn the_stored_cooked_reading(&self, path: &Path) -> Option<CookedFile> {
        let source = self.files.read(path)?;
        let fingerprint = self.the_record_environment(path)?;
        let key = CacheKey {
            content: content_hash(&source),
            config: self.context_hash(path),
            env: fingerprint,
        };
        let database = self.summary_database()?;
        let bytes = database.cooked_reading(key)?;
        summary_codec::decode_the_cooked_reading(&bytes).ok()
    }

    /// **Was this file's reading already decided to need no repair?** — the answer
    /// [`SummaryStore::mark_the_reading_as_refined`] wrote down, read back.
    ///
    /// The mark is a summary under the file's **closure key** (its content, its configuration, the content of its whole
    /// closure), and that key is exactly what a re-read would have to reproduce to change the answer — so a hit is not
    /// a guess about staleness: a file whose closure moved misses, and a file whose closure did not move needs the pass
    /// no more than it did last time.
    ///
    /// **Written and never read until now.** `mark_the_reading_as_refined` has stored the row since the second pass got
    /// its own cache, and `take_the_stored_refinements` only ever looked in the `cooked_readings` table, so every warm
    /// start re-read the files whose only record was this one. Measured on the modules fixture: 64 of 139 files in four
    /// slices, **676 ms of a 1.32 s read**, every one of them answered "already refined" by the pass that read it.
    fn the_stored_refinement_mark(&self, path: &Path) -> bool {
        // **The key the mark was written under, read the same way.** `mark_the_reading_as_refined` stores it from the
        // file's own summary (`content_hash` and `context_hash` of the reading in the index) plus the closure
        // fingerprint; computing the context a second way here — `context_hash(path)` — is a second spelling of the
        // same question, and a spelling that does not match is a miss that looks exactly like a file nobody marked.
        let Some(summary) = self.index.summary(path) else {
            return false;
        };
        let Some(fingerprint) = self.the_closure_fingerprint(path) else {
            return false;
        };
        let key = SummaryKey::new(summary.key.content_hash, summary.key.context_hash)
            .with_environment(fingerprint);
        let Some(database) = self.summary_database() else {
            return false;
        };
        database.summary(key).is_some()
    }

    /// **Take every refined reading the cache holds for these files**, and answer with the ones it does not.
    ///
    /// This is what keeps a timeline unbuilt on a warm start: a file whose refinement is already on disk needs no
    /// unit, no render and no parse — the cooked reading goes into the index and the pass never sees it.
    ///
    /// # The cooked reading is the whole record
    ///
    /// A stored *summary* used to be served alone, and a refined summary is not a refined reading: `is_refined` then
    /// meant "the facts are L2" while the index held no cooked reading, so every consumer that answers from a
    /// reading answered `None` — traced as `cooked=false summary=true refined=true`, and two `checks` fixtures lost
    /// every finding (108 → 105 passing). Phase 2 then removed the other half of that route: **a refinement writes no
    /// summary at all** (its reading is the rendering, and L1 is left alone), so there is nothing else to ride with.
    /// The record served here is the cooked reading, and `is_refined` is made true by marking the path — the same mark
    /// the pass sets, without a summary that would say something the L1 entry does not.
    pub fn take_the_stored_refinements(&mut self, files: Vec<PathBuf>) -> ServedRefinements {
        let mut still_to_do = Vec::new();
        let mut served_paths = Vec::new();
        let mut served = 0usize;
        for path in files {
            let Some(cooked) = self.the_stored_cooked_reading(&path) else {
                // **The mark is a record too**, and the one a skipped file has: the pass decided its reading needs no
                // repair, and said so under the closure key. Serving it here is what keeps the pass from re-deciding
                // that on every start — see [`SummaryStore::the_stored_refinement_mark`].
                if self.the_stored_refinement_mark(&path) {
                    if let Ok(mut marks) = self.refined_marks.lock() {
                        marks.insert(normalize_path(&path, cfg!(windows)));
                    }
                    served += 1;
                    continue;
                }
                still_to_do.push(path);
                continue;
            };
            self.index.insert_cooked(&path, cooked);
            if let Ok(mut marks) = self.refined_marks.lock() {
                marks.insert(normalize_path(&path, cfg!(windows)));
            }
            // **The rendering is the caller's half.** The record carries facts, not text, and `Session::view` parses
            // the *rendering* — a session that stopped here would answer every fact question from L2 and every tree
            // question with `None` (measured as fourteen `completion` fixtures panicking with "asked to be read and
            // cooked, and the pump did both"). So the served paths come back to the caller, which owns a cook queue:
            // the pump slices the rendering as it always did, and skips only the composition this record answered.
            served_paths.push(path);
            served += 1;
        }
        self.stats.stored_refinements_served += served;

        ServedRefinements {
            still_to_do,
            served: served_paths,
        }
    }

    /// **The second pass, planned but not applied** — everything that does not change the store.
    ///
    /// This is [`SummaryStore::re_read_what_a_body_changes`] with the two writes taken out of it: the `#define`
    /// decisions it records (which stay here, because a summary built later in this same pass has to see them) and
    /// the index inserts (which are [`SummaryStore::commit_the_re_read`]'s). Everything else — reading the texts,
    /// building the environments, re-parsing the candidates, writing the summaries to disk — is a pure function of
    /// the store as it stands, which is what lets it run under the **read** lock a query already holds.
    pub fn prepare_the_re_read(
        &self,
        indexed: &[PathBuf],
        units: &[std::sync::Arc<TranslationUnit>],
        truncated: bool,
        // **May this caller walk a file's own timeline?** See the two arms below: the session can, and wants a
        // rendering; `index_includes_from` cannot, and wants the macro evidence a raw reading keeps.
        walk_its_own: bool,
    ) -> ReRead {
        // **No longer read, and kept because it still describes the call.** It used to decide whether a refined
        // summary could be stored: a truncated re-read is a reading of part of the program, which is not storable. Now
        // *no* refinement is storable (see the note at the arm that builds one), so the answer is the same either way.
        let _ = truncated;
        // **The shape of this call, on `CPPLS_TRACE_COOKING=1`.** The pass has two forms — one rooted at a slice
        // with a timeline in hand, and an "eager" one for a caller with no timeline at all that copies every indexed
        // file's text and asks a question about every `#define` in the project — and from outside they are the same
        // call. Measured on a real project: four files took 315 ms with a timeline and 18 000 ms without, so the
        // first question about a slow start-up here is *which form ran*, and these counts answer it.
        // Every indexed file's text, read once: the walk slices each macro's body out of it, and a candidate is
        // re-parsed from it. One read per file per pass, rather than one per candidate include.
        //
        // **Every** indexed file, not only the candidates — and that is not laziness, it is what the two consumers
        // of this map need. Which names are bodied is a fact about the files that *define* macros, which need not
        // be the files being re-read; and the walk that builds one candidate's evidence reaches whatever that
        // candidate includes, handing out `&str` for each (see `summary::macros_from_the_closure_with_bodies`).
        // Restricting the map to the candidates is what left the driver at **0/9** on MSVC's STL while the same
        // index built by [`SummaryStore::index_includes_from`] answered 9/9.
        //
        // Keyed by the **normalized** spelling, which is the spelling the walk asks with: a resolved `#include` is
        // normalized (`c:/users/…`) while a summary filed by a session is keyed by the path the caller spelled
        // (`C:\Users\…`). The index looks its own paths up through the same normalization, so a map keyed by the raw
        // spelling answers `None` for a file that is right there — measured as `open.h` arriving with an empty text
        // and every macro body in it silently unscoped, which is exactly the bug this pass exists to prevent.
        //
        // **Every** file only for a caller that has no timelines. With units the pass reads the files it *re-parses*
        // and, once it knows which names they mention, the files that define one of those names — the two things it
        // slices text out of. On a project of a hundred thousand files the edit that parsed one of them used to read
        // **What the walk decided is remembered here**, once, before any summary is built — so that both paths that
        // build one (`prepare`, which has no unit in hand, and the re-read below, which does) agree about which
        // `#define`s a compiler would have read. See [`SummaryStore::dead_macros`].
        //
        // Recorded from `&self` through the map's own lock, and recorded **here** rather than at the commit below:
        // a summary built by anything at all in between — a request's `catch_up` is the one that happens — has to
        // see the same decision, and the position this loop has always had is what says so.
        if let Ok(mut dead) = self.dead_macros.lock() {
            for unit in units {
                for (path, offsets) in &unit.dead_macros {
                    let entry = dead.entry(normalize_path(path, cfg!(windows))).or_default();
                    entry.extend(offsets.iter().copied());
                    entry.sort_unstable();
                    entry.dedup();
                }
            }
        }

        // and copy all of them, on every drain.
        let mut sources: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        // **Eager is the timeline-less caller's shape** — the one that has no walker and no summaries to walk.
        // A session that stops passing units does it to get the index environment below, not to copy every text.
        let eager = units.is_empty() && !walk_its_own;
        {
            if eager {
                for summary in self.index.summaries() {
                    self.read_into(&mut sources, &summary.path);
                }
            } else {
                for path in indexed {
                    self.read_into(&mut sources, path);
                }
            }
        }

        // **One unit, not a closure walk per file.** The words inside a macro body are decided by the environment
        // of the file that *defines* it, and that environment is a **position in the walk of the translation unit
        // that reads it** — the same walk for every file in the unit. Building it per file is what this pass used
        // to do, in both of its loops, and it was 7.4 s of a 9.3 s cold index (`stages`: `bodied-env` 4 040 ms +
        // `re-env` 3 363 ms). A unit is cached — on disk by the content of its whole closure, in memory by
        // `Session::translation_unit_of` — so the pass pays for one walk and then asks positions in it.
        let seed = macros::MacroTable::from_marked(self.index.macros());
        // **Built once per timeline, not once per slice.** definitions() walks every event and allocates an
        // Arc per definition; the pass used to pay that again for every slice that reused the same unit —
        // measured at ~2.6 ms per unit, ~8 units per slice, 81 slices, **1.7 s of a 5.8 s pass**.
        let unit_definitions: Vec<UnitDefinitions<'_>> =
            units.iter().map(|unit| unit.definitions()).collect();
        let environments: Vec<(&std::sync::Arc<TranslationUnit>, UnitDefinitions<'_>)> =
            units.iter().zip(unit_definitions).collect();

        // **The names the files being re-read could possibly need** — the filter's own filter, and the one that
        // decides whether this pass costs anything on a warm start.
        //
        // The scan below asks a question about every `#define` in the project, and that question is expensive
        // whenever the plain shape does not answer it: it needs the *defining* file's closure environment, which is
        // a walk of that file's includes. Measured on the 138-file project — plain shapes 9.3 ms, environments
        // **4 127 ms** — the environments are this pass. But the answer is only ever *used* for names the files
        // being re-read mention (`mentions_one_of` below), and that test is a **whole-word** test on their text. So
        // a name that appears in none of their texts cannot change any decision, and the files that define it do
        // not have to be asked about at all.
        //
        // On a warm start this is the whole bill: one file was re-parsed and it mentions a few hundred words, so
        // only the handful of files defining those words are asked — 4.1 s becomes nothing. On a **cold** start
        // every file was parsed, so every one of their words is a candidate and the narrowing does nothing; that
        // case is honest work about a real question, and the unit reading (a later step) is what changes its shape:
        // there the environment is a *position in one timeline* rather than a closure walk per file.
        //
        // It is not an approximation: `bodied` only ever reaches `mentions_one_of(text, &bodied)`, and a name
        // dropped here is a name no parsed file's text contains.
        let mentioned = words_mentioned_by(&sources, indexed);
        let wanted = |name: &str| mentioned.contains(name);

        // **The files the scan below can be about at all**: those that define a word the re-read files mention, **and
        // are in one of those files' include closures**.
        //
        // The first half is the vocabulary filter this pass has always had. The second half is what makes its cost a
        // function of the *file* rather than of the *index*, and it was missing: `files_defining_any_macro` asks the
        // whole index, and a word is not a private thing — `NULL`, `size`, `MIN`, `MAX` are defined by dozens of
        // headers of projects that have nothing to do with the file being re-read. A candidate is not free: an
        // unplaceable body builds its defining file's **closure environment**, which is a walk. Measured on
        // `EmmyLuaCodeStyle` (1 590 files in the index), refining one C file of a vendored tree:
        //
        // ```text
        // 169 words mentioned,   6 candidate files → 30 ms        (a 302-file index)
        // 707 words mentioned,  27 candidate files → over 60 s    (headers of the same tree)
        // —                                            → over 70 s, once "memory allocation of 8 GiB failed"
        // ```
        //
        // **The restriction is not an approximation.** A macro that can expand while a file renders is defined in a
        // file that file *includes*, transitively — and so is every macro the definer's own body mentions, because a
        // closure follows includes. A definer outside the closure cannot contribute a name to the reading: the
        // preprocessor would not have seen it. (What a closure cannot know is an include that did not *resolve* — a
        // system header with no compile database. That direction is a candidate the closure does not list, so the
        // body is not shaped and the reading keeps the plain reading it had; it is the same answer the eager arm
        // would have given for a name nobody in the closure defines.)
        // One function, so the restriction has a name and a test — see [`SummaryStore::the_closure_of`].
        let in_the_closure = self.the_closure_of(indexed);

        let mut candidates: Vec<&FileSummary> = if eager {
            self.index.summaries().collect()
        } else {
            self.index
                .files_defining_any_macro(mentioned.iter().map(String::as_str))
                .into_iter()
                .filter(|summary| {
                    in_the_closure.contains(&normalize_path(&summary.path, cfg!(windows)))
                })
                .collect()
        };
        let uncovered_candidates = candidates
            .iter()
            .filter(|summary| bodies_of(&environments, &summary.path).is_none())
            .count();

        let uncovered = uncovered_candidates > 0;
        if !eager {
            // **A file the timelines do not cover cannot be about the reading being repaired.** The units are the
            // re-read files' own closures, so a name whose only definers are outside them is not a macro the re-read
            // files can expand — its body cannot change their reading. Dropping those candidates therefore decides
            // nothing; what it removes is the fallback they used to trigger: a closure walk per candidate, in the
            // environment that has no timeline, measured at **17 747 ms for one drain of four files**.
            //
            // The candidates come from the *whole index* (`files_defining_any_macro`), which is why an ordinary
            // project has them: `EmmyLuaCodeStyle` mentions `MAX` and `MIN`, which a dozen unrelated headers define.
            // Measured there: five to forty-one candidates per drain, of which **none** was in the closure.
            //
            // **Only when there are timelines to retain against.** This line is about the *units* — "a name whose only
            // definers are outside them cannot be about the reading being repaired" — and a caller with no units has
            // nothing to compare with, so it used to drop **every** candidate: `bodies_of` answers `Some` only for a
            // path a unit covers, and after phase 2 stopped building units the answer was `None` for all of them.
            // Measured on the C++ corpus and on `a_class_scoped_by_another_files_macro_body…`: `bodied` came out
            // empty, `re-read: … 0 candidate file(s) … nothing bodied`, and no summary was ever refined (§3.1 of
            // `docs/open-questions.md`). With no units the per-candidate arm below builds the defining file's own
            // composed environment instead, which is the reading phase 2 introduced.
            if !environments.is_empty() {
                candidates.retain(|summary| bodies_of(&environments, &summary.path).is_some());
            }

            // Then their text, which is what the scan slices bodies out of — and, for a file being re-read that no
            // timeline covers, its own closure's text (the re-read falls back to walking it). This used to read
            // **every indexed file** the moment one candidate was uncovered: 1761 texts per drain, 40 MB of copying,
            // twelve times in one start-up. `read_into` skips what is already there, so a closure is paid once.
            //
            // **And a candidate's text is read when the pass reaches it, not when it is listed.** The list is every
            // file in the closure that defines a mentioned macro, and the test at the head of the loop — does it
            // define one of the *bodied* names — drops most of them from the index alone. Reading all of them first
            // meant a warm start copied texts for candidates it then declined: four slices carried **29, 21, 67 and
            // 85 source(s)** and cost 292, 38, 487 and 266 ms on the modules fixture.
            for path in indexed {
                if units.iter().any(|unit| unit.environment_of(path).is_some()) {
                    continue;
                }
                self.read_into(&mut sources, path);
                for reached in self.includes_reached_from(path) {
                    self.read_into(&mut sources, &reached);
                }
            }
        }

        let _uncovered = uncovered || uncovered_candidates > 0;

        // The names whose body a **reading** uses, from the **macro facts** of the indexed closure — not from its
        // text, and not from the environment: this is the question "could any file's reading have changed", and
        // the answer has to be knowable without building an environment per file. `a_reading_uses_this` is the
        // vocabulary's own answer, so a shape added to the reader becomes a name added here rather than a silent
        // hole — see `cpp_parser::BodyShape`.
        //
        // **Asked of the shape with the definer's own environment**, because a body can name a word that expands
        // to nothing and the shape is only readable through it: measured on MSVC 14.51's `yvals_core.h`,
        // `_STD_BEGIN` is `_EXTERN_CXX_WORKAROUND namespace std {` and `_EXTERN_CXX_WORKAROUND` is empty in the arm
        // in force. Read without that environment the shape is `Other` — a body whose first token is a word nobody
        // could resolve — and a name the reader would not use is a file this pass does not re-read.
        //
        // # What that costs, and the caches that bound it
        //
        // The environment is a **closure walk**, and a closure holds thousands of macros whose bodies mostly cannot
        // be placed by the plain reader — so asking per *macro* is a closure walk per *macro*. Measured, with the
        // environment built inside the inner loop and its `MacroDefinitions` created there too: indexing the 138
        // files of one real project took **362 s**, against **16.5 s** for the same index before this question was
        // asked. Three things bound it, and all three are the same shape — build the expensive thing once, or not
        // at all:
        //
        // * **one `MacroDefinitions` for the whole pass**: reading a definition out of a file's text does not depend
        //   on which body is asking, and this is the cache that exists to say so (it was being defeated by being
        //   created per macro);
        // * **one environment per file, built lazily**: the words inside a body are decided by the include order of
        //   the file that *defines* the macro, so the environment is a fact about that file and not about the body —
        //   and a file with no unplaceable body never builds one at all;
        // * **`mentioned` above**: a file that defines none of the words the files being re-read mention is not
        //   asked about, so its environment is never built (4 127 ms of a 4 186 ms pass, on a cold start's corpus,
        //   and all of it on a warm one).
        let mut bodied: Vec<String> = Vec::new();
        let mut is_bodied: HashSet<&str> = HashSet::new();
        // The cache the **timeline-less** caller's fallback reads definitions through — one parse per definition
        // rather than one per definition per file. Unused when the caller passes units, which is the session.
        let mut definitions = summary::MacroDefinitions::default();

        // Scoped to **this loop** and stopped before the pass continues: what follows re-parses files through
        // `FileIndexer::index`, which is already timed as `Parse` + `Sweep`, and a timer that enclosed it would
        // count that work twice (measured: an enclosing version reported 106% of the wall clock).
        for summary in candidates.iter().copied() {
            let key = normalize_path(&summary.path, cfg!(windows));
            // **A candidate that defines none of the words the files being re-read mention contributes nothing** —
            // and the question is answered from the index, so its text is not read first. That order is the whole of
            // this change: the map used to carry the slice's entire closure because every candidate was expected to be
            // rendered, while most candidates are dropped by the test below without their text ever being looked at.
            // Measured on the modules fixture, a warm start: four slices of 13–15 files carried **29, 21, 67 and 85
            // source(s)** and cost 292, 38, 487 and 266 ms — for candidates the pass then declined.
            if !summary
                .macros
                .iter()
                .any(|fact| fact.kind.is_definition() && wanted(&fact.name))
            {
                continue;
            }
            let Some(source) = sources.get(&key) else {
                continue;
            };

            let mut environment: Option<MacroEnvironment> = None;
            let bodies = bodies_of(&environments, &summary.path);

            for fact in &summary.macros {
                if !fact.kind.is_definition() || is_bodied.contains(fact.name.as_str()) {
                    continue;
                }
                let Some(range) = fact.body_range else {
                    continue;
                };
                let Some(body) = source.get(range.start_offset..range.start_offset + range.length)
                else {
                    continue;
                };

                // **The plain shape first, and the three answers it can give.** `Used` is the free yes
                // (`namespace std {`, `}`, `try {`, `::std::`). `Settled` is a body no environment can turn into
                // one of those: `((a) > (b) ? (a) : (b))` is not a namespace whatever `a` expands to, and asking
                // a timeline about it is the waste this arm removes — measured on `EmmyLuaCodeStyle`, where the
                // pass built thirteen whole-closure timelines per drain to answer such questions with `no`.
                // `Unplaceable` is the one real question: a body that begins with a **name**, whose expansion is
                // what decides whether it opens a scope.
                let used = match the_plain_shape(body) {
                    APlainShape::Used => true,
                    APlainShape::Settled => false,
                    APlainShape::Unplaceable => match &bodies {
                        // **The unit's own timeline**: the body is read in the environment of the file that
                        // defines it, which is a position in the walk — no closure walked here at all. The cook is
                        // built here, from the view and the unit's definitions, because the renderer borrows them.
                        Some((view, definitions)) => {
                            let bodies =
                                cooked::FileMacros::new(view, *definitions, Some(&seed), true);
                            shape_of_a_body_at(body, &bodies, range.start_offset)
                                .a_reading_uses_this()
                        }
                        // A caller with **no timeline at all** — a probe indexing a closure from an entry point,
                        // a test — keeps the reading this pass has always had: the defining file's own closure,
                        // walked once per file that needs it. Slower, and the same answer for a file that *is*
                        // its own unit root; the session passes units and never comes here.
                        None => {
                            let environment = environment.get_or_insert_with(|| {
                                let evidence = summary::macros_from_the_closure_with_bodies(
                                    summary,
                                    |wanted| {
                                        let key = normalize_path(wanted, cfg!(windows));
                                        Some((
                                            self.index.summary(Path::new(&key))?,
                                            sources.get(&key)?.as_str(),
                                        ))
                                    },
                                    self.index.macros(),
                                    &mut definitions,
                                );

                                MacroEnvironment::from_included_macros(evidence.macros)
                                    .with_bodies_in_force(evidence.conditional_bodies)
                            });

                            shape_of_a_body_at(body, environment, range.start_offset)
                                .a_reading_uses_this()
                        }
                    },
                };

                if used {
                    is_bodied.insert(&fact.name);
                    bodied.push(fact.name.to_string());
                }
            }
        }

        // **The second reason a file's reading can be wrong, and the one `bodied` cannot see.** A macro body is not
        // the only thing the written reading and the compiled reading disagree about: a file that writes
        //
        // ```text
        // #if __cplusplus > 201402L
        //     reference emplace_back(…);
        // #else
        //     void emplace_back(…);
        // #endif
        // ```
        //
        // has **two** declarations in its own text and one in the program — and no macro body is involved at all. The
        // facts say so themselves (`DeclFact::split_by_a_directive`, and a guard that is not `Unconditional`), which
        // is what makes this a question about the index rather than a guess, and why it can be asked before any
        // timeline exists.
        //
        // A file whose declarations are all unguarded and whole is a file the two readings agree about, so rendering
        // it would cost a cook and buy nothing — that is the filter. After the pass the declarations are the
        // rendering's, every one of them unguarded, and this cannot be true of the same file twice.
        let guarded: HashSet<&Path> = indexed
            .iter()
            .filter(|path| {
                self.index.summary(path).is_some_and(|summary| {
                    summary.declarations.iter().any(|fact| {
                        fact.split_by_a_directive
                            || !matches!(fact.guard, summary::FactGuard::Unconditional)
                    })
                })
            })
            .map(PathBuf::as_path)
            .collect();

        if bodied.is_empty() && guarded.is_empty() {
            // **The decision is written down**, so the next start serves it instead of rebuilding the timelines that led
            // to it. See `mark_the_reading_as_refined`.
            for path in indexed {
                self.mark_the_reading_as_refined(path);
            }

            return ReRead {
                rebuilt: Vec::new(),
                cooked: Vec::new(),
                not_yet: Vec::new(),
            };
        }

        // **The names as a set, not as a list.** `mentions_one_of` walks every word of a file and asks whether it
        // is one of these; against a `Vec` that is a linear scan *per word* — tens of thousands of words per file,
        // over a list of hundreds — and it was the last unnamed third of a cold index: 9.45 s of wall clock with
        // 5.70 s of stages, and this line was the difference. A `HashSet` makes the same question one hash.
        let bodied_names: HashSet<&str> = bodied.iter().map(String::as_str).collect();

        // **The re-reads themselves, waiting to be applied.** Everything below builds a summary; putting one in the
        // index is the one thing that is not a pure function of the store, and it is what
        // [`SummaryStore::commit_the_re_read`] is for — so the plan is a list here and a loop there.
        let mut rebuilt: Vec<(FileSummary, bool)> = Vec::new();
        // **The L2 half of the plan** — renderings, which the commit files as cooked readings.
        let mut cooked: Vec<(PathBuf, CookedFile)> = Vec::new();
        // **And the candidates that cannot be read yet** — a closure the index does not describe completely. The
        // caller queues them again; see [`ReRead::waiting_for_the_index`].
        let not_yet: Vec<PathBuf> = Vec::new();

        // **Two kinds of re-read, and only one of them waits for the other.** A file a unit's timeline covers is
        // re-read through that timeline — a pure function of the file, the configuration and the walk the pass
        // already paid for — so those are done together, on every core. A file no unit covers falls back to walking
        // its own closure, which needs the pass's shared definition cache and the index as it stands; those are done
        // here, one at a time, exactly as they always were.
        let mut through_a_timeline: Vec<(&PathBuf, &String)> = Vec::new();

        for path in indexed {
            let Some(source) = sources.get(&normalize_path(path, cfg!(windows))) else {
                continue;
            };
            let mentioned = { mentions_one_of(source, &bodied_names) };
            // **And a file whose `#define`s the walk decided about, whether or not it mentions a bodied macro.**
            //
            // `mentions_one_of` is a filter about *macro bodies*: parsing a file that expands nothing cannot change
            // what a body reads as, so it is skipped. A file whose guarded `#define`s the walk judged — one that is
            // all conditionals and no declarations, which a compiler's own `vcruntime.h` is — mentions no body and
            // is exactly the file whose summary has to change: it was built during indexing, **before** the unit was
            // walked, with no decision to apply.
            //
            // Measured: `cppls-build: vcruntime.h built with 0 dead offset(s)` during indexing, and nothing built it
            // again afterwards — so its summary kept every guarded `#define` and a lookup answered `_STL_LANG = 0L`
            // for a file the compiler reads as C++20. See [`SummaryStore::dead_macros`].
            let decided_about = !self.dead_macros_for(path).is_empty();
            // **And a file whose own declarations a conditional splits** — see `guarded` above. This is the case
            // `mentions_one_of` cannot see: no body is involved, and the file is the only evidence of the question.
            if !mentioned && !decided_about && !guarded.contains(path.as_path()) {
                self.mark_the_reading_as_refined(path);
                continue;
            }

            // **A file a slice unit covers is rendered through it**, which is the whole reason the units exist — walking
            // every file's own closure instead was measured as *minutes* on a real project, because a header two levels
            // down includes everything above it and the walk is not shared. The cost of that choice is that this
            // reading's environment is the unit root's, not this file's, so it is **not** stored under the file's own
            // closure; a refinement is only cacheable when the environment is the file's own (see
            // `the_closure_fingerprint`), and that leaves the own-closure arm and the "nothing to repair" marks as the
            // entries a later start serves.
            if units.iter().any(|unit| unit.environment_of(path).is_some()) {
                through_a_timeline.push((path, source));
                continue;
            }

            // **A caller that cannot walk a timeline keeps the reading this pass has always had.**
            //
            // The two arms exist for two callers, and they want different things.
            // `SummaryStore::index_includes_from` and the tests have no walker and want the
            // *evidence* a raw reading keeps: which macro invocations opened which scopes
            // (`Summary::macro_readings`), which a rendering does not have because it has expanded
            // them away. See `tests/scopes.rs`.
            if !walk_its_own {
                let Some(fingerprint) = self.the_closure_fingerprint(path) else {
                    continue;
                };
                let key = SummaryKey::new(content_hash(source), self.context_hash(path))
                    .with_environment(fingerprint);
                let indexer =
                    FileIndexer::new(&self.files, &self.config).with_seed(self.index.macros());
                let Some(environment) = self.closure_environment(path, &sources) else {
                    continue;
                };
                let made = indexer
                    .with_macro_bodies(&environment)
                    .index(path, source, key);
                // **Stored, now that the key names the file's own closure** — see `the_closure_fingerprint`.
                store_it(&self.summary_database(), path, &made, self.generation);
                rebuilt.push((made, true));
                continue;
            }

            let Some(fingerprint) = self.the_closure_fingerprint(path) else {
                continue;
            };
            let key = SummaryKey::new(content_hash(source), self.context_hash(path))
                .with_environment(fingerprint);
            let indexer =
                FileIndexer::new(&self.files, &self.config).with_seed(self.index.macros());

            // **The walk first, because a rendering names what a composition cannot.** A macro body writes declarations
            // (`DECLARE_HANDLE(HWND)`) and a composed reading — the text with its bodies in force — can place a scope a
            // body opens but cannot produce a declaration the body *writes*: that exists only in a rendering.
            if let Some(unit) = self.a_timeline_of_its_own(path, &sources)
                && let Some(view) = unit.environment_of(path)
            {
                let definitions = unit.definitions();
                let (tokens, _) = lex(source, &LexerConfig::default());
                let macros = cooked::FileMacros::new(&view, &definitions, Some(&seed), true);
                let macros = expansion_bindings(&macros, &self.config, path);
                let rendered = {
                    cooked::cook_with_file(
                        source,
                        &tokens,
                        &macros,
                        Some(self.config.presumed_name_for(path).unwrap_or(path)),
                    )
                    .render()
                };
                let dead = self.dead_macros_for(path);
                let indexed = indexer
                    .without_these_macros(&dead)
                    .index_the_readings(path, source, &rendered, key);
                // **L2, not L1.** The rendering is the file read in a program; it belongs to the cooked layer, which a
                // query prefers, and the summary keeps both branches (design note §2.1). The plan marks the file as
                // refined with its *existing* summary, so nothing about L1 changes.
                cooked.push((path.to_path_buf(), indexed.into()));
                if let Some(raw) = self.index.summary(path) {
                    rebuilt.push((raw.clone(), false));
                } else {
                    self.mark_the_reading_as_refined(path);
                }

                continue;
            }

            // **The fallback: composed.** The bodies in force come from the index's own macro facts — see
            // `the_indexed_environment` — so this is one parse of one file instead of a whole-program walk. It is
            // weaker than a rendering (no declarations a body writes), so it is only what a file with no walkable
            // closure gets, and it too is filed as the file's cooked facts rather than over its summary.

            let Some(environment) = self.the_indexed_environment(path) else {
                continue;
            };
            let made = indexer
                .with_macro_bodies(&environment)
                .index(path, source, key);
            // A composed reading is not a rendering, so there is no `CookedFile` for it; marking the file is what the
            // plan can say about it. Its declarations are already in the summary from the file's own reading.
            let _ = made;
            if let Some(raw) = self.index.summary(path) {
                rebuilt.push((raw.clone(), false));
            }
            continue;
        }

        // **The unit's timeline again, and this is the half that used to walk a closure per file** (3 363 ms,
        // `re-env`, of a 5.46 s cold index). The file was read once before its includes were in the index and
        // is read here as the program reads it: `MacroView` is a *position* in the walk the pass already paid
        // for, and it answers the parser's questions — `kind_of`, `body_text_of`, the in-force bodies — out of
        // that walk rather than out of a map materialised for this file alone.
        let rebuilt_through_a_timeline = parallel_map(&through_a_timeline, |(path, source)| {
            // **The file's own position in a timeline**, and both halves of what rendering it needs: the `MacroView`
            // answers the parser's questions out of that walk, and the walk's definitions are the `Arc` bodies the
            // view's indices point into. `FileMacros` is the one type that has both — see [`crate::FileMacros`].
            let (view, definitions) = environments
                .iter()
                .find_map(|(unit, definitions)| Some((unit.environment_of(path)?, definitions)))?;

            let key = SummaryKey::new(content_hash(source), self.context_hash(path));
            // **The reading is the rendering's**, and this is the branch that makes it possible: a timeline can render
            // a file, which is what the timeline-less half of this pass cannot do (see the note on `eager`).
            let (tokens, _) = lex(source, &LexerConfig::default());
            let macros = cooked::FileMacros::new(&view, definitions, Some(&seed), true);
            let macros = expansion_bindings(&macros, &self.config, path);
            let rendered = {
                cooked::cook_with_file(
                    source,
                    &tokens,
                    &macros,
                    Some(self.config.presumed_name_for(path).unwrap_or(path)),
                )
                .render()
            };

            // **And what the walk decided is not compiled.** The unit has already evaluated every guarded `#define`
            // against its own state — the same evaluation the cook uses — and a fact it skipped is one a compiler
            // would not have read. Applied to the directive half, which is where a `#define` lives; the rendering's
            // declarations are already only the ones compiled. See [`crate::TranslationUnit::dead_macros`].
            // **What the walk decided, by the spelling both sides agree on.** The unit keys its map by the path the
            // *include graph* spells (`c:/users/…`) and this holds the one the session was given (`C:\Users\…`).
            // See [`SummaryStore::dead_macros_for`].
            let dead = self.dead_macros_for(path);
            let rebuilt = FileIndexer::new(&self.files, &self.config)
                .with_seed(self.index.macros())
                .without_these_macros(&dead)
                .index_the_readings(path, source, &rendered, key)
                .summary;

            // **Not written to the disk cache, and that is the reading's own statement about itself.** A summary
            // built here is a function of the file's text *and of its environment* — of the replacement lists every
            // file it includes had in force — while the entry's key names only the text and the configuration. A
            // reading stored under a key that does not describe it is served to the next run as if it did: measured
            // on this very fixture, `_STD_BEGIN` changed from `namespace std {` to `namespace studio {`, the file was
            // correctly forgotten and re-queued, and the index **handed back the stored `std` reading** — the whole
            // invalidation chain working, defeated by a cache entry that could not tell the two worlds apart.
            //
            // The disk entry the first pass wrote stays, and it is the honest one: a reading of the
            // text with no environment claimed. This pass refines it in memory.
            let stored = false;

            Some((rebuilt, stored))
        });

        rebuilt.extend(rebuilt_through_a_timeline.into_iter().flatten());

        // **The refined readings reach the disk now, not eventually.** `SummaryCache::put` appends to a batch that is
        // flushed when it fills or when the cache is dropped — and the cache is an `Arc` in a process-wide table, so a
        // session that ends does not drop it. Measured as the defect this line fixes: the second session found nothing,
        // because two entries never filled a batch of 32.
        if rebuilt.iter().any(|(_, stored)| *stored)
            && let Some(database) = self.summary_database()
        {
            database.flush();
        }

        ReRead {
            rebuilt,
            cooked,
            not_yet,
        }
    }

    /// Count a re-read summary and put it in the index.
    fn commit_reread(&mut self, rebuilt: FileSummary, stored: bool) {
        self.stats.rebuilt += 1;
        if !stored {
            self.stats.unstored += 1;
        }
        self.index.insert(rebuilt);
    }

    /// **What the unit walk decided about this file's `#define`s**, for a caller building its summary without a unit
    /// in hand — see [`SummaryStore::dead_macros`].
    ///
    /// **Normalized on both sides**, and that is not tidiness: the walk keys its map by the path the *include graph*
    /// spells (`c:/users/…`), while a caller here holds the one the session was given (`C:\Users\…`). Compared raw,
    /// the two never match — measured as `vcruntime.h` being absent from the re-read log entirely, so its summary
    /// kept every guarded `#define` and a lookup answered `_STL_LANG = 0L`.
    fn dead_macros_for(&self, path: &Path) -> Vec<usize> {
        let wanted = normalize_path(path, cfg!(windows));
        let Ok(dead) = self.dead_macros.lock() else {
            return Vec::new();
        };
        dead.get(&wanted).cloned().unwrap_or_default()
    }

    /// **How many guarded `#define`s the unit walks have decided about** — `(files, offsets)`.
    ///
    /// The instrument behind the question the second pass's cost hinges on: a timeline walk records which
    /// `#define`s under a conditional a compiler would not have read ([`SummaryStore::dead_macros`]), and the only
    /// reason the pass cannot skip its walks is that recording. If a project has no such decisions, the recording is
    /// a no-op and the walk is paying for something it never produces — which is what this answers, rather than
    /// assumes.
    pub fn dead_macro_decisions(&self) -> (usize, usize) {
        let Ok(dead) = self.dead_macros.lock() else {
            return (0, 0);
        };
        (dead.len(), dead.values().map(|offsets| offsets.len()).sum())
    }

    fn read_into(&self, sources: &mut std::collections::HashMap<String, String>, path: &Path) {
        let key = normalize_path(path, cfg!(windows));
        if sources.contains_key(&key) {
            return;
        }
        if let Some(text) = self.files.read(path) {
            sources.insert(key, text);
        }
    }

    /// **The files whose macros can affect how these files render** — the roots themselves and everything they
    /// include, transitively, keyed by normalized spelling.
    ///
    /// This is the set the second pass's candidate filter is restricted to, and the restriction is what makes a
    /// refinement's cost a function of the file instead of the index — see the long note at the call site in
    /// [`SummaryStore::prepare_the_re_read`]. It is *not* an approximation: the preprocessor only sees the macros of
    /// files it included, so a `#define` outside this set cannot appear in the reading.
    ///
    /// A function rather than an expression at the call site so that "the closure of these files" has one definition
    /// and one test (`tests::the_closure_is_the_roots_and_what_they_include`), which is the part of the filter a
    /// regression would break silently: a filter that is too *narrow* loses a scope, and nothing fails.
    fn the_closure_of(&self, roots: &[PathBuf]) -> HashSet<String> {
        let mut closure: HashSet<String> = HashSet::new();
        for path in roots {
            closure.insert(normalize_path(path, cfg!(windows)));
            for reached in self.includes_reached_from(path) {
                closure.insert(normalize_path(&reached, cfg!(windows)));
            }
        }
        closure
    }

    /// **Every file `root` includes, transitively** — the set whose text a closure walk from `root` can slice a body
    /// out of, and no more.
    ///
    /// The bounded form of "read the whole index", which is what this pass used to do the moment one candidate was
    /// not covered by a timeline: on a 1761-file project that is every source text copied **per drain** to answer a
    /// question about four files. A file outside the closure cannot be reached by the walk, so reading it was never
    /// an answer.
    fn includes_reached_from(&self, root: &Path) -> Vec<PathBuf> {
        let mut reached: Vec<PathBuf> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut pending: Vec<PathBuf> = vec![root.to_path_buf()];

        while let Some(path) = pending.pop() {
            if !seen.insert(normalize_path(&path, cfg!(windows))) {
                continue;
            }
            let Some(summary) = self.index.summary(&path) else {
                continue;
            };
            for include in &summary.includes {
                if let Some(resolved) = &include.resolved {
                    reached.push(resolved.clone());
                    pending.push(resolved.clone());
                }
            }
        }

        reached
    }

    /// **One file's own closure, as an environment** — the reading this pass had before a session could hand it a
    /// unit's timeline.
    ///
    /// The fallback for a caller with no units at all: `SummaryStore::index_includes_from` walks a closure from an
    /// entry point and has no session behind it, and `FileMacros`/`MacroView` need a walk to be a position in. The
    /// cost is a closure walk per file that needs one, which is why the session passes units instead.
    /// **The closure's macro bodies, as the parser sees them** — what a caller with no timeline can offer.
    ///
    /// The reading this builds is the file's own text parsed with the replacement lists of every macro its closure
    /// defines in force: it fixes the scopes those macros open and keeps the evidence of which invocation did it. It is
    /// **not** a rendering (a `#if` branch nobody takes is still there), which is why the arm that uses it is for
    /// callers that cannot walk a timeline — see [`SummaryStore::prepare_the_re_read`]'s `walk_its_own`.
    fn closure_environment(
        &self,
        path: &Path,
        sources: &std::collections::HashMap<String, String>,
    ) -> Option<MacroEnvironment> {
        let summary = self.index.summary(path)?;
        let mut definitions = summary::MacroDefinitions::default();

        let evidence = summary::macros_from_the_closure_with_bodies(
            summary,
            |wanted| {
                Some((
                    self.index.summary(wanted)?,
                    sources
                        .get(&normalize_path(wanted, cfg!(windows)))
                        .map(String::as_str)
                        .unwrap_or(""),
                ))
            },
            self.index.macros(),
            &mut definitions,
        );

        Some(
            MacroEnvironment::from_included_macros(evidence.macros)
                .with_bodies_in_force(evidence.conditional_bodies),
        )
    }

    /// **The macro bodies in force in a file, from the index alone** — the composition change, recorded in `docs/open-questions.md`.
    ///
    /// [`SummaryStore::closure_environment`] answers the same question by walking the closure with the preprocessor's
    /// conditionals evaluated, which is a whole-program parse. This one walks **summaries**: the closure in reading
    /// order, one file read per defining file, and a slice per body — no preprocessing of the text, no parse of
    /// anything but the file being refined.
    ///
    /// **A fact inside an `#if` is decided from the stored question**, not ignored: the summary keeps each region's
    /// condition ([`crate::SummaryGuards`]), the walk carries the table forwards, and the answer is evaluated where
    /// the condition's branch is entered. Until this existed, every conditional `#define` was left out — a rule
    /// written when there was no evaluator at all — and the consequence was measured on `nlohmann/json.hpp`:
    /// `JSON_TRY`/`JSON_CATCH` are defined inside `#if`/`#elif`, so the rendering kept the macro calls as text,
    /// `JSON_CATCH (std::out_of_range&) { … }` did not parse, and every member of the class after that point was
    /// filed without its class scope.
    ///
    /// What it costs: a walk over summaries, one file read per defining file, a slice per body, and one condition
    /// evaluation per branch of the conditionals the facts are written in.
    pub(crate) fn the_indexed_environment(&self, path: &Path) -> Option<MacroEnvironment> {
        self.the_indexed_environment_from(path, None)
    }

    /// **The same walk, seeded with a particular compilation** — what a header needs. The global table is the
    /// session's default configuration; a header included by a source that defines a feature macro must be read with
    /// *that* command's macro, or every declaration under the guard disappears from its rendering.
    pub(crate) fn the_indexed_environment_from(
        &self,
        path: &Path,
        seed: Option<&Marked>,
    ) -> Option<MacroEnvironment> {
        // **The closure in reading order, and where each file's contribution lands.** Two things are computed
        // together:
        //
        // * **the order a compiler reads the directives in** — a file's own `#define`s *and* its `#include`s, at the
        //   offsets they are written at, because an `#undef` written after an include is later than what the include
        //   brought in (`pch.h: #include "defined.h"` then `#undef min` — visiting the file's facts before its
        //   includes gets that order exactly backwards, which is what a `#undef` test caught);
        // * **`from`** — the offset **in the file being rendered** from which that contribution is in force: the
        //   offset of the root's `#include` that reached the file, which every nested include inherits.
        //
        // The second is the whole of the fix for `nlohmann/json.hpp`: it includes `detail/macro_scope.hpp` at its top
        // (where `JSON_TRY` is defined) and `detail/macro_unscope.hpp` at its bottom (where it is `#undef`ed). A flat
        // environment has one answer per name, so the `#undef` — being later — was the answer for the whole file, and
        // the class body rendered with `JSON_CATCH (std::out_of_range&) { … }` in it. With the offset the environment
        // is a *timeline*: defined from the first include's line, taken away at the last one.
        enum Step {
            /// Read this file: its facts and includes become events, in the order they are written.
            Enter { file: PathBuf, from: usize },
            /// One macro fact of a file already entered.
            Fact {
                file: PathBuf,
                from: usize,
                index: usize,
            },
        }
        let root = normalize_path(path, cfg!(windows));
        let mut seen: HashSet<String> = HashSet::new();
        let mut order: Vec<(usize, PathBuf, usize)> = Vec::new();
        let mut pending: Vec<Step> = vec![Step::Enter {
            file: path.to_path_buf(),
            from: 0,
        }];
        while let Some(step) = pending.pop() {
            let Step::Enter { file, from } = step else {
                let Step::Fact { file, from, index } = step else {
                    unreachable!("the only two steps are `Enter` and `Fact`")
                };
                order.push((from, file, index));
                continue;
            };
            let key = normalize_path(&file, cfg!(windows));
            // **One visit per file.** A header included twice contributes at its first position, which is the same
            // choice the reverse walk made and what keeps a guarded header from being walked twice.
            if !seen.insert(key.clone()) {
                continue;
            }
            let Some(summary) = self.index.summary(Path::new(&key)) else {
                continue;
            };
            let is_the_root = key == root;
            // **The file's own directives, in the order they are written** — includes and `#define`s together,
            // sorted by offset and pushed reversed so that the first one is popped first.
            let mut events: Vec<(usize, Step)> =
                Vec::with_capacity(summary.includes.len() + summary.macros.len());
            for include in &summary.includes {
                if let Some(resolved) = &include.resolved {
                    // A child of the root arrives at its own `#include`'s offset; anything deeper arrives at the
                    // offset of the include that reached *the root's* include.
                    let child_from = if is_the_root {
                        include.range.start_offset
                    } else {
                        from
                    };
                    events.push((
                        include.range.start_offset,
                        Step::Enter {
                            file: resolved.clone(),
                            from: child_from,
                        },
                    ));
                }
            }
            for (index, fact) in summary.macros.iter().enumerate() {
                events.push((
                    fact.range.start_offset,
                    Step::Fact {
                        file: file.clone(),
                        from,
                        index,
                    },
                ));
            }
            events.sort_by_key(|(offset, _)| *offset);
            for (_, event) in events.into_iter().rev() {
                pending.push(event);
            }
        }

        // **The table the conditions are asked about**, seeded with what the compiler predefines.
        //
        // A condition is a question about the *configuration* as much as about the headers — `#if defined(_CPPUNWIND)`
        // is decided by the compile command, not by any file this walk reads — and an unseeded table answers
        // `Unknown` for every such region. `self.index.macros()` is the same seed the renderer's own table starts
        // from (`Session::rendering_of`), so the two cannot disagree about what the compilation defines.
        let mut table =
            macros::MacroTable::from_marked(seed.unwrap_or_else(|| self.index.macros()));
        let mut parsed = cooked::ParsedDefinitions::new();

        // **One decision per `(offset, name)`** — the definition a file leaves behind, or `None` for a name it takes
        // away. A file's directives all land at one offset in the rendered file (the `#include` that reached it), so
        // only the state it leaves is observable from there, and a later file at the same offset replaces an earlier
        // one's answer exactly as the preprocessor would.
        //
        // The value is `(function_like, shape, body, parameters)`: `body` is `None` for an `#undef`, and `Some("")`
        // for a `#define` with no replacement list — which is still a definition, because `#if defined(NAME)` hears
        // yes for one.
        let mut decisions: std::collections::HashMap<
            (usize, String),
            (bool, MacroBody, Option<String>, Option<String>),
        > = std::collections::HashMap::new();
        let mut texts: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        // **A region's answer is remembered per file**: the question "is this `#if` taken" is asked about the
        // condition's *own* offset, where the renderer asks it with a state per offset (`cache::env::compose`). This
        // walk has one growing table and one position — the fact it is standing on — and taking the answer there is
        // right for every shape but one: a condition that names a macro its own body defines. Deciding
        // `#ifndef X / #define X` again *after* the `#define` would answer that the region is not taken, and every
        // fact after it would be dropped. So the answer is remembered per `(region, branch)`.
        let mut answers_per_file: std::collections::HashMap<
            String,
            std::collections::HashMap<(u32, usize), Option<bool>>,
        > = std::collections::HashMap::new();
        // **The file being rendered contributes nothing to its own starting environment.** Its `#define`s are what
        // *it* says, and the renderer reads them itself, in order, from offset 0 — handing them back as "what was in
        // force before the first line" would make a definition later in the file visible earlier. Measured, and it is
        // not a corner: a header's own include guard is a `#ifndef X / #define X` at the top, the summary records
        // that define as **Unconditional** on purpose (`deguard_the_files_own_guard` — the file is read once per
        // translation unit), so it entered the environment, `#ifndef X` was false, and every guarded header rendered
        // **empty**. `uv.h`: 13 263 tokens in, 0 bytes out; the same file rendered with its own guard excluded is
        // 37 112 bytes and 1 712 declarations.
        for (from, file, index) in order.iter() {
            let key = normalize_path(file, cfg!(windows));
            if key == root {
                continue;
            }
            let Some(summary) = self.index.summary(Path::new(&key)) else {
                continue;
            };
            let Some(fact) = summary.macros.get(*index) else {
                continue;
            };
            let answers = answers_per_file.entry(key.clone()).or_default();
            // **A `#define` outside every `#if` is a fact; one inside is a question.** The question is answered by
            // the conditions the summary stored (`SummaryGuards::conditionals`), evaluated against the table built so
            // far — which is what makes `JSON_TRY`/`JSON_CATCH` visible to a rendering: they are defined inside
            // `#if (defined(__cpp_exceptions) || …) … #elif …` in `macro_scope.hpp`, and a walk that ignores
            // conditional definitions leaves a header full of macro calls no parser can read.
            let visibility = a_facts_visibility(&summary.guards, fact, &table, answers);
            let is_a_definition = fact.kind.is_definition();
            let taken = match visibility {
                Visibility::Active => true,
                Visibility::Inactive => false,
                // **An undecided `#undef` still decides, and an undecided `#define` does not.** The pair is the one
                // the reverse walk had, and it is conservative in the direction that matters: claiming a name is a
                // macro because a `#if` *might* have defined it poisons every use downstream, while an `#undef` that
                // might have run is the direction that keeps a name out of the table.
                //
                // Measured on a production project's precompiled header, which takes the SDK's `min`/`max` away
                // inside `#if defined(_WIN32)`: keeping `min` defined expanded `std::min(a, b)` into
                // `std::((( a ) < ( b )) ? ( a ) : ( b ))` and reported *expected `;` after expression* on a line a
                // compiler accepts. See `tests/undef_of_an_included_macro.rs`.
                Visibility::Unknown => !is_a_definition,
            };
            if !taken {
                continue;
            }
            let place = (*from, fact.name.to_string());
            if !is_a_definition {
                // **An `#undef` in force takes the name away from that offset on** — in the table the next condition
                // reads, and in the timeline the renderer is given.
                table.undefine(&fact.name, *from);
                decisions.insert(place, (fact.function_like, fact.body, None, None));
                continue;
            }
            let Some(range) = fact.body_range else {
                // **A `#define` with no replacement list is a definition all the same.** `#define GUARD` turns the
                // name into a macro that expands to nothing, and `#if defined(GUARD)` must hear yes; the old walk
                // left it out entirely, so an empty definition was invisible to every later condition.
                parsed.define_in(&mut table, &fact.name, None, "", *from);
                decisions.insert(
                    place,
                    (fact.function_like, fact.body, Some(String::new()), None),
                );
                continue;
            };
            if !texts.contains_key(&key) {
                let Some(text) = self.files.read(file) else {
                    continue;
                };
                texts.insert(key.clone(), text);
            }
            let Some(text) = texts.get(&key) else {
                continue;
            };
            let Some(body) = text.get(range.start_offset..range.start_offset + range.length) else {
                continue;
            };
            // A function-like macro is substituted by parameter, and the list is the text between the name and the
            // replacement list — the one piece a fact does not carry and the source does.
            let parameters = fact.function_like.then(|| {
                text.get(fact.range.start_offset + fact.range.length..range.start_offset)
                    .map(str::trim)
                    .unwrap_or("()")
                    .to_string()
            });
            // **The table the next condition reads** — the same parse the renderer's environment goes through, so a
            // definition cannot say one thing to a `#if` and another to the stream.
            parsed.define_in(&mut table, &fact.name, parameters.as_deref(), body, *from);
            decisions.insert(
                place,
                (
                    fact.function_like,
                    fact.body,
                    Some(body.to_string()),
                    parameters,
                ),
            );
        }
        let mut entries: Vec<IncludedMacro> = decisions
            .into_iter()
            .map(
                |((from, name), (function_like, shape, body, parameters))| match body {
                    Some(body) => IncludedMacro::defined_with_body_and_parameters(
                        from,
                        &name,
                        function_like,
                        shape,
                        Some(&body),
                        parameters.as_deref(),
                    ),
                    // An `#undef`: the name is not a macro from `from` on, and the entry says so — the table the
                    // renderer builds applies it with the same offset the definitions carry.
                    None => IncludedMacro {
                        from_offset: from,
                        name: std::sync::Arc::from(name.as_str()),
                        definition: None,
                        body_text: None,
                        parameters: None,
                    },
                },
            )
            .collect();
        entries.sort_by(|left, right| {
            left.from_offset
                .cmp(&right.from_offset)
                .then_with(|| left.name.cmp(&right.name))
        });

        Some(MacroEnvironment::from_included_macros(entries))
    }

    /// **The file's own timeline, walked from what this store holds** — the second pass's fallback arm needs one.
    ///
    /// A `TranslationUnit` is the walk of a closure; the session keeps them in a table and hands them out, and the
    /// store has the same ingredients without the table: every summary in the index and every text behind them. What
    /// this builds is the timeline the file would have had if it had been walked for itself, which is the environment
    /// its own reading was built with — the answer the `through_a_timeline` arm gets from a unit it was handed.
    ///
    /// `None` when the file has no summary, which is a file the pass has nothing to say about.
    #[allow(dead_code)]
    fn a_timeline_of_its_own(
        &self,
        path: &Path,
        sources: &std::collections::HashMap<String, String>,
    ) -> Option<std::sync::Arc<TranslationUnit>> {
        let root = self.index.summary(path)?;

        // **Every file of the closure, text and all, before the walk starts** — `walk`'s lookup hands out `&str` for
        // the text it is given, so something has to own those strings for as long as it runs. The texts the pass has
        // already copied are reused; the rest are read here.
        let mut texts: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut queue: std::collections::VecDeque<PathBuf> = std::collections::VecDeque::new();
        queue.push_back(root.path.clone());
        // **Only a closure the index can describe in full is rendered.** A walk taken while the
        // queue is still filling sees the includes that happen to be indexed yet, so its rendering
        // is of *part of the program* — a reading that will change again when the rest arrives. A
        // file whose closure is not all here keeps the summary the first pass built, which is a
        // reading of its own text and does not depend on timing at all.
        let mut complete = true;
        while let Some(file) = queue.pop_front() {
            let key = normalize_path(&file, cfg!(windows));
            if !seen.insert(key.clone()) {
                continue;
            }
            let Some(text) = sources
                .get(&key)
                .cloned()
                .or_else(|| self.files.read(&file))
            else {
                complete = false;
                continue;
            };
            match self.index.summary(&file) {
                Some(summary) => queue.extend(
                    summary
                        .includes
                        .iter()
                        .filter_map(|include| include.resolved.clone()),
                ),
                None => complete = false,
            }
            texts.insert(key, text);
        }
        if !complete {
            return None;
        }

        // The walk's own definition cache: one parse per `#define` rather than one per file that includes it.
        let mut definitions = summary::MacroDefinitions::default();
        let unit = TranslationUnit::walk(
            root,
            |wanted| {
                let summary = self.index.summary(wanted)?;
                let key = normalize_path(wanted, cfg!(windows));
                let text = texts.get(&key)?;
                Some((summary, text.as_str()))
            },
            self.index.macros(),
            &mut definitions,
            // **Not shared**: a timeline this walk produces for one file of a re-read slice is not the shared answer
            // for a root, and filing it under the closure's identity would hand it to a caller that asked for the
            // root. The walk's contribution cache is what makes a repeat walk cheap, and that is passed below.
            false,
            self.contributions(),
        )
        .with_the_command_spelling(
            self.config
                .presumed_name_for(&root.path)
                .map(Path::to_path_buf),
        );
        Some(std::sync::Arc::new(unit))
    }

    /// Forget everything the store holds about `path`, because the file is gone.    ///
    /// The disk entry is **not** removed: it is keyed by the text, so if the file comes back with the text it had,
    /// the entry is exactly the summary it needs, and deleting it would throw away a hit for no reason. What this
    /// drops is the in-memory summary, so that a query stops finding declarations in a file that no longer exists.
    ///
    /// Returns whether there was anything to forget.
    /// **How many times a summary has been dropped or invalidated** — the clock `index::walk_cache` keys its
    /// contributions by.
    ///
    /// A contribution depends on the contents of every file in its subtree, and there is no cheap way to hash that
    /// whole set. What is cheap is a counter that only moves when a summary is dropped: one edit anywhere retires every
    /// contribution, which is conservative in the only safe direction, and ordinary commits do not move it — so a load
    /// keeps its contributions from one file to the next, which is the whole point.
    pub fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn a_summary_was_dropped(&self) {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.contributions().clear();
    }

    pub fn forget(&mut self, path: &Path) -> bool {
        self.a_summary_was_dropped();
        let key = normalize_path(path, cfg!(windows));
        self.refined_marks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
        self.dead_macros
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&key);
        self.index.forget(path)
    }

    /// Does a stored summary still describe what the filesystem says *now*?
    ///
    /// The one question its key cannot answer. Everything else a summary depends on is in the key — the text, the
    /// configuration, the directory — but `#include "x.h"` resolving to `/p/x.h` is a fact about **which candidate
    /// paths exist**, and a key that had to name that could not be computed from the text, which is what the whole
    /// lookup-before-parse design rests on.
    ///
    /// So a stored summary is a *candidate*, and this is the check that makes it an answer: every include is
    /// resolved again, and the summary is used only if each one resolves exactly where it did before. The
    /// alternative — trusting the entry and letting the watcher repair things — would make correctness depend on
    /// never missing a filesystem event, and a watcher can always miss one: a queue overflows, a network filesystem
    /// reports nothing, an editor writes in a way nobody anticipated. This way the watcher is an optimisation (it
    /// refreshes things *promptly*) rather than a load-bearing part of the design.
    ///
    /// The cost is a handful of `exists` calls per include on a hit, against a parse. `examples/measure.rs` is
    /// where that trade is measured rather than assumed.
    fn resolution_still_holds(&self, path: &Path, summary: &FileSummary) -> bool {
        // A summary with no includes has nothing that could have moved, which is the common case for a `.cpp` and
        // costs nothing to recognise.
        if summary.includes.is_empty() {
            return true;
        }

        let directory = path.parent().unwrap_or(Path::new("."));
        let config = self.config.for_file(path);

        summary
            .includes
            .iter()
            .all(|fact| self.where_it_resolves_now(fact, directory, &config) == fact.resolved)
    }

    /// **Where an `#include` resolves *now*** — the search, remembered for the life of the store.
    ///
    /// # Why it is remembered, measured
    ///
    /// [`SummaryStore::resolution_still_holds`] re-runs the search for every include of every stored summary, because
    /// a summary records where an include resolved and nothing in its key would notice a header appearing earlier on
    /// the path. That is the right rule, and it is what makes a warm start almost entirely this: on
    /// `EmmyLuaCodeStyle` a warm start's `prepare_a_wave` was **9.3 s**, of which the decode of 1714 stored summaries
    /// was **0.4 s** and these searches were the rest (`CPPLS_TRACE_COOKING=1` prints the split per wave). Each
    /// search walks the include paths with a filesystem probe per candidate.
    ///
    /// # Why it may be remembered
    ///
    /// Because the answer is a function of the **question** — the spelling, the form, and (for a quoted include) the
    /// directory it is asked from — and not of the file that asks it. `#include <vector>` is one search asked by four
    /// hundred headers; `#include "config.h"` is one search per directory. The store is built once per session and
    /// its index already answers from summaries read at one moment, so remembering the searches of that moment cannot
    /// be less current than what is already in memory — and it is *more* consistent than the loop it replaces, where
    /// two files verified a millisecond apart could disagree if a header appeared between them.
    ///
    /// **The configuration is the file's own**, not the store's project-wide one. A source file's compile command
    /// carries include directories a header's does not, and the parser that wrote the summary used
    /// [`CompilerConfig::for_file`] (`FileIndexer::scan_includes`); validating with the project-wide list asked a
    /// different question and answered a different path. On the neovim checkout that rejected every source summary:
    /// the summary said `build/src/nvim/auto/...generated.h`, validation searched the project-wide paths and found
    /// `build/include/...generated.h`, and each warm start re-parsed every `.c` file.
    fn where_it_resolves_now(
        &self,
        fact: &IncludeFact,
        directory: &Path,
        config: &CompilerConfig,
    ) -> Option<PathBuf> {
        // An angled include's search does not look at the including file's directory, so it is not part of the
        // question — and leaving it out is what turns four hundred `<vector>`s into one search.
        let key = (
            fact.form,
            fact.is_next,
            Box::from(fact.spelling.as_str()),
            match fact.form {
                IncludeForm::Angle => PathBuf::new(),
                IncludeForm::Quote | IncludeForm::Macro => directory.to_path_buf(),
            },
        );
        // **The same include spelling can resolve differently for different files**, because a source file's
        // compile command carries include paths a header's does not. The question is therefore the spelling plus the
        // configuration that asks it, not the spelling alone.
        let search_key = self.include_search_key(&key, config);
        let key = (key.0, key.1, key.2, key.3, search_key);

        if let Ok(searches) = self.include_searches.lock()
            && let Some(known) = searches.get(&key)
        {
            return known.clone();
        }

        let resolver = include::IncludeResolver::new(&self.files, config);
        let mut interner = file::paths::PathInterner::new(cfg!(windows));
        let resolved = resolver
            .resolve(&fact.as_include(), directory, None, &mut interner)
            .resolved()
            .map(|found| found.path.clone());

        if let Ok(mut searches) = self.include_searches.lock() {
            if searches.len() >= MAX_INCLUDE_SEARCHES {
                searches.clear();
            }
            searches.insert(key, resolved.clone());
        }

        resolved
    }

    /// **The key a resolution is remembered under for this session** — see [`SummaryStore::where_it_resolves_now`].
    ///
    /// The in-memory key is the question: form, whether it is a `#include_next`, the spelling, the directory asked
    /// from, and the **file's own configuration**. The last part is what keeps a source file's search from answering
    /// a header's: a compile command may put an include directory ahead of the project-wide list, and the same
    /// spelling then resolves differently in the two files.
    ///
    /// **Not persisted.** A stored answer names a path from an earlier filesystem; a path that still exists is not
    /// evidence that it is still the path the search chooses, and using one here rejects summaries that mention a
    /// header that moved — see `a_second_session_does_not_trust_a_stored_include_search`.
    fn include_search_key(
        &self,
        memory: &(IncludeForm, bool, Box<str>, PathBuf),
        config: &CompilerConfig,
    ) -> String {
        let (form, is_next, spelling, directory) = memory;
        let paths: Vec<String> = config
            .include_paths
            .iter()
            .map(|path| format!("{}:{}", path.directory.to_string_lossy(), path.is_system))
            .collect();
        let folded = format!(
            "{form:?}|{is_next}|{spelling}|{directory:?}|{paths:?}|{:?}",
            config.dialect()
        );
        content_hash(&folded).to_string()
    }

    /// The work set when `path` changes: the file, and everything that transitively includes it.
    ///
    /// The reverse include edges are the whole point of having them. A change to a header can change the meaning
    /// of every file below it, and a change to a `.cpp` changes nothing else — because nothing includes it — so
    /// the two cases differ by a graph walk rather than by a policy.
    ///
    /// The order is the walk's, outermost last, which is the order a caller should rebuild in if it wants the
    /// files that depend on others to be rebuilt after them — though the key makes the order irrelevant to
    /// *correctness*, since each file is judged against its own contents.
    ///
    /// Note what this does **not** say: that the returned files need rebuilding. Their keys are computed from
    /// their own text, so a file whose text did not change is a cache hit, and asking is cheaper than deciding.
    /// That is also why the *watcher* ([`crate::index::watch`]) does not call this for an ordinary edit: a file's
    /// summary does not depend on the contents of what it includes, so an edited header is one file to re-read,
    /// not fifty. What does invalidate a summary without its text changing is a file **appearing or
    /// disappearing**, because a summary records where its includes *resolved* — and that is what this walk is
    /// for, since the files that resolved to the one that moved are exactly its includers.
    pub fn invalidate(&self, path: &Path) -> Vec<PathBuf> {
        self.a_summary_was_dropped();
        let mut work = Vec::new();
        let mut visited: HashSet<String> = HashSet::new();
        let mut pending = vec![path.to_path_buf()];

        while let Some(current) = pending.pop() {
            let key = normalize_path(&current, cfg!(windows));
            if !visited.insert(key) {
                continue;
            }

            work.push(current.clone());

            for includer in self.index.includers_of(&current) {
                pending.push(includer);
            }
        }

        work
    }

    /// The compilation context of `path`, as the cache keys on it: the configuration **and** the directory.
    ///
    /// Every field, in order, spelled out rather than hashed through a derived implementation — a new field on
    /// [`CompilerConfig`] has to be added here deliberately. A configuration field that is missed makes two
    /// different configurations share a key, which is a wrong summary rather than a cache miss, and a derived
    /// hash would make that the default outcome of forgetting.
    ///
    /// The directory is here for the same reason the include paths are: it is where the compiler *starts looking*.
    /// `#include "widget.h"` in `/p/a.cpp` and in `/p/sub/b.cpp` is the same text describing two different
    /// compilations, and leaving the directory out let the two share one entry — so the second file was handed the
    /// first one's resolved includes, and a jump into a header it does not include. See [`SummaryKey`].
    ///
    /// The include paths are hashed **as the resolver uses them** — resolved against the working directory — so
    /// the working directory is accounted for exactly to the extent that it changes what is found, and a caller
    /// that runs the compiler from somewhere else without changing any `-I` keeps the cache.
    ///
    /// The standard, the target, `-D` and `-U` are here although nothing in a summary depends on them yet: they
    /// are the rest of what the compile database says a file was compiled with, they cost one hash of a few
    /// strings, and the first feature that reads them — a parser that is told `-std=c++20`, a condition evaluated
    /// against a command-line macro — must not also have to remember to come back here.
    pub fn context_hash(&self, path: &Path) -> u64 {
        let mut bytes = Vec::new();

        for include_path in &self.config.include_paths {
            let directory = self
                .config
                .resolve_against_working_directory(&include_path.directory);
            bytes.extend_from_slice(normalize_path(&directory, cfg!(windows)).as_bytes());
            bytes.push(u8::from(include_path.is_system));
            bytes.push(0);
        }
        bytes.push(b'|');

        for define in &self.config.defines {
            bytes.extend_from_slice(define.name.as_bytes());
            bytes.push(b'=');
            if let Some(value) = &define.value {
                bytes.extend_from_slice(value.as_bytes());
            }
            bytes.push(0);
        }
        bytes.push(b'|');

        for undefine in &self.config.undefines {
            bytes.extend_from_slice(undefine.as_bytes());
            bytes.push(0);
        }
        bytes.push(b'|');

        for text in [&self.config.standard, &self.config.target] {
            if let Some(text) = text {
                bytes.extend_from_slice(text.as_bytes());
            }
            bytes.push(0);
        }
        bytes.push(b'|');

        // **Which compiler** the configuration is for, because it changes the *reading*: `__int128` is a type to
        // g++ and a name to cl.exe, so the same text yields two different summaries and a cache that confused them
        // would serve one target's facts to the other. See `CompilerConfig::dialect`.
        bytes.push(match self.config.dialect() {
            Dialect::Gnu => b'g',
            Dialect::Msvc => b'm',
        });
        // …and **which project family the unit is**, for the same reason one step stronger: the same text is a
        // kernel definition to `nvcc`, an AICore kernel to `ccec`, and to nobody else, so a summary made under one
        // reading must never answer another. Unreal is not a grammar switch, but its conventions and defines change
        // what the project's own headers mean, so it is part of the same key byte.
        bytes.push(match self.config.language() {
            ProjectLanguage::Cpp => b'-',
            ProjectLanguage::Cuda => b'c',
            ProjectLanguage::Unreal => b'u',
            ProjectLanguage::AscendC => b'a',
        });
        bytes.push(0);

        // **Whether an include nothing could place may be looked for in the tree**, because it changes which file a
        // summary is *about*: the same text resolves `#include "Session/IOSession.h"` to a header under the root with
        // this on and to nothing with it off, and a cache keyed without it would serve one project's facts to the
        // other. One byte, and it is the difference between an answer and a wrong one.
        bytes.push(u8::from(self.config.fuzzy_includes));
        bytes.push(0);

        // **And whether the macro environment is the whole of what the compilation defines**, which is the same
        // kind of fact as the dialect: it changes the *reading* rather than the configuration. A summary built
        // without the claim cannot put a macro body behind a conditional in force — `_STD_BEGIN`'s
        // `namespace std {` is written under `#if _STL_COMPILER_PREPROCESSOR` in `yvals_core.h` — so every
        // declaration MSVC's headers contribute is filed at file scope, and with the claim made the same text under
        // the same flags gives the scoped reading. Measured on one workspace, one file, one configuration:
        // `<xstring>` came out with 129 facts, 38 of them scoped, and 1631 facts, 524 of them scoped. Two readings
        // that far apart must not share a key, and the flag is not in `CompilerConfig` because it is not a flag the
        // project was compiled with — it is what the analysis was able to find out. See
        // [`crate::index::environment::compilation_environment`].
        bytes.push(b'c');
        bytes.push(u8::from(self.index.macros().is_incomplete()));
        bytes.push(0);

        // **And the name `__FILE__` will answer**, because a rendering reads it: a file whose command spells it
        // `src/a.cpp` and the same file spelled `/project/src/a.cpp` are one file to the index and two names to a
        // compiler, so a summary built under one must not answer the other. `None` — no command names the file — is
        // an empty segment, and the path itself is already what the row is stored under.
        bytes.push(b'|');
        if let Some(presumed) = self.config.presumed_name_for(path) {
            bytes.extend_from_slice(presumed.to_string_lossy().as_bytes());
        }

        bytes.push(b'|');
        bytes.extend_from_slice(
            normalize_path(path.parent().unwrap_or(Path::new(".")), cfg!(windows)).as_bytes(),
        );

        fnv1a64(&bytes)
    }
}

/// **The macro bodies the shape reader asks about, out of the unit that reads this file.**
///
/// The one place the pass's environments are built, for both of its loops: a file has one environment — the
/// position its frame occupies in the timeline of the unit that reads it — and asking twice would be asking the
/// same question twice.
///
/// `None` when no unit in `environments` reads the file, which the caller answers with the plain shape: a file
/// outside every unit is one nobody compiled, and there is no environment to read its bodies in.
///
/// # Why it answers the pieces rather than a [`FileMacros`](crate::preprocess::cooked::FileMacros)
///
/// Because the renderer **borrows** its environment (`FileMacros::new` takes `&dyn MacroEnvironment`), and the view
/// below is a value: returning a `FileMacros` would return something that borrows a local. The caller binds the view
/// and builds the cook where it is used, which is one line and no allocation — a `MacroView` is two words.
fn bodies_of<'pass>(
    environments: &'pass [(
        &'pass std::sync::Arc<TranslationUnit>,
        UnitDefinitions<'pass>,
    )],
    path: &Path,
) -> Option<(MacroView<'pass>, &'pass UnitDefinitions<'pass>)> {
    environments.iter().find_map(|(unit, definitions)| {
        let view = unit.environment_of(path)?;
        Some((view, definitions))
    })
}

/// Does this text mention any of `names` as a whole word?
///
/// The filter [`SummaryStore::re_read_what_a_body_changes`] uses, and it is deliberately a **text** scan rather
/// than a parse: a parse is the thing the filter exists to avoid, and the question it answers ("could this file's
/// reading change?") only ever needs a sound over-approximation. A name inside a comment or a string literal counts
/// as a mention, which costs one re-parse of a file whose summary comes out identical; a name that is *not* in the
/// text cannot be invoked, so no file that could change is skipped.
///
/// `names` is a **set** and not a slice: this runs once per word of every file being re-read, and asked against a
/// list it is a linear scan per word (see the call site — that was 3.5 s of a 9.4 s index).
fn mentions_one_of(text: &str, names: &HashSet<&str>) -> bool {
    words_of(text).any(|word| names.contains(word))
}

/// The words of a text, by the rule [`mentions_one_of`] compares with — **one rule, two readers**, because the
/// scan that decides which macro bodies to ask about ([`SummaryStore::re_read_what_a_body_changes`]) narrows itself
/// by "which words do the files being re-read mention", and a second, slightly different notion of a word there
/// would be a filter that silently skips a file this one would have re-read.
fn words_of(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
}

/// Every whole word the files in `files` mention, as a set — the narrowing [`SummaryStore::re_read_what_a_body_changes`]
/// applies, and a **superset** of the names `mentions_one_of` could match in any of them.
#[cfg(test)]
mod the_plain_shape_tests {
    use super::{APlainShape, the_plain_shape};

    /// **The three answers, with the shapes that make the pass pay for a timeline or not.**
    ///
    /// The one that matters is the middle: `((a) > (b) ? (a) : (b))` is not a namespace whatever `a` expands to, so the
    /// environment cannot change it and the pass used to ask anyway — measured on `EmmyLuaCodeStyle`, where thirteen
    /// whole-closure timelines were built per drain to answer such questions with `no`.
    #[test]
    fn a_body_is_settled_without_an_environment_unless_it_begins_with_a_name() {
        for (body, expected) in [
            ("namespace std {", APlainShape::Used),
            ("}", APlainShape::Used),
            ("::std::", APlainShape::Used),
            ("try {", APlainShape::Used),
            ("((a) > (b) ? (a) : (b))", APlainShape::Settled),
            ("42", APlainShape::Settled),
            ("\"text\"", APlainShape::Settled),
            ("", APlainShape::Settled),
            (
                "_EXTERN_CXX_WORKAROUND namespace std {",
                APlainShape::Unplaceable,
            ),
            ("_STD_BEGIN", APlainShape::Unplaceable),
        ] {
            assert_eq!(the_plain_shape(body), expected, "{body:?}");
        }
    }
}

/// **What the plain reader can say about a macro body without its environment.**
///
/// The three answers are the whole point of the pre-flight below: two of them need no timeline.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum APlainShape {
    /// `namespace std {`, `}`, `try {`, `::std::` — a reading uses the body, and the plain reader already said so.
    Used,
    /// `Other`, and no environment can change that: the body does not begin with a **name**. `((a) > (b) ? (a) : (b))`
    /// is not a namespace whatever `a` expands to, and neither is a literal or an operator.
    Settled,
    /// `Other`, and the body begins with a name — what that name expands to is what decides the shape, so this is the
    /// only case that needs an environment.
    Unplaceable,
}

/// **Write a refined summary under the key that names the closure it was read in** — the half of the second pass that
/// used to be thrown away, and the reason a second start can skip the pass instead of redoing it.
fn store_it(
    database: &Option<std::sync::Arc<cache::cache_db::SummaryCache>>,
    path: &Path,
    summary: &FileSummary,
    generation: u64,
) {
    let Some(database) = database else {
        return;
    };
    database.put(summary.key, summary);
    // **The file's row stays the unrefined one** (`env: 0`): it describes the file, not a reading of it, and a
    // `(path, env)` row would have to know which environments will be wanted. `collect` keeps every reading whose
    // `(content, config)` is live, which is what lets the refined entry and the unrefined one coexist.
    database.note_file(
        path,
        summary.key.content_hash,
        summary.key.context_hash,
        0,
        generation,
    );
}

fn the_plain_shape(body: &str) -> APlainShape {
    if shape_of_a_body(body).a_reading_uses_this() {
        return APlainShape::Used;
    }
    // The first significant character, after the line splices and whitespace a replacement list may begin with.
    let mut characters = body
        .trim_start_matches(['\\', ' ', '\t', '\n', '\r'])
        .chars();
    match characters.next() {
        Some(first) if first.is_alphabetic() || first == '_' => APlainShape::Unplaceable,
        _ => APlainShape::Settled,
    }
}

fn words_mentioned_by(
    sources: &std::collections::HashMap<String, String>,
    files: &[PathBuf],
) -> HashSet<String> {
    let mut mentioned: HashSet<String> = HashSet::new();

    for path in files {
        let Some(text) = sources.get(&normalize_path(path, cfg!(windows))) else {
            continue;
        };
        for word in words_of(text) {
            if !mentioned.contains(word) {
                mentioned.insert(word.to_string());
            }
        }
    }

    mentioned
}

/// Does this summary write an `#include` the compiler **certainly looks for** whose target was never found?
///
/// The one question that has to be asked before a summary is stored, because the answer is a fact about the
/// filesystem and the key cannot see it. See the module documentation.
///
/// # Only the unconditional ones, and the measurement that says why
///
/// An `#include` written inside a conditional is one the compilation **may not take**, and refusing to write a whole
/// summary because such a target is missing is refusing it for a line the compiler never reads. MSVC's own
/// `xmmintrin.h` is that case, and it is not exotic — `<intrin.h>` reaches it, and much of the Windows SDK includes
/// that:
///
/// ```c
/// #ifdef __ICL                  /* Intel's compiler, and only it */
/// #ifdef _MM_FUNCTIONALITY
/// #include "xmm_func.h"         /* absent from the whole MSVC tree, and never looked for */
/// #endif
/// ```
///
/// Measured before this rule was narrowed: a 126-file standard-library closure reported **1 file not stored**, and
/// `E:\EmmyLuaCodeStyle` reported **235 of 1729** — every file that reaches that header, re-parsed on every run, for
/// a line no compiler reads.
///
/// # Why narrowing does not weaken the guarantee
///
/// The hazard is "the file appears and the key does not notice", and it is covered on the **read** side by
/// [`SummaryStore::resolution_still_holds`], which re-runs the search for *every* include — conditional or not — and
/// refuses an entry whose answer has changed. A stored `None` that has become a `Some` is exactly that mismatch, so
/// the entry is dropped the moment the header appears, whether or not this rule was willing to write it.
///
/// `FactGuard::Unconditional` is the guard of an include with no `#if` around it **and of one inside nothing but the
/// file's own include guard**, which [`crate::index`] clears on purpose (`deguard_the_files_own_guard`): a guarded
/// header's body is read by every inclusion that does anything. So a missing unconditional include — the case this
/// rule has always been about, and the case its tests write — is still refused, and only a genuinely conditional one
/// is let through.
fn has_unresolved_includes(summary: &FileSummary) -> bool {
    summary.includes.iter().any(|include| {
        include.resolved.is_none() && matches!(include.guard, summary::FactGuard::Unconditional)
    })
}

#[cfg(test)]
mod tests;
/// **What a reading was taken under**, as one number — the `(name, body)` pairs in force, sorted and hashed.
///
/// Sorted first, so two environments that differ only in the order a walk met the definitions hash the same: the
/// whole point of the number is that a header included by two roots shares one summary when it sees the same macros,
/// and only then. See [`SummaryKey::env_hash`].
fn environment_hash(facts: &dyn MacroFacts) -> u64 {
    let mut pairs: Vec<(String, String)> = Vec::new();
    facts.for_each_body_in_force(&mut |body| {
        pairs.push((body.name.to_string(), body.body.to_string()));
    });
    pairs.sort();
    let mut bytes: Vec<u8> = Vec::new();
    for (name, body) in &pairs {
        bytes.extend_from_slice(name.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(body.as_bytes());
        bytes.push(0);
    }
    fnv1a64(&bytes)
}

/// **Was the region a fact was written in compiled?** — asked of the conditions the summary stored, against the
/// table the walk has built so far.
///
/// The rule is [`crate::SummaryGuards::visibility_of`]'s — every enclosing region must be taken, one that is not
/// makes the answer `Inactive`, and one that cannot be decided makes it `Unknown` — with one difference: the answer
/// for a region's branch is **remembered**, because this walk stands at one position (the fact) rather than at the
/// condition's own offset.
///
/// # Why the answer is remembered rather than recomputed
///
/// A condition can name a macro its own body defines, and the canonical shape is
///
/// ```cpp
/// #ifndef _STD_BEGIN
/// #define _STD_BEGIN namespace std {
/// #endif
/// ```
///
/// Recomputing `#ifndef _STD_BEGIN` at the second fact of that body would find the name defined *by its own
/// region* and answer that the region is not taken — so every fact after the first would be dropped. Remembering
/// the first answer is what makes the region decide once, which is what the preprocessor does: the condition is
/// read where it is written, and the body does not change it.
///
/// The key is `(region, branch)` rather than the region: an `#if`/`#elif` pair is one region with two bodies, and
/// the two branches are different questions with different answers.
fn a_facts_visibility(
    guards: &summary::SummaryGuards,
    fact: &summary::MacroFact,
    table: &macros::MacroTable,
    answers: &mut std::collections::HashMap<(u32, usize), Option<bool>>,
) -> Visibility {
    let summary::FactGuard::Region(innermost) = fact.guard else {
        return Visibility::Active;
    };

    let mut unknown = false;
    for at in guards.conditions_of(innermost) {
        // **The branch the fact sits in**, which is what makes an `#elif` body a different question from the `#if`
        // body of the same region.
        let Some(region) = guards.region_at(at.region, fact.range.start_offset) else {
            unknown = true;
            continue;
        };
        let key = (at.region, region.active_branch);
        let answer = match answers.get(&key) {
            Some(answer) => *answer,
            None => {
                let answer = region.visibility(table);
                answers.insert(key, answer);
                answer
            }
        };
        match answer {
            Some(true) => {}
            Some(false) => return Visibility::Inactive,
            None => unknown = true,
        }
    }

    if unknown {
        Visibility::Unknown
    } else {
        Visibility::Active
    }
}

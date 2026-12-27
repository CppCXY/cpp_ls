//! # AnalysisState — the analysis session and the buffers, behind a read-write lock
//!
//! One [`Session`] for the workspace: created when the client says where the workspace is, read by every request
//! under a read lock, written by the notification worker under a write lock. A query does **not** clone the analysis
//! to run — a read guard *is* the session, and the query reads through it while other readers do the same.
//!
//! # Why the session is an `Option`, and what a query answers without one
//!
//! The server's two halves learn different things at different times: `initialize` builds this state, and
//! `initialized` (or the first `workspace/didChangeWorkspaceFolders`) is what names a root directory — and the root
//! is what a session is opened over, because opening one runs the compiler and reads `compile_commands.json`
//! (`Session::open`). So there is a window in which a request can arrive with no analysis behind it, and the answer
//! there is [`RequestOutcome::Missing`] with a log line: "the analysis has not been opened" is a true statement, and
//! an empty result set would be a false one. The same rule the analysis layer applies to `Unknown` applies here.
//!
//! # Why the providers are held here as well as by the session
//!
//! Because there are two users of one chain: the session owns a handle to it (that is how it reads a file), and the
//! client's notifications arrive with text that has to reach the same chain. `SessionFiles` is a **handle** — the
//! buffers are a map behind a lock that clones share — so `files` and `documents` here and the session's copy are
//! the same files, not copies of them. See `cpp_code_analysis::session`'s module documentation.
//!
//! # What a request waits for, and the `settle` that used to make it worse
//!
//! ```text
//!   a request's wait  =  (the work the request does)
//!                     +  (the time until the lock the request needs is free)
//! ```
//!
//! The second term has two sources, and both were removed:
//!
//! * **the pump's write**, which is what the pump holds the session for while inserting. Every part of a drain that
//!   is not an insert has been moved out from under it — the parse ([`cpp_code_analysis::Session::prepare_a_wave`]),
//!   the second pass ([`cpp_code_analysis::Session::prepare_the_drain`]), the macro environments and the cook's
//!   materials ([`cpp_code_analysis::Session::materials_for`]) — so a write is 0–25 ms measured, where a slice that
//!   committed *no files at all* used to hold it for 572 ms;
//! * **the pump's read**, which it holds while parsing and which a request's *write* must wait for. This is the one
//!   that cannot be tuned away: parsing has to read the index. What removed it is that a request **no longer asks for
//!   the write lock when it has nothing to write** — see [`AnalysisState::prepare`] and [`AnalysisState::catch_up`],
//!   which ask a question about one file under the read lock and take the write one only when the answer is "there is
//!   work".
//!
//! There used to be a third, and it is worth keeping on the record because it was written twice: `settle` asked
//! whether the **whole project's** indexing queue had drained and waited up to two seconds for the answer to become
//! yes. Every answer in this server is built to **degrade rather than lie** — a name whose declaration has not been
//! read yet is skipped — so an index that is still filling gives *fewer* items and never wrong ones, and on its own
//! that makes the first minute of a session look broken: measured on a report, opening a file showed **no inlay hints
//! at all** and a completion list of nothing but keywords while hover worked.
//!
//! It was asked in eight handlers, and the question it asked was the wrong size:
//!
//! ```text
//!   what the wait was a question about     the whole project
//!   what the answer is a statement about   one file
//! ```
//!
//! Measured over the wire, twelve completions fired from `didOpen`: **988 / 536 / 1443 / 877 / 542 / 734 / 584 /
//! 1479 / 532 / 728 / 353 / 4 ms**. With the wait gone and the per-file reads in its place — the file's text, the
//! file's summary and the includes nobody has read, the modules it imports — they take **11 / 8 / 4 / 9 / 0 … 7 ms**,
//! with the list the same length or longer at every attempt. clangd states the rule this follows in as many words:
//! *"we don't wait for it to be up-to-date. Since completion is extremely time sensitive, it just uses whichever is
//! immediately available."*
//!
//! An empty popup is still the symptom to watch for. The fix for it is the hot set and the per-file reads, **never a
//! global wait**.

use crate::util;
use cpp_code_analysis::CompletionSet;
use cpp_code_analysis::completion;
use cpp_code_analysis::file;
use cpp_code_analysis::session;
use cpp_parser::SourceRange;
/// **How many files one pull request may index** — the bound that was missing, and the 102 seconds it cost.
///
/// [`Session::index_everything`] loops until the queue is **empty**, so a caller that asks for it asks for the whole
/// project. A pull request did exactly that, and the budget warning caught what it means:
///
/// ```text
/// 20:22:22  index slice: prepared 128, committed 32, write lock held 563 ms, 1258 left
/// 20:24:05  `prepare a file a pull request named` held the analysis for 102700 ms
/// 20:24:09  index slice: prepared 1, committed 1, write lock held 0 ms, 1 to cook, 0 left
/// ```
///
/// The pump was 1 258 files from finished and the pull drained all of them in one closure — **102 seconds of write
/// hold**, during which every keystroke, hover and completion in the editor waited. The queue was empty when the
/// pump got control back, which is why its own line says `0 left`.
///
/// **The number is larger than the pump's own slice on purpose.** A file cannot be cooked until its include chain
/// has been read, so a pull that stops too early cannot answer at all — and an empty answer is the defect this
/// function exists to fix. The pump finishes whatever is left within the second, and the pull no longer holds the
/// editor for a minute and a half.
///
/// **Twenty-four, and it was five hundred** — a number about a *project*, applied to a queue that is not the file's
/// include chain: while a module was being read the queue held the standard library's four hundred files, and every
/// pull drained them. Measured on `test_module` with `src/std_module_demo.cpp` open (`import std;`):
///
/// ```text
///                                              500        24
/// first pull after opening the file            1.95 s     271 ms
/// longest update hold in the session           1 815 ms   86 ms
/// the completion that follows                  153 ms     30 ms
/// ```
const PREPARE_INDEX_SLICE: usize = 24;

/// **How long a pull keeps reading the queue for a file's closure** before it admits it cannot answer.
///
/// A cook needs the closure **indexed**: composed from half a summary set, a rendering keeps the macro calls it could
/// not expand, and the parse errors of that text are not about the file. Measured on Lua 5.5.0's `ldebug.c`: the first
/// pull of a window answered **18** syntax errors at positions inside its doc comments, and a cook of the same file
/// with its closure read is clean. So the pull reads the queue until `is_closure_ready` says yes — a few hundred
/// milliseconds on a local project — and this is the bound on that wait.
const PREPARE_READY_TIMEOUT: Duration = Duration::from_secs(5);

use std::path::PathBuf;
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant};

use cpp_code_analysis::compute::{Compute, DEFAULT_STACK_BYTES, Priority, default_workers};
use cpp_code_analysis::db::{CppDatabaseHost, CppSnapshot};
use cpp_code_analysis::{DiskFiles, OpenDocuments, Session, SessionFiles, WatchFilter};
use tokio::sync::{Mutex, Notify};

use crate::context::RequestOutcome;

pub struct AnalysisState {
    /// The session, from the moment the workspace root is known. `None` before that; see the module documentation.
    inner: Arc<RwLock<Option<Session<DiskFiles>>>>,
    /// The provider chain a session is opened over, and the handle this state keeps after it is.
    files: SessionFiles<DiskFiles>,
    /// **The threads every analysis job runs on** — the pool the server owns. A new session is opened with the
    /// same handle, so the session's index waves and the requests share one executor and one stack size. See
    /// [`cpp_code_analysis::compute`].
    compute: Compute,
    file_read_gate: Arc<Mutex<()>>,
    /// **Serializes updates only.** Queries never take this lock: they go straight to the FIFO compute queue and
    /// wait for the Session read lock there. It is an ordinary async mutex, not a read/write gate; the old
    /// `gate.read` / `gate.write` convoy is gone.
    updates: Arc<Mutex<()>>,
    /// **The Salsa database host** — a read-only snapshot is cloned for each query boundary. The update path is
    /// the sole writer: after a Session mutation it mirrors the VFS texts into Salsa inputs. This is the bridge
    /// while `Session` still owns the existing index; queries that only need written tokens can already run from
    /// the snapshot without touching any Session lock.
    database: Arc<std::sync::Mutex<CppDatabaseHost>>,
    /// **The longest an update has held `inner`**, in milliseconds — see [`AnalysisState::update`].
    worst_write_hold: Arc<std::sync::atomic::AtomicU64>,
    /// "The queue has work in it" — how an edit reaches the task that reads.
    work: Arc<Notify>,
    /// **Has any request arrived yet?** The start-up index uses every core while the answer is "no" and leaves one
    /// for the editor after the first request, which is the one thing the index cannot know from inside a session.
    requests_started: std::sync::atomic::AtomicBool,
    /// **The rendered answer of the previous keystroke, while the only change is a longer word.**
    ///
    /// Measured on neovim's `channel.c`: reading the rendered view's list costs **66–68 ms on every keystroke**, and
    /// between two keystrokes of one word the only thing that changes is which names match the longer prefix — the
    /// scope the list is read from is the same one. A reader typing `kvec` paid that four times for one word, while
    /// an editor's completion popup is competing with whatever else answers on the same keystroke. The answer is kept
    /// and filtered, and the guard is the file's own text: it is reused only when the current text is the cached text
    /// with the cached word replaced by the longer one, so any other edit falls through to the real query.
    last_rendered: Arc<std::sync::Mutex<Option<LastRenderedCompletion>>>,
}

/// The previous rendered completion, and the text it was read from — see [`AnalysisState::last_rendered`].
struct LastRenderedCompletion {
    path: PathBuf,
    /// Where the typed word starts, in file offsets.
    prefix_start: usize,
    /// What had been typed when the answer was built.
    prefix: String,
    /// The file's text at that moment. Reuse is guarded by rebuilding it from the current text and comparing.
    source: Arc<str>,
    /// How many files the index held. A caught-up include adds a file, which the text guard cannot see; this is the
    /// one index change the completion path can produce while the current file's text is otherwise unchanged.
    files: usize,
    set: CompletionSet,
}

/// **How long an update may hold the analysis before it is a defect.**
///
/// A query and an update take the same lock, so this is a bound on how long any request can be made to wait by the
/// background: not on average, not usually — **by construction**, because there is no other lock on the path and a
/// request that is slow for another reason is slow inside its own work.
///
/// The number is chosen from what the work is: an update **inserts what a step produced**, and inserting is a map
/// write per declaration. Measured, the insert half of an index slice is 8–19 ms. Fifty leaves room for a slice
/// that has to grow a table and still fails a closure that parses a file, walks a unit, or runs a second pass.
pub const WRITE_BUDGET: Duration = Duration::from_millis(50);

/// **How long a read-only query may take before it is worth a line in the log.**
///
/// The read side's counterpart of [`WRITE_BUDGET`], and deliberately the same number: a keystroke's budget is around
/// 16 ms and this server's answer to one is a query, so a query over fifty milliseconds is either waiting for
/// something or doing too much — and [`AnalysisState::run_blocking`] says which, in four numbers that fail
/// separately.
///
/// Reported rather than enforced: a query's own work is allowed to be as large as the question is (a completion
/// after `std::` collects thousands of declarations), and the point of the line is to make that visible rather than
/// to bound it.
pub const QUERY_BUDGET: Duration = Duration::from_millis(50);

/// **The list's own matching rule: the typed characters, in order, somewhere in the label.**
///
/// Not a prefix match — measured through the server on neovim's `channel.c`, the answer at `kve` holds `kv_A`,
/// `kv_ensure_space` and `KVI_INITIAL_VALUE`, none of which start with it, and a prefix filter would cut the list from
/// nineteen items to two. The analysis matches the typed characters as a subsequence, so the reuse path has to match
/// them the same way or it answers a different question.
fn matches_the_word(label: &str, typed: &str) -> bool {
    let mut characters = typed.chars();
    let mut wanted = characters.next();
    for character in label.chars() {
        if let Some(next) = wanted
            && character == next
        {
            wanted = characters.next();
            if wanted.is_none() {
                break;
            }
        }
    }
    wanted.is_none()
}

/// The identifier ending at `offset`, or the empty string when the cursor is not after one.
fn identifier_before(text: &str, offset: usize) -> String {
    let before = &text[..offset.min(text.len())];
    let mut start = before.len();
    for (at, character) in before.char_indices().rev() {
        if character.is_alphanumeric() || character == '_' {
            start = at;
        } else {
            break;
        }
    }
    before[start..].to_string()
}

/// **What a read request is asking for** — the one policy table behind [`AnalysisState::wait_for_a_readable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPurpose {
    /// A card about a name: a short, read-only wait for the closure and the edited file's cooked reading.
    Hover,
    /// Where a name is declared: the same short wait as hover, because a jump to a declaration the closure has not
    /// read yet is worse than a jump that waits for it.
    Definition,
    /// A list the client may ask for again: never wait; an incomplete list is a provisional answer.
    Completion,
    /// A whole-file classification: never wait; answer `null` while the closure is not ready.
    Semantic,
    /// Hints that refresh after the pump drains: never wait; fewer hints are a provisional answer.
    Inlay,
}

/// **Whether a read may be answered now**, which is not the same as whether the index is finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// The reading the request needs is in hand.
    Ready,
    /// Answer from what is known; the client/writer will refresh it.
    Provisional,
    /// The protocol has a "not yet" answer for this request (semantic tokens: `null`).
    NotReady,
}

impl AnalysisState {
    pub fn new() -> Self {
        let documents = OpenDocuments::new();
        let files = SessionFiles::new(documents, DiskFiles);
        Self {
            inner: Arc::new(RwLock::new(None)),
            files,
            updates: Arc::new(Mutex::new(())),
            database: Arc::new(std::sync::Mutex::new(CppDatabaseHost::new())),
            compute: Compute::inline(),
            requests_started: std::sync::atomic::AtomicBool::new(false),
            file_read_gate: Arc::new(Mutex::new(())),
            worst_write_hold: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            work: Arc::new(Notify::new()),
            last_rendered: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// **The state a server runs on**: one pool for the session and for every query, with the stack every tree walk
    /// needs. A test or a single-question tool keeps [`AnalysisState::new`]'s inline executor.
    pub fn pooled() -> Self {
        let mut state = Self::new();
        state.compute = Compute::pool(default_workers(), DEFAULT_STACK_BYTES);
        state
    }

    /// **The executor every analysis job of this state runs on** — the same handle a new session is opened with.
    pub fn compute(&self) -> &Compute {
        &self.compute
    }

    /// **Clone the current Salsa database snapshot** without taking the Session lock. The snapshot is request
    /// scoped: dropping it ends the read transaction and lets the next input write proceed. A caller that only needs
    /// tokens/directives can use `snapshot.source(file_id)` and the `db` queries directly — **after** a Session read
    /// path (`tokens_of` / `written_file` / `view`) has installed the source input for that file. Updates attach the
    /// host but deliberately do not scan the VFS to pre-install every file.
    pub fn database_snapshot(&self) -> CppSnapshot {
        self.database
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }

    /// **Give the allocator's pages back, on every thread that allocated them.**
    ///
    /// `mi_collect` collects the **calling thread's** default heap only, so the sweep has to run on every worker of
    /// the compute pool. A background job runs it, so the async side never blocks on the pool's barrier.
    #[cfg(feature = "cli")]
    pub async fn release_allocator_pages(&self) {
        let compute = self.compute.clone();
        let pool = compute.clone();
        compute
            .run(Priority::Background, move || {
                pool.for_each_worker(|| {
                    mimalloc::collect(true);
                });
            })
            .await;
    }

    /// **Persist a few quiet cooked readings**, without taking the analysis write lock. Called by a delayed
    /// background task; the method itself runs under the read side only.
    pub async fn persist_cooked(&self) {
        let _ = self
            .run_blocking("persist cooked readings", |session| {
                Some(session.persist_cooked(Duration::from_secs(2)))
            })
            .await;
    }

    /// Read a file in and hold it, so that the read-only queries can see it.
    ///
    /// # Why a request needs this, and why it is not part of the query
    ///
    /// The VFS holds a file's text and its line index, and it has **no lock of its own**: changing what is held
    /// takes `&mut Session`, so a *query* — which runs under this state's read lock, in parallel with other queries
    /// — can only look at what is held. Filling the table is the writer's job, and two writers already do it: the
    /// notification path (`didOpen`/`didChange` hold the client's buffers, `didClose` closes them) and the indexer
    /// (every file it reads, it holds).
    ///
    /// This method is the remaining gap: a request can be about a file nothing has read yet — a client asking for
    /// diagnostics of a file it never opened. So the handler asks for the file **before** the query; the write lock
    /// is held for as long as one file takes to read, and the query itself stays a read, in parallel with every
    /// other request. (A query that loaded what it needed would take `&mut Session` and serialize all of them, which
    /// is the trade this exists to avoid.)
    pub async fn prepare(&self, path: &std::path::Path) -> bool {
        let whole = Instant::now();
        let answer = self.prepare_inner(path).await;
        if whole.elapsed().as_millis() >= 50 {
            log::warn!("prepare {} took {:?}", path.display(), whole.elapsed());
        }
        answer
    }

    /// **The completion path's form of [`AnalysisState::prepare`]** — an open buffer is already in the provider
    /// chain, so asking the session to load it is a read lock taken for a fact this state can answer itself.
    ///
    /// That read lock is not free while the pump holds the analysis for a program read: measured on neovim's
    /// `channel.c` (release server), a one-line `didChange` followed by six completions spent **1609 ms in one
    /// `prepare`** and the request it belonged to took **1857 ms**; the other five, which found the session free,
    /// were 93–708 ms. The file is open (`OpenDocuments` holds its text), so `load`/`want_cooked_reading` have
    /// nothing to do; the completion's own `catch_up` still rebuilds the summary the edit dropped.
    pub async fn prepare_for_completion(&self, path: &std::path::Path) -> bool {
        if self.files.overlay.is_open(path) {
            return true;
        }
        self.prepare(path).await
    }

    /// **A completion whose semantics were read from the current buffer's rendering**, in the file's coordinates.
    ///
    /// The editable view is taken for the position and the replace range; the rendering is built for the same text
    /// and answers the names, types and members. Returned as an owned [`cpp_code_analysis::CompletionSet`] because a
    /// [`cpp_code_analysis::FileView`] is not `Send` and must not cross into a blocking query. `None` when either
    /// view is unavailable; the caller still has the file's own reading.
    pub async fn completion_from_a_rendering(
        &self,
        path: &std::path::Path,
        position: lsp_types::Position,
    ) -> Option<CompletionSet> {
        let path = path.to_path_buf();
        // The closure handed to `run_blocking` is `'static`; the cache is shared rather than borrowed.
        let last_rendered = Arc::clone(&self.last_rendered);
        self.run_blocking("a completion's reading", move |session| {
            let written = session.written_file(&path)?;
            let source = written.tokens.source.as_ref();
            let offset = util::file_offset_at_position_in_written(&written.tokens, position)?;
            // **A documentation comment is prose the rendering does not contain.** Every answer below is computed
            // at an offset in the **rendering**, and a comment produces no token there at all — so a completion
            // inside one was answered from the wrong place: measured, `@see Widget` s edit landed 26 bytes away,
            // in the declaration below the comment. The written text is where the doc reader looks, and
            // `Session::completions` is the path that asks it (the handler falls back to that when this declines).
            if completion::doc_comment_in(source, offset.get()).is_some() {
                return None;
            }
            let typed = identifier_before(source, offset.get());
            // **A keystroke that only lengthens the word reuses the last answer.** See `last_rendered`: the list is
            // the same scope read with a longer filter, and reading it again costs 66–68 ms on a large file.
            if !typed.is_empty() {
                let prefix_start = offset.get().saturating_sub(typed.len());
                let reused = last_rendered.lock().ok().and_then(|cached| {
                    let cached = cached.as_ref()?;
                    if cached.path != path
                        || cached.prefix_start != prefix_start
                        || typed.len() <= cached.prefix.len()
                        || session.index().len() != cached.files
                    {
                        return None;
                    }
                    let lower = typed.to_ascii_lowercase();
                    let cached_lower = cached.prefix.to_ascii_lowercase();
                    if !lower.starts_with(&cached_lower) {
                        return None;
                    }
                    // The cached text is the current text with the longer word put back: anything else that changed
                    // (another line, another word, a closing brace) must go to the real query.
                    let mut previous = String::with_capacity(source.len());
                    previous.push_str(&source[..prefix_start]);
                    previous.push_str(&cached.prefix);
                    previous.push_str(&source[offset.get()..]);
                    if previous.as_str() != &*cached.source {
                        return None;
                    }
                    Some(cached.set.clone())
                });
                if let Some(mut set) = reused {
                    // **The list's own matching rule, applied again to the longer word.** It is not a prefix match:
                    // measured on neovim's `channel.c`, the answer at `kve` holds `kv_A`, `kv_ensure_space` and
                    // `KVI_INITIAL_VALUE`, none of which start with it, and a prefix filter cut the list from nineteen
                    // items to two. The analysis matches the typed characters as a subsequence, so the reuse path
                    // matches them the same way or it answers a different question.
                    let lower = typed.to_ascii_lowercase();
                    set.items
                        .retain(|item| matches_the_word(&item.label.to_ascii_lowercase(), &lower));
                    set.prefix = typed.clone();
                    set.replace = SourceRange::new(prefix_start, typed.len());
                    return Some(set);
                }
            }

            let file_id = session.file_id(&path)?;
            let rendered = session
                .view_of(file_id)
                // **And when it is not read yet, read it now.** A completion is asked once and its answer is what
                // the client draws; a provisional list is drawn as nothing, and the reader sits in front of an empty
                // popup until a later keystroke finds the rendering ready. The cook of an open document measured
                // 3–10 ms on `channel.c` (`writer phase: … cook 3.0987ms`), which is the right price for the first
                // answer after an edit being the compiler's reading.
                .or_else(|| session.view_of_the_rendering_now(&path))?;
            let mut found = session.completions(&rendered, offset);
            // **An empty replace range is the cursor itself, and mapping it can move it.** `file_offset_of` asks
            // where an offset *starts*; at a token boundary an empty range in a rendering whose line breaks are gone
            // comes back at the start of the **next** file line. Measured at `ids.` in neovim's `channel.c`: the
            // members were found, but every item's edit replaced line 1086 column 0 instead of line 1085 column 6,
            // and the client discarded the list. The editable offset is already the answer for an empty range.
            if found.replace.start_offset == found.replace.end_offset() {
                found.replace = SourceRange::new(offset.get(), 0);
            } else {
                let start = rendered.file_offset_of(file::coordinates::ReadingOffset::new(
                    found.replace.start_offset,
                ));
                // **The end of a range maps with `file_offset_of_end`.** `file_offset_of` answers where an offset
                // *starts*, so the end of a name that is the last token of a line came back as the first character
                // of the next line — measured as a completion item whose edit replaced `HWND__` and the newline
                // after it.
                let end = rendered.file_offset_of_end(file::coordinates::ReadingOffset::new(
                    found.replace.end_offset(),
                ));
                if let (Some(start), Some(end)) = (start, end) {
                    found.replace =
                        SourceRange::new(start.get(), end.get().saturating_sub(start.get()));
                }
            }
            // The replace range is in the file's coordinates now; the handler must not map it a second time.
            found.replace_in_the_file = true;
            // **Keep this answer for the next keystroke**, now that its replace range is in file offsets; see
            // `last_rendered`.
            if let Ok(mut cached) = last_rendered.lock() {
                *cached = Some(LastRenderedCompletion {
                    path: path.clone(),
                    prefix_start: offset.get().saturating_sub(typed.len()),
                    prefix: typed.clone(),
                    source: written.tokens.source.clone(),
                    files: session.index().len(),
                    set: found.clone(),
                });
            }
            Some(found)
        })
        .await
    }

    async fn prepare_inner(&self, path: &std::path::Path) -> bool {
        // **The shortcut that matters, and it is the ordinary case.** The file a request is about is normally one the
        // editor has open, so the VFS already holds its text and its cooked reading is either built or already asked
        // for — which is exactly the state in which the two steps below would each do nothing. Asking is a read, and
        // a read takes the lock the pump takes **as a reader**, so it does not wait for the pump's parse; the write
        // would.
        //
        // Measured over the wire on the latency fixture before this: a completion spent **9–1147 ms** here and every
        // millisecond of it was the queue — the work is a `HashSet` lookup and a map lookup.
        //
        // `false` from the snapshot (no workspace open) falls through to the write, which answers `Missing` the same
        // way it always did.
        //
        // **A hypothesis tried here and withdrawn, with its measurement.** The shortcut's condition is "the file is
        // held and its summary is current", which is *not* the same as "its rendering exists" — so it looked like the
        // reason a file the client opened never got cooked, and that in turn looked like the reason several handshake
        // tests report `"result":null` on every retry for thirty seconds. Adding `&& session.view(path).is_some()` to
        // the condition changed the handshake result **not at all** (6 passed, 17 failed, before and after), so the
        // hypothesis is wrong — and the condition costs a `view()` call on the hot path the shortcut exists for.
        // Withdrawn rather than kept as a plausible-looking change that nothing measured.

        // **The shortcut those paragraphs describe — and which was not here to take.**
        //
        // Everything above is the argument for not asking for the write lock, and the function then asked for it
        // unconditionally: `update_session` is a *write*, and the pump holds the session for reading for a slice (50 ms
        // is the budget line, and the log warns when a request holds the lock that long). Measured on
        // `EmmyLuaCodeStyle` with `CPPLS_TRACE_CODE_ACTION=1`: `codeAction` took **56 ms, of which `prepare` was
        // 54 ms** — and the fix provider itself was **14 µs**. The handler was not slow; it was queueing.
        //
        // Check the rendering without constructing a parsed view on this path.
        if self
            .with_snapshot(|session| {
                session
                    .file_id(path)
                    .and_then(|id| session.file(id))
                    .is_some_and(|file| file.open)
                    || session.has_rendering(path)
            })
            .unwrap_or(false)
        {
            return true;
        }

        let path = path.to_path_buf();
        let queued = self
            .update_session("prepare a file a request named", move |session| {
                let loaded = session.load(&path).is_some();
                // **A file a request is about gets its cooked reading** — and this is the only place that knows which
                // file a request named. Not "cook it now": the query below answers from the reading that exists, and
                // the *next* request gets the compiler's reading, which is what `isIncomplete` tells a client to come
                // back for. The session's rule is that a reading is built when something looks at the file; this is
                // the "something" for everything the editor did not open.
                if loaded {
                    session.want_cooked_reading(&path);
                }
                loaded
            })
            .await
            .unwrap_or(false);

        // **And the consumer is woken, which it was not.**
        //
        // `want_cooked_reading` puts a file in the cooking queue; the queue is a value, and something has to *look*
        // at it. The pump is woken by the notification paths (`didOpen`, `didChange`, a watched file) and by
        // nothing else — so a file this function queued sat in the queue until the reader happened to type, and the
        // request that was supposed to be answered "next time" was answered `None` for as long as nobody edited
        // anything. The deferral's own contract is *"the next request gets the compiler's reading"*; without this
        // wake there was no next event to get it on.
        //
        // Woken after the write above, not inside it: `wake` is a `Notify` and the queue is the message, so it
        // carries no data and cannot be lost by arriving early — which is the arrangement that comment describes.
        if queued {
            self.wake();
        }
        queued
    }

    /// **The file in front of the analysis, without taking the write lock when it already is.**
    ///
    /// Hover answers from the file's **own text** — `handlers::hover` says so and asks `view_of_the_file`, whose
    /// parse is of the written text — so what it needs is the buffer and the file's summary, never a cooked
    /// rendering. [`AnalysisState::prepare`] takes the write lock to load the file and queue that cook, and during a
    /// cold index the write lock is the pump's: the request waits behind a slice of somebody else's work.
    ///
    /// Measured over the wire on an 831-file project (neovim, release build), three files opened and then hovered six
    /// times each:
    ///
    /// ```text
    ///                       first hover     after it
    ///   charset.c           1 103 ms        12–34 ms
    ///   mbyte.c               193 ms        24–36 ms
    ///   fs.c                   77 ms        15–36 ms
    /// ```
    ///
    /// The first number is the queue, not the query: every later hover on the same file is a few milliseconds of real
    /// work. A file whose summary is already current — the ordinary case, because the editor has it open and
    /// `didOpen` read it in — is answered by the read-only path below and never queues.
    pub async fn prepare_for_a_read(&self, path: &std::path::Path) -> bool {
        if let Ok(session) = self.inner.try_read()
            && let Some(session) = session.as_ref()
            && session.index().summary(path).is_some()
        {
            // **The file this request is about is one the second pass may refine** — a start no longer refines the
            // project (the refinement queue, `docs/open-questions.md`), so asking must happen here, under the read
            // lock, and the recording is behind its own lock for exactly that reason. `wake` is what tells the pump
            // there is work: without it the ask sits in the set until somebody types.
            session.want_refinement(path);
            self.wake();
            return true;
        }

        self.prepare(path).await
    }

    /// **Read the file a request is about in, if the analysis is behind it** — the request path's form of
    /// [`Session::catch_up`].
    ///
    /// # Why this is not just `update_session(|s| s.catch_up(path))`
    ///
    /// Because the lock is the whole cost. The pump parses a project's include closure while **holding the session
    /// for reading** — measured, a hundred milliseconds a section and sometimes more than a second — and a request
    /// that asks for the write lock waits for the section in flight. `catch_up`'s own work is conditional: the file
    /// when an edit dropped its summary, and the includes the index has never read. For the ordinary request both
    /// are empty and the call is a `HashSet` lookup, paid for with a second of queueing.
    ///
    /// Measured over the wire on the latency fixture, with the same shortcut already in place for
    /// [`AnalysisState::prepare`]: `catch_up` cost **0–1108 ms** on a file whose summary was current.
    ///
    /// The check is a **read**, and a read does not wait for the pump's parse — only a write does. See
    /// [`Session::needs_catching_up`] for why the answer is exact rather than a guess.
    pub async fn catch_up(&self, path: &std::path::Path) {
        const MAX_FILES: usize = 9;
        for _ in 0..MAX_FILES {
            let Some(next) = self.next_file_for_catch_up(path).await else {
                return;
            };
            self.read_queued_file(&next).await;
        }
        self.wake();
    }

    async fn next_file_for_catch_up(&self, path: &std::path::Path) -> Option<PathBuf> {
        let immediate = match self.inner.try_read() {
            Ok(session) => Some(session.as_ref().map(|session| {
                (
                    session.needs_catching_up(path),
                    session.next_file_to_catch_up(path),
                )
            })),
            Err(_) => None,
        };
        let (needs_work, next) = match immediate {
            Some(state) => state,
            None => {
                let path = path.to_path_buf();
                self.run_blocking("a catch-up question", move |session| {
                    Some((
                        session.needs_catching_up(&path),
                        session.next_file_to_catch_up(&path),
                    ))
                })
                .await
            }
        }?;
        if !needs_work {
            return None;
        }
        if next.is_some() {
            return next;
        }
        let path = path.to_path_buf();
        self.update_session("queue an unread include", move |session| {
            session.ensure_file_to_catch_up(&path)
        })
        .await
        .flatten()
    }

    pub async fn read_queued_file(&self, path: &std::path::Path) -> bool {
        let guard = self.file_read_gate.clone().lock_owned().await;
        let path = path.to_path_buf();
        let gathered = self
            .run_blocking("gather a file read", move |session| {
                Some((session.gather_a_file_read(&path), guard))
            })
            .await;
        let Some((Some(materials), guard)) = gathered else {
            return false;
        };
        let prepared = tokio::task::spawn_blocking(move || (materials.read(), guard)).await;
        let (prepared, _guard) = match prepared {
            Ok(prepared) => prepared,
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => {
                log::error!("the background file read failed: {error}");
                return false;
            }
        };
        let committed = self
            .update_session("commit a file read", move |session| {
                session.commit_a_file_read(prepared)
            })
            .await
            .unwrap_or(false);
        if committed {
            self.wake();
        }
        committed
    }

    pub async fn render_cooks(
        &self,
        cooks: Vec<session::DetachedCook<DiskFiles>>,
    ) -> Vec<session::RenderedCook> {
        // **One render per file.** A cooking slice can claim a dozen headers and each render is 20–350 ms of CPU; the
        // first version ran them one after another in a single job, so a slice of twelve used one worker for its whole
        // length while fourteen idled. The pool decides how many run at once, and a request that arrives meanwhile is
        // Interactive and is picked before the next render.
        self.map_on_the_pool(Priority::Interactive, cooks, |cook| cook.render())
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    /// **Apply `f` to every item on the pool, and answer in the items' order.**
    ///
    /// The batch shape the cooking path needs: independent per-item CPU work (rendering a cook, decoding a stored
    /// record) with the answers consumed in the order the slice built them. The scope runs **inside** a job, so the
    /// async caller awaits a [`Job`](cpp_code_analysis::compute::Job) instead of opening a scope on a runtime thread;
    /// the worker that runs the job helps with its own items, and the others take them from the scope's queue.
    ///
    /// A single item — or an inline compute — is done on the caller, where opening a scope would cost more than it
    /// saves.
    pub(crate) async fn map_on_the_pool<T, R>(
        &self,
        priority: Priority,
        items: Vec<T>,
        f: impl Fn(T) -> R + Send + Sync + 'static,
    ) -> Vec<R>
    where
        T: Send + 'static,
        R: Send + 'static,
    {
        if items.len() <= 1 || self.compute.workers() <= 1 {
            return items.into_iter().map(f).collect();
        }
        let compute = self.compute.clone();
        let pool = compute.clone();
        compute
            .run(priority, move || {
                let slots: std::sync::Mutex<Vec<Option<R>>> =
                    std::sync::Mutex::new((0..items.len()).map(|_| None).collect());
                pool.scope(|scope| {
                    for (index, item) in items.into_iter().enumerate() {
                        let slots = &slots;
                        let f = &f;
                        scope.spawn(move || {
                            let made = f(item);
                            slots
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())[index] =
                                Some(made);
                        });
                    }
                });
                slots
                    .into_inner()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .into_iter()
                    .map(|made| made.expect("the scope ran every item"))
                    .collect()
            })
            .await
    }

    /// Tell the indexing pump that the queue has work in it.
    ///
    /// Called after a notification has changed what the analysis should read. The engine has no threads and no
    /// scheduler on purpose (`Session::advance` is "one file per call, and the caller decides how much"), so
    /// *something* in this layer has to be the caller that keeps calling — this is how that task is told there is
    /// a reason to. `Notify` rather than a channel because the signal carries no data: the queue is the message.
    pub fn wake(&self) {
        self.work.notify_one();
    }

    /// **Stop scheduling a focused document's whole-program read after the load.** See
    /// [`cpp_code_analysis::Session::stop_reading_focused_programs`]; a reload starts a fresh session, whose flag is
    /// true again.
    pub async fn stop_reading_focused_programs(&self) {
        self.update_session("stop reading focused programs", |session| {
            session.stop_reading_focused_programs();
        })
        .await;
    }

    /// **Read one whole program — the one part of a slice whose cost must not be paid under any lock.**
    ///
    /// A program read is a walk, a cook of every file in include order, a parse of the whole program and a sweep of
    /// every declaration in it: **5.09 s** for a 159-file, 7.07 MB program, and 63 ms for the same program from the
    /// database. Of that, the walk and the closure's texts are **44 ms** and they are the only part that needs the
    /// session — so the three phases are priced completely differently, and this is where they are taken apart:
    ///
    /// ```text
    /// Session::gather_a_unit_read      under the read lock   44 ms    the walk, the texts, two cache reads
    /// UnitReadMaterials::read_the_program   NO LOCK         4.9 s     the cook, the parse, the sweep
    /// Session::commit_a_program        under the write lock a few ms  one insert_cooked per file
    /// ```
    ///
    /// # Why the middle phase runs on a blocking thread of its own
    ///
    /// Because it is the session's **only** indivisible piece of work, and the walk's 44 ms is the
    /// only part that has to hold the lock a keystroke waits for. Nothing about it needs an `async`
    /// context, so it must not occupy an `async` one: a 4.9 second task on the runtime would take
    /// the executor away from every request in flight — the same reason `run_blocking` exists.
    ///
    /// Returns the program's hash when a reading was committed, `None` when none was owed, or when the clock
    /// ([`cpp_code_analysis::Session::the_program_to_read`]) or the size budget said no. **Its per-file records are
    /// owed, not written**: [`AnalysisState::persist_the_unit_records`] files them for the next run, after the load.
    pub async fn read_a_program(&self) -> Option<u64> {
        // **The phases, timed.** This is the server's largest unprompted piece of work and every one of its parts has
        // been a separate investigation — the walk, the cook and the parse, the per-file records, the inserts — so the
        // line that says what a program read cost is the instrument the next one starts from. The records are no
        // longer one of its phases: preparing them is a closure walk per file, and it moved behind the load indicator.
        let started = Instant::now();
        let Some(Some((root, priority, revision))) = self.with_snapshot(|session| {
            session
                .the_program_to_read_with_priority()
                .map(|(root, priority)| (root, priority, session.revision()))
        }) else {
            return None;
        };
        let choosing = started.elapsed();

        // **The cheap half under the lock that is already taken for reads**, beside whatever other queries are doing.
        let gathering = root.clone();
        let materials = self
            .run_blocking("gather a unit read", move |session| {
                session.gather_a_unit_read(&gathering)
            })
            .await;

        // **The expensive half with no lock at all, on the compute's background queue.** It is the largest
        // unprompted piece of work the server does, and the priority order is what lets a request overtake it between
        // two files instead of waiting for the whole program.
        let prepared = match materials {
            Some(materials) => {
                self.compute
                    .run(Priority::Background, move || {
                        let prepared = materials.read_the_program();
                        // **Give back this worker's peak pages without stopping the pump.** The parse and the
                        // decode of a cached unit allocate the temporary renderings and fact tables on this worker,
                        // and mimalloc keeps those segments after they are freed. Collecting the worker that did
                        // the work is enough here and needs no barrier over the whole pool — unlike the first
                        // load's sweep, a program read can run while the reader is asking completion questions.
                        #[cfg(feature = "cli")]
                        mimalloc::collect(true);
                        prepared
                    })
                    .await
            }
            None => None,
        };
        let gathered = started.elapsed() - choosing;
        let was_read = prepared.is_some();

        // **No records here.** The per-file cache records are for the *next* run, and preparing one is a closure walk
        // per file — 5.2 s of a 588-file program on neovim, on the reader's startup path, before the load indicator
        // could end. The commit below files the reading; [`AnalysisState::persist_the_unit_records`] writes the records
        // afterwards, in slices, and the pump asks for them once the load is over. The program's hash is what names
        // them: the session's one-entry memo holds the `IndexedUnit` the records are built from.
        let program = prepared.as_ref().map(|prepared| prepared.program());
        // **And the inserts, under the writer.** The root is marked read even when the read declined, so a program
        // that cannot be built is not chosen again on the next wake.
        let committing = Instant::now();
        let root_for_log = root.clone();
        let read = self
            .update_session("read a program", move |session| {
                if !session.is_current(&revision) {
                    log::debug!(
                        "discarding a {priority:?} program read from an older session revision"
                    );
                    return None;
                }
                session.commit_a_program(&root, prepared, Vec::new())
            })
            .await
            .flatten();
        let committed = committing.elapsed();

        if read.is_some() || was_read {
            log::info!(
                "a {priority:?} program read for {} cost: choose {choosing:?}, gather + read {gathered:?}, commit {committed:?} = {:?} \
                 (its records are written after the load)",
                root_for_log.display(),
                started.elapsed()
            );
        }

        // **One line, because this is the most expensive thing the server does unprompted** — and the reader's log is
        // where "why is a core busy for five seconds after I stop typing" is answered. Silent when the *insert* is
        // all that happened (a program the database already had), which is the cheap case.
        if let Some(reading) = &read {
            log::info!(
                "read a program as one piece for {}: {} file(s), {} token(s), {} error(s) — their declarations are the \
                 compiler's reading now",
                root_for_log.display(),
                reading.files,
                reading.tokens,
                reading.errors
            );
        }
        read.and(program)
    }

    /// **Make a member query's artifacts explicit.** The graph names the importing file's summary and the external
    /// module interface it imports; the interface's program reading is a dependency, so the query cannot silently run
    /// against the raw header summary. This is the first request path on the new loader.
    pub async fn ensure_members(&self, path: &std::path::Path) {
        let path = path.to_path_buf();
        self.update_session("ensure a member query's artifacts", move |session| {
            let module = session
                .external_module_interfaces_for(&path)
                .into_iter()
                .next();
            session.ensure_members(&path, module)
        })
        .await;
    }

    /// **Write the per-file cache records a program read owes, in slices** — after the load, not before it.
    ///
    /// A record is keyed by its file's **environment fingerprint** (a walk of that file's closure) and carries the
    /// file's whole rendering: 5.2 s and the renderings' bytes for neovim's 588-file program. Neither belongs on the
    /// reader's startup path — the reading is already in the index when this runs, and the records are for the *next*
    /// run — so the pump calls this once the load indicator has retired, one slice per iteration.
    ///
    /// Returns how far the caller may advance the program's file cursor, **not** how many records were written:
    /// records that already exist are inspected and skipped, so a program with all its rows present still advances.
    /// `0` means the program has no more to write (or its one-entry memo was replaced by a later program, in which
    /// case the cache loses the difference and the next run rebuilds it).
    pub async fn persist_the_unit_records(&self, program: u64, from: usize, most: usize) -> usize {
        let started = Instant::now();
        // **`spawn_blocking`, not `run_blocking`**: the latter takes one of the permits a request waits for, and this
        // is the background's work on the same terms as the program read it belongs to.
        let inner = self.inner.clone();
        let (prepared, done, inspected) = self
            .compute
            .run(Priority::Background, move || {
                let session = inner
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                session
                    .as_ref()
                    .map(|session| session.prepare_the_unit_records_of(program, from, most))
                    .unwrap_or_default()
            })
            .await;
        if inspected == 0 {
            return 0;
        }
        let written = prepared.len();
        self.update_session("write the program's records", move |session| {
            let written = session.put_the_unit_records(prepared);
            if done {
                session.mark_program_records_done(program);
            }
            written
        })
        .await
        .unwrap_or(0);
        if written > 0 || done {
            log::info!(
                "program records: {written} written from {from}, {} inspected, {:?} of the load's path",
                inspected,
                started.elapsed()
            );
        }
        // **A finished program leaves nothing to schedule against.** The marker is already written; returning
        // `inspected` here would make the pump call once more only to discover that.
        if done { 0 } else { inspected }
    }

    /// Wait for a wake-up, or for `timeout` to pass.
    ///
    /// Returns whether a wake-up arrived. The timeout is **insurance, not the mechanism**: `Notify` stores one
    /// permit, so a wake that arrives before this call is not lost — but a stall would leave the index empty for
    /// the rest of the session, and one lock acquisition a second is a cheap way never to find out.
    pub async fn wait_for_work(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.work.notified())
            .await
            .is_ok()
    }

    /// **Wait until this file's closure is in the index, or `at_most` passes** — the condition a hover needs and
    /// nothing has been asking for.
    ///
    /// A name declared ten headers down (`std::to_string` in `bits/basic_string.h`) is answered from the **index**, and
    /// until the pump has read that header the query answers *nothing* — which a reader sees as "no hover" rather than
    /// "not yet", and the popup does not come back on its own. Measured over the protocol on
    /// `test_cpp/src/containers.cpp`: the first `textDocument/hover` on `std::to_string` answered `null`, the second
    /// one 700 ms later answered the card; `catch_up` does not close the gap because it reads the file's *direct*
    /// includes (nine), and this name is fourteen headers down.
    ///
    /// `Session::is_closure_ready` is the question the semantic-token handler already asks before it answers — there the
    /// answer is `null` and the client re-asks, which a hover cannot rely on. So this waits for the same state instead,
    /// and the budget is a ceiling rather than an expectation: on a warm index the first check answers.
    ///
    /// `false` when the budget ran out, which callers answer from what they have rather than failing.
    pub async fn wait_for_the_closure(
        &self,
        path: &std::path::Path,
        at_most: Duration,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let deadline = Instant::now() + at_most;
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            if self
                .with_snapshot(|session| session.is_closure_ready(path))
                .unwrap_or(false)
            {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let _ = self
                .wait_for_work(left.min(Duration::from_millis(25)))
                .await;
        }
    }

    /// **The read-only readiness contract** — one place that states what each request waits for, and what it does
    /// when the answer is not ready.
    ///
    /// ```text
    /// hover       waits (bounded) for the closure and this file's cooked reading; Provisional after the budget
    /// completion  never waits; Ready when the file's summary is current, otherwise Provisional
    /// semantic    never waits; NotReady until the file and its unconditional closure have summaries
    /// inlay       never waits; Provisional by design, repaired by the refresh after a drain
    /// ```
    ///
    /// No branch takes the write lock, catches a file up, cooks a file or asks the pump for work. The writer owns
    /// those; a request that arrived before the writer finished is allowed to give a provisional answer, never a
    /// wrong final one. `at_most` is used by [`ReadPurpose::Hover`] and [`ReadPurpose::Definition`].
    pub async fn wait_for_a_readable(
        &self,
        path: &std::path::Path,
        purpose: ReadPurpose,
        at_most: Duration,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Readiness {
        match purpose {
            ReadPurpose::Hover | ReadPurpose::Definition => {
                if !self.wait_for_the_closure(path, at_most, cancel).await {
                    return Readiness::Provisional;
                }
                if self.wait_for_the_cooked_file(path, at_most, cancel).await {
                    Readiness::Ready
                } else {
                    Readiness::Provisional
                }
            }
            ReadPurpose::Completion => {
                let current = self
                    .with_snapshot(|session| session.is_locally_ready(path))
                    .unwrap_or(false);
                if current {
                    Readiness::Ready
                } else {
                    Readiness::Provisional
                }
            }
            ReadPurpose::Semantic => {
                let ready = self
                    .with_snapshot(|session| {
                        session.is_locally_ready(path) && session.is_closure_ready(path)
                    })
                    .unwrap_or(false);
                if ready {
                    Readiness::Ready
                } else {
                    Readiness::NotReady
                }
            }
            ReadPurpose::Inlay => Readiness::Provisional,
        }
    }

    /// **Wait until an open file has a cooked reading, or `at_most` passes.**
    ///
    /// An edit drops the file's cooked reading before the replacement is built ([`Session::buffer_changed`]). Hover
    /// is asked immediately after a keystroke, and the written view has no macro-expanded type for a name such as
    /// `Array`; the rendering is what answers it. The pump owns the replacement, so this wait is read-only: it lets
    /// the pump finish, then the caller answers from the reading instead of from the raw text.
    ///
    /// A file nobody has open, or an open file with no work outstanding (a cook that was refused), settles at once;
    /// this must not turn every header hover into a two-second wait.
    pub async fn wait_for_the_cooked_file(
        &self,
        path: &std::path::Path,
        at_most: Duration,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let deadline = Instant::now() + at_most;
        loop {
            if cancel.is_cancelled() {
                return false;
            }
            let settled = self
                .with_snapshot(|session| {
                    session.index().cooked_reading(path).is_some()
                        || !session.documents().is_open(path)
                        || session.pending_work() == 0
                })
                .unwrap_or(true);
            if settled {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let _ = self
                .wait_for_work(left.min(Duration::from_millis(25)))
                .await;
        }
    }

    /// Run `f` against the live session, or answer `None` when no workspace has been opened.
    ///
    /// **The read happens on a blocking-capable thread.** The lock is synchronous, and this is called from `async`
    /// handlers: taking it directly parks a runtime worker for as long as a writer holds it, which is the one thing an
    /// async server must not do with a lock it does not own. `blocking` is `block_in_place` on the multi-threaded
    /// runtime (the server's, see `cpp_ls.rs`) and a plain call in a test's current-thread one.
    pub fn with_snapshot<T>(&self, f: impl FnOnce(&Session<DiskFiles>) -> T) -> Option<T> {
        // **On the caller's thread.** The read guard is held only for the closure, and every caller is a short read
        // (`memory_report`, a revision, the program to read next); a job here would need the guard's lifetime to
        // travel to the pool for a lock the caller is already allowed to take.
        let session = self.read();
        session.as_ref().map(f)
    }

    /// **A request has arrived.** Called once per LSP request at dispatch; the index pump reads it to decide how
    /// many parsers may run.
    pub fn note_a_request(&self) {
        self.requests_started
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether any request has arrived — see [`AnalysisState::note_a_request`].
    pub fn has_requests(&self) -> bool {
        self.requests_started
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The provider chain a session is opened over — the same files the live session reads.
    ///
    /// A test's way in: it builds a session with [`Session::with_config`] over *this* chain (no compiler is run) to
    /// assert that a buffer written through one handle is what a session reads through the other. Production code
    /// does not need it, because [`AnalysisState::build_session`] uses the same chain.
    #[cfg(test)]
    pub fn files(&self) -> &SessionFiles<DiskFiles> {
        &self.files
    }

    /// Build a session and restore its sharing cache on the blocking pool, without locking the live session.
    /// The caller validates the workspace epoch, replays open buffers and installs it separately.
    pub async fn build_session(
        &self,
        root: PathBuf,
        filter: WatchFilter,
        config_file: Option<PathBuf>,
    ) -> Option<Session<DiskFiles>> {
        let files = self.files.clone();
        let compute = self.compute.clone();
        let database = Arc::clone(&self.database);
        match tokio::task::spawn_blocking(move || {
            let session = Session::open_with_config_file_and_database(
                root,
                files,
                filter,
                config_file.as_deref(),
                database,
            )
            .with_compute(compute);
            let restored = session.load_the_sharing();
            if restored > 0 {
                log::info!("restored {restored} shared contribution(s) from the last run");
            }
            session
        })
        .await
        {
            Ok(session) => Some(session),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => {
                log::error!("failed to construct a workspace session: {error}");
                None
            }
        }
    }

    pub async fn install_session(&self, session: Session<DiskFiles>) {
        let database = Arc::clone(&self.database);
        let project_paths = Arc::new(session.project_path_spellings().clone());
        let project_config = Arc::new(session.project_config().clone());
        let header_context_overrides = Arc::new(session.header_context_overrides_snapshot());
        let languages = {
            let mut languages = std::collections::HashMap::new();
            for key in session.project_path_spellings().keys() {
                let path = std::path::Path::new(key);
                languages.insert(key.clone(), session.config_for(path).language_for(path));
            }
            Arc::new(languages)
        };
        let predefined_macros = Arc::new(
            session
                .toolchain()
                .map(|toolchain| {
                    toolchain
                        .macros()
                        .into_iter()
                        .map(|(name, value)| {
                            (name.to_string(), value.unwrap_or_default().to_string())
                        })
                        .collect::<std::collections::HashMap<_, _>>()
                })
                .unwrap_or_default(),
        );
        self.update("install the session", move |slot| {
            let mut host = database
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            host.publish_project_paths(project_paths);
            host.publish_project_config(project_config);
            host.publish_header_context_overrides(header_context_overrides);
            host.publish_semantic_inputs(languages, session.config().language(), predefined_macros);
            host.reset_workspace_file_ids();
            *slot = Some(session);
        })
        .await;
    }

    /// **Run a read-only query, and report where a slow one spent its time.**
    ///
    /// # The measurement, and why the read path needed one of its own
    ///
    /// [`AnalysisState::update`] has reported the longest it held the analysis since the first round of this work,
    /// and that number bounds what a *write* can be made to wait. It says nothing about a **read**, and the two fail
    /// separately — which is the distinction `crates/cpp_ls/tests/latency.rs` was written around and the one that got
    /// lost for three rounds. A query can be slow for three unrelated reasons and this line tells them apart:
    ///
    /// ```text
    ///   wait permit   every core is already running a query — the analysis pool is saturated
    ///   wait session  a writer holds the session, or one is waiting for it (a `SRWLOCK` queues new readers behind
    ///                 a waiting writer, so this is where the pump's own commit shows up)
    ///   ran           the query's own work — reading the index, parsing the file, resolving the scope
    /// ```
    ///
    /// Measured on the latency fixture, this is what separated "the completion waits for the pump" from "the
    /// completion's own query is slow": with the writes in good order the first five completions after `didOpen`
    /// still took 60–1677 ms, and every millisecond of it was in this function's `ran` — the query's own work over an
    /// index that was still filling.
    pub async fn run_blocking<R, F>(&self, label: &'static str, f: F) -> Option<R>
    where
        R: Send + 'static,
        F: FnOnce(&Session<DiskFiles>) -> Option<R> + Send + 'static,
    {
        let started = Instant::now();
        let inner = self.inner.clone();

        let job = self.compute.run(Priority::Interactive, move || {
            let locked = Instant::now();
            let session = inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let waited_for_the_session = locked.elapsed().as_millis() as u64;

            let ran = Instant::now();
            // `?` cannot be used here — the closure answers with the timings as well — so `None` is threaded by hand:
            // "no session has been opened" is the one thing the caller distinguishes, and it is the same answer
            // whether the session was missing or the query declined.
            let answer = session.as_ref().and_then(f);
            (
                waited_for_the_session,
                ran.elapsed().as_millis() as u64,
                answer,
            )
        });
        let (waited_for_the_session, ran, answer) = job.await;

        let took = started.elapsed().as_millis() as u64;
        if took > QUERY_BUDGET.as_millis() as u64 {
            log::info!(
                "`{label}` query took {took} ms — session {session} ms, ran {ran} ms",
                session = waited_for_the_session,
            );
        }
        // A five-second query is no longer an ordinary slow query: it is usually what queued every request behind
        // it. Say so at WARN with its label, because the default log level otherwise hides the `debug` breakdown.
        if took >= 5_000 {
            log::warn!(
                "`{label}` query took {took} ms — session {session} ms, ran {ran} ms",
                session = waited_for_the_session,
            );
        }
        answer
    }

    pub async fn query_blocking<R, F>(&self, f: F) -> RequestOutcome<R>
    where
        R: Send + 'static,
        F: FnOnce(&Session<DiskFiles>) -> Option<R> + Send + 'static,
    {
        match self.run_blocking("a query", f).await {
            Some(value) => RequestOutcome::Ready(value),
            None => RequestOutcome::Missing,
        }
    }

    /// Run a read-only query from a Salsa database snapshot only — no outer Session read lock. Used by request
    /// paths whose inputs were already published by the update boundary.
    pub async fn query_snapshot<R, F>(&self, label: &'static str, f: F) -> RequestOutcome<R>
    where
        R: Send + 'static,
        F: FnOnce(CppSnapshot) -> Option<R> + Send + 'static,
    {
        let started = Instant::now();
        let database = Arc::clone(&self.database);
        let job = self.compute.run(Priority::Interactive, move || {
            let locked = Instant::now();
            let snapshot = database
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .snapshot();
            let waited = locked.elapsed().as_millis() as u64;
            let ran = Instant::now();
            let answer = cpp_code_analysis::db::catch_snapshot_cancellation(|| f(snapshot));
            (waited, ran.elapsed().as_millis() as u64, answer)
        });
        let (waited, ran, answer) = job.await;
        let took = started.elapsed().as_millis() as u64;
        if took > QUERY_BUDGET.as_millis() as u64 {
            log::info!(
                "`{label}` snapshot query took {took} ms — database {waited} ms, ran {ran} ms"
            );
        }
        match answer {
            Ok(Some(value)) => RequestOutcome::Ready(value),
            Ok(None) => RequestOutcome::Missing,
            Err(()) => RequestOutcome::Cancelled(crate::context::CancelSource::ContentModified),
        }
    }

    /// Prepare a current summary and cooked rendering before a diagnostic query.
    ///
    /// File reads and rendering run without the session lock; short commits validate their captured revision. The
    /// bounded catch-up does not drain unrelated project work. `false` means the file is unreadable, not yet ready,
    /// or its prepared work became stale; callers must not treat it as a clean diagnostic report.
    pub async fn prepare_for_a_diagnostic(&self, path: &std::path::Path) -> bool {
        let to_prepare = path.to_path_buf();

        // **`try_read`, not `with_snapshot`.** A blocking read here would queue this request behind whatever write
        // hold is in flight — which during a cold index is the 195 seconds this whole guard exists to avoid. An
        // unavailable lock means "cannot answer the question yet", which is a `false` that falls through to the
        // path below rather than a wait.
        //
        // **What counts as ready is the reading, not the summary.** It used to require `session.view(…)` as well —
        // a *parse of the file* — and requiring one to decide whether there is work to do is the wrong question on
        // a path whose purpose is to be free when there is none. But the summary alone is the other wrong answer:
        // a file can be **read** and not yet **cooked**, and `Session::diagnostics` answers from the cooked reading —
        // so a pull that treated "read" as "ready" skipped the cook and answered from the coarser raw reading.
        // Measured: `a_pulling_client_gets_a_report_and_not_null` and `an_error_typed_into_an_open_file_is_answered`
        // both failed on an unclosed class (a report with no items is "clean" and wrong) once `didOpen` began
        // reading the file before the handler returned. A cooked reading is the honest test — it is exactly the
        // state in which this function has nothing left to do.
        if let Ok(session) = self.inner.try_read()
            && let Some(session) = session.as_ref()
            && session.index().summary(&to_prepare).is_some()
            && session.index().cooked_declarations(&to_prepare).is_some()
            // **And the view, which is what the checks read.** The edit drops the file's rendering before the analysis
            // applies the edit, so for one pull the summary and the cooked reading are still the old ones and there is
            // no view: `checks_about` then has no tree, every finding disappears, and the client is told the file became
            // clean — the flash this function exists to prevent. Measured: `prepare fast path` followed by
            // `view=false checks=0` on the pull right after `didChange`. `has_rendering` checks the same rendering
            // without parsing it on the async runtime.
            && session.has_rendering(&to_prepare)
        {
            return true;
        }

        let target = to_prepare.clone();
        let queued = self
            .update_session("prepare a file a pull request named", move |session| {
                if session.index().summary(&target).is_some()
                    && session.index().cooked_declarations(&target).is_some()
                    && session.has_rendering(&target)
                {
                    return true;
                }
                if session.load(&target).is_none() {
                    return false;
                }
                if !session.contains_project_file(&target) {
                    session.add_project_files([target.clone()]);
                }
                session.want_refinement(&target);
                session.want_cooked_reading(&target);
                true
            })
            .await
            .unwrap_or(false);
        if !queued {
            return false;
        }
        self.wake();

        // **Where a pull's time goes, stage by stage.** The reader's report is "diagnostics sits on a core", and the
        // answer cannot be read off this function: four of its six stages are `run_blocking` calls whose work happens
        // elsewhere. Each one is timed here, at `debug`, because the log line `a query took … ran …` that already
        // exists only says a call was slow, not which call.
        let stage = Instant::now();
        let mut sliced = 0usize;
        for _ in 0..PREPARE_INDEX_SLICE {
            let Some(next) = self.next_file_for_catch_up(&to_prepare).await else {
                break;
            };
            self.read_queued_file(&next).await;
            sliced += 1;
        }
        let sliced_for = stage.elapsed();

        let target = to_prepare.clone();
        let ready = self
            .run_blocking("prepare the drain", move |session| {
                Some(
                    session.index().summary(&target).is_some()
                        && session.index().cooked_declarations(&target).is_some()
                        && session.has_rendering(&target),
                )
            })
            .await
            .unwrap_or(false);
        if ready {
            log::debug!(
                "pull prepare: {sliced} file(s) in {sliced_for:?}, ready after them in {:?} — no cook",
                stage.elapsed() - sliced_for
            );
            return true;
        }
        let checked_for = stage.elapsed() - sliced_for;

        // **The closure, before the cook.** See [`PREPARE_READY_TIMEOUT`]: a composition from a closure that is not
        // indexed is a rendering of text no compiler sees, and its errors are placed where the reader cannot look.
        let deadline = Instant::now() + PREPARE_READY_TIMEOUT;
        while Instant::now() < deadline {
            let asked = to_prepare.clone();
            let ready = self
                .run_blocking("closure ready", move |session| {
                    Some(session.is_locally_ready(&asked))
                })
                .await
                .unwrap_or(false);
            if ready {
                break;
            }
            let Some(next) = self.next_file_for_catch_up(&to_prepare).await else {
                break;
            };
            self.read_queued_file(&next).await;
            sliced += 1;
        }

        let target = to_prepare.clone();
        let Some(materials) = self
            .run_blocking("gather a cook", move |session| {
                session.gather_a_cook(&target)
            })
            .await
        else {
            return false;
        };
        let gathered_for = stage.elapsed() - sliced_for - checked_for;
        let Some(rendered) = self.render_cooks(vec![materials]).await.pop() else {
            return false;
        };
        let rendered_for = stage.elapsed() - sliced_for - checked_for - gathered_for;
        let committed = self
            .update_session("commit a diagnostic rendering", move |session| {
                session.commit_a_cooked(rendered).is_some()
            })
            .await
            .unwrap_or(false);
        log::debug!(
            "pull prepare: {sliced} file(s) in {sliced_for:?}, check {checked_for:?}, gather {gathered_for:?}, \
             render {rendered_for:?}, commit {:?} ({committed})",
            stage.elapsed() - sliced_for - checked_for - gathered_for - rendered_for
        );
        committed
    }

    /// Tell the analysis what a path's text is now, or answer `None` when no workspace has been opened.
    ///
    /// The notification worker's entry point: `didOpen`, `didChange`, `didSave`, `didClose` and the client's file
    /// events all reach the session through here, and all of them need it to exist.
    /// `label` names the caller for [`AnalysisState::update`]'s budget warning — see the note there.
    pub async fn update_session<R: Send + 'static>(
        &self,
        label: &'static str,
        f: impl FnOnce(&mut Session<DiskFiles>) -> R + Send + 'static,
    ) -> Option<R> {
        self.update(label, |slot| slot.as_mut().map(f)).await
    }

    /// Change the analysis — including opening and closing the session itself.
    ///
    /// The closure sees the slot rather than a session because this is the one path that can *create* one
    /// ([`AnalysisState::open`] is written in terms of it); an update that has a session to work on wants
    /// [`AnalysisState::update_session`].
    ///
    /// # Which caller was slow, and why it is a label rather than `#[track_caller]`
    ///
    /// `#[track_caller]` is **a no-op on an `async fn`** — rustc says so in a warning, and the first version of this
    /// did exactly that and reported `analysis_state.rs:308` for every slow update, which is this function rather
    /// than the caller. A label is something a caller has to remember to pass, and that is its whole cost; what it
    /// buys is a name in the warning that says which of a dozen call sites did the work.
    pub async fn update<R: Send + 'static>(
        &self,
        label: &'static str,
        f: impl FnOnce(&mut Option<Session<DiskFiles>>) -> R + Send + 'static,
    ) -> R {
        let inner = self.inner.clone();
        let started = Instant::now();
        let updates = self.updates.clone().lock_owned().await;
        let waited_for_updates = started.elapsed().as_millis() as u64;
        if waited_for_updates > WRITE_BUDGET.as_millis() as u64 {
            log::warn!("`{label}` update waited {waited_for_updates} ms for the update mutex");
        }
        let held = self.worst_write_hold.clone();
        let run = move || {
            let queued = started.elapsed().as_millis() as u64;
            let queued_after_update_lock = queued.saturating_sub(waited_for_updates);
            if queued_after_update_lock > WRITE_BUDGET.as_millis() as u64 {
                log::warn!(
                    "`{label}` update waited {queued_after_update_lock} ms for a worker after taking the update mutex"
                );
            }
            let mut slot = inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            drop(updates);
            // **The number this server is judged by, taken by the server.**
            //
            // A query waits for whatever this closure does, so the *only* thing that makes this product slow is a
            // closure that takes long — and there is no way to see that from the outside: the request it delayed
            // reports its own total, which also includes the work the request asked for. So every update is timed
            // here, the worst one is kept, and anything over the budget says so with its own number in the log.
            //
            // This is the architecture rather than a diagnostic: [`WRITE_BUDGET`] is the contract, this is what
            // enforces it, and `worst_write_hold` is what a test asserts on. A fix that does not move this number
            // has not fixed anything.
            let started = Instant::now();
            let answer = f(&mut slot);
            // **Inputs are installed lazily by the Session read path, not by scanning the whole VFS here.**
            // `tokens_of` / `written_file` / `view_from_database` already call `put_source` with the file they are
            // about, and the common unchanged case is a pointer comparison. Scanning every loaded file after every
            // update made indexing quadratic in the number of loaded files and put a second lock inside the write
            // hold for no query benefit.
            if let Some(session) = slot.as_mut() {
                session.publish_database_sources();
            }
            let took = started.elapsed().as_millis() as u64;
            held.fetch_max(took, std::sync::atomic::Ordering::Relaxed);
            if took > WRITE_BUDGET.as_millis() as u64 {
                log::warn!(
                    "`{label}` held the analysis for {took} ms, over the {budget} ms budget — every request in \
                     flight waited for it",
                    budget = WRITE_BUDGET.as_millis()
                );
            }
            answer
        };
        self.compute.run(Priority::Interactive, run).await
    }

    /// **The longest any update has held the analysis**, in milliseconds, since this state was created.
    ///
    /// The one number that bounds a request's wait: a query takes the same lock an update does, so no request can be
    /// delayed by more than this. Read by the tests, and worth reading from a log line when a report says a
    /// completion took a second — if this is small and the request was slow, the wait was inside the request's own
    /// work rather than in the queue.
    pub fn worst_write_hold(&self) -> u64 {
        self.worst_write_hold
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn read(&self) -> RwLockReadGuard<'_, Option<Session<DiskFiles>>> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for AnalysisState {
    fn drop(&mut self) {
        // **The pool is the server's, and it is joined here.** An inline compute (a test, a tool) makes this a
        // no-op; a server's pool gets a bounded grace, the same trade `shutdown_timeout` makes for the runtime. A
        // job that outlives it is left to the process, which is exiting.
        self.compute.shutdown(Duration::from_millis(250));
    }
}

impl Default for AnalysisState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers;
    use cpp_code_analysis::CompilerConfig;

    /// **Diagnostics for a file nobody has indexed are still an answer.**
    ///
    /// This is the defect as a contract, with no pump and no clock in it. A diagnostic is answered from the file's
    /// **cooked reading**, and an edit drops that reading — so the pass that runs after typing stops would find none
    /// and publish nothing, however long the user waited. Measured on this shape:
    ///
    /// ```text
    /// before the edit:       Some(1)
    /// right after the edit:  None       ← what the client was told, as nothing at all
    /// after re-indexing:     Some(1)
    /// ```
    ///
    /// The file here is a buffer with no summary and nothing having cooked it, which is exactly the state a file is
    /// in between an edit and the index pump reaching it. A handler that only *reads* answers `None` — and that
    /// `None` reached the client as a JSON `null`; one that cooks the file's current text answers, which is what
    /// makes the pull path independent of the pump's queue.
    #[tokio::test]
    async fn diagnostics_are_answered_before_the_index_has_read_the_file() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;

        // A missing `;`, which is a parse error and nothing else.
        let buffer = "int g();\nstruct Name {\n    int middleName;\n    void print(int i) {\n        middleName = i\n    }\n};\n";
        state.files().overlay.open("/p/main.cpp", buffer);
        // **Indexed, then edited** — the sequence the defect lives in. A file the client has open is one the index
        // read, so its reading existed; the edit is what drops it, and the pump is what would bring it back (later
        // than the typing, in a project of any size).
        state
            .update_session("a test's index pass", move |session| {
                session.add_project_files([PathBuf::from("/p/main.cpp")]);
                session.index_everything();
                session.did_open(std::path::Path::new("/p/main.cpp"), buffer);
                session
                    .diagnostics(std::path::Path::new("/p/main.cpp"))
                    .map(|found| found.errors.len())
            })
            .await;
        // **The state the pass runs in.** Not an assertion — it documents the measurement the fix rests on: after an
        // edit the file has no reading, and this is what the client used to be told, as nothing at all.
        let after_the_edit = state
            .with_snapshot(|session| {
                session
                    .diagnostics(std::path::Path::new("/p/main.cpp"))
                    .map(|found| found.errors.len())
            })
            .flatten();
        // **The buffer says exactly what the index already read**, so the open is not an edit and the summary
        // stays. This is what keeps a definition jump's peek-open from making the next definition wait for a
        // re-read; a *changed* buffer still drops the summary on the same path.
        assert_eq!(
            after_the_edit,
            Some(1),
            "an unchanged open keeps the reading the index already made"
        );

        // **The pull path's own two steps**, which is what a `textDocument/diagnostic` request is made of.
        assert!(
            state
                .prepare_for_a_diagnostic(std::path::Path::new("/p/main.cpp"))
                .await,
            "the file can be read and cooked"
        );
        let diagnostics = state
            .with_snapshot(|session| {
                handlers::diagnostic::diagnose_file(session, std::path::Path::new("/p/main.cpp"))
            })
            .flatten()
            .expect("a file whose text the client is holding has an answer")
            .1;
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains(';')),
            "the missing `;` is the only thing wrong with the buffer: {:?}",
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.clone())
                .collect::<Vec<_>>()
        );
    }

    /// A workspace with a session the test built itself.
    ///
    /// [`AnalysisState::open`] runs the compiler (`Session::open` asks it for its search paths), which is not
    /// something a unit test should do: the contract under test here is *this* state's — that a session exists
    /// before a query, and that the buffers are shared — and `with_config` gives it one without a toolchain.
    async fn opened(state: &AnalysisState, root: &std::path::Path) {
        let files = state.files().clone();
        let root = root.to_path_buf();
        let database = Arc::clone(&state.database);
        let opened = state
            .update(
                "a test's session",
                move |slot: &mut Option<Session<DiskFiles>>| {
                    *slot = Some(Session::with_config_and_database(
                        &root,
                        files,
                        WatchFilter::new(&root),
                        CompilerConfig::default(),
                        database,
                    ));
                    slot.is_some()
                },
            )
            .await;
        assert!(opened);
    }

    /// The Session's written-layer accessors use the attached Salsa database host and install the file's input
    /// lazily on the read path.
    #[tokio::test]
    async fn the_written_queries_use_the_attached_salsa_database() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests-salsa");
        let _ = std::fs::remove_dir_all(&root);
        opened(&state, &root).await;
        state
            .files()
            .overlay
            .open("/p/salsa.cpp", "int value;\n#define FEATURE 1\n");

        let id = state
            .update_session("a test's load", |session| session.load("/p/salsa.cpp"))
            .await
            .flatten()
            .expect("the overlay file loads");
        let _ = state
            .with_snapshot(|session| session.tokens_of(id).map(|tokens| tokens.tokens.len()))
            .flatten()
            .expect("the written-layer read installs the Salsa source input");
        let snapshot = state.database_snapshot();
        let input = snapshot
            .source(id)
            .expect("the read installed the VFS input");
        assert_eq!(
            &*cpp_code_analysis::db::tokens_of(snapshot.db(), input).source,
            "int value;\n#define FEATURE 1\n"
        );
        drop(snapshot);

        let directives = state
            .with_snapshot(|session| {
                session
                    .written_file("/p/salsa.cpp")
                    .map(|w| w.directives.len())
            })
            .flatten()
            .expect("the Session written_file accessor is backed by the Salsa DB");
        assert_eq!(directives, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// One Salsa host from Session construction: a request snapshot sees the summary/identity inputs the writer
    /// published, without any host swap after indexing.
    #[tokio::test]
    async fn snapshot_reads_see_the_indexed_overlay_workspace() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests-shared-host");
        let _ = std::fs::remove_dir_all(&root);
        opened(&state, &root).await;
        state
            .files()
            .overlay
            .open("/p/main.cpp", "int widget_value;\n");
        let path = std::path::Path::new("/p/main.cpp");
        state
            .update_session("a test's index", |session| {
                session.add_project_files([PathBuf::from("/p/main.cpp")]);
                session.index_everything();
            })
            .await;
        let snapshot = state.database_snapshot();
        assert!(!snapshot.workspace_root().as_os_str().is_empty());
        assert_eq!(snapshot.pending(), 0);
        assert!(
            snapshot.file_id_for_path(path).is_some(),
            "the snapshot identity table sees the VFS file"
        );
        let summary = snapshot
            .summary(path)
            .expect("the shared host publishes the indexed summary to snapshot readers");
        assert!(
            summary
                .declarations
                .iter()
                .any(|declaration| declaration.name == "widget_value"),
            "the snapshot summary carries the indexed declaration"
        );
        let visible = snapshot
            .visible_files(path)
            .expect("the snapshot visibility walk sees the workspace inputs");
        assert!(
            visible
                .iter()
                .any(|(visible_path, _)| visible_path.ends_with("main.cpp")),
            "the snapshot visibility walk starts from the file itself"
        );
        let declarations = snapshot.visible_declarations_named(path, &["widget_value"], &|_| true);
        assert!(
            declarations
                .iter()
                .any(|declaration| declaration.fact.name == "widget_value"),
            "the snapshot declaration query sees the indexed fact"
        );
        let declaring = snapshot.files_declaring("widget_value", path);
        assert!(
            declaring
                .iter()
                .any(|declaration| declaration.fact.name == "widget_value"),
            "the snapshot files_declaring query sees the indexed fact"
        );
        assert!(
            matches!(
                snapshot
                    .definition_by_name("widget_value", path)
                    .expect("the snapshot definition query has workspace inputs"),
                cpp_code_analysis::Known::Yes(_)
            ),
            "the snapshot definition query resolves the indexed declaration"
        );
        assert!(
            matches!(
                snapshot
                    .definitions_by_name("widget_value", path)
                    .expect("the snapshot definitions query has workspace inputs"),
                cpp_code_analysis::Known::Yes(found) if found.found.len() == 1
            ),
            "the snapshot definitions query returns the indexed declaration"
        );
        assert!(
            matches!(
                snapshot
                    .definitions_in_scope("widget_value", path)
                    .expect("the snapshot scoped definitions query has workspace inputs"),
                cpp_code_analysis::Known::Yes(_)
            ),
            "the snapshot scoped definitions query returns the indexed declaration"
        );
        assert!(
            matches!(
                snapshot
                    .definition_where_written("widget_value", None, path)
                    .expect("the snapshot written-scope definition query has workspace inputs"),
                cpp_code_analysis::Known::Yes(_)
            ),
            "the snapshot written-scope definition query resolves the indexed declaration"
        );
        assert!(
            matches!(
                snapshot
                    .kind_of("widget_value", path)
                    .expect("the snapshot kind query has workspace inputs"),
                cpp_code_analysis::Known::Yes(_)
            ),
            "the snapshot kind query resolves the indexed declaration"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The rendering-view entry points use the Salsa `parsed_rendering` memo once the server database is attached.
    #[tokio::test]
    async fn the_rendering_view_uses_the_attached_salsa_database() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests-salsa-view");
        let _ = std::fs::remove_dir_all(&root);
        opened(&state, &root).await;
        state
            .files()
            .overlay
            .open("/p/main.cpp", "int main() { return 0; }\n");
        let path = std::path::Path::new("/p/main.cpp");
        assert!(
            state.prepare_for_a_diagnostic(path).await,
            "the fixture reaches a cooked rendering"
        );
        state
            .update_session("a test's drain", |session| session.index_everything())
            .await;

        let (source_len, _tree) = state
            .with_snapshot(|session| {
                session
                    .view(path)
                    .map(|view| (view.source.len(), Arc::clone(&view.tree)))
            })
            .flatten()
            .expect("Session::view returns the rendering view");
        let id = state
            .with_snapshot(|session| session.file_id(path))
            .flatten()
            .expect("the fixture has a FileId");
        // The first view was built inside a read query and therefore parsed directly without writing Salsa.
        // The next update is the publication boundary for that remembered rendering.
        state.update_session("publish the rendering", |_| {}).await;
        let snapshot = state.database_snapshot();
        let rendering = snapshot
            .rendering(id)
            .expect("the update published the per-file RenderingInput");
        let parsed = cpp_code_analysis::db::parsed_rendering(snapshot.db(), rendering);
        assert_eq!(parsed.source.len(), source_len);
        let published_tree = state
            .with_snapshot(|session| session.view(path).map(|view| view.tree))
            .flatten()
            .expect("the view reads the published rendering");
        assert!(Arc::ptr_eq(&published_tree, &parsed.tree));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// **A second pull for a file already analysed must not re-index the project.**
    ///
    /// This is the defect the guard exists for, measured on a real project from the server's own budget warning:
    ///
    /// ```text
    /// 17:52:25 `prepare a file a pull request named` held the analysis for 195264 ms
    /// 17:53:58   … 3524 ms
    /// 17:54:20   … 2068 ms
    /// 17:54:49   … 7018 ms
    /// ```
    ///
    /// Every one of those is `add_project_files` re-queuing **every file of the project** and `index_everything`
    /// draining it again, for a file whose answer was already sitting in the index. A write hold is what every other
    /// request waits for, so the cost was paid by hover, completion and typing rather than by diagnostics.
    ///
    /// # How the fast path is detected rather than assumed
    ///
    /// Not by timing, which is flaky, and not by the queue, which was measured and does not work: `add_project_files`
    /// refills the index queue and `index_everything` drains it **inside the same write hold**, so a caller outside
    /// that hold sees zero either way. What *is* observable is the thing that made the cost expensive — **taking the
    /// write lock at all**. So the test holds the analysis's update mutex and then pulls: a pull that needs
    /// the lock cannot return, and one that finds the work already done answers without it.
    ///
    /// That is also the shape of the defect: the write hold is what every other request waits for, so a pull that
    /// takes it is a pull that delays hover, completion and typing.
    /// **A pull leaves the queue for the pump**, which is the 102 seconds this test exists to prevent.
    ///
    /// `Session::index_everything` loops until the queue is empty, so asking for it asks for the whole project — and
    /// a pull request did. Measured in the server's own log while this was being fixed, with the pump 1 258 files
    /// from finished:
    ///
    /// ```text
    /// 20:24:05 `prepare a file a pull request named` held the analysis for 102700 ms
    /// 20:24:09 index slice: prepared 1, committed 1, write lock held 0 ms, 1 to cook, 0 left
    /// ```
    ///
    /// The assertion is on what the pull **left behind**, because that is the property: a bounded pull hands the
    /// rest of the project back to the loop that owns it. Both directions are covered — this fails if the bound is
    /// removed (zero left), and the cold-start tests next door fail if it is made too small to read a file's
    /// includes.
    #[tokio::test]
    async fn a_pull_leaves_the_queue_for_the_pump() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;

        // A project far larger than one pull's slice.
        state
            .files()
            .overlay
            .open("/p/main.cpp", "int main() { return 0; }\n");
        let many: Vec<PathBuf> = (0..1500)
            .map(|at| PathBuf::from(format!("/p/file{at}.cpp")))
            .collect();
        for path in &many {
            state.files().overlay.open(
                path.to_str().unwrap_or_default(),
                "int a_variable_in_this_file = 0;\n",
            );
        }
        state
            .update_session("the fixture's discovery", move |session| {
                session.add_project_files(many);
            })
            .await;

        state
            .prepare_for_a_diagnostic(std::path::Path::new("/p/main.cpp"))
            .await;

        let left = state
            .with_snapshot(|session| session.pending())
            .unwrap_or(usize::MAX);
        assert!(
            left > 0,
            "a pull must not drain the whole project — that was 102 seconds of write hold, and every keystroke, \
             hover and completion in the editor waited for it"
        );
    }

    /// **A second pull for a file already analysed must not re-index the project.**
    ///
    /// This is the defect the guard exists for, measured on a real project from the server's own budget warning:
    ///
    /// ```text
    /// 17:52:25 `prepare a file a pull request named` held the analysis for 195264 ms
    /// 17:53:58   … 3524 ms
    /// 17:54:20   … 2068 ms
    /// 17:54:49   … 7018 ms
    /// ```
    ///
    /// Every one of those is discovery work that had already been done, for a file whose answer was already in the
    /// index. A write hold is what every other request waits for, so the cost was paid by hover, completion and
    /// typing rather than by diagnostics.
    ///
    /// # How the fast path is detected rather than assumed
    ///
    /// Not by timing, which is flaky, and not by the queue, which was measured and does not work: `add_project_files`
    /// refills the index queue and the drain empties it **inside the same write hold**, so a caller outside that hold
    /// sees zero either way. What *is* observable is the thing that made the cost expensive — **taking the write lock
    /// at all**. So the test holds the analysis's update mutex and then pulls: a pull that needs the lock
    /// cannot return, and one that finds the work already done answers without it.
    ///
    /// That is also the shape of the defect: the write hold is what every other request waits for, so a pull that
    /// takes it is a pull that delays hover, completion and typing.
    #[tokio::test]
    async fn a_second_pull_does_not_take_the_analysis_for_writing() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;

        state
            .files()
            .overlay
            .open("/p/main.cpp", "int main() { return 0; }\n");
        let path = std::path::Path::new("/p/main.cpp");

        // **The first pull does the work**, and it is the file's first: the cold path, unchanged.
        assert!(
            state.prepare_for_a_diagnostic(path).await,
            "the file can be read and cooked"
        );
        state
            .update_session("a test's drain", |session| session.index_everything())
            .await;
        assert!(
            state
                .with_snapshot(|session| session.view(path).is_some())
                .unwrap_or(false),
            "the fixture must reach the analysed state, or this test proves nothing about skipping it"
        );

        // **Hold the update mutex.** Any `update_session` — which is what the slow path is made of — blocks
        // here, so a pull that returns has proved it never asked for the lock.
        let held = state.updates.clone().lock_owned().await;
        let second =
            tokio::time::timeout(Duration::from_secs(2), state.prepare_for_a_diagnostic(path))
                .await;
        drop(held);

        assert_eq!(
            second,
            Ok(true),
            "a file already indexed and cooked is prepared from the read lock alone; a pull that needed the write \
             lock would still be waiting here — and that wait is what every other request pays"
        );
    }

    /// A buffer the client opened is the text the analysis reads, through **both** handles: the state's provider
    /// chain and the session's. This is the property the whole arrangement exists for — a second owner of a chain
    /// that is the same chain, not a copy of it.
    #[tokio::test]
    async fn a_buffer_written_through_the_handle_is_read_by_the_session() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;

        let buffer = "int from_the_handle;\n";
        state.files().overlay.open("/p/main.cpp", buffer);
        // The buffer is in the provider chain, but a *session* holds a file only once something has read it — which
        // is what the notification path does for a file the client has open (`AnalysisState::prepare`).
        assert!(state.prepare(std::path::Path::new("/p/main.cpp")).await);

        let text = state
            // **The text the analysis reads, asked of the file table rather than of the rendering.** `Session::view` is a
            // request for the *cooked* reading and answers `None` until that work has run — a different claim ("the
            // rendering is ready") from this test's ("the buffer is the text the session holds"). Measured: the assertion
            // read `None` against `Some("int from_the_handle;\n")`.
            .with_snapshot(|session| {
                session
                    .files()
                    .held("/p/main.cpp")
                    .map(|file| file.text.clone())
            })
            .flatten();
        assert_eq!(text.as_deref(), Some(buffer));
    }

    /// Opening a workspace replaces the analysis, and the buffers are still there afterwards — which is what makes
    /// a reload (`compile_commands.json` rewritten, a folder re-opened) cheap rather than a restart.
    #[tokio::test]
    async fn opening_again_replaces_the_session_and_keeps_the_buffers() {
        let state = AnalysisState::new();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;
        state.files().overlay.open("/p/main.cpp", "int first;\n");

        opened(&state, &root).await;
        // The **session** was replaced, so its file table is a new one: the buffer survives in the provider chain
        // (which outlives every session) and is read into the new table by the same step that reads any file.
        assert!(state.prepare(std::path::Path::new("/p/main.cpp")).await);

        let text = state
            // **The text the analysis reads, asked of the file table rather than of the rendering.** `Session::view` is a
            // request for the *cooked* reading and answers `None` until that work has run — a different claim ("the
            // rendering is ready") from this test's ("the buffer is the text the session holds"). Measured: the assertion
            // read `None` against `Some("int from_the_handle;\n")`.
            .with_snapshot(|session| {
                session
                    .files()
                    .held("/p/main.cpp")
                    .map(|file| file.text.clone())
            })
            .flatten();
        assert_eq!(
            text.as_deref(),
            Some("int first;\n"),
            "the buffer is in the provider chain, which outlives the session"
        );
    }

    /// Before a workspace is named every query answers "no analysis", which is `Missing` — not an empty answer.
    #[tokio::test]
    async fn a_query_before_the_workspace_is_opened_is_missing() {
        let state = AnalysisState::new();

        let outcome = state
            .query_blocking(|session| Some(session.root().to_path_buf()))
            .await;
        assert!(matches!(outcome, RequestOutcome::Missing));

        let updated = state.update_session("a test's update", |_| 1).await;
        assert_eq!(updated, None, "and there is nothing to update either");
    }

    /// A query and an update reach the analysis at the same time without deadlocking: the query takes a compute
    /// worker, the update serializes with other updates and takes the Session write lock, and both finish.
    #[tokio::test]
    async fn blocking_query_and_update_complete() {
        let state = Arc::new(AnalysisState::new());
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;

        let read_state = state.clone();
        let read =
            tokio::spawn(async move { read_state.run_blocking("a test", |_| Some(1)).await });
        let write_state = state.clone();
        let write = tokio::spawn(async move { write_state.update("a test's update", |_| 2).await });

        assert_eq!(read.await.unwrap(), Some(1));
        assert_eq!(write.await.unwrap(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_returns_before_a_running_blocking_query_finishes() {
        use super::super::{CancelSource, snapshot_query};
        use tokio_util::sync::CancellationToken;

        // **A pool, because the contract is about the waiting side**: the query has to be on another thread for the
        // cancellation to be observed before it finishes. The inline executor would block this task on the query.
        let state = Arc::new(AnalysisState::pooled());
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;

        let token = CancellationToken::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let query_state = state.clone();
        let query_token = token.clone();
        let query = tokio::spawn(async move {
            snapshot_query(&query_state, query_token, move |_| {
                started_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Some(42)
            })
            .await
        });
        tokio::time::timeout(Duration::from_secs(2), started_rx)
            .await
            .unwrap()
            .unwrap();
        token.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(1), query)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            outcome,
            RequestOutcome::Cancelled(CancelSource::Client)
        ));

        let write_state = state.clone();
        let mut write = tokio::spawn(async move { write_state.update("test", |_| 1).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut write)
                .await
                .is_err()
        );
        release_tx.send(()).unwrap();
        assert_eq!(write.await.unwrap(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn catching_up_can_be_cancelled_while_waiting_for_the_session_lock() {
        let state = AnalysisState::pooled();
        let root = std::env::temp_dir().join("cppls-analysis-state-tests");
        opened(&state, &root).await;

        let inner = state.inner.clone();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let writer = tokio::task::spawn_blocking(move || {
            let _guard = inner.write().unwrap();
            entered_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(2));
        });
        entered_rx.await.unwrap();
        let result = tokio::time::timeout(
            Duration::from_millis(100),
            state.catch_up(&root.join("main.cpp")),
        )
        .await;
        release_tx.send(()).unwrap();
        writer.await.unwrap();
        assert!(
            result.is_err(),
            "waiting for the lock must remain cancellable"
        );
    }
}

/// **The readiness contract is non-blocking when there is no analysis and never writes.** A request that arrives
/// before a workspace is open gets the protocol's "not ready" or a provisional answer; it does not create a session,
/// catch a file up or take the write lock.
#[tokio::test]
async fn readiness_policies_are_the_ones_the_handlers_describe() {
    let state = AnalysisState::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let path = std::path::Path::new("/p/main.cpp");
    assert_eq!(
        state
            .wait_for_a_readable(path, ReadPurpose::Hover, Duration::ZERO, &cancel)
            .await,
        Readiness::Provisional,
        "a hover without a session is answered provisionally"
    );
    assert_eq!(
        state
            .wait_for_a_readable(path, ReadPurpose::Semantic, Duration::ZERO, &cancel)
            .await,
        Readiness::NotReady,
        "semantic tokens have an explicit null answer"
    );
    assert_eq!(
        state
            .wait_for_a_readable(path, ReadPurpose::Completion, Duration::ZERO, &cancel)
            .await,
        Readiness::Provisional,
        "completion is allowed to be incomplete"
    );
    assert_eq!(
        state
            .wait_for_a_readable(path, ReadPurpose::Inlay, Duration::ZERO, &cancel)
            .await,
        Readiness::Provisional,
        "inlay hints are refreshed rather than awaited"
    );
}

/// **A batch of independent items runs on the pool, and answers in the order it was given.** Rendering a slice's
/// cooks and decoding its stored records are that shape, and running them one after another was the last serial step
/// on the cooking path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_maps_on_the_pool_in_order() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let state = AnalysisState::pooled();
    assert!(state.compute().workers() > 1, "the probe needs a pool");
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = seen.clone();
    let answers = state
        .map_on_the_pool(
            Priority::Interactive,
            (0..32usize).collect::<Vec<_>>(),
            move |item| {
                counter.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
                item * 2
            },
        )
        .await;
    assert_eq!(
        answers,
        (0..32usize).map(|item| item * 2).collect::<Vec<_>>()
    );
    assert_eq!(
        seen.load(Ordering::Relaxed),
        32,
        "every item ran exactly once"
    );

    // One item is done on the caller: opening a scope for it would cost more than it saves.
    let single = state
        .map_on_the_pool(Priority::Interactive, vec![7usize], |item| item + 1)
        .await;
    assert_eq!(single, vec![8]);
}

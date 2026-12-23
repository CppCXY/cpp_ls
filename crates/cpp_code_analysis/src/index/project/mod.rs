//! Many files at once: the summaries, the edges between them, and the queries that need both.
//!
//! [`crate::index`] turns one file into a [`FileSummary`]. This module is what holds a project's worth of them
//! and answers the questions that cross a file boundary — which is the whole reason an index exists, and the
//! layer calls `resolve`.
//!
//! # Why the reverse map is built here and not stored
//!
//! A summary stores the includes its own file *writes* — direct edges, one per `#include`. The map from a header
//! back to the files that include it is therefore **derived**, and it is derived here, in memory, from the
//! summaries as they are loaded. Writing it to disk would be storing a conclusion: it is a fact about the graph
//! rather than about any file, so it would have no single file to go stale with, and the first inconsistency
//! between it and the summaries would be invisible. Rebuilding it costs one pass over the includes, which is
//! what the summaries are for.
//!
//! # What visible means here
//!
//! ```text
//! a.h  declares Widget
//! b.h  #include "a.h"
//! c.cpp #include "b.h"      -> Widget is visible in c.cpp
//! d.cpp (nothing)           -> Widget is not visible in d.cpp, even though it is in the project
//! ```
//!
//! So a name is visible in a file when the file **transitively includes** the file that declares it. That is a
//! graph reachability question, and it is answered without re-reading anything: the edges are in the summaries.
//!
//! # The one case this cannot decide, and what it says instead
//!
//! An `#include` written inside an `#if` is a fact about the text, not about a compilation: whether the compiler
//! took that branch depends on macros the index does not have. So a declaration reached only through a
//! **guarded** include is reported as [`Known::Unknown`] rather than as visible or invisible — the same rule the
//! rest of the crate follows, and the reason [`IncludeFact`](crate::summary::IncludeFact) carries a guard at all.

use crate::CookedDiagnostic;
use crate::FileId;
use crate::IndexedRendering;
use crate::index;
use cpp_parser::SourceRange;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use cpp_parser::CppSyntaxKind;

use super::names::{NameIndex, Posting};
use crate::Visibility;
use crate::file::paths::normalize_path;
use crate::include::graph::Marked;
use crate::index::types::ComputedType;
use crate::preprocess::directive::IncludeForm;
use crate::sema::types::{TypeBindings, parse_type_spelling};
use crate::summary::{DeclFact, DeclKind, DeclaredType, FactGuard, FileSummary, MacroFact};
use crate::symbol::{Known, UnknownReason};

#[cfg(test)]
#[path = "../project_cache_tests.rs"]
mod cache_tests;

/// How many files a visibility walk will cross before giving up.
///
/// A backstop rather than a policy: real include graphs are shallow (the walker's own limit is
/// [`crate::MAX_INCLUDE_DEPTH`]), and a corpus that exceeds this is one whose summaries disagree with its
/// includes — which the visited set already handles. The number is here so that the *round* count of a
/// pathological graph cannot become an unbounded amount of work on a keystroke.
const MAX_VISIBILITY_DEPTH: usize = 128;

/// **Where an `#include` points** — the target a reader asks about by pointing at the header's name.
///
/// The fourth answer a "go to definition" can give, beside a declaration, an overload set and a macro, and the one
/// it was missing: nothing in the file *declares* `vector`, so every question the jump is built out of — the scope
/// walk, the index by name, the macro table — answers nothing at all for `#include <vector>`, and a reader who
/// ctrl-clicks it is told there is no definition to go to.
///
/// The name is the spelling between the delimiters (`vector`, `sys/types.h`), which is what the resolver searched
/// for and what a reader wrote; the delimiters are the *form*, which is why [`HeaderTarget::form`] is separate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderTarget {
    /// The spelling between the delimiters, and — for [`IncludeForm::Macro`] — the macro's name.
    pub spelling: String,
    pub form: IncludeForm,
    /// The directive, as a range in the file **being edited**, which is what a client highlights.
    ///
    /// The whole `#include <vector>` rather than the name inside it, and that is the honest range: a jump to a
    /// header lands at the top of a file whose contents have nothing to do with this one, and highlighting the
    /// directive that asked for it is what tells the reader *why* they are looking at it.
    pub range: SourceRange,
    /// The file it resolved to, as a path a client can open.
    pub resolved: PathBuf,
}

mod queries;

pub use queries::*;

/// **One file's cooked reading, as the index keeps it** — what a compiler sees written there, and what the parse of
/// that text complained about.
///
/// The two travel together because they are one reading of one rendering: a caller that handed over the declarations
/// and dropped the errors would make the index answer "nothing is wrong with this file" for a rendering the parser
/// had something to say about, and a caller that replaced the declarations without replacing the errors would
/// publish the *old* file's errors beside the new file's names.
/// **The default byte budget for cooked readings** — see [`ProjectIndex::set_cooked_budget`].
///
/// Not a file count: a closure of 500 files of small headers and a closure of 20 generated headers have very different
/// footprints. A miss re-cooks on demand (through the session's forgotten-reading handshake), so an eviction costs
/// latency rather than correctness.
pub const DEFAULT_COOKED_BUDGET_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Default)]
pub struct CookedFile {
    /// The declarations the rendering read as, every range mapped back into the file.
    pub declarations: Vec<DeclFact>,
    /// **The reading's local parameter table**, indexed by [`DeclFact::parameters`] — the same contract a
    /// [`crate::FileSummary`]'s table has, and for the same reason: a rendering is parsed into *its own* summary, so
    /// its facts name `ParamsId`s in that summary's store, and that store has to travel with the declarations or the
    /// handles would be resolved against an unrelated table. [`crate::ProjectIndex::insert_cooked`] imports this
    /// table once. (Types need no matching table: each fact carries its immutable `ComputedType`.)
    ///
    /// This is not a second global store: a fact of a cooked reading is resolved by the reading that filed it (see
    /// [`crate::ProjectIndex::parameter_facts_of`]), and a reading built by hand may leave the table empty — its
    /// facts then resolve through the file's summary entry for the same declaration.
    pub parameters: index::params::ParamsStore,
    /// **The macros the rendering was read with** — and this is the half that answers a question the file's own
    /// reading cannot.
    ///
    /// A rendering has no directives left in it: the preprocessor already chose which branches are compiled, so
    /// every `#define` the rendering contains is one that **is** in force, and every fact here carries
    /// `FactGuard::Unconditional`. The file's own reading keeps all of them, each tagged with the region it was
    /// written in, and every consumer then has to **decide those regions again** — which is a second implementation
    /// of the preprocessor's own decision, and it is the one that keeps being wrong.
    ///
    /// Measured on `vcruntime.h`, which writes `_STL_LANG` once per branch of `#ifdef __cplusplus`: the raw reading
    /// files all three, the last of them `0L`, and a lookup that takes "the last binding at or before this offset"
    /// answers `0L` for a file the compiler read as C++20. The rendering holds the taken one and nothing else, so a
    /// consumer that reads **these** has no region to judge.
    pub macros: Vec<MacroFact>,
    /// The rendering's parse errors, placed in the file — see [`crate::CookedDiagnostic`].
    pub diagnostics: Vec<CookedDiagnostic>,
    /// Errors the parse of the rendering reported that **this file cannot show**, because the text they are about is
    /// not written here.
    ///
    /// Kept with the reading rather than with the caller, because it is what makes "no errors" honest: an empty
    /// [`CookedFile::diagnostics`] beside a non-zero count here means the rendering was not clean and the reader
    /// simply cannot be shown where.
    pub unplaced: usize,
}

impl CookedFile {
    /// A reading that found declarations and nothing to report.
    ///
    /// For a caller with facts and no parse of its own — a test that built a rendering by hand, or a future
    /// producer that reads the declarations back from a cache.
    pub fn declarations(declarations: Vec<DeclFact>) -> Self {
        CookedFile {
            declarations,
            parameters: index::params::ParamsStore::default(),
            macros: Vec::new(),
            diagnostics: Vec::new(),
            unplaced: 0,
        }
    }

    /// The reading's estimated heap footprint, the unit the budget is expressed in.
    pub fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + self
                .declarations
                .iter()
                .map(DeclFact::heap_bytes)
                .sum::<usize>()
            + self.parameters.accounting()
            + self.macros.iter().map(MacroFact::heap_bytes).sum::<usize>()
            + self.diagnostics.len() * size_of::<CookedDiagnostic>()
    }
}

impl From<IndexedRendering> for CookedFile {
    /// What the index keeps of a rendering's reading: the declarations, **the type values they carry**, the
    /// macros it was read with, the errors this file can show, and the count of the ones it cannot.
    ///
    /// The summary itself is still not kept, and the reason stands: a rendering's **directives and includes** are
    /// empty, because that text was spelled out by this crate rather than by the file, and keeping them would invite
    /// a reader to believe them. Macros are the exception and the point — a rendering's macros are the ones the
    /// preprocessor *chose*, with no region left to judge (see [`CookedFile::macros`]).
    fn from(indexed: IndexedRendering) -> Self {
        CookedFile {
            declarations: indexed.summary.declarations,
            parameters: indexed.summary.parameters,
            macros: indexed.summary.macros,
            diagnostics: indexed.diagnostics,
            unplaced: indexed.unplaced,
        }
    }
}

/// **What one file was read as**, beyond its own summary: the renderings of it, one per translation unit.
///
/// A file's summary is the file read **on its own** — its own text, its own closure, its own environment. A cooked
/// reading is the file read **inside a program**, and a header can be read by several programs: `a.cpp` that defines
/// `_GNU_SOURCE` before including it and `b.cpp` that does not read *different declarations* out of the same bytes.
/// So the readings are kept per program, and which one a lookup uses is decided by the **asking** file's program —
/// see [`ProjectIndex::the_reading_for`].
///
/// The id a [`Posting`] carries is **`0` for the file's own summary** (which lives in `ProjectIndex::summaries`, not
/// here), `1` for the reading it was cooked into on its own, and `2 + its position` for a program's reading — so a
/// reading keeps its id for as long as the file does and a re-read replaces it in place.
#[derive(Debug, Default)]
struct Readings {
    /// The file rendered in its own translation unit — what the per-file cook produces.
    on_its_own: Option<Arc<CookedFile>>,
    /// The programs that read it, in the order they did.
    in_a_program: Vec<(u64, Arc<CookedFile>)>,
    /// The last program to read it, which is the reading a caller that cannot name one gets.
    last: Option<u64>,
    /// **The program that read the file, whether or not its reading declared anything.** A module interface is a
    /// declaration wrapper: its program reading can be empty while the program it belongs to is the one an importer
    /// must use. `cooked.last` cannot represent that, because an empty reading is refused.
    program_reader: Option<u64>,
}

impl Readings {
    /// The id of a program's reading of this file, if it has one.
    fn id_for(&self, program: u64) -> Option<u32> {
        self.in_a_program
            .iter()
            .position(|(held, _)| *held == program)
            .map(|at| at as u32 + 2)
    }

    /// The reading filed under `id`: `1` is the file's own, `2..` are the programs'. `0` — the file's summary — is
    /// not a cooked reading and answers `None`.
    fn reading(&self, id: u32) -> Option<&CookedFile> {
        match id {
            0 => None,
            1 => self.on_its_own.as_deref(),
            id => self
                .in_a_program
                .get(id as usize - 2)
                .map(|(_, reading)| reading.as_ref()),
        }
    }

    /// The id the file's **own** cooked reading has, if it was ever cooked that way.
    const ON_ITS_OWN: u32 = 1;

    /// The reading a caller gets when it has no program to ask for: the last program's, else the file's own.
    ///
    /// **A reading with declarations wins over one without**, and the order is otherwise unchanged. Two readings of
    /// one file are two answers, and an empty one is the weaker: a file cooked on its own **before** its includes were
    /// in the index renders to nothing (`nlohmann/json.hpp` has 761 declarations from its program and an `on_its_own`
    /// entry with none), and a caller that took the empty one answered `NotDeclaredHere` for every member of the class
    /// — which is exactly the shape the report described, after the file had in fact been read.
    fn any(&self) -> Option<&CookedFile> {
        let from_the_last_program = self
            .last
            .and_then(|program| self.id_for(program))
            .and_then(|id| self.reading(id));
        let candidates = [
            from_the_last_program,
            self.on_its_own.as_deref(),
            self.in_a_program
                .first()
                .map(|(_, reading)| reading.as_ref()),
        ];
        candidates
            .iter()
            .flatten()
            .copied()
            .find(|reading| !reading.declarations.is_empty())
            .or_else(|| candidates.iter().flatten().copied().next())
    }

    fn every(&self) -> impl Iterator<Item = (u32, &CookedFile)> {
        self.on_its_own
            .iter()
            .map(|reading| (Self::ON_ITS_OWN, reading.as_ref()))
            .chain(
                self.in_a_program
                    .iter()
                    .enumerate()
                    .map(|(at, (_, reading))| (at as u32 + 2, reading.as_ref())),
            )
    }
}

/// **The high bit of a runtime [`crate::FileId`] the index minted itself** — see [`ProjectIndex::file_id_of`].
///
/// A `FileId` has three possible origins, and the top bits are what keeps their ranges apart without changing the
/// id's type:
///
/// ```text
/// 0x0000_0000 ..= 0x7FFF_FFFF   the session VFS's own ids, registered through `register_file_id`
/// 0x8000_0000 ..= 0xFFFF_FFFD   a fallback id: the index's insertion sequence, high bit set
/// 0xFFFF_FFFE and downward      a view id (see `ViewFactPaths`)
/// ```
///
/// The split is what lets [`ProjectIndex::path_of`] decode an id without a tag: the VFS table is asked first, the
/// view table second, and only a number left over after those two can be a fallback sequence. It is also why
/// [`ProjectIndex::register_file_id`] refuses an id in the fallback half — a VFS that had read `2^31` distinct files
/// would otherwise hand out an id the index would have to read as its own numbering. That many files cannot be held
/// by the VFS (one `Option<VfsFile>` per id, and an id is never reused), and a view would have to go through two
/// billion files before its downward allocation met the fallback range, so the ranges are disjoint at every size a
/// session can reach.
const FALLBACK_FILE_ID_BIT: u32 = 0x8000_0000;

/// The largest insertion sequence a fallback id may encode — see [`FALLBACK_FILE_ID_BIT`].
///
/// The cap is what keeps a fallback id out of the top two numbers, which the view table allocates from. A project
/// would need two thousand million files before a sequence reached it.
const FALLBACK_SEQUENCE_LIMIT: u32 = FALLBACK_FILE_ID_BIT - 3;

/// Encode an insertion sequence as a fallback runtime [`crate::FileId`] — see [`FALLBACK_FILE_ID_BIT`].
fn fallback_file_id(sequence: u32) -> Option<FileId> {
    (sequence <= FALLBACK_SEQUENCE_LIMIT).then(|| FileId::new(FALLBACK_FILE_ID_BIT | sequence))
}

/// The insertion sequence a fallback [`crate::FileId`] encodes.
///
/// `None` for an id in the VFS or view half. The caller still asks those tables first — this only says whether the
/// number *may* be a fallback id, not that it is one.
fn fallback_sequence(file: FileId) -> Option<u32> {
    let number = file.index() as u32;
    (number & FALLBACK_FILE_ID_BIT != 0).then_some(number & !FALLBACK_FILE_ID_BIT)
}

/// **The session VFS's path↔id table, as the index keeps it** — see [`ProjectIndex::register_file_id`].
///
/// Two maps because both directions are asked on the way through a query: `by_path` when a fact is filed under a
/// path and `by_id` when a [`FactRef`] names a file. The key is the index's normalized spelling; the answer to
/// `path_of` prefers the summary's filed spelling when the file has one, and falls back to the normalized key for a
/// file the VFS has loaded but the index has not read (or has forgotten).
///
/// **Registration is first-wins per side, and a conflict leaves both maps untouched.** A VFS that renumbers a path
/// — which it does not — or hands one id to two paths would otherwise make `path_of` answer a file whose facts
/// belong to another, and there is no repair for that after the fact; refusing the registration keeps every answer
/// the table already gave true.
#[derive(Debug, Default)]
struct FileIdTable {
    by_path: HashMap<String, FileId>,
    by_id: HashMap<FileId, String>,
}

impl FileIdTable {
    /// The VFS id of a path, if the session registered one.
    fn id_of(&self, path: &Path) -> Option<FileId> {
        self.by_path.get(&normalize(path)).copied()
    }

    /// The normalized key an id was registered under, if any.
    fn key_of(&self, id: FileId) -> Option<&str> {
        self.by_id.get(&id).map(String::as_str)
    }

    /// Record one `path → id` pair, answering whether the table now holds it.
    ///
    /// Refused, with both maps unchanged, when:
    ///
    /// * the id is in the index's own fallback half ([`FALLBACK_FILE_ID_BIT`]) — the two namespaces would stop being
    ///   separable in [`ProjectIndex::path_of`];
    /// * the path is already registered to a **different** id — the first registration is the answer a fact filed
    ///   under that path already names;
    /// * the id is already registered to a **different** path — the fact arena behind that id belongs to that path.
    ///
    /// Registering the same pair again is a no-op that answers `true`, so the session may register on every entry to
    /// a file without checking first.
    fn register(&mut self, path: &Path, id: FileId) -> bool {
        if fallback_sequence(id).is_some() {
            return false;
        }
        let key = normalize(path);
        match (self.by_path.get(&key), self.by_id.get(&id)) {
            (Some(&known), _) => known == id,
            (None, Some(known)) => known == &key,
            (None, None) => {
                self.by_path.insert(key.clone(), id);
                self.by_id.insert(id, key);
                true
            }
        }
    }
}

/// A project's summaries, and the queries that need more than one of them.
///
/// Built incrementally: [`ProjectIndex::insert`] takes a summary that some other layer produced, which is what
/// keeps this type free of any opinion about parsing, caching or the filesystem.
#[derive(Debug, Default)]
/// # Lock order
///
/// These locks are leaves too: each memo is acquired, read/updated and released before the next one is taken.
/// `walking` + `walk_done` (single-flight) is only an ownership claim; it must not be held while a caller waits for
/// another lock belonging to the same projection. Methods on `&mut self` are the exclusive-writer boundary and may
/// use `get_mut` instead of locking. The outer Session lock is always acquired first, never from inside a memo.
pub struct ProjectIndex {
    /// **The Salsa host this index publishes to.** A facade-level handle, not query state: the temporary summary
    /// map below mirrors into `FileSummaryInput`s here on every insert/forget, and future summary readers go through
    /// the same host.
    database: Arc<std::sync::Mutex<crate::db::CppDatabaseHost>>,
    /// **The session VFS's path↔id table** — registered by whoever holds the VFS, never minted here.
    ///
    /// This is the only path→[`crate::FileId`] map outside the VFS itself: a runtime reference to a file names the
    /// VFS's own id, and this table is how a query that has only a path (or only an id) gets to the other side. A
    /// file with no registration — a hand-built index, a test, a caller with no VFS — still gets an id from the
    /// insertion sequence, in the high-bit namespace [`ProjectIndex::file_id_of`] documents.
    file_ids: FileIdTable,
    /// The paths **by sequence number**, which is insertion order: a query over all of them is deterministic rather
    /// than `HashMap`-ordered. A definition jump that returned a different file on each run would be a bug that only
    /// shows up in a test that runs twice.
    ///
    /// A map and not a `Vec` so that forgetting a file is a removal rather than a scan of every path — an edit
    /// forgets its file, and on a project of a hundred thousand files a `retain` per keystroke is a cost with
    /// nothing in it that answers anything.
    order: BTreeMap<u32, String>,
    /// The sequence number each file was given the first time it appeared: the reverse of `order`, and the identity
    /// the name index's postings use. **Never reused** — a forgotten file's number stays retired, so a posting can
    /// never come to point at a different file than it was made for.
    sequence: HashMap<String, u32>,
    next_sequence: u32,
    /// **How many times the summaries have changed** — one bump per [`ProjectIndex::insert_at`] and
    /// [`ProjectIndex::forget`].
    ///
    /// Not a version of the answers: it is what makes the *check* cheap. A cached walk is valid if the readings it was
    /// made of are unchanged, and that is a fingerprint over its whole closure (measured: ~0.1 ms for 1063 files). A
    /// request asks the same closure question thousands of times, so the fingerprint is taken once per request: a walk
    /// built or validated at this number answers from the stamp alone until the index changes again.
    changed: u64,
    /// **How many times the declaration set changed** — one bump when a summary or cooked reading adds, removes or
    /// rewrites a declaration, and not when only a body's offsets move. It keys the completion snapshot.
    declaration_revision: u64,
    /// The declaration-shape hash last filed for each path, kept across `forget` so an edit can tell "the same
    /// declarations at new offsets" from "different declarations". See `insert_at`.
    declaration_shapes: HashMap<String, u64>,
    /// The declaration-shape hash of each cooked reading, keyed like the reading itself.
    cooked_shapes: HashMap<(String, u32), u64>,
    /// **The names a completion can see, prepared once per declaration revision.** The old path walked the whole
    /// concrete closure and cloned every declaration on every keystroke; this is the `in_completion` view: a sorted
    /// snapshot of the headers, with the root file's own names added fresh by the query. A body edit does not
    /// change the declaration revision, so the snapshot survives it.
    completion_names: std::sync::Mutex<HashMap<String, CachedCompletionNames>>,

    /// The inverted index — see [`crate::index::names`]. Derived from `summaries` and `cooked`, and updated in the
    /// same call that changes either; nothing else writes it.
    names: NameIndex,
    /// For each file, the files that include it. Derived from the summaries; see the module documentation.
    included_by: HashMap<String, BTreeSet<String>>,
    /// **Which file declares each module** — the second visibility edge, beside `included_by`.
    ///
    /// An `import m;` names a *module*, and the file behind it is the project's business rather than the
    /// preprocessor's: this is the map that turns the name into a file. Only **primary interface units** are here
    /// (see [`ProjectIndex::insert_at`]), because those are the units an importer sees.
    ///
    /// Derived from the summaries like `included_by`, and for the same reason: the visibility walk that needs it
    /// holds summaries and nothing else.
    module_interfaces: HashMap<String, String>,
    /// **Every file a module's interface unit was *rendered* from**, by module name — what an importer sees.
    ///
    /// A module is not a header, so the `#include` reconstruction in `walk_the_module_edges` answers a weaker question
    /// than the module does: it evaluates each guard against a state that is not the unit's, and a header the unit
    /// included behind `_HAS_CXX20` — MSVC's `xstring` behind `<string>` — is dropped. Measured on the reader's
    /// project, from `report.cppm` importing `std`:
    ///
    /// ```text
    /// 151 visible file(s), 4110 in `std`, string=[]        ← no std::string
    /// ```
    ///
    /// while the same question from `main.cpp` answered 173 files and `string=["Type"]` — only because that file also
    /// `#include`s a header that pulls the tree in textually. The unit's rendering already decided every guard, once,
    /// for the module ([`crate::RenderedUnit::walked`], 223 files for `std`), so that list is the answer; this field is
    /// where it is kept, filled by [`ProjectIndex::remember_the_unit_closure`].
    unit_closures: std::sync::Mutex<HashMap<String, Vec<String>>>,
    /// The macros a **compilation** starts with, which no summary can hold: the compiler's predefined names and the
    /// command line's `-D`s.
    ///
    /// Every condition stored in a summary is a question about these, and an index that has not been told them
    /// answers `Unknown` for every condition — which is what this type did before the field existed, and what it
    /// still does for a caller that builds an index by hand. See [`crate::index::environment`] for what the field
    /// is complete about and what it deliberately is not.
    macros: Marked,
    /// **Each translation-unit root's own macro environment**, keyed by its normalized path. The project-wide
    /// [`ProjectIndex::macros`] is the first entry's approximation; visibility and macro walks from a root have
    /// to see that root's compile-command `-D`/`-U` flags, or a guarded include such as `#ifdef TARGET` is
    /// dropped before any of its declarations or macros can become visible.
    root_macros: std::sync::Mutex<HashMap<String, Marked>>,
    /// **The compiler's implicit function declarations**.
    ///
    /// These are parsed from the bundled vendor headers but deliberately live outside `summaries`: a compiler
    /// supplies them without an `#include`, and a navigation result pointing at an unopenable synthetic URI would
    /// be a worse answer than no navigation. Type inference and exact undeclared-name suppression consult this
    /// immutable catalog directly.
    compiler_builtins: Option<&'static index::builtins::BuiltinCatalog>,
    /// The interned parameter lists of every declaration this index has inserted.
    parameters: index::params::ParamsStore,
    /// **What the cooked reading found**, by normalized path — the declarations a compiler sees, and the errors the
    /// parse of the rendering reported.
    ///
    /// A second reading beside the first, and only these two things of it, for reasons that are all about not
    /// lying: a rendering has no directives, so a cooked summary says `includes: []`, `macros: []`, `guards: []` — a
    /// reader that took those at face value would conclude the file includes nothing and defines nothing — and the
    /// two things a rendering knows that the file's own text does not are what it **declares** (the type a macro
    /// declared, `DECLARE_HANDLE(HWND)` declares `HWND__` and `HWND`; the *scope* a namespace-opening macro put it
    /// in, MSVC's `_STD_BEGIN` being `namespace std {`) and what the **parser said about it** — an error against
    /// text no branch, macro or conditional, keeps out of the compiler's sight.
    ///
    /// **Sparse on purpose**: cooking needs the translation unit's environment, so a caller has this for the files
    /// it actually read rather than for the whole project, and a file with no entry here is one nobody cooked.
    ///
    /// **Per program**, because the same bytes read in two translation units are two answers — see [`Readings`].
    cooked: HashMap<String, Readings>,
    /// **The byte budget for cooked readings** — `0` means [`DEFAULT_COOKED_BUDGET_BYTES`]. Set by a test or by a
    /// future session configuration; a miss is re-cooked, not answered from raw text.
    cooked_budget: usize,
    /// The current estimated bytes of `cooked`, maintained by the insert/forget paths.
    cooked_bytes: usize,
    /// Insertion order for the budget's victims. Not LRU: a hit does not need to take a lock, and a miss re-cooks.
    cooked_order: std::sync::Mutex<VecDeque<String>>,
    /// How many readings the budget has evicted; a metric, not an answer.
    cooked_evictions: std::sync::atomic::AtomicU64,
    /// **Files whose readings were dropped because their summary was re-keyed** — a hint for the session, which
    /// remembers what it has already asked to cook. Without it the ask survives the drop and the closure loop skips
    /// the file for ever, while the index has no cooked facts for it. Drained by the caller after an insert.
    forgotten_readings: std::sync::Mutex<HashSet<String>>,
    /// A visibility walk's answer, by the file it was asked about.
    ///
    /// **The whole-walk memo, beside the per-condition one**, and it exists for the reason the numbers say: the walk
    /// builds the closure once (18 ms over 145 files of the MSVC standard library, measured by
    /// `examples/completion_latency.rs`), and a completion asks the same question on every keystroke — a steady-state
    /// query measured **4–5 ms** with the per-condition memo in place and **84–90 ms** without one. The two memos
    /// share invalidation triggers: the walk memo is cleared on index changes, while condition answers for a known
    /// file are evicted only for that file and its dependents.
    ///
    /// Keyed by the root so that a server with several files open keeps at most one answer per file, and storing the
    /// walk's own `Seen` rather than a copy of the pair because that is what the walk produces.
    ///
    /// # Why an entry carries the files it was made of
    ///
    /// **Clearing the whole map on every insert is what made a keystroke pay for the walk.** A pull cooks (inserts)
    /// before it runs the checks, so every pull walked five closures from scratch: measured on `LuaSyntaxTree.cpp`,
    /// 13.0 / 3.6 / 4.9 / 2.8 / 9.2 ms = 33.5 ms of one 200 ms pull. But a walk's answer depends on exactly the
    /// files it read (their includes, their conditions' macros), so a re-read of a file invalidates precisely the
    /// entries whose closure contains it — and editing `LuaSyntaxTree.cpp` drops the walk *from* `LuaSyntaxTree.cpp`
    /// while the four walks from the headers it includes survive. A file the index has **never** seen still clears
    /// the whole map, because a new file can change how an `#include "x.h"` resolves for a closure that does not
    /// contain it. See [`ProjectIndex::insert_at`] and [`ProjectIndex::forget`].
    visibility: std::sync::Mutex<HashMap<String, Arc<CachedWalk>>>,
    /// **Files a query found it could not answer from, and wants refined** — see
    /// [`ProjectIndex::ask_for_refinement`].
    ///
    /// A query cannot refine: refining is a walk of the file's closure and belongs to the pump, which is the one
    /// place that may spend it. What a query *can* say is which file would have answered — so it leaves the answer
    /// here and the session drains it (see `Session::advance`), the same shape `refined_on_request` already has for
    /// a file a request named.
    refinement_asks: std::sync::Mutex<HashSet<PathBuf>>,
    /// **The walks being built right now**, by root — the single-flight that keeps one cold closure from being walked
    /// twice.
    ///
    /// A miss in `visibility` is computed outside the lock that guards it, which is right (a walk is milliseconds and
    /// a lock held across it is a lock every query waits on) and leaves the obvious hole: two callers that miss the
    /// same entry at the same moment each build it. The review in `docs/perf-review.md` observed exactly that — two
    /// cold walks of one closure, concurrently, each seconds long — because the pump's prewarm and a request from the
    /// client are two threads asking the same question about the same file.
    ///
    /// So a walk is **claimed** here before it starts and released when it finishes, and a caller that finds its
    /// root claimed waits for the claim to go rather than repeating the work. `walk_done` is what it waits on; the
    /// mutex is held for the duration of a `HashSet` operation and never across a walk.
    walking: std::sync::Mutex<HashSet<String>>,
    /// Signalled when a claimed walk is released — see [`ProjectIndex::walking`].
    walk_done: std::sync::Condvar,
    /// **How many visibility walks were built, and how many were answered from the memo** — the numbers that say
    /// whether the memo is doing its job, and the ones a regression asserts. Counted rather than logged because a
    /// test wants a number and a reader of a latency graph wants to know whether a request walked.
    ///
    /// `walks_built` counts *claims*, so with the single-flight in place a cold closure that two threads ask about
    /// counts **1** and one thread's answer is the other's.
    pub walks_built: std::sync::atomic::AtomicU64,
    /// Memo hits in [`ProjectIndex::visible_files_with_modules`] — validated by the walk's own fingerprint.
    pub walks_hit: std::sync::atomic::AtomicU64,
    /// **Calls that found their root already being walked** — the work the single-flight removed. A number that
    /// stays zero on a single-threaded run is the number that has to be non-zero before the claim is worth having.
    pub walks_met: std::sync::atomic::AtomicU64,
    /// What the **condition** on a guarded `#include` was last answered, by `(file, region)`.
    ///
    /// A memo, not a fact: it is cleared whenever a summary is inserted, because that is the only thing that can
    /// change an answer. It exists because the answer is expensive — evaluating one condition builds the file's
    /// whole closure state (`macros_at`) — and the same question is asked once per query and once per walk, over
    /// hundreds of edges. `std::sync::Mutex` rather than a `RefCell` so the index stays `Sync`: a language server
    /// holds one of these behind a lock, and a cache that cost that property would be a bad trade.
    ///
    /// # What clearing it whole costs a request, measured
    ///
    /// Before selective invalidation, every `insert` dropped the whole memo, so the next query re-evaluated every
    /// guarded include in its closure. Measured on the latency fixture, twelve completions fired from `didOpen`:
    ///
    /// ```text
    ///   the query's own work   #0 350 ms   #1 598 ms   #2 1270 ms   #3+ 2–5 ms
    ///   (all of it here)       at 821 guarded edges, against 3 ms once the inserts stop
    /// ```
    ///
    /// and the split says it is this memo and not the walk: `visible_declarations_upto`'s collection loop measures
    /// **0–2 ms** and the materialisation of its 548 candidates **1–2 ms** on the same queries, while
    /// `visible_files_with_modules` — which asks this memo for every guarded edge — measures 359–588 ms.
    ///
    /// An answer for `(file, region)` depends on the file's closure. Replacing a known summary therefore evicts that
    /// file and its dependents; a newly discovered path clears the whole memo because previous edges may reach it.
    ///
    /// The alternative — the one the `FactGuard::Region` arm's own comment names — is the incremental
    /// `macros_at`/`macro_environment` state, one walk per file with conditions answered as they are reached,
    /// which removes the per-edge cost instead of the invalidation.
    visibility_answers: std::sync::Mutex<HashMap<(String, u32), Visibility>>,
    /// **The inference answers that outlive one request** — see [`ProjectIndex::a_remembered_type`].
    ///
    /// `TypeMemo` lives for one request, so a pull, a hover and the next pull ask the same questions of the same tree
    /// again. The key is the file, the expression's range and text, and its kind; the lifetime rule is the one the memos
    /// above have — **every insert and every forget clears it** — so a hit is always an answer about the index as it
    /// stands. Bounded, and cleared when it reaches the bound: an answer is cheap to recompute and a map that grows with
    /// a session is not.
    type_answers: std::sync::Mutex<HashMap<u64, Known<(ComputedType, PathBuf)>>>,
    /// How many questions the memo answered and how many it had to compute — what says whether it is earning its map.
    type_hits: std::sync::atomic::AtomicU64,
    type_misses: std::sync::atomic::AtomicU64,
    /// **The member lists already built, by `(class, the file whose tree was used)`** — see
    /// [`ProjectIndex::cached_member_list`] for the measurement and for how an entry is invalidated.
    ///
    /// This is the one cache here that outlives a request on purpose: a class's members do not change when a reader
    /// types a character somewhere else, and every diagnostics pull asks for the same handful of classes.
    member_lists: std::sync::Mutex<HashMap<(String, PathBuf), CachedMemberList>>,
    /// **A declaration query's answer, by `(spelling, the file it was asked from)`** — see
    /// [`ProjectIndex::definitions`].
    ///
    /// The same repetition as [`ProjectIndex::member_lists`], one layer down: measured on `LuaSource.cpp`, one
    /// diagnostics pull asked **95 of its 99 slow questions about `std`**, and each cost 0.6–1.3 ms. Within a pull
    /// the name set is tiny (`std`, `std::vector`, a handful of members) and the index does not change while the
    /// checks run, so the answer cannot go stale inside that window.
    ///
    /// Cleared wherever [`ProjectIndex::visibility`] is — an insert, a cook, or a forget — because a fact arriving
    /// is exactly what can change it.
    /// **One verdict per guarded declaration** — see `certain_declarations`. A guard costs a macro walk, and the
    /// same fact is asked again on every pull that names the declaration: measured on the real project, the
    /// uncached filter took a diagnostic pull from **28 ms to 71 ms** (`lsp_status`).
    guard_answers: std::sync::Mutex<HashMap<(String, usize, u32), Visibility>>,
    /// **The macro environment of one `(name, file)`** — [`ProjectIndex::macro_environment`]'s walk, remembered.
    ///
    /// The walk is the expensive half of every macro question and it does not depend on the offset, but it was done
    /// again for every ask. Measured on neovim (`arglist.c`, 853 files in the closure): **1.19 s per walk**, three
    /// identical walks in a row, and the cost landed on the user as `end`: a hover on a member whose name is a macro
    /// (`buf->b_fnum`) took **3.2 s**, and took 3.2 s *again* on the next hover. `semanticTokens` paid it too — one
    /// walk for the whole file's name set, which is what [`ProjectIndex::macro_names_in_force`] is for.
    ///
    /// Invalidated exactly like [`ProjectIndex::visibility`]: an entry is dropped when a file it read is re-read (the
    /// contributors are recorded with it), and the whole map is cleared when a file the index has never seen arrives,
    /// because that can change how an `#include` resolves for a closure that does not contain it.
    macro_environments: std::sync::Mutex<HashMap<(String, String), CachedMacroWalk>>,
    /// **The macro state at one offset of one file** — [`ProjectIndex::macros_at`], remembered.
    ///
    /// This is the walk behind *every* `#if` decision the index makes for a declaration — the guard filter every
    /// candidate of a name passes through ([`ProjectIndex::a_guard_is_taken`]). It was not remembered, and it costs
    /// **71 ms** per call on `wtypes.h` (a MinGW header included through `windows.h`): measured on neovim's
    /// `channel.c`, one semantic-token request asked for **18 states — two distinct offsets, nine times each** — and
    /// paid **1.3 s**, of which the classification itself was 1.3 ms. The cache is keyed by the offset because that is
    /// the question; the guard verdicts on top of it are keyed by the fact, which is what made the same state be
    /// computed once per fact.
    ///
    /// Invalidated exactly like [`ProjectIndex::macro_environments`]: an entry is dropped when a file it read is
    /// re-read, and the whole map when a file the index has never seen arrives.
    macro_states_at: std::sync::Mutex<HashMap<(String, usize), Arc<CachedMacroState>>>,
    /// **The guard verdicts a query's one walk answered**, per file it was asked from — see
    /// [`ProjectIndex::answer_the_guards`] and [`ProjectIndex::install_answered_guards`].
    ///
    /// Kept by root and stamp rather than passed down as a parameter because the question is asked deep inside
    /// `certain_declarations` → `visible_declarations` → the guard filter, code every other caller shares; a value
    /// that depends only on the index's revision is a cache, not hidden state, and it is looked up *by the root the
    /// question belongs to*, so two documents being classified at once cannot read each other's answers.
    answered_guards: std::sync::Mutex<
        HashMap<
            String,
            (
                u64,
                Arc<Vec<String>>,
                Arc<HashMap<(String, u32, usize), Visibility>>,
            ),
        >,
    >,

    /// **Every macro name in force in one file** — [`ProjectIndex::macro_names_in_force`]'s walk, remembered.
    ///
    /// Same measurement, same invalidation: the colouring pass asks about every identifier in the file and this is
    /// the one question that needs the whole closure, so it is asked once per file rather than once per request.
    macro_names: std::sync::Mutex<HashMap<String, CachedMacroNames>>,
    definition_answers: std::sync::Mutex<HashMap<(String, String), Known<ProjectDefinitions>>>,
    /// **Every path the index has ever filed**, in normalized form — what tells a *re-read* from a *new file*.
    ///
    /// [`ProjectIndex::known_paths`] outlives [`ProjectIndex::forget`] on purpose: an edit is a forget followed by a
    /// re-read, so at the moment the re-read inserts, the summaries map has no entry for the file — and testing that
    /// map made every keystroke look like a brand-new file, which cleared the whole walk memo that the contributor
    /// rule exists to keep. It is a set of `String` and not of ids because `sequence` goes with the summary (see
    /// `forget`), and because a path that was known once must stay known after it is forgotten.
    known_paths: HashSet<String>,
    /// **What the visibility walks read from each file**, as one number — see
    /// [`ProjectIndex::the_walks_fingerprint`].
    ///
    /// Kept per file rather than recomputed from the summaries when a walk is validated: validating a walk reads one
    /// entry per contributor, and a closure here is over a thousand files, so hashing their includes and macro facts
    /// on every query would cost more than the walk it is validating.
    walk_inputs: HashMap<String, u64>,
    /// **Facts a query synthesized and the index interned for it** — the arena [`FactRef::SYNTHETIC_READING`] names.
    ///
    /// A [`FactRef`] has to name an arena entry, and a row a query *made up* — Unreal's generated `Super`/`ThisClass`
    /// members are one case, a buffer's members before the pump has read it the other — has no file reading behind
    /// it. Interning it here is what keeps the rule "constructors mint references through the index, never guess ids"
    /// true for those rows too. Append-only; tiny in practice, because equal facts for one file share an entry.
    ///
    /// # Why each entry carries a parameter list
    ///
    /// A fact's `parameters` is a `ParamsId` in the [`crate::index::params::ParamsStore`] that issued it, and a
    /// synthesized fact has no such table: a view has no summary, and a generated member belongs to a class whose
    /// table is the summary's. So the list travels **beside the fact**, in this arena, and
    /// [`ProjectIndex::parameter_facts_of`] resolves it by the fact's identity. This is deliberately not a second
    /// `ParamsStore`: there is no id space to collide with the summary's, and nothing is interned beyond the list a
    /// synthesized declaration already had to build. The fact is boxed in the arena because `fact()` answers with a
    /// borrow; the parameter list is an `Arc<[ParameterFact]>` so `parameter_facts_of()` returns a refcounted value
    /// that cannot be invalidated when this Vec grows. Equal facts are deduplicated, so the arena grows with the
    /// project's synthesized declarations, not with the number of queries.
    synthetic_facts: std::sync::Mutex<Vec<SyntheticFactEntry>>,
    /// **Files a query has synthesized facts for but the index has not read** — the buffer a completion is asked
    /// about between the client's edit and the pump's read, or a view a test built without indexing.
    ///
    /// Such a file has no entry in `sequence`/`order`, so it has no [`crate::FileId`] the normal path can name. Rather
    /// than drop its members — which is what "a reference row needs an arena" would otherwise mean — the index mints
    /// an id for it and keeps the path here, so [`ProjectIndex::path_of`] and [`ProjectIndex::member_path`] can name
    /// it. The ids are allocated downward from the top of the range, away from the summary numbering, and the path is
    /// boxed so `path_of` can hand out a borrow that stays valid across the lookup lock; the index frees it with the
    /// arena when the session drops.
    view_paths: std::sync::Mutex<ViewFactPaths>,
}

/// The lazily minted file ids and their paths — see [`ProjectIndex::view_paths`].
#[derive(Debug, Default)]
struct ViewFactPaths {
    next: u32,
    by_path: HashMap<String, u32>,
    by_id: HashMap<u32, PathBuf>,
}

impl ViewFactPaths {
    /// The id this path was given, minting one the first time it is asked for.
    fn id_of(&mut self, path: &Path) -> u32 {
        let key = normalize(path);
        if let Some(id) = self.by_path.get(&key) {
            return *id;
        }
        if self.next == 0 {
            // The summary numbering starts at zero and grows; this starts at the top and shrinks. `u32::MAX` is not
            // used so a future sentinel has room.
            self.next = u32::MAX - 1;
        }
        let id = self.next;
        self.next = id.saturating_sub(1);
        self.by_path.insert(key, id);
        self.by_id.insert(id, path.to_path_buf());
        id
    }

    /// The id this path **was** given, without minting one — what a read-only query needs.
    fn get(&self, path: &Path) -> Option<u32> {
        self.by_path.get(&normalize(path)).copied()
    }
}

/// One entry of the synthetic fact arena — a fact a query built, and the parameter list that has no `ParamsStore`.
///
/// The list belongs to the entry rather than to the fact because `DeclFact` carries a handle, not an owned list; see
/// [`ProjectIndex`]'s `synthetic_facts` field for why this is an arena and not a second store.
#[derive(Debug)]
struct SyntheticFactEntry {
    file: FileId,
    fact: Box<DeclFact>,
    /// Shared with the result of `parameter_facts_of`: the caller gets an `Arc`, never a reference into the arena.
    parameters: Arc<[index::params::ParameterFact]>,
}

/// One entry of [`ProjectIndex::member_lists`]: the members, and **what the answer was made of**.
///
/// The contributors are the files whose facts the list holds — every member's own file. An entry is dropped when one
/// of them changes, which is the narrowest invalidation that is sound without recording which *bases* were walked:
/// a base's members are in the list and carry the base's file.
///
/// # A list with an `unlisted` base, and the generation it was built at
///
/// A gap — "this base is not declared anywhere I can see" — is a statement about the **files that have been read**, not
/// about the class, so such a list used to be remembered at all: every file that mentioned the class rebuilt it.
/// Measured on a real project: `std::vector<LuaSyntaxNode>` 1.7 ms from one file and **20 ms** from the next, twelve
/// lists built per pull and **zero hits**. Remembering it together with the **number of summaries at the time** is
/// sound instead: a file being read is exactly what can fill the gap, so an entry built at an older count is treated as
/// absent. A pull reads nothing new, so the count does not move and the entry is reused.
#[derive(Debug)]
struct CachedMemberList {
    contributors: Vec<PathBuf>,
    list: MemberList,
    read_at: usize,
}

/// How many member lists [`ProjectIndex::member_lists`] may hold before it is emptied.
///
/// A list is a few hundred [`ProjectMember`]s, each with a `DeclFact`, so an entry is tens to a hundred kilobytes and
/// this is a few tens of megabytes at worst. Cleared whole rather than evicted one at a time: the sets that matter
/// are "the classes this file mentions", which are asked together.
const MAX_CACHED_MEMBER_LISTS: usize = 96;

/// One entry of [`ProjectIndex::macro_environments`]: the answer, and **the files it was made of**.
///
/// The contributor rule is [`ProjectIndex::visibility`]'s, for the same reason: a walk's answer is a function of the
/// files it read, so a re-read of one of them invalidates precisely this entry and nothing else.
#[derive(Debug)]
struct CachedMacroWalk {
    contributors: Vec<String>,
    environment: MacroEnvironment,
}

/// One entry of [`ProjectIndex::macro_states_at`]: the state, and **the files it was made of**.
///
/// Shared by every question about that offset — the guard filter asks once per fact, and the answer is the same
/// object — so it is held behind an `Arc` rather than cloned for each caller.
#[derive(Debug)]
struct CachedMacroState {
    contributors: Vec<String>,
    state: Marked,
}

/// One header declaration in [`ProjectIndex::completion_names`] — cloned once per declaration revision, so a
/// completion's per-keystroke work is a prefix lookup instead of a visibility walk over every included file.
#[derive(Debug, Clone)]
pub(crate) struct OwnedVisibleDeclaration {
    pub file: PathBuf,
    pub fact: DeclFact,
    /// The arena entry the owned `fact` was copied from — what a [`crate::OfferedName`] row points at. Carried
    /// beside the copy for the same reason [`VisibleDeclaration::reference`] is: a fact is resolved through the
    /// index, never found again by comparing its fields.
    pub reference: FactRef,
    pub visibility: IncludeVisibility,
}

/// The sorted header snapshot of one completion root.
#[derive(Debug)]
pub(crate) struct CachedCompletionNames {
    pub revision: u64,
    pub names: Arc<Vec<OwnedVisibleDeclaration>>,
    pub contributors: HashSet<String>,
}

/// One entry of [`ProjectIndex::macro_names`] — the same shape, for the whole-name-set walk.
#[derive(Debug)]
struct CachedMacroNames {
    contributors: Vec<String>,
    names: HashSet<String>,
}

/// How many macro walks each memo may hold before it is emptied.
///
/// An environment is one name's candidates (a handful of facts) and a name set is tens of thousands of short strings,
/// so a few hundred entries is tens of megabytes at worst. Cleared whole when full, like the other memos: the sets
/// that matter are "the names this file asks about", which are asked together.
const MAX_CACHED_MACRO_WALKS: usize = 256;

/// How many per-offset macro states [`ProjectIndex::macros_at`] may hold before the map is emptied.
///
/// One per `#if` condition the guard filter asked about. A colouring pass asks about the conditions of the regions
/// its declarations are in, which is tens of files — so this bound is generous for one file and still bounds a
/// session that walks a whole project; the state itself is a macro table, so the map is kept small on purpose.
const MAX_CACHED_MACRO_STATES: usize = 256;

/// How many declaration answers [`ProjectIndex::definition_answers`] may hold before it is emptied.
///
/// A pull asks for a few dozen spellings and the whole point of the memo is that the repeats hit; the bound is
/// there so that a long-running session cannot grow it without limit, and emptying it costs one pull's lookups.
const MAX_DEFINITION_ANSWERS: usize = 4096;

/// How many guard verdicts [`ProjectIndex::a_guard_is_taken`] may hold before it is emptied.
///
/// One per guarded declaration any lookup has asked about — a few thousand on a standard-library closure, each a
/// `(path, offset, region)` and an enum.
const MAX_GUARD_ANSWERS: usize = 16_384;

mod members;

pub use members::*;

mod completions;

pub use completions::*;

mod type_of;

pub(crate) use type_of::*;

mod ctad;

pub(crate) use ctad::*;

mod deductions;

pub(crate) use deductions::*;

mod calls;

pub(crate) use calls::*;

mod aliases;

pub use aliases::*;

mod member_facts;

/// **[member_candidates] — one member name's whole overload set.**
mod member_candidates;

pub(crate) use member_candidates::member_candidates;
pub(crate) use member_facts::*;

mod bases;

pub(crate) use bases::*;

mod macro_walk;

pub(crate) use macro_walk::*;

mod macro_environment;

pub use macro_environment::*;

#[cfg(test)]
mod tests;

/// The name index against the scan it replaced: the same questions, asked of the same index, answered both ways.
///
/// The inverted index is derived data, and derived data has one failure that no ordinary test finds — it drifts
/// from what it was derived from after some particular sequence of edits. So this builds a corpus that has every
/// kind of collision (one name in many files, one name in many scopes, a name only the cooked reading declares),
/// mutates it the way a session does (forget, re-insert edited, cook, forget the cooking), and after **every**
/// step asserts that each name query equals the brute-force answer over `summaries()`.
#[cfg(test)]
mod name_index_tests;

mod substituted;

pub use substituted::*;

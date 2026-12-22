//!
//! The directory this replaces held **1 854 files / 160.6 MB** on a real project: 1 768 summaries (69 MB), 85 `.tu`
//! files (85.6 MB) and a 6 MB `sharing.bin`. Three costs came with that shape, and each is what a database removes:
//!
//! * **1 854 `open`/`read` calls before a single answer** — a cold start's first hundred milliseconds were spent
//!   finding files, not reading them.
//! * **No transactions.** A write interrupted half way left a truncated summary, and the only defence was a magic
//!   header checked on the way in.
//! * **No way to ask who references an entry.** `prune` deleted the oldest files, which is not the same question as
//!   "is this summary still reachable from a file the project has".
//!
//! # What lives here, and what does not
//!
//! ```text
//! meta          schema_version / reading_fingerprint / format_version / generation
//! files         path            -> { content, config, env, mtime, size, generation }
//! projections   content         -> zstd(names a file mentions)      — see the plan's §三之二
//! summaries     (content, config, env) -> zstd(summary bytes)
//! renderings    (content, env)  -> zstd(rendered text)
//! environments  env             -> zstd({name -> body hash})
//! macros        body hash       -> zstd(body)
//! ```
//!
//! `env` is the **projection** hash (the macros a file mentions, transitively), not the whole environment: measured
//! on MSVC's standard library, a header mentions 43–408 macro names where the toolchain defines 9 401, and the
//! definitions it does mention do not change with include order. See the plan for the arithmetic and for the
//! fallback when a projection is larger than 512 names.
//!
//! **The cache is not authoritative.** Every row here is a function of files on disk; a version mismatch deletes the
//! database and the next run rebuilds it. That is the property that makes a single file safe: there is nothing to
//! recover, only something to recompute.

use crate::FileSummary;
use crate::IndexedUnit;
use crate::RenderedUnit;
use crate::cache;
use crate::summary_codec;
use crate::unit_codec;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

/// The name of the database file inside the cache directory.
pub const DATABASE_FILE: &str = "cache.redb";

/// **What the rows mean, as a number.** A binary whose summaries changed shape bumps this, and the next open
/// deletes the file rather than reading bytes it cannot interpret.
pub const SCHEMA_VERSION: u64 = 1;

/// **How long the cache spent inside the database**, for the question the probes kept asking and could not answer:
/// why the *same* operation on the *same* cache takes 0.8 s in one run and 51 s in the next.
///
/// Every phase inside the analysis measured milliseconds in both runs, so the seconds are either in here or outside
/// the process — and a number that says "the database took 40 s of it" is the difference between the two.
///
/// Two counters, not five: a read is a `begin_read` plus a decompress, a write is a transaction, and the question is
/// which *kind* of traffic the seconds belong to. `reset` is the probe's, because a session's numbers include
/// everything before the operation it cares about.
pub mod io {
    use std::sync::atomic::{AtomicU64, Ordering};

    static READS: AtomicU64 = AtomicU64::new(0);
    static READ_NANOS: AtomicU64 = AtomicU64::new(0);
    static WRITES: AtomicU64 = AtomicU64::new(0);
    static WRITE_NANOS: AtomicU64 = AtomicU64::new(0);

    /// Reads done, nanoseconds spent in them, writes done, nanoseconds spent in them.
    pub fn statistics() -> (u64, u64, u64, u64) {
        (
            READS.load(Ordering::Relaxed),
            READ_NANOS.load(Ordering::Relaxed),
            WRITES.load(Ordering::Relaxed),
            WRITE_NANOS.load(Ordering::Relaxed),
        )
    }

    pub fn reset() {
        for counter in [&READS, &READ_NANOS, &WRITES, &WRITE_NANOS] {
            counter.store(0, Ordering::Relaxed);
        }
    }

    pub(super) fn read_done(elapsed: std::time::Duration) {
        READS.fetch_add(1, Ordering::Relaxed);
        READ_NANOS.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }

    pub(super) fn write_done(elapsed: std::time::Duration) {
        WRITES.fetch_add(1, Ordering::Relaxed);
        WRITE_NANOS.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }
}

/// A scoped timer for one database call — see [`io`].
enum Timed {
    Read(std::time::Instant),
    Write(std::time::Instant),
}

impl Timed {
    fn read() -> Self {
        Timed::Read(std::time::Instant::now())
    }

    fn write() -> Self {
        Timed::Write(std::time::Instant::now())
    }
}

impl Drop for Timed {
    fn drop(&mut self) {
        match self {
            Timed::Read(started) => io::read_done(started.elapsed()),
            Timed::Write(started) => io::write_done(started.elapsed()),
        }
    }
}

const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const FILES: TableDefinition<&str, &[u8]> = TableDefinition::new("files");
const PROJECTIONS: TableDefinition<u64, &[u8]> = TableDefinition::new("projections");
const SUMMARIES: TableDefinition<(u64, u64, u64), &[u8]> = TableDefinition::new("summaries");
/// **The cooked reading of a file** — the L2 record a warm start serves instead of rebuilding. Keyed like a summary
/// (`(content, config, env)`), because a cooked reading is a summary-shape answer: what the *program* declares of this
/// file, under one compilation context and one macro environment. See `summary_codec::encode_the_cooked_reading`.
const COOKED_READINGS: TableDefinition<(u64, u64, u64), &[u8]> =
    TableDefinition::new("cooked_readings");
/// **Which programs have had their per-file records written**, by the program's own hash.
///
/// A program read's per-file records are for the next session. Writing them costs a closure walk per file — a
/// measured **24 s of CPU for `import std;`'s 358 files** — so a later session must not repeat it when the rows are
/// already there. The marker is keyed by the program hash, which changes whenever the rendering does, so a changed
/// program is written again. It is written only after the final slice of records commits.
const PROGRAM_RECORDS: TableDefinition<u64, u64> = TableDefinition::new("program_records");
const RENDERINGS: TableDefinition<(u64, u64), &[u8]> = TableDefinition::new("renderings");
const ENVIRONMENTS: TableDefinition<u64, &[u8]> = TableDefinition::new("environments");
const MACROS: TableDefinition<u64, &[u8]> = TableDefinition::new("macros");
const UNITS: TableDefinition<u64, &[u8]> = TableDefinition::new("units");
const UNIT_INDICES: TableDefinition<u64, &[u8]> = TableDefinition::new("unit_indices");
/// **Which rendering a root produced last** — `"<context>:<root>"` to the units key.
///
/// The walk that produces that key is **63–70 ms** on the standard library's 256 files, and it is paid by every
/// session. A rendering records the walk's own file list (`RenderedUnit::walked`), so this row lets a caller go from
/// the root — which it has before the closure exists — to the rendering, and validate it against the texts of the files
/// the rendering says it was built from. A stale row is a miss, not a wrong answer.
const UNIT_ROOTS: TableDefinition<&str, u64> = TableDefinition::new("unit_roots");
/// **Where an `#include` resolved**, by the question — see `SummaryStore::include_search_key`.
///
/// A value of the empty string is an answer too: the include resolved nowhere. The key folds the spelling, the form,
/// whether it is a `#include_next`, the directory a quoted include was asked from, the include-path set and the
/// dialect, so a project whose configuration changes asks a different question instead of reading the old answer.
const INCLUDE_SEARCHES: TableDefinition<&str, &str> = TableDefinition::new("include_searches");
/// **What one file contributed to a walk**, keyed by the contribution key the walk computes — see
/// [`crate::index::walk_cache`].
///
/// It used to be a separate `<cache>/sharing.bin`, written whole at shutdown and decoded whole on every start: one
/// file whose failure mode was "the whole sharing cache is lost", and a start that paid for every entry before it
/// could answer anything. A table gives it the atomicity the rest of the cache already has. Measured on the modules
/// fixture: `sharing.bin` was **634 KB** beside a 22 MB database, so the merge is about the failure mode and the
/// startup cost rather than about disk.
const CONTRIBUTIONS: TableDefinition<u64, &[u8]> = TableDefinition::new("contributions");

const KEY_SCHEMA: &str = "schema_version";
const KEY_GENERATION: &str = "generation";
const KEY_FINGERPRINT: &str = "reading_fingerprint";

/// **Everything that decides what a summary contains** — the address of one row.
///
/// The three parts are separate rather than hashed together on purpose: `content` says which text, `config` says
/// which compiler and include directories, and `env` says which macro definitions the text was read with. A miss
/// can then say *which* of the three changed, which is the difference between a cache that can be debugged and one
/// that can only be cleared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub content: u64,
    pub config: u64,
    /// The projection hash — or, for a file whose projection exceeded the threshold, its unit's whole environment.
    pub env: u64,
}

/// One file's row: what it was, and what it was read with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileRow {
    pub content: u64,
    pub config: u64,
    pub env: u64,
    pub mtime: u64,
    pub size: u64,
    pub generation: u64,
}

impl FileRow {
    fn encode(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(48);
        for value in [
            self.content,
            self.config,
            self.env,
            self.mtime,
            self.size,
            self.generation,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<FileRow> {
        if bytes.len() < 48 {
            return None;
        }
        let mut values = [0u64; 6];
        for (index, value) in values.iter_mut().enumerate() {
            let at = index * 8;
            *value = u64::from_le_bytes(bytes[at..at + 8].try_into().ok()?);
        }
        Some(FileRow {
            content: values[0],
            config: values[1],
            env: values[2],
            mtime: values[3],
            size: values[4],
            generation: values[5],
        })
    }
}

/// What a garbage collection did — the numbers a probe prints and a test asserts on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Collected {
    pub summaries: usize,
    pub renderings: usize,
    pub projections: usize,
}

/// What the database holds, for `Session::cache_sizes` and the probes.
#[derive(Debug, Clone, Copy, Default)]
pub struct DatabaseSizes {
    pub files: usize,
    pub summaries: usize,
    pub renderings: usize,
    pub projections: usize,
    pub environments: usize,
    pub macros: usize,
    pub units: usize,
    pub unit_indices: usize,
    /// The sharing cache's rows — see [`CacheDb::put_contributions`].
    pub contributions: usize,
    pub bytes: u64,
}

#[derive(Debug)]
pub enum CacheError {
    Database(redb::Error),
    Table(redb::TableError),
    Storage(redb::StorageError),
    Transaction(redb::TransactionError),
    Commit(redb::CommitError),
    Io(std::io::Error),
    /// The bytes in a row are not what this build wrote — see [`SCHEMA_VERSION`].
    Corrupt(&'static str),
}

impl std::fmt::Display for CacheError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CacheError::Database(error) => write!(formatter, "cache database: {error}"),
            CacheError::Table(error) => write!(formatter, "cache table: {error}"),
            CacheError::Storage(error) => write!(formatter, "cache storage: {error}"),
            CacheError::Transaction(error) => write!(formatter, "cache transaction: {error}"),
            CacheError::Commit(error) => write!(formatter, "cache commit: {error}"),
            CacheError::Io(error) => write!(formatter, "cache io: {error}"),
            CacheError::Corrupt(what) => write!(formatter, "cache row is corrupt: {what}"),
        }
    }
}

impl std::error::Error for CacheError {}

impl From<redb::DatabaseError> for CacheError {
    fn from(error: redb::DatabaseError) -> Self {
        CacheError::Database(error.into())
    }
}
impl From<redb::Error> for CacheError {
    fn from(error: redb::Error) -> Self {
        CacheError::Database(error)
    }
}
impl From<redb::TableError> for CacheError {
    fn from(error: redb::TableError) -> Self {
        CacheError::Table(error)
    }
}
impl From<redb::StorageError> for CacheError {
    fn from(error: redb::StorageError) -> Self {
        CacheError::Storage(error)
    }
}
impl From<redb::TransactionError> for CacheError {
    fn from(error: redb::TransactionError) -> Self {
        CacheError::Transaction(error)
    }
}
impl From<redb::CommitError> for CacheError {
    fn from(error: redb::CommitError) -> Self {
        CacheError::Commit(error)
    }
}
impl From<std::io::Error> for CacheError {
    fn from(error: std::io::Error) -> Self {
        CacheError::Io(error)
    }
}

type Result<T> = std::result::Result<T, CacheError>;

/// **How much of the cache file redb may keep in memory.**
///
/// redb's own default is **1 GiB**, and the server was paying it: measured on `test_cpp/src/containers.cpp`,
/// opening that one file and asking nothing took private bytes from 254 MB to **2 553 MB in 55 s**, while every
/// table the session *reports* stayed near 40 MB. Most of that difference was this cache — the pump writes a
/// summary per closure file and a cooked reading per cook, and redb holds the pages it touched. 64 MB is enough
/// for the hot meta and summary pages of a project index and does not scale with the closure's size.
const CACHE_DB_BYTES: usize = 64 * 1024 * 1024;

/// **Open the cache file with a bounded page cache** — see [`CACHE_DB_BYTES`] for the measurement.
fn open_a_database(path: &Path) -> std::result::Result<Database, redb::DatabaseError> {
    redb::Builder::new()
        .set_cache_size(CACHE_DB_BYTES)
        .create(path)
}
/// **One embedded database, one open handle, one writer at a time.**
///
/// redb's MVCC is the reason for the shape: a transaction is a scope, readers never wait for the writer, and a
/// `commit` is the only durability point. Every method here opens the transaction it needs and returns, so no lock
/// outlives a call and a query that reads two rows cannot deadlock against a slice that writes one.
pub struct CacheDb {
    database: Database,
    /// The directory the cache lives in — what a log line prints, and what a second database beside the server's
    /// shares.
    directory: PathBuf,
    /// **The file itself.** [`DATABASE_FILE`] unless a caller asked for another name: a tool that indexes a project
    /// for its own questions must not write into the server's database, because the two would then invalidate each
    /// other's `generation` and evict rows the other is using. See `CacheDb::open_named`.
    file: PathBuf,
}

impl CacheDb {
    /// Open (or create) the database in `directory`, deleting it when its version does not match this build.
    ///
    /// The deletion is deliberate and safe: everything here is recomputable from the files on disk, so a schema this
    /// binary cannot read is a schema to throw away rather than migrate. `reading_fingerprint` covers changes to the
    /// *readers* (the summary codec's meaning), which `SCHEMA_VERSION` cannot see because they do not change the
    /// table layout.
    pub fn open(directory: &Path, reading_fingerprint: u64) -> Result<CacheDb> {
        CacheDb::open_named(directory, DATABASE_FILE, reading_fingerprint)
    }

    /// **[`CacheDb::open`] in a file of the caller's naming** — the second database a tool keeps beside the server's.
    ///
    /// The directory is shared (it is the project's cache directory, and it travels with the checkout); the **file** is
    /// what says whose rows these are. A schema or fingerprint mismatch in a named database deletes that file and no
    /// other.
    pub fn open_named(
        directory: &Path,
        file_name: &str,
        reading_fingerprint: u64,
    ) -> Result<CacheDb> {
        std::fs::create_dir_all(directory)?;
        let path = directory.join(file_name);

        let want_schema = SCHEMA_VERSION.to_le_bytes();
        let want_fingerprint = reading_fingerprint.to_le_bytes();

        let mut database = match open_a_database(&path) {
            Ok(database) => database,
            Err(_) => {
                // A file that cannot even be opened as a database is a file to replace.
                let _ = std::fs::remove_file(&path);
                open_a_database(&path)?
            }
        };

        let reusable = {
            let read = database.begin_read()?;
            let table = read.open_table(META);
            match table {
                Ok(table) => {
                    let schema = table
                        .get(KEY_SCHEMA)
                        .ok()
                        .flatten()
                        .map(|value| value.value().to_vec());
                    let fingerprint = table
                        .get(KEY_FINGERPRINT)
                        .ok()
                        .flatten()
                        .map(|value| value.value().to_vec());
                    schema.as_deref() == Some(&want_schema[..])
                        && fingerprint.as_deref() == Some(&want_fingerprint[..])
                }
                // A database with no `meta` is new, not broken: the write below creates it.
                Err(redb::TableError::TableDoesNotExist(_)) => true,
                Err(error) => return Err(error.into()),
            }
        };

        if !reusable {
            // Close the handle before deleting: Windows will not unlink an open file.
            drop(database);
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
            }
            database = Database::create(&path)?;
        }

        let write = database.begin_write()?;
        {
            let mut meta = write.open_table(META)?;
            meta.insert(KEY_SCHEMA, &want_schema[..])?;
            meta.insert(KEY_FINGERPRINT, &want_fingerprint[..])?;
            if meta.get(KEY_GENERATION)?.is_none() {
                meta.insert(KEY_GENERATION, &0u64.to_le_bytes()[..])?;
            }
            // Creating the tables up front keeps every later write free of "does it exist yet".
            write.open_table(FILES)?;
            write.open_table(PROJECTIONS)?;
            write.open_table(SUMMARIES)?;
            write.open_table(RENDERINGS)?;
            write.open_table(ENVIRONMENTS)?;
            write.open_table(MACROS)?;
            write.open_table(UNITS)?;
            write.open_table(UNIT_INDICES)?;
            write.open_table(CONTRIBUTIONS)?;
            write.open_table(COOKED_READINGS)?;
            write.open_table(PROGRAM_RECORDS)?;
        }
        write.commit()?;

        Ok(CacheDb {
            database,
            directory: directory.to_path_buf(),
            file: path,
        })
    }

    /// Where this database lives, for a log line that says which cache was used.
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    // ---- generations -------------------------------------------------------------------------------

    /// The generation a write belongs to — bumped once per session, so a collection can tell this run's rows from
    /// the previous run's.
    pub fn generation(&self) -> Result<u64> {
        let read = self.database.begin_read()?;
        let meta = read.open_table(META)?;
        Ok(meta
            .get(KEY_GENERATION)?
            .map(|value| {
                let mut bytes = [0u8; 8];
                let value = value.value();
                let length = value.len().min(8);
                bytes[..length].copy_from_slice(&value[..length]);
                u64::from_le_bytes(bytes)
            })
            .unwrap_or(0))
    }

    /// Start a new generation, and answer it. Called once when a session opens its cache.
    pub fn begin_generation(&self) -> Result<u64> {
        let _timed = Timed::write();
        let write = self.database.begin_write()?;
        let next = {
            let mut meta = write.open_table(META)?;
            let current = meta
                .get(KEY_GENERATION)?
                .map(|value| {
                    let mut bytes = [0u8; 8];
                    let value = value.value();
                    let length = value.len().min(8);
                    bytes[..length].copy_from_slice(&value[..length]);
                    u64::from_le_bytes(bytes)
                })
                .unwrap_or(0);
            let next = current + 1;
            meta.insert(KEY_GENERATION, &next.to_le_bytes()[..])?;
            next
        };
        write.commit()?;
        Ok(next)
    }

    // ---- files -------------------------------------------------------------------------------------

    /// Record what a file is, and what it was read with.
    pub fn put_file(&self, path: &Path, row: FileRow) -> Result<()> {
        let _timed = Timed::write();
        let key = normalise(path);
        let write = self.database.begin_write()?;
        {
            let mut files = write.open_table(FILES)?;
            files.insert(&key[..], &row.encode()[..])?;
        }
        write.commit()?;
        Ok(())
    }

    /// What the last run recorded for a file, without opening it.
    pub fn file(&self, path: &Path) -> Result<Option<FileRow>> {
        let _timed = Timed::read();
        let key = normalise(path);
        let read = self.database.begin_read()?;
        let files = read.open_table(FILES)?;
        let Some(value) = files.get(&key[..])? else {
            return Ok(None);
        };
        Ok(FileRow::decode(value.value()))
    }

    // ---- summaries ---------------------------------------------------------------------------------

    /// The summary bytes for a key, decompressed. `None` is a miss, and a miss is never an error.
    pub fn summary(&self, key: CacheKey) -> Result<Option<Vec<u8>>> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let summaries = read.open_table(SUMMARIES)?;
        let Some(value) = summaries.get((key.content, key.config, key.env))? else {
            return Ok(None);
        };
        Ok(Some(decompress(value.value())?))
    }

    /// Store a summary. The caller's bytes are compressed here, once, and the write is one transaction.
    pub fn put_summary(&self, key: CacheKey, bytes: &[u8]) -> Result<()> {
        let _timed = Timed::write();
        let packed = compress(bytes);
        let write = self.database.begin_write()?;
        {
            let mut summaries = write.open_table(SUMMARIES)?;
            summaries.insert((key.content, key.config, key.env), &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    /// **Summaries and file rows in one transaction.** The two belong together: a summary no `files` row references
    /// is exactly what a collection deletes, so a batch that wrote only half of the pair would create garbage on
    /// every commit — and a slice writes both.
    pub fn put_rows(
        &self,
        summaries: &[(CacheKey, Vec<u8>)],
        files: &[(String, FileRow)],
    ) -> Result<()> {
        let _timed = Timed::write();
        if summaries.is_empty() && files.is_empty() {
            return Ok(());
        }
        let packed = summaries
            .iter()
            .zip(compress_many(
                summaries.iter().map(|(_, bytes)| bytes.as_slice()),
            ))
            .map(|((key, _), bytes)| ((key.content, key.config, key.env), bytes))
            .collect::<Vec<_>>();
        let rows: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|(path, row)| (normalise(Path::new(path)), row.encode()))
            .collect();

        let write = self.database.begin_write()?;
        {
            let mut table = write.open_table(SUMMARIES)?;
            for (key, bytes) in &packed {
                table.insert(*key, &bytes[..])?;
            }
        }
        {
            let mut table = write.open_table(FILES)?;
            for (path, bytes) in &rows {
                table.insert(&path[..], &bytes[..])?;
            }
        }
        write.commit()?;
        Ok(())
    }

    /// **Write many summaries in one transaction.** Measured on the project's own file cache: 1 768 single-row
    /// writes took **8.2 s** (4.6 ms each, almost all of it transaction overhead), and the same rows written
    /// together take well under a tenth of that. A cold build writes thousands of rows, so this is the shape the
    /// pump should use rather than a nicety.
    pub fn put_summaries(&self, rows: &[(CacheKey, Vec<u8>)]) -> Result<()> {
        let _timed = Timed::write();
        if rows.is_empty() {
            return Ok(());
        }
        let packed = rows
            .iter()
            .zip(compress_many(
                rows.iter().map(|(_, bytes)| bytes.as_slice()),
            ))
            .map(|((key, _), bytes)| ((key.content, key.config, key.env), bytes))
            .collect::<Vec<_>>();
        let write = self.database.begin_write()?;
        {
            let mut summaries = write.open_table(SUMMARIES)?;
            for (key, bytes) in &packed {
                summaries.insert(*key, &bytes[..])?;
            }
        }
        write.commit()?;
        Ok(())
    }

    // ---- renderings --------------------------------------------------------------------------------

    /// The rendered text of a file under one environment — what a translation unit is built from.
    pub fn rendering(&self, content: u64, env: u64) -> Result<Option<String>> {
        let read = self.database.begin_read()?;
        let renderings = read.open_table(RENDERINGS)?;
        let Some(value) = renderings.get((content, env))? else {
            return Ok(None);
        };
        Ok(Some(
            String::from_utf8_lossy(&decompress(value.value())?).into_owned(),
        ))
    }

    /// The cooked reading stored for one key — see [`COOKED_READINGS`].
    pub fn cooked_reading(&self, key: CacheKey) -> Result<Option<Vec<u8>>> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let cooked = read.open_table(COOKED_READINGS)?;
        let Some(value) = cooked.get((key.content, key.config, key.env))? else {
            return Ok(None);
        };
        Ok(Some(decompress(value.value())?))
    }

    /// Store a cooked reading. Compressed here, once, like a summary — the two are the same order of bytes.
    pub fn put_cooked_reading(&self, key: CacheKey, bytes: &[u8]) -> Result<()> {
        let _timed = Timed::write();
        let packed = compress(bytes);
        let write = self.database.begin_write()?;
        {
            let mut cooked = write.open_table(COOKED_READINGS)?;
            cooked.insert((key.content, key.config, key.env), &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    /// **Many cooked readings in one transaction.** A program read commits up to hundreds of per-file records; one
    /// redb commit per record was the dominant cost of persisting them. One `Compressor` is reused across the rows,
    /// like the summary batches, instead of creating a zstd context per file.
    pub fn put_cooked_readings(&self, rows: &[(CacheKey, Vec<u8>)]) -> Result<()> {
        let _timed = Timed::write();
        if rows.is_empty() {
            return Ok(());
        }
        let packed = compress_many(rows.iter().map(|(_, bytes)| bytes.as_slice()));
        let write = self.database.begin_write()?;
        {
            let mut cooked = write.open_table(COOKED_READINGS)?;
            for ((key, _), bytes) in rows.iter().zip(&packed) {
                cooked.insert((key.content, key.config, key.env), &bytes[..])?;
            }
        }
        write.commit()?;
        Ok(())
    }

    /// **Has a program's per-file record warming already completed?** — see [`PROGRAM_RECORDS`].
    pub fn program_records_done(&self, program: u64) -> Result<bool> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let records = read.open_table(PROGRAM_RECORDS)?;
        Ok(records.get(program)?.is_some())
    }

    /// **Record that every per-file record of a program is on disk.** Written after the final slice commits.
    pub fn set_program_records_done(&self, program: u64) -> Result<()> {
        let _timed = Timed::write();
        let write = self.database.begin_write()?;
        {
            let mut records = write.open_table(PROGRAM_RECORDS)?;
            records.insert(program, 1u64)?;
        }
        write.commit()?;
        Ok(())
    }

    pub fn put_rendering(&self, content: u64, env: u64, text: &str) -> Result<()> {
        let packed = compress(text.as_bytes());
        let write = self.database.begin_write()?;
        {
            let mut renderings = write.open_table(RENDERINGS)?;
            renderings.insert((content, env), &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    // ---- projections -------------------------------------------------------------------------------

    /// The macro names a file mentions — the lexical half of the projection, and the half that does not depend on
    /// any environment, so it is stored once per content and reused across every root.
    pub fn projection(&self, content: u64) -> Result<Option<Vec<String>>> {
        let read = self.database.begin_read()?;
        let projections = read.open_table(PROJECTIONS)?;
        let Some(value) = projections.get(content)? else {
            return Ok(None);
        };
        let bytes = decompress(value.value())?;
        Ok(Some(
            bytes
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(|name| String::from_utf8_lossy(name).into_owned())
                .collect(),
        ))
    }

    pub fn put_projection(&self, content: u64, names: &[String]) -> Result<()> {
        let mut joined = Vec::new();
        for name in names {
            joined.extend_from_slice(name.as_bytes());
            joined.push(0);
        }
        let packed = compress(&joined);
        let write = self.database.begin_write()?;
        {
            let mut projections = write.open_table(PROJECTIONS)?;
            projections.insert(content, &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    // ---- units -------------------------------------------------------------------------------------

    /// **One translation unit's rendering**, by the key `Session::render_the_unit` computes over the closure — see
    /// [`crate::unit_codec`]. Stored compressed like the rest: the record is about 20 bytes per token of a program,
    /// and a real one is 14 MB before zstd.
    pub fn unit(&self, key: u64) -> Result<Option<RenderedUnit>> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let units = read.open_table(UNITS)?;
        let Some(value) = units.get(key)? else {
            return Ok(None);
        };
        let bytes = decompress(value.value())?;
        Ok(unit_codec::decode(&bytes).ok())
    }

    pub fn put_unit(&self, key: u64, unit: &RenderedUnit) -> Result<()> {
        let _timed = Timed::write();
        let packed = compress(&unit_codec::encode(unit));
        let write = self.database.begin_write()?;
        {
            let mut units = write.open_table(UNITS)?;
            write.open_table(UNIT_INDICES)?;
            units.insert(key, &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    /// **Where an `#include` resolved**, by the question — see [`INCLUDE_SEARCHES`].
    pub fn include_search(&self, key: &str) -> Result<Option<String>> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let table = read.open_table(INCLUDE_SEARCHES)?;
        Ok(table.get(key)?.map(|value| value.value().to_string()))
    }

    pub fn put_include_search(&self, key: &str, answer: &str) -> Result<()> {
        let _timed = Timed::write();
        let write = self.database.begin_write()?;
        {
            let mut table = write.open_table(INCLUDE_SEARCHES)?;
            table.insert(key, answer)?;
        }
        write.commit()?;
        Ok(())
    }

    /// **Which rendering this root produced last** — see [`UNIT_ROOTS`].
    pub fn unit_root(&self, root: &str) -> Result<Option<u64>> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let table = read.open_table(UNIT_ROOTS)?;
        Ok(table.get(root)?.map(|value| value.value()))
    }

    pub fn put_unit_root(&self, root: &str, units_key: u64) -> Result<()> {
        let _timed = Timed::write();
        let write = self.database.begin_write()?;
        {
            let mut table = write.open_table(UNIT_ROOTS)?;
            table.insert(root, units_key)?;
        }
        write.commit()?;
        Ok(())
    }

    /// **A unit's facts**, by the hash of the rendering they were read from — see
    /// [`crate::unit_codec::encode_indexed_unit`].
    ///
    /// This is the half of a unit read that costs the most (the sweep is ≈3.8 s of a 4.4 s read) and the half that is
    /// a pure function of the text, so it is the one worth keeping.
    pub fn indexed_unit(&self, program: u64) -> Result<Option<IndexedUnit>> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let table = read.open_table(UNIT_INDICES)?;
        let Some(value) = table.get(program)? else {
            return Ok(None);
        };
        let bytes = decompress(value.value())?;
        match unit_codec::decode_indexed_unit(&bytes) {
            Ok(unit) => Ok(Some(unit)),
            Err(error) => {
                log::warn!("program {program}: its stored facts could not be decoded: {error:?}");
                Ok(None)
            }
        }
    }

    pub fn put_indexed_unit(&self, program: u64, unit: &IndexedUnit) -> Result<()> {
        let _timed = Timed::write();
        let packed = compress(&unit_codec::encode_indexed_unit(unit));
        let write = self.database.begin_write()?;
        {
            let mut table = write.open_table(UNIT_INDICES)?;
            table.insert(program, &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    // ---- contributions -----------------------------------------------------------------------------

    /// **Every walk contribution, in one transaction** — the sharing cache, in the database rather than in a
    /// `sharing.bin` beside it.
    ///
    /// The bytes are [`crate::index::walk_cache_codec::encode`]'s, so this table has no opinion about their shape: a
    /// contribution that cannot be decoded is a miss, which is the same rule the summaries follow.
    pub fn put_contributions(&self, entries: &[(u64, Vec<u8>)]) -> Result<usize> {
        let _timed = Timed::write();
        let write = self.database.begin_write()?;
        let written;
        {
            let mut table = write.open_table(CONTRIBUTIONS)?;
            for (key, bytes) in entries {
                table.insert(*key, &bytes[..])?;
            }
            written = entries.len();
        }
        write.commit()?;
        Ok(written)
    }

    /// What the previous run left. `Ok(vec![])` is a cold start, not an error — the walk is correct without it.
    pub fn contributions(&self) -> Result<Vec<(u64, Vec<u8>)>> {
        let _timed = Timed::read();
        let read = self.database.begin_read()?;
        let table = read.open_table(CONTRIBUTIONS)?;
        let mut entries: Vec<(u64, Vec<u8>)> = Vec::new();
        for entry in table.iter()? {
            let (key, value) = entry?;
            entries.push((key.value(), value.value().to_vec()));
        }
        Ok(entries)
    }

    /// How many contributions the table holds, for a cache report.
    pub fn contribution_count(&self) -> usize {
        let count = || -> Result<usize> {
            let read = self.database.begin_read()?;
            let table = read.open_table(CONTRIBUTIONS)?;
            Ok(table.len()? as usize)
        };
        count().unwrap_or(0)
    }

    // ---- environments and macros -------------------------------------------------------------------

    pub fn put_environment(&self, env: u64, bytes: &[u8]) -> Result<()> {
        let packed = compress(bytes);
        let write = self.database.begin_write()?;
        {
            let mut environments = write.open_table(ENVIRONMENTS)?;
            environments.insert(env, &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    pub fn put_macro(&self, body_hash: u64, body: &str) -> Result<()> {
        let packed = compress(body.as_bytes());
        let write = self.database.begin_write()?;
        {
            let mut macros = write.open_table(MACROS)?;
            write.open_table(UNITS)?;
            write.open_table(UNIT_INDICES)?;
            macros.insert(body_hash, &packed[..])?;
        }
        write.commit()?;
        Ok(())
    }

    // ---- collection --------------------------------------------------------------------------------

    /// **Delete what no file row references.** The question the directory tree could not answer: a summary is worth
    /// keeping exactly when some file still says it was read that way.
    ///
    /// Rows are gathered first and deleted after, because redb will not let a table be mutated while it is being
    /// iterated — and because a delete set built from a consistent snapshot is the only one whose counts a test can
    /// assert on.
    pub fn collect(&self) -> Result<Collected> {
        let (live_summaries, live_contents) = {
            let read = self.database.begin_read()?;
            let files = read.open_table(FILES)?;
            // **Live by (content, config), not by the environment.** A file has more than one reading now — the
            // unrefined one from indexing and the refined one the second pass stored — and both are readings of the
            // same `(content, config)`. The exact-triple set deleted whichever of the two the file row did not name:
            // measured as the two ways the refinement cache failed, `not stored` when the row kept `env: 0` and `Built`
            // when it kept the fingerprint.
            let mut summaries: HashSet<(u64, u64)> = HashSet::new();
            let mut contents: HashSet<u64> = HashSet::new();
            for entry in files.iter()? {
                let (_, value) = entry?;
                let Some(row) = FileRow::decode(value.value()) else {
                    continue;
                };
                summaries.insert((row.content, row.config));
                contents.insert(row.content);
            }
            (summaries, contents)
        };

        // **Nothing referenced means nothing to collect.** The first run has no `files` rows yet — the store
        // writes summaries before it records what they belong to — and a collection that read that as "every
        // summary is garbage" would empty a database that had just been filled. A collection is only meaningful
        // once some file says what it is, and this is the guard that makes the difference a rule rather than an
        // accident of ordering.
        if live_summaries.is_empty() && live_contents.is_empty() {
            return Ok(Collected::default());
        }

        let mut collected = Collected::default();
        let write = self.database.begin_write()?;
        {
            let mut summaries = write.open_table(SUMMARIES)?;
            let dead: Vec<(u64, u64, u64)> = summaries
                .iter()?
                .filter_map(|entry| entry.ok().map(|(key, _)| key.value()))
                .filter(|key| !live_summaries.contains(&(key.0, key.1)))
                .collect();
            for key in dead {
                summaries.remove(key)?;
                collected.summaries += 1;
            }
        }
        {
            let mut renderings = write.open_table(RENDERINGS)?;
            let dead: Vec<(u64, u64)> = renderings
                .iter()?
                .filter_map(|entry| entry.ok().map(|(key, _)| key.value()))
                .filter(|key| !live_contents.contains(&key.0))
                .collect();
            for key in dead {
                renderings.remove(key)?;
                collected.renderings += 1;
            }
        }
        {
            let mut projections = write.open_table(PROJECTIONS)?;
            let dead: Vec<u64> = projections
                .iter()?
                .filter_map(|entry| entry.ok().map(|(key, _)| key.value()))
                .filter(|key| !live_contents.contains(key))
                .collect();
            for key in dead {
                projections.remove(key)?;
                collected.projections += 1;
            }
        }
        write.commit()?;
        Ok(collected)
    }

    /// **Give the bytes back to the filesystem.** redb does not shrink its file when rows are deleted — measured, a
    /// collection left the database **larger** than before it (16.6 MB → 24.6 MB). Compaction rewrites the live
    /// pages, so it belongs to the idle step next to [`CacheDb::collect`], never to a query.
    pub fn compact(&mut self) -> Result<bool> {
        self.database
            .compact()
            .map_err(|error| CacheError::Io(std::io::Error::other(error)))
    }

    /// How many rows each table holds, and how large the file is — the numbers a probe prints.
    pub fn sizes(&self) -> Result<DatabaseSizes> {
        let read = self.database.begin_read()?;
        let count = |length: usize| length;
        Ok(DatabaseSizes {
            files: count(read.open_table(FILES)?.len()? as usize),
            summaries: count(read.open_table(SUMMARIES)?.len()? as usize),
            renderings: count(read.open_table(RENDERINGS)?.len()? as usize),
            projections: count(read.open_table(PROJECTIONS)?.len()? as usize),
            environments: count(read.open_table(ENVIRONMENTS)?.len()? as usize),
            macros: count(read.open_table(MACROS)?.len()? as usize),
            units: count(read.open_table(UNITS)?.len()? as usize),
            unit_indices: count(read.open_table(UNIT_INDICES)?.len()? as usize),
            contributions: count(read.open_table(CONTRIBUTIONS)?.len()? as usize),
            bytes: std::fs::metadata(&self.file)
                .map(|metadata| metadata.len())
                .unwrap_or(0),
        })
    }
}

/// **The summary cache as the store uses it**: a database, plus the batch a slice is still holding.
///
/// The batch is the reason this type exists at all. Measured on the project's own 1 768 summaries: one transaction
/// per row cost **8.2 s**, and the same rows in one transaction **0.97 s** — so a caller writing a slice's worth of
/// summaries must not be handed a per-row `put`. The buffer flushes when it is full and when the store says so
/// (`Session` does, at the end of a slice), and a half-full buffer loses nothing that is not recomputable.
///
/// # One handle per directory, process-wide
///
/// A database file has one writer, and a process that opened it twice would be two writers of the same rows with two
/// buffers — a summary written by one store would be invisible to the other until either flushed. Measured as seven
/// failing tests, each of the shape "write with one store, read with the next". [`shared`] is the answer: the second
/// caller gets the same handle, and therefore the same batch.
pub struct SummaryCache {
    database: CacheDb,
    /// **The rows a slice is still holding.** The mutex covers only moving bytes and checking membership, never
    /// compression or a database transaction: a query for a summary this process wrote must not wait for a disk
    /// commit. The batch currently being committed stays visible through [`PendingSummaries::flushing`].
    pending: std::sync::Mutex<PendingSummaries>,
    /// One compression and redb transaction at a time. It is a different lock from `pending`, so `summary()` can
    /// still read the in-flight batch while the writer is busy.
    flush_gate: std::sync::Mutex<()>,
}

/// The buffered half of [`SummaryCache`] and the batch currently being written by a flush.
#[derive(Default)]
struct PendingSummaries {
    buffered: SummaryBatch,
    /// **Readable while the database is being written.** `flush` moves a batch here under the pending lock, then
    /// drops that lock before compressing or committing; a query missing it in `buffered` must still find it here
    /// rather than fall through to the old database row.
    flushing: Option<std::sync::Arc<SummaryBatch>>,
}

#[derive(Default)]
struct SummaryBatch {
    summaries: Vec<(CacheKey, Vec<u8>)>,
    files: Vec<(String, FileRow)>,
}

impl SummaryBatch {
    fn is_empty(&self) -> bool {
        self.summaries.is_empty() && self.files.is_empty()
    }
}

impl PendingSummaries {
    /// The newest summary for `key` among rows this process has written but not yet finished committing.
    fn summary_bytes(&self, key: CacheKey) -> Option<Vec<u8>> {
        let from_buffered = self
            .buffered
            .summaries
            .iter()
            .rev()
            .find(|(held, _)| *held == key)
            .map(|(_, bytes)| bytes.clone());
        from_buffered.or_else(|| {
            self.flushing.as_ref().and_then(|batch| {
                batch
                    .summaries
                    .iter()
                    .rev()
                    .find(|(held, _)| *held == key)
                    .map(|(_, bytes)| bytes.clone())
            })
        })
    }

    /// Move the buffer into the visible in-flight slot. The caller has `flush_gate`, is about to perform the one
    /// database transaction, and must call [`PendingSummaries::finish_flush`] afterwards.
    fn start_flush(&mut self) -> Option<std::sync::Arc<SummaryBatch>> {
        if self.buffered.is_empty() {
            return None;
        }
        let batch = std::sync::Arc::new(std::mem::take(&mut self.buffered));
        self.flushing = Some(std::sync::Arc::clone(&batch));
        Some(batch)
    }

    fn finish_flush(&mut self) {
        self.flushing = None;
    }
}

/// How many rows one transaction takes — the wave sizes this store writes in are 8–32, and the measured cost of a
/// commit at that size is noise next to the parse it follows.
const BATCH: usize = 32;

/// **One cache file's opening coordination.** The map lock is held only to find this slot; a thread that opens the
/// database owns the slot's `opening` flag while every other caller waits on `ready` — so redb's disk I/O never
/// runs under the process-wide table lock. A ready entry is weak, so closing the last store still releases the
/// database and buffers.
#[derive(Default)]
struct SharedHandle {
    state: std::sync::Mutex<SharedHandleState>,
    ready: std::sync::Condvar,
}

#[derive(Default)]
struct SharedHandleState {
    opening: bool,
    handle: Option<std::sync::Weak<SummaryCache>>,
}

/// **The handle-coordination slots, by directory and file.** See the note on [`SummaryCache`]: two live stores
/// over one cache must share one handle, or a summary written through one is invisible to the other until a flush.
fn open_handles()
-> &'static std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<SharedHandle>>> {
    static HANDLES: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<SharedHandle>>>,
    > = std::sync::OnceLock::new();
    HANDLES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// **The one live handle for a cache file**, opened on first use — see [`CacheDb::open_named`].
///
/// The handle table is keyed by **directory and file**, because two databases can live in one directory and two
/// handles on one file is the bug this function exists to prevent.
pub fn shared_named(
    directory: &Path,
    file_name: &str,
    reading_fingerprint: u64,
) -> Option<std::sync::Arc<SummaryCache>> {
    // **Lexically, not canonically**: the first caller may be holding a directory that does not exist yet, so
    // `canonicalize` would fail for it and succeed for the next caller — which is exactly the two-handles bug this
    // function exists to prevent (measured as twenty failing tests, each asking the same question with two stores).
    let key = format!(
        "{}/{}",
        directory.to_string_lossy().to_lowercase(),
        file_name
    );
    let slot = {
        let Ok(mut handles) = open_handles().lock() else {
            return None;
        };
        std::sync::Arc::clone(
            handles
                .entry(key)
                .or_insert_with(|| std::sync::Arc::new(SharedHandle::default())),
        )
    };
    // **The table lock is already gone here.** One caller opens while the others sleep on this slot's condvar.
    let mut state = slot
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    loop {
        if let Some(weak) = &state.handle {
            if let Some(handle) = weak.upgrade() {
                return Some(handle);
            }
            state.handle = None;
        }
        if state.opening {
            state = slot
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            continue;
        }
        state.opening = true;
        break;
    }
    drop(state);
    let opened = SummaryCache::open_named(directory, file_name, reading_fingerprint);
    let mut state = slot
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.opening = false;
    let result = opened.map(|cache| {
        let handle = std::sync::Arc::new(cache);
        state.handle = Some(std::sync::Arc::downgrade(&handle));
        handle
    });
    slot.ready.notify_all();
    result
}

impl SummaryCache {
    /// Open the database in a file of the caller's naming — see [`CacheDb::open_named`].
    pub fn open_named(
        directory: &Path,
        file_name: &str,
        reading_fingerprint: u64,
    ) -> Option<SummaryCache> {
        match CacheDb::open_named(directory, file_name, reading_fingerprint) {
            Ok(database) => Some(SummaryCache {
                database,
                pending: std::sync::Mutex::new(PendingSummaries::default()),
                flush_gate: std::sync::Mutex::new(()),
            }),
            Err(error) => {
                log::warn!("the summary database could not be opened: {error}");
                None
            }
        }
    }

    /// **The cooked reading for a key**, decoded — see `CacheDb::cooked_reading`.
    ///
    /// A miss is `None` and never an error: a parent that stored the refinement before this table existed has a
    /// summary and no cooked reading, which is a file the pass rebuilds (`SummaryStore::take_the_stored_refinements`).
    pub fn cooked_reading(&self, key: CacheKey) -> Option<Vec<u8>> {
        self.database.cooked_reading(key).ok().flatten()
    }

    /// **Write a cooked reading.** Through the database directly, unlike summaries: a cooked reading is written once
    /// per refinement and read by the *next* start, so the in-process buffer the summaries need has nothing to add.
    pub fn put_cooked_reading(&self, key: CacheKey, bytes: &[u8]) {
        if let Err(error) = self.database.put_cooked_reading(key, bytes) {
            log::debug!("a cooked reading was not stored: {error}");
        }
    }

    /// **Write many cooked readings in one transaction** — see [`CacheDb::put_cooked_readings`].
    pub fn put_cooked_readings(&self, rows: &[(CacheKey, Vec<u8>)]) -> Result<()> {
        self.database.put_cooked_readings(rows)
    }

    /// **Has a program's per-file record warming completed?** — see [`CacheDb::program_records_done`].
    pub fn program_records_done(&self, program: u64) -> bool {
        self.database.program_records_done(program).unwrap_or(false)
    }

    /// **Mark a program's per-file records complete** — see [`CacheDb::set_program_records_done`].
    pub fn set_program_records_done(&self, program: u64) {
        if let Err(error) = self.database.set_program_records_done(program) {
            log::debug!("program record completion was not stored: {error}");
        }
    }

    /// The summary for a key, decoded. A miss is `None` and never an error.
    ///
    /// **The batch is read before the database**, because a summary that has been written but not yet committed is
    /// still a summary this process must answer with: a query for a file the pump has just read would otherwise
    /// re-parse it — and the store's own tests are exactly that question asked with two stores, where the answer was
    /// twenty failures until the buffer became readable.
    pub fn summary(&self, key: cache::SummaryKey) -> Option<FileSummary> {
        // **The environment is part of the key, and it was not.** A reading refined under one environment and one
        // taken from the file's own text are two different answers (`_STD` is `::std::` under one and a plain name
        // under the other); with `env: 0` the second overwrote the first, which is why the second pass could not store
        // what it built. `SummaryKey::env_hash` is 0 exactly when a reading claims no environment.
        let cache_key = CacheKey {
            content: key.content_hash,
            config: key.context_hash,
            env: key.env_hash,
        };
        let buffered = self
            .pending
            .lock()
            .ok()
            .and_then(|pending| pending.summary_bytes(cache_key));
        let bytes = match buffered {
            Some(bytes) => bytes,
            None => self.database.summary(cache_key).ok().flatten()?,
        };
        match summary_codec::decode(&bytes) {
            Ok(summary) => Some(summary),
            Err(error) => {
                log::debug!("a stored summary could not be decoded: {error}");
                None
            }
        }
    }

    /// Buffer a summary, and commit the batch when it is full.
    pub fn put(&self, key: cache::SummaryKey, summary: &FileSummary) {
        let bytes = summary_codec::encode(summary);
        let cache_key = CacheKey {
            content: key.content_hash,
            config: key.context_hash,
            env: key.env_hash,
        };
        let full = {
            let Ok(mut pending) = self.pending.lock() else {
                return;
            };
            pending.buffered.summaries.push((cache_key, bytes));
            pending.buffered.summaries.len() >= BATCH
        };
        if full {
            self.flush();
        }
    }

    /// **Record what a file is**, so a collection can ask whether a summary is still reachable — and so a later
    /// start can compare `content` without reading the file.
    pub fn note_file(&self, path: &Path, content: u64, config: u64, env: u64, generation: u64) {
        let (mtime, size) = std::fs::metadata(path)
            .map(|metadata| {
                let mtime = metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|since| since.as_millis() as u64)
                    .unwrap_or(0);
                (mtime, metadata.len())
            })
            .unwrap_or((0, 0));
        let row = FileRow {
            content,
            config,
            env,
            mtime,
            size,
            generation,
        };
        let full = {
            let Ok(mut pending) = self.pending.lock() else {
                return;
            };
            pending
                .buffered
                .files
                .push((path.to_string_lossy().to_string(), row));
            pending.buffered.summaries.len() + pending.buffered.files.len() >= BATCH
        };
        if full {
            self.flush();
        }
    }

    /// Commit whatever the buffer holds — the end of a slice.
    pub fn flush(&self) {
        // **The gate serializes writers; the pending mutex is only held to move the batch.** Holding pending across
        // the database transaction would make every `summary()` (including the server's read requests) wait behind
        // zstd compression and a redb commit. The moved batch stays readable in `flushing` until the commit ends.
        let Ok(_flushing) = self.flush_gate.lock() else {
            return;
        };
        let batch = {
            let Ok(mut pending) = self.pending.lock() else {
                return;
            };
            pending.start_flush()
        };
        let Some(batch) = batch else {
            return;
        };
        if let Err(error) = self.database.put_rows(&batch.summaries, &batch.files) {
            log::warn!("a batch of summaries could not be written: {error}");
        }
        if let Ok(mut pending) = self.pending.lock() {
            pending.finish_flush();
        }
    }

    /// **Drop the rows nothing references**, after committing the batch — the idle step.
    ///
    /// Reading nothing into memory and taking no exclusive ownership: `collect` is a write transaction like any
    /// other, so it runs beside a reader. Compaction is a different matter and stays off this path — it rewrites the
    /// file and needs `&mut`, which a handle shared through [`shared`] cannot promise.
    pub fn collect(&self) -> Option<Collected> {
        self.flush();
        self.database.collect().ok()
    }

    /// **A unit rendering, by its closure key** — see [`CacheDb::unit`].
    pub fn unit(&self, key: u64) -> Result<Option<RenderedUnit>> {
        self.database.unit(key)
    }

    /// Where this database lives — the directory its rows are in, for a caller that has to tell one project's cache
    /// from another's.
    pub fn directory(&self) -> &Path {
        self.database.directory()
    }

    /// **The sharing cache, in the database** — see [`CacheDb::put_contributions`].
    ///
    /// It was a `sharing.bin` beside the database until the merge: one file, decoded whole on every start, and lost
    /// whole if it was interrupted. Rows in a table get the atomicity the summaries already had.
    pub fn put_contributions(&self, entries: &[(u64, Vec<u8>)]) -> Result<usize> {
        self.database.put_contributions(entries)
    }

    /// What the previous run left — see [`CacheDb::contributions`].
    pub fn contributions(&self) -> Result<Vec<(u64, Vec<u8>)>> {
        self.database.contributions()
    }

    pub fn put_unit(&self, key: u64, unit: &RenderedUnit) -> Result<()> {
        self.database.put_unit(key, unit)
    }

    /// **A unit's facts, by its program hash** — see [`CacheDb::indexed_unit`].
    pub fn indexed_unit(&self, program: u64) -> Result<Option<IndexedUnit>> {
        self.database.indexed_unit(program)
    }

    pub fn put_indexed_unit(&self, program: u64, unit: &IndexedUnit) -> Result<()> {
        self.database.put_indexed_unit(program, unit)
    }

    /// Start a new generation, and answer it — see [`CacheDb::begin_generation`].
    pub fn begin_generation(&self) -> Result<u64> {
        self.database.begin_generation()
    }

    /// **Where an `#include` resolved**, by the question — see [`INCLUDE_SEARCHES`].
    pub fn include_search(&self, key: &str) -> Result<Option<String>> {
        self.database.include_search(key)
    }

    pub fn put_include_search(&self, key: &str, answer: &str) -> Result<()> {
        self.database.put_include_search(key, answer)
    }

    /// **Collect and compact** — the idle step: both rewrite the file, so neither belongs to a query.
    pub fn collect_and_compact(&mut self) -> Option<(Collected, bool)> {
        let collected = self.database.collect().ok()?;
        let compacted = self.database.compact().ok()?;
        Some((collected, compacted))
    }

    /// **Which rendering this root produced last** — see [`UNIT_ROOTS`].
    pub fn unit_root(&self, root: &str) -> Result<Option<u64>> {
        self.database.unit_root(root)
    }

    pub fn put_unit_root(&self, root: &str, units_key: u64) -> Result<()> {
        self.database.put_unit_root(root, units_key)
    }

    /// Rows and bytes, for the probes.
    pub fn sizes(&self) -> Option<DatabaseSizes> {
        self.database.sizes().ok()
    }
}

/// **A batch is flushed when the handle goes away.** A store that wrote a summary and was then dropped would
/// otherwise lose it, and a cache whose last writes are lost re-parses them on the next start — the cost it exists
/// to avoid. The pump still flushes at the end of a slice, so this is the backstop rather than the mechanism.
impl Drop for SummaryCache {
    fn drop(&mut self) {
        self.flush();
    }
}

/// redb keys are byte strings, so a path is stored as its lossy UTF-8 — the same choice the VFS makes when it
/// normalises, which is what keeps the two spellings of a Windows path from becoming two rows.
fn normalise(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn compress(bytes: &[u8]) -> Vec<u8> {
    zstd::encode_all(bytes, 3).unwrap_or_else(|_| bytes.to_vec())
}

/// **One zstd context for a whole batch.** `encode_all` creates and tears down a compressor per row; a summary batch
/// is tens of rows and a program's cooked records are hundreds. The output format is identical, so existing readers
/// need no change.
fn compress_many<'a>(rows: impl Iterator<Item = &'a [u8]>) -> Vec<Vec<u8>> {
    let mut compressor = zstd::bulk::Compressor::new(3).ok();
    rows.map(|bytes| {
        compressor
            .as_mut()
            .and_then(|compressor| compressor.compress(bytes).ok())
            .unwrap_or_else(|| bytes.to_vec())
    })
    .collect()
}

fn decompress(bytes: &[u8]) -> Result<Vec<u8>> {
    zstd::decode_all(bytes).map_err(|_| CacheError::Corrupt("zstd frame"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("cppls-cache-db-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        directory
    }

    fn row(content: u64, env: u64, generation: u64) -> FileRow {
        FileRow {
            content,
            config: 7,
            env,
            mtime: 1,
            size: 2,
            generation,
        }
    }

    /// **A summary goes in and comes out, compressed** — and the same key twice is one row.
    #[test]
    fn a_summary_survives_a_round_trip() {
        let directory = scratch("round-trip");
        let database = CacheDb::open(&directory, 42).expect("opens");
        let key = CacheKey {
            content: 1,
            config: 2,
            env: 3,
        };
        let body = vec![b'x'; 4_096];

        assert!(
            database.summary(key).unwrap().is_none(),
            "a miss is not an error"
        );
        database.put_summary(key, &body).unwrap();
        assert_eq!(database.summary(key).unwrap().unwrap(), body);

        let sizes = database.sizes().unwrap();
        assert_eq!(sizes.summaries, 1);
        assert!(sizes.bytes > 0);

        drop(database);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **A summary no file references is collected; one a file does reference is kept.**
    #[test]
    fn collection_keeps_what_a_file_references() {
        let directory = scratch("collection");
        let database = CacheDb::open(&directory, 42).expect("opens");
        let live = CacheKey {
            content: 10,
            config: 7,
            env: 20,
        };
        let dead = CacheKey {
            content: 11,
            config: 7,
            env: 20,
        };
        database.put_summary(live, b"live").unwrap();
        database.put_summary(dead, b"dead").unwrap();
        database
            .put_rendering(live.content, live.env, "int x;")
            .unwrap();
        database
            .put_rendering(dead.content, dead.env, "int y;")
            .unwrap();
        database
            .put_projection(live.content, &["_STD".to_string()])
            .unwrap();
        database
            .put_projection(dead.content, &["_HAS_CXX20".to_string()])
            .unwrap();
        database
            .put_file(Path::new("C:/p/live.cpp"), row(live.content, live.env, 1))
            .unwrap();

        let collected = database.collect().unwrap();
        assert_eq!(collected.summaries, 1, "the unreferenced summary is gone");
        assert_eq!(
            collected.renderings, 1,
            "and so is the unreferenced rendering"
        );
        assert_eq!(collected.projections, 1, "and the unreferenced projection");
        assert!(
            database.summary(live).unwrap().is_some(),
            "the referenced one stays"
        );
        assert!(database.summary(dead).unwrap().is_none());

        drop(database);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **A batch of summaries is one transaction, and compaction returns the bytes of a collection.**
    ///
    /// Both are shapes rather than niceties: 1 768 single-row writes measured **8.2 s** against **0.97 s** for the
    /// batch, and a collection without compaction left the file *larger* than it started (16.6 → 24.6 MB).
    #[test]
    fn a_batch_is_one_transaction_and_compaction_shrinks() {
        let directory = scratch("batch");
        let mut database = CacheDb::open(&directory, 42).expect("opens");

        let rows: Vec<(CacheKey, Vec<u8>)> = (0..256u64)
            .map(|index| {
                (
                    CacheKey {
                        content: index,
                        config: 1,
                        env: 2,
                    },
                    vec![b'a'; 4_096],
                )
            })
            .collect();
        database.put_summaries(&rows).unwrap();
        // One file row, so the collection below means something: with no rows at all the database is new rather than
        // garbage, and `collect` deliberately does nothing.
        database
            .put_file(
                Path::new("C:/p/wanted.cpp"),
                FileRow {
                    content: 0,
                    config: 1,
                    env: 2,
                    mtime: 1,
                    size: 1,
                    generation: 1,
                },
            )
            .unwrap();
        assert_eq!(database.sizes().unwrap().summaries, 256);
        assert_eq!(database.summary(rows[7].0).unwrap().unwrap(), rows[7].1);

        // Nothing references them, so a collection drops the lot — and compaction is what gives the file back.
        let collected = database.collect().unwrap();
        assert_eq!(
            collected.summaries, 255,
            "every summary but the referenced one"
        );
        assert_eq!(
            database.sizes().unwrap().summaries,
            1,
            "the one a file references stays"
        );
        let before = database.sizes().unwrap().bytes;
        assert!(database.compact().unwrap());
        let after = database.sizes().unwrap().bytes;
        assert!(
            after < before,
            "compaction must shrink: {before} -> {after}"
        );

        drop(database);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **Taking a batch out for a commit must not make it invisible to `summary()`.** The pending lock is released
    /// before the database write; until that write is acknowledged, readers find the batch in `flushing`. A newer
    /// buffered summary for the same key still wins.
    #[test]
    fn an_in_flight_batch_stays_readable_before_the_database_has_it() {
        let key = CacheKey {
            content: 1,
            config: 2,
            env: 3,
        };
        let mut pending = PendingSummaries::default();
        pending
            .buffered
            .summaries
            .push((key, b"in-flight".to_vec()));

        let batch = pending.start_flush().expect("a non-empty batch is taken");
        assert!(pending.buffered.is_empty());
        assert_eq!(pending.summary_bytes(key), Some(b"in-flight".to_vec()));

        pending.buffered.summaries.push((key, b"newer".to_vec()));
        assert_eq!(
            pending.summary_bytes(key),
            Some(b"newer".to_vec()),
            "a newer buffered value is read before the older in-flight one"
        );
        assert_eq!(batch.summaries.len(), 1);

        pending.finish_flush();
        assert_eq!(pending.summary_bytes(key), Some(b"newer".to_vec()));
    }

    /// **A database written by another schema is deleted, not read.** The cache is recomputable, so the only honest
    /// answer to bytes this build cannot interpret is to throw them away.
    #[test]
    fn a_foreign_schema_is_replaced() {
        let directory = scratch("schema");
        let database = CacheDb::open(&directory, 1).expect("opens");
        database
            .put_summary(
                CacheKey {
                    content: 5,
                    config: 5,
                    env: 5,
                },
                b"body",
            )
            .unwrap();
        drop(database);

        let reopened = CacheDb::open(&directory, 2).expect("reopens");
        assert!(
            reopened
                .summary(CacheKey {
                    content: 5,
                    config: 5,
                    env: 5
                })
                .unwrap()
                .is_none(),
            "a different fingerprint is a different database"
        );
        assert_eq!(reopened.generation().unwrap(), 0, "and a fresh generation");

        drop(reopened);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **A generation is bumped once per session**, and the row a write records carries it.
    #[test]
    fn a_generation_is_bumped_once() {
        let directory = scratch("generation");
        let database = CacheDb::open(&directory, 42).expect("opens");
        assert_eq!(database.generation().unwrap(), 0);
        assert_eq!(database.begin_generation().unwrap(), 1);
        assert_eq!(database.generation().unwrap(), 1);
        assert_eq!(database.begin_generation().unwrap(), 2);

        database
            .put_file(
                Path::new("C:/p/a.cpp"),
                row(1, 2, database.generation().unwrap()),
            )
            .unwrap();
        assert_eq!(
            database
                .file(Path::new("c:/P/A.CPP"))
                .unwrap()
                .unwrap()
                .generation,
            2
        );

        drop(database);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_program_record_marker_survives_a_reopen() {
        let directory = scratch("program-records");
        {
            let database = CacheDb::open(&directory, 42).expect("opens");
            assert!(!database.program_records_done(9).unwrap());
            database.set_program_records_done(9).unwrap();
            assert!(database.program_records_done(9).unwrap());
        }

        let database = CacheDb::open(&directory, 42).expect("reopens");
        assert!(
            database.program_records_done(9).unwrap(),
            "the marker must survive a reopened cache"
        );
        drop(database);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **A batch of cooked readings is one transaction and every row still decodes individually.**
    #[test]
    fn a_cooked_batch_round_trips() {
        let directory = scratch("cooked-batch");
        let database = CacheDb::open(&directory, 42).expect("opens");
        let rows: Vec<(CacheKey, Vec<u8>)> = (0..64u64)
            .map(|index| {
                (
                    CacheKey {
                        content: index,
                        config: 3,
                        env: 4,
                    },
                    vec![index as u8; 2048],
                )
            })
            .collect();
        database.put_cooked_readings(&rows).expect("batch commits");
        for (key, bytes) in &rows {
            assert_eq!(database.cooked_reading(*key).unwrap().as_ref(), Some(bytes));
        }
        drop(database);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **Two live stores on one cache file share the same `SummaryCache`.** They share the pending-summary buffer;
    /// separate handles would let one store miss what the other has written but not flushed. Once all strong handles
    /// are gone the weak table entry is reclaimed and a later caller opens a fresh handle.
    #[test]
    fn a_live_cache_handle_is_shared_and_reclaimable() {
        let directory = scratch("shared-handle");
        let first = shared_named(&directory, "shared.redb", 42).expect("opens");
        let second = shared_named(&directory, "shared.redb", 42).expect("reuses the live handle");
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        drop(first);
        drop(second);
        let reopened = shared_named(&directory, "shared.redb", 42).expect("reopens after release");
        drop(reopened);
        let _ = std::fs::remove_dir_all(&directory);
    }

    /// **Eight callers racing to open one cache file get one handle** — the per-key slot serializes the open
    /// without holding the table lock, and every waiter upgrades the same live handle.
    #[test]
    fn concurrent_openers_share_one_handle() {
        let directory = scratch("concurrent-handle");
        let handles: Vec<_> = std::thread::scope(|scope| {
            let joins: Vec<_> = (0..8)
                .map(|_| {
                    let directory = directory.clone();
                    scope.spawn(move || shared_named(&directory, "concurrent.redb", 42))
                })
                .collect();
            joins
                .into_iter()
                .map(|join| join.join().expect("no opener panics"))
                .collect()
        });
        let first = handles[0]
            .as_ref()
            .expect("the first caller opens the file");
        for handle in &handles {
            let handle = handle.as_ref().expect("every caller gets a handle");
            assert!(std::sync::Arc::ptr_eq(first, handle));
        }
        drop(handles);
        let _ = std::fs::remove_dir_all(&directory);
    }
}

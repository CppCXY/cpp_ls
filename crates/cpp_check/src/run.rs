//! **One session's share of the files** — the pipeline a client's `didOpen` starts, per file, without the client.
//!
//! # What each step is for, and what it costs
//!
//! ```text
//! load(file)         the file's text into the VFS — no document, because nobody has it open
//! catch_up(file)     its summary in the index (and up to eight includes the index has never read)
//! cook(file)         its include closure rendered the way a compiler reads it, and the cooked reading filed
//! pump               the summaries the checks' gate needs, asked for by file rather than popped off the queue
//! diagnostics(file)  the rules, against that reading
//! ```
//!
//! **Measured on neovim (228 sources, release, this machine):** the render is the cost — 44 s of a 60-file run's 52 s,
//! which is one closure render per file either way. Opening each file (`did_open`) only moved that work into
//! `catch_up`, where it built the translation unit the render then used: 55.3 s against 51.9 s, the same machine and
//! the same files. A batch therefore `load`s its files — the attribution is honest and the unit is not built twice —
//! but the render is what it is.

use cpp_code_analysis::session;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use cpp_code_analysis::compute::{Compute, DEFAULT_STACK_BYTES, default_workers};
use cpp_code_analysis::file::coordinates::ReadingOffset;
use cpp_code_analysis::{DiskFiles, OpenDocuments, Session, SessionFiles, WatchFilter};

use crate::cli::Level;
use crate::report::{Report, position_of};

#[allow(clippy::too_many_arguments)]
pub fn check_files(
    root: &Path,
    files: &[PathBuf],
    min: Level,
    only: Option<&BTreeSet<&'static str>>,
    skipped: Option<&BTreeSet<&'static str>>,
    _tracing: bool,
    quiet: bool,
    // **The project the session is told about** — the checked files, or every file of the project when `--index`.
    project_files: &[PathBuf],
    read_the_whole_project: bool,
) -> Run {
    let mut session = Session::open(
        root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(root),
    )
    .with_compute(Compute::pool(default_workers(), DEFAULT_STACK_BYTES));
    session.add_project_files(project_files.to_vec());
    // **`--index`: the whole project read before the first file** — see the flag`s note. The loop is the one
    // `Session::index_everything` runs, and it stops on its own progress test rather than on a count.
    if read_the_whole_project {
        session.index_everything();
    }

    let mut run = Run::default();
    for (at, file) in files.iter().enumerate() {
        if !quiet && at > 0 && at % 25 == 0 {
            eprintln!(
                "cpp_check: {} / {} files, {} finding(s)",
                at,
                files.len(),
                run.findings.len()
            );
        }

        let text_started = Instant::now();
        let Some(id) = session.load(file) else {
            run.unreadable.push(file.clone());
            run.tally.unreadable += 1;
            continue;
        };
        let text = match session.file(id).map(|held| held.text.to_string()) {
            Some(text) => text,
            None => {
                run.unreadable.push(file.clone());
                run.tally.unreadable += 1;
                continue;
            }
        };
        run.stages.text += text_started.elapsed();
        // **`load`, not `did_open`** — see the note above: a document is a file the reader has open, and the session
        // answers that by building it a translation unit.
        let caught = Instant::now();
        session.catch_up(file);
        let catch_up_time = caught.elapsed();
        run.stages.catch_up += catch_up_time;
        // **The file's own includes are read before the render, not after it.** `cook` refuses a file whose direct
        // includes are not all read (`cooking_materials`: a rendering made from a half-read closure leaves macros
        // unexpanded, and that wrong reading is then *stored*), and `catch_up` reads at most **eight** includes per
        // call by design — the rest are queued for the pump. So a file with nine `#include`s was reported as "no
        // reading" and its checks were never asked. Measured on a bare C directory: a file including nine standard
        // headers answered `no_reading: 1` and no findings, the same file with eight answered every rule.
        //
        // The pump therefore runs *here*, before the render. It is the same bounded loop the closure gate below uses,
        // and the bound is the same kind: a header that cannot be read at all must not stall the run.
        let prepared = Instant::now();
        let mut prepared_rounds = 0usize;
        while !session.is_locally_ready(file) && prepared_rounds < 64 {
            if session.advance(256).is_empty() {
                break;
            }
            prepared_rounds += 1;
        }
        run.stages.pump += prepared.elapsed();
        run.stages.pump_rounds += prepared_rounds;
        // **And the files the readiness gate does not ask for.** `is_closure_ready` requires only the closure reached
        // through an **unconditional** `#include` (its note: a guard may name a file no configuration reads), while a
        // check reads *absence* out of the index: a name declared in a guarded file is reported as a type this file
        // does not have. Measured on `cpp_modules`' `widget.cpp` — `widget.h` → `<string>` → `<xstring>`, where
        // `std::string` is declared, and it was reported unresolved. The batch reads it; a keystroke does not.
        let whole_closure = Instant::now();
        session.read_the_closure_of(file);
        run.stages.pump += whole_closure.elapsed();
        let cooked_at = Instant::now();
        let cooked = session.cook(file);
        let cook_time = cooked_at.elapsed();
        run.stages.cook += cook_time;
        if cooked.is_none() {
            // A file whose closure cannot be rendered is a file the checks have nothing trustworthy to say about. Its
            // parse errors are still the reader's business, and `diagnostics` answers from the raw reading when there
            // is no cooked one — so the file is not dropped here.
            run.no_reading.push(file.clone());
            run.tally.no_reading += 1;
        }
        // **The checks' own gate.** A check reads *absence* out of the index — "nothing declares this member" — so it
        // may only be asked once every header this file includes unconditionally has been read; otherwise an empty
        // index is reported as a missing declaration. `cook` renders the closure but does not read every include's
        // summary, so the pump is run until the gate opens (bounded, because a header that cannot be read at all must
        // not stall the run), and asked for by file: a blind `advance` pops the *project* queue and read hundreds of
        // files this one cannot see before reaching the headers it can — six batches of 256 for six files.
        let pumped = Instant::now();
        session.want_the_closure_cooked(file);
        let mut rounds = 0usize;
        while !session.is_closure_ready(file) && rounds < 64 {
            if session.advance(256).is_empty() {
                break;
            }
            rounds += 1;
        }
        run.stages.pump += pumped.elapsed();
        run.stages.pump_rounds += rounds;
        // **The program's own reading, before the checks are asked.** A file read alone has its declarations at
        // **file scope** when the scope comes out of a macro body another header writes (`_STD_BEGIN` and
        // `namespace std {`), so a name declared in `<xstring>` is not `std::string` yet — measured on `cpp_modules`,
        // where `widget.cpp`'s `std::string` was reported unresolved while `cpp_inspect --cook` (which reads the unit)
        // resolved it. The unit read files each declaration under the file that wrote it, with the program's scopes.
        let unit_read = Instant::now();
        let _ = session.read_the_unit(file);
        run.stages.pump += unit_read.elapsed();
        let diagnosed = Instant::now();
        let Some(mut diagnostics) = session.diagnostics(file) else {
            run.no_reading.push(file.clone());
            run.tally.no_reading += 1;
            continue;
        };
        // **A render made from the file`s own text carries no header macros**, and the parse then reports errors in
        // correct code: `UINT64_C` — a `#define` a header holds — is a call to an undeclared name, and the reading is
        // not the compiler`s. Measured on sqlite`s `src/vdbe.c`: the per-file cook produced 123 parse errors and the
        // **unit read** (the closure stitched in include order, parsed once) produced none. It is asked only when the
        // per-file render did not parse, because it costs the whole program rather than one file.
        if !diagnostics.errors.is_empty() {
            let _ = session.read_the_unit(file);
            if let Some(again) = session.diagnostics(file) {
                diagnostics = again;
            }
        }
        run.stages.diagnostics += diagnosed.elapsed();

        run.tally.checked += 1;
        run.tally.parse_errors += diagnostics.errors.len();
        if diagnostics.checks_withheld {
            run.tally.withheld += 1;
        }

        // **The file's own text, for line numbers.** A diagnostic's range is in the *rendering's* coordinates — the
        // text with macros expanded — so it is mapped back through the rendering's spans before a line is counted.
        // Measured on a file with a macro on its first line: the unmapped number was off by more than a hundred lines.
        let viewed = Instant::now();
        let rendered = session.view(file);
        run.stages.view += viewed.elapsed();
        let in_the_file = |offset: usize| -> usize {
            rendered
                .as_ref()
                .and_then(|view| view.file_offset_of(ReadingOffset::new(offset)))
                .map(|offset| offset.get())
                .unwrap_or(offset)
        };

        for error in &diagnostics.errors {
            let start = in_the_file(error.start);
            let (line, column) = position_of(&text, start);
            run.findings.push(Report {
                file: file.clone(),
                line,
                column,
                level: Level::Error,
                code: "syntax-error",
                message: error.message.clone(),
            });
        }
        for finding in &diagnostics.checks {
            let level = Level::of(finding.code.severity());
            if level.rank() < min.rank() {
                continue;
            }
            if let Some(only) = only
                && !only.contains(finding.code.name())
            {
                continue;
            }
            if let Some(skipped) = skipped
                && skipped.contains(finding.code.name())
            {
                continue;
            }
            // **A check`s range is already in the file.** `CheckContext::push` maps the reading`s range through the
            // same view this loop used for errors (`add` → `in_the_file`), so mapping it again sends a *file* offset
            // through the *rendering`s* map: measured on sqlite, `src/util.c`'s one finding was reported at line 1212
            // instead of 455 — the offset had been mapped twice.
            let (line, column) = position_of(&text, finding.range.start_offset);
            run.findings.push(Report {
                file: file.clone(),
                line,
                column,
                level,
                code: finding.code.name(),
                message: finding.message.clone(),
            });
        }
    }
    run.stats = session.unit_stats();
    run
}

/// **What one session's share came to** — merged by the caller, which sorts the findings so the report does not
/// depend on which thread found what.
#[derive(Default)]
pub struct Run {
    pub findings: Vec<Report>,
    pub unreadable: Vec<PathBuf>,
    pub no_reading: Vec<PathBuf>,
    pub tally: Tally,
    pub stages: Stages,
    pub stats: session::UnitStats,
}

/// Where the run's time went — the tool's own instrument, because a batch check's cost is a *policy* question
/// ("read the closure of every translation unit") and only a breakdown can say which part of the policy it is.
#[derive(Default)]
pub struct Stages {
    pub text: std::time::Duration,
    pub catch_up: std::time::Duration,
    pub cook: std::time::Duration,
    pub pump: std::time::Duration,
    pub diagnostics: std::time::Duration,
    pub view: std::time::Duration,
    pub pump_rounds: usize,
}
/// **What a file's run came to** — the answers a check run can give about a file that are not findings, and the reason
/// a summary is not just a finding count: a file with no reading and a file with nothing wrong are different answers.
#[derive(Default)]
pub struct Tally {
    pub checked: usize,
    pub no_reading: usize,
    pub unreadable: usize,
    pub withheld: usize,
    pub parse_errors: usize,
}

//! **One walk of a translation unit, read from by every file in it.**
//!
//! The per-file reading — "walk *this* file's include closure and hand it the result" — costs one full walk per
//! file, and the census put a number on it: 255 files of the Windows SDK corpus, 2 489 142 macro entries
//! materialised, 17 618 794 conditional facts evaluated, 147 s of a 174 s run. `TranslationUnit` is the
//! timeline that replaces it: the unit is walked **once**, and a file's environment is read out of that walk.
//!
//! # What these tests are for
//!
//! A cheaper walk is worthless if it answers differently, and "differently" here is not a diagnostic — it is a
//! macro that is in force in one reading and not in the other, which shows up much later as a parse that reads
//! something else. So the central test compares the two readings **question by question**: for every name and
//! every offset that appears in the file, `kind_of`, `body_text_of` and `parameters_of` must agree with what the
//! per-file closure walk built.
//!
//! The two readings *should* differ in exactly one place, and it is an improvement rather than a regression: the
//! inherited state of a header. The per-file walk could only approximate it from one includer (the probe's
//! BFS-chosen one), while the timeline has the real translation unit state at the `#include`. The test asserts the
//! agreement on a file whose closure says everything the prefix would, so the approximation is not in play; the
//! census is where the difference is measured.

use crate::parse_with_directives;
use cpp_code_analysis::FileMacros;
use cpp_code_analysis::ParsedDefinitions;
use cpp_code_analysis::ProjectIndex;
use cpp_code_analysis::WalkCache;
use cpp_code_analysis::configuration_from_environment_and;
use cpp_code_analysis::cook_with;
use cpp_code_analysis::macros;
use cpp_code_analysis::macros_from_the_closure_with_bodies;
use cpp_code_analysis::preprocess;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppTokenKind;
use cpp_parser::LexerConfig;
use cpp_parser::MacroEnvironment;
use cpp_parser::ParserConfig;
use cpp_parser::SourceRange;
use cpp_parser::lex;
use cpp_parser::source_range;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use cpp_code_analysis::graph::Marked;
use cpp_code_analysis::{
    CompilerConfig, FileIndexer, FileSummary, MacroBindings, MacroDefinitions, MemoryFiles,
    SummaryKey, TranslationUnit,
};
use cpp_parser::MacroFacts;

/// **The significant spellings of a stream** — what a claim about a *program* should be made of.
///
/// A spacing claim is a claim about the renderer, and the renderer's rule is the one this suite exists to have
/// remeasured: it separates two tokens only where the source did or where joining them would merge (`CleanStream`'s
/// `RenderedUnit::push`). Asserting `"= 4"` therefore went red the day the separator rule improved — twice. The tokens
/// are the part that a change of spacing cannot move.
fn the_spellings_of(text: &str) -> Vec<String> {
    let (tokens, _) = lex(text, &LexerConfig::default());
    tokens
        .iter()
        .filter(|token| {
            !matches!(
                token.kind,
                CppTokenKind::None
                    | CppTokenKind::Whitespace
                    | CppTokenKind::Newline
                    | CppTokenKind::LineComment
                    | CppTokenKind::BlockComment
                    | CppTokenKind::LineContinuation
                    | CppTokenKind::DocTrivia
                    | CppTokenKind::Eof
            )
        })
        .map(|token| text[token.range.start_offset..token.range.end_offset()].to_string())
        .collect()
}

/// Does `spellings` hold `expected` as consecutive tokens?
fn the_stream_says(spellings: &[String], expected: &[&str]) -> bool {
    spellings.windows(expected.len()).any(|window| {
        window
            .iter()
            .zip(expected)
            .all(|(held, wanted)| held == wanted)
    })
}

/// A file set in memory, indexed once, with the two ways of asking for a file's environment.
struct Unit {
    summaries: HashMap<PathBuf, FileSummary>,
    sources: HashMap<PathBuf, String>,
    /// The provider the set came from — kept because the cache validates against **files**, not against a
    /// summary map, and a test that hands it one must hand it the same texts the walk read.
    files: MemoryFiles,
    seed: Marked,
}

impl Unit {
    fn new(files: &[(&str, &str)]) -> Self {
        let mut provider = MemoryFiles::new();
        for (path, text) in files {
            provider.insert(path, *text);
        }

        // Every directory of the set is on the search path, so `#include "x.h"` resolves the way the probe's
        // corpus does — the arrangement is the caller's, and this test only needs one that resolves.
        let mut config = CompilerConfig::default();
        for (path, _) in files {
            if let Some(parent) = Path::new(path).parent() {
                config = config.with_include_path(parent.to_path_buf());
            }
        }

        let indexer = FileIndexer::new(&provider, &config);
        let key = SummaryKey::new(0, 0);
        let mut summaries = HashMap::new();
        let mut sources = HashMap::new();
        for (path, text) in files {
            let path = PathBuf::from(path);
            summaries.insert(path.clone(), indexer.index(&path, text, key));
            sources.insert(path, (*text).to_string());
        }

        Unit {
            summaries,
            sources,
            files: provider,
            // A seed with the two names every corpus asks about, so a `#ifdef` in the fixtures is answerable.
            seed: {
                let mut marked = Marked::default();
                marked.define_on_the_command_line("__cplusplus", Some("202002L"));
                marked.define_on_the_command_line("_WIN32", Some("1"));
                marked
            },
        }
    }

    fn look_up(&self, wanted: &Path) -> Option<(&FileSummary, &str)> {
        Some((
            self.summaries.get(wanted)?,
            self.sources.get(wanted).map(String::as_str).unwrap_or(""),
        ))
    }

    /// The per-file reading: walk this file's own include closure.
    fn per_file(&self, path: &str, definitions: &mut MacroDefinitions) -> MacroEnvironment {
        let path = PathBuf::from(path);
        let summary = self.summaries.get(&path).expect("indexed");
        let evidence = macros_from_the_closure_with_bodies(
            summary,
            |wanted| self.look_up(wanted),
            &self.seed,
            definitions,
        );

        MacroEnvironment::from_included_macros(evidence.macros)
            .with_bodies_in_force(evidence.conditional_bodies)
    }

    /// The one-walk reading: the unit's timeline, and the file's view of it.
    fn timeline_of(&self, root: &str, definitions: &mut MacroDefinitions) -> TranslationUnit {
        let root = PathBuf::from(root);
        TranslationUnit::walk(
            self.summaries.get(&root).expect("indexed"),
            |wanted| self.look_up(wanted),
            &self.seed,
            definitions,
            false,
            &WalkCache::new(),
        )
    }
}

/// Every question the parser can ask of an environment, asked of both readings.
///
/// `&dyn MacroFacts` rather than either of the two types, because comparing the readings is the whole point: the
/// per-file walk answers them out of a materialised `MacroEnvironment` and the unit answers them out of a
/// [`cpp_code_analysis::MacroView`], and a test that had to name one of them could not ask both the same question.
fn answers(
    environment: &dyn MacroFacts,
    name: &str,
    offset: usize,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let kind = environment
        .kind_of(name, offset)
        .map(|kind| format!("{kind:?}"));
    (
        kind,
        environment.body_text_of(name, offset).map(str::to_string),
        environment
            .parameters_of(name, offset)
            .map(|list| list.to_string()),
        environment.body_text_in_force(name).map(str::to_string),
    )
}

/// **The one-walk reading answers everything the per-file walk answered — and one thing it cannot.**
///
/// The fixture is the shape the corpus is made of: a header that defines macros **conditionally**, a header that
/// includes it and defines more, a source file that includes both, and a header that names something neither of
/// them defines.
///
/// # The two readings, and the one place they must differ
///
/// ```text
/// per_file   a MacroEnvironment materialised out of the closure: every `#define` the includes write, stamped with
///            the offset of the `#include` that brings it in (`IncludedMacro::from_offset`)
/// timeline   the walk, which evaluated every condition on its way through — the same facts, plus the branch taken
/// ```
///
/// A `#define` **inside a condition** is the difference, and it is structural rather than a shortcut: deciding
/// `#ifdef __cplusplus` needs the state of the unit at that point, so a caller with only a closure cannot stamp the
/// definition at an offset. It goes into the environment's read-only "body in force" channel instead
/// ([`MacroFacts::body_text_in_force`]), which a rule may *read* and must not take as "this name is a macro here".
///
/// So the assertion is the strongest one that is true: wherever the fallback answers, the two agree exactly; the
/// in-force channel agrees at every offset; and a difference is only allowed for a name whose body the fallback
/// carries in force — that is, one whose definition the fallback could not place.
#[test]
fn the_timeline_answers_what_the_per_file_walk_answered() {
    let files = [
        (
            "/p/config.h",
            "#ifndef _CONFIG_H_\n\
             #define _CONFIG_H_\n\
             #ifdef __cplusplus\n\
             #define SA(id) id\n\
             #else\n\
             #define SA(id) SA_##id\n\
             #endif\n\
             #define REPEATABLE [repeatable]\n\
             #endif\n",
        ),
        (
            "/p/api.h",
            "#include \"config.h\"\n\
             #define API_CALL __cdecl\n\
             #if _WIN32\n\
             #define WINDOWS 1\n\
             #endif\n\
             API_CALL void f(SA(int) value);\n",
        ),
        (
            "/p/main.cpp",
            "#include \"api.h\"\n\
             int before = API_CALL;\n\
             WINDOWS\n",
        ),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let per_file = unit.per_file("/p/api.h", &mut definitions);
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let view = timeline
        .environment_of(Path::new("/p/api.h"))
        .expect("the unit reaches api.h");

    // Every name the unit mentions, at every offset the file has — the question set is the file's own length, so
    // a difference cannot hide in an offset the test forgot to ask about.
    let source = unit.sources.get(Path::new("/p/api.h")).expect("read");
    let names = [
        "SA",
        "REPEATABLE",
        "API_CALL",
        "WINDOWS",
        "_CONFIG_H_",
        "f",
        "value",
    ];
    let mut the_timeline_knew_more = 0usize;
    for name in names {
        for offset in (0..source.len()).step_by(7) {
            let materialised = answers(&per_file, name, offset);
            let walked = answers(&view, name, offset);

            let positioned =
                |answer: &(
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                )| { (answer.0.clone(), answer.1.clone(), answer.2.clone()) };

            // **The positional answer, wherever the fallback has one.** This is the comparison the test exists
            // for: the name at that offset, its body, its parameter list.
            if materialised.0.is_some() || materialised.1.is_some() || materialised.2.is_some() {
                assert_eq!(
                    positioned(&walked),
                    positioned(&materialised),
                    "`{name}` at offset {offset} of api.h: the fallback answers this position and the timeline \
                     does not answer it the same way"
                );
            } else if walked.0.is_some() || walked.1.is_some() || walked.2.is_some() {
                // **…and where it has none, the timeline may — but only for a body the fallback carries in force.**
                // A `#define` inside a condition cannot be stamped at an offset without the unit's state, so the
                // fallback files it under "in force" and reads it without claiming it is a macro here; the walk
                // decided the branch, so it can say. See [`MacroFacts::body_text_in_force`].
                assert!(
                    per_file.body_text_in_force(name).is_some(),
                    "`{name}` at offset {offset} of api.h: the timeline answered {:?}, the fallback {:?} — and the \
                     fallback does not even carry the name's body in force, so this is not a conditional it could \
                     not place",
                    positioned(&walked),
                    positioned(&materialised),
                );
                the_timeline_knew_more += 1;
            }

            // **The in-force channel.** The timeline may carry more names than the fallback here (every definition
            // it met inside a conditional region is also a body in force), and nothing may disagree.
            if let Some(body) = materialised.3.as_deref() {
                assert_eq!(
                    walked.3.as_deref(),
                    Some(body),
                    "`{name}` at offset {offset} of api.h: the fallback has a body in force and the timeline has \
                     another"
                );
            }
        }
    }
    assert!(
        the_timeline_knew_more > 0,
        "the allowance has to be used by this fixture, or the test is not asserting anything about it"
    );

    // …and the precondition of the whole comparison, asserted rather than assumed: both readings really do know
    // the names that come **from the include**, so "they agree" is not "they are both empty".
    assert_eq!(
        per_file.body_text_of("API_CALL", source.len()),
        None,
        "the per-file walk carries what the includes contribute, and `API_CALL` is api.h's own `#define`"
    );
    assert_eq!(
        view.body_text_in_force("SA").map(str::trim),
        Some("id"),
        "`#ifdef __cplusplus` was answered as C++ in the walk, so the C++ spelling of `SA` is the one in force — \
         and a definition inside a taken branch is a **body**, not a definition, in both readings"
    );
    assert_eq!(
        per_file.body_text_in_force("SA").map(str::trim),
        Some("id"),
        "the per-file walk answered the same branch"
    );
    assert_eq!(
        view.body_text_of("API_CALL", source.len()),
        None,
        "a file's own facts are the parser's own reading in both readings — see `environment_at`'s contract"
    );
    // The record still *has* the fact, with the file and the offset it was written at: the exclusion is the
    // environment's, not the timeline's. (`range` is the **name**, deliberately — see `MacroFact` — so the offset
    // lands on `API_CALL` and not on the `#` that introduces it.)
    assert!(
        timeline
            .facts_of(Path::new("/p/api.h"))
            .any(|(name, at)| name == "API_CALL" && source[at..].starts_with("API_CALL")),
        "the timeline records what the file wrote, at the offset it wrote it"
    );
}

/// **A file's environment carries the state of the unit it is read in** — the difference from the per-file walk,
/// and the reason the timeline is not merely cheaper.
///
/// The old reading gave a header a context built from **one includer**, found by a breadth-first walk of the
/// corpus, and the doc records what that cost: six headers looked *broken* by a switch when each read cleanly on
/// real thing: the state of the translation unit at the `#include`.
///
/// So this test asserts a difference on purpose, in both directions, on one fixture.
#[test]
fn a_files_environment_carries_the_state_of_the_unit_it_is_read_in() {
    let files = [
        ("/p/api.h", "int inside = FROM_THE_SOURCE;\n"),
        (
            "/p/main.cpp",
            "#define FROM_THE_SOURCE 1\n#include \"api.h\"\n",
        ),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let per_file = unit.per_file("/p/api.h", &mut definitions);
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let view = timeline
        .environment_of(Path::new("/p/api.h"))
        .expect("the unit reaches api.h");

    assert_eq!(
        per_file.kind_of("FROM_THE_SOURCE", 0),
        None,
        "api.h's own closure says nothing about it — the name is the source file's"
    );
    assert!(
        view.kind_of("FROM_THE_SOURCE", 0).is_some(),
        "…and the unit that includes api.h has it in force, which is what the header really sees"
    );
    assert_eq!(
        view.body_text_of("FROM_THE_SOURCE", 0).map(str::trim),
        Some("1"),
        "with the body the compilation had"
    );
}

/// **A file is found in its timeline however its path is spelled** — the defect that made a header uncookable.
///
/// One file reaches these layers in two spellings: a directory scan hands the caller's (`C:\…\LSP.h`), an `#include`
/// that resolved hands the normalized one (`c:/…/lsp.h`), and the timeline cache is keyed by the normalized form — so
/// one unit can be written under one spelling and read back under the other. The frames were keyed raw, so
/// `environment_of` answered `None` for the file the unit was **built for**.
///
/// What that cost is not a missing hover: `render_a_cooked` declines on `environment_of(path)?`,
/// the cook slice drops the file instead of cooking it, and `want_the_closure_cooked` asks for it
/// again on the next idle drain — for ever.
#[test]
fn a_file_is_found_in_its_timeline_however_its_path_is_spelled() {
    let files = [
        ("/p/api.h", "int inside;\n"),
        ("/p/main.cpp", "#include \"api.h\"\n"),
    ];
    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);

    assert!(
        timeline.environment_of(Path::new("/p/main.cpp")).is_some(),
        "the root is in its own timeline"
    );
    assert!(
        timeline.environment_of(Path::new("/p/api.h")).is_some(),
        "and so is the file it includes"
    );

    // **The same two files, spelled the way a directory scan and a cache entry spell them**: case and separators
    // differ, which is one file on this platform.
    #[cfg(windows)]
    for spelled_differently in ["\\p\\MAIN.CPP", "/P/Api.h"] {
        assert!(
            timeline
                .environment_of(Path::new(spelled_differently))
                .is_some(),
            "`{spelled_differently}` names a file this unit entered, so it must answer"
        );
    }
}

/// **A definition is in force from the `#include` that brought it in**, and the timeline's offsets say so.///
/// This is the property that makes the environment *positional*, and the one a careless timeline loses: if every
/// inherited definition is simply put at offset 0 — or worse, if the file's own offsets are used for a file that
/// wrote them somewhere else — a name becomes a macro before the line that defines it, and rules that read shape
/// because no table knows the name switch off for the whole file.
#[test]
fn an_included_definition_is_in_force_from_the_include() {
    let files = [
        ("/p/late.h", "#define LATE 1\n"),
        (
            "/p/user.h",
            "int before = LATE;\n#include \"late.h\"\nint after = LATE;\n",
        ),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/user.h", &mut definitions);
    let view = timeline.root_environment();

    let source = unit.sources.get(Path::new("/p/user.h")).expect("read");
    let include_end =
        source.find("#include \"late.h\"").expect("the include") + "#include \"late.h\"".len();

    assert_eq!(
        view.kind_of("LATE", include_end - 2),
        None,
        "before the include, nothing here has defined `LATE`"
    );
    assert!(
        view.kind_of("LATE", include_end + 2).is_some(),
        "after the include, it is a macro — from the end of the `#include`, not from offset 0"
    );
}

/// **A file the unit never reaches has no environment**, and that is an answer rather than a failure.
///
/// The per-file reading gives every file a closure of its own; the unit reading deliberately does not, because
/// "what does this file see" has no answer outside a translation unit that includes it. `None` is what says so,
/// and the caller that wants a context for such a file has to name the unit that gives it one.
#[test]
fn a_file_outside_the_unit_has_no_environment() {
    let files = [
        ("/p/api.h", "#define API 1\n"),
        ("/p/main.cpp", "#include \"api.h\"\n"),
        ("/p/unrelated.h", "#define UNRELATED 1\n"),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);

    assert!(timeline.environment_of(Path::new("/p/api.h")).is_some());
    assert!(
        timeline
            .environment_of(Path::new("/p/unrelated.h"))
            .is_none(),
        "nothing includes it, so nothing here says what it sees"
    );
    assert_eq!(
        timeline.files().count(),
        2,
        "the walk entered the source and the header it includes, and nothing else"
    );
}

/// **One walk, not one per file** — the property the whole type exists for, asserted on the read log.
///
/// A count of reads is the only way to see this: two readings that reach the same environments produce the same
/// *answers*, and the difference is entirely in how many times the files were walked. `MemoryFiles` counts reads
/// for exactly this question (see its own note), so the test asks it directly.
#[test]
fn the_unit_walks_its_files_once() {
    let files = [
        ("/p/a.h", "#define A 1\n"),
        ("/p/b.h", "#include \"a.h\"\n#define B 1\n"),
        (
            "/p/c.h",
            "#include \"a.h\"\n#include \"b.h\"\n#define C 1\n",
        ),
        ("/p/main.cpp", "#include \"c.h\"\n"),
    ];

    let mut provider = MemoryFiles::new();
    for (path, text) in files {
        provider.insert(path, text);
    }
    let mut config = CompilerConfig::default();
    config = config.with_include_path(PathBuf::from("/p"));
    let indexer = FileIndexer::new(&provider, &config);
    let key = SummaryKey::new(0, 0);

    let mut summaries = HashMap::new();
    let mut sources = HashMap::new();
    for (path, text) in files {
        let path = PathBuf::from(path);
        summaries.insert(path.clone(), indexer.index(&path, text, key));
        sources.insert(path, (*text).to_string());
    }

    let mut seed = Marked::default();
    seed.define_on_the_command_line("__cplusplus", Some("202002L"));
    let look_up = |wanted: &Path| {
        Some((
            summaries.get(wanted)?,
            sources.get(wanted).map(String::as_str).unwrap_or(""),
        ))
    };
    let definitions = MacroDefinitions::default();
    let timeline = TranslationUnit::walk(
        summaries.get(Path::new("/p/main.cpp")).expect("indexed"),
        look_up,
        &seed,
        &definitions,
        false,
        &WalkCache::new(),
    );

    // **Every file is read at most once**, which is the walk's promise about *reading*: a summary is what a file is
    // read into, and the per-file reading used to read the closure of each file (`a.h` once per consumer). The walk
    // reads the summaries; the frames below are entries, not reads.
    for path in ["/p/a.h", "/p/b.h", "/p/c.h", "/p/main.cpp"] {
        assert!(
            provider.reads_of(path) <= 1,
            "{path} was read {} times for one unit",
            provider.reads_of(path)
        );
    }

    // **A frame per *entry*, which is not a file per frame.** `a.h` is included twice (`c.h` and `b.h` both take it)
    // and it has no guard — `#define A 1` and nothing else — so a preprocessor reads it twice, and this walk now says
    // so. That is the rule `walk_one_file` states: the second read is decided by the **file's own text** (`#pragma
    // once`, or the `#ifndef X / #define X` idiom whose name the walk recognises), never by the walk's own memory of
    // having been there. Skipping it in the walk was wrong for every *unguarded* file, and libstdc++'s
    // `bits/version.h` — included by every header to add its own feature-test macros — is exactly such a file: see
    // `an_unguarded_header_is_read_again_and_defines_what_its_second_reader_asked_for`.
    let frames: Vec<&Path> = timeline.files().collect();
    assert_eq!(frames.len(), 5, "four files, five entries: {frames:?}");
    assert_eq!(
        frames
            .iter()
            .filter(|path| **path == Path::new("/p/a.h"))
            .count(),
        2,
        "`a.h` has no guard, so both includes read it: {frames:?}"
    );
}

/// **A file with no guard is read again, and what its second read defines is in force for the second reader.**
///
/// This is libstdc++'s `bits/version.h` in miniature, and the whole of `import std;`'s missing `std::println`: the
/// file is an *override header* — it defines whatever feature-test macro the header that includes it asked for, and
/// it is deliberately not guarded, because the second include is the point. A walk that reads each file once sees
/// only the first reader's request: `HAS_PRINT` never exists, `print`'s body (`#ifdef HAS_PRINT`) is dropped, and its
/// summary holds 0 declarations.
#[test]
fn an_unguarded_header_is_read_again_and_defines_what_its_second_reader_asked_for() {
    let files = [
        (
            "/p/version.h",
            "#ifdef WANT_PRINT\n#define HAS_PRINT 1\n#endif\n",
        ),
        ("/p/print.h", "#define WANT_PRINT\n#include \"version.h\"\n"),
        (
            "/p/a.h",
            "#include \"version.h\"\n#ifdef HAS_PRINT\nint a_print;\n#endif\n",
        ),
        (
            "/p/b.h",
            "#include \"print.h\"\n#ifdef HAS_PRINT\nint b_print;\n#endif\n",
        ),
        ("/p/main.cpp", "#include \"a.h\"\n#include \"b.h\"\n"),
    ];

    let mut provider = MemoryFiles::new();
    for (path, text) in files {
        provider.insert(path, text);
    }
    let mut config = CompilerConfig::default();
    config = config.with_include_path(PathBuf::from("/p"));
    let indexer = FileIndexer::new(&provider, &config);
    let key = SummaryKey::new(0, 0);

    let mut summaries = HashMap::new();
    let mut sources = HashMap::new();
    for (path, text) in files {
        let path = PathBuf::from(path);
        summaries.insert(path.clone(), indexer.index(&path, text, key));
        sources.insert(path, (*text).to_string());
    }

    let seed = Marked::default();
    let look_up = |wanted: &Path| {
        Some((
            summaries.get(wanted)?,
            sources.get(wanted).map(String::as_str).unwrap_or(""),
        ))
    };
    let definitions = MacroDefinitions::default();
    let timeline = TranslationUnit::walk(
        summaries.get(Path::new("/p/main.cpp")).expect("indexed"),
        look_up,
        &seed,
        &definitions,
        false,
        &WalkCache::new(),
    );

    // **`version.h` was entered twice**, once from each reader's chain, and the second entry — the one `print.h`
    // makes — is the one that asks for `HAS_PRINT`. So `b.h`, which reaches it through `print.h`, has the macro; and
    // `a.h`, whose chain asked for nothing, does not. That asymmetry *is* the semantics: a walk that reads each file
    // once gives `b.h` the same answer as `a.h`, which is what made `print`'s declarations disappear.
    let at_the_end = |path: &str| sources.get(Path::new(path)).map_or(0, String::len);
    let a = timeline
        .environment_of(Path::new("/p/a.h"))
        .expect("`a.h` has an environment");
    assert!(
        a.kind_of("HAS_PRINT", at_the_end("/p/a.h")).is_none(),
        "`a.h` asked `version.h` for nothing, so nothing was defined"
    );
    let b = timeline
        .environment_of(Path::new("/p/b.h"))
        .expect("`b.h` has an environment");
    assert!(
        b.kind_of("HAS_PRINT", at_the_end("/p/b.h")).is_some(),
        "`b.h` reaches `version.h` through `print.h`, which asks for `HAS_PRINT` — the second read is the one that \
         defines it"
    );
}

// **A unit can be kept and read back** — the cache layer's acceptance, on a fixture rather than a corpus.
//
// Three properties, and the second is the one that makes it usable rather than merely fast:
//
// 1. an entry written by one run is served to the next;
// 2. what is served **answers exactly like what was walked** — a cache of macro state that decodes into a
//    slightly different timeline produces a *reading*, not a diagnostic, and every rule downstream would then
//    answer about a header nobody has;
// 3. a file in the closure whose contents moved **refuses** the entry, which is the whole validity key.
// **`a_walked_unit_can_be_kept_and_read_back` is gone, with the cache it tested.** A built timeline is no
// longer persisted: it outlives the files it was built from, and rebuilding one is 38 ms — see
// `Session::translation_unit_of`. The other tests in this file are about the walk itself, which is unchanged.
/// **A macro that writes an attribute after a type keeps the space that tells them apart.**
///
/// `int __cdecl abs(int _X);` is a declaration of `abs`; `int__attribute__((__cdecl__)) abs(int _X)` is a single
/// identifier where a type and an attribute were. The expander's `space_before` says whether the *source* had a space
/// before the invocation, and that is not the same question as whether the expansion's first spelling may be joined to
/// what precedes it — so the program's renderer asks the lexer, as the per-file one already did.
///
/// Measured on neovim's `ui.c`, whose program is mingw's `stdlib.h` and its neighbours: **1 626 errors** were a cascade
/// from this one gluing, and the assertion below is written in **tokens** rather than in spacing, because the tokens are
/// the part a change of the separator rule cannot honestly move.
#[test]
fn a_macro_that_writes_an_attribute_after_a_type_keeps_them_apart() {
    let files = [(
        "/p/attr.c",
        "#define CDECL __attribute__((__cdecl__))\nint CDECL abs(int _X);\nlong CDECL labs(long _X);\n",
    )];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/attr.c", &mut definitions);
    let shared = timeline.definitions();
    let stitched = timeline.cook_the_unit(&unit.sources, &shared, None, true, None);

    let spellings = the_spellings_of(&stitched.text);
    assert!(
        the_stream_says(&spellings, &["int", "__attribute__", "(", "(", "__cdecl__"]),
        "`int` and the expansion are two tokens: {:?}",
        &spellings[..spellings.len().min(24)]
    );
    assert!(
        the_stream_says(
            &spellings,
            &["long", "__attribute__", "(", "(", "__cdecl__"]
        ),
        "and so are `long` and the expansion: {:?}",
        &spellings[..spellings.len().min(40)]
    );
    // The failure itself, named: one spelling that holds a type and an attribute is a gluing, whatever the spacing
    // around it is.
    assert!(
        !spellings
            .iter()
            .any(|spelling| spelling.starts_with("int__") || spelling.starts_with("long__")),
        "no spelling may join a type to the attribute that follows it: {spellings:?}"
    );
}

/// **The unit cooks as one program**, not as a pile of headers.
///
/// Cooking one file at a time answers "does this header read on its own" — it cannot answer "does the program
/// read", because a declaration in one file and a use in another are two streams with nothing tying them
/// together. `cook_the_unit` is that stream: the walk's own order (which is include order) with each include
/// spliced in where the `#include` ended, and a map that says which file every token stands in.
#[test]
fn the_unit_cooks_as_one_stream_in_include_order() {
    let files = [
        ("/p/config.h", "#define WIDTH 4\nstruct Cfg { int a; };\n"),
        (
            "/p/api.h",
            "#include \"config.h\"\n#define API WIDTH\nstruct Api { Cfg c; };\n",
        ),
        ("/p/main.cpp", "#include \"api.h\"\nint main_use = API;\n"),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();

    let stitched = timeline.cook_the_unit(&unit.sources, &shared, None, true, None);
    assert_eq!(
        stitched.missing, 0,
        "every file the unit reached has text here"
    );
    assert_eq!(
        stitched.files_with_tokens(),
        3,
        "all three files contributed a token: {}",
        stitched.text
    );

    // The order is the walk's: what a file includes comes before its own text, and a header's own include comes
    // before the header's.
    let at = |needle: &str| {
        stitched
            .text
            .find(needle)
            .unwrap_or_else(|| panic!("`{needle}` is in the stream: {}", stitched.text))
    };
    assert!(at("struct Cfg") < at("struct Api"), "{}", stitched.text);
    assert!(at("struct Api") < at("main_use"), "{}", stitched.text);

    // **It is a program**: `Cfg` is a type the stream declared one file earlier, `API` came from a header and
    // expanded to a value `config.h` defines, and the whole thing parses.
    let tree = parse_with_directives(&stitched.text, ParserConfig::default());
    assert!(
        tree.get_errors().is_empty(),
        "the stitched unit has errors: {:?} in {}",
        tree.get_errors(),
        stitched.text
    );
    // **The expansion, asserted as a fact about tokens rather than about spaces.** This used to look for `"= 4 ;"`,
    // and then for `"= 4"` — both are claims about where the renderer puts a space, and both went red when the rule
    // they were measuring got better (see [`the_spellings_of`]). The declaration's tokens say the same thing and
    // cannot: `main_use` is initialised with the value `WIDTH` stood for.
    let spellings = the_spellings_of(&stitched.text);
    assert!(
        the_stream_says(&spellings, &["main_use", "=", "4"]),
        "`API` expanded to `WIDTH`'s value, which is defined two files away: {}",
        stitched.text
    );
    for name in ["API", "WIDTH"] {
        assert!(
            !stitched.text.contains(name),
            "`{name}` is gone from the stream, replaced by what it stands for: {}",
            stitched.text
        );
    }

    // **The map says which file a token stands in**, and where in that file to act: `Api` is api.h's text…
    let api = Path::new("/p/api.h");
    let api_text = unit.sources.get(api).expect("read");
    let api_at = stitched.text.find("Api").expect("in the stream");
    let (file, written) = stitched.written_at(api_at).expect("a token is there");
    assert_eq!(stitched.file_of(file), Some(api));
    assert_eq!(&api_text[written.start_offset..written.end_offset()], "Api");

    // …and the `4`, which was written in `config.h` and pasted by a macro `api.h` defines, **stands in
    // main.cpp**: that is where the reader can act on it, and the map points at the call site.
    //
    // **Found by the digit, not by the spaces around it.** This asked for `" 4 "`, which is a claim about the
    // renderer's whitespace — the stream spells `int main_use = 4;` — so it was red while the expansion it is named
    // after was right there. The fixture has no other `4`, so the digit itself is the unambiguous anchor and the
    // spacing stops being part of the contract.
    let main = Path::new("/p/main.cpp");
    let main_text = unit.sources.get(main).expect("read");
    let four = stitched
        .text
        .find('4')
        .expect("the expansion is in the stream");
    let (file, written) = stitched.written_at(four).expect("a token is there");
    assert_eq!(
        stitched.file_of(file),
        Some(main),
        "a macro's token stands in the file that invoked it"
    );
    assert_eq!(
        written.start_offset,
        main_text.find("API").expect("the invocation"),
        "and it points at the call site, not at a body in another file"
    );
}

/// **A declaration that begins with a token out of another file's macro body is still that file's declaration.**
///
/// The contract [`RenderedUnit::written_span`] needs: **the file an answer names and the range it gives are two
/// facts about one text**, so the range has to end inside it.
///
/// A `UnitSpan` carries two different things, and answering with the wrong one would be silent:
///
/// ```text
/// span.file     which file's cook produced the token — the file it **stands in**, and the only thing that
///               can say which file a declaration is in
/// span.written  where to act on it — the token's own range, or the call site for one a macro produced
/// ```
///
/// The shape that separates them is a declaration whose **whole text came out of another file's macro body**: the
/// invocation `DECLARE_WIDGET` is what `decl.h` wrote, and the `struct Widget { … }` in the stream is `macros.h`'s
/// text pasted in. Read the file out of the *hint* and the answer is a position in `macros.h`'s body while the
/// declaration stands in `decl.h`.
///
/// **It is not a live bug, and this test is why that is a measurement rather than a belief.**
/// `ExpandedToken::diagnostic_range` already answers with the **outermost call site** — a position in the invoking
/// file — so the hint and the standing file agree, and the assertion below holds on this crate's implementation.
/// Nothing *enforced* it before: the failure this class of answer produced elsewhere was a 93 971-byte class body
/// filed under a 1.2 KB header with every other field of the fact correct. So the test pins the invariant rather
/// than a past mistake, and [`RenderedUnit::span_lands_in`] is the check that turns a future violation into a
/// counted `unplaced` instead of a wrong answer.
#[test]
fn a_declaration_starts_in_the_file_it_stands_in() {
    let files = [
        (
            "/p/macros.h",
            "#define DECLARE_WIDGET struct Widget { int size; };\n",
        ),
        (
            "/p/decl.h",
            "#include \"macros.h\"\nnamespace outer {\nDECLARE_WIDGET\n}\n",
        ),
        ("/p/main.cpp", "#include \"decl.h\"\nint use = 0;\n"),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();
    let stream = timeline.cook_the_unit(&unit.sources, &shared, None, true, None);

    // The stream has the expansion, not the invocation: `decl.h` wrote a name, the stream has a struct. **As tokens**,
    // for the reason [`the_spellings_of`] gives: the separator rule is not this test's subject, and a stream whose
    // tokens are `struct Widget { int size ; } ;` is the same program whichever spaces it was written with.
    let spellings = the_spellings_of(&stream.text);
    assert!(
        the_stream_says(
            &spellings,
            &["struct", "Widget", "{", "int", "size", ";", "}", ";"]
        ),
        "the macro expanded into the stream: {}",
        stream.text
    );

    let tree = parse_with_directives(&stream.text, ParserConfig::default());
    let widget = tree
        .get_red_root()
        .descendants()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::StructDef)
        .expect("the struct is in the stream");
    let range = source_range(widget.text_range());

    let (file, written) = stream.written_span(range).expect("it maps");
    assert_eq!(
        stream.file_of(file),
        Some(Path::new("/p/decl.h")),
        "the declaration **stands in** decl.h, which is the file whose invocation produced it"
    );

    // …and the answer lands in that file — the invariant a hint from another file would break. Asked as a bounds
    // check rather than through `span_lands_in` so that the test puts the question to the mapping itself, which is
    // the layer a consumer reads; `span_lands_in` is what the index asks on every fact.
    let decl = &unit.sources[Path::new("/p/decl.h")];
    let acted_on = decl
        .get(written.start_offset..written.end_offset())
        .unwrap_or_else(|| {
            panic!(
                "the answer does not land in the file it names: {written:?} of {} bytes",
                decl.len()
            )
        });
    assert!(
        acted_on.contains("DECLARE_WIDGET"),
        "the range is the declaration as that file spells it — the invocation, not the body: {acted_on:?}"
    );
}

/// **Taking a file out of the stream keeps every offset where it was.**
///
/// The quarantine path blanks a file's tokens instead of deleting them, and the difference is not cosmetic: the
/// parse that follows maps its declarations back through the **original** span table, so a stream that came out
/// six kilobytes shorter moved every later offset by six kilobytes and filed every declaration after it under the
/// wrong file. Measured on a project that includes `<string>`: `basic_string`'s 93 971-byte class body — the one
/// written in `<xstring>` — was filed under `<__msvc_formatter.hpp>`, whose *forward declaration* of the same name
/// stands 6 100 bytes earlier. Nothing downstream could notice: the name was right, the scope was right, and the
/// range was right for the wrong file.
///
/// Three properties, and each one is what the mapping needs:
///
/// ```text
/// the text is the same length          so an offset in the result is an offset in the original
/// the spans are the original ones      so `written_span` answers about the text that is still there
/// the token is gone from the *parse*   so the file contributes nothing but spaces
/// ```
///
/// **The unit reader no longer does this**, and the reason is worth knowing before reading this as a description of
/// the pipeline: taking a file out of a program because one of its braces was mis-paired costs every declaration in
/// the file, and that is the plan's gate ①. The reader gives up the **pairing** instead
/// (`RenderedUnit::neutralized`: two braces become markers that pair with nothing) and reads the file on its own as
/// well. What survives here is `without`'s own contract, which is still the right answer to "what would this program
/// be without that file" — and the length-preservation it shares with `neutralized` is the property that makes both
/// of them usable.
#[test]
fn taking_a_file_out_of_the_stream_keeps_the_offsets() {
    let files = [
        ("/p/first.h", "struct First { int a; };\n"),
        ("/p/leaky.h", "struct Leaky { int b; };\n"),
        ("/p/third.h", "struct Third { int c; };\n"),
        (
            "/p/main.cpp",
            "#include \"first.h\"\n#include \"leaky.h\"\n#include \"third.h\"\nint use = 1;\n",
        ),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();
    let whole = timeline.cook_the_unit(&unit.sources, &shared, None, true, None);

    let leaky = whole
        .files
        .iter()
        .position(|path| path == Path::new("/p/leaky.h"))
        .expect("the file is in the unit") as u32;
    let mut left_out = std::collections::BTreeSet::new();
    left_out.insert(leaky);
    let without = whole.without(&left_out);

    assert_eq!(
        without.text.len(),
        whole.text.len(),
        "the text is the same length, which is what keeps every offset where it was"
    );
    assert_eq!(
        without.text.find("Third"),
        whole.text.find("Third"),
        "so a declaration after the left-out file is found at the same place"
    );
    assert!(
        !without.text.contains("Leaky"),
        "and the left-out file's own tokens are gone: {}",
        without.text
    );

    // **The mapping still answers about the text that is there**, which is the property the index depends on.
    let third = without.text.find("Third").expect("still in the stream");
    let (file, written) = without
        .written_span(SourceRange::new(third, 5))
        .expect("mapped");
    assert_eq!(
        without.file_of(file),
        Some(Path::new("/p/third.h")),
        "a token after the left-out file still belongs to its own file"
    );
    assert_eq!(
        written.start_offset,
        "struct Third { int c; };\n"
            .find("Third")
            .expect("its own text"),
        "and to its own offset in that file, not to where it stands in the stream"
    );

    // …and the program without it still parses.
    let tree = parse_with_directives(&without.text, ParserConfig::default());
    assert!(tree.get_errors().is_empty(), "{:?}", tree.get_errors());
}

/// **A file that does not balance its braces contributes its tokens anyway, and is named.**
///
/// This is the plan's gate ①, and it used to be all-or-nothing: a frame whose own tokens did not balance was
/// **left out of the stream** entirely, on the reasoning that keeping the text would let its unclosed scope swallow
/// every file spliced after it. The hazard was real and the price was not — a file with one unbalanced brace and
/// eight hundred good declarations contributed **none** of them, which is §4 rule 1 broken in the same way the
/// `crossings == 0` gate broke it one layer up.
///
/// So the text goes in and the crossed pairing is repaired one layer up
/// (`FileIndexer::index_unit_rendering`). This test is at the **cook** level, where the decision is made, and it
/// pins the three things that have to hold together:
///
/// ```text
/// the tokens are in the stream           so the file's declarations can be found at all
/// the file is named in `unbalanced`      so a consumer can doubt it — rule 3
/// the stream does not balance either     which is why the repair one layer up is load-bearing, not optional
/// ```
///
/// The third is the one worth stating out loud: including the text means the **whole-program stream** now carries
/// the imbalance, and the only thing that keeps the next file out of the leaked scope is that the reader finds the
/// crossed brace pair and gives it up. A change that made `brace_crossings` miss this shape would move `Second`
/// inside `Leaky` — so the session-level test
/// (`a_file_that_does_not_balance_its_braces_is_named_and_still_read`) asserts the other end of it.
#[test]
fn a_file_that_does_not_balance_still_contributes_its_tokens() {
    let files = [
        // Opens a namespace and never closes it: what a `/analyze` header does, and what swallows a program.
        (
            "/p/leaky.h",
            "namespace vc_attributes {\nstruct First { int a; };\n",
        ),
        ("/p/second.h", "struct Second { int b; };\n"),
        (
            "/p/main.cpp",
            "#include \"leaky.h\"\n#include \"second.h\"\n",
        ),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();
    let stitched = timeline.cook_the_unit(&unit.sources, &shared, None, true, None);

    // The tokens are in: this is the half gate ① used to take away.
    assert!(
        stitched.text.contains("First"),
        "the unbalanced file's own declaration is in the stream: {}",
        stitched.text
    );
    assert!(
        stitched.text.contains("Second"),
        "and so is the file after it: {}",
        stitched.text
    );

    // It is named, which is what a consumer has to be able to see.
    assert_eq!(
        stitched.unbalanced,
        vec![PathBuf::from("/p/leaky.h")],
        "the file that does not balance is named, and only it"
    );

    // **And the stream carries the imbalance**, which is the fact the repair one layer up exists for. `braces` is
    // `{` minus `}` over the whole stream, so a file that opened one scope too many leaves it **positive** — one
    // closer short, counted backwards.
    assert!(
        stitched.braces > 0,
        "an unclosed `{{` leaves the whole stream one closer short, so the repair is load-bearing: {}",
        stitched.braces
    );

    // Every token still maps back to the file it was written in — the property the whole mapping rests on, and the
    // one a stream built by *skipping* a file never had to be asked about.
    let second = stitched
        .text
        .find("Second")
        .expect("the file after the unbalanced one is in the stream");
    let (file, written) = stitched
        .written_span(SourceRange::new(second, "Second".len()))
        .expect("mapped");
    assert_eq!(
        stitched.file_of(file),
        Some(Path::new("/p/second.h")),
        "a token after the unbalanced file still belongs to its own file"
    );
    assert_eq!(
        written.start_offset,
        "struct Second { int b; };\n"
            .find("Second")
            .expect("its own text"),
        "and to its own offset in that file"
    );
}

/// **A file the caller has no text for is a hole, not an empty file.**
///
/// The two produce different programs, and a census that conflated them would report "the unit parses" about a
/// unit it never read. The hole is counted, the files it named are still stitched (the walk reached them through
/// it), and nothing is invented for the missing file.
#[test]
fn a_file_without_text_is_a_hole_in_the_unit() {
    let files = [
        ("/p/config.h", "#define WIDTH 4\nstruct Cfg { int a; };\n"),
        (
            "/p/api.h",
            "#include \"config.h\"\nstruct Api { int a[WIDTH]; };\n",
        ),
        ("/p/main.cpp", "#include \"api.h\"\n"),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();

    // The same unit, with `api.h`'s text withheld — the shape of an editor whose buffer for it is not loaded.
    let mut partial: HashMap<PathBuf, String> = unit.sources.clone();
    partial.remove(Path::new("/p/api.h"));

    let stitched = timeline.cook_the_unit(&partial, &shared, None, true, None);
    assert_eq!(stitched.missing, 1, "api.h was reached and not read");
    assert!(
        !stitched.text.contains("Api"),
        "nothing was invented for the missing file: {}",
        stitched.text
    );
    assert!(
        stitched.text.contains("Cfg"),
        "and the file *it* included is still stitched, because the walk reached it through the hole: {}",
        stitched.text
    );
}

/// **A macro that declares a type is a declaration in the cooked reading, and points at the invocation.**
///
/// This is the whole reason the index reads the cooked stream: `DECLARE_HANDLE(HWND)` declares `HWND__` and
/// `HWND` to a compiler and *nothing* to a reader of the file's own text, because the declaration is inside the
/// 3 250 declaration names that exist only after expansion — `DECLARE_HANDLE`'s generated structs and members,
/// and — the larger half — the *scopes*: every declaration between `_STD_BEGIN` and `_STD_END` is `std::`-qualified
/// in the cooked reading and at file scope in the raw one, which is the difference between a lookup that finds
/// `std::to_string` and one that does not.
#[test]
fn a_macro_that_declares_a_type_declares_it_in_the_cooked_reading() {
    let declaration = "#define DECLARE_HANDLE(name) struct name##__ { int unused; }; \
                       typedef struct name##__ *name\n";
    let files = [
        ("/p/decl.h", declaration),
        ("/p/api.h", "#include \"decl.h\"\nDECLARE_HANDLE(HWND);\n"),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/api.h", &mut definitions);
    let shared = timeline.definitions();
    let config = CompilerConfig::default();
    let indexer = FileIndexer::new(&unit.files, &config);
    let key = SummaryKey::new(0, 0);

    let api = Path::new("/p/api.h");
    let source = unit.sources.get(api).expect("read");

    // **The raw reading**: the file's own text. `DECLARE_HANDLE(HWND);` is an invocation, and the declaration it
    // stands for is inside `decl.h`'s `#define`, where nothing this file declares lives.
    let raw = indexer.index(api, source, key);
    let raw_names: Vec<&str> = raw.declarations.iter().map(|fact| &*fact.name).collect();
    assert!(
        !raw_names.contains(&"HWND__") && !raw_names.contains(&"HWND"),
        "the raw reading cannot see a declaration that is inside a macro body: {raw_names:?}"
    );

    // **The cooked reading**: the program a compiler sees, indexed and mapped back into the file.
    let (tokens, _) = lex(source, &LexerConfig::default());
    let view = timeline
        .environment_of(api)
        .expect("the unit reaches api.h");
    let macros = FileMacros::new(&view, &shared, None, true);
    let cooked = cook_with(source, &tokens, &macros);
    let rendered = cooked.render();
    assert!(
        rendered.text.contains("HWND__"),
        "the rendering has the declaration: {}",
        rendered.text
    );

    let indexed = indexer.index_rendering(api, &rendered, key);
    let cooked_summary = &indexed.summary;
    let report = indexed.mapped;
    let cooked_names: Vec<&str> = cooked_summary
        .declarations
        .iter()
        .map(|fact| &*fact.name)
        .collect();
    assert!(
        cooked_names.contains(&"HWND__"),
        "the struct the macro declares is a declaration here: {cooked_names:?}"
    );
    assert!(
        cooked_names.contains(&"HWND"),
        "…and the typedef beside it: {cooked_names:?}"
    );
    assert_eq!(report.dropped, 0, "every range landed in the file");
    assert!(report.placed > 0);

    // **And the range points at the invocation**, which is the only place in this file a reader can act on: the
    // declaration's text is in `decl.h`, and `map_into_the_file` reports the call site for exactly that reason.
    let hwnd = cooked_summary
        .declarations
        .iter()
        .find(|fact| fact.name == "HWND__")
        .expect("declared");
    let written = &source[hwnd.range.start_offset..hwnd.range.end_offset()];
    assert!(
        written.contains("DECLARE_HANDLE"),
        "the declaration is reported at the invocation: {written:?}"
    );
}

/// **A definition knows which file it was written in.**
///
/// A `MacroDef` used to be ranges and nothing else, which is a lie in two of the three places a definition can
/// come from: one read from a file is in that file, one that arrived from another file of a walked unit is in
/// *that* file, and one reconstructed from text alone is in no file at all. The map back to files is what made
/// the difference visible — a body token of an inherited macro was reported at its offset in the
/// reconstruction, a position in no file, which a consumer then slices into the file it has.
///
/// This test walks the whole path: the unit reads a definition out of `config.h`, `api.h` invokes it, the source
/// file invokes *that*, and the token the reader ends up with says where each hop was written.
#[test]
fn a_definition_says_which_file_it_was_written_in() {
    let files = [
        ("/p/config.h", "#define WIDTH 4\n"),
        ("/p/api.h", "#include \"config.h\"\n#define API WIDTH\n"),
        ("/p/main.cpp", "#include \"api.h\"\nint v = API;\n"),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();

    let main = Path::new("/p/main.cpp");
    let text = unit.sources.get(main).expect("read");
    let (tokens, _) = lex(text, &LexerConfig::default());
    let view = timeline
        .environment_of(main)
        .expect("the unit reaches main.cpp");
    let macros = FileMacros::new(&view, &shared, None, true);
    let cooked = cook_with(text, &tokens, &macros);
    let rendered = cooked.render();

    // The `4`: written in `config.h`'s `#define WIDTH 4`, pasted by `api.h`'s `#define API WIDTH`, invoked in
    // main.cpp.
    let four = cooked
        .tokens
        .iter()
        .find(|token| token.text() == "4")
        .expect("the expansion is in the stream");
    // **Anchored on the digit rather than on the spaces around it.** This used to search for `" 4 "`, which is a
    // claim about the renderer's whitespace and not about the expansion: the stream spells `int v = 4;`, so the
    // assertion was red while the thing it is named after — "the expansion is in the rendering" — was true, and the
    // token above had already been found. Three tests in this file broke on exactly that, which is what a formatting
    // assertion does the first time a renderer's spacing moves. This fixture has no other `4`.
    let at = rendered
        .text
        .find('4')
        .expect("the expansion is in the rendering");

    // **Where it was written is not this file**, and the map says so rather than handing over an offset that
    // belongs to a reconstruction.
    assert_eq!(
        rendered.written_at(at),
        None,
        "the spelling of `4` is in config.h, not in main.cpp"
    );
    // **Where to report it is this file**: the invocation the reader can see.
    let reported = rendered.reported_at(at).expect("a place to report");
    assert_eq!(
        &text[reported.start_offset..reported.end_offset()],
        "API",
        "a diagnostic lands on the call site"
    );

    // **Navigation lands in the right file**: the innermost definition that can be pointed at is `WIDTH`, and it
    // is in `config.h` — a consumer turns the frame into a path and opens it.
    let (file, name_at) = four.navigation_at().expect("a definition in a file");
    let config = Path::new("/p/config.h");
    let macros::MacroFile::Frame(frame) = file else {
        panic!("`WIDTH` was not written in the file being cooked: {file:?}");
    };
    assert_eq!(
        timeline.frame_file(frame),
        Some(config),
        "the frame names config.h"
    );
    let config_text = unit.sources.get(config).expect("read");
    assert_eq!(
        &config_text[name_at.start_offset..name_at.end_offset()],
        "WIDTH",
        "and the range is the macro's name, in that file"
    );

    // **A macro the file itself wrote is in the file itself**: the other side of the same question, on one
    // fixture, so that "the map says another file" cannot pass by saying it everywhere.
    let local = [("/p/local.cpp", "#define HERE 7\nint v = HERE;\n")];
    let unit = Unit::new(&local);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/local.cpp", &mut definitions);
    let shared = timeline.definitions();
    let path = Path::new("/p/local.cpp");
    let text = unit.sources.get(path).expect("read");
    let (tokens, _) = lex(text, &LexerConfig::default());
    let view = timeline.environment_of(path).expect("reached");
    let macros = FileMacros::new(&view, &shared, None, true);
    let cooked = cook_with(text, &tokens, &macros);
    let rendered = cooked.render();
    let seven = cooked
        .tokens
        .iter()
        .find(|token| token.text() == "7")
        .expect("the expansion");
    let at = rendered.text.find('7').expect("in the rendering");
    let written = rendered.written_at(at).expect("written in this file");
    assert_eq!(
        &text[written.start_offset..written.end_offset()],
        "7",
        "a body token of a file's own macro is at the body, in this file"
    );
    assert_eq!(
        seven.navigation_at().expect("a definition in a file").0,
        macros::MacroFile::Here
    );
}

/// **A file cooks the same through the unit as through a table of its own.**
///
/// The one-walk path stopped building a table per file: it reads the unit's definitions **once**
/// ([`TranslationUnit::definitions`]) and answers each query positionally (`FileMacros`). That is a different
/// mechanism for the same question, and the only thing that matters about it is that the answer is the same — a
/// binding that is in force in one reading and not in the other changes what the cooker pastes, which shows up
/// much later as a parse that reads something else.
///
/// So this test cooks every file of a fixture **twice**: once from the shared unit, once from the table the
/// per-file reading built, and compares the rendered text byte for byte. The fixture is chosen to put every layer
/// of the new state under the comparison: a definition inside a taken `#if` (the in-force channel, which is the
/// newest layer), a conditional definition the seed decides, an `#undef` in the middle of a file (which must
/// shadow what the include brought in from that offset on), and a name the seed also carries.
#[test]
fn a_file_cooks_the_same_through_the_unit_as_through_a_table_of_its_own() {
    let files = [
        (
            "/p/config.h",
            "#ifndef _CONFIG_H_\n\
             #define _CONFIG_H_\n\
             #ifdef __cplusplus\n\
             #define SA(id) id\n\
             #else\n\
             #define SA(id) SA_##id\n\
             #endif\n\
             #define OBJECT 1\n\
             #endif\n",
        ),
        (
            "/p/api.h",
            "#include \"config.h\"\n\
             #define LATE(x) (x)\n\
             int f = OBJECT + LATE(2);\n\
             #undef OBJECT\n\
             int g = SA(GG);\n",
        ),
        (
            "/p/main.cpp",
            "#include \"api.h\"\n\
             #define LATE(x) [x]\n\
             int h = OBJECT;\n\
             LATE(3)\n",
        ),
    ];

    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);

    // The unit's definitions, read once — what replaced the per-file table build.
    let shared = timeline.definitions();

    let mut rendered_something_the_reading_can_be_told_apart_by = false;

    for (path, text) in &files {
        let path = Path::new(path);
        let view = timeline
            .environment_of(path)
            .unwrap_or_else(|| panic!("the unit reaches {}", path.display()));

        // The reading that builds a table for this file…
        let per_file_definitions = ParsedDefinitions::new();
        let configuration = configuration_from_environment_and(&view, true, &per_file_definitions);

        // …and the reading that reads the unit once and answers positionally.
        let file_macros = FileMacros::new(&view, &shared, None, true);

        let (tokens, _) = lex(text, &LexerConfig::default());
        let from_the_table = cook_with(text, &tokens, &configuration.table);
        let from_the_unit = cook_with(text, &tokens, &file_macros);

        // The precondition of the comparison, asserted rather than assumed: this file really does expand
        // something from outside itself, so "they agree" is not "both rendered an empty stream". (A header of
        // nothing but directives renders to nothing, and that is correct — `config.h` is exactly that.)
        rendered_something_the_reading_can_be_told_apart_by |=
            !from_the_table.render().text.trim().is_empty();

        assert_eq!(
            from_the_unit.render().text,
            from_the_table.render().text,
            "{} cooked differently through the unit than through its own table",
            path.display()
        );
    }

    assert!(
        rendered_something_the_reading_can_be_told_apart_by,
        "the fixture rendered nothing at all, so the comparison above was vacuous"
    );

    // **The seed is the oldest layer**, and the order is the whole of what makes the shared state equal to the
    // table it replaced: a name the unit defines wins over the compiler's own, a name the unit says nothing about
    // still comes from the seed, and a name the unit has **said something else** about is settled by that and not
    // by the seed.
    //
    // Asked of `main.cpp`'s view, and that is the point rather than a detail: `config.h`'s own `#define`s are not
    // in `config.h`'s environment — a file does not inherit its own facts, which is the contract
    // `TranslationUnit::environment_at` documents and the parser relies on (it reads the file's own `#define`s out
    // of the text). `main.cpp` includes `api.h`, so for *it* those facts are the unit's.
    let builtins = "#define LATE 99\n#define OBJECT 99\n#define _FROM_THE_SEED_ 1\n";
    let (tokens, _) = lex(builtins, &LexerConfig::default());
    let seed = preprocess(builtins, &tokens).macros;

    let body_of = |definition: &macros::MacroDef| -> String {
        definition
            .body
            .significant()
            .map(|token| token.text().to_string())
            .collect()
    };
    let root = timeline.root_environment();
    let with_seed = FileMacros::new(&root, &shared, Some(&seed), true);

    assert_eq!(
        with_seed.definition("LATE").map(body_of),
        Some("(x)".to_string()),
        "api.h's `#define LATE(x) (x)` arrives through the include and is in force over the seed's `99` \
         (main.cpp's own `LATE(x) [x]` is the *own* layer, which the cook adds — not this one)"
    );
    assert!(
        with_seed.definition("_FROM_THE_SEED_").is_some(),
        "a name only the seed defines still reaches the cook — that is what the oldest layer is for"
    );
    // **A gap this round did not change, asserted so that it stays visible.** api.h `#undef`s `OBJECT`, and the
    // unit knows it — but the cook's table has no way to say "not defined": an entry that said so would have to
    // shadow the seed, and the environment's `#undef` facts are not entries at all (an `#undef` is not a
    // definition, which is what `for_each_definition` yields). So the seed's `99` comes back. It did before this
    // round too — the per-file table had the same hole for the same reason, and the readings are byte-identical —
    // so this is a *known gap* rather than a behaviour this round introduced. Fixing it means a third state in
    // the layer ("certainly not defined here"), which is worth doing on purpose and with its own measurement.
    assert_eq!(
        with_seed.definition("OBJECT").map(body_of),
        Some("99".to_string()),
        "the unit's `#undef` does not reach the cook's table — see the note above"
    );
    assert!(
        with_seed.definition("_NOBODY_SAYS_").is_none(),
        "and a name nobody defines is nobody's: the seed does not invent one"
    );
}
/// **A header the stream holds twice declares its member once.**
///
/// An unguarded header included twice is spliced twice — that is what a preprocessor does, and the cook keeps doing
/// it — so the unit's per-slice facts hold every declaration of that header twice, at the same offsets. The merge
/// that files one reading per path used to concatenate them, and the answer was a class with two members named
/// `EndLine`: measured on a real project whose *cached* rendering held one header eighteen times, the member list
/// answered 108 members and a hover drew thirteen-odd identical lines. A declaration is a position in a file, and
/// the same position read twice is one declaration.
#[test]
fn a_header_the_stream_holds_twice_declares_its_member_once() {
    let files = [
        (
            "/p/range.h",
            "struct FormatRange {\n    unsigned long EndLine;\n    unsigned long EndCol;\n};\n",
        ),
        (
            "/p/main.cpp",
            "#include \"range.h\"\n#include \"range.h\"\n",
        ),
    ];
    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();
    let stitched = timeline.cook_the_unit(&unit.sources, &shared, None, true, None);

    // **The premise**: the stream really does hold the header twice. If the cook learns to drop the second
    // inclusion, this fails first and says why — the rule below would then be untested rather than wrong.
    assert_eq!(
        stitched.text.matches("struct FormatRange").count(),
        2,
        "an unguarded header included twice is spliced twice:\n{}",
        stitched.text
    );

    let configuration = CompilerConfig::default();
    let indexer = FileIndexer::new(&unit.files, &configuration);
    let indexed =
        indexer.index_unit_rendering(Path::new("/p/main.cpp"), &stitched, SummaryKey::new(0, 0));
    let (_, cooked) = indexed
        .files
        .iter()
        .find(|(path, _)| path.ends_with("range.h"))
        .expect("the header is one entry of the reading");
    let named = |wanted: &str| {
        cooked
            .declarations
            .iter()
            .filter(|fact| fact.name == wanted)
            .count()
    };
    assert_eq!(
        named("FormatRange"),
        1,
        "one class, however many inclusions"
    );
    assert_eq!(named("EndLine"), 1, "one member, however many inclusions");
    assert_eq!(named("EndCol"), 1, "and its neighbours are not lost either");
    assert_eq!(cooked.declarations.len(), 3, "{:?}", cooked.declarations);
}

/// **A function a program read files carries its parameters.**
///
/// A unit is **one** parse: every `DeclFact::parameters` handle is issued against one store, and the facts are then
/// split by the file each was written in. When the split dropped that store, every function a program read filed
/// answered **zero** parameters — measured as `test_cpp/containers.cpp` calling
/// `std::lexicographical_compare(first, last, first2, last2, pred)` (five parameters) and the `argument-count` check
/// reporting *"takes 0 argument(s) and this call passes more"* about MSVC's `xutility`. This pins the table at the
/// two layers a consumer asks: the reading's own store, and the index that files it.
#[test]
fn a_function_filed_by_a_program_read_carries_its_parameters() {
    let files = [
        (
            "/p/api.h",
            "int compare(const char *first, const char *last, int scale);\n",
        ),
        (
            "/p/main.cpp",
            "#include \"api.h\"\nint use(void) { return compare(nullptr, nullptr, 1); }\n",
        ),
    ];
    let unit = Unit::new(&files);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();
    let stitched = timeline.cook_the_unit(&unit.sources, &shared, None, true, None);
    let configuration = CompilerConfig::default();
    let indexer = FileIndexer::new(&unit.files, &configuration);
    let indexed =
        indexer.index_unit_rendering(Path::new("/p/main.cpp"), &stitched, SummaryKey::new(0, 0));
    let (path, cooked) = indexed
        .files
        .iter()
        .find(|(path, _)| path.ends_with("api.h"))
        .expect("the header is one entry of the reading");
    let fact = cooked
        .declarations
        .iter()
        .find(|fact| fact.name == "compare")
        .expect("the function is one of its declarations");
    assert_eq!(
        cooked.parameters.get(fact.parameters).map(<[_]>::len),
        Some(3),
        "the reading's own table resolves the fact it filed"
    );

    // **And the index answers the same through the reading it filed** — the defect was invisible at the reading's
    // own store only because that store was empty, so the second half is the one the check actually asked.
    let mut index = ProjectIndex::new();
    index.insert_cooked_in_a_program(path, 1, cooked.clone());
    let inserted = index
        .cooked_declarations(path)
        .expect("the reading is in the index");
    let inserted = inserted
        .iter()
        .find(|fact| fact.name == "compare")
        .expect("the reading is in the index");
    let parameters = index.parameter_facts_of(path, inserted);
    assert_eq!(parameters.len(), 3, "the index resolves all three");
    assert_eq!(parameters[0].name.as_deref(), Some("first"));
}

/// **The environment fingerprint of one file in one unit** — the number the rendering cache is keyed by.
fn fingerprint_of(unit: &Unit, timeline: &TranslationUnit, path: &str) -> u64 {
    let path = Path::new(path);
    let text = unit.sources.get(path).expect("the file has text");
    let (tokens, _) = lex(text, &LexerConfig::default());
    let view = timeline.environment_of(path).expect("the unit reaches it");
    view.environment_fingerprint(text, &tokens)
}

/// **Two programs that include the same header in the same state agree about it** — and a program that changes what
/// the header can see does not. This is what makes a header's rendering shareable between translation units, which is
/// the whole point of keying one by its environment.
#[test]
fn a_header_has_one_fingerprint_per_environment() {
    let unit = Unit::new(&[
        (
            "/p/shared.h",
            "#define SHARED 1\nstruct Shared { int x; };\n",
        ),
        ("/p/a.cpp", "#include \"shared.h\"\n#define A_ONLY 1\n"),
        ("/p/b.cpp", "#include \"shared.h\"\n#define B_ONLY 2\n"),
        ("/p/c.cpp", "#define SHARED 2\n#include \"shared.h\"\n"),
    ]);
    let mut definitions = MacroDefinitions::default();
    let a = unit.timeline_of("/p/a.cpp", &mut definitions);
    let b = unit.timeline_of("/p/b.cpp", &mut definitions);
    let c = unit.timeline_of("/p/c.cpp", &mut definitions);

    let in_a = fingerprint_of(&unit, &a, "/p/shared.h");
    let in_b = fingerprint_of(&unit, &b, "/p/shared.h");
    assert_eq!(
        in_a, in_b,
        "two programs that include the header in the same state must share its reading"
    );
    assert_ne!(
        in_a,
        fingerprint_of(&unit, &c, "/p/shared.h"),
        "a program that defines SHARED before including it renders the header differently"
    );
}

/// **A macro the file cannot reach is not part of its environment.** Hashing the whole table would make every
/// header unique to its program; the closure starts at the names the file writes.
#[test]
fn a_macro_the_file_never_mentions_does_not_change_its_fingerprint() {
    // The macro is defined *before* the include, in both programs, and mentioned by neither — the environment
    // differs and the reading cannot.
    let unit = Unit::new(&[
        ("/p/shared.h", "struct Shared { int x; };\n"),
        ("/p/a.cpp", "#define UNUSED 1\n#include \"shared.h\"\n"),
        ("/p/b.cpp", "#define UNUSED 2\n#include \"shared.h\"\n"),
    ]);
    let mut definitions = MacroDefinitions::default();
    let a = unit.timeline_of("/p/a.cpp", &mut definitions);
    let b = unit.timeline_of("/p/b.cpp", &mut definitions);
    assert_eq!(
        fingerprint_of(&unit, &a, "/p/shared.h"),
        fingerprint_of(&unit, &b, "/p/shared.h"),
        "`UNUSED` is not a name `shared.h` writes, so it cannot change its rendering"
    );
}

/// **A definition reached through another definition counts.** `chain.h` writes `A`, `A` stands for `B`, and `B`
/// differs: the expansion of `A` differs, so the reading does. Hashing only `A`'s own body — which is the same text
/// `B` in both — would be the unsound half of the shortcut this design must not take.
/// **A macro removed at the end of a header is still in force at a use before the removal.**
///
/// `JSON_TRY` is defined by nlohmann/json's included `macro_scope.hpp` and removed by its included
/// `macro_unscope.hpp` at the end of `json.hpp`. A cook of a use between those two includes must expand it. The unit's
/// last binding for the name is the `#undef`, so a positional lookup that only asked for the last binding rejected it
/// and the use stayed written as `JSON_TRY` in the rendering — which is how every member after the first
/// `JSON_TRY` block came to be indexed with no class scope.
#[test]
fn a_macro_removed_after_a_use_is_still_in_force_at_the_use() {
    let unit = Unit::new(&[
        ("/p/macro_scope.h", "#define JSON_TRY try\n"),
        ("/p/macro_unscope.h", "#undef JSON_TRY\n"),
        (
            "/p/main.cpp",
            "#include \"macro_scope.h\"\n\
             void f() { JSON_TRY { } }\n\
             #include \"macro_unscope.h\"\n",
        ),
    ]);
    let mut definitions = MacroDefinitions::default();
    let timeline = unit.timeline_of("/p/main.cpp", &mut definitions);
    let shared = timeline.definitions();
    let path = Path::new("/p/main.cpp");
    let text = unit.sources.get(path).expect("read");
    let view = timeline.environment_of(path).expect("reached");
    let macros = FileMacros::new(&view, &shared, None, true);
    let use_at = text.find("JSON_TRY").expect("the use") + 1;
    let found = macros
        .definition_at("JSON_TRY", use_at)
        .expect("the definition is in force before the later undef");
    assert_eq!(
        found
            .body
            .significant()
            .next()
            .map(|token| token.text.as_str()),
        Some("try"),
        "and it is the definition, not the removal"
    );

    let (tokens, _) = lex(text, &LexerConfig::default());
    let cooked = cook_with(text, &tokens, &macros);
    let rendered = cooked.render();
    assert!(
        !rendered.text.contains("JSON_TRY"),
        "the cook expands the use: {}",
        rendered.text
    );
    assert!(
        rendered.text.contains("try"),
        "into the body the macro wrote: {}",
        rendered.text
    );
}

#[test]
fn a_macro_reached_through_a_body_is_part_of_the_environment() {
    let unit = Unit::new(&[
        ("/p/chain.h", "int x = A;\n"),
        (
            "/p/h1.cpp",
            "#define B 1\n#define A B\n#include \"chain.h\"\n",
        ),
        (
            "/p/h2.cpp",
            "#define B 2\n#define A B\n#include \"chain.h\"\n",
        ),
    ]);
    let mut definitions = MacroDefinitions::default();
    let one = unit.timeline_of("/p/h1.cpp", &mut definitions);
    let two = unit.timeline_of("/p/h2.cpp", &mut definitions);

    assert_ne!(
        fingerprint_of(&unit, &one, "/p/chain.h"),
        fingerprint_of(&unit, &two, "/p/chain.h"),
        "`A`'s body is `B`, and `B` renders `1` in one program and `2` in the other"
    );
}

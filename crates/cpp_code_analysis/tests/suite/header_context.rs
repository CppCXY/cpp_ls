//! **A header read in the translation unit that includes it** — the declarations a macro definition unlocks.
//!
//! A header has no configuration of its own. `globals.h` in neovim declares the editor's globals as
//!
//! ```c
//! EXTERN VisualState Visual INIT( = { .mode = 'v' });        // globals.h:453
//! ```
//!
//! with `EXTERN` and `INIT` defined in `macros_defs.h`, a path that resolves only with the translation unit's `-I`
//! flags. Read **on its own**, the header cannot find that include, `EXTERN` and `INIT` are plain names, and sixteen
//! lines parse as expressions (`expected ';' after expression`); every declaration after the first of them is lost.
//!
//! The engine files a cooked reading **per program** (`ProjectIndex::insert_cooked_in_a_program`), exactly so that a
//! header read by two translation units can answer differently — so the declaration is in the index, filed under the
//! program that read it. What these tests pin is that a query made **from** that translation unit finds it: the
//! name lookup has to ask for the reading of the asking program, not for the header's own.

use cpp_code_analysis::include;
use cpp_code_analysis::{
    CompilerConfig, HeaderContextTarget, Known, MemoryFiles, OpenDocuments, Session, SessionFiles,
    WatchFilter,
};

/// A session whose project is `files`, with `args` as the project's compile flags.
fn session_of(files: &[(&str, &str)], args: &[&str]) -> Session<MemoryFiles> {
    let mut memory = MemoryFiles::new();
    let mut paths = Vec::new();
    for (path, text) in files {
        memory = memory.with_file(*path, *text);
        paths.push(std::path::PathBuf::from(path));
    }
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    // **The include path, spelled the way the configuration loads it.** `extra_args` are folded into a file's
    // command by `CompilerConfig::for_file`, which needs a compilation database entry to fold them into — a test
    // project with no database states its search path directly.
    let config = CompilerConfig {
        root: Some(std::path::PathBuf::from("/p")),
        include_paths: args
            .iter()
            .filter_map(|argument| argument.strip_prefix("-I"))
            .map(include::config::IncludePath::user)
            .collect(),
        ..CompilerConfig::default()
    };
    let mut session = Session::with_config("/p", providers, WatchFilter::new("/p"), config);
    session.add_project_files(paths.clone());
    for path in &paths {
        session.load(path);
        session.want_cooked_reading(path);
    }
    session.index_everything();
    session
}

/// **The header's `-I` is the translation unit's**, and the declaration it unlocks is visible from that unit.
///
/// This is the shape that produced 135 `undefined-name` findings on neovim's own source: the global is declared, the
/// file that uses it includes the header, and the header parses only with the flags of the file that includes it.
#[test]
fn a_declaration_a_macro_unlocks_in_a_header_is_visible_from_the_unit_that_included_it() {
    let session = session_of(
        &[
            (
                "/p/include/macros.h",
                "#define EXTERN extern\n#define INIT(...)\n",
            ),
            (
                "/p/include/globals.h",
                "#include \"include/macros.h\"\n\
                 typedef int colnr_T;\n\
                 EXTERN colnr_T dollar_vcol INIT( = -1);\n",
            ),
            (
                "/p/a.c",
                "#include \"include/globals.h\"\n\
                 void f(void) { dollar_vcol = 1; }\n",
            ),
        ],
        &["-I/p"],
    );

    let found = session
        .index()
        .definition("dollar_vcol", std::path::Path::new("/p/a.c"));
    let Known::Yes(found) = &found else {
        panic!("`dollar_vcol` is declared in `globals.h`: {found:?}");
    };
    let fact = session
        .definition_fact(found)
        .expect("the answer resolves through the index");
    assert_eq!(fact.name.as_str(), "dollar_vcol");
    assert_eq!(
        session.index().type_spelling_of(fact).as_deref(),
        Some("colnr_T"),
        "the type the header writes"
    );
}

/// **The header's own reading stays its own answer.** A file that includes nothing must not see the declaration the
/// other translation unit's flags unlocked — that would be the answer of a program it is not part of.
#[test]
fn the_unlocked_declaration_is_not_visible_from_a_file_that_does_not_include_the_header() {
    let session = session_of(
        &[
            (
                "/p/include/macros.h",
                "#define EXTERN extern\n#define INIT(...)\n",
            ),
            (
                "/p/include/globals.h",
                "#include \"include/macros.h\"\n\
                 typedef int colnr_T;\n\
                 EXTERN colnr_T dollar_vcol INIT( = -1);\n",
            ),
            (
                "/p/a.c",
                "#include \"include/globals.h\"\n\
                 void f(void) { dollar_vcol = 1; }\n",
            ),
            ("/p/b.c", "void g(void) { }\n"),
        ],
        &["-I/p"],
    );

    let found = session
        .index()
        .definition("dollar_vcol", std::path::Path::new("/p/b.c"));
    assert!(
        !matches!(found, Known::Yes(_)),
        "`b.c` neither includes the header nor shares a program with the file that does: {found:?}"
    );
}

/// **The hop from a header names the include line in the unit that reads it.**
///
/// Two translation units include the same header and neither is its sibling, so the include graph decides: the
/// shallowest root, smallest path within a level — `a.c` — and the target carries the `#include` that made it a
/// context. The other unit is still offered, so a client can let the reader choose.
#[test]
fn a_headers_context_is_the_unit_that_reads_it_and_the_line_that_names_it() {
    let session = session_of(
        &[
            ("/p/include/items.h", "int items_count(void);\n"),
            (
                "/p/src/a.c",
                "#include \"../include/items.h\"\nvoid a(void) { }\n",
            ),
            (
                "/p/src/b.c",
                "#include \"../include/items.h\"\nvoid b(void) { }\n",
            ),
        ],
        &["-I/p"],
    );

    let targets = session.header_context_targets(std::path::Path::new("/p/include/items.h"));
    let files: Vec<String> = targets
        .iter()
        .map(|target| target.file.to_string_lossy().replace('\\', "/"))
        .collect();
    assert_eq!(
        files,
        vec!["/p/src/a.c".to_string(), "/p/src/b.c".to_string()],
        "the include graph resolves the context, and the other unit is offered"
    );
    let line = targets[0]
        .at
        .expect("`a.c` includes the header, so the hop has a line");
    let source = "#include \"../include/items.h\"\nvoid a(void) { }\n";
    assert_eq!(
        line.start_offset, 0,
        "the directive the context is written with"
    );
    assert!(line.end_offset() <= source.len());
    assert!(
        targets[1].at.is_some(),
        "`b.c` includes it too, so its hop has a line"
    );
}

/// **A source with a sibling header is the context of it, in both directions** — even when the source never includes
/// the header, which is the shape a project that relies on the pair rather than on the include writes.
#[test]
fn a_sibling_pair_is_a_context_both_ways() {
    let session = session_of(
        &[
            ("/p/widget.h", "int widget_size(void);\n"),
            ("/p/widget.cpp", "int widget_size(void) { return 0; }\n"),
        ],
        &["-I/p"],
    );

    let from_header = session.header_context_targets(std::path::Path::new("/p/widget.h"));
    assert_eq!(
        from_header,
        vec![HeaderContextTarget {
            file: std::path::PathBuf::from("/p/widget.cpp"),
            at: None,
        }],
        "the source beside it, with no include line to point at"
    );

    let from_source = session.header_context_targets(std::path::Path::new("/p/widget.cpp"));
    assert_eq!(
        from_source,
        vec![HeaderContextTarget {
            file: std::path::PathBuf::from("/p/widget.h"),
            at: None,
        }],
        "and the header it exists for"
    );
}

/// **A source is the context of only the headers whose own resolution comes back to it.** `b.c` includes `items.h`
/// but the include graph (and no sibling) resolves the header to `a.c`, so the header is `a.c`'s business and not
/// `b.c`'s. The direction matters: a client switching from `b.c` must not be told it owns a header it merely sees.
#[test]
fn a_source_owns_only_the_headers_that_resolve_to_it() {
    let session = session_of(
        &[
            ("/p/include/items.h", "int items_count(void);\n"),
            ("/p/src/a.c", "#include \"../include/items.h\"\n"),
            ("/p/src/b.c", "#include \"../include/items.h\"\n"),
        ],
        &["-I/p"],
    );

    let a = session.header_context_targets(std::path::Path::new("/p/src/a.c"));
    assert_eq!(
        a.iter()
            .map(|target| target.file.to_string_lossy().replace('\\', "/"))
            .collect::<Vec<_>>(),
        vec!["/p/include/items.h".to_string()],
        "the shallowest root is the context"
    );

    let b = session.header_context_targets(std::path::Path::new("/p/src/b.c"));
    assert!(
        b.is_empty(),
        "`items.h` resolves to `a.c`, so `b.c` does not own it: {b:?}"
    );
}

/// **A file outside the pair answers nothing**: a module interface states its own family, and a text file is not a
/// source of anything.
#[test]
fn a_file_outside_the_pair_has_no_context() {
    let session = session_of(
        &[
            ("/p/widget.cppm", "export module widget;\n"),
            ("/p/notes.txt", "nothing to compile\n"),
        ],
        &["-I/p"],
    );
    for path in ["/p/widget.cppm", "/p/notes.txt"] {
        assert!(
            session
                .header_context_targets(std::path::Path::new(path))
                .is_empty(),
            "{path} is not one half of the pair"
        );
    }
}

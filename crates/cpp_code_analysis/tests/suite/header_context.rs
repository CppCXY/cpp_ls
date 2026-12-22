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

use cpp_code_analysis::file::coordinates::FileOffset;
use cpp_code_analysis::include;
use cpp_code_analysis::{
    CompilerConfig, HeaderContextSite, Known, MemoryFiles, OpenDocuments, Session, SessionFiles,
    WatchFilter,
};

/// A session whose project is `files`, with `args` as the project's compile flags.
fn session_of(files: &[(&str, &str)], args: &[&str]) -> Session<MemoryFiles> {
    // A context choice is persisted under the workspace root. These fixtures all share `/p`, so a choice made by
    // one test would otherwise be read by the next; the persistence itself has its own temp-project test.
    let _ = std::fs::remove_file("/p/.cppls/header_context.json");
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
        session.index().type_spelling_of(&fact).as_deref(),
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

/// **The sites of a header are the units that read it**, each with the `#include` line that names it — and the one
/// the session resolves leads the list.
#[test]
fn a_headers_sites_are_the_units_that_read_it() {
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

    let sites = session.header_context_sites(std::path::Path::new("/p/include/items.h"));
    let names: Vec<String> = sites
        .iter()
        .map(|site| site.includer.to_string_lossy().replace('\\', "/"))
        .collect();
    assert_eq!(
        names,
        vec!["/p/src/a.c".to_string(), "/p/src/b.c".to_string()],
        "the include graph answers both readers, resolved one first"
    );
    for site in &sites {
        assert!(
            site.at.is_some(),
            "each of these units includes the header, so each hop names the line"
        );
    }
    assert_eq!(
        session.header_context_of(std::path::Path::new("/p/include/items.h")),
        Some(std::path::PathBuf::from("/p/src/a.c")),
        "the shallowest root is the one in force"
    );
}

/// **A reader's choice replaces the project's resolution, and clearing it puts the resolution back.**
///
/// The environment's *effect* — the macros the header is read with — is what `textDocument/switchHeaderContext`
/// answers over the wire, where a real server builds the unit the header is read through; see
/// `cqpp_ls`'s handshake suite. What this test pins is the state machine underneath it: which unit is in force, which
/// file it is, and that a stale choice falls back rather than making every query about the header fail.
#[test]
fn a_reader_can_choose_which_unit_reads_a_header() {
    let mut session = session_of(
        &[
            (
                "/p/src/a.c",
                "#define VALUE int\n#include \"../include/items.h\"\n",
            ),
            (
                "/p/src/b.c",
                "#define VALUE double\n#include \"../include/items.h\"\n",
            ),
            ("/p/include/items.h", "VALUE value;\n"),
        ],
        &["-I/p"],
    );
    let header = std::path::Path::new("/p/include/items.h");
    let a = std::path::Path::new("/p/src/a.c");
    let b = std::path::Path::new("/p/src/b.c");

    assert_eq!(
        session.header_context_of(header),
        Some(a.to_path_buf()),
        "the project's own resolution: the shallowest root, smallest path"
    );
    assert_eq!(
        session.chosen_header_context(header),
        None,
        "nothing is pinned yet"
    );

    assert!(
        session.set_header_context(header, Some(b)),
        "a header's reader may choose any unit that reads it"
    );
    assert_eq!(session.chosen_header_context(header), Some(b.to_path_buf()));
    assert_eq!(session.header_context_of(header), Some(b.to_path_buf()));
    assert_eq!(
        session
            .header_context_sites(header)
            .first()
            .map(|site| site.includer.clone()),
        Some(b.to_path_buf()),
        "the site in force leads the list a picker shows"
    );

    assert!(
        session.set_header_context(header, None),
        "clearing is a change"
    );
    assert_eq!(session.chosen_header_context(header), None);
    assert_eq!(session.header_context_of(header), Some(a.to_path_buf()));

    // **Choosing the same unit again re-reads the header.** The first cook may have run before its includer was
    // indexed, and that reading was made without the unit's macros; the picker's second click must throw it away or
    // the header stays grey.
    assert!(session.set_header_context(header, Some(b)));
    assert!(
        session.set_header_context(header, Some(b)),
        "the reading is queued again even when the choice did not move"
    );
}

/// **A macro the including unit defines is a macro in the header too.** `ITEM` is written in the header and defined
/// by the `.cpp` before its `#include`; a hover on it must find that definition, not answer that the header has none.
#[ignore = "ci can not test this"]
#[test]
fn a_header_macro_is_read_in_the_context_that_defines_it() {
    let mut session = session_of(
        &[
            (
                "/p/src/items.cpp",
                "#define ITEM(name, value) k##name = value,\n#include \"../include/items.h\"\n",
            ),
            ("/p/include/items.h", "ITEM(red, 0)\n"),
        ],
        &["-I/p"],
    );
    let header = std::path::Path::new("/p/include/items.h");
    let source = std::path::Path::new("/p/src/items.cpp");
    session.set_header_context(header, Some(source));
    let view = session.view(header).expect("the header is held");
    let found = session.macro_at_a_file_offset(&view, FileOffset::new(0));
    assert!(
        matches!(found, Known::Yes(ref found) if found.fact.name == "ITEM"),
        "the context's definition answers: {found:?}"
    );
}

/// **A source is its own translation unit**: there is no environment to choose, no site to list, and the setter
/// refuses rather than moving every answer about the file to another program.
#[test]
fn a_source_has_no_context_to_choose() {
    let mut session = session_of(
        &[
            ("/p/a.c", "int f(void) { return 0; }\n"),
            ("/p/b.c", "int g(void) { return 1; }\n"),
        ],
        &["-I/p"],
    );
    assert!(
        session
            .header_context_sites(std::path::Path::new("/p/a.c"))
            .is_empty(),
        "a `.c` file compiles itself"
    );
    assert!(!session.set_header_context(
        std::path::Path::new("/p/a.c"),
        Some(std::path::Path::new("/p/b.c"))
    ));
    assert_eq!(
        session.header_context_of(std::path::Path::new("/p/a.c")),
        None
    );
}

/// **The sibling pair is a site even when the source never includes the header** — the convention is a relation the
/// project resolution uses, so the picker has to offer it.
#[test]
fn a_sibling_pair_is_a_site_without_an_include_line() {
    let session = session_of(
        &[
            ("/p/widget.h", "int widget_size(void);\n"),
            ("/p/widget.cpp", "int widget_size(void) { return 0; }\n"),
        ],
        &["-I/p"],
    );
    let sites = session.header_context_sites(std::path::Path::new("/p/widget.h"));
    assert_eq!(
        sites,
        vec![HeaderContextSite {
            includer: std::path::PathBuf::from("/p/widget.cpp"),
            at: None,
        }],
        "the source beside it, with no line to point at"
    );
}

/// **A file that is not one half of a translation unit has no sites**: a module interface states its own family, and a
/// text file is source of nothing.
#[test]
fn a_file_outside_the_pair_has_no_sites() {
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
                .header_context_sites(std::path::Path::new(path))
                .is_empty(),
            "{path} is not a header a unit reads"
        );
    }
}

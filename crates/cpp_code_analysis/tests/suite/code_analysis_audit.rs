//! **The Phase 0 regressions from [`docs/cpp-code-analysis-audit.md`]** — the four wrong answers the audit found,
//! written as the shapes a reader writes.
//!
//! Each test is here because the failure it pins is **silent**: the analysis answered something that looks like a
//! type, a completion or a context, and the answer was wrong. A test that only asserted "not empty" would have passed
//! before the fix, so each one names the exact answer.

use std::path::PathBuf;

use cpp_code_analysis::file;
use cpp_code_analysis::{
    CompilerConfig, Known, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};
use cpp_parser::features::LanguageConfig;

/// A session over `files`, indexed and cooked, so a query can be asked of a rendering.
fn session_with(files: &[(&str, &str)]) -> Session<MemoryFiles> {
    session_with_config(files, CompilerConfig::default())
}

/// The same, with the project's own configuration — a C file's standard is the case this exists for.
fn session_with_config(files: &[(&str, &str)], config: CompilerConfig) -> Session<MemoryFiles> {
    let mut memory = MemoryFiles::new();
    for (path, text) in files {
        memory = memory.with_file(*path, *text);
    }
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config("/p", providers, WatchFilter::new("/p"), config);
    session.add_project_files(files.iter().map(|(path, _)| PathBuf::from(path)));
    session.index_everything();
    for (path, _) in files {
        session.want_cooked_reading(std::path::Path::new(path));
    }
    session.index_everything();
    session
}

/// The type of the **last** use of `spelling`, as the query layer answers it.
fn type_of_the_last_use(
    session: &Session<MemoryFiles>,
    path: &str,
    spelling: &str,
) -> Option<String> {
    let view = session.view(path)?;
    let at = session
        .view_of_the_file(path)
        .and_then(|written| written.source.rfind(spelling))?;
    let reading = view.reading_offset_of(file::coordinates::FileOffset::new(at))?;
    match session.type_at(&view, reading) {
        Known::Yes(found) => Some(found.type_of),
        _ => None,
    }
}

/// The labels a completion offers at `offset`.
fn labels_at(session: &Session<MemoryFiles>, path: &str, offset: usize) -> Vec<String> {
    let Some(view) = session.view(path) else {
        return Vec::new();
    };
    session
        .completions(&view, file::coordinates::FileOffset::new(offset))
        .items
        .iter()
        .map(|item| item.label.clone())
        .collect()
}

/// **A `const T&` parameter deduces `T`.** `identity_const(42)` is `int`; the string decomposition of the parameter
/// list matched only a bare `T` or `T&`, so `const T&` matched nothing and the template parameter name was left in
/// the answer — a type that is not a type.
#[test]
fn a_const_reference_parameter_deduces_the_template_argument() {
    let source = "\
template <class T>
auto identity_const(const T& value) {
    return value;
}

void f() {
    auto result = identity_const(42);
    result;
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    assert_eq!(
        type_of_the_last_use(&session, "/p/a.cpp", "result").as_deref(),
        Some("int"),
        "`identity_const(42)` returns `int`, not the template parameter's name"
    );
}

/// **A qualified concept constrains its parameter.** `n::A auto a` must complete `a.` with the members `n::A`'s
/// requires-expression names; the text reader took the word before `auto`, which is `n::A`, and looked it up as one
/// name — so the constraint resolved to nothing and the member list was empty.
#[test]
fn a_qualified_concepts_members_are_completed() {
    let source = "\
namespace n {
template <class T>
concept A = requires(T a) { a.foo; };
}

auto f(n::A auto a) {
    a.
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let at = source
        .find("a.\n")
        .expect("the fixture writes the member access")
        + 2;
    let labels = labels_at(&session, "/p/a.cpp", at);
    assert!(
        labels.iter().any(|label| label == "foo"),
        "`n::A` requires `a.foo`, so the member list holds it: {labels:?}"
    );
}

/// **A requires-clause constrains its parameter too.** `template <class T> requires n::A<T>` — the clause's typed
/// condition names `n::A`, and the completion inside the body must offer what the concept requires. The old text
/// reader cut the clause at `&&` and took the first word, so a qualified concept became `n`.
#[test]
fn a_requires_clause_constrains_its_parameter() {
    let source = "\
namespace n {
template <class T>
concept A = requires(T a) { a.foo; };
}

template <class T>
requires n::A<T>
void f(T a) {
    a.
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let at = source
        .find("a.\n")
        .expect("the fixture writes the member access")
        + 2;
    let labels = labels_at(&session, "/p/a.cpp", at);
    assert!(
        labels.iter().any(|label| label == "foo"),
        "`n::A<T>` requires `a.foo`, so the member list holds it: {labels:?}"
    );
}

/// **A template head's constraint is a typed parameter's constraint.** `template <n::A T>` — the head's parameter
/// is a `TemplateParameter`, and the concept is the qualified name its specifier sequence writes.
#[test]
fn a_head_constraint_constrains_its_parameter() {
    let source = "\
namespace n {
template <class T>
concept A = requires(T a) { a.foo; };
}

template <n::A T>
void f(T a) {
    a.
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let at = source
        .find("a.\n")
        .expect("the fixture writes the member access")
        + 2;
    let labels = labels_at(&session, "/p/a.cpp", at);
    assert!(
        labels.iter().any(|label| label == "foo"),
        "`n::A` constrains `T`, so the member list holds `foo`: {labels:?}"
    );
}

/// **A C file is offered C's vocabulary, not C++'s.** `static_cast` and `static_assert` are not words a C compiler
/// knows, and offering them in a `.c` file is a claim that is false.
#[test]
fn a_c_file_is_not_offered_cxx_keywords() {
    let source = "int f(void) {\n    st\n}\n";
    // **A C standard without C++'s words.** `static_assert`/`constexpr` are C23 keywords, so a project that says C23
    // may use them; a project that says C11 may not.
    let config = CompilerConfig::default().with_language(LanguageConfig::c11());
    let session = session_with_config(&[("/p/a.c", source)], config);
    let at = source.find("st\n").expect("the fixture writes the prefix") + 2;
    let labels = labels_at(&session, "/p/a.c", at);
    assert!(
        labels.iter().any(|label| label == "static"),
        "the C storage class is offered: {labels:?}"
    );
    assert!(
        labels.iter().any(|label| label == "struct"),
        "the C record keyword is offered: {labels:?}"
    );
    for cxx_only in [
        "static_cast",
        "static_assert",
        "namespace",
        "nullptr",
        "noexcept",
    ] {
        assert!(
            !labels.iter().any(|label| label == cxx_only),
            "`{cxx_only}` is not a C keyword, and a C file must not be offered it: {labels:?}"
        );
    }
}

/// **A C identifier is a name, even where C++ has a keyword.** `new` is an ordinary identifier in C17 and a keyword
/// in C++; the written tree used for the completion's context was parsed with the C++ defaults, so the context at
/// `new` was not a name and the variable was not offered.
#[test]
fn a_c_identifier_named_like_a_cxx_keyword_is_completed() {
    let source = "int new = 1;\nint read(void) {\n    return new\n}\n";
    let session = session_with(&[("/p/a.c", source)]);
    let at = source
        .rfind("new\n")
        .expect("the fixture returns the variable")
        + 3;
    let labels = labels_at(&session, "/p/a.c", at);
    assert!(
        labels.iter().any(|label| label == "new"),
        "`new` is a variable here, so it is a name the cursor can complete: {labels:?}"
    );
}

/// **The request layer does not parse the file it was asked about.** A completion, a hover, a selection and a jump
/// all read `Session::written_view`, which is the session's cached parse of the file's own text; a fresh
/// `CppParser::parse` per request was 400 ms for 2.7 MB, and it read a C file with C++'s defaults.
#[test]
fn the_request_layer_does_not_reparse_the_written_file() {
    for file in [
        "src/session/completion/request.rs",
        "src/session/navigation.rs",
        "src/session/queries.rs",
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let source = std::fs::read_to_string(&path).expect("the crate's own source");
        let code: String = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("CppParser::parse("),
            "{file} parses a file in a request path; read Session::written_view instead"
        );
    }
}

/// **The context reader borrows the text; it does not materialise the whole tree.** `root.text().to_string()` is a
/// copy of the file on every context question, and the reader only needs a line, a directive or a qualifier.
#[test]
fn the_context_reader_does_not_materialise_the_whole_tree() {
    for file in [
        "src/session/completion/context.rs",
        "src/session/completion/request.rs",
        "src/session/navigation.rs",
        "src/session/queries.rs",
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let source = std::fs::read_to_string(&path).expect("the crate's own source");
        let code: String = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("root.text().to_string()"),
            "{file} copies a whole file's text per request; pass the view's `source` instead"
        );
    }
}

/// **A type or parameter list is split by a bracket-aware splitter, never a bare comma.** `int(pair<int, int>)` is
/// one parameter; a `split(',')` makes it two and the wrong answer then propagates through overloads and conversions.
#[test]
fn types_and_parameters_are_not_split_on_a_bare_comma() {
    for file in ["src/sema/types.rs", "src/index/project/deductions.rs"] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
        let source = std::fs::read_to_string(&path).expect("the crate's own source");
        let code: String = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for bare in [".split(',')", ".rsplit(',')"] {
            assert!(
                !code.contains(bare),
                "{file} splits a type list on a bare comma (`{bare}`); use `split_arguments`/`written_parameters`"
            );
        }
    }
}

/// **A declaration table is created at an entry point, never inside a query that was given one.** `ShapeTable` is a
/// function of one tree, and building it per query is what made a diagnostics pass quadratic; an internal function
/// that takes `shapes` and then calls `ShapeTable::new()` is the mistake this pins. Every such function now passes
/// its caller's table, and the `new()` calls that remain are the public entry points that have none to take.
#[test]
fn a_declaration_table_is_created_only_at_an_entry_point() {
    let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/index/project");
    let mut checked = 0;
    for entry in std::fs::read_dir(&directory).expect("the crate's own source") {
        let path = entry.expect("a source file").path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).expect("the crate's own source");
        let lines: Vec<&str> = source.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            if !line.contains("ShapeTable::new()") {
                continue;
            }
            let mut signature = String::new();
            for back in (0..=at).rev() {
                let trimmed = lines[back].trim_start();
                if trimmed.starts_with("fn ")
                    || trimmed.starts_with("pub fn ")
                    || trimmed.starts_with("pub(crate) fn ")
                {
                    let end = (back + 8).min(at);
                    signature = lines[back..=end].join(" ");
                    break;
                }
            }
            assert!(
                !signature.contains("shapes: &sema::declarations::ShapeTable")
                    && !signature.contains("shapes: &ShapeTable"),
                "{}:{} creates a ShapeTable inside a query that already takes one; pass it through",
                path.file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("?"),
                at + 1
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "the guard found no ShapeTable::new() to watch");
}

/// **A view reads its syntax once.** The inlay buckets, the concept index and the declaration table are functions of
/// one tree, and the view is where they are cached: asking twice returns the same value, and the table a query is
/// handed is the view's own rather than a fresh one per request.
#[test]
fn a_view_reads_its_syntax_once() {
    let session = session_with(&[("/p/a.cpp", "auto f() { return 1; }\n")]);
    let view = session.view_of_the_file("/p/a.cpp").expect("a view");
    assert!(
        std::ptr::eq(view.syntax(), view.syntax()),
        "the second ask is the first analysis, not a second walk"
    );
    assert!(
        std::ptr::eq(view.shapes(), view.syntax().shapes()),
        "the declaration table a query reads is the view's"
    );
}

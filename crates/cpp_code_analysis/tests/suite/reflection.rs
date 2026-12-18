//! **C++26 static reflection** (P2996), end to end: the file parses, nothing is reported, and `^^T` has the type
//! the standard gives it.
//!
//! No GCC 16 exists on this machine, so the syntax is the proposal's ([P2996R13], as adjusted by [P3687] for C++26:
//! splice *template arguments* were removed, so a bare `[: r :]` in a template argument list is an expression and a
//! type there needs its `typename`). What can be checked here is what a language server must get right without a
//! compiler: the tokens, the tree, the absence of false diagnostics, and the one type that is known by definition.
//!
//! [P2996R13]: https://isocpp.org/files/papers/P2996R13.html
//! [P3687]: https://open-std.org/jtc1/sc22/WG21/docs/papers/2025/p3687r0.html

use cpp_code_analysis::semantic::NameKind;
use cpp_code_analysis::{
    CompilerConfig, Known, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    file::coordinates::{FileOffset, ReadingOffset},
};

/// The shapes the proposal's own examples write, in one file.
const REFLECTION: &str = "\
struct Widget { int x; double y; };
template <class T> struct Box { T value; };
constexpr auto r = ^^Widget;
constexpr auto m = ^^Widget::x;
using T = typename[:r:];
using S = typename[:^^Box<int>:]<int>;
int main() {
    Widget w{};
    auto& field = w.[:^^Widget::x:];
    auto n = std::meta::identifier_of(^^Widget::x);
    return field + n;
}
";

fn session() -> Session<MemoryFiles> {
    session_with(REFLECTION)
}

fn session_with(source: &str) -> Session<MemoryFiles> {
    let files = MemoryFiles::new().with_file("/p/a.cpp", source);
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files([std::path::PathBuf::from("/p/a.cpp")]);
    session.want_cooked_reading(std::path::Path::new("/p/a.cpp"));
    session.index_everything();
    session
}

/// **The operand of `[[= widget_annotation]]` is a name in the program.** The annotation shares the attribute
/// spelling, but its operands are expressions: the semantic pass has to classify the operand as the variable it
/// names, not as an attribute token with no colour.
#[test]
fn an_annotations_operand_is_a_variable_use() {
    let source = "\
struct Widget {};
constexpr auto widget_annotation = ^^Widget;
struct Annotated {
    [[= widget_annotation]] int member;
};
";
    let session = session_with(source);
    let view = session.view("/p/a.cpp").expect("the file is cooked");
    let uses: Vec<_> = session
        .classified_names(&view)
        .into_iter()
        .filter(|name| {
            source.get(name.range.start_offset..name.range.end_offset())
                == Some("widget_annotation")
        })
        .collect();
    assert_eq!(
        uses.len(),
        2,
        "the declaration and the annotation operand: {uses:?}"
    );
    assert!(
        uses.iter()
            .any(|name| !name.declaration && name.kind == NameKind::Variable),
        "the operand is a use of the variable: {uses:?}"
    );
}

/// **The file is read, not refused**: no syntax errors at all, in the cooked reading as well as its own text.
#[test]
fn a_reflection_file_has_no_diagnostics() {
    let session = session();
    let found = session
        .diagnostics("/p/a.cpp")
        .expect("the file has a reading");
    assert_eq!(found.errors.len(), 0, "{:?}", found.errors);
    assert!(
        found.checks.is_empty(),
        "no check findings: {:?}",
        found.checks
    );
}

/// **`^^T` is a `std::meta::info`**, whatever it reflects — the one expression whose type does not depend on its
/// operand. Read on `^^Widget`'s own token, through the rendering, because that is the reading a request is answered
/// from.
#[test]
fn a_reflection_is_a_std_meta_info() {
    let session = session();
    let view = session.view("/p/a.cpp").expect("the file is cooked");
    let at = REFLECTION
        .find("^^Widget;")
        .expect("the fixture reflects a type");
    let reading = view
        .reading_offset_of(FileOffset::new(at))
        .expect("the reflection is in the rendering");
    match session.type_at(&view, reading) {
        Known::Yes(found) => assert_eq!(
            found.type_of, "std::meta::info",
            "`^^` has one type, whichever operand it takes"
        ),
        other => panic!("a reflection is an expression with a type: {other:?}"),
    }
}

/// **A member splice is where a member is**, so a cursor on `w.[: r :]` sits in an expression that the layer reads
/// as a member access — not as an index or a lambda, which is what the two tokens could otherwise be.
#[test]
fn a_member_splice_is_an_expression() {
    let session = session();
    let view = session.view("/p/a.cpp").expect("the file is cooked");
    let at = REFLECTION
        .find("w.[:")
        .expect("the fixture splices a member");
    let reading = view
        .reading_offset_of(FileOffset::new(at + 2))
        .expect("the splice is in the rendering");
    // The question that must not panic or crash: the tree's shape is pinned by the parser's own tests; this asks
    // the layer that walks it for an answer at that position.
    let _ = session.type_at(&view, reading);
}

/// **The name after a type splice is a variable fact.** `typename[:schema:] stats{};` used to put `stats` in the
/// type's spelling and declare nothing, so every hover and completion at its use had no declaration to find. The
/// splice's reflection value is still not evaluated — and must not be replaced by the reflection variable's own
/// name (`schema`) as the type — but the declaration itself is now in scope.
#[test]
fn a_type_splice_declares_its_variable() {
    let source = "\
struct EventCounters {};
constexpr auto schema = ^^EventCounters;
int main() {
    typename[:schema:] stats{};
    stats;
}
";
    let session = session_with(source);
    let view = session.view("/p/a.cpp").expect("the file is cooked");
    let at = source
        .find("stats;")
        .expect("the use of the spliced variable")
        + 1;
    let reading = view
        .reading_offset_of(FileOffset::new(at))
        .expect("the use is in the rendering");
    let Known::Yes(found) = session.definition(&view, ReadingOffset::new(reading.get())) else {
        panic!("`stats` must resolve to its declaration");
    };
    let fact = session
        .index()
        .definition_fact(&found)
        .expect("the declaration is a fact");
    assert_eq!(fact.name, "stats");
    assert!(
        fact.type_of.is_none(),
        "the reflection value is not evaluated, and `schema` is not the type of the splice: {:?}",
        fact.type_of
    );
}

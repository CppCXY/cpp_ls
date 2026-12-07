//! **Class template argument deduction** — the language's guides, not a table of standard-library names.
//!
//! Every fixture here declares the class template the use names. That is the point: a class called `pair` in a user
//! project is not `std::pair`, and the answer has to come from the declaration the file can see — an explicit guide,
//! an implicit guide built from a constructor, or C++20's aggregate pairing.

use cpp_code_analysis::FileView;
use cpp_code_analysis::Known;
use cpp_code_analysis::ParameterHint;
use cpp_code_analysis::TypeHint;
use cpp_code_analysis::TypeHintKind;
use cpp_code_analysis::file;
use cpp_code_analysis::sema;
use cpp_code_analysis::{
    CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};
use cpp_parser::SourceRange;

fn session_with(files: &[(&str, &str)]) -> Session<MemoryFiles> {
    let mut memory = MemoryFiles::new();
    for (path, source) in files {
        memory = memory.with_file(*path, *source);
    }
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files(
        files
            .iter()
            .map(|(path, _)| std::path::PathBuf::from(*path)),
    );
    for (path, _) in files {
        session.want_cooked_reading(std::path::Path::new(path));
    }
    session.index_everything();
    session
}

fn type_of_use(session: &Session<MemoryFiles>, view: &FileView, needle: &str) -> Option<String> {
    let at = view
        .source
        .find(needle)
        .unwrap_or_else(|| panic!("the fixture uses `{needle}`"));
    // A needle that includes the opening brace (`pair{`) or the separator after a name (`x,`) still points at the
    // **name**, which is the expression whose type the question is about.
    let name = needle.trim_end_matches(['{', ',', ']']);
    match session.type_at(
        view,
        file::coordinates::ReadingOffset::new(at + name.len() - 1),
    ) {
        Known::Yes(found) => Some(found.type_of),
        _ => None,
    }
}

fn hints_for(source: &str) -> Vec<TypeHint> {
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    session.type_hints(&view, SourceRange::new(0, view.source.len()))
}

fn inlay_hints_for(source: &str) -> Vec<ParameterHint> {
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    session.inlay_hints(&view, SourceRange::new(0, view.source.len()))
}

/// **A `>` inside parentheses is an operator, not the end of the template-id.** The standard's `array` guide
/// returns `array<enable_if_t<(sizeof...(Rest) > 0), T>, Rest...>`; a scanner that counted the comparison's `>` as
/// the outer close lowered the whole return type as one opaque name and skipped the guide.
#[test]
fn a_greater_than_inside_parentheses_does_not_end_the_template_id() {
    let parsed =
        sema::types::parse_type_spelling("array<enable_if_t<(sizeof...(Rest) > 0), T>, Rest...>");
    assert_eq!(
        parsed.class_name(),
        Some("array"),
        "the outer template-id is still `array`"
    );
}

/// `std::pair pair{1, 2}` is a `pair<int, int>` through its constructor, and a member written `T2` is substituted.
#[test]
fn a_pair_deduces_from_its_constructor_and_substitutes_its_members() {
    let source = "\
namespace std {
template <class T1, class T2>
struct pair {
    T1 first;
    T2 second;
    pair(const T1&, const T2&);
};
}
void f() {
    std::pair pair{1, 2};
    int value = pair.second;
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");

    assert_eq!(
        type_of_use(&session, &view, "pair{").as_deref(),
        Some("std::pair<int, int>"),
        "the constructor's parameters deduce both class arguments"
    );
    assert_eq!(
        type_of_use(&session, &view, "pair.second").as_deref(),
        Some("int"),
        "`second` is `T2`, and `T2` is `int` for this use"
    );
}

/// **C++20's aggregate deduction through a single array field.** `std::array` stores its elements as `T[N]`, so the
/// braced list is N elements of `T` — not one field named `_M_elems`, and not a name table's special case.
#[test]
fn an_array_deduces_its_element_and_extent_from_an_aggregate_field() {
    let source = "\
namespace std {
template <class T, unsigned long N>
struct array {
    T _M_elems[N];
};
}
void f() {
    std::array array{6, 7, 8};
    auto [x, y, z] = array;
    (void)x;
    (void)y;
    (void)z;
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");

    assert_eq!(
        type_of_use(&session, &view, "array{").as_deref(),
        Some("std::array<int, 3>"),
        "the array field's element type and its count deduce `T` and `N`"
    );
    for name in ["x,", "y,", "z]"] {
        assert_eq!(
            type_of_use(&session, &view, name).as_deref(),
            Some("int"),
            "`{name}` is one element of the array"
        );
    }

    let hints = inlay_hints_for(source);
    assert!(
        hints.iter().all(|hint| hint.name != "_M_elems"),
        "the aggregate's implementation field is never named: {hints:?}"
    );
    let type_hints = hints_for(source);
    let structured: Vec<&str> = type_hints
        .iter()
        .filter(|hint| hint.kind == TypeHintKind::StructuredBinding)
        .map(|hint| hint.label.as_str())
        .collect();
    assert_eq!(
        structured,
        ["int", "int", "int"],
        "a structured binding over the deduced array is three ints"
    );
}

/// **A variadic explicit guide** — the standard's `tuple` shape, with no constructor and no member walk.
#[test]
fn a_variadic_guide_deduces_every_element() {
    let source = "\
namespace std {
struct string { string(const char*); };
template <class... Ts>
struct tuple { };
template <class... Ts>
tuple(Ts...) -> tuple<Ts...>;
}
void f() {
    std::tuple tuple{1, 2.5, std::string{\"three\"}};
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");

    assert_eq!(
        type_of_use(&session, &view, "tuple{").as_deref(),
        Some("std::tuple<int, double, std::string>"),
        "a pack parameter binds one argument per element, and the pack expands in the return type"
    );
}

/// **`std::initializer_list<T>` consumes the whole braced list** — `vector<int>` from three `int`s, with the
/// allocator parameter's default left undeduced.
#[test]
fn an_initializer_list_constructor_consumes_the_whole_list() {
    let source = "\
namespace std {
template <class T, class Alloc = int>
struct vector {
    vector(std::initializer_list<T>);
};
}
void f() {
    std::vector v{1, 2, 3};
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");

    assert_eq!(
        type_of_use(&session, &view, "v{").as_deref(),
        Some("std::vector<int>"),
        "the elements all agree, and the defaulted allocator is not printed"
    );
}

/// **The two return-argument forms a standard-library guide writes** — `enable_if_t<cond, T>`'s last type argument,
/// and a pack's element count. The count is a value template argument and displays as the number; the model has a
/// `ComputedType::Value` node for it, so it is never a `Named` spelling.
#[test]
fn a_guide_return_reads_enable_if_and_a_pack_count() {
    let source = "\
namespace std {
template <class T, class... Rest>
struct array { };
template <class T, class... Rest>
array(T, Rest...) -> array<enable_if_t<(true), T>, 1 + sizeof...(Rest)>;

template <class... Ts>
struct Counter { };
template <class... Ts>
Counter(Ts...) -> Counter<sizeof...(Ts)>;
}
void f() {
    std::array a{1, 2, 3};
    std::Counter c{1, 2};
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");

    assert_eq!(
        type_of_use(&session, &view, "a{").as_deref(),
        Some("std::array<int, 3>"),
        "`enable_if_t` contributes its last type, and `1 + sizeof...(Rest)` contributes 2 + 1"
    );
    assert_eq!(
        type_of_use(&session, &view, "c{").as_deref(),
        Some("std::Counter<2>"),
        "`sizeof...(Ts)` is the pack's length"
    );
}

/// **A guide in the header that declares the class.** The use is in a `.cpp`; the class and its guide are in the
/// header, and the engine has to read the declaring file's tree rather than the use's.
#[test]
fn a_guide_is_read_from_the_file_that_declares_the_class() {
    let header = "\
namespace lib {
template <class T>
struct Box { T value; };
template <class T>
Box(T) -> Box<T>;
}
";
    let source = "\
#include \"box.h\"
void f() {
    lib::Box box{7};
}
";
    let session = session_with(&[("/p/box.h", header), ("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");

    assert_eq!(
        type_of_use(&session, &view, "box{").as_deref(),
        Some("lib::Box<int>"),
        "the guide is declared in the header, and the use is in the .cpp"
    );
}

/// **A guide and a constructor are candidates together.** The guide says `Box<double>` and the constructor's implicit
/// guide says `Box<int>`; choosing either would be guessing, so the answer is `Unknown`.
#[test]
fn a_guide_and_a_constructor_that_disagree_are_unknown() {
    let source = "\
template <class T>
struct Box {
    Box(T);
};
Box(int) -> Box<double>;
void f() {
    Box box{7};
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let at = view.source.find("box{").expect("the fixture") + 1;
    let answer = session.type_at(&view, file::coordinates::ReadingOffset::new(at));

    assert!(
        matches!(answer, Known::Unknown(_)),
        "two surviving candidates that disagree answer neither: {answer:?}"
    );
}

/// **A hand-written guide**, an **implicit constructor guide**, and an **aggregate** — the three kinds of declaration
/// that answer the same question.
#[test]
fn a_user_class_deduces_through_a_guide_a_constructor_and_an_aggregate() {
    let guide = "\
template <class T>
struct Guide {
    Guide(const char*);
    T value;
};
template <class T>
Guide(T) -> Guide<T>;
void f() { Guide box{7}; }
";
    let constructor = "\
template <class T>
struct Constructed {
    T value;
    Constructed(T);
};
void f() { Constructed box{7}; }
";
    let aggregate = "\
template <class T>
struct Aggregate {
    T value;
};
void f() { Aggregate box{7}; }
";

    for (source, expected) in [
        (guide, "Guide<int>"),
        (constructor, "Constructed<int>"),
        (aggregate, "Aggregate<int>"),
    ] {
        let session = session_with(&[("/p/a.cpp", source)]);
        let view = session.view("/p/a.cpp").expect("the file is held");
        assert_eq!(
            type_of_use(&session, &view, "box{").as_deref(),
            Some(expected),
            "the declaration that states the rule answers it: {source}"
        );
    }
}

/// **Two candidates that disagree are not a deduction.** `Box<T, U>` has one guide for each reading of the two
/// arguments; the answer is `Unknown`, not one of them chosen by position.
#[test]
fn disagreeing_candidates_are_unknown() {
    let source = "\
template <class T, class U>
struct Box {
    Box(T, U);
};
template <class T, class U>
Box(T, U) -> Box<T, U>;
template <class T, class U>
Box(T, U) -> Box<U, T>;
void f() {
    Box box{1, 2.5};
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let at = view.source.find("box{").expect("the fixture") + 1;
    let answer = session.type_at(&view, file::coordinates::ReadingOffset::new(at));

    assert!(
        matches!(answer, Known::Unknown(_)),
        "two disagreeing guides answer neither instantiation: {answer:?}"
    );
}

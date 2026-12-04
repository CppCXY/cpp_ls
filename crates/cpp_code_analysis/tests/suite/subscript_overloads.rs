//! **A subscript on a class reached through an alias** — `ns::Json table; table["k"]`, where `Json` is `Table` in
//! another file.
//!
//! The overload ranking needs the class's **whole overload set** (`member_candidates`), and that query is a *scope*
//! posting keyed by the class's **qualified** name. Following an alias handed it the target's own spelling, which is
//! written unqualified inside the alias's namespace — `namespace ns { using Json = Table; }` — so the query asked for
//! `Table` and found nothing while `members_of("Table")` listed every member. With no candidates the ranking never
//! ran and the *first* declaration was taken:
//!
//! ```text
//! ns::Json table; table[0]     int&     ✓  the first declaration happens to be the one `0` selects
//! ns::Json table; table["k"]   int&     ✗  a compiler answers `double&`
//! ```
//!
//! Both classes below are declared in a header, so the query takes the index branch — the one the qualification
//! belongs to. A class in the file being edited is read from its own scope tree, where the name is already the one
//! the bindings were filed under, which is why the defect needed two files to be visible.

use cpp_code_analysis::file::coordinates::FileOffset;
use cpp_code_analysis::{
    CompilerConfig, Known, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};

const HEADER: &str = "\
#pragma once
namespace ns {

struct Table {
    int& operator[](int at);
    double& operator[](const char* key);
};

struct Boxed {
    using reference = int&;
    using const_reference = const int&;
    reference operator[](int at);
    const_reference operator[](int at) const;
};

using Json = Table;
using Crate = Boxed;

}
";

const SOURCE: &str = "\
#include \"t.h\"

int by_index(ns::Json table) { return table[0]; }
double by_key(ns::Json table) { return table[\"k\"]; }
int by_const(const ns::Crate crate) { return crate[0]; }
int by_mutable(ns::Crate boxed) { return boxed[0]; }
";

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
    session.want_cooked_reading(std::path::Path::new("/p/a.cpp"));
    session.index_everything();
    session.load(std::path::Path::new("/p/a.cpp"));
    session
}

/// The type of the subscript whose spelling is `expression` — the offset is the byte of its `[`, so the question lands
/// on the index expression rather than on the base or the index.
fn the_type_of_the_subscript(
    session: &Session<MemoryFiles>,
    source: &str,
    expression: &str,
) -> String {
    let view = session.view("/p/a.cpp").expect("the file has a rendering");
    let at = source
        .find(expression)
        .unwrap_or_else(|| panic!("{expression} is written"));
    let bracket = at + expression.find('[').expect("a bracket");
    let reading = view
        .reading_offset_of(FileOffset::new(bracket))
        .expect("the cursor is in the rendering");
    match session.type_at(&view, reading) {
        Known::Yes(found) => found.type_of,
        other => format!("{other:?}"),
    }
}

#[test]
fn the_arguments_choose_the_overload_through_an_alias() {
    let session = session_with(&[("/p/t.h", HEADER), ("/p/a.cpp", SOURCE)]);

    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "table[0]"),
        "int&",
        "an `int` index selects `int& operator[](int)`"
    );
    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "table[\"k\"]"),
        "double&",
        "a `const char*` key selects `double& operator[](const char*)`, the second declaration"
    );
}

#[test]
fn the_objects_constness_chooses_the_overload_through_an_alias() {
    let session = session_with(&[("/p/t.h", HEADER), ("/p/a.cpp", SOURCE)]);

    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "crate[0]"),
        "const int&",
        "a `const` object can only call the `const` overload"
    );
    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "boxed[0]"),
        "int&",
        "while a mutable object keeps the non-const one"
    );
}

/// **The standard containers' `reference` chain, answered structurally** — `std::string` is
/// `basic_string<char>`, and `reference` is the class's own `value_type&`.
///
/// ```text
/// string::operator[]          reference
///   string                    basic_string<char>       a class alias
///     basic_string::reference value_type&
///       value_type            char
/// ```
///
/// Every step is a member's computed type and a class alias; nothing is printed and parsed. The `const` case goes
/// through the same alias step and must keep the qualifier the *use* wrote (`const std::string`), which is why the
/// `const` overload is the one chosen.
#[test]
fn the_standard_reference_chain_answers_the_element_type() {
    const HEADER: &str = "\
#pragma once
namespace std {

template <class Char>
class basic_string {
public:
    using value_type = Char;
    using reference = value_type&;
    using const_reference = const value_type&;

    reference operator[](unsigned long at);
    const_reference operator[](unsigned long at) const;
};

using string = basic_string<char>;

template <class T>
class vector {
public:
    using value_type = T;
    using reference = value_type&;
    using const_reference = const value_type&;

    reference operator[](unsigned long at);
    const_reference operator[](unsigned long at) const;
};

}
";

    const SOURCE: &str = "\
#include \"t.h\"

std::string text;
const std::string fixed_text;
std::vector<int> numbers;
const std::vector<int> fixed_numbers;

char &mutable_char() { return text[0]; }
const char &constant_char() { return fixed_text[0]; }
int &mutable_number() { return numbers[0]; }
const int &constant_number() { return fixed_numbers[0]; }
";

    let session = session_with(&[("/p/t.h", HEADER), ("/p/a.cpp", SOURCE)]);

    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "text[0]"),
        "char&",
        "`std::string`'s `reference` is `char&` once the class alias and `value_type` are resolved"
    );
    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "fixed_text[0]"),
        "const char&",
        "a `const std::string` calls the `const_reference` overload and stays const"
    );
    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "numbers[0]"),
        "int&",
        "`std::vector<int>::reference` is `value_type&` with `T = int`"
    );
    assert_eq!(
        the_type_of_the_subscript(&session, SOURCE, "fixed_numbers[0]"),
        "const int&",
        "and the `const` vector's is `const int&`"
    );
}

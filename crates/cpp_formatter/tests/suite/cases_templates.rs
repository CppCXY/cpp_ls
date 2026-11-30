//! **Category: templates** — inline cases, no files, no clang-format at test time.
//!
//! Each case is a pair of strings: the input as written, and the text this formatter must produce for it. The pairs
//! were taken from clang-format 22.1.3 for the same style that `style()` documents, so the expected side is the
//! oracle's answer rather than whatever this implementation happened to print.

use cpp_formatter::config::Style;
use cpp_formatter::format_file;

/// Format `input` with this project's style and compare against the oracle's answer, then re-format the answer.
///
/// The second half is the property a user feels: formatting text that is already formatted has to leave it alone.
#[track_caller]
fn check(input: &str, expected: &str) {
    let style = style();
    let path = std::path::Path::new("snippet.cpp");
    let actual = format_file(path, input, &style);
    // The trailing newline is the *source's* (the formatter preserves its absence), so the cases compare the
    // content and leave the file's final byte to `trim_end_matches` on both sides.
    let actual = actual.trim_end_matches('\n');
    let expected = expected.trim_end_matches('\n');
    assert_eq!(
        actual, expected,
        "formatting drifted\ninput:\n{input}\nexpected:\n{expected}\nactual:\n{actual}"
    );
    let again = format_file(path, expected, &style);
    assert_eq!(again, expected, "the expected text is not a fixed point");
}

/// The style the expected strings were produced with.
fn style() -> Style {
    let mut style = Style::preset("LLVM").expect("LLVM is a preset");
    style.set_from_text("IndentWidth", "4");
    style.set_from_text("ContinuationIndentWidth", "8");
    style.set_from_text("ColumnLimit", "0");
    style
}

/// `04_alias`
#[test]
fn templates_04_alias() {
    check(
        r#"using Alias = std::map<int, int>;"#,
        r#"using Alias = std::map<int, int>;"#,
    );
}

/// `07_function_block`
#[test]
fn templates_07_function_block() {
    check(
        r#"template <typename T>
T id(T v) {
    return v;
}"#,
        r#"template <typename T>
T id(T v) {
    return v;
}"#,
    );
}

/// `08_struct_block`
#[test]
fn templates_08_struct_block() {
    check(
        r#"template <typename T, int N=3>
struct B {
    T a[N];
};"#,
        r#"template <typename T, int N = 3>
struct B {
    T a[N];
};"#,
    );
}

/// `09_alias_block`
#[test]
fn templates_09_alias_block() {
    check(
        r#"using Alias = std::map<int,int>;"#,
        r#"using Alias = std::map<int, int>;"#,
    );
}

/// `10_variadic_block`
#[test]
fn templates_10_variadic_block() {
    check(
        r#"template <typename... Args>
void v(Args &&...args) {
    (void)sizeof...(args);
}"#,
        r#"template <typename... Args>
void v(Args &&...args) {
    (void)sizeof...(args);
}"#,
    );
}

/// `11_concept_block`
#[test]
fn templates_11_concept_block() {
    check(
        r#"template <typename T>
concept C = requires(T t) {
    t.size();
};"#,
        r#"template <typename T>
concept C = requires(T t) {
    t.size();
};"#,
    );
}

/// `12_specialization_block`
#[test]
fn templates_12_specialization_block() {
    check(
        r#"template <>
struct B<int,1> {
    int a;
};"#,
        r#"template <>
struct B<int, 1> {
    int a;
};"#,
    );
}

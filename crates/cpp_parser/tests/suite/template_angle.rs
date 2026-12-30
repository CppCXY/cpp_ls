//! **`<` after a name the file declares**: is it a template argument list or a comparison?
//!
//! The C++ expression grammar decides the `<` ambiguity structurally — read the argument list and give it back
//! if what follows cannot follow a template-id. That is not enough for `x < (1 << 2) >> 1`: the lookahead pairs
//! the `<` with the first `>` of the `>>`, and the remaining `>` looks like an ordinary comparison, so the tree
//! is well formed, lossless and silently wrong. The name before the `<` settles it, and these tests pin both
//! sides of that decision.

use crate::common;
use cpp_parser::{CppSyntaxKind, ParserConfig};

fn count(source: &str, kind: CppSyntaxKind) -> usize {
    common::parse_with_directives(source, ParserConfig::default())
        .get_red_root()
        .descendants()
        .filter(|node| CppSyntaxKind::from(node.kind()) == kind)
        .count()
}

fn parses(source: &str) {
    let tree = common::parse_with_directives(source, ParserConfig::default());
    assert_eq!(
        tree.get_errors(),
        [],
        "{source:?} must parse cleanly, got {:?}",
        tree.get_errors()
    );
    assert_eq!(tree.to_source_text(), source, "{source:?} stays lossless");
}

/// **A comparison and two shifts are not a template-id.**
///
/// These are the three shapes the C fix covered; C++ had the same silent wrong tree. `x` is a parameter here,
/// and the local and file-scope declarations below cover the other places a value name comes from.
#[test]
fn a_value_compared_and_shifted_is_not_a_template_id() {
    let cases = [
        "int f(int x) { return x < (1 << 2) >> 1; }\n",
        "int f(long long x) { return x < ((long long)(1)) >> 3; }\n",
        "int f(long long x) { return x < (sizeof(long long) * 8) >> 3; }\n",
        "int f() { int x = 0; return x < (1 << 2) >> 1; }\n",
        "int x;\nint f() { return x < (1 << 2) >> 1; }\n",
        "struct S { S(int x) { (void)(x < (1 << 2) >> 1); } };\n",
        "int f(int x) try { return x < (1 << 2) >> 1; } catch (...) { return 0; }\n",
    ];
    for source in cases {
        parses(source);
        assert_eq!(
            count(source, CppSyntaxKind::TemplateArgumentList),
            0,
            "{source:?} compares and shifts rather than instantiating"
        );
    }

    let source = "int f(int x) { return x < (1 << 2) >> 1; }\n";
    assert_eq!(
        count(source, CppSyntaxKind::BinaryExpr),
        3,
        "`<`, `<<` and `>>` are each a binary expression"
    );
}

/// **Genuine template-ids are still read as template-ids.**
///
/// The value-name table is one-sided: it only refuses a template reading for a name it knows as a value. A
/// template declaration in the file is recorded as a template, and an unknown name keeps the old lookahead.
#[test]
fn a_template_name_still_takes_template_arguments() {
    let function_templates = "\
template <class T> int f(T);
template <class T> int g(T);
void h() { auto n = f<int>(1) + g<int>(2); }
";
    parses(function_templates);
    assert_eq!(
        count(function_templates, CppSyntaxKind::TemplateArgumentList),
        2
    );

    let class_template = "\
template <class T> struct A {};
void f() { auto n = A<int>{}; }
";
    parses(class_template);
    assert_eq!(
        count(class_template, CppSyntaxKind::TemplateArgumentList),
        1
    );

    let variable_template = "\
template <class T> int v = 0;
void f() { auto n = v<int>; }
";
    parses(variable_template);
    assert_eq!(
        count(variable_template, CppSyntaxKind::TemplateArgumentList),
        1
    );
}

/// **A non-template overload does not take the template overload's reading away.**
///
/// `void f(int); template <class T> void f(T);` is one overload set in one scope. The value declaration must
/// not make the table say "value only", because then the explicit template arguments below would compare.
#[test]
fn an_overload_set_keeps_the_template_reading() {
    let source = "\
void f(int);
template <class T> void f(T);
void g() { f<int>(1); }
";
    parses(source);
    assert_eq!(
        count(source, CppSyntaxKind::TemplateArgumentList),
        1,
        "the function template overload is still a template-id"
    );
}

/// **An inner value shadows an outer template, and an outer template is not hidden by a constructor.**
#[test]
fn scopes_decide_which_name_the_less_than_follows() {
    let parameter_hides_a_template = "\
template <class T> void f(T);
void g(int f) { return f < (1 << 2) >> 1; }
";
    parses(parameter_hides_a_template);
    assert_eq!(
        count(
            parameter_hides_a_template,
            CppSyntaxKind::TemplateArgumentList
        ),
        0,
        "the parameter `f` is the name before `<`"
    );

    let local_hides_a_class_template = "\
template <class T> struct A {};
int g() { int A = 0; return A < (1 << 2) >> 1; }
";
    parses(local_hides_a_class_template);
    assert_eq!(
        count(
            local_hides_a_class_template,
            CppSyntaxKind::TemplateArgumentList
        ),
        0,
        "the local `A` is the name before `<`"
    );

    let inside_the_class_body = "\
template <class T> struct S { S(); void g() { auto n = S<int>{}; } };
";
    parses(inside_the_class_body);
    assert_eq!(
        count(inside_the_class_body, CppSyntaxKind::TemplateArgumentList),
        1,
        "the constructor does not hide the class template name inside its own class"
    );

    // A name written inside an explicit parameter's type is not a parameter of the function. The unnamed
    // callback's `y` and the unnamed array's bound are skipped, so the file-scope templates of those names keep
    // their template reading inside the body.
    let nested_parameter_name = "\
template <class T> void y(T);
void f(void (*)(int y)) { y<int>(1); }
";
    parses(nested_parameter_name);
    assert_eq!(
        count(nested_parameter_name, CppSyntaxKind::TemplateArgumentList),
        1,
        "the callback's parameter does not become the function's parameter"
    );

    let array_bound_name = "\
template <class T> void N(T);
void f(int [N]) { N<int>(1); }
";
    parses(array_bound_name);
    assert_eq!(
        count(array_bound_name, CppSyntaxKind::TemplateArgumentList),
        1,
        "the array bound does not become the function's parameter"
    );
}

/// **Qualified and member names keep the structural reading.**
///
/// A local variable called `vector` or `f` is not the name in `std::vector<int>` or `s.f<int>(x)`; the table
/// deliberately answers only for a simple, unqualified name before the `<`.
#[test]
fn a_qualified_or_member_name_is_not_judged_by_a_local() {
    let qualified = "\
void f() { std::vector<int> v; }
";
    parses(qualified);
    assert_eq!(count(qualified, CppSyntaxKind::TemplateArgumentList), 1);

    let member = "\
struct S { template <class T> void f(T); };
void g(S& s, int x) { s.f<int>(x); }
";
    parses(member);
    assert_eq!(count(member, CppSyntaxKind::TemplateArgumentList), 1);
}

/// **A real template-id may still be followed by a comparison.**
///
/// This is the shape that forbids the cheap fix of refusing every template-id that ends in `>>` or is followed
/// by `>`: here the template-id's `>` really does close the list, and the next `>` compares.
#[test]
fn a_template_id_can_still_be_followed_by_a_greater_than() {
    let source = "\
template <class T> struct A {};
bool f(int c) { return A<int> > c; }
";
    parses(source);
    assert_eq!(count(source, CppSyntaxKind::TemplateArgumentList), 1);
}

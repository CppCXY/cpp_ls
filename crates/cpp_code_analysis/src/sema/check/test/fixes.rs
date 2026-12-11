//! **The edits the P0 rules rebuild for a finding** — and the shapes where they deliberately rebuild none.
//!
//! A code is not a repair: `unused` on a declaration whose initializer calls a function must not delete the call,
//! `missing-return` on a class-returning function must not insert `return 0;`, and `cstyle-cast` on a cast that removes
//! `const` must not become `static_cast`. These tests take the recipe the finding carries, turn it into text the way
//! a code action does, apply the result to the fixture, and assert the edit — without a client and without a
//! diagnostics-time edit.

use super::session_with;
use crate::DiagnosticCode;
use crate::check;

/// **Turn the recipe on a finding into an edit**, the way a code action does.
fn fix_of(source: &str, code: DiagnosticCode) -> Option<check::Fix> {
    let session = session_with(&[("/p/a.cpp", source)], "/p/a.cpp");
    let findings = session
        .diagnostics(std::path::Path::new("/p/a.cpp"))
        .map(|found| found.checks)
        .unwrap_or_default();
    let finding = findings.iter().find(|finding| finding.code == code)?;
    let data = finding.fix.as_ref()?;
    check::fix(source, data)
}

/// **Apply the first fix of `code` to `source`**, or `None` when the finding (or its fix) is absent.
fn apply(source: &str, code: DiagnosticCode) -> Option<String> {
    let fix = fix_of(source, code)?;
    let mut edits = fix.edits.clone();
    edits.sort_by_key(|edit| edit.range.start_offset);
    let mut fixed = source.to_string();
    for edit in edits.into_iter().rev() {
        if edit.range.start_offset > edit.range.end_offset()
            || edit.range.end_offset() > fixed.len()
            || !fixed.is_char_boundary(edit.range.start_offset)
            || !fixed.is_char_boundary(edit.range.end_offset())
        {
            return None;
        }
        fixed.replace_range(
            edit.range.start_offset..edit.range.end_offset(),
            &edit.new_text,
        );
    }
    Some(fixed)
}

fn no_fix(source: &str, code: DiagnosticCode) -> bool {
    fix_of(source, code).is_none()
}

#[test]
fn null_is_replaced_by_nullptr() {
    let source = "void f() {\n    int* pointer = NULL;\n    (void)pointer;\n}\n";
    let fixed = apply(source, DiagnosticCode::UseNullptr).expect("a fix");
    assert!(fixed.contains("nullptr"), "{fixed}");
    assert!(!fixed.contains("NULL"), "{fixed}");
}

#[test]
fn override_is_inserted_before_the_semicolon() {
    let source = "struct Base { virtual void draw() const; };\nstruct Derived : Base { void draw() const; };\n";
    let fixed = apply(source, DiagnosticCode::UseOverride).expect("a fix");
    assert!(fixed.contains("void draw() const override;"), "{fixed}");
}

#[test]
fn override_goes_before_a_trailing_return_type() {
    let source = "\
struct Base { virtual auto value() -> int; };
struct Derived : Base { auto value() -> int; };
";
    let fixed = apply(source, DiagnosticCode::UseOverride).expect("a fix");
    assert!(fixed.contains("auto value() override -> int;"), "{fixed}");
}

#[test]
fn auto_replaces_the_iterator_spelling_only_when_initialized() {
    let source = "\
void f() {
    std::vector<int> values;
    std::vector<int>::iterator it = values.begin();
    (void)it;
}
";
    let fixed = apply(source, DiagnosticCode::UseAuto).expect("a fix");
    assert!(fixed.contains("auto it = values.begin();"), "{fixed}");
    assert!(!fixed.contains("::iterator"), "{fixed}");

    let uninitialized = "void f() {\n    std::vector<int>::iterator it;\n    (void)it;\n}\n";
    assert!(no_fix(uninitialized, DiagnosticCode::UseAuto));

    let two = "\
void f() {
    std::vector<int> values;
    std::vector<int>::iterator first = values.begin(), last = values.end();
    (void)first;
    (void)last;
}
";
    assert!(no_fix(two, DiagnosticCode::UseAuto));
}

#[test]
fn a_one_statement_branch_is_wrapped() {
    let source = "void stop();\nvoid f(bool ready) {\n    if (ready) stop();\n}\n";
    let fixed = apply(source, DiagnosticCode::BracesAroundStatements).expect("a fix");
    assert!(fixed.contains("if (ready) { stop(); }"), "{fixed}");
}

#[test]
fn a_comparison_against_true_is_removed() {
    let source = "void f(bool ready) {\n    if (ready == true) {\n        return;\n    }\n}\n";
    let fixed = apply(source, DiagnosticCode::SimplifyBooleanExpr).expect("a fix");
    assert!(fixed.contains("if (ready) {"), "{fixed}");
    assert!(!fixed.contains("== true"), "{fixed}");
}

#[test]
fn an_else_after_a_return_is_removed() {
    let source = "\
void start();
void f(bool ready) {
    if (!ready) {
        return;
    } else {
        start();
    }
}
";
    let fixed = apply(source, DiagnosticCode::ElseAfterReturn).expect("a fix");
    assert!(!fixed.contains("else"), "{fixed}");
    assert!(fixed.contains("start();"), "{fixed}");
}

#[test]
fn an_unused_declaration_is_removed() {
    let source = "int main() {\n    int never_used = 1;\n    return 0;\n}\n";
    let fixed = apply(source, DiagnosticCode::Unused).expect("a fix");
    assert!(!fixed.contains("never_used"), "{fixed}");
    assert!(fixed.contains("return 0;"), "{fixed}");
}

#[test]
fn an_unused_declaration_with_a_side_effect_gets_no_fix() {
    let source =
        "int compute();\nint main() {\n    int unused_result = compute();\n    return 0;\n}\n";
    assert!(no_fix(source, DiagnosticCode::Unused));
}

#[test]
fn an_unused_declaration_under_a_control_statement_gets_no_line_fix() {
    let source = "void f(bool ready) {\n    if (ready) int unused = 1;\n}\n";
    assert!(no_fix(source, DiagnosticCode::Unused));
}

#[test]
fn a_missing_return_gets_a_value_the_type_accepts() {
    let source = "int only_one(int value) {\n    if (value > 0) {\n        return 1;\n    }\n}\n";
    let fixed = apply(source, DiagnosticCode::MissingReturn).expect("a fix");
    assert!(fixed.contains("return 0;"), "{fixed}");

    let object = "struct Widget {};\nWidget make(bool ready) {\n    if (ready) {\n        return Widget{};\n    }\n}\n";
    assert!(no_fix(object, DiagnosticCode::MissingReturn));
}

#[test]
fn a_c_style_cast_becomes_static_cast_when_it_is_safe() {
    let source = "void f(double n) {\n    int i = (int)n;\n    (void)i;\n}\n";
    let fixed = apply(source, DiagnosticCode::CStyleCast).expect("a fix");
    assert!(fixed.contains("static_cast<int>(n)"), "{fixed}");

    let removes_const =
        "void f(const int* source) {\n    int* copy = (int*)source;\n    (void)copy;\n}\n";
    let fix = fix_of(removes_const, DiagnosticCode::CStyleCast).expect("a fix");
    assert_eq!(fix.title, "Use `const_cast<int*>`", "{fix:?}");
    let fixed = apply(removes_const, DiagnosticCode::CStyleCast).expect("a fix");
    assert!(fixed.contains("const_cast<int*>(source)"), "{fixed}");
    assert!(!fixed.contains("static_cast"), "{fixed}");
}

#[test]
fn an_arithmetic_condition_is_compared_with_zero() {
    let source = "void f(int count) {\n    if (count) {\n        return;\n    }\n}\n";
    let fixed = apply(source, DiagnosticCode::ImplicitBoolConversion).expect("a fix");
    assert!(fixed.contains("if ((count) != 0)"), "{fixed}");

    let looping = "void f(int count) {\n    while (count) {\n        --count;\n    }\n}\n";
    let fixed = apply(looping, DiagnosticCode::ImplicitBoolConversion).expect("a fix");
    assert!(fixed.contains("while ((count) != 0)"), "{fixed}");
}

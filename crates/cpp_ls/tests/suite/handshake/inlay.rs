//! **Every inlay-hint category, over the wire.**
//!
//! `verify_inlay.py` was a desktop script: it drove the server over stdio and checked the categories by hand, so a
//! regression failed nobody's build. This is that checklist in the suite — one project, two files, and one check per
//! category, with the tooltips `inlayHint/resolve` answers.
//!
//! The fixture is shaped like a reader's file: a constructor with parentheses and one with braces, an aggregate, a
//! structured binding, an enumeration with a written value, a `std::` class whose member is called, and conversions at
//! a call, an initializer and a `return`. **The counts matter as much as the labels** — a hint drawn where it should
//! not be is the failure mode this list exists for, so `take_int(2)`, `Green = 4`, an `initializer_list` construction
//! and a brace that already carries a comment are all asserted to produce nothing.
//!
//! # Two tests, and why the second is `#[ignore]`d
//!
//! The checklist must run in a **debug** build, so the fixture's standard library is `fake_std.h` — a header this
//! project owns that declares the shapes (`std::vector` with an `insert`, an `initializer_list` constructor) without a
//! header closure. A `std::` prefix is exactly what used to be refused for a member call, so a project-owned class
//! exercises the same path.
//!
//! [`every_standard_library_inlay_hint_answers`] is the real thing — `<utility>` and `<vector>` — and it is
//! `#[ignore]`d for the debug profile, like the suite's other standard-library tests: a debug build reads those
//! closures in minutes, a release build in seconds. It is run in release:
//!
//! ```text
//! cargo test --release -p cpp_ls --test suite -- --ignored every_standard_library
//! ```

use super::fixtures::*;
use super::support::*;

/// The labels of an inlay-hint answer, in the order the server sent them.
fn labels_of(answer: &Value) -> Vec<String> {
    answer["result"]
        .as_array()
        .map(|hints| {
            hints
                .iter()
                .filter_map(|hint| hint["label"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The labels drawn on `line` of the answer.
fn labels_on(answer: &Value, line: u64) -> Vec<String> {
    answer["result"]
        .as_array()
        .map(|hints| {
            hints
                .iter()
                .filter(|hint| hint["position"]["line"] == json!(line))
                .filter_map(|hint| hint["label"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// How many labels are exactly `label`.
fn count_of(labels: &[String], label: &str) -> usize {
    labels
        .iter()
        .filter(|written| written.as_str() == label)
        .count()
}

/// The line a hint sits on, as the fixture writes it.
fn line_written_at<'a>(answer: &Value, hint: &'a Value, text: &'a str) -> &'a str {
    let line = hint["position"]["line"].as_u64().expect("a line") as usize;
    text.lines()
        .nth(line)
        .unwrap_or_else(|| panic!("line {line} is not in the fixture: {answer}"))
}

fn check(missing: &mut Vec<String>, name: String, passed: bool) {
    if !passed {
        missing.push(name);
    }
}

/// **The `whole-file` range a client asks over** — the fixture's own line count, so the request cannot be short.
fn whole(text: &str) -> Value {
    json!({
        "start": { "line": 0, "character": 0 },
        "end": { "line": text.lines().count(), "character": 0 },
    })
}

#[test]
fn every_inlay_hint_category_answers_end_to_end() {
    let project = Project::new("inlay-categories");
    project.write("widget.h", INLAY_PROJECT_H);
    project.write("fake_std.h", INLAY_FAKE_STD_H);
    project.write("main.cpp", INLAY_PROJECT_CPP);

    let mut server = Server::start(project.root());
    let header_uri = uri_of(&project.root().join("widget.h"));
    let main_uri = uri_of(&project.root().join("main.cpp"));

    let capabilities = server.request(
        1,
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": uri_of(project.root()),
            "capabilities": {
                "workspace": { "configuration": true, "didChangeWatchedFiles": { "dynamicRegistration": true } },
                "window": { "workDoneProgress": true },
                "textDocument": { "inlayHint": { "resolveSupport": { "properties": ["tooltip"] } } },
            },
        }),
    );
    assert_eq!(
        capabilities["result"]["capabilities"]["inlayHintProvider"]["resolveProvider"],
        json!(true),
        "the client is told that a hint's tooltip is resolved on demand: {capabilities}"
    );
    server.notify("initialized", json!({}));
    for (uri, text) in [
        (header_uri.as_str(), INLAY_PROJECT_H),
        (main_uri.as_str(), INLAY_PROJECT_CPP),
    ] {
        server.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": "cpp", "version": 1, "text": text }
            }),
        );
    }

    // **The index is lazy**, so the answer is asked for until the categories that need the other files are there:
    // the member call's names come from `fake_std.h` and the constructor's from `widget.h`.
    let insert_line = line_of(INLAY_PROJECT_CPP, "numbers.insert(0, 1);");
    let answer = server.ask_until_it(
        100,
        |id| {
            json!({
                "id": id,
                "method": "textDocument/inlayHint",
                "params": { "textDocument": { "uri": main_uri }, "range": whole(INLAY_PROJECT_CPP) },
            })
        },
        |answer| {
            labels_on(answer, insert_line)
                .iter()
                .any(|label| label.ends_with(':'))
        },
    );

    let labels = labels_of(&answer);
    let hints = answer["result"]
        .as_array()
        .unwrap_or_else(|| panic!("an inlay hint list was expected, got {answer}"));

    let binding_line = line_of(INLAY_PROJECT_CPP, "auto [a, b] = sample");
    let range_for_line = line_of(INLAY_PROJECT_CPP, "for (const auto &widget : shelf)");
    let literals_line = line_of(INLAY_PROJECT_CPP, "std::vector<int> literals{1, 2, 3};");

    // **The closing braces stand on the `}` they label**, and a brace the file already commented gets none.
    let closing = || {
        hints.iter().filter(|hint| {
            hint["label"]
                .as_str()
                .is_some_and(|label| label.starts_with("// "))
        })
    };
    let closing_on_a_brace =
        closing().all(|hint| line_written_at(&answer, hint, INLAY_PROJECT_CPP).contains('}'));
    let no_hint_over_a_comment = closing().all(|hint| {
        !line_written_at(&answer, hint, INLAY_PROJECT_CPP).contains("// namespace demo")
    });

    let mut missing = Vec::new();
    check(
        &mut missing,
        "parameter names (`count:`)".to_string(),
        count_of(&labels, "count:") >= 3,
    );
    check(
        &mut missing,
        "brace-init constructions (`scale:`)".to_string(),
        count_of(&labels, "scale:") >= 3,
    );
    check(
        &mut missing,
        "auto type (`: int`)".to_string(),
        labels.iter().any(|label| label == ": int"),
    );
    check(
        &mut missing,
        "deduced return (` -> int`)".to_string(),
        labels.iter().any(|label| label == " -> int"),
    );
    check(
        &mut missing,
        "deduced template arguments".to_string(),
        labels.iter().any(|label| {
            label.starts_with('<') && label.contains("= int") && label.contains("= double")
        }),
    );
    check(
        &mut missing,
        "aggregate fields (`Point`: `.x =`, `.y =`)".to_string(),
        count_of(&labels, ".x =") == 1 && count_of(&labels, ".y =") == 1,
    );
    check(
        &mut missing,
        "aggregate fields (`Sample`: `.number =`, `.weight =`)".to_string(),
        count_of(&labels, ".number =") == 1 && count_of(&labels, ".weight =") == 1,
    );
    check(
        &mut missing,
        "structured binding (`: int`, `: double` on its line)".to_string(),
        labels_on(&answer, binding_line) == vec![": int".to_string(), ": double".to_string()],
    );
    check(
        &mut missing,
        "range-for keeps the reference (`: const Widget&`)".to_string(),
        labels_on(&answer, range_for_line) == vec![": const Widget&".to_string()],
    );
    check(
        &mut missing,
        "no hint on an `initializer_list` construction".to_string(),
        labels_on(&answer, literals_line).is_empty(),
    );
    check(
        &mut missing,
        "a `std::` member call names its parameters".to_string(),
        labels_on(&answer, insert_line)
            .iter()
            .filter(|label| label.ends_with(':'))
            .count()
            == 2,
    );
    check(
        &mut missing,
        "conversion (`→ double`) twice".to_string(),
        count_of(&labels, " → double") == 2,
    );
    check(
        &mut missing,
        "conversion (`→ int`) four times".to_string(),
        count_of(&labels, " → int") == 4,
    );
    check(
        &mut missing,
        "conversion (`→ long`) once".to_string(),
        count_of(&labels, " → long") == 1,
    );
    check(
        &mut missing,
        "closing brace (`// total_area()`)".to_string(),
        labels.iter().any(|label| label == "// total_area()"),
    );
    check(
        &mut missing,
        "closing braces sit on a line with a `}`".to_string(),
        closing_on_a_brace,
    );
    check(
        &mut missing,
        "no closing brace where a comment already labels it".to_string(),
        no_hint_over_a_comment,
    );

    assert!(
        missing.is_empty(),
        "these categories did not answer: {missing:?}\nall labels: {labels:?}"
    );

    // **The header's own enumeration**, over the same protocol, from the file the client opened first.
    let header_answer = server.ask_until_it(
        300,
        |id| {
            json!({
                "id": id,
                "method": "textDocument/inlayHint",
                "params": { "textDocument": { "uri": header_uri }, "range": whole(INLAY_PROJECT_H) },
            })
        },
        |answer| labels_of(answer).iter().any(|label| label == " = 5"),
    );
    let header_labels = labels_of(&header_answer);
    let mut missing = Vec::new();
    check(
        &mut missing,
        "widget.h enum (`= 0`, `= 5`)".to_string(),
        count_of(&header_labels, " = 0") == 1 && count_of(&header_labels, " = 5") == 1,
    );
    check(
        &mut missing,
        "widget.h `Green = 4` gets nothing".to_string(),
        count_of(&header_labels, " = 4") == 0,
    );
    check(
        &mut missing,
        "widget.h commented namespace brace gets nothing".to_string(),
        !header_labels
            .iter()
            .any(|label| label.contains("namespace demo")),
    );
    assert!(
        missing.is_empty(),
        "these header categories did not answer: {missing:?}\nall labels: {header_labels:?}"
    );

    // **A hint's tooltip comes from `inlayHint/resolve`**, not from the label: the payload carries the category and
    // the text the label had to shorten, and this is the request that turns it into a sentence.
    let structured = hints
        .iter()
        .find(|hint| {
            hint["label"] == json!(": int") && hint["position"]["line"] == json!(binding_line)
        })
        .unwrap_or_else(|| panic!("the structured binding's hint is in the answer: {labels:?}"));
    let cases: Vec<(&Value, &str, &str)> = vec![
        (
            hints
                .iter()
                .find(|hint| hint["label"] == json!("count:"))
                .expect("a parameter hint"),
            "count:",
            "a parameter's name and type",
        ),
        (
            hints
                .iter()
                .find(|hint| hint["label"] == json!(" → double"))
                .expect("a conversion hint"),
            " → double",
            "implicit conversion",
        ),
        (
            hints
                .iter()
                .find(|hint| hint["label"] == json!("// total_area()"))
                .expect("a closing-brace hint"),
            "// total_area()",
            "closes `total_area()`",
        ),
        (
            hints
                .iter()
                .find(|hint| hint["label"] == json!(".x ="))
                .expect("an aggregate field hint"),
            ".x =",
            "designated initializer",
        ),
        (structured, ": int", "element of the structured binding"),
    ];

    let mut missing = Vec::new();
    for (id, (hint, label, expected)) in cases.into_iter().enumerate() {
        let resolved = server.request(400 + id as i64, "inlayHint/resolve", hint.clone());
        let tooltip = resolved["result"]["tooltip"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("a resolved hint carries a tooltip: {resolved}"));
        check(
            &mut missing,
            format!("tooltip: {label}"),
            tooltip.contains(expected),
        );
    }
    assert!(
        missing.is_empty(),
        "these tooltips did not answer: {missing:?}"
    );

    server.request(999, "shutdown", Value::Null);
    server.notify("exit", Value::Null);
}

/// **The real standard library, where the checklist's two hardest categories live**: `std::make_pair`'s deduced
/// template arguments, and a member call on `<vector>`'s own `insert`.
///
/// `#[ignore]`d because a debug build reads `<utility>` and `<vector>` in minutes; it is run in release:
///
/// ```text
/// cargo test --release -p cpp_ls --test suite -- --ignored every_standard_library
/// ```
///
/// The names are the **toolchain's** — libstdc++ writes `__position`/`__x`, MSVC `_Where`/`_Val` — so the check is
/// "two parameters are named", not which ones. And the `auto pair = std::make_pair(…)` label must be **absent**: its
/// return spelling is the header's `decltype` machinery (`__decay_and_strip` in libstdc++, `_Unrefwrap_t` in MSVC),
/// which a reader cannot write, so the hint is dropped rather than printed.
#[test]
#[ignore = "reads <utility> and <vector>; run in release: cargo test --release -p cpp_ls --test suite -- --ignored every_standard_library"]
fn every_standard_library_inlay_hint_answers() {
    let project = Project::new("inlay-standard-library");
    project.write("main.cpp", INLAY_STD_CPP);

    let mut server = Server::start_within(project.root(), STD_LIBRARY_TIMEOUT);
    let main_uri = uri_of(&project.root().join("main.cpp"));

    server.request(
        1,
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": uri_of(project.root()),
            "capabilities": {
                "workspace": { "configuration": true, "didChangeWatchedFiles": { "dynamicRegistration": true } },
                "window": { "workDoneProgress": true },
                "textDocument": { "inlayHint": { "resolveSupport": { "properties": ["tooltip"] } } },
            },
        }),
    );
    server.notify("initialized", json!({}));
    server.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": { "uri": main_uri, "languageId": "cpp", "version": 1, "text": INLAY_STD_CPP }
        }),
    );

    let insert_line = line_of(INLAY_STD_CPP, "numbers.insert(");
    let pair_line = line_of(INLAY_STD_CPP, "auto pair = std::make_pair");
    let answer = server.ask_until_it_within(
        100,
        STD_LIBRARY_TIMEOUT,
        |id| {
            json!({
                "id": id,
                "method": "textDocument/inlayHint",
                "params": { "textDocument": { "uri": main_uri }, "range": whole(INLAY_STD_CPP) },
            })
        },
        |answer| {
            labels_on(answer, insert_line)
                .iter()
                .any(|label| label.ends_with(':'))
        },
    );

    let hints = answer["result"]
        .as_array()
        .unwrap_or_else(|| panic!("an inlay hint list was expected, got {answer}"));
    let labels = labels_of(&answer);

    // The template arguments arrive in a **tooltip**, because `max_length` clips the label: the payload carries the
    // full text (`<_Ty1 = int, _Ty2 = double>` or `<_T1 = int, _T2 = double>`).
    let deduced = hints
        .iter()
        .find(|hint| {
            hint["label"]
                .as_str()
                .is_some_and(|label| label.starts_with('<'))
        })
        .and_then(|hint| hint["data"]["detail"].as_str())
        .unwrap_or_default();

    let mut missing = Vec::new();
    check(
        &mut missing,
        "a `<vector>` member call names its parameters".to_string(),
        labels_on(&answer, insert_line)
            .iter()
            .filter(|label| label.ends_with(':'))
            .count()
            == 2,
    );
    check(
        &mut missing,
        "`std::make_pair`'s deduced template arguments".to_string(),
        deduced.contains("= int") && deduced.contains("= double"),
    );
    check(
        &mut missing,
        "the machinery spelling is not drawn as the `auto` type".to_string(),
        !labels_on(&answer, pair_line)
            .iter()
            .any(|label| label.starts_with(": ")),
    );
    assert!(
        missing.is_empty(),
        "these standard-library categories did not answer: {missing:?}\nall labels: {labels:?}"
    );

    server.request(999, "shutdown", Value::Null);
    server.notify("exit", Value::Null);
}

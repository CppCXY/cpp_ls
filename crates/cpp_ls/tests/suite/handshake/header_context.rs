//! **`textDocument/switchHeaderContext`** — the translation unit a header belongs to, and back.
//!
//! The method is an extension method (`cppls`'s own): a header has no compilation, and the analysis resolves which
//! unit interprets it from `[header_context]`, the source beside it, or the include graph. The command behind it is
//! what a reader wants from the right-click menu: on `widget.h`, open the unit that reads it — at the `#include` that
//! reads it — and on `widget.cpp`, open the header it is the context of.
//!
//! What these tests pin is the wire answer, not the resolution (that is `cpp_code_analysis`'s own suite): the target is
//! the first candidate, a second reader is offered rather than hidden, a hop carries the include line, and a file
//! outside the pair answers `null` with an empty list.

use super::support::*;

#[test]
fn a_header_answers_its_context_and_a_source_answers_its_header() {
    const HEADER: &str = "int widget_size(void);\n";
    const SOURCE: &str = "int widget_size(void) { return 0; }\n";
    // The include is on the **second** line, so the range the answer carries is not line 0 by accident.
    const OTHER: &str = "// a second reader\n#include \"widget.h\"\nvoid other(void) { }\n";

    let project = Project::new("switch-header-context");
    project.write("widget.h", HEADER);
    project.write("widget.cpp", SOURCE);
    project.write("other.cpp", OTHER);
    project.write("notes.txt", "nothing to compile\n");

    let mut server = Server::start(project.root());
    let header_uri = uri_of(&project.root().join("widget.h"));
    let source_uri = uri_of(&project.root().join("widget.cpp"));
    let other_uri = uri_of(&project.root().join("other.cpp"));
    let notes_uri = uri_of(&project.root().join("notes.txt"));

    server.request(
        1,
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": uri_of(project.root()),
            "capabilities": { "workspace": { "configuration": true } },
        }),
    );
    server.notify("initialized", json!({}));
    for (uri, text) in [
        (header_uri.as_str(), HEADER),
        (source_uri.as_str(), SOURCE),
        (other_uri.as_str(), OTHER),
    ] {
        server.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": "cpp", "version": 1, "text": text }
            }),
        );
    }

    // **The header's own answer**: the sibling source is the context, and a second reader is offered after it. The
    // second candidate appears only once the include graph has been read, which is what the loop waits for.
    let answer = server.ask_until_it(
        100,
        |id| {
            json!({
                "id": id,
                "method": "textDocument/switchHeaderContext",
                "params": { "textDocument": { "uri": header_uri } },
            })
        },
        |answer| {
            answer["result"]["candidates"]
                .as_array()
                .is_some_and(|candidates| candidates.len() == 2)
        },
    );
    let candidates = answer["result"]["candidates"]
        .as_array()
        .expect("a candidate list");
    assert_eq!(
        candidates[0]["uri"],
        json!(source_uri),
        "the source beside the header is the context: {answer}"
    );
    assert_eq!(
        candidates[0]["range"]["start"]["line"],
        json!(0),
        "`widget.cpp` does not include the header, so there is no line to point at"
    );
    assert_eq!(
        candidates[1]["uri"],
        json!(other_uri),
        "the second reader is offered: {answer}"
    );
    assert_eq!(
        candidates[1]["range"]["start"]["line"],
        json!(1),
        "and its hop points at the `#include` line: {answer}"
    );
    assert_eq!(
        answer["result"]["target"], candidates[0],
        "the target is the first candidate: {answer}"
    );

    // **The inverse**: the source answers the header it is the context of.
    let back = server.ask_until_it(
        200,
        |id| {
            json!({
                "id": id,
                "method": "textDocument/switchHeaderContext",
                "params": { "textDocument": { "uri": source_uri } },
            })
        },
        |answer| {
            !answer["result"]["candidates"]
                .as_array()
                .is_none_or(|candidates| candidates.is_empty())
        },
    );
    assert_eq!(
        back["result"]["target"]["uri"],
        json!(header_uri),
        "`widget.cpp` is the context of `widget.h`: {back}"
    );
    assert_eq!(
        back["result"]["candidates"].as_array().map(Vec::len),
        Some(1),
        "and it owns no other header: {back}"
    );

    // **A file outside the pair**: a real answer, not a guessed file.
    let nothing = server.request(
        300,
        "textDocument/switchHeaderContext",
        json!({ "textDocument": { "uri": notes_uri } }),
    );
    assert!(
        nothing["result"]["target"].is_null() && nothing["result"]["candidates"] == json!([]),
        "a text file is neither half of the pair: {nothing}"
    );

    server.request(999, "shutdown", Value::Null);
    server.notify("exit", Value::Null);
}

/// **A source that does not include its own header still owns it** — the sibling rule is the relation, and the
/// `#include` is only where it is usually written. The header's hop points at the source; the source's hop points back.
#[test]
fn a_sibling_pair_answers_without_an_include() {
    let project = Project::new("switch-header-context-sibling");
    project.write("api.h", "int api(void);\n");
    project.write("api.cpp", "int api(void) { return 1; }\n");

    let mut server = Server::start(project.root());
    let header_uri = uri_of(&project.root().join("api.h"));
    let source_uri = uri_of(&project.root().join("api.cpp"));

    server.request(
        1,
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": uri_of(project.root()),
            "capabilities": { "workspace": { "configuration": true } },
        }),
    );
    server.notify("initialized", json!({}));
    for (uri, text) in [
        (header_uri.as_str(), "int api(void);\n"),
        (source_uri.as_str(), "int api(void) { return 1; }\n"),
    ] {
        server.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": "cpp", "version": 1, "text": text }
            }),
        );
    }

    let answer = server.ask_until_it(
        100,
        |id| {
            json!({
                "id": id,
                "method": "textDocument/switchHeaderContext",
                "params": { "textDocument": { "uri": header_uri } },
            })
        },
        |answer| {
            answer["result"]["candidates"]
                .as_array()
                .is_some_and(|candidates| candidates.len() == 1)
        },
    );
    assert_eq!(answer["result"]["target"]["uri"], json!(source_uri));
    assert_eq!(
        answer["result"]["target"]["range"],
        json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } }),
        "no include, so the file opens at its top: {answer}"
    );

    server.request(999, "shutdown", Value::Null);
    server.notify("exit", Value::Null);
}

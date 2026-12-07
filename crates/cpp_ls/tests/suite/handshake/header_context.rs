//! **`textDocument/switchHeaderContext`** — the environment a header is read in, over the wire.
//!
//! A header has no compilation of its own. The analysis resolves one for it — `[header_context]`, the source beside
//! it, then the include graph — and this method is how a reader changes that choice: the file's timeline,
//! configuration, rendering and summary are dropped, it is queued again, and every answer about it afterwards is
//! computed in the chosen unit's environment.
//!
//! # What is asserted here, and what is not
//!
//! The **effect** on a type is the analysis's own subject (`cpp_code_analysis`'s `header_context` suite reads a header
//! through the unit that includes it, macros and all). What a client can see through this protocol is the two halves
//! that no unit test can show: the **list of environments** the file has, and the **refresh** the server sends when
//! one is chosen — every category computed from the old environment has changed without the document changing, which
//! is the one case a client cannot notice by itself. Inactive regions are the exception and are a *push*: the server
//! publishes them again from its pump once the file is re-read, which no assertion here can order.
//!
//! ```text
//! textDocument/headerContext        { chosen, candidates }        the units, the one in force first
//! textDocument/switchHeaderContext  { chosen, candidates }        …after reading the file in the chosen one
//!    └─ workspace/inlayHint/refresh, workspace/semanticTokens/refresh, workspace/diagnostic/refresh
//! ```

use super::support::*;

const HEADER: &str = "auto value = VALUE;\n";
const A: &str = "#define VALUE 1\n#include \"items.h\"\n";
const B: &str = "#define VALUE 2.0\n#include \"items.h\"\n";

fn zero_range() -> Value {
    json!({ "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } })
}

/// A client that asked to be able to re-ask for every category a switch invalidates.
fn client_capabilities() -> Value {
    json!({
        "workspace": {
            "configuration": true,
            "inlayHint": { "refreshSupport": true },
            "semanticTokens": { "refreshSupport": true },
            "diagnostics": { "refreshSupport": true },
        },
        // The two containers a client names clangd's extension in — see `wants_inactive_regions`.
        "experimental": { "inactiveRegions": true },
    })
}

#[test]
fn switching_a_headers_context_answers_the_new_environment_and_asks_for_a_repaint() {
    let project = Project::new("switch-header-context");
    project.write("items.h", HEADER);
    project.write("a.c", A);
    project.write("b.c", B);

    let mut server = Server::start(project.root());
    let header_uri = uri_of(&project.root().join("items.h"));
    let a_uri = uri_of(&project.root().join("a.c"));
    let b_uri = uri_of(&project.root().join("b.c"));

    server.request(
        1,
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": uri_of(project.root()),
            "capabilities": client_capabilities(),
        }),
    );
    server.notify("initialized", json!({}));
    for (uri, text) in [
        (header_uri.as_str(), HEADER),
        (a_uri.as_str(), A),
        (b_uri.as_str(), B),
    ] {
        server.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": "c", "version": 1, "text": text }
            }),
        );
    }

    // **The header's sites**: the two units that include it, the project's resolution first — with the `#include`
    // line that names it, not the top of the unit.
    let answer = server.ask_until_it(
        100,
        |id| {
            json!({
                "id": id,
                "method": "textDocument/headerContext",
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
        json!(a_uri),
        "the shallowest unit is the project's resolution: {answer}"
    );
    assert_eq!(
        candidates[0]["range"]["start"]["line"],
        json!(1),
        "and its site is the `#include` line, not the top of the unit"
    );
    assert_eq!(
        answer["result"]["chosen"], candidates[0],
        "the chosen environment is the first candidate"
    );
    assert_eq!(
        candidates[1]["uri"],
        json!(b_uri),
        "the other unit is offered: {answer}"
    );

    // **Choose `b.c`.** The answer names it, and the client is told to ask again for every category the old reading
    // answered — the hints are the one this waits on, because the same message covers the semantic tokens and the
    // pull diagnostics.
    let switched = server.request(
        200,
        "textDocument/switchHeaderContext",
        json!({
            "textDocument": { "uri": header_uri },
            "context": { "uri": b_uri, "range": zero_range() },
        }),
    );
    assert_eq!(
        switched["result"]["chosen"]["uri"],
        json!(b_uri),
        "the answer says which environment is in force: {switched}"
    );
    assert_eq!(
        switched["result"]["candidates"][0], switched["result"]["chosen"],
        "the chosen environment leads the list: {switched}"
    );
    assert!(
        server
            .server_requests
            .iter()
            .any(|request| request["method"] == json!("workspace/inlayHint/refresh")),
        "the server asked the client to ask again for the hints: {:?}",
        server.server_requests
    );

    // **Back to the project's resolution** — `null` is that, not "no context" — and another refresh.
    let cleared = server.request(
        400,
        "textDocument/switchHeaderContext",
        json!({
            "textDocument": { "uri": header_uri },
            "context": null,
        }),
    );
    assert_eq!(
        cleared["result"]["chosen"]["uri"],
        json!(a_uri),
        "the automatic resolution is in force again: {cleared}"
    );
    let refreshes = server
        .server_requests
        .iter()
        .filter(|request| request["method"] == json!("workspace/inlayHint/refresh"))
        .count();
    assert_eq!(
        refreshes, 2,
        "clearing is a change too, and asks for a repaint like the switch did: {:?}",
        server.server_requests
    );

    server.request(999, "shutdown", Value::Null);
    server.notify("exit", Value::Null);
}

/// **A source is its own translation unit**: there is no environment to switch, so the answer has no sites and a
/// switch changes nothing.
#[test]
fn a_source_has_no_context_to_switch() {
    let project = Project::new("switch-header-context-source");
    project.write("a.c", "int f(void) { return 0; }\n");
    project.write("b.c", "int g(void) { return 1; }\n");

    let mut server = Server::start(project.root());
    let a_uri = uri_of(&project.root().join("a.c"));
    let b_uri = uri_of(&project.root().join("b.c"));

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
    server.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": { "uri": a_uri, "languageId": "c", "version": 1, "text": "int f(void) { return 0; }\n" }
        }),
    );

    let answer = server.request(
        100,
        "textDocument/headerContext",
        json!({ "textDocument": { "uri": a_uri } }),
    );
    assert!(
        answer["result"]["chosen"].is_null() && answer["result"]["candidates"] == json!([]),
        "a `.c` file compiles itself: {answer}"
    );

    let switched = server.request(
        200,
        "textDocument/switchHeaderContext",
        json!({
            "textDocument": { "uri": a_uri },
            "context": { "uri": b_uri, "range": zero_range() },
        }),
    );
    assert!(
        switched["result"]["chosen"].is_null() && switched["result"]["candidates"] == json!([]),
        "and the switch is refused rather than moving every answer to another program: {switched}"
    );

    server.request(999, "shutdown", Value::Null);
    server.notify("exit", Value::Null);
}

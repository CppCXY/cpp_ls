//! **`cppls/fileContext`** — "why is this file read like this", over the wire.
//!
//! The fixture is the ordinary shape: a compilation database names one translation unit, and a header is read through
//! it. The answer has to carry the facts that came from the database (standard, defines, the command line itself), the
//! facts that came from discovery (which database, which compiler), and — for the header — which unit gives it its
//! environment and why. A page built from those is the answer the VS Code command shows.

use super::support::*;

#[test]
fn the_file_context_answers_the_command_and_the_header_environment() {
    let project = Project::new("file-context");
    // The fixture writes files, not directories.
    std::fs::create_dir_all(project.root().join("include")).expect("the include directory");
    std::fs::create_dir_all(project.root().join("src")).expect("the source directory");
    project.write("include/items.h", "int items_count(void);\n");
    project.write(
        "src/a.c",
        "#include \"items.h\"\nint items_count(void) { return 0; }\n",
    );
    let root = project.root();
    let command = json!([{
        "directory": root.to_string_lossy().replace('\\', "/"),
        "file": root.join("src/a.c").to_string_lossy().replace('\\', "/"),
        "command": "g++ -std=c++20 -DVALUE=1 -Iinclude -c src/a.c",
    }]);
    project.write(
        "compile_commands.json",
        &serde_json::to_string_pretty(&command).expect("the fixture's database is JSON"),
    );

    let mut server = Server::start(root);
    let a_uri = uri_of(&root.join("src/a.c"));
    let header_uri = uri_of(&root.join("include/items.h"));

    server.request(
        1,
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": uri_of(root),
            "capabilities": { "workspace": { "configuration": true } },
        }),
    );
    server.notify("initialized", json!({}));
    for (uri, text) in [
        (
            a_uri.as_str(),
            "#include \"items.h\"\nint items_count(void) { return 0; }\n",
        ),
        (header_uri.as_str(), "int items_count(void);\n"),
    ] {
        server.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": "cpp", "version": 1, "text": text }
            }),
        );
    }

    // **The translation unit's own answer** — the standard and defines the database's command states, and the
    // command line itself, so a reader can see the flags rather than trusting the summary.
    let answer = server.request(
        100,
        "cppls/fileContext",
        json!({ "textDocument": { "uri": a_uri } }),
    );
    let result = &answer["result"];
    assert_eq!(result["language"], json!("C++"), "{answer}");
    assert_eq!(result["standard"], json!("c++20"), "{answer}");
    assert!(
        result["defines"]
            .as_array()
            .is_some_and(|defines| defines.contains(&json!("VALUE=1"))),
        "the command's define is in force: {answer}"
    );
    assert!(
        result["arguments"].as_array().is_some_and(|arguments| {
            arguments.contains(&json!("-std=c++20")) && arguments.contains(&json!("-Iinclude"))
        }),
        "the command line is the database's: {answer}"
    );
    assert!(
        result["database"]
            .as_str()
            .is_some_and(|database| database.ends_with("compile_commands.json")),
        "the answer names where the command came from: {answer}"
    );
    assert!(
        result["header"].is_null(),
        "a source is its own translation unit: {answer}"
    );

    // **The header's answer** — the unit that includes it gives it the environment, and the reason is the include
    // graph because nothing else names it.
    let header = server.ask_until_it(
        200,
        |id| {
            json!({
                "id": id,
                "method": "cppls/fileContext",
                "params": { "textDocument": { "uri": header_uri } },
            })
        },
        |answer| answer["result"]["header"].is_object(),
    );
    let header = &header["result"]["header"];
    assert_eq!(
        header["origin"],
        json!("a file that includes it"),
        "the include graph chose the unit: {header}"
    );
    assert!(
        header["unit"]
            .as_str()
            .is_some_and(|unit| unit.ends_with("src/a.c")),
        "the header is read through the unit that includes it: {header}"
    );
    assert_eq!(
        header["candidates"],
        json!(1),
        "one unit includes it: {header}"
    );

    server.request(999, "shutdown", Value::Null);
    server.notify("exit", Value::Null);
}

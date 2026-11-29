//! **A keyword is not a macro name, so a C++ unit never pastes one.**
//!
//! The shape is MSVC's: `xkeycheck.h`, included by `<format>` and the rest of the STL, writes
//! `#define int EMIT WARNING C4005` inside `#if defined(int)` to diagnose a keyword macroized by the user. A reader that
//! takes the branch — or that seeds its table from a header's dead branch — cooks `int value = 1;` into
//! `EMIT WARNING C4005 value = 1;`: three syntax errors on lines nobody wrote, and, measured on
//! `C:\Users\zc\Desktop\cpp_modules`, a language server that could not open the file at all (its worker stack
//! overflowed parsing the garbage).
//!
//! C is the exception the rule has to keep: `<stdbool.h>` defines `bool` as `_Bool`, and expanding it is exactly what a C
//! compiler does.

use cpp_code_analysis::{
    CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};

/// The cooked rendering of `path`, with every file of `files` in the project.
fn rendering_of(files: &[(&str, &str)], path: &str) -> String {
    let mut memory = MemoryFiles::new();
    for (file, text) in files {
        memory = memory.with_file(*file, *text);
    }
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    let paths: Vec<std::path::PathBuf> = files
        .iter()
        .map(|(file, _)| std::path::PathBuf::from(*file))
        .collect();
    session.add_project_files(paths);
    session.want_cooked_reading(std::path::Path::new(path));
    session.index_everything();
    session
        .view(std::path::Path::new(path))
        .expect("the file is cooked")
        .source
        .to_string()
}

/// **`int` survives**, because the definition sits in a branch no configuration takes — and even if it did, the name is
/// a keyword and a C++ unit does not expand it.
#[test]
fn a_keyword_defined_as_a_macro_is_not_expanded() {
    let rendered = rendering_of(
        &[
            (
                "/p/xkey.h",
                "#if defined(int)\n#define int EMIT WARNING C4005\n#error keyword macroized\n#endif\n",
            ),
            ("/p/a.cpp", "#include \"xkey.h\"\nint value = 1;\n"),
        ],
        "/p/a.cpp",
    );
    assert!(
        rendered.contains("int value = 1"),
        "the keyword must survive the cook: {rendered:?}"
    );
    assert!(
        !rendered.contains("EMIT WARNING"),
        "no replacement list of a keyword may reach the rendering: {rendered:?}"
    );
}

/// **C keeps its own rule**: `bool` is a macro there, and the rendering shows what the compiler sees.
#[test]
fn c_still_expands_a_macro_named_bool() {
    let rendered = rendering_of(
        &[
            ("/p/stdboolish.h", "#define bool _Bool\n"),
            ("/p/a.c", "#include \"stdboolish.h\"\nbool flag;\n"),
        ],
        "/p/a.c",
    );
    assert!(
        rendered.contains("_Bool flag"),
        "`#define bool _Bool` is legal C and must be expanded: {rendered:?}"
    );
}

/// **A dead `#if defined(int)` branch does not reach the rendering** — the shape MSVC`s `xkeycheck.h` is written in, and
/// the one that took the language server down. The branch is decided by the **condition** (`defined(int)` is false, a
/// keyword cannot be a macro name); `KeywordsAreNotMacros` is the second line of defence, not the first.
#[test]
fn a_dead_branch_that_defines_a_keyword_does_not_reach_the_rendering() {
    let rendered = rendering_of(
        &[
            (
                "/p/xkey.h",
                "#if defined(int)\n#define int EMIT WARNING C4005\n#error keyword macroized\n#endif\n",
            ),
            ("/p/a.cpp", "#include \"xkey.h\"\nint value = 1;\n"),
        ],
        "/p/a.cpp",
    );
    assert!(
        rendered.contains("int value = 1"),
        "the keyword must survive the cook: {rendered:?}"
    );
    assert!(
        !rendered.contains("EMIT WARNING"),
        "no replacement list of a keyword may reach the rendering: {rendered:?}"
    );
}

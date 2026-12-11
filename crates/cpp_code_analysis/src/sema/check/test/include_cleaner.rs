//! **Include Cleaner, conservative phase** — a direct include is reported only when its whole closure contributes
//! nothing the file uses, and a macro-only use still keeps its header.

use super::assert_reported;
use crate::Finding;
use crate::check;
use crate::{
    CompilerConfig, DiagnosticCode, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};

fn a_session_with_the_cleaner(files: &[(&str, &str)], asking: &str) -> Session<MemoryFiles> {
    let mut memory =
        MemoryFiles::new().with_file("/p/.cppls.toml", "[diagnostics]\ninclude_cleaner = true\n");
    for (path, text) in files {
        memory = memory.with_file(*path, *text);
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
    session.want_cooked_reading(std::path::Path::new(asking));
    session.index_everything();
    session
}

fn unused_includes(session: &Session<MemoryFiles>, asking: &str) -> Vec<Finding> {
    session
        .diagnostics(std::path::Path::new(asking))
        .map(|found| {
            found
                .checks
                .into_iter()
                .filter(|finding| finding.code == DiagnosticCode::UnusedInclude)
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn a_direct_include_nothing_reaches_is_reported() {
    let session = a_session_with_the_cleaner(
        &[
            ("/p/used.h", "#pragma once\nstruct Used { int value; };\n"),
            (
                "/p/unused.h",
                "#pragma once\nstruct Unused { int value; };\n",
            ),
            (
                "/p/a.cpp",
                "#include \"used.h\"\n#include \"unused.h\"\nint main() { return Used{}.value; }\n",
            ),
        ],
        "/p/a.cpp",
    );
    let findings = unused_includes(&session, "/p/a.cpp");
    assert_eq!(findings.len(), 1, "{findings:?}");
    assert_eq!(findings[0].name, "unused.h");
}

#[test]
fn a_macro_only_use_keeps_the_header() {
    let session = a_session_with_the_cleaner(
        &[
            ("/p/macros.h", "#pragma once\n#define ANSWER 42\n"),
            (
                "/p/a.cpp",
                "#include \"macros.h\"\nint answer() { return ANSWER; }\n",
            ),
        ],
        "/p/a.cpp",
    );
    assert!(unused_includes(&session, "/p/a.cpp").is_empty());
}

#[test]
fn a_transitive_include_is_kept_conservatively() {
    let session = a_session_with_the_cleaner(
        &[
            ("/p/impl.h", "#pragma once\nstruct Impl { int value; };\n"),
            ("/p/umbrella.h", "#pragma once\n#include \"impl.h\"\n"),
            (
                "/p/a.cpp",
                "#include \"umbrella.h\"\nint use_impl() { return Impl{}.value; }\n",
            ),
        ],
        "/p/a.cpp",
    );
    assert!(unused_includes(&session, "/p/a.cpp").is_empty());
}

#[test]
fn a_conditional_include_is_not_reported() {
    let session = a_session_with_the_cleaner(
        &[
            (
                "/p/feature.h",
                "#pragma once\nstruct Feature { int value; };\n",
            ),
            (
                "/p/a.cpp",
                "#if FEATURE_ENABLED\n#include \"feature.h\"\n#endif\nint main() { return 0; }\n",
            ),
        ],
        "/p/a.cpp",
    );
    assert!(unused_includes(&session, "/p/a.cpp").is_empty());
}

#[test]
fn an_associated_header_is_kept() {
    let session = a_session_with_the_cleaner(
        &[
            (
                "/p/associated.h",
                "#pragma once\nstruct Associated { int value; };\n",
            ),
            (
                "/p/associated.cpp",
                "#include \"associated.h\"\nint main() { return 0; }\n",
            ),
        ],
        "/p/associated.cpp",
    );
    assert!(unused_includes(&session, "/p/associated.cpp").is_empty());
}

#[test]
fn a_header_without_a_guard_is_not_reported() {
    let session = a_session_with_the_cleaner(
        &[
            ("/p/no_guard.h", "struct NoGuard { int value; };\n"),
            (
                "/p/a.cpp",
                "#include \"no_guard.h\"\nint main() { return 0; }\n",
            ),
        ],
        "/p/a.cpp",
    );
    assert!(unused_includes(&session, "/p/a.cpp").is_empty());
}

#[test]
fn an_iwyu_keep_comment_is_respected() {
    let session = a_session_with_the_cleaner(
        &[
            ("/p/kept.h", "#pragma once\nstruct Kept { int value; };\n"),
            (
                "/p/a.cpp",
                "#include \"kept.h\" // IWYU pragma: keep\nint main() { return 0; }\n",
            ),
        ],
        "/p/a.cpp",
    );
    assert!(unused_includes(&session, "/p/a.cpp").is_empty());
}

#[test]
fn the_unused_include_carries_a_removal_recipe() {
    let source = "#include \"unused.h\"\nint main() { return 0; }\n";
    let header = "#pragma once\nstruct Unused { int value; };\n";
    let session =
        a_session_with_the_cleaner(&[("/p/unused.h", header), ("/p/a.cpp", source)], "/p/a.cpp");
    let findings = unused_includes(&session, "/p/a.cpp");
    assert_reported(
        &findings
            .iter()
            .map(|finding| finding.code)
            .collect::<Vec<_>>(),
        DiagnosticCode::UnusedInclude,
        "one unused include",
    );
    assert_eq!(findings.len(), 1, "{findings:?}");
    let fix = check::fix(source, findings[0].fix.as_ref().expect("a recipe"))
        .expect("the recipe builds an edit");
    let mut edited = source.to_string();
    for edit in fix.edits.iter().rev() {
        edited.replace_range(
            edit.range.start_offset..edit.range.end_offset(),
            &edit.new_text,
        );
    }
    assert!(!edited.contains("#include"), "{edited}");
}

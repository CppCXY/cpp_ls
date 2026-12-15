//! **The written reading** — the visible tokens and the directives scanned from them.

use crate::file::coordinates::FileOffset;
use crate::file::paths::MemoryFiles;
use std::sync::Arc;

use super::*;

#[test]
pub(crate) fn written_file_has_tokens_and_directive_lines() {
    let text = "#define N 1\nint x = N;\n#include \"a.h\"\n";
    let files = MemoryFiles::new()
        .with_file("/p/a.h", "int y;\n")
        .with_file("/p/a.cpp", text);
    let fixture = Memory::new("the-written-reading", &files);
    let mut session = fixture.session();
    session.did_open("/p/a.cpp", text);

    let written = session.written_file("/p/a.cpp").expect("the file is held");
    assert_eq!(written.tokens.source.as_ref(), text);
    assert_eq!(
        written
            .tokens
            .tokens
            .iter()
            .map(|token| &text[token.range.start_offset..token.range.end_offset()])
            .collect::<String>(),
        text,
        "the written tokens cover the source byte for byte"
    );

    let define = written
        .directive_at(FileOffset::new(
            text.find("#define").expect("the directive"),
        ))
        .expect("the cursor is on the define line");
    assert_eq!(define.line.start_offset, 0);
    assert_eq!(
        written.directive_at(FileOffset::new(text.find("int x").expect("the code"))),
        None,
        "ordinary C++ is not a directive"
    );
}

/// **The lexed tokens and directive scan are shared, and an edit is a miss.** Requests ask the written reading
/// repeatedly (hover, completion, references, rename); re-lexing and rescanning on each call made a large header a
/// per-request cost. The VFS replaces the text's `Arc` on an edit, which is the version check — not a content hash.
#[test]
pub(crate) fn repeated_written_reads_share_tokens_and_an_edit_invalidates() {
    let text = "#define N 1\nint x = N;\n";
    let files = MemoryFiles::new().with_file("/p/a.cpp", text);
    let fixture = Memory::new("written-reading-cache", &files);
    let mut session = fixture.session();
    session.did_open("/p/a.cpp", text);

    let first = session.written_file("/p/a.cpp").expect("the file is held");
    let second = session.written_file("/p/a.cpp").expect("the file is held");
    assert!(
        Arc::ptr_eq(&first.tokens.tokens, &second.tokens.tokens),
        "the token vector is shared between reads"
    );
    assert!(
        Arc::ptr_eq(&first.directives, &second.directives),
        "the directive scan is shared between reads"
    );

    session.did_change("/p/a.cpp", "#define N 2\nint x = N;\n");
    let edited = session.written_file("/p/a.cpp").expect("the file is held");
    assert!(
        !Arc::ptr_eq(&first.tokens.tokens, &edited.tokens.tokens),
        "the edit's new text is a miss, not the previous token vector"
    );
    assert_eq!(edited.tokens.source.as_ref(), "#define N 2\nint x = N;\n");
}

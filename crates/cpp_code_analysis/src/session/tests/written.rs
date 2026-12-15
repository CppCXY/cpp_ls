//! **The written reading** — the visible tokens and the directives scanned from them.

use crate::file::coordinates::FileOffset;
use crate::file::paths::MemoryFiles;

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

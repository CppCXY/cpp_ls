//! # Small shared pieces
//!
//! Each file here is one concept used from more than one layer, which is the only reason a `util` module earns
//! its place: `catch_unwind` is the panic boundary every handler call goes through, `uri` is the one place a URI
//! becomes a path, `position` is the one place a client's line and UTF-16 column becomes a byte offset (and back),
//! `kind` is the one place a declaration's kind becomes the protocol's icon, and `time_cancel_token` is the
//! timeout-plus-cancellation combinator the indexing progress uses.
//!
//! Two files the Lua skeleton had are **gone on purpose**: `desc.rs` (parsing `---@param` doc strings) and
//! `module_name_convert.rs` (`require` module paths) — both are Lua's language, not this server's. The C++
//! equivalents (doc comments, header/source pairing) get their own module when the hover and completion work
//! starts;

use cpp_code_analysis::FileProvider;
use cpp_code_analysis::Session;
use cpp_code_analysis::read_local_text;
use cpp_parser::CppTokenKind;
use cpp_parser::LexerConfig;
use cpp_parser::is_trivia;
use cpp_parser::lex;
mod catch_unwind;
mod kind;
mod position;
mod time_cancel_token;
mod type_text;
mod uri;

mod messages;

pub use catch_unwind::catch_unwind;
pub use kind::symbol_kind;
pub use messages::set_locale;
pub use position::{
    file_offset_at_position, file_offset_at_position_in_written, line_body, offset_at_position,
    position_at_offset, position_in, position_in_file,
};
// `position_in_file` is the one a handler wants for a file the VFS is holding; `position_in` is the piece it is
// built from, and what a handler with its own text and line index uses — a declaration in a header this session
// never read, which is why it is public.
pub use time_cancel_token::time_cancel_token;
pub use type_text::{abbreviated as abbreviated_type, wrapped as wrapped_declaration};
pub use uri::{path_to_uri, uri_to_file_path};

/// Is `path` inside `root`, compared the way this server compares paths elsewhere?
///
/// Byte-for-byte only after normalising: Windows compares case-insensitively and spells separators both ways, and the
/// two sides of a comparison like this come from different places — an index's file list and a configuration's root — so
/// a raw `starts_with` answers "outside" for a file the user just wrote. That is the same rule the index's own path
/// keys follow, stated once here so a write boundary and a workspace boundary cannot disagree.
pub fn is_inside(path: &std::path::Path, root: &std::path::Path) -> bool {
    let flatten = |path: &std::path::Path| {
        let text = path.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            text.to_lowercase()
        } else {
            text
        }
    };
    let path = flatten(path);
    let root = flatten(root);
    path == root || path.starts_with(&format!("{root}/"))
}

/// **Read a file a handler needs outside the cursor's view** — the held text, the session's provider, or the local
/// file decoded with the project's fallback encoding.
///
/// The final disk read is deliberate: a file the index read from its disk cache is not in the VFS, and a session
/// over a memory provider in a test may not have it either. The old code called `std::fs::read_to_string` here; a
/// non-UTF-8 file now gets the same fallback as every other local read.
pub(crate) fn read_text<F: FileProvider + Clone>(
    session: &Session<F>,
    path: &std::path::Path,
) -> Option<String> {
    session.read_text(path).or_else(|| {
        let fallback = session
            .project_config()
            .config
            .workspace
            .fallback_encoding
            .as_deref();
        read_local_text(path, fallback).ok()
    })
}

/// **A module or partition name is one or more identifiers separated by dots.**
///
/// Checked by the same lexer that reads source: keywords, operators, whitespace and comments in the middle of a
/// name are refused because a replacement carrying them would not be the name the client is being shown.
pub(crate) fn is_module_name(name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let (tokens, _) = lex(name, &LexerConfig::default());
    let mut identifiers = 0usize;
    let mut expecting_identifier = true;
    for token in tokens {
        if token.kind == CppTokenKind::Eof {
            continue;
        }
        if is_trivia(token.kind) {
            return false;
        }
        if expecting_identifier {
            if token.kind != CppTokenKind::Identifier {
                return false;
            }
            identifiers += 1;
            expecting_identifier = false;
        } else {
            if token.kind != CppTokenKind::Dot {
                return false;
            }
            expecting_identifier = true;
        }
    }
    identifiers > 0 && !expecting_identifier
}

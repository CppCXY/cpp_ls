//! One file, parsed — what a cursor query is answered against.
//!
//! A query about a *position* needs three things the index does not hold: the file's **text** (the buffer when the
//! user is typing in it), its **scopes** (which declaration a name at an offset means — a summary records facts
//! about declarations, not the syntax a position resolves against), and the **line index** that turns a client's
//! line and column into the byte offset every layer below speaks.
//!
//! ```text
//! FileView {
//!     file        which file in the VFS this is — its identity, not its spelling
//!     path        where it is, for the layers that still speak paths
//!     source      the text, shared: no copy per request
//!     line_index  the index *of that text*, shared, built when the VFS took the file in
//!     tree/root   the parse of it
//!     scopes      the file's scopes, built from the same tree
//!     open        did the text come from an editor buffer?
//! }
//! ```
//!
//! # Why it borrows nothing
//!
//! A view is the VFS's entry plus a parse, and the two shared halves are `Arc`s — so a view **outlives the call
//! that made it** without holding a lock or a borrow of the session. That is what a request needs: the handler
//! resolves a position, asks several questions about one file, and hands a location back to the client, all while
//! other requests read the same session.
//!
//! # Why the line index is not derived here
//!
//! It used to be: `offset_at` built a `LineIndex` per call, which is a **scan of the whole file** for every
//! position a client asked about — the wrong side of the boundary, because the file's lines change exactly when its
//! text does, and the VFS is what knows about that. See [`crate::file::vfs`]: the text and its index are made
//! together and replaced together, so a view's index can never be one edit behind its text.

use super::SyntaxAnalysis;
use crate::CompilerConfig;
use crate::MacroInvocation;
use crate::Origin;
use crate::preprocess;
use crate::preprocess::directive::SpannedDirective;
use crate::sema;
use cpp_parser::CppAstNode as _;
use cpp_parser::CppParser;
use cpp_parser::CppTokenData;
use cpp_parser::CppTokenKind;
use cpp_parser::Dialect;
use cpp_parser::LexerConfig;
use cpp_parser::MacroEnvironment;
use cpp_parser::ParserConfig;
use cpp_parser::ProjectLanguage;
use cpp_parser::SourceRange;
use cpp_parser::documentation_of;
use cpp_parser::features;
use cpp_parser::is_trivia;
use cpp_parser::lex;
use cpp_parser::source_range;
use cpp_parser::token_at;
use std::path::PathBuf;
use std::sync::Arc;

use cpp_parser::{CppDocComment, CppParseError, CppSyntaxNode, CppSyntaxTree, LineIndex};

use crate::file::coordinates::{FileOffset, ReadingOffset};
use crate::file::paths::FileId;
use crate::file::vfs::VfsFile;
use crate::symbol::ScopeTree;

/// **A file's own text, lexed — and deliberately not parsed.**
///
/// This is what a question about the **text** is answered from: a fold, a selection range, a bracket, a highlight,
/// the span of a diagnostic, the bytes a rename would edit. Returned by [`crate::Session::tokens_of`].
///
/// # Why it has no tree
///
/// Because C++ source with its macros unexpanded **is not a program**. The tree a grammar builds from it is shaped
/// like a syntax tree and means nothing as one — measured on MSVC's headers, `<xutility>` has 84 error nodes read as
/// written and **0** read after preprocessing, `<xstring>` 17 against 0 (`examples/cooked_parse.rs`). A struct that
/// carried that tree would be handed to a caller that would eventually ask it what a name means.
///
/// So the type is the boundary: **tokens and positions, no declarations and no scopes.** A caller that needs
/// meaning has one route — [`crate::Session::view`], which answers from a rendering, and answers `None` while there
/// is none so that the caller defers instead of guessing.
///
/// The lexer is the parser's own ([`cpp_parser::lex`]), so a token here begins and ends exactly where the parser's
/// does; there is one token stream in this crate and this is not a second one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokensOf {
    /// The file this is about.
    pub path: PathBuf,
    /// The file's own text. Every offset in this struct is an offset into this.
    pub source: Arc<str>,
    /// The line index of [`TokensOf::source`], shared with the VFS rather than rebuilt.
    pub line_index: Arc<LineIndex>,
    /// Did the text come from an open buffer rather than from the file?
    pub open: bool,
    /// Every token of the text, in order. They cover the file byte for byte, so concatenating their text reproduces
    /// `source` — which is what makes a range built from two of them a range in this file.
    pub tokens: Arc<[CppTokenData]>,
}

impl TokensOf {
    /// The token containing an offset, if one does. Whitespace and newlines are tokens too, so this answers for any
    /// offset inside the file.
    pub fn token_at(&self, offset: ReadingOffset) -> Option<&CppTokenData> {
        let offset = offset.get();
        self.tokens
            .iter()
            .find(|token| token.range.start_offset <= offset && offset < token.range.end_offset())
    }

    /// The text of a range, and `None` when it is not inside this file.
    ///
    /// A convenience over indexing `source`, because that is what every lexical caller does with a range and the
    /// bounds check is the part that gets forgotten.
    pub fn text_of(&self, range: SourceRange) -> Option<&str> {
        self.source.get(range.start_offset..range.end_offset())
    }

    /// A **line and column** to a byte offset, both counted from zero.
    ///
    /// The mapping a client's positions need, and the one place LSP's own rule is *not* implemented: the columns this
    /// counts are characters, while the protocol counts UTF-16 code units, and the two differ on a line with an emoji
    /// or any character outside the basic plane. That conversion is the protocol layer's — doing it here would put a
    /// rule about a wire format in the crate that has no wire format.
    ///
    /// A lookup in the index the VFS already built: no scan, and no way for the answer to be about a different text
    /// than the one it was built from.
    pub fn offset_at(&self, line: usize, column: usize) -> Option<ReadingOffset> {
        self.line_index
            .get_offset(line, column, &self.source)
            .map(|at| ReadingOffset::new(usize::from(at)))
    }

    /// A byte offset back to a **line and column** — the inverse of [`TokensOf::offset_at`], and the direction a
    /// diagnostic needs: a position is what a client is told.
    ///
    /// A position past the end of the text answers `None` rather than clamping: an offset that is not in the file is
    /// a caller's mistake, and a range built from a clamped one would point at the wrong code.
    pub fn position_at(&self, offset: ReadingOffset) -> Option<(usize, usize)> {
        let offset = offset.get();
        self.line_index.position_of(offset, &self.source)
    }

    /// The text, for a caller that wants a `&str` rather than the shared handle.
    pub fn source(&self) -> &str {
        &self.source
    }
}

/// **The visible file with its preprocessor directives.** The appearance layer's two readings together: the
/// written tokens, which cover the source byte for byte, and the directives scanned from those same tokens.
///
/// They are read together because a directive is a rule about lines in the token stream, not a construct in a
/// syntax tree. A hover or completion inside a directive asks this layer; a semantic question maps into the
/// cooked view instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenFile {
    pub tokens: TokensOf,
    pub directives: Arc<[SpannedDirective]>,
}

impl WrittenFile {
    /// The directive whose **own logical line** contains `offset`; `None` in ordinary C++ and in trivia between
    /// directives. The trailing comment after a directive is not part of its line.
    pub fn directive_at(&self, offset: FileOffset) -> Option<&SpannedDirective> {
        self.directives
            .iter()
            .find(|directive| directive.line.contain(offset.get()))
    }

    fn token_is_in_a_directive(&self, start: usize, end: usize) -> bool {
        self.directives.iter().any(|directive| {
            directive.range.start_offset <= start && end <= directive.range.end_offset()
        })
    }

    /// **The start of the declaration that contains `offset`**, read from the token stream.
    ///
    /// The last statement/body delimiter before the cursor starts the next declaration; comments and directives are
    /// trivia and are skipped. This is the written side's answer, independent of the cooked tree.
    pub fn declaration_start_at(&self, offset: usize) -> Option<usize> {
        let source = self.tokens.source.as_ref();
        let tokens = &self.tokens.tokens;
        let mut boundary = 0usize;
        for token in tokens.iter() {
            if token.range.end_offset() > offset {
                break;
            }
            let Some(text) = source.get(token.range.start_offset..token.range.end_offset()) else {
                continue;
            };
            if matches!(text, ";" | "{" | "}") {
                boundary = token.range.end_offset();
            }
        }
        tokens.iter().find_map(|token| {
            if token.range.start_offset < boundary || token.range.start_offset > offset {
                return None;
            }
            if is_trivia(token.kind)
                || self.token_is_in_a_directive(token.range.start_offset, token.range.end_offset())
            {
                return None;
            }
            Some(token.range.start_offset)
        })
    }

    /// **The comment immediately before a declaration**, if the written tokens have one.
    ///
    /// Trailing `///<` comments document what comes before them and are refused. Any other comment (plain or
    /// documentation) is returned; the caller decides what to render.
    pub fn comment_before(&self, declaration_start: usize) -> Option<&str> {
        let source = self.tokens.source.as_ref();
        let mut start: Option<usize> = None;
        let mut end: Option<usize> = None;
        for token in self.tokens.tokens.iter().rev() {
            if token.range.end_offset() > declaration_start {
                continue;
            }
            if self.token_is_in_a_directive(token.range.start_offset, token.range.end_offset()) {
                continue;
            }
            if is_trivia(token.kind) {
                if matches!(
                    token.kind,
                    CppTokenKind::LineComment | CppTokenKind::BlockComment
                ) {
                    let comment = source.get(token.range.start_offset..token.range.end_offset())?;
                    let trimmed = comment.trim_start();
                    if trimmed.starts_with("///<")
                        || trimmed.starts_with("//!<")
                        || trimmed.starts_with("/**<")
                        || trimmed.starts_with("/*!<")
                    {
                        return None;
                    }
                    if let Some(current_start) = start {
                        let gap = source.get(token.range.end_offset()..current_start)?;
                        if gap.chars().filter(|character| *character == '\n').count() > 1 {
                            break;
                        }
                        start = Some(token.range.start_offset);
                    } else {
                        start = Some(token.range.start_offset);
                        end = Some(token.range.end_offset());
                    }
                }
                continue;
            }
            break;
        }
        let (start, end) = (start?, end?);
        source.get(start..end)
    }
}

/// **The typed documentation comment above a written declaration.**
///
/// The comment is parsed on its own, with a synthetic declaration after it; this is a comment parser, not a parse of
/// the file's C++ (no directives, no masking, no full-file tree).
pub(crate) fn documentation_in_written(
    written: &WrittenFile,
    offset: usize,
) -> Option<CppDocComment> {
    let declaration_start = written.declaration_start_at(offset)?;
    let comment = written.comment_before(declaration_start)?;
    let synthetic = format!("{comment}\nint __cppls_doc_owner;\n");
    let tree = CppParser::parse(&synthetic, ParserConfig::default());
    tree.get_red_root()
        .descendants()
        .find_map(CppDocComment::cast)
}

/// A file in the VFS, parsed, with its scopes.
#[derive(Debug, Clone)]
pub struct FileView {
    /// The file's identity inside the VFS — stable across spellings of its path, and what the view is *of*.
    pub file: FileId,
    pub path: PathBuf,
    /// The text analysed: the buffer when open, the file otherwise. Shared with the VFS, so a view costs a pointer.
    ///
    /// **This is the *reading*, and the two are not always the same text.** For a view of a file's own tokens they
    /// are the file, and every offset in this struct is a file offset. For a view of a **rendering** — what a
    /// preprocessor produced, which is what a compiler's parser is handed — they are the rendering, and the offsets
    /// are the rendering's; [`FileView::file_offset_of`] and [`FileView::reading_offset_of`] are the way between the
    /// two, and [`FileView::written`] is the text on the other side.
    pub source: Arc<str>,
    /// The line index **of [`FileView::source`]** — the same one the VFS built when it took this text in.
    pub line_index: Arc<LineIndex>,
    /// The parse of [`FileView::source`], kept because a caller may want the diagnostics or the token list.
    /// The parse of `source`, kept because a caller may want the diagnostics or the token list.
    ///
    /// **Behind an `Arc`, because a view is cloned per request and a tree is the expensive half.** The token
    /// vector alone is twelve bytes per token, so a clone of the tree is a copy of megabytes; behind an `Arc` a
    /// clone of a view is a handful of reference-count bumps, which is what makes [`crate::Session::view`] able
    /// to answer from a cache. Every use reads through the deref and needs no change.
    pub tree: Arc<CppSyntaxTree>,
    /// The tree's root. Exactly `tree.get_red_root()`, kept because every query wants it and re-deriving a red root
    /// per query would allocate one per query.
    pub root: CppSyntaxNode,
    /// The file's scopes, built from the same tree.
    /// The file's scopes, built from the same tree.
    ///
    /// Behind an `Arc` for the same reason as [`FileView::tree`]: a `ScopeTree` is a `Vec<Scope>` plus maps and
    /// cloning one is proportional to the file.
    pub scopes: Arc<ScopeTree>,
    /// Did the text come from an open buffer rather than from the file?
    pub open: bool,
    /// **The file's own text, when [`FileView::source`] is a rendering of it.**
    ///
    /// `None` — the ordinary case, and every view until a rendering one existed — means the two are the same text
    /// and the mapping below is the identity.
    written: Option<Arc<str>>,
    /// **The line index of [`FileView::written`]** — the file's own, which is the one a client's positions are in.
    ///
    /// Kept beside the written text rather than derived per request: a line index is a scan of the whole file, a
    /// file with a rendering is a standard-library header of a hundred thousand lines, and a client asks about a
    /// position on every keystroke.
    written_lines: Option<Arc<LineIndex>>,
    /// **The view's syntax, read once** — the buckets every inlay feature reads, the concepts the tree declares and
    /// the declaration table its queries share. Built lazily; a clone of a view shares the cell, so a request that
    /// hands the same view to four features walks the tree once. See [`SyntaxAnalysis`].
    syntax: Arc<std::cell::OnceCell<SyntaxAnalysis>>,
    /// **One entry per token of the stream the rendering was made from**, in the same order, each saying where the
    /// spelling is in the rendering and where to act on it in the file.
    ///
    /// Empty exactly when [`FileView::written`] is `None`. It is an `Arc<[_]>` rather than a `Vec` because a view is
    /// cloned per request — every handler takes one — and a header's rendering is hundreds of thousands of tokens.
    reading: Arc<[preprocess::cooked::RenderedSpan]>,
}

/// **A parsed view without its red root** — what a session can cache, and why the split exists.
///
/// rowan's `SyntaxNode` is neither `Send` nor `Sync` (its own documentation says so, and it is why
/// [`crate::CppSyntaxTree`] holds a `GreenNode`), while a session is shared across a language server's threads. So
/// what a cache may hold is everything a view is made of **except** the red root: the green tree, the scopes, the two
/// texts, their line indexes and the span mapping — all `Send + Sync`, and all of them `Arc`s after the first build.
/// [`FileView::from_parsed`] puts a root back, which is one allocation against the parse it replaces.
#[derive(Debug, Clone)]
pub struct ParsedView {
    pub file: FileId,
    pub path: PathBuf,
    pub source: Arc<str>,
    pub line_index: Arc<LineIndex>,
    pub tree: Arc<CppSyntaxTree>,
    pub scopes: Arc<ScopeTree>,
    pub open: bool,
    pub written: Option<Arc<str>>,
    pub written_lines: Option<Arc<LineIndex>>,
    pub reading: Arc<[preprocess::cooked::RenderedSpan]>,
}

/// **The pieces of a file a rendering parse actually reads.** A parse needs the written text and its line index to
/// build the reverse coordinate mapping, plus identity/open state for the resulting view; it does not need a VFS
/// entry, a path lookup, or anything else a `VfsFile` happens to carry. The Salsa query builds this from its inputs
/// directly, while ordinary callers borrow it from their `VfsFile`.
#[derive(Clone, Copy)]
pub(crate) struct RenderingFile<'a> {
    pub id: FileId,
    pub path: &'a std::path::Path,
    pub text: &'a Arc<str>,
    pub line_index: &'a Arc<LineIndex>,
    pub open: bool,
}

impl<'a> RenderingFile<'a> {
    pub(crate) fn of(file: &'a VfsFile) -> Self {
        Self {
            id: file.id,
            path: &file.path,
            text: &file.text,
            line_index: &file.line_index,
            open: file.open,
        }
    }
}

/// Replace each preprocessor directive line with spaces of the same byte length.
///
/// The raw view answers questions about the file the reader is editing, whose offsets must not move. The parser is
/// not a preprocessor: it must not see `#` or the tokens of a directive, but the text around them can stay exactly
/// where it is. A trailing backslash continues the directive onto the next line.
pub(crate) fn mask_preprocessor_directives(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut in_a_directive = false;
    for line in source.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let starts_a_directive = body.trim_start().starts_with('#');
        let continuing = in_a_directive || starts_a_directive;
        if continuing {
            for character in body.chars() {
                out.push(if character == '\r' { '\r' } else { ' ' });
            }
        } else {
            out.push_str(body);
        }
        if line.ends_with('\n') {
            out.push('\n');
        }
        in_a_directive = continuing && body.trim_end().ends_with('\\');
    }
    out
}

impl FileView {
    /// **The shareable half of a view** — everything but the red root, which is the one part that cannot cross
    /// threads. See [`ParsedView`].
    pub fn into_parsed(self) -> ParsedView {
        ParsedView {
            file: self.file,
            path: self.path,
            source: self.source,
            line_index: self.line_index,
            tree: self.tree,
            scopes: self.scopes,
            open: self.open,
            written: self.written,
            written_lines: self.written_lines,
            reading: self.reading,
        }
    }

    /// **The view's syntax, read once** — see [`SyntaxAnalysis`].
    pub fn syntax(&self) -> &SyntaxAnalysis {
        self.syntax.get_or_init(|| SyntaxAnalysis::of(&self.root))
    }

    /// **The declaration table this view's queries share** — a shortcut for `self.syntax().shapes()`.
    pub fn shapes(&self) -> &sema::declarations::ShapeTable {
        self.syntax().shapes()
    }

    /// A view of an already-parsed one: the red root is rebuilt, and everything else is shared.
    pub fn from_parsed(parsed: ParsedView) -> FileView {
        let root = parsed.tree.get_red_root();
        FileView {
            file: parsed.file,
            path: parsed.path,
            source: parsed.source,
            line_index: parsed.line_index,
            tree: parsed.tree,
            root,
            scopes: parsed.scopes,
            open: parsed.open,
            written: parsed.written,
            written_lines: parsed.written_lines,
            reading: parsed.reading,
            syntax: Arc::default(),
        }
    }
}

impl FileView {
    /// **Where in the file's own text the token at `in_the_reading` was written.**
    ///
    /// The question a client's position has to be answered in: a rendering's offsets are its own, and an editor
    /// speaks the file's. `None` — no rendering, or an offset past the end — means the identity, because a view of
    /// a file's own tokens has one coordinate system and it is the file's.
    ///
    /// The span's [`reported`](crate::preprocess::cooked::RenderedSpan::reported) rather than its
    /// [`written`](crate::preprocess::cooked::RenderedSpan::written), and the choice is the whole of what a reader
    /// means by "here": a token a macro produced was *written* in the header that defines the macro and *acts*
    /// where the macro was invoked, and a client shown the header would be shown a place its own buffer does not
    /// contain.
    pub fn file_offset_of(&self, in_the_reading: ReadingOffset) -> Option<FileOffset> {
        let in_the_reading = in_the_reading.get();
        if self.written.is_none() {
            return Some(FileOffset::new(in_the_reading));
        }
        Some(FileOffset::new(
            self.span_at(in_the_reading)?.reported.start_offset,
        ))
    }

    /// **The rendering's offset for a position in the file, checked against the spelling there.**
    ///
    /// The ordinary mapping is [`Session::the_rendering_offset`](crate::Session::the_rendering_offset), which walks
    /// the spans' **written** starts. A token that was substituted into a macro body can arrive without a written
    /// span, so that walk answers with the previous token — measured on neovim's `channel.c`: `ids.items` inside
    /// `DICT_OBJ(...)` mapped to the `ids` of a `for` loop ten lines above. This method asks the spans directly:
    ///
    /// * a span whose `written` range contains the offset is preferred, and the position inside it is preserved;
    /// * failing that, a span whose `reported` range contains it **and whose cooked spelling is `spelling`** — the
    ///   macro argument keeps its call site in `reported` even when `written` is gone, and the spelling is what keeps
    ///   the whole invocation's first token from winning.
    ///
    /// `None` when neither exists; the caller can still fall back to the ordinary map.
    pub fn reading_offset_of_the_written(
        &self,
        written: usize,
        spelling: &str,
    ) -> Option<ReadingOffset> {
        if self.written.is_none() {
            return Some(ReadingOffset::new(written));
        }
        // **The token's neighbours are the fact the spans lost.** A macro argument substituted into a body may keep
        // only the *invocation's* reported range, so every token in the expansion reports the same call site — and
        // `items` in `ret.items` cannot be told from `items` in `ids.items` by that range. The written text still has
        // the token's own neighbours (`ids.` before, `[` after); compare them against the rendering's, and the
        // spelling plus its context picks the occurrence the reader is on.
        let written_text = self.written.as_deref().unwrap_or_default();
        let token_start = written_text[..written.min(written_text.len())]
            .char_indices()
            .rev()
            .take_while(|(_, character)| character.is_alphanumeric() || *character == '_')
            .last()
            .map_or(written, |(at, _)| at);
        let token_end = token_start + spelling.len();
        let before = written_context_before(written_text, token_start);
        let after = written_context_after(written_text, token_end);
        let mut contextual: Option<&preprocess::cooked::RenderedSpan> = None;
        for span in self.reading.iter() {
            if let Some(written_range) = span.written
                && written_range.contain(written)
            {
                return Some(ReadingOffset::new(
                    span.cooked.start_offset + (written - written_range.start_offset),
                ));
            }
            if self
                .source
                .get(span.cooked.start_offset..span.cooked.end_offset())
                != Some(spelling)
            {
                continue;
            }
            if span.reported.contain(written) {
                let rendered_before =
                    written_context_before(&self.source, span.cooked.start_offset);
                let rendered_after = written_context_after(&self.source, span.cooked.end_offset());
                if rendered_before == before && rendered_after == after && contextual.is_none() {
                    contextual = Some(span);
                }
            }
        }
        contextual
            .map(|span| ReadingOffset::new(span.cooked.start_offset + (written - token_start)))
    }

    /// **The macro invocation whose expansion covers this file offset.**
    ///
    /// The cook already records the chain in every rendered token's [`Origin`] — which `#define` was used, and in
    /// which file — and this view holds the spans. So a hover at a macro use can answer from the expansion the
    /// compiler actually made, instead of rebuilding a candidate list from summaries. The call site is not always
    /// the token's own range (an argument can be substituted into a body), but the invocation's call site is
    /// always a range in this file; the offset only has to fall inside it.
    pub fn macro_invocation_at(&self, written: usize, name: &str) -> Option<&MacroInvocation> {
        self.reading.iter().find_map(|span| {
            let Origin::Expanded { invocations } = &span.origin else {
                return None;
            };
            invocations.iter().find(|invocation| {
                invocation.name.as_ref() == name && invocation.call_site.contain(written)
            })
        })
    }

    /// **Every macro invocation the cook actually expanded.** The provenance is on each rendered span, and
    /// `call_site` is in the file's own coordinates — the exact answer for "was this written name a macro here?",
    /// which a spelling set ("some header defines `max`") cannot give: `std::max` is a member, not the macro.
    pub fn macro_invocations(&self) -> impl Iterator<Item = &MacroInvocation> {
        self.reading
            .iter()
            .filter_map(|span| match &span.origin {
                Origin::Expanded { invocations } => Some(invocations.iter()),
                _ => None,
            })
            .flatten()
    }

    /// **Where in the file a *range's end* is** — the outbound mapping for the far end of a range.
    ///
    /// [`FileView::file_offset_of`] answers with the span **containing** an offset, so an end that falls in
    /// whitespace walks forward to the next token: a finding about the value `123` in `std::string x = 123;` came
    /// out covering the rest of the line, because the end of the expression is followed by a `;` and a newline that
    /// the *next* span owns. A range's end is the end of the **last byte the range covers**, which is what this
    /// asks for — and it is a separate method rather than a flag because the two ends of a range are two different
    /// questions, which is the lesson this crate keeps relearning.
    pub fn file_offset_of_end(&self, in_the_reading: ReadingOffset) -> Option<FileOffset> {
        let in_the_reading = in_the_reading.get();
        if self.written.is_none() {
            return Some(FileOffset::new(in_the_reading));
        }
        if in_the_reading == 0 {
            return Some(FileOffset::new(0));
        }

        // **Position-preserving inside the span, not "the span's end".** A span's reported range covers the trivia
        // that rides with the text it stands for, so answering with its end made a range one byte too long: measured
        // on `if (x = 1) { … }`, the condition's end mapped from 35 to 36 and a finding about `"(x = 1) "` came out
        // quoting `"(x = 1) {"` — which is the "the range covers the whole line" a reader sees, and the reason the
        // guard that checks a finding is about this file's own text was dropping every finding of this check.
        //
        // The end of a range is the position just past its last byte, so the answer is the span's start plus however
        // far into the span that last byte is: exact for a span that maps one byte to one byte, and for a span that
        // maps a macro's expansion it lands one byte past the invoked token, which is where the reader sees it.
        let last = self.span_at(in_the_reading - 1)?;
        let into_the_span = (in_the_reading - 1).saturating_sub(last.cooked.start_offset);
        Some(FileOffset::new(
            last.reported.start_offset + into_the_span + 1,
        ))
    }

    /// **A whole range of the reading, as the range of the file a reader would point at.**
    ///
    /// The companion of [`FileView::file_offset_of`], and separate from it for the reason a range is not two
    /// offsets: a macro's expansion reports **one** position for each of its tokens — the invocation — so mapping a
    /// range end by end collapses anything built from a body onto that one spot.
    ///
    /// The answer is the **bounding range of every span the range covers**. A range entirely inside a macro body
    /// therefore maps to the whole invocation, which is the text a reader can see and fold; a range the file wrote,
    /// with a macro's argument in the middle, maps to itself with the argument's call site in place.
    ///
    /// `None` when no span covers the range — the spans tile the rendering, so a gap is text the cook produced
    /// rather than text anyone wrote. See [`FileView::was_written_here`], which relies on the same tiling.
    pub fn file_range_of(&self, in_the_reading: SourceRange) -> Option<SourceRange> {
        if self.written.is_none() {
            return Some(in_the_reading);
        }

        let mut bounds: Option<(usize, usize)> = None;
        for span in self
            .reading
            .iter()
            .skip_while(|span| span.cooked.end_offset() <= in_the_reading.start_offset)
            .take_while(|span| span.cooked.start_offset < in_the_reading.end_offset())
        {
            let reported = &span.reported;
            bounds = Some(match bounds {
                Some((start, end)) => (
                    start.min(reported.start_offset),
                    end.max(reported.end_offset()),
                ),
                None => (reported.start_offset, reported.end_offset()),
            });
        }

        let (start, end) = bounds?;
        Some(SourceRange::new(start, end.saturating_sub(start)))
    }

    /// **The range the file itself wrote for this reading range**, for a consumer placing tokens in the buffer.
    ///
    /// [`FileView::file_range_of`] answers "where should a diagnostic point?", which for a token produced by a macro
    /// is the whole invocation. A semantic highlighter must not paint the tokens of a macro body — nor a header
    /// inlined into this reading — over the invocation's spelling: `TEST_CPP_LOG` is twelve characters, while its
    /// expansion contains `std::printf` and would otherwise place a `std` token over the first three of them.
    ///
    /// Every covered span must have a `written` range in this file. A range made of macro arguments still answers
    /// exactly, because an argument is text this file wrote. `None` when any part came from elsewhere; the caller
    /// drops the token rather than placing it at a position the reader cannot see.
    pub fn written_range_of(&self, in_the_reading: SourceRange) -> Option<SourceRange> {
        if self.written.is_none() {
            return Some(in_the_reading);
        }
        let mut bounds: Option<(usize, usize)> = None;
        let mut any = false;
        let mut index = self
            .reading
            .partition_point(|span| span.cooked.end_offset() <= in_the_reading.start_offset);
        while let Some(span) = self.reading.get(index) {
            if span.cooked.start_offset >= in_the_reading.end_offset() {
                break;
            }
            index += 1;
            any = true;
            let written = span.written?;
            let from = in_the_reading.start_offset.max(span.cooked.start_offset);
            let to = in_the_reading.end_offset().min(span.cooked.end_offset());
            let mapped = (
                written.start_offset + (from - span.cooked.start_offset),
                written.start_offset + (to - span.cooked.start_offset),
            );
            bounds = Some(match bounds {
                Some((start, end)) => (start.min(mapped.0), end.max(mapped.1)),
                None => mapped,
            });
        }
        any.then(|| {
            let (start, end) = bounds.expect("a covering span sets the bounds");
            SourceRange::new(start, end.saturating_sub(start))
        })
    }

    /// **Was this range of the reading written in this file?**
    ///
    /// The cook already knows, per token: [`RenderedSpan::written`] is `Some` where the file wrote the spelling and
    /// `None` where it came from a macro body belonging to another file. A check runs over a **rendering** — a header
    /// inlined where its `#include` was — so a node it finds may belong to another file entirely, and a finding about
    /// it would be drawn where the reader cannot see the text: measured, on the `#include` line itself.
    ///
    /// A range that no span covers answers `false`: the spans tile the rendering, so a range between them is text
    /// the cook produced rather than text the file wrote, and "not this file's" is the honest answer for it.
    pub fn was_written_here(&self, in_the_reading: SourceRange) -> bool {
        if self.written.is_none() {
            return true;
        }
        let mut covering = self
            .reading
            .iter()
            .skip_while(|span| span.cooked.end_offset() <= in_the_reading.start_offset)
            .take_while(|span| span.cooked.start_offset < in_the_reading.end_offset());
        let mut any = false;
        for span in covering.by_ref() {
            any = true;
            if span.written.is_none() {
                return false;
            }
        }
        any
    }

    /// **Did the reader write this range directly, rather than receive it from a macro expansion?**
    ///
    /// [`FileView::was_written_here`] asks whether a spelling is written in this file, which is the right question
    /// for a diagnostic about a declaration and the wrong one for an inlay hint placed on a call. A macro defined in
    /// this file still passes `was_written_here` for the tokens its body contributes, while the reader typed only
    /// the invocation; the call the body contains reports at that invocation, so a parameter label would be drawn
    /// in front of the wrong source text. Every token of the range must have a written span *and* be an
    /// [`Origin::Source`] token for a hint to be placed on it.
    pub fn was_written_as_source(&self, in_the_reading: SourceRange) -> bool {
        if self.written.is_none() {
            return true;
        }
        let mut covering = self
            .reading
            .iter()
            .skip_while(|span| span.cooked.end_offset() <= in_the_reading.start_offset)
            .take_while(|span| span.cooked.start_offset < in_the_reading.end_offset());
        let mut any = false;
        for span in covering.by_ref() {
            any = true;
            if span.written.is_none() || !matches!(span.origin, Origin::Source) {
                return false;
            }
        }
        any
    }
    /// **Where in the rendering the file's own offset `in_the_file` is acted on.**
    ///
    /// The other direction, and the one a client's position needs: an editor sends a line and a column in the file,
    /// and every layer below this struct speaks the reading. `None` when the offset is in a region the rendering
    /// does not contain — a `#if` branch nobody takes, a comment — which a caller must read as "no answer here"
    /// rather than as an offset of zero.
    pub fn reading_offset_of(&self, in_the_file: FileOffset) -> Option<ReadingOffset> {
        let in_the_file = in_the_file.get();
        if self.written.is_none() {
            return Some(ReadingOffset::new(in_the_file));
        }
        // **A token the file wrote is found by where it was _written_, not by where it reports.**
        //
        // The two fields answer different questions and this lookup was asking the wrong one. `reported` is where a
        // token should be *shown* — and for anything a macro produced that is the **outermost call site**, which is
        // the text the reader can see. `written` is where the token actually sits in this file, and it is `Some` for
        // exactly the tokens this file spelled: including **a macro's arguments**, which the file writes in full and
        // the expansion copies.
        //
        // Reading `reported` therefore lost the cursor inside a macro's argument: every span of the expansion reports
        // the call site, so the first one at or after the cursor was a token of the *outer* call. Measured on
        // `PICK(1, scale(2, |))` with `#define PICK(first, second) pick_impl((first), (second))`: the file offset 154
        // (just before `scale`'s closing parenthesis) mapped to **63**, while `scale(2, )` occupies 69..79 of the
        // rendering — the cursor landed before the call it was inside, `call_around` answered the enclosing
        // `pick_impl`, and signature help had no declaration to answer with.
        //
        // The written search comes first and the reporting one still follows it, because they are both right about
        // their own positions: a cursor on a `#define` line, or inside text a macro produced and this file did not
        // write, has no written span and keeps the answer it had.
        // **The caret at the end of a word it is typing is still in that word.** The client's position is where the
        // *next* character goes, so after `lis` it is one past the `s` — an offset no span contains, because a span is
        // the token's own bytes. Asked in the **file's** coordinates, because that is the space the cursor is in and
        // the one the written ranges live in; the rendering offset comes back out of `cooked`.
        //
        // Without this the lookup below answers `None` for the commonest position a completion is asked at: measured
        // on a file whose first four lines are `#define`s and whose last line is `lis`, the caret at the end of `lis`
        // mapped to nothing and the completion list was **empty**, while one byte earlier held every macro.
        if let Some(previous) = self.reading.iter().rev().find(|span| {
            span.written
                .as_ref()
                .is_some_and(|written| written.end_offset() == in_the_file)
        }) {
            return Some(ReadingOffset::new(previous.cooked.end_offset()));
        }
        let span = self
            .reading
            .iter()
            .find(|span| {
                span.written.as_ref().is_some_and(|written| {
                    written.start_offset <= in_the_file && in_the_file < written.end_offset()
                })
            })
            .or_else(|| {
                self.reading
                    .iter()
                    .find(|span| span.reported.end_offset() > in_the_file)
            })?;

        // **A cursor exactly after a token, with deleted text after it, is still after that token.**
        //
        // The commonest position a completion is asked at is the one a keystroke leaves the caret in: `auto x = a|`.
        // The newline that follows it produced no token, so the cursor is in a *gap* — and the gap rule below
        // answers with the **next** token's start, which here is `return` on the next line. Everything downstream
        // then reads the position as "a name has not been typed": the list came back unfiltered (`a|` offered every
        // name in scope), narrower (`an|` offered only the keywords, because the prefix had become the last `n`), and
        // accepting an item wrote `a` + `anotherVec` — the item's replace range was empty, so the client inserted
        // after the letter already there.
        //
        // The rule is deliberately exact — the cursor must sit **at the end of a token's written range**, with no
        // file bytes of its own — so a caret on a blank line, or in the middle of a comment, keeps the answer it had.
        if let Some(previous) = self
            .reading
            .iter()
            .rev()
            // **The end is compared in the file's coordinates, which is what this used to get wrong.** The test was
            // `span.reported.end_offset() == in_the_file` — a *rendering* offset against a *file* one — and the two
            // agree only while nothing before the cursor was deleted from the rendering. A file whose first lines are
            // `#define`s has lost them, so the caret after a name at file scope matched nothing: measured on a file
            // with four `#define`s and a trailing `lis`, this answered `None` and completion answered an **empty
            // list** — the shape a reader reports as "completion does not work at all".
            .find(|span| {
                span.written
                    .as_ref()
                    .is_some_and(|written| written.end_offset() == in_the_file)
            })
        {
            return Some(ReadingOffset::new(previous.cooked.end_offset()));
        }

        // **A cursor in a gap is a question about the text that was deleted, and the answer is not the next token.**
        //
        // The spans do not tile the file: a comment, a `#define`, an `#include` line and the branch of an `#if`
        // nobody takes all produce no tokens, so there are gaps between one span's *reported* end and the next one's
        // start. Measured:
        //
        // ```text
        //   file    "int f() { // a note\n    return 0;\n}\n"   (36 bytes)
        //   reading "int f() { return 0; }"                      (21 bytes)
        //   cursor 14, inside the comment  ->  Some(10), where the rendering has "return"
        // ```
        //
        // The answer is the **start of the token the cursor is nearest**, which is what this mapping meant before the
        // note above existed. `None` was tried for the gap and made the suite worse (13 passing → 12): a caller with
        // no offset has no answer to give, while a caller at the token's start has one it can then refuse. Refusing
        // at the *query* — "is this position in a comment" — is where that belongs, and it is already asked there.

        // **How far into the token the cursor is, carried across.** Returning the token's start loses it, and the
        // loss is not cosmetic: a cursor five bytes into `local_variable` arrives at the *first* byte of the token,
        // where a completion reads "nothing has been typed" and answers an unfiltered list. Measured on the
        // completion fixture:
        //
        // ```text
        //   cursor: file 112 -> reading 80   (the same spot is 85 in the rendering)
        //   the token starts at 107 in the file and 80 in the rendering
        //   the two cursors differ by 32; the two token starts differ by 27
        // ```
        //
        // The token start mapped correctly (107 → 80) while the cursor inside it did not.
        //
        // The offset is only meaningful when the file **wrote** the token: then `written` and `cooked` cover the same
        // spelling byte for byte, so a position inside one is the same distance inside the other. For a token a
        // macro produced there is no such correspondence — `written` is `None` and the answer stays the token's
        // start, which is where the expansion begins and where a cursor in that region belongs.
        let inside = match span.written {
            Some(written) if written.start_offset <= in_the_file => {
                in_the_file - written.start_offset
            }
            _ => 0,
        };
        // **A position the rendering does not have is not a position.** The rendering is shorter than the file
        // whenever a directive's text produced no tokens — a `#include` line is replaced by the header's, a `#define`
        // by nothing — so a cursor near the file's end can map past the rendering's. Returning it anyway makes every
        // caller walk a tree that does not reach there, which is a panic inside `rowan` rather than an answer:
        // measured, `Bad offset: range 0..106 offset 126` on the completion fixture, where the cursor sits just past
        // `w.` and the rendering is 106 bytes. `None` is this function's documented way of saying "no answer here".
        let mapped = span.cooked.start_offset
            + inside.min(span.cooked.end_offset() - span.cooked.start_offset);
        (mapped <= self.source.len()).then(|| ReadingOffset::new(mapped))
    }

    /// The span whose spelling covers `in_the_reading`, by binary search.
    ///
    /// The spans are in stream order, so their `cooked` ranges are sorted and do not overlap — which is what makes
    /// this a search rather than a scan. A rendering of a standard-library header is a few hundred thousand tokens
    /// and a query about a position is answered per keystroke, so a scan would be the wrong shape.
    fn span_at(&self, in_the_reading: usize) -> Option<&preprocess::cooked::RenderedSpan> {
        let at = self
            .reading
            .partition_point(|span| span.cooked.end_offset() <= in_the_reading);
        self.reading.get(at)
    }

    /// **The file's own text**, when this view is of a rendering of it.
    ///
    /// `None` for a view of the file's own tokens, where [`FileView::source`] is already that text. A consumer needs
    /// it for the one thing the rendering cannot answer: showing the reader the lines **they wrote**, with the macro
    /// still in them, rather than the expansion the compiler read.
    /// **The file's own text, whichever kind of view this is.** A *plain* view's root **is** the file's text; a
    /// *rendering's* is not, which is why the written text is kept beside it — and why the two are not interchangeable.
    ///
    /// This exists because a handler was given the plain view (the cheap one) and asked a macro question of it: every
    /// macro query reads `written_text()`, so all of them answered "no written text" and a reader hovering a macro's
    /// own `#define` was told nothing at all. Measured on a two-file C fixture through the real server.
    pub fn the_written_text(&self) -> Option<String> {
        self.written_text()
            .map(str::to_string)
            .or_else(|| Some(self.root.text().to_string()))
    }
    pub fn written_text(&self) -> Option<&str> {
        self.written.as_deref()
    }

    /// **The line index of the text a document is edited in** — the file's own when this view is of a rendering,
    /// and the rendering's own otherwise.
    ///
    /// The one a caller that turns an offset into a line and a column must use, because that pair is what a client
    /// sees. Paired with [`FileView::written_text`], which is the text the index belongs to: passing one without the
    /// other gives a line number from a different document.
    pub fn written_lines(&self) -> &LineIndex {
        self.written_lines
            .as_deref()
            .unwrap_or(self.line_index.as_ref())
    }

    /// **The byte offset in the file's own text for a line and column** — the first half of what a client's position
    /// needs.
    ///
    /// The line index is the file's own, which is why this is a method on the view rather than arithmetic at the call
    /// site: a view of a rendering holds **two** line indexes, and a caller that reaches for the wrong one gets a
    /// line number from a different document — a wrong answer rather than a missing one. The column is in
    /// **characters**, not bytes and not UTF-16; the conversion from the protocol's unit is the caller's, and
    /// `crate::util::position` is where it happens.
    pub fn file_offset_at(&self, line: usize, column: usize) -> Option<FileOffset> {
        match (&self.written, &self.written_lines) {
            (Some(text), Some(index)) => index
                .get_offset(line, column, text)
                .map(|at| FileOffset::new(usize::from(at))),
            // The ordinary case: one text and one index, and it is already the file's.
            _ => self
                .offset_at(line, column)
                .map(|at| FileOffset::new(at.get())),
        }
    }
}

/// **The documentation of what is declared at `offset`** — the comment a hover shows above a declaration.
///
/// The token's ancestors are asked, innermost first, because a cursor can be anywhere on a declaration: on the
/// name, on the type, on a `*`, on the `;`. Asking every ancestor is what makes the answer the same for all of
/// them, and it cannot answer with the *wrong* node: a node inside a declarator has no documentation of its own —
/// a comment is a sibling of the declaration, see [`cpp_parser::documentation_of`] — and that accessor verifies
/// every candidate against the forward rule, so only the node the comment actually documents matches.
///
/// The comment is returned as the parser's own node rather than as text: delimiters, line markers and `@param` are
/// the documentation layer's reading, and a rendering here would be a second implementation of it.
pub fn documentation_at(root: &CppSyntaxNode, offset: usize) -> Option<CppDocComment> {
    let ancestors = match token_at(root, offset) {
        Some(token) => token.parent_ancestors().collect::<Vec<_>>(),
        // No token at that offset (past the end of the file): the node walk still answers, and the root always has
        // a range.
        None => root.ancestors().collect(),
    };

    ancestors
        .into_iter()
        .find_map(|node| documentation_of(&node))
}

/// Could a comment be attached to the construct at `offset` in `text`?
///
/// A **filter, not a reading.** It exists so that a question about a declaration in a file this session has not
/// parsed does not parse a whole header to find out that the declaration has no documentation — and it is only
/// ever allowed to be *too permissive*: `false` is final, `true` means the parse decides.
///
/// Which is why it is loose on purpose. It walks up over the lines a comment can be separated from a declaration
/// by — blank lines and preprocessor directives, both of which the parser's own rule steps over — and accepts a
/// line that starts a line comment or that holds the end of a block comment. A `////` banner, a string literal
/// containing `*/`, a comment that turns out to document something else: each costs one parse, and the other
/// mistake is not symmetric — a `false` where a comment is would lose the documentation silently.
/// **Is the offset inside a comment or a literal in this text?** — a question about the file the reader sees, because
/// a rendering has none of them: a comment is removed before the parse and a literal's spelling can differ.
///
/// A lexer pass rather than a parse: the answer is a token kind, and the tokens of the written text are the only
/// thing needed to say what a cursor is sitting in.
pub fn in_prose(text: &str, offset: usize) -> bool {
    let (tokens, _) = lex(text, &LexerConfig::default());
    // **The token the cursor is in, or the one it sits just after.** A client's cursor is *between* two bytes, so a
    // cursor at the end of `// a note` — exactly where it lands after typing one — is not inside the comment by
    // `start <= at < end`; that test finds the token *after* it, which is the newline, and the answer was "not prose".
    // Measured: `a_comment_and_a_literal_offer_nothing` still offered the file's names.
    let at = tokens
        .iter()
        .find(|token| token.range.start_offset <= offset && offset < token.range.end_offset())
        .or_else(|| {
            tokens
                .iter()
                .find(|token| token.range.end_offset() == offset)
        });
    at.is_some_and(|token| {
        matches!(
            token.kind,
            CppTokenKind::LineComment
                | CppTokenKind::BlockComment
                | CppTokenKind::StringLiteral
                | CppTokenKind::CharLiteral
        )
    })
}

/// **The documentation comment written immediately above `offset`**, read from the text alone.
///
/// The tree's answer ([`documentation_at`]) is built on the comment's *owner* accessors, and those resolve to a
/// declaration — which a `#define` is not. Measured on neovim's `src/klib/kvec.h`: `kv_drop` is documented with
///
/// ```c
/// /// Drop last n items from kvec without resizing
/// ///
/// /// @param[out]  v  Kvec to drop items from.
/// /// @param[in]   n  Number of elements to drop.
/// #define kv_drop(v, n) ((v).size -= (n))
/// ```
///
/// and the hover card showed the source lines and no documentation at all.
///
/// The text is the authority for the same reason `might_be_documented` is: the directive is written in the file
/// and nothing about it is in a rendering. Only a comment **directly above** counts — a blank line between the two
/// ends the search, which is Doxygen's own rule — and the returned text has the line markers (`///`, ` * `) taken
/// out so that [`render_documentation`](crate::file::view) reads commands rather than punctuation.
pub fn doc_comment_before(text: &str, offset: usize) -> Option<String> {
    let before = text.get(..offset.min(text.len()))?;
    let mut lines: Vec<&str> = before.lines().collect();
    // The offset's own line is the declaration's, so the walk starts above it.
    lines.pop();
    let mut collected: Vec<&str> = Vec::new();
    for line in lines.iter().rev() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("///") {
            collected.push(trimmed.trim_start_matches("///"));
            continue;
        }
        if trimmed.starts_with("/**") || trimmed.starts_with("/*!") {
            // A block comment: this line opens it, and the text after the opener is its first line.
            let opened = trimmed.trim_start_matches("/**").trim_start_matches("/*!");
            let opened = opened.trim_end_matches("*/");
            if !opened.trim().is_empty() {
                collected.push(opened);
            }
            break;
        }
        if trimmed.starts_with('*') && !collected.is_empty() {
            collected.push(trimmed.trim_start_matches('*'));
            continue;
        }
        if trimmed.is_empty() && !collected.is_empty() {
            // A blank line **inside** a block comment is part of it; one above it ends the search.
            collected.push("");
            continue;
        }
        break;
    }
    // A blank line directly above the declaration is the one that ends the attachment, not a paragraph break.
    while collected.first().is_some_and(|line| line.trim().is_empty()) {
        collected.remove(0);
    }
    // …and one inside the comment is kept, which is what `render_documentation` reads as a block break.
    let text = collected
        .iter()
        .rev()
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.trim().is_empty()).then_some(text)
}

pub fn might_be_documented(text: &str, offset: usize) -> bool {
    let before = text
        .get(..offset.min(text.len()))
        .unwrap_or_default()
        .trim_end();

    // A block comment on the same line as the declaration: `/** Doc. */ int x;`.
    if before.ends_with("*/") {
        return true;
    }

    // **The offset's own line is not evidence — unless it *is* the evidence.** The walk below reads the last line
    // before the offset; inside a declaration that line is the declaration's own text, so a comment above it is never
    // reached: `"/// Doc.\nint x;\n"` asked at the `n` of `int` reads `"i"` and answers `false`, which this filter's
    // contract forbids (`false` is final). Dropping the partial line is the repair — **and only when it is code**: a
    // cursor at the indentation of a commented member (`    /// The n.\n    int n;` asked at the `n` of `int`) has the
    // *comment itself* as its last line, and dropping that line walks past the comment and answers `false` for a
    // declaration that is documented.
    //
    // Measured, and it is the whole of a net loss that stood for two rounds: dropping unconditionally fixed
    // `every_offset_of_the_declaration_reports_it` and `the_declarations_documentation_travels_with_the_signature`
    // and lost `a_member_is_not_documented_by_the_class_comment`,
    // `a_member_documented_by_a_nested_comment_is_found_too` and `the_check_never_rejects_a_comment_the_parser_finds`
    // (25 passing assertions against 24). The three ask at offsets whose last line is `    /// The n.` — the trace
    // this was found with reads:
    //
    // ```text
    // GUARD text_len 55 offset 15 at_line_start true  last_line "/// The class."
    // GUARD text_len 55 offset 45 at_line_start false last_line "    /// The n."
    // ```
    let at_a_line_start = offset == 0 || text.as_bytes().get(offset - 1) == Some(&b'\n');
    let last_line = before.lines().last().unwrap_or_default().trim();
    let the_last_line_is_evidence =
        at_a_line_start || last_line.starts_with("//") || last_line.contains("*/");
    let before = if the_last_line_is_evidence {
        before
    } else {
        match before.rfind('\n') {
            Some(newline) => before[..newline].trim_end(),
            // No line above at all: nothing to drop, and the walk below still has a question to answer — a comment
            // at the *end* of this very line (`int x; ///< The x.`) is one it finds.
            None => before,
        }
    };

    // **A declaration may be written over several lines before the name**, and its comment sits above the whole
    // of it:
    //
    // ```cpp
    //   /**
    //    *  @brief  Write a newline and flush the stream.
    //    */
    //   template<typename _CharT, typename _Traits>
    //     inline basic_ostream<_CharT, _Traits>&
    //     endl(basic_ostream<_CharT, _Traits>& __os)
    // ```
    //
    // Asked at `endl`, the first non-blank line above is `inline basic_ostream<…>&` — not a comment — and the old
    // answer was `false`, which this filter's contract makes *final*: hovering `endl` in `<ostream>` showed no
    // documentation while the comment above it said exactly what the reader wanted. The walk therefore continues
    // over the declaration's own head and stops where a comment would belong to something else: at the end of the
    // previous declaration (`;`, `{`, `}`).
    let mut rest = before;
    for _ in 0..12 {
        let line = match rest.rfind('\n') {
            Some(newline) => &rest[newline + 1..],
            None => rest,
        };
        let line = line.trim();

        if !line.is_empty() && !line.starts_with('#') {
            if line.starts_with("//") || line.contains("*/") {
                return true;
            }

            // The head of this declaration is over, so a comment above it belongs to another one.
            if line.ends_with(';') || line.ends_with('{') || line.ends_with('}') {
                return false;
            }
        }

        // Only blank, directive and declaration-head lines so far: the previous line.
        match rest.rfind('\n') {
            Some(newline) => rest = &rest[..newline],
            None => return false,
        }
    }

    false
}

impl FileView {
    /// Parse a file the VFS is holding, and build its scopes.
    ///
    /// The one constructor, and it takes a [`VfsFile`] rather than text so that a view cannot be made from text
    /// that has no index — the two arrive together or not at all.
    ///
    /// # The scopes are built with **no macro evidence**, and that is an answer rather than a gap
    ///
    /// A view is a buffer and its index entry; `_STD_BEGIN`'s replacement list is in a header, and nothing here has
    /// read the include graph. So this file's scopes claim exactly what this file's tokens say — which is the same
    /// reading [`crate::build_scopes`] produced before the evidence parameter existed. Declarations reached
    /// *through* a query come from their own files' summaries, where the reading was made with the closure in hand,
    /// so `std::vector` still resolves from a buffer that never mentions `std`.
    /// **`None`, by design — see the module note. There is no view of unexpanded text.**
    ///
    /// This used to build a tree and a scope tree by parsing the file's own bytes, and it was wrong at the root:
    /// C++ source with its macros unexpanded **is not a program**, so what came out was a tree shaped like a
    /// syntax tree and meaningless as one. Measured, `examples/cooked_parse.rs`, MSVC's headers:
    ///
    /// ```text
    ///   <xutility>     raw 84 error node(s)   cooked 0     (1 095 871 bytes, 77 files stitched)
    ///   <memory>       raw  8                 cooked 0
    ///   <xstring>      raw 17                 cooked 0
    ///   <utility>      raw 12                 cooked 0
    /// ```
    ///
    /// A caller that needs to **mean** something about a name must have a rendering
    /// ([`FileView::parse_rendering`], reached through [`crate::Session::view`]) — and a caller that has no rendering
    /// must **defer its answer**, not answer from this. A caller that needs a *position*, a token, a fold or a
    /// bracket wants [`crate::Session::tokens_of`], which is lexical and makes no claim about meaning.
    ///
    /// Kept as a function that answers `None` rather than deleted, so that the boundary is a place in the code with
    /// an explanation attached instead of a constructor that a future caller finds and uses.
    #[deprecated(
        note = "there is no semantic view of unexpanded text; use Session::view for meaning \
                         (and defer when it answers None) or Session::tokens_of for positions"
    )]
    pub fn parse(file: &VfsFile) -> Option<FileView> {
        let _ = file;
        None
    }

    /// **The same reading, with the macros the file's includes define.**
    ///
    /// The note above says a view has no macro evidence because "nothing here has read the include graph" — and
    /// that is true of a view made from a [`VfsFile`] alone. A view made **by a session** is a different
    /// situation: the closure is in its index, so the bodies are one lookup away, and handing them over is what
    /// turns
    ///
    /// ```cpp
    /// _STD addressof(*p)          // to a reader of this file: a name, then a call
    /// _MY_BEGIN struct thing {};  // to a reader of this file: two names and a brace
    /// ```
    ///
    /// into the qualified name and the namespace a compiler sees. `_STD` is `::std::` (`yvals_core.h:1906`) and
    /// `_STD_BEGIN` is `namespace std {`, so the difference is not cosmetic: the first makes a name resolve and the
    /// second is the only thing that says **which scope** a declaration belongs to.
    ///
    /// # Both readers get the same value
    ///
    /// The parse reads it through `ParserConfig::with_macros_from_includes` and the scope walk through
    /// [`MacroBodies`](crate::MacroBodies) — the two consumers [`crate::index::FileIndexer`]'s note describes,
    /// given one environment so they cannot disagree. That is the same arrangement the indexer uses; this is the
    /// constructor for callers that have an environment but not a `FileIndexer`.
    /// # The scope walk is what is wired, and the parse is not
    ///
    /// The two readers a body reader can serve are the **parse** and the **scope walk**, and
    /// [`crate::index::FileIndexer`]'s note describes giving one value to both. This constructor gives it to both.
    ///
    /// # Why the offsets are right here and were not before
    ///
    /// [`crate::index::FileIndexer`] carries a warning against passing an environment to a parse — "the version
    /// that passed a positional environment here was answering a *stream* offset against a *file* timeline" — and
    /// the warning is about a **`MacroView`**, the timeline of a unit, whose events carry `at` in each event's own
    /// file's coordinates (see `crate::summary::MacroView::applies_here`). Those are two different rulers and
    /// comparing them is the trap.
    ///
    /// The environment this constructor takes is the other kind: `macros_from_the_closure_with_bodies` builds
    /// [`cpp_parser::IncludedMacro::from_offset`] as **the end of the `#include` that brought the definition in**,
    /// which is an offset in *this* file — the same ruler the parse is reading with. So "is `_STD` a macro here" is
    /// answerable, and answerable correctly.
    /// [`FileView::parse_with`] for a **CUDA** unit — the flag comes from the session's configuration, because a view
    /// of a `.cu` file (or of a header included by one) must read the placement qualifiers and the launch brackets the
    /// same way the indexer did. Two readings of one file that disagreed about whether `k<<<1, 1>>>()` is a call would
    /// be two answers to every question asked about it, and the session's is the one the editor shows.
    pub fn parse_with_family(
        file: &VfsFile,
        macros: &MacroEnvironment,
        family: ProjectLanguage,
        language: Option<features::LanguageConfig>,
    ) -> FileView {
        let source = file.text.clone();
        let mut lexer_config = LexerConfig::default();
        if let Some(language) = language {
            lexer_config = lexer_config.with_language(language);
        }
        let (tokens, _) = lex(&source, &lexer_config);
        let configuration = preprocess::cooked::configuration_from_environment(macros);
        let seed = preprocess::macros::MacroTable::default();
        let start = preprocess::cooked::Over::new(&configuration.table, &seed);
        let bindings = preprocess::cooked::KeywordsAreNotMacros::for_language(
            &start,
            language.and_then(|language| language.family()),
        );
        let cooked = preprocess::cooked::cook_with_file_and_features(
            &source,
            &tokens,
            &bindings,
            Some(file.path.as_path()),
            None,
        );
        let rendered = cooked.render();
        let mut view = Self::parse_rendering_with_the_files_own_language(
            RenderingFile::of(file),
            &rendered,
            family,
            language,
            None,
        );
        view.written = Some(file.text.clone());
        view.written_lines = Some(file.line_index.clone());
        view
    }
    /// **A view of what the preprocessor produced**, rather than of the file's own tokens.
    ///
    /// This is the reading a compiler's parser is handed, and the reason it is worth having one of: a parser given
    /// a rendering never sees a macro invocation at all — `_STD` is `::std::`, `_STD_BEGIN` is `namespace std {` —
    /// so every rule in the grammar that exists to guess which identifier is a macro has nothing to do here. The
    /// scopes are built with [`crate::NoMacroBodies`] for exactly that reason: there is no body to consult, because
    /// the body has already been read.
    ///
    /// # The two coordinate systems
    ///
    /// The offsets in this view — in the tree, in the scopes, in the line index — are the **rendering's**, and the
    /// rendering is not the file: a macro that expands to twenty tokens makes everything after it sit twenty
    /// positions further along. [`FileView::file_offset_of`] and [`FileView::reading_offset_of`] are the way
    /// between the two, and [`FileView::written`] is the file's own text.
    ///
    /// A caller that ignores the difference gets an answer about the wrong place rather than no answer, which is
    /// the worse of the two failures — so the mapping is on the struct rather than a convention.
    pub fn parse_rendering(
        file: &VfsFile,
        rendered: &preprocess::cooked::RenderedCooked,
    ) -> FileView {
        Self::parse_rendering_with_family(file, rendered, ProjectLanguage::Cpp)
    }

    /// [`FileView::parse_rendering`] for a **CUDA** unit — the session's configuration decides, and the reason is the
    /// one [`FileView::parse_with_family`] gives: the reading an editor asks questions about must agree with the reading
    /// the index was built from.
    pub fn parse_rendering_with_family(
        file: &VfsFile,
        rendered: &preprocess::cooked::RenderedCooked,
        family: ProjectLanguage,
    ) -> FileView {
        Self::parse_rendering_with_the_files_own_language(
            RenderingFile::of(file),
            rendered,
            family,
            None,
            None,
        )
    }

    /// **A rendering parsed as the language the file is**, which is not a detail: the parser's feature set decides
    /// whether `restrict` is a qualifier, whether `0b1011'0110` is a literal, whether `[[fallthrough]]` is an attribute
    /// and whether a statement expression is one. `ParserConfig::default()` is C++17 in this crate, and a rendering
    /// parsed that way answers about a language the file is not — measured on a nine-file C corpus: a `restrict`
    /// parameter reported as a redefinition (a name, not the qualifier), and C23's literals and attributes as syntax
    /// errors.
    ///
    /// The language comes from the file's own [`crate::CompilerConfig`] — its `-std=`, its `.c` extension, what the
    /// project said — which is the same answer [`crate::CompilerConfig::language_for`] gives the lexer.
    pub fn parse_rendering_in(
        file: &VfsFile,
        rendered: &preprocess::cooked::RenderedCooked,
        config: &CompilerConfig,
    ) -> FileView {
        Self::parse_rendering_with_the_files_own_language(
            RenderingFile::of(file),
            rendered,
            config.language(),
            Some(config.language_for(&file.path)),
            Some(config.dialect()),
        )
    }

    /// The Salsa-facing form of [`FileView::parse_rendering_in`]: the query supplies its input pieces directly,
    /// instead of fabricating a `VfsFile` just to borrow them back out.
    pub(crate) fn parse_rendering_from_pieces(
        file: RenderingFile<'_>,
        rendered: &preprocess::cooked::RenderedCooked,
        config: &CompilerConfig,
    ) -> FileView {
        let language = config.language_for(file.path);
        Self::parse_rendering_with_the_files_own_language(
            file,
            rendered,
            config.language(),
            Some(language),
            Some(config.dialect()),
        )
    }

    fn parse_rendering_with_the_files_own_language(
        file: RenderingFile<'_>,
        rendered: &preprocess::cooked::RenderedCooked,
        family: ProjectLanguage,
        language: Option<features::LanguageConfig>,
        dialect: Option<Dialect>,
    ) -> FileView {
        let source: Arc<str> = Arc::from(rendered.text.as_str());
        let line_index = Arc::new(LineIndex::parse(&source));
        let mut parser_config = ParserConfig::default().with_language_family(family);
        if let Some(dialect) = dialect {
            // **The compiler's reserved spellings are part of the reading.** The index's parse passes the dialect
            // explicitly; this view — the one a diagnostics pass and a hover read — did not, so a MinGW header read
            // as C23 without GNU's vendor turned `FILE * __restrict__` into a parameter named `__restrict__`.
            parser_config = parser_config.with_dialect(dialect);
        }
        if let Some(language) = language {
            parser_config = parser_config.with_language(language);
        }
        let parser_text = mask_preprocessor_directives(&source);
        let tree = CppParser::parse(&parser_text, parser_config);
        let root = tree.get_red_root();
        // **No macro bodies**, and the answer is the point rather than a simplification: the text being parsed has
        // no invocations in it, so a body reader would be consulted for names that were already replaced.
        let scopes = sema::scopes::build_scopes(&root, &sema::scopes::NoMacroBodies);

        FileView {
            file: file.id,
            path: file.path.to_path_buf(),
            source,
            line_index,
            tree: Arc::new(tree),
            root,
            scopes: Arc::new(scopes),
            open: file.open,
            written: Some(Arc::clone(file.text)),
            written_lines: Some(Arc::clone(file.line_index)),
            reading: Arc::from(rendered.spans.as_slice()),
            syntax: Arc::default(),
        }
    }

    /// The parse diagnostics, as the parser reported them.
    ///
    /// A tolerant parser reports rather than fails, so this is empty for most files and non-empty for a file being
    /// typed at — which is not the same thing as a file that does not compile.
    pub fn errors(&self) -> &[CppParseError] {
        self.tree.get_errors()
    }

    /// **The ranges to select at `offset`, innermost first** — the chain an editor walks when the user expands a
    /// selection.
    ///
    /// # The ladder
    ///
    /// ```text
    /// the token under the cursor   `size` in `w.size`          a word before anything larger, which is what every
    ///                                                          editor selects first and what a node walk would skip:
    ///                                                          a token is not a node
    /// then each node that contains it, from the innermost out   the member access, the expression, the statement,
    ///                                                          the body, the function, the class, …  the file
    /// ```
    ///
    /// # The two things that make it a *chain* rather than a dump of ranges
    ///
    /// * **Strictly growing**: a recovered tree has nodes whose range equals their parent's (a wrapper around the
    ///   same tokens), and expanding the selection to the same range twice is a keystroke that does nothing. Only a
    ///   range that **strictly contains** the one before it is added.
    /// * **Every range contains the cursor**: an ancestor's range always does, by construction — but a range that
    ///   does not is dropped anyway, because the client is being asked to *select* it, and selecting something else
    ///   than what the user is looking at is worse than not expanding.
    ///
    /// A cursor in whitespace starts the chain at the enclosing node rather than with the whitespace token: there is
    /// no word under the cursor to select, and the next useful thing is what surrounds it.
    ///
    /// # Which text this is asked of is the **caller's** decision, and it is the file's
    ///
    /// The chain is answered in the coordinates of the tree it walks, so this method is the wrong door for a client:
    /// a selection is what the **reader** is about to see highlighted, which makes it a fact about the file's own
    /// text — the same family `folding_ranges` belongs to and `Session::documentation` joined — and
    /// [`Session::selection_chain`](crate::Session::selection_chain) is the query that asks it of the right text.
    ///
    /// Asking a *rendering* cannot be repaired by translating the cursor in and the rungs out, and that is measured
    /// rather than argued: a cursor in whitespace maps **forward** to the next token (which is right for a cursor, and
    /// is what [`FileView::reading_offset_of`] documents), so the walk begins at a token that starts *after* the
    /// cursor, and the first rung does not contain the position it was built for. On the fixture that found this, the
    /// cursor at file offset 9 — the space in `namespace ns` — produced a chain whose innermost rung began at 10.
    pub fn selection_chain(&self, offset: ReadingOffset) -> Vec<SourceRange> {
        selection_chain_of(&self.root, offset.get())
    }
}

/// **The walk behind [`FileView::selection_chain`]**, over a tree the caller owns.
///
/// Free rather than a method because two callers need it and they hold different trees: a view walks the tree it
/// parsed, and [`Session::selection_chain`](crate::Session::selection_chain) walks a parse of the file's **own** text
/// — which is a tree no `FileView` in this crate holds, because every view is of a rendering. One walk, two trees.
pub(crate) fn selection_chain_of(root: &CppSyntaxNode, offset: usize) -> Vec<SourceRange> {
    let mut chain: Vec<SourceRange> = Vec::new();
    let add = |range: SourceRange, chain: &mut Vec<SourceRange>| {
        if range.length == 0 {
            return;
        }
        // Inside the cursor, and strictly inside the previous range — see the note on the method.
        if offset < range.start_offset || offset >= range.end_offset() {
            return;
        }
        // Strictly inside the previous range — see the note on the method. A range that merely *equals* the previous
        // one adds nothing: expanding the selection to the same text twice is a keystroke that does nothing.
        let already_covered = chain.last().is_some_and(|previous| {
            range.start_offset >= previous.start_offset
                && range.end_offset() <= previous.end_offset()
        });
        if !already_covered {
            chain.push(range);
        }
    };

    let token = token_at(root, offset);

    let ancestors = match &token {
        Some(token) => {
            if !is_trivia(token.kind().into()) {
                add(source_range(token.text_range()), &mut chain);
            }
            token
                .parent_ancestors()
                .map(|node| source_range(node.text_range()))
                .collect::<Vec<_>>()
        }
        // No token at that offset (past the end of the file): the node walk still answers, and the root is always a
        // range.
        None => root
            .ancestors()
            .map(|node| source_range(node.text_range()))
            .collect(),
    };

    for range in ancestors {
        add(range, &mut chain);
    }

    chain
}

impl FileView {
    /// A byte offset from a **line and column**, both counted from zero.
    ///
    /// The mapping a client's positions need, and the one place LSP's own rule is *not* implemented: the columns
    /// this counts are characters, while the protocol counts UTF-16 code units, and the two differ on a line with
    /// an emoji or any character outside the basic plane. That conversion is the protocol layer's — doing it here
    /// would put a rule about a wire format in the crate that has no wire format.
    ///
    /// A lookup in the index the view already holds: no scan, and no way for the answer to be about a different
    /// text than the one parsed.
    pub fn offset_at(&self, line: usize, column: usize) -> Option<ReadingOffset> {
        self.line_index
            .get_offset(line, column, &self.source)
            .map(|at| ReadingOffset::new(usize::from(at)))
    }

    /// A byte offset back to a **line and column**, both counted from zero — the inverse of
    /// [`FileView::offset_at`], and the direction a diagnostic needs: the parser reports offsets and a client wants
    /// a position.
    ///
    /// A position past the end of the text answers `None` rather than clamping: an offset that is not in the file
    /// is a caller's mistake, and a range built from a clamped one would point at the wrong code.
    pub fn position_at(&self, offset: ReadingOffset) -> Option<(usize, usize)> {
        let offset = offset.get();
        self.line_index.position_of(offset, &self.source)
    }

    /// The text, for a caller that wants a `&str` rather than the shared handle.
    pub fn source(&self) -> &str {
        &self.source
    }

    /// **The text of one token**, by the range the token carries — nothing allocated, nothing copied.
    ///
    /// The accessor a **token walk** wants, and the reason it exists: a pass over a file's tokens is the one loop
    /// in this crate that runs once per token — a large header is 60 000 of them — and the two things such a pass
    /// must not do are `token.text().to_string()` (a `String` per token, for a word nobody asked about) and
    /// `&source[start..end]` (a panic when the range is not in this text). This answers `&str` or `None`, and `None`
    /// is a real answer: a pass that walks a rendering's tree against the file's own text gives ranges past the end.
    ///
    /// **Ask the kind first.** A caller deciding "is this token interesting" should decide it from the token's
    /// kind and fetch the text only for the ones that pass — the semantic token layer did the opposite, and paid a
    /// slice per token to colour the keywords among them (`crates/cpp_ls/src/handlers/semantic_token`).
    pub fn get_token_text(&self, range: SourceRange) -> Option<&str> {
        self.source.get(range.start_offset..range.end_offset())
    }
}

/// The non-space characters just before a token, for matching an occurrence whose spans lost their written range.
fn written_context_before(text: &str, at: usize) -> String {
    let mut context: Vec<char> = text[..at.min(text.len())]
        .chars()
        .rev()
        .filter(|character| !character.is_whitespace())
        .take(8)
        .collect();
    context.reverse();
    context.into_iter().collect()
}

/// The non-space characters just after a token, for the same comparison as [`written_context_before`].
fn written_context_after(text: &str, at: usize) -> String {
    text[at.min(text.len())..]
        .chars()
        .filter(|character| !character.is_whitespace())
        .take(8)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file::paths::MemoryFiles;
    use crate::file::vfs::Vfs;
    use cpp_parser::LexerConfig;
    use cpp_parser::lex;

    /// **The lexical reading, built where a view used to be.** These two tests used `FileView::parse`, which is gone
    /// because a parse of unexpanded text is not a reading of anything. What they were actually about is a position
    /// mapping, and that is [`TokensOf`] — so they moved rather than being deleted, and the property they check is
    /// unchanged: the text a request maps positions in is the text the user is typing, and its line index is the same
    /// generation of that text.
    fn tokens(vfs: &mut Vfs<MemoryFiles>, path: &str) -> (TokensOf, VfsFile) {
        let file = vfs.file(path).expect("the file reads");
        let tokens = TokensOf {
            path: file.path.clone(),
            source: file.text.clone(),
            line_index: file.line_index.clone(),
            open: file.open,
            tokens: Arc::from(lex(&file.text, &LexerConfig::default()).0),
        };
        (tokens, file)
    }

    #[test]
    fn a_view_maps_positions_through_the_index_the_vfs_built() {
        let mut vfs =
            Vfs::new(MemoryFiles::new().with_file("/p/a.cpp", "int a;\nint b;\nint c;\n"));
        let (tokens, file) = tokens(&mut vfs, "/p/a.cpp");

        assert!(
            Arc::ptr_eq(&tokens.line_index, &file.line_index),
            "and it shares that file's index rather than making one"
        );
        assert!(Arc::ptr_eq(&tokens.source, &file.text));

        assert_eq!(tokens.offset_at(2, 4), Some(ReadingOffset::new(18)));
        assert_eq!(tokens.position_at(ReadingOffset::new(18)), Some((2, 4)));
        assert_eq!(tokens.offset_at(9, 0), None);

        // **And the tokens really are the file.** The stream covers the text byte for byte, which is what makes a
        // range built from two tokens a range in this file — the property everything lexical rests on.
        let covered: String = tokens
            .tokens
            .iter()
            .map(|t| &tokens.source[t.range.start_offset..t.range.end_offset()])
            .collect();
        assert_eq!(
            covered,
            tokens.source(),
            "the tokens cover the file byte for byte"
        );
    }

    #[test]
    fn a_view_of_an_edited_buffer_maps_positions_in_the_edited_text() {
        // The property a language server depends on: the text a reading maps positions in is the text the user is
        // typing, and its line index is the *same* generation of that text.
        let mut vfs = Vfs::new(MemoryFiles::new().with_file("/p/a.cpp", "int a;\n"));
        let (before, _) = tokens(&mut vfs, "/p/a.cpp");
        assert_eq!(
            before.offset_at(1, 0),
            Some(ReadingOffset::new(7)),
            "a text that ends in a newline has an empty last line, at its end"
        );
        assert_eq!(before.offset_at(2, 0), None, "and no line after that");

        vfs.insert("/p/a.cpp", "int a;\nint b;\n", true);
        let (after, _) = tokens(&mut vfs, "/p/a.cpp");

        assert!(after.open, "and the reading says the text is a buffer");
        assert_eq!(
            after.offset_at(1, 4),
            Some(ReadingOffset::new(11)),
            "`b` of the new second line"
        );
        assert_eq!(
            before.offset_at(1, 4),
            Some(ReadingOffset::new(7)),
            "the older generation's line 1 was the empty line after the final newline, so column 4 clamps to its \
             start — the end of the text"
        );
    }
}

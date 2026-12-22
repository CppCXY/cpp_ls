//! The **cooked token stream**: what a compiler would hand to its parser.
//!
//! A file's own stream has directives in it, both branches of every `#if`, and macro names where the
//! language wants their expansions. A compiler removes all three before parsing, and so does this — it is
//! the step the architecture calls "the preprocessor produces cooked tokens, the tree is a view of them".
//!
//! # What is dropped, and what is kept
//!
//! * **Directives** are consumed. They are lines, not constructs; nothing downstream parses them a second
//!   time, and a parser that met one would have to have a rule for it.
//! * **A branch that is not compiled is dropped**, with its span reported in [`CookedStream::inactive`].
//!   Which branch that is comes from the same [`Branch::holds`] the rest of the layer uses, evaluated
//!   against the macros that are **in force at that point in the file** — not against the file's final
//!   table, which is a different question.
//! * **A `#define` in a branch that is not compiled does not take effect.** This stream keeps its *own*
//!   [`MacroTable`], fed only by definitions the walk actually reached. That is the difference from
//!   `preprocess()`, which records every definition because a consumer asking "where is this name
//!   defined" wants to see the ones that are not compiled too.
//! * **Macro invocations are replaced by their expansions**, recursively, with the hide set, `#` and `##`
//!   ([`crate::expand()`]). Every token that comes out of a body carries its [`Origin`] chain, so a consumer
//!   can still tell where it was written.
//! * **Trivia is dropped**, because it is not part of what a compiler passes on. The expander keeps
//!   `space_before` for a caller that has to re-spell the stream.
//! * **`#include` is a boundary**: the included file's tokens are not in this stream. Cooking a
//!   *translation unit* means cooking each file and stitching them in include order, which needs the
//!   include graph — that is the next step, and this module deliberately stops at the file.
//!
//! # A condition nobody can decide
//!
//! With no toolchain, most conditions name macros that live in headers nobody has read, so they are
//! `None` — "cannot say". The convention here is C's: **an identifier that is not defined evaluates to
//! `0`**, so an undecided branch is treated as not compiled, and the count is reported in
//! [`CookedStream::assumed_undefined`] rather than being silently believed. With a real configuration (the
//! architecture's ladder, levels 1 and 2) the count is zero, and the stream is the compiler's own.

use crate::condition;
use crate::directive;
use crate::file;
use crate::include;
use crate::macros;
use crate::preprocess;
use crate::token;
use cpp_parser::DefinitionFacts;
use cpp_parser::LexerConfig;
use cpp_parser::MacroBodies;
use cpp_parser::MacroFacts;
use cpp_parser::a_keyword_name;
use cpp_parser::features;
use cpp_parser::lex;
use cpp_parser::lex_first;
use std::path::{Path, PathBuf};

use cpp_parser::{CppTokenData, CppTokenKind, SourceRange};

use crate::{
    Origin,
    condition::{Lookup, MacroValues},
    directive::{Directive, DirectiveKind},
    expand::{Diagnostic, ExpandedToken},
    guard::Branch,
    macros::{MacroBindings, MacroBody, MacroDef, MacroFile, MacroTable},
    token::is_trivia,
};

/// One file, preprocessed: the tokens a compiler would parse, and what was removed on the way.
#[derive(Debug, Clone, Default)]
pub struct CookedStream {
    /// The tokens of the compiled configuration, in order, trivia removed.
    pub tokens: Vec<ExpandedToken>,
    /// Why something was left unexpanded — a macro nobody holds the body of, a budget that ran out.
    pub diagnostics: Vec<Diagnostic>,
    /// **`#error` and `#warning` lines that were live**, as `(kind, message)`, in source order.
    ///
    /// Separate from [`CookedStream::diagnostics`], which answers "why is something unexpanded" — this answers
    /// "what did the file *say*", and the two are not the same question: a message is a thing a reader wrote for a
    /// human, and a stream with no expansion trouble can still carry a hundred of them.
    ///
    /// Collected because a `#error` is a **probe a header can be asked to answer**: putting one at a position and
    /// seeing whether it fires is how a reader finds out which branch a real chain took. That is a question no
    /// amount of reading the code answers when two layers disagree, and it is the question this crate kept having to
    /// approximate by copying a header and hoping the copy behaved the same — see `RenderedUnit` and the
    /// note on `#pragma once`, where a copy demonstrably did not.
    ///
    /// Only **live** ones: a message in a branch nobody compiles is not said by the compilation, and reporting it
    /// would be reporting the answer to a condition that came out the other way.
    pub messages: Vec<(DirectiveKind, String, usize)>,
    /// **How many `__COUNTER__` uses have been answered** — the value the next one reports, minus one.
    ///
    /// A compiler counts them per translation unit, so this lives on the stream rather than in the expander: a cook
    /// that restarted the count per run would hand out the same number twice, and doctest's anonymous registrations
    /// would collide again the way `__LINE__` made them collide.
    pub counters: usize,
    /// The spans of the regions that were **not** compiled, in source order.
    pub inactive: Vec<SourceRange>,
    /// The subset of [`CookedStream::inactive`] whose branch decisions were exact. This is what a client may paint:
    /// one uncertain branch must not suppress the other nine.
    pub inactive_exact: Vec<SourceRange>,
    /// How many conditional branches were decided by **C's rule that an identifier which is not defined
    /// evaluates to `0`**, rather than by a definition this file has.
    ///
    /// Zero means every branch in the file was decided from what the file itself says, which is as exact as a
    /// stream can be. Non-zero means the stream is one *possible* configuration — the one a compiler with no
    /// `-D` flags would pick — and a consumer should say so rather than pretend otherwise. With a toolchain and
    /// an include closure (the architecture's levels 1 and 2) the number falls, because the names these
    /// conditions ask about are the ones the headers define.
    pub assumed_undefined: usize,
    /// Did the expansion budget run out? When it did, `tokens` is a prefix rather than the whole file.
    pub exhausted: bool,
    /// **Which tokens of `tokens` are one `#pragma` line each**, as ranges of indices.
    ///
    /// A directive ends at the end of its **line**, and a rendering that spells the stream with single spaces has no
    /// lines: a `# pragma once` in it is a directive that runs to the end of the program, and the parser reads every
    /// declaration after it as the pragma's arguments. (Measured on `#include <format>`: 2.9 MB of text, zero errors
    /// and zero declarations — the whole program was one `PreprocessorDirective` node.) So the renderers break the
    /// line before the first token of each range and after the last.
    pub pragma_lines: Vec<std::ops::Range<usize>>,
}

impl CookedStream {
    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    /// The cooked tokens as plain tokens, for a consumer that does not need the origins.
    pub fn plain(&self) -> Vec<token::Token> {
        self.tokens.iter().map(|it| it.token.clone()).collect()
    }

    /// The spellings, separated by a single space — what a `-E` comparison wants.
    pub fn spellings(&self) -> String {
        self.tokens
            .iter()
            .map(|it| it.token.text())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Render the stream as **text a parser can read**, with the map back to the file.
    ///
    /// This is what turns a cooked token stream into a real syntax tree without changing the parser: the
    /// grammar reads `&str`, so the stream is spelled out once, and every token's place in that rendering is
    /// recorded next to the place it was *written*. See [`RenderedCooked`] for what the rendering is and is
    /// not — the short version is that its offsets are **not** file offsets, and the map is what says where
    /// anything actually came from.
    pub fn render(&self) -> RenderedCooked {
        let mut text = String::new();
        let mut spans = Vec::with_capacity(self.tokens.len());

        let mut lines = self.pragma_lines.iter().peekable();
        let mut break_next = false;
        // Where the previous token ended **in the file it was written in**, when it was written literally there.
        // See the note on the separator below: two tokens that touched are one spelling, and rendering them apart
        // is how a `>>` becomes something the parser cannot put back together.
        let mut previous_source_end: Option<usize> = None;
        // The previous token's spelling, whatever it came from: the join test below needs it for a pair the cook
        // produced, which has no source offsets to compare.
        let mut previous_cooked: Option<String> = None;
        // **The join buffer**, owned by this rendering: [`joining_would_merge`] asks the question once per adjacent pair
        // of a 1.3-million-token stream, and a `String` per question was most of what the answer cost.
        let mut join = String::new();

        for (index, cooked) in self.tokens.iter().enumerate() {
            while lines.next_if(|line| line.end <= index).is_some() {}
            let starts_a_line = lines.peek().is_some_and(|line| line.start == index);

            // **A space only where the source had one, or where leaving it out would change the spelling.**
            //
            // This was "one space between tokens, always", on the argument that a space "cannot merge two
            // spellings into one token, which is the one way layout *can* change a parse". That argument has a
            // second half which was not written down and which stopped being true: layout can also change a parse
            // by making a pair that *was* adjacent stop being so. The lexer leaves the `>`-family in pieces
            // (`CppLexer::tokenize`), and the grammar puts `>` `>` back together by **byte adjacency** — so
            // spelling `a >> b` as `a > > b` gives the parser two greater-thans it will not join.
            //
            // Measured: the cooked `<vector>` stream went from 0 diagnostics to **77**, the first of them at byte
            // 4127, where the file writes `is_same_v<_Ty1, _Ty2>>` and the rendering wrote `_Ty2 > >`.
            //
            // Tokens the cook **produced** — pasted, stringised, expanded — used to keep their space
            // unconditionally, on the grounds that they have no shared spelling to preserve. That is the wrong
            // test, and it cost more than the `>` case: `_STD` expands to three tokens `::` `std` `::`, the
            // rendering wrote them `:: std ::`, and a **name reader** then had a spelling with spaces in it where
            // the source had one qualified name. Measured on eight standard-library headers: 24 `auto` refusals
            // reading `UnknownType(":: std :: _Get_unwrapped")`, 11 more for `_To_address`, 11 for
            // `_Convert_size` — 50-odd declarations refused over a space.
            //
            // The test is now the question itself rather than a guess about it: **join the two spellings, lex the
            // result, and separate them only if the join produces a different first token.** `::` and `std` do not
            // merge and are left touching; `+` and `+` do and are separated; `>` and `>` do and are separated,
            // which is the case the old rule was written for.
            //
            // # Three kinds of pair, and the third is the one that is easy to miss
            //
            // Source-next-to-source is answered by adjacency, which is what the file's own layout says. Cooked-
            // next-to-cooked has no adjacency to appeal to and is answered by the join test. **Source-next-to-
            // cooked** is the pair that a *macro argument* makes — `CALL(unwrap(a))` renders as the expansion of
            // `CALL` followed by the `unwrap` the caller wrote — and answering it by adjacency alone separates
            // them, which is how `::std:: unwrap` still had a space in it after the first version of this rule.
            let touching = match cooked.origin {
                Origin::Source => match previous_source_end {
                    Some(end) => end == cooked.token.range.start_offset,
                    None => match previous_cooked.as_deref() {
                        Some(previous) => {
                            !joining_would_merge(&mut join, previous, cooked.token.text())
                        }
                        None => false,
                    },
                },
                // Everything the cook produced — an expansion, a `##` paste, a `#` stringisation.
                _ => match previous_cooked.as_deref() {
                    Some(previous) => {
                        !joining_would_merge(&mut join, previous, cooked.token.text())
                    }
                    None => false,
                },
            };

            if !text.is_empty() {
                if break_next || starts_a_line {
                    text.push('\n');
                } else if !touching {
                    text.push(' ');
                }
            }
            break_next = lines.peek().is_some_and(|line| line.end == index + 1);
            previous_source_end = match cooked.origin {
                Origin::Source => Some(cooked.token.range.end_offset()),
                _ => None,
            };
            // **The spelling to compare the next one against**, which is the previous token's text whatever it
            // came from: two source tokens are judged by adjacency, two cooked ones by whether joining them
            // changes the first, and the pair that straddles the two is judged by the cooked rule — its source
            // half has no adjacency to appeal to.
            previous_cooked = Some(cooked.token.text().to_string());

            let start = text.len();
            text.push_str(cooked.token.text());
            spans.push(RenderedSpan {
                cooked: SourceRange::new(start, text.len() - start),
                written: written_at(cooked),
                reported: cooked.diagnostic_range(),
                origin: cooked.origin.clone(),
            });
        }

        RenderedCooked {
            text,
            spans,
            inactive: self.inactive.clone(),
            inactive_exact: self.inactive_exact.clone(),
            assumed_undefined: self.assumed_undefined,
            written_order: std::sync::OnceLock::new(),
        }
    }
}

/// Where a cooked token was written **in this file**, when it was written in it at all.
///
/// * a token the file wrote: its own range;
/// * a token out of a macro body the file itself wrote: the body token's range, which is inside that `#define`
///   — the **spelling** location, and the answer to "where did this come from";
/// * a token out of a macro body that came from **another file** (or from a definition reconstructed out of text
///   alone): `None`. The spelling is not in this file, this map is of one file, and the honest answer is that
///   nobody here can say — the caller that wants it follows the span's `origin`, whose invocations now carry
///   [`crate::macros::MacroFile`];
/// * a token `##` or `#` produced: the **call site**, because its spelling exists nowhere in the file and the
///   origin is the only thing that knows where the operator ran.
///
/// A position that is not in this file is never returned, and that is the fix rather than a nicety: a body token of
/// an inherited macro used to be reported at its offset in the *reconstruction* — 7 inside a 13-byte line — which a
/// consumer slices into the file it has, printing whatever happens to be there.
fn written_at(cooked: &ExpandedToken) -> Option<SourceRange> {
    match &cooked.origin {
        Origin::Pasted { call_site } | Origin::Stringized { call_site } => Some(*call_site),
        Origin::Source => Some(cooked.token.range),
        Origin::Expanded { invocations } => match invocations.first().map(|it| it.written_in) {
            // The outermost invocation is the call the reader can see, and it is in this file; the *spelling* is
            // in the body's file, and it is the body's file that decides whether this map can name it.
            Some(Some(MacroFile::Here)) => Some(cooked.token.range),
            _ => None,
        },
    }
}

/// A cooked stream spelled out as text, and where each token in it came from.
///
/// # What the text is, and what it is not
///
/// It is a **rendering artifact**: the tokens' spellings in order, separated by single spaces. It is what the
/// grammar needs, and nothing else may be read out of it. In particular its offsets are **not** positions in
/// the file — a token out of a macro body stands where its body was written, and the same spelling may appear
/// in a thousand places. [`RenderedCooked::written_at`] and [`RenderedCooked::written_span`] are the only
/// correct way to ask where something came from, and a consumer that treats a tree offset as a file offset is
/// wrong in a way nothing will catch.
///
/// It is also **not lossless**, and cannot be: the directives are gone, one branch of every conditional is
/// gone, and a pasted token's spelling exists nowhere. The file's own bytes are the token stream's business,
/// not this text's.
#[derive(Debug, Clone, Default)]
pub struct RenderedCooked {
    pub text: String,
    /// One entry per token of the stream it was rendered from, in the same order.
    pub spans: Vec<RenderedSpan>,
    /// **The regions of the file this configuration does not compile**, in file coordinates — the answer behind the
    /// editor's grey text.
    ///
    /// Copied from [`CookedStream::inactive`], which the walk fills while it decides branches: one span per dead run of
    /// ordinary tokens. Directive lines and the trivia after them are structure, not code, and are not included. Every
    /// offset is an offset into the **file's own text** — not into `text`, whose offsets mean nothing outside this
    /// value — which is what makes an LSP range a line-index lookup rather than a mapping.
    ///
    /// Empty for a file with no conditionals, and empty for a rendering read back from a record written before this
    /// field existed; the record's version is what tells those apart (`COOKED_VERSION`).
    pub inactive: Vec<SourceRange>,
    /// **The subset of [`RenderedCooked::inactive`] safe to paint.** A branch decided by an assumed-undefined name is
    /// still a dead branch; it is just not a claim about the configuration. Keeping the two lists means one guess does
    /// not hide every other region of the file.
    pub inactive_exact: Vec<SourceRange>,
    /// **How many branches were decided by C's "an undefined identifier is `0`" rule**, rather than by a definition
    /// the walk held — copied from [`CookedStream::assumed_undefined`].
    ///
    /// The one number a consumer that *paints* [`RenderedCooked::inactive`] must respect: a branch nobody defined a
    /// name for is a branch this configuration **guessed** about, and a guess painted grey is the visible wrongness
    /// this feature must not have. Zero means every span was decided from a definition the walk actually held.
    pub assumed_undefined: usize,
    /// **The reverse direction**, `(written start, cooked start)`, sorted by the file offset — built on the first
    /// question that needs it and never invalidated, because a rendering does not change. See
    /// [`RenderedCooked::the_rendering_offset_of`].
    written_order: std::sync::OnceLock<Vec<(u32, u32)>>,
}

impl RenderedCooked {
    /// **What this rendering costs a cache that wants to bound itself**: its text and one span per token.
    ///
    /// The session keeps a few of these and drops the least recently used when the total passes
    /// the session's rendering budget, so the number has to include the spans: a closure of 600 000 tokens is
    /// 600 000 `RenderedSpan`s, which is as much as the text itself.
    pub fn weight(&self) -> usize {
        self.text.len() + self.spans.len() * size_of::<RenderedSpan>()
    }

    /// **A rendering whose parts were read back rather than produced** — the decoder's door.
    ///
    /// The reverse index is derived on the first question and never stored, so a rendering a cache hands back is the
    /// same value the renderer produced; nothing here checks the spans, and nothing needs to: the record they were
    /// read from is keyed by the text and the environment they were rendered under.
    ///
    /// `inactive` comes from the same record: a rendering has no dead text in it, so the spans cannot be derived from
    /// `text` after the fact ("no token" and "a comment" are indistinguishable), which is why the record carries them.
    pub fn from_parts(
        text: String,
        spans: Vec<RenderedSpan>,
        inactive: Vec<SourceRange>,
        inactive_exact: Vec<SourceRange>,
        assumed_undefined: usize,
    ) -> Self {
        RenderedCooked {
            text,
            spans,
            inactive,
            inactive_exact,
            assumed_undefined,
            written_order: std::sync::OnceLock::new(),
        }
    }
}

/// **Would writing these two spellings with nothing between them produce a different first token?**
///
/// The whole of the decision about whether the renderer may leave a space out, asked rather than guessed: the two
/// are joined, the join is lexed, and the answer is whether the first token of the join is still the left one. It is
/// exact for every pair there is — `::` and `std` do not merge and are left touching, `+` and `+` do and are
/// separated, `>` and `>` do and are separated.
///
/// # Why not a table of operator pairs
///
/// Because the table would have to be right about `>>`, `<:`, `.5`, `1e+5`, `u8"`, `R"(` and every other place
/// where two spellings are one token — and each of them is a *parse* difference that shows up as a wrong answer
/// rather than as an error. Asking the lexer costs one call per token of a rendering, which is built once per file
/// and then cached; being wrong costs a name that reads as two.
///
/// An empty side is not a join at all, and a call with nothing to lex would answer about the wrong thing.
/// **Would spelling `left` and `right` together lex as something other than `left` first?**
///
/// The question both renderers ask before they leave a space out, asked **once** for both: the per-file renderer
/// ([`RenderedCooked`]) from the beginning, the program's ([`crate::RenderedUnit`]'s) since it was measured gluing
/// `int __attribute__((__cdecl__)) abs(int)` into `int__attribute__((__cdecl__)) abs(int)` — a single identifier where a
/// type and an attribute were, which is the cascade a mingw program parsed with **1 962 errors** for. A macro's
/// `space_before` says whether the *source* had a space; it cannot say whether the expansion's first spelling may be
/// joined to what precedes it.
pub fn joining_would_merge(join: &mut String, left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    join.clear();
    join.push_str(left);
    join.push_str(right);
    match lex_first(join, &LexerConfig::default()) {
        // **By range, not by text**: a lexer token carries where it is rather than what it says, and "the first token
        // is exactly the left spelling" is the same claim as "the first token ends where the left one does".
        Some((_, first)) => first.end_offset() != left.len(),
        // A join that lexes to nothing is one the lexer refused; separating is the direction that cannot invent a
        // token, so the answer is that it would.
        None => true,
    }
}

/// One token's place in the rendering, the place it was written, and the place to act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedSpan {
    /// Where the spelling is in [`RenderedCooked::text`].
    pub cooked: SourceRange,
    /// Where it was **written in this file**, when it was written in this file at all.
    ///
    /// `None` for a token whose spelling is not here: one that came out of a macro body belonging to another file,
    /// or out of a definition this crate reconstructed from text that carried no position. The span's `origin` is
    /// what says where it really is — its invocations carry [`crate::macros::MacroFile`] — and this map answers for
    /// *this* file only, which is why it stops at `None` rather than handing over an offset from somewhere else.
    pub written: Option<SourceRange>,
    /// Where to **report** this token: always a position in this file.
    ///
    /// The token's own range when the file wrote it, and the outermost call site when a macro produced it — the
    /// text the reader can see, rather than a line inside a `#define` three headers up. A diagnostic wants this
    /// one and a "where did this text come from" question wants [`RenderedSpan::written`]; the two are different
    /// questions and a single field answered both badly (see `written_at`, where the body offset of an inherited
    /// macro used to be handed out as a position in this file).
    pub reported: SourceRange,
    pub origin: Origin,
}

impl RenderedCooked {
    /// The place a token of the rendering was written **in this file**, by its offset in the rendering.
    ///
    /// `None` when the spelling is elsewhere — another file's macro body, or a reconstruction nobody can open.
    /// [`RenderedCooked::reported_at`] is the other question ("where do I point a diagnostic"), and it is the one
    /// a consumer that has a tree offset and an error wants.
    /// **The offset in the rendering a position in the file names** — the reverse of [`RenderedCooked::written_at`],
    /// and the half a *position query* needs.
    ///
    /// The rendering is what a compiler is handed and it is not laid out like the file: a family of macros replaces
    /// `kvec_t(SignItem)` with `struct { size_t size; size_t capacity; SignItem *items; }`, all on the same line, so
    /// the reader's column and the rendering's column part company there. Asked in the rendering's own coordinates,
    /// hovering `signs` in `kvec_t(SignItem) signs = …` landed inside the expansion and answered nothing (neovim's
    /// `src/nvim/decoration.c:1040`).
    ///
    /// A token the file wrote itself answers exactly. A position inside a macro invocation maps to the **first**
    /// token the invocation produced, which is the best answer available: the expansion is not in the file, so a
    /// caller that wanted the invocation itself asks [`RenderedCooked::written_at`] in the other direction.
    pub fn the_rendering_offset_of(&self, written: usize) -> Option<usize> {
        // **A span that actually contains the written offset wins.** The reverse map below is built from spans' start
        // offsets, so a token whose written span was not preserved (a macro argument substituted into a body) leaves
        // the position between two starts and the map answers with the **previous** token. That is how neovim's
        // `ids.items` inside `DICT_OBJ(...)` mapped to the `ids` of the `for` loop ten lines above it. Ask the spans
        // directly first; the containing span's own length is what says where in it the position is.
        if let Some(span) = self.spans.iter().find(|span| {
            span.written
                .is_some_and(|written_range| written_range.contain(written))
        }) && let Some(written_range) = span.written
        {
            return Some(span.cooked.start_offset + (written - written_range.start_offset));
        }
        let order = self.written_order.get_or_init(|| {
            let mut order: Vec<(u32, u32)> = self
                .spans
                .iter()
                .filter_map(|span| {
                    let written = span.written?;
                    Some((written.start_offset as u32, span.cooked.start_offset as u32))
                })
                .collect();
            order.sort_unstable();
            order.dedup_by_key(|(written, _)| *written);
            order
        });
        let at = order.partition_point(|(start, _)| (*start as usize) <= written);
        if at == 0 {
            return None;
        }
        // **The last span that starts at or before it** — the token the position is in, or whose expansion began
        // there. Its extent is what says the position is inside it rather than in a gap between two tokens.
        let (start, cooked) = order[at - 1];
        let inside = self
            .spans
            .iter()
            .find(|span| span.cooked.start_offset == cooked as usize)
            .and_then(|span| span.written)
            .is_some_and(|span| {
                let end = span.end_offset();
                (start as usize) <= written && written < end.max(start as usize + 1)
            });
        if inside {
            Some(cooked as usize + (written - start as usize))
        } else {
            // A gap: the nearest token before it is the one the reader is next to.
            Some(cooked as usize)
        }
    }

    pub fn written_at(&self, cooked_offset: usize) -> Option<SourceRange> {
        self.span_at(cooked_offset)?.written
    }

    /// The place a token of the rendering should be **reported**, by its offset in the rendering.
    ///
    /// Always a position in this file: the call site for a token a macro produced, the token's own range
    /// otherwise. `None` only when the offset is past the last span.
    pub fn reported_at(&self, cooked_offset: usize) -> Option<SourceRange> {
        Some(self.span_at(cooked_offset)?.reported)
    }

    /// The span covering an offset of the rendering — the separator between two tokens belongs to the token after
    /// it, which is what makes an offset that landed on whitespace still answer.
    fn span_at(&self, cooked_offset: usize) -> Option<&RenderedSpan> {
        let index = self
            .spans
            .partition_point(|span| span.cooked.end_offset() <= cooked_offset);
        self.spans.get(index)
    }

    /// The file span a **node** of the rendered tree came from: from the first token it covers to the last.
    ///
    /// `None` when the node covers no token (an empty node is a real thing in a tolerant tree) or when none of
    /// its tokens has a known place — which is now a real state rather than a corner: a node built out of tokens
    /// that came from another file's macro bodies has no place **in this file**, and the caller that needs one
    /// asks the tokens' origins.
    pub fn written_span(&self, cooked: SourceRange) -> Option<SourceRange> {
        self.span_covering(cooked, |span| span.written)
    }

    /// **Where to report a node** of the rendered tree: the places its tokens should be acted on, from the first
    /// to the last — always a span **in this file**.
    ///
    /// The counterpart of [`RenderedCooked::written_span`], and the one a consumer that keeps facts wants: a
    /// declaration whose text was pasted in from a header is *reported* at the invocation the reader can see,
    /// while `written_span` has nothing to say about it at all (the spelling is in another file). When the file
    /// wrote the tokens itself the two answers are the same span.
    pub fn reported_span(&self, cooked: SourceRange) -> Option<SourceRange> {
        self.span_covering(cooked, |span| Some(span.reported))
    }

    /// The span from the first to the last token of `cooked`, each token contributing `place(span)`.
    ///
    /// Shared by the two questions above because they differ only in which place they read out of a span — the
    /// *shape* of the answer (the extent of the node, `None` when no token has one) is the same question.
    /// **The part of this rendering that a file's preamble produced**, cut at a position in the file.
    ///
    /// A body-only edit can reuse this prefix: its text, spans, and inactive regions are still exactly what the
    /// unchanged directives produced. `None` when the position is not in the rendering at all.
    pub fn prefix_through(&self, written_end: usize) -> Option<RenderedCooked> {
        let cooked_end = self.the_rendering_offset_of(written_end)?;
        let keep = self
            .spans
            .partition_point(|span| span.cooked.end_offset() <= cooked_end);
        let spans = self.spans[..keep].to_vec();
        let cut = spans
            .last()
            .map(|span| span.cooked.end_offset())
            .unwrap_or(0);
        Some(RenderedCooked {
            text: self.text[..cut.min(self.text.len())].to_string(),
            spans,
            inactive: self
                .inactive
                .iter()
                .copied()
                .filter(|range| range.end_offset() <= written_end)
                .collect(),
            inactive_exact: self
                .inactive_exact
                .iter()
                .copied()
                .filter(|range| range.end_offset() <= written_end)
                .collect(),
            // A branch decided in the prefix is still decided by the same directives; the suffix's count is added by
            // [`RenderedCooked::join`] when its own render is available.
            assumed_undefined: self.assumed_undefined,
            written_order: std::sync::OnceLock::new(),
        })
    }

    /// **A full rendering from a reusable prefix and a freshly rendered suffix.**
    ///
    /// The suffix's `cooked` offsets start at zero in its own render; the join shifts them behind the prefix. The
    /// `written` and `reported` offsets are **not** shifted — they are the file's, and the suffix was rendered from
    /// tokens whose ranges still name the file's own text.
    pub fn join(prefix: &RenderedCooked, suffix: RenderedCooked) -> RenderedCooked {
        // **A separator, always.** The prefix was cut at a token boundary in the old rendering and the suffix starts
        // at the next token in the new one; gluing `)` to `{` or `int` to `x` changes the token stream. A newline is
        // the one separator that cannot merge two C++ tokens, and a rendering has no string literal continuation.
        let separator = 1;
        let shift = prefix.text.len() + separator;
        let mut text = prefix.text.clone();
        text.push('\n');
        text.push_str(&suffix.text);
        let mut spans = prefix.spans.clone();
        spans.extend(suffix.spans.into_iter().map(|mut span| {
            span.cooked = SourceRange::new(span.cooked.start_offset + shift, span.cooked.length);
            span
        }));
        let mut inactive = prefix.inactive.clone();
        inactive.extend(suffix.inactive);
        let mut inactive_exact = prefix.inactive_exact.clone();
        inactive_exact.extend(suffix.inactive_exact);
        RenderedCooked {
            text,
            spans,
            inactive,
            inactive_exact,
            assumed_undefined: prefix.assumed_undefined + suffix.assumed_undefined,
            written_order: std::sync::OnceLock::new(),
        }
    }
    fn span_covering(
        &self,
        cooked: SourceRange,
        place: impl Fn(&RenderedSpan) -> Option<SourceRange>,
    ) -> Option<SourceRange> {
        let first = self
            .spans
            .partition_point(|span| span.cooked.end_offset() <= cooked.start_offset);
        let last = self
            .spans
            .partition_point(|span| span.cooked.start_offset < cooked.end_offset());

        let chosen = self.spans[first..last]
            .iter()
            .filter_map(&place)
            .collect::<Vec<_>>();
        let start = chosen.iter().map(|range| range.start_offset).min()?;
        let end = chosen.iter().map(|range| range.end_offset()).max()?;
        Some(SourceRange::new(start, end.saturating_sub(start)))
    }
}

/// A conditional region the walk is inside.
///
/// `live` is whether the tokens in it are compiled, which is a question about the whole stack: a region
/// inside a region that is not compiled is not compiled either, whatever its own condition says.
struct Region {
    /// Was the code *around* this `#if` compiled?
    outer_is_live: bool,
    /// A branch of this region has already been taken.
    taken: bool,
    /// Are the tokens of the current branch compiled?
    live: bool,
    /// Is the current branch's liveness an exact answer? It includes the certainty of every region around it.
    certain: bool,
    /// When a branch has been taken, was that decision exact? This is what says whether the `#else`/`#elif` branches
    /// after it are dead for a reason a client may paint.
    taken_certain: bool,
    /// Has a condition already evaluated to false without an exact answer? If so, a later branch could still have been
    /// the one the compiler takes, and its liveness is not exact either.
    uncertain_false: bool,
}

/// Cook one file, with nothing defined before it — the architecture's **level 0**.
///
/// See the module documentation for what is dropped, what is kept, and what an undecidable condition means.
/// A name that comes from a header, from a builtin or from a `-D` is left alone here (and reported in
/// `diagnostics` when it is invoked); [`cook_with`] is the same walk with a configuration behind it.
pub fn cook(source: &str, tokens: &[CppTokenData]) -> CookedStream {
    cook_with(source, tokens, &MacroTable::new())
}

/// A body that only the **in-force** channel carries: its name, its parameter list, its text.
///
/// Kept as a tuple rather than a struct because it never leaves this function: the environment hands it over a
/// [`cpp_parser::BodyFacts`], this is what survives the filter, and the loop below destructures it in place.
type InForceDefinition<'a> = (&'a str, Option<std::sync::Arc<str>>, std::sync::Arc<str>);
/// A definition written the way a directive writes it: `NAME(params) body`.
///
/// The parameter list is what makes a function-like definition expandable — substitution is by parameter, and a
/// body without one would leave the parameter names standing where arguments belong. `None` is an object-like
/// macro (or a caller that stores no parameters), and the text is then just the name and the body.
pub fn definition_text(name: &str, parameters: Option<&str>, body: &str) -> String {
    let head = match parameters {
        Some(list) => format!("{name}{list}"),
        None => name.to_string(),
    };
    if body.is_empty() {
        head
    } else {
        format!("{head} {body}")
    }
}

/// What a file's **includes** contribute, as the table [`cook_with`] starts from.
#[derive(Debug, Clone, Default)]
pub struct Configuration {
    pub table: MacroTable,
    /// Definitions the evidence carries as **function-like without their parameter names**.
    ///
    /// A function-like macro is substituted *by parameter*, so a body without a parameter list cannot be
    /// expanded: the names in it would be left as themselves instead of being replaced by the arguments. Those
    /// definitions are therefore not in the table, and this counts them — it is the size of the gap between the
    /// evidence the index keeps and what expansion needs.
    ///
    /// **The gap is now only the missing list, not the arity.** A function-like definition *with* its list is
    /// expanded like any other, because the list is what substitution needs and
    /// [`cpp_parser::MacroFacts::parameters_of`] supplies it; the count that used to be "every function-like
    /// definition in the closure" was measured at ... see the module's own census.
    pub function_like_without_parameters: usize,
    /// Bodies that arrive through the **in-force channel only** — no definition, so nothing that says whether the
    /// macro takes parameters.
    ///
    /// They are **not** used, and the measurement is why. A body is not a definition: `#define _STL_MSG(...)` and
    /// `#define _STD_BEGIN` look the same to a channel that carries only text, and pasting the first one verbatim
    /// puts its `#` and its parameter names into the stream — `( "warning " # NUMBER ": " MESSAGE )` is what the
    /// cooker produced, and the parser then reported `expected ; after expression` in three headers (`concepts`,
    /// `compare`, `bit`) that had been clean. Pasting a body that may need arguments is exactly the guess this
    /// module refuses to make, so those bodies are counted and left alone: the channel was built for *reading* a
    /// body (`_STD_BEGIN` tells a rule that a namespace is being opened), and telling a rule what a body says is a
    /// weaker claim than being able to substitute into it.
    pub in_force_without_a_parameter_list: usize,
    /// Definitions with no body stored at all — nothing to expand.
    pub without_a_body: usize,
    /// Definitions whose replacement list did not read as a macro definition.
    pub unreadable: usize,
}

/// A `#define`, parsed **once per run** rather than once per file that sees it.
///
/// # The measurement this exists for
///
/// A cooked census of the 255-file SDK corpus spent **12.2 s** of its 40 s in
/// [`configuration_from_environment_with`] and another **3.9 s** copying what came out of it into the table the
/// expansion starts from — for 42 939 distinct macro events handed to 255 files, which is 2.5 million `format!`
/// calls, 2.5 million `lex` calls and 2.5 million `parse_define` calls, each producing the *same* definition as
/// the file before it. The definition does not depend on the file: only the **offset the binding is in force
/// from** does, and that lives on the table's binding rather than in the definition.
///
/// So a run holds one of these, and the second file to see a definition pays a hash lookup and a refcount bump.
#[derive(Default)]
pub struct ParsedDefinitions {
    /// Keyed by what identifies a definition: its name, its parameter list and its body. `Arc<str>` hashes by
    /// its contents, so the key is the text — the same thing [`definition_text`] would have built, without
    /// building it to find out whether it is already known.
    /// **Shared by every cook in the run, not behind the session's session-wide lock.** A lookup takes a read
    /// lock; only a definition not seen before parses (outside the lock) and inserts. The old arrangement held one
    /// session mutex across the entire configuration build, so two files whose configurations were cold could not
    /// build in parallel.
    parsed: std::sync::RwLock<
        std::collections::HashMap<DefinitionKey, Option<std::sync::Arc<MacroDef>>>,
    >,
}

/// What identifies a definition: exactly what [`definition_text`] writes, in the three pieces it writes it from.
type DefinitionKey = (Box<str>, Option<std::sync::Arc<str>>, std::sync::Arc<str>);

impl ParsedDefinitions {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many distinct definitions have been parsed — the number that used to be the number of *files* times
    /// the number of definitions, and is now the corpus's own vocabulary.
    pub fn len(&self) -> usize {
        self.parsed
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.parsed
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty()
    }

    /// The definition `name`/`parameters`/`body` spells, parsed on the first ask and remembered afterwards.
    ///
    /// `None` is "this text is not a definition this reader can put back together" — a fact about the text, so it
    /// is remembered too: a body that does not read once does not read on the two hundredth file either.
    ///
    /// `pub(crate)` because a *unit's* definitions are read through it in one pass
    /// ([`crate::TranslationUnit::definitions`]): the same cache, one caller that knows the whole timeline
    /// instead of one caller per file.
    pub(crate) fn definition(
        &self,
        name: &str,
        parameters: Option<&std::sync::Arc<str>>,
        body: &std::sync::Arc<str>,
    ) -> Option<std::sync::Arc<MacroDef>> {
        let key: DefinitionKey = (
            Box::from(name),
            parameters.cloned(),
            std::sync::Arc::clone(body),
        );

        if let Ok(parsed) = self.parsed.read()
            && let Some(known) = parsed.get(&key)
        {
            return known.clone();
        }

        let definition =
            parse_a_definition(&definition_text(name, parameters.map(|list| &**list), body))
                .map(std::sync::Arc::new);

        self.parsed
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(key)
            .or_insert(definition)
            .clone()
    }

    /// **Define one fact in a table** — the step a caller that *composes* an environment needs between "this
    /// `#define` is in force" and "the next condition is evaluated against it".
    ///
    /// The analysis composes a header's environment out of summaries when no translation unit covers the file
    /// (`SummaryStore::the_indexed_environment`), and a condition in that walk is a question about the table built
    /// so far: `#if JSON_USE_EXCEPTION` is decided by a `#define` in another file, and `JSON_TRY`/`JSON_CATCH` are
    /// only defined inside the branch that `#if` selects. The walk has the replacement list as **text** and not as
    /// tokens, which is what this takes; the parse is the same one [`configuration_from_environment_and`] does, so
    /// the table the conditions read and the table the renderer reads cannot disagree about what a definition says.
    ///
    /// `None` for `parameters` is an object-like macro; `body` may be empty (`#define GUARD`), and an empty body is
    /// a definition all the same — a condition that asks `defined(GUARD)` must hear yes. `false` when the text is
    /// not a definition this reader can put back together, which is the caller's to count.
    pub fn define_in(
        &self,
        table: &mut MacroTable,
        name: &str,
        parameters: Option<&str>,
        body: &str,
        at: usize,
    ) -> bool {
        let parameters: Option<std::sync::Arc<str>> = parameters.map(std::sync::Arc::from);
        let body: std::sync::Arc<str> = std::sync::Arc::from(body);
        match self.definition(name, parameters.as_ref(), &body) {
            Some(definition) => {
                table.define_shared_at(definition, at);
                true
            }
            None => false,
        }
    }
}

/// `#define NAME(params) body` → the definition it spells: the same reader the directive layer uses, so a
/// definition means the same thing wherever it came from.
///
/// **The ranges are the reconstruction's, and the answer says so** ([`MacroFile`]): this text was written out by
/// [`definition_text`] from a name, a parameter list and a body that arrived as *text*, so an offset in it is an
/// offset in no file. `parse_define` answers [`MacroFile::Here`] because the tokens a *file* wrote are positions
/// in that file; a caller that reconstructs has to say so itself, and this is the one caller that reconstructs.
fn parse_a_definition(text: &str) -> Option<MacroDef> {
    let (tokens, _) = lex(text, &LexerConfig::default());
    let range = SourceRange::new(0, text.len());
    let tokens: Vec<token::Token> = tokens
        .iter()
        .map(|token| {
            token::Token::new(
                token.kind,
                &text[token.range.start_offset..token.range.end_offset()],
                token.range,
            )
        })
        .collect();

    let mut definition = macros::parse_define(&tokens, range)?;
    definition.written_in = None;
    Some(definition)
}

/// Build the table a level-2 cook starts from, out of what the includes contribute.
///
/// The environment's offsets are positions in **this** file ("from the end of the `#include` that brought it
/// in"), which is exactly what [`MacroTable`] looks a definition up by, so they are carried over unchanged: a
/// converted definition comes into force here at the point it came into force, not where it was written. Its
/// `range` says the same thing and is not a position in the header it came from — nothing reads it as one.
///
/// **Bodies that only the in-force channel has are used only when the caller classified them as object-like**
/// — see [`Configuration::in_force_without_a_parameter_list`] for the measurement that decided it, and
/// [`cpp_parser::InForceBody`] for why the flag is an `Option`.
pub fn configuration_from_environment(environment: &dyn MacroFacts) -> Configuration {
    configuration_from_environment_with(environment, true)
}

/// [`configuration_from_environment`], with a decision the measurement left open.
///
/// `use_in_force_bodies` is whether the **in-force channel** may supply definitions for macros that take no
/// parameters. The channel exists because a `#define` inside a conditional region is a body and not a
/// definition, and it is where MSVC's `_ACRTIMP` arrives from `corecrt.h` — so turning it on is what makes the
/// `_ACRTIMP`-headed declarations of `ucrt` expand.
///
/// **It is on by default**, and that is a measurement rather than a preference. The switch was written off when it
/// cost clean files; what changed is the measurement, not the switch:
///
/// ```text
///                                        default (off)      in force (on)
/// 255 files: clean / messages / kinds    244 / 95 / 3       245 / 67 / 4
/// 109 files: clean / messages / kinds    101 / 72 / 2       103 / 50 / 3
/// ```
///
/// Both numbers moved at once, for two separate reasons. The **grammar** fixes removed the gaps that expansion
/// used to expose, and the **context** fix removed a lie from the census: the probe used to give every header the
/// macro state of the alphabetically first file that included it, and the six headers that looked *broken* by this
/// switch (`cstdint`, `utility`, `tuple`, `new`, `type_traits`) read cleanly, with no messages at all, when each
/// was run on its own. With the context taken from the chain the seed translation unit actually walks, the switch
/// wins on both primary numbers, so it is the default and [`configuration_from_environment_with`] is how a caller
/// asks for the conservative reading instead.
pub fn configuration_from_environment_with(
    environment: &dyn MacroFacts,
    use_in_force_bodies: bool,
) -> Configuration {
    // A cache of one file's definitions: what a caller that has no run to share gets, and the honest default for
    // an API whose other entry point takes the cache a run keeps. See `ParsedDefinitions`.
    configuration_from_environment_and(environment, use_in_force_bodies, &ParsedDefinitions::new())
}

/// [`configuration_from_environment_with`], with the **run's** definition cache.
///
/// The difference is the whole 12.2 s measured on the 255-file corpus: without a shared cache, every file re-reads
/// every definition it has in force — 2.5 million lex-and-parse calls for 42 939 distinct definitions — and then
/// copies the result into its own table. A caller that cooks more than one file (a census, an editor's session,
/// an index build) passes the same cache each time.
pub fn configuration_from_environment_and(
    environment: &dyn MacroFacts,
    use_in_force_bodies: bool,
    parsed: &ParsedDefinitions,
) -> Configuration {
    the_configuration(environment, None, use_in_force_bodies, parsed)
}

/// **What a compiler's macro table holds at one moment of a file** — the environment as of `at`, with every binding
/// usable from the caller's first byte.
///
/// The difference from [`configuration_from_environment_and`] is the `at` and where the bindings land, and the two are
/// one question: a file's cook starts from a table keyed by **positions in that file**, which is right for a rendering
/// of it — and wrong for a caller whose source is a *synthetic* line. `Session::the_expansion_of_a_macro` builds
/// exactly that: the file's own `#define`s, then the invocation, and asks what the invocation becomes.
///
/// Measured on Lua 5.5.0's `lcode.c:1933`, `cast_byte(~PF_VAHID)`: the card said "a macro whose value is `1`" and
/// "**Expands to** `PF_VAHID`" — the name itself. `PF_VAHID` is defined in `lobject.h`, whose binding in the
/// environment is at the offset of the `#include` that reached it, while the synthetic source looks the name up at
/// offset 0: a binding at `at > 0` is not in force yet there, so the name stayed a name.
///
/// So the timeline is **read at the moment of the use**: a binding not yet reached is dropped, and what is in force is
/// placed at offset 0. `#undef`s are the same question the other way round — one written after the use must not take
/// the name away before it.
pub fn configuration_from_environment_as_of(
    environment: &dyn MacroFacts,
    at: usize,
    use_in_force_bodies: bool,
    parsed: &ParsedDefinitions,
) -> Configuration {
    the_configuration(environment, Some(at), use_in_force_bodies, parsed)
}

/// [`configuration_from_environment_and`] and [`configuration_from_environment_as_of`], once.
///
/// `as_of` is `None` for "every binding, at the offset it is in force from" — the reading a file's own cook wants —
/// and `Some(at)` for "the bindings in force at `at`, all of them at offset 0", the reading a synthetic source wants.
fn the_configuration(
    environment: &dyn MacroFacts,
    as_of: Option<usize>,
    use_in_force_bodies: bool,
    parsed: &ParsedDefinitions,
) -> Configuration {
    // A body in force is used **only when the caller said the macro is object-like** — and only when this
    // function was asked for it. One whose parameters are unknown cannot be substituted into (`None` is not
    // "object-like"), and one the caller says takes parameters must not be pasted. Everything left is counted:
    // see `in_force_without_a_parameter_list` and the function's own note for the measurement.
    // **Usable** means: object-like, or function-like *with* its parameter list — a body that takes arguments can
    // be expanded only when the arguments have names to be substituted into, and a body nobody classified cannot
    // be expanded at all. What is left is counted, not guessed at.
    let usable =
        |function_like: Option<bool>, parameters: Option<&std::sync::Arc<str>>| match function_like
        {
            Some(false) => true,
            Some(true) => parameters.is_some(),
            None => false,
        };
    // **Both channels in one pass each**: the visitor hands over the facts, and what it hands over is what the
    // two answers below are counted from — the bodies this run may use, and the ones it may not.
    let mut in_force: Vec<InForceDefinition<'_>> = Vec::new();
    let mut bodies_in_force = 0usize;
    environment.for_each_body_in_force(&mut |facts| {
        bodies_in_force += 1;
        if use_in_force_bodies && usable(facts.function_like, facts.parameters) {
            // Cloned `Arc`s rather than fresh copies of the text — see the note on the other channel below.
            in_force.push((
                facts.name,
                facts.parameters.cloned(),
                std::sync::Arc::clone(facts.body),
            ));
        }
    });

    let mut out = Configuration {
        in_force_without_a_parameter_list: bodies_in_force - in_force.len(),
        ..Configuration::default()
    };

    // `(name, at, parameters, body, usable)`. The **text** is not built here: it is what the cache below keys on,
    // and building it for every entry of every file was one of the two costs this function's own measurement
    // named (2.5 million `format!` calls for 42 939 distinct definitions).
    //
    // **A function-like definition whose parameter list the evidence does not have is not usable**, and that is
    // the whole of the rule that used to be "every function-like definition is skipped": without the list
    // [`definition_text`] would write `#define NAME body`, the table would read the macro as **object-like**, and a
    // body that needs arguments would be pasted verbatim — the failure
    // `Configuration::in_force_without_a_parameter_list` records (`( "warning " # NUMBER ": " MESSAGE )`).
    //
    // With the list, substitution is exactly what a function-like macro means, and the skip is now a gap rather
    // than a policy: it was written when no channel carried parameters at all. Measured on the 255-file SDK
    // corpus, which is why it changed — the SAL annotations of `sal.h`/`specstrings.h` are function-like macros
    // that expand to nothing (`_Struct_size_bytes_(size)` on `ncrypt.h:267`), and reading them as names left
    // `typedef _Struct_size_bytes_ ( … ) struct …` in the stream.
    // **Definitions and undefs go into the table in one order, by the offset each is in force from.** The table
    // answers "the last binding inserted whose offset has been reached", so insertion order *is* the semantics
    // between two bindings of one name: inserting every definition first and every `#undef` after would make an
    // early `#undef` win over a later `#define`, and a name an include took away could never come back.
    enum BindingAt<'s> {
        Defined(DefinitionFacts<'s>),
        Undefined(&'s str),
    }
    let mut in_order: Vec<(usize, BindingAt<'_>)> = Vec::new();
    environment.for_each_definition(&mut |facts| {
        // **A binding the asked-for moment has not reached is not in force there** — see
        // [`configuration_from_environment_as_of`]. An `#undef` after it is dropped the same way, which is the half
        // that would otherwise take a name away from text written before the `#undef`.
        if as_of.is_none_or(|at| facts.at <= at) {
            in_order.push((facts.at, BindingAt::Defined(facts)));
        }
    });
    environment.for_each_undefinition(&mut |name, at| {
        if as_of.is_none_or(|moment| at <= moment) {
            in_order.push((at, BindingAt::Undefined(name)));
        }
    });
    // Stable, so two bindings at the same offset keep the order their channel gave them — definitions of different
    // names at one offset do not interact.
    in_order.sort_by_key(|(at, _)| *at);

    for (at, binding) in in_order {
        let facts = match binding {
            BindingAt::Undefined(name) => {
                out.table.undefine(name, as_of.map_or(at, |_| 0));
                continue;
            }
            BindingAt::Defined(facts) => facts,
        };
        let usable = !facts.function_like || facts.parameters.is_some();
        if !usable {
            // No parameter names in the evidence — see the field's note.
            out.function_like_without_parameters += 1;
            continue;
        }

        // A definition the evidence carries **without a body** is counted rather than parsed: there is nothing to
        // expand, and the count is what says how much of the corpus is in that state.
        let Some(body) = facts.body_text else {
            out.without_a_body += 1;
            continue;
        };

        match parsed.definition(facts.name, facts.parameters, body) {
            // The **binding's** offset, not the definition's: see `MacroTable::define_shared_at`. A caller asking for
            // one moment in the file gets every binding at offset 0 — see [`configuration_from_environment_as_of`].
            Some(definition) => out
                .table
                .define_shared_at(definition, as_of.map_or(facts.at, |_| 0)),
            None => out.unreadable += 1,
        }
    }

    // The **in-force** bodies take effect from offset 0: they are not positional evidence but a body a condition
    // settled, and the file sees them from its first line. See `Configuration::in_force_without_a_parameter_list`.
    for (name, parameters, body) in in_force {
        match parsed.definition(name, parameters.as_ref(), &body) {
            Some(definition) => out.table.define_shared_at(definition, 0),
            None => out.unreadable += 1,
        }
    }

    out
}
/// **A file's place in a walked unit** — the two positional questions a cook's starting table asks.
///
/// # Why this is a trait rather than the analysis's `MacroView`
///
/// Because the renderer is below the walk. A rendering is a function of one file's text and the macros in force where
/// it sits; *where it sits* is the walk's business, and the walk's timeline belongs to the layer above this one. The
/// seam is two questions — "which definition is in force from the start" and "which binding does this file see, and
/// from where" — and both are answers the walk already computes. Keeping them behind a trait is what lets the
/// preprocessor be compiled and tested without a project, and it is the direction the analysis is being rebuilt
/// around: this crate renders, the analysis decides *which* renderings are worth keeping.
pub trait MacroEnvironment {
    /// The definition in force from offset 0 because a condition settled it — layer 1 of [`FileMacros`].
    fn visible_body_in_force(&self, name: &str) -> Option<u32>;

    /// The unit's last binding for `name` in this file, and the offset it is in force from — layer 2.
    fn visible_binding(&self, name: &str) -> Option<(usize, u32)>;

    /// **The binding in force at `offset`**, not merely the file's last one.
    ///
    /// A header that `#define`s a name and `#undef`s it at the end has two bindings; a cook of a use between them must
    /// see the first. The last-binding query answers the second (and then `definition_at` rejects it because its
    /// offset is later), which is how `nlohmann/json.hpp`'s `JSON_TRY` lost its body: it is defined by an included
    /// `macro_scope.hpp` and removed by the included `macro_unscope.hpp` at the end, and every use between was
    /// answered by the removal.
    fn visible_binding_at(&self, name: &str, offset: usize) -> Option<(usize, u32)>;
}

/// **A unit's definitions, read once and answered by slot** — what [`FileMacros`] asks for a binding's body.
///
/// Lazy on purpose, and the laziness is the walk's: a unit holds one slot per `#define` event, and only the slots a
/// rendering actually meets are ever lexed. The analysis's `UnitDefinitions` implements this by falling back to its
/// own `of(index)`; see `summary.rs`. An index this type does not recognise answers `None`, which is the same answer
/// as a body that did not read — the definition is simply not in the table.
pub trait UnitDefinitionsView {
    fn definition_of(&self, index: u32) -> Option<&std::sync::Arc<MacroDef>>;
}

/// **What one file of a walked unit starts with**, as the cooker asks it: the unit's definitions *as that file
/// sees them*, with the compilation's own builtins underneath.
///
/// # The three layers, newest first
///
/// A cook's starting state is not one table, and the order is what makes it equal to the table it replaced. It
/// used to be built by inserting, in this order, into one flat table: the builtins (`-dM`), then the
/// environment's definitions, then the environment's **in-force bodies**; the table's lookup is
/// "the last inserted binding in force at this offset", so the later layers shadow the earlier ones. This type
/// answers in exactly that order:
///
/// 1. the **in-force channel** — a body a condition settled, in force from offset 0, and the newest layer, so it
///    wins outright when it is usable (see `Configuration::in_force_without_a_parameter_list`);
/// 2. the **definition channel** — the unit's own `#define`s, in force from the offset the fact came into force
///    at *in this file*, which is what [`MacroEnvironment::visible_binding`] resolves;
/// 3. the **seed** — what the compiler predefines, the oldest layer, so a header that redefines a builtin is in
///    force over it.
///
/// # Why it is a view and not a table
///
/// Every file used to get its own: ~10 000 bindings copied per file, the same definitions differing only in the
/// offset each was in force from (255 files, 1.7 s of environment plus 4.1 s of table build in the census). None
/// of that is per file: the **definitions** are the unit's ([`UnitDefinitionsView`], parsed once) and the
/// **offsets** are a property of the file, computed by the view when a query names one.
pub struct FileMacros<'unit> {
    view: &'unit dyn MacroEnvironment,
    definitions: &'unit dyn UnitDefinitionsView,
    /// What the compiler predefines and the configuration decides — the oldest layer.
    seed: Option<&'unit MacroTable>,
    /// May the in-force channel be used? A decision the measurement left open, and the caller's to make: see
    /// [`configuration_from_environment_with`].
    use_in_force_bodies: bool,
}

impl<'unit> FileMacros<'unit> {
    /// What `view`'s file starts with, over the unit's definitions and the compilation's seed.
    pub fn new(
        view: &'unit dyn MacroEnvironment,
        definitions: &'unit dyn UnitDefinitionsView,
        seed: Option<&'unit MacroTable>,
        use_in_force_bodies: bool,
    ) -> Self {
        FileMacros {
            view,
            definitions,
            seed,
            use_in_force_bodies,
        }
    }

    /// The definition that is in force from offset 0 because a condition settled it — layer 1.
    ///
    /// `None` for a name the in-force channel does not carry **or cannot use**: an unusable body is not in the
    /// table at all (it is counted instead), so it must not shadow the definitions underneath it.
    fn in_force(&self, name: &str) -> Option<&'unit std::sync::Arc<MacroDef>> {
        if !self.use_in_force_bodies {
            return None;
        }
        self.definitions
            .definition_of(self.view.visible_body_in_force(name)?)
    }

    /// The unit's own definition of `name`, with the offset it is in force from **in this file** — layer 2.
    ///
    /// A fact whose last visible entry is not a usable definition (an `#undef`, a body nobody carried) answers
    /// `None` rather than searching further back: the last entry is what a name *is* there, and that is what the
    /// name's collapse meant before this type existed. `None` is therefore "the unit says nothing usable", which
    /// leaves the seed underneath.
    fn positional(
        &self,
        name: &str,
        offset: usize,
    ) -> Option<(usize, &'unit std::sync::Arc<MacroDef>)> {
        let (at, index) = self.view.visible_binding_at(name, offset)?;
        if at > offset {
            return None;
        }
        Some((at, self.definitions.definition_of(index)?))
    }
}

impl MacroBindings for FileMacros<'_> {
    /// **What the table actually holds for a name**, behind an environment variable.
    ///
    /// Written because two facts can both be true and still not explain an output: a probe can prove a macro is
    /// *defined* — `#ifdef` in a copy of the file, which `cl.exe` and this reader agree on — while the stream shows
    /// its name unexpanded. `#ifdef` answers "is there a definition", not "what is it", and the **shape** is what
    /// decides whether `NAME (args)` is a call at all. The shape is not visible from outside.
    ///
    /// `CPPLS_TRACE_MACRO=NAME` prints one line per lookup of that name, with everything the expander will see.
    fn definition_at(&self, name: &str, offset: usize) -> Option<&MacroDef> {
        let found = self.definition_at_traced(name, offset);

        // **The trace is asked for through `crate::probes`, which reads its variable once.** `definition_at` is the
        // expander's own name resolution and runs for every macro name it meets — tens of millions of times in an
        // two other sites of the same shape. See that module for why every probe moved there.

        found
    }

    fn definition(&self, name: &str) -> Option<&MacroDef> {
        self.definition_at(name, usize::MAX)
    }
}

impl FileMacros<'_> {
    /// The lookup [`crate::macros::MacroBindings::definition_at`] wraps, split out so the trace around it can see the
    /// answer without interfering with the early returns that produce it.
    fn definition_at_traced(&self, name: &str, offset: usize) -> Option<&MacroDef> {
        if let Some(definition) = self.in_force(name) {
            // In force from offset 0, so every offset sees it — see the type's note on the layer order.
            return Some(definition);
        }
        if let Some((_, definition)) = self.positional(name, offset) {
            return Some(definition);
        }
        self.seed?.definition_at(name, offset)
    }
}

/// **[`FileMacros`] as the shape reader's one question** — "what does this name stand for at this offset".
///
/// # Why this impl exists
///
/// `cpp_parser::shape_of_a_body_at` takes a `MacroBodies`, and `FileMacros` is the reader that answers out of a
/// **unit's timeline**: a view into one walk, over definitions read where they were written. That is the reader the
/// second pass wants — `SummaryStore::re_read_what_a_body_changes` builds a closure environment per file today,
/// in both of its loops, for **79% of a cold index** — and this impl is the one seam between the two.
///
/// # The spelling
///
/// A definition read in place keeps its **tokens** — they are the thing that has a position in the file — so the
/// text the shape reader gets is built here: the body's significant tokens, in order, one space apart. That is the
/// same answer as the file's own text for this question, for two reasons: the shape reader lexes what it is given
/// and asks about **kinds** (`namespace`, `::`, `{`, `}`) rather than about spelling, and the one place whitespace
/// is load-bearing in a body — `#define F(x) +x` versus `+ x`, which differ when the argument is empty — is not a
/// shape any reading uses.
impl MacroBodies for FileMacros<'_> {
    fn body_at(&self, name: &str, at: usize) -> Option<std::borrow::Cow<'_, str>> {
        let definition = MacroBindings::definition_at(self, name, at)?;

        let mut spelling = String::new();
        for token in definition.body.significant() {
            if !spelling.is_empty() {
                spelling.push(' ');
            }
            spelling.push_str(&token.text);
        }

        Some(std::borrow::Cow::Owned(spelling))
    }
}

/// **The cook's running state**: the file's own directives over what it started with.
///
/// A file's `#define`s are the *newest* layer, which is why the walk over them is a layer of its own rather than
/// a copy: `cook_with` used to `clone()` the whole starting table (~10 000 bindings per file) to get a table it
/// could add to, and every one of those bindings was already shared and immutable.
struct Live<'base> {
    own: MacroTable,
    base: &'base dyn MacroBindings,
    /// **What `#pragma push_macro` has saved** — `(name, the definition that was in force)`, innermost last.
    ///
    /// A stack on the table rather than in it, because a push is not a binding: nothing about what a name *means* at
    /// an offset changes, and the only thing being recorded is what to come back to. `None` means the name was not
    /// defined when it was pushed, which `pop` restores by undefining it — the distinction between "was empty" and
    /// "was not there" is one `#ifdef` away from mattering.
    pushed: Vec<(String, Option<std::sync::Arc<MacroDef>>)>,
    /// **What `__has_include` is answered from**, when the caller supplied a search. `None` makes the operator
    /// `Unknown`, which is the honest answer for a cook that has no search paths — see [`HeaderSearch`].
    search: Option<&'base dyn HeaderSearch>,
    /// The directory of the file being cooked: what the **quoted** form of `__has_include` searches first.
    directory: &'base Path,
    /// **What `__has_builtin` and its siblings are answered from**, when the caller has a compiler to ask. `None`
    /// leaves them [`crate::Value::Unknown`], which is the honest answer for a cook with no compiler behind it.
    features: Option<&'base dyn include::feature::FeatureProbe>,
}

impl MacroBindings for Live<'_> {
    fn definition_at(&self, name: &str, offset: usize) -> Option<&MacroDef> {
        // **An `#undef` in this file ends the search** — see `Over`'s note on the same rule. The header that defined a
        // name must not answer it after the file took it away; curl's `lib/multi.c` `#undef`s the public
        // `curl_multi_socket` macro and then defines the function of that name.
        if self.own.undefined_at(name, offset) {
            return None;
        }
        self.own
            .definition_at(name, offset)
            .or_else(|| self.base.definition_at(name, offset))
    }

    fn definition(&self, name: &str) -> Option<&MacroDef> {
        if self.own.undefined(name) {
            return None;
        }
        self.own
            .definition(name)
            .or_else(|| self.base.definition(name))
    }

    /// **The operator answer, where every condition can reach it.**
    ///
    /// Every cook evaluates a `#if` through a [`crate::preprocess::PositionalMacros`], which holds a
    /// `&dyn MacroBindings` and calls *this* method. An answer implemented only on
    /// [`crate::condition::MacroValues`] would sit one layer below the only caller — which is what happened to the
    /// probe at first: `__has_builtin(__builtin_expect)` still took the else branch while the probe had the right
    /// answer. Both traits forward to [`Live::answer_a_builtin_operator`].
    fn builtin_operator(&self, name: &str, operand: &str) -> Option<condition::Value> {
        self.answer_a_builtin_operator(name, operand)
    }
}

impl Live<'_> {
    /// **A builtin operator's answer** — `__has_include` first, then the compiler's own `__has_*` family.
    fn answer_a_builtin_operator(&self, name: &str, operand: &str) -> Option<condition::Value> {
        use crate::condition::Value;

        // `__has_cpp_attribute` is answered by the table's own [`crate::macros::MacroBindings::attribute_support`],
        // which `PositionalMacros` reaches through the trait — so there is nothing to do here. It was answered here
        // once, from a free function, and that is exactly the mistake this file's `PositionalMacros` note describes:
        // an implementation one layer below the only caller that ever asks.
        //
        // `__has_include_next` asks about the search *after* the directory this file was found in. That needs to know
        // where the file was found, which this layer is not told — and answering it as if it were `__has_include`
        // would be a different question with a different answer.
        if name != "__has_include" {
            // **The compiler's own `__has_*` operators** — `__has_builtin`, `__has_feature`, `__has_extension`,
            // `__has_attribute`, `__has_declspec_attribute`. The probe asks the project's compiler; without one the
            // answer stays `Unknown` rather than a guessed `0`.
            return self
                .features
                .and_then(|features| features.answer(name, operand))
                .map(Value::Known);
        }

        let search = self.search?;
        let (header, quoted) = split_a_header_operand(operand)?;

        Some(if search.has(header, quoted, self.directory) {
            Value::Known(1)
        } else {
            Value::Known(0)
        })
    }
}

impl MacroValues for Live<'_> {
    fn lookup(&self, name: &str) -> Lookup<'_> {
        // The same answer the expansion path gives for this position: a name this walk has defined shadows what the
        // file started with. `Live` is only ever used by the condition evaluator through a
        // [`PositionalMacros`] wrapper, so this arm exists to keep the two spellings of the same question in step.
        match self.definition(name) {
            Some(definition) => Lookup::Defined(definition),
            None => Lookup::Undefined,
        }
    }

    /// **`__has_include` and its relatives, answered from the filesystem.**
    ///
    /// Only the two include forms are answerable here, and each needs a different amount of the world:
    ///
    /// ```text
    /// __has_include(<vector>)    needs the search paths
    /// __has_include("local.h")   needs the search paths *and* the directory of this file
    /// __has_include(HEADER)      needs neither: it needs an expansion, which is a different layer's job
    /// ```
    ///
    /// Everything else — `__has_cpp_attribute`, `__has_builtin`, `__has_feature` — is a question about the
    /// **compiler**, not about this project, and this layer has no table of what a compiler supports. `None` is the
    /// truthful answer and it becomes [`crate::Value::Unknown`]; inventing a `false` would send every
    /// `#if __has_cpp_attribute(nodiscard)` down the branch the compiler does not take.
    fn builtin_operator(&self, name: &str, operand: &str) -> Option<condition::Value> {
        self.answer_a_builtin_operator(name, operand)
    }
}

/// **Two layers of starting state, newest first** — a materialised environment over the compiler's builtins.
///
/// The one-walk path does not need this: [`FileMacros`] carries its own three layers, because the unit knows what
/// is newest. The **closure** path does: what a file starts with there is a `Configuration` built for that file,
/// and underneath it the builtins are the same table for every file in the run. Copying one into the other is what
/// `MacroTable::extend_from` used to do per file — and it is a copy of bindings that are already shared.
/// **A keyword is not a macro name, so a C++ unit never pastes one.**
///
/// `#define int …` is ill-formed, and MSVC's own `xkeycheck.h` writes exactly that inside `#if defined(int)` to turn a
/// keyword macroized by the user into warning C4005 — a header included by `<format>`, `<string>` and the rest of the STL
/// through `yvals_core.h`. A rendering that expands it is not the program: `int value = 1;` cooked to
/// `EMIT WARNING C4005 value = 1;`, three syntax errors appeared on lines the reader never wrote, and `cpp_ls` resumed
/// the analysis of that garbage until its worker stack overflowed, so the editor could not open the file at all.
///
/// This is the second line of defence: whatever put a keyword into the table — a conditional nobody settled, a header's
/// dead branch, a table seeded from the whole index — a C++ unit does not expand it. The first line is the same rule
/// where the definition is *decided*; this one is where it is *used*, and it needs no answer about the condition.
///
/// **C is the exception, and the reason the wrapper is per-language**: `<stdbool.h>` defines `bool` as `_Bool`, and
/// expanding it is exactly what a C compiler does. See [`KeywordsAreNotMacros::for_language`].
///
/// `final` and `override` are not keyword tokens (they are identifiers with a special meaning), so a macro of one of
/// those names still expands — which is right: headers rely on it.
pub struct KeywordsAreNotMacros<'a> {
    inner: &'a dyn MacroBindings,
    /// Does this unit forbid the expansion — `false` for a C translation unit. See [`for_language`].
    ///
    /// [`for_language`]: KeywordsAreNotMacros::for_language
    bans: bool,
}

impl<'a> KeywordsAreNotMacros<'a> {
    /// The wrapper for a C++ unit: every keyword name answers "not a macro".
    pub fn new(inner: &'a dyn MacroBindings) -> Self {
        Self { inner, bans: true }
    }

    /// The wrapper a cook picks for its file's language: **C is exempt** (`<stdbool.h>`), everything else is not.
    pub fn for_language(inner: &'a dyn MacroBindings, family: Option<features::Family>) -> Self {
        Self {
            inner,
            bans: family != Some(features::Family::C),
        }
    }
}

impl MacroBindings for KeywordsAreNotMacros<'_> {
    fn definition_at(&self, name: &str, offset: usize) -> Option<&MacroDef> {
        if self.bans && a_keyword_name(name) {
            return None;
        }
        self.inner.definition_at(name, offset)
    }

    fn definition(&self, name: &str) -> Option<&MacroDef> {
        if self.bans && a_keyword_name(name) {
            return None;
        }
        self.inner.definition(name)
    }

    fn builtin_operator(&self, name: &str, operand: &str) -> Option<condition::Value> {
        self.inner.builtin_operator(name, operand)
    }

    fn undefined_at(&self, name: &str, offset: usize) -> bool {
        self.inner.undefined_at(name, offset)
    }

    fn undefined(&self, name: &str) -> bool {
        self.inner.undefined(name)
    }
}

pub struct Over<'a> {
    newest: &'a dyn MacroBindings,
    oldest: &'a dyn MacroBindings,
}

impl<'a> Over<'a> {
    /// `newest` wins wherever it has a binding in force; `oldest` answers everything else.
    pub fn new(newest: &'a dyn MacroBindings, oldest: &'a dyn MacroBindings) -> Self {
        Over { newest, oldest }
    }
}

impl MacroBindings for Over<'_> {
    fn definition_at(&self, name: &str, offset: usize) -> Option<&MacroDef> {
        // **An `#undef` in the newer layer ends the search.** `None` from `newest` means two different things —
        // "never mentioned here" and "taken away here" — and only the first may fall through to the older layer.
        // Measured on curl's `lib/multi.c`, which `#undef`s the public `curl_multi_socket` macro before defining the
        // function of that name: the header answered instead, the definition's own name expanded as a call
        // (`curl_multi_socket_action(x, y, 0, z)`), and the `0` it left in the parameter list was a `syntax-error`
        // at `multi.c:3516`.
        if self.newest.undefined_at(name, offset) {
            return None;
        }
        self.newest
            .definition_at(name, offset)
            .or_else(|| self.oldest.definition_at(name, offset))
    }

    fn definition(&self, name: &str) -> Option<&MacroDef> {
        if self.newest.undefined(name) {
            return None;
        }
        self.newest
            .definition(name)
            .or_else(|| self.oldest.definition(name))
    }
}

/// **Is this attribute supported here?** — `__has_cpp_attribute`'s answer, `1` or `0`.
///
/// `None` means "not in the table", which the evaluator turns into `Unknown` rather than `0`, so a name this table
/// has never heard of costs a reading instead of sending the file down a branch the compiler does not take.
///
/// # What was wrong with the first two versions
///
/// **Version one** answered the `msvc::` family from a constant table after a probe printed `1`, and was reverted
/// when an earlier probe printed `0` — see the note that used to be here. The probe was right both times; the
/// conclusion drawn from it was not, because the two probes were not asking the same question.
///
/// **Version two** asked the macro table whether the bare name was a macro "at this offset", on a reading of
/// `yvals_core.h`'s `#pragma push_macro`/`#undef` pairs as a switch for these attributes. Checked afterwards: **no
/// header anywhere defines those names**, so the answer was always `0` — and the cost was exact.
/// `_HAS_MSVC_ATTRIBUTE(x)` is `__has_cpp_attribute(msvc::x)`, every one of them answered `0`,
/// `_NO_SPECIALIZATIONS_MSG` was never defined, and `[[msvc::no_specializations(...)]]` was missing from every
/// declaration in `xtr1common` — the first difference on `#include <vector>`.
///
/// # The rule, which the third version follows
///
/// MSVC's preprocessor reports these as **supported**, and the answer does not move with a macro. What does move is
/// the *spelling* the operand arrives as, and that is what this accepts both of:
///
/// ```text
/// __has_cpp_attribute(msvc::no_specializations)     the name, written out
/// _HAS_MSVC_ATTRIBUTE(no_specializations)           → __has_cpp_attribute(msvc::x) with x substituted *before* it
///                                                     is expanded, so the header's `#pragma push_macro` and
///                                                     `#undef no_specializations` cannot take the name away
/// ```
///
/// The second is why a `#undef` of the bare name reaches this as **`msvc::`** — the parameter substitutes
/// unexpanded, and by the time anything expands, the name is gone. But an operand that has been *fully* expanded by
/// the cooker (`msvc::`) names the same attribute, so both spellings are answered the same way. Treating them
/// differently is what made `attr4.cpp` produce 3 tokens against the compiler's 13.
pub fn attribute_support(spelling: &str) -> Option<i128> {
    attribute_support_in(spelling, false)
}

/// [`attribute_support`], told whether the compiler being read is MSVC's own.
///
/// # Why the compiler has to be known
///
/// `cl.exe` was **asked** (`#if __has_cpp_attribute(x) == N`, one probe per spelling, MSVC 14.51 under
/// `/std:c++latest`), and its answers are neither "supported" for everything a standard names nor a bare `1`:
///
/// ```text
/// nodiscard 201907   likely 201803   assume 202207   msvc::no_unique_address 201803   msvc::lifetimebound 202302
/// no_unique_address  0   (the *plain* spelling; MSVC wants `[[msvc::no_unique_address]]`)
/// indeterminate      0   gnu::always_inline 0   clang::lifetimebound 0   any name it has never heard of: 0
/// ```
///
/// `yvals_core.h` turns the difference into `#error`: with `_HAS_CXX23` it requires one of the two
/// `no_unique_address` spellings, and a table that answers neither (`None`, i.e. Unknown) lands in the `#error`
/// branch and the stream stops being the program the compiler reads. So for MSVC an unlisted name is `0`, because
/// that is what the compiler says — "unknown to us" is only the right answer for a compiler this table has not been
/// measured against.
pub fn attribute_support_in(spelling: &str, msvc: bool) -> Option<i128> {
    // The operand is taken verbatim by the condition parser, so it may arrive with the spacing its author wrote.
    let name: String = spelling.split_whitespace().collect();

    if msvc {
        return Some(msvc_attribute_value(&name));
    }

    let bare = name.strip_prefix("msvc::").unwrap_or(&name);

    match bare {
        // **MSVC's own attributes, which its preprocessor reports as supported.**
        "no_specializations" | "lifetimebound" | "intrinsic" | "known_semantics" | "noop_dtor" => {
            Some(1)
        }
        // MSVC spells this one `[[msvc::maybe_unused]]`, so the **plain** spelling is not supported.
        "maybe_unused" => Some(0),
        // A clang attribute is not an MSVC one.
        "clang::no_specializations" => Some(0),
        _ => None,
    }
}

/// What `cl.exe` answers for `__has_cpp_attribute(name)`; every value below was printed by the compiler.
fn msvc_attribute_value(name: &str) -> i128 {
    match name {
        "carries_dependency" | "noreturn" => 200809,
        "deprecated" => 201309,
        "fallthrough" | "maybe_unused" => 201603,
        "likely" | "unlikely" => 201803,
        "nodiscard" => 201907,
        "assume" => 202207,
        "msvc::no_unique_address"
        | "msvc::forceinline"
        | "msvc::forceinline_calls"
        | "msvc::noinline" => 201803,
        "msvc::noop_dtor" | "msvc::maybe_unused" | "msvc::no_tls_guard" => 201603,
        "msvc::lifetimebound" => 202302,
        "msvc::intrinsic" => 202210,
        "msvc::known_semantics" | "msvc::flatten" | "msvc::constexpr" => 202002,
        "msvc::no_specializations" => 202412,
        "gsl::suppress" => 1,
        _ => 0,
    }
}
/// **What `__has_include` asks** — is this header findable from here?
///
/// A trait because the answer is a **filesystem search**, and the layer that evaluates a condition is not the layer
/// that owns the search paths. A caller with no search (a single buffer, a test) supplies `None` and the operator
/// answers [`crate::Value::Unknown`] — which is the honest answer and the one that keeps a branch from being read the
/// wrong way. See [`crate::condition::MacroValues::builtin_operator`].
///
/// # Why it is not the include resolver
///
/// [`crate::IncludeResolver`] **resolves**: it mints a file id, decides `FoundIn`, and hands back a path the index
/// will file facts under. `__has_include` asks a smaller question — "would a `#include` here find anything" — and a
/// resolver that answered it would put a resolved edge in the graph for a header that is *never included*. The
/// measured shape is `#if __has_include(<span>)`, which is how C++20's `<span>` was conditionally used long before
/// every toolchain shipped it: one line, in a million headers, asking about a file nobody then includes.
pub trait HeaderSearch {
    /// Is `name` findable from `directory`?
    ///
    /// `quoted` is the form that was written: `#include "x.h"` searches the including file's own directory first,
    /// `#include <x.h>` does not. The distinction is not cosmetic — a project with its own `vector` beside the file
    /// and the standard library further along the search path answers differently for the two forms, and a
    /// `__has_include` that ignored it would disagree with the `#include` on the next line.
    fn has(&self, name: &str, quoted: bool, directory: &Path) -> bool;
}

/// Split a `__has_include` operand into the name it asks about and which form it was written in.
///
/// `Some((name, quoted))` for the two forms the standard defines, `None` for anything else — a macro operand
/// (`__has_include(HEADER)` after expansion, which nothing here can answer), an empty one (`__has_include()`), or a
/// file being typed. The caller turns `None` into [`crate::Value::Unknown`].
///
/// The operand arrives with its brackets attached, because that is what makes it a name: **the brackets are not
/// punctuation to strip, they are how the search is told which form was written.** `<vector>` is the angle form;
/// `"local.h"` is the quoted one. So this reads the delimiters rather than removing them, and a name that has
/// neither is refused rather than guessed at.
pub fn split_a_header_operand(operand: &str) -> Option<(&str, bool)> {
    if let Some(inner) = operand
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
    {
        return (!inner.is_empty()).then_some((inner, false));
    }

    if let Some(inner) = operand
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
    {
        return (!inner.is_empty()).then_some((inner, true));
    }

    None
}

/// **Answer `__has_include` from a file provider and a search path** — the implementation a real cook uses.
///
/// The search is the one [`crate::IncludeResolver`] would do, minus everything that makes a resolution a *fact*:
/// no id is minted, no edge is recorded, and the answer is a boolean. That is the whole difference, and it is why
/// this is a separate small type rather than a mode of the resolver.
pub struct Search<'a, F: file::paths::FileProvider> {
    files: &'a F,
    config: &'a include::config::CompilerConfig,
}

impl<'a, F: file::paths::FileProvider> Search<'a, F> {
    pub fn new(files: &'a F, config: &'a include::config::CompilerConfig) -> Self {
        Search { files, config }
    }
}

impl<F: file::paths::FileProvider> HeaderSearch for Search<'_, F> {
    fn has(&self, name: &str, quoted: bool, directory: &Path) -> bool {
        use crate::file::paths::join_normalized;

        // A name with a directory in it is not a search-path lookup in the usual sense, but the same rules apply —
        // and an absolute one skips the search entirely, exactly as an `#include` does.
        let wanted = Path::new(name);
        let case_insensitive = cfg!(windows);

        if wanted.is_absolute() {
            return self.files.exists(wanted);
        }

        // The quoted form looks beside the file first. This is the one place the two forms differ.
        if quoted
            && self
                .files
                .exists(&join_normalized(directory, wanted, case_insensitive))
        {
            return true;
        }

        // Then the search path, in the configuration's order — the first hit wins, and a miss everywhere is a `false`
        // that means "searched and not found".
        self.config.include_paths.iter().any(|path| {
            self.files
                .exists(&join_normalized(&path.directory, wanted, case_insensitive))
        })
    }
}

/// Cook one file with the macros a **configuration** starts it with.
///
/// `initial` is what the compilation defines before the file is read: the compiler's own builtins (`-dM`),
/// the project's `-D`s, and — at the architecture's level 2 — the macros the include closure has in force at
/// the file's first line. It is a [`MacroTable`] rather than a list of values because expansion needs bodies
/// and not only definedness: `#if __cplusplus >= 201703L` asks for a value, and `__cplusplus` in the file's
/// own text is replaced by one.
///
/// This is what makes the difference between a stream that follows C's rule for names nobody defines — see
/// [`CookedStream::assumed_undefined`] — and the stream a compiler would actually parse.
///
/// `__has_include` answers [`crate::Value::Unknown`] here: no search was supplied. A caller that has one calls
/// [`cook_with_search`], which is the same walk with the question answerable.
pub fn cook_with(
    source: &str,
    tokens: &[CppTokenData],
    initial: &dyn MacroBindings,
) -> CookedStream {
    cook_with_search(source, tokens, initial, None, Path::new(""))
}

/// **The same cook, told which file the text is** — so `__FILE__` answers the name a compiler would have written.
///
/// `cook_with` cannot: a text with no file behind it (a fixture, a condition) has no name to report, and `""` is the
/// honest answer there. The hover card's expansion is a synthetic source built from one real file, so it knows the
/// file even though the text it expands is not the file.
pub fn cook_with_file(
    source: &str,
    tokens: &[CppTokenData],
    initial: &dyn MacroBindings,
    file: Option<&Path>,
) -> CookedStream {
    cook_with_file_and_features(source, tokens, initial, file, None)
}

/// [`cook_with_file`] with the probe that answers `__has_builtin` and its siblings.
pub fn cook_with_file_and_features(
    source: &str,
    tokens: &[CppTokenData],
    initial: &dyn MacroBindings,
    file: Option<&Path>,
    features: Option<&dyn include::feature::FeatureProbe>,
) -> CookedStream {
    let mut state = CookingState::default();
    cook_with_search_and_state_and_features(
        source,
        tokens,
        initial,
        &mut state,
        None,
        Path::new(""),
        file,
        features,
    )
}

/// [`cook_with`] with a header search, so `__has_include` can be answered instead of guessed.
///
/// `directory` is where the file being cooked sits, which is what the **quoted** form searches first. Both are
/// needed together: a search without a directory cannot answer `#include "x.h"`, and the honest answer there is
/// `Unknown` rather than a search that silently skipped a directory.
/// **What one program's cook carries from one file to the next** — a preprocessor has **one** table, mutated in order
/// by the `#define`s the text passes. This is that table.
///
/// The alternative this replaces was a *view* per file, rebuilt from an offset-indexed timeline
/// (`TranslationUnit::environment_at`). A view reconstructs "what was defined here" from the walk's records and answers
/// wrongly exactly where the answer matters: `<xstddef>` defines `_MEMBER_CALL_CV_REF_NOEXCEPT`, the walk executes that
/// `#define`, and `<xtr1common>`'s cook — asking the view — was told `not defined`. Carrying the table is also cheaper:
/// one hash lookup per name instead of an interval query against the timeline.
#[derive(Default)]
pub struct CookingState {
    /// The macros the cook has executed so far, in the order the text wrote them.
    pub macros: MacroTable,
    /// **The `__COUNTER__` count** — a compiler counts per translation unit, so the program's cook carries it from one
    /// file to the next. On the state rather than on the stream because a stream is one *segment* of one file: a count
    /// that restarted per segment would hand doctest's anonymous names the same number twice, and the names are what
    /// make them distinct.
    pub counters: usize,
}

pub fn cook_with_search(
    source: &str,
    tokens: &[CppTokenData],
    initial: &dyn MacroBindings,
    search: Option<&dyn HeaderSearch>,
    directory: &Path,
) -> CookedStream {
    let mut state = CookingState::default();
    cook_with_search_and_state(source, tokens, initial, &mut state, search, directory, None)
}

/// [`cook_with_search`] with the table a **program**'s cook carries across files — see [`CookingState`].
///
/// The names the text defines are appended to `state`, so the next file of the same program sees them; a name the text
/// does not define is answered by `initial`, exactly as before. That layering is what makes this a change of *state*
/// rather than of *policy*: a cook handed a fresh state — every per-file caller — behaves as it did.
///
/// `file` is the name `__FILE__` reports — the file the text is, for a caller that knows it (a unit's frame, a session's
/// file). It is `None` for a synthetic text, where the empty literal is the honest answer.
pub fn cook_with_search_and_state(
    source: &str,
    tokens: &[CppTokenData],
    initial: &dyn MacroBindings,
    state: &mut CookingState,
    search: Option<&dyn HeaderSearch>,
    directory: &Path,
    file: Option<&Path>,
) -> CookedStream {
    cook_with_search_and_state_and_features(
        source, tokens, initial, state, search, directory, file, None,
    )
}

/// The same walk as [`cook_with_search_and_state`], with a **compiler's answers** for `__has_builtin` and its
/// siblings — see [`crate::FeatureProbe`].
pub fn cook_with_search_and_state_and_features(
    source: &str,
    tokens: &[CppTokenData],
    initial: &dyn MacroBindings,
    state: &mut CookingState,
    search: Option<&dyn HeaderSearch>,
    directory: &Path,
    file: Option<&Path>,
    features: Option<&dyn include::feature::FeatureProbe>,
) -> CookedStream {
    let directives = directive::scan_directives(source, tokens);

    // The macros this walk has actually reached, on top of what the configuration supplied. A `#define` in
    // the file shadows a builtin of the same name, which is exactly what the table's positional lookup does
    // when the file's definition is written later than offset 0 — and it is a **layer** rather than a copy of
    // what the file started with: every binding underneath is already shared, so there is nothing to copy.
    //
    // **The table is the caller's**, when the caller is a program's cook: `state.macros` is what the previous
    // files of the same program defined, and this file's `#define`s are appended to it as they are met.
    let mut live = Live {
        own: std::mem::take(&mut state.macros),
        base: initial,
        pushed: Vec::new(),
        search,
        directory,
        features,
    };
    let mut regions: Vec<Region> = Vec::new();

    let mut out = CookedStream {
        // **The program's `__COUNTER__` count**, continued from the state this cook was handed and written back at the
        // end — see [`CookingState::counters`].
        counters: state.counters,
        ..CookedStream::default()
    };
    let mut run_from = 0usize;
    let mut directive_index = 0usize;

    // **The `#line` state** — the name `__FILE__` reports and the difference between the physical line and the
    // number `__LINE__` reports. A directive cannot sit inside a run, so both are constant across one, and each
    // run is expanded with the values in force at it.
    let mut presumed_file: Option<PathBuf> = file.map(Path::to_path_buf);
    let mut line_base: isize = 0;

    // **Where each line starts**, for the one thing that needs a directive's line number: a `#if`/`#elif` that asks
    // `__LINE__` or `__FILE__`. Built on first use, because most files never ask and the scan is over the whole
    // source; `None` until then.
    let mut line_starts: Option<Vec<usize>> = None;

    for token_index in 0..=tokens.len() {
        let is_a_directive = directives
            .get(directive_index)
            .is_some_and(|spanned| spanned.range.start_offset == token_start(tokens, token_index));
        if !is_a_directive {
            continue;
        }
        let spanned = &directives[directive_index];
        let was_live = is_live(&regions);
        let was_certain = is_certain(&regions);

        // Everything before the directive is one run of ordinary tokens. No `#define` can take effect
        // inside a run, so the table is constant across it, and the lookup offset is the run's start.
        if run_from < token_index {
            if was_live {
                expand_run(
                    source,
                    tokens,
                    run_from,
                    token_index,
                    &live,
                    presumed_file.as_deref(),
                    line_base,
                    &mut out,
                );
            } else {
                let span = span_of(tokens, run_from, token_index);
                mark_inactive(&mut out, span, was_certain);
            }
        }

        let kind = spanned.directive.kind();

        // **A directive inside a branch nobody compiles is not part of the program either.**
        //
        // Only the *runs* between directives were marked inactive, so a dead branch made of directives alone — the
        // commonest shape there is:
        //
        // ```c
        // #ifdef HAVE_ACL
        // #include <sys/acl.h>
        // #endif
        // ```
        //
        // — recorded **no span at all**: the `#include` is consumed as a directive (and not expanded, because the
        // region is dead), and the run at the `#endif` is empty. A finding placed on that line (`include-not-found`,
        // or a `unused` name in a dead declaration) was therefore drawn on text no compiler reads.
        //
        // The three region directives are excluded: `#if`, `#else` and `#endif` are the *edges* of an inactive
        // region rather than part of it, and painting them grey would grey the reader's own preprocessor control.
        if !was_live
            && !matches!(
                kind,
                DirectiveKind::If
                    | DirectiveKind::Ifdef
                    | DirectiveKind::Ifndef
                    | DirectiveKind::Elif
                    | DirectiveKind::Else
                    | DirectiveKind::Endif
            )
        {
            mark_inactive(&mut out, spanned.range, was_certain);
        }
        match kind {
            DirectiveKind::If | DirectiveKind::Ifdef | DirectiveKind::Ifndef => {
                let holds = decide_a_condition(
                    &spanned.directive,
                    spanned.range,
                    &live,
                    tokens,
                    token_index,
                    &mut line_starts,
                    source,
                    line_base,
                    presumed_file.as_deref(),
                );
                let assumed = holds.is_none()
                    || rests_on_an_undefined_name(&spanned.directive, &live, token_index, tokens);
                let decision_certain = !assumed;
                let taken = holds == Some(true);
                regions.push(Region {
                    outer_is_live: was_live,
                    taken,
                    live: was_live && taken,
                    certain: if was_live {
                        was_certain && decision_certain
                    } else {
                        was_certain
                    },
                    taken_certain: if !was_live {
                        was_certain
                    } else {
                        was_certain && taken && decision_certain
                    },
                    uncertain_false: was_live && !taken && !decision_certain,
                });
                if assumed {
                    out.assumed_undefined += 1;
                }
            }
            DirectiveKind::Elif => {
                let holds = decide_a_condition(
                    &spanned.directive,
                    spanned.range,
                    &live,
                    tokens,
                    token_index,
                    &mut line_starts,
                    source,
                    line_base,
                    presumed_file.as_deref(),
                );
                let assumed = holds.is_none()
                    || rests_on_an_undefined_name(&spanned.directive, &live, token_index, tokens);
                let decision_certain = !assumed;
                if let Some(region) = regions.last_mut() {
                    let branch_certain = if !region.outer_is_live {
                        region.certain
                    } else if region.taken {
                        region.taken_certain
                    } else {
                        !region.uncertain_false && decision_certain
                    };
                    region.live = region.outer_is_live && !region.taken && holds == Some(true);
                    region.certain = branch_certain;
                    if holds == Some(true) {
                        if !region.taken {
                            region.taken = true;
                            region.taken_certain = branch_certain;
                        }
                    } else if region.outer_is_live && !region.taken && !decision_certain {
                        region.uncertain_false = true;
                    }
                }
                if assumed {
                    out.assumed_undefined += 1;
                }
            }
            DirectiveKind::Else => {
                if let Some(region) = regions.last_mut() {
                    let branch_certain = if !region.outer_is_live {
                        region.certain
                    } else if region.taken {
                        region.taken_certain
                    } else {
                        !region.uncertain_false
                    };
                    region.live = region.outer_is_live && !region.taken;
                    region.certain = branch_certain;
                    region.taken = true;
                    region.taken_certain = branch_certain;
                }
            }
            DirectiveKind::Endif => {
                regions.pop();
            }
            DirectiveKind::Define => {
                if was_live
                    && let Directive::Define(define) = &spanned.directive
                    && let Some(definition) = &define.macro_def
                {
                    live.own.define(definition.clone());
                }
            }
            DirectiveKind::Undef => {
                if was_live && let Directive::Undef { name: Some(name) } = &spanned.directive {
                    live.own.undefine(name, spanned.range.start_offset);
                }
            }
            // **A `#pragma` in a live region is part of the program, and stays in the stream.**
            //
            // It used to fall into `_ => {}` and vanish, and that is a difference from every compiler this server
            // models rather than a simplification:
            //
            // ```text
            // cl.exe  -E   keeps `#pragma once`, `#pragma region`, `#pragma pack`, `#pragma warning`
            // clang   -E   keeps them too (only `#pragma GCC system_header` is consumed)
            // gcc     -E   keeps them too
            // ```
            //
            // Measured, on `#include <sal.h>`: our stream was 18 tokens and cl.exe's was 26 — the whole difference
            // was the four pragma lines (`sal.h:1 #pragma once`, `sal.h:229` region/endregion pair,
            // `concurrencysal.h:1 #pragma once`), 8 tokens. Everything else matched, including both `extern "C"`
            // pairs and their braces.
            //
            // Two reasons it matters beyond a token count. A pragma can **change the program** — `#pragma pack`
            // alters every declaration after it — so a stream that drops it is a stream with different types. And
            // the directives are what a reader *sees*: `#pragma region` is how MSVC headers fold, and a server that
            // deletes it cannot reproduce the file's shape.
            //
            // # Why the arguments are expanded
            //
            // `vadefs.h:19` writes `#pragma pack(push, _CRT_PACKING)`, with `#define _CRT_PACKING 8` on the line
            // above it, and cl.exe prints `#pragma pack(push, 8)`. So a pragma's arguments are an **ordinary run of
            // tokens** and go through the same expander as everything else — which is why this is a call to
            // [`expand_run`] rather than a loop of its own: a second implementation of "what does this text expand
            // to" is exactly where the two would drift apart.
            //
            // [`expand_run`] filters trivia and keeps each token's real range, so the offset map downstream is
            // unchanged and no comment or newline enters the stream.
            // **A live `#error` or `#warning` is recorded as what the file said.** The stream keeps no token for
            // it — a message is not program text — so this is the only channel by which it survives the cook, and a
            // caller asking "did this line fire" has nowhere else to look.
            DirectiveKind::Error | DirectiveKind::Warning => {
                if was_live && let Directive::Diagnostic { kind, message } = &spanned.directive {
                    out.messages
                        .push((*kind, message.clone(), spanned.range.start_offset));
                }
            }
            DirectiveKind::Pragma if was_live => {
                let first = tokens
                    .partition_point(|token| token.range.start_offset < spanned.range.start_offset);
                let last = tokens
                    .partition_point(|token| token.range.start_offset < spanned.range.end_offset());

                // **`push_macro`/`pop_macro` are the two pragmas that act on the macro table**, so they are
                // handled rather than printed — see [`push_and_pop_macro`]. Measured: cl.exe **drops both** from
                // its `-E` output (`#pragma push_macro("msvc")` at `vcruntime.h:323` appears zero times in the
                // compiler's stream for `#include <vector>`), which is why the first version of this — print
                // every pragma — made us differ by exactly those tokens.
                if !push_and_pop_macro(spanned, source, spanned.range.start_offset, &mut live) {
                    let before = out.tokens.len();
                    expand_run(
                        source,
                        tokens,
                        first,
                        last,
                        &live,
                        presumed_file.as_deref(),
                        line_base,
                        &mut out,
                    );
                    if out.tokens.len() > before {
                        out.pragma_lines.push(before..out.tokens.len());
                    }
                }
            }
            // **`#line N "name"` changes what the following lines report.** `__LINE__` and `__FILE__` are the two
            // macros with no `#define`, and this is the standard's only way to change them. The directive's own line
            // keeps its number; the **next** line is `N`, so the difference is fixed from there on and the name, if
            // written, replaces the file's for everything after it. A `#line` in a region nobody compiles changes
            // nothing — the guard on the arm is that.
            DirectiveKind::Line if was_live => {
                if let Directive::Line { tokens: arguments } = &spanned.directive {
                    // **The arguments are macro-expanded first** — `#line __LINE__` and `#line TABLE_SIZE` are what a
                    // preprocessor reads, not the tokens as written. The arguments are the tokens *after* the
                    // directive's name, so they are expanded as their own run rather than through the file's stream
                    // (which would hand this function the `#` and the name as well).
                    let counters = std::cell::Cell::new(out.counters);
                    let lines = |at: usize| {
                        1 + source[..at.min(source.len())]
                            .bytes()
                            .filter(|byte| *byte == b'\n')
                            .count()
                    };
                    let macros = preprocess::PositionalMacros {
                        table: &live,
                        offset: spanned.range.start_offset,
                    };
                    let expansion = preprocess::expand::expand_with_positions(
                        arguments,
                        &macros,
                        &lines,
                        &counters,
                        presumed_file.as_deref(),
                        line_base,
                    );
                    out.counters = counters.get();
                    let expanded: Vec<token::Token> = expansion
                        .tokens
                        .into_iter()
                        .map(|token| token.token)
                        .collect();
                    let directive_line = 1 + source[..spanned.line.end_offset().min(source.len())]
                        .bytes()
                        .filter(|byte| *byte == b'\n')
                        .count();
                    a_line_directive_changes(
                        &expanded,
                        directive_line,
                        &mut line_base,
                        &mut presumed_file,
                    );
                }
            }
            _ => {}
        }

        // **The directive line itself is not part of an inactive region.** `#if`, `#else` and `#endif` are the
        // structure of the file; greying them makes the visible range begin on a line the reader still needs, and
        // `spanned.range` also reaches through the trivia after the directive — the measured case that greyed a
        // comment block and the function below an `#endif`. Only the ordinary tokens of a dead branch are marked,
        // by the run handling above and below this match.

        directive_index += 1;
        run_from = token_index_after(tokens, spanned.range.end_offset());
    }

    // What is left after the last directive — and the whole file when there is none.
    if run_from < tokens.len() {
        if is_live(&regions) {
            expand_run(
                source,
                tokens,
                run_from,
                tokens.len(),
                &live,
                presumed_file.as_deref(),
                line_base,
                &mut out,
            );
        } else {
            let span = span_of(tokens, run_from, tokens.len());
            mark_inactive(&mut out, span, is_certain(&regions));
        }
    }

    // **The table goes back to the caller**, so the next file of the same program starts with what this one defined —
    // a preprocessor's one table, not a view of it.
    state.macros = live.own;
    // **And so does the `__COUNTER__` count**, for the same reason: it is the program's, not this segment's.
    state.counters = out.counters;

    out
}

/// Are the tokens of the innermost region compiled?
fn is_live(regions: &[Region]) -> bool {
    regions.last().is_none_or(|region| region.live)
}

/// Is the innermost region's liveness an exact answer?
fn is_certain(regions: &[Region]) -> bool {
    regions.last().is_none_or(|region| region.certain)
}

/// **Handle `#pragma push_macro("x")` / `#pragma pop_macro("x")` against the macro table.**
///
/// Returns whether this pragma was one of them, so the caller knows not to put it in the stream. cl.exe leaves both
/// out of its `-E` output, measured: `vcruntime.h:323` writes `#pragma push_macro("msvc")` and the compilation of
/// `#include <vector>` mentions `push_macro` **zero** times.
///
/// # Why they cannot simply be printed, or simply ignored
///
/// They are not text and they are not nothing: they are **the only directives that save and restore macro state**,
/// and MSVC's own headers use them for exactly that. `vcruntime.h` writes
///
/// ```cpp
/// #pragma push_macro("msvc")        // 323
/// #pragma push_macro("constexpr")
/// #undef msvc
/// #undef constexpr
/// ```
///
/// and later restores them, so that a header which must not see `msvc`/`constexpr` as macros can still be written in
/// the same file as one that must. A cook that ignores the push gets the later `#undef` wrong for everything after
/// it — the names stay undefined where the compiler has them defined again — and every `#ifdef` below that point
/// answers the wrong way.
///
/// # How the table expresses it
///
/// [`crate::macros::MacroTable`] is an **append-only timeline**: a name is a list of bindings, each with the offset
/// it takes effect from, and the last one at or before an offset wins. So both halves are just appends:
///
/// * `push` re-binds the definition that is already in force, at this offset — which changes nothing about what the
///   name means here, and **freezes** it as the value to come back to;
/// * `pop` re-binds the definition that was frozen (or appends an `#undef` when the name was not defined at push
///   time), which is what puts the saved meaning back.
///
/// Nothing is removed from the timeline, which is what makes the earlier offsets in the file keep answering exactly
/// as they did before — a table that mutated in place would answer historical questions with present state.
fn push_and_pop_macro(
    spanned: &directive::SpannedDirective,
    source: &str,
    at: usize,
    live: &mut Live<'_>,
) -> bool {
    let Directive::Pragma { tokens } = &spanned.directive else {
        return false;
    };

    let mut spelled: Vec<&str> = tokens
        .iter()
        .map(|token| token.text())
        .filter(|text| !text.is_empty())
        .collect();
    let Some(kind) = spelled.first().copied() else {
        return false;
    };

    // **`#pragma push_macro ( "msvc" )` and `#pragma push_macro("msvc")` are the same pragma.** The tokens are the
    // `(` `)` the author happened to write, and the *name* is the string literal — the quotes are the syntax, not
    // part of the name, which is why they are stripped here rather than searched for.
    spelled.retain(|text| *text != "(" && *text != ")");
    let Some(name) = spelled.get(1).copied().map(unquote_a_pragma_name) else {
        return false;
    };
    if name.is_empty() {
        return false;
    }

    match kind {
        "push_macro" => {
            let saved = live
                .definition_at(&name, at)
                .map(|definition| std::sync::Arc::new(definition.clone()));
            // The re-bind that freezes it. `definition_at` answered from the file's own layer or the compiler's, and
            // either way this makes the *current* meaning the last binding — which is what `pop` will restore.
            match &saved {
                Some(definition) => live.own.define_shared(std::sync::Arc::clone(definition)),
                None => live.own.undefine(&name, at),
            }
            live.pushed.push((name, saved));
            true
        }
        "pop_macro" => {
            // **The innermost push for this name**, which is the matching one — not simply the last push of
            // anything, because two names can be pushed and popped out of order.
            let found = live
                .pushed
                .iter()
                .rposition(|(pushed, _)| *pushed == name)
                .map(|index| live.pushed.remove(index));

            let Some((_, saved)) = found else {
                // No push to match. A compiler ignores it, and so does this: guessing a value would be worse than
                // leaving the table as it stands.
                let _ = source;
                return true;
            };

            match saved {
                Some(definition) => live.own.define_shared(definition),
                None => live.own.undefine(&name, at),
            }
            true
        }
        _ => false,
    }
}

/// The name inside a `#pragma`'s string literal: `"msvc"` becomes `msvc`.
///
/// A pragma's name is written quoted because it is a *macro name* rather than an expression, so the quotes are
/// delimiters and not part of what is being named. An unquoted spelling is returned as it stands, which is what
/// makes a non-standard `#pragma push_macro(msvc)` behave the way its author meant.
fn unquote_a_pragma_name(spelling: &str) -> String {
    spelling
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(spelling)
        .to_string()
}

/// The first token index at or after `offset`.
fn token_index_after(tokens: &[CppTokenData], offset: usize) -> usize {
    tokens.partition_point(|token| token.range.start_offset < offset)
}

/// The start offset of the token at `index`, or the end of the stream.
fn token_start(tokens: &[CppTokenData], index: usize) -> usize {
    tokens
        .get(index)
        .map_or(usize::MAX, |token| token.range.start_offset)
}

/// The span covering the tokens `from..to`.
fn span_of(tokens: &[CppTokenData], from: usize, to: usize) -> SourceRange {
    match (tokens.get(from), tokens.get(to.saturating_sub(1))) {
        (Some(first), Some(last)) => SourceRange::new(
            first.range.start_offset,
            last.range
                .end_offset()
                .saturating_sub(first.range.start_offset),
        ),
        _ => SourceRange::new(0, 0),
    }
}

/// Add a dead span to both lists: every dead region, and the subset a client may paint.
fn mark_inactive(out: &mut CookedStream, span: SourceRange, exact: bool) {
    merge_span(&mut out.inactive, span);
    if exact {
        merge_span(&mut out.inactive_exact, span);
    }
}

/// Add a span to a list of them, joining it to the previous one when they touch.
///
/// A dead run is dropped in as many pieces as it has directives in it, and a consumer showing "this was not compiled"
/// wants one range per run of code rather than one per line.
fn merge_span(spans: &mut Vec<SourceRange>, span: SourceRange) {
    match spans.last_mut() {
        Some(last) if last.end_offset() >= span.start_offset => {
            let start = last.start_offset;
            let end = last.end_offset().max(span.end_offset());
            *last = SourceRange::new(start, end.saturating_sub(start));
        }
        _ => spans.push(span),
    }
}

/// Would the directive's condition hold, in the state the walk is in?
fn decide(
    directive: &Directive,
    range: SourceRange,
    live: &dyn MacroBindings,
    tokens: &[CppTokenData],
    token_index: usize,
) -> Option<bool> {
    let branch = branch_of(directive, range)?;
    let offset = token_start(tokens, token_index);
    let macros = preprocess::PositionalMacros {
        table: live,
        offset,
    };
    branch.holds(&macros)
}

/// Would the directive's condition hold, **answering `__LINE__` and `__FILE__` when the condition asks**.
///
/// A condition is the one place the two names were not answered: the ordinary [`decide`] hands the evaluator a macro
/// table, and a name with no `#define` is C's `0` there. The two names are not bound by any `#define` — their values
/// are the directive's own position — so this wrapper answers them and delegates everything else. The allocations are
/// made only when the condition mentions one: a header's `#if` count is large and almost none of them ask.
fn decide_a_condition(
    directive: &Directive,
    range: SourceRange,
    live: &dyn MacroBindings,
    tokens: &[CppTokenData],
    token_index: usize,
    line_starts: &mut Option<Vec<usize>>,
    source: &str,
    line_base: isize,
    file: Option<&Path>,
) -> Option<bool> {
    if !a_condition_mentions_the_position(directive, live, token_start(tokens, token_index)) {
        return decide(directive, range, live, tokens, token_index);
    }
    let starts = line_starts.get_or_insert_with(|| {
        let mut starts = vec![0usize];
        starts.extend(
            source
                .bytes()
                .enumerate()
                .filter_map(|(at, byte)| (byte == b'\n').then_some(at + 1)),
        );
        starts
    });
    let line = starts.partition_point(|start| *start <= range.start_offset) as isize;
    let at = ThePositions {
        inner: preprocess::PositionalMacros {
            table: live,
            offset: token_start(tokens, token_index),
        },
        line: a_predefined_macro(
            "__LINE__",
            CppTokenKind::IntegerLiteral,
            (line + line_base).max(1).to_string(),
            range,
        ),
        file: a_predefined_macro(
            "__FILE__",
            CppTokenKind::StringLiteral,
            preprocess::expand::a_file_name_literal(file),
            range,
        ),
    };
    branch_of(directive, range)?.holds(&at)
}

/// **`__LINE__` and `__FILE__` as the evaluator sees them** — two definitions whose bodies are the values at this
/// directive, over the table everything else is answered from.
struct ThePositions<'a> {
    inner: preprocess::PositionalMacros<'a>,
    line: MacroDef,
    file: MacroDef,
}

impl MacroValues for ThePositions<'_> {
    fn lookup(&self, name: &str) -> Lookup<'_> {
        match name {
            "__LINE__" => Lookup::Defined(&self.line),
            "__FILE__" => Lookup::Defined(&self.file),
            _ => self.inner.lookup(name),
        }
    }

    fn builtin_operator(&self, name: &str, operand: &str) -> Option<condition::Value> {
        self.inner.builtin_operator(name, operand)
    }
}

/// One predefined name as a one-token definition, so the evaluator's ordinary expansion can read it.
fn a_predefined_macro(
    name: &str,
    kind: CppTokenKind,
    text: String,
    range: SourceRange,
) -> MacroDef {
    MacroDef {
        name: name.into(),
        params: None,
        body: MacroBody {
            tokens: vec![token::Token::new(kind, text, range)],
            stringize: Vec::new(),
            paste: Vec::new(),
        },
        range,
        name_range: range,
        written_in: Some(MacroFile::Here),
        value: std::sync::OnceLock::new(),
    }
}

/// Does the condition ask about `__LINE__` or `__FILE__` — **directly, or through a macro it names?**
///
/// The direct case is the one the report was about; the second is what a real header does (`#define L __LINE__` and
/// then `#if L`), and the expansion of `L` is where the name appears. The bodies are searched with a depth cap rather
/// than a visited set: a self-referential pair is bounded by the cap, and the cost is paid only for a condition that
/// names a macro at all.
fn a_condition_mentions_the_position(
    directive: &Directive,
    live: &dyn MacroBindings,
    offset: usize,
) -> bool {
    let mentions = |name: &str| {
        matches!(name, "__LINE__" | "__FILE__")
            || a_body_mentions_the_position(live, name, offset, 0)
    };
    match directive {
        Directive::Conditional { condition, .. } => condition.iter().any(|token| {
            token.kind == CppTokenKind::Identifier
                && !matches!(token.text(), "defined" | "true" | "false")
                && mentions(token.text())
        }),
        Directive::Ifdef { name, .. } => matches!(name.as_ref(), "__LINE__" | "__FILE__"),
        _ => false,
    }
}

/// Does `name`'s body, at `offset`, contain one of the two position names, directly or through another macro?
fn a_body_mentions_the_position(
    live: &dyn MacroBindings,
    name: &str,
    offset: usize,
    depth: u32,
) -> bool {
    if depth > 8 {
        return false;
    }
    let Some(definition) = live.definition_at(name, offset) else {
        return false;
    };
    definition.body.tokens.iter().any(|token| {
        token.is_identifier()
            && (matches!(token.text(), "__LINE__" | "__FILE__")
                || a_body_mentions_the_position(live, token.text(), offset, depth + 1))
    })
}

/// Does deciding this condition need a name the file never defines?
///
/// `#if FOO` where nothing defines `FOO` is answered by C's rule — an identifier that is not defined
/// evaluates to `0` — and the answer is only as good as that assumption. Counting the branches that rest on
/// it is what [`CookedStream::assumed_undefined`] reports, and it is the number a configuration (the
/// architecture's ladder) is expected to drive to zero.
fn rests_on_an_undefined_name(
    directive: &Directive,
    live: &dyn MacroBindings,
    token_index: usize,
    tokens: &[CppTokenData],
) -> bool {
    let offset = token_start(tokens, token_index);
    let unknown = |name: &str| live.definition_at(name, offset).is_none();

    match directive {
        // **`#ifdef` asks whether a name is defined, not what it evaluates to.** An undefined name is the exact
        // answer "not defined"; C's undefined-is-zero rule is not involved. The same applies to `#ifndef`.
        Directive::Ifdef { .. } => false,
        Directive::Conditional { condition, .. } => {
            // **`defined(NAME)` is also a definedness question**, so its operand is not a name being evaluated. A
            // condition that asks only about definedness is exact even when the name is absent.
            let mut index = 0;
            while index < condition.len() {
                let token = &condition[index];
                if token.text() == "defined" {
                    index += 1;
                    while condition
                        .get(index)
                        .is_some_and(|token| token.text() == "(")
                    {
                        index += 1;
                    }
                    if condition
                        .get(index)
                        .is_some_and(|token| token.is_identifier())
                    {
                        index += 1;
                    }
                    continue;
                }
                if token.is_identifier()
                    && !matches!(token.text(), "true" | "false")
                    && unknown(token.text())
                {
                    return true;
                }
                index += 1;
            }
            false
        }
        _ => false,
    }
}

/// The conditional branch a directive writes, if it writes one.
///
/// The same construction [`crate::preprocess`] uses, so a condition is asked the same way in both places.
fn branch_of(directive: &Directive, range: SourceRange) -> Option<Branch> {
    use crate::directive::DirectiveKind as Kind;

    let kind: Kind = directive.kind();
    if !(kind.opens_a_condition() || kind.closes_a_condition()) {
        return None;
    }

    let (tokens, name) = match directive {
        Directive::Conditional { condition, .. } => (condition.clone(), None),
        Directive::Ifdef { name, .. } => (Vec::new(), Some(name.clone())),
        _ => (Vec::new(), None),
    };

    Some(Branch::new(kind, tokens, name, range))
}

/// **What a `#line` directive puts in force** — the number the next physical line gets, and the name if written.
///
/// `tokens` are the directive's arguments **after macro expansion** (a `#line`'s number and name may be macros),
/// `directive_line` is the 1-based physical line the directive itself stands on, and `line_base`/`file` are the state
/// before it, updated in place. Shared by the cook and the hover card so the two cannot disagree about one `#line`.
pub fn a_line_directive_changes(
    tokens: &[token::Token],
    directive_line: usize,
    line_base: &mut isize,
    file: &mut Option<PathBuf>,
) {
    if let Some(number) = tokens
        .first()
        .and_then(|token| token.text().parse::<isize>().ok())
    {
        *line_base = number - (directive_line as isize + 1);
    }
    if let Some(name) = tokens.get(1)
        && name.kind == CppTokenKind::StringLiteral
    {
        *file = Some(PathBuf::from(a_presumed_file_name(name.text())));
    }
}

/// **The name a `#line` directive writes**, as the literal's contents with `\\` and `\"` undone.
///
/// The literal has already been lexed, so this is not a second string reader: it undoes the two escapes that can
/// appear in a path and leaves every other sequence as written, which is what a compiler's presumed name is.
fn a_presumed_file_name(literal: &str) -> String {
    let inner = literal
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or(literal);
    let mut name = String::with_capacity(inner.len());
    let mut characters = inner.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            name.push(character);
            continue;
        }
        match characters.next() {
            Some('\\') => name.push('\\'),
            Some('"') => name.push('"'),
            Some(other) => {
                name.push('\\');
                name.push(other);
            }
            None => name.push('\\'),
        }
    }
    name
}

/// Expand the tokens `from..to` against the macros in force there, and keep what is not trivia.
fn expand_run(
    source: &str,
    tokens: &[CppTokenData],
    from: usize,
    to: usize,
    live: &dyn MacroBindings,
    file: Option<&Path>,
    line_base: isize,
    out: &mut CookedStream,
) {
    let run = directive::to_tokens(source, &tokens[from..to]);
    let offset = token_start(tokens, from);
    let macros = preprocess::PositionalMacros {
        table: live,
        offset,
    };

    // **The position-dependent predefined macros** — `__LINE__` and `__COUNTER__` — answered from this run's
    // positions: a compiler answers them from the line of the *use*, which for a token inside a macro body is the line
    // of the **call**. `lines` counts the newlines up to an offset, and `counters` is this unit's count, carried back
    // to the stream afterwards so the next run continues it.
    let counters = std::cell::Cell::new(out.counters);
    let lines = |at: usize| {
        source[..at.min(source.len())]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1
    };
    let expansion = preprocess::expand::expand_with_positions(
        &run, &macros, &lines, &counters, file, line_base,
    );
    out.counters = counters.get();
    out.diagnostics.extend(expansion.diagnostics);
    out.exhausted |= expansion.exhausted;
    out.tokens.extend(
        expansion
            .tokens
            .into_iter()
            .filter(|token| !is_trivia(token.token.kind)),
    );
}

/// **What a branch nobody compiles contributes to `inactive`** — the spans a diagnostic is filtered by.
///
/// Only the *runs* between directives were marked, so a dead branch made of directives alone recorded **no span at
/// all**: the `#include` is consumed as a directive and never expanded, and the run at the `#endif` is empty. The
/// finding on that line (`include-not-found`, and the `unused` in a dead declaration) was then drawn on text no
/// compiler reads. Measured through the session — `#ifdef NEVER_DEFINED_ANYWHERE` around an `#include` — the
/// `include-not-found` test that asserted silence failed with the cook reporting zero regions.
///
/// The three region directives are not marked: `#if`, `#else` and `#endif` are the edges of a region rather than
/// part of it, and a client that greys an inactive region must not grey the reader's own preprocessor control.
#[cfg(test)]
mod tests {
    use super::*;
    use cpp_parser::LexerConfig;
    use cpp_parser::lex;

    /// A configuration that defines nothing: every `#ifdef` is false, which is what the standard says.
    struct Nothing;

    impl MacroBindings for Nothing {
        fn definition(&self, _name: &str) -> Option<&MacroDef> {
            None
        }

        fn definition_at(&self, _name: &str, _offset: usize) -> Option<&MacroDef> {
            None
        }
    }

    fn cook(source: &str) -> CookedStream {
        let (tokens, _) = lex(source, &LexerConfig::default());
        cook_with(source, &tokens, &Nothing)
    }

    /// **One definition table shared by concurrent cooks.** The table is behind an `RwLock` per lookup now, so
    /// several threads may build configurations from it at once; all of them must see the same parsed definition.
    #[test]
    fn parsed_definitions_are_shared_across_threads() {
        let parsed = ParsedDefinitions::new();
        let body: std::sync::Arc<str> = std::sync::Arc::from("1");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        let definition = parsed
                            .definition("SHARED_ACROSS_THREADS", None, &body)
                            .expect("a valid definition");
                        assert_eq!(&*definition.name, "SHARED_ACROSS_THREADS");
                    }
                });
            }
        });
        assert_eq!(
            parsed.len(),
            1,
            "the race does not parse the same text twice"
        );
    }

    #[test]
    fn a_dead_branch_of_directives_only_is_still_inactive() {
        let stream = cook("#if 0\n#include <vectr>\n#endif\nint main(void) { return 0; }\n");
        assert_eq!(
            stream.inactive,
            vec![SourceRange {
                start_offset: 6,
                length: 17
            }],
            "the `#include` line is the dead region"
        );
    }

    #[test]
    fn a_dead_branch_of_statements_is_inactive_too() {
        let stream = cook("#ifdef NEVER\nint xxx = 1;\n#endif\n");
        assert_eq!(stream.inactive.len(), 1, "{:?}", stream.inactive);
        assert_eq!(
            stream.inactive[0].start_offset, 13,
            "`#ifdef NEVER` is twelve characters and a newline"
        );
    }

    #[test]
    fn a_live_branch_contributes_no_span() {
        let stream = cook("#if 1\n#include <vectr>\n#endif\n");
        assert!(stream.inactive.is_empty(), "{:?}", stream.inactive);
    }

    #[test]
    fn the_region_directives_are_not_part_of_the_region() {
        let stream = cook("#if 0\nint xxx = 1;\n#endif\n");
        let span = stream.inactive[0];
        assert_eq!(
            span.start_offset, 6,
            "the span starts at the statement, not at the `#if` line"
        );
        assert!(
            span.end_offset() <= 24,
            "and ends before the `#endif` line, which is 24: {span:?}"
        );
    }
}

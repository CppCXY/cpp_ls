//! # `textDocument/semanticTokens/full` — what each name *is*, drawn as colour
//!
//! ```text
//! struct Widget { int size; };        `Widget` a class, `size` a field, both drawn from what declares them
//! #define LIMIT 8                     `LIMIT` a macro — the preprocessor's name, not a C++ declaration at all
//! int f(Widget& w) { return w.size; }  the use of `size` is the *declaration's* kind, because that is what it is
//! ```
//!
//! The classification comes from the analysis ([`Session::classified_names`]) and this layer does three things
//! with it, and nothing else:
//!
//! ```text
//! 1. the legend      which of the protocol's token types this server uses, fixed and advertised once
//! 2. the filter      a kind the client says it cannot draw is not sent — a number it would not understand
//! 3. the encoding    absolute offsets and lengths  →  the protocol's delta walk
//! ```
//!
//! # Why the numbers are a *walk* rather than a list
//!
//! The protocol sends five numbers per token, and the first two are deltas: how many lines since the previous
//! token, and how many characters since it (or from the line's start, on a new line). Nothing in the answer may be
//! out of order, overlap, or have zero length, and the client reconstructs absolute positions from the deltas
//! alone — so an off-by-one does not shift one token, it shifts **every token after it**. That is why the encoding
//! is a function of its own here rather than a loop inside the handler, and why it is tested against a file whose
//! tokens straddle lines.
//!
//! # What is not sent
//!
//! A name the analysis cannot place (see the `semantic` module: a name nothing declares, or one whose spelling
//! several unrelated declarations share). The client draws those identifiers with its own default colour, which is
//! the honest drawing of "this analysis has nothing to say about this name" — and it is also why this server sends
//! **no** token for `int`, `return`, or a string literal: a client that already lexes C++ draws keywords and
//! literals itself, and two answers for one span is a disagreement the user would see as flicker.
//!
//! # The one question this layer answers that the analysis does not
//!
//! **Nothing is published while the index is still reading.** A name a header declares is classified *through* the
//! index, so before that header has been read the name has no classification — and an answer now would be a
//! *shorter* list, which this protocol's client is entitled to keep until the next edit. The protocol has a word for
//! "ask again later", which is `null`, and that is what [`on_semantic_tokens`] answers. The cost is that a file
//! being edited while the project is still being read shows no colours until the drain finishes; the alternative
//! costs a client that shows the wrong ones.

use crate::context;
use crate::handlers;
use cpp_code_analysis::file;
use cpp_code_analysis::format;
use cpp_code_analysis::semantic::{Name, NameKind};
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppTokenData;
use cpp_parser::CppTokenKind;
use cpp_parser::LexerConfig;
use cpp_parser::SourceRange;
use cpp_parser::command_kind;
use cpp_parser::is_keyword;
use cpp_parser::lex;
use cpp_parser::source_range;

use cpp_code_analysis::{FileView, VfsFile};
use lsp_types::{
    ClientCapabilities, SemanticToken, SemanticTokenType, SemanticTokens,
    SemanticTokensFullOptions, SemanticTokensLegend, SemanticTokensOptions, SemanticTokensParams,
    SemanticTokensResult, SemanticTokensServerCapabilities, ServerCapabilities,
};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{
    ReadPurpose, Readiness, RequestOutcome, ServerContextSnapshot, snapshot_query,
};
use crate::util::uri_to_file_path;

mod builder;
pub use builder::{Builder, Modifier, TypeKind};

/// The legend, as advertised in `initialize` and as the encoding numbers it — see [`Builder::legend`].
fn legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: Builder::legend(),
        token_modifiers: Modifier::all_modifiers(),
    }
}

/// **What a classified name is drawn as** — the one place the analysis's vocabulary meets the protocol's.
///
/// `emmylua_ls` splits its own answer three ways where this has one: a `TypeDef` of kind Class/Enum/Alias, a
/// function member against a property, and a fallback that guesses from the spelling. The first two are
/// subdivisions C++ does not need — a class and an alias are both a `type` here, and a data member and a member
/// function are told apart by the analysis rather than guessed — but the **third** is worth naming as absent on
/// purpose: `default_identifier_token_type` colours an unknown capitalised name as a class, and this server sends
/// nothing for a name it cannot place (see the module note on what is not sent). A guess is a colour the analysis
/// did not make.
fn type_of_a_name_kind(kind: NameKind) -> Option<TypeKind> {
    Some(match kind {
        NameKind::Namespace => TypeKind::Namespace,
        NameKind::Type => TypeKind::Type,
        NameKind::TypeParameter => TypeKind::TypeParameter,
        NameKind::EnumMember => TypeKind::EnumMember,
        NameKind::Function => TypeKind::Function,
        NameKind::Method => TypeKind::Method,
        NameKind::Property => TypeKind::Property,
        NameKind::Variable => TypeKind::Variable,
        // **A custom type**, and the one place this server sends one — see [`TypeKind::VariableTemplate`]. A client
        // that cannot draw it is answered with `variable` by [`push_names`], which is what it showed before.
        NameKind::VariableTemplate => TypeKind::VariableTemplate,
        NameKind::Parameter => TypeKind::Parameter,
        NameKind::Macro => TypeKind::Macro,
        // **A keyword inside a documentation comment's code block** — the standard type, drawn as a keyword everywhere
        // else in the file, so an example in a comment reads like the code around it.
        NameKind::Keyword => TypeKind::Keyword,
    })
}

/// A name's modifiers, as the bitflag the legend indexes — see [`Modifier`].
fn modifiers_of(name: &Name) -> Modifier {
    use cpp_code_analysis::semantic::NameModifier;

    let mut bits = Modifier::none();
    if name.declaration {
        bits |= Modifier::DECLARATION;
    }
    for modifier in &name.modifiers {
        bits |= match modifier {
            NameModifier::ReadOnly => Modifier::READONLY,
            NameModifier::Static => Modifier::STATIC,
            NameModifier::Deprecated => Modifier::DEPRECATED,
        };
    }
    bits
}

/// **Pass 1 — the analysis's names.** What the file declares and what its names resolve to.
///
/// Run first, and that is the priority: a name the analysis placed knows more about a span than the lexer does, so
/// it takes the offset and the keyword pass below finds it claimed. See [`Builder`] for why "first claim wins" is
/// the whole overlap rule.
fn push_names(builder: &mut Builder<'_>, names: &[Name]) {
    for name in names {
        let Some(kind) = type_of_a_name_kind(name.kind) else {
            continue;
        };
        let pushed = builder.push_range(
            name.range.start_offset,
            name.range.end_offset(),
            kind,
            modifiers_of(name),
        );

        // **A kind the client cannot draw falls back to the standard one that says nearly the same thing.** The
        // legend this server advertises is its own, so a client only draws the names it lists in `tokenTypes` —
        // and `variableTemplate` is not part of the protocol's standard set at all. A client that does not know it
        // would otherwise get *no* token for the declaration, which is worse than the colour it had before: it would
        // lose the grammar's own.
        //
        // **`property` is standard and still not universal.** Measured over stdio: a client advertising
        // `… "method", "variable", "parameter", "macro"` was sent the field `size` as `property` and drew nothing
        // for it. A field is a variable that happens to be a member, so `variable` is what a client without the
        // finer kind gets — the same rule, one row further down the table.
        if !pushed
            && let Some(fallback) = match kind {
                TypeKind::VariableTemplate | TypeKind::Property => Some(TypeKind::Variable),
                _ => None,
            }
        {
            builder.push_range(
                name.range.start_offset,
                name.range.end_offset(),
                fallback,
                modifiers_of(name),
            );
        }
    }
}

/// **Pass 2 — the lexer's keywords**, which are the tokens no name is.
///
/// `int`, `return`, `const` and `noexcept` are the lexer's; the analysis classifies names rather than punctuation.
/// A file the parser read has these coloured by the client's own grammar, and a file being *edited* does not —
/// `struct`, `template` and `constexpr` are exactly what a partial parse leaves uncoloured, and they are the ones a
/// reader scanning for. So they are sent, and a name that covers one wins the span by having claimed it first.
///
/// The tokens come from the file's **own** token stream rather than from the rendered text: a keyword inside a
/// macro body is not in this file, and one written here is not in the rendering.
fn push_keywords(
    builder: &mut Builder<'_>,
    view: Option<&FileView>,
    written_tokens: Option<&[CppTokenData]>,
) {
    let Some(view) = view else {
        return;
    };

    let written = view.written_text().unwrap_or(&view.source);
    let lexed;
    let tokens = if let Some(tokens) = written_tokens {
        tokens
    } else if view.written_text().is_some() {
        lexed = lex(written, &LexerConfig::default()).0;
        lexed.as_slice()
    } else {
        view.tree.get_tokens()
    };

    for token in tokens {
        // **The kind is asked first, and the text only where the kind cannot answer.** A file has thousands of
        // tokens and the keywords are a minority of them: measured on the standard library's `<algorithm>`, 4 100
        // tokens of which 700 are keywords. The first version fetched every token's text before looking at its
        // kind, so 3 400 tokens paid for a `&str` to answer a question their kind had already answered, and every
        // identifier was handed to `is_contextual_keyword` on the off chance it was `requires`.
        let drawn = match token.kind {
            // The lexer deliberately leaves these as identifiers — `int requires;` compiles — so the **spelling**
            // is the only thing that can tell a keyword from a name, and only these tokens need it.
            CppTokenKind::Identifier => {
                let Some(text) = written.get(token.range.start_offset..token.range.end_offset())
                else {
                    continue;
                };
                if !is_contextual_keyword(text) {
                    continue;
                }
                TypeKind::Keyword
            }
            // **`bool` shares its kind with `true`/`false`** — the lexer's table says `"bool" => BoolLiteral` and
            // the literals have kinds of their own only for `true`/`false`, so this is the one lexer keyword whose
            // colour lives in its spelling: the type is drawn as a type and the literals as values.
            CppTokenKind::BoolLiteral => {
                match written.get(token.range.start_offset..token.range.end_offset()) {
                    Some("bool") => TypeKind::Type,
                    _ => TypeKind::Variable,
                }
            }
            other if is_keyword(other) => kind_of_keyword(other).unwrap_or(TypeKind::Keyword),
            // Punctuation, literals, comments: not this pass's business.
            _ => continue,
        };

        let pushed = builder.push_range(
            token.range.start_offset,
            token.range.end_offset(),
            drawn,
            Modifier::none(),
        );
        // **A kind the client cannot draw falls back to `keyword`.** `typename` is sent as a `modifier` (a qualifier is
        // a property of the declaration), and a client whose advertised `tokenTypes` do not list `modifier` got **no
        // token at all** — reported from an editor as "`typename` has no colour in `[]<typename T>`". `keyword` is in
        // every legend, and the grammar's own colour is better than none: the same rule the `variableTemplate` fallback
        // states for names.
        // **`typename` has a second fallback**, because its own name is the least likely to be known: the custom type
        // first, then `modifier` (what every `typename` used to be), then the standard `keyword` every legend carries.
        let pushed = pushed
            || (drawn == TypeKind::DeclarationKeyword
                && builder.push_range(
                    token.range.start_offset,
                    token.range.end_offset(),
                    TypeKind::Modifier,
                    Modifier::none(),
                ));
        if !pushed && drawn != TypeKind::Keyword {
            builder.push_range(
                token.range.start_offset,
                token.range.end_offset(),
                TypeKind::Keyword,
                Modifier::none(),
            );
        }
    }
}

/// **Pass 2b — a module declaration's own words**, which are neither the lexer's keywords nor names the analysis
/// classifies.
///
/// `module` and `import` are **context-sensitive keywords**: `int import = 1;` is a declaration of a variable called
/// `import`, so the lexer leaves them as identifiers and the grammar matches them by text. Colouring them by spelling
/// would underline that variable, which is why they are not in [`is_contextual_keyword`]. The **tree** knows the
/// difference, and this pass asks it: a token inside a `ModuleDecl` or an `ImportDecl` is that declaration's word.
///
/// ```text
/// module / import / export          keyword    the reader's reading of them
/// the module name after them        namespace  `math` in `import math;` names a scope, and a theme draws a
///                                              qualified-name root as one — the same colour as `std`
/// ```
///
/// Reported from an editor as "the module syntax has no colour at all": every token of `module;`, `export module
/// math;` and `import math;` was left to the client's TextMate grammar, which does not know C++20 modules.
fn push_module_declarations(builder: &mut Builder<'_>, view: Option<&FileView>) {
    let Some(view) = view else {
        return;
    };
    let written = view.written_text();

    // **The directives first, then the tokens inside them.** A module file has one or two, so this walks a line or
    // two rather than the file. The first version walked every token and asked each one's ancestors which node it
    // was under — which is proportional to the file, and on a header that imports nothing (`<algorithm>`, 4 100
    // tokens) it was 4 100 ancestor walks to colour nothing at all.
    for node in view.root.descendants() {
        let directive = CppSyntaxKind::from(node.kind());
        if !matches!(
            directive,
            CppSyntaxKind::ModuleDecl | CppSyntaxKind::ImportDecl
        ) {
            continue;
        }

        for element in node.descendants_with_tokens() {
            let Some(token) = element.into_token() else {
                continue;
            };
            let range = source_range(token.text_range());
            let range = if written.is_some() {
                let Some(start) =
                    view.file_offset_of(file::coordinates::ReadingOffset::new(range.start_offset))
                else {
                    continue;
                };
                let Some(end) = view
                    .file_offset_of_end(file::coordinates::ReadingOffset::new(range.end_offset()))
                else {
                    continue;
                };
                SourceRange::new(start.get(), end.get().saturating_sub(start.get()))
            } else {
                range
            };
            let Some(text) = view
                .written_text()
                .unwrap_or(&view.source)
                .get(range.start_offset..range.end_offset())
            else {
                continue;
            };

            // The name is the token under a `ModuleName`, which is the only child that is a module's name: a
            // **header unit** (`import <vector>;`) has no `ModuleName`, so nothing inside it is coloured here.
            let in_a_module_name = token.parent().is_some_and(|parent| {
                CppSyntaxKind::from(parent.kind()) == CppSyntaxKind::ModuleName
            });

            let drawn = match text {
                "module" | "import" | "export" => TypeKind::Keyword,
                // A dotted module name is one `ModuleName` node whose parts are identifiers, and every part is part
                // of the name: `std.compat` is two segments of one module.
                _ if in_a_module_name && token.kind() == CppTokenKind::Identifier.into() => {
                    TypeKind::Namespace
                }
                _ => continue,
            };

            builder.push_range(
                range.start_offset,
                range.end_offset(),
                drawn,
                Modifier::none(),
            );
        }
    }
}

/// The tokens, as the protocol's delta walk — see the module documentation for why nothing may be skipped or
/// reordered here.
///
/// `drawable` is the client's list of supported types, or `None` for "it said nothing", in which case everything
/// this server can say is sent.
///
/// `multi_line_support` is the client's own capability: a token whose range spans lines is sent whole to a client
/// that can draw one and split into one token per line for a client that cannot.
///
/// `view` is the file being drawn, and `None` means **names only** — which is what a caller with no parse in hand
/// has, and what the tests of the walk itself use. Keywords come from the view's own token stream, so a caller
/// without one sends classified names and nothing else, which is what this handler did before keywords were sent.
#[cfg(test)]
pub fn encode(
    file: &VfsFile,
    view: Option<&FileView>,
    names: &[Name],
    drawable: &Option<Vec<SemanticTokenType>>,
    multi_line_support: bool,
    formats: &[format::FormatLiteral],
) -> Vec<SemanticToken> {
    encode_with_written(
        file,
        view,
        names,
        drawable,
        multi_line_support,
        formats,
        None,
    )
}

/// [`encode`] with the file's **cached written token stream** when the caller already has it. The keyword pass
/// otherwise lexes the whole file on every semantic-token request; the session's token cache is the same stream,
/// and a large file paid that lex again each edit.
fn encode_with_written(
    file: &VfsFile,
    view: Option<&FileView>,
    names: &[Name],
    drawable: &Option<Vec<SemanticTokenType>>,
    multi_line_support: bool,
    formats: &[format::FormatLiteral],
    written_tokens: Option<&[CppTokenData]>,
) -> Vec<SemanticToken> {
    let mut builder = Builder::new(file, drawable.as_deref(), multi_line_support);
    push_names(&mut builder, names);
    push_keywords(&mut builder, view, written_tokens);
    push_module_declarations(&mut builder, view);
    push_doc_commands(&mut builder, view);
    // **Last, and that is the whole ordering rule.** Every piece is inside a string literal, where no name, keyword
    // or command lives, so the order does not matter for correctness — it matters for the day something *does* want
    // to claim a literal, because first claim wins and this is the pass that knows least about the program.
    handlers::format::draw(&mut builder, formats);

    if builder.unplaceable() > 0 {
        log::debug!(
            "{} claim(s) dropped: the file cannot place their offsets",
            builder.unplaceable()
        );
    }

    builder.build()
}

/// **A word that is a keyword in this position but an ordinary identifier in another.**
///
/// The lexer does not make these keywords, and it is right not to: `requires` and `concept` are legal names —
/// `int requires;` compiles, and so does a variable called `concept` — so a lexer that reserved them would change
/// what a file means. The parser matches them **by text**, and [`cpp_parser::is_keyword`] says why in the same
/// words.
///
/// A highlighter is the other kind of consumer, and it wants the *reader's* answer rather than the grammar's: in
/// `template <class T> concept C = requires(T t) { t.f(); };` nobody is reading `concept` or `requires` as a name.
/// So the two are separated here, on the same list the grammar uses, and only for colour.
///
/// # Why the list is short
///
/// These are the words a C++20 reader meets constantly and that no reasonable code uses as identifiers. `module`
/// and `import` are deliberately absent although they are the same kind of word: `import` is a common variable
/// name in code that parses some other format, and underlining it as a keyword would be the false positive this
/// layer is written against. `final` and `override` are absent for the same reason — `final` is a routine method
/// name in code that predates C++11.
///
/// `consteval` and `constinit` are **not** here: the lexer already reserves them, so they arrive as keywords.
fn is_contextual_keyword(text: &str) -> bool {
    matches!(text, "requires" | "concept")
}

/// **What a keyword is drawn as** — which is not one answer, and that is the correction.
///
/// Reported from an editor: *"these are rendered as keywords, but keywords differ and should not share a colour —
/// `this` should be the same colour as `bool`"*. Every keyword was sent as `keyword`, so `bool`, `const`,
/// `constexpr`, `this`, `return` and `class` were one shade. A reader scans for the difference between them: a type,
/// a qualifier and a statement keyword are three different things to look at, and a theme colours them apart for
/// exactly that reason.
///
/// The classification is the C++ grammar's own, not a list of favourites:
///
/// ```text
/// Type      `bool` `char` `int` `void` …          names a type; a theme draws it as one
/// Modifier  `const` `constexpr` `static` `virtual`  qualifies a declaration
/// Variable  `this` `nullptr` `true` `false`         a value, not a word about the syntax around it
/// Keyword   everything else — `return`, `class`, `for`, `sizeof`
/// ```
///
/// # Why `this` is a variable and `nullptr` is too
///
/// They are *values*, and the theme's `variable` colour is what a reader's eye already reads a value with. Drawing
/// them as keywords says they are part of the syntax the way `return` is, which is the opposite of what they are:
/// `this` is a pointer the expression names, and it is the analogy with `bool` that the report makes.
///
/// # The one word whose kind is not enough
///
/// `bool` is a `BoolLiteral` in this lexer rather than a keyword of its own — the table says `"bool" =>
/// BoolLiteral` — so the type and the literal share a kind. **`bool` is answered by the caller**, which is the one
/// place that has the spelling in hand: [`push_keywords`] asks the token's text for exactly those two kinds, and
/// this function takes no text at all. Passing the spelling down — which the first version did — meant every caller
/// had to fetch one, and every caller was a loop over a file.
///
/// # What is deliberately not here
///
/// `class`, `struct`, `union`, `enum` introduce a type rather than naming one, and a theme that drew `struct` as a
/// type would be saying something `struct Widget` does not — so they stay keywords.
/// [`cpp_parser::is_type_keyword`] is wider than this question for the same reason, which is why the list is written
/// out rather than subtracted from it.
///
/// **`auto`, `decltype` and `typename` are modifiers, not types.** They are spellings in a declaration's specifier
/// sequence — `auto x = f();`, `decltype(a) b;`, `typename T::type c;` — so a reader sees them as part of *how* the
/// declaration is written, which is what a theme's `modifier` colour means. Calling them types would be the mistake
/// the note above refuses for `struct`: neither names a type, both stand for one.
///
/// **`final` and `override` are not here at all.** The lexer leaves them identifiers because code that predates
/// C++11 uses them as names ([`is_contextual_keyword`] says the same about `requires`), and reserving them for
/// colour would underline a variable called `final`.
fn kind_of_keyword(kind: CppTokenKind) -> Option<TypeKind> {
    Some(match kind {
        CppTokenKind::CharKeyword
        | CppTokenKind::ShortKeyword
        | CppTokenKind::IntKeyword
        | CppTokenKind::LongKeyword
        | CppTokenKind::SignedKeyword
        | CppTokenKind::UnsignedKeyword
        | CppTokenKind::FloatKeyword
        | CppTokenKind::DoubleKeyword
        | CppTokenKind::VoidKeyword => TypeKind::Type,

        // A value the expression names rather than a word about the syntax around it.
        CppTokenKind::ThisKeyword => TypeKind::Variable,
        // **`nullptr` reads as a declaration word, not as a value.** Reported: it was drawn as a variable, and a reader
        // asked for the colour `const` has — it names a *type*'s null pointer constant (`std::nullptr_t`) rather than a
        // stored value, which is what makes it look wrong beside the literals.
        CppTokenKind::NullptrKeyword => TypeKind::DeclarationKeyword,

        // `true` and `false` are the same `BoolLiteral` kind the type shares, handled above.
        CppTokenKind::TrueKeyword | CppTokenKind::FalseKeyword => TypeKind::Variable,

        // **The declaration vocabulary, drawn as one colour.** The report asked for `constexpr`, `auto`, `decltype`,
        // `namespace`, `explicit` and `noexcept` to read like `typename` — the words that say what a declaration *is* or
        // how it may be used — and for `if`/`while`/`return` to stay ordinary keywords. The protocol has no type for this
        // family, so it is the custom one; a client maps it (the VS Code extension maps it to `keyword.operator.cast`,
        // the colour `static_cast` carries).
        CppTokenKind::ConstKeyword
        | CppTokenKind::ConstexprKeyword
        | CppTokenKind::ConstevalKeyword
        | CppTokenKind::ConstinitKeyword
        | CppTokenKind::VolatileKeyword
        | CppTokenKind::MutableKeyword
        | CppTokenKind::StaticKeyword
        | CppTokenKind::ExternKeyword
        | CppTokenKind::RegisterKeyword
        | CppTokenKind::ThreadLocalKeyword
        | CppTokenKind::InlineKeyword
        | CppTokenKind::VirtualKeyword
        | CppTokenKind::ExplicitKeyword
        | CppTokenKind::FriendKeyword
        | CppTokenKind::TypenameKeyword
        | CppTokenKind::AutoKeyword
        | CppTokenKind::DecltypeKeyword
        | CppTokenKind::NoexceptKeyword
        | CppTokenKind::NamespaceKeyword
        | CppTokenKind::ClassKeyword
        | CppTokenKind::StructKeyword
        | CppTokenKind::UnionKeyword
        | CppTokenKind::EnumKeyword
        | CppTokenKind::TemplateKeyword
        | CppTokenKind::TypedefKeyword
        | CppTokenKind::UsingKeyword
        | CppTokenKind::AlignasKeyword
        | CppTokenKind::AlignofKeyword => TypeKind::DeclarationKeyword,

        // **Control flow keeps the standard `keyword` colour** — `return`, `if`, `while`, `for`, `switch`, `break`,
        // `continue`, `goto`, `case`, `default`, `sizeof`, `new`, `delete`, `throw`, `try`, `catch`, `co_*` and the
        // `_cast`s: words about the statement being written, not about the declaration. `None` for a kind this list does
        // not name, and the caller decides.
        _ => return None,
    })
}

/// **Pass 3 — the Doxygen commands**, which the parser already reads and nothing was drawing.
///
/// ```cpp
/// /// @param x the x coordinate
/// /// ^^^^^^
/// ```
///
/// The grammar has had these since `docs.rs` was written: a `DocCommand` node with a `DocCommandName` token, and a
/// table of the commands Doxygen knows. **No consumer was reading them.** A doc comment is one colour to a
/// highlighter, so `@param` and the prose after it look the same, and the markers a reader scans a header's
/// documentation for are the ones that do not stand out.
///
/// # Why this is the server's and not the client's
///
/// A client could find `@word` in a comment with a regular expression, and that is the wrong place for it: which
/// comments *are* documentation (`///`, `/** */`, and not `//`), where a command ends and its argument begins, and
/// which words are commands at all rather than prose that happens to start with `@` — all of that is what the
/// parser decided, and re-deciding it in TypeScript would be a second implementation of a question this repository
/// has already answered once. The client's half is *how it looks*, which is a theme's business and is where the VS
/// Code extension remaps it.
///
/// The command's own token is the whole `@param` and not the `param` the parser stores: `DocCommandName` is the
/// name **without its introducer**, and the introducer is half of what a reader recognises.
///
/// **Read from the written text, because the rendering has none of it.** A comment is trivia, and the cook removes
/// trivia before the program is parsed — so this pass walked `view.root` and found no `DocCommand` node in any file,
/// ever: the doc grammar's own reading of a comment was reachable only from a parse of the *file*, and nothing asked
/// for one. Measured from an editor: `@param` in a `///` block was drawn as plain comment text.
///
/// The text is the file's, which is also the coordinate system a client paints in, so the offsets need no mapping.
/// A line scan rather than a parse: what has to be decided is which lines are documentation and where a command's
/// spelling ends, and both are line-shaped questions — a second parse of every file on every keystroke would be a
/// far higher price than the answer is worth.
fn push_doc_commands(builder: &mut Builder<'_>, view: Option<&FileView>) {
    let Some(view) = view else {
        return;
    };
    let source: &str = view.written_text().unwrap_or(&view.source);

    // **Where a documentation block is**, line by line: `///` and `//!` open one for their own line, `/**` and
    // `/*!` until their `*/`. A plain `//` or `/*` is a comment and not documentation, which is Doxygen's own rule.
    let mut in_a_block = false;
    let mut line_start = 0usize;
    for line in source.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let indentation = line.len() - trimmed.len();

        let is_a_documentation_line = if in_a_block {
            true
        } else {
            trimmed.starts_with("///")
                || trimmed.starts_with("//!")
                || trimmed.starts_with("/**")
                || trimmed.starts_with("/*!")
        };

        if is_a_documentation_line {
            // Every `@name` or `\name` on the line, introducer included.
            let bytes = line.as_bytes();
            let mut at = 0usize;
            while at < bytes.len() {
                if !matches!(bytes[at], b'@' | b'\\') {
                    at += 1;
                    continue;
                }
                let word_start = at;
                let mut word_end = at + 1;
                while word_end < bytes.len()
                    && (bytes[word_end].is_ascii_alphanumeric() || bytes[word_end] == b'_')
                {
                    word_end += 1;
                }
                // A name, and a command this parser knows: `@` in an e-mail address or a `\` in a path is not one.
                if word_end > word_start + 1 {
                    let name = &line[word_start + 1..word_end];
                    if command_kind(name).is_some() {
                        builder.push_range(
                            line_start + word_start,
                            line_start + word_end,
                            TypeKind::DocCommand,
                            Modifier::none(),
                        );
                    }
                }
                at = word_end.max(at + 1);
            }
        }

        // The block state for the next line, decided after this line was scanned.
        if in_a_block {
            if trimmed.contains("*/") {
                in_a_block = false;
            }
        } else if (trimmed.starts_with("/**") || trimmed.starts_with("/*!"))
            && !trimmed.contains("*/")
        {
            in_a_block = true;
        }

        let _ = indentation;
        line_start += line.len();
    }
}

/// **The two things this layer must decide that the analysis does not**, and they are both about the client.
///
/// Which kinds the client can draw is a capability, and a kind it cannot draw is not sent — its number would map to
/// nothing at the client's end. `None` for "it said nothing", in which case everything is sent: the protocol's own
/// note says a client may render fewer types than the server advertises, so answering with the full legend is
/// honest, while refusing to answer is not.
fn drawable_types(supported: Option<Vec<SemanticTokenType>>) -> Option<Vec<SemanticTokenType>> {
    match supported {
        Some(types) if !types.is_empty() => Some(types),
        _ => None,
    }
}

/// **The custom types this server draws that a client's own list cannot name.**
///
/// The capability list is the *standard* vocabulary: `namespace`, `type`, `regexp`, … — a client has no way to say
/// "and `formatSpecifier`", because the type is ours. A client that draws it anyway (through a theme mapping in its
/// extension) is one whose editor we recognise, and for that one the four format types are added to the list here.
///
/// Measured before this: the format pass fell back to `regexp` for every client, and the reader's report was
/// "格式部分的高亮太暗了…semantic token 标准里面没有提供合适的颜色". The custom types were always sent *first* —
/// [`Builder::push_range`] refused them for want of a name in this list, and `draw.rs`'s fallback then painted
/// `regexp`.
///
/// Only the four format types are added. `variableTemplate` is deliberately **not**: its fallback is `variable`,
/// which every theme colours, while a client that has no mapping for it would draw nothing at all.
fn extended_with_the_custom_types(
    drawable: Option<Vec<SemanticTokenType>>,
    client: context::ClientId,
) -> Option<Vec<SemanticTokenType>> {
    // `None` means "the client said nothing" — everything is sent already, custom types included.
    let mut drawable = drawable?;
    if !client.is_vscode() {
        return Some(drawable);
    }
    for kind in [
        TypeKind::FormatSpecifier,
        TypeKind::FormatArgument,
        TypeKind::FormatConversion,
        TypeKind::FormatEscape,
        // **And 	ypename**, because the VS Code client is the one that maps it: its extension declares the type and a
        // scope for it (semanticTokenScopes), which is how the word gets the static_cast colour a reader asked for.
        // A client that does not know the name never sees it: Builder::push_range refuses a kind outside this list, and
        // the pass falls back to modifier, then keyword.
        TypeKind::DeclarationKeyword,
    ] {
        let name = kind.to_semantic_token_type();
        if !drawable.contains(&name) {
            drawable.push(name);
        }
    }
    Some(drawable)
}

/// Whether the client can draw a token whose range spans lines, which the builder needs to split one for a client
/// that cannot. Read from the same capability block as [`drawable_types`], and `false` is the safe reading: a
/// split token is more tokens than necessary, while an unsplit one is a token the client draws wrongly.
fn multi_line_support(context: &ServerContextSnapshot) -> bool {
    context.lsp_features().supports_multiline_tokens()
}

pub async fn on_semantic_tokens(
    context: ServerContextSnapshot,
    params: SemanticTokensParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<SemanticTokensResult> {
    let uri = params.text_document.uri;
    // **Which kinds the client can draw**, read before the query so that the closure below is a plain function of
    // the session: the client's capabilities are not part of the analysis, and the legend they filter is fixed.
    let drawable = extended_with_the_custom_types(
        drawable_types(context.lsp_features().semantic_token_types()),
        context.lsp_features().client_id(),
    );
    let multi_line = multi_line_support(&context);

    // **The shared readiness contract, in its non-blocking form.** Semantic tokens have a protocol answer for "not
    // yet" — `null` — so this waits for nothing; it asks whether the file and its unconditional closure have
    // summaries, and returns the "ask again later" answer otherwise. The pump refreshes the client when it drains.
    if let Some(path) = uri_to_file_path(&uri) {
        let readiness = context
            .analysis()
            .wait_for_a_readable(
                &path,
                ReadPurpose::Semantic,
                std::time::Duration::ZERO,
                &cancel_token,
            )
            .await;
        if readiness == Readiness::NotReady {
            log::debug!(
                "no semantic tokens yet: the file or its closure has no summary (contract NotReady)"
            );
            return RequestOutcome::Missing;
        }
    }

    snapshot_query(context.analysis(), cancel_token, move |session| {
        let path = uri_to_file_path(&uri)?;
        let view = session.view_of_the_rendering_now(&path)?;
        let held = session.files().held(&view.path)?;

        // **No answer while the file's closure is still being read.** A name a header declares is classified
        // through the index, and before it has been read that name has no classification — so an answer now would
        // be a *shorter* list, which a client caches until the next edit. The protocol has a word for "ask again
        // later", and this is it: `null`.
        //
        // **The closure, not the direct includes.** `is_locally_ready` asks whether the file's own includes are
        // read — the question `catch_up` answers — and `std::endl` lives ten headers deeper than `<iostream>`, so a
        // request during startup passed that test and produced a file coloured almost entirely with the client's own
        // grammar: measured from an editor, `std::endl` was drawn as a variable at startup and as a function after
        // any edit. The refresh below is the other half — see `workspace/semanticTokens/refresh` in the idle loop.
        if !session.is_locally_ready(&view.path) || !session.is_closure_ready(&view.path) {
            log::debug!(
                "no semantic tokens yet: {} file(s) are queued, and a name in one of them would be uncoloured",
                session.pending()
            );
            return None;
        }

        // `classified_names` already answers in the file's coordinates (its rendered names are mapped, and the
        // written-token supplement is authored there); mapping them a second time shifted every name after a macro.
        let names: Vec<Name> = session.classified_names(&view);
        let written = session.written_file(&view.path);
        let written_tokens = written
            .as_ref()
            .map(|written| written.tokens.tokens.as_ref());

        // **The format strings of the file**, read from its own text — and only when a project has not turned every
        // family off, which is the one state in which the pass costs nothing at all.
        let formats = {
            let Some(config) = handlers::format::config_for(session) else {
                return Some(SemanticTokensResult::Tokens(SemanticTokens {
                    result_id: None,
                    data: encode_with_written(
                        held,
                        Some(&view),
                        &names,
                        &drawable,
                        multi_line,
                        &[],
                        written_tokens,
                    ),
                }));
            };
            if config.is_off() {
                Vec::new()
            } else {
                session.format_literals(&view, &config)
            }
        };

        let data = encode_with_written(
            held,
            Some(&view),
            &names,
            &drawable,
            multi_line,
            &formats,
            written_tokens,
        );
        Some(SemanticTokensResult::Tokens(SemanticTokens {
            result_id: None,
            data,
        }))
    })
    .await
}

pub struct SemanticTokenCapabilities;

impl RegisterCapabilities for SemanticTokenCapabilities {
    fn register_capabilities(
        server_capabilities: &mut ServerCapabilities,
        client: &ClientCapabilities,
    ) {
        // **Only if the client asks for the whole file, in the format this server speaks.** The protocol has a
        // second shape (a range at a time, and a `relative`/`delta` encoding) and this server implements neither:
        // advertising a provider for a request nobody will send, or in a format the client cannot read, is a
        // capability that lies.
        let semantic_tokens = client
            .text_document
            .as_ref()
            .and_then(|text_document| text_document.semantic_tokens.as_ref());

        let Some(semantic_tokens) = semantic_tokens else {
            return;
        };
        if semantic_tokens.requests.full.is_none() {
            return;
        }

        server_capabilities.semantic_tokens_provider = Some(
            SemanticTokensServerCapabilities::SemanticTokensOptions(SemanticTokensOptions {
                work_done_progress_options: Default::default(),
                legend: legend(),
                // No `range` provider: a range request would be the same walk over a slice, and the clients
                // that use it are also the ones that ask for the whole file.
                range: Some(false),
                full: Some(SemanticTokensFullOptions::Bool(true)),
            }),
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::context;
    use cpp_code_analysis::format;
    use cpp_code_analysis::semantic;

    /// **A name in a mem-initialiser is the field it initialises**, not a function.
    ///
    /// `LuaCodeFormat::LuaCodeFormat() : _support(false) { }` drew `_support` with `entity.name.function`: the initialiser
    /// list has the shape of a call, and the name was classified as one. What it names is the class's field.
    #[test]
    fn a_mem_initialiser_names_a_field() {
        let text = "\
class LuaCodeFormat {
public:
    LuaCodeFormat();
private:
    bool _support;
};
LuaCodeFormat::LuaCodeFormat()
    : _support(false) {
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let initialiser = text.find(": _support").expect("the initialiser") + ": ".len();
        assert_eq!(
            at_type.get(&initialiser),
            Some(&index_of(TypeKind::Property)),
            "the mem-initialiser names the class's field"
        );
    }
    use super::*;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };
    use cpp_parser::SourceRange;

    /// **A predefined macro is drawn as a macro** — `__LINE__`, `__FILE__`, `__DATE__`, `__TIME__`.
    ///
    /// No file declares them: the compiler does, and its `-dM` table does not print these four — measured,
    /// `g++ -dM -E -x c++ NUL` answers `#define __cplusplus 201703L` and none of them. The standard's own table in the
    /// session answers *values*, which these have none of (`__LINE__` is the line it stands on), so the classification
    /// walks a third list for them. Reported from an editor: `__LINE__ << __FILE__ << __DATE__ << __TIME__` arrived
    /// with no colour at all.
    ///
    /// Asserted on the encoded tokens rather than on `classified_names`, for the same reason as the test below: the
    /// wire is what a colour comes from.
    #[test]
    fn the_standards_position_dependent_macros_are_drawn_as_macros() {
        let text = "\
#include <cstdio>
void f() {
    std::printf(\"%d %s %s %s\", __LINE__, __FILE__, __DATE__, __TIME__);
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);

        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        for word in ["__LINE__", "__FILE__", "__DATE__", "__TIME__"] {
            let at = text[..text.find(word).expect("the fixture writes it")].len();
            assert_eq!(
                at_type.get(&at),
                Some(&index_of(TypeKind::Macro)),
                "`{word}` is a macro the compiler defines, so it is drawn as one"
            );
        }
    }

    /// **`std::endl` is a function**, not a variable — reported with a screenshot, where it was drawn as `end1`'s
    /// neighbour: `variable.other.unknown.endl` in the client's own grammar and a `variable` token from this server.
    ///
    /// `endl` is a function template in `<ostream>`, and `kind_of_index` maps `DeclKind::Function` with a scope to
    /// `Method` (a summary records the scope's *spelling*, not whether it is a class). This fixture is the smallest
    /// shape of it: a namespace-scope function named by a qualified expression.
    #[test]
    fn a_qualified_function_is_drawn_as_a_function() {
        let text = "\
namespace std {
    struct Out { Out& operator<<(Out& (*f)(Out&)); };
    Out& endl(Out&);
    extern Out cout;
}
void f() { std::cout << std::endl; }
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let at = text.rfind("std::endl").expect("the fixture") + "std::".len();
        // **Function, or method — not a variable.** Which of the two a *namespace* function gets is a judgement the
        // classifier makes from what a summary can see (a scope's spelling, not whether it is a class), and both say
        // "this is called". The defect this guards is the third possibility.
        assert!(
            matches!(
                at_type.get(&at),
                Some(&kind) if kind == index_of(TypeKind::Function)
                    || kind == index_of(TypeKind::Method)
            ),
            "a called name is a function, not a variable: {:?}",
            at_type.get(&at)
        );
    }

    /// **A macro from a header is a macro**, and the index's declaration of the same spelling does not win.
    ///
    /// Reported from an editor with a screenshot: `CP_UTF8` — a `#define` in `<windows.h>`, behind a conditional —
    /// was described by the hover as *a macro whose `#define` is inside a conditional block* while the semantic token
    /// said `variable`. One name, two colours, from two layers that disagreed: the macro was only consulted when the
    /// index had nothing to say, and the index had something.
    ///
    /// The rule is the one the file's own `#define`s always had (step 2 of the classifier): the preprocessor sees
    /// text, so a name that is a macro in force **is** the macro to a reader.
    #[test]
    fn a_macro_from_a_header_is_drawn_as_a_macro() {
        // **A declaration of the same spelling, on purpose.** The defect was a disagreement between two layers, and
        // one layer needs something to disagree *with*: this enumerator is what the index answers for `CP_UTF8`, and
        // the macro has to win.
        let header = "#ifndef CP_UTF8\n\
                      #define CP_UTF8 65001\n\
                      #endif\n\
                      namespace page { enum Codepage { CP_UTF8 = 65001 }; }\n";
        let text = "#include \"h.h\"\nunsigned page = CP_UTF8;\n";
        let files = MemoryFiles::new()
            .with_file("/p/h.h", header)
            .with_file("/p/a.cpp", text);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([
            std::path::PathBuf::from("/p/a.cpp"),
            std::path::PathBuf::from("/p/h.h"),
        ]);
        session.load("/p/a.cpp");
        session.want_cooked_reading(std::path::Path::new("/p/a.cpp"));
        session.index_everything();

        let path = std::path::PathBuf::from("/p/a.cpp");
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let at = text
            .rfind("CP_UTF8")
            .expect("the fixture writes it once as a use");
        assert_eq!(
            at_type.get(&at),
            Some(&index_of(TypeKind::Macro)),
            "the macro in force is what the reader sees, not a declaration that shares the spelling"
        );
    }

    /// **A concept's parameter is a type parameter inside its own constraint** — reported with a screenshot:
    /// `template <typename T> concept Number = std::integral<T> || std::floating_point<T>;` drew nothing on the `T`s
    /// inside the constraint, and the client's own grammar drew the `>` as a comparison operator.
    ///
    /// The parse is right (the fixture's `T` sits in `TemplateArgumentList > TemplateArgument > TypeId`), so what is
    /// asked here is the *classification*: the `template <typename T>` header binds `T` in a parameter scope, and that
    /// scope has to cover the `= …` constraint as well as the declaration it heads.
    #[test]
    fn a_concepts_parameter_is_a_type_parameter_inside_its_constraint() {
        let text = "\
template <typename T>
concept Number = std::integral<T> || std::floating_point<T>;
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        for word in ["std::integral<T>", "std::floating_point<T>"] {
            let at = text[..text.find(word).expect("the fixture writes it")].len() + word.len() - 2;
            assert_eq!(
                at_type.get(&at),
                Some(&index_of(TypeKind::TypeParameter)),
                "the `T` in `{word}` is the concept's own parameter"
            );
        }
    }

    /// **The four cast operators are keywords**, and they were the one word in the line a client could not colour.
    ///
    /// Reported from an editor with a screenshot: `static_cast<std::size_t>(index)` arrived with a colour on every
    /// name and none on `static_cast`. The lexer has a kind for each of the four (`CppTokenKind::StaticCastKeyword`
    /// and its three siblings), and `cpp_parser::is_keyword` did not list them — so this pass, which colours by
    /// *kind* and only falls back to text for the lexer's contextual keywords, skipped them entirely. The client's own
    /// TextMate grammar does not know them either, which is why nothing at all was drawn.
    #[test]
    fn the_cast_operators_are_drawn_as_keywords() {
        let text = "\
void f(int index, int* p) {
    auto a = static_cast<unsigned>(index);
    auto b = dynamic_cast<void*>(p);
    auto c = const_cast<int*>(p);
    auto d = reinterpret_cast<char*>(p);
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        for word in [
            "static_cast",
            "dynamic_cast",
            "const_cast",
            "reinterpret_cast",
        ] {
            let at = text[..text.find(word).expect("the fixture writes it")].len();
            assert_eq!(
                at_type.get(&at),
                Some(&index_of(TypeKind::Keyword)),
                "`{word}` is a keyword token, so it is drawn as one"
            );
        }
    }

    /// **A template parameter is a `typeParameter`, and a variable template is a `variableTemplate`.**
    ///
    /// Two questions asked from an editor, and both are about what the *server* sends rather than about colour:
    ///
    /// * *"some template parameters are not a reasonable colour"* — a parameter is not a type, and a theme draws
    ///   `typeParameter` separately for exactly that reason: `template <class T>` names a parameter, and drawing it
    ///   as `int` is what `entity.name.type.cpp` means.
    /// * *"is a variable template a type's colour or a variable's?"* — this server first answered **a variable's**,
    ///   on the argument that `is_assignable_v` is a variable and the `template <…>` header changes only how it is
    ///   written. A reader disagreed with the consequence: the bare name of a variable template is **not a value**
    ///   (`is_assignable_v<A, B>` is), so drawing it exactly like a `constexpr bool` says it can be used as one.
    ///
    /// The protocol has no such type, so this is the one place the legend carries a **custom** name —
    /// `variableTemplate` — and the pass falls back to `variable` for a client that does not advertise it, which is
    /// the second half of this test.
    ///
    /// Asserted on the encoded tokens rather than on `classified_names`, because the wire is what a colour comes
    /// from and a mapping in between could still lose it.
    #[test]
    fn a_template_parameter_is_a_type_parameter_and_a_variable_template_is_a_variable_template() {
        let text = "\
template <class T>
constexpr bool is_trivially_destructible_v = __is_trivially_destructible(T);

template <class To, class From>
constexpr bool is_assignable_v = __is_assignable(To, From);
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);

        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        for (word, expected, why) in [
            (
                "T",
                TypeKind::TypeParameter,
                "a template parameter is not a type",
            ),
            ("To", TypeKind::TypeParameter, "and neither is this one"),
            ("From", TypeKind::TypeParameter, "nor this"),
            (
                "is_trivially_destructible_v",
                TypeKind::VariableTemplate,
                "a variable template names a family of values, not one",
            ),
            (
                "is_assignable_v",
                TypeKind::VariableTemplate,
                "and so does this one",
            ),
        ] {
            let at = text[..text.find(word).expect("the fixture writes it")].len();
            assert_eq!(
                at_type.get(&at),
                Some(&index_of(expected)),
                "`{word}`: {why}"
            );
        }

        // **A client that does not advertise the custom type gets `variable`** — the same colour it had before the
        // type existed, rather than no token at all (which would take away the grammar's colour too).
        let standard = Some(vec![
            SemanticTokenType::VARIABLE,
            SemanticTokenType::TYPE_PARAMETER,
        ]);
        let fallback = by_offset(
            text,
            &encode(file, Some(&view), &names, &standard, false, &[]),
        );
        let at = text[..text
            .find("is_trivially_destructible_v")
            .expect("the fixture writes it")]
            .len();
        assert_eq!(
            fallback.get(&at),
            Some(&index_of(TypeKind::Variable)),
            "a client that cannot draw `variableTemplate` is answered with `variable`"
        );

        // **The uses inside a macro's argument list are coloured too, and that used to be a recorded defect.**
        // Measured before the parameter scope's range was fixed: `T` in `__is_trivially_destructible(T)` got no token,
        // because `scope_at` answers the innermost scope whose *range* contains the offset, and the parameters scope
        // was created over `template <class T>` alone — so the parameter was invisible past the `>` of its own list.
        // A client drew the declaration as a `typeParameter` and the use by whatever TextMate guessed: one name in
        // two colours. It is one colour now, and the assertion below states it rather than excusing it.
        assert_eq!(
            at_type.get(&text.find("T>").expect("the fixture writes it")),
            Some(&index_of(TypeKind::TypeParameter)),
            "the declaration is a template parameter"
        );
        let in_the_macro = text.rfind("(T)").expect("the fixture writes it") + 1;
        assert_eq!(
            at_type.get(&in_the_macro),
            Some(&index_of(TypeKind::TypeParameter)),
            "and a use of it inside a macro's argument list is the same parameter"
        );
    }

    /// **Tokens from a macro body do not paint over the invocation.** The span map reports them at the call site,
    /// so placing them by the *reported* range put a namespace token from `n::value` over the first letters of
    /// `SHOW(1)` — the gradient a reader saw on `TEST_CPP_LOG`. Only the written invocation is placed; a macro
    /// argument is still written in this file and keeps its own range.
    #[test]
    fn a_macro_bodys_tokens_are_not_painted_over_the_invocation() {
        let text = "\
#define SHOW(x) n::value
namespace n {
int value = 1;
}
int f() { return SHOW(1); }
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);
        let invocation = text.find("SHOW(1)").expect("the invocation");

        assert_eq!(
            at_type.get(&invocation),
            Some(&index_of(TypeKind::Macro)),
            "the invocation itself is the macro"
        );
        for inside in invocation + 1..invocation + "SHOW".len() {
            assert_eq!(
                at_type.get(&inside),
                None,
                "the expansion does not claim part of the invocation: {tokens:?}"
            );
        }
    }

    /// **A predefined macro named in a comment is still a comment.** Searching the file's text for `__LINE__` and
    /// friends and translating the hit back through the rendering put a macro token over the function defined below
    /// the comment — the gradient a reader saw on `predefined`. The written token stream knows a comment from an
    /// identifier, and the body use still gets its macro token at its own spelling.
    #[test]
    fn a_predefined_macro_in_a_comment_does_not_colour_the_function_below() {
        let text = "\
// The predefined macros: `__LINE__`, `__FILE__`, `__DATE__`, `__TIME__`.
int predefined() { return __LINE__; }
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);
        let function = text.find("int predefined").expect("the function") + "int ".len();

        assert_eq!(
            at_type.get(&function),
            Some(&index_of(TypeKind::Function)),
            "the function definition is a function, not a macro"
        );
        for inside in function + 1..function + "predefined".len() {
            assert_eq!(
                at_type.get(&inside),
                None,
                "no comment macro token overlaps the function: {tokens:?}"
            );
        }
        let use_at = text.rfind("__LINE__").expect("the body use");
        assert_eq!(
            at_type.get(&use_at),
            Some(&index_of(TypeKind::Macro)),
            "the use in the body is still a macro"
        );
    }

    /// **The keyword pass can use the session's cached written tokens** instead of lexing the file again, and sends
    /// exactly the same token stream.
    #[test]
    fn the_cached_written_tokens_produce_the_same_keyword_tokens() {
        let text = "int value = 0;\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let written = session.written_file(&path).expect("the written tokens");
        let cached = encode_with_written(
            file,
            Some(&view),
            &names,
            &None,
            false,
            &[],
            Some(written.tokens.tokens.as_ref()),
        );
        assert_eq!(cached, encode(file, Some(&view), &names, &None, false, &[]));
    }

    /// **Both `template`s of a template template parameter are keywords**, and the first version sent neither.
    ///
    /// Reported from an editor with the hover on the second one: *"template has no semantic token"*, and VS Code showed
    /// the TextMate scope instead of a token type. The keyword pass asks `is_keyword`, which does hold
    /// `TemplateKeyword`; the token that arrives from the **parser** is what the test pins, because a `template` the
    /// grammar consumed as part of a template parameter list is still a keyword to a reader.
    #[test]
    fn the_template_keyword_is_a_keyword_in_both_positions() {
        let text = "\
template <template <typename, typename> class Container, typename T>
using ContainerOf = Container<int, int>;
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = by_offset(text, &encode(file, Some(&view), &names, &None, false, &[]));

        let outer = text.find("template").expect("the fixture writes it");
        assert_eq!(
            tokens.get(&outer),
            Some(&index_of(TypeKind::DeclarationKeyword)),
            "the declaration's own `template` is a declaration keyword"
        );

        let inner = text[outer + 1..]
            .find("template")
            .map(|at| at + outer + 1)
            .expect("the fixture writes a template template parameter");
        assert_eq!(
            tokens.get(&inner),
            Some(&index_of(TypeKind::DeclarationKeyword)),
            "the template template parameter's `template` too"
        );
    }

    fn a_held_file(text: &str) -> (Session<MemoryFiles>, std::path::PathBuf) {
        let files = MemoryFiles::new().with_file("/p/a.cpp", text);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([std::path::PathBuf::from("/p/a.cpp")]);
        session.load("/p/a.cpp");
        session.index_everything();
        (session, std::path::PathBuf::from("/p/a.cpp"))
    }

    /// **A member of a struct is a property, not a type.** Reported from an editor on Lua 5.5.0's `ldebug.c`: the
    /// semantic-token inspector showed `previous` in `ci->previous` as `type` (`entity.name.type`), where a reader
    /// means the field. `member_kinds` answers a member access from the member's own fact — its `DeclKind` — and a
    /// variable declaration is not a type.
    ///
    /// Measured through the encoder here, so the assertion is about the colour a client draws rather than about the
    /// analysis's vocabulary alone.
    #[test]
    fn a_structs_field_is_a_property() {
        let text = "\
struct CallInfo {
    struct CallInfo *previous;
    int status;
};

int f(CallInfo *ci) {
    return ci->previous != 0 && ci->status == 0;
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let a_property = index_of(TypeKind::Property);
        let a_type = index_of(TypeKind::Type);
        for field in ["previous", "status"] {
            let at = text.find(&format!("ci->{field}")).expect("the fixture") + "ci->".len();
            assert_eq!(
                at_type.get(&at),
                Some(&a_property),
                "`{field}` is a field of `CallInfo`"
            );
            assert_ne!(at_type.get(&at), Some(&a_type), "and not a type");
        }
    }
    /// **Every token the encoding sends, by absolute offset** — decoding the walk the way a client does.
    ///
    /// The deltas are relative, so a test that read them directly would be asserting about arithmetic rather than
    /// about colour. This rebuilds absolute positions from the line starts, which is what a client does with them.
    ///
    /// **The column is UTF-16 code units and the key is bytes**, so the two are not the same number: a line with `值`
    /// in it is three bytes per unit, and keying the byte offset of the line's start with the protocol's column put
    /// every token on that line at the wrong key. That was invisible for as long as every fixture was ASCII — the
    /// format-string fixture is the first one that is not, and it found this.
    fn by_offset(text: &str, tokens: &[SemanticToken]) -> std::collections::HashMap<usize, u32> {
        let mut line_starts = vec![0usize];
        for (at, ch) in text.char_indices() {
            if ch == '\n' {
                line_starts.push(at + 1);
            }
        }

        let mut out = std::collections::HashMap::new();
        let mut line = 0usize;
        let mut character = 0u32;
        for token in tokens {
            line += token.delta_line as usize;
            character = if token.delta_line == 0 {
                character + token.delta_start
            } else {
                token.delta_start
            };
            let Some(&line_start) = line_starts.get(line) else {
                continue;
            };
            let line_end = line_starts
                .get(line + 1)
                .copied()
                .unwrap_or(text.len())
                .min(text.len());
            let column = text
                .get(line_start..line_end)
                .map(|body| {
                    let mut utf16 = 0u32;
                    let mut bytes = 0usize;
                    for ch in body.chars() {
                        if utf16 >= character {
                            break;
                        }
                        utf16 += ch.len_utf16() as u32;
                        bytes += ch.len_utf8();
                    }
                    bytes
                })
                .unwrap_or(0);
            out.insert(line_start + column, token.token_type);
        }
        out
    }

    /// **The reported file: a constructor is the class's name, and `requires` is a keyword.**
    ///
    /// Reported from an editor, on the `ExpectedVoid` class: the constructors were drawn as `method` — which VS Code
    /// spells `entity.name.function.member`, the colour of a member function — and `requires` was not drawn at all.
    ///
    /// # Why the constructors were methods
    ///
    /// A constructor and a member function are spelled the same way, and the only thing that separates them is that
    /// a constructor's name is its class's — which `sema::scopes`' `function_binding_kind` cannot know while the
    /// class is still being built, and says so in its own note. So every constructor arrived as `BindingKind::Function`
    /// and was coloured as one. The class's name is known once its body has been read, and that is where the kind is
    /// corrected now.
    ///
    /// # Why the parameter's type was one too
    ///
    /// `ExpectedVoid(const ExpectedVoid& other)` writes the class name a second time, and a *use* of that spelling
    /// resolves through the scope chain to whichever binding is nearest — which was the constructor. The two
    /// positions are one question, and answering the first answers both.
    ///
    /// # `requires`
    ///
    /// It is a **contextual** keyword: `int requires;` is a legal declaration, so the lexer leaves it an identifier
    /// and the grammar matches it by text — the same position `final` and `override` are in. A highlighter wants the
    /// reader's answer rather than the grammar's, so it is recognised by text here and sent as a keyword.
    #[test]
    fn a_constructors_name_is_a_type_and_requires_is_a_keyword() {
        let text = "template <class Err>\n\
                    class ExpectedVoid {\n\
                    public:\n\
                    \x20   constexpr ExpectedVoid() {}\n\
                    \x20   ExpectedVoid(const ExpectedVoid& other) = delete;\n\
                    \x20   constexpr ~ExpectedVoid() requires is_trivially_destructible_v<Err> = default;\n\
                    };\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let a_type = index_of(TypeKind::Type);
        let a_keyword = index_of(TypeKind::Keyword);
        let a_parameter = index_of(TypeKind::Parameter);
        let a_type_parameter = index_of(TypeKind::TypeParameter);

        // **Every occurrence of the class's name**, including the three that are constructors and destructors and
        // the one that is a parameter's type. `match_indices` rather than `find`, because the whole point of this
        // test is that the *same* spelling is one colour wherever it appears.
        let written: Vec<usize> = text
            .match_indices("ExpectedVoid")
            .map(|(at, _)| at)
            .collect();
        assert_eq!(
            written.len(),
            5,
            "the class name, three constructors/destructors, and the parameter's type: {written:?}"
        );
        for at in written {
            assert_eq!(
                at_type.get(&at),
                Some(&a_type),
                "`ExpectedVoid` at {at} is the class's name — a constructor and a parameter's type are the class too"
            );
        }

        // The parameter *name* is a parameter, which is a different token from its type.
        let other = text.find("other").expect("the fixture names it");
        assert_eq!(
            at_type.get(&other),
            Some(&a_parameter),
            "the parameter's own name is a parameter"
        );

        // The template parameter, which was already right and must stay so.
        assert_eq!(
            at_type.get(&text.find("Err").expect("the fixture names it")),
            Some(&a_type_parameter)
        );

        // **`requires`**, which is the word a C++20 reader scans for and which arrived uncoloured.
        let requires = text.find("requires").expect("the fixture writes it");
        assert_eq!(
            at_type.get(&requires),
            Some(&a_keyword),
            "`requires` is a keyword to a reader even though the lexer leaves it an identifier"
        );
    }

    /// **`concept`, and the concept's own name.**
    ///
    /// The other half of "concept 系列关键词". `concept` is a contextual keyword for the same reason `requires` is, and
    /// is sent as a keyword for the same reason — a reader scanning a constraints header is looking for it.
    ///
    /// The name it introduces is the part that is *not* a keyword, and it is the part a theme distinguishes: a concept
    /// is a type-level entity, and VS Code's own grammar (`source.cpp`, the C++20 rules) tags `concept` as
    /// `storage.type` and the name after it as `entity.name.type`. That is what this asks: the word is a keyword, the
    /// name it declares is a type — and the name's declaration is the one place the parser and the scope tree already
    /// agree about it.
    #[test]
    fn a_concept_is_a_keyword_and_its_name_is_a_type() {
        // **A real newline.** The first version of this wrote `"…>\nconcept …"` in an ordinary string literal, where
        // `\n` is two characters and not a line break — so the whole thing was one line, the parser recovered by
        // nesting the concept inside the `TemplateDecl`, and the test was asking about a file nobody would write.
        let text = "template <class T>\nconcept UnaryCopyable = requires(T t) { t.f(); };\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let a_keyword = index_of(TypeKind::Keyword);
        let a_type = index_of(TypeKind::Type);

        assert_eq!(
            at_type.get(&text.find("concept").expect("the fixture writes it")),
            Some(&a_keyword),
            "`concept` introduces a concept, it is not one"
        );

        // **The name it declares.** What this colours is whatever a theme draws an entity name with; the assertion is
        // that the analysis has an opinion at all, because "no token" is the client's own TextMate colour and that is
        // what the report was about.
        assert_eq!(
            at_type.get(&text.find("UnaryCopyable").expect("the fixture writes it")),
            Some(&a_type),
            "the name a `concept` declares is the concept, and a theme colours that as a type"
        );

        // And `requires` again, in the position it most often appears.
        assert_eq!(
            at_type.get(&text.find("requires").expect("the fixture writes it")),
            Some(&a_keyword)
        );
    }

    fn name(start: usize, length: usize, kind: NameKind, declaration: bool) -> Name {
        Name {
            range: SourceRange::new(start, length),
            kind,
            declaration,
            // Empty: this helper builds a name with **no modifier**, which is the shape the encoder's own tests ask
            // about. The modifier half is checked by the tests that go through `Session::classified_names`.
            modifiers: Vec::new(),
            provenance: semantic::Provenance::DeclaredHere,
        }
    }

    /// **The walk, on tokens that straddle lines.** The deltas are relative — to the previous token on the same
    /// line, and to the line's start on a new one — so a client reconstructing positions from them is the only
    /// check that matters, and it is done here by rebuilding the absolute positions.
    #[test]
    fn the_encoding_is_a_walk_a_client_can_rebuild() {
        let text = "int alpha;\nint beta;\n    int gamma;\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        // The offsets come from the text rather than from arithmetic: a hand-counted offset is a test that fails
        // when the fixture changes by one space, and the failure says nothing about the encoding.
        let at = |spelling: &str| {
            let start = text.find(spelling).expect("the fixture writes it");
            name(start, spelling.len(), NameKind::Variable, true)
        };
        let names = vec![at("alpha"), at("beta"), at("gamma")];
        let tokens = encode(file, None, &names, &None, false, &[]);

        let mut line = 0u32;
        let mut character = 0u32;
        let rebuilt: Vec<(u32, u32, u32)> = tokens
            .iter()
            .map(|token| {
                if token.delta_line == 0 {
                    character += token.delta_start;
                } else {
                    line += token.delta_line;
                    character = token.delta_start;
                }
                (line, character, token.length)
            })
            .collect();

        assert_eq!(
            rebuilt,
            vec![(0, 4, 5), (1, 4, 4), (2, 8, 5)],
            "the client's own reconstruction: {tokens:?}"
        );
        assert!(
            tokens
                .iter()
                .all(|token| token.token_type == index_of(TypeKind::Variable)),
            "every one is a variable"
        );
        assert!(
            tokens.iter().all(|token| token.token_modifiers_bitset == 1),
            "and a declaration"
        );
    }

    /// A kind the client cannot draw is left out — and leaving it out must not disturb the walk for the tokens
    /// around it, which is the trap: the skipped token's position is what the next delta would have been measured
    /// against.
    #[test]
    fn a_kind_the_client_cannot_draw_is_skipped_without_moving_the_others() {
        let text = "int alpha;\nnamespace ns { }\nint beta;\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let variables = || {
            ["alpha", "beta"].map(|spelling| {
                let start = text.find(spelling).expect("the fixture writes it");
                name(start, spelling.len(), NameKind::Variable, true)
            })
        };
        let namespace = {
            let start = text.find("namespace").expect("the fixture writes it");
            name(start, "namespace".len(), NameKind::Namespace, true)
        };

        let mut names = variables().to_vec();
        names.insert(1, namespace);

        // With everything drawable: three tokens.
        assert_eq!(encode(file, None, &names, &None, false, &[]).len(), 3);

        // With namespaces unsupported: two, and the second variable's delta is measured from the *first variable*
        // — the skipped token is not a step in the walk.
        let drawable = Some(vec![SemanticTokenType::VARIABLE]);
        let tokens = encode(file, None, &names, &drawable, false, &[]);
        assert_eq!(tokens.len(), 2);
        assert_eq!((tokens[0].delta_line, tokens[0].delta_start), (0, 4));
        assert_eq!(
            (tokens[1].delta_line, tokens[1].delta_start),
            (2, 4),
            "the namespace's token is not a step: {tokens:?}"
        );
    }

    /// **A field a client cannot draw as a `property` is still a variable.**
    ///
    /// `property` is one of the protocol's standard token types and still not a universal one: measured over stdio
    /// (`handshake.rs`'s `semantic_colours_are_the_kinds_the_declarations_have`), a client advertising
    /// `… "method", "variable", "parameter", "macro"` was sent the field `size` as `property` and drew **nothing**
    /// for it. A field is a variable that is a member, so a client without the finer kind gets `variable` — the same
    /// rule `variableTemplate` already follows one row further down the table.
    #[test]
    fn a_field_a_client_cannot_draw_as_a_property_is_drawn_as_a_variable() {
        let text = "struct Widget { int size; };\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let start = text.find("size").expect("the fixture writes it");
        let names = vec![name(start, "size".len(), NameKind::Property, true)];

        // A client that lists `property` is sent it.
        let full = Some(vec![
            SemanticTokenType::PROPERTY,
            SemanticTokenType::VARIABLE,
        ]);
        let tokens = encode(file, None, &names, &full, false, &[]);
        assert_eq!(
            tokens.len(),
            1,
            "the field is drawn as the finer kind: {tokens:?}"
        );
        assert_eq!(tokens[0].token_type, index_of(TypeKind::Property));

        // One that does not is sent `variable`, which is the same field one step coarser.
        let coarse = Some(vec![SemanticTokenType::VARIABLE]);
        let tokens = encode(file, None, &names, &coarse, false, &[]);
        assert_eq!(
            tokens.len(),
            1,
            "the field is not dropped for a client that cannot draw `property`: {tokens:?}"
        );
        assert_eq!(tokens[0].token_type, index_of(TypeKind::Variable));
    }

    /// A token whose position the file cannot place is dropped rather than guessed — and the walk stays valid for
    /// everything after it.
    #[test]
    fn a_token_past_the_end_of_the_file_is_dropped() {
        let text = "int alpha;\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let names = vec![
            name(4, 5, NameKind::Variable, true),
            name(text.len() + 40, 4, NameKind::Variable, true),
        ];

        assert_eq!(encode(file, None, &names, &None, false, &[]).len(), 1);
    }

    /// **The advertised legend and the numbers in an answer are one list**, and this is the assertion that keeps
    /// them so.
    ///
    /// The correction `emmylua_ls` makes and this now follows: a number is a **property of the type**
    /// ([`TypeKind::to_u32`]) and the legend is built from the same list ([`Builder::legend`]), so the two cannot
    /// drift. It used to be a hand-written `index` beside a hand-written list, with this test as the only thing
    /// holding them together — which is a bug waiting for the day someone adds a type and forgets the number. Now
    /// the property is structural and the test states it rather than enforcing it.
    #[test]
    fn the_advertised_legend_is_the_list_the_numbers_index() {
        let advertised = legend();

        // Every type the encoder can send is advertised, **at its own number** — the whole invariant, in one loop.
        for kind in TypeKind::ALL {
            let position = kind.to_u32() as usize;
            assert!(
                position < advertised.token_types.len(),
                "{kind:?} is numbered {position}, past the legend's {} entries",
                advertised.token_types.len()
            );
            assert_eq!(
                advertised.token_types[position],
                kind.to_semantic_token_type(),
                "the type at {position} is the one that number means"
            );
        }
        assert_eq!(advertised.token_types.len(), TypeKind::ALL.len());

        // The same for the modifiers: the bit a claim sets has to index the modifier the client was told about.
        assert_eq!(advertised.token_modifiers, Modifier::all_modifiers());
        assert_eq!(advertised.token_modifiers.len(), Modifier::ALL.len());

        // **Every kind the analysis can produce has somewhere to be drawn.** A kind with no `TypeKind` is a name
        // the analysis resolved and this layer silently drops, which is the failure this list exists to catch.
        for kind in [
            NameKind::Namespace,
            NameKind::Type,
            NameKind::TypeParameter,
            NameKind::EnumMember,
            NameKind::Function,
            NameKind::Method,
            NameKind::Variable,
            NameKind::Parameter,
            NameKind::Macro,
        ] {
            assert!(
                type_of_a_name_kind(kind).is_some(),
                "{kind:?} is classified by the analysis and has no colour"
            );
        }
    }

    /// **The two invariants a client cannot recover from**, asserted on a real file rather than argued for.
    ///
    /// Every token must be **in order** and **non-overlapping**. A client rebuilds absolute positions from the
    /// deltas alone, so one token out of order does not shift that token — it shifts *every token after it*, and
    /// the whole file's colours move. An overlap is the same failure with a different cause.
    ///
    /// This was the reason the builder exists (see its module documentation): the rule used to be enforced by a
    /// hand-written scan at each call site, which is one place to get it wrong per caller. Now the builder decides
    /// it — first claim wins — and this test asks the *answer* rather than any one caller, so it covers a caller
    /// that does not exist yet.
    #[test]
    fn every_answer_is_ordered_and_non_overlapping() {
        // A file with the collisions that make the rule hard: `operator` is a keyword that begins the name
        // `operator+`, `struct` is a keyword immediately before the type it introduces, and a parameter's type and
        // its name are two tokens written next to each other.
        let text = "struct Widget { int size; };\n\
                    Widget operator+(const Widget& left, const Widget& right);\n\
                    int f(Widget& w) { return w.size; }\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);

        assert!(!tokens.is_empty(), "the fixture must produce tokens");

        let mut line = 0u32;
        let mut character = 0u32;
        let mut previous_end: Option<(u32, u32)> = None;
        for (at, token) in tokens.iter().enumerate() {
            line += token.delta_line;
            character = if token.delta_line == 0 {
                character + token.delta_start
            } else {
                token.delta_start
            };

            assert!(
                token.length > 0,
                "token {at} has no length, which the protocol does not allow: {token:?}"
            );
            assert!(
                token.token_type < TypeKind::ALL.len() as u32,
                "token {at} names a type past the legend: {token:?}"
            );

            if let Some((previous_line, previous_column)) = previous_end {
                let ordered =
                    line > previous_line || (line == previous_line && character >= previous_column);
                assert!(
                    ordered,
                    "token {at} at {line}:{character} comes before the previous one ends at \
                     {previous_line}:{previous_column}"
                );
            }

            previous_end = Some((line, character + token.length));
        }
    }

    /// **A token that spans lines is split for a client that cannot draw one, and sent whole to a client that can.**
    ///
    /// The protocol has no way to say "this continues below", so a client without `multilineTokenSupport` would
    /// draw a spanning token as a run of characters on the wrong line. `emmylua_ls` splits it into one token per
    /// line — the first from its column to the end of that line, the last from the start of its line — and this
    /// follows, with the line's real length taken from the file's own index.
    ///
    /// A **raw string** is the fixture because that is what spans lines in C++ and is one token: a comment or a
    /// string literal written across several lines. Block comments are how a reader most often meets this, and a
    /// block comment is not a semantic token here — so the fixture is a string, which the analysis does not
    /// classify either… which is why this test drives the builder **directly** rather than through `encode`: what
    /// is under test is the split, and a claim is the only input it needs.
    #[test]
    fn a_spanning_token_is_split_for_a_client_that_cannot_draw_one() {
        // Three lines, counted from the file's start: `/* one` is line 1, `two` is 2, `three */` is 3.
        let text = "int a;\n/* one\ntwo\nthree */\nint b;\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let start = text.find("/*").expect("the fixture writes it");
        let end = text.find("*/").expect("the fixture writes it") + 2;

        // **Sent whole** to a client that can draw one: one token, beginning on the comment's own line.
        let mut whole = Builder::new(file, None, true);
        assert!(whole.push_range(start, end, TypeKind::Property, Modifier::none()));
        let whole = whole.build();
        assert_eq!(whole.len(), 1, "one claim, one token: {whole:?}");
        assert_eq!(
            whole[0].delta_line, 1,
            "the comment begins on the second line of the file: {whole:?}"
        );

        // **Split** for a client that cannot: one token per line it covers, which is three.
        let mut split = Builder::new(file, None, false);
        assert!(split.push_range(start, end, TypeKind::Property, Modifier::none()));
        let split = split.build();
        assert_eq!(
            split.len(),
            3,
            "the comment covers three lines and each gets its own token: {split:?}"
        );

        assert_eq!(
            (split[0].delta_line, split[0].delta_start),
            (1, 0),
            "the first piece is where the claim begins"
        );
        for (at, token) in split.iter().enumerate().skip(1) {
            assert_eq!(
                (token.delta_line, token.delta_start),
                (1, 0),
                "piece {at} begins at the start of the next line"
            );
        }

        // **The middle lines are whole lines and the first is not.** `/* one` is the comment's first six columns,
        // `two` is that whole line, and `three */` ends at column 8 — the pieces are the *lines*, not the token's
        // columns repeated on each of them, which is the shape a naive split gets wrong.
        assert_eq!(split[0].length, 6, "`/* one` is six columns");
        assert_eq!(split[1].length, 3, "`two` is the whole of its line");
        assert_eq!(split[2].length, 8, "`three */` ends at column 8");
    }

    /// **A Doxygen command is drawn, and the introducer is part of it.**
    ///
    /// The parser has read these since `docs.rs` was written — a `DocCommand` node with a `DocCommandName` token and a
    /// table of the commands Doxygen knows — and **no consumer was reading them**, so a doc comment was one colour to
    /// a highlighter and the markers a reader scans a header for did not stand out.
    ///
    /// The token is the whole `@param` and not the `param` the parser stores: `DocCommandName` is the name **without
    /// its introducer**, and the introducer is half of what a reader recognises. Both spellings are written here,
    /// because Doxygen takes both and a highlighter that knew only `@` would leave every `\param` in a real header
    /// undrawn.
    #[test]
    fn a_doxygen_command_is_drawn_with_its_introducer() {
        let text = "/// @brief The width.\n\
                    /// @param x the x coordinate\n\
                    /// \\returns the width\n\
                    int width(int x);\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let a_command = index_of(TypeKind::DocCommand);

        // **Found by `find`, and the `@` is asserted to be inside the span.** The first version of this test looked
        // up the offset of `param` — the *name*, which is what the parser stores — and would have passed on a token
        // that began there and left the `@` uncoloured, which is the half a reader actually sees.
        for introducer in ["@brief", "@param", "\\returns"] {
            let at = text.find(introducer).expect("the fixture writes it");
            assert_eq!(
                at_type.get(&at),
                Some(&a_command),
                "`{introducer}` is a command, introducer and all: {at_type:?}"
            );

            // And the whole of it, not just its first character.
            let after = at + introducer.len();
            assert!(
                at_type.get(&after).is_none_or(|kind| *kind != a_command),
                "the command's token ends after `{introducer}`"
            );
        }

        // **Prose is not a command.** `the x coordinate` follows `@param x`, and drawing a word of it would be the
        // false positive this whole layer is written against.
        let prose = text.find("coordinate").expect("the fixture writes it");
        assert_ne!(
            at_type.get(&prose),
            Some(&a_command),
            "a word of the description is not a command"
        );
    }

    /// **A module declaration's words are drawn, and a variable called `import` is not.**
    ///
    /// `module` and `import` are context-sensitive keywords, so the lexer leaves them identifiers and
    /// [`is_contextual_keyword`] deliberately does not colour them by spelling. The tree knows the difference: a
    /// token inside a `ModuleDecl`/`ImportDecl` is that declaration's word, and everywhere else it is a name. Without
    /// this pass a file of `module;` / `export module math;` / `import math;` had **no colour at all** on those
    /// lines, because the client's TextMate grammar does not know C++20 modules and the analysis sent nothing.
    #[test]
    fn a_module_declaration_is_drawn_and_a_variable_called_import_is_not() {
        let text = "export module math;\nimport math;\nint import = 1;\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_offset = by_offset(text, &tokens);

        let at = |needle: &str| {
            let start = text.find(needle).expect("the fixture writes it");
            at_offset.get(&start).copied()
        };

        assert_eq!(
            at("export"),
            Some(index_of(TypeKind::Keyword)),
            "`export` in `export module math;`"
        );
        assert_eq!(
            at("module"),
            Some(index_of(TypeKind::Keyword)),
            "the module keyword"
        );
        assert_eq!(
            at("import"),
            Some(index_of(TypeKind::Keyword)),
            "and the import keyword"
        );
        assert_eq!(
            at("math"),
            Some(index_of(TypeKind::Namespace)),
            "the module name is a scope name, which is how a theme draws a qualified-name root"
        );

        // **The same spelling, one line down, is a variable.** `int import = 1;` compiles, and a colour that
        // matched on the word would underline it — the false positive this pass exists to avoid.
        let variable = text.rfind("import").expect("the fixture writes it");
        assert_eq!(
            at_offset.get(&variable).copied(),
            Some(index_of(TypeKind::Variable)),
            "a variable called `import` is a name, not a keyword: {:?}",
            at_offset
        );
    }

    // A client that asks for semantic tokens but names no type this server uses gets an empty list rather than a
    // legend it cannot read.
    // **Keywords do not share one colour**, which is the report this answers.
    //
    // *"These are rendered as keywords, but keywords differ and should not share a colour — `this` should be the
    // same colour as `bool`."* Every keyword used to be sent as `keyword`, so a type, a qualifier, a value and a
    // statement word were one shade. The classification is [`kind_of_keyword`]'s, and this is the table it promises:
    //
    // ```text
    // bool int char void      a type
    // const constexpr static  a modifier
    // this nullptr true false a value — `variable`, which is the analogy the report draws with `bool`
    // return if class sizeof  a keyword
    // ```
    //
    // The offsets are found with `find` rather than written down, so a fixture edit cannot leave the assertions
    // pointing at different words.

    /// **A doc command is drawn from the written text** — the rendering has no comments in it at all.
    ///
    /// Measured from an editor: `@param` inside a `///` block was plain comment text, and the pass that was written
    /// to paint it walked the rendering's tree for `DocCommand` nodes — of which there are none, because a comment is
    /// trivia and the cook removes trivia before the parse. The `///` line lives only in the file, so that is where
    /// the tokens are read from, and the offsets need no mapping because a client paints in the file's coordinates.
    ///
    /// Both halves are asserted: a command **is** sent, and prose with an `@` in it (a `//` comment, an e-mail
    /// address) is not — otherwise every `@` in a licence header would be a decorator.
    #[test]
    fn a_doc_command_is_drawn_where_the_file_wrote_it() {
        let text = "\
/// @param value the value
/// @return nothing
// a plain comment with @param in it
int f(int value);
// mail me at someone@example.com
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);
        for (offset, kind) in &at_type {
            let word = &text[*offset..(*offset + 12).min(text.len())];
            println!("DOC  {offset} -> {kind:?}  {word:?}");
        }

        for word in ["@param", "@return"] {
            let at = text.find(word).expect("the fixture writes it");
            assert_eq!(
                at_type.get(&at),
                Some(&index_of(TypeKind::DocCommand)),
                "`{word}` is a command this parser knows, and it is drawn with its introducer"
            );
        }

        let plain = text.find("// a plain comment").expect("the fixture")
            + "// a plain comment with ".len();
        assert_eq!(
            at_type.get(&plain),
            None,
            "a `//` comment is a comment, not documentation"
        );
        let mail = text.find("someone@example.com").expect("the fixture") + "someone".len();
        assert_eq!(
            at_type.get(&mail),
            None,
            "an `@` in prose is not a command — `example` is not one either"
        );
    }

    /// **Every declaration-specifier keyword is drawn as one** — the list in `kind_of_keyword`, asked of the real
    /// token stream rather than read off the match arms.
    ///
    /// Reported from an editor: `explicit` was grey while `struct` and `constexpr` were coloured, in a class body
    /// whose constructors are all spelled `explicit Marker(std::size_t pos);`. A keyword the pass drops is not a
    /// colour a theme can recover — the client's own grammar draws it as plain text — so the list is tested rather
    /// than trusted.
    #[test]
    fn a_declaration_specifier_is_drawn_as_a_declaration_keyword() {
        let text = "struct Marker {\n\
                    \x20   explicit Marker(int pos);\n\
                    \x20   virtual ~Marker();\n\
                    \x20   constexpr int size() const noexcept;\n\
                    };\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        // **One colour for the declaration vocabulary**, which is the reported request: `typename` was the example,
        // and the words a declaration is made of should read the same (`constexpr`, `explicit`, `noexcept`, …) while
        // `if`/`while`/`return` keep the standard `keyword` colour.
        for word in ["explicit", "virtual", "constexpr", "const", "noexcept"] {
            let at = text[..text.find(word).expect("the fixture writes it")].len();
            assert_eq!(
                at_type.get(&at),
                Some(&index_of(TypeKind::DeclarationKeyword)),
                "`{word}` is a declaration keyword: {at_type:?}"
            );
        }
    }

    /// **The declaration vocabulary is one colour; control flow is not.**
    ///
    /// Reported: "`typename` 只是例子 —— `constexpr`、`auto`、`decltype`、`namespace`、`explicit`、`noexcept` 这些用于声明或修饰的关键词
    /// 全部采用这个颜色，而 `if`、`while`、`return` 这样的控制流关键词保持不变". The table in [`kind_of_keyword`] is the rule; this
    /// is the rule stated as a test, over both sides of the line at once.
    #[test]
    fn the_declaration_vocabulary_is_one_colour_and_control_flow_is_not() {
        let text = "namespace demo {\n\
                    template <typename T>\n\
                    class Thing {\n\
                        explicit Thing(T value) noexcept;\n\
                        constexpr auto size() const -> decltype(sizeof(T)) { return sizeof(T); }\n\
                        static inline const int stride = 1;\n\
                        enum class Kind { One, Two };\n\
                    };\n\
                    }\n\
                    void walk() {\n\
                        for (int i = 0; i < 3; ++i) {\n\
                            if (i > 1) { while (false) break; return; }\n\
                            switch (i) { case 0: new int(1); default: break; }\n\
                        }\n\
                    }\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let declaration = index_of(TypeKind::DeclarationKeyword);
        let keyword = index_of(TypeKind::Keyword);
        for word in [
            "namespace",
            "template",
            "typename",
            "class",
            "explicit",
            "noexcept",
            "constexpr",
            "auto",
            "decltype",
            "static",
            "inline",
            "const",
            "enum",
        ] {
            let at = text[..text.find(word).expect("the fixture writes it")].len();
            assert_eq!(
                at_type.get(&at),
                Some(&declaration),
                "`{word}` is part of a declaration: {at_type:?}"
            );
        }

        for word in [
            "for", "if", "while", "break", "return", "switch", "case", "new",
        ] {
            let at = text[..text.find(word).expect("the fixture writes it")].len();
            assert_eq!(
                at_type.get(&at),
                Some(&keyword),
                "`{word}` is a statement, not a declaration: {at_type:?}"
            );
        }
    }

    /// **A keyword is drawn as what it is**, which is not one answer: a type, a qualifier, a value and a statement
    /// word are four things a reader scans for, and a theme colours them apart. See [`kind_of_keyword`].
    ///
    /// `bool` and `true` are the case that needs the *spelling*: the lexer's table says `"bool" => BoolLiteral`, so
    /// the type and the literal arrive as one token kind, and only the text tells them apart.
    #[test]
    fn a_keyword_is_drawn_as_what_it_is() {
        // **`auto` is in the fixture on purpose**: a reader asked for "`auto`, `const` and their kind in the blue a
        // type has, not the keyword colour" — a control-flow word says something about the syntax, while these say
        // something about a declaration, which is what a theme's `modifier` colour is for. `return` and `for` are
        // the other side of the same line.
        let text = "constexpr bool ready() const { this->x = nullptr; return true; }\n\
                    auto y = 1; const int z = 2;\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        for (word, expected, why) in [
            ("bool", TypeKind::Type, "`bool` names a type"),
            (
                "constexpr",
                TypeKind::DeclarationKeyword,
                "a declaration keyword, drawn with its family",
            ),
            (
                "this",
                TypeKind::Variable,
                "`this` is a value, and the report asks for it to match `bool`'s *kind* — a type it is not",
            ),
            (
                "nullptr",
                TypeKind::DeclarationKeyword,
                "`nullptr` reads as a declaration word — the colour `const` has",
            ),
            (
                "true",
                TypeKind::Variable,
                "`true` is the literal, not the type it shares a token kind with",
            ),
            (
                "return",
                TypeKind::Keyword,
                "`return` is about the syntax, which is what `keyword` means",
            ),
            (
                "const",
                TypeKind::DeclarationKeyword,
                "the trailing `const` is a declaration keyword too",
            ),
            (
                "auto",
                TypeKind::DeclarationKeyword,
                "a declaration's placeholder, drawn with its family",
            ),
            (
                "const int",
                TypeKind::DeclarationKeyword,
                "and the leading `const` of `const int z`",
            ),
        ] {
            let at = text[..text.find(word).expect("the fixture writes it")].len();
            assert_eq!(
                at_type.get(&at),
                Some(&index_of(expected)),
                "`{word}`: {why}"
            );
        }

        // **`bool` and `true` are one token kind and two colours**, which is why the classification reads the
        // spelling as well as the kind: the lexer's table says `"bool" => BoolLiteral`, so the type and the literal
        // arrive as the same thing.
        let bool_at = text.find("bool").expect("the fixture writes it");
        let true_at = text.rfind("true").expect("the fixture writes it");
        assert_ne!(
            at_type.get(&bool_at),
            at_type.get(&true_at),
            "the type and its literal are not one colour"
        );
    }

    /// **A keyword is sent, and a name that covers it wins the span.**
    ///
    /// The module note used to say keywords are the client's to draw, which is right about a file the parser read and
    /// wrong about the file a reader is editing: `struct`, `constexpr` and `template` are exactly what a partial parse
    /// leaves uncoloured. This checks that they are sent, and that the walk stays ordered and non-overlapping — the
    /// one invariant a client cannot recover from, because an overlap shifts every token after it.
    #[test]
    fn a_keyword_is_coloured_and_nothing_overlaps() {
        let text = "struct Widget { int size; };\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);

        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        // **`int` is a type and `struct` is a keyword**, and this is the test that says which is which: a theme
        // colours `type` and `keyword` differently on purpose, and `int size` should have `int` the colour of a
        // type — the same colour as `Widget`, not the colour of `struct`.
        //
        // The columns are found rather than written down: `text.find` is the one place the offsets are stated, so a
        // fixture edit cannot leave the assertions pointing at different words.
        let at = |word: &str| text.find(word).expect("the fixture writes it") as u32;
        let mut by_column: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        let mut line = 0u32;
        let mut character = 0u32;
        for token in &tokens {
            line += token.delta_line;
            character = if token.delta_line == 0 {
                character + token.delta_start
            } else {
                token.delta_start
            };
            if line == 0 {
                by_column.insert(character, token.token_type);
            }
        }

        let keyword = index_of(TypeKind::DeclarationKeyword);
        let a_type = index_of(TypeKind::Type);
        assert_eq!(
            by_column.get(&at("struct")),
            Some(&keyword),
            "`struct` introduces a type, it is not one"
        );
        assert_eq!(
            by_column.get(&at("int")),
            Some(&a_type),
            "`int` names a type"
        );
        assert_eq!(
            by_column.get(&at("Widget")),
            Some(&a_type),
            "and so does the class it names"
        );
        assert_ne!(
            keyword, a_type,
            "the two are different colours, which is the point"
        );

        // Every span, rebuilt from the deltas — which is what a client does, and the only way to see a length that
        // disagrees with the text.
        let mut spans = Vec::new();
        let (mut line, mut character) = (0u32, 0u32);
        for token in &tokens {
            line += token.delta_line;
            character = if token.delta_line == 0 {
                character + token.delta_start
            } else {
                token.delta_start
            };
            spans.push((line, character, token.length));
        }

        assert!(
            !spans.iter().any(|(_, _, length)| *length == 0),
            "a zero-length token is invalid in this encoding: {spans:?}"
        );
        // `struct` is first, at line 0 column 0, six characters; `Widget` is a name at column 7, also six.
        assert_eq!(spans[0], (0, 0, 6));
        assert_eq!(
            spans
                .iter()
                .find(|(line, character, _)| *line == 0 && *character == 7)
                .expect("`Widget` is coloured at column 7")
                .2,
            6
        );

        // **No two tokens overlap**, which the deltas alone cannot show.
        for pair in spans.windows(2) {
            let (line, character, length) = pair[0];
            let (next_line, next_character, _) = pair[1];
            assert!(
                next_line > line || next_character >= character + length,
                "tokens overlap: {pair:?}"
            );
        }
    }

    #[test]
    fn a_client_that_supports_none_of_our_types_gets_nothing_to_draw() {
        let text = "int alpha;\n";
        let (session, path) = a_held_file(text);
        let file = session.files().held(&path).expect("the file is held");

        let names = vec![name(4, 5, NameKind::Variable, true)];
        let drawable = Some(vec![SemanticTokenType::COMMENT, SemanticTokenType::STRING]);

        assert!(encode(file, None, &names, &drawable, false, &[]).is_empty());
    }

    /// The number the encoding sends for a type, for a test that wants to name it rather than spell it.
    ///
    /// Three lines where it used to be a search of the legend: the number is the type's own — see
    /// [`TypeKind::to_u32`] — so a test that asks for it cannot disagree with the encoder about it.
    fn index_of(kind: TypeKind) -> u32 {
        kind.to_u32()
    }

    /// **A format string's parts are drawn, and the text around them is left to the client.**
    ///
    /// The three grammars in one file, asserted on the encoded tokens by absolute offset — decoded the way a client
    /// decodes them — because a *colour* is what the answer is about and a mapping in between could still lose it.
    ///
    /// The offsets are found with `find` rather than written down, so a fixture edit cannot leave the assertions
    /// pointing at different characters.
    #[test]
    fn a_format_string_is_drawn_piece_by_piece() {
        let text = "\
void f(int y, double d, char* s) {
    printf(\"%-8.2f|%d\", d, y);
    scanf(\"%3d\", &y);
    std::string message = std::format(\"值 = {:.3f}\", d);
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let formats = session.format_literals(&view, &Default::default());
        assert_eq!(formats.len(), 3, "three format strings: {formats:#?}");
        let tokens = encode(file, Some(&view), &names, &None, false, &formats);
        let at_type = by_offset(text, &tokens);

        // `printf("%-8.2f|%d", …)`: the specifier, its conversion, and the second conversion's own two pieces.
        let printf = text.find(r#""%-8.2f|%d""#).expect("the fixture writes it");
        for (offset, expected, why) in [
            (
                printf + 1,
                TypeKind::FormatSpecifier,
                "`%-8.2` is the field's syntax",
            ),
            (
                printf + 6,
                TypeKind::FormatConversion,
                "`f` is its conversion",
            ),
            (
                printf + 8,
                TypeKind::FormatSpecifier,
                "the second conversion's `%`",
            ),
            (printf + 9, TypeKind::FormatConversion, "and its `d`"),
        ] {
            assert_eq!(at_type.get(&offset), Some(&index_of(expected)), "{why}");
        }
        assert_eq!(
            at_type.get(&(printf + 7)),
            None,
            "the `|` between two conversions is text, and is not painted"
        );

        // `scanf("%3d", …)`: the width is the specifier's and the conversion is the `d`.
        let scanf = text.find(r#""%3d""#).expect("the fixture writes it");
        assert_eq!(
            at_type.get(&(scanf + 1)),
            Some(&index_of(TypeKind::FormatSpecifier))
        );
        assert_eq!(
            at_type.get(&(scanf + 3)),
            Some(&index_of(TypeKind::FormatConversion))
        );

        // `std::format("值 = {:.3f}", …)`: the field, its conversion, and the closing brace — with a **multi-byte**
        // character in the literal, which is why the offsets are bytes and the client's columns are not.
        let format = text
            .find(r#""值 = {:.3f}""#)
            .expect("the fixture writes it");
        // The opening quote, then `值 = ` — **seven bytes and four characters**, which is the whole point of the
        // offsets being the file's bytes rather than a client's columns.
        let field = format + 1 + "值 = ".len();
        for (offset, expected, why) in [
            (field, TypeKind::FormatSpecifier, "`{:.3`"),
            // `{`, `:`, `.`, `3`, `f`, `}` — the conversion is the fifth byte of the field.
            (field + 4, TypeKind::FormatConversion, "`f`"),
            (field + 5, TypeKind::FormatSpecifier, "`}`"),
        ] {
            assert_eq!(at_type.get(&offset), Some(&index_of(expected)), "{why}");
        }

        // **The escapes are drawn too**, and from the client's point of view they are the only piece of a `%%`.
        let escaped = "\
void g() {
    printf(\"100%%\\n\");
}
";
        let (session, path) = a_held_file(escaped);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let formats = session.format_literals(&view, &Default::default());
        let tokens = encode(file, Some(&view), &names, &None, false, &formats);
        let at_type = by_offset(escaped, &tokens);
        let literal = escaped.find(r#""100%%\n""#).expect("the fixture writes it");
        assert_eq!(
            at_type.get(&(literal + 4)),
            Some(&index_of(TypeKind::FormatEscape)),
            "`%%` is an escape: {at_type:?}"
        );
    }

    /// **A client that knows none of the four custom types still sees the field, the argument and the conversion.**
    ///
    /// This is the half that makes the feature work without a theme: the client advertises the **standard** types
    /// only — which is every client today — and each piece is answered with the standard type it falls back to. The
    /// escape has none, on purpose: its colour is the literal's own.
    #[test]
    fn a_client_without_the_custom_types_is_answered_with_their_fallbacks() {
        let text = "\
void f(int width, double d) {
    printf(\"%*d|%%\", width, 1);
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let formats = session.format_literals(&view, &Default::default());

        // The four standard types, and nothing custom — the shape a client that has not heard of these sends.
        let standard = Some(vec![
            SemanticTokenType::REGEXP,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::KEYWORD,
            SemanticTokenType::STRING,
            SemanticTokenType::VARIABLE,
        ]);
        let tokens = encode(file, Some(&view), &names, &standard, false, &formats);
        let at_type = by_offset(text, &tokens);

        let literal = text.find(r#""%*d|%%""#).expect("the fixture writes it");
        assert_eq!(
            at_type.get(&(literal + 1)),
            Some(&index_of(TypeKind::Regexp)),
            "the field's syntax falls back to `regexp`, which is the pattern language it is"
        );
        assert_eq!(
            at_type.get(&(literal + 2)),
            Some(&index_of(TypeKind::Parameter)),
            "an argument reference falls back to `parameter`"
        );
        assert_eq!(
            at_type.get(&(literal + 3)),
            Some(&index_of(TypeKind::Keyword)),
            "a conversion falls back to `keyword`"
        );
        assert_eq!(
            at_type.get(&(literal + 5)),
            None,
            "an escape has no fallback: the literal already has the colour it would be given"
        );
    }

    /// **A VS Code client is sent the custom format types; every other client keeps the standard fallbacks.**
    ///
    /// A client's capability list is the *standard* vocabulary, so `formatSpecifier` is never in it — and the format
    /// pass then falls back to `regexp`, which is the colour a reader reported as "太暗了". The editor is recognised
    /// from `initialize.clientInfo` (`ClientId::VSCode`), and only for it are the four names added: a client with no
    /// theme mapping for them would draw *nothing*, which is why the fallback stays for everyone else.
    #[test]
    fn a_vscode_client_is_sent_the_custom_format_types() {
        let standard = vec![SemanticTokenType::REGEXP, SemanticTokenType::KEYWORD];
        let drawn =
            extended_with_the_custom_types(Some(standard.clone()), context::ClientId::VSCode)
                .expect("a client that named its types keeps a list");
        for name in [
            "formatSpecifier",
            "formatArgument",
            "formatConversion",
            "formatEscape",
        ] {
            assert!(
                drawn
                    .iter()
                    .any(|kind| *kind == SemanticTokenType::new(name)),
                "{name} is missing from {drawn:?}"
            );
        }

        // Everyone else keeps exactly what the client sent: their theme has no name for the custom types, and a token
        // nobody can draw is one the [fallback](draw) has to keep painting.
        let kept =
            extended_with_the_custom_types(Some(standard.clone()), context::ClientId::Neovim)
                .expect("a client that named its types keeps a list");
        assert_eq!(
            kept, standard,
            "no custom type is added for a client whose theme has no name for it"
        );

        // "Said nothing" is "send everything", which already includes the custom types.
        assert!(
            extended_with_the_custom_types(None, context::ClientId::VSCode).is_none(),
            "a client with no capability list gets the whole legend, custom types included"
        );
    }
    /// **A project that turns every family off pays nothing and gets its file back exactly as it was.**
    #[test]
    fn a_project_that_turned_the_colouring_off_gets_no_format_tokens() {
        let text = "void f() { printf(\"%d\", 1); }\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);

        let off = format::FormatConfig {
            std_format: false,
            printf: false,
            scanf: false,
            functions: Vec::new(),
        };
        assert!(off.is_off());
        assert!(
            session.format_literals(&view, &off).is_empty(),
            "the walk does not even look at a token"
        );

        // And with the pass given nothing, the answer is byte-for-byte what it was before the feature existed.
        let without = encode(file, Some(&view), &names, &None, false, &[]);
        let literal = text.find(r#""%d""#).expect("the fixture writes it");
        let at_type = by_offset(text, &without);
        assert_eq!(
            at_type.get(&(literal + 1)),
            None,
            "no token inside the literal: {at_type:?}"
        );
    }

    /// **`typename` in a lambda's template parameter list is drawn.**
    ///
    /// Reported from an editor: `[]<typename T>(T value)` showed `T` as a `typeParameter` and `typename` as **nothing**
    /// (the inspector's "standard token type: Other"). The keyword pass draws every lexer keyword and `typename` is one,
    /// so the question is which of the two is wrong — the pass or the report.
    #[test]
    fn typename_in_a_lambdas_template_parameter_list_is_drawn() {
        // **The line from the report**, not a shortened one: `constexpr auto kTyped = []<typename T>(T value)` is
        // where the inspector showed `typename` as nothing and `T` as a `typeParameter`.
        let text = "constexpr auto kTyped = []<typename T>(T value) {\n    return value * 2;\n};\n";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let drawn = by_offset(text, &tokens);

        let at = text[..text.find("typename").expect("the fixture writes it")].len();
        assert_eq!(
            drawn.get(&at),
            Some(&index_of(TypeKind::DeclarationKeyword)),
            "`typename` introducing a template parameter is drawn as its own type: {drawn:?}"
        );

        // **The parameter itself is a `typeParameter`** — the other half of the report, and it needed the analysis to
        // bind a lambda's explicit template parameter list: before that, `T` was the one token here with no declaration
        // to classify.
        let parameter = at + "typename ".len();
        assert_eq!(
            drawn.get(&parameter),
            Some(&index_of(TypeKind::TypeParameter)),
            "`T` in `[]<typename T>` is a template parameter: {drawn:?}"
        );

        // **And a client that does not advertise `modifier` still gets a token** — `keyword`, which is in every legend.
        // This is the shape of the report: the inspector said "standard token type: Other" for a word the pass had
        // claimed as a kind the legend did not carry.
        let without_modifier = Some(vec![
            SemanticTokenType::KEYWORD,
            SemanticTokenType::TYPE_PARAMETER,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::TYPE,
        ]);
        let fallback = by_offset(
            text,
            &encode(file, Some(&view), &names, &without_modifier, false, &[]),
        );
        assert_eq!(
            fallback.get(&at),
            Some(&index_of(TypeKind::Keyword)),
            "a keyword the client cannot draw as a modifier is drawn as a keyword: {fallback:?}"
        );
    }
    /// **`std::endl` passed as a pointer, not called** — the shape the report was about: `std::cout << std::endl;`.
    ///
    /// The earlier fixture for a qualified function wrote `std::endl()`, a *call*. `<< std::endl` is the other
    /// position: the name is an overload set used as a value (it is passed as `Out& (*)(Out&)`), and the two are
    /// resolved by different questions — a call goes through the callee path, a value through the ordinary name walk.
    /// Reported from an editor as drawn like a variable, so this asks the value position directly.
    #[test]
    fn a_qualified_function_passed_as_a_pointer_is_still_drawn_as_a_function() {
        let text = "\
namespace std {
    struct Out { Out& operator<<(Out& (*f)(Out&)); };
    Out& endl(Out&);
    extern Out cout;
}
void f() { std::cout << std::endl; }
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let at = text.rfind("std::endl").expect("the fixture") + "std::".len();
        assert!(
            matches!(
                at_type.get(&at),
                Some(&kind) if kind == index_of(TypeKind::Function)
                    || kind == index_of(TypeKind::Method)
            ),
            "a function passed as a pointer is a function, not a value: {:?}",
            at_type.get(&at)
        );
    }
    /// **A constructor's name in an out-of-class definition is a *type*** — `EditorconfigPattern::EditorconfigPattern()`.
    ///
    /// Reported from an editor with a screenshot: the class name of that definition was drawn as `function`
    /// (`entity.name.function`), which reads as a method named like its class rather than as the class itself.
    ///
    /// Two spellings of one name: the *binding* path already answered `Type` for a constructor (a binding has a
    /// `Constructor` kind), and the definition in another file — which is what a `Foo::Foo() { … }` is, since the
    /// declaration is in the header — is resolved through the **index**, where a constructor is a `Function` fact with
    /// no return type and a name equal to its class's.
    #[test]
    fn a_constructors_qualified_definition_is_drawn_as_its_class() {
        // **The class is declared in another file**, which is the shape the report was about: `EditorconfigPattern.h`
        // declares the constructor and the `.cpp` only defines it. The definition's name therefore comes from the
        // **index**, which is the path `IndexedKind::constructor` is on — the file's own bindings have no class scope
        // for it to sit in.
        let header = "struct Pattern { Pattern(); void Lex(int reader); };\n";
        let text = "\
#include \"a.h\"
Pattern::Pattern() {}
void Pattern::Lex(int reader) {}
";
        let memory = MemoryFiles::new()
            .with_file("/p/a.h", header)
            .with_file("/p/a.cpp", text);
        let providers = SessionFiles::new(OpenDocuments::new(), memory);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );
        session.add_project_files([
            std::path::PathBuf::from("/p/a.h"),
            std::path::PathBuf::from("/p/a.cpp"),
        ]);
        session.load("/p/a.cpp");
        session.want_cooked_reading(std::path::Path::new("/p/a.cpp"));
        session.index_everything();
        let path = std::path::PathBuf::from("/p/a.cpp");
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        // The *definition's* qualifier: the second `Pattern::` on line 4.
        let definition = text.find("Pattern::Pattern() {}").expect("the fixture");
        assert_eq!(
            at_type.get(&definition),
            Some(&index_of(TypeKind::Type)),
            "the constructor's name is the class's"
        );
        // …and an ordinary member's definition is a method, which is what makes the pair meaningful.
        let lex = text
            .find("Pattern::Lex(int reader) {}")
            .expect("the fixture");
        assert!(
            matches!(
                at_type.get(&lex),
                Some(&kind) if kind == index_of(TypeKind::Type)
                    || kind == index_of(TypeKind::Method)
            ),
            "a member's qualified name names its class or its method: {:?}",
            at_type.get(&lex)
        );
    }
    /// **The same constructor, with its class in the same file.**
    ///
    /// The path is different — the name is answered by this file's own *bindings* rather than by the index — and it
    /// was the one still wrong: `sema::scopes` bound the out-of-class `Pattern::Pattern` as `Function`, so the name
    /// was drawn as a method while the class body's own constructor was already `Constructor`.
    #[test]
    fn a_constructor_defined_beside_its_class_is_drawn_as_its_class() {
        let text = "\
struct Pattern {
    Pattern();
    void Lex(int reader);
};
Pattern::Pattern() {}
void Pattern::Lex(int reader) {}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let definition = text.find("Pattern::Pattern() {}").expect("the fixture");
        assert_eq!(
            at_type.get(&definition),
            Some(&index_of(TypeKind::Type)),
            "the constructor's name is the class's, whichever file answers"
        );
    }
    /// **A constructor *declared* in its class body is its class's name too.**
    ///
    /// Reported from an editor with a screenshot: `class CodeStyleChecker { public: CodeStyleChecker(); };` drew the
    /// in-class declaration as `function`. The definition in the `.cpp` answers `type` (that is pinned above); this is
    /// the other spelling of the same constructor, and it is the one a header reader sees first.
    #[test]
    fn a_constructor_declared_in_its_class_body_is_drawn_as_its_class() {
        let text = "\
class CodeStyleChecker {
public:
    CodeStyleChecker();
    void Analyze(int t);
};
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let declared = text
            .find("    CodeStyleChecker();")
            .expect("the declaration")
            + 4;
        assert_eq!(
            at_type.get(&declared),
            Some(&index_of(TypeKind::Type)),
            "a constructor's name is its class's, declaration or definition"
        );
        let member = text.find("Analyze").expect("the member");
        assert_eq!(
            at_type.get(&member),
            Some(&index_of(TypeKind::Method)),
            "and an ordinary member is still a method"
        );
    }
    /// **A constructor *defined* with a mem-initialiser is still its class's name.**
    ///
    /// Reported from an editor as a colour that came and went: `LuaCodeFormat::LuaCodeFormat() : _x(false) {}` drew the
    /// qualifier as `function`, and an edit restored it to the type. The shape differs from the pinned cases only in the
    /// initialiser list, so that is what this asks.
    #[test]
    fn a_constructor_with_a_mem_initializer_is_drawn_as_its_class() {
        let text = "\
class LuaCodeFormat {
public:
    LuaCodeFormat();
private:
    bool _support;
};
LuaCodeFormat::LuaCodeFormat()
    : _support(false) {
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let definition = text
            .find("LuaCodeFormat::LuaCodeFormat()")
            .expect("the definition");
        for offset in [definition, definition + "LuaCodeFormat::".len()] {
            assert_eq!(
                at_type.get(&offset),
                Some(&index_of(TypeKind::Type)),
                "both halves of `Foo::Foo` are the class's name ({offset})"
            );
        }
    }
    /// **The qualifier of a member definition is its class**, not the function it qualifies.
    ///
    /// `void LuaCodeFormat::NameStyleCheck(...)` is one declarator whose index answer is a *function*: asking for the
    /// whole spelling colours `LuaCodeFormat` with `entity.name.function` — the report was a name that was a type
    /// sometimes and a function at other times, because which answer arrived depended on the index. In `X::Y`, `X` names
    /// a class or a namespace and never a function, so it is asked on its own.
    #[test]
    fn the_qualifier_of_a_member_definition_is_the_class() {
        let text = "\
class LuaCodeFormat {
public:
    void NameStyleCheck(int style);
};
void LuaCodeFormat::NameStyleCheck(int style) {
}
";
        let (session, path) = a_held_file(text);
        let view = session.view_of_the_rendering_now(&path).expect("a view");
        let file = session.files().held(&path).expect("the file is held");
        let names = session.classified_names(&view);
        let tokens = encode(file, Some(&view), &names, &None, false, &[]);
        let at_type = by_offset(text, &tokens);

        let definition = text
            .find("void LuaCodeFormat::NameStyleCheck")
            .expect("the definition")
            + "void ".len();
        assert_eq!(
            at_type.get(&definition),
            Some(&index_of(TypeKind::Type)),
            "the qualifier names the class"
        );
        assert_eq!(
            at_type.get(&(definition + "LuaCodeFormat::".len())),
            Some(&index_of(TypeKind::Method)),
            "and the name after it is the member function"
        );
    }
}

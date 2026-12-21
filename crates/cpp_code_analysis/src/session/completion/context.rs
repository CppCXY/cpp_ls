//! **What the cursor is in the middle of writing** — the question every other part of completion is asked about.
//!
//! A completion is not one list. The four things a reader asks for when they press the key are the members of an
//! object, the names in a scope, the name of a directive, and the name of a header — and a list built without
//! asking which of the four this is has to be a union of all of them, which is what "everything is offered, and
//! almost nothing of it is what I wanted" means. This module is the reading that decides.
//!
//! ```text
//! w.|            Member          the object's type's members
//! ns::Wid|       Qualified       the names written directly in `ns`
//! loc|           Name            every name visible from here
//! #inc|          DirectiveName   the directives this file may write
//! #include <vec| Include         a header the search path can find
//! // a note|     Nothing         prose is not code
//! ```
//!
//! # Why the whole context is read rather than the token before the cursor
//!
//! The two states a completion is asked in are "nothing written yet" and "half a name written", and the *token*
//! before the cursor tells them apart only by accident: after `return ` and after `return x` the previous
//! significant token is `return` and `x`, but after `w.` and after `w.si` it is `.` in one case and the same
//! identifier in the other as an ordinary name would give. What decides is the **node** — a member access with an
//! unwritten member, a name node with a qualifier — which is why this reads the tree, and why the reading lives
//! here rather than being re-derived by each consumer.
//!
//! # What is deliberately not here
//!
//! * No filter on *semantic* validity beyond the shape: `int|` inside an expression still offers the class names,
//!   because C++ writes a type name as a value (a constructor call, a functional cast) and a list that hid them
//!   would be wrong in the common case to be tidier in the rare one. The ordering is where that judgement lives
//!   (see [`crate::completion`]).
//! * No template-argument bookkeeping: inside `vector<|` the answer is the names in scope, which is exactly what
//!   an unqualified name position means, and the closing `>` is the client's business.

use crate::doc;
use crate::preprocess;
use cpp_parser::CppTokenKind;
use cpp_parser::DocCommandArgs;
use cpp_parser::DocCommandKind;
use cpp_parser::LexerConfig;
use cpp_parser::command_args;
use cpp_parser::command_kind;
use cpp_parser::lex;
use cpp_parser::source_range;
use cpp_parser::token_at;
use cpp_parser::{CppSyntaxKind, CppSyntaxNode, SourceRange};

use crate::sema::resolve::{self, MemberAccess, NamePosition};

/// One step from an outer brace list to a brace list nested inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignatorStep {
    /// The positional element at this index of the enclosing list.
    Element(usize),
    /// The member a `.field =` designator names.
    Field(String),
    /// The element an `[index] =` designator names; only the array element type is needed here.
    Index,
}

/// What the cursor is writing.
///
/// Not `PartialEq`: the member variant holds the object expression, which is a syntax node rather than a value.
/// A consumer that has to tell two contexts apart matches on the variant, which is the only question it can
/// answer honestly anyway.
#[derive(Debug, Clone)]
pub enum CompletionContext {
    /// After a `.` or `->`: the members of the object's type.
    Member(Box<MemberAccess>),
    /// **A designator in a braced initializer** — `DecorSignHighlight conv = { .fl| }` — where the members are
    /// the ones of the **type the innermost brace initialises** (the declaration's type for the outer brace, or
    /// the array element/designated field type inside nested braces), and there is no object expression to
    /// infer it from.
    ///
    /// `of` is the type spelling read from the declaration (`DecorSignHighlight`), which is what the member
    /// query is asked with.
    Designator {
        /// The declared object's type without its declarator's array brackets.
        of: String,
        /// How many array dimensions the declaration wrote after the name (`Field xs[]` is one).
        array_dimensions: usize,
        /// How this list is nested: the outer list initialises the declaration, and each step names the element or
        /// member whose list is the next `{`.
        path: Vec<DesignatorStep>,
        written: String,
        range: SourceRange,
    },
    /// Inside or at the end of a `::`-qualified name: the names written directly in that scope.
    Qualified(NamePosition),
    /// An ordinary name position, including a cursor where nothing is written yet.
    Name(NamePosition),
    /// **The namespace named by a `using namespace` directive**: `using namespace std::m|`. The name is written
    /// where an ordinary name position would be, but only a namespace can be completed here — a class, a function,
    /// a keyword and the `namespace name { … }` snippet are all the wrong construct. The `NamePosition` carries
    /// the part typed after `namespace`, and any qualifier before it (`std::`).
    UsingDirective(NamePosition),
    /// **The word `namespace` after `using`**: `using nam|`. The completion for this position is the directive
    /// `namespace name;`, not the declaration snippet `namespace name { … }`, which would write a definition in
    /// the middle of a using-directive. `written` is the part of the keyword typed and `range` is what it replaces.
    UsingDirectiveKeyword { written: String, range: SourceRange },
    /// Inside a `#` directive's **name** — `#inc` — where the answer is the directives themselves.
    DirectiveName { written: String, range: SourceRange },
    /// After `#include`, inside the header name.
    Include {
        /// The header name written so far: `vec` for `#include <vec`.
        written: String,
        /// Which delimiter was opened, if one was: `'<'`, `'"'`, or `None` for `#include vec`.
        delimiter: Option<char>,
        /// Whether the name was already closed (`#include <vector>|`), in which case there is nothing to complete.
        closed: bool,
        range: SourceRange,
    },
    /// A macro name in a `#define`/`#ifdef`/`#ifndef`/`#undef` line, or any other directive position where a name
    /// is the answer.
    DirectiveArgument { written: String, range: SourceRange },
    /// **After `import`, or after `module`** — where the answer is the project's module names.
    ///
    /// `import math;` names a file, and the name is not a declaration in any scope: the scope walk answers nothing,
    /// the index by name answers nothing (a module name is not a `DeclFact`), and a reader had to type the whole
    /// name from memory. `written` is the part already typed (`ma`), and `range` is what a client replaces.
    ModuleName { written: String, range: SourceRange },
    /// **A preprocessor condition** — `#if`, `#elif`, `#ifdef`, `#ifndef`, `#undef` — where the answer is the macros
    /// this file can see, and the operators on them.
    ///
    /// ```cpp
    /// #if |              the macros, and `defined`
    /// #if defined(|      the same — `defined` takes a macro name
    /// ```
    ///
    /// A condition is evaluated before a single declaration exists, so a function or a class name cannot be written
    /// there: the vocabulary is the preprocessor's, not the program's.
    Condition {
        /// What has been typed of the name at the cursor.
        written: String,
        /// The span `written` covers, which is what a client replaces.
        range: SourceRange,
    },
    /// **Inside a `#define`'s replacement list** — where the answer is the macro's own parameters, and then the
    /// macros already defined.
    ///
    /// ```cpp
    /// #define MAX(a, b) ((a) > (b) ? (a) : (b))
    ///                         ↑ typing here offers `a` and `b`
    /// ```
    ///
    /// A parameter is a name that exists **only inside this line**, and it is the name a reader reaches for when
    /// writing a macro body — nothing else in the file declares it, so the scope walk and the index both answer
    /// nothing about it. `parameters` is the list as written, in order.
    MacroBody {
        /// What has been typed of the name at the cursor.
        written: String,
        /// The span `written` covers, which is what a client replaces.
        range: SourceRange,
        /// The macro's own parameter names, in the order the definition wrote them.
        parameters: Vec<String>,
        /// **A `qualifier::` written in front of the name**, when there is one — `std::` in
        /// `#define LOG(v) std::cout << v`.
        ///
        /// A replacement list is *preprocessor text*, but the names after a `::` are still written in the language:
        /// `std::` is the namespace's members and `Widget::` is the class's, and a body that composes them is ordinary.
        /// This used to be dropped, so the list was the macro's parameters and every macro — measured with
        /// `inspect complete` at the cursor after `std::`: `scope ``, prefix ``, 22 item(s)`.
        qualifier: String,
    },
    /// **Inside a documentation comment** — where the answer is Doxygen's own vocabulary, and then the name that
    /// command takes.
    ///
    /// ```cpp
    /// /// @par|              the commands, filtered by what is typed
    /// /// @param |           the parameter names of the declaration being documented
    /// ```
    ///
    /// The two are one variant because they are one position: a comment is prose to every other question here, and
    /// which of the two a reader wants is decided by the word before the cursor, not by a second context.
    DocComment {
        /// What has been typed of the name being completed: `par` for `@par`, `val` for `@param val`.
        written: String,
        /// The span `written` covers, which is what a client replaces.
        range: SourceRange,
        /// **Which name the command takes**, when the cursor is past a command that takes one.
        ///
        /// `None` while a command's own name is being typed — the vocabulary is the answer there — and `Some` after
        /// `@param `, `@tparam ` or `@exception `, where a name is.
        wants: Option<DocCommandKind>,
    },
    /// Prose, or a position where nothing can be written.
    Nothing,
    /// **A symbol reference in a documentation comment** — the target of ```[`Widget::grow`]```, while it is being
    /// typed.
    ///
    /// The one place inside a comment where a *program* name belongs: the prose around it wants nothing, and the
    /// reference wants the names this file can see. A link takes a **name**, not a statement, so the answer is the
    /// name list without the keyword/snippet table — `class` and `dowhile` are what a code position offers and what a
    /// reference must not.
    DocLink {
        /// What has been typed of the target: `Wid`, or `Widget::gr`.
        written: String,
        /// The span `written` covers, which is what a client replaces.
        range: SourceRange,
    },
    /// **A word inside an `@code` … `@endcode` block** — an example of code, where a program name belongs.
    ///
    /// The rest of a documentation comment is prose and offers nothing; a code block is the exception, because that
    /// is what it is *for*: `@code` exists so a reader can write the call they mean, and a completion that refused
    /// while they write it is the same mistake as one that fired in the prose around it, in the other direction.
    DocCode {
        /// What has been typed of the word at the cursor.
        written: String,
        /// The span `written` covers, which is what a client replaces.
        range: SourceRange,
    },
}

/// The context at `offset`, read from the tree **and the text it was parsed from**.
///
/// The order of the questions is load-bearing and is the order of specificity: a directive owns everything inside
/// it, a member access owns the name after its operator, a qualified name owns its last segment, and only what is
/// left over is an ordinary name position.
///
/// `text` is the tree's own source, passed rather than materialised: `root.text().to_string()` copies the whole file
/// on every context question, and a file can be megabytes. Every text question below reads a line, a directive or a
/// qualifier out of it.
pub fn context_at(root: &CppSyntaxNode, text: &str, offset: usize) -> CompletionContext {
    // **A comment or a literal is prose.** Asked first because everything below would otherwise answer: a `w.`
    // inside a comment is a member access as far as the tree is concerned.
    //
    // **A documentation comment is the one exception**, and it is not prose to a Doxygen reader: `@param` is
    // vocabulary and the name after it is a parameter of the declaration below. Asked before the refusal below,
    // because the refusal is what made the whole of a comment unanswerable.
    if let Some(comment) = doc_comment_in(text, offset) {
        return comment;
    }

    if inside_a_comment_or_a_literal(root, offset) {
        return CompletionContext::Nothing;
    }

    if let Some(directive) = directive_at(text, offset) {
        return directive;
    }

    // **A module name comes before the name question**, because it is a name position in this grammar too:
    // `import math;` parses as an `IdentifierExpr` holding `math`, and the name question would answer "every name
    // in scope" for a word that names a file.
    if let Some((written, range)) = module_name_from_the_text(text, offset) {
        return CompletionContext::ModuleName { written, range };
    }

    // The member question before the name question, because a member access **is** a name node in this grammar —
    // `w.size` is an `IndexExpr` holding a `NameExpr` — and a reader that asked the name question first would
    // answer "every name in scope" after a `.`.
    //
    // **Asked of the text as well as the tree**, because the tree is a recovery: see [`member_access_from_the_text`].
    if let Some(access) = resolve::member_access_at(root, offset)
        .or_else(|| member_access_from_the_text(root, offset))
    {
        return CompletionContext::Member(Box::new(access));
    }

    // **A designator**, after the member question: it is the same `.` with no object, inside a braced
    // initializer.
    if let Some(designator) = the_designator_at(root, text, offset) {
        return designator;
    }

    // **A `using` directive is a declaration, but its completion is neither an ordinary name nor the vocabulary
    // table.** Asked before the name question so `using namespace ` names a namespace and `using nam` offers the
    // directive rather than a namespace definition. The statement's text, not its tokens, is the evidence: the
    // directive is incomplete at the keystroke the question exists for.
    if let Some(using) = using_directive_at(root, text, offset) {
        return using;
    }

    match resolve::name_position_at(root, offset) {
        Some(position) if position.scope.is_empty() => {
            // **A `::` written before the name, when the tree could not say so.** The node-based reading answers the
            // scope for a fragment; a real file recovers differently — measured on
            // `C:\Users\zc\Desktop\cpp_modules\src\main.cpp`, `std::ve` at the end of a function body came back as
            // `Name { scope: "", written: "ve" }`, and the list that followed was the file's own vocabulary
            // (`volatile`), not `std`'s. The qualifier is in the text either way.
            match the_qualifier_written_before(text, position.range.start_offset) {
                Some(scope) => CompletionContext::Qualified(NamePosition { scope, ..position }),
                None => CompletionContext::Name(position),
            }
        }
        Some(position) => CompletionContext::Qualified(position),
        None => CompletionContext::Nothing,
    }
}

/// **The `::`-qualified path written immediately before `at`**, if there is one — `std` for `std::ve`.
///
/// Read backwards from the start of the name over identifiers and `::` separators, whitespace allowed around them.
/// `None` when the text there is not a qualifier, which leaves an ordinary name an ordinary name.
fn the_qualifier_written_before(text: &str, at: usize) -> Option<String> {
    let before = text.get(..at)?.trim_end();
    if !before.ends_with("::") {
        return None;
    }

    let mut path: Vec<&str> = Vec::new();
    let mut rest = before;
    while let Some(without_separator) = rest.strip_suffix("::") {
        let without_separator = without_separator.trim_end();
        let start = without_separator
            .char_indices()
            .rev()
            .take_while(|(_, character)| {
                character.is_alphanumeric() || *character == '_' || *character == '~'
            })
            .last()
            .map(|(index, _)| index)?;
        let segment = &without_separator[start..];
        if segment.is_empty() {
            break;
        }
        path.push(segment);
        rest = without_separator[..start].trim_end();
    }

    if path.is_empty() {
        return None;
    }
    path.reverse();
    Some(path.join("::"))
}

/// **The Doxygen position at `offset`**, or `None` when the cursor is not inside a documentation comment.
///
/// ```cpp
/// /// @par|              → the command vocabulary, filtered by `par`
/// /// @param |           → the parameter names of the documented declaration
/// /// @param co|         → the same, filtered
/// ```
///
/// Read from the **text**, and for two reasons. The first is [`module_name_from_the_text`]'s: a comment is being
/// typed at, so the word under the cursor may be a half-written command the grammar has not made a node of — and
/// that is exactly the position that must answer.
///
/// The second is measured. A `///` line is trivia, and the cursor after a keystroke sits at the **end of the run**,
/// where the very next token is the newline — whose ancestors include nothing. A tree walk from the cursor therefore
/// found the doc block for `@par` (cursor inside the last comment's text) and answered `None` one keystroke later
/// (cursor past it), which is the worst possible pair of behaviours for a completion.
///
/// Only a *documentation* comment answers. `// note to self: @param` is prose with an `@` in it, and offering
/// Doxygen's vocabulary there would be wrong twice: it is not documentation, and a plain `//` comment is not what
/// Doxygen reads.
/// **The same question asked of text with no tree behind it** — for a caller that has the file's own text and no parse
/// of it: a comment produces no token in a rendering, so the position of one has to be read from the written text, and
/// a caller deciding *whether* to ask the doc reader should not pay for a parse to find out.
pub fn doc_comment_in(text: &str, offset: usize) -> Option<CompletionContext> {
    let before = text.get(..offset.min(text.len()))?;
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    let line = before.get(line_start..)?;

    // **Is this line documentation?** `///` and `//!` mark one line; `/**` and `/*!` open a block that continues
    // until its `*/`, so a line inside one is documentation without carrying a marker of its own. A `/*` or `//`
    // with no `!` and no second `/` is a comment and not documentation.
    let trimmed = line.trim_start();
    let is_a_documentation_line = trimmed.starts_with("///")
        || trimmed.starts_with("//!")
        || trimmed.starts_with("/**")
        || trimmed.starts_with("/*!");
    let inside_a_documentation_block = if is_a_documentation_line {
        true
    } else {
        // The block form: the nearest `/*`/`*/` before the cursor decides which side of the comment this line is
        // on, and `/**`/`/*!` is what makes it documentation.
        match (before.rfind("/*"), before.rfind("*/")) {
            (Some(opened), closed) => {
                let still_open = closed.is_none_or(|closed| closed < opened);
                still_open
                    && (before[opened..].starts_with("/**") || before[opened..].starts_with("/*!"))
            }
            _ => false,
        }
    };
    if !inside_a_documentation_block {
        return None;
    }

    // **A code block is an example of *code*** — `@code` … `@endcode` — so its words are the program's, and the
    // answer there is the name completion a statement gets rather than the prose refusal below. Asked before every
    // other documentation question, because a code block is the innermost scope a cursor in a comment can be in.
    if doc::inside_a_code_block(text, offset) {
        let line_before_cursor = &line[..line.len().min(line.len())];
        let typed = line_before_cursor
            .trim_end()
            .rsplit(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
            .next()
            .unwrap_or("");
        let start = line_start + line.len().saturating_sub(typed.len());
        return Some(CompletionContext::DocCode {
            written: typed.to_string(),
            range: SourceRange::new(start, typed.len()),
        });
    }

    // **A symbol reference's target**, which is the one position in a comment where a program name belongs.
    //
    // ```cpp
    // /// See [`Wid|`] and [`Widget::gr|`]     ← a name
    // /// See it in| prose                     ← nothing
    // ```
    //
    // Decided on the line's text, for the reason the command question is: an unfinished link is not the tree's shape,
    // and the `` [` `` opener plus a cursor before the closing backtick is what "inside the target" means. Asked
    // **before** the command questions, because a `@` in front of a link is prose (`@see [`x`]` — `see` is the
    // command and the link after it is its argument).
    if let Some(opened) = before[line_start..].rfind("[`") {
        let target_start = opened + 2;
        let typed = &line[target_start..];
        if !typed.contains('`') && !typed.contains(']') {
            let written = typed.trim();
            return Some(CompletionContext::DocLink {
                written: written.to_string(),
                // The word the client replaces is the one being typed, not the indentation before it.
                range: SourceRange::new(
                    line_start + target_start + typed.len() - typed.trim_start().len(),
                    written.len(),
                ),
            });
        }
    }

    // **A command's own name**: an `@` (or Doxygen's `\`) and the word after it, with the cursor still in it.
    let last_introducer = line.rfind(['@', '\\']);
    if let Some(at) = last_introducer {
        let after = line[at + 1..].to_string();
        if after.chars().all(|c| c.is_ascii_alphanumeric()) {
            let start = line_start + at + 1;
            return Some(CompletionContext::DocComment {
                written: after.to_string(),
                range: SourceRange::new(start, after.len()),
                wants: None,
            });
        }

        // **The name a command takes**, after the command and its space: `@param |`, `@param[in] x|`.
        //
        // Decided by the *last* introducer on the line, so that a body already written (`@param x the value @ref`)
        // does not turn a later `@` into this position. The word after the command may carry Doxygen's bracketed
        // direction (`@param[in] x`), which is part of the command's spelling rather than of the name.
        //
        // Everything after the command, trimmed, must be **a partial word and nothing else**: `@param x the value`
        // has a body, so the spaces in it say this is prose rather than a name, and the answer is nothing.
        let rest = after.trim_start();
        let rest = match rest.strip_prefix('[').and_then(|_| rest.find(']')) {
            Some(close) => rest[close + 1..].trim_start(),
            None => rest,
        };

        let command = rest.split_whitespace().next().unwrap_or("");
        let argument = rest[command.len()..].trim_start();
        let is_a_word = |text: &str| {
            text.chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_')
        };

        // **A command that takes a reference wants a symbol**, not a name the documented declaration declares:
        // `@see Widget::gr` is the program's names, which is the same answer a ``[`…`]`` link gets. The argument is
        // read as a *target* rather than as a word, because it may be qualified (`Widget::grow`) or templated
        // (`vector<int>`) — the things a word test refuses.
        if is_a_word(command) && command_args(command) == DocCommandArgs::ReferenceAndBody {
            let typed = argument.trim();
            // A body may follow the reference (`@see Foo for the rule`), and a target never holds a space — so once
            // the reader is past one, the position is the body's and there is nothing to complete.
            let target = typed.split_whitespace().next().unwrap_or("");
            if typed.is_empty() || !typed.contains(char::is_whitespace) {
                let start = line_start + line.len().saturating_sub(argument.len());
                return Some(CompletionContext::DocLink {
                    written: target.to_string(),
                    range: SourceRange::new(start, target.len()),
                });
            }
        }

        if is_a_word(command)
            && is_a_word(argument)
            && let Some(kind) = command_kind(command)
            && matches!(
                command_args(command),
                DocCommandArgs::NameAndBody | DocCommandArgs::DirectionalNameAndBody
            )
        {
            // The name starts where the argument starts, which is **the cursor less what has been written** — the
            // same answer before and after the space that separates the command from its argument.
            let start = line_start + line.len().saturating_sub(argument.len());
            let length = argument.len();
            return Some(CompletionContext::DocComment {
                written: argument.to_string(),
                range: SourceRange::new(start, length),
                wants: Some(kind),
            });
        }
    }

    None
}

/// **The module name being typed at `offset`**, or `None` — read from the text on the cursor's own line.
///
/// The text rather than the tree, for the reason `w.` is read from the text: `import ma` is a file being typed at,
/// and what the recovery made of it is not something a completion should depend on. The rule is the language's own
/// spelling: the word before the one being typed is `import` or `module` (so `export module ma` counts too), and the
/// word being typed holds no `<` or `"` — those are header units (`import <vector>;`), whose completion is the
/// include search's question and not this one.
///
/// `None` for every other position, which is nearly all of them: `int import = 1;` has `int` before the word, and a
/// cursor right after that `import` has nothing before it at all.
pub fn module_name_from_the_text(text: &str, offset: usize) -> Option<(String, SourceRange)> {
    let before = text.get(..offset.min(text.len()))?;
    let line_start = before.rfind('\n').map_or(0, |at| at + 1);
    let line = &before[line_start..];

    // **The word being typed, and what comes before it.** A line that ends in whitespace has no word yet —
    // `import |` is the common case and the one that matters most — and only the keyword is before the cursor.
    // Reading it as "the last word is `import`" is what the first version did, and `import ` then looked like a
    // cursor *inside* the keyword, so the module list never appeared.
    let is_a_name_character =
        |character: char| character.is_alphanumeric() || character == '_' || character == '.';
    let (written, head) = if line.ends_with(char::is_whitespace) {
        ("", line.trim_end())
    } else {
        let word_start = line
            .rfind(|character: char| !is_a_name_character(character))
            .map_or(0, |at| at + 1);
        (&line[word_start..], line[..word_start].trim_end())
    };

    // A header unit is not a module name: `import <vector>;` is the include search's question.
    if written.contains('<') || written.contains('"') {
        return None;
    }

    let keyword = head
        .rsplit(|character: char| !character.is_alphanumeric())
        .next()
        .unwrap_or_default();
    if keyword != "import" && keyword != "module" {
        return None;
    }

    let start = offset.checked_sub(written.len())?;
    Some((written.to_string(), SourceRange::new(start, written.len())))
}

/// **A `using` directive being written**, read from the text before the cursor.
///
/// Two positions need two answers:
///
/// ```text
/// using nam|             the directive's own keyword — `namespace name;` rather than a namespace definition
/// using namespace std|   the namespace's name — a namespace, and never the vocabulary table
/// ```
///
/// The declaration is incomplete at every keystroke the question is asked for, so the parser may have no node for
/// it. The text from the last statement boundary is the evidence, and it is enough: a using-directive is only ever
/// written as `using namespace` followed by a namespace-name. Only a non-empty prefix of `namespace` is claimed at
/// the first position; after `using ` the ordinary name list still serves `using ns::f;` and `using Alias = T;`.
fn using_directive_at(
    root: &CppSyntaxNode,
    text: &str,
    offset: usize,
) -> Option<CompletionContext> {
    let before = text.get(..offset)?;
    let statement_start = before.rfind([';', '{', '}']).map_or(0, |at| at + 1);
    let statement = before.get(statement_start..)?.trim_start();
    let after_using = statement.strip_prefix("using")?;
    if !after_using.is_empty() && !after_using.starts_with(char::is_whitespace) {
        return None;
    }

    let rest = after_using.trim_start();
    if rest.is_empty() {
        return None;
    }
    if "namespace".starts_with(rest) {
        // The keyword is still being typed (or is complete with no space after it). Replacing the whole word is
        // what lets the snippet write the semicolon: `using nam|` → `using namespace name;`.
        let start = offset.checked_sub(rest.len())?;
        let end = word_end(text, offset);
        return Some(CompletionContext::UsingDirectiveKeyword {
            written: rest.to_string(),
            range: SourceRange::new(start, end.saturating_sub(start)),
        });
    }

    let after_namespace = rest.strip_prefix("namespace")?;
    if !after_namespace.starts_with(char::is_whitespace) {
        return None;
    }

    // After `namespace` this is an ordinary name position, with the qualifier rule as well: `using namespace
    // std::m` writes `std` as a qualifier and `m` as the name the cursor is in.
    let mut position = resolve::name_position_at(root, offset).unwrap_or_else(|| NamePosition {
        scope: String::new(),
        written: String::new(),
        range: SourceRange::new(offset, 0),
    });
    if position.scope.is_empty()
        && let Some(scope) = the_qualifier_written_before(text, position.range.start_offset)
    {
        position.scope = scope;
    }
    Some(CompletionContext::UsingDirective(position))
}

/// Where the identifier that the cursor is in or just past ends.
///
/// The cursor may be inside the word (`using nam|espace`); the replacement range has to cover the whole word or // spellchecker:disable-line
/// accepting a completion would leave its tail behind. A byte after the cursor is part of the word only when it is
/// an identifier character.
fn word_end(text: &str, offset: usize) -> usize {
    let mut end = offset;
    for character in text.get(offset..).unwrap_or_default().chars() {
        if character.is_alphanumeric() || character == '_' {
            end += character.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// **A designator**: the `.` written inside a braced initializer — `DecorSignHighlight conv = { .fl| }`.
///
/// It names a member of the **declared variable's** type and there is no object in the text at all, so the member
/// reader answers nothing and the completion falls through to the names in scope. Measured through `tools/inspect`
/// on
///
/// ```c
/// DecorSignHighlight conv = {
///   .
/// };
/// ```
///
/// which offered `f`, `DecorSignHighlight`, `case`, `catch`, … and none of `flags`, `priority`, `text`, `hl_id`.
///
/// # Why the text and not the tree
///
/// Because the parser has no initializer list here. A file being typed at is a file in recovery: measured on the
/// same fixture, the tree at the dot was `token "." → CompoundStat → Declaration(f)` — the `{ … }` and the
/// declarator were not nodes at all. What *is* written is unambiguous: a `.` with no object before it, back to the
/// declaration's `name = {`, and the nested braces between that declaration and the dot are a path (positional
/// elements, `.field =`, `[index] =`). The completion layer resolves that path through the declared type and the
/// struct definitions, so `.` inside `Field xs[] = {{ .| }}` lists `Field`'s fields rather than the array's.
fn the_designator_at(root: &CppSyntaxNode, text: &str, offset: usize) -> Option<CompletionContext> {
    let operator = resolve::operator_in(root, offset).or_else(|| {
        offset
            .checked_sub(1)
            .and_then(|before| resolve::operator_in(root, before))
    })?;
    // **Only `.`**: `->` names a pointer's pointee, which is never a designator.
    if operator.text() != "." {
        return None;
    }
    let dot = usize::from(operator.text_range().start());
    // **An object before the dot is an ordinary member access**, which the caller has already tried.
    if resolve::name_ending_before_an_operator(root, dot).is_some() {
        return None;
    }
    // **The outermost declaration whose initializer holds the dot.** A designator can be nested inside another
    // list or inside the value of a designator, so finding only the nearest `{` would read `.aaa = {` as the
    // declaration and take `.aaa` for a type. Walking outward skips those brace lists until the `=` before a
    // declaration is reached.
    let (open, of, array_dimensions) = the_initializer_declaration(text, dot)?;
    // **The path from that outer brace to this list.** Each nested `{` is a positional element, a `.field =`, or
    // an `[index] =`; the completion layer resolves those steps against the declared type and the struct's fields.
    let path = the_initializer_path(text, open, dot)?;

    // **The member being typed** — the word between the dot and the cursor, which is the prefix the list filters
    // on and the range a client replaces.
    let after = usize::from(operator.text_range().end());
    let written: String = text
        .get(after..offset)
        .unwrap_or("")
        .chars()
        .take_while(|character| character.is_alphanumeric() || *character == '_')
        .collect();
    Some(CompletionContext::Designator {
        of,
        array_dimensions,
        path,
        range: SourceRange::new(after, written.len()),
        written,
    })
}

/// **The declaration whose `{` is `open`** — `<type> <name>[] = {` — as its type spelling and array dimensions.
fn the_initializer_declaration(text: &str, dot: usize) -> Option<(usize, String, usize)> {
    let mut depth = 0i32;
    let mut at = dot;
    while at > 0 {
        let character = text[..at].chars().next_back()?;
        at -= character.len_utf8();
        match character {
            '}' => depth += 1,
            '{' if depth > 0 => depth -= 1,
            '{' => {
                if let Some((of, array_dimensions)) = declaration_before_the_initializer(text, at) {
                    return Some((at, of, array_dimensions));
                }
            }
            ';' if depth == 0 => return None,
            _ => {}
        }
    }
    None
}

/// `<type> <name>[] =` immediately before the brace at `open`; see [`the_initializer_declaration`].
fn declaration_before_the_initializer(text: &str, open: usize) -> Option<(String, usize)> {
    let before = text[..open].trim_end().strip_suffix('=')?.trim_end();
    let (declarator, array_dimensions) = without_trailing_arrays(before);
    let declarator = declarator.trim_end();
    if !declarator
        .chars()
        .next_back()
        .is_some_and(|character| character.is_alphanumeric() || character == '_')
    {
        return None;
    }
    let name_start = declarator
        .char_indices()
        .rev()
        .take_while(|(_, character)| character.is_alphanumeric() || *character == '_')
        .last()
        .map(|(at, _)| at)?;
    let type_start = declarator[..name_start]
        .rfind([';', '{', '}'])
        .map_or(0, |at| at + 1);
    let of = declarator[type_start..name_start].trim();
    // **A spelling this reader will not guess**: a call, a member access or an assignment is not a type. A pointer's
    // `*` is part of the type and is kept for the structured reader.
    if of.is_empty()
        || of.contains('(')
        || of.contains(')')
        || of.contains('=')
        || of.contains('.')
        || of.contains('-')
        || of.contains([';', '{', '}'])
    {
        return None;
    }
    Some((of.to_string(), array_dimensions))
}

/// `Field xs[2][3]` → `Field xs` and two dimensions; a declarator with no trailing `[...]` comes back unchanged.
fn without_trailing_arrays(declarator: &str) -> (&str, usize) {
    let mut end = declarator.len();
    let mut dimensions = 0;
    loop {
        let slice = declarator[..end].trim_end();
        if !slice.ends_with(']') {
            break;
        }
        let Some(open) = slice.rfind('[') else {
            break;
        };
        dimensions += 1;
        end = open;
    }
    (declarator[..end].trim_end(), dimensions)
}

/// The element fields of the path from the outer initializer at `open` to the dot.
fn the_initializer_path(text: &str, open: usize, dot: usize) -> Option<Vec<DesignatorStep>> {
    struct Frame {
        element: usize,
        element_start: usize,
        parentheses: usize,
        brackets: usize,
    }

    let mut stack = vec![Frame {
        element: 0,
        element_start: open + 1,
        parentheses: 0,
        brackets: 0,
    }];
    let mut path = Vec::new();
    let mut at = open + 1;

    while at < dot {
        let character = text[at..].chars().next()?;
        let next = at + character.len_utf8();
        if matches!(character, '"' | '\'') {
            at = skip_a_quoted_literal(text, at, dot);
            continue;
        }
        if character == '/' && text[at..].starts_with("//") {
            at = text[at..dot].find('\n').map_or(dot, |newline| at + newline);
            continue;
        }
        if character == '/' && text[at..].starts_with("/*") {
            at = text[at..dot]
                .find("*/")
                .map_or(dot, |close| at + close + "*/".len());
            continue;
        }

        let top = stack.len().saturating_sub(1);
        let (parentheses, brackets) = (stack[top].parentheses, stack[top].brackets);
        match character {
            '(' => stack[top].parentheses += 1,
            ')' => stack[top].parentheses = stack[top].parentheses.saturating_sub(1),
            '[' => stack[top].brackets += 1,
            ']' => stack[top].brackets = stack[top].brackets.saturating_sub(1),
            ',' if parentheses == 0 && brackets == 0 => {
                stack[top].element += 1;
                stack[top].element_start = next;
            }
            '{' if parentheses == 0 && brackets == 0 => {
                let element = stack[top].element;
                let segment = &text[stack[top].element_start..at];
                match designator_steps_in(segment) {
                    Some(steps) => path.extend(steps),
                    None => path.push(DesignatorStep::Element(element)),
                }
                stack.push(Frame {
                    element: 0,
                    element_start: next,
                    parentheses: 0,
                    brackets: 0,
                });
            }
            '}' if parentheses == 0 && brackets == 0 => {
                if stack.len() <= 1 {
                    return None;
                }
                stack.pop();
            }
            _ => {}
        }
        at = next;
    }
    Some(path)
}

/// The `.field` and `[index]` steps an element before a nested `{` writes, or `None` for a positional element.
fn designator_steps_in(segment: &str) -> Option<Vec<DesignatorStep>> {
    let before = segment.trim().strip_suffix('=')?.trim_end();
    let mut rest = before;
    let mut steps = Vec::new();
    while !rest.is_empty() {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix('.') {
            let name: String = after
                .chars()
                .take_while(|character| character.is_alphanumeric() || *character == '_')
                .collect();
            if name.is_empty() {
                return None;
            }
            steps.push(DesignatorStep::Field(name.clone()));
            rest = &after[name.len()..];
        } else if rest.starts_with('[') {
            let close = rest.find(']')?;
            steps.push(DesignatorStep::Index);
            rest = &rest[close + 1..];
        } else {
            return None;
        }
    }
    (!steps.is_empty()).then_some(steps)
}

/// Skip a string or character literal beginning at `start`; the cursor's own byte is a hard stop.
fn skip_a_quoted_literal(text: &str, start: usize, end: usize) -> usize {
    let Some(quote) = text[start..].chars().next() else {
        return end;
    };
    let mut at = start + quote.len_utf8();
    let mut escaped = false;
    while at < end {
        let Some(character) = text[at..].chars().next() else {
            break;
        };
        at += character.len_utf8();
        if escaped {
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == quote {
            break;
        }
    }
    at
}

/// **The member access the text says is here, when the tree does not.**
///
/// `full.` at the end of a line is a file being typed at, so the parser reports
/// `expected identifier after member access operator` and *recovers* — and what it recovers into is not always a
/// member access node whose range reaches the offset a client asks about. Measured on a live server: for the body
/// `int main() { std::string full; full. }` the tree at the offset **past** the operator reads as an ordinary name
/// position, so the completion answered with the **names in scope** — `printf`, `full`, `main`, every keyword —
/// which is what a user reported as "补全明显错误". A probe that asked at the byte right after the operator saw the
/// member access and offered the members, so the two disagreed about the same keystroke.
///
/// The text is the authority here and it is unambiguous: **an operator ending at the cursor, or as near to it as
/// the token boundary puts it**, is a member access with an empty name, whatever the recovery produced. `a . b` is
/// the same access as `a.b`, so spaces are stepped over rather than required to be absent; a **newline** is not,
/// because a `.` at the end of a line with the cursor at the start of the next one is a different (and more badly
/// damaged) shape, and guessing about it would put a member list in a place nobody typed.
///
/// What the tree is still asked for is the **object**, which is what a type is inferred from: the name written
/// before the operator, which is the shape this fallback exists for. `f(x).` and `arr[i].` are not this function's
/// business — the tree answers those, and when it does not the honest answer is nothing.
///
/// Only ever a *fallback*: a tree-produced access is used when there is one, and it knows its object exactly.
///
/// # The window, and why it is not "the cursor and the byte before it"
///
/// A client's cursor sits **between two bytes**, so "the operator is here" has two readings: the operator ends at
/// the cursor (`full2.|`) or the cursor is *on* the operator (`full2|.` where the cursor is drawn at the dot's
/// column). Asked as "which of these two offsets does the operator end at", the answer is neither for the second:
/// the walk steps back from the dot's own byte, lands before the operator, and finds `full2` rather than a `.`.
/// Measured on a live server, that one-off is the difference between 55 members and the four names in scope.
///
/// So the question is asked of the **operator**, not of the cursor: a window of three bytes, and any of them having
/// a `.` or `->` end there is the answer. Three is what the two readings need plus the byte between them, and the
/// window cannot reach anything else — the operator is adjacent to the cursor by construction, because that is what
/// "the cursor is after the operator" means.
fn member_access_from_the_text(root: &CppSyntaxNode, offset: usize) -> Option<MemberAccess> {
    // The operator, asked of the two offsets a cursor on it can be: the reader has just typed it (`full2.|`) or the
    // caret is drawn **on** its column (`full2|.`). One function rather than two branches, because both are
    // "the operator next to this cursor" and neither is special.
    let operator = resolve::operator_in(root, offset).or_else(|| {
        offset
            .checked_sub(1)
            .and_then(|before| resolve::operator_in(root, before))
    })?;
    let at = usize::from(operator.text_range().end());

    // **The object: the name before the operator.** Asked of the *tree* so that a qualified spelling comes back as
    // one node — `std::string` and not `string` — because the type of `std::string::size_type` is a question about
    // the whole name.
    let object = resolve::name_ending_before_an_operator(root, at)?;

    // **`->` is not `.`, and this was hard-coded `false`.** The flag is what makes the members of a
    // `std::shared_ptr<std::string>` be the `std::string`'s members (`operator->` followed) rather than the
    // `shared_ptr`'s own. The operator's own spelling is the only evidence there is, and it is one token to read.
    let arrow = operator.text().to_string().ends_with('>');

    Some(MemberAccess {
        object,
        member: String::new(),
        member_range: SourceRange::new(at, 0),
        arrow,
    })
}

/// The directive context at `offset`, when the cursor is inside a `PreprocessorDirective`.
///
/// Read from the directive's own **text** rather than from its tokens, and the reason is that a directive being
/// typed is not a directive the grammar recognises: `#inc` is a `#` followed by an identifier the parser has no
/// rule for, and a reading built on the parsed shape would answer nothing at the one keystroke that asks. The text
/// from the `#` to the cursor is what a preprocessor would see, so that is what this splits.
///
/// # The node is not required, and requiring it was the defect
///
/// This used to start with `node_ancestor_of_kind(root, offset, PreprocessorDirective)?` — **the one node the
/// sentence above says is missing at the keystroke being answered**. The result was that `#inc` fell through to the
/// ordinary name position, the list came back as the vocabulary (which happens to hold a *snippet* named `include`,
/// from `table.rs`), and the assertion that caught it read
/// `the edit starts at the i of inc: left: 0, right: 1` — the replacement range came from the snippet's own
/// insertion point at offset 0 rather than from the directive's name.
///
/// So the node is used when the grammar made one — a complete `#include <vector>` is a directive the parser knows —
/// and the **line's own text** is used when it did not. Both give the same two things: the text of the directive and
/// where it starts in the tree's coordinates.
/// **The directive line containing `offset`, read from the written token stream.**
///
/// A directive is a rule about lines, not a C++ construct. Scanning the tokens handles continuation lines, a
/// directive being typed (`#inc`), and the trailing comment that is not part of the directive's own line — all
/// without asking the C++ parser to recognise a `#` line.
fn directive_line(text: &str, offset: usize) -> Option<(String, usize, usize)> {
    let (tokens, _) = lex(text, &LexerConfig::default());
    let directives = preprocess::directive::scan_directives(text, &tokens);
    let directive = directives.iter().find(|directive| {
        let start = directive.line.start_offset;
        // The scanner's `line` ends at the last real token; a cursor after the trailing space of `#include ` is
        // still on the line (and may be before a comment, which the comment check already handled).
        let end = text[directive.line.end_offset()..]
            .find('\n')
            .map_or(text.len(), |at| directive.line.end_offset() + at);
        offset >= start && offset <= end
    })?;
    let start = directive.line.start_offset;
    let end = text[directive.line.end_offset()..]
        .find('\n')
        .map_or(text.len(), |at| directive.line.end_offset() + at);
    Some((text.get(start..end)?.to_string(), start, end))
}
pub(crate) fn directive_at(text: &str, offset: usize) -> Option<CompletionContext> {
    let (text, start, end) = directive_line(text, offset)?;

    // The text from the `#` to the cursor. `get` rather than a slice, so a cursor that is not on a character
    // boundary (possible in a directive holding a non-ASCII identifier) answers `Nothing` instead of panicking.
    let cut = offset.clamp(start, end).saturating_sub(start);
    let Some(before) = text.get(..cut) else {
        return Some(CompletionContext::Nothing);
    };

    // `#` and the optional space before the name: the answer is the name of the directive itself.
    let after_hash = before.strip_prefix('#')?;
    let bare = after_hash.trim_start();

    // Nothing after the `#` at all, or a partial word that no space has ended yet: the directive's own name.
    // The one case this is not the answer is a **complete** name followed by a space — `#include |` — which is the
    // argument, and `include` is the only argument that has a vocabulary worth offering. `#define |` and
    // `#ifdef |` take an arbitrary name, which is the ordinary name position rather than a directive one.
    let name_ends_at = bare.find(char::is_whitespace);
    let (name, rest) = match name_ends_at {
        Some(at) => (&bare[..at], Some(bare[at..].trim_start())),
        None => (bare, None),
    };

    let complete = name_ends_at.is_some();

    if !complete {
        // The spelling is being typed, and the replacement covers what of it is written.
        let written_at = start + (before.len() - name.len());
        return Some(CompletionContext::DirectiveName {
            written: name.to_string(),
            range: SourceRange::new(written_at, name.len()),
        });
    }

    // A complete name followed by only whitespace — `#include ` with the cursor right after the space — has an
    // argument whose first character has not been typed, and `#define` is the same shape with an ordinary name.
    let Some(rest) = rest else {
        return Some(CompletionContext::DirectiveArgument {
            written: String::new(),
            range: SourceRange::new(offset, 0),
        });
    };

    match name {
        // **A `#define` has three positions, not one**: the macro's name (a name to complete), its parameter list
        // (names being *declared* — nothing to offer) and its replacement list (where the parameters and the macros
        // already defined are the vocabulary).
        "define" => Some(define_at(rest, start, before.len(), offset)),
        // **A condition completes macros**, not the program's names: `#if` is decided before any declaration exists,
        // so a function or a class name there is a word the condition can never mean.
        "if" | "elif" | "ifdef" | "ifndef" | "undef" => Some(condition_argument(
            rest,
            start + before.len() - rest.len(),
            before.len(),
            offset,
        )),
        "include" | "include_next" | "pragma" | "line" | "error" | "warning" | "assert"
        | "unassert" => Some(header_or_name(name, rest, start, before.len(), offset)),
        // Every other directive — `#else`, `#endif`, the null directive — takes no argument, and a list there is
        // a list of names that cannot follow it.
        _ => Some(CompletionContext::Nothing),
    }
}

/// **Where the cursor is in a `#define`** — the name, the parameter list, or the replacement list.
///
/// `rest` is everything after `#define `, `directive_start` is the `#`, `written_before_cursor` is how much of the
/// directive is behind the cursor, and `offset` is the cursor.
fn define_at(
    rest: &str,
    directive_start: usize,
    written_before_cursor: usize,
    offset: usize,
) -> CompletionContext {
    let argument_at = directive_start + written_before_cursor - rest.len();

    // **The body of the macro from `from`**, with the token at the cursor and the `qualifier::` in front of it.
    //
    // One closure rather than three copies: the three positions a replacement list can be reached from (an
    // object-like macro, a parameterised one, and a parenthesis that turned out to be body text) differ only in where
    // the body starts and which parameters are in scope, and a copy per position is how the qualifier would come to be
    // dropped at two of them.
    let body = |from: usize, at: usize, parameters: Vec<String>| {
        let (written, range) = segment_written(&rest[from..], at, offset);
        let qualifier = the_qualifier_before(&rest[from..], at, range);
        CompletionContext::MacroBody {
            written,
            range,
            parameters,
            qualifier,
        }
    };

    // The macro's name: the first identifier of the directive.
    let name_length = rest
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .unwrap_or(rest.len());

    let after_the_name = &rest[name_length..];
    let Some(open) = after_the_name.find('(') else {
        // An object-like macro has no parameter list, so everything after the name is the body.
        if rest.len() <= name_length {
            let (written, range) = segment_written(rest, argument_at, offset);
            return CompletionContext::DirectiveArgument { written, range };
        }
        return body(name_length, argument_at + name_length, Vec::new());
    };

    // The parameter list, if the parenthesis really follows the name: `#define F (x)` is an object-like macro whose
    // body starts with a parenthesis, and the space before it is what tells the two apart.
    let space_before_the_paren = after_the_name[..open]
        .chars()
        .any(|character| character.is_whitespace());
    if space_before_the_paren {
        return body(name_length, argument_at + name_length, Vec::new());
    }

    let Some(close) = after_the_name.find(')') else {
        // Typing the parameter list: the names are being declared, so there is nothing to offer.
        return CompletionContext::Nothing;
    };
    let parameters: Vec<String> = after_the_name[open + 1..close]
        .split(',')
        .map(|parameter| parameter.trim().to_string())
        .filter(|parameter| !parameter.is_empty() && parameter != "...")
        .collect();

    // Inside the parameter list itself: nothing to complete.
    if written_before_cursor <= name_length + close + 1 {
        return CompletionContext::Nothing;
    }

    body(
        name_length + close + 1,
        argument_at + name_length + close + 1,
        parameters,
    )
}

/// **The `qualifier::` written in front of the token at `range`** — `std` in `std::cou` and `ns::inner` in
/// `ns::inner::Va`, read from the directive's own text.
///
/// There is no tree here: a replacement list is preprocessor text, and the parser reads it as one, so the only thing
/// that says `std::` is a namespace is the text. An empty answer means the name is unqualified, which is the ordinary
/// case and the one that keeps the macro's own vocabulary in front.
fn the_qualifier_before(rest: &str, at: usize, range: SourceRange) -> String {
    let is_a_name_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let end = range.start_offset.saturating_sub(at).min(rest.len());
    let before = rest[..end].trim_end();

    // Back over `ident::` groups: the last one first, so `ns::inner::` answers `ns::inner` and not `inner`.
    let mut head = before;
    let mut start = before.len();
    while let Some(before_the_colons) = head.strip_suffix("::") {
        let trimmed = before_the_colons.trim_end();
        let mut begin = trimmed.len();
        while begin > 0 && is_a_name_byte(trimmed.as_bytes()[begin - 1]) {
            begin -= 1;
        }
        // A `::` with no identifier in front of it (`::` at file scope) is not a qualifier.
        if begin == trimmed.len() {
            break;
        }
        start = begin;
        head = &trimmed[..begin];
    }

    if start >= before.len() {
        return String::new();
    }
    // The spelling the scope has, without the `::` that introduced the name: `std::cout`'s qualifier is `std`, which
    // is the name the index and the scope tree answer to.
    before[start..].trim_end_matches(':').to_string()
}
/// What follows a directive's name: a header name for `#include`, and an ordinary name for the rest.
fn header_or_name(
    directive: &str,
    rest: &str,
    directive_start: usize,
    written_before_cursor: usize,
    offset: usize,
) -> CompletionContext {
    // Where the argument starts in the file: the directive's `#`, plus what was written before the argument, plus
    // the whitespace between them.
    let argument_at = directive_start + written_before_cursor - rest.len();

    // **An unterminated argument is not a header name.** `#include vec|` is a directive whose argument has not
    // begun — a compiler reads the delimiter, not the spelling — so the answer there is the names in scope (a
    // macro) rather than every header on the search path whose name contains `vec`, which on a real toolchain is
    // hundreds of items offered for a word the user is not writing.
    if directive != "include" && directive != "include_next" {
        let (written, range) = segment_written(rest, argument_at, offset);
        return CompletionContext::DirectiveArgument { written, range };
    }

    let delimiter = rest
        .chars()
        .next()
        .filter(|first| *first == '<' || *first == '"');

    if delimiter.is_none() {
        let (written, range) = segment_written(rest, argument_at, offset);
        return CompletionContext::DirectiveArgument { written, range };
    }

    let inner = &rest[1..];

    // The name is closed when the matching delimiter is already there: `#include <vector>` with the cursor at the
    // end has nothing to complete, and offering headers there would insert a second name.
    let closer = match delimiter {
        Some('<') => Some('>'),
        Some('"') => Some('"'),
        _ => None,
    };
    let closed = closer.is_some_and(|closer| inner.contains(closer));

    // The prefix is what lies **before the cursor**, which for a cursor in the middle of a header name
    // (`#include <vec|tor>`) is the part that filters while the range covers the whole spelling.
    let (written, range) = segment_written(inner, argument_at + 1, offset);

    CompletionContext::Include {
        written,
        delimiter,
        closed,
        range,
    }
}

/// The name written at `rest`, split into what is before the cursor and the range that replaces it.
///
/// The same rule [`NamePosition`] applies to a name segment, for the same reason: what filters is the part before
/// the cursor, and what a client replaces is the whole token — a cursor in the middle of `ve|ctor` filters by `ve`
/// and replaces `vector`.
fn segment_written(rest: &str, at: usize, offset: usize) -> (String, SourceRange) {
    // **The token the cursor is in**, found from the cursor rather than from the start of the text. It used to find
    // the *first* token of `rest` and then clamp the cursor into it, which is right only while the cursor is in that
    // one: a replacement list that begins with whitespace (`#define LOG(value) std::cout`) answered an empty prefix
    // for every position in it — measured with `inspect complete` at the cursor after `std::`, `prefix \`\`` — and no
    // directive's body is written without a space after the macro's parameter list.
    let cursor = offset.saturating_sub(at).min(rest.len());
    let bytes = rest.as_bytes();
    let is_name = |byte: u8| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'.' | b'/' | b'-')
            // A non-ASCII byte belongs to an identifier's spelling more often than not, and splitting one is worse
            // than including a stray byte: the range would be half a character.
            || byte >= 0x80
    };

    let mut start = cursor;
    while start > 0 && is_name(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = cursor;
    while end < rest.len() && is_name(bytes[end]) {
        end += 1;
    }

    (
        rest[start..cursor].to_string(),
        SourceRange::new(at + start, end - start),
    )
}

/// Is this token — or the comment it belongs to — prose rather than code?
///
/// # The boundary, which is the whole of the subtlety
///
/// `cpp_parser::token_at` is **right-biased**: an offset at a token's end is the *next* token's start, and past the
/// last token it is `None`. So `// a note|` with the newline still to come lands on the newline and is prose, while
/// the same cursor at the end of the file — `// a note|` and nothing after — lands on nothing at all and would be
/// read as code. The strict `start < offset < end` test below is what makes the two agree: an offset that merely
/// *touches* a comment's end is not inside it, and a cursor on a line of its own after a comment is a name
/// position like any other.
///
/// A **doc comment** is the exception the ancestor walk exists for: its text is re-lexed into finer tokens by the
/// documentation layer, so a cursor inside `/// a note` is not on a `LineComment` token at all — the question has
/// to be asked of the ancestors as well.
fn inside_a_comment_or_a_literal(root: &CppSyntaxNode, offset: usize) -> bool {
    let Some(token) = token_at(root, offset) else {
        return false;
    };

    if matches!(
        CppTokenKind::from(token.kind()),
        CppTokenKind::LineComment
            | CppTokenKind::BlockComment
            | CppTokenKind::StringLiteral
            | CppTokenKind::CharLiteral
    ) {
        let range = source_range(token.text_range());
        return range.start_offset < offset && offset < range.end_offset();
    }

    token
        .parent_ancestors()
        .any(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::DocComment)
}

/// **The name being typed in a condition** — `#if VERS|`, `#if defined(VERS|`, or the blank after the operator.
///
/// `segment_written` is handed the text from the argument`s start to the cursor and answers the word the cursor is
/// in; the `>`/`<`/`!`/`(`/`)` of an expression are not name characters, so a condition like
/// `#if VERSION >= 3 && defined(FEATURE|)` needs no special case — the word is whatever follows the last one.
fn condition_argument(
    rest: &str,
    at: usize,
    written_before_cursor: usize,
    offset: usize,
) -> CompletionContext {
    let _ = written_before_cursor;
    let trimmed = rest.trim_start();
    let skipped = rest.len() - trimmed.len();

    // **The word the cursor is in**, which is not the first word of the argument: `defined(FEATU|)` has `defined`
    // in front of it, and answering with that word would offer the operators for a name being typed.
    let word_start = trimmed
        .rfind(|character: char| {
            !(character.is_alphanumeric()
                || character == '_'
                || character == '.'
                || character == '/'
                || character == '-')
        })
        .map_or(0, |found| found + 1);
    let (written, range) =
        segment_written(&trimmed[word_start..], at + skipped + word_start, offset);
    CompletionContext::Condition { written, range }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse_with_directives;

    use cpp_parser::CppTokenKind;
    use cpp_parser::ParserConfig;
    use cpp_parser::token_at;

    /// The context at a cursor written as `|` in the fixture — one marker per fixture, and the offset is where
    /// the marker is once it has been removed.
    fn context_in(source: &str) -> (CompletionContext, usize, String) {
        let offset = source.find('|').expect("the fixture marks the cursor");
        let text = source.replace('|', "");
        let root = parse_with_directives(&text, ParserConfig::default()).get_red_root();

        (context_at(&root, &text, offset), offset, text)
    }

    #[test]
    fn a_member_access_is_a_member_context() {
        let (context, ..) = context_in("void f() { Widget w; w.| }\n");
        assert!(
            matches!(context, CompletionContext::Member(_)),
            "{context:?}"
        );
    }

    #[test]
    fn a_qualified_name_is_a_qualified_context() {
        let (context, ..) = context_in("void f() { ns::| }\n");
        match context {
            CompletionContext::Qualified(position) => assert_eq!(position.scope, "ns"),
            other => panic!("a `::` names a scope: {other:?}"),
        }
    }

    /// **The qualifier is read from the text when the tree does not answer it** — the real-file shape: a whole file with
    /// `import std;`, a `main`, and then `std::ve` at the end of another function. Measured on
    /// `C:\Users\zc\Desktop\cpp_modules\src\main.cpp`, the node-based reading came back `Name { scope: "", written:
    /// "ve" }`, and the list that followed was the file's own vocabulary. The `::` is in the text either way.
    #[test]
    fn a_qualifier_is_read_from_the_text_when_the_tree_misses_it() {
        let source = "int main() {\n    return 0;\n}\n\nvoid probe() {\n    std::ve|\n}\n";
        let (context, ..) = context_in(source);
        match context {
            CompletionContext::Qualified(position) => {
                assert_eq!(position.scope, "std", "the `::` names `std`");
                assert_eq!(position.written, "ve");
            }
            other => panic!("`std::ve` names a scope: {other:?}"),
        }
    }

    /// **A half-written name after a `::` is still a qualified context** — the reader typed `std::s` and means the
    /// names of `std`, which is the shape every editor meets on the second keystroke after `::`. Measured on the
    /// reader's project: it was read as an ordinary name with **no scope**, and the list that followed was the file's
    /// own vocabulary (`struct`, `switch`, `scanf`), not `std`'s.
    #[test]
    fn a_half_written_name_after_a_scope_is_still_qualified() {
        let (context, ..) = context_in("void f() { std::s| }\n");
        match context {
            CompletionContext::Qualified(position) => {
                assert_eq!(position.scope, "std", "the scope is written");
                assert_eq!(
                    position.written, "s",
                    "and the name being typed is its tail"
                );
            }
            other => panic!("`std::s` names a scope: {other:?}"),
        }
    }

    #[test]
    fn a_bare_cursor_is_a_name_context() {
        let (context, ..) = context_in("void f() { int x = | }\n");
        match context {
            CompletionContext::Name(position) => {
                assert!(position.scope.is_empty(), "no qualifier was written");
            }
            other => panic!("a cursor in an expression is a name position: {other:?}"),
        }
    }

    #[test]
    fn a_comment_is_not_code() {
        let (context, ..) = context_in("// a note |here\nint x;\n");
        assert!(matches!(context, CompletionContext::Nothing), "{context:?}");
    }

    /// The other side of the same boundary: a cursor at the **end** of a comment is at the start of what comes
    /// next, which is code. `#include <vector> // the header|` with the newline still to come is the case this
    /// exists for — the newline is not trivia to a right-biased token lookup.
    #[test]
    fn the_end_of_a_comment_is_not_inside_it() {
        let (context, ..) = context_in("int a; // a note|\n");
        assert!(
            matches!(context, CompletionContext::Name(_)),
            "the position after a comment is a name position: {context:?}"
        );
    }

    /// A `///` comment is re-lexed by the documentation layer, so its text is not one token — the ancestor walk is
    /// what catches a cursor inside it.
    #[test]
    fn a_doc_comment_is_not_code_either() {
        let (context, ..) = context_in("/// a note |here\nint x;\n");
        assert!(matches!(context, CompletionContext::Nothing), "{context:?}");
    }

    #[test]
    fn a_string_literal_is_not_code() {
        let (context, ..) = context_in("const char* s = \"hello |\";\n");
        assert!(matches!(context, CompletionContext::Nothing), "{context:?}");
    }

    #[test]
    fn a_hash_is_the_directives_own_name() {
        let (context, ..) = context_in("int x;\n#|\n");
        match context {
            CompletionContext::DirectiveName { written, .. } => assert!(written.is_empty()),
            other => panic!("a lone `#` asks for a directive: {other:?}"),
        }
    }

    #[test]
    fn a_partial_directive_name_is_replaced_not_extended() {
        let (context, offset, _) = context_in("int x;\n#inc|\n");
        match context {
            CompletionContext::DirectiveName { written, range } => {
                assert_eq!(written, "inc", "what has been typed filters the list");
                assert_eq!(range.start_offset, offset - 3, "and the edit replaces it");
                assert_eq!(range.length, 3);
            }
            other => panic!("`#inc` is the directive's own name: {other:?}"),
        }
    }

    #[test]
    fn an_include_asks_for_a_header() {
        let (context, ..) = context_in("#include <vec|\n");
        match context {
            CompletionContext::Include {
                written,
                delimiter,
                closed,
                ..
            } => {
                assert_eq!(written, "vec");
                assert_eq!(delimiter, Some('<'));
                assert!(!closed);
            }
            other => panic!("after `#include` the answer is headers: {other:?}"),
        }
    }

    #[test]
    fn a_closed_include_has_nothing_to_complete() {
        let (context, ..) = context_in("#include <vector>|\n");
        match context {
            CompletionContext::Include { closed, .. } => assert!(closed),
            other => panic!("{other:?}"),
        }
    }

    /// **A directive's argument with no delimiter is not a header** — a compiler reads `<` or `"`, not the
    /// spelling, so `#include vec|` is a directive whose argument is an ordinary name (a macro somebody wrote) and
    /// not a request for every header on the search path whose name contains `vec`.
    #[test]
    fn an_include_without_a_delimiter_is_an_ordinary_name_position() {
        let (context, ..) = context_in("#include vec|\n");
        match context {
            CompletionContext::DirectiveArgument { written, .. } => assert_eq!(written, "vec"),
            other => panic!("no delimiter was written: {other:?}"),
        }
    }

    #[test]
    fn an_include_with_the_cursor_after_the_delimiter_has_an_empty_prefix() {
        let (context, ..) = context_in("#include <|\n");
        match context {
            CompletionContext::Include {
                written, delimiter, ..
            } => {
                assert!(written.is_empty(), "nothing is written yet");
                assert_eq!(delimiter, Some('<'));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_endif_takes_no_argument() {
        let (context, ..) = context_in("#endif |\n");
        assert!(matches!(context, CompletionContext::Nothing), "{context:?}");
    }

    #[test]
    fn a_define_argument_is_an_ordinary_name_position() {
        let (context, ..) = context_in("#define |\n");
        assert!(
            matches!(context, CompletionContext::DirectiveArgument { .. }),
            "{context:?}"
        );
    }

    #[test]
    fn a_member_access_with_nothing_after_the_operator_is_read_from_the_text() {
        // The shape a live server gets and a fixture test can miss: `full.` at the end of a line, with the cursor
        // the client reports for it. The tree's recovery is free to lose the access node here, so this asks the
        // textual fallback **directly** — the layer above asks the tree first and only comes here when the tree
        // answers nothing.
        //
        // **Every offset that is on the operator**, because that is the set a client can send: the `.` itself and
        // the byte after it. Measured on a live server, the completion at the byte *after* the operator answered
        // `Name` — the names in scope — which is what this test is here to keep from happening.
        let source = "#include <string>\nint main() {\n    std::string full;\n    full.\n;\n}\n";
        let root = parse_with_directives(source, ParserConfig::default()).get_red_root();

        let dot = source.find("full.").expect("the fixture") + "full".len();
        assert_eq!(&source[dot..dot + 1], ".", "the fixture's operator");

        for offset in [dot, dot + 1] {
            let access = member_access_from_the_text(&root, offset).unwrap_or_else(|| {
                panic!(
                    "the offset {offset} is on the `.` at {dot} and must read as a member access; the token there \
                     is {:?} and the object before the operator is {:?}",
                    token_at(&root, offset)
                        .map(|token| (CppTokenKind::from(token.kind()), token.text().to_string())),
                    resolve::name_ending_before_an_operator(&root, dot + 1)
                        .map(|node| node.text().to_string()),
                )
            });

            assert_eq!(access.object.text().to_string(), "full");
            assert!(access.member.is_empty(), "nothing is written after the dot");
            assert_eq!(
                access.member_range.start_offset,
                dot + 1,
                "and the name goes immediately after the operator"
            );
        }
    }
}

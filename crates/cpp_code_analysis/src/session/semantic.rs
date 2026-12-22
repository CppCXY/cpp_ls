//! Semantic classification: **what each name in a file is**, as far as this analysis can tell.
//!
//! A semantic highlighter's question is asked once per identifier in a file, and the honest cheap answer is "what
//! does this name resolve to" — the question this crate already answers everywhere else, through the scope tree for
//! a name written here and through the index for one a header declares. Nothing here is a new reading of the
//! language. What it is, is the **bulk form** of that question:
//!
//! ```text
//! for every identifier token, in source order:
//!   1. is it the name a declaration gives itself?      the scope tree's bindings carry the name's own span, so
//!                                                      this is one hash lookup  →  `declaration: true`
//!   2. is it a `#define` this file writes?             the directive list, which is also the only layer that can
//!                                                      answer for a macro — a macro is not a declaration
//!   3. otherwise, which declaration does it refer to?  `sema::resolve::definition_at` — this file's own scopes —
//!                                                      and then the index, asked **once per distinct spelling**
//!   4. and if nothing answers                        **no** classification: a colour is a claim, and this layer
//!                                                      only makes claims it can support
//! ```
//!
//! # Why the reference question, and not a spelling map
//!
//! The first version of this module answered step 3 by **spelling**: it built a map from "what this file declares",
//! keyed by the declared name, and classified every use of that spelling as if it named that declaration. It is
//! cheap — one map, no lookup — and it is wrong in the ways a reader notices first:
//!
//! ```text
//! struct Widget { int size; };        the use of `size` in `scale` refers to the **parameter**, and the use of
//! int size(int value);                `size` in `area` is a member of `Widget`. A map keyed on the spelling
//! int scale(Widget& w, int size) {    cannot tell either of them apart from the file-scope function that
//!     return w.size * size;           happens to share the spelling, so it drew all three as `Function`.
//! }
//! ```
//!
//! The correction is not a better guess at the same question — it is asking the question the answer is a fact
//! about, which this crate already knows how to ask. Both misclassifications are pinned as tests
//! (`tests/semantic.rs`), and the vocabulary that falls out of it ([`Provenance`]) is what the probe prints.
//!
//! # Where each answer comes from, said out loud
//!
//! Each [`Name`] carries its [`Provenance`], because "the scope tree says so" and "the index says so" are answers
//! with different strengths: the first is a binding with a kind, the second a summary fact whose kind is coarser (a
//! parameter of a function in another file arrives as a local variable — the summary does not keep the
//! distinction). A consumer that wants to draw only what is certain can filter on it, a probe can print it, and a
//! reader of a bug report can see which layer answered.
//!
//! # Why the file's own answer is never second-guessed
//!
//! [`definition_at`] implements C++ ordinary lookup over one file's scopes — the shadowing rule, the enclosing
//! scopes, `using namespace` targets. Whatever it finds **is** what the name means in this file, so the index is not
//! consulted on top of it: an index keyed on bare names cannot see a scope, and asking it would replace a known
//! answer with a coarser one. The index is asked exactly when the file's scopes have nothing to say, which is the
//! case it exists for: a name a header declares.
//!
//! A name the file declares somewhere but **cannot see from here** is the same rule read the other way, and it is
//! why the step below does not fall through to the index on a miss: what the file declares under that spelling is
//! either out of scope at this position or a member of a class, and an index keyed on bare names would answer with
//! some *other* declaration that happens to share the spelling.
//!
//! # What a name is *not* classified by
//!
//! Nothing here asks the parser whether a name stands in a type position. `Widget w;` and `Widget(1)` are a type
//! and a constructor call, and the tree shape differs — but the *kind* a highlighter wants is the one the
//! **declaration** has, and reading it from the declaration is how the two spellings agree. A name the analysis
//! cannot place at all gets no classification rather than a guess from its shape.
//!
//! # What the answer depends on, and what it does not
//!
//! The file's text, its scope tree, and the index — not the cursor, and not the client. A file whose includes have
//! not been read yet answers with **fewer** classifications rather than with different ones: a smaller index
//! resolves fewer spellings, and every name this file declares itself is answered the same way whatever the index
//! holds.
//!
//! # What it costs, and where that was measured
//!
//! `examples/semantic_probe.rs` is the instrument, and it prints the time and the distribution of the answers by
//! [`Provenance`]. Measured on the MinGW standard-library closure (356 files, the 45 largest classified, 19 797
//! identifiers, release): **35 ms for 5 591 classifications — 1.8 µs per identifier**. Three findings from building
//! it are worth keeping, because each one was two orders of magnitude away from where it looked:
//!
//! ```text
//! · a tree descent per spelling                  600 ms of a 630 ms pass. `qualified_name_at` walks down to the
//!                                                offset, which is the right price for a cursor and the wrong one
//!                                                for every name in a file — see `qualified_names`
//! · a member access rejected by reading it        `(a && b)` parses as the same node kind `w.size` does, so a
//!                                                header of 447 `#if defined(…)` conditions paid a subtree walk per
//!                                                condition to learn there is no member access in it
//! · a scope walk for a name no scope binds        one `HashSet` of the spellings this file declares is the filter
//! ```

use crate::FactGuard;
use crate::ProjectLanguage;
use crate::Visibility;
use crate::ascend;
use crate::index;
use crate::index::types::ComputedType;
use crate::preprocess;
use crate::sema;
use cpp_parser::CppDeclSpecifierSeq;
use cpp_parser::CppExpr;
use cpp_parser::CppInitDeclarator;
use cpp_parser::CppNameExpr;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::CppTokenData;
use cpp_parser::LexerConfig;
use cpp_parser::is_trivia;
use cpp_parser::lex;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use cpp_parser::{CppTokenKind, SourceRange};

use crate::index::project::IndexedKind;
use crate::preprocess::directive::Directive;
use crate::sema::resolve::definition_at;
use crate::sema::symbol::{Binding, BindingKind, Known, ScopeId, ScopeKind, ScopeTree};
use cpp_parser::CppAstNode;

use crate::{DeclKind, FileView, ProjectIndex};

/// What a name is, in as many kinds as this analysis can honestly tell apart.
///
/// The set is chosen against what a client can draw (the protocol's own token types) rather than against the
/// model: a caller maps these onto its legend, and a kind nobody can draw is a kind that should not be here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NameKind {
    Namespace,
    Type,
    /// A template parameter: a type *name* that is not a type.
    TypeParameter,
    /// An enumerator: `Red` in `enum { Red }`.
    EnumMember,
    /// A free function, or a function this layer cannot see the owner of.
    Function,
    /// A function declared in a class — a member function, a constructor, a destructor, an operator.
    Method,
    Variable,
    /// **A field of a class** — a variable whose binding lives in a class scope. The protocol has a token type of its
    /// own for it because a client draws it differently from a local, and the index's scoped variable is the same
    /// answer one file further out (a namespace variable is coloured the same way, which is the price already paid for
    /// std::to_string being a method).
    Property,
    /// **A variable template** — `template <class T> constexpr bool is_trivially_assignable_v = …`.
    ///
    /// A kind of its own because a reader sees one: the bare name is not a value (`is_trivially_assignable_v<A, B>`
    /// is), and a theme that draws it exactly like a `constexpr bool` says it can be used as one. A *use* that
    /// resolves to the template is drawn with it too — the name refers to the template either way.
    VariableTemplate,
    /// A function parameter, which the scope model can tell from a local (see [`classified_names`]).
    Parameter,
    /// A name this file `#define`s.
    Macro,
    /// **A keyword written inside an `@code` block of a documentation comment** — where an example is code.
    ///
    /// The one name this layer reports for *text in a comment*. A code block is an example of the language, and a
    /// reader expects `for` and `return` inside it to look like `for` and `return` — the tree has no tokens there
    /// (a comment is trivia), so the only layer that can say so is this one, which has the file's text.
    Keyword,
}

/// Where a classification came from — which layer answered, and therefore how strong the answer is.
///
/// Not decoration: these are different kinds of evidence, and a consumer that has to decide whether to draw a name
/// at all needs to be able to tell them apart. See the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provenance {
    /// **This identifier is the name a declaration gives itself** — the strongest answer there is, and the only
    /// one that sets [`Name::declaration`] without a heuristic.
    DeclaredHere,
    /// The name resolves to a declaration in **this file**, found by the scope tree: a local, a parameter, a
    /// member of a class written here, a file-scope function. The binding carries the exact kind, which is what
    /// makes a parameter distinguishable from a local.
    Held,
    /// The name resolves to a declaration the **index** holds — in this file or in a header this file includes.
    /// A summary's kind is coarser than a binding's, so this is the weaker of the two resolved answers.
    Found,
    /// The name is a `#define` written in this file. A use of it is classified too, because a macro is a name like
    /// any other to a reader — and the one this file writes is the one in front of them.
    Macro,
    /// The token is a language builtin whose spelling the lexer hands over as an identifier — `wchar_t`,
    /// `char8_t`, `char16_t`, `char32_t`. There is no declaration to point at, but the colour must still be a type.
    Builtin,
}

/// One name in a file, with what it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    /// The name's own span — the identifier token, not the declaration around it.
    pub range: SourceRange,
    pub kind: NameKind,
    /// Is this where the name is declared, rather than a use of it?
    ///
    /// The one modifier this layer could set at first, and it is the one a reader benefits from most: clients draw a
    /// declaration in a different weight, which is how "where does this come from" is answered at a glance.
    pub declaration: bool,
    /// **What else is true of the declaration**, where the file's own text says so. See [`NameModifier`].
    pub modifiers: Vec<NameModifier>,
    /// Which layer answered, and by which rule — see [`Provenance`].
    pub provenance: Provenance,
}

/// **A property of a name that is not its kind** — what a client draws as a *modifier* beside the colour.
///
/// The protocol has a fixed set of these and a client declares which it can draw, so this is chosen against that set
/// rather than against the language: `readonly` for a `const` object, `static` for one with internal linkage or no
/// instance, `deprecated` for a declaration that says so.
///
/// # Why only the file's own declarations can answer for a use
///
/// Because a modifier is a fact about a **declaration**, and the only declarations whose specifier tokens this
/// layer can read are the ones in the file in hand. A use that resolves to such a declaration — `const std::string
/// text`, then `text.empty()` — carries the declaration's modifiers too, because it names the same object; reading
/// them at the use's own offset would be wrong (the enclosing declaration is not necessarily the one that binds the
/// name). A declaration reached only through the index carries a kind, a scope and a type — and none of those is
/// "is this object `const`" — so a use of a header's `const` variable is drawn without the modifier rather than
/// with a guess. That is the direction this whole module fails in: a colour missing is a colour the client's own
/// theme supplies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NameModifier {
    /// A `const` object: the declaration's own specifiers say so.
    ReadOnly,
    /// `static`, at file scope or in a class.
    Static,
    /// A declaration marked deprecated — `[[deprecated]]` or the MSVC `[[deprecated]]` spelling of it.
    Deprecated,
}

/// **What each name in this file is** — the classification a semantic highlighter draws colours from.
///
/// Every identifier in the file is considered, in source order; one that nothing can be said about is left out
/// rather than guessed at. The result is therefore a list of *claims*, and the caller draws only those.
///
/// # The questions, in order
///
/// 1. **is this identifier a declaration's own name?** The scope tree's bindings carry a name range, so this is a
///    map lookup — and the binding's kind is finer than anything the index records: an enumerator is not a
///    variable, a constructor is not a function, and a *parameter* is distinguishable from a local.
/// 2. **is it a `#define` this file writes?** A macro is not a declaration in the C++ tree at all, so nothing in
///    the scope tree can answer for it — and where a spelling is both, the preprocessor's reading is the one a
///    reader is looking at.
/// 3. **otherwise, which declaration does it refer to?** [`definition_at`] answers for the position, within this
///    file: the scope chain from the offset, the enclosing scopes, and `using namespace` targets. It is the same
///    answer "go to definition" gives, so a name that jumps somewhere is a name that is coloured — and a shadowed
///    local is coloured as the local rather than as the file-scope declaration sharing its spelling.
/// 4. **otherwise the index**, asked once per **spelling** — and asked with the name as written, so `std::size_t`
///    is a question about that name rather than about `size_t`. The cache holds the misses too, which is what makes
///    a file full of library names cheap rather than quadratic.
///
/// A member access (`w.size`) is deliberately **not** resolved by step 3: the member belongs to the type of `w`,
/// the index is what knows a class's members, and claiming one from the scope chain is the spelling mistake in
/// another costume. Such a name reaches step 4, where the question is the bare name the file wrote — and where an
/// answer that several unrelated declarations share comes back `Ambiguous` and gets **no** colour, which is this
/// layer's way of refusing to guess.
pub fn classified_names(index: &ProjectIndex, view: &FileView) -> Vec<Name> {
    classified_names_in_family(index, view, ProjectLanguage::Cpp)
}

/// **The same pass for one project family.** Ascend C's qualifiers are identifiers to the lexer and reserved
/// spellings to `ccec`; the family is what lets the colouring say so. CUDA's vocabulary is added by the server's
/// own predefined-macro table rather than here, because its words are macros/declarations in the toolkit headers.
pub fn classified_names_in_family(
    index: &ProjectIndex,
    view: &FileView,
    family: ProjectLanguage,
) -> Vec<Name> {
    // Timed because this runs on the interactive path — once per request for the file being edited — and because
    // "how much does a colour cost" is a question the probe in `examples/semantic_probe.rs` answers from here
    // rather than from a second implementation of the pass.

    // **The declaration shape table, built at most once for the whole file.** Reading a declaration's `const`-ness
    // is a question about the specifiers in front of it, and the table that answers it is a walk of the file — so
    // asking it per name is a walk per name. Measured on the standard library's `<algorithm>` (7 966 identifiers,
    // 1 638 of them declarations): **11.3 s**, and the table was rebuilt 1 638 times. Now built on the first name
    // that needs it (a file whose colouring reaches no value declaration never builds one) and shared by the rest.
    //
    // **And shared with the member pass**, which used to build one per member access: `w.id` asks for a member
    // declaration, that answer is read from the same table, and a file with a hundred accesses built a hundred of
    // them — 1 150 ms of a 1 151 ms semantic-token request on a 901-line file (§3.3 of
    // `docs/diagnostics-performance.md`).
    let shapes: sema::declarations::ShapeTable = sema::declarations::ShapeTable::new();
    let types = index::project::TypeMemo::default();
    let declared = declarations_by_offset(view);
    let parameters = parameter_offsets(view);
    let macros = macro_names(view);
    // **The identifiers that are *invoked*** — whose next significant token is `(`.
    //
    // A function-like macro's name at statement position is `NAME ( tokens )`, and the grammar reads that shape as a
    // *declaration* when it can: two adjacent invocations become one declaration whose specifier is the first and
    // whose declarator is the second, so every second one is drawn as a function. Measured on
    // `CodeFormatCore/src/Config/LuaStyle.cpp`: **7 of 20 `BOOL_OPTION` tokens** came out `Function, declaration`
    // that way, while the rest of the same macro's uses were `Macro`.
    //
    // A preprocessor expands a function-like macro before any grammar sees it, so for a name this file defines as a
    // macro the declaration reading is not a fact about the token. This set is what lets step 1 stand aside for it.
    let invoked: HashSet<usize> = {
        let mut invoked = HashSet::new();
        let mut previous: Option<(usize, CppTokenKind)> = None;
        for token in view.tree.get_tokens() {
            if is_trivia(token.kind) {
                continue;
            }
            if token.kind == CppTokenKind::LeftParen
                && let Some((start, kind)) = previous
                && kind == CppTokenKind::Identifier
            {
                invoked.insert(start);
            }
            previous = Some((token.range.start_offset, token.kind));
        }
        invoked
    };
    let defined = definitions_of(view);
    let members = member_kinds(index, view, &types, &shapes);
    let qualified = qualified_names(view);

    // **A miss is not cached.** A token earlier in a scope can be a type name (`std::set<int> set`) whose local
    // variable of the same spelling is declared later; caching that miss under the spelling and scope made every
    // later use of `set` fall through to the index and take some unrelated enumerator's kind. Positive answers are
    // cached only when the binding lives in this same scope — an outer binding can be shadowed later in a child
    // scope, and the answer for one position must not become another position's answer.
    //
    // The one shape that cannot be cached by spelling is a member access, which is a question about a type — see
    // [`member_kinds`], which answers it and is asked once per access rather than once per spelling.
    let mut held: HashMap<(&str, usize), (NameKind, Vec<NameModifier>)> = HashMap::new();
    let mut asked: HashMap<String, Option<NameKind>> = HashMap::new();
    // **Every guard question this pass is about to ask, answered by one walk through the file's translation unit.**
    //
    // Each answer used to cost `visibility_at` → `macros_at`: a walk of the *header's* closure, 276 files and
    // sixteen thousand names, ~65 ms — and `channel.c` asks twenty-five of them on its first pass (638 ms, while the
    // classification itself is 30 ms). One walk from this file reaches the same headers with the state already
    // built, so the questions are collected here and `answer_the_guards` answers them at the moment the walk passes
    // each condition. What it does not reach falls back to the per-header walk inside `a_guard_is_taken`.
    // The guard lives until this function returns, which is what makes the answers visible to the filter.
    {
        let mut questions: Vec<(String, u32, usize)> = Vec::new();
        let mut asked_about: HashSet<&str> = HashSet::new();
        for token in view.tree.get_tokens() {
            if token.kind != CppTokenKind::Identifier {
                continue;
            }
            let at = token.range.start_offset;
            let Some(text) = view.get_token_text(token.range) else {
                continue;
            };
            // A token the loop answers from the file itself never reaches the index, and asking the index about it
            // here would be work the loop does not do.
            if declared.contains_key(&at) || macros.contains_key(text) {
                continue;
            }
            let written = match qualified.get(&at) {
                Some(qualified) => qualified.as_str(),
                None => text,
            };
            if !asked_about.insert(written) {
                continue;
            }
            for found in index.files_declaring(written, &view.path) {
                if let FactGuard::Region(region) = found.fact.guard {
                    questions.push((
                        index::project::normalize(&found.file),
                        region,
                        found.fact.range.start_offset,
                    ));
                }
            }
        }
        if !questions.is_empty() {
            let (answers, stamp, contributors) = index.answer_the_guards(&view.path, &questions);

            let mut installed: HashMap<(String, u32, usize), Visibility> = HashMap::new();
            for (question, answer) in questions.iter().zip(answers) {
                if let Some(answer) = answer {
                    installed.insert(question.clone(), answer);
                }
            }

            index.install_answered_guards(&view.path, installed, stamp, contributors);
        }
    }
    let mut out: Vec<Name> = Vec::new();

    // **The identifiers a qualified name is spelled with, from the *tree*.** `X::Y` is a node —
    // `CppNameExpr { X, ::, Y }` — so which tokens are nested-name-specifiers is a question about its children, not
    // about the text after a token. Built once per file, the same way the other tables in this function are: one walk,
    // then a hash lookup per token. (The first version of this peeked two bytes ahead for `::`, which is the same
    // answer only while the tree and the text agree — and this pass runs on renderings, where they need not.)
    let qualified_heads: HashSet<usize> = view
        .root
        .descendants()
        .filter_map(CppNameExpr::cast)
        .flat_map(|name| {
            let tokens: Vec<_> = name
                .syntax()
                .children_with_tokens()
                .filter_map(|element| element.into_token())
                .collect();
            let mut heads = Vec::new();
            for pair in tokens.windows(2) {
                if pair[0].kind() == CppTokenKind::Identifier.into() && pair[1].text() == "::" {
                    heads.push(usize::from(pair[0].text_range().start()));
                }
            }
            heads
        })
        .collect();
    // **`module` and `import` are contextual keywords whose lexer kind is still `Identifier`.** The tree knows
    // which token is the keyword of a module or import declaration; those are not names to resolve. Without this,
    // a file that declares a variable called `import` coloured the `import` keyword of an earlier declaration as
    // that variable — the tree was right, and the name pass asked a question that did not apply.
    let module_keywords: HashSet<usize> = view
        .root
        .descendants()
        .filter(|node| {
            matches!(
                CppSyntaxKind::from(node.kind()),
                CppSyntaxKind::ModuleDecl | CppSyntaxKind::ImportDecl
            )
        })
        .flat_map(|node| node.descendants_with_tokens())
        .filter_map(|element| element.into_token())
        .filter(|token| {
            matches!(token.text(), "module" | "import" | "export")
                && token.parent().is_some_and(|parent| {
                    matches!(
                        CppSyntaxKind::from(parent.kind()),
                        CppSyntaxKind::ModuleDecl | CppSyntaxKind::ImportDecl
                    )
                })
        })
        .map(|token| usize::from(token.text_range().start()))
        .collect();
    for token in view.tree.get_tokens() {
        if token.kind != CppTokenKind::Identifier {
            continue;
        }

        let range = token.range;
        // `get_token_text` rather than a slice: a token's range is **the text's** when the tree is the text's own,
        // and this pass is also run against a rendering whose ranges need not fit it — where a slice panics and the
        // accessor answers `None`.
        let Some(text) = view.get_token_text(range) else {
            continue;
        };
        let at = range.start_offset;
        if module_keywords.contains(&at) {
            continue;
        }

        // 1. The declaration's own name. One hash lookup, and it is asked of every identifier in the file.
        // **An invoked macro this file defines is the macro, whatever the tree made of the statement.** The
        // declaration reading wins this shape whenever it can (`BOOL_OPTION(a)` alone is a declarator of nothing, and
        // `BOOL_OPTION(a) BOOL_OPTION(b)` is a declaration with the first as its specifier), and for a name the
        // preprocessor expands the reading is not a fact about the token at all.
        let is_an_invoked_macro = invoked.contains(&at) && macros.contains_key(text);
        if let Some(binding) = declared.get(&at)
            && !is_an_invoked_macro
            && let Some(kind) = kind_of_binding(
                index,
                binding,
                view,
                parameters.contains(&binding.name_range.start_offset),
                &shapes,
            )
        {
            out.push(Name {
                range,
                kind,
                declaration: true,
                modifiers: modifiers_of(view, at, kind, &shapes),
                provenance: Provenance::DeclaredHere,
            });
            continue;
        }

        // 2. A macro this file defines. A name that is both a `#define` and something the scope tree can name is
        //    **the macro** to a reader — the preprocessor sees text, and the declaration sharing the spelling is a
        //    different thing that happens to be spelled the same way.
        if let Some(definitions) = macros.get(text) {
            out.push(Name {
                range,
                kind: NameKind::Macro,
                declaration: definitions.iter().any(|define| define.start_offset == at),
                modifiers: Vec::new(),
                provenance: Provenance::Macro,
            });
            continue;
        }

        // **Ascend C's qualifiers, which are identifiers to the lexer.** `__aicore__`, `__gm__` and the memory-space
        // family are reserved in the Ascend C family; without this branch the index has no declaration for them and
        // the token either disappears or takes a header declaration of the same spelling. The family is the switch —
        // the same text in ordinary C++ is an ordinary name.
        if family.is_ascend_c()
            && ascend::word(text).is_some_and(|word| word.kind == ascend::WordKind::Qualifier)
        {
            out.push(Name {
                range,
                kind: NameKind::Keyword,
                declaration: false,
                modifiers: Vec::new(),
                provenance: Provenance::Builtin,
            });
            continue;
        }

        // **The four builtin types the lexer hands over as identifiers.** `wchar_t`, `char8_t`, `char16_t` and
        // `char32_t` are keywords of the language, but this parser's lexer has no token kind for them and parses
        // them as names. Without this check they reach the index, which has no declaration to answer with, and the
        // token falls through with no colour — or, when some header happens to declare the spelling, as a variable.
        // The list is the language's, not a heuristic: see `crate::sema::types::is_a_builtin`.
        if sema::types::is_a_builtin(text) {
            out.push(Name {
                range,
                kind: NameKind::Type,
                declaration: false,
                modifiers: Vec::new(),
                provenance: Provenance::Builtin,
            });
            continue;
        }

        // 3. A declaration this file's own scopes can name. **Asked only for a spelling this file declares at all**:
        //    a scope walk that cannot succeed is the expensive way to learn nothing, and most of what a real
        //    header's identifiers are is names declared somewhere else entirely.
        //
        //    A **member access** is answered before this step and instead of it: `w.size` is resolved through the
        //    type of `w`, which is not a scope, so what this file declares under that spelling says nothing about it.
        //    See [`member_kinds`], which is where that answer comes from — and which is why a member of a
        //    standard-library class is coloured now rather than falling through to a bare-name query that the whole
        //    project answers `Ambiguous`.
        if let Some(kind) = members.get(&at) {
            out.push(Name {
                range,
                kind: *kind,
                declaration: false,
                // A member reaches its declaration through a type, not this file's scope tree, so there are no
                // specifiers here to read — the shape table around a use belongs to an enclosing declaration.
                modifiers: Vec::new(),
                provenance: Provenance::Found,
            });
            continue;
        }

        // **A name that continues with `::` is a nested-name-specifier, and no local declaration can be one.**
        // `std::views::split(',', ' ')` inside a file that declares `void views() {}` resolved `views` to *that
        // function* — a reader saw the namespace coloured as `entity.name.function` (reported from an editor on
        // `strings.cpp`, where the function and the namespace are two lines apart). The index and the qualified
        // chain are what answer for a scope name; the file's scopes are not asked.
        let opens_a_qualified_name = qualified_heads.contains(&at);
        let declared_here = !opens_a_qualified_name && defined.contains(text);
        if declared_here {
            // **Keyed by the scope as well as the spelling.** The answer is "which binding does *this* use see", and
            // that is a property of where the use is: one file has many `value`s — a concept's parameter, a
            // function's, an enum's — and a cache keyed on the spelling alone answered the first one for all of
            // them. Measured on `test_cpp/src/concepts.cpp:30`, `return value + value;` inside `twice(T value)`: the
            // token was `enumMember`, because the *first* `value` in the file (a requires-expression's parameter,
            // which this scope tree does not bind) had answered `NotHere` and every later one inherited it — and then
            // fell through to the index, which answered some enumeration's member.
            let scope = view.scopes.scope_at(at).map_or(usize::MAX, |id| id.index());
            let resolved = if let Some((kind, modifiers)) = held.get(&(text, scope)) {
                Some((*kind, modifiers.clone()))
            } else {
                match held_at(view, at) {
                    Held::InThisFile(binding) => {
                        let kind = kind_of_binding(
                            index,
                            &binding,
                            view,
                            parameters.contains(&binding.name_range.start_offset),
                            &shapes,
                        );
                        kind.map(|kind| {
                            // **A use inherits the declaration's object modifiers.** `const std::string text`
                            // is drawn `readonly` at its declaration; the uses are the same object, and reading
                            // them as plain variables made the two positions disagree. The modifiers are read at
                            // the declaration's own name, never at the use: the shape table around a use belongs
                            // to whatever declaration encloses it.
                            let modifiers =
                                modifiers_of(view, binding.name_range.start_offset, kind, &shapes);
                            if binding.scope.index() == scope {
                                held.insert((text, scope), (kind, modifiers.clone()));
                            }
                            (kind, modifiers)
                        })
                    }
                    Held::NotHere => None,
                }
            };

            if let Some((kind, modifiers)) = resolved {
                out.push(Name {
                    range,
                    kind,
                    declaration: false,
                    modifiers,
                    provenance: Provenance::Held,
                });
                continue;
            }

            // **A name this file declares but whose scope does not reach here still has a kind.** This used to `continue`
            // — no token at all — on the argument that an index keyed on bare names could be answering about some
            // *other* declaration that shares the spelling. That argument is real, but the answer to it is the query
            // below rather than silence: [`ProjectIndex::kind_of`] answers only when **every** declaration the index
            // holds for the spelling agrees on the kind, and `Ambiguous` draws nothing. Silence is the one answer that
            // cannot be right when a reader can see the declaration.
            //
            // Measured on `test_cpp/src/containers.cpp:135`, `Value{1}.describe()`: `Value` is declared in that file
            // inside an **unnamed namespace**, whose names are visible in the enclosing scope through the implicit
            // using-directive C++ gives an unnamed namespace ([namespace.unnamed]) — a rule the file's scope tree does
            // not model, so the resolution here answers `NotHere`. There was no semantic token for the type, and the
            // editor drew the name with its own grammar (`variable.other.unknown`), while the hover on the same byte
            // answered `struct Value` from the index. One name, two layers, two answers.
        }

        // **A qualifier this file itself names** — `Pattern::Pattern() { … }` in a file that declares `struct Pattern`.
        //
        // Step 3's rule is that a name followed by `::` is a **nested-name-specifier** and must not be read as an
        // ordinary name: `std::views::split`, in a file that declares `void views() {}`, took that *function*. That
        // rule is about ordinary lookup, and a qualifier cannot be a function at all ([basic.lookup.qual]) — so when
        // this file's own scopes resolve the spelling to a class, an enumeration, a namespace or a type alias, that
        // binding *is* the answer and the index need not have read the file yet.
        //
        // Measured: three semantic-token tests — a constructor defined beside its class, the same with a member
        // initialiser, and an ordinary member's definition — had **no token at all** on the qualifier, because the
        // only remaining path was `ProjectIndex::kind_of` and their fixtures' sessions never indexed anything. The
        // assertions were right; the reader was asking a layer that had not been given the file. A server always
        // indexes, so the tests could have been given a warm index instead — and this rule is still worth having,
        // because it answers from the tree that is already open rather than from a summary of it.
        if opens_a_qualified_name
            && defined.contains(text)
            && let Held::InThisFile(binding) = held_at(view, at)
            && matches!(
                binding.kind,
                BindingKind::Class
                    | BindingKind::Enum
                    | BindingKind::Alias
                    | BindingKind::Typedef
                    | BindingKind::Namespace
                    | BindingKind::TemplateParameter
                    | BindingKind::UsingDeclaration
            )
            && let Some(kind) = kind_of_binding(index, &binding, view, false, &shapes)
        {
            out.push(Name {
                range,
                kind,
                declaration: false,
                modifiers: Vec::new(),
                provenance: Provenance::Held,
            });
            continue;
        }

        // 4. The index, asked once per spelling — with the name as written, so a qualified one stays qualified.
        //
        // **A name followed by `::` is a nested-name-specifier, and it is asked on its own.** `LuaCodeFormat::NameStyleCheck`
        // is one qualified spelling, and asking the index for it answers that *function* — so the token for
        // `LuaCodeFormat` was drawn as a function, restored to a type only when the index happened to hold the class
        // first. In `X::Y`, `X` names a class or a namespace and never a function ([basic.lookup.qual]), so the
        // question for that token is `X` alone.
        // **The chain ending at this token**, which for a nested-name-specifier is the qualifier itself: `views` in
        // `std::views::split` is asked as `std::views` — a namespace — and not as the bare `views`, which the file's
        // own function answers. See [`qualified_names`].
        let written = qualified
            .get(&at)
            .cloned()
            .unwrap_or_else(|| text.to_string());
        let answer = asked.entry(written.clone()).or_insert_with(|| {
            index
                .kind_of(&written, &view.path)
                .value()
                .and_then(kind_of_index)
                .or_else(|| {
                    // **A file-local `using`-declaration can be the head of a qualified spelling.** `json` in
                    // `json::parse_error` means `nlohmann::json`; the index knows the qualified name, not the local
                    // synonym. Rewrite the head through the declaration before asking again.
                    let expanded =
                        expand_through_a_using_declaration(view, &written, at, text.len())?;
                    index
                        .kind_of(&expanded, &view.path)
                        .value()
                        .and_then(kind_of_index)
                })
        });
        if let Some(kind) = answer {
            out.push(Name {
                range,
                kind: *kind,
                declaration: false,
                // A use, and the index's answer — neither is a declaration in this tree, so there are no specifiers
                // to read. See the `modifiers_of` note: the file's own declarations are the only ones whose
                // `const`-ness this layer can see.
                modifiers: Vec::new(),
                provenance: Provenance::Found,
            });
        }

        // 5. Nothing. No token is emitted: the identifier keeps the client's own colour, which is the honest
        //    drawing of "this analysis cannot say".
    }

    // **The directive lines themselves are not C++ tokens.** The raw view masks them before parsing, so the loop
    // above never sees the name a `#define` introduces. A reader still colours that name, and the preprocessing
    // layer is the authority for its range.
    for (spelling, definitions) in &macros {
        for range in definitions {
            if !out
                .iter()
                .any(|name| name.range.start_offset == range.start_offset)
            {
                let _ = spelling;
                out.push(Name {
                    range: *range,
                    kind: NameKind::Macro,
                    declaration: true,
                    modifiers: Vec::new(),
                    provenance: Provenance::Macro,
                });
            }
        }
    }

    out
}

/// The file's **own** declarations, by the offset of the name each gives itself.
///
/// A binding's `name_range` is the identifier the declaration introduces — the same span a rename edits — which is
/// exactly the offset an identifier token starts at. So "is this token a declaration's own name" is one hash
/// lookup per token, and it is asked for every identifier in the file.
fn declarations_by_offset(view: &FileView) -> HashMap<usize, &Binding> {
    let mut map = HashMap::new();
    for scope in view.scopes.scopes() {
        for binding in &scope.bindings {
            map.insert(binding.name_range.start_offset, binding);
        }
    }

    map
}

/// What the name written at `offset` refers to, **within this file**.
enum Held {
    /// The scope chain resolved it to a declaration this file writes — the answer, and the index is not asked.
    InThisFile(Binding),
    /// This file's scopes have nothing to say about the name at this position. Whether that means "ask the index"
    /// is the caller's question, and it is not the same one: a spelling the file declares *somewhere* but cannot
    /// see *here* is not a name the index can help with — see [`classified_names`].
    NotHere,
}

/// Every spelling this file **declares as an ordinary identifier**: a binding's own name, from every scope in the
/// table.
///
/// Not the same question as [`declarations_by_offset`], which is keyed by *where* a name is declared; this is keyed
/// by the name, and asked about a *use*. It exists as a filter rather than as an answer: a scope walk that cannot
/// succeed is the expensive way to learn nothing, and most of what a header's identifiers are is names declared
/// somewhere else entirely — in the standard library, or nowhere this file can see.
///
/// Ordinary identifiers only, which is why the raw spelling is read rather than [`crate::Name::text`]: a
/// constructor, a conversion operator and a literal are *found* by their own rules (a destructor is not found by
/// ordinary lookup at all), so a `~`/`operator`-shaped spelling matched against raw source text would be a filter
/// that lets nothing through and costs a lookup to learn it.
fn definitions_of(view: &FileView) -> HashSet<&str> {
    view.scopes
        .scopes()
        .iter()
        .flat_map(|scope| scope.bindings.iter())
        .filter_map(|binding| binding.name.identifier_text())
        .collect()
}

/// The offsets at which the file writes a **member access** — the `size` of `w.size`.
///
/// Keyed by *offset* and not by spelling, which is the whole point: `size` is also the name of a parameter in the
/// fixture that pins this, and a set of spellings would make every `size` in the file a member access. The same
/// spelling in two places can be two different questions, so the position is part of the question.
///
/// An access whose member is not written yet (`w.`) contributes nothing, which is right — there is no name to
/// classify.
///
/// # Why the operator is looked for before the member is read
///
/// The parser produces an [`IndexExpr`](cpp_parser::CppSyntaxKind::IndexExpr) for `w.size` **and** for `(a && b)` —
/// one node kind with a `.` where brackets would be, which is why [`member_access_of`] decides by the operator
/// rather than by the kind. So a file full of `#if defined(A) && defined(B)` is a file full of nodes this walk has
/// to *reject*, and rejecting one costs whatever `member_access_of` costs: it collects every identifier below the
/// operator it is looking for. On a header of 447 nested conditions that was the entire cost of the pass — a
/// subtree walk per condition to learn that there is no member access in it.
///
/// The operator among the node's **direct children** answers the same question for the price of one child list,
/// because an operator is a direct child of the expression it belongs to.
///
/// [`member_access_of`]: crate::sema::resolve::member_access_of
/// **What else is true of the declaration a name is**, from the file's own tokens.
///
/// The specifiers are the tokens between the start of a declaration and its name, and they are read the way every
/// other spelling in this project is: by text, from a tree that is already parsed. `constexpr` counts as `const`
/// because it is one — an object `constexpr int n` cannot be written through either — and `const` is looked for as a
/// **word**, so `constexpr` and `const_iterator` are not mistaken for it.
///
/// `None` for a name whose declaration this layer cannot see: a use of a name from a header, whose specifiers are not
/// in any tree this pass holds. See [`NameModifier`] for why that is the right answer rather than a guess.
/// `shapes` is the **file's** shape table, built once by the caller — see [`classified_names`]. It is a
/// [`OnceCell`](std::cell::OnceCell) because a file whose colouring reaches no value declaration should not pay for
/// one, and a file with two thousand of them must not pay for two thousand.
fn modifiers_of(
    view: &FileView,
    name_at: usize,
    kind: NameKind,
    shapes: &sema::declarations::ShapeTable,
) -> Vec<NameModifier> {
    // **Only what can carry these modifiers at all.** `readonly` and `static` are properties of an *object* and of a
    // function — not of a type, a namespace or an enumerator — and asking the shape table for them anyway is what
    // produced a `struct Widget` marked `readonly static`, measured: the specifiers a shape records are not always
    // the ones a reader would point at. A modifier is a visible claim about the code, and the cheap way not to make
    // a wrong one is not to make it where it cannot be true.
    if !matches!(
        kind,
        NameKind::Variable | NameKind::Parameter | NameKind::Method | NameKind::Function
    ) {
        return Vec::new();
    }

    // The declaration's own specifiers, in the shape table — the same source `access_at` reads, and for the same
    // reason: it is one entry per declaration rather than a walk of the tree.
    let shapes = sema::declarations::shapes_from(shapes, &view.root);
    let Some(specifiers) = shapes.specifiers_at(name_at) else {
        return Vec::new();
    };

    // **Keyword kinds, not words cut from the span.** `inline constexpr __for_each_fn for_each` is readonly
    // because its specifier sequence writes `constexpr`; a text split sees only what the span happens to include.
    let Some(specifiers) = CppDeclSpecifierSeq::cast(specifiers) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if specifiers.has_keyword(CppTokenKind::ConstKeyword)
        || specifiers.has_keyword(CppTokenKind::ConstexprKeyword)
        || specifiers.has_keyword(CppTokenKind::ConstevalKeyword)
    {
        out.push(NameModifier::ReadOnly);
    }
    if specifiers.has_keyword(CppTokenKind::StaticKeyword) {
        out.push(NameModifier::Static);
    }
    if specifiers
        .syntax()
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .any(|token| token.text() == "deprecated")
    {
        out.push(NameModifier::Deprecated);
    }
    out
}

/// **What each member access in this file names**, by the offset of the member.
///
/// # Why a scope tree cannot answer this, and what the first version settled for
///
/// `w.size` is resolved through the **type of `w`**, which is not a scope: what this file declares under the
/// spelling `size` says nothing about it. The first version collected the member offsets and let them fall through
/// to the index by their **bare name** — and that is where the feature stopped working, because a bare member name
/// is exactly the spelling the whole project shares: measured on a real file, `v.push_back` and `t.size()` got **no
/// colour at all** (the index answers `Ambiguous` and this layer refuses to guess) while `sux.print()` did, because
/// `print` happens to be unique in that project. A reader saw every standard-library member go grey and concluded
/// the highlighter was crude — which it was, in the one place members are the whole point.
///
/// The answer is the one the note above has always named: ask the **type**. [`member_across_files`] is the query
/// that does it — the same one a jump to a member's declaration uses, so a member that can be jumped to is a member
/// that is coloured — and its answer carries the declaration's kind, which is what a colour is chosen from.
fn member_kinds(
    index: &ProjectIndex,
    view: &FileView,
    memo: &index::project::TypeMemo,
    shapes: &sema::declarations::ShapeTable,
) -> HashMap<usize, NameKind> {
    fn writes_the_operator(node: &CppSyntaxNode) -> bool {
        node.children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| matches!(token.text(), "." | "->"))
    }

    let mut kinds = HashMap::new();

    for node in view.root.descendants().filter(|node| {
        matches!(
            CppSyntaxKind::from(node.kind()),
            CppSyntaxKind::MemberExpr | CppSyntaxKind::ArrowExpr | CppSyntaxKind::IndexExpr
        )
    }) {
        if !writes_the_operator(&node) {
            continue;
        }

        let Some(access) = sema::resolve::member_access_of(&node) else {
            continue;
        };
        if access.member_range.length == 0 {
            continue;
        }

        // A file the declaring class is in is not opened here: the class's own members come from the index, and the
        // object's type comes from this file. `None` for the view means a query that needs another file's text
        // answers nothing, which is this layer's ordinary way of declining rather than guessing — and it costs one
        // `Option` rather than a parse of a header per member.
        let found = index::project::member_across_files_with(
            memo,
            shapes,
            index,
            &mut |_: &Path| None,
            &view.scopes,
            &view.root,
            &view.path,
            access.member_range.start_offset,
        );

        let Known::Yes(found) = found else {
            continue;
        };

        // The same mapping the index answer goes through — see [`kind_of_index`] — so `push_back` is a method and
        // not a function, which is the difference between the colour a member gets and the one a free function does.
        let Some(fact) = index.definition_fact(&found) else {
            continue;
        };
        let kind = match fact.kind {
            DeclKind::Function if fact.scope.is_some() => NameKind::Method,
            DeclKind::Function => NameKind::Function,
            // **A variable with a scope is a field**, by the same reading as a function with a scope being a method.
            DeclKind::Variable if fact.scope.is_some() => NameKind::Property,
            DeclKind::Variable => NameKind::Variable,
            DeclKind::Type => NameKind::Type,
            DeclKind::Namespace => NameKind::Namespace,
            DeclKind::MacroLike => NameKind::Macro,
            DeclKind::Other => continue,
        };

        kinds.insert(access.member_range.start_offset, kind);
    }

    kinds
}

/// The declaration the name at `offset` refers to, within this file — see [`Held`].
///
/// The caller has already excluded the two shapes that are not this question: a declaration's own name (a map
/// lookup, and the only one that sets [`Name::declaration`]) and a member access ([`member_offsets`], and the note
/// there for why a scope tree cannot answer one). What is left is ordinary lookup, which is [`definition_at`]'s own
/// question, so this is a call rather than a rule.
fn held_at(view: &FileView, offset: usize) -> Held {
    match definition_at(&view.scopes, &view.root, offset) {
        Known::Yes(binding) => Held::InThisFile(binding),
        _ => Held::NotHere,
    }
}

/// Is this scope inside a class?
fn in_a_class(scope: ScopeId, scopes: &ScopeTree) -> bool {
    scopes.scope_chain(scope).into_iter().any(|id| {
        scopes
            .scope(id)
            .is_some_and(|scope| scope.kind == ScopeKind::Class)
    })
}

/// The offsets of every **parameter's name** in the file.
///
/// Read from the tree rather than from the bindings, because a binding does not record how it was declared: the
/// scope model binds a parameter and a local in the same scope, in the same kind, and the two are the same thing
/// to every *lookup*. A highlighter is the one consumer that has to tell them apart — a reader expects a
/// parameter to look like a parameter — and the parameter list is where the difference is written.
///
/// Keyed by the span the name was declared with, so one set answers both questions this module asks: "is this
/// declaration a parameter" (the token's own offset is in it) and "does this use name a parameter" (the binding's
/// `name_range` is).
fn parameter_offsets(view: &FileView) -> HashSet<usize> {
    let mut offsets = HashSet::new();

    for list in view.root.descendants() {
        if CppSyntaxKind::from(list.kind()) != CppSyntaxKind::ParameterList {
            continue;
        }

        for (_, declared) in sema::scopes::parameters_of(&list) {
            if let Some((_, name_range)) = declared {
                offsets.insert(name_range.start_offset);
            }
        }
    }

    offsets
}

/// The names this file `#define`s, by spelling — with the range of each name as written.
///
/// From the **directives** rather than from the macro table in force, and the difference is deliberate: the table
/// answers "what is defined at this offset", which is a position question per identifier, while a reader's question
/// is "is this name a macro in this file at all". A macro defined in a branch nobody takes is still a name the file
/// defines and a reader sees.
fn macro_names(view: &FileView) -> HashMap<String, Vec<SourceRange>> {
    let lexed;
    let (source, tokens) = if let Some(written) = view.written_text() {
        lexed = lex(written, &LexerConfig::default()).0;
        (written, lexed.as_slice())
    } else {
        (view.source.as_ref(), view.tree.get_tokens())
    };
    let mut map = macro_names_in_written(source, tokens);
    if view.written_text().is_some() {
        // The directives are not in the rendered tree, so their definition ranges are not reading offsets. Keep
        // the spellings so the existing identifiers can be classified as macros, but not the ranges.
        for definitions in map.values_mut() {
            definitions.clear();
        }
    }
    map
}

pub(crate) fn macro_names_in_written(
    source: &str,
    tokens: &[CppTokenData],
) -> HashMap<String, Vec<SourceRange>> {
    let preprocessing = preprocess(source, tokens);
    let mut map = HashMap::new();

    for spanned in &preprocessing.directives {
        if let Directive::Define(define) = &spanned.directive
            && let Some(definition) = &define.macro_def
        {
            map.entry(definition.name.to_string())
                .or_insert_with(Vec::new)
                .push(definition.name_range);
        }
    }

    map
}

/// The spellings the file writes **with a qualifier**, by the offset each identifier starts at: `std::size_t` at
/// the offset of `size_t`, and `ns::Widget<int>` at the offset of `Widget`.
///
/// Asked because an index keyed on bare names cannot tell `a::Widget` from `b::Widget`, and a file that writes the
/// qualifier is telling the analysis which one it means.
///
/// # Why it is a map built in one walk rather than a query per name
///
/// [`qualified_name_at`](crate::sema::resolve::qualified_name_at) answers this for a cursor, and it does so by
/// **descending the tree** from the root to the offset — which is the right price for one cursor and the wrong one
/// for a pass that asks about every spelling in a file. Measured on `bits/version.h` (3 669 identifiers, 606 `::`
/// written in `#if defined(__glibcxx_want_…)` conditions): calling it per spelling was **600 ms of a 630 ms
/// pass** — 95% of the work, spent descending to names that are not qualified at all.
///
/// The walk here looks for the `::` among a name node's **direct children** first, which is what tells a qualified
/// spelling from a bare one, and descends no further for the names that have none. A bare name needs no entry: its
/// spelling *is* the token's own text, which is what the caller already has.
fn qualified_names(view: &FileView) -> HashMap<usize, String> {
    fn is_a_name_node(node: &CppSyntaxNode) -> bool {
        matches!(
            CppSyntaxKind::from(node.kind()),
            CppSyntaxKind::NameExpr | CppSyntaxKind::IdentifierExpr
        )
    }

    fn writes_a_qualifier(node: &CppSyntaxNode) -> bool {
        node.children_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| token.text() == "::")
    }

    let mut map = HashMap::new();

    for node in view
        .root
        .descendants()
        .filter(is_a_name_node)
        .filter(writes_a_qualifier)
    {
        // One walk of the node's tokens, as `qualified_name_at` does it: the identifiers in order, joined with
        // `::`, stopping the spelling at the identifier the offset is on — which is what makes a cursor on a
        // *qualifier* mean the qualifier (`a::b::c` asked about `b` is `a::b`).
        let mut written = String::new();
        let mut global = false;

        for element in node.children_with_tokens() {
            let Some(token) = element.into_token() else {
                continue;
            };

            match CppTokenKind::from(token.kind()) {
                CppTokenKind::Identifier => {
                    if !written.is_empty() {
                        written.push_str("::");
                    }
                    written.push_str(token.text());

                    let at = usize::from(token.text_range().start());
                    map.insert(at, spell(global, &written));
                }
                // A leading `::` is part of the spelling and means the global name space — see
                // `qualified_name_at`, whose convention this is.
                CppTokenKind::Scope if written.is_empty() => global = true,
                _ => {}
            }
        }
    }

    map
}

/// The name as written, with the leading `::` of a global name put back.
fn spell(global: bool, written: &str) -> String {
    if global {
        format!("::{written}")
    } else {
        written.to_string()
    }
}

/// **Does this spelling name a function pointer — directly, or through one typedef?**
///
/// `int (*)(int, int)` is one, and so is `binary_op` while the file writes
/// `typedef int (*binary_op)(int, int);`. The second spelling is the one a reader sees in
/// `binary_op operation = add;`, and a declaration's recorded type is the alias's name rather than the signature, so
/// the alias is followed in the index.
///
/// The chain is bounded because a typedef of a typedef is legal and a cycle is not: four steps is past any spelling a
/// project writes, and a spelling that returns to itself is refused rather than followed again.
fn denotes_a_function_pointer(index: &ProjectIndex, declaring: &Path, written: &str) -> bool {
    let mut spelling = written.trim().to_string();
    for _ in 0..4 {
        // **The structured type is the answer.** A pointer to a function is `Pointer(Function(…))` — the canonical
        // display of that shape is `int(int)*`, while an array, a plain pointer, or a function returning a pointer is
        // a different tree. The check is structural rather than a spelling search so it cannot be fooled by an alias
        // whose written form happens to contain `(*`.
        if let ComputedType::Pointer(to) = sema::types::parse_type_spelling(&spelling)
            && matches!(&*to, ComputedType::Function(_))
        {
            return true;
        }
        let Known::Yes(found) = index.definition(&spelling, declaring) else {
            return false;
        };
        let Some(found) = index.definition_fact(&found) else {
            return false;
        };
        if found.kind != DeclKind::Type {
            return false;
        }
        let Some(target) = index.type_spelling_of(&found) else {
            return false;
        };
        let target = target.to_string();
        if target == spelling {
            return false;
        }
        spelling = target;
    }
    false
}

/// What a binding is, or `None` for a name a highlighter should not claim anything about.
fn kind_of_binding(
    index: &ProjectIndex,
    binding: &Binding,
    view: &FileView,
    is_a_parameter: bool,
    shapes: &sema::declarations::ShapeTable,
) -> Option<NameKind> {
    Some(match binding.kind {
        BindingKind::Namespace => NameKind::Namespace,
        BindingKind::Class | BindingKind::Enum | BindingKind::Alias | BindingKind::Typedef => {
            NameKind::Type
        }
        BindingKind::TemplateParameter => NameKind::TypeParameter,
        BindingKind::Enumerator => NameKind::EnumMember,
        // **A constructor and a destructor are the class's own name, so they are drawn as the class.**
        //
        // Reported from an editor: `ExpectedVoid()` came out as `method` — `entity.name.function.member` in VS Code's
        // own theme — while the class name above it was `type`. A constructor's name *is* the class's name
        // (`[class.ctor]`: a constructor has no name of its own), and a theme colours the two the same way for the
        // same reason: a reader scanning `class ExpectedVoid { ExpectedVoid(); }` is looking at one name written
        // twice, not at a type and a function.
        //
        // It also matters beyond the declaration. A constructor's name shares its spelling with the class, so a
        // *use* of that spelling — `ExpectedVoid(const ExpectedVoid& other)`, where the parameter's type is the
        // class — resolves through the scope chain to whichever binding is nearer, and grouping the kinds keeps the
        // answer a type either way round. Measured before this: every `ExpectedVoid` in the file was `method`.
        BindingKind::Constructor | BindingKind::Destructor => NameKind::Type,
        // **Member or free** is a fact about the scope the binding lives in, which the model already records: a
        // function declared inside a class is a method.
        BindingKind::Function
        | BindingKind::ConversionFunction
        | BindingKind::OperatorFunction
        | BindingKind::LiteralOperator => {
            if in_a_class(binding.scope, &view.scopes) {
                NameKind::Method
            } else {
                NameKind::Function
            }
        }
        BindingKind::Variable => {
            // **A variable bound in a class scope is a field**, which a client draws differently from a local. The
            // question is the binding's **own** scope, not the chain: a parameter of a member function has a class
            // further out and is still a parameter — measured, asking the chain turned every parameter into a property.
            if is_a_parameter {
                NameKind::Parameter
            } else if a_lambda_is_the_initializer(view, binding) {
                // A variable holding a lambda is callable, and the reader uses it as a function. Its closure type is
                // unnamed, so the declaration's written type (`auto`) says nothing about how to call it; the syntax
                // itself carries the signature.
                NameKind::Function
            } else if view
                .scopes
                .scope(binding.scope)
                .is_some_and(|scope| scope.kind == ScopeKind::Class)
            {
                NameKind::Property
            } else if !sema::declarations::declared_template_parameters_with(
                &sema::declarations::shapes_from(shapes, &view.root),
                binding,
            )
            .is_empty()
            {
                // **`template <class T> constexpr bool v = …;`** — the declaration introduces a family of values,
                // while the scope model records a variable because that is all a binding can say. The template head
                // is in the tree, and this is what asks it.
                NameKind::VariableTemplate
            } else if sema::declarations::declared_type_of_with(
                &sema::declarations::shapes_from(shapes, &view.root),
                binding,
            )
            .is_some_and(|written| {
                denotes_a_function_pointer(index, &view.path, &written.to_string())
            }) {
                // **A function pointer is drawn as a function.** `binary_op operation = add;` declares a *variable* —
                // the fact says so and hover says so — but a reader scanning `operation(1, 2)` reads a call, and a
                // theme that colours functions is where that call belongs. The type is what decides, so an ordinary
                // variable keeps `variable` and only a callable one moves.
                //
                // **`Function`, the standard kind, not a custom one.** A `functionPointer` type was tried and removed:
                // it needs a manifest entry and a scope mapping before anything is drawn, it exists only for the
                // clients that declare it, and the colour a reader gets is this one either way. Drawing a callable
                // variable *apart* from a real function is a theme's decision; this layer's answer is what can be
                // done with the name, and that is "call it".
                NameKind::Function
            } else {
                NameKind::Variable
            }
        }
        // **A using-declaration introduces the target's name, so a use has the target's kind.** The binding
        // itself carries no kind; the declaration text does — `using nlohmann::json;` names a type, and without
        // following it here the index fallback sees a bare `json`, finds scoped enumerators of unrelated
        // `input_format_t::json` and draws the exported alias as an `enumMember`.
        BindingKind::UsingDeclaration => kind_of_using_declaration(index, binding, view)?,
        // A using-directive, a label, a name this layer could not read: nothing a colour would improve on.
        BindingKind::UsingDirective | BindingKind::Label | BindingKind::Other => return None,
    })
}

/// **The kind of the declaration a `using`-declaration imports.**
///
/// `using nlohmann::json;` binds `json` with [`BindingKind::UsingDeclaration`], which says nothing about what the
/// name means. The qualified target is written in the same tree, so it is read from the declaration and asked of the
/// index: the qualified spelling (`nlohmann::json`) is the one the index can answer without the ambiguity a bare
/// name has across every namespace in the project.
fn kind_of_using_declaration(
    index: &ProjectIndex,
    binding: &Binding,
    view: &FileView,
) -> Option<NameKind> {
    let target = using_declaration_target(view, binding)?;
    kind_of_index(index.kind_of(&target, &view.path).value()?)
}

/// The qualified name a `using`-declaration imports — `using nlohmann::json;` answers `nlohmann::json`.
fn using_declaration_target(view: &FileView, binding: &Binding) -> Option<String> {
    let name = sema::resolve::name_node_at(&view.root, binding.name_range.start_offset)?;
    let using = name
        .ancestors()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::UsingDecl)?;
    let text = using.text().to_string();
    let target = text
        .trim()
        .strip_prefix("using")?
        .trim()
        .strip_suffix(';')?
        .trim();
    let target = target
        .strip_prefix("typename")
        .map_or(target, str::trim_start);
    let target = target
        .strip_prefix("template")
        .map_or(target, str::trim_start);
    Some(target.to_string())
}

/// **Rewrite the head of a qualified spelling through a local `using`-declaration**, when the head is one.
///
/// `json::parse_error`, after `using nlohmann::json;`, is the index's `nlohmann::json::parse_error`. The head's
/// declaration is at a known offset — the spelling's byte length and the current token's length give where it
/// starts — and its binding is the using-declaration this file's scopes already hold.
fn expand_through_a_using_declaration(
    view: &FileView,
    written: &str,
    at: usize,
    token_length: usize,
) -> Option<String> {
    let (head, rest) = written.split_once("::")?;
    if head.is_empty() || head.contains('<') {
        return None;
    }
    let head_start = at.checked_sub(written.len().saturating_sub(token_length))?;
    let Known::Yes(binding) = definition_at(&view.scopes, &view.root, head_start) else {
        return None;
    };
    (binding.kind == BindingKind::UsingDeclaration)
        .then(|| using_declaration_target(view, &binding))
        .flatten()
        .map(|target| format!("{target}::{rest}"))
}

/// **Is this variable's initializer a lambda expression?** — `auto f = [](int x) { … };`. These are classified as
/// functions for colouring: the name is called, and its type is an unnamed closure that a `variable` colour misleads
/// about. Only the *initializer* counts; a variable holding the result of an immediately-invoked lambda is a value.
fn a_lambda_is_the_initializer(view: &FileView, binding: &Binding) -> bool {
    let Some(declarator) = sema::types::declarator_declaring(&view.root, binding.name_range) else {
        return false;
    };
    let mut current = Some(declarator);
    while let Some(node) = current {
        if let Some(init) = CppInitDeclarator::cast(node.clone()) {
            return init
                .get_initializer()
                .and_then(|initializer| initializer.get_expr())
                .is_some_and(|expression| matches!(expression, CppExpr::LambdaExpr(_)));
        }
        current = node.parent();
    }
    false
}

/// What an indexed declaration of this shape is, for a colour.
///
/// Coarser than a binding, and the two are not merged into one function because they are not the same question: the
/// index records what a summary can hold (a kind, a scope name, whether the declaration is local), while a binding
/// knows which *scope object* it was bound in. A parameter of a function in another file, for example, arrives here
/// as a local variable — the summary does not keep the distinction, and guessing it from the spelling would be a
/// guess.
///
/// **A scoped function is a method**, and a namespace is the price of that: a summary records the scope's
/// *spelling* and not whether it is a class, so `std::to_string` arrives looking exactly like a member. The
/// alternative is to draw every library function as a free one, which is wrong about all of them; this is wrong
/// about the ones in a namespace, and only in the modifier a client draws differently.
pub(crate) fn kind_of_index(found: IndexedKind) -> Option<NameKind> {
    Some(match found.kind {
        DeclKind::Type => NameKind::Type,
        // **A constructor is its class's name**, and "no return type, name equal to the class's" is the language's own
        // definition of one — see [`IndexedKind::constructor`]. Drawn as a method, an out-of-class `Foo::Foo()` read as
        // a function named like its class, while the same name in the header was drawn as a type: one name, two
        // colours, and the definition was the odd one out.
        DeclKind::Function if found.constructor => NameKind::Type,
        DeclKind::Function if found.scope.is_some() => NameKind::Method,
        DeclKind::Function => NameKind::Function,
        // **An enumerator is not a variable to a reader.** The index has one kind for both — and says which is
        // which on [`IndexedKind::enumerator`] — while a theme draws an enumerator with its enumeration. Drawn as a
        // plain variable, `Color::Red` read as a global constant that happened to live inside a type.
        //
        // **Before the scoped-variable arm, not after it.** An enumerator always has a scope — the enumeration's —
        // so the field rule below matched first and every enumerator was drawn as a `property`. Measured on
        // `EmmyLuaCodeStyle`'s `TK_ELSEIF`: `kind_of` answered `Variable, scope Some("LuaTokenTypeDetail"),
        // enumerator true`, and the colour said `Property`.
        DeclKind::Variable if found.enumerator => NameKind::EnumMember,
        // **A variable with a scope is a field**, by the same reading as a function with a scope being a method.
        DeclKind::Variable if found.scope.is_some() => NameKind::Property,
        // A variable **template**'s declaration: a family of values rather than one — the distinction the buffer
        // path reads from its tree and this path reads from the fact's recorded template parameters.
        DeclKind::Variable if found.template => NameKind::VariableTemplate,
        DeclKind::Variable => NameKind::Variable,
        DeclKind::Namespace => NameKind::Namespace,
        DeclKind::MacroLike => NameKind::Macro,
        DeclKind::Other => return None,
    })
}

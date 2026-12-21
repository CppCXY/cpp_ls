//! **Completions and documentation** — the list after a `.`, the names in scope, and the doc comments a hover reads.
//!
//! Moved here from `session/mod.rs` without a change.

use super::super::*;
use crate::CompletionSet;
use crate::DeclFact;
use crate::DeclKind;
use crate::DeclModifiers;
use crate::HeaderIndex;
use crate::Known;
use crate::ProjectMember;
use crate::completion;
use crate::doc;
use crate::file;
use crate::index;
use crate::inlay;
use crate::sema;
use cpp_parser::CppAstNode as _;
use cpp_parser::CppDocComment;
use cpp_parser::CppParam;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::SourceRange;
use cpp_parser::source_range;
use cpp_parser::token_at;

impl<F: FileProvider + Clone> Session<F> {
    /// What to offer after a member access at `offset`: the object's type, its members, and the edit.
    /// **The cursor is a FILE offset**, as it is for `Session::completions` and `Session::name_completions`: the three
    /// completion queries speak the coordinates a client sends and each crosses the seam itself. This one did not, and
    /// the cost was a panic rather than a wrong list — `rowan` was handed a file offset for a rendering tree.
    pub fn member_completions(
        &self,
        view: &FileView,
        offset: FileOffset,
    ) -> Known<MemberCompletions> {
        let Some(offset) = view.reading_offset_of(offset) else {
            // A cursor the rendering does not have - in a region a macro replaced, or past its end.
            return Known::Unknown(UnknownReason::NotDeclaredHere(Box::from("")));
        };
        member_completions_at(
            self.store.index(),
            &mut |path| self.view(path),
            &view.scopes,
            &view.root,
            &view.source,
            &view.path,
            offset.get(),
        )
    }

    /// What to offer at a cursor with no member access: the scope's names, then the index's.
    pub fn name_completions(&self, view: &FileView, offset: FileOffset) -> Known<NameCompletions> {
        // **The cursor is a FILE offset; the tree is the RENDERING's.** These two coincided while a view was a parse
        // of the file's own text, so no caller had to know they were two things — and the moment `view` became the
        // reading a compiler is handed they stopped coinciding, by exactly the macro expansion. Measured on the
        // completion fixture: `Bad offset: range 0..6 offset 12`, where 6 is the rendering's length (`int x;`) and 12
        // is a position in the 18-byte file.
        //
        // The translation belongs **here** rather than in each handler: every caller holds a view and a cursor, the
        // pair is always the same pair, and a handler that forgot would get a wrong answer rather than an error —
        // which is exactly what happened three times while this boundary went in. See [`FileView`]'s note on the two
        // coordinate systems: an offset in the file goes in through `reading_offset_of`, and a range in the rendering
        // comes back out through `file_offset_of`.
        // **Prose first, and asked of the file's own text.** A comment and a literal are things a rendering has none
        // of, so a cursor in one arrives at the scope walk as an ordinary position and the answer is the file's names,
        // offered into a sentence. Measured: `a_comment_and_a_literal_offer_nothing` failed against this query while
        // `completions` was already refusing.
        if let Some(written) = view.written_text()
            && file::view::in_prose(written, offset.get())
        {
            return Known::Unknown(UnknownReason::NotDeclaredHere(Box::from("")));
        }

        let Some(offset) = view.reading_offset_of(offset) else {
            // The cursor is not in the rendering at all — in a region a macro replaced, or past its end. There is no
            // name to offer, and `Unknown` says so rather than answering about the nearest thing that is.
            return Known::Unknown(UnknownReason::NotDeclaredHere(Box::from("")));
        };
        index::project::name_completions_traced(
            self.store.index(),
            &view.scopes,
            &view.root,
            &view.path,
            offset.get(),
        )
    }

    /// **The completion list for a cursor** — the layer that decides *which* question the cursor is asking.
    ///
    /// The two queries above answer "what is visible here" and "what does this type have"; this one reads the
    /// shape at the cursor, picks between them, adds the language's own vocabulary (keywords, snippets, directives,
    /// headers), and orders the result by how near each declaration is to the reader. See
    /// [`crate::completion`] for the whole of the reasoning; the short version is that "every name reachable
    /// through the include graph" is a *correct* answer and a useless one, and the difference is the order.
    ///
    /// # The one thing this needs that the session does not already hold
    ///
    /// An `#include`'s answer is a **file name**, and nothing in the index or the tree knows one: the index holds
    /// the files somebody has read, and a reader typing `#include <chro` wants the header that is on the search
    /// path whether or not any file has included it. So the search path is walked once, when the session is built,
    /// and the project's own headers are listed from [`Session::project_files`] — see
    /// [`crate::completion::header_index`].
    ///
    /// # `is_incomplete` is the caller's to decide
    ///
    /// This returns [`CompletionSet::truncated`](crate::CompletionSet::truncated) — "the budget cut this list" —
    /// and it is deliberately **not** [`Session::pending`]. The two are different claims and a client reacts to them
    /// differently: pending work means "ask me again as you type, a name may be missing for the only reason that
    /// its file has not been read yet", while a capped list means the opposite ("do not ask again, this is the best
    /// I have"). A caller that merged them would leave a client retrying a list that cannot change.
    /// # What the two halves cost
    ///
    /// The header index is **cloned** rather than borrowed — see [`Session::headers`] — and on a project the size of
    /// the latency fixture that clone measures **0 ms**, against 350–1270 ms for the query beside it while the index
    /// was filling. It is named here because it is the obvious suspect for a per-keystroke cost and it is not one.
    pub fn completions(&self, view: &FileView, offset: FileOffset) -> CompletionSet {
        // **The list, then the edits that go with it.** A name offered from a header this file does not include is only
        // usable once the `#include` is there, so every item that carries an [`Inclusion`](crate::completion::Inclusion)
        // gets its insertion here — the position is a line in the **written** text, which the completion itself never
        // sees (it is computed on the rendering).
        let mut offered = self.completions_without_the_edits(view, offset);
        self.attach_the_inclusions(&mut offered, &view.path);
        offered
    }

    /// **The files this file could include to gain a name it does not have** — the completion side of
    /// `missing-include`.
    ///
    /// Only **strongly related** files, which is what keeps the list small and the offer believable: a file in the same
    /// directory, a header or module interface under a `[[library]]` the project names, or one under this file's own
    /// include directories. A file already reached by an `#include` is not a candidate (its names are visible), and
    /// `[completion] suggest_unincluded = false` turns the whole thing off.
    pub(crate) fn the_files_this_file_could_include(
        &self,
        path: &Path,
    ) -> Vec<completion::Unincluded> {
        if !self
            .project_config()
            .config
            .completion
            .suggest_unincluded
            .unwrap_or(true)
        {
            return Vec::new();
        }
        let include_paths = self.config_for(path).include_paths;
        let reached = self.store.index().include_closure(path);
        let directory = path.parent().map(|parent| parent.to_path_buf());
        let libraries: Vec<PathBuf> = self
            .project_config()
            .config
            .libraries
            .iter()
            .map(|library| library.root(&self.root))
            .collect();

        const MOST: usize = 64;
        let mut found = Vec::new();
        for file in &self.project {
            if found.len() >= MOST {
                break;
            }
            if file == path {
                continue;
            }
            let extension = file
                .extension()
                .and_then(|extension| extension.to_str())
                .map(|extension| extension.to_lowercase());
            let is_header = matches!(
                extension.as_deref(),
                Some("h" | "hpp" | "hxx" | "h++" | "inl" | "ipp")
            );
            let is_interface = matches!(extension.as_deref(), Some("cppm"));
            if !is_header && !is_interface {
                continue;
            }
            // **Already reached** by an `#include`, transitively: its names are visible, so there is nothing to add.
            let key = normalize_path(file, cfg!(windows));
            if reached.contains(&key) {
                continue;
            }
            let related = directory.as_deref() == file.parent()
                || libraries.iter().any(|root| file.starts_with(root))
                || include_paths
                    .iter()
                    .any(|held| file.starts_with(&held.directory));
            if !related {
                continue;
            }
            let inclusion = match self
                .store
                .index()
                .summary(file)
                .and_then(|summary| summary.modules.module.clone())
            {
                Some(module) => completion::Inclusion::Import(module.to_string()),
                None => completion::Inclusion::Include(completion::the_include_spelling(
                    file,
                    path,
                    &include_paths,
                )),
            };
            found.push(completion::Unincluded {
                file: file.clone(),
                inclusion,
            });
        }
        found
    }

    /// **Attach the `#include`/`import` each item carries**, as an edit at the file's include block.
    ///
    /// The completion layer knows *what* to add ([`crate::completion::Inclusion`]) and the session knows the file's
    /// text, which is where the *position* lives — after the last `#include` for one kind, after the module declaration
    /// or last `import` for the other. An item whose inclusion cannot be placed (a file whose text is not the one the
    /// completion was computed on) keeps its name and loses its edit, which is the harmless direction: the reader sees
    /// the name and no include, rather than an edit at an offset that may have moved.
    pub(crate) fn attach_the_inclusions(&self, offered: &mut CompletionSet, path: &Path) {
        if !offered.items.iter().any(|item| item.inclusion.is_some()) {
            return;
        }
        let Some(text) = self.vfs.held(path).map(|held| held.text.to_string()) else {
            return;
        };
        let after_includes = after_the_includes(&text);
        let after_imports = after_the_module_imports(&text);
        for item in &mut offered.items {
            let Some(inclusion) = &item.inclusion else {
                continue;
            };
            let at = match inclusion {
                completion::Inclusion::Include(_) => after_includes,
                completion::Inclusion::Import(_) => after_imports,
            };
            item.additional_edits
                .push((SourceRange::new(at, 0), inclusion.line()));
        }
    }

    /// **The completion before the `#include` edits are attached** — see [`Session::completions`].
    pub(crate) fn completions_without_the_edits(
        &self,
        view: &FileView,
        offset: FileOffset,
    ) -> CompletionSet {
        // **The headers this file could add**, and what accepting one of their names has to edit — see
        // `Session::the_files_this_file_could_include`.
        let unincluded = self.the_files_this_file_could_include(&view.path);
        // **The cursor is a FILE offset; the tree is the RENDERING's** — see [`Session::name_completions`], where the
        // full note is. A cursor that is not in the rendering has nothing to offer, and an empty set is the honest
        // answer rather than a list computed from the nearest position that *is* in it.
        // **The shapes that live in the file''s own text, decided before anything crosses the seam.**
        //
        // A rendering has none of them in it: a `#include` line is replaced by what it includes, a `#define` by
        // nothing, a comment is removed before the parse. So a cursor in one arrives at the context reader as whatever
        // the renderer put in that place - measured, `#inc` reached the tree at offset 0, so the replacement range for
        // `include` came back at the **start of the file**.
        //
        // Their answers need nothing from the reading either, which is why this is a shortcut rather than a special
        // case: directive names are a constant table, a header name comes from the search path, prose has no
        // suggestion to make, and a `#define`''s argument is the program''s names. The offset handed over is the
        // **file''s**, so the replacement range a client edits is in the buffer it is showing.
        //
        // **`offset` here is still the parameter**: one statement lower it is the *reading''s*, and for `"#inc\nint
        // x;\n"` the cursor at file offset 4 maps into the rendering at 0 - the directive is gone - so the written
        // text was asked at 0, before the `#`, and the list came from the vocabulary''s `include` *snippet*.
        // **A module name is the file's own question, asked first.** `import ` names a file, so the answer needs the
        // *project* rather than the reading — and unlike a directive, the context is the same in both readings
        // (`import math;` survives the preprocess untouched), so the file's text is where it is read from. Asked
        // before the `written_text` branch below because a view of the file's own text has no `written_text` at all,
        // and that branch is what a *rendering* is answered through.
        // **The shapes that live in the written text are decided before crossing into the reading.** Comments,
        // directives and module names have no rendering position; their ranges are file ranges.
        let Some(written) = self.written_file(&view.path) else {
            return CompletionSet::default();
        };
        let text = written.tokens.source.as_ref();
        let per_file = self.config_for_file(&view.path);
        let family = per_file.family;
        let language = per_file.language;
        {
            if let Some((written, range)) =
                completion::context::module_name_from_the_text(text, offset.get())
            {
                return self.module_completions(&written, range);
            }
        }

        // **A comment is prose in whichever reading answered.** The check below used to live inside the
        // `written_text` branch, which meant a file with **no rendering yet** — a buffer just opened, and every file
        // `inspect` asks about — was never asked whether the cursor is in a comment at all: measured, `inspect
        // complete` in `/// Hello w` answered the file's classes and functions, and the same happens in an editor
        // between opening a file and the cook finishing. So the text is chosen once, and the tree whose text it is
        // is the view's own for a file view and a parse of the written text for a rendering.
        {
            // **A documentation comment is prose to the renderer and a language of its own to a reader.**
            //
            // The refusal below is right for every other question — a `w.` in a comment is a member access only to
            // a tree — but a comment produces **no tokens at all** in the rendering (the cook removes it before the
            // parse), so the doc-comment position cannot be read from the reading at any offset. It is asked of the
            // written text instead, and the offset it answers with is the **file's**, which is the buffer the reader
            // is editing: same shortcut as a `#include`, and for the same reason.
            //
            // Asked before `in_prose`, which is the line that would otherwise turn the whole of a comment away.
            if let Some(
                context @ (completion::CompletionContext::DocComment { .. }
                | completion::CompletionContext::DocLink { .. }),
            ) = completion::doc_comment_in(text, offset.get())
            {
                return completion::completion_with(
                    self.store.index(),
                    &view.scopes,
                    &view.root,
                    &view.path,
                    offset.get(),
                    &self
                        .headers
                        .read()
                        .map(|headers| headers.clone())
                        .unwrap_or_default(),
                    context,
                    family,
                    language,
                    self.the_completion_budget(),
                    &[],
                );
            }

            // **A documentation comment's prose offers nothing**, and it is asked of the text rather than of the
            // lexer's tokens: a backtick is not a C++ token, so `` /// See [`Wid `` arrives as a comment followed by
            // an unrecognised character and an identifier — `in_prose` reads the identifier and answered "code",
            // which is how a link's question used to reach the code path.
            // **…and a code block is the exception**: `@code … @endcode` is an example of *code*, which is where a
            // name does belong, and it is asked before the refusal so an example keeps its completion.
            if doc::inside_a_code_block(text, offset.get()) {
                return completion::completion_at(
                    self.store.index(),
                    &view.scopes,
                    &view.root,
                    &view.source,
                    &view.path,
                    0,
                    &self
                        .headers
                        .read()
                        .map(|headers| headers.clone())
                        .unwrap_or_default(),
                    family,
                    language,
                    self.the_completion_budget(),
                    &[],
                );
            }

            if doc::is_a_documentation_comment(text, offset.get())
                || file::view::in_prose(text, offset.get())
            {
                return CompletionSet::default();
            }
            if let Some(context) = completion::context::directive_at(text, offset.get()) {
                match context {
                    // **The program is in the rendering; the buffer is in the file.** The `replace` range is carried by
                    // the context (read from the written text) and the *lookup* needs a reading offset - the one the
                    // cursor maps to, or the rendering''s end when it maps nowhere (measured: `one::` at the end of a
                    // file has no position in the rendering at all, and the answer was an empty set).
                    completion::CompletionContext::DirectiveArgument { .. } => {
                        let in_the_reading = view
                            .reading_offset_of(offset)
                            .map_or(view.source.len(), |at| at.get());
                        return completion::completion_with(
                            self.store.index(),
                            &view.scopes,
                            &view.root,
                            &view.path,
                            in_the_reading,
                            &self
                                .headers
                                .read()
                                .map(|headers| headers.clone())
                                .unwrap_or_default(),
                            context,
                            family,
                            language,
                            self.the_completion_budget(),
                            &[],
                        );
                    }
                    // **`MacroBody` is here too**: a `#define` line is in the file and not in the rendering, and the
                    // answer needs no reading position at all — the parameters come from the line, the macros from the
                    // summary.
                    context @ (completion::CompletionContext::DirectiveName { .. }
                    | completion::CompletionContext::Include { .. }
                    | completion::CompletionContext::MacroBody { .. }
                    | completion::CompletionContext::Condition { .. }) => {
                        return completion::completion_with(
                            self.store.index(),
                            &view.scopes,
                            &view.root,
                            &view.path,
                            offset.get(),
                            &self
                                .headers
                                .read()
                                .map(|headers| headers.clone())
                                .unwrap_or_default(),
                            context,
                            family,
                            language,
                            self.the_completion_budget(),
                            &[],
                        );
                    }
                    // **`Nothing` is an answer, not a miss**: prose, and a directive that takes no argument (`#endif `).
                    completion::CompletionContext::Nothing => {
                        return CompletionSet::default();
                    }
                    _ => {}
                }
            }
        }

        let Some(offset) = view.reading_offset_of(offset) else {
            return CompletionSet::default();
        };

        // The header index through its lock, and **an empty one on a poisoned lock**: a completion is a suggestion
        // list, and a thread that panicked while adding project files is no reason to fail the request — the
        // declarations below are the answer the reader came for.
        let headers = self
            .headers
            .read()
            .map(|headers| headers.clone())
            .unwrap_or_default();

        let mut set = completion::completion_at(
            self.store.index(),
            &view.scopes,
            &view.root,
            &view.source,
            &view.path,
            offset.get(),
            &headers,
            family,
            language,
            self.the_completion_budget(),
            &unincluded,
        );
        // **A member access on a constrained template parameter** — `auto f(A auto a) { a. }`. There is no class to
        // list members of: what the language gives `a` is what the concept's `requires` body names on it, so that is
        // the list. Asked only when the ordinary answer is empty, which is what makes it free for every other
        // completion — see [`Session::the_members_a_concept_requires`].
        if set.items.is_empty() {
            let required = self.the_members_a_concept_requires(view, offset.get(), set.replace);
            if !required.is_empty() {
                set.items = required;
            }
        }
        set
    }

    /// **The headers the search path can name** — what a `#include` is completed from.
    ///
    /// A clone rather than a borrow, because the answer is behind a lock that is written when the project's file
    /// list grows. See [`Session::completions`] for the whole reason.
    pub fn headers(&self) -> HeaderIndex {
        self.headers
            .read()
            .map(|headers| headers.clone())
            .unwrap_or_default()
    }

    /// **The documentation comment above a declaration** — what a hover shows when a file writes one.
    ///
    /// `file` and `offset` are the declaration's own coordinates, which is why they are arguments rather than
    /// something read from `view`: the fact a query resolved carries them, and the declaration can be in a file
    /// other than the one the cursor is in.
    ///
    /// # The one file that is not re-parsed
    ///
    /// The declaration in the file being edited is answered from the view the request already built, so a hover in
    /// the current file costs nothing extra. A declaration in another file needs that file's tree, which this
    /// session does not keep — a parse per question is the honest price of not caching a tree per file — and it is
    /// paid **only when the text before the declaration could hold a comment at all**
    /// ([`crate::file::view::might_be_documented`]). A header with no documentation above the declaration is
    /// therefore never parsed to find that out.
    ///
    /// The answer is the parser's node, not text: what a comment *says* — delimiters, line markers, `@param` — is
    /// the documentation layer's reading, and every consumer asking this question wants that reading rather than a
    /// copy of it.
    pub fn documentation(
        &self,
        view: &FileView,
        file: &Path,
        offset: usize,
    ) -> Option<CppDocComment> {
        let _ = view;
        // A comment belongs to the written reading: a rendering has removed it before the parse. Read the
        // comment's text and its owner from the written token stream, not from a second C++ parse under a
        // masked tree.
        let written = self.written_file(file)?;
        if !file::view::might_be_documented(&written.tokens.source, offset) {
            return None;
        }
        file::view::documentation_in_written(&written, offset)
    }

    /// **The type of the expression at `offset`**, as far as this analysis can tell — what a hover shows when the
    /// cursor is not on a name.
    ///
    /// The three answers are three different facts and a caller should keep them apart:
    ///
    /// * [`Known::Yes`] with the expression's text, its type, and the file the type came from — `this` in a member
    ///   function, `*p`, `f(x)`, `w.size`, a plain name;
    /// * [`Known::No`] when the cursor is in **no expression at all** — a `#define`, the punctuation between two
    ///   statements, a declaration's `const`. The question does not apply, which is not the same as an answer that
    ///   is missing;
    /// * [`Known::Unknown`] with the infer layer's own reason when the expression is there but its type is not
    ///   knowable here: a template that was never instantiated, a name nothing declares, a type computed rather
    ///   than read.
    ///
    /// # What "the expression" is
    ///
    /// The **innermost** one containing the offset ([`crate::sema::resolve::expression_at`]), so a cursor on
    /// `this` in `this->size` asks about `this`. A cursor in whitespace inside a statement is in no expression, and
    /// that is also the honest answer.
    /// **The type of this expression** — [`Session::type_at`] for a node the caller already holds.
    ///
    /// The offset form asks about the **innermost** expression containing a byte, which is the right question for a
    /// cursor and the wrong one for a caller that already has the expression: `Pair<int, int>{1, 2}`'s last byte is
    /// inside the braced list, so the offset question answered the *list*'s type for the object whose members were
    /// being asked about — and a hover said "`int` has no member `sum`" for a `Pair<int, int>`.
    pub fn type_of_the_expression(
        &self,
        view: &FileView,
        expression: &CppSyntaxNode,
    ) -> Known<ExpressionType> {
        let memo = index::project::TypeMemo::sharing(view.shapes());
        self.type_of_the_expression_with(&memo, view, expression)
    }

    /// [`Session::type_of_the_expression`] with the request's memo and declaration tables threaded in.
    pub(crate) fn type_of_the_expression_with(
        &self,
        memo: &index::project::TypeMemo,
        view: &FileView,
        expression: &CppSyntaxNode,
    ) -> Known<ExpressionType> {
        let written = expression.text().to_string().trim().to_string();
        match index::project::type_of_expression_memoed(
            memo,
            memo.shapes(),
            self.store.index(),
            &mut |path| self.view(path),
            &view.scopes,
            &view.root,
            &view.path,
            expression,
            0,
        ) {
            Known::Yes((type_of, file)) => Known::Yes(ExpressionType {
                expression: written,
                type_of: type_of.to_string(),
                type_value: Some(type_of),
                file,
            }),
            Known::Unknown(reason) => Known::Unknown(reason),
            Known::No => Known::No,
        }
    }

    /// **The type an `if constexpr` narrows a generic lambda's parameter to** — for a member asked of it.
    ///
    /// `std::visit([](auto const& value) { if constexpr (std::is_same_v<T, Circle>) { value.radius } }, shape)` has no
    /// type for `value` on its own (`auto`), and the question that *can* be answered is the one inside a branch: the
    /// condition names the alternative. Its own entry point because the narrowing is a question about the **object
    /// node** — the branch the cursor is in is a property of that node — and the name's type question never sees it.
    /// See [`index::project::a_narrowed_generic_parameter`].
    pub fn a_narrowed_generic_parameter(
        &self,
        view: &FileView,
        object: &CppSyntaxNode,
    ) -> Option<ExpressionType> {
        let (type_of, file) = index::project::a_narrowed_generic_parameter(
            self.store.index(),
            &mut |path| self.view(path),
            &view.scopes,
            &view.root,
            &view.path,
            object,
            0,
        )?;
        Some(ExpressionType {
            expression: object.text().to_string().trim().to_string(),
            type_of: type_of.to_string(),
            type_value: Some(type_of),
            file,
        })
    }

    /// **The type of an expression the file's own text cannot type, taken from its rendering.**
    ///
    /// `ci_func(ci)->p` is the case, and it is Lua 5.5.0's `ldebug.c:101`: `ci_func` is a macro, so the object is a
    /// `MacroCall` in the file's own tree and nothing there has a type for it — the hover answered "the type of
    /// `ci_func(ci)` is not known here" beside a member the project's own headers declare. The rendering has the
    /// expansion (`(&(…)->cl.l)`), and after it the chain types (`Proto *`).
    ///
    /// The expression is found by its **span**: the smallest expression in the rendering that covers the mapped first
    /// byte and reaches the mapped last one. "The expression at the mapped start" is a different question and was
    /// measured as the wrong one — the start of an expansion is a `(`, and what contains it is the whole `…->p`, which
    /// answers the *member*'s type rather than the object's.
    ///
    /// `None` when the file has no rendering, when the two ends do not map into one expression, or when the answer is
    /// unknown there too — the caller keeps the answer it had.
    pub fn the_type_of_an_expression_in_the_rendering(
        &self,
        path: impl AsRef<Path>,
        expression: &CppSyntaxNode,
    ) -> Option<ExpressionType> {
        let path = path.as_ref();
        let range = expression.text_range();
        let first = self.the_rendering_offset(path, usize::from(range.start()))?;
        // **The byte *after* the object**, not its last one: every written byte of a macro invocation maps to the
        // expansion's first byte, so the object's own end is not a boundary the rendering knows. What is exact is what
        // follows it — `->` of `ci_func(ci)->p` is written text and survives the expansion.
        let stop = self.the_rendering_offset(path, usize::from(range.end()))?;
        let rendered = self.view(path)?;
        let found = sema::resolve::the_largest_expression_between(&rendered.root, first, stop)
            .or_else(|| {
                let last =
                    self.the_rendering_offset(path, usize::from(range.end()).checked_sub(1)?)?;
                sema::resolve::the_smallest_expression_covering(&rendered.root, first, last)
            })?;

        match self.type_of_the_expression(&rendered, &found) {
            Known::Yes(found) => Some(found),
            _ => None,
        }
    }
    pub fn type_at(&self, view: &FileView, offset: ReadingOffset) -> Known<ExpressionType> {
        let memo = index::project::TypeMemo::sharing(view.shapes());
        self.type_at_with(&memo, view, offset)
    }

    /// [`Session::type_at`] with the request's memo and declaration tables threaded in — see
    /// [`index::project::TypeMemo`]. A caller that asks about many expressions of one view (`inlay_hints` asks once
    /// per `auto` declaration) shares this, so the file's `DeclarationShapes` is built once per request rather than
    /// once per expression.
    pub(crate) fn type_at_with(
        &self,
        memo: &index::project::TypeMemo,
        view: &FileView,
        offset: ReadingOffset,
    ) -> Known<ExpressionType> {
        let Some(expression) = sema::resolve::expression_at(&view.root, offset.get()) else {
            return Known::No;
        };

        let written = expression.text().to_string().trim().to_string();
        let answer = match index::project::type_of_expression_memoed(
            memo,
            memo.shapes(),
            self.store.index(),
            &mut |path| self.view(path),
            &view.scopes,
            &view.root,
            &view.path,
            &expression,
            0,
        ) {
            Known::Yes((type_of, file)) => Known::Yes(ExpressionType {
                expression: written.clone(),
                type_of: type_of.to_string(),
                type_value: Some(type_of),
                file,
            }),
            Known::Unknown(reason) => Known::Unknown(reason),
            Known::No => Known::No,
        };
        // **A macro invocation has no type in the file's own text — its expansion does.** `ci_func(ci)->p` is the
        // shape, and it is Lua 5.5.0's `ldebug.c:101`: `ci_func` is a macro, so the object of the arrow is a `MacroCall`
        // that nothing in this reading can type, and the answer was `UnknownType("ci_func")` beside a member the
        // project's own headers declare. The rendering holds the expansion and types the chain.
        //
        // Only when both are true: this reading has **nothing** to say, and the expression **contains an invocation**.
        // A crossing on anything else would be a second reading of the same text, and the two can disagree — that is
        // what a `#if` is for.
        if matches!(answer, Known::Unknown(_)) && expression_contains_a_macro_call(&expression) {
            // **A member of a macro's expansion is asked as a member, not as an expression.** A span cannot cross the
            // expansion exactly — the writer maps the invocation's trailing bytes to the end of what it expanded — so
            // asking the whole `tsvalue(o)->shrlen` in the rendering answered the *object*'s type (`TString*`) rather
            // than the member's. The object's type crosses correctly (its end is the expansion's end), and the member
            // is then found in it: `TString::shrlen`, `ls_byte`.
            if let Some(access) = sema::resolve::member_access_of(&expression)
                && let Some(object_type) =
                    self.the_type_of_an_expression_in_the_rendering(&view.path, &access.object)
                && let Known::Yes(list) = match &object_type.type_value {
                    Some(class) => self.members_of_type(view, class),
                    None => self.members_of(view, &object_type.type_of),
                }
                && let Some(member) = list
                    .members
                    .iter()
                    .find(|member| self.store.index().member_name(member) == access.member)
                && let Some(file) = self
                    .store
                    .index()
                    .member_path(member)
                    .map(Path::to_path_buf)
                && let Some(spelled) = self.store.index().member_type_spelling(member)
            {
                return Known::Yes(ExpressionType {
                    expression: written,
                    type_of: spelled.to_string(),
                    type_value: None,
                    file,
                });
            }
            // **A name alone is a declaration question, not a span.** A macro's name has no rendering counterpart at
            // all — the expansion replaced it — so the span cross would land on whatever surrounds the invocation and
            // answer that (`int` for `ci_func`, the enclosing call's return type). The name's own card is the hover's
            // business (`the macro's definition`), not a type.
            let a_name_alone = matches!(
                CppSyntaxKind::from(expression.kind()),
                CppSyntaxKind::NameExpr | CppSyntaxKind::IdentifierExpr
            );
            if !a_name_alone
                && let Some(found) =
                    self.the_type_of_an_expression_in_the_rendering(&view.path, &expression)
            {
                return Known::Yes(ExpressionType {
                    expression: written,
                    ..found
                });
            }
        }
        answer
    }

    /// **The member of the class the cursor is inside that `name` names** — C++'s unqualified member lookup.
    ///
    /// The hover's question, for a name the scope tree and the index cannot place: `shared_from_this()` inside a class
    /// deriving `std::enable_shared_from_this<Node>` is a member of the **base**, and no scope in the file declares it.
    /// `members_of` answers it, substituted, and this is the one-reader wrapper the hover uses. `None` when the cursor is
    /// not inside a class member, or the name is not a member of that class.
    pub fn member_of_the_enclosing_class(
        &self,
        view: &FileView,
        offset: ReadingOffset,
    ) -> Option<ProjectDefinition> {
        let member = self.member_row_of_the_enclosing_class(view, offset)?;
        Some(ProjectDefinition {
            file: member.fact.file,
            fact: member.fact,
        })
    }

    /// **The same member as a row**, for a display consumer that wants the *substituted* fact — the card shows
    /// `Node *` for a base's `T *`, and a [`ProjectDefinition`] is a reference to the declaration's own arena entry.
    pub fn member_row_of_the_enclosing_class(
        &self,
        view: &FileView,
        offset: ReadingOffset,
    ) -> Option<ProjectMember> {
        let callee = sema::resolve::name_node_at(&view.root, offset.get())?;
        index::project::a_member_row_of_the_enclosing_class(
            self.store.index(),
            &view.scopes,
            &view.root,
            &view.path,
            &callee,
            false,
        )
    }

    /// **The parameter names to draw at the calls in `range`** — see [`crate::inlay`].
    ///
    /// `range` is the range the client asked about, in the file's own coordinates. Everything this needs beyond
    /// the file in hand is the *callee's* file, which is why it is a session method: this is how a header a call
    /// reaches into is parsed, and it is parsed once per declaring file however many calls reach it.
    ///
    /// # Why the declaring file is read **as itself**, and not through [`Session::view`]
    ///
    /// Because `callee.name_offset` is an offset in the declaring file's **own text** — that is what a summary
    /// records — and `view` hands back the compiler's *rendering* whenever one is cached. A rendering has no line
    /// breaks and no comments, so the same number names a different place in it, `parameter_list_of` finds no
    /// declarator there, and the call yields **no hint**.
    ///
    /// Measured, and it is the whole of a report that said the hints came and went: an edit drops the rendering, so
    /// the request made **immediately** after a keystroke read the file as itself and hinted correctly; two seconds
    /// later the pump had rebuilt the rendering, the same call resolved to the same declaration with the same offset,
    /// and the parameter list could no longer be read. The refresh the pump sends then asks the client to ask again —
    /// and the second answer was the same broken one, which is why the hints did not come back.
    pub fn inlay_hints(&self, view: &FileView, range: SourceRange) -> Vec<ParameterHint> {
        // **One walk for both kinds of parameter hint.** The names at calls and the names at brace lists are two
        // features over the same tree, and each used to walk it separately.
        let syntax = view.syntax();
        let mut hints = inlay::parameter_hints(self.store.index(), view, syntax, range, |path| {
            self.view(path)
                .or_else(|| self.view_of_the_rendering_now(path))
        });
        // **A braced construction is a call the tree does not spell as one** — `Widget{3, 4}`. Its elements are the
        // same hint as a call's arguments, and they join the same list before the offsets are moved: a separate
        // category would make the reader ask twice about one line.
        hints.extend(self.braced_hints(view, syntax, range));
        // **Ascend C's kernel launch has an execution configuration a call does not**: `kernel<<<blockDim, l2ctrl,
        // stream>>>(args)`. The three positions are named here (`l2ctrl` is reserved); the argument list after the
        // group is hinted from the kernel declaration like a function call. Only the Ascend C family asks.
        if self.config_for_file(&view.path).family.is_ascend_c() {
            hints.extend(inlay::ascend_launch_hints(
                self.store.index(),
                view,
                syntax,
                range,
                |path| {
                    self.view(path)
                        .or_else(|| self.view_of_the_rendering_now(path))
                },
            ));
        }

        // **The range going in is the rendering's; the offsets coming out are the file's.**
        //
        // That asymmetry is not an accident and it is worth stating, because it is the shape of this seam: the walk
        // has to read a **tree**, so the range it is given is an offset in the rendering, while a hint is drawn in the
        // reader's own buffer — and the handler places it with `position_in_file(file, hint.offset)`, the *file's* line
        // index, as does `tests/inlay.rs`. Moving the offset here rather than in the handler is the same choice
        // `Session::classified_names` makes one function up, and for the same measured reason: the two consumers
        // agreeing is the contract, and a hint placed at an offset the cook shifted is a hint on **another line**.
        //
        // A hint the file cannot place is dropped, exactly as the handler drops one it cannot place ("a position the
        // file cannot place produces no hint rather than one at a guessed place").
        for hint in &mut hints {
            let Some(placed) = view.file_offset_of(ReadingOffset::new(hint.offset)) else {
                continue;
            };
            hint.offset = placed.get();
        }

        hints
    }

    /// **The types the file does not write** — `auto`, a range-for's element, each name of a structured binding, and
    /// the return type an `auto` function deduces. See [`crate::inlay::type_hints`] for the three shapes and the three
    /// refusals.
    ///
    /// The type of an expression and the return type of a declaration are both **this** session's questions, which is why
    /// the walk lives in `inlay` and the answers are handed to it: one reader of "what type is this", the same one the
    /// hover uses.
    ///
    /// The offsets are moved back into the file's coordinates exactly as [`Session::inlay_hints`] does, and for the same
    /// reason — a hint is drawn in the reader's own buffer.
    /// **The template parameter names and written parameter types of a call's callee** — the facts
    /// [`inlay::template_argument_hints`] binds against the argument types. `None` when the callee is not a single
    /// function declaration, when it writes its template arguments already, or when its parameter list cannot be read.
    fn template_arguments_of_a_call(
        &self,
        view: &FileView,
        call: &CppSyntaxNode,
    ) -> Option<(usize, Vec<String>, Vec<String>)> {
        let callee = call.children().next()?;
        let written = callee.text().to_string();
        // An explicit `make_pair<int, double>(…)` already says what the hint would; a second copy is noise, and the
        // argument mapping below is for the omitted positions only.
        if written.contains('<') {
            return None;
        }
        let end = usize::from(callee.text_range().end());
        let (fact_file, fact) = self.the_callee_fact(view, call)?;
        if fact.kind != DeclKind::Function || fact.parameters().is_empty() {
            return None;
        }
        // **Only the function's own template parameters can be deduced at its call.** `fact.parameters()` is the
        // whole template context a declaration sits in: a member function of a class template carries the CLASS's
        // parameters too (`GlobalTensor<T>::SetGlobalBuffer` has `T`), so a hint was printed at every such member
        // call (`xGm.SetGlobalBuffer(..., length)` → `T = …`) though the member is no template at all. Read the
        // callee declaration's own `template <…>` head and hint only when it has one.
        if !self.the_callee_declares_its_own_template_parameters(&fact_file, fact, call) {
            return None;
        }
        // **The inserted summary already has parameter types.** A fact's parameter resolves to the computation layer
        // through [`crate::ProjectIndex::parameter_type`] — a stored handle materialized read-only, so a
        // template-argument hint costs no parse and no write to the type store — and the hint quotes it.
        let parameter_types: Vec<String> = self
            .store
            .index()
            .parameter_facts_of(&fact_file, fact)
            .iter()
            .filter_map(|parameter| self.store.index().parameter_type(parameter))
            .map(|computed| computed.to_string())
            .collect();
        if parameter_types.is_empty() {
            return None;
        }
        Some((
            end,
            fact.parameters().iter().map(ToString::to_string).collect(),
            parameter_types,
        ))
    }

    /// **Does the callee declare template parameters of its own?** — see [`Self::template_arguments_of_a_call`].
    /// `fact.parameters()` includes the parameters of an enclosing class template, which a call cannot deduce; the
    /// declaration's own `TemplateDecl` is the question a hint is about.
    fn the_callee_declares_its_own_template_parameters(
        &self,
        fact_file: &Path,
        fact: &DeclFact,
        call: &CppSyntaxNode,
    ) -> bool {
        // **The answer without a reading of the declaring file.** A member function of a class template carries the
        // class's parameters in `fact.parameters()` and must not get a hint; a call through a member access is the
        // shape that would be wrong, so without the declaration to ask, a member call gets no hint (a plain call
        // keeps the old answer). This is the fallback, not the usual path: the declaration's own template head is
        // what answers when the view is in hand.
        let a_member_call = call
            .children()
            .next()
            .is_some_and(|callee| sema::resolve::member_access_of(&callee).is_some());
        let Some(declared_in) = self.view(fact_file) else {
            return !a_member_call;
        };
        // **The fact's `name_range` is a file offset; the view is the reading.** A header whose rendering has
        // already expanded includes has different offsets, so try the mapped reading offset first and the raw one
        // after it — the rule `deduced_returns_of_the_member` uses for the same translation.
        let at = fact.name_range.start_offset;
        let candidates = [
            declared_in.reading_offset_of(FileOffset::new(at)),
            Some(ReadingOffset::new(at)),
        ];
        for offset in candidates.into_iter().flatten() {
            let Some(token) = token_at(&declared_in.root, offset.get()) else {
                continue;
            };
            // **The token has to be the declaration's own name.** A mapped offset that lands in a neighbouring
            // declaration would read that declaration's template head instead.
            if token.text() != fact.name.as_str() {
                continue;
            }
            let Some(declaration) = token
                .parent_ancestors()
                .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::Declaration)
            else {
                continue;
            };
            return !index::project::template_parameters_in(&declaration).is_empty();
        }
        // Not found by offset: same answer as when the reading was missing.
        !a_member_call
    }

    pub fn type_hints(&self, view: &FileView, range: SourceRange) -> Vec<inlay::TypeHint> {
        // **One walk for the five type-shaped features** — the auto declarations, the generic lambdas, the
        // enumerators, the deduced template arguments and the braced constructors all read the same tree.
        let syntax = view.syntax();
        // **One memo for the whole answer.** Every `auto` declaration in the range asks for an expression's type,
        // and a fresh memo per ask meant a fresh `DeclarationShapes` walk of the file per ask.
        let memo = index::project::TypeMemo::sharing(view.shapes());
        let mut hints = inlay::type_hints(
            syntax,
            range,
            |at| match self.type_at_with(&memo, view, ReadingOffset::new(at)) {
                Known::Yes(found) => Some(found.type_of),
                _ => None,
            },
            // **The index's fact, not the binding's.** A name in this file is answered from the *binding* builder, which
            // records the return type the file wrote — and an `auto` return has none. The deduction
            // (`deduced_returns_of`) runs in the index's builder, so the fact that says `int` for `auto one()` is the
            // summary's; the local fact stays as the fallback for a file the index has not caught up with.
            |at| {
                let local = self.definition(view, ReadingOffset::new(at)).value();
                let indexed = local.as_ref().and_then(|found| {
                    let fact = self.definition_fact(found)?;
                    self.store
                        .index()
                        .definition(&fact.qualified_name(), &view.path)
                        .value()
                });
                indexed
                    .and_then(|found| {
                        let fact = self.definition_fact(&found)?;
                        self.store
                            .index()
                            .returns_spelling_of(fact)
                            .map(|spelled| spelled.to_string())
                    })
                    .or_else(|| {
                        local.and_then(|found| {
                            let fact = self.definition_fact(&found)?;
                            self.store
                                .index()
                                .returns_spelling_of(fact)
                                .map(|spelled| spelled.to_string())
                        })
                    })
            },
        );
        // **And a generic lambda's parameter**, whose type exists only at the call the lambda is an argument of —
        // see [`Session::a_generic_lambdas_parameter_type`], which is where the four rules live.
        hints.extend(inlay::lambda_parameter_hints(syntax, range, |parameter| {
            self.a_generic_lambdas_parameter_type(view, parameter)
        }));
        // **Enumerator values**, folded by the same constant reader the hover uses: `Red = 0`, `Blue = 6`.
        hints.extend(inlay::enum_value_hints(syntax, range, |at| {
            self.constant_value_at(view, ReadingOffset::new(at))
        }));
        // **Deduced template arguments at calls** — `make_pair<T = int, U = double>(…)`. The callee is read from the
        // same definition query a hover uses, and each argument's type from the same `type_at` the other hints use.
        hints.extend(inlay::template_argument_hints(
            syntax,
            view,
            range,
            |call| self.template_arguments_of_a_call(view, call),
            |argument| match self.type_at_with(
                &memo,
                view,
                // **The end of the expression, not its start.** `type_at` answers the innermost expression at a
                // byte; the start of `value > 0 || value < -1` is the name `value` (an `int`), and the start of
                // `true ? 1 : 0` is `true` (a `bool`). Both are subexpressions, and the conversion question is
                // about the whole value. The last byte is the whole expression's own.
                ReadingOffset::new(usize::from(argument.text_range().end()).saturating_sub(1)),
            ) {
                Known::Yes(found) => Some(found.type_of),
                _ => None,
            },
        ));
        for hint in &mut hints {
            // **Most type hints sit after the token they describe** (the end of a name, `]`, callee or argument), so
            // the far end of the last span is the position — `file_offset_of` walks forward into the next token's
            // span, which put the last enumerator's `= 18` on the line after `S_MTE3` when no comma followed it.
            // **A deduced return is the exception**: it is drawn BEFORE a body's `{`, the start of a token, and
            // maps by the span's start. Sending it through the end mapping put it one byte early (the space before
            // the brace).
            let placed = match hint.kind {
                inlay::TypeHintKind::DeducedReturn => {
                    view.file_offset_of(ReadingOffset::new(hint.offset))
                }
                _ => view.file_offset_of_end(ReadingOffset::new(hint.offset)),
            };
            let Some(placed) = placed else {
                continue;
            };
            hint.offset = placed.get();
        }
        hints
    }

    /// **The parameters a brace-initialised class hands its elements** — `Widget{3, 4}` where `parameter_hints` would
    /// have seen only a call. Folded into [`Session::inlay_hints`] because it is the same category: a parameter's
    /// name at the value it takes.
    fn braced_hints(
        &self,
        view: &FileView,
        syntax: &crate::file::SyntaxAnalysis,
        range: SourceRange,
    ) -> Vec<ParameterHint> {
        inlay::braced_parameter_hints(self.store.index(), view, syntax, range)
    }

    /// **What each long item's closing brace closes** — `} // namespace ns`. The length budget is the caller's
    /// (a project preference), and the answer is protocol-less: the LSP layer draws `// <label>` from it.
    pub fn closing_brace_hints(
        &self,
        view: &FileView,
        range: SourceRange,
        min_lines: usize,
    ) -> Vec<inlay::ClosingBraceHint> {
        inlay::closing_brace_hints(view, view.syntax(), range, min_lines)
    }

    /// **The values a file passes where another type is expected** — `f(1.5)` for `void f(int)`.
    ///
    /// Both sides are [`ComputedType`]s: the argument's is `type_at`'s structural answer, and the parameter's is the
    /// callee fact's ([`ProjectIndex::parameter_type`]) — so no spelling is parsed to compare them. The callee's fact
    /// is the same query `template_arguments_of_a_call` uses; a call this layer cannot resolve is skipped, because a
    /// guessed conversion is a wrong hint in the middle of the line.
    pub fn conversion_hints(&self, view: &FileView, range: SourceRange) -> Vec<inlay::TypeHint> {
        // **One walk for both conversion queries**: the call arguments and the declaration initializers are two
        // shapes of the same question over one tree.
        let syntax = view.syntax();
        // **One memo for both conversion queries** — the arguments and the declaration initializers ask the same
        // type engine about the same file, and each ask used to build the file's declaration shapes again.
        let memo = index::project::TypeMemo::sharing(view.shapes());
        let mut hints = inlay::conversion_hints(
            syntax,
            view,
            range,
            |argument| match self.type_of_the_expression_with(&memo, view, argument) {
                Known::Yes(found) => found.type_value,
                _ => None,
            },
            |call| {
                let (file, fact) = self.the_callee_fact(view, call)?;
                let parameters = self.store.index().parameter_facts_of(&file, fact);
                Some(
                    parameters
                        .iter()
                        .map(|parameter| self.store.index().parameter_type(parameter))
                        .collect(),
                )
            },
        );
        // **And the two places the declaration itself names the type**: an `=` initializer and a `return`. The
        // question is the same one, and so is the answer's shape — `1.5 → int` — which is why they share this query
        // rather than asking the editor for another category. The target is the written type, and the source is
        // [`Session::type_at`]'s structural answer, exactly as it is for a call's argument.
        hints.extend(inlay::declaration_conversion_hints(
            view,
            syntax,
            range,
            |expression| match self.type_of_the_expression_with(&memo, view, expression) {
                Known::Yes(found) => found.type_value,
                _ => None,
            },
        ));

        // **The range going in is the rendering's; the offsets coming out are the file's**, exactly as in
        // [`Session::inlay_hints`] and [`Session::type_hints`]. This loop used to be missing here, so a conversion
        // hint kept its rendering offset and was placed at that byte of the file instead: measured on
        // `02_splices.cpp`, the `→ Widget&` call-argument hint on line 88 was drawn **inside the `return` keyword**
        // of the function on line 82. A hint the file cannot place is left as it was, as the other two loops do.
        for hint in &mut hints {
            // **A hint sits after the token it describes** (the name, literal or callee has ended), so the far end of
            // the last span is the position — `file_offset_of` walks forward into the next token's span, which put
            // the last enumerator's `= 18` on the line after `S_MTE3` when no comma followed it.
            let Some(placed) = view.file_offset_of_end(ReadingOffset::new(hint.offset)) else {
                continue;
            };
            hint.offset = placed.get();
        }

        hints
    }

    /// **The single declaration a call's callee names, and the file it is written in** — what both the
    /// template-argument and the conversion hints read their parameter types from.
    ///
    /// A definition answer is a *reference*, not the declaration's facts: the fact carried by the reference is the
    /// file's own, and the index's copy is the one with the parameter lists and the deduced return types. The
    /// re-lookup by qualified name prefers the index's fact and falls back to the reference's.
    fn the_callee_fact<'a>(
        &'a self,
        view: &FileView,
        call: &CppSyntaxNode,
    ) -> Option<(PathBuf, &'a DeclFact)> {
        let callee = call.children().next()?;
        let end = usize::from(callee.text_range().end());
        let cursor = end.saturating_sub(1);
        let (_, range) = sema::resolve::name_at(&view.root, cursor)?;
        let Known::Yes(found) = self.definition(view, ReadingOffset::new(range.start_offset))
        else {
            return None;
        };
        let fact_file = self.definition_path(&found)?;
        let found_fact = self.definition_fact(&found)?;
        let fact = match self
            .store
            .index()
            .definition(&found_fact.qualified_name(), &view.path)
        {
            Known::Yes(indexed) => self.definition_fact(&indexed).unwrap_or(found_fact),
            _ => found_fact,
        };
        Some((fact_file, fact))
    }

    /// **The type a generic lambda's `auto` parameter has at the call site it is passed to.**
    ///
    /// `foo.call([](auto &&x) {})` is the shape: the closure is an **argument**, so until the callee is read there is
    /// no type for `x` at all. The answer comes from the callee's body —
    /// `void call(Fn &&fn) const { fn(*this); }` — where the parameter is called with `*this`: `Fn` is deduced from
    /// what the body passes it, `auto&&` binds an lvalue, and `x` is `Foo&` (or `const Foo&` in the `const` overload,
    /// where `*this` is `const Foo`).
    ///
    /// # The four rules, each of them measured on `test_cpp`'s `strings.cpp`
    ///
    /// 1. **The object's constness decides which overloads can be called**: a `const` object reaches only the `const`
    ///    members, so `cfoo.call(…)` has one candidate.
    /// 2. **A non-`const` object prefers the non-`const` member** — the language's own ranking of the implicit object
    ///    parameter — so `foo.call(…)` is the non-`const` `call` and `x` is `Foo&`, not `const Foo&`.
    /// 3. **A `requires` clause this layer cannot evaluate leaves the choice open** while more than one candidate
    ///    survives: `Bar::call` declares both overloads with `requires requires { fn(*this); }`, and `bar.call(…)`
    ///    gets no hint. A single candidate is still answered when it carries one — `cbar.call(…)` reaches only the
    ///    `const` member, and the clause is not what chose it.
    /// 4. **The parameter is the one the body calls**, by name: `Fn &&fn` gives `fn`, and the body's `fn(…)` is where
    ///    the type comes from. A parameter the body never calls is not deduced.
    ///
    /// `None` for every other shape — the lambda is not passed to a call, the callee has no declaration the index can
    /// name, the parameter has no name, the body never calls it — and that is the ordinary answer: a hint that guessed
    /// would put a wrong type inside the reader's line, which is the failure this round is about.
    pub fn a_generic_lambdas_parameter_type(
        &self,
        view: &FileView,
        parameter: &CppSyntaxNode,
    ) -> Option<String> {
        // **What the parameter was written with** — the rule that turns a deduced type into a spelling: `auto`
        // decays, `auto&` is a reference, `auto&&` keeps the argument's value category. The **type** and not the
        // parameter's text: `auto &&a` carries its name, and a spelling that has to be trimmed is one that will be
        // trimmed wrongly somewhere.
        let declared = CppParam::cast(parameter.clone())?;
        let binding = WrittenBinding::of(&declared.get_type_text())?;

        // **The call the lambda is an argument of.** Not the lambda's own body: the type comes from its caller.
        let lambda = parameter
            .ancestors()
            .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::LambdaExpr);
        let lambda = lambda?;
        let call = lambda
            .ancestors()
            .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::CallExpr)?;
        let arguments = sema::call_syntax::arguments_of(&call)?;
        let at = arguments
            .iter()
            .position(|argument| argument.text_range() == lambda.text_range())?;

        // **A member call**, which is the shape a callback is normally passed to: `object.member(…)`.
        let callee = call.children().next()?;
        let access = sema::check::member_access_above(&callee);
        let access = access?;
        let object_at = usize::from(access.object.text_range().start());
        let Known::Yes(object) = self.type_at(view, ReadingOffset::new(object_at)) else {
            return None;
        };
        let object_is_const = self.the_object_is_const(view, object_at);
        let object_is_const = object_is_const?;

        let members = match &object.type_value {
            Some(class) => self.members_of_type(view, class),
            None => self.members_of(view, &object.type_of),
        };
        let Known::Yes(list) = members else {
            return None;
        };
        let index = self.store.index();
        let mut candidates: Vec<&ProjectMember> = list
            .members
            .iter()
            .filter(|member| index.member_kind(member) == Some(DeclKind::Function))
            .filter(|member| index.member_name(member) == access.member)
            // **The argument has to be a *template parameter* of the callee.** `call(std::function<void(Foo&)>)`
            // needs no deduction — the type is written — so a candidate with a concrete parameter is not this
            // question's.
            .filter(|member| {
                // **A parameter the callee *declares as a template parameter*** — its own head names it, which is a
                // question about that declaration rather than the naming convention a check reads
                // (`names_a_template_parameter_for_a_check` knows `T` and `_Ty`, and `Fn` is neither).
                let Some(fact) = index.member_fact(member) else {
                    return false;
                };
                // **The parameter's own type, structurally.** A member's list is a fact like any other; each
                // parameter carries its lowered type, and the name a template parameter is compared against is the
                // type's bare name — no spelling is parsed and no text is split into words.
                let file = index.member_path(member).unwrap_or(Path::new(""));
                let (parameters, _) = sema::overload::parameters_in_facts(
                    index.parameter_facts_of(file, fact),
                    false,
                );
                let Some(parameter) = parameters.get(at) else {
                    return false;
                };
                let Some(core) = parameter.bare_name() else {
                    return false;
                };
                fact.parameters().iter().any(|name| name == core)
            })
            // Rule 1: a `const` object reaches only the `const` members.
            .filter(|member| {
                !object_is_const
                    || index
                        .member_modifiers(member)
                        .is_some_and(|modifiers| modifiers.contains(DeclModifiers::CONST))
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        // Rule 3: a constraint that cannot be evaluated leaves the choice open, while more than one survives.
        let constrained = |member: &&ProjectMember| {
            index
                .member_fact(member)
                .and_then(|fact| fact.requires_clause())
                .is_some_and(|clause| !clause.trim().is_empty())
        };
        if candidates.len() > 1 && candidates.iter().any(constrained) {
            return None;
        }
        // Rule 2: on a non-`const` object the non-`const` member is the better match.
        if !object_is_const
            && candidates.iter().any(|member| {
                !index
                    .member_modifiers(member)
                    .is_some_and(|modifiers| modifiers.contains(DeclModifiers::CONST))
            })
        {
            candidates.retain(|member| {
                !index
                    .member_modifiers(member)
                    .is_some_and(|modifiers| modifiers.contains(DeclModifiers::CONST))
            });
        }
        if candidates.len() != 1 {
            return None;
        }
        let chosen = candidates[0];
        let chosen_fact = index.member_fact(chosen)?.clone();
        let chosen_file = index.member_path(chosen)?.to_path_buf();

        // Rule 4: the parameter's name, and the body's call of it.
        let name = sema::call_syntax::parameter_names_of_fact(
            index.parameter_facts_of(&chosen_file, &chosen_fact),
        )?
        .get(at)
        .cloned()
        .flatten()?;
        let declaring = self.view(&chosen_file)?;
        // **That member's own body**, not the file: the first call named `fn` in a file that declares two classes is
        // the other class's, and the report this answers is a project where it was — `cbar.call(…)` was answered with
        // the type `Foo::call` passes its callback.
        let declared_at = self
            .the_declaration_node(&chosen_file, chosen_fact.name_range.start_offset)
            .unwrap_or_else(|| declaring.root.clone());
        let (argument, spelled) = the_argument_the_body_passes(&declaring, &declared_at, &name)?;
        let Known::Yes(passed) = self.type_at(
            &declaring,
            ReadingOffset::new(usize::from(argument.text_range().start())),
        ) else {
            return None;
        };
        // **`*this` is `const T` in a `const` member** — the one qualifier the type of `this` does not carry here, and
        // the difference between `Foo&` and `const Foo&`, which is the whole answer for `cfoo.call(…)`.
        let mut deduced = passed.type_of;
        if spelled.trim() == "*this" && chosen_fact.modifiers.contains(DeclModifiers::CONST) {
            deduced = format!("const {deduced}");
        }
        let lvalue = spelled.trim().starts_with('*') || is_a_name_expression(&argument);
        binding.bind(&deduced, lvalue)
    }
}

/// **How a generic lambda's parameter was written**, which is what turns a deduced type into a name.
///
/// The three forms are three different answers for one deduced `T`: `auto` copies (and drops a reference),
/// `auto&` binds an lvalue only, and `auto&&` is a forwarding reference that keeps whatever the argument's value
/// category was.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WrittenBinding {
    ByValue,
    Reference,
    Forwarding,
    ConstReference,
}

impl WrittenBinding {
    /// `None` for a parameter that is not written with `auto` at all.
    fn of(written: &str) -> Option<WrittenBinding> {
        let written: String = written
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        if !written.contains("auto") {
            return None;
        }
        Some(match written.as_str() {
            "auto" => WrittenBinding::ByValue,
            "auto&" => WrittenBinding::Reference,
            "auto&&" => WrittenBinding::Forwarding,
            "constauto&" => WrittenBinding::ConstReference,
            _ => return None,
        })
    }

    /// The spelling the parameter's type has, given the type the call site passes and whether it is an lvalue.
    fn bind(self, deduced: &str, lvalue: bool) -> Option<String> {
        match self {
            WrittenBinding::ByValue => Some(deduced.to_string()),
            WrittenBinding::Reference => lvalue.then(|| format!("{deduced}&")),
            WrittenBinding::Forwarding if lvalue => Some(format!("{deduced}&")),
            WrittenBinding::Forwarding => Some(format!("{deduced}&&")),
            WrittenBinding::ConstReference => Some(format!("const {deduced}&")),
        }
    }
}

/// **The argument a callee's body passes to its callback parameter**, and its text.
///
/// `void call(Fn&& fn) { fn(*this); }` — asked for `fn`, this is `*this`. The first call of that name **in a
/// statement of the body** is the answer: a callback invoked twice with different types would be one this layer
/// cannot spell, and a hint from the first call would be a guess about the second.
fn the_argument_the_body_passes(
    declaring: &FileView,
    declaration: &CppSyntaxNode,
    name: &str,
) -> Option<(CppSyntaxNode, String)> {
    for call in declaration
        .descendants()
        .filter(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::CallExpr)
    {
        let Some(callee) = call.children().next() else {
            continue;
        };
        if callee.text().to_string().trim() != name {
            continue;
        }
        let Some(arguments) = sema::call_syntax::arguments_of(&call) else {
            continue;
        };
        let Some(argument) = arguments.into_iter().next() else {
            continue;
        };
        let spelled = declaring
            .get_token_text(source_range(argument.text_range()))
            .unwrap_or_default()
            .to_string();
        return Some((argument, spelled));
    }
    None
}

/// **Is this expression a name** — an identifier, a member access, a subscript, a dereference? Those are the shapes
/// that bind to a reference; a literal, a call and a braced initialisation are prvalues.
///
/// A *node* question rather than a text one, because `f() + 0` and `f()` share a text prefix and differ in category.
fn is_a_name_expression(argument: &CppSyntaxNode) -> bool {
    matches!(
        CppSyntaxKind::from(argument.kind()),
        CppSyntaxKind::NameExpr | CppSyntaxKind::MemberExpr
    )
}

/// **Does this expression contain a macro invocation?** The rendering fallback is for macros: their expansion
/// is in the cooked text, while the file's own tree has only a `MacroCall`. Crossing for an ordinary expression
/// can land on an unrelated expression when offsets map across an inlined header (measured: a monadic
/// `optional::transform` chain answered `divide(6, 2)`'s `int`).
fn expression_contains_a_macro_call(expression: &CppSyntaxNode) -> bool {
    CppSyntaxKind::from(expression.kind()) == CppSyntaxKind::MacroCall
        || expression
            .descendants()
            .any(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::MacroCall)
}

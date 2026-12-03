//! **The questions one file can be asked, with the answers remembered for as long as the request lasts.**
//!
//! A [`SemanticModel`] is a **borrowed view of one file plus the ability to look at another** — the index as it
//! stands, this file's tree and scopes, and a way to obtain the tree of a file this one's declarations point into.
//! It answers single-file semantic questions and caches every answer for its own lifetime.
//!
//! ```text
//!   one request  ─┬─  FileView      one file parsed          (already one per request)
//!                 └─  SemanticModel that view + the index + a resolver + a memo
//! ```
//!
//! # Why it exists, and the two numbers that made the case
//!
//! Four call sites asked [`type_of_expression`](crate::index::project::type_of_expression) and every one of them
//! passed the same resolver:
//!
//! ```text
//!   type_of_expression(index, &mut |_: &Path| None, scopes, root, path, …)
//! ```
//!
//! A resolver that always answers `None` is **the accurate spelling of "there is no session here"**: the inference
//! engine needs the tree of a *different* file as soon as a declaration it is reading points into a header, and it
//! gives up when it cannot have one. Measured on MSVC's `<vector>`, from the diagnostics channel:
//!
//! ```text
//!   1491 calls to type_of_expression, each 47–54 ms, for 3537 ms of one request
//! ```
//!
//! — and the overwhelming majority of those calls were asking about an initialiser whose type lives in another
//! file, which is exactly the question the closure had already refused. The model is the place where the tree of
//! *that* file can be obtained, once, and remembered for the rest of the request.
//!
//! # Why the memo needs no invalidation rule
//!
//! Because the model **is the request**. A long-lived cache of the same answers would need a key,
//! an eviction rule and a story about what happens when a file moves underneath it; this needs none
//! of the three.
//!
//! # What it is not
//!
//! **Not a second index.** Questions about the *project* — which file declares a name, what a symbol's references
//! are — stay with [`ProjectIndex`], which is the one implementation of them. The model's reason to exist is narrow
//! and hard: it is the only thing that holds both this file's tree **and** a way to get another's.

use crate::FileView;
use crate::completion;
use crate::sema;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use cpp_parser::CppSyntaxNode;

use crate::index::project::{self, MemberList, ProjectIndex};
use crate::index::types::{ComputedType, TypeId};
use crate::sema::types::Type;
use crate::summary::DeclaredType;
use crate::{Known, ScopeTree};

/// **A file, the index, and a way to read another file** — see the module documentation.
pub struct SemanticModel<'a> {
    index: &'a ProjectIndex,
    root: &'a CppSyntaxNode,
    scopes: &'a ScopeTree,
    source: &'a str,
    path: &'a Path,
    /// How to obtain a file's tree, when a declaration points into one. The caller owns what this *means*: a
    /// session hands over a closure that parses and holds; a test hands over one backed by its fixtures.
    ///
    /// Boxed and owned rather than borrowed, because the caller constructs it on the spot — `&mut resolver` for a
    /// local does not outlive the call that made it — and boxed rather than generic so that `SemanticModel` has one
    /// type and can appear in a signature without naming a closure.
    resolver: RefCell<Box<dyn FnMut(&Path) -> Option<FileView> + 'a>>,
    /// What this model has already been asked, by node. `RefCell` because the queries are `&self` — a caller with a
    /// shared model is the ordinary case, and a check that had to hold `&mut` would not be able to ask two questions
    /// while iterating the file.
    types: project::TypeMemo,
    /// **The computed form of the storage handles this request has already materialized.** Materializing copies names
    /// and shares children; one member walk asks the same handle many times, and the request, not the index, is the
    /// right owner of that cache.
    computed: RefCell<BTreeMap<TypeId, ComputedType>>,
    /// **What `members_of` was asked, and what it answered** — a class's members do not change during one file's checks, and
    /// the same class is asked once per member access. See `members_of` for the measurement that made this necessary.
    members: RefCell<BTreeMap<String, Known<MemberList>>>,
    /// The same answers keyed by the **computed** type, so a caller entering through `members_of_computed` does not
    /// stringify its arguments on every request. This is the computation-side memo; the index has no part in it.
    computed_members: RefCell<HashMap<ComputedType, Known<MemberList>>>,
    /// **This file's declaration table**, built at most once for the model's lifetime.
    ///
    /// Every member query used to build one for itself: the table is a pass over the whole tree, and a pull asks
    /// for one per class-typed declaration, so that pass dominated the pull (1 801 builds, 6.6 s of a 7.2 s
    /// diagnostic pass on a 901-line file — `docs/diagnostics-performance.md` §2.4). The cell makes the table a
    /// *request*-scoped object, the same way `types` and `members` are.
    shapes: sema::declarations::ShapeTable,
}

impl<'a> SemanticModel<'a> {
    /// **The public constructor** — cheap, because it borrows the data and owns only the resolver and an empty
    /// memo.
    ///
    /// `resolver` is what makes this a *model* rather than a view: it is how the questions that reach into another
    /// file are answered. A caller with no way to read another file passes `Box::new(|_| None)`, and gets exactly
    /// the behaviour the four `type_of_expression` call sites had before this type existed.
    pub fn new(
        index: &'a ProjectIndex,
        root: &'a CppSyntaxNode,
        scopes: &'a ScopeTree,
        source: &'a str,
        path: &'a Path,
        resolver: Box<dyn FnMut(&Path) -> Option<FileView> + 'a>,
    ) -> SemanticModel<'a> {
        SemanticModel {
            index,
            root,
            scopes,
            source,
            path,
            resolver: RefCell::new(resolver),
            types: project::TypeMemo::default(),
            computed: RefCell::new(BTreeMap::new()),
            members: RefCell::new(BTreeMap::new()),
            computed_members: RefCell::new(HashMap::new()),
            shapes: sema::declarations::ShapeTable::new(),
        }
    }

    /// **The type of an expression, remembered per node** — the query the checks and completion both ask.
    ///
    /// Cached by the node's **range**, not by its text: two occurrences of one spelling are two different types
    /// when they stand in different scopes, so a text key would answer about the wrong one. A range is unique
    /// within the file the model was built for, which is the only file it is asked about.
    ///
    /// **The memo is the engine's, not a cache in front of it.** This used to answer the top-level question from a
    /// map and pass the recursion through unfiltered — so `e.U.Start.Kind` re-deduced the `auto` declaration behind
    /// `e` eleven times, and a 2 800-line file was 382 questions that cost 5 923 ms. The map is now the same one
    /// [`project::type_of_expression_memoed`] consults for every sub-expression.
    pub fn type_of(&self, expression: &CppSyntaxNode) -> Known<(Type, PathBuf)> {
        // **A/B switch, kept**: `CPPLS_NO_INFERENCE=1` answers every question `Unknown`, which is the only way to
        // measure what the rules cost *without* the inference they do — the difference between this and the normal
        // run is the inference layer's share of a diagnostics pull, and it is what says whether the next work is in
        // the engine or in the walks. It is not a mode: the analysis it produces is deliberately wrong.

        // One borrow of the resolver for the whole inference, so a question that reaches into another file — and the
        // question *inside* that answer, recursively — all go through the same memo and the same resolver. The `RefCell`
        // is borrowed as a *field*, not as `self`, which is what keeps a second query on this model possible while this one
        // runs.
        let mut resolver = self.resolver.borrow_mut();
        project::type_of_expression_memoed(
            &self.types,
            &self.shapes,
            self.index,
            &mut **resolver,
            self.scopes,
            self.root,
            self.path,
            expression,
            0,
        )
    }

    /// **Materialize a stored handle once per request.** The store stays read-only; this is the computation-side
    /// cache the query is allowed to own.
    pub fn computed_type(&self, id: TypeId) -> Option<ComputedType> {
        if let Some(found) = self.computed.borrow().get(&id) {
            return Some(found.clone());
        }
        let found = self.index.types().materialize(id)?;
        self.computed.borrow_mut().insert(id, found.clone());
        Some(found)
    }

    /// **A member's type in the computation layer**: the stored handle materialized once, then the member's own
    /// instantiation bindings applied structurally. No spelling is parsed and no new `TypeId` is interned.
    pub fn computed_type_of_member(&self, member: &crate::ProjectMember) -> Option<ComputedType> {
        let fact = self.index.member_fact(member)?;
        let base = match &fact.type_of {
            DeclaredType::Stored(id) => self.computed_type(*id)?,
            DeclaredType::Computed(computed) => (**computed).clone(),
            DeclaredType::None => return None,
        };
        Some(match &member.substitution {
            Some(substitution) => base.substituted(&substitution.bindings),
            None => base,
        })
    }

    /// **A member's return type in the computation layer** — [`SemanticModel::computed_type_of_member`]'s other
    /// half, for the member functions whose declared type is the one they return.
    pub fn member_returns(&self, member: &crate::ProjectMember) -> Option<ComputedType> {
        let fact = self.index.member_fact(member)?;
        let base = match &fact.returns {
            DeclaredType::Stored(id) => self.computed_type(*id)?,
            DeclaredType::Computed(computed) => (**computed).clone(),
            DeclaredType::None => return None,
        };
        Some(match &member.substitution {
            Some(substitution) => base.substituted(&substitution.bindings),
            None => base,
        })
    }

    /// **A member's name**, resolved through the index — the accessor a consumer uses where it used to read
    /// `member.fact.name`.
    pub fn member_name<'m>(&'m self, member: &'m crate::ProjectMember) -> &'m str {
        self.index.member_name(member)
    }

    /// **A member's kind**, resolved through the index.
    pub fn member_kind(&self, member: &crate::ProjectMember) -> Option<crate::DeclKind> {
        self.index.member_kind(member)
    }

    /// **A member's written type, substituted with its instantiation** — the display edge.
    pub fn member_type_spelling(&self, member: &crate::ProjectMember) -> Option<String> {
        self.index.member_type_spelling(member)
    }

    /// **A member's written return type, substituted with its instantiation** — the display edge.
    pub fn member_returns_spelling(&self, member: &crate::ProjectMember) -> Option<String> {
        self.index.member_returns_spelling(member)
    }

    /// **A member's parameter list, substituted with its instantiation** — `(int value)` for `push_back` on a
    /// `std::vector<int>`.
    pub fn member_parameter_list(&self, member: &crate::ProjectMember) -> Option<String> {
        self.index.member_parameter_list(member)
    }

    /// **The members of a computed type**, with its arguments kept as data rather than re-parsed from a spelling.
    /// The current index entry still takes the written class string; this method is the computation-side entry point
    /// the per-member substitution view will use.
    pub fn members_of_computed(&self, class: &ComputedType) -> Known<MemberList> {
        if let Some(answer) = self.computed_members.borrow().get(class) {
            return answer.clone();
        }
        let listed = project::members_of_inner(
            &self.shapes,
            self.index,
            self.scopes,
            self.root,
            self.path,
            &class.to_string(),
        );
        let answer = project::substituted_members_for(self.index, self.path, class, listed);
        self.computed_members
            .borrow_mut()
            .insert(class.clone(), answer.clone());
        answer
    }

    /// **The members of a class, inherited ones included** — see [`project::members_of`].
    ///
    pub fn members_of(&self, class: &str) -> Known<MemberList> {
        // **Memoised, because the same class is asked dozens of times per file.** Measured on one header of a real project:
        // `std::vector<heap_entry>` was asked **64 times** and each answer cost about **589 ms** — 37 seconds of a file that
        // took 45, and the reason five different rules all looked slow. The memo is the same shape as the `types` one beside
        // it: a `RefCell` keyed by the question, because the queries are `&self` and a shared model is the ordinary case.
        if let Some(answer) = self.members.borrow().get(class) {
            return answer.clone();
        }
        let answer = self.members_of_uncached(class);
        self.members
            .borrow_mut()
            .insert(class.to_string(), answer.clone());
        answer
    }

    fn members_of_uncached(&self, class: &str) -> Known<MemberList> {
        // **The computation layer reads the uncached answer.** The index's member-list cache is a project-wide
        // memo; this model is the request. Two caches for one question is how a stale substitution outlives the
        // request that made it, so `members` above is the only memo on this path.
        let listed = project::members_of_inner(
            &self.shapes,
            self.index,
            self.scopes,
            self.root,
            self.path,
            class,
        );
        // **The class's arguments, written through its members** — see [`project::substituted_members`].
        project::substituted_members(self.index, self.path, class, listed)
    }

    /// **The class a `->` reaches, and whether a pointer was followed to get there.**
    ///
    /// One implementation of the rule — a pointer's pointee, a class's own `operator->`, `element_type` — borrowed
    /// from [`crate::completion::the_class_after_the_operator`], which `ptr->` completion has used since the smart
    /// pointers landed. `undefined-field` asks it for an arrow, which it used to skip outright: "an arrow is not
    /// evidence" was the right answer while nothing here could follow one.
    pub fn the_class_after_an_arrow(&self, written: &Type) -> Option<(String, bool)> {
        completion::the_class_after_the_operator(
            self.index,
            self.scopes,
            self.root,
            self.path,
            written,
            true,
        )
    }

    /// **The members written in the class itself** — no base walk, no substitution.
    ///
    /// [`SemanticModel::members_of`] is the reader's question (what can be written after `.`), and it walks the base
    /// chain: measured on `test_module`'s `import std;` file, `members_of("std::vector")` is **ten bases and 583 ms**
    /// of walking for a class whose own list is empty. A check that only needs the class's own constructors —
    /// `assign-type-check` — was paying that on every pull. See [`project::own_members_of`].
    pub fn own_members_of(&self, class: &str) -> Known<Vec<project::FactRef>> {
        project::own_members_of_with(
            &self.shapes,
            self.index,
            self.scopes,
            self.root,
            self.path,
            class,
        )
    }

    /// **Does `name` name a template parameter *where it is used*** — the `C` of `template <class C>`?
    ///
    /// The question a consumer must ask *before* treating a name as a class, and the reason it is not answered by
    /// [`project::members_of`] is worth stating: that function is asked about a **spelling**, and by the time it has
    /// one there is nothing left in it that says whether the spelling named a class or a parameter. A template
    /// parameter is recorded in the index as `DeclKind::Type` — the same kind a class gets, because `DeclFact` does
    /// not carry `BindingKind` — so the index cannot tell them apart either.
    ///
    /// The **scope tree** can, and this is the question asked of it: a parameter is bound in a
    /// `ScopeKind::TemplateParameters` scope which carries no name of its own (`sema::scopes` creates it with `None`,
    /// because a parameter declares nothing a `::` name could reach), so a walk of the chain outward from the use is
    /// what finds it.
    ///
    /// # Why it is asked at an offset rather than of the file
    ///
    /// Measured, and it is the whole reason for the parameter. Asking "is `C` a parameter anywhere in this file"
    /// answered **yes** for
    ///
    /// ```cpp
    /// template <class C> void f() { C x; x.m; }   // a parameter here
    /// struct C { int n; };
    /// void g() { C x; x.m; }                      // …and a class here, which must still be reported
    /// ```
    ///
    /// so the class's `x.m` went unreported: a suppression that silences correct code one scope away from where it
    /// was meant to apply. A name is looked up from where it is written, so that is where the question starts.
    pub fn names_a_template_parameter(&self, name: &str, at: usize) -> bool {
        if name.is_empty() {
            return false;
        }

        let Some(innermost) = self.scopes.scope_at(at) else {
            return false;
        };

        self.scopes.scope_chain(innermost).iter().any(|id| {
            self.scopes.scope(*id).is_some_and(|scope| {
                scope.kind == sema::symbol::ScopeKind::TemplateParameters
                    && scope.bindings.iter().any(|binding| binding.name.is(name))
            })
        })
    }

    /// The file this model is about.
    pub fn path(&self) -> &Path {
        self.path
    }

    /// The text this model is about.
    pub fn source(&self) -> &str {
        self.source
    }

    /// The tree this model is about.
    pub fn tree(&self) -> &CppSyntaxNode {
        self.root
    }

    /// The index behind this model.
    pub fn index(&self) -> &ProjectIndex {
        self.index
    }

    /// The scopes of the file this model is about.
    pub fn scopes(&self) -> &ScopeTree {
        self.scopes
    }
}

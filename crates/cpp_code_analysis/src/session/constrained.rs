//! **What a concept requires of its parameter** — the members a constrained template parameter has.
//!
//! ```cpp
//! template <class T> concept A = requires(T a) { { a.foo() } -> B; };
//!
//! auto f(A auto a) {
//!     a.       // <- `foo`, and nothing else is knowable here
//! }
//! ```
//!
//! `a` is a **template parameter** constrained by `A`: there is no class whose members it has, and no type any lookup
//! can find. What says what `a` can do is the concept's own `requires` body — `{ a.foo() }` — and every type that
//! satisfies `A` must provide exactly those names. So completion after `a.` lists them, which is the answer the
//! language gives at that point.
//!
//! Measured on `cpp_modules/src/test.cpp`: `a.` inside `auto f(A auto a)` offered **nothing** before this.
//!
//! # What it does not do, and why
//!
//! Only the names the concept's requires-expression writes on its **own parameter**. A requirement written through
//! another concept (`-> B`) constrains the *result*, not a name of `a`, and following it into `B` would be claiming
//! members of the returned type. A name reached through a call on the parameter (`a.foo().bar`) is not listed either:
//! `bar` is a member of whatever `foo` returns, which the concept has not said.

use super::*;
use crate::CompletionItem;
use crate::completion;
use crate::sema;
use cpp_parser::CppAstNode;
use cpp_parser::CppAstToken;
use cpp_parser::CppExpr;
use cpp_parser::CppNameExpr;
use cpp_parser::CppParamList;
use cpp_parser::CppRequiresClause;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::CppTemplateParamList;
use cpp_parser::SourceRange;
use cpp_parser::token_at;

impl<F: FileProvider + Clone> Session<F> {
    /// **The completion items the concept constraining a parameter requires** — one per the names the concept names
    /// on that parameter, with the concept shown in the detail line.
    ///
    /// `at` is a **reading** offset (the tree's coordinates) and `replace` is the edit range the caller's completion
    /// context carries; an empty range is the ordinary `a.` with the cursor right after the dot.
    pub fn the_members_a_concept_requires(
        &self,
        view: &FileView,
        at: usize,
        replace: SourceRange,
    ) -> Vec<CompletionItem> {
        let Some(access) = sema::resolve::member_access_at(&view.root, at) else {
            return Vec::new();
        };
        // Only the empty member: `a.` is the question, `a.foo` is a name the reader already wrote.
        if !access.member.is_empty() {
            return Vec::new();
        }
        // **The object may be a call whose result a concept constrains** — `{ a.foo() } -> B` says the value `foo`
        // returns satisfies `B`, so `a.foo().` has the members `B` requires, and `a.foo().get().` the ones `B`'s own
        // result constraint requires. The chain is walked from the inside out, one call at a time, so a program that
        // states its types in requirements rather than in classes gets as many hops as it wrote.
        let concepts = self.the_concepts_of_an_expression(view, &access.object, 0);
        let mut items: Vec<CompletionItem> = Vec::new();
        for concept in &concepts {
            let Some(required) = self.the_members_the_concept_names(concept, &view.path) else {
                continue;
            };
            for (name, called) in required {
                // **One row per name**, even when two concepts require it: the list is something a reader picks from,
                // and the detail line names the concept that was asked first.
                if items.iter().any(|item| item.label == name) {
                    continue;
                }
                let mut item = CompletionItem::word(
                    &name,
                    if called {
                        completion::ItemKind::Method
                    } else {
                        completion::ItemKind::Field
                    },
                    &format!("required by concept `{concept}`"),
                );
                item.replace = replace;
                items.push(item);
            }
        }
        items
    }

    /// **The concepts that constrain what an expression's value satisfies** — the walk a chain of required calls
    /// needs.
    ///
    /// A name answers with the concepts its declaration is constrained by (`A auto a`); a call answers with the
    /// concepts its *receiver's* concepts say the call's result satisfies (`{ a.foo() } -> B`), which is the only
    /// statement of that result's members anywhere in the program. Recursion is on the receiver, so
    /// `a.foo().get()` is `get` applied to what `B` says `foo` returns, and the depth is bounded because a program
    /// may state the chain in a circle.
    fn the_concepts_of_an_expression(
        &self,
        view: &FileView,
        expression: &CppSyntaxNode,
        depth: usize,
    ) -> Vec<String> {
        if depth > 8 {
            return Vec::new();
        }
        if CppSyntaxKind::from(expression.kind()) == CppSyntaxKind::CallExpr
            && let Some(member) = the_member_a_call_names(expression)
            && let Some(callee) = expression.children().next()
            && let Some(receiver) = callee.children().next()
        {
            let mut found: Vec<String> = Vec::new();
            for concept in self.the_concepts_of_an_expression(view, &receiver, depth + 1) {
                for result in self.the_result_concepts_of(&concept, &view.path, &member) {
                    if !found.contains(&result) {
                        found.push(result);
                    }
                }
            }
            return found;
        }
        let at = usize::from(expression.text_range().start());
        let Known::Yes(binding) = sema::resolve::definition_at(&view.scopes, &view.root, at) else {
            return Vec::new();
        };
        the_concepts_constraining(&view.root, binding.name_range.start_offset)
    }

    /// **The concepts a requirement's result is constrained by** — `B` for `{ a.foo() } -> B`, when the call is a
    /// `foo`.
    ///
    /// A concept's requires-body can state what a *call* returns (`{ x.make() } -> Widget`), and that constraint is
    /// the only statement of the result's members anywhere in the program. The requirement is matched by the member
    /// the call names — the concept's parameter is its own (`{ t.foo() }`), so the expression's text cannot be
    /// compared with the reader's.
    fn the_result_concepts_of(&self, concept: &str, path: &Path, member: &str) -> Vec<String> {
        let Some(found) = self.store.index().definition(concept, path).value() else {
            return Vec::new();
        };
        let Some((file, fact)) = self.definition_parts(&found) else {
            return Vec::new();
        };
        let Some(view) = self.view(&file) else {
            return Vec::new();
        };
        // **The view's own concept index first** — one walk per view, however many concepts a chain names — and the
        // token ancestors as the fallback for a tree whose analysis was built before the concept was written.
        let concept_node = view.syntax().concept(&fact.qualified_name()).or_else(|| {
            let at = view.reading_offset_of(crate::file::coordinates::FileOffset::new(
                fact.name_range.start_offset,
            ))?;
            token_at(&view.root, at.get()).and_then(|token| {
                token
                    .parent_ancestors()
                    .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::ConceptDecl)
            })
        });
        let Some(concept_node) = concept_node else {
            return Vec::new();
        };
        let mut concepts: Vec<String> = Vec::new();
        for requirement in concept_node
            .descendants()
            .filter(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::Requirement)
        {
            // **The requirement's expression is a call, and the call names the member.** `{ a.foo() }` constrains
            // `foo`'s result; a requirement that is not a call (`a.count;`) constrains no result. The member is read
            // with the same typed reader a completion uses, not by searching the requirement's text.
            let Some(expression) = requirement.descendants().find_map(CppExpr::cast) else {
                continue;
            };
            if CppSyntaxKind::from(expression.syntax().kind()) != CppSyntaxKind::CallExpr
                || the_member_a_call_names(expression.syntax()).as_deref() != Some(member)
            {
                continue;
            }
            // **The trailing type is a node, and the first name it writes is the concept it applies.** A `-> n::A<T>`
            // requirement names `n::A`; the arguments are not part of the name a concept is looked up by.
            let Some(trailing) = requirement
                .descendants()
                .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::TrailingReturnType)
            else {
                continue;
            };
            let Some(name) = trailing.descendants().find_map(CppNameExpr::cast) else {
                continue;
            };
            let concept = name.get_qualified_name_without_arguments();
            if !concept.is_empty() && !concepts.contains(&concept) {
                concepts.push(concept);
            }
        }
        concepts
    }

    /// The member names a concept's `requires` expressions write on its parameter, as `(name, called)`.
    ///
    /// `called` is the difference between `{ a.foo() }` and `a.bar` — a method and a field, which a client draws
    /// differently and which a reader may write differently.
    ///
    /// **A concept whose body is another concept is followed**, because that is how a library states one constraint in
    /// several: `concept Combinable = HasFoo<T> && HasBar<T>;` requires both sets of names, and answering only the
    /// first would be a popup that lists half of what the type must provide. The walk is bounded (a chain longer than
    /// eight, or a cycle, stops) and visits each concept once.
    fn the_members_the_concept_names(
        &self,
        concept: &str,
        path: &Path,
    ) -> Option<Vec<(String, bool)>> {
        let mut names: Vec<(String, bool)> = Vec::new();
        let mut visited: Vec<String> = Vec::new();
        self.collect_the_members_of_a_concept(concept, path, 0, &mut visited, &mut names);
        Some(names)
    }

    fn collect_the_members_of_a_concept(
        &self,
        concept: &str,
        path: &Path,
        depth: usize,
        visited: &mut Vec<String>,
        names: &mut Vec<(String, bool)>,
    ) {
        if depth > 8 || visited.iter().any(|seen| seen == concept) {
            return;
        }
        visited.push(concept.to_string());
        let Some(found) = self.store.index().definition(concept, path).value() else {
            return;
        };
        let Some((file, fact)) = self.definition_parts(&found) else {
            return;
        };
        let Some(view) = self.view(&file) else {
            return;
        };
        let concept_node = view.syntax().concept(&fact.qualified_name()).or_else(|| {
            let at = view.reading_offset_of(crate::file::coordinates::FileOffset::new(
                fact.name_range.start_offset,
            ))?;
            token_at(&view.root, at.get()).and_then(|token| {
                token
                    .parent_ancestors()
                    .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::ConceptDecl)
            })
        });
        let Some(concept_node) = concept_node else {
            return;
        };

        for requires in concept_node
            .descendants()
            .filter(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::RequiresExpr)
        {
            let parameters = the_parameter_names_of(&requires);
            if parameters.is_empty() {
                continue;
            }
            for node in requires.descendants() {
                let kind = CppSyntaxKind::from(node.kind());
                if !matches!(kind, CppSyntaxKind::IndexExpr | CppSyntaxKind::ArrowExpr) {
                    continue;
                }
                let Some(access) = sema::resolve::member_access_of(&node) else {
                    continue;
                };
                if access.member.is_empty() {
                    continue;
                }
                let Some(object) = node.children().next() else {
                    continue;
                };
                let object = object.text().to_string();
                let object = object.trim();
                if !parameters.iter().any(|parameter| parameter == object) {
                    continue;
                }
                let called = node.parent().is_some_and(|parent| {
                    CppSyntaxKind::from(parent.kind()) == CppSyntaxKind::CallExpr
                });
                if !names.iter().any(|(name, _)| name == &access.member) {
                    names.push((access.member.clone(), called));
                }
            }
        }

        for other in the_concepts_a_body_names(&concept_node) {
            self.collect_the_members_of_a_concept(&other, &file, depth + 1, visited, names);
        }
    }
}

/// **The concepts that constrain the parameter whose name is at `name`** — `A` for `A auto a`.
///
/// Three spellings say it, and a parameter may be constrained by more than one of them:
///
/// * `A auto a` — the typed type-constraint the parser records in front of the placeholder;
/// * `template <A T> ... (T t)` — the parameter's written type names a template parameter, and the constraint is in
///   the head one level up, under a `TemplateDecl`;
/// * `template <class T> requires A<T> ...` — a requires-clause on the declaration, whose typed condition names the
///   concepts.
///
/// The parameter list is a typed `CppParamList`, and **nothing here splits text**: the old reader found the word
/// before `auto` by taking the bytes between commas, which read `n::A` as `A` and lost the qualifier.
fn the_concepts_constraining(root: &CppSyntaxNode, name: usize) -> Vec<String> {
    let mut concepts: Vec<String> = Vec::new();
    let Some(list) = token_at(root, name)
        .and_then(|token| token.parent_ancestors().find_map(CppParamList::cast))
    else {
        return concepts;
    };
    // **The parameter whose name starts at the offset** — a binding carries the name's own range, so this is an
    // equality, not a range comparison against every node.
    let parameter = list.get_params().find(|parameter| {
        parameter
            .get_name()
            .is_some_and(|token| usize::from(token.syntax().text_range().start()) == name)
    });
    if let Some(parameter) = parameter
        && let Some(specifiers) = parameter.get_decl_specifiers()
    {
        if let Some(constraint) = specifiers.get_type_constraint() {
            if let Some(written) = the_constraints_name(&constraint) {
                concepts.push(written);
            }
        } else if let Some(written_type) = specifiers.get_type_name()
            && let Some(constraint) =
                the_head_constraint_of(&list, &written_type.get_qualified_name())
        {
            concepts.push(constraint);
        }
    }
    // **A requires-clause is a condition, and the parser has it as a typed expression.** Read from the clause's own
    // node — not from the text — so `requires A<T> && B<T>` names the two concepts without a `&&` split.
    let declaration = list
        .syntax()
        .ancestors()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::Declaration);
    if let Some(clause) = declaration
        .and_then(|declaration| declaration.descendants().find_map(CppRequiresClause::cast))
        && let Some(condition) = clause.get_condition()
    {
        the_concepts_an_expression_names(&condition, &mut concepts);
    }
    concepts
}

/// **The concept name a type-constraint writes** — `n::A` for `n::A auto a`, `C<T>`'s `C` for a constraint with
/// arguments.
fn the_constraints_name(constraint: &CppSyntaxNode) -> Option<String> {
    let name = constraint
        .children()
        .find_map(CppNameExpr::cast)
        .or_else(|| constraint.descendants().find_map(CppNameExpr::cast))?;
    let written = name.get_qualified_name_without_arguments();
    (!written.is_empty()).then_some(written)
}

/// **The concept names a constraint expression applies** — `A<T> && B<T>` names two, `sizeof(T) > 0` names none.
///
/// The expression is the typed one the parser built; `&&`/`||` are binary operators with an operator token, and a
/// term names the first name it writes. This replaces the text splitter that cut the spelling at `&&`.
fn the_concepts_an_expression_names(expression: &CppExpr, names: &mut Vec<String>) {
    match expression {
        CppExpr::BinaryExpr(binary)
            if matches!(binary.get_operator_text().as_deref(), Some("&&" | "||")) =>
        {
            if let Some(lhs) = binary.get_lhs() {
                the_concepts_an_expression_names(&lhs, names);
            }
            if let Some(rhs) = binary.get_rhs() {
                the_concepts_an_expression_names(&rhs, names);
            }
        }
        CppExpr::ParenExpr(paren) => {
            if let Some(inner) = paren.get_expr() {
                the_concepts_an_expression_names(&inner, names);
            }
        }
        // A requires-expression asks whether statements compile; it names no concept through `&&`.
        CppExpr::RequiresExpr(_) => {}
        _ => {
            let Some(name) = expression
                .syntax()
                .descendants()
                .find_map(CppNameExpr::cast)
            else {
                return;
            };
            let written = name.get_qualified_name_without_arguments();
            if !written.is_empty()
                && !matches!(written.as_str(), "true" | "false" | "requires")
                && !names.contains(&written)
            {
                names.push(written);
            }
        }
    }
}

/// **The constraint written in a template head** — `A` for `template <A T>` when the type being looked for is `T`.
fn the_head_constraint_of(list: &CppParamList, written_type: &str) -> Option<String> {
    // **The head is a *child* of the declaration the function sits in**, not an ancestor of the parameter list: the
    // grammar keeps `template <...>` and what it introduces in one `Declaration`, with the head under a
    // `TemplateDecl`, so that a caller can tell a template from its declaration.
    let declaration = list
        .syntax()
        .ancestors()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::Declaration)?;
    let head = declaration
        .children()
        .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::TemplateDecl)
        .and_then(|introduced| introduced.children().find_map(CppTemplateParamList::cast))
        .or_else(|| declaration.children().find_map(CppTemplateParamList::cast))?;
    for parameter in head.get_params() {
        let Some(specifiers) = parameter.get_decl_specifiers() else {
            continue;
        };
        // The names the parameter's specifier sequence writes: `integral T` is two, `A T` one and a declarator,
        // `class T` one. The constraint is a name other than the parameter's own.
        let names: Vec<String> = specifiers
            .syntax()
            .children()
            .filter(|child| {
                matches!(
                    CppSyntaxKind::from(child.kind()),
                    CppSyntaxKind::NamedType | CppSyntaxKind::TemplateType
                )
            })
            .filter_map(|child| child.children().find_map(CppNameExpr::cast))
            .map(|name| name.get_qualified_name_without_arguments())
            .collect();
        let declared = parameter
            .get_name()
            .map(|token| token.get_name_text().to_string());
        if declared.as_deref() != Some(written_type)
            && !names.iter().any(|name| name == written_type)
        {
            continue;
        }
        for name in names {
            if name != written_type
                && !matches!(name.as_str(), "class" | "typename" | "template" | "concept")
            {
                return Some(name);
            }
        }
    }
    None
}

/// **The member a call names** — `foo` for `a.foo()`.
fn the_member_a_call_names(call: &CppSyntaxNode) -> Option<String> {
    let callee = call.children().next()?;
    let access = sema::resolve::member_access_of(&callee)?;
    (!access.member.is_empty()).then_some(access.member.clone())
}

/// **The concepts a concept's body applies** — `Combinable`'s `HasFoo<T> && HasBar<T>` names two.
///
/// The body is the concept declaration's own typed expression: `&&`/`||` are its binary operators, and a
/// requires-expression names no further concept through them (its requirements are collected by the walk that needs
/// them). The old reader searched the declaration's text for `=` and split at `&&`.
fn the_concepts_a_body_names(node: &CppSyntaxNode) -> Vec<String> {
    let mut expressions = node.children().filter_map(CppExpr::cast);
    // The declaration's first expression is its name — `ConceptDecl > [NameExpr "Both", BinaryExpr …]`.
    let _name = expressions.next();
    let Some(body) = expressions.next() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    the_concepts_an_expression_names(&body, &mut names);
    names
}

/// The names a requires-expression binds — `(T a)` is `a`, `(T a, U b)` is `a` and `b`.
///
/// The list is the expression's own `CppParamList`, a typed child rather than text between the parentheses.
fn the_parameter_names_of(requires: &CppSyntaxNode) -> Vec<String> {
    let list = requires
        .children()
        .find_map(CppParamList::cast)
        .or_else(|| requires.descendants().find_map(CppParamList::cast));
    list.map(|list| {
        list.get_params()
            .filter_map(|parameter| parameter.get_name_text())
            .collect()
    })
    .unwrap_or_default()
}

//! A local table of **what kind of name** a translation unit declares.
//!
//! # Why the parser needs one
//!
//! C++ decides whether a `<` opens template arguments by looking up the name before it. `x < (1 << 2) >> 1`
//! is a comparison and two shifts when `x` is a variable; `f<int>(1)` is a template-id when `f` is a function
//! template. The tokens are identical, and the expression grammar's structural lookahead cannot separate them:
//! it sees a matching `>` in the `>>` and reads `x < (1 << 2) >` as a template-id, leaving the second `>` as a
//! comparison. That tree is well formed and loses no tokens, so the mistake is silent.
//!
//! The parser has tables for some names already — [`super::TypeNames`] records types — but the expression
//! grammar needs the complementary fact: is a name a **template** or a **value**? This module holds that table,
//! populated from the declarations the parser itself reads. A caller's external symbol table can answer more,
//! but the production parse path supplies none, so the answer has to come from the file.
//!
//! # What is recorded
//!
//! * a **value**: a variable or parameter, and a non-template function — declared by a declarator;
//! * a **template**: the name a `template <…>` head introduces, and the name an explicit instantiation or
//!   specialization names with a template-id.
//!
//! A name is looked up in the innermost scope that binds it, and that scope's answer shadows every outer one.
//! Within one scope a name can be **both**: `void f(int); template <class T> void f(T);` is an overload set,
//! and the template reading must stay available even though a non-template declaration of `f` was seen.
//! Hence a bitset rather than an enum: "value only" is the one answer that rejects a template-id; any entry
//! that knows a template, or no entry at all, keeps the existing reading.
//!
//! # What is not recorded
//!
//! Type names, namespaces, enumerators and template parameters are left unknown. An unknown name is the
//! conservative answer — the expression grammar keeps its structural lookahead — and recording too little can
//! only cost a missed fix, never a valid template-id being refused. Recording a **type** as a value would do
//! exactly that: `A<int>` inside a function is a template-id or a cast, not a comparison.

use std::collections::HashMap;
use std::rc::Rc;

/// What a declared name is, as far as the expression grammar's `<` question needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NameKind {
    /// A variable, parameter or non-template function.
    Value,
    /// A template declaration's name, or a name used as a template-id by a specialization or instantiation.
    Template,
}

/// The kinds one binding in one scope carries.
///
/// Two bits rather than an enum because overloads put a function and a function template of the same name in
/// one scope; see the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct NameKinds(u8);

impl NameKinds {
    const VALUE: u8 = 1;
    const TEMPLATE: u8 = 2;

    fn with(self, kind: NameKind) -> Self {
        NameKinds(
            self.0
                | match kind {
                    NameKind::Value => Self::VALUE,
                    NameKind::Template => Self::TEMPLATE,
                },
        )
    }

    /// Is this name known **only** as a value — the one answer that says a `<` after it compares?
    pub(crate) fn is_only_a_value(self) -> bool {
        self.0 & Self::VALUE != 0 && self.0 & Self::TEMPLATE == 0
    }
}

#[derive(Debug, Clone)]
struct Scope {
    /// A unique identity, so a rollback can tell a scope it has since left from a new one at the same depth.
    id: u64,
    names: HashMap<Rc<str>, NameKinds>,
}

/// One change to one scope, replayed backwards by [`DeclaredNames::rollback_to`].
#[derive(Debug, Clone)]
struct Change {
    scope_id: u64,
    name: Rc<str>,
    previous: NameKinds,
}

/// The names a translation unit's declarations introduce as values or templates.
#[derive(Debug)]
pub(crate) struct DeclaredNames {
    /// One map per open brace, innermost last; the **first** entry is the file's own scope.
    scopes: Vec<Scope>,
    /// Every change made since the parse began, so a speculative reading can be rewound.
    changes: Vec<Change>,
    next_scope_id: u64,
    /// How many names are recorded, across every scope — what the cap below bounds.
    names: usize,
}

impl DeclaredNames {
    pub(crate) fn new() -> Self {
        DeclaredNames {
            scopes: vec![Scope {
                id: 0,
                names: HashMap::new(),
            }],
            changes: Vec::new(),
            next_scope_id: 1,
            names: 0,
        }
    }

    /// Record that `name` was declared with `kind` in the scope the cursor is in.
    pub(crate) fn declare(&mut self, name: &str, kind: NameKind) {
        // The same guard `TypeNames` uses against a pathological file turning the table into a memory problem.
        const MAX_NAMES: usize = 4096;
        let at_cap = self.names >= MAX_NAMES;

        let Some((scope_id, previous)) = self
            .scopes
            .last()
            .map(|scope| (scope.id, scope.names.get(name).copied().unwrap_or_default()))
        else {
            return;
        };

        let next = previous.with(kind);
        if next == previous || (previous == NameKinds::default() && at_cap) {
            return;
        }

        let (key, inserted_new) = {
            let scope = self
                .scopes
                .last_mut()
                .expect("`DeclaredNames::new` starts with the file scope");
            let key = match scope.names.get_key_value(name) {
                Some((key, _)) => Rc::clone(key),
                None => Rc::from(name),
            };
            scope.names.insert(Rc::clone(&key), next);
            (key, previous == NameKinds::default())
        };

        if inserted_new {
            self.names += 1;
        }
        self.changes.push(Change {
            scope_id,
            name: key,
            previous,
        });
    }

    /// What the innermost binding of `name` says, or `None` when no scope binds it.
    pub(crate) fn kinds_of(&self, name: &str) -> Option<NameKinds> {
        self.scopes
            .iter()
            .rev()
            .find_map(|scope| scope.names.get(name).copied())
    }

    /// Enter a braced body.
    pub(crate) fn enter_scope(&mut self) {
        let id = self.next_scope_id;
        self.next_scope_id += 1;
        self.scopes.push(Scope {
            id,
            names: HashMap::new(),
        });
    }

    /// Leave a braced body, dropping everything declared in it.
    ///
    /// The file's own scope is never popped, for the same reason `TypeNames` does not: recovery can reach this
    /// without a matching `enter` in a file that is missing a brace.
    pub(crate) fn leave_scope(&mut self) {
        if self.scopes.len() > 1 {
            self.names -= self.scopes.pop().map_or(0, |scope| scope.names.len());
        }
    }

    /// How many changes have been recorded, for a checkpoint.
    pub(crate) fn change_count(&self) -> usize {
        self.changes.len()
    }

    /// Undo every change made after `count` was taken.
    ///
    /// A change belongs to a scope by **identity**, not by depth: a scope that has since been left is already
    /// gone, and a new scope opened at the same depth must not inherit the undo.
    pub(crate) fn rollback_to(&mut self, count: usize) {
        while self.changes.len() > count {
            let Some(change) = self.changes.pop() else {
                break;
            };
            let Some(position) = self
                .scopes
                .iter()
                .position(|scope| scope.id == change.scope_id)
            else {
                continue;
            };

            let removed_a_name = if change.previous == NameKinds::default() {
                self.scopes[position]
                    .names
                    .remove(change.name.as_ref())
                    .is_some()
            } else {
                self.scopes[position]
                    .names
                    .insert(change.name, change.previous);
                false
            };
            if removed_a_name {
                self.names -= 1;
            }
        }
    }
}

impl Default for DeclaredNames {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{DeclaredNames, NameKind, NameKinds};

    #[test]
    fn a_value_and_a_template_in_one_scope_are_both_known() {
        let mut names = DeclaredNames::new();
        names.declare("f", NameKind::Value);
        assert!(names.kinds_of("f").is_some_and(NameKinds::is_only_a_value));
        names.declare("f", NameKind::Template);
        let both = names.kinds_of("f").expect("the name is bound");
        assert!(!both.is_only_a_value());
    }

    #[test]
    fn an_inner_scope_shadows_an_outer_one() {
        let mut names = DeclaredNames::new();
        names.declare("A", NameKind::Template);
        names.enter_scope();
        names.declare("A", NameKind::Value);
        assert!(names.kinds_of("A").is_some_and(NameKinds::is_only_a_value));
        names.leave_scope();
        assert!(
            names
                .kinds_of("A")
                .is_some_and(|kinds| !kinds.is_only_a_value())
        );
    }

    #[test]
    fn a_rollback_undoes_a_declaration_and_restores_the_previous_binding() {
        let mut names = DeclaredNames::new();
        names.declare("x", NameKind::Value);
        let before = names.change_count();
        names.declare("x", NameKind::Template);
        assert!(!names.kinds_of("x").unwrap().is_only_a_value());
        names.rollback_to(before);
        assert!(names.kinds_of("x").unwrap().is_only_a_value());
    }

    #[test]
    fn a_rollback_past_a_left_scope_does_not_touch_a_new_scope_at_that_depth() {
        let mut names = DeclaredNames::new();
        let before = names.change_count();
        names.enter_scope();
        names.declare("x", NameKind::Template);
        names.leave_scope();
        names.enter_scope();
        names.declare("x", NameKind::Value);
        names.rollback_to(before);
        // The rollback is to before *both* scopes: the new scope's declaration is undone too.
        assert!(names.kinds_of("x").is_none());
        names.leave_scope();
        assert!(names.kinds_of("x").is_none());
    }
}

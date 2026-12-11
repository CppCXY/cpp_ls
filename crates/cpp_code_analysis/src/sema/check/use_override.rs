//! `modernize-use-override`, from clang-tidy: **a function that overrides should say so.**
//!
//! ```cpp
//! struct Base { virtual void f(); };
//! struct Derived : Base { void f(); };       // this check says: void f() override;
//! ```
//!
//! `override` is not decoration: it turns a silent non-override into a compile error. Rename `Base::f`, or change its
//! parameter list, and `Derived::f` stops overriding — with no diagnostic under the old spelling, and a call that
//! silently runs the base's version under the new one.
//!
//! # How it is found, and what it deliberately does not do
//!
//! Over a class **with bases**, a member function whose declaration writes `virtual` and neither `override` nor `final`, and
//! **whose name a base actually declares** — the last clause is what keeps a freshly written virtual that overrides nothing
//! out of the report. `members_of` is the query that answers it, and it is why this rule needs the index rather than the
//! file's own text.

use super::qualified_class_and_bases;
use super::{Check, CheckContext, DiagnosticCode, Fix, FixData, FixEdit};
use crate::DeclKind;
use crate::DeclModifiers;
use crate::Known;
use cpp_parser::SourceRange;

pub struct UseOverride;

impl Check for UseOverride {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::UseOverride];

    fn check(context: &mut CheckContext<'_>) {
        // Cloned because a finding needs `&mut context` while the declarations borrow it.
        let declarations: Vec<(String, Vec<String>)> = context
            .summary
            .declarations
            .iter()
            .filter(|fact| fact.kind == DeclKind::Type && !fact.bases().is_empty())
            .map(qualified_class_and_bases)
            .collect();

        // **One `members_of` per base, not one per member.** The first version asked for a base's members inside the member
        // loop — `members × bases` lookups per class, and the same base re-asked for every class that derives from it. On a
        // project of 1191 files that is the difference between a cache and a query storm; the census's 586 s of checks is the
        // number this addresses.
        let mut base_members: std::collections::BTreeMap<String, Vec<String>> =
            std::collections::BTreeMap::new();
        // One lex for every member of the file, and none when no member is an override candidate.
        let protected = std::cell::OnceCell::new();

        for (class, bases) in declarations {
            // **What the declaration writes, read from the fact.** `override` and `final` are contextual identifiers, so
            // the answer used to come from slicing the declaration's text and searching it — first from the
            // *rendering* with the fact's file offsets, which read the wrong declaration and produced findings that
            // named one member and underlined another (four on `classes.cpp` of the C++ corpus), and then from the
            // file's text, which was right but did the same work at every check. The bits are recorded once, by the
            // summary, from the tokens — see [`crate::DeclModifiers`].
            let members: Vec<(String, DeclModifiers, SourceRange)> = context
                .summary
                .declarations
                .iter()
                .filter(|fact| {
                    fact.kind == DeclKind::Function && fact.scope.as_deref() == Some(class.as_str())
                })
                .map(|fact| (fact.name.to_string(), fact.modifiers, fact.name_range))
                .collect();

            for (name, modifiers, name_range) in members {
                // **The member does not have to write `virtual`** — an override need not repeat it, and requiring it was
                // the first version's bug. What matters is that it says neither `override` nor `final`: `contains`
                // asks for **every** bit it is given, so the two are asked separately —
                // `contains(OVERRIDE | FINAL)` would mean "says both".
                if modifiers.contains(DeclModifiers::OVERRIDE)
                    || modifiers.contains(DeclModifiers::FINAL)
                {
                    continue;
                }
                // **Does a base actually declare it?** Only then is this an override that forgot to say so. Answered from the
                // cache: a base's member names are the same for every class that derives from it.
                let mut overrides = false;
                for base in &bases {
                    if !base_members.contains_key(base) {
                        let names = match context.model.members_of(base) {
                            // **Only a *virtual* member can be overridden.** The first version compared names, so a
                            // plain member of a base with the same name as a derived one read as "an override that
                            // forgot to say so": measured on `corpus/clean/overload_set.cpp`, where `using Base::describe;`
                            // beside a derived `describe` produced exactly that. `override` in the base counts too — a
                            // member that overrides is virtual whether or not it repeats the keyword.
                            Known::Yes(list) => list
                                .members
                                .iter()
                                .filter(|member| {
                                    context.index().member_modifiers(member).is_some_and(
                                        |modifiers| {
                                            modifiers.contains(DeclModifiers::VIRTUAL)
                                                || modifiers.contains(DeclModifiers::OVERRIDE)
                                        },
                                    )
                                })
                                .map(|member| context.index().member_name(member).to_string())
                                .collect(),
                            _ => Vec::new(),
                        };
                        base_members.insert(base.clone(), names);
                    }
                    if base_members
                        .get(base)
                        .is_some_and(|names| names.iter().any(|declared| declared == &name))
                    {
                        overrides = true;
                        break;
                    }
                }
                if !overrides {
                    continue;
                }
                // **A range in the file's coordinates, published as one**: `add_in_the_file` is the crossing for a
                // range that came from the summary, and asking `add` to cross it again put the finding at an offset
                // that was the rendering's idea of the file's number.
                let message = t!(
                    "`%{name}` overrides a base's virtual and does not say so — write `override`, which turns a silent non-override into a compile error",
                    name = name
                );
                let protected = protected.get_or_init(|| context.comments_and_literals());
                let fix = where_override_goes(context, name_range, protected)
                    .map(|at| FixData::UseOverride { at });
                if let Some(fix) = fix {
                    context.add_in_the_file_with_fix(
                        DiagnosticCode::UseOverride,
                        name_range,
                        name.clone(),
                        message,
                        fix,
                    );
                } else {
                    context.add_in_the_file(
                        DiagnosticCode::UseOverride,
                        name_range,
                        name.clone(),
                        message,
                    );
                }
            }
        }
    }

    fn fix(written: &str, data: &FixData) -> Option<Fix> {
        let FixData::UseOverride { at } = data else {
            return None;
        };
        if *at > written.len() || !written.is_char_boundary(*at) {
            return None;
        }
        Some(Fix::quick(
            "Add `override`",
            vec![FixEdit::insert(*at, " override")],
        ))
    }
}

/// **Where `override` goes**: immediately before the `;`, `{` or `=` that ends the function declarator.
///
/// The search starts after the name and skips the parameter list's parentheses, so a `= 0` or `= default` inside a
/// default argument is not mistaken for the end. Qualifiers (`const`, `noexcept(…)`, `&`) have no terminator of their
/// own, so the first top-level one is the answer. A declaration this cannot find a separator for gets no action.
fn where_override_goes(
    context: &CheckContext<'_>,
    name_range: SourceRange,
    protected: &[SourceRange],
) -> Option<usize> {
    let text = context.written;
    let mut at = name_range.end_offset();
    if at > text.len() {
        return None;
    }
    let mut parentheses = 0usize;
    while at < text.len() {
        let character = text[at..].chars().next()?;
        if parentheses == 0
            && (matches!(character, ';' | '{' | '=')
                || text[at..].starts_with("->")
                || (text[at..].starts_with("requires")
                    && text[at + "requires".len()..]
                        .chars()
                        .next()
                        .is_none_or(|next| !next.is_alphanumeric() && next != '_')))
        {
            let mut insert = at;
            while insert > name_range.end_offset() {
                let previous = text[..insert].chars().next_back()?;
                if !previous.is_whitespace() {
                    break;
                }
                insert -= previous.len_utf8();
            }
            // A separator the scan found inside a comment is not the declarator's end. The next `;` may be after
            // the comment; refusing is safer than inserting `override` into prose.
            if context.in_a_comment_or_literal(insert, protected) {
                return None;
            }
            return Some(insert);
        }
        match character {
            '(' | '[' => parentheses += 1,
            ')' | ']' => parentheses = parentheses.saturating_sub(1),
            _ => {}
        }
        at += character.len_utf8();
    }
    None
}

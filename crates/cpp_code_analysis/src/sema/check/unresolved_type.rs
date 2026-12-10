//! **`unresolved-type`**: a type spelling that **nothing this file can see** declares.
//!
//! ```cpp
//! #include <concepts>          // no <vector>
//! template <typename T>
//! void test(std::vector<T> vec) {}   // `vector` is not a name this file has
//! ```
//!
//! # Why this is not `missing-include`, and not `unresolved-call-or-receiver`
//!
//! `missing-include` asks "something **in the project** declares it, in a header this file never included" and
//! deliberately excludes everything outside the project — a toolchain header is not something its message can
//! propose. `unresolved-call-or-receiver` asks about a **name used as a value**: a callee or a receiver. Neither
//! answers the question a reader has when a file writes `Widget w;` or `std::vector<T> v;` and the name is simply
//! not there: the program does not build, and every rule is quiet.
//!
//! # What it asks, and what it refuses to
//!
//! One lookup per type name — [`ProjectIndex::definitions`] from this file, the engine that already decides
//! visibility — and it reports **exactly one** answer: [`UnknownReason::NotDeclaredHere`]. Every other answer is
//! silence, and each one is a way the declaration could exist without this layer being able to see it:
//!
//! ```text
//!   Yes(…)                             declared and visible — nothing to say
//!   Unknown(ConditionalCompilation)    behind a conditional `#include` or `#if` nobody decided
//!   Unknown(…)                         any other "this layer cannot see": an unread file, a module, ambiguity
//! ```
//!
//! `NotDeclaredHere` is then questioned once more, against the **declarations the index holds** and the file's
//! `#include` closure: a name declared in a file this file reaches is there (its guard may be undecided), and a name
//! declared in a file **of this project** is `missing-include`'s finding rather than this rule's. Only a name nothing
//! visible declares, and whose declarations — if any — are outside the project and not reached, is reported. That is
//! the `std::vector` case: `<vector>` is a toolchain header this file never includes, and no message can propose it.
//!
//! The file is skipped whole when an `#include` in it did not resolve, or when it imports a module: an include nobody
//! found, and a module whose exports this analysis does not model, are both "names this layer cannot see", and
//! reporting them would be inventing a defect. The same direction every rule here takes — it can lose evidence,
//! never invent it.
//!
//! # The spellings it reads
//!
//! The types a declaration writes: its own type, its return type, and its parameter list — the list
//! [`super::missing_include`] uses, because those are the positions where a type is spelled. A name **bound in this
//! file** or a **template parameter of it** is skipped before the lookup: `template <class T, std::size_t N> struct
//! A { char c[N]; };` has no unresolved type in it. A spelling with `typename`, `decltype` or `operator` in it, and a
//! spelling whose names include one of those bindings, is skipped whole — a dependent name is a name whose meaning the
//! instantiation supplies.

use crate::DeclFact;
use crate::DeclKind;
use crate::Known;
use crate::UnknownReason;
use crate::index::types::PrimaryType;
use cpp_parser::a_keyword_name;

use cpp_parser::SourceRange;

use super::missing_include::{is_ours, type_names_in, types_this_declaration_uses};
use super::{Check, CheckContext, DeclarationSource, DiagnosticCode};
use crate::file;

/// **`unresolved-type`** — see the module documentation.
pub struct UnresolvedType;

impl Check for UnresolvedType {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::UnresolvedType];

    fn check(context: &mut CheckContext<'_>) {
        // **A header checked in a unit is not a standalone program.** Its prefix — the headers the including `.cpp`
        // read before it — can declare or `#define` any name this rule would call missing, and that prefix is not
        // part of the header's own closure. The rule's premise
        // ("nothing this file can see") is therefore not established for it; silence is the honest answer.
        if context.visible_from != context.path {
            return;
        }
        // **A file whose reading is not complete says nothing** — see the module documentation.
        if context
            .summary
            .includes
            .iter()
            .any(|include| include.resolved.is_none())
        {
            return;
        }
        // **A module unit is not this rule's business.** The names a module unit spells can come from an `import` —
        // a prebuilt module's interface is not in the index at all, so absence here is not evidence — and an
        // **implementation unit** is part of its interface's program: `report.cpp` (`module report;`, no includes of
        // its own) spells `std::string` that `report.cppm` (`export module report;`, `import std;`) supplies, and the
        // finding was a false positive. The rule reads absence out of the index, and the index cannot see through a
        // module edge; the honest answer is silence.
        if !context.summary.modules.imports.is_empty() || context.summary.modules.module.is_some() {
            return;
        }

        // **Every name this file's own text binds** — a parameter, a local, an enumerator. A template parameter is a
        // binding rather than a declaration fact ([`super::missing_include`] says so), and this is the set that keeps
        // `T` and `N` out of the lookups.
        let bound: std::collections::HashSet<&str> = context
            .view
            .scopes
            .scopes()
            .iter()
            .flat_map(|scope| scope.bindings.iter())
            .filter_map(|binding| binding.name.identifier_text())
            .collect();
        // **A template parameter of any declaration in the file** — a member of a class template spells `N` from the
        // class's head, which is not this member's own binding, and the scope tree may not carry it either.
        // **The cooked facts, owned for the duration of the loop** — see the same choice in `missing_include`:
        // `add` mutably borrows the context, and a macro-declared type exists only in this reading.
        let Some(declarations) = context.declarations(DeclarationSource::Required) else {
            return;
        };
        let template_parameters: std::collections::HashSet<&str> = declarations
            .iter()
            .flat_map(|fact| fact.parameters().iter().map(smol_str::SmolStr::as_str))
            .collect();
        // **A macro is not a type** — `#define MYTYPE int` then `MYTYPE x;`.
        let macros: std::collections::HashSet<&str> = context
            .summary
            .macros
            .iter()
            .map(|fact| fact.name.as_str())
            .collect();

        // **The files this file already reaches**, by `#include` — the cheap half of visibility, the same graph walk
        // `missing-include` uses (no guard evaluation).
        let reached = context.index().include_closure(context.path);

        let mut reported: std::collections::HashSet<String> = std::collections::HashSet::new();
        for fact in declarations {
            if fact.local || matches!(fact.kind, DeclKind::MacroLike | DeclKind::Other) {
                continue;
            }
            for spelling in types_this_declaration_uses(context.index(), context.path, fact) {
                // **The declarator is not a type.** A parameter list is a string of *declarations* — `(std::vector<T>
                // vec)` — and its last word at depth zero is the name being declared, which the rule must not ask about
                // (`vec` is not a type, and `definitions` cannot say so in a way that reads as an answer).
                let spelling = strip_the_declarator(&spelling);
                let names = type_names_in(&spelling);
                if names.is_empty()
                    || spelling.contains("typename")
                    || spelling.contains("decltype")
                    || spelling.contains("operator")
                    // **A pack expansion is a dependent spelling**: `std::index_sequence<I...>` names a pack the
                    // instantiation supplies, and whether its `index_sequence` is a name this file has is not a
                    // question about this file.
                    || spelling.contains("...")
                    // **A dependent spelling**: a name bound in this file used as a **qualifier** — `T::value_type`,
                    // `Container::iterator`. A template parameter used as an *argument* (`std::vector<T>`) is not
                    // dependent, and the `T` in it is skipped below rather than hiding the `vector`.
                    || names.iter().any(|name| {
                        is_a_qualifier(&spelling, name)
                            && (bound.contains(name.as_str())
                                || template_parameters.contains(name.as_str())
                                || macros.contains(name.as_str()))
                    })
                {
                    continue;
                }
                // **The first name nothing can see decides the finding**, and one per declaration is enough:
                // `std::map<int, Widget>` with both missing is one mistake, not two.
                for name in names {
                    if !reported.insert(name.clone())
                        || a_keyword_name(&name)
                        // **A compiler's builtin type is resolved, not unknown.** `__int128` and `_Float16` have
                        // no declaration to look up; `PrimaryType::from_spelling` is the type model's own table for
                        // them, and consulting it keeps the extension types out of this rule without a name list
                        // that can drift from the language.
                        || PrimaryType::from_spelling(&name).is_some()
                        || name.starts_with(|character: char| character.is_ascii_digit())
                        || bound.contains(name.as_str())
                        || template_parameters.contains(name.as_str())
                        || macros.contains(name.as_str())
                    {
                        continue;
                    }
                    if !a_name_nothing_can_see(context, &name, &reached) {
                        continue;
                    }
                    context.add_in_the_file(
                        DiagnosticCode::UnresolvedType,
                        the_names_range(context, fact, &name),
                        name.clone(),
                        t!(
                            "`%{spelling}` is a type this file does not have: nothing here, in its includes, or in the index declares `%{name}`",
                            spelling = spelling,
                            name = name
                        ),
                    );
                    break;
                }
            }
        }
    }
}

/// **Is `name` a type spelling nothing this file can see?** — the rule's whole answer, and the one place its
/// conservatism is stated.
///
/// The visibility engine answers first: anything but `NotDeclaredHere` is "this layer cannot say", and silence. The
/// answer `NotDeclaredHere` is then checked against the declarations the index holds, because the two facts are not
/// the same: a name declared in a file the file **reaches** is there (its include or its guard may be conditional),
/// and a name declared in a file **of this project** is `missing-include`'s finding, not this rule's. What remains is
/// the `std::vector` case — a declaration outside the project, in a header this file never includes.
fn a_name_nothing_can_see(
    context: &CheckContext<'_>,
    name: &str,
    reached: &std::collections::HashSet<String>,
) -> bool {
    let Known::Unknown(UnknownReason::NotDeclaredHere(_)) =
        context.index().definitions(name, context.path)
    else {
        return false;
    };
    // **A header is not a program.** It is checked as part of a unit, whose earlier headers may declare a type the
    // header's own closure cannot reach. A declaration the index holds **outside this project**
    // is evidence that such a prefix may be the answer; reporting the name as unresolved would be a claim the
    // standalone reading cannot support.
    let a_header_in_a_unit = context.visible_from != context.path;
    for (declaring, _) in context.index().every_fact_named(name) {
        // **The same identity the index uses** — `missing-include` compares the closure with
        // `file::paths::normalize_path`, and comparing the `PathBuf` as written is how a reached declaration reads as
        // an unreached one (measured: `std::index_sequence` from `<utility>`, which the file includes).
        if reached.contains(&file::paths::normalize_path(&declaring, cfg!(windows)))
            || is_ours(context, &declaring)
            || (a_header_in_a_unit && !is_ours(context, &declaring))
        {
            // It is in a header this file reaches, in a project header — `missing-include`'s question, whose message
            // can name the file to include — or outside the project and reachable through the surrounding unit.
            return false;
        }
    }
    true
}

/// **The type part of a declaration spelling**, with its declarator removed — `(std::vector<T> vec)` → `std::vector<T>`.
///
/// The parameter list is the one spelling that carries a name of its own, and the name is the last word at depth zero:
/// `const Widget& w` declares `w`, while `const Widget&` declares nothing. A spelling that *is* a name — `(Widget)` —
/// keeps it, because nothing says it is a declarator and dropping an unnamed parameter's type would lose the finding
/// this rule exists for.
fn strip_the_declarator(spelling: &str) -> String {
    let mut text = spelling.trim().to_string();

    // **An attribute and a requires-clause are not types.** `[[maybe_unused]] T` and `T requires std::copyable<T>`
    // carry text a spelling has no business reading as names: the second is a *constraint*, and reporting its
    // `requires` would be reporting the language's own keyword as a missing type.
    while let Some(start) = text.find("[[") {
        let Some(close) = text[start + 2..].find("]]").map(|at| start + 2 + at + 2) else {
            break;
        };
        text.replace_range(start..close, " ");
    }
    if let Some(at) = text.find(" requires ") {
        text.truncate(at);
    }
    // A parameter list's parentheses belong to the list, not to the type: the first element keeps the `(` and the
    // last the `)`, because the list was split on commas.
    let mut text = text.trim().to_string();
    while let Some(rest) = text.strip_prefix('(') {
        text = rest.trim_start().to_string();
    }
    while let Some(rest) = text.strip_suffix(')') {
        text = rest.trim_end().to_string();
    }
    // A **default argument** is not part of the type: `int value = 4` declares an `int`.
    if let Some(at) = text.find('=') {
        text.truncate(at);
    }
    // **The declarator**: a trailing word at depth zero. `Widget` alone stays — an unnamed parameter's type is still
    // a type — and `Widget w` loses `w`.
    let bytes = text.as_bytes();
    let mut end = text.len();
    while end > 0 && (bytes[end - 1].is_ascii_alphanumeric() || bytes[end - 1] == b'_') {
        end -= 1;
    }
    let last_word = text[end..].to_string();
    let before = text[..end].trim_end().to_string();
    if !last_word.is_empty()
        && !before.is_empty()
        && !before.ends_with("::")
        && !before.ends_with('<')
        && !matches!(last_word.as_str(), "const" | "volatile")
        && !a_keyword_name(&last_word)
    {
        return before;
    }
    text
}

/// **Is this name a qualifier in the spelling?** — `T::` in `T::value_type`, and not `T` in `std::vector<T>`.
///
/// A dependent name is one whose meaning the instantiation supplies, and that is exactly the shape "a bound name
/// followed by `::`": the members of a template parameter are unknowable here, while a template parameter used as a
/// *template argument* is a value the argument list names, not the type being declared.
fn is_a_qualifier(spelling: &str, name: &str) -> bool {
    spelling
        .match_indices(name)
        .any(|(at, _)| spelling[at + name.len()..].trim_start().starts_with("::"))
}

/// **The range of the name inside its type spelling**, not the whole declaration's.
///
/// The finding is about one word — `vector` in `std::vector<T>` — and underlining the declaration was reported from an
/// editor as a range that says nothing about which part is wrong (the whole line lit up, the name lost in it).
///
/// Two places the name can be, because a fact records two shapes of declarator:
///
/// ```text
///   void test(std::vector<T> vec)   the parameter list is inside the declarator -> search within it, first match
///   std::vector<T> vec;             the type stands before the declarator      -> search back from it, last match
/// ```
///
/// The backward search stops at a statement boundary (`;`, `{`, `}`), so a type written on the line above is not
/// attributed to this declaration. Falling back to `fact.range` is the old answer and the safe one: a range that is too
/// wide is still a place the reader can look.
fn the_names_range(context: &CheckContext<'_>, fact: &DeclFact, name: &str) -> SourceRange {
    let written = context.written;
    let start = fact.range.start_offset.min(written.len());
    let end = (fact.range.start_offset + fact.range.length).min(written.len());
    if start < end
        && let Some(at) = written[start..end].find(name)
    {
        return SourceRange::new(start + at, name.len());
    }
    let before = &written[..start];
    let boundary = before.rfind([';', '{', '}']).map(|at| at + 1).unwrap_or(0);
    match before[boundary..].rfind(name) {
        Some(at) => SourceRange::new(boundary + at, name.len()),
        None => fact.range,
    }
}

//! **`assign-type-check`**: a value that does not convert to the type it is assigned to.
//!
//! ```cpp
//! int  count = "three";      // a string where an int is declared
//! bool ready = 3.5;          // no conversion from a floating-point value to `bool` in this language
//!
//! int other;
//! other = "four";            // the same question at an assignment, which is the second place a value enters an
//!                            // object whose type is written down
//! ```
//!
//! # The two places, which are one question
//!
//! ```text
//!   a declaration    `T x = expr;` and `T x{expr};`   the type is the declaration's, and its initialiser is here
//!   an assignment    `x = expr;`                      the type is the object's, and the type of the left-hand side
//!                                                     is what the model answers for `x`
//! ```
//!
//! Both end in the same comparison against [`Type::convertible_to`], so this is one rule rather than two.
//!
//! # What is not reported
//!
//! ```text
//!   not reported  `auto x = expr;`       a deduction question, not a conversion one
//!   not reported  `T x;`                 nothing is being converted
//!   not reported  a parameter            the argument's conversion is `param-type-check`'s question
//!   not reported  `a[i] = …`, `w.f = …`  the left-hand side is an expression rather than a name, and its type is a
//!                                        question about that expression — the model answers it, but as a type
//!                                        rather than as a declaration this check can name in a message
//!   not reported  `Unknown`              a class with a conversion constructor, a template, a type from a header
//!                                        nobody read: a conversion this layer cannot see is not a conversion the
//!                                        program does not have
//! ```
//!
//! # The pairing, and the cost that was measured for the wrong one
//!
//! Each initialiser is paired with the declarator written **beside it**, in one walk over the tree: the walk
//! collects the initialisers, and the name written immediately before one is the name being initialised. The check
//! this replaces did it the other way round — for every declaration, search the tree for its initialiser — and its
//! documentation records what that cost: **6 430 ms over twenty MSVC headers, where the other checks together cost
//! 396 ms**, 94% of the layer, paid per keystroke. One walk is what makes this version linear in the file.

use super::a_class_can_be_built_from;
use super::a_literal_zero;
use super::callee_name_of;
use crate::DeclKind;
use crate::Known;
use crate::sema;
use cpp_parser::CppBinaryExpr;
use cpp_parser::CppCallExpr;
use cpp_parser::CppDeclaration;
use cpp_parser::CppDeclarator;
use cpp_parser::CppDesignatedInitExpr;
use cpp_parser::CppExpr;
use cpp_parser::CppInitListExpr;
use cpp_parser::CppInitializer;
use cpp_parser::CppNameExpr;
use cpp_parser::CppParamList;
use cpp_parser::CppStructuredBinding;
use cpp_parser::CppSyntaxNode;
use cpp_parser::source_range;
use cpp_parser::typed_ancestors;
use cpp_parser::typed_descendants;
use std::collections::HashMap;

use cpp_parser::CppAstNode;

use super::{Check, CheckContext, DeclarationSource, DiagnosticCode};

/// **`assign-type-check`** — see the module documentation.
pub struct AssignTypeCheck;

impl Check for AssignTypeCheck {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::AssignTypeCheck];

    fn check(context: &mut CheckContext<'_>) {
        // **The written type of every variable this file declares**, by name. Built first so that the walk below is
        // one pass over the tree and one lookup per place a value is assigned — see the module documentation for
        // what the opposite order cost.
        // **`None` means "this file declares the name more than one way", and such a name is not judged.**
        //
        // The map was `&str -> &str` and keyed by the **bare name**, over every variable the file declares — so a
        // `std::size_t line` in one function decided the type of an `auto line` in another. Reported from an editor as
        // *"an extremely wrong diagnostic"*, over
        //
        // ```cpp
        // auto line = GetLine(offset);                 // deduced, not judged
        // auto lineStartOffset = _lineOffsetVec[line];
        // ```
        //
        // in `LuaSource.cpp`, where `line` is also declared `std::size_t` in other functions: the message said "`line`
        // is initialised with a value that does not convert to `std::size_t`" about the **deduced** one. Measured on
        // that file's own facts: seven `line`s with `type_of: Some("auto")` and two with `Some("std::size_t")`.
        //
        // A name the file writes two ways has no single answer to give, and this check's whole premise is that the
        // type is written down beside the value. `auto` in any of them is the same answer — the file already said it
        // does not want that declaration judged.
        let declarations = context
            .declarations(DeclarationSource::Cooked)
            .unwrap_or_default();
        let mut declared: HashMap<&str, Option<Target>> = HashMap::new();
        for fact in declarations {
            if fact.kind != DeclKind::Variable {
                continue;
            }
            // **The type the fact carries**, structurally — the one place this check crosses from a fact into the
            // conversion question. A stored or synthesized type resolves through [`crate::ProjectIndex::computed_type_of`];
            // a deduced `auto` is the type's own placeholder rather than a word compared against a string.
            let Some(type_of) = context.index().computed_type_of(fact) else {
                continue;
            };
            let written = (!type_of.is_a_placeholder()).then(|| {
                context
                    .index()
                    .type_spelling_of(fact)
                    .unwrap_or_else(|| smol_str::SmolStr::new(type_of.to_string()))
            });
            let target = written.and_then(|written| Target::of(&type_of, &written));
            match declared.entry(fact.name.as_str()) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    entry.insert(target);
                }
                std::collections::hash_map::Entry::Occupied(mut entry) => {
                    if *entry.get() != target {
                        entry.insert(None);
                    }
                }
            }
        }
        declared.retain(|_, written| written.is_some());
        if declared.is_empty() {
            // Nothing to judge: no variable in this file has a written type. The ordinary answer for a file that
            // only declares functions, and the reason this check costs nothing on one.
            return;
        }

        // **The declarations**: `T x = expr;`. The value is the initialiser's own expression, and the name is the
        // declarator written beside it.
        // **This file's own initialisers** - see CheckContext::own_syntax_nodes.
        for initializer in context
            .own::<CppInitializer>()
            .map(|initializer| initializer.syntax().clone())
            .collect::<Vec<_>>()
        {
            // The punctuation is not the expression: `= expr`, `{expr}` and `(expr)` each leave one child that is
            // the value — and which kind of expression it is, is the parser's answer rather than a comparison of the
            // child's text against a list of punctuation marks. See [`cpp_parser::CppExpr`], which is that answer.
            let Some(expression) = initializer
                .children()
                .find(|child| CppExpr::cast(child.clone()).is_some())
            else {
                continue;
            };

            // **The name written beside it, from the tree**: the initialiser's parent is the declarator it belongs
            // to, and the name is the last identifier inside that. This was a text scan — "the last identifier
            // before the `=`" — which is a decision made by looking at characters, and the check layer's own rule is
            // that a decision comes from nodes and tokens while text is for messages. It is also what produced the
            // false positive in `assignment_in_condition`: reading a language by its punctuation is how a `<` in a
            // condition became a bracket.
            let Some(declarator) = initializer
                .parent()
                .and_then(|holder| {
                    holder
                        .children()
                        .find(|child| CppDeclarator::can_cast(child.kind().into()))
                })
                .or_else(|| initializer.parent())
            else {
                continue;
            };
            // **A structured binding is not one variable.** `auto [key, value] = pair;` declares two names, and the
            // expression on the right is the *source*, not a value being converted to either of them — reading the
            // declarator's last identifier found `pair`, the variable on the right, and compared its type against
            // itself. Measured on `containers.cpp` of the C++ corpus, once the declarations' own types were recorded
            // correctly: `std::pair pair{4, 5};` and `std::array array{6, 7, 8};` each produced one finding about their
            // own initialisation.
            if typed_descendants::<CppStructuredBinding>(&declarator)
                .next()
                .is_some()
            {
                continue;
            }
            // **The declarator's own name.** The node above is a `Declarator` when the parent held one and an
            // `InitDeclarator` when it did not, so both are asked — and `get_name` walks the nested declarators itself, which
            // is what makes `int (*fp)(int)` answer `fp`.
            let Some(name) = CppDeclarator::cast(declarator.clone())
                .or_else(|| declarator.children().find_map(CppDeclarator::cast))
                .and_then(|declarator| declarator.get_name())
                .map(|name| name.get_name_text().to_string())
            else {
                continue;
            };
            let Some(Some(target)) = declared.get(name.as_str()).cloned() else {
                continue;
            };

            // **A name the implementation reserves is not the reader's declaration** — asked of the reading rather
            // than of the spelling. The compiler supplies `__atomic_*`, `__builtin_*`, `__sync_*`, `_Interlocked*`
            // and `_mm*`, and a *macro body* in a system header expands into declarations of the shape
            // `void __atomic_exchange_val = …`. The tell is not the name: it is that **the file did not write it** —
            // the rendering's span has no `written` place, because the spelling came from another file's macro body.
            // Measured on libuv 1.53.1's Windows build: `src/uv-common.c:576` reported `` `__atomic_exchange_val` is
            // initialised with a value that does not convert to `void` `` from the expansion of
            // `atomic_exchange_explicit(…)` (`docs/c-support.md` §7), code the reader never wrote.

            // **A parameter's default value is not this check's question.** Measured on EmmyLuaCodeStyle:
            // `Range(Position _start = Position(0, 0), Position _end = Position(0, 0));` produced two findings — the
            // initialiser is a default argument, and what a default may be is the parameter's declaration rather than a
            // variable's own type.
            if typed_ancestors::<CppParamList>(&declarator)
                .next()
                .is_some()
            {
                continue;
            }

            // **A construction is not a conversion to check.** Measured on EmmyLuaCodeStyle:
            // `LineSpace line_space_after_if_statement = LineSpace(LineSpaceType::Keep);` produced ten findings. The
            // initialiser is a call to the type's **own name**, and what the type engine answers for that call is not
            // the type it constructs — so there is nothing here for this rule to compare.
            if constructs_the_written_type(&expression, &target) {
                continue;
            }

            // **A braced initialiser is not a value with a type.** struct point origin = {0, 0}; — and every
            // aggregate in every C project — writes a list, and the standard judges that list **element by element
            // against the target's own type**; there is nothing here to compare a type *to*. InitListExpr is the
            // parser's node for it, so the question is asked of the tree rather than of the text (a { in a comment
            // or a string is not this).
            //
            // Measured on a nine-file C corpus, one per feature area: ssign-type-check was 13 of 20 findings in
            // the aggregate file, every one of them a line gcc compiles without a warning.
            if CppInitListExpr::can_cast(expression.kind().into()) {
                continue;
            }

            report_if_it_does_not_convert(context, &expression, &target, &name, "initialised");
        }

        // **And the assignments**: `x = expr;`. Which object it is comes from the left-hand side being **a name and
        // nothing else** — `a[i] = …` and `w.field = …` are questions about those expressions rather than about a
        // declaration this check can name.
        //
        // **Typed, over this file's own text**, and read through the typed layer's own accessors: `get_lhs`, `get_rhs`
        // and `get_operator_text` are what `CppBinaryExpr` is for.
        //
        // The version before this one took the operands from `children()` and came out with **none**: measured, for
        // `count = "four"` the probe printed `equals=true sides=[]`, because a simple operand is a *token* in this
        // tree rather than a node. A hand-rolled shape reader was wrong again; the accessor was right all along.
        for assignment in context.own::<CppBinaryExpr>().collect::<Vec<_>>() {
            if assignment.get_operator_text().as_deref() != Some("=") {
                continue;
            }
            let Some(right) = assignment.get_rhs() else {
                continue;
            };

            // **The left side is a bare name, asked of the AST and not of the text.**
            //
            // This was `last_identifier_of(left_text)` plus `left_text != name` — a hand-written scanner for
            // identifiers, in a crate that has a lexer, and a comparison of characters to decide a question about
            // **shape**: *is the left operand a plain name rather than `a[i]` or `s.f`?* Text cannot answer that
            // reliably. `arr[i]` trims to `arr[i]`, which is not an identifier, so it happened to be excluded — but
            // `a.b` and `(a)` and `a ` are all questions the characters answer differently from the grammar, and the
            // scan itself is the thing `MacroFact::body_range`'s note names: *"a search is a second implementation of
            // the same rule, free to disagree with the one that assigned the name"*.
            //
            // The typed layer answers it directly: a plain name is a [`CppExpr::NameExpr`]. The name is then the
            // token the parser put there, not a substring this layer carved out.
            let Some(CppExpr::NameExpr(named)) = assignment.get_lhs() else {
                continue;
            };
            let Some(name) = named
                .get_last_name_token()
                .map(|token| token.get_name_text().to_string())
            else {
                continue;
            };
            let Some(Some(target)) = declared.get(name.as_str()).cloned() else {
                continue;
            };

            report_if_it_does_not_convert(context, right.syntax(), &target, &name, "assigned");
        }

        // **A designated initialiser names the member it initialises**, so the question is *that member's* type:
        // `struct point p = {.y = "text"}` is `int = "text"` even though the declaration's type is `struct point`.
        // The loop above skips `InitListExpr` on purpose — an aggregate is judged element by element against the
        // target's own type, and the parser does not build per-field values — and a *designated* element is the one
        // shape where the field is written down.
        //
        // Measured on a C corpus: `{.y = "text"}` was silent, and gcc refuses it.
        for designated in context.own::<CppDesignatedInitExpr>().collect::<Vec<_>>() {
            let Some(member) = designated.get_designator() else {
                continue;
            };
            let Some(value) = designated.get_value() else {
                continue;
            };
            let Some(aggregate) = the_aggregate_of(&designated) else {
                continue;
            };
            let Known::Yes(members) = context.model.members_of(&aggregate) else {
                continue;
            };
            let name = member.get_name_text().to_string();
            // **The member's type, computed** — the row's substitution applied structurally to the declaration's own
            // type. The spelling is the popup's display edge; the comparison reads the value.
            let Some(found) = members
                .members
                .iter()
                .find(|found| context.index().member_name(found) == name)
            else {
                continue;
            };
            let Some(type_of) = context.index().member_computed_type(found) else {
                continue;
            };
            let written = context
                .index()
                .member_type_spelling(found)
                .map_or_else(|| smol_str::SmolStr::new(type_of.to_string()), Into::into);
            let Some(target) = Target::of(&type_of, &written) else {
                continue;
            };
            report_if_it_does_not_convert(context, value.syntax(), &target, &name, "initialised");
        }

        // **The object an assignment writes to has to be writable at all.** The loop above judges the *value*
        // against the declared type, and it only asks when the left side is a bare name — but `*value = 1` and
        // `buffer = "text"` are assignments too, and both are errors of the *target* rather than of the value:
        //
        // ```c
        // const int *value = &number;
        // *value = 1;          // the pointee is const
        // char buffer[8];
        // buffer = "text";     // an array is not an object that can be assigned
        // ```
        //
        // Measured on a C project of twenty-five files with one defect each: both were silent, and both are errors
        // in every compiler. The type is the model's — the same `type_of` the value check uses, asked of the left
        // side whatever shape it has, which is what makes `*p` answerable at all.
        for assignment in context.own::<CppBinaryExpr>().collect::<Vec<_>>() {
            if assignment.get_operator_text().as_deref() != Some("=") {
                continue;
            }
            let Some(left) = assignment.get_lhs() else {
                continue;
            };
            let Known::Yes((type_of, _)) = context.type_of(left.syntax()) else {
                continue;
            };
            let Some(why) = not_assignable(&type_of) else {
                continue;
            };
            let name = context.node_text(left.syntax()).to_string();
            let message = match why {
                NotAssignable::Const => t!(
                    "`%{name}` is `const`, so it cannot be assigned to",
                    name = name
                ),
                NotAssignable::AnArray => t!(
                    "`%{name}` is an array, and an array is not assignable — copy its elements instead",
                    name = name
                ),
            };
            context.add(
                DiagnosticCode::AssignTypeCheck,
                source_range(left.syntax().text_range()),
                name,
                message,
            );
        }
    }
}

/// **Why an assignment cannot write to this type**, or `None` when it can.
///
/// Only the two shapes the model answers certainly: a top-level `const`, and an array. A pointer *to* a `const`
/// is a writable pointer (`const char *p; p = q;` is legal), which is why the qualifier has to be at the top and
/// not anywhere inside.
#[derive(Clone, Copy)]
enum NotAssignable {
    /// A `const` object: the language's own refusal.
    Const,
    /// An array: it is not an assignable lvalue, and the fix is to copy the elements.
    AnArray,
}

fn not_assignable(type_of: &sema::types::Type) -> Option<NotAssignable> {
    match type_of {
        sema::types::Type::Qualified { qualifiers, .. } if qualifiers.is_const() => {
            Some(NotAssignable::Const)
        }
        sema::types::Type::Array { .. } => Some(NotAssignable::AnArray),
        _ => None,
    }
}

// **A type the compiler deduces is not a conversion this check may judge** — `auto`, and every form of it.
//
// The rule itself is [`crate::sema::types::is_a_deduced_type`], because the hover card asks the same question ("is
// the written type the whole answer, or is there a deduced one to show?"). What was measured here: the first version
// compared the written type against exactly `"auto"` and `"decltype(auto)"`, so `auto&`, `const auto&` and `auto&&`
// were judged as *written* types — reported from an editor, `auto& config = configs.emplace_back(…)` was underlined
// as "`config` is initialised with a value that does not convert to `auto&`", which is a claim about a type that is
// not the type.
//
// The structural twin is [`crate::index::types::ComputedType::is_a_placeholder`], which is what this check reads now:
// a fact's type is a value, and "is this a placeholder?" is a question about its variants.

/// **A type a value is being put into** — the structure the conversion question takes, plus the spelling a message
/// quotes and the C tag (`struct point`) that a `Type` cannot carry.
///
/// Built once per declaration, from the fact's [`DeclaredType`](crate::cache::summary::DeclaredType): the type is
/// resolved structurally (never parsed), and the spelling is the display edge. Two declarations of one name are
/// compared by their **types**, which is the honest rule — `typedef int count;` and `int count;` are one type written
/// two ways.
#[derive(Clone, PartialEq, Eq)]
struct Target {
    type_of: sema::types::Type,
    written: smol_str::SmolStr,
    /// The name after `struct`/`union` when the declaration wrote C's tag syntax — boundary metadata read from the
    /// spelling, as [`sema::convert::conversion_to`] documents.
    tagged_record: Option<String>,
}

impl Target {
    /// From a computed type and the spelling the file wrote. `None` for a type this layer cannot name at all — an
    /// empty spelling is "no type", the same answer as a declaration that states none.
    fn of(computed: &crate::index::types::ComputedType, written: &str) -> Option<Target> {
        if written.trim().is_empty() {
            return None;
        }
        Some(Target {
            type_of: computed.to_sema_type(),
            written: smol_str::SmolStr::new(written.trim()),
            tagged_record: sema::convert::tagged_record_in(written).map(str::to_string),
        })
    }
}

/// **One place a value enters an object whose type is written down**, reported when it does not convert.
///
/// The single comparison both halves end in — see the module documentation — so that the two cannot drift into
/// having different opinions about the same conversion.
fn report_if_it_does_not_convert(
    context: &CheckContext<'_>,
    expression: &CppSyntaxNode,
    target: &Target,
    name: &str,
    how: &str,
) {
    // **`0` is the null pointer constant.** It converts to any pointer, to `std::nullptr_t`, and to every smart pointer whose
    // constructor takes one — and the conversion relation cannot say so, because it lives in the type algebra and never sees a
    // declaration. The census found this as the only shape its `assign-type-check` examples shared: `0` into `scoped_ptr`,
    // `op_queue` and `object_pool` on a real project, every one of them valid C++.
    // **A literal node, not a trimmed string.** `0` is the null pointer constant, and the parser has a node for a literal —
    // its text is its token, so this cannot see a `0` inside a comment or a `"0"` string, which the text form could.
    if a_literal_zero(expression) {
        return;
    }
    let known_from = context.type_of(expression);
    let Known::Yes((from, _)) = known_from else {
        return;
    };
    // **One facility, shared with `param-type-check`** — `sema::convert` asks the type relation first and the index
    // only for the class question, and answers `Unknown` — silence — when neither can speak. The target is the fact's
    // own **type**, resolved once above; the C tag is metadata read from the spelling at that same construction edge.
    // **C's string-literal rule** — see [`CheckContext::a_string_literal_in_a_char_pointer_position`].
    if context.a_string_literal_in_a_char_pointer_position(expression, &target.type_of) {
        return;
    }
    if sema::convert::conversion_to(
        &from,
        &target.type_of,
        target.tagged_record.as_deref(),
        context.language.family(),
        |class| a_class_can_be_built_from(context, class, &from),
    ) == sema::convert::Conversion::Refused
    {
        report(context, expression, name, how, &target.written);
        return;
    }

    // **The class case, which the conversion relation cannot answer.** `convertible_to` lives in the type engine and
    // cannot see a declaration, so a class target always answers `Unknown` — the honest answer to "can this convert",
    // and the *wrong* answer to "does this class have a constructor that could take this".
    //
    // The question therefore goes to the **index**: `a_class_can_be_built_from` reads the class's members' parameter
    // **facts**, whose types are structured, so the answer is a fact the cook already produced rather than a walk
    // over a rendered header. A class from `<string>` is as answerable as one written two lines up, which is the
    // point: **the finding is about this file, the knowledge is the project's.**
    if a_class_can_be_built_from(context, target.type_of.class_name().unwrap_or_default(), &from)
        == Some(false)
    {
        report(context, expression, name, how, &target.written);
    }
}

/// Put the finding where every other one goes.
fn report(
    context: &CheckContext<'_>,
    expression: &CppSyntaxNode,
    name: &str,
    how: &str,
    written: &str,
) {
    context.add(
        DiagnosticCode::AssignTypeCheck,
        source_range(expression.text_range()),
        name.to_string(),
        t!(
            "`%{name}` is %{how} with a value that does not convert to `%{written}`",
            name = name,
            how = how,
            written = written
        ),
    );
}

/// **Is this expression a call to the very type it is assigned to?** — `LineSpace(…)` for a `LineSpace`.
///
/// The class the target's own type names is what a construction writes: `std::string(…)` for a `std::string`. The
/// class name comes from the **type**, and the written spelling is compared too so a spelling this layer cannot shape
/// still keeps the exemption.
fn constructs_the_written_type(expression: &CppSyntaxNode, target: &Target) -> bool {
    let Some(call) = CppCallExpr::cast(expression.clone()) else {
        return false;
    };
    let Some(callee) = call.get_callee() else {
        return false;
    };
    let Some(spelled) = callee_name_of(&callee) else {
        return false;
    };
    let spelled = spelled.trim();
    let bare = target
        .type_of
        .class_name()
        .and_then(|class| class.rsplit("::").next())
        .map(str::trim)
        .unwrap_or_default();
    spelled == target.written.trim() || (!bare.is_empty() && spelled == bare)
}
/// **The aggregate a designated initialiser belongs to** — the class name of the declaration's own type.
///
/// `static struct point origin = {.x = 5, …}` declares a `struct point`, and the designator names a member of it. The
/// walk climbs to the declaration and asks it for its specifiers — the type as written — and `class_name()` answers
/// the class under the storage words and the tag.
fn the_aggregate_of(designated: &CppDesignatedInitExpr) -> Option<String> {
    // The climb is a **typed** cast at every step: the shape between an initialiser and its declaration is the
    // parser's (`InitListExpr`, `Initializer`, `InitDeclarator`), and counting the levels is how the first version
    // answered `None` for the shape it was written for.
    let mut node = designated.syntax().parent()?;
    let declaration = loop {
        if let Some(declaration) = CppDeclaration::cast(node.clone()) {
            break declaration;
        }
        node = node.parent()?;
    };
    let specifiers = declaration.get_decl_specifiers()?;
    // **The class the declaration names**, which is the `StructDef` inside the specifiers — `static struct point`
    // spells its storage class beside the tag, so the *text* of the sequence is not the class name. A builtin type
    // writes no name expression at all, which is the `None` that keeps `int x = {…}` out of this rule.
    let name = typed_descendants::<CppNameExpr>(specifiers.syntax())
        .last()?
        .get_name_text()?;
    (!name.is_empty()).then_some(name)
}

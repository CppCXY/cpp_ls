//! **`return-type-mismatch`**: a `return` whose expression does not convert to the function's return type.
//!
//! ```cpp
//! int  count() { return "three"; }   // a string where an int is declared
//! int  value() { return; }           // nothing from a function that returns something
//! ```
//!
//! # The shapes, and which of them are reported
//!
//! ```text
//!   reported      an expression that does not convert to a non-void return type
//!   reported      a bare `return;` in a function whose return type is not `void`
//!   not reported  an expression in a `void` function — `return f();` where `f` returns `void` is legal, and legal
//!                 C++ is not this layer's business
//!   not reported  a function whose return type is `auto` — a deduction question, not a conversion one
//! ```
//!
//! # Why the conversion question is asked of [`Type::convertible_to`]
//!
//! Because that is the crate's single answer to "can a value of this type be used where that one is declared", and
//! a check with an opinion of its own would be a second answer that drifts from the first. It is `Known`-valued, so
//! a comparison the model cannot make — a type spelled in a header nobody read, a class with a conversion
//! constructor — reports **nothing** rather than guessing, which is the whole contract of this layer.
//!
//! # Only a function this file defines
//!
//! The body being checked is in this file, and so is its return type. Nothing here looks at another file.

use super::a_class_can_be_built_from;
use super::a_literal_zero;
use super::function_head;
use super::is_a_function_definition;
use super::the_returns_in;
use super::{Check, CheckContext, DiagnosticCode};
use crate::DeclKind;
use crate::Known;
use crate::sema;
use cpp_parser::CppAstNode;
use cpp_parser::source_range;
use cpp_parser::subtree_text_spaced;

/// **`return-type-mismatch`** — see the module documentation.
pub struct ReturnTypeMismatch;

impl Check for ReturnTypeMismatch {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::ReturnTypeMismatch];

    fn check(context: &mut CheckContext<'_>) {
        // **This file's own functions** - see CheckContext::own_syntax_nodes.
        for function in context
            .own_syntax_nodes()
            .filter(is_a_function_definition)
            .collect::<Vec<_>>()
        {
            // **The type the declaration's fact recorded**, not the text before the name: `static int f()` is
            // `int` and `explicit S(int)` is no return type at all, and the fact is the layer that already decided
            // both — it holds a [`DeclaredType`](crate::cache::summary::DeclaredType) resolved once when the file
            // was read. The node's name range finds the fact, in the file's own coordinates.
            let Some(head) = function_head(&function) else {
                continue;
            };
            let Some(fact) = context
                .fact_declared_at(head.name_range)
                .filter(|fact| fact.kind == DeclKind::Function)
            else {
                continue;
            };
            let Some(computed) = context.index().computed_returns_of(fact) else {
                continue;
            };
            // A placeholder is a deduction question, not a conversion one — asked of the **type's variants**, so
            // `auto&` is the same answer as `auto`.
            if computed.is_a_placeholder() {
                continue;
            }
            // **The return type as the conversion question takes it**, and the spelling the message quotes. The two
            // come from the same fact; the C tag (`struct point`) is the written metadata a `Type` cannot carry.
            let declared = context
                .index()
                .returns_spelling_of(fact)
                .map_or_else(|| computed.to_string(), |written| written.to_string());
            let declared_type = computed.to_sema_type();
            let declared_tag = sema::convert::tagged_record_in(&declared);

            for returned in the_returns_in(&function) {
                // **A `co_return` is the coroutine promise`s business, not a conversion.** The parser files
                // `co_return` as a return statement, so this rule read `auto produce(int v) -> Task { co_return v; }`
                // as `return v;` from a function declared to return `Task` — and a function that returns a `Task`
                // *by writing a coroutine* converts nothing: the value goes to `promise_type::return_value`.
                // Measured on the corpus (`corpus/clean/coroutines.cpp`), which is correct C++ and was reported.
                let written = context
                    .node_written_text(returned.syntax())
                    .unwrap_or_default();
                if written.trim_start().starts_with("co_return") {
                    continue;
                }
                let expression = returned.get_expr();
                let returned_text = expression
                    .as_ref()
                    .map(|expression| subtree_text_spaced(expression.syntax()))
                    .unwrap_or_default();

                match expression {
                    // `return;` — the statement is the keyword and the semicolon and nothing between them.
                    //
                    // **The declared type, parsed, not compared as text.** `void JNICALL` is a `void`-returning
                    // function with a convention, and the word arrives in the spelling whenever the header that
                    // defines it is absent: measured on sqlite's JNI binding, every `return;` in such a function was
                    // reported. `parse_type_spelling` drops the convention, and `is_void` is the question.
                    None => {
                        if !declared_type.is_void() {
                            context.add(
                                DiagnosticCode::ReturnTypeMismatch,
                                source_range(returned.get_range()),
                                String::new(),
                                t!(
                                    "`return;` in a function declared to return `%{declared}`",
                                    declared = declared
                                ),
                            );
                        }
                    }
                    Some(_) if declared_type.is_void() => {
                        // A value from a `void` function is legal when the expression is itself `void` — which is
                        // the common shape `return f();` — and this layer does not distinguish them.
                    }
                    Some(expression) => {
                        // **`0` is the null pointer constant**, and `return 0;` from a function declared to return a
                        // pointer is a program every compiler accepts. The conversion question below cannot see that:
                        // it lives in the type algebra, which is handed the *type* `int` and a pointer and has no
                        // value to look at. Measured on neovim's `indent.c:585`, where a macro's `0` was reported as
                        // "``0`` returns a value that does not convert to `int *`", and pinned by
                        // `the_null_pointer_constant_returns_from_a_pointer_function`.
                        if a_literal_zero(expression.syntax()) {
                            continue;
                        }
                        let Known::Yes((from, _)) = context.type_of(expression.syntax()) else {
                            // The model could not tell what the expression is: a name from a header nobody read, an
                            // overload set, a deduction. Asking a conversion question about an unknown type is how a
                            // check invents a problem.
                            continue;
                        };
                        // **C's string-literal rule** — see
                        // [`CheckContext::a_string_literal_in_a_char_pointer_position`]. The target is the fact's
                        // **type**, asked structurally.
                        if context.a_string_literal_in_a_char_pointer_position(
                            expression.syntax(),
                            &declared_type,
                        ) {
                            continue;
                        }
                        // **The shared facility**, the same one `param-type-check` and `assign-type-check` ask. It
                        // takes the parsed return type — the shape a reference or a qualifier is transparent
                        // through — asks the type relation first and the index only for the class question. Only
                        // `Refused` reports, so an unread class stays quiet — which is the rule the module's own
                        // note above is about.
                        let conversion = sema::convert::conversion_to(
                            &from,
                            &declared_type,
                            declared_tag,
                            context.language.family(),
                            |class| a_class_can_be_built_from(context, class, &from),
                        );
                        if !conversion.is_refused() {
                            continue;
                        }
                        context.add(
                            DiagnosticCode::ReturnTypeMismatch,
                            source_range(expression.get_range()),
                            String::new(),
                            t!(
                                "`%{returned_text}` returns a value that does not convert to `%{declared}`, the type this function is declared to return", returned_text = returned_text, declared = declared
                            ),
                        );
                    }
                }
            }
        }
    }
}

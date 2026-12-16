//! **Calls** — the declaration a call names, the overload its arguments pick, and the type it returns.
//!
//! Moved here from `project/mod.rs` without a change. A call is the question with the most evidence and the most
//! ambiguity: the callee may be a function, a type, a member, a macro-shaped factory or a range algorithm, the
//! arguments may select one overload out of many, and the answer must be `Known::Unknown` rather than a guess when
//! they do not settle it.

use super::*;
use crate::DeclFact;
use crate::DeclKind;
use crate::DeclModifiers;
use crate::FileView;
use crate::ScopeTree;
use crate::completion;
use crate::index;
use crate::sema;
use cpp_parser::CppSyntaxNode;
use cpp_parser::token_at;

pub(crate) fn declaration_of_expression(
    index: &ProjectIndex,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    expression: &CppSyntaxNode,
) -> Known<NamedDeclaration> {
    let offset = end_of_the_written_name(expression);
    let written = expression.text().to_string();
    let written = written.trim();

    let asked = sema::resolve::definition_at(scopes, root, offset);

    match asked {
        Known::Yes(binding) => Known::Yes(NamedDeclaration::Here(binding)),
        Known::Unknown(UnknownReason::NotDeclaredHere(name)) => {
            // **C++'s unqualified member lookup comes first, and the class may be in another file.** Inside a member
            // function a name is looked up in the class and its bases before the enclosing namespaces; the file's own
            // scope tree has no scope for a class declared in a header, so the lookup above answered "not here" and
            // the index-wide query is what answered next — and that query is `Ambiguous` when several classes declare
            // the name. `EmmyLuaCodeStyle`'s `_tokens` is a member of `LuaLexer`, `LuaParser` **and** `LuaSyntaxTree`,
            // so `type_at("_tokens")` in `LuaParser.cpp` answered `Unknown(Ambiguous("_tokens"))` and
            // `_tokens.size()` could not resolve `size` at all. The class is named by the definition's own declarator
            // (`LuaParser::Parse`), and [`a_member_of_the_enclosing_class`] is the query that knows it — the same one
            // the hover uses.
            //
            // A finished type only: a member of a template base whose arguments the member list could not read is
            // refused rather than answered with the parameter's spelling.
            if let Some(member) =
                a_member_row_of_the_enclosing_class(index, scopes, root, path, expression, true)
                && let (Some(fact), Some(file)) = (
                    // **The row as a reader of this class sees it** — a base's `T *` is `Node *` here, and the
                    // `NamedDeclaration` below reads a spelling. The declaration itself is never rewritten; this is
                    // the display edge's copy of it.
                    index.member_display_fact(&member),
                    index.member_path(&member).map(Path::to_path_buf),
                )
            {
                return Known::Yes(NamedDeclaration::Indexed(
                    fact,
                    file,
                    TypeBindings::default(),
                ));
            }
            // **A name whose spelling carries a macro prefix is two spellings, and one of them is real.** `_STD`
            // is `::std::` to a compiler and an ordinary identifier to a file that has not read `<yvals.h>`, so
            // the expression reads the pair as one name — `_STD f`, `_CSTD memmove` — and the lookup then asks the
            // index for a name nobody declares. Measured, this is what most of the `auto` declarations in MSVC's
            // headers were refused for: 476 of them reached this arm and stopped.
            //
            // The part **after** the prefix is the name, and it is tried second rather than first: a file whose
            // macro the analysis *can* see has its full spelling bound in the scope tree, and that case never
            // reaches here at all. What is left is the prefix, and dropping it is what a reader does with the
            // line in front of them.
            //
            // **Two separators, because the name arrives in two spellings.** A macro prefix and what follows it are
            // written `_STD f` — two words — and the reader above builds its qualified spelling with `::`, so the
            // name this arm is handed is **`_STD::f`**. Measured, that is exactly what it was: the space-split never
            // matched, and `auto a = _STD f();` stayed refused while `auto a = f();` gave `int`.
            //
            // Splitting a `::` is only safe when the **first segment is written like a macro** (`_STD`, `_CSTD`,
            // `_RANGES` — the leading underscore MSVC uses for every one of them), because `std::f` is a real
            // qualified name and dropping `std` to find some other `f` would be a wrong answer rather than a
            // missing one. That is the same discriminator the expression grammar uses for the same question, and it
            // is a spelling here for the same reason: the environment that could settle it is not part of a name's
            // spelling, and the segment in front of a `::` is what a reader would look at.
            let mut candidates: Vec<&str> = vec![name.as_ref()];

            // **A leading `::` is not part of the name.** It says "start at the global namespace", and for a name
            // that is already qualified — which is every name this arm is handed — that is a no-op: `::std::f` and
            // `std::f` are one entity. The index stores the second spelling, so a lookup with the first finds nothing.
            //
            // This is what kept every `_STD`-prefixed call in the standard library refused, and the count said so
            // without saying where: 54 `auto` declarations over eight MSVC headers, every one of them
            // `UnknownType("::std::…")`. The comment above notes that the spelling arrives as `_STD::f` — and for
            // `_STD`, which is `::std::`, that is `::std::f`. The fallback below is asked about the segment **before**
            // the first `::`, which for a leading `::` is the empty string: never macro-like, so it never fired.
            if let Some(without) = name.strip_prefix("::") {
                candidates.push(without);
            }

            if let Some((_, without_the_prefix)) = name.split_once(' ') {
                candidates.push(without_the_prefix.trim());
            }
            if let Some((first, rest)) = name.split_once("::")
                && written_like_a_macro(first)
            {
                candidates.push(rest);
            }

            // **Whether the index said "more than one" rather than "nothing"**, which is the difference between an
            // ambiguity a reader can act on and a name nothing declares. See the final arm below.
            let mut was_ambiguous = false;
            for candidate in candidates {
                let found: Option<(DeclFact, PathBuf)> = match index.definition(candidate, path) {
                    Known::Yes(found) => index
                        .definition_parts(&found)
                        .map(|(fact, file)| (fact.clone(), file.to_path_buf())),
                    // **Several declarations of one name, and one type between them.** A name query answers
                    // `Ambiguous` when more than one declaration is visible, and that is right for "where is this
                    // declared" — but the question here is *what type it has*, and a type is not ambiguous when
                    // every declaration spells it the same way. MSVC's `<iostream>` declares `cin` twice (once
                    // plain, once as `_EXPORT_STD extern "C++" … istream cin;`), so `std::cin` was `Ambiguous` and
                    // every use of it lost its type: `std::cin.read(…)`, `std::cin.eof()`, a completion after
                    // `std::cin.` — measured, 8 offsets in one file. Candidates that **disagree**, and functions
                    // (which have no type as a name), keep the `Unknown` that the name query gave.
                    Known::Unknown(UnknownReason::Ambiguous(_)) => {
                        was_ambiguous = true;
                        agreeing_type(index, path, candidate)
                    }
                    Known::Unknown(_) | Known::No => None,
                };

                if let Some((fact, file)) = found {
                    return Known::Yes(NamedDeclaration::Indexed(
                        fact,
                        file,
                        TypeBindings::default(),
                    ));
                }
            }

            // **Several declarations this file can see, and no type they all agree on.** The reason is kept rather
            // than flattened into `UnknownType`: `Ambiguous` already has a sentence a reader can act on ("declared
            // more than once in what this file can see, and nothing here chooses between the declarations"), and it is
            // what the editor report of `auto enenn = std::format(…)` needed — the popup said nothing at all, and the
            // reason it had nothing to say was exactly this. Measured on that file: `std::format` has four overloads
            // visible (narrow and wide, with and without a locale) and none of them is selected by the call.
            if was_ambiguous {
                Known::Unknown(UnknownReason::Ambiguous(Box::from(written)))
            } else {
                Known::Unknown(UnknownReason::UnknownType(Box::from(written)))
            }
        }
        // A name this layer cannot place at all is not a type it can read. `No` means the offset is not on a name;
        // any other `Unknown` is already the most specific answer available and is passed through.
        Known::Unknown(reason) => Known::Unknown(reason),
        Known::No => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
    }
}

/// The type of a **call**: `make().size` needs this, and so does `fac.build().size`.
///
/// # The two callees, and the one lookup behind them
///
/// ```text
/// make()          a name: what it returns
/// Widget()        a name, and the same tokens — a temporary of the class it names
/// fac.build()     a member access: what the member returns
/// ns::make()      a qualified name: what it returns
/// ```
///
/// The first two are one case because only the *declaration* separates them, and the last two go through the
/// lookups that already exist — the member lookup for a member call, the name lookup for everything else. What
/// this adds is the last step: the callee's declaration says what a call of it has ([`what_a_call_has_in`]).
///
/// Everything else stays [`UnknownReason::UnknownType`]: a call of a function pointer, of a lambda, of a template
/// parameter whose type is not known here. Each of those needs a type *computed* rather than read off a
/// declaration, which is the same boundary the rest of this function has.
/// **What the lambda the callee names returns**, when the callee is a name initialised with one.
///
/// ```cpp
/// auto doubler = [](int value) { return value * 2; };
/// auto result = doubler(3);      // what `result` is
/// **What a call through a function pointer has** — the return type of the function it points at.
///
/// `int (*fp)(int)` is a `Pointer` to a `Function`, and calling `fp(3)` has what that function returns. `None` for every other
/// type, which is the ordinary case: a name whose type is not a function pointer is not called through one.
pub(crate) fn a_function_pointer_returns(a_type: &ComputedType) -> Option<ComputedType> {
    let ComputedType::Pointer(to) = a_type else {
        return None;
    };
    match to.as_ref() {
        ComputedType::Function(function) => Some((*function.returns).clone()),
        // A pointer to a *pointer* to a function is not this: C++ would need the intermediate dereference, and answering
        // the deep return type would make `(**fpp)(1)` and `fpp(1)` the same call.
        _ => None,
    }
}

/// ```text
///
/// A lambda's type is unnamed, so `type_of` on the name answers nothing and the call has no return type to read. The syntax
/// does hold the answer: the declarator that carries the name also carries the lambda.
///
/// **Any binding kind is accepted**, because a name whose value can be called is recorded as a `Function` in this scope tree —
/// measured, `auto doubler = […];` gives `kind=Function` with the variable's own name range — and the question here is not what
/// kind it is, but whether a lambda is what it was initialised with.
pub(crate) fn a_lambdas_body_the_callee_names(
    root: &CppSyntaxNode,
    scopes: &ScopeTree,
    callee: &CppSyntaxNode,
    argument_types: &[ComputedType],
) -> Option<String> {
    let inside = callee.text_range();
    let Known::Yes(binding) = sema::resolve::definition_at(scopes, root, inside.start().into())
    else {
        return None;
    };
    // **The declarator that holds the name**, found by the range the binding already carries — no name comparison, which
    // would confuse two names of the same spelling in sibling scopes.
    let name = binding.name_range;
    // **By the name's own offset, not by a pass over the file.** A binding carries the range of the name it
    // declares, so the token at that offset is the name and the declarator is its nearest `InitDeclarator`
    // ancestor — the same answer the containment scan gave, from one path instead of every node.
    let declarator = token_at(root, name.start_offset)?
        .parent_ancestors()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::InitDeclarator)?;
    let lambda = declarator
        .descendants()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::LambdaExpr)?;
    sema::declarations::a_lambdas_return_type(&lambda, argument_types)
}

pub(crate) fn type_of_a_call(
    memo: &TypeMemo,
    shapes: &sema::declarations::ShapeTable,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    call: &CppSyntaxNode,
    // **The recursion bound, carried through this call** — the return type of a function whose body returns a *call*
    // is typed by typing that call (see [`the_return_the_body_gives_back`]), which is one more question of the same
    // kind. Without the bound, `auto f() { return g(); } auto g() { return f(); }` is an infinite walk.
    depth: usize,
) -> Known<(ComputedType, PathBuf)> {
    let written = call.text().to_string();
    let written = written.trim();

    let Some(callee) = call.children().next() else {
        return Known::Unknown(UnknownReason::UnknownType(Box::from(written)));
    };

    // **The template arguments the call wrote**, which is the half of a function-template call that was being read
    // and thrown away: `_Convert_size<size_type>(_Length)` names the type it returns, and nothing was pairing that
    // name with the declaration's parameters. Read from the **syntax** rather than from the text, for the reason
    // `read_template_arguments` gives — an argument's text can contain commas a splitter would get wrong.

    // **An iterator-producing member call names the container's iterator alias** — `v.begin()`, `m.find(k)`.
    //
    // The standard library's iterator types are class templates this layer cannot instantiate, so their own members
    // are not readable. The type a reader sees is still the alias the library declares (`vector<int>::iterator`), not
    // its element: `auto it = v.begin()` is an iterator, and showing `int` there is a wrong type even though it made
    // `*it` convenient. Dereference and arrow recover the element from this spelling — see
    // [`deductions::element_of_an_iterator_type`].
    if let Some(iterator) = iterator_type(memo, index, declaring, scopes, root, path, &callee) {
        return iterator;
    }

    // **The template arguments the call wrote, from the *call* and not only from the callee.** A member call's `‹…›`
    // may be a sibling of the member-access node rather than a descendant of it — measured on a real project:
    // `_server->GetService<CommandService>()` found no written arguments, so the member's `returns` came back with
    // its template parameter still standing (`Service *`) and nothing after the arrow could be typed. The arguments
    // are searched for **before the argument list**, so that `f(g<int>(1))` cannot lend its inner `<int>` to `f`.
    let written_arguments = {
        let from_the_callee = written_template_arguments(&callee);
        if from_the_callee.is_empty() {
            call.children()
                .take_while(|child| {
                    CppSyntaxKind::from(child.kind()) != CppSyntaxKind::ArgumentList
                })
                .filter_map(|child| {
                    // **The child may *be* the list** — `descendants()` does not include the node it is called on,
                    // and a member call's template arguments sit beside the member access rather than inside it.
                    if CppSyntaxKind::from(child.kind()) == CppSyntaxKind::TemplateArgumentList {
                        return Some(child);
                    }
                    child.descendants().find(|node| {
                        CppSyntaxKind::from(node.kind()) == CppSyntaxKind::TemplateArgumentList
                    })
                })
                .next()
                .map(|list| sema::types::read_template_arguments(&list))
                .unwrap_or_default()
        } else {
            from_the_callee
        }
    };

    // **The types of the arguments the call passed**, which is the other way a function template is told what its
    // parameters stand for — and the way the standard library uses almost everywhere: `_Get_unwrapped(_First)`
    // never writes `<int*>`, it passes one. Computed only when nothing was written, which is the only case it is
    // used in, because typing every argument of every call is not free.
    let argument_types: Vec<ComputedType> = if written_arguments.is_empty() {
        sema::call_syntax::arguments_of(call)
            .unwrap_or_default()
            .iter()
            .filter_map(|argument| {
                match type_of_expression_memoed(
                    memo, shapes, index, declaring, scopes, root, path, argument, 0,
                ) {
                    Known::Yes((type_of, _)) => Some(type_of),
                    _ => None,
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    // **An immediately invoked lambda** — `auto value = [](int v) { return v + 1; }(41);` — has a call site and no
    // name to resolve. The lambda's own body gives the result, and the arguments are already typed above for its
    // `auto` parameters.
    if CppSyntaxKind::from(callee.kind()) == CppSyntaxKind::LambdaExpr
        && let Some(returns) = sema::declarations::a_lambdas_return_type(&callee, &argument_types)
    {
        return Known::Yes((parse_type_spelling(&returns), path.to_path_buf()));
    }

    // **`std::move` and `std::forward` are the identity on the type a reader can see.**
    //
    // Their return type is `remove_reference_t<T>&&` — a reference to the argument's own class — and every question a
    // reader asks next is about that class: `std::move(x).size()`, or `auto y = std::move(x); y.push_back(…)`. The
    // standard library declares them as templates whose answer needs deduction from the argument, which is what the
    // `argument_types` above already computed, so the useful answer is that type.
    //
    // Measured on a real project (`EmmyLuaCodeStyle`'s `CodeFormatCLib.cpp`): `auto diagnostic_results =
    // std::move(result.Data);` answered `UnknownType("std::move")` — the *callee's spelling* as if it were a type —
    // so a range-`for` over the variable could not type its element and `diagnostic.Message` reported "the type of
    // `diagnostic` is not known here". The `&&` is not part of the answer for the same reason `auto` drops it: it
    // carries nothing this layer can query, and a class name is what the next question needs.
    if names_the_identity_function(&callee)
        && let Some(type_of) = argument_types.first()
    {
        return Known::Yes((type_of.clone(), path.to_path_buf()));
    }

    // **A call through a function pointer** — `int (*fp)(int) = negate; fp(3)`. The callee is a variable whose type is a
    // *pointer to a function*, so what the call has is that function's return type. Measured: `auto through_pointer = fp(3)`
    // answered *"the type of `fp(3)` is not known here"*.
    if let Known::Yes((callee_type, file)) = type_of_expression_memoed(
        memo, shapes, index, declaring, scopes, root, path, &callee, 0,
    ) && let Some(returns) = a_function_pointer_returns(&callee_type)
    {
        return Known::Yes((returns, file));
    }

    // **A call of a lambda** — `auto f = [](int v) { return v * 2; }; f(3)`. The name has no type that says anything (a
    // lambda's type is unnamed), so the answer comes from the body of the lambda it was initialised with — the same deduction
    // an `auto`-returning function goes through. Measured: `auto result = doubler(3)` answered *"the type of `doubler(3)` is
    // not known here"* while the body plainly returns an `int`.
    if let Some(returns) = a_lambdas_body_the_callee_names(root, scopes, &callee, &argument_types) {
        return Known::Yes((parse_type_spelling(&returns), path.to_path_buf()));
    }

    // **A call of an object** — `f(1)` where `f`'s type declares `operator()`. The callee is not a function
    // declaration at all, so the lookup below would answer `No`; what the call has is what the operator returns.
    //
    // **Asked after the callee's declaration, and only when that is not a function.** This model has no function
    // type: the type of a *member function's name* is what the member **returns** — `vFile.GetSyntaxTree` types as
    // `std::optional<LuaSyntaxTree>` — so asking "does this callee have an `operator()`?" of a perfectly declared
    // member call answered **`std::optional`'s `operator()`**, and `auto op = vFile.GetSyntaxTree(vfs);` deduced
    // `value_type`. Measured on a real project: four unrelated-looking hover cards were this one arm, because the
    // wrong answer propagated to everything the variable fed.
    let resolved = declaration_of_a_callee(
        memo, shapes, index, declaring, scopes, root, path, &callee, written,
    );
    let names_a_function = match &resolved {
        Known::Yes(named) => named.fact_kind() == DeclKind::Function,
        _ => false,
    };
    if !names_a_function
        && let Known::Yes((callee_type, file)) = type_of_expression_memoed(
            memo, shapes, index, declaring, scopes, root, path, &callee, 0,
        )
        && matches!(
            callee_type,
            ComputedType::Named(_) | ComputedType::Generic(_)
        )
        && let Some(returns) = operator_returns_of_with_arguments(
            shapes,
            index,
            declaring,
            scopes,
            root,
            path,
            &callee_type,
            "operator()",
            &argument_types,
            sema::call_syntax::arguments_of(call).map(|arguments| arguments.len()),
        )
    {
        return Known::Yes((returns, file));
    }

    // **The standard library's factories, whose return type the standard fixes.** `make_shared<T>(args…)` is a
    // `shared_ptr<T>` and `make_unique<T>(args…)` a `unique_ptr<T>` — but the implementation is free to return a wrapper:
    // libstdc++ writes `shared_ptr<_NonArray<_Tp>>`, and substitution produced `shared_ptr<_NonArray<Node>>`, whose
    // `element_type` is the wrapper. A member reached through the arrow then looked in `std::shared_ptr` and answered
    // `Unknown`, measured on `auto twin = node->twin();`. The table is two families and says only what [util.smartptr]
    // says, so it holds for any library.
    if let Some(pointer) = the_factory_the_call_names(&callee)
        && let Some(argument) = written_arguments.first()
    {
        return Known::Yes((
            ComputedType::named(pointer, vec![argument.clone()]),
            path.to_path_buf(),
        ));
    }

    // **`std::define_static_array(r)`** (C++26, P2996): the elements of a range as a static array — the standard says
    // `const T(&)[N]`, where `T` is the range's element type. libstdc++'s declaration is
    // `template<ranges::input_range R> consteval auto define_static_array(R&& r)` with a body built out of reflection
    // intrinsics, so **no fact can answer** this one: the return type is `auto` and the returns are arrays made by
    // machinery this layer does not model. Measured on `C:\Users\zc\Desktop\cpp\src\reflect.hpp`, where
    // `auto members = std::define_static_array(…);` had no type at all — and so no inlay hint and a hover that could
    // only say "not known".
    //
    // The **bound** is the number of elements, which is a value this layer does not compute, so the array is the
    // unknown-bound one — `const T(&)[]`. That is a type C++ spells, and it is exactly what is known here: a reference
    // to an array of `T`.
    // **The argument is typed first, and that is the whole difference**: the range helper below deliberately answers
    // only for *values*, and the argument here is a call (`std::meta::nonstatic_data_members_of_with(memo.shapes(), …)`), whose type the
    // ordinary expression typer does know. `vector<std::meta::info>` yields the element `std::meta::info`.
    if names_define_static_array(&callee)
        && let Some(first) =
            sema::call_syntax::arguments_of(call).and_then(|nodes| nodes.into_iter().next())
        && let Known::Yes((argument, _)) = type_of_expression_memoed(
            memo, shapes, index, declaring, scopes, root, path, &first, 0,
        )
        && let Some(element) = range_element_of(as_a_range(&argument))
    {
        let element = Arc::new(ComputedType::Qualified(Arc::new(
            index::types::QualifiedType {
                of: Arc::new(element),
                is_const: true,
                is_volatile: false,
            },
        )));
        let array = Arc::new(ComputedType::Array {
            of: element,
            extent: index::types::ArrayExtent::Unspecified,
        });
        return Known::Yes((
            ComputedType::Reference {
                to: array,
                rvalue: false,
            },
            path.to_path_buf(),
        ));
    }

    // **The ranges algorithms, whose return type the standard fixes.** The implementation's `iterator` is a class
    // template over a closure type, so the index cannot spell it; what a reader does with the result is dereference it or
    // count with it, and those are the two answers below. See [`a_ranges_algorithm_the_call_names`].
    if let Some(algorithm) = a_ranges_algorithm_the_call_names(&callee) {
        let arguments = sema::call_syntax::arguments_of(call).unwrap_or_default();
        match algorithm.as_str() {
            "find" | "find_if" | "find_if_not" | "max" | "min" | "max_element" | "min_element"
            | "lower_bound" | "upper_bound" | "equal_range" | "search" => {
                if let Some(element) = arguments.first().and_then(|first| {
                    element_of_a_range_expression(
                        memo, index, declaring, scopes, root, path, first, 0,
                    )
                }) {
                    return element;
                }
            }
            "count" | "count_if" | "distance" | "ssize" => {
                return Known::Yes((
                    ComputedType::named("std::ptrdiff_t", Vec::new()),
                    path.to_path_buf(),
                ));
            }
            "size" => {
                return Known::Yes((
                    ComputedType::named("std::size_t", Vec::new()),
                    path.to_path_buf(),
                ));
            }
            "subrange" => {
                if let Some(first) = arguments.first()
                    && let Some(element) = element_of_an_iterator_expression(
                        memo, index, declaring, scopes, root, path, first, 0,
                    )
                {
                    return element;
                }
            }
            _ => {}
        }
    }

    // **A call whose callee names a class is a temporary of that class** — `std::shared_ptr<int>(p, deleter)`,
    // `Widget(1)`. The constructor is not a function the spelling names, so every arm above answers nothing, and the
    // class (with its written template arguments, which `parse_type_spelling` reads) was in the spelling all along.
    // Measured: `std::shared_ptr<int>(shared, nullptr).use_count()` answered *"the type of … is not known here"*, and the
    // hover on the member then had no class to look it up in.
    if let Some(spelling) = a_callee_that_names_a_type(index, path, &callee) {
        return Known::Yes((parse_type_spelling(&spelling), path.to_path_buf()));
    }

    let resolved = declaration_of_a_callee(
        memo, shapes, index, declaring, scopes, root, path, &callee, written,
    );
    let known_so_far = match resolved {
        Known::Yes(named) => match named.what_a_call_has(
            shapes,
            index,
            declaring,
            scopes,
            root,
            path,
            &written_arguments,
            &argument_types,
        ) {
            Some(type_of) => return Known::Yes((type_of, named.file(path))),
            None => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
        },
        Known::Unknown(reason) => Known::Unknown(reason),
        Known::No => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
    };

    // **A call of an overload set, where the call's own arguments choose.** `std::to_string(count)` has five declarations
    // visible and one takes an `int`; `std::get<int>(either)` has three the `variant` can reach, and the survivors spell the
    // written `int`. The name query answers `Ambiguous` — right for "where is this declared", wrong for "what does this call
    // return", and the argument types are exactly the thing that decides. See
    // [`the_return_the_overloads_agree_on`] for the two questions it asks and what it refuses.
    if let Some(returns) = the_return_the_overloads_agree_on(
        index,
        path,
        &the_names_the_call_may_use(&callee),
        &written_arguments,
        &argument_types,
        sema::call_syntax::arguments_of(call)
            .map(|arguments| arguments.len())
            .unwrap_or_default(),
        memo,
        declaring,
        scopes,
        root,
        depth,
    ) {
        return Known::Yes((parse_type_spelling(&returns), path.to_path_buf()));
    }

    known_so_far
}

/// **The smart pointer a factory function returns** — `make_shared` → `shared_ptr`, `make_unique` → `unique_ptr`.
///
/// Asked of the **last** segment of the callee`s spelling, because the standard library's are written `std::make_shared`
/// and a project may write `using std::make_shared;` and then call it bare. A name that is only *similar* is not in the
/// table, and the ordinary arms answer for it.
pub(crate) fn the_factory_the_call_names(callee: &CppSyntaxNode) -> Option<&'static str> {
    let spelled = callee.text().to_string();
    let spelled = spelled.trim();
    // The template arguments are the type the factory makes, not part of its name.
    let bare = match spelled.find('<') {
        Some(at) => spelled[..at].trim(),
        None => spelled,
    };
    let last = bare.rsplit("::").next().unwrap_or(bare);
    match last {
        "make_shared" => Some("shared_ptr"),
        "make_unique" | "make_unique_for_overwrite" => Some("unique_ptr"),
        _ => None,
    }
}

/// **Is the callee `std::move` or `std::forward`?** — the two standard calls that hand back their argument's type.
///
/// Asked of the **qualified** spelling only. An unqualified `move(x)` may be a project's own function with a meaning of
/// its own, and treating it as the standard's would be a guess about a name this layer can see declared elsewhere; the
/// standard's spelling is `std::move`, and that is what a file writes unless it has said `using std::move;` first.
pub(crate) fn names_the_identity_function(callee: &CppSyntaxNode) -> bool {
    let spelled = callee.text().to_string();
    let spelled = spelled.trim();
    // The template arguments are not part of the name, and `std::move<int>` is not a spelling anyone writes.
    let bare = match spelled.find('<') {
        Some(at) => spelled[..at].trim(),
        None => spelled,
    };
    matches!(
        bare,
        "std::move" | "std::forward" | "::std::move" | "::std::forward"
    )
}

/// **The callee's spelling when it names a class** — the temporary a call of a type constructs.
///
/// A template-id is kept as written, because its arguments are part of the type: `std::shared_ptr<int>`. The name is
/// looked up without them (`std::shared_ptr`), and every declaration of it must be a type — the ordinary case for a class
/// template, whose first declaration is a forward one, so the singular query answers `Ambiguous` and the plural one says
/// whether they agree about being a class.
/// **The name before a template-id's arguments** — `make_sized<3>` → `make_sized`, and `None` for anything else.
///
/// The rule is C++'s own spelling and nothing more: a name-like prefix, a `<`, and a `>` that ends the text. A member
/// access and an operator are not touched — the caller asks this only of a callee whose ordinary lookup answered nothing.
pub(crate) fn the_name_before_its_template_arguments(callee: &CppSyntaxNode) -> Option<String> {
    let kind = CppSyntaxKind::from(callee.kind());
    if !matches!(
        kind,
        CppSyntaxKind::NameExpr | CppSyntaxKind::IdentifierExpr
    ) {
        return None;
    }
    let text = callee.text().to_string();
    let text = text.trim();
    let open = text.find('<')?;
    if open == 0 || !text.ends_with('>') {
        return None;
    }
    let name = &text[..open];
    let names_something = name
        .chars()
        .all(|character| character.is_alphanumeric() || character == '_' || character == ':');
    names_something.then(|| name.to_string())
}

/// **The ranges algorithm a callee names** — `std::ranges::find`, `ranges::find`.
///
/// The name is read from the spelling the call wrote, and only the `std::ranges` family is recognised: a project's own
/// `find` is a function whose declaration the ordinary path reads, and answering it from a table would be a guess.
pub(crate) fn a_ranges_algorithm_the_call_names(callee: &CppSyntaxNode) -> Option<String> {
    let written = callee.text().to_string();
    let written = written.trim();
    let last = written.rsplit("::").next()?;
    // **A call written in the ranges namespace's own spelling** — `std::ranges::find`, `ranges::find`. A bare `find`
    // is left to the ordinary path: a project declares one as often as not, and the table would take it.
    let in_the_ranges_namespace = written.contains("ranges::");
    let is_an_algorithm = matches!(
        last,
        "find"
            | "find_if"
            | "find_if_not"
            | "max"
            | "min"
            | "max_element"
            | "min_element"
            | "count"
            | "count_if"
            | "distance"
            | "size"
            | "ssize"
            | "subrange"
            | "lower_bound"
            | "upper_bound"
            | "equal_range"
            | "search"
    );
    (in_the_ranges_namespace && is_an_algorithm).then(|| last.to_string())
}

pub(crate) fn a_callee_that_names_a_type(
    index: &ProjectIndex,
    path: &Path,
    callee: &CppSyntaxNode,
) -> Option<String> {
    let spelled = callee.text().to_string();
    let spelled = spelled.trim();
    if spelled.is_empty() || spelled.contains(' ') {
        return None;
    }
    let bare = match spelled.find('<') {
        Some(at) => spelled[..at].trim(),
        None => spelled,
    };
    let names_a_type = match index.definition(bare, path) {
        Known::Yes(found) => index
            .definition_fact(&found)
            .is_some_and(|fact| fact.kind == DeclKind::Type),
        Known::Unknown(UnknownReason::Ambiguous(_)) => {
            index.definitions(bare, path).value().is_some_and(|found| {
                !found.found.is_empty()
                    && found.found.iter().all(|declaration| {
                        index
                            .definition_fact(declaration)
                            .is_some_and(|fact| fact.kind == DeclKind::Type)
                    })
            })
        }
        Known::Unknown(_) | Known::No => false,
    };
    names_a_type.then(|| spelled.to_string())
}

/// **The spellings a call's callee may be declared under** — its own text without the template arguments, and its last
/// `::` segment. `std::to_string(count)`'s callee is `std::to_string` and `to_string`, two names the index may hold.
pub(crate) fn the_names_the_call_may_use(callee: &CppSyntaxNode) -> Vec<String> {
    let spelled = callee.text().to_string();
    let spelled = spelled.trim();
    // **The template arguments are not part of the name**: `get<int>` is `get`, and `<int>` is what the call *wrote*.
    let bare = match spelled.find('<') {
        Some(at) => spelled[..at].trim(),
        None => spelled,
    };
    let last = bare.rsplit("::").next().unwrap_or(bare);
    let mut names = vec![bare.to_string()];
    if last != bare {
        names.push(last.to_string());
    }
    names
}

/// **What an overload set returns, when every candidate the call could reach agrees.**
///
/// A name declared more than once answers `Ambiguous` to the name query — right for "where is this declared" and wrong for
/// "what does this call return", because the call's own arguments choose. Two questions narrow the set, and neither is a
/// guess:
///
/// * **can this candidate be called this way** — the arity fits and every parameter takes the argument in its position. Only
///   a *definite* refusal drops a candidate (`sema::convert::conversion_to`'s `Refused`); one this layer cannot compare keeps
///   its place, because dropping it would be the same guess in the other direction;
/// * **do the survivors say the same type** — their return spellings, with the call's **written** template arguments
///   substituted in, read as `auto` would read them (no top-level reference, no `const`).
///
/// `std::to_string(count)` has five overloads and the one taking an `int` answers `std::string`; `std::get<int>(either)` has
/// two left once the unexpanded spelling is dropped, and both say `int` — with and without a reference, which `auto` then
/// removes. A spelling that still holds a template-id after substitution (`variant_alternative_t<int, …>`) names a trait this
/// cannot evaluate, so it is **dropped** rather than compared: it would disagree with every concrete answer for a reason that
/// is not about the type. A set that still disagrees answers `None` — choosing between them is overload *ranking*, which this
/// layer does not do.
pub(crate) fn the_return_the_overloads_agree_on(
    index: &ProjectIndex,
    path: &Path,
    names: &[String],
    written_arguments: &[ComputedType],
    argument_types: &[ComputedType],
    how_many_arguments: usize,
    memo: &TypeMemo,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    depth: usize,
) -> Option<String> {
    for name in names {
        let Known::Yes(found) = index.definitions(name, path) else {
            continue;
        };
        let mut agreed: Option<String> = None;
        let mut any = false;
        for candidate in found.found.iter().filter(|declaration| {
            index
                .definition_fact(declaration)
                .is_some_and(|fact| fact.kind == DeclKind::Function)
        }) {
            let Some(candidate_fact) = index.definition_fact(candidate) else {
                continue;
            };
            // **A deleted function is not a candidate** — [dcl.fct.def.delete]: it participates in overload resolution
            // only to make the call ill-formed. `std::make_unique` declares
            // `template <class T, class... Args> void make_unique(Args&&...) = delete;` to stop `make_unique<T[]>(…)`,
            // and keeping it made the set disagree with the two real overloads around it.
            if candidate_fact.modifiers.contains(DeclModifiers::DELETED) {
                continue;
            }
            // **A function the summary has no return type for may still have one in its body.** The summary types a
            // `return` expression syntactically, where a call cannot be resolved — so `auto make() { return
            // make_thing(); }` and `auto field(W w) { return w.member; }` have no `returns` at all, and every call to
            // them was untyped. Here the declaring file's own view and scopes are in reach, so the expression is
            // typed with the machinery a use in that file gets. See [`the_return_the_body_gives_back`].
            let written: String = match index.returns_spelling_of(candidate_fact) {
                Some(written) => written.to_string(),
                None => match the_return_the_body_gives_back(
                    memo, index, declaring, scopes, root, path, depth, candidate,
                ) {
                    Some(written) => written,
                    None => continue,
                },
            };
            // **The declaration's parameters, structurally** — or `None` when this reading recorded no list at all
            // (a declaration the fact layer could not reach), which is the one answer that has no vote. The *presence*
            // of the list is the display field's job; its **content** is resolved as types.
            let file = index.definition_path(candidate).unwrap_or(path);
            let parameters = candidate_fact
                .parameter_list()
                .is_some()
                .then(|| index.parameter_types_of(file, candidate_fact));
            // **The list-level `...` is the fact's bit, and a pack is a parameter's.** A candidate accepts a variable
            // number of arguments for either reason, so the two are combined here rather than at the ranking, which
            // takes one flag: `void f(int, ...)` writes the first, `void f(T... rest)` the second.
            let list = index.parameter_facts_of(file, candidate_fact);
            let variadic =
                candidate_fact.variadic_parameters || list.iter().any(|parameter| parameter.pack);
            if !a_candidate_that_can_be_called_this_way(
                parameters.as_deref(),
                variadic,
                argument_types,
                how_many_arguments,
            ) {
                continue;
            }
            let substituted = if written_arguments.is_empty()
                || candidate_fact.parameters().is_empty()
            {
                written.clone()
            } else {
                let arguments: Vec<String> = written_arguments
                    .iter()
                    .map(|one| one.to_string())
                    .collect();
                sema::types::substituted_spelling(&written, candidate_fact.parameters(), &arguments)
            };
            // **A spelling that still names one of the candidate's own parameters could not be substituted** —
            // `variant_alternative_t<int, variant<_Types...>>` keeps `_Types` — and comparing it with a concrete
            // answer would make every set holding such an overload disagree for a reason that is not about the type.
            let still_unsubstituted = candidate_fact
                .parameters()
                .iter()
                .any(|parameter| !parameter.is_empty() && substituted.contains(parameter.as_str()));
            if still_unsubstituted {
                continue;
            }
            let read_as_auto_reads_it = read_the_way_auto_does(&substituted);
            if read_as_auto_reads_it.is_empty() {
                continue;
            }
            any = true;
            match &agreed {
                None => agreed = Some(read_as_auto_reads_it),
                Some(previous) if *previous == read_as_auto_reads_it => {}
                Some(_) => return None,
            }
        }
        if any && agreed.is_some() {
            return agreed;
        }
    }
    None
}

/// **Can a call with this many arguments, of these types, reach this candidate?**
///
/// Arity first — a **parameter pack** accepts any count from its position on — and then each parameter in turn, when the
/// arguments could be typed at all. A call that wrote its template arguments (`std::get<int>(either)`) has no
/// `argument_types` to compare, and its arity is still known: the counts are checked, the conversions are not.
///
/// `parameters` are the declaration's **structured** types and `variadic` is the list-level `...`; a declaration with
/// no recorded list has no vote. The conversion question takes the parameter structurally (no spelling, no parse) and
/// answers the C record rule only from the type's own tag; the caller passes no language, so that rule does not apply
/// here.
pub(crate) fn a_candidate_that_can_be_called_this_way(
    parameters: Option<&[ComputedType]>,
    variadic: bool,
    argument_types: &[ComputedType],
    how_many_arguments: usize,
) -> bool {
    // **A declaration with nothing recorded has no vote.** It cannot be refused either, so it is skipped rather
    // than kept: `std::make_unique` has a `void`-returning declaration with no parameter list recorded, and keeping
    // it made every set holding such a declaration disagree with the concrete answers around it.
    let Some(parameters) = parameters else {
        return false;
    };
    // **A pack is recognised from the declaration's own flag**, because the element type is what the list holds: a
    // pack accepts any count from its position on.
    let a_pack = variadic;
    if a_pack {
        let fixed = parameters.len().saturating_sub(1);
        if how_many_arguments < fixed {
            return false;
        }
    } else if parameters.len() != how_many_arguments {
        return false;
    }
    if argument_types.len() != how_many_arguments {
        // The arguments could not be typed (the call wrote its template arguments instead), and the counts are all there
        // is to check.
        return true;
    }
    parameters
        .iter()
        .zip(argument_types)
        .all(|(parameter, argument)| {
            // **The parameter is a `ComputedType` already** — the declaration layer lowered it from its parameter node
            // and the fact resolved it structurally. Nothing here parses, and the conversion question takes the value.
            let target = parameter;
            !sema::convert::conversion_to(argument, target, None, |_| None).is_refused()
        })
}

/// **The type `auto` would give this spelling** — no top-level reference and no `const`, which is what `auto x = f();` keeps.
pub(crate) fn read_the_way_auto_does(written: &str) -> String {
    let mut spelling = written.trim();
    while let Some(rest) = spelling.strip_prefix("const ") {
        spelling = rest.trim();
    }
    while let Some(rest) = spelling.strip_suffix('&') {
        spelling = rest.trim();
    }
    spelling.to_string()
}

/// The types a callee's own `<…>` names, when it wrote one.
///
/// An empty list is what both "no argument list" and "an argument list this could not read" give, and the caller's
/// only use for it is a positional substitution — substituting nothing is what it already does when there is nothing
/// to substitute, so the two need not be told apart.
/// **The iterator type an iterator-producing member call yields** — `v.begin()`, `m.find(k)`,
/// `m.lower_bound(k)`.
///
/// The spelling is the container's own `iterator` alias (`std::vector<int>::iterator`), built from the object's
/// written spelling and its constness: `begin`/`find` on a const object name `const_iterator`, `cbegin` always does,
/// and the reverse members name `reverse_iterator`/`const_reverse_iterator`. The type is left as one name because the
/// standard library's iterator classes are not something this layer instantiates; what consumes it — `*it`, `it->x`,
/// the inlay hint — recovers the element with [`deductions::element_of_an_iterator_type`].
///
/// `None` for every other call, and for a range whose element this layer cannot name: a custom `begin()` still falls
/// through to its declaration's return type, which is the honest answer when no alias is known.
pub(crate) fn iterator_type(
    memo: &TypeMemo,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    callee: &CppSyntaxNode,
) -> Option<Known<(ComputedType, PathBuf)>> {
    let member = sema::resolve::member_access_at(root, end_of_the_written_name(callee))?;
    if !matches!(
        member.member.as_str(),
        "begin"
            | "cbegin"
            | "rbegin"
            | "crbegin"
            | "end"
            | "cend"
            | "rend"
            | "crend"
            | "find"
            | "lower_bound"
            | "upper_bound"
    ) {
        return None;
    }

    let Known::Yes((object, file)) = type_of_expression_memoed(
        memo,
        memo.shapes(),
        index,
        declaring,
        scopes,
        root,
        path,
        &member.object,
        0,
    ) else {
        return None;
    };

    // A shape whose element this layer knows is one whose iterator alias it can name. This also keeps the rule out
    // of `std::initializer_list` (whose `begin()` is a raw `const T*`).
    range_element_of(&object)?;
    let plain = object.class_name()?.rsplit("::").next().unwrap_or_default();
    if plain == "initializer_list" {
        return None;
    }

    let base = container_spelling(&object)?;
    let suffix = match member.member.as_str() {
        "cbegin" | "cend" => "const_iterator",
        "crbegin" | "crend" => "const_reverse_iterator",
        "rbegin" | "rend" => {
            if object.is_const() {
                "const_reverse_iterator"
            } else {
                "reverse_iterator"
            }
        }
        _ => {
            if object.is_const() {
                "const_iterator"
            } else {
                "iterator"
            }
        }
    };
    Some(Known::Yes((
        ComputedType::named(format!("{base}::{suffix}"), Vec::new()),
        file,
    )))
}

/// **The container spelling an iterator alias hangs off** — `std::vector<int>` from `std::vector<int>`.
fn container_spelling(object: &ComputedType) -> Option<String> {
    let name = object.class_name()?;
    let arguments = object.arguments();
    if arguments.is_empty() {
        return Some(name.to_string());
    }
    Some(format!(
        "{name}<{}>",
        arguments
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

pub(crate) fn written_template_arguments(callee: &CppSyntaxNode) -> Vec<ComputedType> {
    let Some(list) = callee
        .descendants()
        .find(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::TemplateArgumentList)
    else {
        return Vec::new();
    };

    sema::types::read_template_arguments(&list)
}

/// **The scope a bare class name was declared in**, as `scope::name`, from the index.
///
/// The companion of the note in [`member_fact`]: a member query arrives with the spelling the *use* wrote, and an
/// unqualified one names a class whose declaration is filed under a scope the use did not spell out. This is the
/// step that recovers it — by bare name, over the files visible from `from`, taking the first declaration that has
/// a scope at all.
///
/// `None` when nothing declares the name, or when the only declaration has no scope (a class at file scope is
/// already spelled correctly, and qualifying it would look for `::Widget`).
pub(crate) fn qualified_from_the_index(
    index: &ProjectIndex,
    from: &Path,
    class: &str,
) -> Option<String> {
    // **A spelling that already writes its namespace is the index's own.** Qualifying it again produced
    // `std::std::unique_ptr` — measured on `classes.cpp`'s `clone->describe()`, whose receiver is already
    // `std::unique_ptr<Base>` — and every member query after it was about a class nothing declares.
    if class.contains("::") {
        return None;
    }
    // **A *type* called that, not the first thing called that.** `files_declaring` is a name lookup, and a class's
    // name is also its constructors': `std::shared_ptr` has a dozen facts named `shared_ptr` whose scope is
    // `std::shared_ptr` itself — qualifying from one of those gives `std::shared_ptr::shared_ptr`, a class nothing
    // declares, and every member query after it answers nothing. Measured: this function is what turned
    // `shared_ptr<Resource>` into a class with **0 members** while `std::shared_ptr<Resource>` answered **39**, and
    // the hover on `locked->identifier()` said "has no member" because of it. The question here is a *class* spelling,
    // so the declaration has to be the class.
    let declared = index.files_declaring(class, from);
    let found = declared
        .into_iter()
        .find(|declared| declared.fact.kind == DeclKind::Type)?;
    let scope = found.fact.scope.as_deref()?;
    (!scope.is_empty()).then(|| format!("{scope}::{class}"))
}

/// The declaration a **callee expression** names — `make` in `make()`, `fac.build` in `fac.build()`.
///
/// The two lookups a call needs, in one place: a member access goes through the member lookup (the object's type,
/// then the member in it), everything else through the name lookup. The callers differ only in what they then ask
/// of the declaration — [`type_of_a_call`] wants what a call of it *has*, a parameter hint wants the parameters
/// it declares — and neither is a reason for a second copy of the resolution.
///
/// `written` is the **call's** spelling rather than the callee's, and it is what the `Unknown` answers carry: a
/// consumer reporting "not known" should name the code the user wrote, not the half of it the lookup started at.
pub(crate) fn declaration_of_a_callee(
    memo: &TypeMemo,
    shapes: &sema::declarations::ShapeTable,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    callee: &CppSyntaxNode,
    written: &str,
) -> Known<NamedDeclaration> {
    // A member call: the object's type, then the member's declaration.
    if let Some(access) = sema::resolve::member_access_of(callee) {
        let object = match type_of_expression_memoed(
            memo,
            shapes,
            index,
            declaring,
            scopes,
            root,
            path,
            &access.object,
            0,
        ) {
            Known::Yes((type_of, _)) => type_of,
            Known::Unknown(reason) => return Known::Unknown(reason),
            Known::No => return Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
        };

        // **The class the arrow reaches, not the object's own class.** `lineIndex->GetTotalLine()` on a
        // `std::shared_ptr<LineIndex>` asks `LineIndex` for `GetTotalLine`; asking the smart pointer itself answered
        // `Unknown(NotDeclaredHere("std::shared_ptr::GetTotalLine"))` — measured on a real project, and the reason a
        // hover on `auto totalLine = lineIndex->GetTotalLine();` said the type "could not be typed". One
        // implementation of the rule: [`crate::completion::the_class_after_the_operator`], which pointer
        // completion has used since the smart pointers landed.
        let class = if access.arrow
            && let Some((reached, _)) =
                completion::the_class_after_the_operator(index, scopes, root, path, &object, true)
        {
            reached
        } else {
            let Some(own) = member_access_class(&object) else {
                return Known::Unknown(UnknownReason::UnknownType(Box::from(object.to_string())));
            };
            own
        };
        // The class and the arguments **together**, which is the step this caller used to do half of: it paired
        // the class's parameters with the arguments the *use* wrote, and a use that wrote none (`std::string`)
        // therefore had none — while the same question asked of the same object from `type_of_expression` had
        // `char&`. One question, one reader.
        let (class, arguments) =
            member_access_class_and_arguments(shapes, index, scopes, root, path, &class, &object);
        let bindings = member_bindings(shapes, index, scopes, root, path, &class, &arguments);

        // The arguments as **spellings**, for the pattern rule — see [`direct_member`].
        let written_arguments: Vec<String> = arguments
            .iter()
            .map(|argument| argument.to_string())
            .collect();
        // **The arguments choose among a member's overloads**, the same ranking a free function's call goes through
        // below. `struct S { int get(int); double get(const char*); };` — `s.get("z")` answered `int`, the first
        // declaration, because a member lookup's rule is "a jump takes the first" and a call is not a jump. The
        // candidates come from [`member_candidates`] (one posting query for the name), and the ranking is
        // [`the_one_the_arguments_select`], which is the one `std::format`'s overloads already go through.
        //
        // **The overload count is asked first, and the argument types second.** Typing the arguments is a walk of
        // each of them, and a name with one declaration — most names — has nothing to rank: the query is over as soon
        // as the postings say so.
        let declared = member_candidates(
            shapes,
            index,
            scopes,
            root,
            path,
            &class,
            &access.member,
            Some(&written_arguments),
        );
        // **A `const` object can only call a `const` member**: a candidate it could not call is not a candidate.
        // Each survivor arrived with its parameters resolved — from the arena that issued its fact, or from the view
        // that synthesized it — so the ranking is handed structures rather than the declaration's spelling.
        let callable: Vec<CandidateDeclaration> = declared
            .into_iter()
            .filter(|candidate| {
                !object.is_const() || candidate.fact.modifiers.contains(DeclModifiers::CONST)
            })
            .collect();
        if callable.len() > 1
            && let Some(call) = the_call_around(callee)
            && let Some(types) =
                the_types_of_the_arguments(memo, index, declaring, scopes, root, path, &call)
            && let Some(chosen) = the_one_the_arguments_select(&types, &callable, &[])
            && let Some(candidate) = callable.get(chosen)
        {
            return Known::Yes(NamedDeclaration::Indexed(
                candidate.fact.clone(),
                candidate.file.clone(),
                bindings,
            ));
        }
        return match member_fact(
            shapes,
            index,
            scopes,
            root,
            path,
            &class,
            &access.member,
            Some(&written_arguments),
        ) {
            Known::Yes((fact, file)) => Known::Yes(NamedDeclaration::Indexed(fact, file, bindings)),
            Known::Unknown(reason) => Known::Unknown(reason),
            Known::No => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
        };
    }

    // Everything else is a name — `make()`, `Widget()`, `ns::make()` — and the name lookup is the one every other
    // **Several declarations of this name in this file, and a call that selects one of them.** `definition_at` answers
    // the *first* declaration of a name in one scope — the rule for a name, documented beside it — and for a call that
    // is wrong: `std::format("x {}", 1)` and `std::format(L"x {}", 1)` reach different overloads of one name, and only
    // the arguments say which. Both halves (this one and the index's, below) go through the same ranking.
    if let Some(call) = the_call_around(callee)
        && let Known::Yes(bindings) =
            sema::resolve::definitions_at(scopes, root, end_of_the_written_name(callee))
        && bindings.len() > 1
        && let Some(types) =
            the_types_of_the_arguments(memo, index, declaring, scopes, root, path, &call)
    {
        // **The candidates are this buffer's own binding facts**, so their parameter lists are the ones the synthesizer
        // returned beside the fact — no summary owns them and no store was written for them. They are handed to the
        // ranking directly, `ComputedType`s from the same structural lowering every other fact gets.
        let candidates: Vec<CandidateDeclaration> = bindings
            .iter()
            .map(|binding| {
                let synthesized = fact_from_binding_with(
                    &sema::declarations::shapes_from(shapes, root),
                    root,
                    "",
                    binding,
                );
                CandidateDeclaration::with_parameters(
                    path,
                    synthesized.fact,
                    &synthesized.parameters,
                    index,
                )
            })
            .collect();
        let explicit_arguments: Vec<ComputedType> = call
            .children()
            .next()
            .map(|callee| written_template_arguments(&callee))
            .unwrap_or_default()
            .to_vec();
        if let Some(chosen) = the_one_the_arguments_select(&types, &candidates, &explicit_arguments)
            && let Some(binding) = bindings.get(chosen)
        {
            return Known::Yes(NamedDeclaration::Here(binding.clone()));
        }
    }

    // **C++'s unqualified member lookup, asked where the language puts it.**
    //
    // Inside a member function a name is looked up in the class and its bases **before** the enclosing namespaces —
    // `shared_from_this()` in a class deriving `std::enable_shared_from_this<Node>` is
    // `std::enable_shared_from_this<Node>::shared_from_this`, which no scope in the file declares. It has to come before
    // the index-wide name query, because that query resolves the base's declaration in its own header and answers the
    // **written** fact (`T *`), while the member list substitutes the class's arguments through it (`Node *`).
    //
    // Two conditions keep this from taking an answer that was already better: the file's own scopes must answer
    // **nothing** (a local variable, or a member declared here, keeps the scope tree's answer), and the class's member
    // must be finished (a member of a template base whose arguments the member list could not read is refused).
    if matches!(
        sema::resolve::definition_at(scopes, root, end_of_the_written_name(callee)),
        Known::No | Known::Unknown(UnknownReason::NotDeclaredHere(_))
    ) && let Some(member) =
        a_member_row_of_the_enclosing_class(index, scopes, root, path, callee, true)
        && let (Some(fact), Some(file)) = (
            index.member_display_fact(&member),
            index.member_path(&member).map(Path::to_path_buf),
        )
    {
        return Known::Yes(NamedDeclaration::Indexed(
            fact,
            file,
            TypeBindings::new(Vec::new(), Vec::new()),
        ));
    }

    // **A callee written as a template-id names the function before its `<`.** `make_sized<3>()` is a call of
    // `make_sized`, and the written arguments are read by `type_of_a_call`, which passes them to `what_a_call_has` for
    // substitution — but the name query was asked about `make_sized<3>`, which is no declaration's name, so the call had
    // no type at all (measured: `make_sized<3>().size()` reported the type as unknown while `std::array<int, 3>`'s members
    // were listable). The retry is one index query, and only when the ordinary lookup found nothing.
    let known = declaration_of_expression(index, scopes, root, path, callee);
    let known = match &known {
        Known::No
        | Known::Unknown(UnknownReason::NotDeclaredHere(_))
        | Known::Unknown(UnknownReason::Ambiguous(_)) => {
            match the_name_before_its_template_arguments(callee) {
                // **The scope tree first, by offset.** It is the reader that resolves a namespaced name —
                // `test_cpp::make_sized` is not reachable by `index.definition("make_sized")` — and it places the name
                // whose template-id the file wrote.
                Some(bare) => {
                    let start = usize::from(callee.text_range().start());
                    match sema::resolve::definition_at(scopes, root, start + bare.len()) {
                        Known::Yes(binding) => Known::Yes(NamedDeclaration::Here(binding)),
                        _ => match index.definition(&bare, path) {
                            Known::Yes(found) => Known::Yes(match index.definition_parts(&found) {
                                Some((fact, file)) => NamedDeclaration::Indexed(
                                    fact.clone(),
                                    file.to_path_buf(),
                                    TypeBindings::new(Vec::new(), Vec::new()),
                                ),
                                None => {
                                    return Known::Unknown(UnknownReason::NotDeclaredHere(
                                        Box::from(bare),
                                    ));
                                }
                            }),
                            Known::Unknown(reason) => Known::Unknown(reason),
                            Known::No => Known::No,
                        },
                    }
                }
                // **Nothing was retried, so nothing is replaced.** An `Ambiguous` name stays ambiguous: the call's own
                // arguments are what picks one, and that question is asked below.
                None => known,
            }
        }
        _ => known,
    };

    // **A compiler builtin has no ordinary project declaration.** It is an implicit prelude, not an `#include`
    // the graph can see. Consult the vendor header catalog only after the real scope/index lookup has failed, so a
    // declaration the program writes still wins. Exact identifier spelling is intentional: `ns::__builtin_clz`
    // is an ordinary qualified name and must not acquire the compiler builtin's meaning.
    if matches!(
        &known,
        Known::No
            | Known::Unknown(UnknownReason::NotDeclaredHere(_) | UnknownReason::UnknownType(_))
    ) {
        let written = callee.text().to_string();
        let written = written.trim();
        let is_one_identifier = !written.is_empty()
            && written.chars().enumerate().all(|(at, character)| {
                character == '_'
                    || character.is_alphanumeric()
                        && (at > 0 || character.is_alphabetic() || character == '_')
            });
        let argument_count = the_call_around(callee).map(|call| {
            sema::call_syntax::arguments_of(&call)
                .unwrap_or_default()
                .len()
        });
        if is_one_identifier && let Some(builtin) = index.compiler_builtin(written, argument_count)
        {
            return Known::Yes(NamedDeclaration::Builtin(builtin));
        }
    }

    // **A name with several declarations, and a call that selects one of them.** `std::format("…", value)` is four
    // overloads — narrow and wide, with and without a locale — and the name lookup is right to refuse to pick. What
    // was missing is that the *call* is the tie-breaker: the arguments' types are exactly what a compiler uses, and
    // the ranking for them already exists (it is what the signature popup and the hover's `→` marker use). Without
    // this, `auto enenn = std::format(…)` had no initializer type and therefore no type at all.
    let Known::Unknown(UnknownReason::Ambiguous(name)) = &known else {
        return known;
    };
    // **The call this callee belongs to, however many expression nodes sit between them** — `std::format` parses as
    // a name inside the call, and a member callee as a member access inside it, so the search is up the parents
    // rather than one `parent()`.
    let Some(call) = the_call_around(callee) else {
        return known;
    };
    match the_declaration_the_arguments_pick(
        memo,
        index,
        declaring,
        scopes,
        root,
        path,
        &call,
        name.as_ref(),
    ) {
        Some((fact, file)) => Known::Yes(NamedDeclaration::Indexed(
            fact,
            file,
            TypeBindings::default(),
        )),
        None => known,
    }
}

/// Where a call's callee is declared — what a parameter hint is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Callee {
    /// The file the declaration is written in.
    pub file: PathBuf,
    /// The offset of the declared **name** in that file.
    pub name_offset: usize,
    /// **The declaration's parameter list as the index already holds it**, parentheses included — the fallback a
    /// signature popup uses when that file has no *rendering* to read the list out of.
    ///
    /// The two are not the same source: `name_offset` is an offset into the file's **cooked rendering**, so a caller
    /// that has only the file's own text cannot read a parameter list at it — and a query may not build a rendering
    /// (65–190 ms for a standard-library header). Measured on a real C++23 module project: `math::add(` answered
    /// **no signatures at all** on the first request and only after a second `(` had queued and built the interface
    /// unit's rendering — which is what "the signature popup almost never appears" looks like from the outside.
    ///
    /// `None` for a declaration whose fact was built before the field existed — the popup then says nothing, which
    /// is the old behaviour rather than a wrong label.
    pub parameters: Option<String>,
}

/// **Every declaration a call's callee names** — one for an ordinary function, all of them for an overload set.
///
/// [`callee_of_a_call`] is the singular question ("where is *the* function this calls") and it is the right one for
/// a parameter *hint*, which labels one declaration's parameters. It is the wrong one for signature help: a call to
/// an overloaded function has several answers, the protocol's `SignatureHelp` carries a **list**, and declining with
/// `Ambiguous` — which is what this analysis did — leaves a reader typing `std::format(` with nothing at all.
/// Measured on the project this was written against: `std::format` is four overloads, so the popup was empty.
///
/// # What is plural, and what is not
///
/// A **name** goes through the plural lookup ([`ProjectIndex::definitions`]), which is the query that exists for
/// exactly this: it answers with every declaration of the name the cursor can see, in file order, each carrying the
/// fact — including the parameter list, which is what a signature is rendered from.
///
/// A **member call** (`s.push_back(`) goes through [`members_of`], the class's whole member list, filtered by the
/// name written — **bases included**, which is what a member call needs and what `direct_member` alone does not
/// give: `std::string::push_back` is two overloads, and a class that inherits an overloaded member inherits all of
/// it. The object's type is worked out exactly as the singular path works it out, because that is the question the
/// two share.
pub(crate) fn callees_of_a_call(
    memo: &TypeMemo,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    call: &CppSyntaxNode,
) -> Known<Vec<Callee>> {
    let written = call.text().to_string();
    let written = written.trim();

    let Some(callee) = call.children().next() else {
        return Known::Unknown(UnknownReason::UnknownType(Box::from(written)));
    };

    if let Some(access) = sema::resolve::member_access_of(&callee) {
        let members = member_callees(memo, index, declaring, scopes, root, path, &access);

        // A member whose set could not be listed — the object's type is unknown, the class is not declared
        // anywhere the index can see — falls back to the singular path, which reports *why* rather than an empty
        // list. An empty list and an unanswerable question are different answers.
        return match members {
            Known::Yes(found) if !found.is_empty() => Known::Yes(found),
            other => match other {
                Known::Unknown(reason) => Known::Unknown(reason),
                _ => match callee_of_a_call(
                    memo,
                    memo.shapes(),
                    index,
                    declaring,
                    scopes,
                    root,
                    path,
                    call,
                ) {
                    Known::Yes(one) => Known::Yes(vec![one]),
                    Known::Unknown(reason) => Known::Unknown(reason),
                    Known::No => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
                },
            },
        };
    }

    // Everything else is a name — `make`, `ns::make`, `std::format`. The qualified spelling a name resolves to is
    // what the index is asked about, and it is the answer's *failure* shapes that carry it: a name this file cannot
    // place is either absent from the index or declared there more than once, and both are questions for the plural
    // lookup.
    let offset = end_of_the_written_name(&callee);

    match sema::resolve::definitions_at(scopes, root, offset) {
        // Declared in this buffer: every overload of it, and the file being edited is where they are. **All** of
        // them, which is the whole point of this function: `void scale(int); double scale(double, int);` in one
        // file is one name with two declarations in one scope, and a signature list that showed one of them would
        // be the old behaviour with extra steps.
        Known::Yes(bindings) if !bindings.is_empty() => Known::Yes(
            bindings
                .iter()
                .map(|binding| Callee {
                    file: path.to_path_buf(),
                    name_offset: binding.name_range.start_offset,
                    // The buffer is parsed in front of the caller, so its own list is read from the tree — the
                    // fallback exists for a declaration in a file nobody has cooked.
                    parameters: None,
                })
                .collect(),
        ),
        Known::Yes(_) => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
        Known::Unknown(UnknownReason::NotDeclaredHere(name))
        | Known::Unknown(UnknownReason::Ambiguous(name)) => match index.definitions(&name, path) {
            Known::Yes(found) => Known::Yes(
                found
                    .found
                    .iter()
                    .filter_map(|declaration| {
                        let (fact, file) = index.definition_parts(declaration)?;
                        Some(Callee {
                            file: file.to_path_buf(),
                            name_offset: fact.name_range.start_offset,
                            parameters: fact.parameter_list().map(str::to_string),
                        })
                    })
                    .collect(),
            ),
            Known::Unknown(reason) => Known::Unknown(reason),
            Known::No => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
        },
        Known::Unknown(reason) => Known::Unknown(reason),
        Known::No => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
    }
}

/// **The `CallExpr` a callee belongs to**, looking up the parents a few levels — see its first caller.
pub(crate) fn the_call_around(callee: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    let mut node = callee.parent();
    for _ in 0..4 {
        let inner = node?;
        if CppSyntaxKind::from(inner.kind()) == CppSyntaxKind::CallExpr {
            return Some(inner);
        }
        node = inner.parent();
    }
    None
}
/// **Which declaration a call's own arguments select**, when the callee's name has more than one.
///
/// The engine used to stop at "several declarations" for a free function, and that is where `auto enenn =
/// std::format(FULL_NAME_FORMAT, myName.getFullName(0));` lost its type: `std::format` has four overloads visible from
/// that file (narrow and wide, with and without a locale) and nothing chose between them, so `auto` had no initializer
/// type to deduce from. The ranking machinery already existed — it is what the signature popup and the hover's `→`
/// marker use ([`crate::sema::overload::choose`]) — and what was missing was asking it here.
///
/// This is the **index** half: the declarations are in other files and the name is qualified. The same-file half is in
/// [`declaration_of_a_callee`], which has bindings rather than facts, and both go through
/// [`the_one_the_arguments_select`] so that the two decide alike.
pub(crate) fn the_declaration_the_arguments_pick(
    memo: &TypeMemo,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    call: &CppSyntaxNode,
    name: &str,
) -> Option<(DeclFact, PathBuf)> {
    // **The spelling a call writes is not the spelling the index stores.** `std::make_unique<Resource>(1)` carries its
    // template arguments in the name the ambiguity reports, and `definitions("std::make_unique<Resource>")` finds
    // nothing — measured — so the selection never ran at all. The arguments are the call's, not the declaration's name.
    let name = the_name_without_its_arguments(name);
    let Known::Yes(definitions) = index.definitions(name, path) else {
        return None;
    };
    if definitions.found.len() < 2 {
        return None;
    }
    let candidates: Vec<CandidateDeclaration> = definitions
        .found
        .iter()
        .filter_map(|definition| {
            let (fact, file) = index.definition_parts(definition)?;
            Some(CandidateDeclaration::resolved(index, file, fact))
        })
        .collect();
    let types = the_types_of_the_arguments(memo, index, declaring, scopes, root, path, call)?;
    let explicit_arguments: Vec<ComputedType> = call
        .children()
        .next()
        .map(|callee| written_template_arguments(&callee))
        .unwrap_or_default()
        .to_vec();
    let chosen = the_one_the_arguments_select(&types, &candidates, &explicit_arguments)?;
    let candidate = candidates.get(chosen)?;
    Some((candidate.fact.clone(), candidate.file.clone()))
}

/// **A call's callee without the template arguments the call wrote** — the spelling the index keys a name on.
///
/// `std::make_unique<Resource>` → `std::make_unique`, and `A<B<C>>::f` stays whole: the arguments are stripped only
/// when the first `<`'s matching `>` is the **last** character, which is exactly the shape a call's argument list
/// leaves. Anything else is part of the name (`A<B<C>>::f` has a `::` after its arguments), and cutting there would
/// name a different entity.
pub(crate) fn the_name_without_its_arguments(written: &str) -> &str {
    let Some(open) = written.find('<') else {
        return written;
    };
    let mut depth = 0i32;
    for (at, character) in written[open..].char_indices() {
        match character {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    let close = open + at;
                    return if close + character.len_utf8() == written.len() {
                        &written[..open]
                    } else {
                        written
                    };
                }
            }
            _ => {}
        }
    }
    written
}
/// **The types of a call's arguments**, as the computation layer works on them — `Unknown` for an argument whose type
/// the engine cannot read. The engine's answer is a `ComputedType`; this converts the representation and parses nothing.
pub(crate) fn the_types_of_the_arguments(
    memo: &TypeMemo,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    call: &CppSyntaxNode,
) -> Option<Vec<Known<ComputedType>>> {
    let arguments = sema::call_syntax::arguments_of(call)?;
    Some(
        arguments
            .iter()
            .map(|argument| {
                match type_of_expression_memoed(
                    memo,
                    memo.shapes(),
                    index,
                    declaring,
                    scopes,
                    root,
                    path,
                    argument,
                    0,
                ) {
                    Known::Yes((type_of, _)) => Known::Yes(type_of),
                    Known::No => Known::No,
                    Known::Unknown(reason) => Known::Unknown(reason),
                }
            })
            .collect(),
    )
}

/// **A declaration an overload ranking compares**, with its parameters already resolved.
///
/// A resolver that took only `(DeclFact, PathBuf)` had to resolve each candidate's parameters itself, through the
/// index — which cannot answer for a fact built from a buffer's own scopes (its list is in the synthetic arena, not in
/// a summary). The caller that holds that fact has the parameter list in hand
/// ([`crate::index::project::SynthesizedFact`]), so it hands the resolved value over with the rest.
#[derive(Clone)]
pub(crate) struct CandidateDeclaration {
    pub(crate) fact: DeclFact,
    pub(crate) file: PathBuf,
    pub(crate) parameters: sema::overload::DeclaredParameters,
}

impl CandidateDeclaration {
    /// **A candidate whose parameters the index can resolve** — the ordinary case: a declaration a summary or a
    /// cooked reading filed.
    pub(crate) fn resolved(index: &ProjectIndex, file: &Path, fact: &DeclFact) -> Self {
        // **The list-level `...` comes from the fact, and a pack from its parameters** — the two syntaxes that make a
        // callee accept a variable number of arguments, combined into the one flag the ranking takes. See
        // [`DeclFact::variadic_parameters`].
        let facts = index.parameter_facts_of(file, fact);
        let variadic = fact.variadic_parameters || facts.iter().any(|parameter| parameter.pack);
        let types = facts
            .iter()
            .filter_map(|parameter| index.parameter_type(parameter))
            .collect();
        CandidateDeclaration {
            fact: fact.clone(),
            file: file.to_path_buf(),
            parameters: sema::overload::DeclaredParameters::new(types, variadic),
        }
    }

    /// **A candidate whose parameters the caller already has** — a fact built from a view, whose list no store owns.
    pub(crate) fn with_parameters(
        file: &Path,
        fact: DeclFact,
        parameters: &[index::params::ParameterFact],
        index: &ProjectIndex,
    ) -> Self {
        let types = parameters
            .iter()
            .filter_map(|parameter| index.parameter_type(parameter))
            .collect();
        let variadic =
            fact.variadic_parameters || parameters.iter().any(|parameter| parameter.pack);
        CandidateDeclaration {
            fact,
            file: file.to_path_buf(),
            parameters: sema::overload::DeclaredParameters::new(types, variadic),
        }
    }
}

/// **Which of these declarations the arguments select**, as an index into `candidates`.
///
/// # The tie the ranker leaves, and the one it is allowed to break
///
/// `std::format`'s narrow and wide overloads are spelled `format(const format_string<_Types...> _Fmt, _Types&&...
/// _Args)` and the same with `wformat_string`; against a call's arguments the ranker answers `Ambiguous`, because the
/// character width of the format string is a property of the *class* those parameters have, not of their spelling. The
/// tie-break here is the one a reader makes: **the argument's character width selects the family** — a narrow string
/// cannot construct a `wformat_string` and a wide one cannot construct a `format_string` — so when exactly one
/// candidate's *first* parameter is written for the width the call writes, that candidate is the answer. If several
/// are (or none is definite), the tie stands and the caller keeps its `Ambiguous`: a tie between two candidates of the
/// same width is a real one.
pub(crate) fn the_one_the_arguments_select(
    types: &[Known<ComputedType>],
    candidates: &[CandidateDeclaration],
    explicit_arguments: &[ComputedType],
) -> Option<usize> {
    // **A deleted declaration cannot be the meaning of a call this layer reports.** `std::make_unique` has a third
    // overload `= delete`d so that arrays are rejected ([memory.syn]); it ties with the real one on every argument, and
    // keeping it in the running is what made `auto unique = std::make_unique<Resource>(1);` ambiguous and left the
    // variable with no type. `usable` holds the original indices, in the order the ranking sees them.
    let usable: Vec<usize> = (0..candidates.len())
        .filter(|at| {
            !candidates[*at]
                .fact
                .modifiers
                .contains(DeclModifiers::DELETED)
        })
        .collect();
    if usable.is_empty() {
        // Every candidate is deleted: the call is ill-formed whichever one it means, and "no answer" is the honest
        // report of that.
        return None;
    }
    let built: Vec<sema::overload::Candidate> = usable
        .iter()
        .enumerate()
        .map(|(at, &candidate_at)| {
            let candidate = &candidates[candidate_at];
            // **The declaration's parameters as structures**, handed over by the caller: a summary's fact resolved
            // them through the one store, a view fact carries its own. Nothing here parses a parameter list.
            let declared = candidate.parameters.types.clone();
            let variadic = candidate.parameters.variadic;
            let names: Vec<String> = candidate
                .fact
                .parameters()
                .iter()
                .map(ToString::to_string)
                .collect();
            let declared_for_ordering = declared.clone();
            // **The deduction starts from what the call wrote.** `std::make_unique<Resource>(1)` states `_Tp` as
            // `Resource`; without that seed the candidate's every parameter stayed unbound and it ranked `Unranked`.
            let substituted = match sema::deduction::deduce_with_written(
                &names,
                &declared,
                types,
                explicit_arguments,
            ) {
                Some(deduced) => (
                    declared
                        .iter()
                        .map(|type_of| sema::deduction::substituted(type_of, &names, &deduced))
                        .collect::<Vec<_>>(),
                    true,
                ),
                None => (declared, !names.is_empty()),
            };
            let candidate = sema::overload::Candidate::new(
                substituted.0,
                variadic,
                format!("declaration {at}"),
            );
            if substituted.1 {
                candidate.with_declaration(declared_for_ordering, names)
            } else {
                candidate
            }
        })
        .collect();

    let choice = sema::overload::choose(types, &built);

    match choice {
        // The rank is a position in `built`, which is `usable`'s order — the original index is what the caller wants.
        sema::overload::Choice::One(at) => usable.get(at).copied(),
        sema::overload::Choice::Ambiguous => {
            let written = types.iter().find_map(|argument| match argument {
                Known::Yes(argument) => the_character_width(argument),
                _ => None,
            })?;
            let definite: Vec<usize> = usable
                .iter()
                .filter(|at| {
                    // **The candidate's first parameter, structurally** — the tie-break asks which character family
                    // its *types* name, not how the declaration spell them.
                    candidates[**at]
                        .parameters
                        .types
                        .first()
                        .and_then(the_character_width)
                        == Some(written)
                })
                .copied()
                .collect();
            match definite[..] {
                [only] => Some(only),
                _ => None,
            }
        }
        sema::overload::Choice::None => None,
    }
}
/// **Is this type written for wide characters, narrow ones, or neither?** — the tie-break
/// [`the_declaration_the_arguments_pick`] uses, and nothing else does.
///
/// `wchar_t` contains `char` and `wstring` contains `string`, so the wide names are asked first. The question is asked
/// of the **type's names**, structurally: `std::wstring` answers wide because its class name says so, and `int` answers
/// nothing, which keeps such a candidate in the running.
pub(crate) fn the_character_width(type_of: &ComputedType) -> Option<bool> {
    let mut wide = false;
    let mut narrow = false;
    let mut pending = vec![type_of];
    while let Some(current) = pending.pop() {
        match current {
            ComputedType::Primary(primary) => {
                width_of_a_name(primary.spelling(), &mut wide, &mut narrow);
            }
            ComputedType::TemplateParameter(name) => {
                width_of_a_name(name, &mut wide, &mut narrow);
            }
            ComputedType::Named(name) => {
                width_of_a_name(name, &mut wide, &mut narrow);
            }
            ComputedType::Value(_) => {}
            ComputedType::Generic(generic) => {
                width_of_a_name(&generic.name, &mut wide, &mut narrow);
                pending.extend(generic.arguments.iter());
            }
            ComputedType::Pointer(to)
            | ComputedType::Pack(to)
            | ComputedType::ElaboratedRecord { of: to, .. } => pending.push(to),
            ComputedType::Reference { to, .. } | ComputedType::Array { of: to, .. } => {
                pending.push(to)
            }
            ComputedType::Function(function) => {
                pending.push(&function.returns);
                pending.extend(function.parameters.iter());
            }
            ComputedType::Qualified(qualified) => pending.push(&qualified.of),
        }
    }
    if wide {
        Some(true)
    } else if narrow {
        Some(false)
    } else {
        None
    }
}

/// Record the character family one name mentions — the wide spellings first, because `wchar_t` contains `char`.
fn width_of_a_name(name: &str, wide: &mut bool, narrow: &mut bool) {
    if name.contains("wchar_t")
        || name.contains("wstring")
        || name.contains("wformat")
        || name.contains("wint_t")
    {
        *wide = true;
    } else if name.contains("char") || name.contains("string") {
        *narrow = true;
    }
}
/// **Every declaration of one member name in the object's class** — the member-call half of [`callees_of_a_call`].
///
/// The class comes from the object's **type**, which is the same step [`declaration_of_a_callee`] makes: the two
/// questions differ only in what they then ask for (one member, or all of them), and a second way of working out
/// what `s` is would be a second answer to it.
///
/// `None`-typed objects, unknown types and classes nothing declares are reported as they are —
/// [`UnknownReason`] — rather than as an empty list, for the reason the plural name lookup gives: "there are no
/// members" and "this analysis cannot say" are different answers and a caller shows them differently.
pub(crate) fn member_callees(
    memo: &TypeMemo,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    access: &sema::resolve::MemberAccess,
) -> Known<Vec<Callee>> {
    let object = match type_of_expression_memoed(
        memo,
        memo.shapes(),
        index,
        declaring,
        scopes,
        root,
        path,
        &access.object,
        0,
    ) {
        Known::Yes((type_of, _)) => type_of,
        Known::Unknown(reason) => return Known::Unknown(reason),
        Known::No => {
            return Known::Unknown(UnknownReason::UnknownType(Box::from(
                access.object.text().to_string(),
            )));
        }
    };

    let Some(class) = member_access_class(&object) else {
        return Known::Unknown(UnknownReason::UnknownType(Box::from(object.to_string())));
    };

    // **The member's name is looked up in every class it could come from**, which is what `members_of` answers and
    // what an overloaded member needs: `push_back` is declared twice in `basic_string` itself, and a base's
    // overloads are the derived class's overloads unless something hides them.
    let found = match members_of_with(memo.shapes(), index, scopes, root, path, &class) {
        Known::Yes(found) => found,
        Known::Unknown(reason) => return Known::Unknown(reason),
        Known::No => return Known::Unknown(UnknownReason::NotDeclaredHere(Box::from(class))),
    };

    let wanted = &*access.member;
    let candidates: Vec<Callee> = found
        .members
        .iter()
        .filter(|member| index.member_name(member) == wanted)
        .filter_map(|member| {
            Some(Callee {
                file: index.member_path(member)?.to_path_buf(),
                name_offset: index.member_fact(member)?.name_range.start_offset,
                parameters: index.member_parameter_list(member),
            })
        })
        .collect();

    Known::Yes(candidates)
}

/// The declaration a call names, as **a place in a file**: the file it is in, and the offset of its name.
///
/// [`type_of_a_call`]'s question asked for a different answer: "what does a call of this have" needs the
/// declaration's return type, while a parameter hint needs the parameters it declares — and both need the
/// declaration found the same way.
///
/// Nothing is refused here for not being a function. `Widget(1, 2)` and `fp(1)` are calls whose declaration is a
/// class or a variable, and whether either has a parameter list is a question about the *declaration's own
/// declarator*, which the caller asks: a class name has no declarator at all, and a function pointer's parameters
/// belong to its type rather than to the name. Answering "here is the declaration" and letting that reading say
/// "no parameters" keeps one rule instead of two.
///
/// # Why the *name's* offset rather than the declaration's first token
///
/// A caller looking for the parameters finds them in the declarator the name is a name *of*, so it has to start at
/// the name: a `const`, a `static` or a return type is outside the declarator, and a declaration may hold more
/// than one declarator (`void (*f(int a))(int b)`).
pub(crate) fn callee_of_a_call(
    memo: &TypeMemo,
    shapes: &sema::declarations::ShapeTable,
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    call: &CppSyntaxNode,
) -> Known<Callee> {
    let written = call.text().to_string();
    let written = written.trim();

    let Some(callee) = call.children().next() else {
        return Known::Unknown(UnknownReason::UnknownType(Box::from(written)));
    };

    match declaration_of_a_callee(
        memo, shapes, index, declaring, scopes, root, path, &callee, written,
    ) {
        Known::Yes(named) => Known::Yes(Callee {
            file: named.file(path),
            name_offset: named.name_offset(),
            parameters: named.parameter_list(),
        }),
        Known::Unknown(reason) => Known::Unknown(reason),
        Known::No => Known::Unknown(UnknownReason::UnknownType(Box::from(written))),
    }
}

/// The declaration of `member` in the class `class` names, and the file it is in.
///
/// The lookup is the qualified name `<class>::<member>`, which is why nothing here needs to know what a class
/// *is*: the file being edited is asked first through its scope tree, and the index second — the same two-layer
/// split [`definition_across_files`] makes, and for the same reason.
/// **The member a class's `operator->` reaches**, when the class declares one — see the call site in
/// [`member_fact_inner`].
///
/// One level, like the pointer rule: an object whose `operator->` returns another handle is a shape this layer does
/// not follow twice, and a second level would be a guess about which `operator->` the language picked.
/// **A member's written answer, read as a type in the class the member belongs to** — structurally.
///
/// `std::vector<T>::operator[]` is declared `reference operator[](size_type)`, and `reference` is `T&` — an alias
/// *inside the class*. Two things have to happen before that is a type a member lookup can ask about:
///
/// 1. the class's parameters are substituted with the arguments the use wrote (`reference` → `_Ty&` → `MarkEvent&`);
/// 2. the alias is read **in this class**, not by its bare name in the index.
///
/// The second is what a real project needs and a fixture does not show: `files_declaring("reference", …)` answers with
/// every class's `reference` — `basic_string`'s, `vector`'s, `_Vector_val`'s — and the first visible one is usually not
/// the one whose member was asked. Measured on EmmyLuaCodeStyle's `Mark.cpp`, where `events[Pos].U` on a
/// `std::vector<MarkEvent>` answered `Unknown(NotDeclaredHere("_Ty"))`: the alias was followed to a *different* class's
/// `reference`, whose `_Ty` nothing substitutes.
///
/// # The walk is structural
///
/// Every step is a [`ComputedType`]'s own shape: the member is found in the class's member list (which already carries
/// the class's substitution — see [`ProjectIndex::member_computed_type`]), the answer replaces the *named core* the
/// member was asked about while keeping the declarator's operators around it, and the walk continues on the result.
/// No `ComputedType` is printed and parsed on this path: the alias chain of `std::vector<int>::reference` is followed
/// as values. The one remaining spelling-level piece is a **dependent qualified name** — `ComputedType` has no node
/// for `A<args>::template name<args2>`, so such a name arrives as one `Named` string; the walk reads its last `::`
/// segment and resolves the qualifier as a type, and stops when the qualifier is itself a member *template* of an
/// instantiation (see [`names_a_member_of_an_instantiation`]).
pub(crate) fn a_members_answer_as_a_type(
    index: &ProjectIndex,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class_type: &ComputedType,
    returns: &ComputedType,
) -> ComputedType {
    // **A type with no class name asks no member question.** A fundamental, a function and an array are already the
    // answer — the walk below splits a name and the declarator operators around it, and none of the three is a name
    // it could resolve — so the common case never crosses this boundary at all.
    if matches!(
        returns,
        ComputedType::Primary(_) | ComputedType::Function(_) | ComputedType::Array { .. }
    ) {
        return returns.clone();
    }
    let Some(name) = returns.bare_name() else {
        return returns.clone();
    };
    if index::types::PrimaryType::from_spelling(name).is_some() {
        return returns.clone();
    }
    // **A concrete class is already the answer.** When the name is declared as a class (not as an alias carrying its
    // own type), the structural return already names it; only a dependent member (`reference` in a class body) or an
    // alias target needs the member walk. This keeps the common subscript answer — `operator[]` returning a class —
    // from paying for a member list. The check is on the declaration the index files for the *name*: a class member
    // alias that shadows a like-named class in another class would be missed, and that is the trade this fast path
    // has always made.
    if !returns.depends_on_a_parameter() {
        let declared: Vec<_> = index.files_declaring(name, path);
        if declared
            .iter()
            .any(|declaration| declaration.fact.kind == DeclKind::Type)
            && !declared
                .iter()
                .any(|declaration| declaration.fact.has_type_of())
        {
            return returns.clone();
        }
    }
    // **The class the member belongs to, with a class alias followed through its own declaration** — `std::string`
    // is `basic_string<char, char_traits<char>, allocator<char>>`, and the members whose types are resolved here are
    // `basic_string`'s. The qualifier is written on the *use*, so it is put back on the target: a `const std::string`
    // must stay const, or the member choice treats the object as mutable.
    let class = a_class_through_its_aliases(index, path, class_type);
    let resolved =
        a_type_through_the_members(index, scopes, root, path, &class, returns, &[], &[], 0);

    // **`reference` is `value_type&`** — the standard's own definition for every container, and the one an
    // implementation's allocator alias chain can hide. When the walk still ends on the name `value_type`, the class's
    // own `value_type` is the answer: libstdc++'s chain goes through `_Tp_alloc_type::value_type`, which names the
    // very alias the member list has already substituted for this instantiation. Nothing is printed or parsed: the
    // unresolved core is replaced by the member's computed type, and the reference wrapper the alias wrote around it
    // is kept.
    if let Some(kind) = a_reference_alias(returns)
        && names_a_value_type(&resolved)
        && let Some(value_type) = a_member_of_the_class(
            index,
            scopes,
            root,
            path,
            &class,
            "value_type",
            &[],
            &[],
            &[],
            0,
        )
    {
        let value_type = match kind {
            ReferenceAlias::Const => a_qualified(value_type, true, false),
            ReferenceAlias::Mutable => value_type,
        };
        return replace_bare_core(&resolved, &a_name_ends_in_value_type, &value_type);
    }
    resolved
}

/// **Which `reference` alias a return type names**, when it names one — the standard's two, and nothing else.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReferenceAlias {
    Mutable,
    Const,
}

fn a_reference_alias(type_of: &ComputedType) -> Option<ReferenceAlias> {
    match type_of.bare_name() {
        Some("reference") => Some(ReferenceAlias::Mutable),
        Some("const_reference") => Some(ReferenceAlias::Const),
        _ => None,
    }
}

/// **The class a use names, with its class alias followed** — `std::string` → `basic_string<char, …>`.
///
/// One step per declaration, bounded by [`MAX_ALIAS_HOPS`] because a corpus can write `using A = A;`. The target's
/// own class name is qualified through the index (`basic_string` in `<string>` is `std::basic_string`), and the
/// use's `const`/`volatile` is re-applied to it — the qualifier is a property of the *use*, not of the alias.
fn a_class_through_its_aliases(
    index: &ProjectIndex,
    path: &Path,
    class_type: &ComputedType,
) -> ComputedType {
    let mut current = class_type.clone();
    for _ in 0..MAX_ALIAS_HOPS {
        let Some(name) = current.class_name().map(str::to_string) else {
            break;
        };
        let Some(target) = a_class_alias_target(index, path, &name, current.arguments()) else {
            break;
        };
        let target = a_class_named_with_the_index(index, path, target);
        let qualifiers = current.qualifiers();
        let needs_a_qualifier = (qualifiers.is_const() && !target.is_const())
            || (qualifiers.is_volatile() && !target.is_volatile());
        let target = match needs_a_qualifier {
            true => a_qualified(target, qualifiers.is_const(), qualifiers.is_volatile()),
            false => target,
        };
        // **An alias that names itself ends the walk**, the same rule the spelling walk applies to `using A = A;`.
        if target.class_name() == Some(name.as_str()) {
            break;
        }
        current = target;
    }
    current
}

/// **A class alias's target as the computation layer holds it**, or `None` when the name is not a class alias.
///
/// The target is the alias declaration's own `type_of` (an alias's target *is* its type, see `declared_alias_target`),
/// with the alias's parameters paired with the arguments the use wrote. No spelling is parsed.
fn a_class_alias_target(
    index: &ProjectIndex,
    path: &Path,
    name: &str,
    arguments: &[ComputedType],
) -> Option<ComputedType> {
    let declared = index.files_declaring(name, path);
    let alias = declared
        .iter()
        .find(|declared| declared.fact.kind == DeclKind::Type && declared.fact.has_type_of())?;
    let target = index.computed_type_of(alias.fact)?;
    let pairing: Vec<(smol_str::SmolStr, ComputedType)> = alias
        .fact
        .parameters()
        .iter()
        .cloned()
        .zip(arguments.iter().cloned())
        .collect();
    Some(match pairing.is_empty() {
        true => target,
        false => target.substituted_by_bindings(&pairing),
    })
}

/// **A class name the index files qualified** — `basic_string` → `std::basic_string`.
///
/// An alias's target is written where the alias is declared, often unqualified, while a member question is asked with
/// the name the index keys. Only a `Named`/`Generic` class is qualified; a fundamental or an unnamed shape is kept.
fn a_class_named_with_the_index(
    index: &ProjectIndex,
    path: &Path,
    type_of: ComputedType,
) -> ComputedType {
    match &type_of {
        ComputedType::Named(name) if !name.contains("::") => {
            match qualified_from_the_index(index, path, name) {
                Some(qualified) if qualified != name.as_str() => {
                    ComputedType::named(qualified, Vec::new())
                }
                _ => type_of,
            }
        }
        ComputedType::Generic(generic) if !generic.name.contains("::") => {
            match qualified_from_the_index(index, path, &generic.name) {
                Some(qualified) if qualified != generic.name.as_str() => {
                    ComputedType::named(qualified, generic.arguments.to_vec())
                }
                _ => type_of,
            }
        }
        _ => type_of,
    }
}

/// **One type with every bare *name* resolved as a member of `class`** — the structural heart of the walk.
///
/// The declarator's operators are transparent: a `Reference`, `Pointer`, `Array`, `Pack`, `Qualified` or
/// `ElaboratedRecord` around a name is copied with its inside resolved, so `Reference { Named("value_type") }` becomes
/// `Reference { Primary(int) }` — the reference the alias wrote is kept, and only the name inside it changes.
///
/// `visited` is the classes the walk has already left (outermost first) and `bindings` the names already paired in the
/// scope (a class's template parameters, a member's own): both are what resolve a name that the current class does not
/// declare, the same two pieces the spelling walk carries. `depth` bounds the recursion at [`MAX_ALIAS_HOPS`].
fn a_type_through_the_members(
    index: &ProjectIndex,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class: &ComputedType,
    type_of: &ComputedType,
    visited: &[ComputedType],
    bindings: &[(smol_str::SmolStr, ComputedType)],
    depth: usize,
) -> ComputedType {
    if depth > MAX_ALIAS_HOPS {
        return type_of.clone();
    }
    match type_of {
        ComputedType::Primary(_) | ComputedType::TemplateParameter(_) | ComputedType::Value(_) => {
            type_of.clone()
        }
        ComputedType::Named(name) => match a_name_through_the_members(
            index,
            scopes,
            root,
            path,
            class,
            name,
            &[],
            visited,
            bindings,
            depth,
        ) {
            Some(resolved) => resolved,
            None => type_of.clone(),
        },
        ComputedType::Generic(generic) => {
            // **The arguments are written in this class's scope too** — `alloc_traits<tp_alloc_type>`'s argument is
            // an alias of the class whose member is being resolved, and it has to be concrete before the class can be
            // asked about.
            let arguments: Vec<ComputedType> = generic
                .arguments
                .iter()
                .map(|argument| {
                    a_type_through_the_members(
                        index,
                        scopes,
                        root,
                        path,
                        class,
                        argument,
                        visited,
                        bindings,
                        depth + 1,
                    )
                })
                .collect();
            match a_name_through_the_members(
                index,
                scopes,
                root,
                path,
                class,
                &generic.name,
                &arguments,
                visited,
                bindings,
                depth,
            ) {
                Some(resolved) => resolved,
                None => ComputedType::Generic(Arc::new(index::types::GenericType {
                    name: generic.name.clone(),
                    arguments: arguments.into_boxed_slice(),
                })),
            }
        }
        ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
            tag: *tag,
            of: Arc::new(a_type_through_the_members(
                index, scopes, root, path, class, of, visited, bindings, depth,
            )),
        },
        ComputedType::Pointer(to) => ComputedType::Pointer(Arc::new(a_type_through_the_members(
            index, scopes, root, path, class, to, visited, bindings, depth,
        ))),
        ComputedType::Reference { to, rvalue } => ComputedType::Reference {
            to: Arc::new(a_type_through_the_members(
                index, scopes, root, path, class, to, visited, bindings, depth,
            )),
            rvalue: *rvalue,
        },
        ComputedType::Array { of, extent } => ComputedType::Array {
            of: Arc::new(a_type_through_the_members(
                index, scopes, root, path, class, of, visited, bindings, depth,
            )),
            extent: extent.clone(),
        },
        ComputedType::Function(function) => {
            ComputedType::Function(Arc::new(index::types::FunctionType {
                returns: Arc::new(a_type_through_the_members(
                    index,
                    scopes,
                    root,
                    path,
                    class,
                    &function.returns,
                    visited,
                    bindings,
                    depth,
                )),
                parameters: function
                    .parameters
                    .iter()
                    .map(|parameter| {
                        a_type_through_the_members(
                            index, scopes, root, path, class, parameter, visited, bindings, depth,
                        )
                    })
                    .collect(),
            }))
        }
        ComputedType::Pack(of) => ComputedType::Pack(Arc::new(a_type_through_the_members(
            index, scopes, root, path, class, of, visited, bindings, depth,
        ))),
        ComputedType::Qualified(qualified) => {
            ComputedType::Qualified(Arc::new(index::types::QualifiedType {
                of: Arc::new(a_type_through_the_members(
                    index,
                    scopes,
                    root,
                    path,
                    class,
                    &qualified.of,
                    visited,
                    bindings,
                    depth,
                )),
                is_const: qualified.is_const,
                is_volatile: qualified.is_volatile,
            }))
        }
    }
}

/// **One name read as a member of `class`**, or `None` when this layer cannot place it.
///
/// The shapes, in the order C++ looks at them:
///
/// ```text
/// A                        a member of this class (or of a class the walk came through)
/// A<args>                  the same, with an alias template's own parameters paired with `args`
/// X::A                     a member of the class `X` names — including a namespace-qualified `std::A`
/// A<args>::value_type      the standard's `reference` chain, when `X` cannot be resolved (see below)
/// ```
///
/// The last shape is the one the model cannot hold structurally: a **dependent qualified name** arrives as one
/// [`ComputedType::Named`] string, so this is where its last `::` segment is read. That is a *name* split, not a type
/// parse: the qualifier is resolved as a type through the same walk, and the answer is the member's computed type.
/// When the qualifier is itself a member template of an instantiation (`A<args>::template rebind<t>::other`), the walk
/// stops and reports the gap rather than guessing.
fn a_name_through_the_members(
    index: &ProjectIndex,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class: &ComputedType,
    written: &str,
    arguments: &[ComputedType],
    visited: &[ComputedType],
    bindings: &[(smol_str::SmolStr, ComputedType)],
    depth: usize,
) -> Option<ComputedType> {
    if depth > MAX_ALIAS_HOPS {
        return None;
    }
    // **The keywords a qualified name may carry are not its name** — `typename _Ty`, `template rebind`, `class A`.
    let name = the_member_name(written.trim());
    if name.is_empty() {
        return None;
    }
    // **A name already paired in this scope is the type it stands for** — a class template's parameter, or a name a
    // member's own declaration bound (`A` in `typename A::value_type` after `alloc_traits<allocator<int>>`).
    if arguments.is_empty()
        && let Some((_, bound)) = bindings.iter().find(|(bound, _)| bound == name)
    {
        return Some(bound.clone());
    }
    // **A qualified name is a member of whatever the qualifier names** — and the qualifier is resolved first, because
    // it is often a member alias of the class in hand (`tp_alloc`, `_Alloc_traits`) or a template parameter.
    if let Some((qualifier, member)) = split_at_the_last_scope(name) {
        if let Some(owner) = a_qualifier_through_the_members(
            index, scopes, root, path, class, &qualifier, visited, bindings, depth,
        ) {
            let owner = a_class_through_its_aliases(index, path, &owner);
            if let Some(found) = a_member_of_the_class(
                index,
                scopes,
                root,
                path,
                &owner,
                the_member_name(&member),
                arguments,
                visited,
                bindings,
                depth,
            ) {
                return Some(found);
            }
        }
        // **`reference` is `value_type&`** — when the qualifier is a dependent name this layer cannot instantiate
        // (`some_allocator<T>`), the member the standard defines everything in terms of is the class's own
        // `value_type`, and it *is* substituted in the member list.
        if the_member_name(&member) == "value_type" {
            return a_member_of_the_class(
                index,
                scopes,
                root,
                path,
                class,
                "value_type",
                &[],
                visited,
                bindings,
                depth,
            );
        }
        return None;
    }
    // **An unqualified name is a member of this class first, then of the classes the walk came through** — the same
    // order the spelling walk uses, and the reason a library's `_Tp_alloc_type` written three classes back is still
    // found by the class that wrote it.
    for scope in std::iter::once(class).chain(visited.iter().rev()) {
        if let Some(found) = a_member_of_the_class(
            index, scopes, root, path, scope, name, arguments, visited, bindings, depth,
        ) {
            return Some(found);
        }
    }
    // **A concrete class name is already the type it names.** It is kept as written, so a return type that is a
    // class — the common subscript answer — never reaches an alias lookup at all.
    if index
        .files_declaring(name, path)
        .iter()
        .any(|declared| declared.fact.kind == DeclKind::Type && !declared.fact.has_type_of())
    {
        return Some(ComputedType::named(name, arguments.to_vec()));
    }
    None
}

/// **The class a qualifier names**, resolved the way a name in the class's scope is: a template parameter already
/// paired, a member alias, a class alias, or a class the index knows (`std::allocator`).
#[allow(clippy::too_many_arguments)]
fn a_qualifier_through_the_members(
    index: &ProjectIndex,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class: &ComputedType,
    qualifier: &str,
    visited: &[ComputedType],
    bindings: &[(smol_str::SmolStr, ComputedType)],
    depth: usize,
) -> Option<ComputedType> {
    let qualifier = the_member_name(qualifier.trim());
    if qualifier.is_empty() {
        return None;
    }
    if let Some((_, bound)) = bindings.iter().find(|(bound, _)| bound == qualifier) {
        return Some(bound.clone());
    }
    // **`A<args>::template name<args2>` is the one shape the model cannot hold**: the qualifier is a member *template*
    // of an instantiation, and the index's member list answers the nested class by a spelling it does not store
    // structurally (`A<args>::name<args2>`). Reported rather than reconstructed.
    if names_a_member_of_an_instantiation(qualifier) {
        return None;
    }
    let (head, written_arguments) = the_name_and_its_arguments(qualifier);
    let arguments: Vec<ComputedType> = written_arguments
        .iter()
        .map(|argument| {
            an_argument_through_the_members(
                index, scopes, root, path, class, argument, visited, bindings, depth,
            )
        })
        .collect::<Option<Vec<_>>>()?;
    // **A member alias of this class, or of a class the walk came through** — `tp_alloc` is a member of `vector`
    // even when the use is written three classes deeper.
    for scope in std::iter::once(class).chain(visited.iter().rev()) {
        if let Some(found) = a_member_of_the_class(
            index, scopes, root, path, scope, head, &arguments, visited, bindings, depth,
        ) && found.class_name().is_some()
        {
            return Some(found);
        }
    }
    // **A class alias used as a qualifier** — `std::string::reference`.
    if let Some(target) = a_class_alias_target(index, path, head, &arguments) {
        return Some(a_class_named_with_the_index(index, path, target));
    }
    // **A class the index knows** — `std::allocator<int>`, a nested `Outer::Inner`, or a plain `Widget`.
    let named = ComputedType::named(head, arguments);
    let known = index
        .files_declaring(head, path)
        .iter()
        .any(|declared| declared.fact.kind == DeclKind::Type)
        || matches!(
            members_of_computed(index, scopes, root, path, &named),
            Known::Yes(_)
        );
    known.then_some(named)
}

/// **One template argument written in `class`'s scope**, as the type it names.
///
/// The arguments the walk meets are names (`_Tp_alloc_type`, `Alloc`, `value_type`) — a member alias, a template
/// parameter, or a class. Anything with an operator or a space in it is a *type* this name-level reader does not
/// lower, and the caller then leaves the qualifier unresolved rather than guessing: `None`.
#[allow(clippy::too_many_arguments)]
fn an_argument_through_the_members(
    index: &ProjectIndex,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class: &ComputedType,
    written: &str,
    visited: &[ComputedType],
    bindings: &[(smol_str::SmolStr, ComputedType)],
    depth: usize,
) -> Option<ComputedType> {
    let written = written.trim();
    if written.is_empty() {
        return None;
    }
    if let Some(primary) = index::types::PrimaryType::from_spelling(written) {
        return Some(ComputedType::Primary(primary));
    }
    // **A plain name only.** `unsigned long` is handled above; `const char*` is not a name, and its qualifiers and
    // operators are a type's shape this reader does not reconstruct.
    if !written
        .chars()
        .all(|character| character.is_alphanumeric() || matches!(character, '_' | ':'))
    {
        return None;
    }
    match a_name_through_the_members(
        index,
        scopes,
        root,
        path,
        class,
        written,
        &[],
        visited,
        bindings,
        depth + 1,
    ) {
        Some(resolved) => Some(resolved),
        None => Some(ComputedType::Named(written.into())),
    }
}

/// **One member of `class`, with the class's substitution already applied** — the step both the name and qualifier
/// readers are made of.
///
/// `arguments` pair with the member's *own* parameters when it is an alias template (`rebind_alloc<T>`), and the
/// target is resolved in the class's scope, with the member's own bindings added to the names already paired: a
/// member of `alloc_traits<allocator<int>>` writes `value_type` as `typename A::value_type`, and `A` is only known
/// from the row's substitution.
#[allow(clippy::too_many_arguments)]
fn a_member_of_the_class(
    index: &ProjectIndex,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class: &ComputedType,
    name: &str,
    arguments: &[ComputedType],
    visited: &[ComputedType],
    bindings: &[(smol_str::SmolStr, ComputedType)],
    depth: usize,
) -> Option<ComputedType> {
    let Known::Yes(list) = members_of_computed(index, scopes, root, path, class) else {
        return None;
    };
    let found = list.members.iter().find(|member| {
        index.member_name(member) == name && index.member_computed_type(member).is_some()
    })?;
    let mut target = index.member_computed_type(found)?;
    // **An alias template's own parameters pair with the arguments written on it** — `rebind_alloc<_Other>` is
    // `allocator<_Other>`, and the use wrote the `<…>`.
    if !arguments.is_empty()
        && let Some(fact) = index.member_fact(found)
        && !fact.parameters().is_empty()
    {
        let pairing: Vec<(smol_str::SmolStr, ComputedType)> = fact
            .parameters()
            .iter()
            .cloned()
            .zip(arguments.iter().cloned())
            .collect();
        target = target.substituted_by_bindings(&pairing);
    }
    // **The names the row's substitution paired are in scope for its target** — a member inherited from a base
    // carries both instantiations' bindings, and its target was written where *that* class's parameters are names.
    let mut here = bindings.to_vec();
    if let Some(substitution) = &found.substitution {
        here.extend(substitution.bindings.iter().cloned());
    }
    // **The class the member was declared in stays on the visited list** when it is not the class asked about, so a
    // name the leaving class wrote can still be resolved by the walk below.
    let mut deeper = visited.to_vec();
    if found.declared_in != class.class_name().unwrap_or_default() {
        deeper.push(class.clone());
    }
    Some(a_type_through_the_members(
        index,
        scopes,
        root,
        path,
        class,
        &target,
        &deeper,
        &here,
        depth + 1,
    ))
}

/// **A class type with a `const`/`volatile` qualifier around it**, unless it already carries it.
fn a_qualified(type_of: ComputedType, is_const: bool, is_volatile: bool) -> ComputedType {
    let is_const = is_const && !type_of.is_const();
    let is_volatile = is_volatile && !type_of.is_volatile();
    if !is_const && !is_volatile {
        return type_of;
    }
    ComputedType::Qualified(Arc::new(index::types::QualifiedType {
        of: Arc::new(type_of),
        is_const,
        is_volatile,
    }))
}

/// **Does this type still name the standard's `value_type` anywhere?** — the trigger for the `reference` fallback.
///
/// A name that reached here was not resolved by the member walk (a concrete alias would have been replaced), so it is
/// the dependent `_Tp_alloc_type::value_type`-shaped tail the fallback exists for. `value_type` as a *whole* name is
/// included: a class whose member list could not be read still answers the standard's definition.
fn names_a_value_type(type_of: &ComputedType) -> bool {
    match type_of {
        ComputedType::Named(name) | ComputedType::TemplateParameter(name) => {
            a_name_ends_in_value_type(name)
        }
        ComputedType::Value(_) => false,
        ComputedType::Generic(generic) => {
            a_name_ends_in_value_type(&generic.name)
                || generic.arguments.iter().any(names_a_value_type)
        }
        ComputedType::ElaboratedRecord { of, .. }
        | ComputedType::Pointer(of)
        | ComputedType::Reference { to: of, .. }
        | ComputedType::Array { of, .. }
        | ComputedType::Pack(of) => names_a_value_type(of),
        ComputedType::Qualified(qualified) => names_a_value_type(&qualified.of),
        ComputedType::Primary(_) | ComputedType::Function(_) => false,
    }
}

/// **This type with the bare core its name satisfies replaced** — `Reference { Named("_Alloc::value_type") }` becomes
/// `Reference { Primary(int) }` when `matches` accepts `_Alloc::value_type`: the declarator's operators stay where the
/// alias wrote them, and only the named core changes. This is the small structural replace the fallback at the end of
/// [`a_members_answer_as_a_type`] is made of; the walk itself resolves a core in place
/// ([`a_type_through_the_members`]).
fn replace_bare_core(
    type_of: &ComputedType,
    matches: &dyn Fn(&str) -> bool,
    with: &ComputedType,
) -> ComputedType {
    match type_of {
        ComputedType::Named(name) if matches(name) => with.clone(),
        ComputedType::Value(_) => type_of.clone(),
        ComputedType::Generic(generic) if matches(&generic.name) => with.clone(),
        ComputedType::Generic(generic) => {
            ComputedType::Generic(Arc::new(index::types::GenericType {
                name: generic.name.clone(),
                arguments: generic
                    .arguments
                    .iter()
                    .map(|argument| replace_bare_core(argument, matches, with))
                    .collect(),
            }))
        }
        ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
            tag: *tag,
            of: Arc::new(replace_bare_core(of, matches, with)),
        },
        ComputedType::Pointer(to) => {
            ComputedType::Pointer(Arc::new(replace_bare_core(to, matches, with)))
        }
        ComputedType::Reference { to, rvalue } => ComputedType::Reference {
            to: Arc::new(replace_bare_core(to, matches, with)),
            rvalue: *rvalue,
        },
        ComputedType::Array { of, extent } => ComputedType::Array {
            of: Arc::new(replace_bare_core(of, matches, with)),
            extent: extent.clone(),
        },
        ComputedType::Function(function) => {
            ComputedType::Function(Arc::new(index::types::FunctionType {
                returns: Arc::new(replace_bare_core(&function.returns, matches, with)),
                parameters: function
                    .parameters
                    .iter()
                    .map(|parameter| replace_bare_core(parameter, matches, with))
                    .collect(),
            }))
        }
        ComputedType::Pack(of) => {
            ComputedType::Pack(Arc::new(replace_bare_core(of, matches, with)))
        }
        ComputedType::Qualified(qualified) => {
            ComputedType::Qualified(Arc::new(index::types::QualifiedType {
                of: Arc::new(replace_bare_core(&qualified.of, matches, with)),
                is_const: qualified.is_const,
                is_volatile: qualified.is_volatile,
            }))
        }
        ComputedType::Primary(_) | ComputedType::Named(_) | ComputedType::TemplateParameter(_) => {
            type_of.clone()
        }
    }
}

/// **Does a (possibly qualified) name end in `value_type`?** — `typename A::value_type` and `value_type` both do.
fn a_name_ends_in_value_type(name: &str) -> bool {
    match split_at_the_last_scope(name) {
        Some((_, last)) => the_member_name(&last) == "value_type",
        None => the_member_name(name) == "value_type",
    }
}

/// **Is this name a member of an instantiation** — `A<args>::member`, `A<args>::template member<args2>`?
///
/// The one shape the computed type cannot hold: `ComputedType` has no *qualified name* node, so a dependent name is
/// flattened to a `Named` string, and a member of `A<args>` would have to be looked up in a class the model cannot
/// describe without the enclosing instantiation's bindings. The walk reports the gap by stopping here rather than
/// reconstructing the spelling.
fn names_a_member_of_an_instantiation(name: &str) -> bool {
    let Some(open) = name.find('<') else {
        return false;
    };
    let mut depth = 0usize;
    for (at, character) in name[open..].char_indices() {
        match character {
            '<' => depth += 1,
            '>' => {
                depth -= 1;
                if depth == 0 {
                    return name[open + at + 1..].trim_start().starts_with("::");
                }
            }
            _ => {}
        }
    }
    false
}

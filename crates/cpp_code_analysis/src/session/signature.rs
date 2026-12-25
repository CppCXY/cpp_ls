//! Call signatures: **which function is being called, and which of its parameters the cursor is in**.
//!
//! ```text
//! make(|)              →  make(int count, double factor)     the first parameter is active
//! make(1, |)           →  make(int count, double factor)     the second
//! ```
//!
//! # What this is, and what it is not
//!
//! It is the *declaration's own text*: the callee's spelling and the parameter list it wrote, with each
//! parameter's span inside that label so that a client can bold the one the cursor is in.
//!
//! # One call, several declarations — and that is the answer, not a guess
//!
//! A call to an overloaded function has more than one declaration, and the protocol's `SignatureHelp.signatures`
//! is a **list** for exactly that reason: the reader picks, and a client lets them cycle. This module used to
//! answer one signature and refuse when the name had several — which meant that a call to `std::format` (four
//! overloads) answered **nothing at all**: not a wrong signature, an empty popup, on the most ordinary call in
//! modern C++. Sending every declaration the name has claims nothing about which one will be chosen; the
//! alternative was not a better answer, it was no answer.
//!
//! The order is the index's, which is file order and then declaration order — the order the declarations are
//! written in the headers.
//!
//! Types are the **written** spellings, as everywhere else in this crate: `const Widget&` is those three tokens,
//! and an alias is its own name.
//!
//! [`Ambiguous`]: crate::UnknownReason::Ambiguous

use crate::DeclKind;
use crate::index::types::ComputedType;
use crate::sema;
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::index;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::CppParser;
use cpp_parser::ParserConfig;
use cpp_parser::token_at;
use cpp_parser::{
    CppAstNode, CppDocComment, CppSyntaxElement, CppSyntaxKind, CppSyntaxNode, CppTokenKind,
};

use crate::db::CppSnapshot;
use crate::index::project::{Callee, callees_of_a_call};
use crate::sema::call_syntax::{arguments_of, parameter_list_of};
use crate::sema::scopes::parameters_of;
use crate::{FileView, Known, ProjectIndex};

/// The call being typed: the signature, where each parameter sits in it, and which one the cursor is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSignature {
    /// The signature as written: the callee's spelling followed by its parameter list's own text.
    pub label: String,
    /// Each parameter's span **inside the label**, with the parameter's text — what a client underlines or bolds.
    pub parameters: Vec<(Range<usize>, String)>,
    /// The parameter the cursor is in.
    pub active_parameter: Option<usize>,
    /// The file the declaration is in, and the offset of its own **name** — where a caller that wants to say more
    /// (the documentation above it, for one) has to look.
    pub declared_in: PathBuf,
    pub declared_at: usize,
    /// The comment the declaration is documented by, when the file writes one.
    ///
    /// Left `None` here, because reading it needs a session: [`crate::Session::signatures_at`] fills it in, and that
    /// is the layer that can reach another file's text.
    pub documentation: Option<CppDocComment>,
}

/// **The signature of the call the cursor at `offset` is inside**, when this analysis can name the callee.
///
/// `None` for every position that is not inside a call's arguments — including a cursor *on the callee*
/// (`|make(1)` is a question about `make`, not about the call), and including a callee this layer cannot resolve.
///
/// `view_of` is how a callee declared in another file is read: the file being edited is already parsed and is
/// never asked for, and a header is parsed once for the answer (see [`crate::inlay::parameter_hints`], which has
/// the same shape and the same cost).
/// **The signatures of the call the cursor at `offset` is inside** — one per declaration the callee names.
///
/// Empty for every position that is not inside a call's arguments — including a cursor *on the callee*
/// (`|make(1)` is a question about `make`, not about the call), and including a callee this layer cannot resolve.
///
/// # Why a list, and what it is a list of
///
/// A call to an overloaded function has several answers, and the protocol's `SignatureHelp.signatures` is a list for
/// exactly that reason. This used to answer **one** signature and refuse when the name had more than one
/// declaration — `std::format(` therefore answered nothing at all, four overloads being four declarations. Sending
/// all of them claims nothing: it is the reader who picks, and the alternative was not "one answer" but no answer.
///
/// The order is the index's ([`crate::ProjectIndex::definitions`]), which is file order and then declaration order —
/// the order the declarations are written in the headers, which is the order a compiler's own popup shows.
///
/// `view_of` is how a callee declared in another file is read: the file being edited is already parsed and is never
/// asked for, and **each other file is parsed at most once for one answer**, however many overloads it holds —
/// `<format>` declares four `format`s in one header, and four parses for one popup would be three too many.
pub fn signatures_at<F>(
    index: &ProjectIndex,
    view: &FileView,
    offset: usize,
    mut view_of: F,
) -> Vec<CallSignature>
where
    F: FnMut(&Path) -> Option<FileView>,
{
    // **A macro call exists only in the file's own text.** The engine reads a *rendering*, and a macro is expanded
    // there: `ADD(1, |)` is `((1) + ())`, so `call_around` finds no call and every macro's popup was empty — the
    // shape every C project's `ASSERT(x, msg)` and most C++ projects' formatting macros use. The written text still
    // has the macro in it, and so does the `#define` that declares its parameters; both are read below.
    let written = view.written_text().unwrap_or(&view.source);
    if let Some(signature) = a_macro_signature(index, written, &view.path, offset, &mut view_of) {
        return vec![signature];
    }
    // **Direct initialization is a constructor call the grammar does not spell as one.** `LuaParser p(file, tokens);`
    // parses as a *declaration* whose declarator holds a parameter list, so `call_around` finds no call and the popup
    // was empty on the most ordinary line of C++ there is — measured on a real project (`CodeFormat.cpp:72`,
    // `LuaParser p(file, std::move(luaLexer.GetTokens()));` answered nothing). The class is the type the declaration
    // writes and the arguments are that list, so the answer is its constructors', read from the facts.
    if let Some((class, list)) = directly_initialized_at(&view.root, offset) {
        let active = active_parameter(&list, offset);
        let constructors = constructors_in_the_index(index, &view.path, &class, active);
        if !constructors.is_empty() {
            return constructors;
        }
    }

    let Some(call) = call_around(&view.root, offset) else {
        return Vec::new();
    };
    let Some(callee) = call.children().next() else {
        return Vec::new();
    };

    // **One request's memo and declaration table** — the signature question asks one call's candidates, and the
    // callee resolution inside it is the only place a table is needed.
    let memo = index::project::TypeMemo::default();
    let candidates = callees_of_a_call(
        &memo,
        index,
        &mut view_of,
        &view.scopes,
        &view.root,
        &view.path,
        &call,
    );
    let Known::Yes(candidates) = candidates else {
        return Vec::new();
    };

    // **The callee's spelling, not the whole call**: a reader who wrote `w.scaled(` already knows the object, and
    // the popup is about which function and which parameter. A `::`-qualified name is kept whole, because there the
    // qualifier is part of the name.
    let callee_text = callee.text().to_string();
    let callee_text = callee_text.trim();
    let member = callee_text
        .rfind("->")
        .map(|at| at + "->".len())
        .into_iter()
        .chain(callee_text.rfind('.').map(|at| at + 1))
        .max();
    let spelling = member.map_or(callee_text, |at| &callee_text[at..]);

    let active = active_parameter(&call, offset);
    let mut parsed: std::collections::HashMap<PathBuf, Option<FileView>> =
        std::collections::HashMap::new();
    let mut signatures = Vec::new();
    // **The parameter types the ranking should see**, aligned with `signatures`. For a plain function they are read
    // from the declaration's own parameter nodes; for a template they are **substituted** once the call's argument
    // types are known, which is what makes `f(T)` and `f(int)` the same candidate for `f(1)`. The label beside each
    // signature stays text, because the popup prints it — and the third element is the list's `...`, which is a fact
    // read from the `CppParamList` rather than something the ranking re-derives from that label.
    let mut rankable: Vec<(Vec<ComputedType>, Vec<String>, bool)> = Vec::new();

    for candidate in candidates {
        // The file being edited is already parsed; every other file is parsed once and kept for the rest of this
        // answer. A file that cannot be read contributes no signature rather than an empty one.
        let declared_in: Option<&FileView> = if candidate.file == view.path {
            Some(view)
        } else {
            let held = parsed
                .entry(candidate.file.clone())
                .or_insert_with(|| view_of(&candidate.file));
            held.as_ref()
        };

        // **A module interface's facts can carry the offsets of the program reading that built them**, while the
        // view this query can obtain for the declaring file is the file's own rendering. The tree lookup is then
        // `None` even though the fact already holds the parameter list — measured on a real `import std;` project,
        // where `std::println(`, `std::format(` and even `math::add(` all answered nothing because every candidate
        // was dropped at `parameter_list_of`. The fact's list needs no file view, so it is the fallback here.
        let list_here =
            declared_in.and_then(|declared| parameter_list_of(declared, candidate.name_offset));
        if list_here.is_none()
            && let Some(parameters) = candidate.parameters.as_deref()
            && let Some((label, parameters, plain, variadic)) =
                a_stored_parameter_list(spelling, parameters)
        {
            signatures.push(CallSignature {
                label,
                parameters,
                active_parameter: active,
                declared_in: candidate.file.clone(),
                declared_at: candidate.name_offset,
                documentation: None,
            });
            rankable.push((plain, Vec::new(), variadic));
            continue;
        }
        let Some(declared_in) = declared_in else {
            continue;
        };

        // **What this candidate contributes signatures from.** A declaration with a parameter list is its own
        // answer; a **class name** is a constructor call — `Widget(` — and a class has no parameter list, so its
        // signatures are its **constructors'**, which the index already holds as members named after the class.
        //
        // The fallback used to be `continue`, and that is why a constructor offered nothing at all: the name in a
        // constructor call resolves to the class, `parameter_list_of` answered `None`, and the popup was empty on
        // the most ordinary line of code there is. See `tests/signature.rs::a_constructor_call_offers_its_parameters`.

        let sources: Vec<Callee> = match list_here {
            Some(_) => vec![candidate.clone()],
            None => constructors_of(declared_in, candidate.name_offset),
        };

        // **A class whose own file this session has not read**: the constructors are facts in the index, with their
        // parameter lists, and the class's own tree (which `constructors_of` needs) is not there.
        //
        // Measured on a real project: `LuaParser p(file, std::move(luaLexer.GetTokens()));` answered **no signature**,
        // while the hover on `LuaParser` listed the two constructors with their parameters. A constructor's list is a
        // fact, so the popup can be built from facts alone — the same fallback as `candidate.parameters` below.
        if sources.is_empty() && candidate.parameters.is_none() {
            let from_the_index = constructors_in_the_index(index, &view.path, spelling, active);
            if !from_the_index.is_empty() {
                signatures.extend(from_the_index);
                rankable.push((Vec::new(), Vec::new(), false));
                continue;
            }
        }

        // **A declaration whose list the tree does not have, in the file being edited.** A qualified definition —
        // `void CodeFormat::SetupStyle(LuaStyle &style, …)` — writes its name in the specifier sequence, so
        // `parameter_list_of` finds no declarator at the fact's name offset and the candidate drops out **silently**:
        // measured on a real project, `SetupStyle(style, options);` answered no signature while the fact beside it
        // carried `(LuaStyle &style, const FormattingOptions &options)`. The fact is the same fallback the other-file
        // branch uses, so the label, the count and the active parameter are right even without the parameter spans.
        for source in sources {
            let Some(list) = parameter_list_of(declared_in, source.name_offset) else {
                continue;
            };
            let (label, parameters, plain, variadic) = label_and_parameters(spelling, &list);

            // The declaration's own parameter types, and the template header it owns — the last read
            // from the text before the declaration, which is a heuristic and is stated as one below.
            let templates = sema::deduction::template_parameters_before(
                &declared_in.source,
                source.name_offset,
            );

            signatures.push(CallSignature {
                label,
                parameters,
                active_parameter: active,
                declared_in: source.file.clone(),
                declared_at: source.name_offset,
                documentation: None,
            });
            rankable.push((plain, templates, variadic));
        }
    }

    // **One row per signature**, which is the same rule the member and name lists apply and for the same reason: a
    // list is something a reader *picks* from, and two identical labels are one choice offered twice. It is not
    // hypothetical — a declaration the **raw** reading and the **cooked** reading both found arrives as two
    // candidates with the same name in the same file, and MSVC's headers declare many members twice on purpose
    // (`push_back` for an lvalue and for an rvalue prints two different signatures, which is right; the same
    // declaration found by two readings prints one, twice).
    //
    // The first of a pair is kept, which is the declaration the index's own order reached first.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    signatures.retain(|signature| seen.insert(signature.label.clone()));

    // **Which of these the call's own arguments select.**
    //
    // The list is kept — a client shows them stacked and the reader cycles — but the one the arguments select goes
    // **first**, so a client whose `activeSignature` defaults to the first shows the language's answer rather than
    // whichever overload the index happened to hold first. The pieces are all here already: the call, the candidates,
    // and each candidate's parameter spellings; what the ranking needs is the arguments' types, which is the one thing
    // a `SemanticModel` is for.
    if signatures.len() > 1 {
        let model = sema::model::SemanticModel::new(
            index,
            &view.root,
            &view.scopes,
            &view.source,
            &view.path,
            Box::new(|wanted: &Path| view_of(wanted)),
        );
        // Every node of this file's own text, traversed once: `inlay::arguments_of` is the crate's answer to "where are
        // this call's arguments", and the `SemanticModel` is what types them.
        let arguments = arguments_of(&call).unwrap_or_default();
        let types: Vec<Known<ComputedType>> = arguments
            .iter()
            .map(|argument| match model.type_of(argument) {
                Known::Yes((a_type, _)) => Known::Yes(a_type),
                Known::No => Known::No,
                Known::Unknown(reason) => Known::Unknown(reason),
            })
            .collect();
        // **Deduce, then substitute, then rank.** A template candidate whose arguments the call fixes is ranked as the
        // function it instantiates; one whose arguments the call does not fix keeps its declared types, and the
        // resolver reads those as `Match::Unranked` — which is the quiet direction, and the right one: a template this
        // analysis cannot deduce is a template whose ranking it does not know. Both the deduction and the substitution
        // are structural; the label is the only text involved.
        let ranked: Vec<sema::overload::Candidate> = signatures
            .iter()
            .enumerate()
            .map(|(at, signature)| {
                let (plain, templates, variadic) = rankable.get(at).cloned().unwrap_or_default();
                let plain_for_ordering = plain.clone();
                let parameters = match sema::deduction::deduce(&templates, &plain, &types) {
                    Some(deduced) => plain
                        .iter()
                        .map(|type_of| sema::deduction::substituted(type_of, &templates, &deduced))
                        .collect(),
                    None => plain,
                };
                let candidate =
                    sema::overload::Candidate::new(parameters, variadic, signature.label.clone());
                candidate.with_declaration(plain_for_ordering, templates.clone())
            })
            .collect();
        if let sema::overload::Choice::One(chosen) = sema::overload::choose(&types, &ranked) {
            let chosen = signatures.remove(chosen);
            signatures.insert(0, chosen);
        }
    }
    signatures
}

/// **The label, client spans, parameter types and variadic bit of one parameter list.**
///
/// The declaration's list is laid out for a reader of the file (MSVC wraps three of `basic_string::append`'s nine
/// overloads), and a popup label with a newline in it is a popup with a broken signature, so each parameter's own
/// source span is what a client bolds and its text is collapsed only at this display boundary. The structured types
/// come from the same parameter nodes; one this layer cannot shape keeps its written form as the type's name, so its
/// arity is still counted and its ranking is `Unranked` rather than wrong.
fn label_and_parameters(
    spelling: &str,
    list: &CppSyntaxNode,
) -> (String, Vec<(Range<usize>, String)>, Vec<ComputedType>, bool) {
    let mut label = format!("{spelling}(");
    let mut parameters: Vec<(Range<usize>, String)> = Vec::new();
    let mut plain: Vec<ComputedType> = Vec::new();
    for (at, (parameter, _)) in parameters_of(list).into_iter().enumerate() {
        let mut text = parameter.text().to_string();
        text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if at > 0 {
            label.push_str(", ");
        }
        let start = label.len();
        label.push_str(&text);
        parameters.push((start..label.len(), text.clone()));
        let written = CppParam::cast(parameter)
            .and_then(|parameter| sema::types::type_of_a_parameter(&parameter));
        plain.push(written.unwrap_or_else(|| ComputedType::named(text, Vec::new())));
    }
    // **The list's own `...` is a token of the list, not a parameter node**, so the loop above cannot see it:
    // `void f(int, ...)` has one `CppParam` and the marker beside it, and `void f(...)` has none. It is appended to
    // the label here — the one place a display spelling is written — and travels to the ranking as a flag rather
    // than as a suffix of this label.
    let variadic = CppParamList::cast(list.clone()).is_some_and(|list| list.is_variadic());
    if variadic {
        if !parameters.is_empty() {
            label.push_str(", ");
        }
        label.push_str("...");
    }
    label.push(')');
    (label, parameters, plain, variadic)
}

/// **Read a parameter list the index already stored**, for a declaration whose file the query cannot inspect at the
/// fact's offset.
///
/// The stored spelling is the parser's own `(...)` text; one synthetic declaration is enough to recover the parameter
/// spans and types a client bolds. It needs no file view, which is what makes it useful when a module interface's
/// facts carry a different rendering's offsets from the one the query can build.
fn a_stored_parameter_list(
    spelling: &str,
    parameters: &str,
) -> Option<(String, Vec<(Range<usize>, String)>, Vec<ComputedType>, bool)> {
    let source = format!("void __cppls{parameters};\n");
    let tree = CppParser::parse(&source, ParserConfig::default());
    let list = tree
        .get_red_root()
        .descendants()
        .find_map(CppParamList::cast)?;
    Some(label_and_parameters(spelling, list.syntax()))
}

/// **The constructors of the class a call is constructing** — every member named after the class.
///
/// A constructor call writes a **class name**: `Widget(` is not a function call, and the class has no parameter list
/// to render, which is why a constructor offered no signature at all before this existed. The constructors are in the
/// index as the class's own members — a member named after its class is a constructor, and one whose name begins
/// `operator` is a conversion — so the answer is a fact the cook already produced rather than a second parse of the
/// declaring file.
///
/// **The constructors of the class a call is constructing** — the members named after the class, read from the
/// declaration's **own file**, which this answer already has open.
///
/// A constructor call writes a **class name**: `Widget(` is not a function call, and a class has no parameter list to
/// render — which is why a constructor offered no signature at all before this existed, and why the fix is to answer
/// with the constructors' lists instead.
///
/// The class is found **by its name's offset**, which is what the caller already resolved: the declaration the call's
/// name pointed at is the class, so its node is the one whose `get_name` starts there. Everything else follows from
/// the typed layer — a constructor is a declaration inside the class body whose own name is the class's, and its
/// parameter list is the one `parameter_list_of` already knows how to find.
///
/// Asking the **index** for the member list was the first version of this, and it answered `Yes` with **zero
/// members** for a class whose definition was three lines up in the same file — the same empty-list shape that made
/// `assign_type_check` refuse to judge a class it could not see. Where the declaration is open, reading it is both
/// simpler and more certain.
fn constructors_of(declared_in: &FileView, name_offset: usize) -> Vec<Callee> {
    use cpp_parser::{CppAstNode, CppAstToken, CppClassDef, CppDeclaration, CppTokenKind};

    // **The class is the nearest `ClassDef` above the name's own offset** — the caller resolved the declaration
    // there, so a descent to that token and a walk up is the same answer as a pass over every class in the file, and
    // it is bounded by the nesting rather than by the file's size.
    let Some(class) = token_at(&declared_in.root, name_offset)
        .and_then(|token| token.parent_ancestors().find_map(CppClassDef::cast))
    else {
        return Vec::new();
    };
    // The name the caller pointed at is the class's own name, not a nested class's or a member's.
    if class
        .get_name()
        .is_none_or(|name| usize::from(name.syntax().text_range().start()) != name_offset)
    {
        return Vec::new();
    }
    let class_name = class.get_name_text().unwrap_or_default().trim().to_string();
    if class_name.is_empty() {
        return Vec::new();
    }

    let mut constructors = Vec::new();
    for declaration in class.descendants::<CppDeclaration>() {
        // The declaration's own name: the **first identifier** it writes, which is the class's for a constructor
        // (`Widget(int size);`) and something else for every other member (`int size;`, `void grow(int);`).
        let Some(name) = declaration
            .syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .find(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Identifier)
        else {
            continue;
        };
        if name.text() != class_name {
            continue;
        }
        constructors.push(Callee {
            file: declared_in.path.clone(),
            name_offset: usize::from(name.text_range().start()),
            // The caller has this file's tree in hand — that is the whole reason this function can find the
            // constructors at all — so the fallback copy is never the one used.
            parameters: None,
        });
    }

    constructors
}

/// **The signature of a function-like macro call**, read from the file's own text and from its `#define`.
///
/// # Why the written text, and not the rendering
///
/// The engine below asks a *rendering* for the call around the cursor, and a rendering has already expanded every
/// macro: `ADD(1, |)` is `((1) + ())` there, so there is no call to describe. The file's own text still has the macro
/// in it, and so does the `#define` that declares its parameters.
///
/// # The name, and the rule that decides whether it is a macro
///
/// The `(` enclosing the cursor is found by scanning backwards with a depth counter (the text is the reader's, so
/// the innermost unclosed `(` is the call being typed). The word before it is the candidate name, and the index
/// answers whether that name is a **function-like macro in force at the call** — the preprocessor's own question,
/// asked with the preprocessor's own rule. Only when it is does this pay for reading another file's text.
///
/// A macro name is never qualified, so a `.`/`->`/`::` in front of it is not part of it; the scan takes the
/// identifier-shaped run only, which is what keeps `obj.MACRO(` from being treated as a macro of that spelling.
pub(crate) fn a_macro_signature<F>(
    index: &ProjectIndex,
    text: &str,
    path: &Path,
    in_the_file: usize,
    view_of: &mut F,
) -> Option<CallSignature>
where
    F: FnMut(&Path) -> Option<FileView>,
{
    a_macro_signature_with(
        &|name, visible_from, at| index.macro_definition(name, visible_from, at),
        text,
        path,
        in_the_file,
        view_of,
    )
}

pub(crate) fn a_macro_signature_with<F, G>(
    macro_definition: &G,
    text: &str,
    path: &Path,
    in_the_file: usize,
    view_of: &mut F,
) -> Option<CallSignature>
where
    F: FnMut(&Path) -> Option<FileView>,
    G: Fn(&str, &Path, usize) -> Known<crate::ProjectMacro>,
{
    let before = text.get(..in_the_file)?;

    // **The innermost unclosed `(` before the cursor** — the call being typed, in the reader's own text.
    let mut depth = 0i32;
    let mut open = None;
    for (at, character) in before.char_indices().rev() {
        match character {
            ')' | ']' | '}' => depth += 1,
            '(' | '[' | '{' => {
                if depth == 0 {
                    if character == '(' {
                        open = Some(at);
                    }
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let open = open?;

    // The word immediately before the `(`.
    let head = before.get(..open)?;
    let end = head.trim_end().len();
    let start = head[..end]
        .rfind(|character: char| !(character.is_alphanumeric() || character == '_'))
        .map(|at| at + 1)
        .unwrap_or(0);
    let name = &head[start..end];
    if name.is_empty()
        || !name
            .chars()
            .all(|character| character.is_alphanumeric() || character == '_')
    {
        return None;
    }

    let Known::Yes(found) = macro_definition(name, path, in_the_file) else {
        return None;
    };
    if !found.fact.function_like {
        // An object-like macro is not a call.
        return None;
    }

    // **The declaring text, where the `#define` is written.** A view of another file keeps its written text beside
    // the rendering's, which is exactly what a macro question needs; a plain view's `source` is that text already.
    let declared_in_the_text: String = if found.file == path {
        text.to_string()
    } else {
        let other = view_of(&found.file)?;
        other
            .written_text()
            .map(str::to_string)
            .unwrap_or_else(|| other.source.to_string())
    };
    // From the macro's own name to its parameter list: the `(` is the first after the name.
    let tail = declared_in_the_text.get(found.fact.range.start_offset..)?;
    let name_end = name.len().min(tail.len());
    let list_open = tail[name_end..].find('(')? + name_end;
    let list_close = matching_paren(tail, list_open)?;
    let inside = &tail[list_open + 1..list_close];

    // **The parameters, split where the preprocessor splits them.** A comma at depth zero is a separator; one inside
    // `()`/`<>`/`[]` belongs to a type or a default (`pair<int, int>`, `f(a, b)` in a default expression).
    let mut parameters: Vec<(Range<usize>, String)> = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut push = |start: usize, end: usize| {
        let text = &inside[start..end];
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let leading = text.len() - text.trim_start().len();
        let from = name.len() + 1 + start + leading;
        parameters.push((from..from + trimmed.len(), trimmed.to_string()));
    };
    for (at, character) in inside.char_indices() {
        match character {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                push(start, at);
                start = at + 1;
            }
            _ => {}
        }
    }
    push(start, inside.len());

    // **Which parameter the cursor is in**, counted the same way: a comma at depth zero before it.
    let mut active = 0usize;
    let mut depth = 0i32;
    for character in text.get(open + 1..in_the_file)?.chars() {
        match character {
            '<' | '(' | '[' => depth += 1,
            '>' | ')' | ']' => depth -= 1,
            ',' if depth == 0 => active += 1,
            _ => {}
        }
    }

    Some(CallSignature {
        label: format!("{name}({inside})"),
        parameters,
        active_parameter: Some(active),
        declared_in: found.file,
        declared_at: found.fact.range.start_offset,
        documentation: None,
    })
}

/// The `)` that closes the `(` at `open`, in `text`.
fn matching_paren(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, character) in text[open..].char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + at);
                }
            }
            _ => {}
        }
    }
    None
}

/// The innermost call whose **arguments** contain `offset`.
/// The callee's own span does not count: a cursor on `make` in `make(|)` is asking about the name, and a popup
/// there would answer a question the user did not ask. Everything from the end of the callee to the closing
/// parenthesis is the argument list — including the offset just past a comma, which is where a cursor sits while
/// the *next* argument is being typed.
fn call_around(root: &CppSyntaxNode, offset: usize) -> Option<CppSyntaxNode> {
    let mut found = None;
    let mut node = root.clone();

    loop {
        if !node_contains(&node, offset) {
            return found;
        }

        if CppSyntaxKind::from(node.kind()) == CppSyntaxKind::CallExpr {
            let arguments_begin = node
                .children()
                .next()
                .map(|callee| usize::from(callee.text_range().end()));

            if arguments_begin.is_some_and(|start| offset >= start) {
                found = Some(node.clone());
            }
        }

        match node
            .children_with_tokens()
            .find(|element| element_contains(element, offset))
            .and_then(|element| element.into_node())
        {
            Some(child) => node = child,
            None => return found,
        }
    }
}

/// Which parameter the cursor is in.
///
/// **Counted in commas, at this call's own level.** The separators a call has are its own direct `,` tokens — a
/// nested call's commas belong to the nested node, so `outer(inner(a, b), |)` counts one separator before the
/// cursor rather than two — and that count is exactly the index of the parameter being typed:
///
/// ```text
/// make(|)          0 commas  → the first parameter    (the state every call begins in)
/// make(1|)         0          → the first, still
/// make(1, |)       1          → the second
/// make(1, 2, |)    2          → past a two-parameter list, which is what a variadic call really is
/// ```
///
/// Counting separators rather than arguments is deliberate: an argument list is malformed *while it is being
/// typed*, which is exactly when a signature is wanted, and `make(1, |)` has one argument and two positions.
///
/// # The two levels a separator can be at
///
/// A list the parser could read is the call's own children, with the commas as its own tokens. One it could
/// **not** read — a trailing comma with nothing after it is the common case, and a macro's arguments are the
/// other — arrives as a single balanced group, and then the commas are that group's own tokens. Both are the
/// argument list's own level, and a nested call's separators belong to the nested node either way: that is what
/// makes the count the index of the parameter being typed.
fn active_parameter(call: &CppSyntaxNode, offset: usize) -> Option<usize> {
    let callee_range = call.children().next().map(|callee| {
        (
            usize::from(callee.text_range().start()),
            usize::from(callee.text_range().end()),
        )
    });
    let mut commas = 0usize;

    fn scan(
        node: &CppSyntaxNode,
        callee_range: Option<(usize, usize)>,
        offset: usize,
        commas: &mut usize,
    ) {
        for element in node.children_with_tokens() {
            if let Some(token) = element.as_token() {
                let start = usize::from(element.text_range().start());
                if CppTokenKind::from(token.kind()) == CppTokenKind::Comma && start < offset {
                    *commas += 1;
                }
                continue;
            }

            let Some(child) = element.into_node() else {
                continue;
            };
            // The callee is not an argument and never a separator.
            let range = (
                usize::from(child.text_range().start()),
                usize::from(child.text_range().end()),
            );
            if Some(range) == callee_range {
                continue;
            }
            // **One level in**, for the group that *is* the argument list: an unread list keeps its separators
            // here rather than as the call's own tokens.
            if CppSyntaxKind::from(child.kind()) == CppSyntaxKind::ArgumentList {
                scan(&child, None, offset, commas);
            }
        }
    }

    scan(call, callee_range, offset, &mut commas);

    Some(commas)
}

/// Is an offset inside a node's span, both ends included?
///
/// The ends are read out here rather than taken as a range because the range type is rowan's, and this crate does
/// not depend on rowan — the same reason `cpp_parser::token_at` exists.
fn node_contains(node: &CppSyntaxNode, offset: usize) -> bool {
    within(
        node.text_range().start().into(),
        node.text_range().end().into(),
        offset,
    )
}

fn element_contains(element: &CppSyntaxElement, offset: usize) -> bool {
    within(
        element.text_range().start().into(),
        element.text_range().end().into(),
        offset,
    )
}

fn within(start: usize, end: usize, offset: usize) -> bool {
    offset >= start && offset <= end
}
/// Snapshot-native signatures for a direct, non-member call with one resolvable declaration.
/// Returns `None` for shapes that still need the Session overload/member inference so the handler can
/// keep its fallback without guessing.
pub fn signatures_at_in_snapshot(
    snapshot: &CppSnapshot,
    view: &FileView,
    offset: usize,
) -> Option<Vec<CallSignature>> {
    let call = call_around(&view.root, offset)?;
    let callee = call.children().next()?;
    let callee_text = callee.text().to_string();
    let callee_text = callee_text.trim();
    let member = callee_text
        .rfind("->")
        .map(|at| at + "->".len())
        .into_iter()
        .chain(callee_text.rfind('.').map(|at| at + 1))
        .max();
    if member.is_some() || sema::resolve::member_access_of(&callee).is_some() {
        return None;
    }
    let spelling = callee_text;
    let Known::Yes(found) = snapshot.definitions_by_name(spelling, &view.path)? else {
        return None;
    };
    let active = active_parameter(&call, offset);
    let mut signatures = Vec::new();
    for declaration in &found.found {
        let (file, fact) = snapshot.definition_parts(declaration)?;
        if fact.kind != DeclKind::Function {
            return None;
        }
        let declared = snapshot.view(&file)?;
        let list = parameter_list_of(&declared, fact.name_range.start_offset)?;
        let (label, parameters, _plain, _variadic) = label_and_parameters(spelling, &list);
        let written = snapshot.written_file(snapshot.file_id_of_path(&file)?)?;
        let documentation = declared
            .file_offset_of(crate::file::coordinates::ReadingOffset::new(
                fact.name_range.start_offset,
            ))
            .and_then(|at| {
                let at = at.get();
                if !crate::file::view::might_be_documented(&written.tokens.source, at) {
                    return None;
                }
                crate::file::view::documentation_in_written(&written, at)
            });
        signatures.push(CallSignature {
            label,
            parameters,
            active_parameter: active,
            declared_in: file,
            declared_at: fact.name_range.start_offset,
            documentation,
        });
    }
    let mut seen = std::collections::HashSet::new();
    signatures.retain(|signature| seen.insert(signature.label.clone()));
    if signatures.len() == 1 {
        Some(signatures)
    } else {
        None
    }
}

/// **The constructors of a class, from the index**, for a call whose class's own file this session has not read.
///
/// A constructor's name is its class's, so the facts are the ones the class is filed under: `name == class` and
/// `scope`'s last segment `== class`. The parameter list is on each fact (the parser's, once a definition in the same
/// file stopped borrowing the class's), so a label can be built without a tree — the popup loses only the per-parameter
/// spans a client bolds, the same trade `candidate.parameters` makes.
fn constructors_in_the_index(
    index: &ProjectIndex,
    path: &Path,
    spelling: &str,
    active: Option<usize>,
) -> Vec<CallSignature> {
    let class = spelling.trim();
    let class = class.rsplit("::").next().unwrap_or(class).trim();
    if class.is_empty() {
        return Vec::new();
    }
    let Known::Yes(found) = index.definitions(class, path) else {
        return Vec::new();
    };
    let mut constructors = Vec::new();
    for declaration in &found.found {
        let Some(fact) = index.definition_fact(declaration) else {
            continue;
        };
        let Some(file) = index.definition_path(declaration) else {
            continue;
        };
        if fact.name != class {
            continue;
        }
        if fact.kind != DeclKind::Function {
            continue;
        }
        let Some(scope) = fact.scope.as_deref() else {
            continue;
        };
        if scope.rsplit("::").next().map(str::trim) != Some(class) {
            continue;
        }
        let facts = index.parameter_facts_of(&file, &fact);
        if facts.is_empty() {
            continue;
        }
        let mut label = format!("{class}(");
        let mut parameters: Vec<(Range<usize>, String)> = Vec::new();
        for (at, parameter) in facts.iter().enumerate() {
            // **The display spelling, at the popup's own boundary.** The type is resolved structurally by
            // [`crate::ProjectIndex::parameter_spelling`]; this label is the one place the text is written.
            let Some(spelling) = index.parameter_spelling(parameter) else {
                parameters.clear();
                break;
            };
            if at > 0 {
                label.push_str(", ");
            }
            let mut text = spelling.to_string();
            if let Some(name) = parameter.name.as_deref() {
                text.push(' ');
                text.push_str(name);
            }
            let start = label.len();
            label.push_str(&text);
            parameters.push((start..label.len(), text));
        }
        if parameters.is_empty() {
            continue;
        }
        // **The list's own `...`** — from the fact, not from the label being built: `Widget(int, ...)` has one
        // parameter fact and the marker is a token of the list. See [`crate::DeclFact::variadic_parameters`].
        if fact.variadic_parameters {
            label.push_str(", ...");
        }
        label.push(')');
        constructors.push(CallSignature {
            parameters,
            label,
            active_parameter: active,
            declared_in: file.to_path_buf(),
            declared_at: fact.name_range.start_offset,
            documentation: None,
        });
    }
    constructors
}
/// **The class and parameter list of a direct initialization**, when the cursor is inside one.
///
/// `Widget w(1, 2);` is `Declaration > DeclSpecifierSeq(Widget) + InitDeclarator > Declarator(w + ParameterList(1, 2))`
/// — the list is a *parameter* list to the grammar, which is right for a declaration and wrong for this question. The
/// caller's answer is the type's constructors, and the list is where the cursor is.
///
/// Only a `Declaration` whose declarator has **nothing but** the list (a declarator with a name and a body is a
/// function definition, whose parameter list is not a call) and whose last specifier names a type.
fn directly_initialized_at(root: &CppSyntaxNode, offset: usize) -> Option<(String, CppSyntaxNode)> {
    let mut node = root.clone();
    loop {
        let mut child = None;
        for candidate in node.children() {
            let range = candidate.text_range();
            let start = usize::from(range.start());
            let end = usize::from(range.end());
            if offset >= start && offset < end {
                child = Some(candidate);
                break;
            }
        }
        let child = child?;
        if CppSyntaxKind::from(child.kind()) == CppSyntaxKind::ParameterList {
            // Up from the list: the declarator must hold **only** the list — `(int a)` and not `f(int a)` — and the
            // declaration must not be a function definition (a body after it is a different thing entirely).
            let declarator = child.parent()?;
            if CppSyntaxKind::from(declarator.kind()) != CppSyntaxKind::Declarator {
                return None;
            }
            let initializer = declarator.parent()?;
            let declaration = initializer.parent()?;
            if CppSyntaxKind::from(declaration.kind()) != CppSyntaxKind::Declaration {
                return None;
            }
            // **A function definition is not a call.** `void f(int a) { … }` is the same declaration + declarator +
            // parameter list, and what separates them is the body: a definition has a `CompoundStat`, a construction
            // has a `;`.
            if declaration.children().any(|sibling| {
                matches!(
                    CppSyntaxKind::from(sibling.kind()),
                    CppSyntaxKind::CompoundStat
                )
            }) {
                return None;
            }
            let specifiers = declaration.children().find(|sibling| {
                CppSyntaxKind::from(sibling.kind()) == CppSyntaxKind::DeclSpecifierSeq
            })?;
            // The class's name is the **last identifier** in the specifiers: `std::shared_ptr<LuaSource>` takes one name
            // and `shared_ptr` is what the index files the class under.
            let class = specifiers
                .descendants_with_tokens()
                .filter_map(|element| element.into_token())
                .filter(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Identifier)
                .last()
                .map(|token| token.text().to_string())?;
            return Some((class, child));
        }
        node = child;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// **A fact's stored parameter list is enough to build the popup** — the fallback a module interface's
    /// mismatched rendering offsets need. The label and the spans come from one synthetic declaration.
    #[test]
    fn a_stored_parameter_list_builds_the_label_and_its_spans() {
        let (label, parameters, plain, variadic) =
            a_stored_parameter_list("math::add", "(T lhs, T rhs)").expect("the list parses");
        assert_eq!(label, "math::add(T lhs, T rhs)");
        assert_eq!(plain.len(), 2);
        assert!(!variadic);
        let spans: Vec<&str> = parameters
            .iter()
            .map(|(range, _)| &label[range.clone()])
            .collect();
        assert_eq!(spans, ["T lhs", "T rhs"]);

        let (label, _, _, variadic) =
            a_stored_parameter_list("f", "(int, ...)").expect("the list parses");
        assert_eq!(label, "f(int, ...)");
        assert!(variadic);
    }
}

//! **Class template argument deduction** — C++17's guides, read from the declarations a file actually writes.
//!
//! `std::pair pair{1, 2}` is a `std::pair<int, int>`, `std::tuple tuple{1, 2.5}` is a
//! `std::tuple<int, double>`, and a project's `Box box{7}` is a `Box<int>`. None of those is a fact about a
//! particular class: the language's rule is the **deduction guide**, and the standard library writes its guides as
//! ordinary declarations in the header that declares the class:
//!
//! ```text
//! explicit guide      template <class T> Box(T) -> Box<T>;
//! implicit guide      every constructor of the class, with the class's parameters as the return;
//! aggregate guide     C++20: the class's data members, paired with the braced elements in declaration order.
//! ```
//!
//! So this module reads three things, in one place:
//!
//! * the **class declaration**, for its parameter names and their defaults (`index.definitions` and
//!   `DeclFact::parameters`);
//! * the **guide declarations**, from the tree of the file that declares the class — the one tree the request
//!   already has, or the declaring file's tree through the session's resolver. A guide is a `Declaration` whose own
//!   declarator carries a `TrailingReturnType`; its head is a `ParamList` and its return is a `TypeId`, and both are
//!   lowered from those nodes. Nothing in a guide is a spelling to be split, and no type is parsed from a type's
//!   rendering.
//! * the **constructors**, from the class's own direct member rows (`own_members_of`, never the base walk) and
//!   their parameter facts. A parameter written as one class parameter, a pack, or `std::initializer_list<T>` is
//!   the common case, and the one the standard library's own declarations use.
//!
//! # The answer is one type, or none
//!
//! Every candidate that is collected — the explicit guides, the implicit ones the constructors stand for, and the
//! aggregate pairing only when neither of those matched — must **agree**. Two candidates that answer different
//! instantiations mean the language's own overload resolution is needed to choose between them, and this layer does
//! not have it: [`None`] is `Unknown`, which a consumer shows as silence rather than as an invented instantiation.
//!
//! **The aggregate pairing is the fallback, not a peer**: a class with a guide or a constructor is initialised by it,
//! so its fields are only paired when neither declared a viable candidate.
//!
//! # A value argument is not a type
//!
//! `std::array<int, 3>` has a **value** template argument. It is represented by [`ComputedType::Value`], which carries
//! the written value but is not a class or a type: `class_name` answers `None`, conversion questions ignore it, and
//! only a template argument list may hold it. The count `3` is a value node, not a `Named("3")` masquerading as a
//! type. See [`a_number`].
//!
//! # What it deliberately does not do
//!
//! No overload resolution, no conversions between arguments and parameters (an element matches a concrete parameter
//! exactly), no partial-specialization matching, and no dependency on a class's name. A guide form this reader does
//! not understand is **not a candidate**; it is never replaced by a table of standard-library names.

use super::*;
use crate::DeclKind;
use crate::DeclModifiers;
use crate::FileView;
use crate::ScopeTree;
use crate::index::types::{ArrayExtent, ComputedType};
use crate::sema;
use crate::summary::Access;
use cpp_parser::CppAstNode;
use cpp_parser::CppClassDef;
use cpp_parser::CppDeclSpecifierSeq;
use cpp_parser::CppDeclaration;
use cpp_parser::CppNameExpr;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::CppTemplateArg;
use cpp_parser::CppTemplateArgList;
use cpp_parser::CppTemplateDecl;
use cpp_parser::CppTokenKind;
use cpp_parser::CppTrailingReturnType;
use cpp_parser::CppTypeId;
use smol_str::SmolStr;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// **How the initialisation was written.** The distinction the `initializer_list` rule needs: `vector v{1, 2}` passes
/// the whole braced list to one parameter, while `vector v(1, 2)` passes two arguments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Initialization {
    Braced,
    Parenthesised,
}

/// The class template a braced initialisation names — its **declaration's** spelling, parameters and defaults.
#[derive(Clone, Debug)]
struct ClassTemplate {
    /// The class as its own declaration qualifies it: `std::pair`, `ns::Box`.
    spelling: String,
    /// The template head's parameter names, in declaration order.
    parameters: Vec<String>,
    /// For each parameter, did the head write `= …`? A parameter with a default may be left undeduced.
    defaults: Vec<bool>,
    /// Does the class declare any base? An aggregate may not.
    has_bases: bool,
    /// The file that declares it, for the guide scan.
    file: PathBuf,
}

impl ClassTemplate {
    fn simple(&self) -> &str {
        self.spelling.rsplit("::").next().unwrap_or(&self.spelling)
    }
}

/// **The arguments a braced (or parenthesised) initialisation of a class template deduces.**
///
/// `None` is the honest answer for every shape this reader does not understand: no declaration of the class, no
/// guide or constructor that covers every parameter, a concrete parameter whose element does not match, a guide
/// form outside the common set, or candidates that disagree.
///
/// The member walk is `own_members_of` — the class's **direct** rows, no base chain — so it is bounded by the size of
/// the class's own body and never follows the pack-written base a standard `tuple` declares. That is the shape
/// requirement: a guide is read from the declaring file's tree, a constructor from the class's own declaration facts,
/// and neither from a full member/base list.
#[allow(clippy::too_many_arguments)]
pub(crate) fn the_class_template_arguments(
    index: &dyn TypeIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class_as_written: &str,
    arguments: &[ComputedType],
    initialization: Initialization,
) -> Option<ComputedType> {
    let class = the_class_template(index, path, root, class_as_written);
    let class = class?;
    let mut candidates: Vec<Vec<ComputedType>> = Vec::new();
    let known: BTreeSet<String> = class.parameters.iter().cloned().collect();

    // **The guides in the file that declares the class** — the one tree this request already holds when it is this
    // file, or the declaring file's tree through the session's resolver otherwise. Reading one file rather than both
    // is what the rule says a guide is: a declaration written beside the class, not a second spelling somewhere in the
    // translation unit.
    let in_the_declaring_file =
        normalize_path(&class.file, cfg!(windows)) == normalize_path(path, cfg!(windows));
    // **The class's own file, when it is not the file being asked about.** `own_members_of` and the guide scan are
    // questions about the class body, so they must read the class's scopes and tree — reading the caller's tree for a
    // `std::pair` declared in `bits/stl_pair.h` found only the two constructors this file's rendering happened to
    // mention. The view is opened once and used for guides, constructors and aggregate fields below.
    let class_view = if in_the_declaring_file {
        None
    } else {
        declaring(&class.file)
    };
    let (class_scopes, class_root, class_path) = match &class_view {
        Some(view) => (view.scopes.as_ref(), &view.root, view.path.as_path()),
        None => (scopes, root, path),
    };
    let guides = deduction_guides_in(class_root, class.simple());
    for guide in guides {
        if let Some(deduced) = a_guide_deduces(&guide, arguments, initialization, &class) {
            candidates.push(deduced);
        }
    }

    // **A guide whose header is indexed but not held as a view.** When the class is in a system header, the CST
    // scan above has no tree; the summary still has the guide fact, its parameter facts and its structured return.
    if class_view.is_none() && candidates.is_empty() {
        for guide in guides_from_facts(index, &class.file, class.simple()) {
            if let Some(deduced) = a_guide_deduces(&guide, arguments, initialization, &class) {
                candidates.push(deduced);
            }
        }
    }

    // **The constructors and the aggregate fields come from the class's own direct rows.** `members_of` is the
    // reader's question and walks the base chain; this one is a question about the class declaration, so the direct
    // rows are both the right answer and the bounded one. The walk is the size of the class's own body — never the
    // base chain a standard `tuple` writes in its parameter pack.
    //
    // **Both halves are candidates.** The explicit guides are the file's own statement and the constructors are the
    // implicit guides the standard adds; keeping both is what makes a guide and a constructor that disagree answer
    // `Unknown` instead of one of them being picked by the order they were read in.
    let direct = match own_members_of(index, class_scopes, class_root, class_path, &class.spelling)
    {
        Known::Yes(members) => members,
        Known::Unknown(_) | Known::No => Vec::new(),
    };

    for constructor in constructors_in(index, &direct, class.simple()) {
        if let Some(deduced) = a_constructor_deduces(
            index,
            &constructor,
            arguments,
            initialization,
            &class,
            &known,
        ) {
            candidates.push(deduced);
        }
    }

    // **C++20's aggregate deduction is the fallback**, not another candidate beside a guide or constructor: a class
    // with either is initialised by it, and pairing its fields would answer a different question.
    if candidates.is_empty() && initialization == Initialization::Braced {
        if let Some(deduced) = an_aggregate_deduces(index, &direct, arguments, &class, &known) {
            candidates.push(deduced);
        } else if let Some(deduced) =
            a_field_pattern_deduces(index, &direct, arguments, &class, &known)
        {
            // **The implicit guide is not always in the index.** A standard-library class may have a base and
            // constructors whose declarations this reading did not see; its data fields still pair with the braced
            // elements by declaration order, and a field written as one class parameter is exactly the shape a
            // deduction guide produces. This is the C++20 aggregate rule applied as the last candidate, after every
            // explicit guide and constructor has failed — `std::pair`'s `_T1 first; _T2 second;` is the case.
            candidates.push(deduced);
        }
    }

    // **One answer means every candidate agreed.** An empty argument list is not an instantiation of a class
    // template that has parameters, so it is refused here rather than displayed as a bare name.
    let mut candidates = candidates.into_iter();
    let agreed = candidates.next()?;
    if candidates.any(|other| other != agreed) || agreed.is_empty() {
        return None;
    }

    Some(ComputedType::named(class.spelling, agreed))
}

/// The class template `written` names, from its declaration — `None` for a non-template, a spelling with arguments,
/// or a name no declaration of which is a class.
fn the_class_template(
    index: &dyn TypeIndex,
    path: &Path,
    root: &CppSyntaxNode,
    written: &str,
) -> Option<ClassTemplate> {
    if written.contains('<') || written.trim().is_empty() {
        return None;
    }

    // **The definition, not the first forward declaration.** `std::pair` is forward-declared in
    // `bits/ranges_base.h` before `bits/stl_pair.h` defines it; taking the forward one gave a class with parameters
    // but no body, no constructors and no guides, so every use of `std::pair` became Unknown. A definition row is the
    // one whose body, constructors and deduction guides exist.
    let declared = index.definitions(written, path).value().and_then(|found| {
        let candidates: Vec<_> = found
            .found
            .into_iter()
            .filter(|candidate| {
                index.definition_fact(candidate).is_some_and(|fact| {
                    fact.kind == DeclKind::Type && !fact.parameters().is_empty()
                })
            })
            .collect();
        candidates
            .iter()
            .find(|candidate| {
                index
                    .definition_fact(candidate)
                    .is_some_and(|fact| fact.definition)
            })
            .or_else(|| candidates.first())
            .cloned()
    });

    // **A class in the file's own rendering.** A standard header is often not a row in the project index — the
    // session may hold the rendering that inlines it without having filed its summary — while the class definition
    // and its guides are in `root`. Reading the class node here is the same structural answer for `std::pair` and
    // `std::tuple`, and it lets the guide scan below find the standard's own `pair(_T1,_T2) -> pair<_T1,_T2>`.
    if declared.is_none()
        && let Some(class) = a_class_in_this_tree(root, written)
    {
        let parameters = class
            .syntax()
            .ancestors()
            .find_map(CppTemplateDecl::cast)
            .and_then(|decl| decl.get_param_list())
            .map(|list| sema::types::template_parameters_with_defaults(list.syntax()))
            .unwrap_or_default();
        if parameters.is_empty() {
            return None;
        }
        return Some(ClassTemplate {
            spelling: written.to_string(),
            parameters: parameters
                .iter()
                .map(|parameter| parameter.name.clone())
                .collect(),
            defaults: parameters
                .iter()
                .map(|parameter| parameter.default.is_some())
                .collect(),
            has_bases: class.get_base_specifiers().next().is_some(),
            file: path.to_path_buf(),
        });
    }

    let declared = declared?;
    let fact = index.definition_fact(&declared)?;
    let parameters: Vec<String> = fact.parameters().iter().map(ToString::to_string).collect();
    let defaults = (0..parameters.len())
        .map(|at| {
            fact.parameter_defaults()
                .get(at)
                .is_some_and(|default| !default.is_empty())
        })
        .collect();
    Some(ClassTemplate {
        spelling: fact.qualified_name(),
        parameters,
        defaults,
        has_bases: !fact.bases().is_empty(),
        file: index.definition_path(&declared)?.to_path_buf(),
    })
}

/// **Does `written` name a class template this project can see?** The question the type layer asks before it reports
/// the bare spelling of a braced initialisation whose deduction failed: a class template with no arguments is not a
/// type, so the honest answer there is `Unknown` rather than the name the file wrote.
pub(crate) fn names_a_class_template(
    index: &dyn TypeIndex,
    path: &Path,
    root: &CppSyntaxNode,
    written: &str,
) -> bool {
    the_class_template(index, path, root, written).is_some()
}

/// The class definition a bare class-template spelling names **in this tree's rendering** — `std::pair` is the
/// `pair` class body inlined from `<bits/stl_pair.h>`. The last segment is the name the class declares itself with.
fn a_class_in_this_tree(root: &CppSyntaxNode, written: &str) -> Option<CppClassDef> {
    let simple = written.rsplit("::").next().unwrap_or(written);
    root.descendants().find_map(|node| {
        let class = CppClassDef::cast(node)?;
        (class.get_name_text().as_deref() == Some(simple) && class.get_body().is_some())
            .then_some(class)
    })
}

/// One parameter written in a guide's head, or in a constructor's parameter list.
#[derive(Clone, Debug)]
struct HeadParameter {
    pattern: Pattern,
    has_default: bool,
}

/// **The shapes a head parameter can take that this reader can match.** Anything else is [`Pattern::Unknown`] and is
/// not a candidate — which is the rule the module documentation gives for the long tail of guide forms.
#[derive(Clone, Debug, PartialEq)]
enum Pattern {
    /// `T`, `const T&`, `T&&` — one class (or guide) parameter, every wrapper stripped.
    Parameter { name: String, pack: bool },
    /// `std::initializer_list<T>` (or `initializer_list<T>`) — the whole braced list is one argument.
    InitializerList { element: String },
    /// `int`, `std::string` — a type that must match the element exactly.
    Concrete(ComputedType),
    /// A form this reader does not understand. Not a candidate.
    Unknown,
}

/// A guide declaration, read as its head parameters and its returned arguments.
#[derive(Clone, Debug)]
struct DeductionGuide {
    parameters: Vec<HeadParameter>,
    /// The `…` inside `Class<…>`, structured — resolved against the bindings after the head matches.
    return_arguments: Vec<ReturnArgument>,
    /// The guide's own template parameters, including packs — the names its head and tail share.
    template_parameters: BTreeSet<String>,
    packs: BTreeSet<String>,
}

/// **One argument the guide returns its class with.** The forms a guide actually writes, each a structure rather
/// than a spelling: the deduction substitutes into a type, expands a pack, or counts one.
#[derive(Clone, Debug)]
enum ReturnArgument {
    /// `T`, `Box<T>`, `std::string` — a type, with the guide's own parameters already marked.
    Type(ComputedType),
    /// `Ts...` — the whole binding of a pack, expanded into one argument per element.
    Pack(String),
    /// `sizeof...(P)`, `1 + sizeof...(P)` — the pack's length, as a value template argument.
    PackCount { pack: String, extra: u64 },
}

/// What a guide's head says each of its own template parameters stands for.
#[derive(Default, Debug)]
struct Bindings {
    values: BTreeMap<String, Vec<ComputedType>>,
    packs: BTreeSet<String>,
}

impl Bindings {
    fn values(&self, name: &str) -> Option<&[ComputedType]> {
        self.values.get(name).map(Vec::as_slice)
    }

    fn mark_pack(&mut self, name: &str) {
        self.packs.insert(name.to_string());
        self.values.entry(name.to_string()).or_default();
    }

    /// Bind one element to one parameter. A repeated parameter is acceptable only when it stands for the same type:
    /// `template <class T> Box(T, T) -> Box<T>` with `{1, 2.5}` is not a `Box<int>` and not a `Box<double>`.
    fn bind(&mut self, name: &str, value: &ComputedType) -> bool {
        match self.values.get_mut(name) {
            None => {
                self.values.insert(name.to_string(), vec![value.clone()]);
                true
            }
            Some(values) => values.iter().all(|known| known == value),
        }
    }

    /// Bind one element to one element of a pack — one entry per argument, and a repeated type is still two entries.
    fn bind_pack_element(&mut self, name: &str, value: &ComputedType) -> bool {
        self.packs.insert(name.to_string());
        self.values
            .entry(name.to_string())
            .or_default()
            .push(value.clone());
        true
    }

    fn pairs(&self) -> Vec<(SmolStr, ComputedType)> {
        self.values
            .iter()
            .filter(|(_, values)| values.len() == 1)
            .map(|(name, values)| (SmolStr::new(name), values[0].clone()))
            .collect()
    }
}

/// **Guides read from the summary when the declaring file has no `FileView`.** The fact carries the template head's
/// names, each parameter's structured type and pack bit, and the return as a `ComputedType`; no spelling is parsed.
fn guides_from_facts(index: &dyn TypeIndex, file: &Path, simple: &str) -> Vec<DeductionGuide> {
    let Some(summary) = index.summary(file) else {
        return Vec::new();
    };
    let mut guides = Vec::new();
    for fact in &summary.declarations {
        if fact.kind != DeclKind::Function || fact.name != simple {
            continue;
        }
        let Some(returned) = fact.returns.as_computed() else {
            continue;
        };
        let ComputedType::Generic(generic) = &returned else {
            continue;
        };
        if generic.name.rsplit("::").next() != Some(simple) {
            continue;
        }
        let template_parameters: BTreeSet<String> = fact
            .parameters()
            .iter()
            .map(|name| name.to_string())
            .collect();
        let parameters: Vec<HeadParameter> = index
            .parameter_facts_of(file, fact)
            .iter()
            .filter_map(|parameter| {
                let type_of = index.parameter_type(parameter)?;
                Some(HeadParameter {
                    pattern: a_pattern(&type_of, parameter.pack, &template_parameters),
                    has_default: parameter.default_value.is_some(),
                })
            })
            .collect();
        if parameters.is_empty() {
            continue;
        }
        let mut packs = BTreeSet::new();
        for parameter in index.parameter_facts_of(file, fact).iter() {
            if let Some(ComputedType::Pack(inner)) = index.parameter_type(parameter)
                && let ComputedType::TemplateParameter(name) = &*inner
            {
                packs.insert(name.to_string());
            }
        }
        let mut return_arguments = Vec::new();
        for argument in generic.arguments.iter() {
            match argument {
                ComputedType::Pack(inner) => {
                    if let ComputedType::TemplateParameter(name) = &**inner {
                        packs.insert(name.to_string());
                        return_arguments.push(ReturnArgument::Pack(name.to_string()));
                    } else {
                        return_arguments.push(ReturnArgument::Type(argument.clone()));
                    }
                }
                _ => return_arguments.push(ReturnArgument::Type(argument.clone())),
            }
        }
        if return_arguments.is_empty() {
            continue;
        }
        guides.push(DeductionGuide {
            parameters,
            return_arguments,
            template_parameters,
            packs,
        });
    }
    guides
}

/// **Every guide written in this tree whose name is the class's.** A guide is a `Declaration` whose own declarator
/// carries a `TrailingReturnType` — the grammar's own shape for `M(I) -> M<I>;` — and whose head names the class.
/// The returned type is lowered from its `TypeId`; no part of the declaration is split as text.
fn deduction_guides_in(root: &CppSyntaxNode, simple: &str) -> Vec<DeductionGuide> {
    let mut guides = Vec::new();
    for node in root.descendants() {
        if CppSyntaxKind::from(node.kind()) != CppSyntaxKind::Declaration {
            continue;
        }
        let Some(declaration) = CppDeclaration::cast(node) else {
            continue;
        };
        let Some(returned) = the_trailing_return_type_of(&declaration) else {
            continue;
        };
        if let Some(guide) = a_guide_from(&declaration, &returned, simple) {
            guides.push(guide);
        }
    }
    guides
}

/// **The `TypeId` the declaration's own trailing return type writes** — `Box<T>` in `Box(T) -> Box<T>`.
fn the_trailing_return_type_of(declaration: &CppDeclaration) -> Option<CppTypeId> {
    let declarator = declaration.get_declarator()?;
    let wrapper = declarator
        .syntax()
        .children()
        .find(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::TrailingReturnType)?;
    CppTrailingReturnType::cast(wrapper)?.get_type_id()
}

/// **Does this declaration write a guide's head** — the class's name in front of the parameter list, and no name
/// in the declarator? An ordinary function with a trailing return type names itself in its declarator
/// (`auto f() -> T`), and is not a guide for `T` however its return type reads.
fn names_the_class_in_its_head(declaration: &CppDeclaration, simple: &str) -> bool {
    // **The guide's name is the declarator's own.** `tuple(E...) -> tuple<E...>` is a function declarator named
    // `tuple`; an older reading of the same line put the name in the specifier sequence and left the declarator
    // nameless. Both shapes name the class, so accept the declarator's name when it is the class and only fall back
    // to the specifier head for the nameless shape.
    if let Some(name) = declaration
        .get_declarator()
        .and_then(|declarator| declarator.get_name())
    {
        return name.get_name_text() == simple;
    }
    declaration
        .get_decl_specifiers()
        .and_then(|specifiers| the_name_of(&specifiers))
        .and_then(|name| name.get_last_name_token())
        .is_some_and(|name| name.get_name_text() == simple)
}

/// **One guide, read from its declaration's nodes** — its parameters from the `ParamList`, its returned arguments
/// from the return type's own `TemplateArgumentList`, and its template head from the `TemplateDecl`.
///
/// `None` when the declaration is not a guide for this class, or when one of its written forms has no structured
/// reading: a guide this reader cannot represent is skipped rather than re-read as text.
fn a_guide_from(
    declaration: &CppDeclaration,
    returned: &CppTypeId,
    simple: &str,
) -> Option<DeductionGuide> {
    if !names_the_class_in_its_head(declaration, simple) {
        return None;
    }

    // **The returned type is lowered once**, and its class name is what tells a guide for this class from a
    // function that merely mentions it: `M(I) -> N<I>` returns `N`, whatever the rest of the declaration says.
    let returned_type = sema::types::type_of_a_type_id(returned.syntax())?;
    if returned_type
        .class_name()
        .and_then(|name| name.rsplit("::").next())
        != Some(simple)
    {
        return None;
    }

    let (template_parameters, packs) = the_template_head_of(declaration);
    let names: Vec<&str> = template_parameters.iter().map(String::as_str).collect();

    let mut parameters = Vec::new();
    for parameter in declaration.get_param_list()?.get_params() {
        // **A parameter whose type does not lower is not a candidate** — its spelling is never parsed as a
        // fallback.
        let type_of = sema::types::type_of_a_parameter(&parameter)?;
        let type_of = sema::types::with_template_parameters(type_of, &names);
        parameters.push(HeadParameter {
            pattern: a_pattern(
                &type_of,
                writes_an_ellipsis(parameter.syntax()),
                &template_parameters,
            ),
            has_default: parameter.get_default_value().is_some(),
        });
    }

    let mut return_arguments = Vec::new();
    if let Some(list) = the_returned_argument_list(returned) {
        // **The lowered type's own arguments and the list's children are one argument list.** The class name and
        // `Generic.arguments` — a `Value` for a value argument — come from the lowering; the children below say
        // which argument is written as a pack, a count, or a type. A list of a different length is not this guide's
        // return, and the form is skipped rather than guessed at.
        if list.get_args().count() != returned_type.arguments().len() {
            return None;
        }
        for argument in list.get_args() {
            return_arguments.push(a_guide_return_argument(&argument, &names, &packs)?);
        }
    }

    Some(DeductionGuide {
        parameters,
        return_arguments,
        template_parameters,
        packs,
    })
}

/// **The guide's own template head** — the names its parameters and its return share, and which of them are packs.
/// The names are the token reading `template_parameters_with_defaults` gives each `TemplateParam`; a pack is the
/// `...` that same parameter node writes.
fn the_template_head_of(declaration: &CppDeclaration) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut names = BTreeSet::new();
    let mut packs = BTreeSet::new();
    let Some(head) = declaration
        .get_template_decl()
        .and_then(|head| head.get_param_list())
    else {
        return (names, packs);
    };
    for parameter in sema::types::template_parameters_with_defaults(head.syntax()) {
        if !parameter.name.is_empty() {
            names.insert(parameter.name);
        }
    }
    for parameter in head.get_params() {
        if writes_an_ellipsis(parameter.syntax())
            && let Some(name) = parameter.get_name()
        {
            packs.insert(name.get_name_text().to_string());
        }
    }
    (names, packs)
}

/// **The argument list the returned class is written with** — the `<…>` of `Box<T>`, read from the return type's
/// own name.
fn the_returned_argument_list(returned: &CppTypeId) -> Option<CppTemplateArgList> {
    let specifiers = returned.get_decl_specifiers()?;
    the_name_of(&specifiers)?.get_template_arg_lists().next()
}

/// **The name a specifier sequence writes** — `Box` in `Box<T>`, and through the `typename` wrapper for
/// `typename enable_if<…>::type`, whose name is one level down.
fn the_name_of(specifiers: &CppDeclSpecifierSeq) -> Option<CppNameExpr> {
    if let Some(name) = specifiers.get_type_name() {
        return Some(name);
    }
    specifiers
        .syntax()
        .children()
        .find(|child| {
            matches!(
                CppSyntaxKind::from(child.kind()),
                CppSyntaxKind::TypenameType | CppSyntaxKind::QualifiedType
            )
        })?
        .children()
        .find_map(CppNameExpr::cast)
}

/// **One returned argument, as a structure the deduction can substitute into.** A type-id lowers to a
/// `ComputedType`, an `enable_if_t`/`enable_if<…>::type` is read as its payload, and an expression is only
/// representable when it is a pack's length.
fn a_guide_return_argument(
    argument: &CppTemplateArg,
    names: &[&str],
    packs: &BTreeSet<String>,
) -> Option<ReturnArgument> {
    // **A value is never a type.** `sizeof...(P)` and `1 + sizeof...(P)` are the expression shapes a
    // standard-library guide returns its extent with; any other expression is not a candidate rather than a name.
    if let Some(expression) = argument.get_expr() {
        let (pack, extra) = a_pack_count(expression.syntax())?;
        return Some(ReturnArgument::PackCount { pack, extra });
    }

    // **A pack return is its name, not a type lowered from the type-id.** `Elements...`'s type-id carries the
    // ellipsis beside a `TemplateType` whose name is the pack; lowering it as a type gives a void fallback.
    if let Some(inner) = argument.get_pack_name() {
        return packs
            .contains(inner.as_str())
            .then_some(ReturnArgument::Pack(inner));
    }

    let type_id = argument.get_type_id()?;
    let lowered = sema::types::type_of_a_type_id(type_id.syntax())?;
    let type_of = the_payload_of_enable_if(type_id.syntax()).unwrap_or(lowered);
    let type_of = sema::types::with_template_parameters(type_of, names);

    // **A pack expansion is the whole binding of a guide pack.** `Ts...` returns one argument per element the head
    // bound; an expansion of any other type (`Box<Ts>...`) is a pack this layer would have to instantiate.
    if expands_a_pack(argument) {
        return match &type_of {
            ComputedType::TemplateParameter(name) if packs.contains(name.as_str()) => {
                Some(ReturnArgument::Pack(name.to_string()))
            }
            _ => None,
        };
    }
    // The same answer for a payload that is already a lowered pack — `enable_if<cond, Rest...>::type`.
    if let ComputedType::Pack(of) = &type_of
        && let ComputedType::TemplateParameter(name) = &**of
        && packs.contains(name.as_str())
    {
        return Some(ReturnArgument::Pack(name.to_string()));
    }
    Some(ReturnArgument::Type(type_of))
}

/// **`enable_if_t<cond, T>` and `typename enable_if<cond, T>::type`'s last type argument** — read from the
/// argument list's own node, so the payload is a lowered type rather than a piece of text.
///
/// The two spellings are the standard library's two ways of writing the same alias: `enable_if_t` writes its
/// arguments on itself, and `enable_if<…>::type` writes them one level in and then names `type`. A type with
/// anything written around it is not the alias — `enable_if_t<…>&` is a reference — so the whole type-id has to be
/// the specifier sequence.
fn the_payload_of_enable_if(type_id: &CppSyntaxNode) -> Option<ComputedType> {
    if !type_id
        .children()
        .all(|child| CppDeclSpecifierSeq::can_cast(child.kind().into()))
    {
        return None;
    }
    let specifiers = type_id.children().find_map(CppDeclSpecifierSeq::cast)?;
    let name = the_name_of(&specifiers)?;
    let last = name.get_last_name_token()?;
    let last = last.get_name_text();
    let names_the_alias = last == "enable_if_t"
        || (last == "type" && name.get_identifier_token("enable_if").is_some());
    if !names_the_alias {
        return None;
    }
    let arguments =
        sema::types::read_template_arguments(name.get_template_arg_lists().next()?.syntax());
    if arguments.len() < 2 {
        return None;
    }
    // The payload is the last **type** argument: `enable_if_t<(N != 0), T>` writes its condition as a value.
    arguments
        .into_iter()
        .rev()
        .find(|argument| !matches!(argument, ComputedType::Value(_)))
}

/// **Does this node write a pack's `...`** — `Ts...`, `Args&&... args`? It is a token of the node itself (a
/// `Parameter`'s or a `TemplateParameter`'s), which is what the index's own pack fact records.
fn writes_an_ellipsis(node: &CppSyntaxNode) -> bool {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Ellipsis)
}

/// **Is this template argument a pack expansion** — `Ts...` — as opposed to a type that merely contains one? The
/// ellipsis of an expansion is the argument's own token; a nested `array<T, Rest...>` writes the marker one level
/// down, inside its own `TemplateArgument`.
fn expands_a_pack(argument: &CppTemplateArg) -> bool {
    writes_token(argument.syntax(), CppTokenKind::Ellipsis)
}

/// Does this node write this token itself?
fn writes_token(node: &CppSyntaxNode, wanted: CppTokenKind) -> bool {
    node.children_with_tokens()
        .filter_map(|element| element.into_token())
        .any(|token| CppTokenKind::from(token.kind()) == wanted)
}

/// **The pattern a head parameter stands for.** The type is already the structure the declaration lowered — a
/// `CppParam`'s or a parameter fact's — and the wrappers that do not change what a template parameter stands for
/// (`const`, `&`, `&&`, `...`) are stripped from it.
fn a_pattern(type_of: &ComputedType, pack: bool, known: &BTreeSet<String>) -> Pattern {
    let mut pack = pack;
    let mut current = type_of;
    loop {
        match current {
            ComputedType::Pack(inner) => {
                pack = true;
                current = inner;
            }
            ComputedType::Reference { to, .. } => current = to,
            ComputedType::Qualified(qualified) => current = &qualified.of,
            _ => break,
        }
    }

    match current {
        ComputedType::TemplateParameter(name) | ComputedType::Named(name)
            if known.contains(name.as_str()) =>
        {
            Pattern::Parameter {
                name: name.to_string(),
                pack,
            }
        }
        ComputedType::Generic(generic) => {
            let element = generic
                .arguments
                .first()
                .and_then(|argument| match argument {
                    ComputedType::TemplateParameter(name) => Some(name.as_str()),
                    other => other.class_name(),
                })
                .filter(|element| known.contains(*element));
            match (is_an_initializer_list(&generic.name), element) {
                (true, Some(element)) if !pack && generic.arguments.len() == 1 => {
                    Pattern::InitializerList {
                        element: element.to_string(),
                    }
                }
                _ => Pattern::Unknown,
            }
        }
        // A parameter written with a name this class template does not have is a concrete type the file wrote — or a
        // parameter of the guide's own head that the caller already knows. `int` is a primary and matches exactly.
        _ => Pattern::Concrete(current.clone()),
    }
}

/// Is this the language's `initializer_list`? Its name is the marker, and it is also the one library name the
/// language rule itself uses; no container is recognised by name here.
fn is_an_initializer_list(name: &str) -> bool {
    name.rsplit("::").next() == Some("initializer_list")
}

/// **A guide's candidate, or `None` when its head does not match the elements or its return is not a complete
/// instantiation.**
fn a_guide_deduces(
    guide: &DeductionGuide,
    arguments: &[ComputedType],
    initialization: Initialization,
    class: &ClassTemplate,
) -> Option<Vec<ComputedType>> {
    let mut bindings = Bindings::default();
    if !a_head_matches(&guide.parameters, arguments, initialization, &mut bindings) {
        return None;
    }

    let mut deduced = Vec::new();
    for argument in &guide.return_arguments {
        deduced.extend(a_resolved_return_argument(argument, &bindings)?);
    }
    // **A parameter left standing anywhere is not a deduction.** The class's names and the guide's own are one set
    // here: a `TemplateParameter` anywhere is the same refusal, and a name the lowering could not mark — a class
    // parameter written bare in the guide's own return — is compared as a whole word.
    let mut parameters = class.parameters.clone();
    parameters.extend(guide.template_parameters.iter().cloned());
    if leaves_a_parameter(&deduced, &parameters) {
        return None;
    }
    covers_the_class(class, &deduced, !guide.packs.is_empty()).then_some(deduced)
}

/// **A constructor's candidate**, from its parameter facts — the C++17 implicit guide. A constructor whose parameter
/// is a guide-local template parameter (`tuple(_UElements&&…)`) matches no class parameter and is not a candidate.
fn a_constructor_deduces(
    index: &dyn TypeIndex,
    constructor: &ProjectConstructor,
    arguments: &[ComputedType],
    initialization: Initialization,
    class: &ClassTemplate,
    known: &BTreeSet<String>,
) -> Option<Vec<ComputedType>> {
    let mut parameters = Vec::new();
    for parameter in index
        .parameter_facts_of(&constructor.file, &constructor.fact)
        .iter()
    {
        let type_of = index.parameter_type(parameter)?;
        parameters.push(HeadParameter {
            pattern: a_pattern(&type_of, parameter.pack, known),
            has_default: parameter.default_value.is_some(),
        });
    }

    let mut bindings = Bindings::default();
    if !a_head_matches(&parameters, arguments, initialization, &mut bindings) {
        return None;
    }
    let deduced = the_class_arguments_from_bindings(class, &bindings)?;
    covers_the_class(class, &deduced, false).then_some(deduced)
}

/// What the head parameters of a guide or constructor consume from one braced list.
fn a_head_matches(
    parameters: &[HeadParameter],
    arguments: &[ComputedType],
    initialization: Initialization,
    bindings: &mut Bindings,
) -> bool {
    let mut at = 0usize;
    for parameter in parameters {
        match &parameter.pattern {
            Pattern::InitializerList { element } => {
                // The whole braced list is one argument, and an empty list does not deduce `T`.
                if initialization != Initialization::Braced || at >= arguments.len() {
                    return false;
                }
                for argument in &arguments[at..] {
                    if !bindings.bind(element, argument) {
                        return false;
                    }
                }
                at = arguments.len();
            }
            Pattern::Parameter { name, pack: true } => {
                bindings.mark_pack(name);
                for argument in &arguments[at..] {
                    bindings.bind_pack_element(name, argument);
                }
                at = arguments.len();
            }
            Pattern::Unknown => return false,
            pattern => {
                let Some(argument) = arguments.get(at) else {
                    if parameter.has_default {
                        continue;
                    }
                    return false;
                };
                if !a_pattern_matches(pattern, argument, bindings) {
                    return false;
                }
                at += 1;
            }
        }
    }
    at == arguments.len()
}

fn a_pattern_matches(pattern: &Pattern, argument: &ComputedType, bindings: &mut Bindings) -> bool {
    match pattern {
        Pattern::Parameter { name, pack: false } => bindings.bind(name, argument),
        Pattern::Concrete(written) => the_same_type(argument, written),
        Pattern::Parameter { pack: true, .. }
        | Pattern::InitializerList { .. }
        | Pattern::Unknown => false,
    }
}

/// Do two types name the same thing for a concrete parameter? The wrappers a declaration writes around a type
/// (`const`, `&`) are not part of the value the argument has, so both sides are stripped before comparing.
fn the_same_type(one: &ComputedType, other: &ComputedType) -> bool {
    stripped(one) == stripped(other)
}

fn stripped(type_of: &ComputedType) -> &ComputedType {
    match type_of {
        ComputedType::Reference { to, .. } => stripped(to),
        ComputedType::Qualified(qualified) => stripped(&qualified.of),
        ComputedType::Pack(of) => stripped(of),
        other => other,
    }
}

/// **The class arguments an implicit guide's constructor deduced**, positionally. A parameter with no value and a
/// default is left out — `std::vector v{1, 2}` is a `vector<int>`, with `_Alloc` defaulted — and a class parameter
/// pack is expanded into as many arguments as it bound.
fn the_class_arguments_from_bindings(
    class: &ClassTemplate,
    bindings: &Bindings,
) -> Option<Vec<ComputedType>> {
    let mut deduced = Vec::new();
    for (at, parameter) in class.parameters.iter().enumerate() {
        match bindings.values(parameter) {
            Some(values) => deduced.extend(values.iter().cloned()),
            None if class.defaults.get(at).copied().unwrap_or(false) => {}
            None => return None,
        }
    }
    Some(deduced)
}

/// Is every class parameter either written in the returned argument list or defaulted? A class parameter pack is the
/// exception: its arguments are the expanded list, so the count can exceed the number of parameter names.
fn covers_the_class(
    class: &ClassTemplate,
    deduced: &[ComputedType],
    a_pack_is_involved: bool,
) -> bool {
    for (at, _) in class.parameters.iter().enumerate() {
        if at < deduced.len() {
            continue;
        }
        if class.defaults.get(at).copied().unwrap_or(false) {
            continue;
        }
        if a_pack_is_involved {
            continue;
        }
        return false;
    }
    true
}

/// Did a return argument leave a class or guide parameter standing? A `TemplateParameter` anywhere is the same
/// refusal, and a name the lowering had to keep whole (`iterator_t<_Rng>` read as one `Named`) still spells the
/// parameter — so the names are compared as whole words rather than only at the top of the type.
fn leaves_a_parameter(deduced: &[ComputedType], parameters: &[String]) -> bool {
    deduced.iter().any(|argument| {
        argument.depends_on_a_parameter() || mentions_a_parameter(argument, parameters)
    })
}

fn mentions_a_parameter(type_of: &ComputedType, parameters: &[String]) -> bool {
    let names_a_parameter = |written: &str| {
        written
            .split(|character: char| !(character.is_alphanumeric() || character == '_'))
            .any(|word| parameters.iter().any(|parameter| parameter == word))
    };
    match type_of {
        ComputedType::Named(name) | ComputedType::TemplateParameter(name) => {
            names_a_parameter(name)
        }
        ComputedType::Generic(generic) => {
            names_a_parameter(&generic.name)
                || generic
                    .arguments
                    .iter()
                    .any(|argument| mentions_a_parameter(argument, parameters))
        }
        ComputedType::Pointer(to) | ComputedType::Pack(to) => mentions_a_parameter(to, parameters),
        ComputedType::Reference { to, .. } => mentions_a_parameter(to, parameters),
        ComputedType::Array { of, .. } => mentions_a_parameter(of, parameters),
        ComputedType::Qualified(qualified) => mentions_a_parameter(&qualified.of, parameters),
        ComputedType::ElaboratedRecord { of, .. } => mentions_a_parameter(of, parameters),
        ComputedType::Function(function) => {
            mentions_a_parameter(&function.returns, parameters)
                || function
                    .parameters
                    .iter()
                    .any(|parameter| mentions_a_parameter(parameter, parameters))
        }
        ComputedType::Primary(_) | ComputedType::Value(_) => false,
    }
}

/// **One resolved return argument** — the types the guide's returned class is instantiated with, from the bindings
/// its head matched.
fn a_resolved_return_argument(
    argument: &ReturnArgument,
    bindings: &Bindings,
) -> Option<Vec<ComputedType>> {
    match argument {
        ReturnArgument::Type(type_of) => {
            // **A pack used without its `...` is not an argument.** `Box(Ts)` is not an instantiation of a class
            // whose parameter is a pack, and a bare pack name left standing is refused rather than substituted with
            // one element.
            if let ComputedType::TemplateParameter(name) = type_of
                && bindings.packs.contains(name.as_str())
            {
                return None;
            }
            let substituted = type_of.substituted_by_bindings(&bindings.pairs());
            (!substituted.depends_on_a_parameter()).then_some(vec![substituted])
        }
        // **A pack expands into one argument per element the head bound.**
        ReturnArgument::Pack(name) => Some(bindings.values(name)?.to_vec()),
        // **A pack's length is a value**, and a value template argument is never a type — see [`a_number`].
        ReturnArgument::PackCount { pack, extra } => {
            let count = u64::try_from(bindings.values(pack)?.len()).ok()? + extra;
            Some(vec![a_number(&count.to_string())])
        }
    }
}

/// **A number as a template argument.** [`ComputedType::Value`] is the value node: it displays as the number, is
/// never a class name, and is only valid inside a template argument list.
fn a_number(written: &str) -> ComputedType {
    ComputedType::Value(Box::new(written.trim().into()))
}

/// **`sizeof...(P)` and `1 + sizeof...(P)`**, the two forms a standard-library array-like guide returns its extent
/// with — read from the expression's nodes, so the pack is a name and the `+` is an operator rather than text.
fn a_pack_count(expression: &CppSyntaxNode) -> Option<(String, u64)> {
    match CppSyntaxKind::from(expression.kind()) {
        CppSyntaxKind::UnaryExpr => a_sizeof_pack(expression).map(|pack| (pack, 0)),
        CppSyntaxKind::BinaryExpr => {
            if !writes_token(expression, CppTokenKind::Plus) {
                return None;
            }
            let mut operands = expression.children();
            let (first, second) = (operands.next()?, operands.next()?);
            if let Some(pack) = a_sizeof_pack(&first) {
                return Some((pack, an_integer(&second)?));
            }
            let pack = a_sizeof_pack(&second)?;
            Some((pack, an_integer(&first)?))
        }
        _ => None,
    }
}

/// **The pack `sizeof...(P)` counts** — the `P` of a `sizeof` that writes the ellipsis.
fn a_sizeof_pack(expression: &CppSyntaxNode) -> Option<String> {
    if !writes_token(expression, CppTokenKind::SizeofKeyword)
        || !writes_token(expression, CppTokenKind::Ellipsis)
    {
        return None;
    }
    let type_id = expression.children().find_map(CppTypeId::cast)?;
    sema::types::type_of_a_type_id(type_id.syntax())?
        .name()
        .map(str::to_string)
}

/// The number a literal operand writes — the `1` of `1 + sizeof...(P)`.
fn an_integer(node: &CppSyntaxNode) -> Option<u64> {
    if CppSyntaxKind::from(node.kind()) != CppSyntaxKind::LiteralExpr {
        return None;
    }
    let written: String = node
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| CppTokenKind::from(token.kind()) == CppTokenKind::IntegerLiteral)
        .map(|token| token.text().to_string())
        .collect();
    written.parse().ok()
}

/// A constructor row, kept alive for one deduction.
struct ProjectConstructor {
    fact: DeclFact,
    file: PathBuf,
}

/// **The constructors in a class's own direct rows** — filtered by the language's definition of a constructor: a
/// function whose name is the class's own.
fn constructors_in(
    index: &dyn TypeIndex,
    rows: &[FactRef],
    simple: &str,
) -> Vec<ProjectConstructor> {
    rows.iter()
        .filter_map(|row| {
            let fact = index.fact(*row)?;
            if fact.kind != DeclKind::Function || fact.name != simple {
                return None;
            }
            Some(ProjectConstructor {
                fact,
                file: index.path_of(row.file)?,
            })
        })
        .collect()
}

/// **C++20's aggregate deduction** — the class's data members paired with the braced elements in declaration order.
///
/// `std::array`'s one field is its storage (`_M_elems`, `T[N]`), so the array case is read as N elements of `T`
/// rather than as one field named after an implementation detail: the braced list initialises the array's elements,
/// and a reader is never shown `_M_elems`. A class with a constructor, a base, or a non-public field is not an
/// aggregate and answers nothing.
/// **The last candidate: a class whose data fields are written as its own parameters.** Unlike
/// [`an_aggregate_deduces`], this does not require the class to be an aggregate: it runs only after every explicit
/// guide and constructor failed, and it demands that every class parameter be bound by a field. `std::pair`'s
/// `_T1 first; _T2 second;` is the standard case, and a class whose constructors this reading cannot see is exactly
/// where a field-shaped implicit guide is the only evidence left.
fn a_field_pattern_deduces(
    index: &dyn TypeIndex,
    rows: &[FactRef],
    arguments: &[ComputedType],
    class: &ClassTemplate,
    known: &BTreeSet<String>,
) -> Option<Vec<ComputedType>> {
    if arguments.is_empty() {
        return None;
    }
    let mut fields: Vec<ComputedType> = Vec::new();
    for row in rows {
        let fact = index.fact(*row)?;
        if fact.kind != DeclKind::Variable
            || fact.modifiers.contains(DeclModifiers::STATIC)
            || matches!(fact.access, Some(Access::Private) | Some(Access::Protected))
        {
            continue;
        }
        fields.push(fact.type_of.as_computed()?);
    }
    if fields.len() != arguments.len() {
        return None;
    }
    let mut bindings = Bindings::default();
    for (field, argument) in fields.iter().zip(arguments) {
        let pattern = a_pattern(field, false, known);
        if pattern == Pattern::Unknown || !a_pattern_matches(&pattern, argument, &mut bindings) {
            return None;
        }
    }
    let deduced = the_class_arguments_from_bindings(class, &bindings)?;
    // A partial instantiation is not a deduction. This also keeps the fallback from answering a class whose fields
    // are only partly written in its parameters.
    (deduced.len() == class.parameters.len()).then_some(deduced)
}

fn an_aggregate_deduces(
    index: &dyn TypeIndex,
    rows: &[FactRef],
    arguments: &[ComputedType],
    class: &ClassTemplate,
    known: &BTreeSet<String>,
) -> Option<Vec<ComputedType>> {
    if class.has_bases || arguments.is_empty() {
        return None;
    }

    let mut fields: Vec<(usize, ComputedType)> = Vec::new();
    for row in rows {
        let fact = index.fact(*row)?;
        if fact.kind == DeclKind::Function {
            if fact.name == class.simple() {
                // A constructor means the braced list calls it, not the fields.
                return None;
            }
            if fact.modifiers.contains(DeclModifiers::VIRTUAL) {
                return None;
            }
            continue;
        }
        if fact.kind != DeclKind::Variable
            || fact.modifiers.contains(DeclModifiers::STATIC)
            || matches!(fact.access, Some(Access::Private) | Some(Access::Protected))
        {
            continue;
        }
        let Some(type_of) = fact.type_of.as_computed() else {
            continue;
        };
        fields.push((fact.name_range.start_offset, type_of));
    }
    fields.sort_by_key(|(at, _)| *at);
    if fields.is_empty() {
        return None;
    }

    let mut bindings = Bindings::default();

    // **One array field is the whole list**: `T _M_elems[N]` with `{6, 7, 8}` is `T = int`, `N = 3`.
    if let [(_, ComputedType::Array { of, extent })] = fields.as_slice() {
        let element = a_pattern(of, false, known);
        if element == Pattern::Unknown
            || arguments
                .iter()
                .any(|argument| !a_pattern_matches(&element, argument, &mut bindings))
        {
            return None;
        }
        match extent {
            ArrayExtent::Literal(extent) if *extent == arguments.len() as u64 => {}
            ArrayExtent::Literal(_) | ArrayExtent::Unspecified => return None,
            ArrayExtent::Written(written) => {
                let written = written.trim();
                if known.contains(written) {
                    if !bindings.bind(written, &a_number(&arguments.len().to_string())) {
                        return None;
                    }
                } else if written.parse::<u64>().ok() != Some(arguments.len() as u64) {
                    return None;
                }
            }
        }
        return the_class_arguments_from_bindings(class, &bindings);
    }

    if fields.len() != arguments.len() {
        return None;
    }
    for ((_, field), argument) in fields.iter().zip(arguments) {
        let pattern = a_pattern(field, false, known);
        if !a_pattern_matches(&pattern, argument, &mut bindings) {
            return None;
        }
    }
    the_class_arguments_from_bindings(class, &bindings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::types::PrimaryType;
    use cpp_parser::CppParser;
    use cpp_parser::ParserConfig;

    /// Every guide in one parsed source, read from its tree alone.
    fn guides_in(source: &str, simple: &str) -> Vec<DeductionGuide> {
        let tree = CppParser::parse(source, ParserConfig::default());
        deduction_guides_in(&tree.get_red_root(), simple)
    }

    /// **A guide's returned `sizeof...` is a value, not a name.** `Counter<sizeof...(Ts)>` reads as
    /// [`ReturnArgument::PackCount`], and the argument it produces is [`ComputedType::Value`] — the node a value
    /// template argument is, never a `Named` spelling of the expression.
    #[test]
    fn a_pack_count_resolves_to_a_value_template_argument() {
        let source = "\
template <class... Ts>
struct Counter { };
template <class... Ts>
Counter(Ts...) -> Counter<sizeof...(Ts)>;
";
        let guides = guides_in(source, "Counter");
        assert_eq!(guides.len(), 1, "the guide declaration is read");
        assert!(
            matches!(
                guides[0].return_arguments.as_slice(),
                [ReturnArgument::PackCount { pack, extra: 0 }] if pack == "Ts"
            ),
            "`sizeof...(Ts)` is the pack's length: {:?}",
            guides[0].return_arguments
        );

        let mut bindings = Bindings::default();
        bindings.mark_pack("Ts");
        bindings.bind_pack_element("Ts", &ComputedType::Primary(PrimaryType::Int));
        bindings.bind_pack_element("Ts", &ComputedType::Named(SmolStr::new("std::string")));
        let deduced = a_resolved_return_argument(&guides[0].return_arguments[0], &bindings)
            .expect("the pack's length resolves");
        assert!(
            matches!(deduced.as_slice(), [ComputedType::Value(written)] if written.as_str() == "2"),
            "a pack's length is a `Value`: {deduced:?}"
        );
        assert_eq!(deduced[0].class_name(), None, "a value is not a class");
    }

    /// **A template argument that writes an expression is not a type.** `sizeof...(Ts)` is a `CppTemplateArg` with
    /// an expression and no type-id, and a guide returning it is a [`ReturnArgument::PackCount`] — never a
    /// `Type(Named("sizeof...(Ts)"))` that some later reader would have to parse.
    #[test]
    fn an_expression_template_argument_is_not_a_named_type() {
        let source = "\
template <class... Ts>
struct Counter { };
template <class... Ts>
Counter(Ts...) -> Counter<sizeof...(Ts)>;
";
        let tree = CppParser::parse(source, ParserConfig::default());
        let argument = tree
            .get_red_root()
            .descendants()
            .filter_map(CppTemplateArg::cast)
            .next()
            .expect("a template argument");
        assert!(
            argument.get_type_id().is_none(),
            "an expression argument writes no type-id"
        );
        assert!(
            argument.get_expr().is_some(),
            "`sizeof...(Ts)` is an expression"
        );

        let guides = guides_in(source, "Counter");
        assert!(
            guides[0].return_arguments.iter().any(|argument| matches!(
                argument,
                ReturnArgument::PackCount { pack, extra: 0 } if pack == "Ts"
            )),
            "the expression is a structured pack count: {:?}",
            guides[0].return_arguments
        );
        assert!(
            !guides[0].return_arguments.iter().any(|argument| matches!(
                argument,
                ReturnArgument::Type(ComputedType::Named(name)) if name.contains("sizeof")
            )),
            "an expression argument never becomes a `Named` type: {:?}",
            guides[0].return_arguments
        );
    }

    /// **`enable_if_t<cond, T>` and a pack expansion are structures.** The first contributes its last type argument
    /// — the condition is a value — and `Rest...` contributes the pack, not the word `Rest...`.
    #[test]
    fn an_enable_if_return_and_a_pack_expansion_are_structural() {
        let source = "\
template <class T, class... Rest>
struct array { };
template <class T, class... Rest>
array(T, Rest...) -> array<enable_if_t<(sizeof...(Rest) != 0), T>, Rest...>;
";
        let guides = guides_in(source, "array");
        assert_eq!(guides.len(), 1, "the guide declaration is read");
        assert!(
            matches!(
                guides[0].return_arguments.as_slice(),
                [ReturnArgument::Type(ComputedType::TemplateParameter(first)), ReturnArgument::Pack(pack)]
                    if first.as_str() == "T" && pack == "Rest"
            ),
            "`enable_if_t`'s payload is `T` and the expansion is the pack: {:?}",
            guides[0].return_arguments
        );
    }
}

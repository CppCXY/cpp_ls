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
//!   already has, or the declaring file's tree through the session's resolver. A guide is a `Declaration` with a
//!   `TrailingReturnType`; its head and tail are split from the declaration's **text**, which is a spelling the file
//!   wrote rather than a type that has been through Display and back. No type is parsed from a type's rendering.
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
//! # A value argument has no shape of its own
//!
//! `std::array<int, 3>` has a **value** template argument, and [`ComputedType`] models values with `Named` and `Generic`
//! only — there is no `Value` variant. The count is therefore represented as `ComputedType::Named("3")`: it displays
//! as `3`, it takes part in equality as the spelling does, and no query mistakes it for a class because the class
//! questions are asked with `class_name`, which a bare number answers but nothing declares. That is a deliberate
//! use of the existing model rather than a second one; see [`a_number`].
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
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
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
    index: &ProjectIndex,
    declaring: &mut dyn FnMut(&Path) -> Option<FileView>,
    scopes: &ScopeTree,
    root: &CppSyntaxNode,
    path: &Path,
    class_as_written: &str,
    arguments: &[ComputedType],
    initialization: Initialization,
) -> Option<ComputedType> {
    let class = the_class_template(index, path, class_as_written)?;
    let mut candidates: Vec<Vec<ComputedType>> = Vec::new();
    let known: BTreeSet<String> = class.parameters.iter().cloned().collect();

    // **The guides in the file that declares the class** — the one tree this request already holds when it is this
    // file, or the declaring file's tree through the session's resolver otherwise. Reading one file rather than both
    // is what the rule says a guide is: a declaration written beside the class, not a second spelling somewhere in the
    // translation unit.
    let in_the_declaring_file =
        normalize_path(&class.file, cfg!(windows)) == normalize_path(path, cfg!(windows));
    if in_the_declaring_file {
        for guide in deduction_guides_in(root, class.simple()) {
            if let Some(deduced) = a_guide_deduces(&guide, arguments, initialization, &class) {
                candidates.push(deduced);
            }
        }
    } else if let Some(view) = declaring(&class.file) {
        for guide in deduction_guides_in(&view.root, class.simple()) {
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
    let direct = match own_members_of(index, scopes, root, path, &class.spelling) {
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
    if candidates.is_empty()
        && initialization == Initialization::Braced
        && let Some(deduced) = an_aggregate_deduces(index, &direct, arguments, &class, &known)
    {
        candidates.push(deduced);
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
fn the_class_template(index: &ProjectIndex, path: &Path, written: &str) -> Option<ClassTemplate> {
    if written.contains('<') || written.trim().is_empty() {
        return None;
    }

    let mut declared = index.definitions(written, path).value().and_then(|found| {
        found.found.into_iter().find(|candidate| {
            index
                .definition_fact(candidate)
                .is_some_and(|fact| fact.kind == DeclKind::Type && !fact.parameters().is_empty())
        })
    });
    if declared.is_none()
        && let Some(found) = index.definition(written, path).value()
        && index
            .definition_fact(&found)
            .is_some_and(|fact| fact.kind == DeclKind::Type && !fact.parameters().is_empty())
    {
        declared = Some(found);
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
pub(crate) fn names_a_class_template(index: &ProjectIndex, path: &Path, written: &str) -> bool {
    the_class_template(index, path, written).is_some()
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

/// A guide declaration, read as its head parameters and its written return arguments.
#[derive(Clone, Debug)]
struct DeductionGuide {
    parameters: Vec<HeadParameter>,
    /// The `…` inside `Class<…>`, still as the file wrote it — resolved against the bindings after the head matches.
    return_arguments: Vec<String>,
    /// The guide's own template parameters, including packs — the names its head and tail share.
    template_parameters: BTreeSet<String>,
    packs: BTreeSet<String>,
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

/// **Every guide written in this tree whose name is the class's.** A guide is a `Declaration` with a
/// `TrailingReturnType` — the grammar's own shape for `M(I) -> M<I>;` — and the name filter keeps a function's
/// ordinary trailing return type out.
fn deduction_guides_in(root: &CppSyntaxNode, simple: &str) -> Vec<DeductionGuide> {
    let mut guides = Vec::new();
    for declaration in root.descendants() {
        if CppSyntaxKind::from(declaration.kind()) != CppSyntaxKind::Declaration
            || !declaration
                .descendants()
                .any(|node| CppSyntaxKind::from(node.kind()) == CppSyntaxKind::TrailingReturnType)
        {
            continue;
        }
        let text = declaration.text().to_string();
        if !text.contains(simple) {
            continue;
        }
        if let Some(guide) = a_guide_from(&text, simple) {
            guides.push(guide);
        }
    }
    guides
}

/// Read one guide's **text** — the head parameter list and the class it returns. A guide's text is a spelling the
/// file wrote, so splitting it is the same kind of reading the declaration readers do; no type goes through
/// `Display` and back.
fn a_guide_from(text: &str, simple: &str) -> Option<DeductionGuide> {
    let (head, tail) = text.split_once("->")?;
    let head = head.trim();
    let tail = tail.trim().trim_end_matches(';').trim();

    let close = head.rfind(')')?;
    let open = the_open_parenthesis_of(head, close)?;
    let name = head[..open]
        .rsplit(|character: char| character.is_whitespace() || character == '>')
        .find(|word| !word.is_empty())?;
    if name.rsplit("::").next().unwrap_or(name) != simple {
        return None;
    }

    let template_parameters = the_names_in_a_template_head(head);
    let packs = the_packs_in_a_template_head(head);
    let parameter_text = head[open + 1..close].trim();
    let mut parameters = Vec::new();
    for written in sema::builtins::split_arguments(parameter_text) {
        let (written, has_default) = without_a_default(&written);
        let written = the_type_of_a_written_parameter(&written, &template_parameters);
        parameters.push(HeadParameter {
            pattern: a_pattern(&written, &template_parameters),
            has_default,
        });
    }

    let return_arguments = the_returned_arguments(tail, simple)?;
    Some(DeductionGuide {
        parameters,
        return_arguments,
        template_parameters,
        packs,
    })
}

/// **The `(` that opens the guide's parameter list**, matching the `)` at `close`. Parentheses inside the parameters
/// (`void (*fn)(int)`) are balanced, so counting is the whole of the rule.
fn the_open_parenthesis_of(head: &str, close: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, character) in head[..=close].char_indices().rev() {
        match character {
            ')' => depth += 1,
            '(' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
    }
    None
}

/// The template head of a guide, cut into its parameter declarations. The head of a normal declaration has no
/// `template`, and then this is empty — a non-template guide (`Box(int) -> Box<int>;`) has no names to recognise.
fn the_template_head_of(head: &str) -> Option<&str> {
    let at = head.find("template")?;
    let rest = head[at + "template".len()..].trim_start();
    let rest = rest.strip_prefix('<')?;
    let mut depth = 1usize;
    for (index, character) in rest.char_indices() {
        match character {
            '<' => depth += 1,
            '>' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(&rest[..index]);
                }
            }
            _ => {}
        }
    }
    None
}

fn the_names_in_a_template_head(head: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Some(inner) = the_template_head_of(head) else {
        return names;
    };
    for parameter in sema::builtins::split_arguments(inner) {
        let (parameter, _) = without_a_default(&parameter);
        if let Some(name) = the_name_of_a_template_parameter(parameter.trim()) {
            names.insert(name.to_string());
        }
    }
    names
}

fn the_packs_in_a_template_head(head: &str) -> BTreeSet<String> {
    let mut packs = BTreeSet::new();
    let Some(inner) = the_template_head_of(head) else {
        return packs;
    };
    for parameter in sema::builtins::split_arguments(inner) {
        let (parameter, _) = without_a_default(&parameter);
        if !parameter.contains("...") {
            continue;
        }
        if let Some(name) = the_name_of_a_template_parameter(parameter.trim()) {
            packs.insert(name.to_string());
        }
    }
    packs
}

/// **The name a template-parameter declaration introduces**, or `None` for an unnamed one.
///
/// `typename T`, `class... Ts` and `auto N` each have a type word and then the name; a declaration that is just
/// `int` or `typename` names nothing, and reading the keyword as a name would turn a concrete `int` parameter in a
/// guide's head into a parameter that binds every element.
fn the_name_of_a_template_parameter(parameter: &str) -> Option<&str> {
    let mut words = parameter.split_whitespace();
    words.next()?;
    words.next()?;
    the_last_identifier(parameter)
}

/// The last identifier in a template-parameter declaration: `typename T` → `T`, `class... Ts` → `Ts`, `int N` → `N`.
fn the_last_identifier(written: &str) -> Option<&str> {
    written
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .rfind(|word| !word.is_empty())
}

/// **The class the guide returns, and the arguments it returns it with** — `Box<T>` → `["T"]`, `Box` → `[]`. A return
/// that is not this class is not a guide for it, however it is spelled.
fn the_returned_arguments(tail: &str, simple: &str) -> Option<Vec<String>> {
    let tail = tail.strip_prefix("typename ").unwrap_or(tail).trim();
    let (name, arguments) = match tail.find('<') {
        Some(open) if tail.ends_with('>') => {
            let name = tail[..open].trim();
            let inside = tail[open + 1..tail.len() - 1].trim();
            (
                name,
                if inside.is_empty() {
                    Vec::new()
                } else {
                    sema::builtins::split_arguments(inside)
                },
            )
        }
        _ => (tail, Vec::new()),
    };
    if name.rsplit("::").next().unwrap_or(name) != simple {
        return None;
    }
    Some(arguments)
}

/// `T value` → `T`, `const T& value` → `const T&`, `T...` → `T...`. The rules are deliberately narrow: a guide's
/// parameters are types, and a trailing word is a name only when what precedes it is one of the shapes a type ends
/// with or is exactly a parameter of the guide's own head.
fn the_type_of_a_written_parameter(written: &str, known: &BTreeSet<String>) -> String {
    let written = written.trim();
    let Some((last, before)) = written.rsplit_once(char::is_whitespace) else {
        return written.to_string();
    };
    let before = before.trim_end();
    let looks_like_a_name = last
        .chars()
        .all(|character| character.is_alphanumeric() || character == '_')
        && !known.contains(last)
        && (known.contains(before)
            || before.ends_with('&')
            || before.ends_with('*')
            || before.ends_with('>')
            || before.ends_with("...")
            || before.ends_with(']'));
    if looks_like_a_name {
        before.to_string()
    } else {
        written.to_string()
    }
}

/// Split `T = int` into `("T", true)`, at an `=` that is not inside brackets — `enable_if_t<(N >= 1), T>` has no
/// default, and its `>` is inside a parenthesis that is already open.
fn without_a_default(written: &str) -> (String, bool) {
    let mut depth = 0usize;
    for (at, character) in written.char_indices() {
        match character {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            '=' if depth == 0 => {
                let before = written[..at].trim();
                return (before.to_string(), true);
            }
            _ => {}
        }
    }
    (written.trim().to_string(), false)
}

/// **The pattern a written head parameter stands for.** The type is read with the crate's one spelling parser, then
/// the wrappers that do not change what a template parameter stands for — `const`, `&`, `&&`, `...` — are stripped.
fn a_pattern(written: &str, known: &BTreeSet<String>) -> Pattern {
    a_pattern_of(&parse_type_spelling(written), false, known)
}

fn a_pattern_of(type_of: &ComputedType, pack: bool, known: &BTreeSet<String>) -> Pattern {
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
    for written in &guide.return_arguments {
        deduced.extend(a_return_argument(written, guide, &bindings)?);
    }
    // **A parameter left standing anywhere is not a deduction.** The class's names and the guide's own are one set
    // here: `iterator_t<_Rng>` in a return type is as unresolved as a bare `_Rng`, and a nested spelling this layer
    // could not take apart keeps the word rather than marking a `TemplateParameter`.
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
    index: &ProjectIndex,
    constructor: &ProjectConstructor<'_>,
    arguments: &[ComputedType],
    initialization: Initialization,
    class: &ClassTemplate,
    known: &BTreeSet<String>,
) -> Option<Vec<ComputedType>> {
    let mut parameters = Vec::new();
    for parameter in index.parameter_facts_of(constructor.file, constructor.fact) {
        let type_of = index.parameter_type(parameter)?;
        parameters.push(HeadParameter {
            pattern: a_pattern_of(&type_of, parameter.pack, known),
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
/// refusal, and a **nested spelling** the reader could not take apart (`iterator_t<_Rng>`) keeps the word inside a
/// `Named` — so the names are compared as whole words rather than only at the top of the type.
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
        ComputedType::Primary(_) => false,
    }
}

/// **One resolved return argument** — a template parameter, a pack expansion, a pack's element count, an
/// `enable_if_t<cond, T>`'s last argument, a literal number, or an ordinary type the file wrote.
fn a_return_argument(
    written: &str,
    guide: &DeductionGuide,
    bindings: &Bindings,
) -> Option<Vec<ComputedType>> {
    let written = written.trim();
    if let Some(count) = a_pack_count(written, bindings) {
        return Some(vec![a_number(&count)]);
    }
    if let Some(last) = the_last_argument_of_enable_if(written) {
        return a_return_argument(&last, guide, bindings);
    }
    if let Some(base) = written.strip_suffix("...") {
        let base = base.trim();
        if let Some(values) = bindings.values(base) {
            return Some(values.to_vec());
        }
        return None;
    }
    if let Some(values) = bindings.values(written) {
        if values.len() == 1 && !bindings.packs.contains(written) {
            return Some(vec![values[0].clone()]);
        }
        return None;
    }
    if written.chars().all(|character| character.is_ascii_digit()) && !written.is_empty() {
        return Some(vec![a_number(written)]);
    }

    // An ordinary type: `bool`, `std::string`, `T*`. The guide's own names are marked as template parameters and
    // substituted structurally, so `T*` is a pointer to what `T` bound and `Box<T>` keeps its arguments.
    let parsed = parse_type_spelling(written);
    let names: Vec<&str> = guide
        .template_parameters
        .iter()
        .map(String::as_str)
        .collect();
    let parsed = sema::types::with_template_parameters(parsed, &names);
    let substituted = parsed.substituted_by_bindings(&bindings.pairs());
    if substituted.depends_on_a_parameter() {
        return None;
    }
    Some(vec![substituted])
}

/// **A number as the type model can carry it.** There is no value variant in [`ComputedType`]; a value template
/// argument is represented by a [`ComputedType::Named`] holding its spelling, which displays as the number and is
/// never mistaken for a class by a name lookup. This is the one place that representation is minted.
fn a_number(written: &str) -> ComputedType {
    ComputedType::named(written.trim(), Vec::new())
}

/// **`sizeof...(P)` and `1 + sizeof...(P)`**, the two forms a standard-library array-like guide returns its extent
/// with. The pack's binding is what the count is read from.
fn a_pack_count(written: &str, bindings: &Bindings) -> Option<String> {
    let compact: String = written
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    let marker = "sizeof...(";
    let at = compact.find(marker)?;
    let prefix = &compact[..at];
    let rest = &compact[at + marker.len()..];
    let close = rest.find(')')?;
    let name = &rest[..close];
    let suffix = &rest[close + 1..];
    let count = bindings.values(name)?.len();
    let extra = match (prefix, suffix) {
        ("", "") | ("", "+0") => 0,
        ("1+", "") | ("", "+1") => 1,
        _ => return None,
    };
    Some((count + extra).to_string())
}

/// **The last type argument of `enable_if_t<cond, T>`** — the argument the standard's guides return `T` through. A
/// type that is not that shape answers `None`, and the ordinary substitution below reads it.
fn the_last_argument_of_enable_if(written: &str) -> Option<String> {
    let written = written.strip_prefix("typename ").unwrap_or(written).trim();
    if !written.ends_with('>') {
        return None;
    }
    let open = written.find('<')?;
    let name = written[..open].trim().rsplit("::").next()?;
    if name != "enable_if_t" {
        return None;
    }
    let inside = written[open + 1..written.len() - 1].trim();
    sema::builtins::split_arguments(inside).pop()
}

/// A constructor row, kept alive for one deduction.
struct ProjectConstructor<'a> {
    fact: &'a DeclFact,
    file: &'a Path,
}

/// **The constructors in a class's own direct rows** — filtered by the language's definition of a constructor: a
/// function whose name is the class's own.
fn constructors_in<'a>(
    index: &'a ProjectIndex,
    rows: &'a [FactRef],
    simple: &str,
) -> Vec<ProjectConstructor<'a>> {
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
fn an_aggregate_deduces(
    index: &ProjectIndex,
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
        let element = a_pattern_of(of, false, known);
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
        let pattern = a_pattern_of(field, false, known);
        if !a_pattern_matches(&pattern, argument, &mut bindings) {
            return None;
        }
    }
    the_class_arguments_from_bindings(class, &bindings)
}

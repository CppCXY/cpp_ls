//! **What a type is**, as a shape rather than as a spelling.
//!
//! Everything around this module used to speak about types in `String`s: a declaration recorded the type it was
//! written with, a member access asked a class by the spelling it read, and the inference layer built answers by
//! cutting and pasting those strings (`pointee_type_name`, `element_type_name`, `auto_substituted`). That works
//! while a type is one word and comes apart the moment it is not — and it comes apart **silently**, because the
//! failure mode is a `String` that looks like a type and is not one:
//!
//! ```text
//! std::map<std::string, int>   handed to a class query whole              → nothing declares `std::map<std::string, int>`
//! _Cont>                       a template argument whose cut went wrong   → nothing declares `_Cont>`
//! const [[nodiscard]] …        attributes and specifiers left in          → not a type at all
//! ```
//!
//! # One type definition
//!
//! [`ComputedType`] is the crate's **only** type value; this module holds the syntax and spelling readers that
//! construct it, and [`crate::index::types::semantics`] holds the questions it answers. The computed forms are:
//!
//! ```text
//! ComputedType::Primary(PrimaryType)          `int`, `unsigned long long`, `bool`
//! ComputedType::Named(name)                   `Widget`, `T` — a name with no template arguments
//! ComputedType::Generic { name, arguments }   `std::vector<int>`, `std::pair<int, int>`
//! ComputedType::TemplateParameter(name)       `T` in a context where nothing has said what it stands for
//! ComputedType::ElaboratedRecord { tag, of }  `struct point`, `union value` — C's tag, kept on the type
//! ComputedType::Pointer(to)                   `Widget*`
//! ComputedType::Reference { to, rvalue }      `Widget&`, `Widget&&`
//! ComputedType::Array { of, extent }          `int[4]`, `int[]`, `int[COUNT]`
//! ComputedType::Function(function)            `int(int)`, `int (*)(int)`
//! ComputedType::Pack(of)                      `Args...`
//! ComputedType::Qualified(of)                 `const Widget`, `volatile int`
//! ```
//!
//! Three of those exist for reasons worth stating, because each replaced a bug rather than a gap:
//!
//! * **`Named` carries a name without its arguments and `Generic` beside it**, which is the one distinction a
//!   member query needs: `std::vector<int>` is a *type*, `std::vector` is the *class* whose members it has, and a
//!   query handed the first answered "nothing declares it" — true, and useless.
//! * **`Primary` is separate from `Named`** so that `int` is not a class called `int`. Reading it as a name made a
//!   member access on an `int` ask the index for a class by that name and report *"not declared here"*, which a
//!   reader takes as "this class is missing" rather than "this is not a class".
//! * **`Qualified` is a wrapper** rather than a flag, because a qualifier belongs to the type it is written on:
//!   `const Widget*` and `Widget* const` are the same three words in two places and two different types, and only
//!   the position tells them apart.
//!
//! A name is carried as a `SmolStr` and displayed with its own spelling: a consumer shows the type a user, and the
//! answer must be *what the file wrote* — `std::size_t` and `unsigned long long` are one type and two different
//! things to read. An **alias** is a name, not a definition: `using Int = int;` makes `Int` a type whose structure
//! this layer does not have unless it resolves the alias, which is the index's job and a separate question. Equality
//! is structural, and this layer does not resolve aliases.
//!
//! # The two ways in
//!
//! ```text
//! type_of_declaration(specifiers, declarator, name)   the syntax: what a declaration wrote
//! parse_type_spelling("std::vector<int>")             the text: what a fact/display boundary handed back
//! ```
//!
//! Both are needed and neither can replace the other: a declaration in the file being edited has syntax and no need
//! of a spelling, while a string that genuinely came from outside (a display consumer, a cooked rendering) has no
//! tree. The syntax reader guarantees exactly one thing — [`ComputedType::class_name`] — because everything else it
//! could get wrong is recoverable and a wrong class name is not.
//!
//! # What this deliberately does not do
//!
//! No alias resolution, no template instantiation, no `typedef` chasing, no overload resolution. Each of those is a
//! query against the index and belongs where the index is; this module is the shape they are asked about. What it
//! *does* offer towards them is [`ComputedType::substituted`], which pairs a class template's parameters with the
//! arguments a use wrote — the operation an instantiation would start from, and the one that makes
//! `std::vector<T>::size_type` answerable once `T` is known.

use crate::index;
use crate::index::types::{ArrayExtent, ComputedType, FunctionType, PrimaryType, QualifiedType};
use crate::sema;
use crate::summary::{ConstraintArgument, ConstraintFact};
use cpp_parser::CppAstNode;
use cpp_parser::CppBuiltinType;
use cpp_parser::CppDeclSpecifierSeq;
use cpp_parser::CppDeclaration;
use cpp_parser::CppDeclarator;
use cpp_parser::CppInitDeclarator;
use cpp_parser::CppNameExpr;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::CppSpliceExpr;
use cpp_parser::CppTemplateArg;
use cpp_parser::CppTemplateParam;
use cpp_parser::CppTemplateType;
use cpp_parser::CppTokenKind;
use cpp_parser::CppTypeId;
use cpp_parser::SourceRange;
use cpp_parser::is_trivia;
use cpp_parser::source_range;
use cpp_parser::subtree_text_spaced;
use cpp_parser::typed_descendants;
use cpp_parser::{CppArrayType, CppExpr};
use smol_str::SmolStr;
use std::sync::Arc;

use cpp_parser::{CppSyntaxKind, CppSyntaxNode};

/// **The qualifiers written on a type**, re-exported from the computed type module that now owns the type
/// model: `sema::types` keeps the parser, and [`ComputedType`] answers the semantic questions.
pub use crate::index::types::semantics::{Qualifiers, RecordTag};

/// What a set of template parameter names stands for, by name — the map [`ComputedType::substituted`] reads.
///
/// A newtype over slices rather than a `HashMap`, because of how it is built and used: a class template's
/// parameters are a short list in declaration order, the caller has just read them, and linear search over four
/// names is faster than hashing them. It also makes the *pairing* explicit — the names and the arguments are two
/// lists that must line up — which is the thing a bug here would get wrong.
#[derive(Debug, Clone, Copy)]
pub struct TypeSubstitutions<'a, N: AsRef<str> = String> {
    names: &'a [N],
    arguments: &'a [ComputedType],
    /// **What a parameter with no argument stands for** — the declaration's own default, already parsed and already
    /// substituted with the arguments the use wrote, so `template <class T, class U = T>` and `twice<float>` give
    /// `U` the meaning `float`. Empty when the caller has no defaults, which is every caller that has no declaration
    /// in hand.
    defaults: &'a [ComputedType],
}

impl<'a, N: AsRef<str>> TypeSubstitutions<'a, N> {
    pub fn new(names: &'a [N], arguments: &'a [ComputedType]) -> TypeSubstitutions<'a, N> {
        TypeSubstitutions {
            names,
            arguments,
            defaults: &[],
        }
    }

    /// **[`TypeSubstitutions::new`] that falls back to the parameter's own default** for a use that wrote fewer
    /// arguments than the declaration has parameters — `std::vector<int>` is `vector<_Ty, _Alloc>` with `_Alloc`
    /// defaulted, and `twice<float>` writes one argument for two.
    pub fn with_defaults(
        names: &'a [N],
        arguments: &'a [ComputedType],
        defaults: &'a [ComputedType],
    ) -> TypeSubstitutions<'a, N> {
        TypeSubstitutions {
            names,
            arguments,
            defaults,
        }
    }

    /// What `name` stands for, if this map says.
    ///
    /// A parameter with **no** argument is mapped to nothing rather than to itself: `std::vector` written without
    /// arguments is not a `std::vector<T>` whose `T` happens to be called `T`, and answering the parameter name
    /// would be answering with a placeholder as if it were a type. A parameter with a **default** stands for the
    /// default, unless the default is the parameter itself (a spelling this layer cannot expand).
    pub fn get(&self, name: &str) -> Option<&ComputedType> {
        let at = self.names.iter().position(|parameter| {
            let parameter = parameter.as_ref();
            !parameter.is_empty() && parameter == name
        })?;
        if let Some(argument) = self.arguments.get(at) {
            return Some(argument);
        }
        let default = self.defaults.get(at)?;
        let stands_for_itself = default
            .class_name()
            .is_some_and(|class| class == name && default.arguments().is_empty());
        (!stands_for_itself).then_some(default)
    }

    /// **The arguments the call passed, in the order they were written.**
    ///
    /// A *pack* has no single substitution — `template <typename... Values>` with `sum_of(1, 2.5)` pairs `Values` with the
    /// first argument — so a reader that needs the whole list (the type of a fold expression, which is what `+` widens all
    /// of them to) asks for it here rather than going through [`TypeSubstitutions::get`].
    pub fn arguments(&self) -> &'a [ComputedType] {
        self.arguments
    }
}

/// **A substitution the caller owns** — the same pairing as [`TypeSubstitutions`], with the lists held rather than
/// borrowed.
///
/// The two exist because they are built in two different places, and the difference is lifetime rather than taste:
/// a caller that has the names and the arguments **in hand** (a query holding an argument list it just read) passes
/// slices and borrows nothing; a caller that had to *ask* for the names (a member lookup, whose parameter list is
/// the declaring file's) has a `Vec` of its own and needs a map that outlives the call. Making one type do both
/// would mean every caller allocating, and the ordinary case here is a class that is not a template at all.
#[derive(Debug, Clone, Default)]
pub struct TypeBindings {
    names: Vec<String>,
    arguments: Vec<ComputedType>,
}

impl TypeBindings {
    /// The pairing of a class template's parameters with the arguments a use wrote.
    ///
    /// The pairing is **positional**, and a mismatch in length is not an error to report: `std::vector` written
    /// without arguments has no argument for `_Ty`, and a parameter with nothing to stand for stays itself. See
    /// [`TypeBindings::is_empty`] for the ordinary case.
    pub fn new(names: Vec<String>, arguments: Vec<ComputedType>) -> TypeBindings {
        TypeBindings { names, arguments }
    }

    /// Nothing to substitute — an ordinary class, or a class template written without arguments.
    ///
    /// Asked before anything else by a caller about to walk a member's type, because it is the common case by a wide
    /// margin and because a substitution that changes nothing is work whose result a reader would have to compare to
    /// be sure of.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() || self.arguments.is_empty()
    }

    /// **The arguments the use wrote**, in the order the class declares its parameters.
    ///
    /// A caller that has only a *spelling* of the class (`std::map`, from a member's `scope`) can rebuild it with them —
    /// `std::map<std::string, LuaTokenKind, …>` — which is what a qualifier inside the member's own return type needs in
    /// order to resolve: `_Tree<_Tmap_traits<_Kty, _Ty, …>>` names parameters that only the arguments can stand for.
    /// See `what_a_call_has`, which is the first caller.
    pub fn arguments(&self) -> &[ComputedType] {
        &self.arguments
    }

    pub fn as_substitutions(&self) -> TypeSubstitutions<'_> {
        TypeSubstitutions::new(&self.names, &self.arguments)
    }

    /// `written` with every parameter in this map replaced — the whole reason the map exists.
    ///
    /// Takes and returns a `ComputedType` rather than a spelling because the spellings are exactly what cannot be
    /// substituted textually: `_Ty&` and `_Ty*` and `std::vector<_Ty>` all contain the same four characters, and
    /// replacing them by text would also rewrite a class actually called `_Ty&` — or, in a real header, `_Ty` inside
    /// a longer identifier.
    pub fn applied_to(&self, written: &ComputedType) -> ComputedType {
        if self.is_empty() {
            return written.clone();
        }

        written.substituted(&self.as_substitutions())
    }
}

/// **A parsed type with the declaration's template parameters marked as such.**
///
/// [`parse_type_spelling`] reads a spelling with no scope around it, so a bare `T` comes back as a class *named* `T`.
/// A stored member type written `T&` has to substitute when a member list instantiates the class, and
/// [`ComputedType::substituted`] only replaces [`ComputedType::TemplateParameter`] — so the names the declaration
/// itself lists are rewritten here, before the value is stored on a fact.
///
/// This is a **construction-edge** step: the input is the written spelling of one declaration, and its parameter list
/// is in hand. A name with arguments (`T<int>`) is left alone, because a type parameter takes no arguments unless the
/// parameter is a template-template parameter, which this layer does not model.
pub fn with_template_parameters<N: AsRef<str>>(
    written: ComputedType,
    parameters: &[N],
) -> ComputedType {
    let names_a_parameter =
        |name: &str| !parameters.is_empty() && parameters.iter().any(|one| one.as_ref() == name);
    match written {
        ComputedType::Named(name) if !name.is_empty() && names_a_parameter(&name) => {
            ComputedType::TemplateParameter(name)
        }
        ComputedType::Named(_) | ComputedType::Primary(_) | ComputedType::Value(_) => written,
        ComputedType::Generic(generic) => {
            ComputedType::Generic(Arc::new(index::types::GenericType {
                name: generic.name.clone(),
                arguments: generic
                    .arguments
                    .iter()
                    .map(|argument| with_template_parameters(argument.clone(), parameters))
                    .collect(),
            }))
        }
        ComputedType::Pointer(to) => ComputedType::Pointer(Arc::new(with_template_parameters(
            (*to).clone(),
            parameters,
        ))),
        ComputedType::Reference { to, rvalue } => ComputedType::Reference {
            to: Arc::new(with_template_parameters((*to).clone(), parameters)),
            rvalue,
        },
        ComputedType::Array { of, extent } => ComputedType::Array {
            of: Arc::new(with_template_parameters((*of).clone(), parameters)),
            extent,
        },
        ComputedType::Function(function) => ComputedType::Function(Arc::new(FunctionType {
            returns: Arc::new(with_template_parameters(
                (*function.returns).clone(),
                parameters,
            )),
            parameters: function
                .parameters
                .iter()
                .map(|parameter| with_template_parameters(parameter.clone(), parameters))
                .collect(),
        })),
        ComputedType::Pack(of) => ComputedType::Pack(Arc::new(with_template_parameters(
            (*of).clone(),
            parameters,
        ))),
        ComputedType::Qualified(qualified) => ComputedType::Qualified(Arc::new(QualifiedType {
            of: Arc::new(with_template_parameters(
                (*qualified.of).clone(),
                parameters,
            )),
            is_const: qualified.is_const,
            is_volatile: qualified.is_volatile,
        })),
        // See [`ComputedType::substituted`]: a tag written before a name stays before whatever that name became.
        ComputedType::ElaboratedRecord { tag, of } => ComputedType::ElaboratedRecord {
            tag,
            of: Arc::new(with_template_parameters((*of).clone(), parameters)),
        },
        ComputedType::TemplateParameter(_) => written,
    }
}

/// **Read a type out of a spelling.**
///
/// This is the **one spelling parser boundary** in the crate. It is the inverse of [`ComputedType`]'s `Display`, and
/// it is deliberately a *reading* rather than a validator: it takes the spelling, peels the operators off the outside
/// in, and answers with the shape. What it cannot recognise becomes a [`ComputedType::Named`] holding the spelling,
/// which is what makes it usable on the shapes this layer does not model.
///
/// # Why it exists at all, when the syntax is the better source
///
/// Because some values genuinely arrive as text and have no tree:
///
/// ```text
/// a spelling a display/consumer handed back   a hover or a diagnostic that kept a string
/// a type written as a template argument       `std::map<std::string, int>` arrives as text inside a name node
/// a declaration read from a cooked rendering  `get_type_text()` is what the preprocessor's rendering says
/// ```
///
/// It is the **inverse of [`ComputedType`]'s `Display`**, and the one thing it must get right is
/// [`ComputedType::class_name`]: everything else here is recoverable while a class name that is wrong sends a member
/// query to a class that does not exist. So the trailing declarator operators come off first (they are written last),
/// then the array extents, then the name and its arguments.
///
/// **`auto` and `decltype(auto)` are placeholders, not names**: the base is built with
/// [`ComputedType::builtin`], which folds them into their [`crate::index::types::PrimaryType`], so a spelling
/// `auto&` becomes a reference to the placeholder rather than a class called `auto`.
pub fn parse_type_spelling(written: &str) -> ComputedType {
    // **A calling convention is not part of the type.** `void JNICALL` is a `void`-returning function with a
    // convention, and the compiler reads the word and not a type. Measured on sqlite`s JNI binding, where the
    // header that defines `JNICALL` is absent: every `return;` in such a function was reported as a value that does
    // not convert to `void JNICALL` — a type no file writes.
    if let Some(without) = without_a_calling_convention(written) {
        return parse_type_spelling(&without);
    }
    // **The qualifiers written last come off first, and they are kept.** `Widget* const` is a pointer with a
    // `const` *after* the operator, so peeling the `*` before the `const` would look for one at a position where it
    // is not — the spelling would end in `const` and the operator would end up inside the name.
    //
    // They are **wrapped, not dropped**, and that is a measured correction: `char const*` is how MSVC's CRT headers
    // spell a pointer to a const `char` (`strspn(_In_z_ char const* _Str, …)`), and dropping the word made it a
    // pointer to a **non-const** `char` — so `const char *strfrmt` did not convert to `char const*` and every
    // `strcmp`/`strspn`/`strlen` call in Lua 5.5.0 was reported as a `param-type-check` finding, plus one
    // `assign-type-check` for `const char *sep = luaL_optlstring(…)` (8 false positives, 2026-11-20).
    let (trailing, rest) = strip_trailing_qualifiers(written.trim());
    let parsed = parse_type_spelling_without_a_trailing_qualifier(rest);
    if trailing.is_none() {
        parsed
    } else {
        ComputedType::Qualified(Arc::new(QualifiedType {
            of: Arc::new(parsed),
            is_const: trailing.is_const(),
            is_volatile: trailing.is_volatile(),
        }))
    }
}

/// [`parse_type_spelling`] with the trailing qualifiers already peeled — the body that reads the operators.
fn parse_type_spelling_without_a_trailing_qualifier(written: &str) -> ComputedType {
    let trimmed = written.trim();

    // **`decltype(auto)` is a placeholder, not a function type.** It ends in `)`, so the function-type peel below
    // would read `decltype` with one parameter `auto`; the spelling is the language's other placeholder and answers
    // its primary directly.
    if trimmed == "decltype(auto)" {
        return ComputedType::Primary(PrimaryType::DecltypeAuto);
    }

    // **A pack expansion is a shape of its own.** `Args...` is a template parameter standing for several arguments,
    // and the structure is the one a substitution walks; display writes the ellipsis back.
    if let Some(rest) = trimmed.strip_suffix("...").map(str::trim_end)
        && !rest.is_empty()
    {
        return ComputedType::Pack(Arc::new(parse_type_spelling(rest)));
    }

    // **A compiler builtin is not a class with an odd name.**
    //
    // `enable_if_t<__is_constructible(_Ty, _Args...), _Ty>` reaches this reader as a spelling, and before this the
    // head of it — `__is_constructible` — was read as a class name, so the first argument of `enable_if_t` was a
    // class rather than a `bool` and everything after it followed from that. A trait is a `bool` whether or not its
    // value was decided; a type-producing builtin answers with a type; and the ones this layer recognises but will
    // not answer for keep the spelling they had, which is what they did before. See [`crate::sema::builtins`].
    //
    // Only the compiler's own names are consulted: in a type position `std::is_same<_Ty, _Uty>` is the **class** the
    // library defines, and reading it as a `bool` would be a wrong answer shaped exactly like a right one.
    if let Some((builtin, arguments)) = sema::builtins::split_a_builtin_spelling(trimmed) {
        match sema::builtins::answer(builtin, &arguments) {
            sema::builtins::Answer::Boolean(_) | sema::builtins::Answer::UndecidedBoolean => {
                return ComputedType::builtin("bool");
            }
            sema::builtins::Answer::Type(type_of) => return type_of,
            sema::builtins::Answer::Unmodelled => {}
        }
    }
    if trimmed.is_empty() {
        return ComputedType::builtin("void");
    }

    // **`typename` is a disambiguator, not part of a type.**
    //
    // `using element_type = typename __shared_ptr<_Tp>::element_type;` records exactly that spelling, and the word made
    // the name a class called `typename __shared_ptr<_Tp>` — so the nested lookup that follows answered
    // `NotDeclaredHere` and `std::shared_ptr<T>`'s `element_type` never resolved. Measured through `inspect members` on a
    // fixture shaped like libstdc++: the arrow through a `shared_ptr` reached no pointee, and a hover on
    // `p->identifier()` said "`shared_ptr<Resource>` has no member `identifier`".
    let trimmed = trimmed
        .strip_prefix("typename ")
        .map(str::trim_start)
        .unwrap_or(trimmed);

    // **A pointer to an array** — `double (*)[4]`, the spelling a declarator writes for `&array` and for a parameter
    // of that type. The `*` is **inside parentheses**, so the trailing-operator peel below cannot see it, and the
    // array peel would take `[4]` as an extent of a head named `double (*)` — a type nobody declares. The pointer
    // binds *last*: the type is a pointer to `double[4]`.
    //
    // Measured on a C corpus: `double (*pointer)[4] = &values;` was silent because neither side of the comparison
    // was a type this layer could read.
    if let Some(pointer) = trimmed.find("(*)") {
        let head = trimmed[..pointer].trim();
        let rest = trimmed[pointer + 3..].trim();
        if !head.is_empty() && rest.starts_with('[') {
            return ComputedType::Pointer(Arc::new(parse_type_spelling(&format!("{head}{rest}"))));
        }
    }

    // **Array extents, from the right.** `int[4]` is an array of four; `int[2][3]` is an array of two arrays of
    // three, and the *last* bracket pair belongs to the innermost array — so peeling from the right builds the
    // nesting in the order the type was written.
    if trimmed.ends_with(']')
        && let Some((element, extent)) = split_trailing_extent(trimmed)
    {
        return ComputedType::Array {
            of: Arc::new(parse_type_spelling(element)),
            extent,
        };
    }

    // **The declarator operators, outside in.** A trailing `*` is a pointer *to* whatever is on its left; `&&`
    // before `&` before `*`, because that is the order they can be written in and the longer token must win.
    //
    // Each strip is tested by **matching on the stripped value**, not by `strip_suffix(..).map(..) && !empty`: that
    // form parses as `strip_suffix('*').map(str::trim_end && !rest.is_empty())` — the `&&` binds into the closure —
    // so the strip is never taken and the operator ends up inside the *name* (`Widget*` read as a class called
    // `Widget*`, which is a member query against a class that does not exist). Written this way there is nothing
    // for the precedence to get wrong.
    for (operator, rvalue) in [("&&", true), ("&", false)] {
        if let Some(rest) = trimmed.strip_suffix(operator).map(str::trim_end)
            && !rest.is_empty()
        {
            return ComputedType::Reference {
                to: Arc::new(parse_type_spelling(rest)),
                rvalue,
            };
        }
    }

    if let Some(rest) = trimmed.strip_suffix('*').map(str::trim_end)
        && !rest.is_empty()
    {
        return ComputedType::Pointer(Arc::new(parse_type_spelling(rest)));
    }

    // **A function type**: `int(int, double)`. Recognised by a parameter list at the very end whose opening
    // parenthesis belongs to the base rather than to a declarator — which is the whole of the difference between
    // `int f(int)` and `int(int)`: the first has a name between the two, and a spelling a fact records has none.
    if trimmed.ends_with(')')
        && let Some((returns, parameters)) = split_trailing_parameters(trimmed)
        && !returns.is_empty()
        && !returns.contains('(')
    {
        return ComputedType::Function(Arc::new(FunctionType {
            returns: Arc::new(parse_type_spelling(returns)),
            // **The nested-comma splitter, not `split(',')`.** `int(std::pair<int, int>)` is a function of one
            // parameter; a bare split made it two, `std::pair<int` and `int>`, and answered overload and conversion
            // questions about a type nobody wrote.
            parameters: parameters
                .split_arguments()
                .iter()
                .map(|part| parse_type_spelling(part))
                .collect(),
        }));
    }

    // **The base, and the qualifier written on it.** `const` is kept as a wrapper around whatever it qualifies
    // rather than dropped, because it is part of the type a reader is shown and part of what `auto` deduces:
    // `const auto& r = x` is a `const int&`, and a layer that answered `int&` would have lost the one word the
    // declaration was written to add.
    let (qualifier, record_tag, base) = split_leading_qualifiers(trimmed);
    if base.is_empty() {
        return ComputedType::builtin("void");
    }

    let qualified = match base.find('<') {
        Some(at) if base.ends_with('>') => {
            let name = base[..at].trim_end().to_string();
            let arguments = base[at + 1..base.len() - 1]
                .split_arguments()
                .into_iter()
                .map(|argument| parse_type_spelling(&argument))
                .collect();
            ComputedType::named(name, arguments)
        }
        // **A builtin is not a class**, and the difference is not cosmetic: `int` as a `Named` type answers
        // `class_name` with `int`, so a member access on an `int` would send the index looking for a class called
        // `int`. [`ComputedType::builtin`] is the one table that decides: a word in it becomes a
        // [`crate::index::types::PrimaryType`], and anything else is the name this layer cannot place — a dependent
        // name, a macro that expands to a type.
        _ => ComputedType::builtin(base),
    };

    // **C's tag is kept on the type.** `struct point` and `union value` wrote a record's keyword, and a type that
    // dropped it could not tell the name from a `typedef` of an `int` — see [`RecordTag`].
    let qualified = match record_tag {
        Some(tag) => ComputedType::ElaboratedRecord {
            tag,
            of: Arc::new(qualified),
        },
        None => qualified,
    };

    if qualifier.is_none() {
        qualified
    } else {
        ComputedType::Qualified(Arc::new(QualifiedType {
            of: Arc::new(qualified),
            is_const: qualifier.is_const(),
            is_volatile: qualifier.is_volatile(),
        }))
    }
}

/// `int[4]` → `("int", Literal(4))`, `int[]` → `("int", Unspecified)` and `int[COUNT]` → `("int", Written("COUNT"))`
/// — the **last** extent, from the right.
///
/// From the right because the last bracket pair is the one that applies to the whole type on its left:
/// `int[2][3]` is an array of two of `int[3]`, so the outer peel takes `[3]` and leaves `int[2]` to the recursion.
///
/// A dimension this parser cannot turn into a number is kept **as written**, because it is part of the type: the
/// declaration `int a[COUNT]` and the declaration `int a[]` are different types, and a layout question has to be able
/// to evaluate the first. `Written` here is the spelling the text carried; no scope is available at this entry point,
/// so nothing decides its value — see [`crate::index::types::ArrayExtent`].
fn split_trailing_extent(written: &str) -> Option<(&str, ArrayExtent)> {
    let mut depth = 0isize;

    for (index, character) in written.char_indices().rev() {
        match character {
            ']' => depth += 1,
            '[' => {
                depth -= 1;
                if depth == 0 {
                    let element = written[..index].trim_end();
                    if element.is_empty() {
                        return None;
                    }
                    let inside = written[index + 1..written.len() - 1].trim();
                    let extent = if inside.is_empty() {
                        ArrayExtent::Unspecified
                    } else {
                        match inside.parse::<u64>() {
                            Ok(literal) => ArrayExtent::Literal(literal),
                            Err(_) => ArrayExtent::written(inside),
                        }
                    };
                    return Some((element, extent));
                }
            }
            _ => {}
        }
    }

    None
}

/// `int(int, double)` → `("int", "int, double")`, when the closing parenthesis is the last thing written.
///
/// The **first** `(` at depth zero opens it, because a return type can hold parentheses of its own
/// (`int (*)(int)` is a pointer, and has been peeled above by the time this runs).
fn split_trailing_parameters(written: &str) -> Option<(&str, &str)> {
    let mut depth = 0isize;

    for (index, character) in written.char_indices().rev() {
        match character {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    let returns = written[..index].trim_end();
                    let parameters = &written[index + 1..written.len() - 1];
                    return Some((returns, parameters));
                }
            }
            _ => {}
        }
    }

    None
}

/// Is this spelling one of the language's own type words?
///
/// The set is every word a builtin can be spelled with **and the combinations**: `unsigned long long` and
/// `long double` are builtins whose spelling is several words, so the test is on the whole spelling. Nothing here is
/// a keyword this layer handles earlier for another reason (`auto`, `decltype`) — those are read as the placeholders
/// they are before this function is reached.
pub(crate) fn is_a_builtin(spelling: &str) -> bool {
    matches!(
        spelling,
        "void"
            | "bool"
            | "char"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "wchar_t"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "signed"
            | "unsigned"
            | "short int"
            | "long int"
            | "long long"
            | "long long int"
            | "long double"
            | "unsigned short"
            | "unsigned int"
            | "unsigned long"
            | "unsigned long long"
            | "unsigned short int"
            | "unsigned long int"
            | "unsigned long long int"
            | "signed short"
            | "signed int"
            | "signed long"
            | "signed long long"
            | "signed short int"
            | "signed long int"
            | "signed long long int"
            | "signed char"
            | "unsigned char"
    )
}

/// The spelling with its **trailing** qualifiers removed: `Widget* const` → `Widget*`.
///
/// Trailing only, because the leading ones are handled where the base is read ([`without_qualifiers`]) and doing
/// both in one place would have to know whether the qualifier it is looking at belongs to the type or to the
/// pointer — which is the question the *position* answers and nothing else does.
/// **A spelling split into the qualifier it ends with and the type under it** — `Widget* const` → `(Some("const"),
/// "Widget*")`, `char const` → `(Some("const"), "char")`, `Widget` → `(None, "Widget")`.
///
/// The qualifier is *returned* rather than dropped: a trailing `const` on a pointee is the difference between a
/// pointer to a `const char` and a pointer to a `char`, and [`parse_type_spelling`] is what decides conversions.
fn strip_trailing_qualifiers(written: &str) -> (Qualifiers, &str) {
    let mut end = written.trim_end();
    let mut stripped = Qualifiers::NONE;

    loop {
        let Some(word) = end.split_whitespace().next_back() else {
            return (stripped, end);
        };
        let Some(qualifier) = Qualifiers::of_a_word(word) else {
            return (stripped, end);
        };
        if word.len() == end.len() {
            return (stripped, end);
        }
        // **Every word, not the last one**: `Widget const volatile` has two, and recording only the last made the
        // first one vanish (`docs/worklog.md` P1-3).
        stripped = stripped.with(qualifier);
        end = end[..end.len() - word.len()].trim_end();
    }
}

/// A spelling split into the **qualifier it leads with**, the **C record tag it leads with**, and the type
/// underneath — `const struct point` → `(Some("const"), Some(RecordTag::Struct), "point")`.
///
/// The elaborated keywords are stepped over: `class`, `enum` and `typename` say how a name is disambiguated and are
/// **not** reported, because none of them is a C record tag. `struct` and `union` **are** reported — they are the
/// one written evidence that the name denotes a record rather than a `typedef` of something else — and a qualifier is
/// reported because it is part of the type.
fn split_leading_qualifiers(written: &str) -> (Qualifiers, Option<RecordTag>, &str) {
    let mut rest = written.trim();
    let mut qualifier = Qualifiers::NONE;
    let mut record_tag: Option<RecordTag> = None;

    while let Some(word) = rest.split_whitespace().next() {
        if word.len() == rest.len() {
            break;
        }
        match Qualifiers::of_a_word(word) {
            // **Both, in either order** — `const volatile S` and `volatile const S` are one type, and the second word
            // used to be dropped (`docs/worklog.md` P1-3).
            Some(found) => qualifier = qualifier.with(found),
            None => {
                // **A C record's keyword is kept** — `struct point` says the name is a record, and a typedef can
                // write the same name without saying it. `class` and `enum` are C++'s or arithmetic; `enum` is
                // deliberately not a record tag.
                if let Some(tag) = RecordTag::of_a_word(word) {
                    record_tag = Some(tag);
                } else if !matches!(word, "class" | "enum" | "typename") {
                    break;
                }
            }
        }
        rest = rest[word.len()..].trim_start();
    }

    (qualifier, record_tag, rest.trim_end())
}

/// Split a template argument list on the commas that are **not** inside a nested list.
///
/// A trait rather than a function so it can be written where it reads best — `.split_arguments()` on the string —
/// and because it is the one splitting rule in this module: `std::map<std::string, int>` is two arguments and
/// `std::vector<std::pair<int, int>>` is one.
trait ArgumentSplit {
    fn split_arguments(&self) -> Vec<String>;
}

impl ArgumentSplit for str {
    fn split_arguments(&self) -> Vec<String> {
        let mut arguments = Vec::new();
        let mut depth = 0isize;
        let mut start = 0usize;

        for (index, character) in self.char_indices() {
            match character {
                // **Every bracket a type can nest**, not only the angle one: a template argument may hold a
                // function type or an array (`Foo<void(int, char)>`, `Bar<int[2][3]>`), and its commas belong to
                // the inner construct.
                '<' | '(' | '[' | '{' => depth += 1,
                '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    arguments.push(self[start..index].trim().to_string());
                    start = index + 1;
                }
                _ => {}
            }
        }

        let last = self[start..].trim();
        if !last.is_empty() {
            arguments.push(last.to_string());
        }

        arguments
    }
}

/// **The names a template parameter list introduces**, in declaration order — `["_Ty", "_Alloc"]` for
/// `<class _Ty, class _Alloc = allocator<_Ty>>`.
///
/// # Why this is the half that was missing
///
/// [`ComputedType::substituted`] pairs a parameter list with the arguments a use wrote, and it has existed since the model
/// did. What did not exist was anybody to hand it the names: a class template's parameters are written **once**, at
/// the declaration, and every use of the template says only what it passes. So a member's own recorded type keeps
/// saying `_Ty` — `std::vector<int>::reference` is declared `_Ty&` and *is* `int&` — and the layer answered about a
/// type called `_Ty`, which no class would be found for.
///
/// # What a parameter looks like, and the one cut that matters
///
/// ```text
/// <class _Ty>                     → `_Ty`
/// <class _Alloc = allocator<_Ty>> → `_Alloc`      the default is a *value* for the parameter, not its name
/// <int N>                         → `N`           a non-type parameter is a name too, and substituting it is the
///                                                 same textual operation — `std::array<int, N>` with `N = 4`
/// <typename... Args>              → `Args`        a pack, whose arguments are several instead of one
/// ```
///
/// So the name is everything before the first `=` (a default argument) — **not** the first word, because a
/// constrained parameter (`template <SomeConcept T>`) has words in front of the name that are not it. Taking the
/// **last** identifier before the `=` gets every shape above right and is what this does.
pub fn template_parameter_names(list: &CppSyntaxNode) -> Vec<String> {
    template_parameters_with_defaults(list)
        .into_iter()
        .map(|parameter| parameter.name)
        .collect()
}

/// **Each template parameter's name and the constraint written in front of it** — `("T", "std::integral")` for
/// `template <std::integral T>`, and `("U", "")` for an unconstrained one.
///
/// One walk for both answers, because they are one question with two consumers: [`template_parameter_names`] wants
/// the names alone, and the concept check needs the constraint beside the name — "this argument does not satisfy what
/// the declaration asked of its parameter" cannot be answered by either half on its own.
///
/// The constraint is read from the parameter's own type nodes, not cut out of the head's text: a parameter that
/// begins with a name is constrained by it (`std::integral T`, `Small T`), while `class T`, `typename T`, `int N`
/// and `class... Ts` are unconstrained and answer `""`.
///
/// This is the **display spelling** of the value [`TemplateParameter::constraint_fact`] carries. A consumer that
/// decides satisfaction reads the fact, not this text.
pub fn template_parameters_in(list: &CppSyntaxNode) -> Vec<(String, String)> {
    template_parameters_with_defaults(list)
        .into_iter()
        .map(|parameter| (parameter.name, parameter.constraint))
        .collect()
}

/// **Each template parameter's default argument**, in the same order, empty string for a parameter that has none.
///
/// Separate from the names so that the fact can carry a parallel list — see [`crate::DeclFact::parameter_defaults`].
pub fn template_parameter_defaults(list: &CppSyntaxNode) -> Vec<String> {
    template_parameters_with_defaults(list)
        .into_iter()
        .map(|parameter| parameter.default.unwrap_or_default())
        .collect()
}

/// **One template parameter, read from its own syntax** — the name, its constraint as a display spelling and as a
/// structured [`ConstraintFact`], and its default.
///
/// The two constraint forms are one answer with two audiences. [`TemplateParameter::constraint`] is the text a
/// message or a hover shows; [`TemplateParameter::constraint_fact`] is the structured value a check reads, so no
/// consumer has to split a spelling back into a concept name and arguments.
#[derive(Debug, Clone, Default)]
pub struct TemplateParameter {
    /// The parameter's own name; `""` for an unnamed parameter, whose slot is kept so later names stay aligned
    /// with the arguments written at a use.
    pub name: String,
    /// The constraint written in front of the name, as display text — `""` when unconstrained. It is the canonical
    /// spelling of the value [`TemplateParameter::constraint_fact`] carries; see [`template_parameters_in`].
    pub constraint: String,
    /// **The same constraint structurally**, when this parameter writes one this layer can lower. `None` for an
    /// unconstrained parameter and for a constraint whose syntax has no concept name to read.
    pub constraint_fact: Option<ConstraintFact>,
    /// The default argument written for it, if any.
    pub default: Option<String>,
}

/// **Each template parameter's name, constraint and default** — `("_Alloc", "", Some("allocator<_Ty>"))`.
///
/// # Why the default is kept
///
/// A use writes fewer arguments than the declaration has parameters all the time: `std::vector<int>` is
/// `vector<_Ty, allocator<int>>`, and `std::map<Key, Value>` is four parameters. Without the default, a member whose
/// type names the second parameter answers a spelling that has no meaning at the use site — measured on
/// `auto lineStartOffset = _lineOffsetVec[line]`: the chain reached `_Alloc_traits::reference` →
/// `allocator_traits<_Alloc>::reference` and stopped at `_Alloc::value_type&`, because `_Alloc` had no argument and
/// its default (`std::allocator<std::size_t>`) was not in the fact. `twice<float>` answering `U` is the same gap.
///
/// The default is written in the **same parameter names** as the declaration (`_Alloc = allocator<_Ty>`), so a
/// substitution that uses it has to substitute *into* it as well — see
/// [`substituted_spelling_with_defaults`].
///
/// # The constraint's structured half
///
/// A constrained **type** parameter is written as a **type name followed by the parameter's own name** — the
/// grammar's own shape (`parse_template_parameter` records the name when a name precedes it): `std::integral T`,
/// `std::same_as<int> T`, `Small T`. The parameter's [`CppTemplateParam::get_decl_specifiers`] therefore holds the
/// concept as a `NamedType`/`TemplateType`, and [`constrained_by`] lowers it with the same reader a declaration's
/// type uses. A constrained **non-type** parameter writes the concept in front of `auto` instead — `std::integral
/// auto N` — and its constraint is the node in front of the placeholder. Nothing here takes a constraint apart as
/// text, and a value argument (`SomeConcept<42>`) stays a [`ConstraintArgument::Value`] rather than becoming a type.
pub fn template_parameters_with_defaults(list: &CppSyntaxNode) -> Vec<TemplateParameter> {
    let mut found = Vec::new();

    for parameter in list.children() {
        let Some(parameter) = CppTemplateParam::cast(parameter) else {
            continue;
        };

        let written = parameter.syntax().text().to_string();

        // **The name is the last *identifier* before the default**, read from the **tokens** rather than from the
        // text. Splitting the text took "the last word", and for an **unnamed** parameter that word is the keyword
        // that introduces it: `template <typename, typename> class vector;` recorded `["typename", "typename"]` — two
        // "names" no body can mention, and a list that then *won* the choice of which declaration's parameters a
        // substitution used (see `is_a_parameter_name`, which had to be written to reject exactly that). A keyword is
        // not an identifier to the lexer, so the token stream answers what the text could not.
        let mut name: Option<String> = None;
        for token in parameter
            .syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
        {
            let kind = CppTokenKind::from(token.kind());
            // The default argument starts here, and everything after it is a *value* rather than the parameter's
            // name — `class _Alloc = allocator<_Ty>` must not answer `_Ty`.
            if kind == CppTokenKind::Assign {
                break;
            }
            if kind == CppTokenKind::Identifier {
                name = Some(token.text().to_string());
            }
        }

        let default = default_of(&written);

        // **An unnamed parameter keeps its slot.** Arguments are paired with names **by position**, so dropping the
        // entry would move every later name one argument to the left: `template <typename, class T>` would
        // substitute the *first* argument for `T`, and a `pair<int, long>` would answer `pair<int, int>`. The empty
        // string is a name no spelling can equal, which is exactly what a parameter with no name is.
        let Some(name) = name else {
            found.push(TemplateParameter {
                name: String::new(),
                constraint: String::new(),
                constraint_fact: None,
                default,
            });
            continue;
        };

        // **The constraint comes from the same typed nodes as its structured half**, so this reader never splits
        // the head's text. An unconstrained parameter — `class T`, `int N`, `typename... Ts` — answers `None`, and
        // so does a constraint whose syntax has no concept name.
        let (constraint, constraint_fact) = match constrained_by(&parameter) {
            Some((fact, display)) => (display, Some(fact)),
            None => (String::new(), None),
        };
        found.push(TemplateParameter {
            name,
            constraint,
            constraint_fact,
            default,
        });
    }

    found
}

/// **The concept constraint a template parameter was written with, lowered from its own syntax** — the structured
/// fact and the display spelling its lowered type writes.
///
/// A constrained **type** parameter is a **type name in front of the parameter's own name** — `std::integral T`,
/// `std::same_as<int> T`, `Small T` — and the grammar records exactly that shape: the concept is a `NamedType` or a
/// `TemplateType` inside the parameter's [`CppDeclSpecifierSeq`], while the parameter's name is in a `Declarator`
/// beside it. `parse_template_parameter` decides the same way, from the first significant token, which is why this
/// asks that question the same way: a parameter that starts with `typename`, `class`, `struct`, `int`, `auto` or a
/// pack marker declares its own name instead of being constrained by one, and it answers `None`.
///
/// A constrained **non-type** parameter is written the other way round — `std::integral auto N`, `C<T> auto M` —
/// and its specifier sequence lowers to the `auto` placeholder, which is the parameter's *type*. The concept is the
/// typed node in front of the placeholder ([`CppDeclSpecifierSeq::get_type_constraint`]), so this reads that node
/// and leaves the parameter's type alone: `read_specifiers` still answers `Primary(Auto)`.
///
/// The concept node is then lowered with [`read_named`], the reader a type name goes through, so the concept's own
/// name keeps its scope (`std::integral`) and its arguments are [`ConstraintArgument`]s: a **type** argument is a
/// [`ComputedType`] and a **value** argument — `SomeConcept<42>` — is kept as the text `42`. The display is built
/// from those structured arguments, never from a spelling that has to be cut apart.
///
/// [`CppDeclSpecifierSeq`]: cpp_parser::CppDeclSpecifierSeq
fn constrained_by(parameter: &CppTemplateParam) -> Option<(ConstraintFact, String)> {
    let specifiers = parameter.get_decl_specifiers()?;
    let node = specifiers.syntax();

    // **A constraint before a deduced placeholder is a non-type parameter's constraint.** Lowering the whole
    // sequence answers `auto`, so the concept cannot come from it; the parser returns the typed node in front of the
    // `auto` instead. The parameter's own type is not touched — it stays the placeholder the sequence lowers to.
    if let Some(constraint) = specifiers.get_type_constraint() {
        return a_constraint_from(&constraint);
    }

    let first = node
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| !is_trivia(CppTokenKind::from(token.kind())))?;
    if !matches!(
        CppTokenKind::from(first.kind()),
        CppTokenKind::Identifier | CppTokenKind::Scope
    ) {
        return None;
    }

    // **A concept is a name.** A builtin, a pointer, a qualifier, or any other type shape is not one, and answering
    // a concept for it would be inventing a constraint the file did not write. Lowering the sequence is the same
    // gate it always was; only the *arguments* are re-read below, because that lowering answers a value argument as
    // a type name.
    if !matches!(
        read_specifiers(node),
        ComputedType::Named(_) | ComputedType::Generic(_)
    ) {
        return None;
    }

    // **The node the name came from** — the last name in the sequence, which is the one the lowering above used.
    let concept = node
        .children()
        .filter(|child| {
            matches!(
                CppSyntaxKind::from(child.kind()),
                CppSyntaxKind::NamedType | CppSyntaxKind::TemplateType
            )
        })
        .last()?;
    a_constraint_from(&concept)
}

/// **One constraint's fact and display, read from the `NamedType`/`TemplateType` that writes the concept.**
///
/// The name comes from [`read_named`] — the reader every type name goes through — so the scope is the file's
/// (`std::same_as`) and no spelling is cut. The **arguments** do not: [`read_named`] answers every template
/// argument as a [`ComputedType`], including a value one, and `SomeConcept<42>` would carry a type called `42`.
/// They are read here as [`ConstraintArgument`]s instead, and the display is put together from them, so the string
/// a hover shows and the value a check reads are the same answer.
fn a_constraint_from(constraint: &CppSyntaxNode) -> Option<(ConstraintFact, String)> {
    let name = match read_named(constraint)? {
        ComputedType::Named(name) => name,
        ComputedType::Generic(generic) => generic.name.clone(),
        _ => return None,
    };
    let concept = name.rsplit("::").next().unwrap_or(&name).trim();
    if concept.is_empty() {
        return None;
    }

    let arguments = constraint_arguments_in(constraint);
    let mut display = name.to_string();
    if !arguments.is_empty() {
        display.push('<');
        for (at, argument) in arguments.iter().enumerate() {
            if at > 0 {
                display.push_str(", ");
            }
            display.push_str(&argument.to_string());
        }
        display.push('>');
    }

    Some((
        ConstraintFact {
            concept: SmolStr::from(concept),
            arguments: arguments.into_boxed_slice(),
        },
        display,
    ))
}

/// **The arguments a concept's template-id writes**, in order, each as a type or a value.
///
/// The list is the one **ending the concept node**: `C<A<B>>` has two lists and only the outer one is `C`'s own.
/// Every element of a template argument list is a `TemplateArgument`, so the only question is what is *inside* it
/// — see [`constraint_argument`].
fn constraint_arguments_in(constraint: &CppSyntaxNode) -> Vec<ConstraintArgument> {
    let end = constraint.text_range().end();
    let Some(list) = constraint
        .descendants()
        .filter(|child| CppSyntaxKind::from(child.kind()) == CppSyntaxKind::TemplateArgumentList)
        .find(|list| list.text_range().end() == end)
    else {
        return Vec::new();
    };

    let mut arguments = Vec::new();
    for child in list.children() {
        if CppTemplateArg::can_cast(child.kind().into()) {
            arguments.push(constraint_argument(&child));
        }
    }
    arguments
}

/// **One template argument of a constraint** — a type lowered structurally, or a value kept as written.
///
/// The distinction is asked of the argument's **own child**, because that is where the parser puts its reading:
///
/// ```text
/// C<int>          TemplateArgument > TypeId > DeclSpecifierSeq > BuiltinType   a type
/// C<T>            TemplateArgument > TypeId > DeclSpecifierSeq > NamedType     a type
/// C<42>           TemplateArgument > LiteralExpr                               a value
/// C<1 + 2>        TemplateArgument > BinaryExpr                                a value
/// C<sizeof(int)>  TemplateArgument > SizeofExpr > TypeId                       a value
/// ```
///
/// Only a **direct** type node makes the argument a type: the `TypeId` in `sizeof(int)` is inside the expression,
/// and that argument is a value. `C<Ts...>` is the pack expansion the type reader already has a shape for, and it
/// is kept as the same [`ComputedType::Pack`] `read_template_arguments` produces.
fn constraint_argument(argument: &CppSyntaxNode) -> ConstraintArgument {
    let text = argument.text().to_string();
    let written = text.trim();

    // A pack expansion is written as an argument ending in `...` — the shape `read_template_arguments` reads the
    // same way, because substituting into a pack is not substituting into a name.
    if let Some(inner) = written.strip_suffix("...") {
        return ConstraintArgument::Type(ComputedType::Pack(Arc::new(ComputedType::named(
            inner.trim(),
            Vec::new(),
        ))));
    }

    let writes_a_type = argument.children_with_tokens().any(|child| {
        child.into_node().is_some_and(|node| {
            matches!(
                CppSyntaxKind::from(node.kind()),
                CppSyntaxKind::TypeId
                    | CppSyntaxKind::NamedType
                    | CppSyntaxKind::TemplateType
                    | CppSyntaxKind::TypenameType
                    | CppSyntaxKind::QualifiedType
                    | CppSyntaxKind::BuiltinType
            )
        })
    });
    if writes_a_type {
        return ConstraintArgument::Type(read_argument(argument));
    }

    // **Everything else is a value**, and it stays the text the file wrote. The type model has no value
    // representation, and `ComputedType::named("42")` would be a claim that `42` is a type *name* — exactly what a
    // name lookup or a type comparison would then act on.
    ConstraintArgument::Value(SmolStr::from(written))
}

/// **The default argument written for a template parameter**, if one is — `allocator<_Ty>` for
/// `class _Alloc = allocator<_Ty>`.
///
/// The first `=` at **angle depth zero**: a non-type default may be an expression (`= 4`, `= sizeof(T)`), and a type
/// default may contain its own `>` (`= std::greater<>`), which is what the depth counter is for. A constraint cannot
/// contain a `=` at that depth, so the first one is the default's boundary.
fn default_of(parameter: &str) -> Option<String> {
    let bytes = parameter.as_bytes();
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate() {
        match byte {
            b'<' => depth += 1,
            b'>' => depth = depth.saturating_sub(1),
            b'=' if depth == 0 => {
                let default = parameter[at + 1..].trim();
                return (!default.is_empty()).then(|| default.to_string());
            }
            _ => {}
        }
    }
    None
}

/// **The declarator that declares the name at `range`** — the innermost one whose text holds it.
///
/// Innermost, because a declaration holds the declarators of what it declares *and* of the parameters it takes:
/// `void f(Widget* p)` has a `Declarator` for `f` whose text contains `p`, and the one that declares `p` is the
/// parameter's own. The shortest match is the innermost, and it is also the only one whose specifiers are the
/// *parameter's* specifiers.
///
/// # Why this descends instead of walking the tree
///
/// It used to be `root.descendants()`, filtered by "a declaration kind that contains this name and holds a
/// declarator somewhere in its subtree" — **two nested walks of the whole tree per question**, asked once per
/// declaration whose type the model reads. Every node whose range contains the name is on **one chain** — the
/// ancestors of the token the name is written in — so the innermost is the deepest, and descending into the child
/// that contains the name finds it in O(depth × children) visits. The subtree scan the old filter did is only needed
/// for a node that does not hold its declarator directly, which is the rare shape rather than the common one. The
/// answers are the same, including the one that is `None`: a node with a declarator *somewhere* but none it can name
/// directly is the node the old code chose, and it answered `None` rather than looking further outward.
///
/// **What it is worth, measured.** On the four-file audit of `EmmyLuaCodeStyle` this is **1 958 ms → 1 895 ms** —
/// small, and it was *not* what made the inference slow: the 5 923 ms a profile attributed to this area was the
/// engine re-asking the same declarations because its recursion had no memo (see
/// [`crate::index::project::type_of_expression_memoed`]). The descent is kept as the smaller walk with the same
/// answers rather than as a fix for a measured defect.
pub fn declarator_declaring(root: &CppSyntaxNode, name: SourceRange) -> Option<CppSyntaxNode> {
    // **The outermost declarator that declares this name**, which is the one under the declaration or under its
    // `InitDeclarator` — not a search for the shortest one containing the name, and the difference is every
    // function pointer and every array: `typedef void (*Callback)(int);` nests `(* Callback)(int)`, `(* Callback)`
    // and `* Callback`, and the *innermost* of those is `* Callback` — whose reader answers `void*` with the
    // parameter list lost. The whole declarator is what holds the whole type; the name is found inside it by
    // [`type_of_declaration`], which descends to the node whose direct child is the name.
    //
    // This is the same shape the reader's own tests use, and it is not a coincidence: the declaration is where a
    // type is written down.

    // **One descent, and the chain it leaves behind.** Every node whose range holds the name is an ancestor of the
    // token the name is written in, so the innermost one is the deepest node the descent reaches.
    let mut chain: Vec<CppSyntaxNode> = Vec::new();
    let mut current = root.clone();
    loop {
        chain.push(current.clone());
        let next = current.children().find(|child| {
            let own = child.text_range();
            usize::from(own.start()) <= name.start_offset
                && usize::from(own.end()) >= name.end_offset()
        });
        match next {
            Some(child) => current = child,
            None => break,
        }
    }

    // **Deepest first**, which is the old `min_by_key(span)`: the nodes that can hold the name are all on the chain,
    // and the one with the shortest span is the one furthest down it.
    for node in chain.iter().rev() {
        // **Three more kinds declare a name than the one called `Declaration`.** `typedef` and `using` are
        // their own nodes, and a **parameter** is a `Parameter` — so a search for `Declaration` alone found
        // none of them: a function-pointer typedef came back with no type at all, and `void f(Widget* p)`'s
        // `p` was read from the *function's* declaration, which is why a parameter answered `UnknownType`
        // while the same spelling declared at the top of a body worked.
        // **The three declaring forms and a parameter.** `CppDeclaration::cast` accepts exactly `Declaration`, `TypedefDecl`
        // and `UsingDecl`; its narrower `can_cast` is what the descendant walks ask, and this site needs the wider question.
        if CppDeclaration::cast(node.clone()).is_none() && !CppParam::can_cast(node.kind().into()) {
            continue;
        }
        let own = node.text_range();
        if usize::from(own.start()) > name.start_offset
            || usize::from(own.end()) < name.end_offset()
        {
            continue;
        }

        // **The declarator that reaches *this* name, not the declaration's first one.** A declaration may declare
        // several names — `unsigned long long integers[6], hash = 0;` — and each is its own `InitDeclarator` under the
        // one `Declaration`. Taking the first was the bug: `hash`'s type was read from `integers[6]`'s declarator, so
        // redis's `dictFingerprint` was reported as returning `unsigned long long[6]` from `return hash;`
        // (`src/dict.c:1156`, `docs/worklog.md`). The range test is the same one the descent above uses.
        let holds_the_name = |child: &CppSyntaxNode| {
            let own = child.text_range();
            usize::from(own.start()) <= name.start_offset
                && usize::from(own.end()) >= name.end_offset()
        };
        let init = node.children().find(|child| {
            CppInitDeclarator::can_cast(child.kind().into()) && holds_the_name(child)
        });
        let declarator = init
            .as_ref()
            .and_then(|init| {
                init.children().find(|child| {
                    CppDeclarator::can_cast(child.kind().into()) && holds_the_name(child)
                })
            })
            .or_else(|| {
                node.children().find(|child| {
                    CppDeclarator::can_cast(child.kind().into()) && holds_the_name(child)
                })
            });
        if declarator.is_some() {
            return declarator;
        }

        // **A node that holds a declarator somewhere but none it can name directly is the node this function used
        // to choose — and it answered `None`.** Keeping that answer rather than looking further outward is what
        // makes this rewrite equivalent; the scan is here only for that shape, so the common case never pays it.
        if node
            .descendants()
            .any(|inner| CppDeclarator::can_cast(inner.kind().into()))
        {
            return None;
        }
    }

    None
}
/// **Read a declared type from a declaration's syntax** — the specifier sequence plus the declarator around a name.
///
/// # Why both halves are needed
///
/// A C++ type is written in two places and neither is complete on its own:
///
/// ```text
/// const Widget* const p;      the specifiers say `const Widget`   the declarator says `* const  p`
/// int (*cb)(int);             the specifiers say `int`            the declarator says `(* cb)(int)`
/// ```
///
/// The specifier sequence holds the *base* type and its leading qualifiers; the declarator holds everything that
/// wraps it — pointers, references, arrays, a parameter list — nested inside one another in a way that has to be
/// walked from the name **outward**. So this takes the two nodes and the name's own span (which is how the
/// parameters of a function pointer are told from the parameters of the function being declared, the same
/// distinction [`crate::scopes::parameters_of`] makes).
///
/// # What it does with what it cannot read
///
/// A node it has no rule for contributes its **own spelling** as a [`ComputedType::Named`], which is the honest
/// reading of "the file wrote this here and this layer does not know what shape it is" — and it is what makes the
/// answer usable in the cases this layer does not model (`decltype(x)`, `auto`, an attribute, a macro that expands to
/// a type). A caller that needs to know the difference asks [`ComputedType::class_name`], which answers only for a
/// name.
pub fn type_of_declaration(
    specifiers: &CppSyntaxNode,
    declarator: Option<&CppSyntaxNode>,
    name: SourceRange,
    // **Does this declaration declare an object?** See [`type_of_declaration_named`], which is where the question is
    // answered; this wrapper exists only because most callers do not need to say which name is being declared.
    declares_an_object: bool,
) -> ComputedType {
    type_of_declaration_named(specifiers, declarator, name, None, declares_an_object)
}

/// **The same question, told which name is being declared.**
///
/// A definition written out of line puts the declarator's **qualified name** in the specifier sequence:
///
/// ```text
/// std::map<std::string, LuaTokenKind, std::less<>> LuaLexer::LuaReserved = { … };
///                                                   ^^^^^^^^^ the declarator's name
/// ```
///
/// so "the last name in the specifiers is the type" reads the *name* as the type — measured on that line, the fact
/// recorded `type_of: Some("LuaLexer::LuaReserved")`, and every member lookup on it answered "no member `find`". The
/// declared name is what tells the two apart, and a caller that has it (the fact builder does, from its binding)
/// hands it over.
pub fn type_of_declaration_named(
    specifiers: &CppSyntaxNode,
    declarator: Option<&CppSyntaxNode>,
    name: SourceRange,
    declared_name: Option<&str>,
    // **Does this declaration declare an object** (a variable, a field, a parameter) rather than a type or a function?
    // It decides one question the tree cannot: a `ParamList` at the name's own level is the declaration's
    // **parameter list** for a function, and the **constructor call** for an object — `LuaParser p(file,
    // std::move(x));` is the shape, and reading its list as a parameter list answered the *function* type
    // `LuaParser(file, std::move)` where the object's type was asked for. Measured on the CodeStyle project: the
    // fact said `LuaParser` and the expression engine said `LuaParser(file, std::move)`, so `p.HasError()` reported
    // that the class was out of the index.
    declares_an_object: bool,
) -> ComputedType {
    let base = read_specifiers_named(specifiers, declared_name, name);

    // **A base with no spelling has nothing for a declarator to be applied to.** `priority[]` of the unnamed class
    // type above is not `[]`, it is an array of a type this layer cannot spell — so wrapping it in an `Array`
    // would write `[]`, which is a different answer rather than a shorter one. The empty spelling goes back as it
    // came, and the fact records no type at all.
    if base.to_string().is_empty() {
        return base;
    }

    let Some(declarator) = declarator else {
        return base;
    };

    // **The name's own range, found in the declarator.** The range a caller passes is the one the *model* has — a
    // binding's `name_range`, which for a qualified declarator (`ns::Inner a`) or a pointer (`Widget* p`) may not
    // line up with a syntax node at all — so the declarator's own reading is the one the walk below uses.
    let name = declared_name_range(declarator).unwrap_or(name);

    // The node the wrapping starts from: the declarator whose direct child is the name. Everything outside it is
    // written *around* the name and is therefore part of the type — see [`wrap`].
    let inner = declarator_holding_the_name(declarator, name);

    wrap(base, declarator, &inner, name, declares_an_object)
}

/// **The structured type a parameter declares** — `int n` → `int`, `const std::string& name` → `const std::string&`,
/// `T&& rest` → `T&&`, `char *text` → `char*`.
///
/// The parameter's own node is the anchor: a `CppParam` is a specifier sequence plus a declarator, exactly the two
/// halves [`type_of_declaration`] reads, and the declarator's operators (`*`, `&`, `&&`, `[]`, `(int)`) are applied
/// around the name by that reader. The parameter's **name is not part of the type**, so nothing has to be stripped
/// from a spelling — the tree already separates the two.
///
/// `declares_an_object` is `true`: a `ParamList` at the name's own level is what the declarator wraps, not a
/// function's parameter list — see [`type_of_declaration_named`] for the object/function distinction.
///
/// `None` for a parameter with no specifier sequence at all (an unreadable one), or one whose base type has the empty
/// spelling — this layer's way of saying "a type nobody can name". A caller that gets `None` records
/// [`DeclaredType::None`](crate::cache::summary::DeclaredType) rather than inventing a spelling.
pub fn type_of_a_parameter(parameter: &CppParam) -> Option<ComputedType> {
    let specifiers = parameter.get_decl_specifiers()?;
    let declarator = parameter.get_declarator();
    let written = type_of_declaration(
        specifiers.syntax(),
        declarator.as_ref().map(CppAstNode::syntax),
        source_range(parameter.get_range()),
        true,
    );
    if written.to_string().trim().is_empty() {
        return None;
    }
    Some(if parameter.is_pack() {
        let base = if written.to_string() == "void" {
            parameter
                .get_pack_type_name()
                .map(|name| ComputedType::named(name, Vec::new()))
                .unwrap_or(written)
        } else {
            written
        };
        ComputedType::Pack(Arc::new(base))
    } else {
        written
    })
}

/// **The structured type a type-id writes** — `T`, `char`, `int*`, `const std::string&`, `int[4]`, `int(int)`.
///
/// A type-id is where the grammar puts a type that is not a declaration's own: a template argument
/// (`is_same<T, char>`), a cast's target, a `new` expression's allocation. Its shape is one
/// [`cpp_parser::CppDeclSpecifierSeq`] child plus the operators written around it, and the operators sit one level
/// down in two places depending on whether the type wrote a name:
///
/// ```text
/// int*                  TypeId > [DeclSpecifierSeq "int", Declarator "*"]      the operators are in a declarator
/// int[4]                TypeId > [DeclSpecifierSeq "int", ArrayType "[4]"]    … or directly, with no name
/// int(int)              TypeId > [DeclSpecifierSeq "int", FunctionType "(int)"]
/// ```
///
/// So this reads the specifiers once and then applies each wrapping child, **without parsing a spelling** — the
/// declaration path ([`type_of_declaration`]) needs a name to anchor a declarator, and a type-id has none.
///
/// `None` for a type-id with no specifier sequence (an unparsable one) or one whose base type is the empty
/// spelling, which is this layer's way of saying "a type nobody can name" — see [`type_of_declaration_named`].
pub fn type_of_a_type_id(type_id: &CppSyntaxNode) -> Option<ComputedType> {
    let specifiers = type_id
        .children()
        .find(|child| CppDeclSpecifierSeq::can_cast(child.kind().into()))?;
    let mut wrapped = read_specifiers(&specifiers);
    if wrapped.to_string().is_empty() {
        return None;
    }
    for child in type_id.children() {
        if CppDeclarator::can_cast(child.kind().into()) {
            // A declarator carries every operator written around a name — `*`, `&`, `&&`, `[4]`, `(int)` — and the
            // declaration reader already walks it outside in. A type-id has no name, so its own range is the anchor.
            wrapped = type_of_declaration(
                &specifiers,
                Some(&child),
                source_range(child.text_range()),
                false,
            );
        } else if CppArrayType::can_cast(child.kind().into()) {
            wrapped = ComputedType::Array {
                of: Arc::new(wrapped),
                extent: array_extent(&child),
            };
        } else if CppParamList::can_cast(child.kind().into()) {
            wrapped = ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(wrapped),
                parameters: read_parameters(&child).into_boxed_slice(),
            }));
        }
    }
    Some(wrapped)
}

/// **The range of the identifier a declarator declares** — its first `NameExpr`, which is the name.
///
/// First and not last, and the order is the opposite of the one `parameters_of` uses for a good reason: a
/// declarator's own name is written **before** everything that belongs to what it declares — a parameter list
/// (`f(int x)`), an array extent (`arr[N]`), an initializer (`x = f()`). So the first name in a declarator is the
/// declared one, and every name after it belongs to something else.
fn declared_name_range(declarator: &CppSyntaxNode) -> Option<SourceRange> {
    typed_descendants::<CppNameExpr>(declarator)
        .next()
        .map(|child| source_range(child.get_range()))
}

/// The specifier sequence's contribution: the base type, with its leading `const`/`volatile` kept.
///
/// **Attributes and declaration specifiers are dropped**, and that is the bug this function was written for: the
/// old spelling-based reader answered `const [[nodiscard]] constexpr size_type` for a return type, because it
/// stripped a list of known keywords from text rather than reading the syntax. Here the only nodes that contribute
/// are the ones that *are* the type — a builtin, a name, a `decltype`, and an elaborated keyword, whose
/// `struct`/`union` tag is kept on the type itself — and everything else (`const`, `volatile`, storage class,
/// `constexpr`, attributes) is dropped because it is not part of what the type is *called*.
///
/// # Why the builtin words are gathered rather than taken from the first node
///
/// `unsigned long long` parses as **three** `BuiltinType` nodes — one per word — so reading the first gives
/// `unsigned`, which is a different type from the one the file wrote. They are joined in the order they appear,
/// which is the order the words are written in, and that is the whole rule: a builtin type's name *is* its words.
///
/// The qualifiers are dropped rather than modelled, and the reason is the same one [`ComputedType`] gives for keeping
/// spellings: this layer does not resolve aliases, so `const Int` and `Int` are already two names for one type, and
/// a `const` on the base would be a third axis no query here asks about.
/// Is this builtin specifier's text a **`typeof`/`decltype` spelling** — C23's, GNU's, or C++'s own?
fn is_a_typeof_spelling(word: &str) -> bool {
    let name = word.split('(').next().unwrap_or(word).trim();
    matches!(
        name,
        "typeof"
            | "typeof_unqual"
            | "__typeof__"
            | "__typeof"
            | "__decltype"
            | "decltype"
            | "__typeof_unqual__"
    )
}

/// The type a `typeof(…)`/`decltype(…)` specifier denotes, when its payload is a **type-id**.
///
/// `None` when the payload is an expression — `typeof(value)` — because that answer needs the semantic model and this
/// reader is given a tree and nothing else.
fn the_type_a_typeof_names(node: &CppSyntaxNode) -> Option<ComputedType> {
    // The payload is the node inside the parentheses; a type-id is written as a TypeId holding a
    // DeclSpecifierSeq, which is the node this reader understands.
    let payload = node.descendants().find(|child| {
        CppTypeId::can_cast(child.kind().into())
            || CppDeclSpecifierSeq::can_cast(child.kind().into())
    })?;
    let specifiers = if CppDeclSpecifierSeq::can_cast(payload.kind().into()) {
        payload
    } else {
        payload
            .children()
            .find(|child| CppDeclSpecifierSeq::can_cast(child.kind().into()))?
    };
    let read = read_specifiers_named(&specifiers, None, source_range(specifiers.text_range()));
    // An elaborated name keeps its keyword on the type: `struct point` reaches this reader as a specifier sequence
    // holding BuiltinType "struct" and NamedType "point", and the answer is `ComputedType::ElaboratedRecord` around `point`
    // — the class question sees through it, and C's conversion rule reads the tag. A payload that resolved to
    // nothing is not an answer.
    (!read.to_string().trim().is_empty()).then_some(read)
}
pub(crate) fn read_specifiers(specifiers: &CppSyntaxNode) -> ComputedType {
    read_specifiers_named(specifiers, None, source_range(specifiers.text_range()))
}

/// **Does this specifier sequence deduce the type it declares?** — see the note at the top of
/// [`read_specifiers_named`] for the measurement and for why the `typeof` family is asked here.
///
/// The first **significant** token is the whole question. A keyword kind answers it for `auto` and `decltype`; the
/// contextual spellings are compared here because no kind exists for them, and `__auto_type` is GNU's `auto`
/// (`__auto_type x = f();` is the shape that appears in the macro bodies of real C headers).
fn specifiers_deduce_the_type(specifiers: &CppSyntaxNode) -> bool {
    let first = specifiers.descendants_with_tokens().find_map(|element| {
        let token = element.into_token()?;
        match CppTokenKind::from(token.kind()) {
            CppTokenKind::Whitespace
            | CppTokenKind::Newline
            | CppTokenKind::LineComment
            | CppTokenKind::BlockComment => None,
            _ => Some(token),
        }
    });
    let Some(first) = first else {
        return false;
    };
    match CppTokenKind::from(first.kind()) {
        // **`decltype`, and the whole `typeof` family, are one keyword kind already.** The lexer maps `typeof`,
        // `typeof_unqual`, `__typeof__` and `__typeof` to [`CppTokenKind::DecltypeKeyword`], so this is a question
        // about a **kind** rather than about a spelling — and it is asked here, once, instead of in every rule that
        // reads a type.
        CppTokenKind::DecltypeKeyword => true,
        // **`auto` keeps its spelling**: it is the marker the deduction path reads (`is_a_deduced_type`), and a
        // declaration that answered "no type" instead lost its deduction — measured, two session tests went red when
        // this arm included `AutoKeyword`.
        _ => false,
    }
}

/// [`read_specifiers`], with the name the declaration declares — see [`type_of_declaration_named`].
pub(crate) fn read_specifiers_named(
    specifiers: &CppSyntaxNode,
    declared_name: Option<&str>,
    // Where the declared name is, so that a specifier which *is* that name (an out-of-line definition's
    // `LuaLexer::LuaReserved`) is told apart from a type that merely ends the same way (`std::any any`).
    declared_range: SourceRange,
) -> ComputedType {
    // **A specifier that *deduces* the type declares no written type**, and the answer is the empty spelling — the
    // one [`type_of_declaration_named`] returns before wrapping a declarator, which records `type_of: None`.
    //
    // The construct is not a type and never was: `auto` and `decltype(…)` are keywords whose kind the lexer knows,
    // while the `typeof` family is C23's and GNU's (`typeof`, `typeof_unqual`, `__typeof__`, `__typeof`,
    // `__auto_type`) and is **contextual** — a C++ file may name a variable `typeof` — so no keyword kind exists for
    // it, and the word is asked in this one place rather than in every rule that reads a type.
    //
    // Measured on libuv 1.53.1's Windows build (`docs/c-support.md` §7): the declaration
    // `__typeof__ ((void)0, *__atomic_exchange_ptr) v = (VAL);` inside GCC's `atomic_exchange_explicit` recorded
    // `type_of: Some("void")` — the `BuiltinType` inside the `typeof`'s own argument won the walk below — and
    // `assign-type-check` then reported `v`'s initialisation as a conversion "from `int` to `void`", twice over a
    // name no reader wrote. A deduced type is the case the rule's own documentation says is not its question.
    if specifiers_deduce_the_type(specifiers) {
        return ComputedType::builtin("");
    }

    let mut builtin: Vec<String> = Vec::new();
    // The **last** name in the sequence, and the last unmodelled node — see the two notes below.
    let mut named: Option<ComputedType> = None;
    // Was a class-like **body** written here without a name in front of it? See the answer below.
    let mut an_unnamed_body = false;
    // **A type splice names a type only after the compile-time reflection is evaluated.** The identifier inside
    // `typename [: schema :]` is the reflection variable, not a type name: reading it as one produced the type
    // `schema` for `typename[:schema:] stats{};`, and every member question then asked `schema` for its fields.
    let mut a_type_splice = false;
    // Was an **elaborated keyword** (`struct`, `class`, `union`, `enum`) written here? See the `BuiltinType` arm.
    let mut elaborated = false;
    // **Which C record tag**, when the keyword was `struct`/`union` — see [`RecordTag`]. `class` and `enum` are
    // elaborated too and are not record tags.
    let mut record_tag: Option<RecordTag> = None;
    // Was a **`const`** written in the sequence, before the type's name? See the end of this function.
    let mut qualifiers_written = Qualifiers::NONE;

    for child in specifiers.children_with_tokens() {
        let Some(node) = child.into_node() else {
            continue;
        };

        match CppSyntaxKind::from(node.kind()) {
            // **A documentation comment is not a specifier.** The parser attaches a `DocComment` node between a
            // constrained `auto` and its constraint; walking it as a type child made the comment part of the type
            // spelling (`std::ranges::view // … auto`). It is documentation, and it is skipped here.
            CppSyntaxKind::DocComment => continue,
            // The words of a builtin, in order — see the note above about `unsigned long long`.
            CppSyntaxKind::BuiltinType => {
                let word = CppBuiltinType::cast(node.clone())
                    .map(|builtin| builtin.get_type_text())
                    .unwrap_or_default();
                if word.is_empty() {
                    continue;
                }
                // **An elaborated keyword is not a type, and this is where it was being taken for one.** The
                // grammar reads `struct exarg` as **two** nodes —
                //
                // ```text
                // DeclSpecifierSeq "struct exarg"
                //   BuiltinType "struct"
                //   NamedType "exarg"
                // ```
                //
                // — so `builtin` was non-empty and won the answer below, while `named` held the only spelling
                // anything looks up. Measured: `typedef struct exarg exarg_T;` recorded `type_of: Some("struct")`,
                // the alias's target (which a cross-file lookup reads out of that field) was `struct`, and
                // `exarg_T` — the receiver of thousands of member questions in neovim — answered a member list of
                // zero. `unsigned long long` is unaffected: those words *are* the type.
                // **A C record's keyword is evidence, and it is kept.** `struct point` and `typedef int point;` write
                // the same name and mean different things, so the tag travels on the type ([`RecordTag`]) instead
                // of being dropped here. `class` and `enum` are elaborated specifiers too and are *not* C record
                // tags: a class is C++, and an enumeration is an arithmetic type.
                if let Some(tag) = RecordTag::of_a_word(&word) {
                    elaborated = true;
                    record_tag = Some(tag);
                } else if word == "class" || word == "enum" {
                    elaborated = true;
                } else if is_a_typeof_spelling(&word) {
                    // **`typeof(struct point)` *is* the type it names.** The payload of a `typeof`/`decltype` specifier
                    // is a type-id when the language allows one (C23's `typeof`, GNU's `__typeof__`), and the spelling
                    // is not: without this the fact recorded `typeof(struct point)`, which no scope and no member list
                    // has ever heard of. Measured on a nine-file C corpus: `origin.x` and `other_pointer->x` answered
                    // nothing, and `copy` recorded `typeof(value)` as its own type.
                    //
                    // An **expression** payload (`typeof(value)`) still needs the semantic model, which the fact builder
                    // does not have — it keeps its spelling here and the query path resolves it.
                    match the_type_a_typeof_names(&node) {
                        Some(denoted) => named = Some(denoted),
                        None => builtin.push(word),
                    }
                } else {
                    builtin.push(word);
                }
            }
            // A name: `Widget`, `std::vector<int>`, `T`, and the dependent form `typename T::value_type`. A plain
            // name is a `NamedType` and a template-id a `TemplateType` — see [`CppSyntaxKind::NamedType`].
            CppSyntaxKind::NamedType
            | CppSyntaxKind::TemplateType
            | CppSyntaxKind::TypenameType
            | CppSyntaxKind::QualifiedType => {
                if node
                    .children()
                    .any(|child| CppSpliceExpr::can_cast(child.kind().into()))
                {
                    a_type_splice = true;
                    continue;
                }
                // **The declarator's own qualified name is not a type.** An out-of-line definition writes it in the
                // specifier sequence — `std::map<std::string, LuaTokenKind> LuaLexer::LuaReserved = { … }` — and taking
                // "the last name" as the type recorded `LuaLexer::LuaReserved`. It is recognisable without guessing: the
                // spelling ends with `::` and the name being declared, and a *type* never does.
                let written = node.text().to_string();
                let written = written.trim();
                // **A declarator's qualified name, not a type that happens to end the same way.** The range is what
                // tells the two apart: `LuaLexer::LuaReserved` ends exactly where the declared name ends, while
                // `std::any any` writes the type *before* the name, one space short. Without the range the guard also
                // dropped `std::pair`, `std::string` … — every declaration whose type's last segment was its own name —
                // and an empty specifier sequence answered `void`: measured, `std::any any = 1;` hovered as `void any;`
                // and `type_at(any)` answered `void`.
                let is_the_declared_name = declared_name.is_some_and(|name| {
                    usize::from(node.text_range().end()) == declared_range.end_offset()
                        && written
                            .strip_suffix(name)
                            .is_some_and(|prefix| prefix.ends_with("::"))
                });
                if !is_the_declared_name && let Some(found) = read_named(&node) {
                    named = Some(found);
                }
            }
            // **`auto` and `decltype` are types this layer does not model**, and each is a spelling a caller
            // resolves elsewhere: `auto` is the placeholder the inference layer substitutes into, and
            // `decltype(x)` is an expression this layer would have to type to know. Keeping the spelling is what
            // lets the caller recognise them.
            CppSyntaxKind::AutoType | CppSyntaxKind::DecltypeType => {
                let written = CppBuiltinType::cast(node.clone())
                    .map(|builtin| builtin.get_type_text())
                    .unwrap_or_default();
                if !written.is_empty() && named.is_none() {
                    // **`auto` and `decltype(auto)` become their primaries**, so the placeholder question is
                    // structural wherever the value travels; a `decltype(x)` spelling is a name this layer cannot
                    // evaluate and keeps its display.
                    named = Some(ComputedType::builtin(written));
                }
            }
            // Not part of what the type is called. Qualifiers, attributes, storage class, `constexpr`, `inline`,
            // `friend` — a caller that needs to know a declaration was `static` or `friend` asks the declaration.
            //
            // **Except `const` and `volatile`, which are part of the type they are written on** — see the end of this
            // function. `volatile` used to be in the list below, which is how `volatile S v;` became `const S`: the
            // word was skipped and the answer was then built as if every qualified type were a `const` one
            // (`docs/worklog.md` P1-3).
            CppSyntaxKind::ConstQual => {
                qualifiers_written = qualifiers_written.with(Qualifiers::CONST);
            }
            CppSyntaxKind::VolatileQual => {
                qualifiers_written = qualifiers_written.with(Qualifiers::VOLATILE);
            }
            CppSyntaxKind::RestrictQual
            | CppSyntaxKind::Attribute
            | CppSyntaxKind::AttributeList
            | CppSyntaxKind::FriendDecl
            | CppSyntaxKind::StaticSpec
            | CppSyntaxKind::ExternSpec
            | CppSyntaxKind::ThreadLocalSpec
            | CppSyntaxKind::MutableSpec
            | CppSyntaxKind::RegisterSpec
            | CppSyntaxKind::InlineSpec
            | CppSyntaxKind::VirtualSpec
            | CppSyntaxKind::ExplicitSpec
            | CppSyntaxKind::ConstexprSpec
            | CppSyntaxKind::NoexceptSpec
            | CppSyntaxKind::AlignasSpec => {}
            // **An elaborated specifier whose class body is here**: `struct Widget { … }` is a definition, and the
            // type it declares is named by the `NameExpr` inside it — which the arms above do **not** return,
            // because the name is a *child* of this node rather than a sibling of it:
            //
            // ```text
            // DeclSpecifierSeq "struct Plain { int d; }"
            //   StructDef "struct Plain { int d; }"
            //     NameExpr "Plain"          <- the tag, one level down
            //     ClassBody "{ int d; }"
            // ```
            //
            // Reading it here is what makes `struct Plain { int d; } plain;` type `plain` as `Plain`; before, the
            // whole sequence was an *anonymous* body to this function, so the fact carried no type at all and
            // `plain.d` could not be answered. And for a `typedef`, the tag is what the members are filed under
            // (`typedef struct Tag { int d; } Alias;` files `d` under `Tag`), so the alias's target has to be the
            // tag rather than the definition's text.
            //
            // **Unless there is no name**, and then this is the only thing in the sequence that says anything at
            // all: `static const struct { unsigned char left; unsigned char right; } priority[] = …` is an
            // **unnamed** class type, and this layer cannot spell it. The answer is the empty spelling below and
            // *not* `void` — see the note there.
            CppSyntaxKind::ClassDef
            | CppSyntaxKind::StructDef
            | CppSyntaxKind::UnionDef
            | CppSyntaxKind::EnumDef
            | CppSyntaxKind::EnumClassDef => {
                let tag = node
                    .children()
                    .filter(|child| CppNameExpr::can_cast(child.kind().into()))
                    .filter_map(CppNameExpr::cast)
                    .map(|name| name.get_name_text().unwrap_or_default())
                    .find(|written| !written.is_empty());
                match tag {
                    // Assigned rather than only filled when empty: a tag is a name of the declaration's own, and
                    // the "last name wins" rule below is exactly the one that should apply to it.
                    Some(tag) => {
                        // **A definition writes its keyword too.** `struct point { … } origin;` carries the
                        // keyword on the definition node rather than as a sibling `BuiltinType`, and `origin` is
                        // still a `struct point` — so the tag is read from the node's own kind. `class` and `enum`
                        // definitions are not C record tags.
                        record_tag = match CppSyntaxKind::from(node.kind()) {
                            CppSyntaxKind::StructDef => Some(RecordTag::Struct),
                            CppSyntaxKind::UnionDef => Some(RecordTag::Union),
                            _ => record_tag,
                        };
                        named = Some(ComputedType::named(tag, Vec::new()));
                    }
                    None => an_unnamed_body = true,
                }
            }
            // **Anything else is not a type's name**, and the rule is the converse of the one above: what a file
            // writes in a specifier sequence that this layer has no rule for is a *keyword* far more often than it
            // is a type. Measured, the fallback that used to stand here produced `friend constexpr
            // iter_difference_t` for a friend declaration — a spelling that is not a type and cannot resolve. So a
            // node with no rule is kept only as a **last resort**, for the file that writes something this layer
            // does not model and would otherwise answer `void` for.
            _ => {}
        }
    }

    // **A `const` written before the type's name stays with it.** This function used to drop it, with the argument
    // that "this layer does not resolve aliases, so `const Int` and `Int` are already two names for one type" — and
    // that argument is true about *lookup*, which is what [`base_type_name`] and [`ComputedType::class_name`] strip
    // qualifiers for. It is false about the two questions a **declaration's recorded type** answers: whether a value
    // converts to it (`const char*` accepts a string literal and `char*` does not, which is where a production
    // project's `static constexpr const char* Name = "…";` was reported as "does not convert to `char*`"), and what
    // a reader is shown — the hover on that declaration said `char*`, which is not the type the file wrote.
    //
    // **The last name wins**, and the shape the rule exists for is a macro standing where a specifier goes: the
    // grammar reads `_EXPORT_STD extern "C++" __PURE_APPDOMAIN_GLOBAL _CRTDATA2_IMPORT istream cin;` as one
    // specifier sequence holding three names, and the type is the **last** of them. No C++ type is spelled as two
    // unqualified names in a row — `unsigned long` is two *keywords*, and a keyword is not a `NameExpr` — so the
    // count is the whole rule.
    //
    // Measured, and it is what made `std::cin` unanswerable: MSVC's `<iostream>` declares `cin` twice, and a reader
    // that took the first name recorded `__PURE_APPDOMAIN_GLOBAL` where the cooked reading of the same line recorded
    // `istream`, so the two declarations disagreed about the type and neither answered.
    let answer = if !builtin.is_empty() {
        ComputedType::builtin(builtin.join(" "))
    } else if let Some(named) = named {
        // **The tag wraps the name it was written before.** `struct point` is one type whose written keyword has to
        // survive the fact boundary — see [`RecordTag`] — and the wrapper is transparent to lookup and to the
        // conversion relation, so only its display and C's record rule read it.
        match record_tag {
            Some(tag) => ComputedType::ElaboratedRecord {
                tag,
                of: Arc::new(named),
            },
            None => named,
        }
    } else if an_unnamed_body || elaborated || a_type_splice {
        // **A class body nothing named is a type, and it has no spelling here.** `void` is not "no answer": it is a
        // *different type*, and recording it made `static const struct { … } priority[];` answer `void[]` — measured
        // on the `LuaLexer.cpp` fixture this was written for, and the hover then printed the wrong signature instead
        // of the file's own text. The empty spelling is what [`declared_type_of`] reads as "no type to name", which
        // is the honest answer for a spelling a compiler would print as `struct { … }` and this layer does not model.
        //
        // **An elaborated keyword with no name after it is the same answer**, and it is the leftover half of the
        // `BuiltinType` note above: `struct` where an unexpanded macro should have named the type. Returning `void`
        // would claim a type the file never wrote.
        //
        // **A type splice is the same answer for the same reason**: `typename [: schema :]` names whatever the
        // reflection variable evaluates to, and this layer does not evaluate it. The identifier inside the splice
        // must not become the type's spelling, so no type is recorded until a query that can evaluate it exists.
        return ComputedType::builtin("");
    } else {
        ComputedType::builtin("void")
    };
    if qualifiers_written.is_none() {
        answer
    } else {
        ComputedType::Qualified(Arc::new(QualifiedType {
            of: Arc::new(answer),
            is_const: qualifiers_written.is_const(),
            is_volatile: qualifiers_written.is_volatile(),
        }))
    }
}

/// A name **without** its arguments, and the arguments beside it: `std::vector<int>` is the class `std::vector`
/// with one argument.
///
///
/// The parser folds a whole qualified name — qualifiers, the template argument list and all — into **one
/// `NameExpr`**, so its text is `std::vector<int>` and the argument list is a *child* of it. So the two readings a
/// caller needs come from one node, and the cut between them is the first `<`:
///
/// ```text
/// what a class question asks        `std::vector`     what has members
/// what a consumer shows             `std::vector<int>`  [`ComputedType::Display`] writes it back
/// ```
///
/// Keeping the arguments **out** of the name rather than in it is what makes [`ComputedType::class_name`] a field read
/// instead of a second parse, and what makes a type with arguments compare unequal to the same class without them —
/// `std::vector` and `std::vector<int>` are different types, and a `std::vector` written as a template argument is
/// not a vector of nothing.
///
/// The arguments are read from their own child rather than by parsing the text, because an argument's text can
/// contain commas and parentheses that a splitter would get wrong.
fn read_named(node: &CppSyntaxNode) -> Option<ComputedType> {
    // **The wrapper owns the name and its arguments.** `CppTemplateType` is the typed node for `Type<int>`, so the
    // list is a direct child rather than "the last TemplateArgumentList somewhere below".
    // **A qualified dependent name is its segments.** `Base<T>::reference` has the `T` in a qualifier, so the
    // trailing-argument rule does not apply; the typed name nodes are joined with the scope separator.
    if matches!(
        CppSyntaxKind::from(node.kind()),
        CppSyntaxKind::QualifiedType | CppSyntaxKind::TypenameType
    ) && let Some(name) = node.descendants().find_map(CppNameExpr::cast)
        && !name.get_qualified_name().is_empty()
    {
        return Some(ComputedType::named(name.get_qualified_name(), Vec::new()));
    }
    let (name, list) = if let Some(typed) = CppTemplateType::cast(node.clone()) {
        (typed.get_name()?, typed.get_template_arguments())
    } else {
        (node.descendants().find_map(CppNameExpr::cast)?, None)
    };
    // **A trailing list is the type's arguments; a list in the middle is part of the name.** The second shape is
    // `Base<T>::reference`: its `T` cannot be a `Generic` argument of `reference`, so the whole qualified spelling is
    // the name, exactly as the old reading kept it.
    let trailing = list.filter(|list| list.syntax().text_range().end() == node.text_range().end());
    let written = if trailing.is_some() {
        name.get_qualified_name_without_arguments()
    } else {
        name.get_qualified_name()
    };
    if written.is_empty() {
        return None;
    }
    let arguments = trailing
        .map(|list| {
            list.get_args()
                .map(|argument| read_argument(argument.syntax()))
                .collect()
        })
        .unwrap_or_default();
    Some(ComputedType::named(written, arguments))
}

/// The types written in a template argument list, in order.
///
/// Three shapes, and each is a different answer rather than a different syntax:
///
/// * a **type** (`std::vector<int>`) is read as one;
/// * a **non-type argument** (`std::array<int, 4>`) is a value, and this layer models no values — so it is read as
///   the name of what was written, which is what makes `std::array<int, 4>` ask about `std::array` and not about
///   `std::array<int, 4>`;
/// * a **pack expansion** (`std::tuple<Args...>`) is a parameter standing for several arguments, which is a shape
///   of its own because substituting into it is not substituting into a name.
pub(crate) fn read_template_arguments(list: &CppSyntaxNode) -> Vec<ComputedType> {
    let mut arguments = Vec::new();

    for child in list.children() {
        let kind = CppSyntaxKind::from(child.kind());

        // A pack expansion is written as an argument ending in `...` — the parser gives it a node of its own, and
        // a spelling that ends in the ellipsis is the reading that does not depend on which node it chose.
        let text = child.text().to_string();
        let trimmed = text.trim();
        if trimmed.ends_with("...") {
            let inner = trimmed.trim_end_matches('.').trim();
            arguments.push(ComputedType::Pack(Arc::new(ComputedType::named(
                inner,
                Vec::new(),
            ))));
            continue;
        }

        match kind {
            CppSyntaxKind::TemplateArgument => {
                arguments.push(read_argument(&child));
            }
            _ => arguments.push(ComputedType::named(trimmed, Vec::new())),
        }
    }

    arguments
}

/// One template argument: its type if it writes one, and its own spelling otherwise.
fn read_argument(node: &CppSyntaxNode) -> ComputedType {
    if let Some(argument) = CppTemplateArg::cast(node.clone())
        && argument.has_pack_expansion()
        && let Some(inner) = argument.get_pack_name()
    {
        return ComputedType::Pack(Arc::new(ComputedType::named(inner, Vec::new())));
    }
    // `typename T::type` is a dependent name: the parser wraps it, and the `typename` keyword is a claim that what
    // follows is a type. The name is what this layer can carry.
    for child in node.children_with_tokens() {
        let Some(inner) = child.into_node() else {
            continue;
        };

        match CppSyntaxKind::from(inner.kind()) {
            // **A nested type-id**, which the grammar wraps as `TemplateArgument > TypeId > DeclSpecifierSeq > …`.
            // Read with the type-id reader rather than with `read_named`: the latter reconstructs the *spelling*
            // `Duo<A, B>` and would keep it as one opaque name, so a parameter inside it could never be substituted.
            // Measured on `Cursor<Duo<A, B>> find(…)`: the class's own `A`/`B` reached the card as the letters.
            CppSyntaxKind::TypeId => {
                if let Some(found) = type_of_a_type_id(&inner) {
                    return found;
                }
            }
            // Both wrappers: a written type name is what this arm is for, and a plain name is a `NamedType` while a
            // template-id is a `TemplateType`.
            CppSyntaxKind::TemplateType | CppSyntaxKind::NamedType => {
                if let Some(found) = read_named(&inner) {
                    return found;
                }
            }
            CppSyntaxKind::BuiltinType => {
                return ComputedType::builtin(inner.text().to_string().trim());
            }
            // **A value template argument is not a type.** `std::array<int, 3>` writes `3` as a
            // `TemplateArgument > LiteralExpr`; the old fallback called it a `Named("3")`, which a class question
            // then had to special-case. The value node is the honest shape.
            _ if CppExpr::can_cast(inner.kind().into()) => {
                return ComputedType::Value(Box::new(inner.text().to_string().trim().into()));
            }
            _ => {}
        }
    }

    ComputedType::named(node.text().to_string().trim(), Vec::new())
}

/// Does this node's span **contain the start** of that range?
///
/// The weaker test, and the right one for walking *down* a declarator: a declarator's span ends at its own last
/// child, and for `* p` that is the `NameExpr`'s end — except in the shapes where a trailing space puts the end one
/// byte past the name and an extent or a parameter list puts it further. Asking whether the node's span contains
/// the name **whole** is therefore the wrong question on the way down (`* p`'s inner declarator ends where the name
/// does, so it does not "cover" it), while asking whether it contains the name's *start* is exactly the question
/// every level of the chain answers yes to.
fn reaches(node: &CppSyntaxNode, range: SourceRange) -> bool {
    let own = node.text_range();
    usize::from(own.start()) <= range.start_offset && usize::from(own.end()) >= range.start_offset
}

/// The declarator **whose direct child is the name** — the bottom of the chain, where wrapping starts.
///
/// A declarator tree puts the name at the bottom: `* p` is a `Declarator` holding a `Declarator` holding the
/// `PointerType`, and a `NameExpr` holding `p`. This is the node whose *direct* child is that name, and finding it
/// is the whole of the walk below.
///
/// # Why the descent is by the name's *start*
///
/// Because a declarator's span is not required to contain the name whole. `* p`'s inner declarator spans `"* "` —
/// `(6, 8)` — while the name is `(8, 9)`: the end is one byte short, so a descent that asked "does this child
/// contain the name" would refuse the very node it is looking for and stop at the outer one, which is the shape
/// that read `Widget* p` as `Widget`.
fn declarator_holding_the_name(declarator: &CppSyntaxNode, name: SourceRange) -> CppSyntaxNode {
    let mut node = declarator.clone();

    loop {
        let next = node
            .children()
            .filter(|child| CppDeclarator::can_cast(child.kind().into()))
            .find(|child| reaches(child, name));

        match next {
            Some(child) => node = child,
            None => return node,
        }
    }
}

/// **Wrap `base` in everything the declarator wrote around the name.**
///
/// # The reading, and why a level list is not enough
///
/// A C declarator is read from the name outwards — `int (*p)[4]` says "`p` is a pointer to an array of four `int`s"
/// — and the type is built from the base in the **reverse** of that reading. Parentheses change the reading, which
/// is the whole difference between `int (*p)[4]` (a pointer to an array) and `int *p[4]` (an array of pointers).
/// A walk that applied a fixed level order got one of the two wrong: the earlier outside-in walk answered
/// `void*(int)` for `typedef void (*Callback)(int)` — a function returning a pointer, which is the type the file
/// did not write — and an inside-out walk answers `int(int)*`/`int*[4]` for the other grouping.
///
/// So this collects the declarator's operators in **reading order** (nearest the name first: the inner declarator,
/// then the postfix list/extent at this level, then the prefix pointer/reference wrappers), and applies them to the
/// base in reverse. That is exactly the language's rule, and it needs no special case for a parenthesised shape:
///
/// ```text
/// int (*p)[4]              name p → * (pointer) → [4] (array)                      Pointer(Array(int))
/// int *p[4]                name p → [4] (array) → * (pointer)                      Array(Pointer(int))
/// int (*table[3])(int)     name table → [3] → * → (int)                             Array(Pointer(Function(int)))
/// Widget* make()           name make → () → *                                       Function(Pointer(Widget))
/// int f(int)               name f → (int)                                           Function(int)
/// ```
///
/// A `ParameterList` at the name's own level is an **object's constructor call**, not a function type — see
/// [`type_of_declaration_named`] — and `declares_an_object` says so.
fn wrap(
    base: ComputedType,
    outermost: &CppSyntaxNode,
    innermost: &CppSyntaxNode,
    name: SourceRange,
    declares_an_object: bool,
) -> ComputedType {
    /// One operator the declarator wrote, in reading order.
    enum Step {
        Pointer,
        Reference { rvalue: bool },
        Array { extent: ArrayExtent },
        Parameters(Vec<ComputedType>),
    }

    /// The pointer/reference wrappers inside a declarator that does **not** reach the name — a prefix operator.
    fn prefix_steps(node: &CppSyntaxNode, steps: &mut Vec<Step>) {
        for child in node.children() {
            match CppSyntaxKind::from(child.kind()) {
                CppSyntaxKind::PointerType => steps.push(Step::Pointer),
                CppSyntaxKind::ReferenceType | CppSyntaxKind::RValueReferenceType => {
                    steps.push(Step::Reference {
                        rvalue: CppSyntaxKind::from(child.kind())
                            == CppSyntaxKind::RValueReferenceType,
                    })
                }
                CppSyntaxKind::Declarator => prefix_steps(&child, steps),
                _ => {}
            }
        }
    }

    /// Collect one level's steps in reading order: the way down first, then its postfix operators, then its prefix
    /// wrappers (nearest the name first, which is the reverse of the order they are written in).
    fn steps_of(
        level: &CppSyntaxNode,
        name: SourceRange,
        innermost: &CppSyntaxNode,
        declares_an_object: bool,
        steps: &mut Vec<Step>,
    ) {
        let down = level
            .children()
            .filter(|child| CppDeclarator::can_cast(child.kind().into()))
            .find(|child| reaches(child, name));
        if let Some(down) = &down {
            steps_of(down, name, innermost, declares_an_object, steps);
        }

        let at_the_name = level.text_range() == innermost.text_range();
        for child in level.children() {
            match CppSyntaxKind::from(child.kind()) {
                CppSyntaxKind::ArrayType => steps.push(Step::Array {
                    extent: array_extent(&child),
                }),
                CppSyntaxKind::ParameterList if !(declares_an_object && at_the_name) => {
                    steps.push(Step::Parameters(read_parameters(&child)))
                }
                _ => {}
            }
        }

        // The prefix wrappers, nearest the name first. `down` is the way to the name and is not one of them.
        let mut prefix = Vec::new();
        for child in level.children() {
            if down
                .as_ref()
                .is_some_and(|down| child.text_range() == down.text_range())
            {
                continue;
            }
            if CppDeclarator::can_cast(child.kind().into()) {
                prefix_steps(&child, &mut prefix);
            } else {
                match CppSyntaxKind::from(child.kind()) {
                    CppSyntaxKind::PointerType => prefix.push(Step::Pointer),
                    CppSyntaxKind::ReferenceType | CppSyntaxKind::RValueReferenceType => prefix
                        .push(Step::Reference {
                            rvalue: CppSyntaxKind::from(child.kind())
                                == CppSyntaxKind::RValueReferenceType,
                        }),
                    _ => {}
                }
            }
        }
        steps.extend(prefix.into_iter().rev());
    }

    let mut steps = Vec::new();
    steps_of(outermost, name, innermost, declares_an_object, &mut steps);

    let mut written = base;
    for step in steps.into_iter().rev() {
        written = match step {
            Step::Pointer => ComputedType::Pointer(Arc::new(written)),
            Step::Reference { rvalue } => ComputedType::Reference {
                to: Arc::new(written),
                rvalue,
            },
            Step::Array { extent } => ComputedType::Array {
                of: Arc::new(written),
                extent,
            },
            Step::Parameters(parameters) => ComputedType::Function(Arc::new(FunctionType {
                returns: Arc::new(written),
                parameters: parameters.into_boxed_slice(),
            })),
        };
    }
    written
}

/// The `[4]` of an array declarator, as the bound it states.
///
/// `[]` is [`ArrayExtent::Unspecified`], a number is [`ArrayExtent::Literal`], and **anything else is kept as the
/// declaration wrote it** — `COUNT`, `NSUBEXP`, `('z' - 'a' + 1)`, a template argument — because the bound is part of
/// the type and a layout question evaluates it where the declaration stands. Collapsing it to "no extent" made
/// `int a[COUNT]` indistinguishable from a flexible array `int a[]`, and the dimension survived only if a consumer
/// reassembled the declaration's spelling from the tree.
pub(crate) fn array_extent(node: &CppSyntaxNode) -> ArrayExtent {
    let text = node.text().to_string();
    let inside = text
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim();
    if inside.is_empty() {
        return ArrayExtent::Unspecified;
    }
    match inside.parse::<u64>() {
        Ok(literal) => ArrayExtent::Literal(literal),
        Err(_) => ArrayExtent::written(inside),
    }
}

/// The parameters of a `ParameterList`, as types — for a function type's shape.
pub(crate) fn read_parameters(list: &CppSyntaxNode) -> Vec<ComputedType> {
    let mut parameters = Vec::new();

    for parameter in list.children() {
        if !CppParam::can_cast(parameter.kind().into()) {
            continue;
        }

        let specifiers = parameter
            .children()
            .find(|child| CppDeclSpecifierSeq::can_cast(child.kind().into()));
        let declarator = parameter
            .children()
            .find(|child| CppDeclarator::can_cast(child.kind().into()));

        let Some(specifiers) = specifiers else {
            continue;
        };

        // A parameter with no declarator (`void f(int)`) declares no name: the whole of it is the type.
        match declarator {
            Some(declarator) => {
                // **A parameter written without a name is all type** — `void take(ctx*)`. The declarator holds the
                // pointer and no name at all, and the fallback took the `*` for a *name* and stripped it: measured,
                // `void take(ctx*)` read the parameter as `ctx`, so a call through a function pointer whose signature
                // is `(ctx*, void*)` was compared against `(ctx, void)` and a correct call was reported.
                let Some(named) = typed_descendants::<CppNameExpr>(&declarator).next() else {
                    let written = format!(
                        "{} {}",
                        subtree_text_spaced(&specifiers),
                        CppDeclarator::cast(declarator.clone())
                            .map(|typed| typed.get_type_suffix())
                            .unwrap_or_default()
                    );
                    parameters.push(parse_type_spelling(written.trim()));
                    continue;
                };
                let name = source_range(named.get_range());
                // A parameter is an object: a list of its own is the constructor call of a default argument
                // shape, not a function type.
                parameters.push(type_of_declaration(
                    &specifiers,
                    Some(&declarator),
                    name,
                    true,
                ));
            }
            None => parameters.push(read_specifiers(&specifiers)),
        }
    }

    parameters
}
/// **Is this written type one the compiler deduces?** — `auto`, and every spelling of it: `auto&`, `const auto&`,
/// `auto&&`, `decltype(auto)`, and an `auto*`.
///
/// The decorations are part of the *deduction*, not part of a type: `const`, `volatile`, `&`, `&&` and `*` are what
/// `auto` is being deduced **from**, so a comparison against exactly `"auto"` treats `auto&` as a written type. That
/// is how `auto& config = configs.emplace_back(…)` was once underlined as "initialised with a value that does not
/// convert to `auto&`", and how a hover card for `auto& syntaxTree` printed no type at all while the inlay hint beside
/// it drew `LuaSyntaxTree&`.
///
/// **One function, because two layers ask it**: the assignment check ("may I judge this conversion?") and the hover
/// card ("is the written type the whole answer, or is there a deduced one to show?"). Two spellings of the same rule
/// is how one of them ends up out of date.
pub fn is_a_deduced_type(written: &str) -> bool {
    let cleaned: String = written
        .chars()
        .filter(|character| !character.is_whitespace())
        .collect();
    let cleaned = cleaned
        .replace("const", "")
        .replace("volatile", "")
        .trim_end_matches(['&', '*'])
        .to_string();
    cleaned == "auto" || cleaned == "decltype(auto)"
}

/// **A type spelling with some names replaced by what they stand for** — whole words only.
///
/// This is the spelling-level twin of [`ComputedType::substituted`], and it exists for the one step that has no `ComputedType` to
/// work with: an **alias template**'s target. `template <class _Test, class _Ty> using enable_if_t = typename
/// enable_if<_Test, _Ty>::type;` is stored as the spelling after the `=`, and `enable_if_t<int, double>` has to become
/// `typename enable_if<int, double>::type` before anything can be looked up in it. The target is text at that point —
/// it is what the file wrote — so the substitution is text too.
///
/// Whole words, because `_Ty` is a prefix of `_Ty2` and a substring replacement would rewrite a name the alias never
/// mentioned. An identifier that is not one of `names` is left alone, which is the ordinary case: the target's own
/// `enable_if` and its `typename` are not parameters.
pub fn substituted_spelling<N: AsRef<str>, A: AsRef<str>>(
    written: &str,
    names: &[N],
    arguments: &[A],
) -> String {
    substituted_spelling_from(written, names, arguments)
}

/// **[`substituted_spelling`] that falls back to the parameter's own default** — the step a use that writes fewer
/// arguments than the declaration has parameters needs.
///
/// `_Alloc` has no argument in `std::vector<int>`, and its default is `allocator<int>`: a member whose type says
/// `_Alloc::value_type` cannot be resolved from the use alone, and answering `_Alloc::value_type&` is a spelling that
/// has no meaning where the reader is standing. Measured on `lineStartOffset`: with the default it is
/// `allocator<int>::value_type&` → `int&`; without it the chain stopped one hop short.
///
/// The default is written in **the declaration's own parameter names** (`_Alloc = allocator<_Ty>`), so it is itself
/// substituted with the same arguments before it is used. A default that names its own parameter is left alone —
/// that is a spelling this layer cannot expand, and expanding it would not terminate.
pub fn substituted_spelling_with_defaults<N: AsRef<str>, D: AsRef<str>, A: AsRef<str>>(
    written: &str,
    names: &[N],
    defaults: &[D],
    arguments: &[A],
) -> String {
    if names.is_empty() {
        return written.to_string();
    }

    let mut replacements: Vec<String> = Vec::with_capacity(names.len());
    for (at, name) in names.iter().enumerate() {
        let name = name.as_ref();
        let written_argument = arguments
            .get(at)
            .map(AsRef::as_ref)
            .filter(|argument| !argument.is_empty());
        let replacement = match written_argument {
            Some(argument) => argument.to_string(),
            None => defaults
                .get(at)
                .map(AsRef::as_ref)
                .map(str::trim)
                .filter(|default| !default.is_empty() && *default != name && !name.is_empty())
                // **Substituted as it is read**, because a default is written in the same parameter names:
                // `_Alloc = allocator<_Ty>` has to become `allocator<int>` before it can stand for `_Alloc`.
                .map(|default| substituted_spelling(default, names, arguments))
                .unwrap_or_default(),
        };
        replacements.push(replacement);
    }

    substituted_spelling_from(written, names, &replacements)
}

/// The walk itself: replace whole words that are one of `names` with the replacement at the same position, and leave
/// everything else alone. An **empty** replacement means "keep the word" — the parameter had neither an argument nor
/// a default, which is the state the caller must not turn into an erasure.
fn substituted_spelling_from<N: AsRef<str>, R: AsRef<str>>(
    written: &str,
    names: &[N],
    replacements: &[R],
) -> String {
    // **A use may write fewer arguments than the class declares parameters, and that is not a refusal.**
    //
    // `std::vector<MarkEvent>` writes one argument for a class declared with two parameters (`_Ty`, `_Alloc`), because
    // the second has a default. Requiring equal lengths made this return the spelling unchanged, and the chain it
    // broke was measured end to end on a real project: `events[Pos].U` answered `Unknown(NotDeclaredHere("_Ty"))`
    // because `std::vector<MarkEvent>::operator[]`'s `_Ty&` was never substituted.
    //
    // The pairing is the language's own — the arguments fill the parameters *in order* — so a parameter with a written
    // argument is substituted and the rest keep the spelling the declaration gave them (or their default, when the
    // caller has one — see [`substituted_spelling_with_defaults`]).
    if names.is_empty() || replacements.is_empty() {
        return written.to_string();
    }

    let mut out = String::with_capacity(written.len());
    let mut word = String::new();

    let flush = |word: &mut String, out: &mut String| {
        if word.is_empty() {
            return;
        }

        // **A name after `::` is a member, not a parameter and not an alias.** `typename _Mybase::const_iterator`
        // names a member of `_Mybase`, and the *alias* named in that spelling is `_Mybase` — the word after the `::`
        // is a name the class on the left declares, and replacing it is a different question with a wrong answer.
        //
        // Measured on `std::map`: the alias pass expands `const_iterator` into `typename _Mybase::const_iterator` and
        // then replaces *that* spelling's own tail again on the next pass, so a base's dependent return type came out
        // as `typename Tree<…>::typename Tree<…>::typename _Mybase::const_iterator` — a spelling no compiler reads.
        if out.ends_with("::") {
            out.push_str(word);
            word.clear();
            return;
        }

        // **A parameter with no replacement keeps the declaration's own spelling.** The pairing is by position, and a
        // use may write fewer arguments than the declaration has parameters (`std::vector<_Ty, _Alloc>` used as
        // `std::vector<int>`), so the lookup must not assume the two lists are the same length — indexing with the
        // parameter's position was an out-of-bounds read waiting for the first use that omitted an argument.
        match names
            .iter()
            .position(|name| {
                let name = name.as_ref();
                !name.is_empty() && name == word
            })
            .and_then(|at| replacements.get(at))
            .filter(|replacement| !replacement.as_ref().is_empty())
        {
            Some(replacement) => out.push_str(replacement.as_ref()),
            None => out.push_str(word),
        }
        word.clear();
    };

    for character in written.chars() {
        if character.is_alphanumeric() || character == '_' {
            word.push(character);
            continue;
        }

        flush(&mut word, &mut out);
        out.push(character);
    }
    flush(&mut word, &mut out);

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_parser::CppDeclSpecifierSeq;
    use cpp_parser::CppDeclarator;
    use cpp_parser::CppNameExpr;
    use cpp_parser::source_range;
    use cpp_parser::typed_descendants;
    use cpp_parser::{CppParser, ParserConfig};

    use crate::Known;

    /// **A `Named` pointee is not a refusal** — a class's own alias is not a type this relation can compare.
    ///
    /// Reported from an editor: `std::from_chars(text.data(), text.data() + text.size(), parsed)` on a
    /// `std::string_view` was flagged *"this passes `text.data()` where `const char*` is declared"*. `data()` is
    /// declared `const_pointer data() const`, the class writes `using const_pointer = const value_type*;`, and the
    /// spelling arrived here as a pointer to **`value_type`** — an alias this layer had not substituted. Comparing it
    /// with `char*` answered `No`, and every such call was reported.
    ///
    /// Two builtins still disagree, which is the case this arm exists for: `char*` is not `int*`.
    #[test]
    fn a_named_pointee_is_not_a_refusal() {
        let from = parse_type_spelling("const value_type*");
        let to = parse_type_spelling("const char*");
        assert!(
            matches!(from.convertible_to(&to), Known::Unknown(_)),
            "an unresolved alias in a pointer is not a refusal: {from:?} -> {to:?}"
        );
        assert!(
            matches!(
                parse_type_spelling("char*").convertible_to(&parse_type_spelling("int*")),
                Known::No
            ),
            "two builtin pointees that differ are still a refusal"
        );
    }

    /// **A function type's parameter list splits at its own commas, not at a template argument's.** `int(std::pair<int,
    /// int>)` is a function taking one `std::pair<int, int>`; a bare `split(',')` made it two parameters, `std::pair<int`
    /// and `int>` — a type nobody wrote, and one that then answered overload and conversion questions.
    #[test]
    fn a_function_types_nested_template_comma_is_one_parameter() {
        let parsed = parse_type_spelling("int(std::pair<int, int>)");
        let ComputedType::Function(function) = &parsed else {
            panic!("a function type: {parsed:?}");
        };
        assert_eq!(
            function.parameters.len(),
            1,
            "one parameter, not one per comma: {parsed:?}"
        );
        assert!(
            matches!(
                &function.parameters[0],
                ComputedType::Generic(generic)
                    if generic.name == "std::pair" && generic.arguments.len() == 2
            ),
            "the parameter is `std::pair<int, int>`: {parsed:?}"
        );
    }

    /// **A template-template parameter is the head of a generic, not an argument** — the alias
    /// `template <template <typename> class C, typename T> using MadeOf = C<T>;` parses `C<T>` as a generic whose
    /// name is `C`, and pairing `C` with `Store`, `T` with `int` has to produce `Store<int>`.
    ///
    /// The alias walk used to do this by substituting text and reading the answer back; this pins the structural
    /// rule that replaced it.
    #[test]
    fn a_template_template_parameter_is_the_head_of_a_generic() {
        let target = with_template_parameters(parse_type_spelling("C<T>"), &["C", "T"]);
        let bindings = TypeBindings::new(
            vec!["C".to_string(), "T".to_string()],
            vec![parse_type_spelling("Store"), parse_type_spelling("int")],
        );
        assert_eq!(bindings.applied_to(&target).to_string(), "Store<int>");

        // A head that is itself a template-id appends the use's arguments after its own.
        let target = with_template_parameters(parse_type_spelling("C<T>"), &["C", "T"]);
        let bindings = TypeBindings::new(
            vec!["C".to_string(), "T".to_string()],
            vec![
                parse_type_spelling("std::vector<char>"),
                parse_type_spelling("int"),
            ],
        );
        assert_eq!(
            bindings.applied_to(&target).to_string(),
            "std::vector<char, int>"
        );
    }

    /// **A parameter inside a template-id is still a parameter.**
    ///
    /// Reported from an editor: hovering `box.query(1)` on a `Box<int>` answered `std::optional<V> query(int key)` —
    /// the class's own spelling. The substitution chain was verified up to this function (`substituted_members`
    /// logged `base "Box"`, `names ["V"]`, `arguments ["int"]`), so the rewrite itself is the last link: `V` here sits
    /// between `<` and `>`, and a word rule that needs whitespace around a name would leave it alone.
    #[test]
    fn a_parameter_inside_a_template_id_is_substituted() {
        let names = vec!["V".to_string()];
        let arguments = vec!["int".to_string()];
        for (written, expected) in [
            ("std::optional<V>", "std::optional<int>"),
            ("const V&", "const int&"),
            ("std::vector<V>", "std::vector<int>"),
            ("V*", "int*"),
            (
                "std::optional<V> query(int key)",
                "std::optional<int> query(int key)",
            ),
        ] {
            assert_eq!(
                substituted_spelling(written, &names, &arguments),
                expected,
                "`{written}`"
            );
        }
    }

    /// The type of `name`, read the way a query reads it — see [`type_of_declarator`].
    ///
    /// The **last** declaration of that name, because every fixture declares before it uses and the question these
    /// tests ask is about the declaration's own type.
    fn type_of(source: &str, name: &str) -> ComputedType {
        type_of_declarator(source, name)
    }

    fn written(source: &str, name: &str) -> String {
        type_of(source, name).to_string()
    }

    /// The type of `name` read the way **a query reads it**: the specifier sequence, the declarator, and the range
    /// of the name the declarator declares.
    ///
    /// The **shortest** declarator containing the name is the one that declares it: a declaration holds the
    /// declarators of what it declares *and* of the parameters it takes, and both contain the name — so a search
    /// that took the first would answer about `g` when the question was about `value`.
    fn type_of_declarator(source: &str, name: &str) -> ComputedType {
        let tree = CppParser::parse(source, ParserConfig::default());
        let root = tree.get_red_root();

        let declared = root
            .descendants()
            .filter(|child| CppDeclarator::can_cast(child.kind().into()))
            .filter(|child| {
                typed_descendants::<CppNameExpr>(child)
                    .any(|inner| inner.syntax().text().to_string().trim() == name)
            })
            .min_by_key(|child| {
                usize::from(child.text_range().end()) - usize::from(child.text_range().start())
            })
            .unwrap_or_else(|| panic!("{name} is declared in {source:?}"));

        let specifiers = declared
            .ancestors()
            .find_map(|node| {
                node.children()
                    .find(|child| CppDeclSpecifierSeq::can_cast(child.kind().into()))
            })
            .unwrap_or_else(|| panic!("{name} has a specifier sequence in {source:?}"));

        type_of_declaration(
            &specifiers,
            Some(&declared),
            source_range(declared.text_range()),
            // The test helper asks "what type does this declaration write", not "what is this object" — a
            // declaration whose own list is its type (a function, a typedef) must keep it.
            false,
        )
    }

    #[test]
    fn a_builtin_is_its_words_in_order() {
        assert_eq!(written("int x;", "x"), "int");
        assert_eq!(
            written("unsigned long long big;", "big"),
            "unsigned long long"
        );
        assert_eq!(written("char c;", "c"), "char");
    }

    /// **C's tag is part of the type.** `struct point` and `union value` write a keyword that tells a record from a
    /// `typedef` of something else. The CST reader keeps it on the type — as `ComputedType::ElaboratedRecord` — rather than
    /// dropping it, so a stored fact and the conversion question both have it and neither reads
    /// a spelling for it.
    #[test]
    fn a_c_record_keeps_its_tag_on_the_type() {
        let pointed = type_of("struct point *p;", "p");
        assert_eq!(pointed.to_string(), "struct point*");
        let ComputedType::Pointer(to) = &pointed else {
            panic!("`struct point *p` is a pointer: {pointed:?}");
        };
        assert!(
            matches!(
                &**to,
                ComputedType::ElaboratedRecord { tag: RecordTag::Struct, of }
                    if of.class_name() == Some("point")
            ),
            "the pointer's pointee is the elaborated record: {to:?}"
        );
        assert_eq!(pointed.class_name(), None, "a pointer names no class");

        let value = type_of("union value v;", "v");
        assert_eq!(value.to_string(), "union value");
        assert!(
            matches!(
                value,
                ComputedType::ElaboratedRecord {
                    tag: RecordTag::Union,
                    ..
                }
            ),
            "a union writes its own tag: {value:?}"
        );
        assert_eq!(
            value.class_name(),
            Some("value"),
            "the tag is transparent to the class question"
        );

        // **The spelling parser and the tree agree**, so a type that crossed a fact boundary and came back is the
        // same shape.
        assert_eq!(parse_type_spelling(&pointed.to_string()), pointed);
        assert_eq!(parse_type_spelling("union value"), value);

        // **An `enum` is not a record tag** — it is an arithmetic type in C, and `enum colour c = 3;` is ordinary
        // code — so the reader reports the name alone.
        assert_eq!(written("enum colour c = 3;", "c"), "colour");
        assert!(!matches!(
            parse_type_spelling("colour"),
            ComputedType::ElaboratedRecord { .. }
        ));

        // **A typedef use writes no keyword** and stays unelaborated; the alias target may carry the record.
        let typedef_use = type_of("typedef struct point point;\npoint p;", "p");
        assert!(
            matches!(typedef_use, ComputedType::Named(_)),
            "a typedef use writes no keyword: {typedef_use:?}"
        );
        assert_eq!(
            type_of("typedef struct point point;", "point").to_string(),
            "struct point",
            "the alias's target is the elaborated record the definition named"
        );
    }

    /// **The pointer lives in the declarator and the base in the specifiers**, and the two have to be joined in
    /// the right order — outermost operator nearest the type.
    ///
    /// **`const Widget*` is a pointer to a `const Widget`, and the `const` is part of the answer.** This expectation
    /// used to be `Widget*`, because the specifier reader dropped qualifiers on the argument that they say nothing
    /// about *which class* a spelling names — true for a member lookup, false for the type a declaration records: it
    /// made `static constexpr const char* Name = "…";` a `char*`, and a string literal "does not convert" to that.
    /// `ComputedType::class_name` remains transparent to the qualifier, so lookups are unaffected.
    #[test]
    fn a_pointer_and_a_reference_are_read_out_of_the_declarator() {
        assert_eq!(written("Widget* p;", "p"), "Widget*");
        assert_eq!(written("Widget** pp;", "pp"), "Widget**");
        assert_eq!(written("Widget& r;", "r"), "Widget&");
        assert_eq!(written("Widget&& rr;", "rr"), "Widget&&");
        assert_eq!(written("const Widget* q;", "q"), "const Widget*");
    }

    /// **A name is read without its template arguments and with them.** The class question wants the first, the
    /// type a consumer shows is the second, and both come from one node.
    #[test]
    fn a_name_keeps_its_arguments_and_offers_its_class() {
        let found = type_of("std::vector<int> v;", "v");
        assert_eq!(found.to_string(), "std::vector<int>");
        assert_eq!(found.class_name(), Some("std::vector"));
        assert_eq!(found.arguments().len(), 1);
        assert_eq!(found.arguments()[0].to_string(), "int");

        let nested = type_of("std::map<std::string, int> m;", "m");
        assert_eq!(nested.class_name(), Some("std::map"), "{nested}");
        assert_eq!(nested.arguments().len(), 2, "{nested}");

        // **The bug this was written for**: the whole spelling handed to a class query. `_Cont>` and
        // `std::vector<int>` are not class names, and a query given one answers "nothing declares it".
        let no_arguments = type_of("std::vector<int> v;", "v");
        assert_ne!(no_arguments.class_name(), Some("std::vector<int>"));
    }

    /// An array's extent is kept, and an array **decays** to a pointer when it is used — which is the difference
    /// between what a declaration says and what an expression of it is.
    ///
    /// **A dimension that is a name is kept as written**, not collapsed into a flexible array's "no bound": `int
    /// arr[COUNT]` displays `[COUNT]`, and its extent is the structured [`ArrayExtent::Written`] a layout question
    /// evaluates rather than a lost dimension it has to find again by reassembling the declaration.
    #[test]
    fn an_array_keeps_its_extent_and_decays_when_used() {
        let array = type_of("int arr[4];", "arr");
        assert_eq!(array.to_string(), "int[4]");
        assert_eq!(array.decay().to_string(), "int*");
        assert_eq!(array.class_name(), None);
        assert_eq!(
            array,
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                extent: ArrayExtent::Literal(4),
            }
        );

        let unknown = type_of("int arr[];", "arr");
        assert_eq!(unknown.to_string(), "int[]");
        assert!(
            matches!(
                &unknown,
                ComputedType::Array {
                    extent: ArrayExtent::Unspecified,
                    ..
                }
            ),
            "a flexible array is not a named dimension: {unknown:?}"
        );

        let named = type_of("enum { COUNT = 3 }; int arr[COUNT];", "arr");
        assert_eq!(named.to_string(), "int[COUNT]");
        assert!(
            matches!(
                &named,
                ComputedType::Array {
                    extent: ArrayExtent::Written(written),
                    ..
                } if written.as_str() == "COUNT"
            ),
            "the declaration keeps its dimension: {named:?}"
        );

        // **Both dimensions survive a multi-dimensional declarator.** The reader applies the suffix that is
        // written last first (the declarator's own nesting), which this batch does not change; what matters here is
        // that neither a literal nor a named bound is lost on the way.
        let two_dimensional = type_of("int grid[2][COUNT];", "grid");
        let ComputedType::Array { extent, of } = &two_dimensional else {
            panic!("a declarator with two extents is an array: {two_dimensional:?}");
        };
        assert_eq!(extent, &ArrayExtent::Literal(2));
        assert!(
            matches!(
                &**of,
                ComputedType::Array {
                    extent: ArrayExtent::Written(written),
                    ..
                } if written.as_str() == "COUNT"
            ),
            "the inner dimension is kept too: {two_dimensional:?}"
        );
    }

    /// A reference **decays to what it refers to**, which is what makes `Widget& w; w.size` a member of `Widget`.
    #[test]
    fn a_reference_decays_to_what_it_refers_to() {
        let reference = type_of("Widget& r;", "r");
        assert_eq!(reference.decay().to_string(), "Widget");
        assert_eq!(
            reference.class_name(),
            Some("Widget"),
            "a class question sees through it"
        );
    }

    /// A `*` on a pointer gives the pointee, and on anything else gives nothing — a class with an `operator*` needs
    /// the index, and an ill-formed `*` needs a diagnostic this layer does not write.
    #[test]
    fn a_pointee_is_read_out_of_a_pointer() {
        assert_eq!(
            type_of("Widget* p;", "p")
                .pointee()
                .map(|found| found.to_string()),
            Some("Widget".to_string())
        );
        assert_eq!(type_of("int x;", "x").pointee(), None);
    }

    /// **A function's type is what it returns and what it takes**, and the parameters of a function *pointer*
    /// belong to the pointer's pointee rather than to the declaration.
    #[test]
    fn a_function_type_keeps_its_parameters() {
        let found = type_of("int f(int a, double b);", "f");
        assert_eq!(found.to_string(), "int(int, double)");
    }

    /// **A template parameter is a name nothing has defined yet**, which is a different answer from a class of the
    /// same spelling — and a caller tells them apart by what it knows, not by the text.
    #[test]
    fn a_parameter_in_a_template_body_is_read_as_a_name() {
        let found = type_of("template <class T> void f(T value) { }", "value");
        assert_eq!(found.to_string(), "T");
        assert_eq!(
            found.class_name(),
            Some("T"),
            "the text is a name either way"
        );

        let parameter = ComputedType::TemplateParameter("T".into());
        assert!(parameter.depends_on_a_parameter());
        assert!(!ComputedType::named("Widget", Vec::new()).depends_on_a_parameter());
    }

    /// **A name after `::` is a member, not a parameter and not an alias.**
    ///
    /// The alias pass expands a name into the spelling its declaration wrote, and the spelling it produces can end in
    /// a member name — `using const_iterator = typename _Mybase::const_iterator;`. Replacing that tail again on the
    /// next pass is what made a base's dependent return type come out as
    /// `typename _Tree<…>::typename _Tree<…>::typename _Mybase::const_iterator`, measured on `std::map`'s `find`.
    #[test]
    fn a_name_after_a_scope_operator_is_not_substituted() {
        let names = vec!["const_iterator".to_string(), "_Mybase".to_string()];
        let replacements = vec![
            "typename _Mybase::const_iterator".to_string(),
            "Tree<int>".to_string(),
        ];
        assert_eq!(
            substituted_spelling("typename _Mybase::const_iterator", &names, &replacements),
            "typename Tree<int>::const_iterator",
            "the `const_iterator` after the `::` is the member the qualifier declares, and the qualifier is the \
             alias that gets substituted"
        );
        // **…and the qualifier itself is still substituted**, which is the half the pass exists for.
        assert_eq!(
            substituted_spelling("_Mybase::value_type", &names, &replacements),
            "Tree<int>::value_type",
            "the alias in front of the `::` is what the pass expands"
        );
    }

    /// **Substitution is by name and by position** — the operation that makes a member of `std::vector<T>`
    /// answerable once the use says what `T` is.
    #[test]
    fn a_parameter_is_substituted_by_name() {
        let names = vec!["T".to_string(), "Alloc".to_string()];
        let arguments = vec![
            ComputedType::builtin("int"),
            ComputedType::named("std::allocator<int>", Vec::new()),
        ];
        let substitutions = TypeSubstitutions::new(&names, &arguments);

        let reference = ComputedType::Reference {
            to: Arc::new(ComputedType::TemplateParameter("T".into())),
            rvalue: false,
        };
        assert_eq!(reference.substituted(&substitutions).to_string(), "int&");

        let pair = ComputedType::named(
            "std::pair",
            vec![
                ComputedType::TemplateParameter("T".into()),
                ComputedType::TemplateParameter("Alloc".into()),
            ],
        );
        assert_eq!(
            pair.substituted(&substitutions).to_string(),
            "std::pair<int, std::allocator<int>>"
        );

        // A parameter with no argument stays itself rather than becoming nothing: a `std::vector` written without
        // arguments is not a vector of nothing.
        let none = TypeSubstitutions::new(&names, &[]);
        assert_eq!(
            ComputedType::TemplateParameter("T".into())
                .substituted(&none)
                .to_string(),
            "T"
        );
    }

    /// A type that holds a parameter anywhere is one only instantiation can finish — the predicate a caller uses
    /// before spending an index query on it.
    #[test]
    fn a_type_that_holds_a_parameter_says_so() {
        assert!(
            ComputedType::Pointer(Arc::new(ComputedType::TemplateParameter("T".into())))
                .depends_on_a_parameter()
        );

        assert!(
            ComputedType::named(
                "std::vector",
                vec![ComputedType::TemplateParameter("T".into())],
            )
            .depends_on_a_parameter()
        );

        assert!(
            !ComputedType::named("std::vector", vec![ComputedType::builtin("int")])
                .depends_on_a_parameter()
        );
    }

    /// **Attributes and declaration specifiers are not part of a type.** The old reader answered
    /// `const [[nodiscard]] constexpr size_type` for a return type, because it stripped a list of keywords from
    /// text; the syntax says which nodes are the type, and everything else is dropped.
    ///
    /// **`const` is not in that list.** It is a cv-qualifier and part of the type it is written on, which is why
    /// `static const int count` records `const int`; `constexpr`, `static` and an attribute are not types at all.
    #[test]
    fn attributes_and_specifiers_are_not_part_of_the_type() {
        assert_eq!(written("static const int count = 1;", "count"), "const int");
        assert_eq!(written("constexpr int size = 2;", "size"), "int");
        assert_eq!(written("[[nodiscard]] int f();", "f"), "int()");
    }

    /// **A macro standing where a specifier goes is not the type** — the **last** name in the sequence is.
    ///
    /// The shape is MSVC's, and it is not a corner: `<iostream>` declares `cin` as
    /// `_EXPORT_STD extern "C++" __PURE_APPDOMAIN_GLOBAL _CRTDATA2_IMPORT istream cin;`, which the grammar reads as
    /// a specifier sequence holding three names. A reader that took the first recorded
    /// `__PURE_APPDOMAIN_GLOBAL` where the cooked reading of the same line recorded `istream` — so the two
    /// declarations of `cin` disagreed about the type and **neither answered**: `std::cin`, `std::cin.read` and a
    /// completion after `std::cin.` all had nothing to say.
    #[test]
    fn the_last_name_in_a_specifier_sequence_is_the_type() {
        assert_eq!(
            written(
                "extern \"C++\" __PURE_APPDOMAIN_GLOBAL _CRTDATA2_IMPORT istream cin;",
                "cin"
            ),
            "istream"
        );
        // And the ordinary single-name case is unaffected.
        assert_eq!(written("Widget w;", "w"), "Widget");
    }

    /// **A spelling read back into a shape**, which is what the index path needs: a `DeclFact` records the type as
    /// text, and a member query needs the *class* in it.
    ///
    /// The one thing pinned here is [`ComputedType::class_name`], because everything else a wrong reading loses is
    /// recoverable and a wrong class name is not: it sends a member query to a class that does not exist.
    #[test]
    fn a_spelling_is_read_back_into_the_class_it_names() {
        let class_of = |written: &str| {
            parse_type_spelling(written)
                .class_name()
                .map(str::to_string)
        };
        assert_eq!(class_of("Widget"), Some("Widget".to_string()));
        assert_eq!(
            class_of("std::vector<int>"),
            Some("std::vector".to_string())
        );
        assert_eq!(
            class_of("std::map<std::string, int>"),
            Some("std::map".to_string()),
            "the commas inside the argument list are not the type's own"
        );
        assert_eq!(
            class_of("Widget*"),
            None,
            "a pointer names no class — decay first"
        );
        assert_eq!(class_of("const Widget&"), Some("Widget".to_string()));
        assert_eq!(class_of("Widget&&"), Some("Widget".to_string()));
        assert_eq!(
            class_of("const Widget* const"),
            None,
            "the `const` on either side does not make it a class"
        );
        assert_eq!(
            class_of("std::vector<std::pair<int, int>>&"),
            Some("std::vector".to_string())
        );
        // **A builtin is not a class**, which is why `parse_type_spelling` carries the language's own list of words:
        // reading `int` as a name would make a member access on an `int` ask the index for a class called `int` and
        // report "nothing declares it" — which a reader takes as "this class is missing" rather than "this is not a
        // class at all".
        assert_eq!(class_of("int"), None);
    }

    /// **The operators come off in the order they were written**, which is the order that makes the last one the
    /// outermost.
    #[test]
    fn a_spelling_peels_its_operators_outside_in() {
        let pointed = parse_type_spelling("Widget*");
        assert!(
            matches!(pointed, ComputedType::Pointer(_)),
            "a trailing `*` is a pointer, whatever it is written after: {pointed:?}"
        );
        assert_eq!(pointed.to_string(), "Widget*");
        assert_eq!(parse_type_spelling("Widget**").to_string(), "Widget**");
        assert_eq!(parse_type_spelling("Widget&").to_string(), "Widget&");
        assert_eq!(parse_type_spelling("Widget&&").to_string(), "Widget&&");

        // A reference to a pointer and a pointer to a reference are the same spelling read from the two ends, and
        // the difference is which end was peeled first: the last operator written is the outermost one.
        let reference_to_pointer = parse_type_spelling("Widget*&");
        assert!(
            matches!(reference_to_pointer, ComputedType::Reference { .. }),
            "the outermost operator is the one written last: {reference_to_pointer:?}"
        );
        // **A reference is not a pointer**, and the two questions are deliberately different: `pointee` answers
        // "what does a `*` give", which a reference has no operator for, while `decay` and `class_name` see through
        // it because C++ does.
        assert!(
            reference_to_pointer.pointee().is_none(),
            "`*` on a reference is not the pointer it refers to"
        );
        // A reference to a *class*, which is the shape a member access is written on, does see through.
        assert_eq!(
            parse_type_spelling("Widget&").class_name(),
            Some("Widget"),
            "a member access on a reference is a member of what it refers to"
        );

        // Arrays nest from the right: `int[2][3]` is two arrays of three, so peeling `[3]` leaves `int[2]` for the
        // recursion and the *outer* type is the `[2]`.
        let nested = parse_type_spelling("int[2][3]");
        assert_eq!(nested.to_string(), "int[2][3]");
        assert_eq!(
            nested.decay().to_string(),
            "int[2]*",
            "an array decays to a pointer to its element, and the element here is itself an array"
        );
    }

    /// **A function type keeps what it takes.** `int(int, double)` is what a `DeclFact::returns` records for a
    /// function, and reading it back must not lose the parameters — a call query asks how many there are.
    #[test]
    fn a_function_spelling_keeps_its_parameters() {
        let found = parse_type_spelling("int(int, double)");
        assert_eq!(found.to_string(), "int(int, double)");

        let ComputedType::Function(function) = &found else {
            panic!("a parameter list at the end is a function type: {found:?}");
        };
        assert_eq!(function.returns.to_string(), "int");
        assert_eq!(function.parameters.len(), 2);
    }

    /// **A sub-type is shared, not copied.** This is the property the [`Arc`] is there for, and it is worth a test
    /// because the failure is invisible: an owned child still *works*, it just clones a whole tree every time a
    /// query looks inside a type.
    ///
    /// `Arc::ptr_eq` is the check that cannot pass by accident: two equal types built separately are two
    /// allocations, so a `pointee` that answered with a fresh one would fail here.
    #[test]
    fn a_sub_type_is_handed_out_shared_rather_than_copied() {
        let pointee = Arc::new(ComputedType::named("Widget", Vec::new()));
        let pointer = ComputedType::Pointer(Arc::clone(&pointee));

        let handed_out = pointer.pointee().expect("a pointer has a pointee");
        assert!(
            std::ptr::eq(handed_out, &*pointee),
            "the pointee is the same allocation, not a copy of it"
        );

        // A clone of a compound type shares its children rather than copying them down.
        let cloned = pointer.clone();
        let ComputedType::Pointer(to) = &cloned else {
            panic!("a clone of a pointer is a pointer");
        };
        assert!(Arc::ptr_eq(to, &pointee));
    }

    /// **A reference target is judged by its referent**, which is where the standard library's signatures live.
    ///
    /// `void push_back(const _Ty&)` instantiated at `int` declares `const int&`, and this relation had no arm for a
    /// `Reference` on the right: a `const char*` against it fell through to `Unknown`, and a check that reports only
    /// a definite `No` said nothing — measured on a `std::vector<int>`, `push_back("123131")` was silent while the
    /// same mistake against a by-value `int` parameter was reported.
    ///
    /// The two answers below are the whole rule: binding to a reference is the conversion to the referent, so a
    /// string where an `int` is expected is `No`, and an `int` where an `int` is expected is `Yes`.
    #[test]
    fn a_reference_target_is_judged_by_its_referent() {
        let a_string = parse_type_spelling("const char[7]");
        let an_int_reference = parse_type_spelling("const int&");
        assert!(
            matches!(a_string.convertible_to(&an_int_reference), Known::No),
            "a string literal does not bind to a `const int&`: {:?}",
            a_string.convertible_to(&an_int_reference)
        );

        let an_int = parse_type_spelling("int");
        assert!(
            matches!(an_int.convertible_to(&an_int_reference), Known::Yes(())),
            "an `int` binds to a `const int&`: {:?}",
            an_int.convertible_to(&an_int_reference)
        );

        // And the rule is about the **referent's** class, not about references in general: a `std::string`
        // parameter may have a converting constructor, so the answer stays `Unknown` rather than becoming `No`.
        let a_string_target = parse_type_spelling("const std::string&");
        assert!(
            matches!(a_string.convertible_to(&a_string_target), Known::Unknown(_)),
            "a class with a conversion constructor is not this layer's answer: {:?}",
            a_string.convertible_to(&a_string_target)
        );
    }

    /// **A pointer does not bind to a non-const reference, and two pointers to different builtin pointees do not
    /// convert** — the two rules that stopped `println(ostream&)` and `println(FILE*)` from being offered as the
    /// meaning of `println("…")`.
    ///
    /// Each direction is pinned, because the rules are about what the language refuses and an over-wide `No` would
    /// silence a real call: a `const` class reference stays `Unknown` (a converting constructor may build a temporary),
    /// a class-to-class pointer stays `Unknown` (a derived pointer converts), and `void*` stays `Unknown`.
    #[test]
    fn a_pointer_does_not_bind_to_a_non_const_reference_or_to_another_pointers_class() {
        let string_pointer = parse_type_spelling("const char*");
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("std::ostream&")),
                Known::No
            ),
            "a pointer cannot bind to a non-const reference"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("const std::ostream&")),
                Known::Unknown(_)
            ),
            "a const reference may bind to a temporary a constructor builds"
        );
        // **A `Named` pointee is a class *or a typedef this layer has not substituted*, and the two are
        // indistinguishable here.** `FILE` is an opaque struct's typedef and `value_type` is `char`; one is a
        // refusal and the other is the same type as `char*`. Answering `No` for both is what reported every
        // `std::from_chars(text.data(), …)` on a `std::string_view` as an error, so the algebra says `Unknown` and
        // leaves the class question to the layer that can ask the index — see `sema::convert`.
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("FILE*")),
                Known::Unknown(_)
            ),
            "a pointer to a named type is not this relation's answer"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("int*")),
                Known::No
            ),
            "two different builtin pointees do not convert"
        );
        assert!(
            matches!(
                parse_type_spelling("char*").convertible_to(&parse_type_spelling("const char*")),
                Known::Yes(())
            ),
            "adding a qualification is a conversion"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("char*")),
                Known::No
            ),
            "dropping one is not"
        );
        assert!(
            matches!(
                parse_type_spelling("Foo*").convertible_to(&parse_type_spelling("Widget*")),
                Known::Unknown(_)
            ),
            "two class pointers are a hierarchy question"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("void*")),
                Known::No
            ),
            "`const char*` into a `void*` drops the `const`, which is not a conversion in either language"
        );
        assert!(
            matches!(
                parse_type_spelling("char*").convertible_to(&parse_type_spelling("void*")),
                Known::Yes(())
            ),
            "an object pointer converts to `void*`: that is what `memcpy` and `qsort` are written with"
        );
        assert!(
            matches!(
                string_pointer.convertible_to(&parse_type_spelling("const void*")),
                Known::Yes(())
            ),
            "…and so does a pointer to const data, into a pointer to const void"
        );
    }

    /// **A pointer to a const builtin converts to a pointee written `char const`** — the MSVC spelling the CRT
    /// headers use (`char const* _Str`) against a project's `const char *` (`lstrlib.c`'s `strfrmt`).
    ///
    /// Reported from a real project: seven `param-type-check` findings in Lua 5.5.0 (`strcmp`, `strspn`, `strlen`)
    /// and one `assign-type-check` (`const char *sep = luaL_optlstring(...)`), every one of them a pair a compiler
    /// accepts. The declaration reader and `parse_type_spelling` must agree about where the `const` is.
    #[test]
    fn a_pointer_to_const_converts_to_a_char_const_pointer() {
        let source = "static const char *getformat(const char *strfrmt) { return strfrmt; }";
        let from = type_of(source, "strfrmt");
        let to = parse_type_spelling("char const*");
        assert_eq!(
            from, to,
            "`const char*` and `char const*` are one type: {from:?} vs {to:?}"
        );
        assert!(
            matches!(from.convertible_to(&to), Known::Yes(())),
            "and it converts to itself: {from:?} -> {to:?}"
        );
    }

    /// **A constrained non-type parameter is a constraint fact, and `auto` is still its type.**
    ///
    /// `template <std::integral auto N>` writes the concept as a `NamedType` in front of the `auto` placeholder. The
    /// sequence lowers to `Primary(Auto)` — the parameter's own type, which this reader must not replace with the
    /// concept — while [`constrained_by`] reads the name in front of the placeholder. `C<T> auto M` is the same
    /// path with the concept's type argument, and it too stays a type.
    #[test]
    fn a_constrained_non_type_parameter_records_its_concept_and_keeps_auto() {
        use cpp_parser::{CppAstNode, CppDeclSpecifierSeq, CppTemplateParamList};

        let tree = CppParser::parse(
            "template <std::integral auto N> void f();\n\
             template <C<T> auto M> void g();\n\
             template <int K> void h();\n",
            ParserConfig::default(),
        );
        assert_eq!(tree.get_errors(), [], "the fixture must parse cleanly");
        let parameters: Vec<CppTemplateParam> = tree
            .get_red_root()
            .descendants()
            .filter_map(CppTemplateParam::cast)
            .collect();
        assert_eq!(parameters.len(), 3);

        let specifiers = |at: usize| {
            let specifiers = parameters[at]
                .get_decl_specifiers()
                .expect("a template parameter writes specifiers");
            assert!(CppDeclSpecifierSeq::can_cast(
                specifiers.syntax().kind().into()
            ));
            specifiers
        };

        // **The constraint is the node in front of the placeholder**, and the parameter's type is still `auto`.
        let integral = specifiers(0);
        assert_eq!(
            read_specifiers(integral.syntax()),
            ComputedType::Primary(PrimaryType::Auto),
            "`std::integral auto N` has the type `auto`"
        );
        let (fact, display) =
            constrained_by(&parameters[0]).expect("`std::integral` is a constraint fact");
        assert_eq!(fact.concept, "integral");
        assert!(fact.arguments.is_empty());
        assert_eq!(display, "std::integral");

        // **`C<T> auto M` uses the same path**, and the concept's argument is the type `T`.
        let constrained = specifiers(1);
        assert_eq!(
            read_specifiers(constrained.syntax()),
            ComputedType::Primary(PrimaryType::Auto),
            "`C<T> auto M` has the type `auto`"
        );
        let (fact, display) = constrained_by(&parameters[1]).expect("`C<T>` is a constraint fact");
        assert_eq!(fact.concept, "C");
        assert_eq!(
            fact.arguments.as_ref(),
            [ConstraintArgument::Type(ComputedType::Named(SmolStr::new(
                "T"
            )))],
            "the concept's argument is a type"
        );
        assert_eq!(display, "C<T>");

        // **An ordinary non-type parameter is unconstrained**: no placeholder, so no constraint to read.
        assert!(
            constrained_by(&parameters[2]).is_none(),
            "`int K` writes no concept"
        );

        // **The template-parameter model carries the same answer** — this is the value the declaration builder
        // stores, so the fact is reachable from both the tree and the summary.
        let list = tree
            .get_red_root()
            .descendants()
            .find(|node| CppTemplateParamList::can_cast(node.kind().into()))
            .expect("the first template head");
        let read = template_parameters_with_defaults(&list);
        assert_eq!(read[0].name, "N");
        assert_eq!(
            read[0].constraint, "std::integral",
            "the display half is the concept, not `std::integral auto`"
        );
        assert_eq!(
            read[0]
                .constraint_fact
                .as_ref()
                .map(|fact| fact.concept.as_str()),
            Some("integral"),
            "and the structured half names the concept"
        );
    }
}

#[cfg(test)]
mod deducing_specifiers {
    //! **A specifier that deduces the type declares no written type** — `auto`, `decltype(…)`, and the `typeof`
    //! family (`typeof`, `typeof_unqual`, `__typeof__`, `__typeof`, `__auto_type`).
    //!
    //! Measured on libuv 1.53.1's Windows build (`docs/c-support.md` §7): GCC's `atomic_exchange_explicit` expands a
    //! declaration of the shape
    //!
    //! ```c
    //! __typeof__ ((void)0, *__atomic_exchange_ptr) __atomic_exchange_val = (VAL);
    //! ```
    //!
    //! and the reader below spelled that type `void` — the `BuiltinType` inside the `typeof`'s own argument won the
    //! walk — so `assign-type-check` reported the initialisation as a conversion "from `int` to `void`" on a name the
    //! reader never wrote. The regression these tests pin is the **type**, which is the layer that was wrong.

    use super::*;
    use cpp_parser::{CppDeclSpecifierSeq, CppParser, ParserConfig};

    /// The type the first declaration in `source` spells, as the fact would record it.
    fn read(source: &str) -> String {
        let tree = CppParser::parse(source, ParserConfig::default());
        let root = tree.get_red_root();
        let specifiers = root
            .descendants()
            .find_map(CppDeclSpecifierSeq::cast)
            .unwrap_or_else(|| panic!("{source} writes a specifier sequence"));
        read_specifiers(specifiers.syntax()).to_string()
    }

    #[test]
    fn a_deducing_specifier_spells_no_type() {
        for source in [
            "decltype(x) y = 1;",
            "__typeof__ ((void)0, *p) v = 1;",
            "__typeof__(p) v = 1;",
            "__typeof v = 1;",
            "typeof(p) v = 1;",
            "typeof_unqual(p) v = 1;",
        ] {
            assert_eq!(
                read(source),
                "",
                "{source} declares a deduced type, so there is no written type to record"
            );
        }
    }

    /// And `auto` keeps the spelling that says "deduce me" — the rest of the layer reads that answer.
    #[test]
    fn auto_keeps_its_spelling() {
        assert_eq!(read("auto x = 1;"), "auto");
        assert_eq!(read("const auto& r = x;"), "const auto");
    }

    #[test]
    fn a_written_type_is_still_read() {
        assert_eq!(read("int x = 1;"), "int");
        assert_eq!(
            read("struct point p = {0};"),
            "struct point",
            "C's tag is part of the type, not a spelling to be stripped"
        );
        assert_eq!(read("unsigned long n = 0;"), "unsigned long");
    }
}

/// **The words a calling convention is written with.** The compiler's own headers put one on the declaration's line,
/// so it arrives *inside* the return or the parameter spelling: `void JNICALL sqlite3_x(…)`, `int WINAPI f(…)`.
///
/// A project's macro may expand to any of them, and a macro header that is absent leaves the word itself here — which
/// is the measured case: sqlite's `ext/jni/src/c/sqlite3-jni.c` includes `jni.h`, the header is not installed, and
/// every `return;` in a `void JNICALL` function was a finding about a type nothing writes.
const CALLING_CONVENTIONS: &[&str] = &[
    "JNICALL",
    "JNIEXPORT",
    "WINAPI",
    "APIENTRY",
    "CALLBACK",
    "PASCAL",
    "STDMETHODCALLTYPE",
    "STDMETHODVCALLTYPE",
    "__stdcall",
    "__cdecl",
    "__fastcall",
    "__thiscall",
    "__vectorcall",
    "__pascal",
    "__clrcall",
];

/// **The spelling without the calling-convention words**, when it had one — `None` otherwise.
fn without_a_calling_convention(written: &str) -> Option<String> {
    let words: Vec<&str> = written.split_whitespace().collect();
    if words.len() < 2 || !words.iter().any(|word| CALLING_CONVENTIONS.contains(word)) {
        return None;
    }
    let kept: Vec<&str> = words
        .into_iter()
        .filter(|word| !CALLING_CONVENTIONS.contains(word))
        .collect();
    (!kept.is_empty()).then(|| kept.join(" "))
}

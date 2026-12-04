//! **The bits a declaration is written with** — [`DeclModifiers`], recorded when the summary is built.
//!
//! Every assertion here used to be a text search at a check site (`written.contains("override")`), which is why the
//! answers moved to the fact: `override` and `final` are contextual identifiers, `[[maybe_unused]]` is an attribute,
//! and `virtual`/`constexpr` are keywords in the specifier sequence. One read at index time, one bit per question.

use cpp_code_analysis::DeclFact;
use cpp_code_analysis::DeclKind;
use cpp_code_analysis::{
    CompilerConfig, DeclModifiers, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};

/// The summary's facts, for a fixture in one memory file.
fn facts_of(source: &str) -> Vec<DeclFact> {
    let path = std::path::Path::new("/p/a.cpp");
    let files = MemoryFiles::new().with_file("/p/a.cpp", source);
    let providers = SessionFiles::new(OpenDocuments::new(), files);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files([path.to_path_buf()]);
    session.want_cooked_reading(path);
    session.index_everything();
    session
        .parsed_summary(path)
        .expect("a summary")
        .declarations
}

/// The modifiers of the fact whose name and scope are given.
fn modifiers_of(source: &str, name: &str, scope: Option<&str>) -> DeclModifiers {
    facts_of(source)
        .into_iter()
        .find(|fact| fact.name == name && fact.scope.as_deref() == scope)
        .unwrap_or_else(|| panic!("`{name}` must be a fact in {scope:?}"))
        .modifiers
}

#[test]
fn the_virt_specifiers_are_bits() {
    let source = "\
struct Base { virtual void f(); };
struct Derived : Base {
    void f() override;
    void g() final;
};
";
    assert!(
        modifiers_of(source, "Base", None).is_empty(),
        "a class declares neither `override` nor `final`"
    );
    assert!(
        modifiers_of(source, "f", Some("Base")).contains(DeclModifiers::VIRTUAL),
        "`virtual` is a specifier of the base's member"
    );
    assert!(
        modifiers_of(source, "f", Some("Derived")).contains(DeclModifiers::OVERRIDE),
        "`override` is a contextual identifier after the parameter list"
    );
    assert!(
        modifiers_of(source, "g", Some("Derived")).contains(DeclModifiers::FINAL),
        "`final` is the other one"
    );
}

#[test]
fn the_specifier_keywords_are_bits() {
    let source = "\
consteval int immediate() { return 1; }
constexpr int constant() { return 2; }
constinit int at_start = 3;
static void once() {}
inline void often() {}
";
    assert!(modifiers_of(source, "immediate", None).contains(DeclModifiers::CONSTEVAL));
    assert!(modifiers_of(source, "constant", None).contains(DeclModifiers::CONSTEXPR));
    assert!(modifiers_of(source, "at_start", None).contains(DeclModifiers::CONSTINIT));
    assert!(modifiers_of(source, "once", None).contains(DeclModifiers::STATIC));
    assert!(modifiers_of(source, "often", None).contains(DeclModifiers::INLINE));
}

/// **A variadic parameter list is a fact bit, not a modifier.**
///
/// The token walk that fills [`DeclModifiers`] once treated the list's `...` as a written modifier. It is not one:
/// `...` is a token of the **parameter list**, and a list may be variadic with no parameter at all (`void f(...)`),
/// which is why the answer is [`DeclFact::variadic_parameters`] — read from the declaration's `CppParamList` — and
/// the retired modifier bit is not set. See `sema::declarations::a_variadic_list_is_a_bit_on_the_fact` for the four
/// shapes and `index::params` for why a pack is a parameter's flag instead.
#[test]
fn a_variadic_list_is_a_fact_bit() {
    let source = "\
void log(const char* format, ...);
void fixed(int value);
";
    let facts = facts_of(source);
    let log = facts
        .iter()
        .find(|fact| fact.name == "log")
        .expect("the function");
    assert!(
        log.variadic_parameters,
        "the declaration's list writes `...`"
    );
    let fixed = facts
        .iter()
        .find(|fact| fact.name == "fixed")
        .expect("the other function");
    assert!(!fixed.variadic_parameters, "and an ordinary list does not");
}

/// **`= delete` is a modifier of the declaration, and it is written after the declarator.**
///
/// The init-declarator that holds the declarator is where `= delete` lives — a scan of the specifiers and the declarator
/// alone never saw it, and a candidate that cannot be called then took part in the ranking as an equal: measured on
/// libstdc++'s `make_unique`, whose `= delete`d overload tied with the real one, so `auto unique =
/// std::make_unique<Resource>(1);` was ambiguous and had no type.
#[test]
fn a_deleted_declaration_is_marked() {
    let source = "\
void keeps(int);
void dropped(int) = delete;
struct Built { Built() = default; };
";
    assert!(
        modifiers_of(source, "dropped", None).contains(DeclModifiers::DELETED),
        "the init-declarator's `= delete` is part of the declaration"
    );
    assert!(
        !modifiers_of(source, "keeps", None).contains(DeclModifiers::DELETED),
        "and a declaration without one is not marked"
    );
    assert!(
        modifiers_of(source, "Built", Some("Built")).contains(DeclModifiers::DEFAULTED),
        "`= default` is the other half, and a constructor's name is its class's"
    );
}

#[test]
fn an_attribute_is_found_before_the_declaration() {
    let source = "\
void f() {
    [[maybe_unused]] int local = 3;
    int plain = 4;
}
";
    assert!(
        modifiers_of(source, "local", None).contains(DeclModifiers::MAYBE_UNUSED),
        "`[[maybe_unused]]` is a sibling of the declaration and is found by its prefix"
    );
    assert!(
        !modifiers_of(source, "plain", None).contains(DeclModifiers::MAYBE_UNUSED),
        "a previous declaration's attribute does not excuse the next one"
    );
}

/// **A member's modifiers are the member's, not its class's.**
///
/// `class Derived final : public Base` writes `final` once, in the class's specifier sequence. The shape table holds
/// that declaration as **two** shapes beginning at the same offset (the `Declaration` and the `ClassDef` its
/// `DeclSpecifierSeq` contains), and a member — a constructor, whose own specifier sequence is empty — begins later in
/// the same path. Taking the last *present* specifier sequence therefore answered the **class's** for every member, and
/// `final-misplaced` reported the class through its own constructor: *"`Derived` says `final` but no base of `Derived`
/// declares it — `final` may only be applied to a virtual function"*, on a legal `final` class.
///
/// The rule the two measurements settle: a shape that begins *after* the one that gave the specifiers is a different
/// declaration, and has none of its own.
#[test]
fn a_members_specifiers_are_its_own_not_its_class_s() {
    let source = "\
struct Base {
    virtual void run();
};

class Derived final : public Base {
public:
    Derived();
    ~Derived() override;
    void other() const;
};
";
    let facts = facts_of(source);
    let class = facts
        .iter()
        .find(|fact| fact.name == "Derived" && fact.kind == DeclKind::Type)
        .expect("the class is a fact");
    assert!(
        class.modifiers.contains(DeclModifiers::FINAL),
        "the class says `final` and keeps it"
    );

    for constructor in facts
        .iter()
        .filter(|fact| fact.name == "Derived" && fact.kind == DeclKind::Function)
    {
        assert!(
            !constructor.modifiers.contains(DeclModifiers::FINAL),
            "a constructor has no specifier sequence of its own: {:?}",
            constructor.modifiers
        );
    }

    let destructor = facts
        .iter()
        .find(|fact| fact.name == "~Derived")
        .expect("the destructor is a fact");
    assert!(
        destructor.modifiers.contains(DeclModifiers::OVERRIDE),
        "the destructor writes `override`, which is its own"
    );
    assert!(
        !destructor.modifiers.contains(DeclModifiers::FINAL),
        "and not the class's `final`"
    );

    let member = facts
        .iter()
        .find(|fact| fact.name == "other")
        .expect("the member is a fact");
    assert!(
        member.modifiers.contains(DeclModifiers::CONST),
        "a member's own `const` is still read: {:?}",
        member.modifiers
    );
}

/// **A conditional branch's `static` is not the definition's.** `main.c` writes:
///
/// ```c
/// #ifdef MAKE_LIB
/// int nvim_main(int argc, char **argv);
/// int nvim_main(int argc, char **argv)
/// #else
/// int main(int argc, char **argv)
/// #endif
/// { … }
/// ```
///
/// The two branches merge into one declaration, and the `#else` side was read as an old-style parameter list. Walking
/// it for modifiers found a `static` inside the body and recorded `nvim_main` as `static int nvim_main`.
#[test]
fn a_conditional_branches_static_is_not_the_definitions() {
    let source = "\
#ifdef MAKE_LIB
int nvim_main(int argc, char **argv);
int nvim_main(int argc, char **argv)
#else
int main(int argc, char **argv)
#endif
{
    static int local = 0;
    return local;
}
";
    assert!(
        !modifiers_of(source, "nvim_main", None).contains(DeclModifiers::STATIC),
        "the source writes `int nvim_main`, not `static int nvim_main`"
    );
}

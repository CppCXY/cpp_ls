//! **The card a reported hover needed** — a member of a class-template instantiation.

use cpp_ls::handlers;
use std::path::PathBuf;

use cpp_code_analysis::file::coordinates::{FileOffset, ReadingOffset};
use cpp_code_analysis::{DiskFiles, OpenDocuments, Session, SessionFiles, WatchFilter};

/// `Pair<int, int>{1, 2}.sum()` answered "`int` has no member `sum`".
///
/// Two defects met here, and both are fixed: the initialisation's type was the whole spelling as a *name*
/// (`Named { name: "Pair<int, int>" }`, no arguments) rather than the instantiation, so no substitution reached `sum`'s
/// written `T`; and the card read the object's type at its **last byte**, which for a braced initialisation is inside the
/// list — `int`, the first element's type.
///
/// The analysis-layer half is pinned by `cpp_code_analysis`'s
/// `a_braced_initialisation_of_a_class_template_keeps_its_arguments`; this is the card.
#[test]
fn a_member_of_a_class_template_instantiation_is_named() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-template");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "template <typename T, typename U = int>\n\
                  struct Pair {\n\
                      T first;\n\
                      U second;\n\
                      T sum() const { return first + second; }\n\
                  };\n\
                  void f() {\n\
                      int a = Pair<int, int>{1, 2}.sum();\n\
                  }\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at =
        source.find("Pair<int, int>{1, 2}.sum").expect("the use") + "Pair<int, int>{1, 2}.".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a member has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        !text.contains("has no member"),
        "the member is resolved through the instantiation: {text}"
    );
    assert!(text.contains("sum"), "the card names the member: {text}");

    let _ = std::fs::remove_dir_all(&root);
}

/// **A member's card speaks in the instance's terms** — `Box<int>::query` returns `std::optional<int>`.
///
/// Reported with a screenshot: hovering `box.query(1)` on a `Box<int>` printed `std::optional<V> query(int key)` — the
/// class's own spelling. The member list the card was built from had already substituted the arguments
/// (`members_of("Box<int>")` answers `returns: Some("std::optional<int>")`, measured); what lost them was the card's
/// own re-ask of the index, whose condition was `nothing to render || no annotation` — and every ordinary declaration
/// has no annotation, so the substituted fact was replaced by the index's unsubstituted copy.
#[test]
fn a_member_of_an_instance_answers_in_the_instance_terms() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-instance");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "template <class V>\n\
                  struct Box {\n\
                      std::optional<V> query(int key);\n\
                  };\n\
                  struct C {\n\
                      Box<int> box;\n\
                      void f() {\n\
                          auto x = box.query(1);\n\
                      }\n\
                  };\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("box.query").expect("the use") + "box.".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a member has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        text.contains("std::optional<int>"),
        "the arguments are substituted into the member's return type: {text}"
    );
    assert!(
        !text.contains("std::optional<V>"),
        "and the class's own parameter is not what the reader sees: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// `cfoo.call(...)` on a `const Foo` showed the **non-const** `call`, and `Bar`'s `requires`-clause never appeared.
///
/// **A `const` object's card is the overload it can call; a mutable one's lists both.**
///
/// A class may declare a name twice and tell the two apart by `const` (and by a trailing `requires`). This test used to
/// assert that the card **always** listed both declarations with the sentence "a `const` object can only call the
/// `const` one" — the reader had to apply the rule themselves. The card now applies it: [`Session::the_object_is_const`]
/// reads the object's own specifier sequence, so `cfoo.call(…)` shows only `void call(Fn&& fn) const`, and a mutable
/// `foo.call(…)` still shows both, because there both are callable.
#[test]
fn a_member_declared_twice_shows_both_declarations_and_their_clauses() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-qualifiers");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "struct Foo {\n\
                  template <typename Fn> void call(Fn &&fn) {}\n\
                  template <typename Fn> void call(Fn &&fn) const {}\n\
                  };\n\
                  struct Bar {\n\
                  template <typename Fn> void call(Fn &&fn) requires requires { fn(*this); } {}\n\
                  template <typename Fn> void call(Fn &&fn) const requires requires { fn(*this); } {}\n\
                  };\n\
                  void f() {\n\
                  const Foo cfoo;\n\
                  cfoo.call([](auto &&x) {});\n\
                  const Bar cbar;\n\
                  cbar.call([](auto &&x) {});\n\
                  Foo foo;\n\
                  foo.call([](auto &&x) {});\n\
                  }\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();
    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");

    // **The *last* occurrence**, because `foo.call` is a substring of `cfoo.call` — the first match was the const
    // object's use, and the mutable one's card was never asked for (measured: the assertion below failed with the
    // const object's card).
    let card_at = |needle: &str| -> String {
        let line = source.rfind(needle).expect("the use");
        let at = line + needle.find("call").expect("the member name");
        let hover =
            handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
                .expect("a member has a card");
        match hover.contents {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => format!("{other:?}"),
        }
    };

    // **A `const` object may only call the `const` overload**, so that one is the card — and the other is not listed.
    for (needle, the_one, the_other) in [
        (
            "cfoo.call",
            "void call(Fn&& fn) const",
            "void call(Fn&& fn)\n",
        ),
        (
            "cbar.call",
            "const requires requires",
            "void call(Fn&& fn) requires requires",
        ),
    ] {
        let text = card_at(needle);
        assert!(text.contains(the_one), "the card names {the_one:?}: {text}");
        assert!(
            !text.contains(the_other),
            "and not the overload a `const` object cannot call ({the_other:?}): {text}"
        );
    }

    // **A mutable object can call either**, so nothing decides between them and both are shown with the rule.
    let text = card_at("foo.call");
    assert!(
        text.contains("void call(Fn&& fn)\n") && text.contains("void call(Fn&& fn) const"),
        "both declarations are listed for a mutable object: {text}"
    );
    assert!(
        text.contains("`const` object can only call"),
        "and the card says which one a `const` object would mean: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A local whose type is deduced shows the type it was deduced to** — reported with a screenshot: hovering
/// `auto &syntaxTree = opSyntaxTree.value();` showed "`syntaxTree` — a variable, declared in a function body" and
/// **no type at all**, while the inlay hint drawn beside the same name said `LuaSyntaxTree&`.
///
/// The fact records what the file *wrote* (`auto&`), which is the spelling a lookup wants and no answer at all to
/// "what is this". The engine has the answer — `type_at`, the same question the inlay asks — and the card now shows it.
#[test]
fn a_deduced_local_shows_its_type() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-deduced");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "struct LuaSyntaxTree {\n\
                      bool HasError() const { return false; }\n\
                  };\n\
                  struct Holder {\n\
                      LuaSyntaxTree& value();\n\
                  };\n\
                  void f() {\n\
                      Holder op;\n\
                      auto &tree = op.value();\n\
                      bool bad = tree.HasError();\n\
                  }\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("tree.HasError").expect("the use");
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a local has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        text.contains("LuaSyntaxTree&"),
        "the card shows the deduced type: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A smart pointer's arrow reaches its pointee's member in the card too** — "shared_ptr 没有 -> 补全和 hover 识别".
///
/// Same rule as the completion (`element_type` is the pointer protocol; libstdc++ keeps `operator->` two bases down, in
/// `__shared_ptr_access`), asked through the card: before the fix this said "`std::shared_ptr<State>` has no member
/// `called`". The base here is declared and nothing more, which is the state the real project was in.
#[test]
fn a_member_through_a_smart_pointers_arrow_is_named() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-arrow");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "namespace std {\n\
                      template <typename T, int Lp>\n\
                      class __shared_ptr;\n\
                      template <typename T>\n\
                      class shared_ptr : public __shared_ptr<T, 2> {\n\
                      public:\n\
                          using element_type = T;\n\
                          shared_ptr() = default;\n\
                      };\n\
                  }\n\
                  struct State {\n\
                      bool called;\n\
                  };\n\
                  std::shared_ptr<State> state_;\n\
                  void f() {\n\
                      state_->called = true;\n\
                  }\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("called = true").expect("the member");
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a member has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        !text.contains("has no member"),
        "the member is reached through the handle: {text}"
    );
    assert!(
        text.contains("State") && text.contains("called"),
        "the card says the member belongs to the pointee: {text}"
    );
    assert!(text.contains("called"), "the card names the member: {text}");

    let _ = std::fs::remove_dir_all(&root);
}

/// **A local variable is never answered by a same-named declaration from the index.**
///
/// Reported from `EmmyLuaCodeStyle`: hovering the variable in
/// `auto result = std::make_shared<lsp::DocumentFormattingResult>();` showed
/// `` `codecvt_base::result` — a type of type `int`, in `codecvt_base`, declared in `xlocale:581:11` `` — a real
/// `using result = int;` from the standard library — and hovering the variable `object` in `LSP.cpp:12` showed a
/// static member function `object`.
///
/// The cause was in the **card**, not in the lookup: `declaration_markdown` re-asks the index for a declaration whose
/// fact has no type, no return type and no parameter list — which is every fact built from a **binding** — and a
/// local's `qualified_name()` is its bare spelling, because a function body contributes no scope segment. So the bare
/// name found another entity entirely. `definitions`, `definition` and `type_at` had the local right all along.
/// See `docs/worklog.md`.
#[test]
fn a_local_is_not_answered_by_a_same_named_declaration_from_the_index() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-local");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let header = root.join("standard.h");
    std::fs::write(
        &header,
        "namespace std {\nstruct codecvt_base {\n    using result = int;\n};\n}\n",
    )
    .expect("the header writes");
    let file = root.join("a.cpp");
    let source = "#include \"standard.h\"\nvoid f() {\n    auto result = 1;\n}\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone(), header.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("result").expect("the local") + 1;
    let reading = view
        .reading_offset_of(FileOffset::new(at))
        .expect("the local is in the rendering");
    let text = handlers::hover::hover_text(&session, &view, reading, FileOffset::new(at))
        .expect("the local has a card");

    assert!(
        !text.contains("codecvt_base"),
        "the card is about the local, not about the standard library's `result`: {text}"
    );
    assert!(
        text.contains("a variable"),
        "and it says what the local is: {text}"
    );
    assert!(text.contains("int"), "and what it deduced to: {text}");

    let _ = std::fs::remove_dir_all(&root);
}

/// **A documentation link's target has a card** — Rust's ``[`Widget::grow`]``, hovered.
///
/// The link is read from the file's own text (a comment is trivia, so the rendering has none of it) and the target
/// is resolved with the same query a jump uses, so the card and the jump cannot disagree.
#[test]
fn a_documentation_links_target_has_a_card() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-doc-link");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "\
struct Widget {
    /// See [`Widget::grow`] for the rule.
    void grow(int by);
};
";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("See [`").expect("the fixture") + "See [`Widget::".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a link has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        text.contains("void grow(int by)"),
        "the card is the declaration the link names: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A lambda has no writable type, so the card shows its signature instead of printing the body.**
///
/// Reported with a screenshot of `auto show_division = [](double a, double b) { … };`: the card read "a variable of
/// type `auto`" with the closure explained as unnameable, while the syntax already holds the capture list, parameter
/// list and return. The body is still never printed; the signature is what a caller needs.
#[test]
fn a_lambda_initializer_is_shown_by_signature_rather_than_printed() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-lambda");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "void f() {\n\
                      auto show_division = [](double a, double b) {\n\
                          int lambda_body_marker = 1;\n\
                          (void)lambda_body_marker;\n\
                      };\n\
                      show_division(10.0, 4.0);\n\
                  }\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("show_division =").expect("the declaration") + "show_divisi".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("the declaration has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        text.contains("[](double a, double b)"),
        "the card carries the lambda's parameter list: {text}"
    );
    assert!(
        text.contains("a lambda"),
        "the variable is described as the callable it is: {text}"
    );
    assert!(
        !text.contains("of type `auto`"),
        "the unnameable closure type is not left as the answer: {text}"
    );
    assert!(
        !text.contains("lambda_body_marker"),
        "the body is not the answer: {text}"
    );
    assert!(
        !text.contains("the type of `[]"),
        "and it is not printed as a type spelling: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A generic lambda and an immediately-invoked lambda get real signatures too.** A variable template whose
/// initializer is a generic lambda is shown with its template head and parameter list, and the variable holding the
/// call's result is typed from the lambda's body rather than left as `auto`.
#[test]
fn a_generic_and_an_immediately_invoked_lambda_are_typed() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-lambda-generic");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "template <typename T>\n\
                  constexpr auto twice = [](T value) { return value + value; };\n\
                  void f() {\n\
                      auto immediately_invoked = [](int value) { return value + 1; }(41);\n\
                      auto use = twice<int>(2);\n\
                  }\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let card_at = |needle: &str| {
        let at = source.find(needle).expect("the fixture names it") + 1;
        let hover =
            handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
                .expect("the declaration has a card");
        match hover.contents {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => format!("{other:?}"),
        }
    };

    let generic = card_at("twice =");
    assert!(
        generic.contains("template <typename T>") && generic.contains("[](T value)"),
        "the generic lambda keeps its template head and parameter list: {generic}"
    );
    let immediately = card_at("immediately_invoked =");
    assert!(
        immediately.contains("int immediately_invoked") && !immediately.contains("of type `auto`"),
        "the call's result is deduced from the lambda body: {immediately}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **An alias's construction is hovered as the class it names, wherever the alias was declared.**
///
/// Reported with a screenshot on `test_cpp`'s `templates.cpp`: `ContainerOf<std::vector, int>{}.size()` answered "The
/// type of `ContainerOf<std::vector, int>{}` is not known here, so `size` cannot be resolved", while the identical
/// alias at file scope answered the member. The alias there is inside `namespace { … }` and the use is outside it —
/// see `cpp_code_analysis`'s `a_construction_of_an_alias_in_an_anonymous_namespace_is_a_class` for the analysis half.
/// This is the card: a member of the class the alias names, not a sentence about an unknown type.
#[test]
fn a_construction_of_an_alias_in_a_namespace_names_the_member() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-alias-namespace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "template <typename First, typename Second>\n\
                  struct Duo {\n\
                  \x20   void put(First first, Second second) { (void)first; (void)second; }\n\
                  };\n\
                  \n\
                  namespace {\n\
                  template <template <typename, typename> class Container, typename T>\n\
                  using MadeInside = Container<T, T>;\n\
                  }  // namespace\n\
                  \n\
                  void use() {\n\
                  \x20   MadeInside<Duo, int>{}.put(1, 2);\n\
                  }\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("MadeInside<Duo, int>{}.put").expect("the use")
        + "MadeInside<Duo, int>{}.".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a member has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        !text.contains("is not known here"),
        "the construction's type is the class the alias names: {text}"
    );
    assert!(
        text.contains("put"),
        "and the card names the member that was hovered: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A card is the declaration, not the documentation above it.**
///
/// `nlohmann/json.hpp` writes a `/*! … */` block over every member, and `is_string` — `constexpr bool is_string()
/// const noexcept` — is preceded by one whose last line is `@since version 1.0.0`. The card's *"the type the macros
/// leave"* correction reads the lines above the name when the return type's last word is a macro defined anywhere in
/// the project (it exists for `WINBASEAPI WINBOOL WINAPI f()`), and `bool` is a macro in that project — so the walk
/// crossed the comment and answered the comment's line as the return type:
///
/// ```text
/// constexpr @since version 1.0.0 is_string() const
/// ```
///
/// Measured on `EmmyLuaCodeStyle`'s `LSP/LSP.cpp:72` once `json["data"].is_string()` began to answer at all; the same
/// declaration hovered **inside** `json.hpp` was correct, which is what showed the fault to be the card's own reading.
#[test]
fn a_card_is_the_declaration_and_not_the_documentation_above_it() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-doc-comment");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    // **A macro named `bool` somewhere in the project**, which is what arms the correction. It is in a header the
    // fixture does not include, so the declaration the card reads is untouched by it — exactly the project-wide name
    // the correction asks about.
    std::fs::write(root.join("not_included.h"), "#define bool synthetic_bool\n")
        .expect("the fixture writes");
    let file = root.join("a.cpp");
    let source = "\
struct Thing {
    /*!
    @brief is the value a string

    @since version 1.0.0
    */
    constexpr bool is_text() const noexcept { return true; }
};

int f() {
    Thing thing{};
    return thing.is_text();
}
";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone(), root.join("not_included.h")]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("thing.is_text()").expect("the use") + "thing.".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a member has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        !text.contains("constexpr @since"),
        "the documentation is not part of the *declaration* — the card renders the doc block below it, and that is \
         where `@since` belongs: {text}"
    );
    assert!(
        text.contains("constexpr bool is_text() const"),
        "the card is the declaration as written: {text}"
    );
    assert!(
        text.contains("returning `bool`"),
        "and its return type is the one the declaration wrote: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A member card speaks in the instance's letters, including through an arrow.**
///
/// `CodeFormatCore/src/Config/LuaStyle.cpp:20` is
///
/// ```cpp
/// auto it = configMap.find(key);
/// …
/// return it->second;
/// ```
///
/// and the card said `` `std::pair::second` — a variable of type `_Ty2` ``: the letter MSVC's `pair` declares it
/// with. `members_of("std::pair<const std::string, std::string>")` answers `std::string` (measured), so the card was
/// asking about the **class template** rather than the instantiation — `the_class_after_the_operator` answers a bare
/// class name for an arrow, and it was asked first. The object's own type is asked first now, and the arrow's class
/// is the fallback for a member the handle does not have.
#[test]
fn a_member_card_through_an_arrow_keeps_the_instances_arguments() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-arrow-arguments");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "\
template <class A, class B>
struct Duo {
    A first;
    B second;
};

template <class Traits>
struct Cursor {
    using value_type = typename Traits::value_type;

    const value_type *operator->() const;
};

template <class A, class B>
struct Map {
    Cursor<Duo<A, B>> find(int key) const;
};

struct User {
    Map<int, double> numbers;

    double read() {
        auto it = numbers.find(1);
        return it->second;
    }
};
";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("it->second").expect("the use") + "it->".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a member has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        !text.contains("`B`"),
        "the card is about the instantiation, not the class template's letter: {text}"
    );
    assert!(
        text.contains("`double`"),
        "`Duo<int, double>::second` is a `double`: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A parameter's card is the parameter's, not its function's.** Reported from an editor on Lua 5.5.0's `ldebug.c`:
/// the parameter `level` of `LUA_API int lua_getstack (lua_State *L, int level, lua_Debug *ar)` was drawn
/// `extern int level` — `LUA_API` is `#define LUA_API extern`, and it belongs to the function.
///
/// The attributes walk starts at the *declaration* the fact's offset is in, which for a parameter is the function, so
/// the macro before the function became the parameter's annotation. The sentence beside it was right all along ("a
/// variable of type `int`, declared in a function body"), which is what makes the block the thing to assert on.
#[test]
fn a_parameters_card_is_not_its_functions_annotation() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-parameter-annotations");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.c");
    let source = "\
#define LUA_API extern

LUA_API int lua_getstack (void *L, int level, void *ar) {
    return level;
}
";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("int level").expect("the parameter") + "int ".len();
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a parameter has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        text.contains("int level"),
        "the card draws the parameter: {text}"
    );
    assert!(
        !text.contains("extern"),
        "and not the annotation of the function it belongs to: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A C enumerator's card says which enum and which number** — and reads the number in the header that declares it,
/// not at the same offset in the file the cursor is in. `EVENT_BUFADD` is `auto_event`'s first member (`= 0`); the
/// card used to print `= 3` because it walked the *caller's* tree at the header's offset.
#[test]
fn a_c_enumerator_card_has_its_own_enums_value() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-c-enumerator");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let header = root.join("events.h");
    let file = root.join("use.c");
    let header_text =
        "typedef enum auto_event { EVENT_BUFADD = 0, EVENT_BUFCREATE = 1 } event_T;\n";
    let source = "#include \"events.h\"\nint f(void) { return EVENT_BUFADD; }\n";
    std::fs::write(&header, header_text).expect("the header writes");
    std::fs::write(&file, source).expect("the source writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([header.clone(), file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("EVENT_BUFADD").expect("the use");
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("an enumerator has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        text.contains("EVENT_BUFADD = 0"),
        "the value is the header's, not the caller's: {text}"
    );
    assert!(
        text.contains("an enumerator of `auto_event`"),
        "the card says what the name is: {text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **The specifiers a card draws come from the translation unit's macros, not from the header's own text.**
///
/// MSVC's `<variant>` writes `_EXPORT_STD template <class _Ty, class... _Types>` / `_NODISCARD constexpr bool
/// holds_alternative(…)`, where `_EXPORT_STD` is defined in `<yvals_core.h>`. Hovered from a file that includes it,
/// the card read `_EXPORT_STD constexpr _Ty, _Types> holds_alternative(…)` — a macro made to look like part of the
/// type. The expansion is computable: the **translation unit** that includes the header has those definitions in its
/// environment, and that environment is what the card must ask.
///
/// Two halves, because they fail differently: a macro that expands to **nothing** must vanish (the name is not a
/// fact), and one that expands to an **attribute** must be drawn as the attribute — that is the evidence the
/// expansion, and not merely a dropped name, is what reached the card.
#[test]
fn the_specifiers_of_a_card_are_expanded_in_the_unit_that_includes_the_header() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-unit-macros");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let macros = root.join("macros.h");
    let header = root.join("b.h");
    let source = root.join("a.cpp");
    let macros_text = "#define _EXPORT_STD\n#define ATTR [[nodiscard]]\n";
    let header_text = "#include \"macros.h\"\n\
                       _EXPORT_STD template <class _Ty, class... _Types>\n\
                       constexpr bool holds_alternative(int _Var) noexcept { return _Var != 0; }\n\
                       ATTR template <class _Ty>\n\
                       constexpr bool attributed(int _Var) noexcept { return _Var != 0; }\n";
    let source_text = "#include \"b.h\"\n\
                       int probe(int v) { return holds_alternative<int>(v) + attributed<int>(v); }\n";
    std::fs::write(&macros, macros_text).expect("the macro header writes");
    std::fs::write(&header, header_text).expect("the header writes");
    std::fs::write(&source, source_text).expect("the source writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([source.clone(), header.clone(), macros.clone()]);
    session.did_open(&source, source_text);
    session.catch_up(&source);
    let _ = session.cook(&source);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&source)
        .expect("the written text");
    let card_at = |needle: &str| {
        let at = source_text.find(needle).expect("the use");
        let reading = view
            .reading_offset_of(FileOffset::new(at))
            .expect("the function is in the rendering");
        let hover = handlers::hover::hover(&session, &view, reading, FileOffset::new(at))
            .expect("the function has a card");
        match hover.contents {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => format!("{other:?}"),
        }
    };

    let empty = card_at("holds_alternative<int>");
    assert!(
        !empty.contains("_EXPORT_STD"),
        "a macro name is not drawn in front of the type: {empty}"
    );
    assert!(
        empty.contains("returning `bool`"),
        "the synthesized sentence says what the facts hold: {empty}"
    );

    let attribute = card_at("attributed<int>");
    assert!(
        !attribute.contains("ATTR"),
        "the macro's name is not drawn: {attribute}"
    );
    assert!(
        attribute.contains("[[nodiscard]]"),
        "its expansion, as the unit sees it, is: {attribute}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A pack argument in a base clause is a name, and a template parameter has a card.** The tree writes
/// `impl<0, Elements...>` with `TemplateType > Token(Identifier)` and no `NameExpr`, so the name reader answered
/// `UnparsableName`; and even once it reads the spelling, the summary files no fact for a template parameter, so the
/// project query answers nothing. The card comes from the binding the file's own scopes hold.
#[test]
fn a_base_clauses_pack_argument_has_a_hover() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-base-pack");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "template <typename... Elements>\n\
                  struct tuple : impl<0, Elements...> {\n\
                      int own;\n\
                  };\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.rfind("Elements").expect("the base argument");
    let hover =
        handlers::hover::hover(&session, &view, ReadingOffset::new(at), FileOffset::new(at))
            .expect("a template parameter has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(text.contains("template parameter"), "{text}");
    assert!(text.contains("Declared in"), "{text}");

    let _ = std::fs::remove_dir_all(&root);
}

/// **A `-D` macro has a card.** `FEATURE_ENABLED` is written by the build, not by a `#define`; the hover says where
/// it came from instead of answering nothing.
#[test]
fn a_command_line_macro_has_a_card() {
    use cpp_code_analysis::CommandLineMacro;
    use cpp_code_analysis::CompilerConfig;

    let root: PathBuf = std::env::temp_dir().join("cppls-hover-command-macro");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "#ifdef FEATURE_ENABLED\nint known;\n#endif\n";
    std::fs::write(&file, source).expect("the fixture writes");

    let config = CompilerConfig {
        root: Some(root.clone()),
        defines: vec![CommandLineMacro::defined("FEATURE_ENABLED")],
        ..CompilerConfig::default()
    };
    let mut session = Session::with_config(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
        config,
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.load(&file);
    session.index_everything();

    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let at = source.find("FEATURE_ENABLED").expect("the macro");
    let reading = view
        .reading_offset_of(FileOffset::new(at))
        .expect("the macro is in the rendering");
    let hover = handlers::hover::hover(&session, &view, reading, FileOffset::new(at))
        .expect("the macro has a card");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => format!("{other:?}"),
    };
    assert!(
        text.contains("compilation command") && text.contains("FEATURE_ENABLED"),
        "{text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **Macro uses still show their expansion**, an unnamed-namespace type is hoverable where it is used, and a large
/// undecided overload set is shortened to its first signature plus the remaining count.
#[test]
fn a_macro_expansion_an_unnamed_namespace_and_a_large_overload_set_have_cards() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-macro-namespace-overloads");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let header = root.join("overloads.h");
    std::fs::write(
        &header,
        "int f(int);\nint f(long);\nint f(double);\nint f(const char*);\n",
    )
    .expect("the header writes");
    let source = "\
#define TWICE(x) ((x) + (x))
#include \"overloads.h\"
namespace {
struct Value { int data; };
}
int apply() {
    auto v = Value{1};
    return f(unknown_name) + TWICE(v.data) + v.data;
}
";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone(), header]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();
    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");
    let card_at = |needle: &str| {
        let at = source.find(needle).expect("the fixture names it");
        let reading = view
            .reading_offset_of(FileOffset::new(at))
            .expect("the fixture is in the rendering");
        let hover = handlers::hover::hover(&session, &view, reading, FileOffset::new(at))
            .expect("the name has a card");
        match hover.contents {
            lsp_types::HoverContents::Markup(markup) => markup.value,
            other => format!("{other:?}"),
        }
    };

    let macro_card = card_at("TWICE(v.data)");
    assert!(
        macro_card.contains("**Expands to**"),
        "a macro invocation still carries its expansion: {macro_card}"
    );
    let type_card = card_at("Value{1}");
    assert!(
        type_card.contains("struct Value"),
        "a type from the unnamed namespace is the declaration: {type_card}"
    );
    let overload_card = card_at("f(unknown_name)");
    assert!(
        overload_card.contains("int f(int)") && overload_card.contains("// +3 overloads"),
        "an undecided overload set prints the first signature and a count: {overload_card}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A function-like macro is not replaced without its `(`.** `Channel::read` names the enumerator; the local
/// `#define read(...)` is not an invocation, and the compiler sees the enum. The definition on its own directive
/// line still gets its card.
#[test]
fn a_function_like_macro_that_is_not_invoked_does_not_hide_the_enumerator() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-macro-not-invoked");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "\
#define read(...) (read(__VA_ARGS__))
enum class Channel { read, write };
int main() {
    return static_cast<int>(Channel::read);
}
";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();
    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");

    let use_at = source.find("Channel::read").expect("the enum use") + "Channel::".len();
    let reading = view
        .reading_offset_of(FileOffset::new(use_at))
        .expect("the use is in the rendering");
    let card = handlers::hover::hover_text(&session, &view, reading, FileOffset::new(use_at))
        .expect("the enumerator has a card");
    assert!(
        card.contains("`Channel::read`")
            && card.contains("an enumerator")
            && card.contains("Value **0**"),
        "the enum member is the answer, not the macro: {card}"
    );
    assert!(
        !card.contains("#define") && !card.contains("macro"),
        "the uninvoked function-like macro stays out of the code use: {card}"
    );

    let definition_at = source.find("read").expect("the #define name");
    let reading = view
        .reading_offset_of(FileOffset::new(definition_at))
        .expect("the directive is in the rendering");
    let macro_card =
        handlers::hover::hover_text(&session, &view, reading, FileOffset::new(definition_at))
            .expect("the macro definition has a card");
    assert!(
        macro_card.contains("#define read"),
        "the directive itself still shows its definition: {macro_card}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// **A type-splice declaration is a variable in the program.** `typename[:schema:] stats{};` used to read `stats` as
/// part of the type and declare nothing, so hover and completion at its use had no declaration to find. The splice's
/// reflection value is still not evaluated: the card names the variable and does not invent `schema` as its type.
#[test]
fn a_type_splice_variable_is_hovered_and_completed() {
    let root: PathBuf = std::env::temp_dir().join("cppls-hover-splice-variable");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("a project directory");
    let file = root.join("a.cpp");
    let source = "\
struct EventCounters {};
constexpr auto schema = ^^EventCounters;
consteval { }
int main() {
    typename[:schema:] stats{};
    stats.Login;
    st
}
";
    std::fs::write(&file, source).expect("the fixture writes");

    let mut session = Session::open(
        &root,
        SessionFiles::new(OpenDocuments::new(), DiskFiles),
        WatchFilter::new(&root),
    );
    session.add_project_files([file.clone()]);
    session.did_open(&file, source);
    session.catch_up(&file);
    let _ = session.cook(&file);
    let _ = session.index_everything();
    let view = session
        .view_of_the_rendering_now(&file)
        .expect("the written text");

    let hover_at = source.find("stats{}").expect("the spliced variable's name");
    let reading = view
        .reading_offset_of(FileOffset::new(hover_at))
        .expect("the name is in the rendering");
    let card = handlers::hover::hover_text(&session, &view, reading, FileOffset::new(hover_at))
        .expect("the variable has a card");
    assert!(
        card.contains("`stats`") && card.contains("variable"),
        "the declaration is the answer: {card}"
    );
    assert!(
        !card.contains("of type `schema`"),
        "the reflection variable is not the spliced type: {card}"
    );

    // **The type splice is still not evaluated**, so a member the reflection would generate cannot be resolved.
    // The card says the object's type is unknown rather than printing two empty backticks around ``.
    let member_at = source.find("Login").expect("the generated field's name") + 1;
    let reading = view
        .reading_offset_of(FileOffset::new(member_at))
        .expect("the member is in the rendering");
    let member_card =
        handlers::hover::hover_text(&session, &view, reading, FileOffset::new(member_at))
            .expect("the member has an answer");
    assert!(
        member_card.contains("the type of `stats` is not known here"),
        "an unevaluated type splice has no member list: {member_card}"
    );

    let completion_at = source.find("    st\n").expect("the partial name") + "    st".len();
    let labels: Vec<String> = session
        .completions(&view, FileOffset::new(completion_at))
        .items
        .into_iter()
        .map(|item| item.label)
        .collect();
    assert!(
        labels.iter().any(|label| label == "stats"),
        "the spliced variable is offered in its function scope: {labels:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

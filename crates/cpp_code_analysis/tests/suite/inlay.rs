//! Parameter names at the call sites — the inlay hint an editor draws inside the code.
//!
//! The hints are placed **by position**: the first argument gets the first parameter's name, and so on. That is
//! what most of these tests are about, because the interesting cases are the ones where the positions do *not*
//! line up — an unnamed parameter, a variadic tail, a call of a class rather than of a function, a callee nothing
//! can resolve. Each of those has to produce no hint rather than a plausible-looking wrong one: a hint is printed
//! in the middle of the user's code, where nothing tells them it was a guess.

use cpp_code_analysis::Known;
use cpp_code_analysis::ParameterStyle;
use cpp_code_analysis::ProjectLanguage;
use cpp_code_analysis::TypeHintKind;
use cpp_code_analysis::file;
use cpp_code_analysis::{
    CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};
use cpp_parser::SourceRange;

/// A session over the given files, with all of them indexed so that a callee in another file resolves.
fn session_with(files: &[(&str, &str)]) -> Session<MemoryFiles> {
    let mut memory = MemoryFiles::new();
    for (path, source) in files {
        memory = memory.with_file(*path, *source);
    }

    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files(
        files
            .iter()
            .map(|(path, _)| std::path::PathBuf::from(*path)),
    );

    // **The ask, and then the pump** - see `tests/completion.rs`'s `cooked_view`. A view is of the file's *cooked
    // reading*, and a rendering is built because something asked for it.
    for (path, _) in files {
        session.want_cooked_reading(std::path::Path::new(path));
    }
    session.index_everything();

    session
}

/// Every hint in one file, as `(offset, name)` pairs in the order they were produced.
fn hints_in(files: &[(&str, &str)], path: &str) -> Vec<(usize, String)> {
    let session = session_with(files);
    let view = session.view(path).expect("the file is held");
    let whole_file = SourceRange::new(0, view.source.len());

    session
        .inlay_hints(&view, whole_file)
        .into_iter()
        .map(|hint| (hint.offset, hint.name))
        .collect()
}

/// The hints for the calls in a single file, with the named parameter each offset lands on.
fn hints_of(source: &str) -> Vec<(usize, String)> {
    hints_in(&[("/p/a.cpp", source)], "/p/a.cpp")
}

/// `scale(count: 3, factor: 0.5)` — the case the feature exists for.
#[test]
fn a_call_reports_the_parameters_of_its_callee() {
    let source = "\
double scale(int count, double factor);
double f() { return scale(3, 0.5); }
";
    let call = source.find("scale(3").expect("the fixture") + "scale(".len();

    assert_eq!(
        hints_of(source),
        vec![
            (call, "count".to_string()),
            (call + "3, ".len(), "factor".to_string()),
        ]
    );
}

/// **A call a macro body writes is not a call the reader wrote.** Its argument's reported position is the macro
/// invocation, so a parameter hint would be painted in front of the invocation (or on the wrong token) rather than
/// at an argument. This holds even when the macro is defined in the same file — the origin, not just whether a token
/// has a range in this file, is what separates a written call from an expansion.
#[test]
fn a_call_a_macro_body_writes_is_not_hinted() {
    let source = "\
#define REPORT_ONE() report(1)
void report(int count);
void use() { REPORT_ONE(); report(2); }
";
    let call = source.find("report(2)").expect("the fixture") + "report(".len();

    assert_eq!(
        hints_of(source),
        vec![(call, "count".to_string())],
        "only the call written directly in the source gets the parameter hint"
    );
}

/// The common layout is a macro in a header: its body's call reports at the `#include` user's invocation too, and
/// its callee was written in another file altogether.
#[test]
fn a_call_a_header_macro_body_writes_is_not_hinted() {
    let source = "#include \"macros.h\"\nvoid report(int count);\nvoid use() { REPORT_ONE(); }\n";
    let header = "#define REPORT_ONE() report(1)\n";

    assert!(
        hints_in(&[("/p/macros.h", header), ("/p/a.cpp", source)], "/p/a.cpp").is_empty(),
        "no parameter hint is drawn for a call inside a header macro's expansion"
    );
}

/// **A function in an unnamed namespace is a callee like any other.** Its scope is a child of the file scope, not
/// an ancestor of the call, so the lookup has to follow C++'s implicit using-directive for unnamed namespaces.
#[test]
fn a_call_of_a_function_in_an_unnamed_namespace_reports_its_parameters() {
    let source = "\
namespace {
template <typename T>
void call_if_addable(T left, T right) {}
}
void f() {
    call_if_addable(1, 2);
}
";
    let call = source.find("call_if_addable(1").expect("the call") + "call_if_addable(".len();

    assert_eq!(
        hints_of(source),
        vec![
            (call, "left".to_string()),
            (call + "1, ".len(), "right".to_string()),
        ]
    );
}

/// **A call into a header nobody has cooked still gets its hints.**
///
/// The names used to come only from the declaring file's **rendering**, and a query does not build one — so a
/// system header nobody had opened answered nothing, and the hint was silently absent. Measured on a real file:
/// `anotherVec.push_back(_Val: …)` was hinted (a member's names come from `members_of`'s facts) while
/// `printf(…)` on the next line was not, because a free function's names came from `parameter_list_of` and that
/// needs a tree.
///
/// The fixture is the same shape: only the caller is cooked, and the assertion says so, or the test could pass
/// through the tree path and prove nothing.
#[test]
fn a_call_into_an_uncooked_header_is_still_hinted() {
    let declaration = "/p/stdio.h";
    let source = "int printf(const char* __format, ...);\n";
    let caller = "#include \"stdio.h\"\nint main() { printf(\"x = %d\\n\", 123); }\n";

    let mut memory = MemoryFiles::new();
    memory = memory.with_file(declaration, source);
    memory = memory.with_file("/p/a.cpp", caller);
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files([
        std::path::PathBuf::from(declaration),
        std::path::PathBuf::from("/p/a.cpp"),
    ]);
    session.want_cooked_reading(std::path::Path::new("/p/a.cpp"));
    session.index_everything();

    let view = session.view("/p/a.cpp").expect("the caller is held");
    assert!(
        session.view(declaration).is_none(),
        "the fixture is only meaningful while the declaration's file has no rendering"
    );

    // **The argument's offset in the *file***, which is what `inlay_hints` answers in: the handler places the hint
    // in the buffer the client is showing, so the query maps back across the seam.
    let argument = caller
        .find("\"x = %d")
        .expect("the argument is in the file");
    let whole_file = SourceRange::new(0, view.source.len());
    let hints: Vec<(usize, String)> = session
        .inlay_hints(&view, whole_file)
        .into_iter()
        .map(|hint| (hint.offset, hint.name))
        .collect();

    assert_eq!(
        hints,
        vec![(argument, "__format".to_string())],
        "one hint, for the named parameter; `...` has no name to show.\n\
         rendering: {:?}",
        view.source
    );
}

/// A parameter list is not a call, and a hint goes at the **argument**: the declaration above writes
/// `int value`, and the one hint is the one at `other`, named after the parameter it lands in.
#[test]
fn only_the_arguments_of_a_call_are_hinted() {
    let source = "\
int twice(int value);
int f(int other) { return twice(other); }
";
    let argument = source.find("twice(other").expect("the fixture") + "twice(".len();

    assert_eq!(hints_of(source), vec![(argument, "value".to_string())]);
}

/// An argument that already spells the parameter needs no hint in front of it: the line says `count, factor`, and
/// `count: count, factor: factor` is the editor repeating the code back at the reader.
#[test]
fn an_argument_that_already_spells_the_parameter_is_not_hinted() {
    let source = "\
double scale(int count, double factor);
double f(int count, double factor) { return scale(count, factor); }
";
    assert!(hints_of(source).is_empty());
}

/// **A parameter with no name does not shift the ones after it.**
///
/// `void log(int, const char* message);` declares a second parameter named `message`, and the second *argument* is
/// where it belongs. A reading that dropped the unnamed parameter would put `message` against the first argument —
/// a wrong answer printed into the code, which is why the reading keeps the gap.
#[test]
fn an_unnamed_parameter_does_not_shift_the_others() {
    let source = "\
void log(int, const char* message);
void f() { log(1, \"hi\"); }
";
    let second = source.find("1, ").expect("the fixture") + "1, ".len();

    assert_eq!(
        hints_of(source),
        vec![(second, "message".to_string())],
        "the first parameter has no name, so only the second argument is hinted"
    );
}

/// A variadic tail is not a parameter, so the arguments past the named ones get nothing.
#[test]
fn a_variadic_tail_is_not_hinted() {
    let source = "\
void log(const char* format, ...);
void f() { log(\"%d %d\", 1, 2); }
";
    let format = source.find("\"%d %d\"").expect("the fixture");

    assert_eq!(
        hints_of(source),
        vec![(format, "format".to_string())],
        "the two integers have no parameter to be named after"
    );
}

/// A call through a member is the same question about the member's declaration.
#[test]
fn a_member_call_reports_the_members_parameters() {
    let source = "\
struct Widget {
    int size_of(int scale) const;
};
int f(Widget& w) { return w.size_of(3); }
";
    let argument = source.find("size_of(3").expect("the fixture") + "size_of(".len();

    assert_eq!(hints_of(source), vec![(argument, "scale".to_string())]);
}

/// **A call of a class is not a call of a function.**
///
/// `Widget(1, 2)` names a type, and a type's scope holds its *fields*, not the constructor's parameters — so a
/// hint here would label the arguments with whatever names the class happens to declare. The refusal is the scope
/// kind's: only a function scope has parameters.
/// **A call of a class is a constructor call, and its arguments are the constructor's parameters.**
///
/// `Widget(1, 2)` names a type, and this used to refuse: "a type's scope holds its *fields*, not the constructor's
/// parameters — so a hint here would label the arguments with whatever names the class happens to declare". That is
/// right about the *scope* and wrong about the call: the class declares constructors, and a constructor declares
/// parameters. Reported from `EmmyLuaCodeStyle`: `LuaParser(file, std::move(luaLexer.GetTokens()))` showed no hints,
/// on the ordinary line of C++ that constructs an object.
///
/// The constructor is chosen by the argument count — the parameters of the declaration that can take this many
/// arguments — and a class with **no** constructor written must stay silent rather than borrow a field's name.
#[test]
fn a_call_of_a_class_is_hinted_with_its_constructors_parameters() {
    let source = "\
struct Widget {
    int width;
    int height;
    Widget(int w, int h);
};
Widget make() { return Widget(3, 4); }
";
    let call = source.find("Widget(3").expect("the fixture") + "Widget(".len();
    assert_eq!(
        hints_of(source),
        vec![
            (call, "w".to_string()),
            (call + "3, ".len(), "h".to_string())
        ],
        "the constructor's own parameter names"
    );
}

/// **A call through an object is the parameter list of its `operator()`** — `views::filter(r, pred)`.
///
/// Reported from an editor: `std::views::filter(numbers, pred)` showed no hints at all. `filter` is a *variable* of
/// `std::ranges::views::_Filter`, so the callee names no function and the parameters were never asked for — the call
/// went down the "no declaration" path and stayed silent. The class declares `operator()`, and its parameters are
/// the answer.
///
/// The arity has to match exactly: `_Filter` declares `operator()(_Range&&, _Pred&&)` and the *one*-argument closure
/// form `views::filter(pred)` goes through the adaptor-closure base's pack, so hinting that call with `__r` would
/// print a name for an argument it is not.
#[test]
fn a_call_through_an_object_reports_the_operators_parameters() {
    let source = "\
struct Adder {
    int operator()(int left, int right) const;
};
int f() {
    Adder add;
    return add(1, 2);
}
";
    let call = source.find("add(1").expect("the fixture") + "add(".len();
    assert_eq!(
        hints_of(source),
        vec![
            (call, "left".to_string()),
            (call + "1, ".len(), "right".to_string())
        ],
        "the operator's own parameter names"
    );
}

/// **The closure form stays silent.** One argument, and the only `operator()` written takes two.
#[test]
fn a_call_through_an_object_with_the_wrong_arity_is_not_hinted() {
    let source = "\
struct Adder {
    int operator()(int left, int right) const;
};
int f() {
    Adder add;
    return add(1);
}
";
    assert!(
        hints_of(source).is_empty(),
        "nothing declares a one-argument call of this object"
    );
}

/// **A member call on a `std::` class is answered like any other member call.** The old code refused every member call
/// whose object's class started with `std::`, to avoid the substituted member-list walk that made
/// `std::vector<int>::insert` expensive — but a hint needs the declaration's parameter *names*, which do not change
/// with the class's template arguments. The declaration's fact answers by qualified name, and no walk is made.
#[test]
fn a_standard_library_member_call_reports_its_declarations_parameters() {
    let source = "\
namespace std {
template <class T>
struct vector {
    void insert(int position, T value);
};
}
void f() {
    std::vector<int> numbers;
    numbers.insert(0, 1);
}
";
    let call = source.find("insert(0").expect("the fixture") + "insert(".len();
    assert_eq!(
        hints_of(source),
        vec![
            (call, "position".to_string()),
            (call + "0, ".len(), "value".to_string()),
        ]
    );
}

/// **A class with no constructor is an aggregate: its braced elements name its fields, in declaration order.**
///
/// `Widget{3, 4}` is `{width, height}`, and the caller draws it as `.width = 3` — the analysis says which field each
/// element is, and the LSP layer decides the designated-initializer punctuation. The old answer was silence, because
/// a field's name is not a parameter's; it still is not, which is why the style is a separate fact from the name.
#[test]
fn an_aggregate_names_its_fields_in_declaration_order() {
    let source = "\
struct Widget {
    int width;
    int height;
};
Widget make() { return Widget{3, 4}; }
";
    let open = source.find("Widget{3, 4}").expect("the fixture") + "Widget{".len();
    assert_eq!(
        hints_of(source),
        vec![
            (open, "width".to_string()),
            (open + "3, ".len(), "height".to_string()),
        ]
    );
}

/// **A typedef of a class with a constructor is not an aggregate either.** `std::string_view` is an alias of
/// `basic_string_view`, whose constructor is named after the underlying class; a check that only compared the
/// spelling (`string_view`) treated the storage fields as designated initializers and printed `._M_len =`.
#[test]
fn a_typedef_of_a_class_with_a_constructor_does_not_name_storage_fields() {
    let source = "\
struct View {
    View(const char* text);
    int _M_len;
    const char* _M_str;
};
using Text = View;
void f() { Text text{\"6789\"}; }
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.inlay_hints(&view, SourceRange::new(0, view.source.len()));
    assert!(
        hints
            .iter()
            .all(|hint| hint.name != "_M_len" && hint.name != "_M_str"),
        "a constructor is not a field list: {hints:?}"
    );
    assert!(
        hints.iter().all(|hint| hint.style != ParameterStyle::Field),
        "no aggregate field style for a class with a constructor: {hints:?}"
    );
}

/// **Brace elision is not positional.** `Outer{1, 2, 3}` fills `inner.a`, `inner.b`, `tail`; labelling `1` with
/// `.inner` would be a designated initializer the language does not accept for an `int`. A nested aggregate field
/// suppresses field hints for the whole list rather than guessing a mapping.
#[test]
fn brace_elision_into_a_nested_aggregate_draws_no_field_hints() {
    let source = "\
struct Inner { int a; int b; };
struct Outer { Inner inner; int tail; };
Outer make() { return Outer{1, 2, 3}; }
";
    assert!(
        hints_of(source).is_empty(),
        "the elements do not map one-to-one to Outer's fields"
    );
}

/// **The two styles are told apart**: a call's argument is `Named`, an aggregate's element is `Field`.
#[test]
fn an_aggregate_element_is_a_field_style_hint() {
    let source = "\
struct Widget { int width; int height; };
void f() {
    Widget w{3, 4};
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.inlay_hints(&view, SourceRange::new(0, view.source.len()));

    assert_eq!(hints.len(), 2, "{hints:?}");
    assert_eq!(hints[0].name, "width");
    assert_eq!(hints[1].name, "height");
    assert!(
        hints.iter().all(|hint| hint.style == ParameterStyle::Field),
        "an aggregate's element is a field, not a call argument: {hints:?}"
    );
}

/// **An array's outer braces are not a struct's field list.** `Field xs[] = {{}}` has an array initializer whose
/// element is an empty `Field`; the element's own braces hold no values, so there is nothing to name. The old
/// reader took the declaration's `Field` as the type of the *outer* list and drew `.aaa =` on the inner `{`.
#[test]
fn an_arrays_braces_are_not_annotated_as_the_declared_structs_fields() {
    let source = "\
struct Field { int aaa; int bbb; };
void test(void) { Field xs[] = {{}}; }
";
    assert!(
        hints_in(&[("/p/a.c", source)], "/p/a.c").is_empty(),
        "the array's element is empty, so there is no field to hint"
    );
}

/// **The inner braces of an array element are a `Field`** — `Field xs[] = {{1, 2}}` names `aaa` and `bbb`
/// *inside* the element's braces, not `aaa` on the brace itself.
#[test]
fn an_array_element_hints_its_fields_inside_its_own_braces() {
    let source = "\
struct Field { int aaa; int bbb; };
void test(void) { Field xs[] = {{1, 2}}; }
";
    let first = source.find("{{1").expect("the fixture") + "{{".len();
    assert_eq!(
        hints_in(&[("/p/a.c", source)], "/p/a.c"),
        vec![
            (first, "aaa".to_string()),
            (first + "1, ".len(), "bbb".to_string()),
        ]
    );
}

/// **A designated aggregate field's nested braces are that field's type.** `.inner = {1, 2}` names `Inner`'s
/// fields inside the inner braces; the outer list's names are already written.
#[test]
fn a_designated_aggregate_fields_nested_braces_hint_that_fields_members() {
    let source = "\
struct Inner { int x; int y; };
struct Outer { Inner inner; int z; };
void test(void) { Outer o = { .inner = {1, 2} }; }
";
    let first = source.find("{1, 2}").expect("the fixture") + 1;
    assert_eq!(
        hints_in(&[("/p/a.c", source)], "/p/a.c"),
        vec![
            (first, "x".to_string()),
            (first + "1, ".len(), "y".to_string()),
        ]
    );
}

/// **A nested aggregate's explicit braces are positionally its field's braces.** `Outer o = {{1, 2}, 3}` has an
/// inner aggregate for the first field; its values get `x`/`y` inside, while no `.inner =` is guessed at the
/// outer list because brace elision would make that positional mapping a claim.
#[test]
fn a_positional_nested_aggregates_braces_hint_the_inner_fields() {
    let source = "\
struct Inner { int x; int y; };
struct Outer { Inner inner; int z; };
void test(void) { Outer o = {{1, 2}, 3}; }
";
    let first = source.find("{{1").expect("the fixture") + "{{".len();
    assert_eq!(
        hints_in(&[("/p/a.c", source)], "/p/a.c"),
        vec![
            (first, "x".to_string()),
            (first + "1, ".len(), "y".to_string()),
        ]
    );
}

/// **An enumerator that writes its value gets no hint** — the value is on the line already, and the hint is for the
/// one the language supplies.
#[test]
fn an_enumerator_that_writes_its_value_is_not_hinted() {
    let source = "enum Color { Red, Green = 5, Blue };\n";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.type_hints(&view, SourceRange::new(0, view.source.len()));

    let labels: Vec<&str> = hints.iter().map(|hint| hint.label.as_str()).collect();
    assert_eq!(labels, vec!["= 0", "= 6"], "{hints:?}");
}

/// **A structured binding of a project aggregate** — the fields in declaration order, the way the standard decomposes
/// one. The pair-like branch above it only knows `first`/`second`, which a project struct does not have to write.
#[test]
fn a_structured_binding_of_an_aggregate_names_each_fields_type() {
    let source = "\
struct Sample {
    int number;
    double weight;
};
void f() {
    Sample sample{3, 1.5};
    auto [a, b] = sample;
    (void)a;
    (void)b;
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.type_hints(&view, SourceRange::new(0, view.source.len()));

    let labels: Vec<&str> = hints
        .iter()
        .filter(|hint| hint.kind == TypeHintKind::StructuredBinding)
        .map(|hint| hint.label.as_str())
        .collect();
    assert_eq!(labels, vec!["int", "double"], "{hints:?}");
}

/// A callee this analysis cannot place is not guessed at: a function pointer's parameters are its type's, and this
/// layer does not read types that way.
#[test]
fn an_unresolvable_callee_is_not_hinted() {
    let source = "\
double f() { return unknown(1, 2); }
";
    assert!(hints_of(source).is_empty());
}

/// **A callee in another file.** The parameters are read from the header's own scope, which means the header is
/// parsed for the answer — and the index is what says the header declares the function at all.
#[test]
fn a_callee_in_another_file_reports_its_parameters() {
    let header = "double scale(int count, double factor);\n";
    let source = "#include \"b.h\"\ndouble f() { return scale(3, 0.5); }\n";
    let call = source.find("scale(3").expect("the fixture") + "scale(".len();

    assert_eq!(
        hints_in(&[("/p/a.cpp", source), ("/p/b.h", header)], "/p/a.cpp"),
        vec![
            (call, "count".to_string()),
            (call + "3, ".len(), "factor".to_string()),
        ]
    );
}

/// Two calls into the same header are one parse of the header and two sets of hints — a hint is about the call,
/// not about the declaration.
#[test]
fn every_call_is_hinted_separately() {
    let header = "double scale(int count, double factor);\n";
    let source = "\
#include \"b.h\"
double f() { return scale(3, 0.5); }
double g() { return scale(4, 1.5); }
";
    let hints = hints_in(&[("/p/a.cpp", source), ("/p/b.h", header)], "/p/a.cpp");

    assert_eq!(hints.len(), 4, "{hints:?}");
    assert_eq!(hints[0].1, "count");
    assert_eq!(hints[1].1, "factor");
    assert_eq!(hints[2].1, "count");
    assert_eq!(hints[3].1, "factor");
}

/// The range is the client's visible area: a hint outside it is work the client throws away, so an argument below
/// the range is not hinted even though its call starts inside it.
#[test]
fn only_arguments_inside_the_range_are_hinted() {
    let source = "\
double scale(int count, double factor);
double f() { return scale(3, 0.5); }
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let first = source.find("scale(3").expect("the fixture") + "scale(".len();

    // A range that ends inside the first argument.
    let partial = SourceRange::new(0, first + 1);
    let hints = session.inlay_hints(&view, partial);

    assert_eq!(hints.len(), 1, "{hints:?}");
    assert_eq!(hints[0].name, "count");
}

/// **A call of a variable is not a call of a function**, even inside a function whose own parameters are right
/// there in the file. `x(1)` where `x` is an `int` is nonsense C++, and it is the shape that matters: the
/// enclosing function's parameter list is the nearest one up the tree, and reading *that* would label the
/// argument `y` — a name from a different declaration, printed into the code.
#[test]
fn a_call_of_a_variable_is_not_hinted() {
    let source = "\
int f(int y) {
    int x = 0;
    return x(1);
}
";
    assert!(hints_of(source).is_empty(), "{:?}", hints_of(source));
}

/// **A lambda held in a variable has parameters, and they are read** — `auto g = [](int a) { … }; g(1);` names `a`.
///
/// This expectation used to say the opposite ("the list belongs to the lambda *expression*, which is a different
/// construct — so there is nothing a hint could be named after"). That was a limit of this reader, not a rule of the
/// language, and it left every call through a lambda unhinted: reported from an editor on a file of lambdas where
/// `template_lambda(4)`, `stored(5)`, `apply_to(5, [](int value) { … })` and the rest showed nothing at all. The list
/// is in the declaration's own initialiser, and it is the one place the names are written.
#[test]
fn a_call_of_a_lambda_variable_is_hinted() {
    let source = "\
int f() {
    auto g = [](int a) { return a; };
    return g(1);
}
";
    let argument = source.find("g(1)").expect("the fixture") + "g(".len();
    assert_eq!(hints_of(source), vec![(argument, "a".to_string())]);
}

/// **A member declared in a class and called through `this`.** The declaration is in the class body, the call is
/// in a member function, and the parameter names come from the declaration's own declarator — which is also the
/// path a header's member is reached by.
#[test]
fn a_member_called_through_this_is_hinted() {
    let source = "\
struct S {
    int other(int c) const;
    int go() { return this->other(2); }
};
";
    let argument = source.find("other(2").expect("the fixture") + "other(".len();

    assert_eq!(hints_of(source), vec![(argument, "c".to_string())]);
}

/// **A boundary this feature inherits.** `void (*f(int a))(int b);` declares a function, and the scope model does
/// not bind `f`: the declarator is parenthesized, and `declared_name` walks the declarator-to-name path, which
/// this shape leaves. So the call is unresolved, and an unresolved call gets no hint rather than a guess.
///
/// Pinned as a claim about the **resolution** rather than as "no hint", because which layer refuses is the
/// interesting part: the day the binding exists, the reading already takes the declarator the name is a name of —
/// the one whose list says `a`, not the list of the function it returns.
/// **A function that returns a pointer to a function is bound, and its own parameters are the ones read.**
///
/// `void (*f(int a))(int b);` declares `f` — a function of `a` returning a pointer to a function of `b` — and the walk that
/// finds a name used to stop at the parenthesised declarator, so `f` was not bound at all and `f(1)` resolved to nothing. That
/// boundary is gone: the declarator walk continues past a nested declarator that names nothing (measured tree:
/// `InitDeclarator "(*f(int a))(int b)" > Declarator "(*f(int a))" > Declarator "*f(int a)" > …`), and the **name's own**
/// parameter list is the one the hint reads — `a`, not the `b` of the function it returns.
#[test]
fn a_function_returning_a_function_pointer_is_bound() {
    let source = "void (*f(int a))(int b);\nvoid g() { f(1); }\n";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");

    assert!(
        matches!(
            session.definition(
                &view,
                file::coordinates::ReadingOffset::new(source.rfind("f(1)").expect("the call"))
            ),
            Known::Yes(_)
        ),
        "the declaration is bound, so the call resolves"
    );
    let argument = source.rfind("f(1)").expect("the call") + "f(".len();
    assert_eq!(
        hints_of(source),
        vec![(argument, "a".to_string())],
        "the name's own parameter, not the returned function's"
    );
}

/// **A call through a function pointer is not hinted, and the parameters of its type are not read.**
///
/// `cb` is a parameter whose *type* is a function with a parameter `a`, and `cb(1)` passes `1` to that `a`. The
/// reading refuses anyway, deliberately: the parameter list belongs to the declarator the *name* is a name of, and
/// `cb`'s own declarator has none — the list is one level out, in the type. That is the boundary
/// `type_of_a_call` already has ("a call of a function pointer, of a lambda, of a template parameter" stays
/// `Unknown`), and reading through it here would make this feature the one place that trusts a type's shape.
///
/// It is also the case that tells this reading apart from "the nearest parameter list up the tree", which would
/// find `a` and hint it.
#[test]
fn a_call_through_a_function_pointer_is_not_hinted() {
    let source = "\
void h(int (*cb)(int a)) {
    cb(1);
}
";
    assert!(hints_of(source).is_empty(), "{:?}", hints_of(source));
}

/// A call whose argument list is empty has nothing to place a name at, which is not an error and not a hint.
#[test]
fn a_call_with_no_arguments_has_no_hints() {
    assert!(hints_of("int f();\nint g() { return f(); }\n").is_empty());
}

/// **The types the file does not write** — `auto`, a range-for's element, and a deduced return.
///
/// The module used to refuse these: "the analysis has no type system — nothing deduces `auto`". That stopped being true
/// when `type_at` learned to deduce from the initializer, which is why the hints are asked of the same reader the hover
/// asks. A hint that was *wrong* would be printed into the user's code, so the test asserts both what is hinted and that
/// the unanswerable shapes stay silent.
#[test]
fn the_types_the_file_does_not_write() {
    let source = "\
struct Widget { int size; };
void f() {
    auto n = 1;
    auto& r = n;
    const auto c = 2.5;
    int v[3] = {1, 2, 3};
    for (auto item : v) { }
    auto untyped = Widget{};
}
auto one() { return 1; }
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole_file = SourceRange::new(0, view.source.len());
    let hints = session.type_hints(&view, whole_file);
    let said: Vec<(String, TypeHintKind)> = hints
        .iter()
        .map(|hint| (hint.label.clone(), hint.kind))
        .collect();

    // **The whole list, in the order the walk finds the declarations.** A hint printed into the user's code is either
    // right or a lie, so the expected answer is exact rather than "contains".
    assert_eq!(
        said,
        vec![
            ("int".to_string(), TypeHintKind::Auto),
            ("int&".to_string(), TypeHintKind::Auto),
            ("const double".to_string(), TypeHintKind::Auto),
            ("int".to_string(), TypeHintKind::Auto),
            ("Widget".to_string(), TypeHintKind::Auto),
            ("int".to_string(), TypeHintKind::DeducedReturn),
        ],
        "`auto n`, `auto& r`, `const auto c`, the range-for's `auto item`, `auto untyped`, and `auto one()`"
    );

    // Every hint is drawn at the end of a name, so the text before it ends with one — and no hint repeats the
    // placeholder the file already writes.
    for hint in &hints {
        assert!(hint.offset <= source.len(), "inside the file");
        assert!(source.is_char_boundary(hint.offset), "a drawable position");
        assert_ne!(hint.label, "auto");
    }
}

/// **A lambda's deduced return is a hint**, and an init-capture's type comes from its initializer.
///
/// `[value = counter + 10] { return value; }` — the capture is neither a parameter nor a local, so the return walk refused
/// it and the lambda had no `-> T` hint. The initializer is an expression the same walk types, with the **enclosing
/// function's** declarations in hand (the capture is written in the function's scope, not in the variable's).
#[test]
fn a_lambdas_deduced_return_is_a_hint() {
    let source = "\
void f() {
    int counter = 0;
    auto initialised = [value = counter + 10] { return value; };
    auto noexcept_lambda = []() noexcept { return 1; };
    auto by_ref = [&counter] { ++counter; };
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole_file = SourceRange::new(0, view.source.len());
    let hints: Vec<(usize, String)> = session
        .type_hints(&view, whole_file)
        .into_iter()
        .map(|hint| (hint.offset, hint.label))
        .collect();

    // The hint sits at the body's first byte, which is the `{` after the specifiers.
    for needle in ["{ return value; }", "{ return 1; }"] {
        let at = source.find(needle).expect("the fixture");
        assert!(
            hints
                .iter()
                .any(|(offset, label)| *offset == at && label == "int"),
            "`-> int` before `{needle}`: {hints:?}"
        );
    }
    // A body with no return has nothing to deduce.
    assert!(
        !hints
            .iter()
            .any(|(_, label)| label == "void" || label.is_empty()),
        "no hint for `++counter`: {hints:?}"
    );
}

/// **A written return type is not hinted a second time, and a specifier does not split the hint.**
///
/// Two shapes of the same line: `auto f() -> int` already says the type after the `)`, so the hint would print the line
/// twice; and `auto f() const noexcept { … }` writes its specifiers *inside* the declarator, after the parameter list, so
/// the hint drawn at the list's end landed between `)` and `const` — the editor read `auto f() -> int const noexcept`.
/// A trailing return type is written after every specifier, which is the body's start (or the `;` of a declaration).
#[test]
fn a_trailing_return_type_is_not_hinted_twice() {
    let source = "\
struct S {
    auto member() const noexcept { return 1; }
    auto trailing() -> int { return 2; }
    auto declared() const noexcept;
};
auto one() -> int { return 1; }
auto plain() const noexcept { return 3; }
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole_file = SourceRange::new(0, view.source.len());
    let hints: Vec<(usize, String)> = session
        .type_hints(&view, whole_file)
        .into_iter()
        .filter(|hint| hint.kind == TypeHintKind::DeducedReturn)
        .map(|hint| (hint.offset, hint.label))
        .collect();

    let at_the_body = |signature: &str| source.find(signature).expect(signature) + signature.len();
    let member = at_the_body("auto member() const noexcept ");
    let plain = at_the_body("auto plain() const noexcept ");

    // **The bodyless declaration is not hinted either**, and for a different reason: `returns_at` answers the type a
    // body deduces, and `auto declared() const noexcept;` has no body to deduce from. Asking `returns_at` is what
    // keeps the two silences apart — a hint here would have to invent a type.
    assert_eq!(
        hints,
        vec![(member, "int".to_string()), (plain, "int".to_string())],
        "`member` and `plain` after `const noexcept`; no hint for either trailing return, and none for a bodyless `auto`"
    );
}

/// The hints of one file's whole view, as `(offset, name, type)` — what the tooltip adds to a parameter hint.
fn typed_hints_of(source: &str) -> Vec<(usize, String, Option<String>)> {
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    session
        .inlay_hints(&view, whole)
        .into_iter()
        .map(|hint| (hint.offset, hint.name, hint.type_of))
        .collect()
}

/// **A parameter hint's tooltip content is the parameter's declared type**, read from the same parameter list the
/// name came from.
#[test]
fn a_parameter_hint_carries_the_declared_type() {
    let source = "\
void scale(int count, double factor);
void f() { scale(3, 0.5); }
";
    assert_eq!(
        typed_hints_of(source),
        vec![
            (
                source.find("scale(3").expect("the fixture") + "scale(".len(),
                "count".to_string(),
                Some("int".to_string()),
            ),
            (
                source.find("scale(3").expect("the fixture") + "scale(3, ".len(),
                "factor".to_string(),
                Some("double".to_string()),
            ),
        ]
    );
}

/// **A braced construction hands its elements to the constructor**, so the same names are drawn for `Widget{3, 0.5}`
/// as for `Widget(3, 0.5)` — the tree spells the two differently and a reader does not.
#[test]
fn a_braced_construction_reports_its_constructors_parameters() {
    let source = "\
struct Widget { Widget(int count, double scale); };
void f() { Widget first{3, 0.5}; auto second = Widget{4, 1.5}; }
";
    let hints = hints_of(source);
    let names: Vec<&str> = hints.iter().map(|(_, name)| name.as_str()).collect();
    assert_eq!(names, vec!["count", "scale", "count", "scale"]);
    let first = source.find("{3, 0.5}").expect("the fixture") + 1;
    assert_eq!(hints[0].0, first);
    let second = source.find("{4, 1.5}").expect("the fixture") + 1;
    assert_eq!(hints[2].0, second);
}

/// **A long item's closing brace says what it closes**, and a short one's does not — the budget is `min_lines`.
#[test]
fn a_long_items_closing_brace_is_labelled() {
    let mut source = String::from("namespace ns {\n");
    for index in 0..30 {
        source.push_str(&format!("int value_{index};\n"));
    }
    source.push_str("}\n");
    // A class long enough, with a member, and a function too short to be labelled.
    source.push_str("class Widget {\n");
    for index in 0..30 {
        source.push_str(&format!("  int member_{index};\n"));
    }
    source.push_str("};\nvoid short_one() {}\n");

    let session = session_with(&[("/p/a.cpp", &source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    let labels: Vec<String> = session
        .closing_brace_hints(&view, whole, 25)
        .into_iter()
        .map(|hint| hint.label)
        .collect();
    assert_eq!(
        labels,
        vec!["namespace ns".to_string(), "class Widget".to_string()]
    );
}

/// **A value that changes type on its way into a parameter is hinted**, and one that does not is not: `f(1.5)` for
/// `void f(int)` draws `→ int`, `f(2)` draws nothing.
#[test]
fn a_converting_argument_is_hinted_and_an_identical_one_is_not() {
    let source = "\
void takes_int(int n);
void f() { takes_int(1.5); takes_int(2); }
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    let hints: Vec<(usize, String)> = session
        .conversion_hints(&view, whole)
        .into_iter()
        .map(|hint| (hint.offset, hint.label))
        .collect();

    let at = source.find("1.5").expect("the fixture") + "1.5".len();
    assert_eq!(hints, vec![(at, "int".to_string())]);
    assert!(
        !hints
            .iter()
            .any(|(offset, _)| *offset > source.find("takes_int(2)").expect("the fixture")),
        "the same-type argument gets no hint"
    );
}

/// **A value converted by the declaration it is written in** — `int whole = 1.5;` draws `→ int` after the value, and
/// `double fraction = 2;` draws `→ double` from a **bare literal token** (the parser writes no node for `2`, which is
/// why the second shape is read separately), and `long wide = 3;` draws `→ long`.
#[test]
fn an_initializer_conversion_is_hinted() {
    let source = "\
void f() {
    int whole = 1.5;
    double fraction = 2;
    long wide = 3;
    int same = 4;
    (void)whole; (void)fraction; (void)wide; (void)same;
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    let hints: Vec<(usize, String)> = session
        .conversion_hints(&view, whole)
        .into_iter()
        .map(|hint| (hint.offset, hint.label))
        .collect();

    let after = |written: &str| source.find(written).expect("the fixture") + written.len();
    assert_eq!(
        hints,
        vec![
            (after("1.5"), "int".to_string()),
            (after("= 2"), "double".to_string()),
            (after("= 3"), "long".to_string()),
        ],
        "`int same = 4;` is the same type and draws nothing"
    );
}

/// **A whole expression already of the declared type is not a conversion.** `type_at` answers the innermost
/// expression at a byte, so asking at the *start* of `true ? 1 : 0` answered `true` (a `bool`) and at the start of
/// `value > 0 || value < -1` answered `value` (an `int`). Both drew a false `→ int`/`→ bool`. The end of the
/// expression is where the whole value is.
#[test]
fn a_whole_expression_of_the_declared_type_is_not_a_conversion() {
    let source = "\
void f() {
    int value = true ? 1 : 0;
    bool either = value > 0 || value < -1;
    (void)value; (void)either;
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    let hints = session.conversion_hints(&view, whole);
    assert!(
        hints.is_empty(),
        "the ternary is an int and the disjunction a bool; neither converts"
    );
}

/// **A `return` whose value converts is hinted too** — `int f() { return 1.5; }` draws `→ int` after the value.
#[test]
fn a_return_conversion_is_hinted() {
    let source = "\
int rounded() { return 1.5; }
int exact() { return 2; }
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    let hints: Vec<(usize, String)> = session
        .conversion_hints(&view, whole)
        .into_iter()
        .map(|hint| (hint.offset, hint.label))
        .collect();

    let after = source.find("1.5").expect("the fixture") + "1.5".len();
    assert_eq!(hints, vec![(after, "int".to_string())]);
}

/// **A lambda's `return` is not compared with the enclosing function's type.** The lambda's return type is deduced
/// from its body, so `[](int a, int b) { return a + b; }` inside `void f()` must not draw `→ void` — a conversion the
/// language never makes. The deduced-return hint is the one that answers there.
#[test]
fn a_lambdas_return_is_not_a_conversion() {
    let source = "\
void f() {
    auto add = [](int a, int b) { return a + b; };
    (void)add;
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    assert!(
        session.conversion_hints(&view, whole).is_empty(),
        "the lambda's own return type is deduced, not converted"
    );
}

/// **A reference binding is not a conversion hint.** `takes_ref(bound)` binds an `int&` to an `int&` parameter and
/// `takes_value(bound)` passes the same value to `int`; neither changes the type the reader sees. Only the
/// `takes_long(bound)` call — where `int` actually becomes `long` — draws `→ long`.
#[test]
fn a_reference_binding_is_not_a_conversion_hint() {
    let source = "\
void takes_ref(int& value);
void takes_const_ref(const int& value);
void takes_value(int value);
void takes_long(long value);
void f(int& bound) {
    takes_ref(bound);
    takes_const_ref(bound);
    takes_value(bound);
    takes_long(bound);
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    let hints: Vec<(usize, String)> = session
        .conversion_hints(&view, whole)
        .into_iter()
        .map(|hint| (hint.offset, hint.label))
        .collect();

    let at = source.find("takes_long(bound)").expect("the fixture") + "takes_long(bound".len();
    assert_eq!(hints, vec![(at, "long".to_string())]);
}

/// **An `initializer_list` constructor takes the whole brace list**, so no element is named: a class declaring both
/// `V(std::initializer_list<int>)` and `V(int, int, int)` must not label `V v{1, 2, 3}` with the three-parameter
/// names the language never gives it.
#[test]
fn an_initializer_list_construction_is_not_hinted() {
    let source = "\
namespace std {
template <class T>
class initializer_list {};
}
struct V {
    V(std::initializer_list<int> values);
    V(int n, int value, int extra);
};
void f() { V v{1, 2, 3}; }
";
    assert!(hints_of(source).is_empty(), "the list is one argument");
}

/// **A range-for binding keeps the reference its declaration writes.** `type_at` answers the element's own type, and
/// the `&`/`&&`/`const` that binds it is the declarator's — `for (auto& w : ws)` binds a `Widget&`, `const auto&` a
/// `const Widget&`, `auto&&` a `Widget&&`.
#[test]
fn a_range_for_binding_keeps_its_reference() {
    let source = "\
struct Widget { int width; };
void f() {
    std::vector<Widget> ws;
    for (auto& w : ws) { (void)w; }
    for (const auto& c : ws) { (void)c; }
    for (auto&& m : ws) { (void)m; }
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let labels: Vec<String> = session
        .type_hints(&view, SourceRange::new(0, view.source.len()))
        .into_iter()
        .filter(|hint| hint.kind == TypeHintKind::Auto)
        .map(|hint| hint.label)
        .collect();
    assert_eq!(
        labels,
        vec![
            "Widget&".to_string(),
            "const Widget&".to_string(),
            "Widget&&".to_string(),
        ]
    );
}

/// **A conversion whose callee this layer cannot name is not guessed** — a call through a function pointer knows no
/// parameter type, and a hint in the middle of the line is worse than silence.
#[test]
fn an_unresolved_callee_gets_no_conversion_hint() {
    let source = "void f() { unknown(1.5); }\n";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    assert!(session.conversion_hints(&view, whole).is_empty());
}

/// **A closing brace is labelled on its own line, just after the `}`** — not after the node, whose trailing trivia
/// (the newline) put the label on the following line: measured on the test project as `41:1` for a brace on line 40.
#[test]
fn a_closing_brace_hint_sits_just_after_the_brace() {
    let mut source = String::from("namespace ns {\n");
    for index in 0..30 {
        source.push_str(&format!("int value_{index};\n"));
    }
    source.push_str("}\n");

    let session = session_with(&[("/p/a.cpp", &source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    let hints = session.closing_brace_hints(&view, whole, 25);
    assert_eq!(hints.len(), 1);
    let just_after_the_brace = source.find("}\n").expect("the fixture") + 1;
    assert_eq!(
        hints[0].offset, just_after_the_brace,
        "the offset is the `}}` token's end, not the body node's (which includes the newline)"
    );
}

/// **A brace that already carries a comment gets no hint.** The file says `}}  // namespace ns`; a second label would
/// repeat the line back at the reader. The length budget and the comment are independent: a long item still gets no
/// hint when its brace is annotated.
#[test]
fn a_comment_on_the_brace_needs_no_hint() {
    let mut source = String::from("namespace ns {\n");
    for index in 0..30 {
        source.push_str(&format!("int value_{index};\n"));
    }
    source.push_str("}  // namespace ns\n");

    let session = session_with(&[("/p/a.cpp", &source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let whole = SourceRange::new(0, view.source.len());
    assert!(
        session.closing_brace_hints(&view, whole, 25).is_empty(),
        "the line already says what the brace closes"
    );
}

/// **A member function of a class template is not a function template.** Calling `Box<int>::put` used to carry the
/// class's `T` into a template-argument hint (`<T = int>`), though the member declares no template head of its own —
/// a hint the reader cannot act on. Only a function template's own parameters are deduced at its call.
#[test]
fn a_class_templates_member_call_gets_no_template_argument_hint() {
    let source = "\
template <typename T>
struct Box {
    void put(T value) {}
};

template <typename T>
T twice(T value) { return value + value; }

void use() {
    Box<int> box;
    box.put(1);
    (void)twice(2);
}
";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.type_hints(&view, SourceRange::new(0, view.source.len()));
    let labels: Vec<&str> = hints
        .iter()
        .filter(|hint| hint.kind == TypeHintKind::TemplateArgument)
        .map(|hint| hint.label.as_str())
        .collect();
    assert_eq!(
        labels,
        vec!["T = int"],
        "only `twice` is a function template; `Box<int>::put` gets no template-argument hint: {hints:?}"
    );
}

/// **The last enumerator's value hint sits right after its name.** An enumerator written without a trailing comma is
/// followed by the newline and then the closing brace; the hint must be drawn after `S_MTE3`, not on the brace line.
#[test]
fn the_last_enumerators_value_hint_sits_after_its_name() {
    let source = "enum class HardEvent : int {\n    S_V = 17,\n    S_MTE3\n};\n";
    let session = session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.type_hints(&view, SourceRange::new(0, view.source.len()));
    let found: Vec<(usize, &str)> = hints
        .iter()
        .filter(|hint| hint.kind == TypeHintKind::EnumValue)
        .map(|hint| (hint.offset, hint.label.as_str()))
        .collect();
    let name_end = source.find("S_MTE3").expect("the name") + "S_MTE3".len();
    assert_eq!(
        found,
        vec![(name_end, "= 18")],
        "the hint sits past the identifier, before the newline: {hints:?}"
    );
}

/// A session in the Ascend C family over the given files, all indexed so a callee in another file resolves.
fn ascend_session_with(files: &[(&str, &str)]) -> Session<MemoryFiles> {
    let mut memory = MemoryFiles::new();
    for (path, source) in files {
        memory = memory.with_file(*path, *source);
    }
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default().with_language_family(ProjectLanguage::AscendC),
    );
    session.add_project_files(
        files
            .iter()
            .map(|(path, _)| std::path::PathBuf::from(*path)),
    );
    for (path, _) in files {
        session.want_cooked_reading(std::path::Path::new(path));
    }
    session.index_everything();
    session
}

/// **An Ascend C kernel launch names its execution configuration and its kernel's parameters.**
/// `kernel<<<blockDim, l2ctrl, stream>>>(args)` is not a call: the triple-chevron group has no declaration to read
/// names from, and the argument list after it was not a CallExpr either. The three configuration positions are named
/// `blockDim`, `l2ctrl` and `stream`; the arguments take their parameter names from the kernel declaration.
#[test]
fn an_ascend_c_kernel_launch_names_its_configuration_and_kernel_parameters() {
    let source = "\
extern \"C\" __global__ __aicore__ void add_custom(unsigned char* x, unsigned char* y, unsigned char* z);
void launch(unsigned char* x, unsigned char* y, unsigned char* z, void* stream) {
    add_custom<<<8, nullptr, stream>>>(x, y, z);
}
";
    let session = ascend_session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.inlay_hints(&view, SourceRange::new(0, view.source.len()));
    let labels: Vec<&str> = hints.iter().map(|hint| hint.name.as_str()).collect();
    assert_eq!(
        labels,
        vec!["blockDim", "l2ctrl", "stream", "x", "y", "z"],
        "{hints:?}"
    );
    assert!(
        hints.iter().all(|hint| hint.style == ParameterStyle::Named),
        "all six are name hints: {hints:?}"
    );
    // The three configuration labels sit on the arguments they name — not at the start of the line or after the
    // chevrons.
    assert_eq!(
        hints[0].offset,
        source.find("8, nullptr").expect("the configuration"),
        "{hints:?}"
    );
    assert_eq!(
        hints[1].offset,
        source.find("nullptr, stream").expect("l2ctrl"),
        "{hints:?}"
    );
    assert_eq!(
        hints[2].offset,
        source.find("stream>>>").expect("stream"),
        "{hints:?}"
    );
    assert_eq!(
        hints[3].offset,
        source.find("(x, y, z)").expect("the arguments") + 1,
        "{hints:?}"
    );
}

/// **An Ascend C launch with no arguments still names the configuration.** The argument list is optional; the three
/// configuration positions are the part this feature is for.
#[test]
fn an_ascend_c_kernel_launch_without_arguments_still_names_its_configuration() {
    let source = "\
extern \"C\" __global__ __aicore__ void empty();
void launch(void* stream) {
    empty<<<4, nullptr, stream>>>();
}
";
    let session = ascend_session_with(&[("/p/a.cpp", source)]);
    let view = session.view("/p/a.cpp").expect("the file is held");
    let hints = session.inlay_hints(&view, SourceRange::new(0, view.source.len()));
    let labels: Vec<&str> = hints.iter().map(|hint| hint.name.as_str()).collect();
    assert_eq!(labels, vec!["blockDim", "l2ctrl", "stream"], "{hints:?}");
}

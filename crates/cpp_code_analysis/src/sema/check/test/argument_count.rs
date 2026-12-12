//! **`argument-count`** — more arguments than the callee takes, or fewer than it needs.
//!
//! The rule's direction of error is "quiet when unsure": a call is legal if **any** declaration of that signature can
//! take it, and a declaration whose parameters this layer cannot read is not judged. Everything in this file is about
//! the shapes where a naive arity count would be wrong — a default argument, a pack, an overload set, a call through
//! a member, a constructor — and each one is silent for a reason the test states.

use super::{assert_reported, assert_silent_about, codes_in, codes_in_dialect, codes_of};
use crate::DiagnosticCode;
use cpp_parser::Dialect;

/// The plain case, both directions: this is the rule's whole reason to exist.
#[test]
fn a_call_with_too_many_or_too_few_arguments_is_reported() {
    let too_many = codes_of("void f(int a, int b) {}\nvoid g() { f(1, 2, 3); }\n");
    assert_reported(&too_many, DiagnosticCode::ArgumentCount, "`f` takes two");

    let too_few = codes_of("void f(int a, int b) {}\nvoid g() { f(1); }\n");
    assert_reported(&too_few, DiagnosticCode::ArgumentCount, "`f` needs two");

    let exact = codes_of("void f(int a, int b) {}\nvoid g() { f(1, 2); }\n");
    assert_silent_about(&exact, DiagnosticCode::ArgumentCount, "two for two");
}

/// **A default argument is written once, in the declaration** — and the definition may not repeat it.
///
/// `LuaExpectedError(std::string_view message, LuaTokenKind expectedToken = 0);` in a header, and the definition
/// without the default in the source: the definition alone says two arguments are required, and eight calls were
/// underlined on `EmmyLuaCodeStyle` until the candidates were merged per signature at the most permissive arity.
#[test]
fn a_default_argument_makes_the_parameter_optional() {
    let codes = codes_in(
        &[
            (
                "/p/api.h",
                "void report(int a, int b = 0);\nint twice(int a, int b = 1);\n",
            ),
            (
                "/p/use.cpp",
                "#include \"api.h\"\n\
                 void report(int a, int b) { (void)a; (void)b; }\n\
                 int twice(int a, int b) { return a * b; }\n\
                 void g() { report(1); (void)twice(2); report(1, 2); }\n",
            ),
        ],
        "/p/use.cpp",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::ArgumentCount,
        "both parameters are defaulted in the header",
    );
}

/// **A pack takes any number of arguments, and an ellipsis anywhere in the parameter makes it one.**
///
/// `Args&&... args` is the spelling a template writes, and it used to be counted as one required parameter.
#[test]
fn a_pack_and_a_c_style_ellipsis_take_any_number() {
    let pack = codes_of(
        "template <class... Args>\nvoid f(int first, Args&&... rest) {}\nvoid g() { f(1, 2, 3, 4); }\n",
    );
    assert_silent_about(
        &pack,
        DiagnosticCode::ArgumentCount,
        "a pack takes the rest",
    );

    let c_style =
        codes_of("#include <cstdarg>\nvoid f(int count, ...);\nvoid g() { f(1, 2, 3); }\n");
    assert_silent_about(
        &c_style,
        DiagnosticCode::ArgumentCount,
        "`...` takes the rest",
    );
}

/// **One overload that takes the arguments keeps the check silent** — and when none does, it is reported.
#[test]
fn an_overload_set_is_silent_when_one_candidate_fits() {
    let fits = codes_of(
        "struct W {\n    void resize(int n);\n    void resize(int n, int extra);\n};\n\
         void g(W& w) { w.resize(1); w.resize(1, 2); }\n",
    );
    assert_silent_about(
        &fits,
        DiagnosticCode::ArgumentCount,
        "each call fits one overload",
    );

    let none = codes_of(
        "struct W {\n    void resize(int n);\n    void resize(int n, int extra);\n};\n\
         void g(W& w) { w.resize(1, 2, 3); }\n",
    );
    assert_reported(
        &none,
        DiagnosticCode::ArgumentCount,
        "no overload takes three",
    );
}

/// **A call of a class is a constructor call**, and the constructors' arities are what it is judged against.
/// **A call of a class is not judged by this rule today** — a gap, stated rather than hidden.
///
/// `W()` with only `W(int a)` declared is one argument short, and the rule reports nothing: the callee it resolves is
/// the *class*, whose arity is its constructors', and this rule reads functions. The signature layer and the inlay
/// hints answer for constructors (see `signature::constructors_in_the_index` and `inlay`'s constructor branch), so the
/// gap is here only, and this fixture is what will say so when it closes: change the first case to
/// `assert_reported` on the day constructor calls are judged.
#[test]
fn a_call_of_a_class_is_not_judged_today() {
    let empty = codes_of("struct W {\n    W(int a);\n};\nW make() { return W(); }\n");
    assert_silent_about(
        &empty,
        DiagnosticCode::ArgumentCount,
        "the gap: `W` declares one constructor taking one, and this rule does not ask it",
    );

    // **A call of the class through a member function is judged, and that half works** — the rule's function path.
    let member =
        codes_of("struct W {\n    void resize(int n);\n};\nvoid g(W& w) { w.resize(); }\n");
    assert_reported(&member, DiagnosticCode::ArgumentCount, "`resize` takes one");
}

/// **A call this layer cannot resolve is not judged at all** — a function pointer's arity is its type's, and the
/// rule does not read types that way.
#[test]
fn an_unresolvable_callee_is_not_judged() {
    let codes = codes_of("void g() { unknown(1, 2, 3); }\n");
    assert_silent_about(
        &codes,
        DiagnosticCode::ArgumentCount,
        "nothing declares `unknown`, so nothing says how many it takes",
    );
}

#[test]
fn a_compiler_builtin_is_judged_by_its_implicit_signature() {
    let too_many = codes_in_dialect(
        &[("/p/a.cpp", "void f(unsigned value) { _rotl(value, 1, 2); }")],
        "/p/a.cpp",
        Dialect::Msvc,
    );
    assert_reported(
        &too_many,
        DiagnosticCode::ArgumentCount,
        "the implicit `_rotl` declaration takes two arguments",
    );

    let exact = codes_in_dialect(
        &[("/p/a.cpp", "void f(unsigned value) { _rotl(value, 1); }")],
        "/p/a.cpp",
        Dialect::Msvc,
    );
    assert_silent_about(
        &exact,
        DiagnosticCode::ArgumentCount,
        "two for the implicit declaration's two",
    );
}

/// **A call inside a member call's object is not the member call.**
///
/// Reported from a production project, twice in one file:
///
/// ```cpp
/// if (!Manager::GetInstance().Init(size))      // `Init needs 1 argument(s) and this call passes fewer`
/// constexpr auto per_second = duration_cast<microseconds>(seconds{ 1 }).count();
///                                              // `count takes 0 argument(s) and this call passes more`
/// ```
///
/// Both calls pass the right number. The judged node was the **object's** call — `GetInstance()` (no arguments) and
/// `duration_cast<…>(…)` (one) — because `member_access_above` walked *up* from that callee and found the member
/// access of the **enclosing** postfix expression: `…GetInstance().Init` and `…).count`. So `Init` was judged against
/// `GetInstance()`'s zero arguments, and `count` against `duration_cast`'s one. A callee is a member call only when
/// the access is on the callee's own path — the walk must stop at the call that owns the callee.
#[test]
fn a_call_under_a_member_access_is_not_that_member_call() {
    let fewer = codes_of(
        "struct Manager {\n\
         \x20   static Manager& instance();\n\
         \x20   void init(int size);\n\
         };\n\
         void g() { Manager::instance().init(4); }\n",
    );
    assert_silent_about(
        &fewer,
        DiagnosticCode::ArgumentCount,
        "`init` gets its one argument; `instance()` is a different call",
    );

    let more = codes_of(
        "struct Span {\n\
         \x20   int count() const;\n\
         };\n\
         Span make(int seed);\n\
         int g() { return make(1).count(); }\n",
    );
    assert_silent_about(
        &more,
        DiagnosticCode::ArgumentCount,
        "`count()` gets none; `make(1)` is the object",
    );
}

/// **A name this file binds to a variable is not a free function of that name.**
///
/// Reported from an editor on `test_cpp/src/lambdas.cpp`:
///
/// ```cpp
/// auto [increment, copy] = instance.make_incrementer();   // a pair of lambdas
/// increment();
/// std::cout << copy() << …;                               // ← "`copy` needs 2 argument(s)"
/// ```
///
/// The index holds a function called `copy` with two parameters, and the check judged the call against *that* while
/// the name in this file is a structured binding holding the second lambda of the pair. The scopes are asked before
/// the index now, and a binding that is not a function ends the question — the same silence the module documents for
/// every call whose target it cannot resolve.
#[test]
fn a_call_through_a_variable_is_not_a_free_function_of_that_name() {
    let codes = codes_of(
        "int copy(int first, int last) { return first + last; }\n\
         void g() {\n\
             auto [increment, copy] = std::pair{1, 2};\n\
             (void)increment;\n\
             (void)copy();\n\
         }\n",
    );
    assert_silent_about(
        &codes,
        DiagnosticCode::ArgumentCount,
        "the name is a structured binding here, not the function",
    );
}

/// **A member call reads the list-level `...` from the fact, and a member without one keeps its arity.**
///
/// The member path is the one that resolves a member's parameters through the index
/// (`ProjectIndex::parameter_facts_of`) rather than through a definition node, so it is where the fact's
/// [`crate::DeclFact::variadic_parameters`] is the answer: no text is scanned, and `void f(...)` — variadic with no
/// parameter at all — is representable because the bit is not a parameter fact. A member without the bit and without a
/// pack is still judged at its written arity, which is the half that says the change did not make every callee
/// variadic.
#[test]
fn a_member_call_reads_the_lists_ellipsis_from_the_fact() {
    let variadic = codes_of(
        "struct Logger {\n\
         \x20   void log(const char* format, ...);\n\
         };\n\
         void g(Logger& logger) { logger.log(\"%d %d\", 1, 2); }\n",
    );
    assert_silent_about(
        &variadic,
        DiagnosticCode::ArgumentCount,
        "`...` leaves room for the extra arguments",
    );

    let pack = codes_of(
        "struct Logger {\n\
         \x20   template <class... Args> void forward(Args&&... args);\n\
         };\n\
         void g(Logger& logger) { logger.forward(1, 2, 3); }\n",
    );
    assert_silent_about(
        &pack,
        DiagnosticCode::ArgumentCount,
        "a pack leaves room for the rest",
    );

    let fixed = codes_of(
        "struct Logger {\n\
         \x20   void log(const char* format, int value);\n\
         };\n\
         void g(Logger& logger) { logger.log(\"%d\", 1, 2); }\n",
    );
    assert_reported(
        &fixed,
        DiagnosticCode::ArgumentCount,
        "two parameters and three arguments is the finding",
    );
}

/// **A comparison in a default argument does not swallow the rest of the parameter list.**
///
/// The old text walk treated every `<` as a template depth; `bool ok = 1 < 2` therefore left the depth open and
/// counted the two parameters as one, so a call with two arguments was "too many". The synthetic declaration splits
/// the list by the grammar.
#[test]
fn a_comparison_in_a_default_argument_does_not_change_the_arity() {
    let codes = codes_of("void f(int first, bool ok = 1 < 2);\nvoid g() { f(1, true); }\n");
    assert_silent_about(
        &codes,
        DiagnosticCode::ArgumentCount,
        "the second argument is the defaulted parameter, not a third one",
    );
}

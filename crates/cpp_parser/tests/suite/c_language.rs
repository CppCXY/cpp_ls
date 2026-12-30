//! **A C file is a C file** — the keyword table the language decides.
//!
//! C++ reserves `new`, `delete`, `this`, `operator`, `template`, `class`, and the alternative spellings (`compl`,
//! `not`, `and`, …). C reserves none of them, and a C program is entitled to use any of them as a name — measured on
//! neovim, which has `Object new = …` (`src/nvim/autocmd.c:1343`), `bool delete` in a parameter list
//! (`src/nvim/marktree.c:392`) and a completion list called `compl` (`src/nvim/insexpand.c:4116`). Read with C++'s
//! table, the first two make their **declaration** unparsable, the expression reading takes the `{`, and a whole
//! function body becomes one expression statement.
//!
//! The language comes from the compile database (`-std=gnu11`) or, when there is none, from the extension — see
//! `CompilerConfig::language_for`.

use crate::common;
use cpp_parser::CppKind;
use cpp_parser::features::{LanguageConfig, Standard};
use cpp_parser::{
    CppAstNode, CppDeclaration, CppDeclarator, CppSyntaxKind, CppTranslationUnit, ParserConfig,
};

fn errors_in(source: &str, language: LanguageConfig) -> Vec<String> {
    let tree =
        common::parse_with_directives(source, ParserConfig::default().with_language(language));
    tree.get_errors()
        .iter()
        .map(|error| format!("{error:?}"))
        .collect()
}

fn c11() -> LanguageConfig {
    LanguageConfig::new().with_standard(Standard::C11)
}

fn cpp23() -> LanguageConfig {
    LanguageConfig::new().with_standard(Standard::Cpp23)
}

/// A comparison followed by a shift is two operators, not a template-id.
///
/// The expression grammar tries template arguments at every `<` because the two readings share
/// their first token. In C there are no template-ids at all, so that speculation must not run:
/// otherwise `x < (expr) >> 3` is read as `x` applied to `<expr>` and the remaining `>` becomes a
/// comparison, which a lowering layer sees as a malformed identifier.
#[test]
fn less_than_followed_by_shift_is_not_a_template_id() {
    let sources = [
        "int f(int x) { return x < (1 << 2) >> 1; }",
        "int f(long long x) { return x < ((long long)(1)) >> 3; }",
        "int f(long long x) { return x < (sizeof(long long) * 8) >> 3; }",
    ];
    for source in sources {
        let tree =
            common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
        assert_eq!(
            tree.get_errors(),
            [],
            "C comparison was misread as a template-id: {source}"
        );
        assert!(
            !tree
                .get_red_root()
                .descendants()
                .any(|node| node.kind() == CppKind::Syntax(CppSyntaxKind::TemplateArgumentList)),
            "C parse produced a template argument list: {source}"
        );
    }
}

/// An elaborated type in a parameter or return type is a type, not a new class head.
///
/// The body lookahead after `struct` walked through `*p)` in `void f(struct tm *p) { ... }` and
/// claimed the function's `{` as the struct's body. The CST then had a second, bodyless
/// `StructDef`; the declaration layer reported "record definition has no body".
#[test]
fn elaborated_parameter_type_is_not_a_class_definition() {
    let sources = [
        "struct tm { int x; }; void f(struct tm *p) { (void)p; }",
        "struct tm; void f(struct tm *p) { (void)p; }",
        "struct tm { int x; }; struct tm *f(struct tm *p) { return p; }",
        "struct tm { int x; }; struct tm value = {1};",
        "struct tm { int x; }; struct tm items[] = {{1}, {2}};",
    ];
    for source in sources {
        let tree =
            common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
        assert_eq!(tree.get_errors(), [], "C elaborated type failed: {source}");
        let definitions = tree
            .get_red_root()
            .descendants()
            .filter(|node| node.kind() == CppKind::Syntax(CppSyntaxKind::StructDef))
            .count();
        assert_eq!(
            definitions,
            usize::from(source.contains("{ int x; }")),
            "only a class with a written body is a StructDef: {source}"
        );
    }
}

#[test]
fn names_cpp_reserves_are_names_in_c() {
    let sources = [
        (
            "a variable called new",
            "struct T { int x; }; struct T *new = 0; void g(void) { new->x = 1; }",
        ),
        (
            "an object called new",
            "struct O { int x; }; struct O new = { 0 };",
        ),
        (
            "a parameter called delete",
            "void f(int delete) { (void)delete; }",
        ),
        (
            "a variable called compl",
            "int compl = 0; int g(void) { compl = compl + 1; return compl; }",
        ),
        (
            "a variable called this",
            "int this = 0; int g(void) { return this; }",
        ),
        ("a variable called operator", "int operator = 0;"),
        ("a variable called template", "int template = 0;"),
        ("a variable called class", "int class = 0;"),
    ];
    for (name, source) in sources {
        let errors = errors_in(source, c11());
        assert!(errors.is_empty(), "{name} does not parse in C: {errors:?}");
    }
}

/// **A parenthesised declarator is a declarator**, not a type-id — the C grammar's `( declarator )`, which neovim
/// writes eight times at file scope and once in a parameter list.
///
/// ```c
/// static char *(names[3]) = { "TMPDIR", … };        // src/nvim/option.c:210 — an array of `char *`
/// static histentry_T *(history[HIST_COUNT]) = …;    // src/nvim/cmdhist.c:35
/// static void createcat (…, int (catf) (int))       // src/lpeg/lptree.c:1308 — a parameter that names one
/// ```
///
/// Every one of them was unreadable. The group holds a name and the declaration continues with an initializer, but
/// the reading that owns a `(` after a type is a *type-id*'s: `(names[3])` became a parameter list — a function
/// returning `char *` that names nothing — so the `=` had no owner and the file reported ``expected `;` ``.
///
/// The name is what the assertion is about, not just the absence of an error: a reading that consumes the tokens
/// but binds `names` as a *parameter* of an unnamed function is the same defect with the diagnostic removed.
#[test]
fn a_parenthesised_declarator_names_what_it_holds() {
    let declarations = [
        ("a keyword type", "static char *(lines[]) = { 0 };", "lines"),
        (
            "a keyword type, sized",
            "static char *(names[3]) = { 0 };",
            "names",
        ),
        (
            "a named type",
            "typedef int T; static T *(lines[3]) = { 0 };",
            "lines",
        ),
        (
            "an elaborated type",
            "struct S { int a; }; static struct S *(lines[2]) = { 0 };",
            "lines",
        ),
        (
            "a qualified type",
            "typedef struct { int a; } S; static S *const (lines[2]) = { 0 };",
            "lines",
        ),
        (
            "a type from a header",
            "static histentry_T *(history[HIST_COUNT]) = { 0 };",
            "history",
        ),
        ("no storage class", "char *(lines[]) = { 0 };", "lines"),
        (
            "a pointer with no suffix",
            "static char *(line) = 0;",
            "line",
        ),
    ];
    for (what, source, declared) in declarations {
        let tree =
            common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
        assert_eq!(
            tree.get_errors(),
            [],
            "{what} does not parse: {source} — {:?}",
            tree.get_errors()
        );
        let root = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
        let name = root
            .get_declarations()
            .last()
            .and_then(|declaration: CppDeclaration| declaration.get_name_text());
        assert_eq!(
            name.as_deref(),
            Some(declared),
            "{what} declares the wrong thing: {source}"
        );
    }
}

/// **A parameter is named by a parenthesised declarator too** — `int (catf) (int)` is one parameter whose name is
/// `catf`, not a type-id followed by a second type.
///
/// Measured on the shape rather than the token count: the declaration has to reach its body, and the parameter has
/// to own a name. Before the rule, `void f(int (catf) (int)) { }` was an expression statement — the whole
/// declaration was refused, so `f` had no parameters and no body.
#[test]
fn a_parenthesised_parameter_names_what_it_holds() {
    let source = "static void createcat (int (catf) (int)) { }";
    let tree = common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
    assert_eq!(tree.get_errors(), [], "{source} does not parse");
    let root = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
    let declaration = root
        .get_declarations()
        .next()
        .expect("the function is a declaration");
    assert_eq!(declaration.get_name_text().as_deref(), Some("createcat"));

    let mut names: Vec<String> = declaration
        .syntax()
        .descendants()
        .filter(|node| node.kind() == CppKind::Syntax(CppSyntaxKind::Parameter))
        .flat_map(|parameter| parameter.descendants().filter_map(CppDeclarator::cast))
        .filter_map(|declarator| declarator.get_name_text())
        .collect();
    // One name per declarator, and a parenthesised one answers at two levels of the same nest — so the question
    // is which *names* the parameters have, not how many nodes carry them.
    names.sort();
    names.dedup();
    assert_eq!(names, ["catf"], "the parameter is named by the group");
}

/// The readings around the shape, which must keep what they had: a product is not a declarator, and the type has
/// to be one for the declaration reading to be licensed.
#[test]
fn a_product_is_not_a_parenthesised_declarator() {
    // `a` is a variable, so `a * (b);` is a multiplication whose result is discarded — not a declaration of `b`.
    let source = "int b; void f(int a) { a * (b); }";
    let tree = common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
    assert_eq!(tree.get_errors(), [], "{source} does not parse");
    let root = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
    let declarations: Vec<String> = root
        .syntax()
        .descendants()
        .filter_map(CppDeclaration::cast)
        .filter_map(|declaration| declaration.get_name_text())
        .collect();
    assert_eq!(
        declarations,
        ["b", "f"],
        "`b` must not be declared a second time inside `f`"
    );

    // **An assignment through a pointer is not a declaration either**, and it is the shape the `=` case would
    // otherwise claim: `*(p) = q;` has the group, the operator and the `=`, and no type position at all.
    let source = "void f(int *p, int q) { *(p) = q; }";
    let tree = common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
    assert_eq!(tree.get_errors(), [], "{source} does not parse");
    let root = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
    let declared: Vec<String> = root
        .syntax()
        .descendants()
        .filter_map(CppDeclaration::cast)
        .filter_map(|declaration| declaration.get_name_text())
        .collect();
    assert_eq!(
        declared,
        ["f"],
        "{source} declares nothing but the function"
    );
}

#[test]
fn the_same_names_are_keywords_in_cpp() {
    // `new` and `delete` in a declarator position are the C++ keywords, and the declaration is not one.
    assert!(!errors_in("int new = 0;", cpp23()).is_empty());
    assert!(!errors_in("void f(int delete);", cpp23()).is_empty());
    // …while a `new` expression is C++ syntax and parses as one.
    let errors = errors_in("void f() { int *p = new int(1); (void)p; }", cpp23());
    assert!(errors.is_empty(), "{errors:?}");
}

/// **`extern "C" {` in C must not hide what follows it.**
///
/// The construct is C++'s, and a C file only ever sees it because the header that writes it guards it with
/// `#ifdef __cplusplus` — and a header read from its **raw text**, which is what the index reads when nothing has
/// cooked the file yet, keeps *both* branches. Read as C there is no linkage specification at all, so the grammar
/// takes `extern` for a declaration and the `{` for a body, and every declaration after it becomes a local of that
/// body. Measured on libuv 1.53.1: `include/uv.h` contributed **20 declarations of ~800** for exactly this reason
/// (`docs/c-support.md` §7), and the 11 `undefined-name` findings on its Windows build followed from it.
#[test]
fn an_extern_c_block_in_c_does_not_hide_what_follows_it() {
    for source in [
        "extern \"C\" {\nint f(void);\n}\nint g(void);\n",
        "extern \"C\" {\nint f(void);\n}\nstruct S { int x; };\nint g(void);\n",
    ] {
        let tree =
            common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
        let root = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
        let declared: Vec<String> = root
            .syntax()
            .descendants()
            .filter_map(CppDeclaration::cast)
            .filter_map(|declaration| declaration.get_name_text())
            .collect();
        assert!(
            declared.contains(&"g".to_string()),
            "`g` is declared at file scope in the text, so it must be a declaration: {declared:?} in {source:?}"
        );
    }
}

/// **An X-macro's enum parses as one enum, not as rubble.**
///
/// Every C library writes its error list this way — the enumerators are a macro's expansion, so the **token stream**
/// has no comma between the invocation and the enumerator after it, and the invocation itself is an enumerator whose
/// name takes an argument list:
///
/// ```c
/// typedef enum {
/// #define XX(code, _) UV_ ## code = UV__ ## code,
///   UV_ERRNO_MAP(XX)
/// #undef XX
///   UV_ERRNO_MAX = UV__EOF - 1
/// } uv_errno_t;
/// ```
///
/// Measured on libuv 1.53.1's `include/uv.h`: without the two rules this file's summary held **21 declarations of
/// 563** — the enum came out as one `DeclSpecifierSeq` that stopped at the `(` of `UV_ERRNO_MAP(XX)`, and every
/// declaration after it in the file was rubble. Eleven `undefined-name` findings pointed at the header's own
/// functions (`docs/c-support.md` §7.1).
#[test]
fn an_x_macro_enum_parses_as_one_enumeration() {
    let source = "\
typedef enum {
#define XX(code, _) UV_ ## code = UV__ ## code,
  UV_ERRNO_MAP(XX)
#undef XX
  UV_ERRNO_MAX = UV__EOF - 1
} uv_errno_t;
int uv_translate_sys_error(int sys_errno);
";
    let tree = common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
    assert_eq!(tree.get_errors(), [], "{source} parses");
    let root = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
    let declared: Vec<String> = root
        .syntax()
        .descendants()
        .filter_map(CppDeclaration::cast)
        .filter_map(|declaration| declaration.get_name_text())
        .collect();
    for name in ["uv_errno_t", "uv_errno_t", "uv_translate_sys_error"] {
        assert!(
            declared.iter().any(|found| found == name),
            "`{name}` is declared at file scope in the text: {declared:?}"
        );
    }
    // The enumerators the file writes outside the macro are enumerators, not declarations at file scope.
    assert!(
        declared.iter().all(|found| found != "UV_ERRNO_MAX"),
        "an enumerator is not a file-scope declaration: {declared:?}"
    );
}

/// **A macro standing in for a type makes two parameter lists one declarator.**
///
/// The text this parser reads is **unpreprocessed**, and `typedef unsigned __LONG32 (WSAAPI *F)(const char *)` is what
/// MinGW's `winsock2.h:899` says when `__LONG32` is `long` and `WSAAPI` is `__stdcall`. Without the second group being
/// read as one more suffix, the declaration failed and the **recovery** swallowed the declarations after it: measured
/// on libuv 1.53.1, every file that includes `winsock2.h` lost the header's declarations from `WSAGetLastError` on —
/// three `undefined-name` findings, and the header's own summary went from **206 declarations to 809** once the group
/// was read (`docs/c-support.md` §7.1).
///
/// The other reading of the same tokens — `Widget w(g())`, a direct-initialisation whose argument is a call — is
/// untouched: its group comes straight after the declarator's name, with no parameter list in between.
#[test]
fn a_second_parameter_list_after_a_macro_type_is_one_declarator() {
    let source = "\
typedef unsigned __LONG32 (WSAAPI *LPFN_INET_ADDR)(const char *cp);
int after_the_typedef(void);
void f(void) {
    Widget w(g());
}
";
    let tree = common::parse_with_directives(source, ParserConfig::default().with_language(c11()));
    assert_eq!(tree.get_errors(), [], "{source} parses");
    let root = CppTranslationUnit::cast(tree.get_red_root()).expect("a translation unit");
    let declared: Vec<String> = root
        .syntax()
        .descendants()
        .filter_map(CppDeclaration::cast)
        .filter_map(|declaration| declaration.get_name_text())
        .collect();
    assert!(
        declared.iter().any(|name| name == "after_the_typedef"),
        "the declaration after the typedef is still a file-scope declaration: {declared:?}"
    );
}

/// **A parenthesised declarator whose inner declarator is a function** — `(*f())`.
///
/// This is what a macro standing for a variable produces: MinGW writes `#define environ (*__p__environ())`, so redis's
/// `extern char **environ;` is read as `extern char **(*__p__environ());`. `gcc -std=gnu11` accepts the shape; the
/// parser read the group as an *abstract* pointer-to-function type, whose reading wants a parameter list after the `)`
/// — there is none — and the declaration failed, taking the line after the includes with it (`sentinel.c:26`,
/// `server.c:2620`, two syntax errors; `docs/worklog.md`).
///
/// The other reading of the same tokens is `(*f)(int)`, a pointer to a function: there the group closes on `)` and the
/// parameter list belongs to the pointer, which is why the guard for this shape keys on the `(` **after** the name.
#[test]
fn a_parenthesised_function_declarator_parses() {
    let source = "\
extern char **(*p__environ(void));
char **(*f());
char **(*g(int));
int (*fp)(int);
int (*maker(int a))(int b);
void (*signal(int, void (*)(int)))(int);
int after_the_shapes(void);
";
    assert_eq!(errors_in(source, LanguageConfig::c()), Vec::<String>::new());
}

/// **The two C shapes a C project wrote that this grammar refused**, and both are correct C11:
///
/// ```c
/// sizeof (values) / sizeof (values)[0]     the array-count idiom: the index belongs *inside* the operand
/// const int values[static count]           C11 6.7.6.2's `[ type-qualifier-list? static? expr? ]`
/// ```
///
/// The first was read as `(sizeof (values)) [0]`, and the `[` had no rule left — `expected ), but get [`. The
/// second was read as a bound written `static count`, and the expression rule refused the keyword — `expected
/// primary expression`. Both are parse errors on correct C, which stops every rule in the file, so the failure is
/// not cosmetic.
#[test]
fn an_array_count_and_a_qualified_parameter_array_parse() {
    let sources: [(&str, &str); 6] = [
        (
            "the array-count idiom",
            "static int values[4]; unsigned long count(void) { return sizeof (values) / sizeof (values)[0]; }",
        ),
        (
            "a static bound",
            "int sum_all(unsigned long count, const int values[static count]) { return values[0]; }",
        ),
        (
            "a qualified static bound",
            "int take(const int values[static const 4]) { return values[0]; }",
        ),
        (
            "a restrict bound",
            "int take(int values[restrict 4]) { return values[0]; }",
        ),
        (
            "a sizeof of a type is still a type",
            "unsigned long size(void) { return sizeof (unsigned long); }",
        ),
        (
            "a sizeof of an index",
            "unsigned long size(int *values) { return sizeof (values[0]); }",
        ),
    ];
    for (name, source) in sources {
        let errors = errors_in(source, c11());
        assert!(errors.is_empty(), "{name}: {errors:?}\n{source}");
    }
}

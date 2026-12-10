use cpp_code_analysis::ascend;
use cpp_code_analysis::cuda;
use cpp_parser::CppSyntaxToken;
use cpp_parser::CppTokenKind;
use cpp_parser::is_keyword;
// The two vocabularies a reader hovers over and the analysis has no declaration for: the language's own keywords
// and Doxygen's commands. Neither is a name, so neither reaches `Session::definition` — and the popup a reader most
// obviously wants on `constexpr` is exactly the one that was empty.
//
// **The text lives in `locales/en.yml`**, which `rust-i18n` embeds at build time through `i18n!("./locales")` — the
// same mechanism the parser's own messages already use (`t!("expected primary expression")`). A translation is
// therefore a second file rather than a second code path, and a key that is missing falls back to the key itself,
// which is what tells [`known`] that there is nothing to say.

/// **What a keyword means**, when this server has something to say about it.
///
/// `None` for a token that is not a keyword, and for one whose key is absent from the table — the second is how a
/// keyword can be added to the lexer without a popup having to be written for it in the same change.
pub fn keyword_hover(token: &CppSyntaxToken) -> Option<String> {
    let kind = CppTokenKind::from(token.kind());
    if !is_keyword(kind) {
        return None;
    }

    // The **spelling**, not the kind's name: `bool` is a `BoolLiteral` in this lexer (`true`/`false` are the
    // literals), and a key derived from the variant would ask about a keyword called `boolliteral`.
    let word = token.text().to_ascii_lowercase();
    known(&format!("keyword.{word}"))
}

/// **What a Doxygen command does**, and what it takes — `@param name description`.
///
/// The name is without its introducer, which is how the doc grammar stores it (`@param` is a command node whose
/// name token is `param`). A command the table does not describe answers `None` rather than a sentence about it
/// being a command: the vocabulary is long, and a generic sentence would be noise on the eighty that are rare.
/// **What a C keyword *construct* means** — `_Static_assert`, `_Generic`, `typeof` — keyed by its spelling.
///
/// These are not keywords to the lexer: `_Static_assert` is an identifier (a contextual spelling, so a program may
/// have a variable called that in C89), and `typeof`/`typeof_unqual` are keywords only where the language allows
/// them. So the kind-based table above cannot answer for them, and a reader hovering `_Static_assert(...)` was told
/// nothing at all — the one place in C where the *construct* is the thing being read.
pub fn construct_hover(token: &CppSyntaxToken) -> Option<String> {
    // **An exact spelling, and only the constructs.** Lowercasing every identifier made `VOID` ask for
    // `keyword.void` and print the `void` keyword's card: C and C++ keywords are case-sensitive, so an identifier
    // that differs from one is a different name. The set is the C constructs whose spelling the lexer does not call
    // a keyword; a name outside it is somebody's identifier, not a construct.
    let key = match token.text() {
        "_Static_assert" => "keyword._static_assert",
        "_Generic" => "keyword._generic",
        "typeof" | "__typeof__" => "keyword.typeof",
        "typeof_unqual" => "keyword.typeof_unqual",
        _ => return None,
    };
    known(key)
}
pub fn command_hover(name: &str) -> Option<String> {
    known(&format!("command.{}", name.to_ascii_lowercase()))
}

/// **What a standard attribute means** — `[[maybe_unused]]`, `[[nodiscard]]`, `[[fallthrough]]`, …
///
/// An attribute is not a name in the program: it declares nothing, so neither `Session::definition` nor the scope walk
/// has an answer for it, and a hover on one produced the declaration's documentation — or nothing. Measured with
/// `inspect hover` on `test_cpp/src/attributes.cpp:37`, `[[maybe_unused]] int local = 3;`: `hover at 37:10: none`.
///
/// The text lives beside the keywords' in `locales/en.yml` for the same reason they do: this is a vocabulary, and a
/// vocabulary is a table a translator can edit.
///
/// `None` for a spelling the table does not describe, and for a **scoped** attribute (`[[gnu::always_inline]]`), whose
/// meaning belongs to a vendor's manual rather than to the standard — the caller passes the token's own text, so a
/// scope's name answers nothing.
pub fn attribute_hover(name: &str) -> Option<String> {
    known(&format!("attribute.{name}"))
}

/// **What a CUDA word means** — `None` unless the project is a CUDA project.
///
/// These are not keywords to this lexer (see `cpp_code_analysis::cuda`): `__global__` is a legal variable name in
/// C++, so the language server cannot answer about it from the token alone. What makes it a qualifier is the
/// project's family — `__CUDACC__`, an `nvcc` toolchain, or `[compile.cuda]` in `.cppls.toml` — and in a project that
/// is not CUDA the word is a name like any other, which the queries above have already tried.
///
/// The long text is the `cuda` section of the locale file; a word whose key is missing still gets the one-line
/// description the completion list shows, so a key added late is a thin popup rather than none.
pub fn cuda_hover(token: &CppSyntaxToken, cuda: bool) -> Option<String> {
    if !cuda {
        return None;
    }

    let word = cuda::word(token.text())?;
    Some(known(word.hover_key).unwrap_or_else(|| word.detail.to_string()))
}

/// **What an Ascend C word means** — `None` unless the project is an Ascend C project.
///
/// The same rule as [`cuda_hover`]: the lexer leaves `__aicore__` and `__gm__` as identifiers, and the project family
/// is what makes them reserved. The long text is the `ascend` section of the locale file; the table's one-line
/// description is the fallback, so a key added late is a thin popup rather than none.
pub fn ascend_hover(token: &CppSyntaxToken, ascend_c: bool) -> Option<String> {
    if !ascend_c {
        return None;
    }

    let word = ascend::word(token.text())?;
    Some(known(word.hover_key).unwrap_or_else(|| word.detail.to_string()))
}

/// One key, or `None` when the table has no entry for it.
///
/// `rust-i18n` answers a missing key with the key itself, so "the answer is the key" *is* the absence — checked
/// here once instead of at each caller.
fn known(key: &str) -> Option<String> {
    let text = t!(key);
    (!text.is_empty() && text != key).then(|| text.to_string())
}
#[cfg(test)]
mod tests {
    use super::*;
    use cpp_code_analysis::ascend;
    use cpp_code_analysis::cuda;
    use cpp_parser::CppParser;
    use cpp_parser::CppSyntaxToken;
    use cpp_parser::ParserConfig;
    use cpp_parser::ProjectLanguage;
    use cpp_parser::token_at;

    /// The token of the first occurrence of `needle` in a CUDA parse of `source`.
    fn token_of(source: &str, needle: &str, cuda: bool) -> CppSyntaxToken {
        let tree = CppParser::parse(
            source,
            ParserConfig::default().with_language_family(if cuda {
                ProjectLanguage::Cuda
            } else {
                ProjectLanguage::Cpp
            }),
        );
        let at = source.find(needle).expect("the fixture names it") + needle.len() / 2;
        token_at(&tree.get_red_root(), at).expect("a token at the offset")
    }

    /// **The three coroutine keywords have a popup in every locale, and the table answers for them.**
    ///
    /// `co_await`, `co_yield` and `co_return` are keywords to this lexer ([`cpp_parser::is_keyword`]), so the popup a
    /// reader gets on `constexpr` was the popup they were missing: measured on `test_cpp/coroutine.cpp`, hover on
    /// `co_return` and `co_yield` answered **nothing** while `co_await` answered its expression's type. The table is
    /// the locale file, so the fix is an entry per word per language — and a test that a word without one is loud.
    #[test]
    fn every_coroutine_keyword_has_its_popup_in_every_locale() {
        const EN: &str = include_str!("../../../locales/en.yml");
        const ZH: &str = include_str!("../../../locales/zh-CN.yml");

        for word in ["co_await", "co_yield", "co_return"] {
            for (name, source) in [("en", EN), ("zh-CN", ZH)] {
                let key = format!("{word}:");
                assert!(
                    source
                        .lines()
                        .any(|line| line.trim_start().starts_with(&key)),
                    "`{word}` has no entry in {name}.yml"
                );
            }
        }

        // …and the table is what the popup goes through, so a parsed token answers.
        let source = "int f() {\n    co_return 1;\n}\n";
        let token = token_of(source, "co_return", false);
        let text = keyword_hover(&token).expect("a keyword with an entry has a popup");
        assert!(
            text.contains("co_return"),
            "the popup names the word: {text}"
        );
    }
    /// **Every word in the table has a popup in every locale**, because a missing key is a popup that says only the
    /// one-line description — the failure this test exists to make loud.
    ///
    /// The check is on the **files**, not on `t!`: the current locale is one value for the process, and a test that
    /// switched it would race every other test that reads a message. Reading the two files as text is enough, because
    /// the keys under `cuda:` are flat — the assertion is that a line `  <key>:` exists.
    #[test]
    fn every_cuda_word_has_its_popup_in_every_locale() {
        const EN: &str = include_str!("../../../locales/en.yml");
        const ZH: &str = include_str!("../../../locales/zh-CN.yml");

        for word in cuda::words() {
            let leaf = word
                .hover_key
                .strip_prefix("cuda.")
                .expect("a key under the cuda section");
            let line = format!("{leaf}:");
            for (name, source) in [("en", EN), ("zh-CN", ZH)] {
                assert!(
                    source
                        .lines()
                        .any(|line_of| line_of.trim_start().starts_with(&line)),
                    "{} has no `{leaf}` entry in {name}.yml",
                    word.name
                );
            }
        }
    }

    /// **Every Ascend C word has a popup in every locale**, and the family switch is what makes it answer.
    #[test]
    fn every_ascend_word_has_its_popup_in_every_locale() {
        const EN: &str = include_str!("../../../locales/en.yml");
        const ZH: &str = include_str!("../../../locales/zh-CN.yml");

        for word in ascend::words() {
            let leaf = word
                .hover_key
                .strip_prefix("ascend.")
                .expect("a key under the ascend section");
            let line = format!("{leaf}:");
            for (name, source) in [("en", EN), ("zh-CN", ZH)] {
                assert!(
                    source
                        .lines()
                        .any(|line_of| line_of.trim_start().starts_with(&line)),
                    "{} has no `{leaf}` entry in {name}.yml",
                    word.name
                );
            }
        }

        let source = "__global__ __aicore__ void kernel(__gm__ float *out) { }\n";
        let tree = CppParser::parse(
            source,
            ParserConfig::default().with_language_family(ProjectLanguage::AscendC),
        );
        let at = source.find("__aicore__").expect("the fixture") + 2;
        let token = token_at(&tree.get_red_root(), at).expect("a token");
        let text = ascend_hover(&token, true).expect("an Ascend C project has an answer");
        assert!(text.contains("__aicore__"), "the popup names it: {text}");
        assert!(text.contains("AI Core"), "and says what it is: {text}");
        assert!(
            ascend_hover(&token, false).is_none(),
            "the same token outside the family is an ordinary name"
        );
    }

    /// **A CUDA word has a popup only in a CUDA project**, and the popup names the word it describes.
    ///
    /// The family is the switch, not the token: `__global__` is an identifier, so a file read as C++ gets the ordinary
    /// answers (nothing at all for a word that declares nothing), which is what a project that has never seen `nvcc`
    /// should get.
    #[test]
    fn a_qualifier_is_answered_only_where_it_is_a_qualifier() {
        let source = "__global__ void kernel() { }\n";
        let as_cuda = token_of(source, "__global__", true);
        let text = cuda_hover(&as_cuda, true).expect("a CUDA project has an answer");
        assert!(
            text.contains("__global__"),
            "the popup names the word: {text}"
        );
        assert!(text.contains("kernel"), "and says what it is: {text}");

        assert!(
            cuda_hover(&as_cuda, false).is_none(),
            "the same token in a project that is not CUDA is just a name"
        );
    }

    /// **A built-in variable and a vector type are answered too** — `threadIdx` even when no toolkit is installed,
    /// which is the state of a machine without CUDA: nothing declares it, and the reader still deserves an answer.
    #[test]
    fn the_toolkits_own_names_are_answered() {
        let source = "void f() { unsigned i = threadIdx.x; float4 v; }\n";
        let builtin = token_of(source, "threadIdx", true);
        let text = cuda_hover(&builtin, true).expect("`threadIdx` has an answer");
        assert!(text.contains("threadIdx"), "{text}");

        let vector = token_of(source, "float4", true);
        let text = cuda_hover(&vector, true).expect("`float4` has an answer");
        assert!(text.contains("float4"), "{text}");

        // A name that is not CUDA's vocabulary is not answered, and neither is a spelling with different case.
        let other = token_of("void f() { int value = 1; }\n", "value", true);
        assert!(cuda_hover(&other, true).is_none());
        let mistyped = token_of("void f() { int ThreadIdx = 1; }\n", "ThreadIdx", true);
        assert!(cuda_hover(&mistyped, true).is_none(), "case matters");
    }

    /// **A standard attribute has a card**, and a scoped one does not: `[[gnu::always_inline]]`'s meaning is a
    /// vendor's, and the table is the standard's.
    #[test]
    fn a_standard_attribute_is_answered() {
        let card = attribute_hover("maybe_unused").expect("`[[maybe_unused]]` has an answer");
        assert!(card.contains("maybe_unused"), "{card}");
        assert!(card.contains("C++17"), "the standard it comes from: {card}");

        assert!(
            attribute_hover("always_inline").is_none(),
            "a vendor's attribute is not the standard's vocabulary"
        );
        assert!(
            attribute_hover("gnu").is_none(),
            "the scope's own name is not an attribute"
        );
    }
}

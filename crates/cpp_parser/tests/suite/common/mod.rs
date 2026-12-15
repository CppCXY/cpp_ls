//! **The one check every per-standard syntax test uses.**
//!
//! The parser is lossless and recovers from errors, so "it parses" is not "it understands" — but a construct that
//! produces a **parse error** is a construct whose text the analysis cannot rely on, and that is the first question to
//! ask of any standard or vendor extension. Each test file states its own table and calls this; a failure reports
//! **every** construct it failed rather than the first, so one run says how far behind the grammar is in one number.

use cpp_parser::{
    CppParseError, CppParser, CppSyntaxTree, CppTokenData, CppTokenKind, EventStreamAudit,
    MarkEvent, ParserConfig, lex,
};

/// The directives are not grammar, and the parser no longer hides them: these fixtures still write raw source with
/// `#include`/`#define`, so the test layer blanks their bytes before parsing. Offsets stay the same.
fn masked(text: &str, config: &ParserConfig<'_>) -> String {
    let (tokens, _) = lex(text, &config.lexer_config());
    let mut bytes = text.as_bytes().to_vec();
    let mut in_a_directive = false;
    for token in tokens {
        let range = token.range.start_offset..token.range.end_offset();
        if in_a_directive {
            if token.kind == CppTokenKind::Newline {
                in_a_directive = false;
            } else {
                for byte in &mut bytes[range] {
                    if *byte != b'\n' {
                        *byte = b' ';
                    }
                }
            }
            continue;
        }
        if token.kind == CppTokenKind::Hash {
            in_a_directive = true;
            for byte in &mut bytes[range] {
                if *byte != b'\n' {
                    *byte = b' ';
                }
            }
        }
    }
    String::from_utf8(bytes).expect("masking only writes ASCII whitespace")
}

fn without_directives(tokens: Vec<CppTokenData>) -> Vec<CppTokenData> {
    let mut out = Vec::with_capacity(tokens.len());
    let mut in_a_directive = false;
    for token in tokens {
        if in_a_directive {
            if token.kind == CppTokenKind::Newline {
                in_a_directive = false;
                out.push(token);
            } else {
                out.push(CppTokenData::new(CppTokenKind::Whitespace, token.range));
            }
            continue;
        }
        if token.kind == CppTokenKind::Hash {
            in_a_directive = true;
            out.push(CppTokenData::new(CppTokenKind::Whitespace, token.range));
            continue;
        }
        out.push(token);
    }
    out
}

#[allow(dead_code)]
pub fn parse_with_directives<'a>(text: &'a str, config: ParserConfig<'a>) -> CppSyntaxTree {
    let (tokens, _) = lex(text, &config.lexer_config());
    CppParser::parse_owned_tokens(text, without_directives(tokens), config)
}

#[allow(dead_code)]
pub fn parse_with_audit_directives<'a>(
    text: &'a str,
    config: ParserConfig<'a>,
) -> (CppSyntaxTree, EventStreamAudit) {
    let (tokens, _) = lex(text, &config.lexer_config());
    CppParser::parse_owned_tokens_with_audit(text, without_directives(tokens), config)
}

#[allow(dead_code)]
pub fn errors_with_directives<'a>(text: &'a str, config: ParserConfig<'a>) -> Vec<CppParseError> {
    let (tokens, mut errors) = lex(text, &config.lexer_config());
    let tree = CppParser::parse_owned_tokens(text, without_directives(tokens), config);
    errors.extend_from_slice(tree.get_errors());
    errors
}

#[allow(dead_code)]
pub fn parse_with_events_directives<'a>(
    text: &'a str,
    config: ParserConfig<'a>,
) -> (CppSyntaxTree, Vec<MarkEvent>) {
    let source = masked(text, &config);
    CppParser::parse_with_events(&source, config)
}

/// Parse each `(name, source)` pair and fail with the whole list of those that produced an error.
// Every test binary that includes `mod common;` gets this function, and not all of them call it — the ones that
// only parse one file, for instance — so the dead-code lint is answered here rather than by deleting a helper half
// the binaries use.
#[allow(dead_code)]
pub fn assert_all_parse(standard: &str, constructs: &[(&str, &str)]) {
    let mut failed: Vec<(&str, String)> = Vec::new();
    for (name, source) in constructs {
        let tree = parse_with_directives(source, ParserConfig::default());
        let errors = tree.get_errors();
        if !errors.is_empty() {
            failed.push((name, format!("{errors:?}")));
        }
    }
    assert!(
        failed.is_empty(),
        "{standard}: {} of {} construct(s) do not parse:\n{}",
        failed.len(),
        constructs.len(),
        failed
            .iter()
            .map(|(name, errors)| format!("  {name}: {errors}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

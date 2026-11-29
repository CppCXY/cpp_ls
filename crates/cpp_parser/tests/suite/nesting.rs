//! **A pathological nesting is a report, not a crash.**
//!
//! The report this file answers: a language server died with `STATUS_STACK_OVERFLOW` on a tokio worker, whose stack is
//! 2 MiB. The parser is a recursive descent and brackets are recursion, so a file that writes fifty thousand `(` in one
//! initialiser is a legal token stream that took the process down with it — no diagnostic, no answer, just a dead
//! server. [`CppParser::MAX_RECURSION_DEPTH`] is the bound: past it the rule reports and consumes a token, so the file
//! is a file with an error in it.
//!
//! The two assertions are deliberately separate: the deep case must be **reported** (a silent wrong tree would be worse
//! than the crash), and an ordinary nesting must stay **unreported** (a budget that fires on real code is a false
//! positive in every file).

use cpp_parser::{CppParser, ParserConfig};

/// **Fifty thousand parentheses on a 2 MiB stack** — the shape that overflowed, produced on the thread size a language
/// server's worker has.
#[test]
fn fifty_thousand_parentheses_are_reported_not_fatal() {
    let parsed = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let source = format!("int x = {}1{};\n", "(".repeat(50_000), ")".repeat(50_000));
            let tree = CppParser::parse(&source, ParserConfig::default());
            (tree.get_tokens().len(), tree.get_errors().len())
        })
        .expect("a thread with the worker's stack")
        .join();
    let (tokens, errors) = parsed.expect("the parse returns rather than overflowing the stack");
    assert!(tokens > 0, "the token stream is still read");
    assert!(
        errors > 0,
        "the depth is reported: a silent wrong tree would be worse than the crash"
    );
}

/// **A nesting a person writes is not reported.** Thirty levels is past anything hand-written and well inside the
/// budget; the assertion is that the budget is invisible to it.
#[test]
fn ordinary_nesting_is_not_reported() {
    let source = format!("int x = {}1{};\n", "(".repeat(30), ")".repeat(30));
    let tree = CppParser::parse(&source, ParserConfig::default());
    assert!(tree.get_errors().is_empty(), "{:?}", tree.get_errors());
}

/// **A run of opening parentheses with nothing to close them** — the other shape of the same input, and the one that
/// exercises the refusal on every token instead of once: the budget is spent, one `(` is consumed, the depth unwinds,
/// and the unit loop starts again. It must still terminate.
#[test]
fn fifty_thousand_unclosed_parentheses_terminate() {
    let parsed = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let source = format!("int x = {};\n", "(".repeat(50_000));
            let tree = CppParser::parse(&source, ParserConfig::default());
            (tree.get_tokens().len(), tree.get_errors().len())
        })
        .expect("a thread with the worker's stack")
        .join();
    let (tokens, errors) = parsed.expect("the parse returns rather than overflowing the stack");
    assert!(tokens > 0, "the token stream is still read");
    assert!(errors > 0, "the depth is reported");
}

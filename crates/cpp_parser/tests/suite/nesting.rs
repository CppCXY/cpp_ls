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

use cpp_parser::ParserConfig;

/// **Fifty thousand parentheses on a 2 MiB stack** — the shape that overflowed, produced on the thread size a language
/// server's worker has.
#[test]
fn fifty_thousand_parentheses_are_reported_not_fatal() {
    let parsed = std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| {
            let source = format!("int x = {}1{};\n", "(".repeat(50_000), ")".repeat(50_000));
            let tree = crate::common::parse_with_directives(&source, ParserConfig::default());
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
    let tree = crate::common::parse_with_directives(&source, ParserConfig::default());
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
            let tree = crate::common::parse_with_directives(&source, ParserConfig::default());
            (tree.get_tokens().len(), tree.get_errors().len())
        })
        .expect("a thread with the worker's stack")
        .join();
    let (tokens, errors) = parsed.expect("the parse returns rather than overflowing the stack");
    assert!(tokens > 0, "the token stream is still read");
    assert!(errors > 0, "the depth is reported");
}

/// **A failed statement does not become the parent of the next one.**
///
/// The recovery for an expression that never started, and for one whose `;` is missing, used to *detach* the statement's
/// node: no `NodeEnd`, so the tree builder balanced it at the end of the stream and every statement written after it
/// became a **child**. One failure per line therefore added one level of depth per line — measured on
/// `libcxxabi/test/DemangleTestCases.inc`, 30 177 lines of `{"…", "…"},` (an array initialiser fragment somebody parses
/// as a file), whose tree was **29 928 deep** and whose scope walk overflowed a 16 MiB stack.
///
/// The depth is computed here without recursion, because recursion over the tree is exactly what was under test.
#[test]
fn a_failed_statement_does_not_nest_the_next_one() {
    let source: String = (0..500)
        .map(|index| format!("{{\"a{index}\", \"b{index}\"}},\n"))
        .collect();
    let tree = crate::common::parse_with_directives(&source, ParserConfig::default());

    let mut deepest = 0usize;
    let mut pending = vec![(tree.get_red_root(), 0usize)];
    while let Some((node, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        for child in node.children() {
            pending.push((child, depth + 1));
        }
    }
    assert!(
        deepest < 32,
        "500 failed statements must not make a 500-deep tree: deepest={deepest}"
    );
    assert!(
        !tree.get_errors().is_empty(),
        "the statements still fail — a flat tree is not a silent acceptance"
    );
}

/// **The same shape for a declaration missing its `;`** — the recovery path is a different one, and a file being typed
/// meets it on every line.
#[test]
fn consecutive_declarations_missing_their_semicolon_do_not_nest() {
    let source: String = (0..500).map(|index| format!("int a{index}\n")).collect();
    let tree = crate::common::parse_with_directives(&source, ParserConfig::default());

    let mut deepest = 0usize;
    let mut pending = vec![(tree.get_red_root(), 0usize)];
    while let Some((node, depth)) = pending.pop() {
        deepest = deepest.max(depth);
        for child in node.children() {
            pending.push((child, depth + 1));
        }
    }
    assert!(
        deepest < 32,
        "500 declarations missing their `;` must not make a 500-deep tree: deepest={deepest}"
    );
}

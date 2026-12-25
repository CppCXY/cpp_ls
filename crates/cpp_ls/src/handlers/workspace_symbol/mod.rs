//! # `workspace/symbol` — the project's declarations, by name
//!
//! The first query here that is **not** about one file: [`ProjectIndex::symbols_matching`] searches every
//! declaration the index holds, in both readings, without the visibility walk — a symbol search is about the
//! project, so a class in a header nothing includes is still a symbol.
//!
//! # The match, which is the whole feature
//!
//! A **bare word** is matched against a declaration's *name* (exact, then prefix, then anywhere in it), and a
//! **qualified query** against the *tail* of its qualified name (`Widget::si` finds `ns::Widget::size`, and
//! `ns::widget` does not drag that member in). The index owns the rule and documents it; this layer passes the
//! query through and turns what comes back into the protocol's shape.
//!
//! # Why this refuses while the index has work, and `references` too
//!
//! Both answer a question about the **whole project**, and the revision of the protocol this crate builds against
//! gives neither response a way to say "and there may be more" — no `isIncomplete`, which a completion list has and
//! these do not. An answer assembled from a partially read index is therefore not a smaller truth but a false one:
//! "no symbol by that name" is a conclusion the user acts on.
//!
//! # The cap is *not* a refusal
//!
//! A search may return fewer symbols than match, and that is the ordinary shape of a symbol box: the user narrows
//! the query, and every editor's search truncates. The two are different claims — "these are all the uses of this
//! name" is a statement about the project, "here are 500 matches" is an answer to a query — and this module is
//! where the difference is decided.

use cpp_code_analysis::FileProvider;
use cpp_code_analysis::Session;
use lsp_types::{
    ClientCapabilities, Location, OneOf, ServerCapabilities, WorkspaceSymbol,
    WorkspaceSymbolParams, WorkspaceSymbolResponse,
};
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{
    RequestOutcome, ServerContextSnapshot, snapshot_database_query, snapshot_query,
};
use crate::util::{path_to_uri, position_in_file, symbol_kind};

/// How many symbols one search answers with.
///
/// Far past what a client shows at once and far short of what a match-everything query would produce: the cap
/// exists so that a search for two letters cannot walk a ten-thousand-file index into one response.
const SYMBOL_LIMIT: usize = 512;

pub async fn on_workspace_symbol(
    context: ServerContextSnapshot,
    params: WorkspaceSymbolParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<WorkspaceSymbolResponse> {
    let query = params.query;

    let snapshot_query_text = query.clone();
    let snapshot_answer = snapshot_database_query(
        context.analysis(),
        cancel_token.clone(),
        move |snapshot| {
            let mut found = snapshot.symbols_matching(&snapshot_query_text, SYMBOL_LIMIT + 1)?;
            if found.len() > SYMBOL_LIMIT {
                found.truncate(SYMBOL_LIMIT);
                log::info!(
                    "`{snapshot_query_text}` matches more than {SYMBOL_LIMIT} symbols; the client was given the first ones"
                );
            }
            let mut symbols = Vec::new();
            for symbol in found {
                let held = snapshot.file(snapshot.file_id_for_path(&symbol.file)?)?;
                let (Some(uri), Some(start), Some(end)) = (
                    path_to_uri(&symbol.file),
                    position_in_file(&held, symbol.fact.name_range.start_offset),
                    position_in_file(&held, symbol.fact.name_range.end_offset()),
                ) else {
                    return None;
                };
                symbols.push(WorkspaceSymbol {
                    name: symbol.fact.name.to_string(),
                    kind: symbol_kind(symbol.fact.kind),
                    tags: None,
                    container_name: symbol.fact.scope.clone().map(|scope| scope.to_string()),
                    location: OneOf::Left(Location {
                        uri,
                        range: lsp_types::Range::new(start, end),
                    }),
                    data: None,
                });
            }
            Some(WorkspaceSymbolResponse::Nested(symbols))
        },
    )
    .await;
    match snapshot_answer {
        RequestOutcome::Ready(answer) => return RequestOutcome::Ready(answer),
        RequestOutcome::Cancelled(source) => return RequestOutcome::Cancelled(source),
        RequestOutcome::Missing | RequestOutcome::Failed { .. } => {}
    }

    // No `prepare`: the session index is what the search reads, and a file nobody has read is not in it — reading
    // one file into the VFS would not change the answer.
    snapshot_query(context.analysis(), cancel_token, move |session| {
        symbols(session, &query).map(WorkspaceSymbolResponse::Nested)
    })
    .await
}

/// The symbols matching `query`, or `None` when the index is not in a state to answer at all.
///
/// A plain function, so that a test can search without a client and a `params` value — and so that the *guard* is
/// testable where it is decided rather than through a timeout.
pub fn symbols<F: FileProvider + Clone>(
    session: &Session<F>,
    query: &str,
) -> Option<Vec<WorkspaceSymbol>> {
    // **Answered from what is indexed.** Same reasoning as `references`: a search over an index that is still filling
    // is what the reader asked for, and refusing for a project's first minute makes the command look broken. The count
    // is logged so a thin answer is explainable rather than mysterious.
    if session.pending() > 0 {
        log::info!(
            "a symbol search while {} file(s) are still queued: declarations in those files are not in this answer",
            session.pending()
        );
    }

    // One more than the cap, so that "the answer was truncated" is knowable rather than inferred from a length that
    // happens to equal it.
    let mut found = session.index().symbols_matching(query, SYMBOL_LIMIT + 1);
    if found.len() > SYMBOL_LIMIT {
        found.truncate(SYMBOL_LIMIT);
        log::info!(
            "`{query}` matches more than {SYMBOL_LIMIT} symbols; the client was given the first ones"
        );
    }

    let mut symbols = Vec::new();

    for symbol in found {
        // The declaring file's own line index, the same pair `definition` answers with: a symbol in a header nobody
        // opened is a symbol in a header this session holds.
        let Some(held) = session
            .file_id(&symbol.file)
            .and_then(|id| session.file(id))
        else {
            log::warn!(
                "no symbol search: {} is not held, so its symbols cannot be placed",
                symbol.file.display()
            );
            return None;
        };
        let (Some(uri), Some(start), Some(end)) = (
            path_to_uri(&symbol.file),
            position_in_file(held, symbol.fact.name_range.start_offset),
            position_in_file(held, symbol.fact.name_range.end_offset()),
        ) else {
            return None;
        };

        symbols.push(WorkspaceSymbol {
            name: symbol.fact.name.to_string(),
            kind: symbol_kind(symbol.fact.kind),
            tags: None,
            // What a client shows as the qualifier: the scope the declaration was written in.
            container_name: symbol.fact.scope.clone().map(|scope| scope.to_string()),
            location: OneOf::Left(Location {
                uri,
                range: lsp_types::Range::new(start, end),
            }),
            data: None,
        });
    }

    Some(symbols)
}

pub struct WorkspaceSymbolCapabilities;

impl RegisterCapabilities for WorkspaceSymbolCapabilities {
    fn register_capabilities(server_capabilities: &mut ServerCapabilities, _: &ClientCapabilities) {
        server_capabilities.workspace_symbol_provider = Some(OneOf::Left(true));
    }
}

#[cfg(test)]
mod tests {
    use super::symbols;
    use cpp_code_analysis::{
        CompilerConfig, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
    };
    use std::path::PathBuf;

    const WIDGET_H: &str = "namespace ns {\nstruct Widget { int size; };\n}\n";

    /// **A search is answered while the index has work, and complete once it has none**, deterministically.
    ///
    /// The state is built rather than waited for — a project list with the file queued and nothing read — and the answer
    /// is what the index can see, which here is nothing yet: an **empty list**, not `null`. The earlier version refused,
    /// reasoning that the response has no "and there may be more" and a partial search is a false answer; the cost was a
    /// search during a project's first minute looking like a command that does not work. The second half is the same
    /// call once the queue is empty, which is what makes the first half a statement about timing.
    ///
    /// The protocol's response has no "and there may be more", so a partial search is a false
    /// answer rather than a smaller one.
    ///
    /// The state is built rather than waited for — a project list with the file queued and nothing read — and the
    /// second half is the same call once the queue is empty, which is what makes the first half about timing rather
    /// than about a search that never works.
    #[test]
    fn a_symbol_search_is_answered_while_the_index_has_work_and_complete_after() {
        let files = MemoryFiles::new().with_file("/p/widget.h", WIDGET_H);
        let providers = SessionFiles::new(OpenDocuments::new(), files);
        let mut session = Session::with_config(
            "/p",
            providers,
            WatchFilter::new("/p"),
            CompilerConfig::default(),
        );

        session.add_project_files([PathBuf::from("/p/widget.h")]);
        assert!(
            session.pending() > 0,
            "the fixture is the state this test is about"
        );
        assert!(
            symbols(&session, "Widget").is_some_and(|found| found.is_empty()),
            "a list of what the index has — empty here, because nothing has been read — rather than `null`"
        );

        session.index_everything();
        let found = symbols(&session, "widget").expect("the index is complete now");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "Widget");
        assert_eq!(
            found[0].container_name.as_deref(),
            Some("ns"),
            "the qualification travels, because a client shows it"
        );
    }
}

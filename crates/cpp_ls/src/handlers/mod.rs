//! # LSP handlers — one module per capability
//!
//! Every module here has the same two jobs:
//!
//! ```text
//! 1. a handler function with the signature the dispatch table calls:
//!      request:      async fn(ServerContextSnapshot, Params, CancellationToken) -> RequestOutcome<Result>
//!      notification: async fn(ServerContextSnapshot, Params) -> Option<()>
//! 2. a `RegisterCapabilities` implementation, which is what the server advertises in `initialize`
//! ```
//!
//! Both are wired in two places and nowhere else: [`request_handler`] / [`notification_handler`] for the
//! dispatch, and the `capabilities!` table at the bottom of this file for what the client is told. A module
//! that is in one and not the other is a handler the client will never call (or a capability with no
//! implementation), so **the two lists are read together**
//!
//! The table below is deliberately short: it is the set of capabilities this server answers *today*. Adding
//! one is three edits — the module, the dispatch row, the capability row — and the modules that were removed
//! from the Lua skeleton (`semantic_token`, `signature_help`, …) come back the same way: `completion`,
//! `document_symbol`, `folding_range`, `references`, `rename`, `selection_range`, `workspace_symbol` and
//! `inlay_hint` all came back that way.

/// **Is this request a refresh that an edit already made pointless?**
///
/// A client asks for these after **every** keystroke — semantic tokens, inlay hints, code lenses, document symbols,
/// a pull diagnostic — and an answer computed for text that has moved on is read by nobody: the next keystroke asks
/// again. So they may be cancelled by a newer change ([`crate::context::ServerContext::task`]), and they must be,
/// because otherwise they queue ahead of completion: measured with an editor's six-requests-per-keystroke mix, a
/// completion took **3 s** and its list was about text three seconds old.
///
/// Everything not named here is an interactive question (`completion`, `hover`, `signatureHelp`, `definition`,
/// `codeAction`, …) and is answered from whatever the barrier applied.
pub fn a_newer_change_cancels(method: &str) -> bool {
    matches!(
        method,
        "textDocument/semanticTokens/full"
            | "textDocument/semanticTokens/full/delta"
            | "textDocument/semanticTokens/range"
            | "textDocument/inlayHint"
            | "textDocument/codeLens"
            | "textDocument/documentSymbol"
            | "textDocument/diagnostic"
    )
}

/// **The document an extension method names**, in either shape a client sends.
///
/// LSP's [`TextDocumentIdentifier`](lsp_types::TextDocumentIdentifier) is `{ "uri": … }`, and that is what clangd's
/// `textDocument/switchSourceHeader` documents. A VS Code client sends the LSP-shaped `{ "textDocument": { "uri": … } }`
/// — the shape every other text-document request uses — and the first version of the source/header handler answered
/// `missing field 'uri'`, measured in the extension's log. A method that is an extension has no schema to appeal to, so
/// both are accepted: the field name is not worth telling a client it is too old.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DocumentOrUri {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_document: Option<lsp_types::TextDocumentIdentifier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uri: Option<lsp_types::Uri>,
}

impl DocumentOrUri {
    /// The document the request names, whichever field carried it.
    pub fn the_uri(&self) -> Option<&lsp_types::Uri> {
        self.text_document
            .as_ref()
            .map(|document| &document.uri)
            .or(self.uri.as_ref())
    }
}

pub mod call_hierarchy;
mod code_action;
mod code_lens;
mod completion;
mod configuration;
mod definition;
pub mod diagnostic;
mod document_highlight;
mod document_link;
mod document_symbol;
mod file_context;
mod folding_range;
mod format;
/// **Public because the choice of formatter is worth testing from outside**: which program a configuration names,
/// and what the command line for it is, are questions a test answers without a server — see
/// `tests/formatter_choice.rs`.
pub mod formatting;
pub mod hover;
pub mod implementation;
pub mod inactive_regions;
mod initialized;
mod inlay_hint;
mod memory_report;
mod notification_handler;
pub mod references;
mod rename;
mod request_handler;
mod response_handler;
mod selection_range;
mod semantic_token;
mod signature_help;
mod switch_header_context;
mod switch_source_header;
mod text_document;
mod type_definition;
pub mod type_hierarchy;
mod workspace_symbol;

use crate::context::ServerContextSnapshot;
pub use configuration::{apply_the_clients_configuration, the_clients_configuration};
pub use initialized::{ClientConfig, initialized_handler, start_analysis};
use lsp_types::{ClientCapabilities, ServerCapabilities};
pub use notification_handler::on_notification_handler;
pub use request_handler::on_request_handler;
pub use response_handler::on_response_handler;
pub use text_document::register_files_watch;
pub use text_document::{
    process_did_change_text_document, process_did_change_watched_files, process_did_close_document,
    process_did_open_text_document, process_did_save_text_document, process_reconcile,
};

/// **The module interface units this file imports, read in** — the half of "read the file in first" that a project
/// scan cannot do.
///
/// `import mathlib;` reaches a file because the project indexed it. `import std;` (C++23) does not: MSVC ships the
/// source of `std` as `<VC>/Tools/MSVC/<version>/modules/std.ixx`, **outside the project**, so until something reads
/// that file there is no summary of it anywhere and every `std::` name in a file that imports it answers nothing —
/// silently, which is the failure mode this server keeps having to remove. [`Analysis::prepare`] handles the other
/// half (the file the request is about); this is the half that lives outside the workspace.
///
/// # When it is called, and why the order matters
///
/// **After** the file's summary is current — `prepare` is not enough, because an edit drops a file's summary and the
/// pump rebuilds it later, and a file with no summary has no imports to read. A handler that has an edit waiting calls
/// [`Session::catch_up`] first for exactly that reason, and passing `caught_up` says so rather than leaving a reader
/// to work out whether this call belongs before or after it.
///
/// # What it costs
///
/// Measured on the module fixture: **6 151 ms the first time on a machine** (401 files — the whole standard library,
/// which is what `std.ixx` includes) and **547.7 ms** once the summaries are on disk. Asking a second time reads
/// nothing in and takes **0.004 ms**, so the cost is per session-machine pair rather than per keystroke. A handler
/// that answers a name query is the right place to pay it and the pump is not: nobody should pay for the standard
/// library who is not asking a question about it.
///
/// [`Analysis::prepare`]: crate::context::AnalysisState::prepare
/// [`Session::catch_up`]: cpp_code_analysis::Session::catch_up
pub async fn read_the_modules(
    context: &ServerContextSnapshot,
    path: &std::path::Path,
    caught_up: bool,
) {
    if !caught_up {
        // A request no longer catches the file up; the update queue's writer owns the index impact. The parameter
        // stays in the signature for the callers that still name it while the queue refactor lands.
    }

    // **Nothing to read, so no lock to take.** Both halves of this call are conditional and both are asked here
    // first: the summary is current (`caught_up` says the caller already did it, `needs_catching_up` asks the
    // session), and no module in view is one the index cannot point at a file for — which is the ordinary answer for
    // a file that imports nothing, and the answer for every call after the first on a file that does.
    //
    // The check is a **read**, and a read does not wait for the pump's parse; the write would. Measured over the
    // wire on the latency fixture, this call was the last **151–1648 ms** of a completion's wait once the same
    // shortcut was in place for `prepare` and `catch_up`.
    let nothing_to_read = context
        .analysis()
        .with_snapshot(|session| {
            !session.needs_catching_up(path)
                && !session.imports_a_module_that_is_not_read(path)
                && !session.a_module_unit_is_waiting_for_its_program()
        })
        .unwrap_or(false);
    if nothing_to_read {
        return;
    }

    let read = path.to_path_buf();

    // **A request queues the module work; it does not drain the index for it.**
    //
    // This closure used to do three things: catch the file up (a parse, milliseconds), queue the interface unit the
    // file imports, and then **drain the whole index queue** — `while session.pending() > 0 { session.advance(256) }`,
    // up to four hundred rounds, then up to sixteen module units, three times over. Measured on the first hover of a
    // session: **1 468 ms** of a 1 862 ms request, spent indexing the project under the write lock, for a `.cpp` that
    // imports no module at all.
    //
    // What a request owes the answer is the part that makes the *reading* current — `catch_up` — and the queueing.
    // The draining is the pump's (`handlers::initialized`'s slice reads the module units the queue names), which is
    // the same split as the second pass: requests ask, the background pays.
    context
        .analysis()
        .update_session("a request queued the modules", move |session| {
            session.queue_the_modules_a_file_imports(&read)
        })
        .await;

    // The pump is what reads them; it is told there is work.
    context.analysis().wake();
}

/// What a module has to answer to be advertised in `initialize`.
///
/// One trait rather than a match over method names, because the *decision* belongs to the module that knows
/// what it can do, and the client's own capabilities are half of that decision — a client that cannot show a
/// popup at all is one a hover provider does not have to be announced to, and the flag that says so is read by
/// the module that would have to honour it rather than by a table here.
pub trait RegisterCapabilities {
    fn register_capabilities(
        server_capabilities: &mut ServerCapabilities,
        client_capabilities: &ClientCapabilities,
    );
}

macro_rules! capabilities {
    // module name => capability type mapping
    (modules: {
        $($module:ident => $capability:ident),* $(,)?
    }) => {
        pub fn server_capabilities(client_capabilities: &ClientCapabilities) -> ServerCapabilities {
            let mut server_capabilities = ServerCapabilities::default();

            $(
                $module::$capability::register_capabilities(&mut server_capabilities, client_capabilities);
            )*

            server_capabilities
        }
    };
}

capabilities!(modules: {
    // The document lifecycle is not optional: without it no request ever has a file to answer about.
    text_document => TextDocumentCapabilities,
    // The capabilities the C++ analysis can already answer, or is being built to answer first.
    definition => DefinitionCapabilities,
    hover => HoverCapabilities,
    call_hierarchy => CallHierarchyCapabilities,
    code_action => CodeActionCapabilities,
    code_lens => CodeLensCapabilities,
    completion => CompletionCapabilities,
    document_highlight => DocumentHighlightCapabilities,
    file_context => FileContextCapabilities,
    document_link => DocumentLinkCapabilities,
    document_symbol => DocumentSymbolCapabilities,
    formatting => FormattingCapabilities,
    folding_range => FoldingRangeCapabilities,
    implementation => ImplementationCapabilities,
    type_hierarchy => TypeHierarchyCapabilities,
    type_definition => TypeDefinitionCapabilities,
    inlay_hint => InlayHintCapabilities,
    references => ReferencesCapabilities,
    rename => RenameCapabilities,
    selection_range => SelectionRangeCapabilities,
signature_help => SignatureHelpCapabilities,
semantic_token => SemanticTokenCapabilities,
    switch_header_context => SwitchHeaderContextCapabilities,
    switch_source_header => SwitchSourceHeaderCapabilities,
    workspace_symbol => WorkspaceSymbolCapabilities,
    diagnostic => DiagnosticCapabilities,
    configuration => ConfigurationCapabilities,
});

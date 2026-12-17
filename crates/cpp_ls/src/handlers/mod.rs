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
mod module_command;
mod module_scaffold;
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
    module_command => ModuleCommandCapabilities,
    workspace_symbol => WorkspaceSymbolCapabilities,
    diagnostic => DiagnosticCapabilities,
    configuration => ConfigurationCapabilities,
});

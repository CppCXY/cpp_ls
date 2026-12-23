//! # Request dispatch — method name to handler
//!
//! One typed dispatcher and one routing table. The dispatcher ([`dispatch_request`]) performs the same steps for
//! every request:
//!
//! ```text
//! 1. match the method string against <Req>::METHOD      (the client's spelling, not a string literal here)
//! 2. extract::<Req::Params>()                           (invalid parameters receive `InvalidParams`)
//! 3. context.snapshot()                                 (a handle to the services, cloned per request)
//! 4. record a notification-sequence barrier
//! 5. context.task(id, |cancel_token| handler(…))         (spawned, so the message loop keeps reading; the
//!                                                        token is what `$/cancelRequest` cancels)
//! ```
//!
//! The routing table only names the request type and the handler. A small macro expands each row into a call to
//! the dispatcher; the barrier, cancellation, supersede, timing and logging pipeline lives in
//! [`dispatch_request`] once rather than being copied into the expansion of every row.
//!
//! **A handler never touches the connection.** It returns `RequestOutcome<T>` and `ServerContext::task` turns
//! that into the response — `Ready` → result, `Missing` → `null`, `Cancelled` → the cancel error, a panic →
//! an internal error. That is why every row below looks the same and why adding one is a one-line edit.
//!
//! # Why a request waits for the notification queue before its handler runs
//!
//! Because the queue is invisible to the *client*, and it must be invisible to the request too. The handlers only
//! enqueue (so the loop reading from the client never waits for a parse), which left one hole: a `didChange`
//! followed immediately by a completion was served **before** the change had been applied, so the analysis held
//! older text, the cursor's position fell past the end of that text's line, and the answer was `null` — or worse,
//! a completion of the wrong kind. Measured on this server: a burst of 24 changes followed by one completion
//! answered with the file's global names instead of the object's members.
//!
//! The dispatcher records the current sequence on the message loop, and the spawned task waits for the worker to
//! apply it. What happens to a **later** change is a per-method policy: a refreshable list (semantic tokens, inlay
//! hints, code lenses, symbols, a pull diagnostic) is answered `ContentModified` without running, because the next
//! keystroke asks again; an interactive question (completion, hover, signature help, definition) is answered from
//! whatever the barrier applied — see [`a_newer_change_cancels`] and [`ServerContext::task`].

use std::error::Error;
use std::future::Future;

use log::error;
use lsp_server::{Request, Response};
use lsp_types::request::{
    CallHierarchyIncomingCalls, CallHierarchyOutgoingCalls, CallHierarchyPrepare,
    CodeActionRequest, CodeLensRequest, CodeLensResolve, Completion, DocumentDiagnosticRequest,
    DocumentHighlightRequest, DocumentLinkRequest, DocumentSymbolRequest, ExecuteCommand,
    FoldingRangeRequest, Formatting, GotoDefinition, GotoImplementation, GotoTypeDefinition,
    HoverRequest, InlayHintRequest, InlayHintResolveRequest, PrepareRenameRequest, RangeFormatting,
    References, Rename, Request as LspRequest, ResolveCompletionItem, SelectionRangeRequest,
    SemanticTokensFullRequest, SignatureHelpRequest, TypeHierarchyPrepare, TypeHierarchySubtypes,
    TypeHierarchySupertypes, WorkspaceSymbolRequest,
};
use tokio_util::sync::CancellationToken;

use super::a_newer_change_cancels;
use super::{
    call_hierarchy::{on_incoming_calls, on_outgoing_calls, on_prepare_call_hierarchy},
    code_action::on_code_action,
    code_lens::{on_code_lens, on_code_lens_resolve},
    command::on_execute_command,
    completion::{on_completion, on_completion_resolve},
    definition::on_goto_definition_handler,
    diagnostic::on_pull_document_diagnostic,
    document_highlight::on_document_highlight,
    document_link::on_document_link,
    document_symbol::on_document_symbol,
    file_context::{FileContextRequest, on_file_context},
    folding_range::on_folding_range,
    formatting::{on_formatting, on_range_formatting},
    hover::on_hover,
    implementation::on_goto_implementation,
    inlay_hint::{on_inlay_hint, on_inlay_hint_resolve},
    memory_report::{MemoryReportRequest, on_memory_report},
    references::on_references,
    rename::{on_prepare_rename, on_rename},
    selection_range::on_selection_range,
    semantic_token::on_semantic_tokens,
    signature_help::on_signature_help,
    switch_header_context::{
        HeaderContext, SwitchHeaderContext, on_header_context, on_switch_header_context,
    },
    switch_source_header::{SwitchSourceHeader, on_switch_source_header},
    type_definition::on_goto_type_definition,
    type_hierarchy::{on_prepare_type_hierarchy, on_subtypes, on_supertypes},
    workspace_symbol::on_workspace_symbol,
};
use crate::context::{
    CancelSource, RequestOutcome, ServerContext, ServerContextSnapshot, catch_up_upto,
};

/// **The shared half of one request**: extract the typed parameters, take the notification barrier, supersede an
/// older request for the same document, and run the handler in a cancellable task.
///
/// `Req` is the LSP request type (for its method and parameter type); `T` is the value the handler serializes.
/// Keeping the result type separate lets a handler return the protocol's value directly, including `null`-valued
/// results that a strict `Req::Result` bound would spell as an extra `Option` layer.
async fn dispatch_request<Req, T, Handler, Fut>(
    request: Request,
    context: &mut ServerContext,
    handler: Handler,
) where
    Req: LspRequest + 'static,
    T: serde::Serialize + Send + 'static,
    Handler: FnOnce(ServerContextSnapshot, Req::Params, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = RequestOutcome<T>> + Send + 'static,
{
    let request_id = request.id.clone();
    match request.extract::<Req::Params>(Req::METHOD) {
        Ok((id, params)) => {
            let snapshot = context.snapshot();
            // **How much of the client's stream this request is entitled to see.** Read here, on the task that
            // has just read the messages in order, and applied inside the request's own task.
            let upto = snapshot.inbox().record_request();
            // **Whether a newer edit makes this request pointless** (a refreshable list), and whether it is an
            // interactive question that is answered from whatever applied.
            let cancellable = a_newer_change_cancels(Req::METHOD);
            // **A newer question about this document makes this one pointless**, and the older one is cancelled
            // *before it computes* — see [`ServerContext::supersede`].
            let params_view = serde_json::to_value(&params).ok();
            let slot_uri: Option<String> = params_view.as_ref().and_then(|value| {
                value
                    .get("textDocument")
                    .and_then(|document| document.get("uri"))
                    .and_then(|uri| uri.as_str())
                    .map(str::to_string)
            });
            // **Which position was slow**, not just which method. A hover log without its URI/position cannot be
            // replayed, and a real session with six queued hovers otherwise only says "hover" six times.
            let request_place = params_view.as_ref().and_then(|value| {
                let uri = value
                    .get("textDocument")
                    .and_then(|document| document.get("uri"))
                    .and_then(|uri| uri.as_str())?;
                let position = value.get("position").and_then(|position| {
                    Some(format!(
                        " @ {}:{}",
                        position.get("line")?.as_u64()?,
                        position.get("character")?.as_u64()?
                    ))
                });
                Some(format!("{uri}{}", position.unwrap_or_default()))
            });
            let slot = slot_uri
                .as_deref()
                .map(|uri| (Req::METHOD.to_string(), uri.to_string()));
            context
                .supersede(Req::METHOD, slot_uri.as_deref(), &id)
                .await;
            context
                .task(id.clone(), upto, cancellable, slot, move |cancel_token| {
                    async move {
                        let started = std::time::Instant::now();
                        catch_up_upto(&snapshot, upto).await;
                        let waited = started.elapsed();
                        let started = std::time::Instant::now();
                        // **Do not pay for an answer the next keystroke has already asked over.**
                        //
                        // Two ways a request becomes pointless while it waits, and both must stop here rather than
                        // run and be discarded (`task`'s `select!` cannot stop a handler that is already inside a
                        // blocking query — measured, a cancelled semantic-tokens request ran **1.42 s** and the
                        // writer waited **1.1 s** for the lock it held):
                        //
                        // 1. a refreshable list whose text moved on (the next keystroke asks again);
                        // 2. a newer request for **the same method and document** arrived, which is the client
                        //    telling us the answer it wants is a different one.
                        let answer = if cancel_token.is_cancelled() {
                            // **A request the client cancelled before it was even asked.** Reported, because a
                            // client that cancels its own newest request shows its reader nothing no matter what
                            // the server answers — and the server's log cannot tell that apart from "the query
                            // returned no items" without this line.
                            log::debug!("request {}: cancelled by the client before it ran", id);
                            RequestOutcome::Cancelled(CancelSource::Client)
                        } else if cancellable && snapshot.inbox().started() > upto {
                            RequestOutcome::Cancelled(CancelSource::ContentModified)
                        } else {
                            handler(snapshot, params, cancel_token).await
                        };
                        let took = started.elapsed();
                        if (waited + took).as_millis() >= 50 {
                            log::warn!(
                                "request {} at {} waited {waited:?} for events and took {took:?}",
                                Req::METHOD,
                                request_place.as_deref().unwrap_or("-")
                            );
                        }
                        answer
                    }
                })
                .await;
        }
        Err(error) => {
            // **A request whose params do not parse is still a request, and the protocol's answer is
            // `InvalidParams`.** This used to fall out of the `if let` with nothing sent when `extract` failed —
            // no response, no log, and a `dispatch: returned` that looked like success — which a client can only
            // experience as a request that never got an answer.
            //
            // Measured: a `textDocument/prepareCallHierarchy` whose `position` object was nested one level too
            // deep made the probe wait for ever, and every row after it too, while the server's log showed the
            // request dispatched and nothing else. The id is cloned first because `extract` consumes the request.
            log::error!("the params of {} could not be read: {error}", Req::METHOD);
            let response = Response::new_err(
                request_id,
                lsp_server::ErrorCode::InvalidParams as i32,
                format!("{error}"),
            );
            context.send(response);
        }
    }
}

/// The routing table. Each row expands to one call to [`dispatch_request`], never to a copy of it.
macro_rules! request_routes {
    ($request:expr, $context:expr, {
        $($request_type:ty => $handler:expr),* $(,)?
    }) => {
        match $request.method.as_str() {
            $(
                <$request_type as LspRequest>::METHOD => {
                    dispatch_request::<$request_type, _, _, _>($request, $context, $handler).await
                }
            )*
            method => {
                error!("handler not found for request: {}", method);
                let response = Response::new_err(
                    $request.id.clone(),
                    lsp_server::ErrorCode::MethodNotFound as i32,
                    "handler not found".to_string(),
                );
                $context.send(response);
            }
        }
    };
}

pub async fn on_request_handler(
    req: Request,
    server_context: &mut ServerContext,
) -> Result<(), Box<dyn Error + Sync + Send>> {
    // **Where the loop is**: a request that never becomes a response either never reaches the dispatcher (the loop is
    // busy with an earlier message) or never leaves it. One line at each end says which — the stall this was written
    // for turned out to be neither, but the two lines are what proved it.
    log::debug!("dispatch: {} entering", req.method);
    // **The first request is the signal to leave a core for the editor.** The index pump uses every core until then.
    server_context.snapshot().analysis().note_a_request();
    request_routes!(req, server_context, {
        // The first four are the ones the C++ analysis answers today: a location, a type, the names that can be
        // written at a cursor, and a file's diagnostics. The rest of the table is a one-line row each.
        GotoDefinition => on_goto_definition_handler,
        GotoImplementation => on_goto_implementation,
        GotoTypeDefinition => on_goto_type_definition,
        TypeHierarchyPrepare => on_prepare_type_hierarchy,
        TypeHierarchySupertypes => on_supertypes,
        TypeHierarchySubtypes => on_subtypes,
        HoverRequest => on_hover,
        CallHierarchyPrepare => on_prepare_call_hierarchy,
        CallHierarchyIncomingCalls => on_incoming_calls,
        CallHierarchyOutgoingCalls => on_outgoing_calls,
        CodeActionRequest => on_code_action,
        CodeLensRequest => on_code_lens,
        CodeLensResolve => on_code_lens_resolve,
        Completion => on_completion,
        ResolveCompletionItem => on_completion_resolve,
        DocumentHighlightRequest => on_document_highlight,
        DocumentLinkRequest => on_document_link,
        DocumentSymbolRequest => on_document_symbol,
        Formatting => on_formatting,
        RangeFormatting => on_range_formatting,
        FoldingRangeRequest => on_folding_range,
        InlayHintRequest => on_inlay_hint,
        InlayHintResolveRequest => on_inlay_hint_resolve,
        References => on_references,
        SelectionRangeRequest => on_selection_range,
        SemanticTokensFullRequest => on_semantic_tokens,
        SignatureHelpRequest => on_signature_help,
        HeaderContext => on_header_context,
        SwitchHeaderContext => on_switch_header_context,
        SwitchSourceHeader => on_switch_source_header,
        FileContextRequest => on_file_context,
        MemoryReportRequest => on_memory_report,
        PrepareRenameRequest => on_prepare_rename,
        Rename => on_rename,
        WorkspaceSymbolRequest => on_workspace_symbol,
        DocumentDiagnosticRequest => on_pull_document_diagnostic,
        // **`cppls.createModuleInterface`** — see `command::create_module_interface` for the argument shape and the
        // edit it applies.
        ExecuteCommand => on_execute_command,
    });
    log::debug!("dispatch: returned");

    Ok(())
}

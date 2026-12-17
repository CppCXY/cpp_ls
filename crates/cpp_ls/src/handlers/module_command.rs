//!
//! **The server command that turns an open header into a module interface wrapper.**
//!
//! ```text
//! workspace/executeCommand
//!   command: "cppls.createModuleInterface"
//!   arguments: [ { "uri": "file:///src/widget.h" } ]   (or a bare URI string)
//! ```
//!
//! The edit is applied through the standard `workspace/applyEdit` request. The command is advertised in
//! `executeCommandProvider`, so an editor extension can offer it as a palette/menu command without a client-side
//! edit to build.

use lsp_types::{
    ApplyWorkspaceEditParams, ClientCapabilities, ExecuteCommandOptions, ExecuteCommandParams,
    MessageType, ServerCapabilities, ShowMessageParams, Uri,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::DocumentOrUri;
use super::RegisterCapabilities;
use super::module_scaffold::{CreatedModuleFile, create_module_interface};
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_query};
use crate::util::{path_to_uri, uri_to_file_path};

/// The one command this server currently implements.
pub const CREATE_MODULE_INTERFACE: &str = "cppls.createModuleInterface";

/// **The command list is the capability**, and the client uses it to decide what the palette can call.
pub struct ModuleCommandCapabilities;

impl RegisterCapabilities for ModuleCommandCapabilities {
    fn register_capabilities(server: &mut ServerCapabilities, _client: &ClientCapabilities) {
        server.execute_command_provider = Some(ExecuteCommandOptions {
            commands: vec![CREATE_MODULE_INTERFACE.to_string()],
            work_done_progress_options: Default::default(),
        });
    }
}

/// **Dispatch a workspace command.** Unknown command ids answer `null`: the capability list is the contract, and a
/// client that sends one this server did not advertise is asking a question it cannot answer, not a request that
/// should fail the session.
pub async fn on_execute_command(
    context: ServerContextSnapshot,
    params: ExecuteCommandParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Option<Value>> {
    if params.command != CREATE_MODULE_INTERFACE {
        log::debug!("ignoring unknown workspace command `{}`", params.command);
        return RequestOutcome::Ready(None);
    }

    let Some(uri) = document_uri(&params.arguments) else {
        let message =
            "cppls.createModuleInterface needs a document URI as its first argument".to_string();
        context.client().show_message(ShowMessageParams {
            typ: MessageType::WARNING,
            message: message.clone(),
        });
        return RequestOutcome::Ready(Some(json!({ "error": message })));
    };
    let Some(path) = uri_to_file_path(&uri) else {
        let message = format!("`{}` is not a file URI", uri.as_str());
        context.client().show_message(ShowMessageParams {
            typ: MessageType::WARNING,
            message: message.clone(),
        });
        return RequestOutcome::Ready(Some(json!({ "error": message })));
    };

    let outcome = snapshot_query(context.analysis(), cancel_token.clone(), move |session| {
        Some(create_module_interface(session, &path))
    })
    .await;
    let created = match outcome {
        RequestOutcome::Ready(Some(created)) => created,
        RequestOutcome::Cancelled(source) => return RequestOutcome::Cancelled(source),
        RequestOutcome::Failed { code, message } => {
            return RequestOutcome::Failed { code, message };
        }
        RequestOutcome::Ready(None) | RequestOutcome::Missing => {
            let message = "`cppls.createModuleInterface` needs a header file that is not already a module unit and has no module interface beside it".to_string();
            context.client().show_message(ShowMessageParams {
                typ: MessageType::WARNING,
                message: message.clone(),
            });
            return RequestOutcome::Ready(Some(json!({ "error": message })));
        }
    };

    let CreatedModuleFile { title, edit, path } = created;
    let Some(created_uri) = path_to_uri(&path) else {
        let message = format!("cannot name the created file `{}`", path.display());
        context.client().show_message(ShowMessageParams {
            typ: MessageType::WARNING,
            message: message.clone(),
        });
        return RequestOutcome::Ready(Some(json!({ "error": message })));
    };
    let response = context
        .client()
        .apply_edit(
            ApplyWorkspaceEditParams {
                label: Some(title),
                edit,
            },
            cancel_token,
        )
        .await;
    let (applied, failure) = match response {
        Some(response) => (Some(response.applied), response.failure_reason),
        None => (None, None),
    };

    RequestOutcome::Ready(Some(json!({
        "uri": created_uri.as_str(),
        "path": path.display().to_string(),
        "applied": applied,
        "failure": failure,
    })))
}

/// **The URI in the first argument** — an object accepted by the extension methods (`{ uri }` or
/// `{ textDocument: { uri } }`) or a bare URI string.
fn document_uri(arguments: &[Value]) -> Option<Uri> {
    let argument = arguments.first()?;
    if let Some(text) = argument.as_str() {
        return text.parse().ok();
    }
    let document = DocumentOrUri::deserialize(argument).ok()?;
    document.the_uri().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_command_reads_a_uri_string_or_a_document_identifier() {
        let expected = "file:///p/widget.h";
        assert_eq!(
            document_uri(&[json!(expected)])
                .expect("a string URI")
                .as_str(),
            expected
        );
        assert_eq!(
            document_uri(&[json!({ "uri": expected })])
                .expect("a document-or-uri object")
                .as_str(),
            expected
        );
        assert_eq!(
            document_uri(&[json!({ "textDocument": { "uri": expected } })])
                .expect("a text document identifier")
                .as_str(),
            expected
        );
        assert!(document_uri(&[]).is_none());
    }
}

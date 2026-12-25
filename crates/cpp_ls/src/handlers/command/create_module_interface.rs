//!
//! **`cppls.createModuleInterface`**: the command that turns an open header into a module interface wrapper.
//!
//! ```text
//! workspace/executeCommand
//!   command: "cppls.createModuleInterface"
//!   arguments: [ { "uri": "file:///src/widget.h" } ]   (or a bare URI string)
//! ```
//!
//! The edit is applied through the standard `workspace/applyEdit` request. The command is routed and advertised by
//! [`super::on_execute_command`] and [`super::CommandCapabilities`].

use lsp_types::{
    ApplyWorkspaceEditParams, ExecuteCommandParams, MessageType, ShowMessageParams, Uri,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::scaffold::{CreatedModuleFile, create_module_interface_in_snapshot};
use crate::context::{RequestOutcome, ServerContextSnapshot, snapshot_database_query};
use crate::handlers::DocumentOrUri;
use crate::util::{path_to_uri, uri_to_file_path};

/// **The create-module-interface command's handler.** The command id has already been matched by
/// [`super::on_execute_command`].
pub(super) async fn on_create_module_interface(
    context: ServerContextSnapshot,
    params: ExecuteCommandParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Option<Value>> {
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

    let outcome =
        snapshot_database_query(context.analysis(), cancel_token.clone(), move |snapshot| {
            Some(create_module_interface_in_snapshot(&snapshot, &path))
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

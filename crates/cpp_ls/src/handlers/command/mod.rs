//!
//! **Workspace commands** — the `workspace/executeCommand` request and the commands the server advertises in
//! `executeCommandProvider`.
//!
//! Adding a command is: a module beside this file, one arm in [`on_execute_command`], and the identifier in
//! [`CommandCapabilities`]. The capability list is the contract a client uses to decide what its palette can call;
//! unknown ids answer `null` rather than failing the session.

use lsp_types::{
    ClientCapabilities, ExecuteCommandOptions, ExecuteCommandParams, ServerCapabilities,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::RegisterCapabilities;
use crate::context::{RequestOutcome, ServerContextSnapshot};

mod create_module_interface;
pub(super) mod scaffold;

const CREATE_MODULE_INTERFACE: &str = "cppls.createModuleInterface";

/// The command ids in `executeCommandProvider`.
pub struct CommandCapabilities;

impl RegisterCapabilities for CommandCapabilities {
    fn register_capabilities(server: &mut ServerCapabilities, _client: &ClientCapabilities) {
        server.execute_command_provider = Some(ExecuteCommandOptions {
            commands: vec![CREATE_MODULE_INTERFACE.to_string()],
            work_done_progress_options: Default::default(),
        });
    }
}

/// **Route a workspace command.** Unknown command ids answer `null`: a client that sends one this server did not
/// advertise is asking a question it cannot answer, not a request that should fail the session.
pub async fn on_execute_command(
    context: ServerContextSnapshot,
    params: ExecuteCommandParams,
    cancel_token: CancellationToken,
) -> RequestOutcome<Option<Value>> {
    let command = params.command.clone();
    match command.as_str() {
        CREATE_MODULE_INTERFACE => {
            create_module_interface::on_create_module_interface(context, params, cancel_token).await
        }
        command => {
            log::debug!("ignoring unknown workspace command `{command}`");
            RequestOutcome::Ready(None)
        }
    }
}

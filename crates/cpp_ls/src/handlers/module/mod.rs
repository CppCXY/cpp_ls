//!
//! **Module-focused handlers**: the `cppls.createModuleInterface` server command and the file scaffolding it shares
//! with the implementation-unit code action.

mod command;
pub(super) mod scaffold;

pub(super) use command::{ModuleCommandCapabilities, on_execute_command};

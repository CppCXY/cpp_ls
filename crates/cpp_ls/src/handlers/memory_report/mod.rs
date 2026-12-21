//! # `cppls/memoryReport` — the analysis's own memory accounting, for the client's page
//!
//! A language server has no standard way to say "this is what I am holding", and the status bar is a bad place for a
//! table: the report is tens of numbers and the reader wants them side by side. This extension method is the smallest
//! bridge — the client asks, the server answers the same [`MemoryReport`] the log file already prints, and the client
//! renders it in a page.
//!
//! ```text
//! client                                  server
//! cppls/memoryReport  ───────────────▶    one snapshot of the session
//!                     ◀───────────────    report + pid + workspace + the printed line
//! ```
//!
//! No capability is advertised: like `textDocument/switchSourceHeader`, this is an extension method a client either
//! knows or does not ask for. It takes no parameters, and it never mutates the session — [`AnalysisState::with_snapshot`]
//! is the read-only path every request uses.

use cpp_code_analysis::MemoryReport;
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::context::{CancelSource, RequestOutcome, ServerContextSnapshot};

mod process_memory;

pub(crate) use process_memory::{ProcessMemory, current as current_process_memory};

/// **The extension method**, in the same shape as `textDocument/switchSourceHeader`.
pub enum MemoryReportRequest {}

/// **What the page receives.** The raw [`MemoryReport`] is nested rather than flattened so a client can read a field
/// without depending on the report's serialized shape; `text` is the one-line form the server's log writes.
#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryReportAnswer {
    /// The analysis's own accounting, with the detail population added by the memory-report work.
    pub report: MemoryReport,
    /// `report.total()` precomputed, so a client does not have to re-add the tables.
    pub total_bytes: usize,
    /// The process that answered — useful next to a resident-set number from the same machine.
    pub process_id: u32,
    /// Milliseconds since the Unix epoch; the client renders it in its own locale.
    pub generated_at_ms: u64,
    /// The server's package version, so a page from an old binary is recognisable.
    pub version: String,
    /// The workspace root the session was opened over, when there is one.
    pub workspace: Option<String>,
    /// **What the OS says the process holds**, beside the analysis's own estimate. `MemoryReport` cannot see allocator
    /// overhead, spare capacity, code or stacks, so this is what a Task Manager number should be compared with.
    pub process_memory: ProcessMemory,
    /// The `Display` form — the same line the server writes to `%TEMP%/cpp_ls-memory.txt`.
    pub text: String,
}

impl lsp_types::request::Request for MemoryReportRequest {
    type Params = Value;
    type Result = MemoryReportAnswer;
    const METHOD: &'static str = "cppls/memoryReport";
}

/// Answer one memory report, or `null` when no workspace has been opened yet.
pub async fn on_memory_report(
    context: ServerContextSnapshot,
    _params: Value,
    cancel_token: CancellationToken,
) -> RequestOutcome<MemoryReportAnswer> {
    if cancel_token.is_cancelled() {
        return RequestOutcome::Cancelled(CancelSource::Client);
    }

    let Some((report, workspace)) = context.analysis().with_snapshot(|session| {
        (
            session.memory_report(),
            session.root().display().to_string(),
        )
    }) else {
        return RequestOutcome::Missing;
    };

    let generated_at_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0);

    RequestOutcome::Ready(MemoryReportAnswer {
        total_bytes: report.total(),
        report,
        process_id: std::process::id(),
        generated_at_ms,
        version: env!("CARGO_PKG_VERSION").to_string(),
        workspace: Some(workspace),
        process_memory: current_process_memory(),
        text: report.to_string(),
    })
}

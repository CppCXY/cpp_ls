//! # Unified analysis query runner
//!
//! Every request goes through here:
//! - completed normally → `Ready`
//! - genuinely no data → `Missing`
//! - `$/cancelRequest` → `Cancelled(Client)`

use super::AnalysisState;
use cpp_code_analysis::db::CppSnapshot;
use cpp_code_analysis::{DiskFiles, Session};
use tokio_util::sync::CancellationToken;

/// Cancellation source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelSource {
    /// `$/cancelRequest`.
    Client,
    /// A later document update began before this request completed.
    ContentModified,
}

/// Unified request result.
#[derive(Debug)]
pub enum RequestOutcome<T> {
    Ready(T),
    Cancelled(CancelSource),
    Missing,
    Failed {
        code: lsp_server::ErrorCode,
        message: String,
    },
}

impl<T> RequestOutcome<T> {
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> RequestOutcome<U> {
        match self {
            RequestOutcome::Ready(value) => RequestOutcome::Ready(f(value)),
            RequestOutcome::Cancelled(source) => RequestOutcome::Cancelled(source),
            RequestOutcome::Missing => RequestOutcome::Missing,
            RequestOutcome::Failed { code, message } => RequestOutcome::Failed { code, message },
        }
    }
}

/// **The one executor every request uses**: a read-only query against the analysis, answerable only once there is a
/// reading.
pub async fn snapshot_query<T, F>(
    analysis: &AnalysisState,
    cancel_token: CancellationToken,
    compute: F,
) -> RequestOutcome<T>
where
    T: Send + Sync + 'static,
    F: FnOnce(&Session<DiskFiles>) -> Option<T> + Send + 'static,
{
    if cancel_token.is_cancelled() {
        return RequestOutcome::Cancelled(CancelSource::Client);
    }

    let started = std::time::Instant::now();
    let worker_token = cancel_token.clone();
    let outcome = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => RequestOutcome::Cancelled(CancelSource::Client),
        outcome = analysis.query_blocking(move |session| {
            if worker_token.is_cancelled() {
                None
            } else {
                compute(session)
            }
        }) => {
            if cancel_token.is_cancelled() {
                RequestOutcome::Cancelled(CancelSource::Client)
            } else {
                outcome
            }
        }
    };
    let took = started.elapsed().as_millis();
    if took > 100 {
        log::debug!("a query waited {took} ms for the analysis");
    }
    match outcome {
        RequestOutcome::Ready(value) => RequestOutcome::Ready(value),
        RequestOutcome::Missing => {
            if cancel_token.is_cancelled() {
                RequestOutcome::Cancelled(CancelSource::Client)
            } else {
                RequestOutcome::Missing
            }
        }
        RequestOutcome::Cancelled(source) => RequestOutcome::Cancelled(source),
        RequestOutcome::Failed { code, message } => RequestOutcome::Failed { code, message },
    }
}

/// The database-snapshot counterpart of [`snapshot_query`]: the closure receives only published Salsa inputs, so
/// the query never takes the outer Session lock. A missing snapshot input is reported as `Missing`; callers that
/// still need a lazy cook fallback to [`snapshot_query`].
///
/// **A cancelled Salsa snapshot is retried, not reported as `ContentModified`.** A cloned Salsa database cancels
/// every in-flight snapshot query when a background input write starts (`zalsa_mut` -> `cancel_others`). For a
/// request the client did not cancel and that is not superseded by a newer edit (the cancellable methods are
/// cancelled through `cancel_token` by the dispatcher before this point), that cancellation is about the writer,
/// not about the request: the caller still gets an answer, computed from a fresh snapshot. The closure is `FnMut`
/// for exactly this reason (the retry must be able to run it again); at most four attempts, then the last
/// outcome is reported.
pub async fn snapshot_database_query<T, F>(
    analysis: &AnalysisState,
    cancel_token: CancellationToken,
    compute: F,
) -> RequestOutcome<T>
where
    T: Send + Sync + 'static,
    F: FnMut(CppSnapshot) -> Option<T> + Send + 'static,
{
    if cancel_token.is_cancelled() {
        return RequestOutcome::Cancelled(CancelSource::Client);
    }
    const ATTEMPTS: usize = 4;
    let compute = std::sync::Arc::new(std::sync::Mutex::new(compute));
    let mut last = RequestOutcome::Missing;
    for attempt in 0..ATTEMPTS {
        let compute = std::sync::Arc::clone(&compute);
        let worker_token = cancel_token.clone();
        let outcome = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => RequestOutcome::Cancelled(CancelSource::Client),
            outcome = analysis.query_snapshot("a snapshot query", move |snapshot| {
                let mut compute = compute
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if worker_token.is_cancelled() {
                    None
                } else {
                    compute(snapshot)
                }
            }) => {
                if cancel_token.is_cancelled() {
                    RequestOutcome::Cancelled(CancelSource::Client)
                } else {
                    outcome
                }
            }
        };
        match outcome {
            RequestOutcome::Cancelled(CancelSource::ContentModified) if attempt + 1 < ATTEMPTS => {
                // the writer that cancelled the snapshot has usually finished by the next poll; try again on a
                // snapshot that includes its publication.
                last = RequestOutcome::Cancelled(CancelSource::ContentModified);
                tokio::task::yield_now().await;
            }
            other => return other,
        }
    }
    last
}

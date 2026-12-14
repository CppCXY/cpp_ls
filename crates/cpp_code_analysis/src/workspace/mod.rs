//! **Workspace loading as a dependency graph.**
//!
//! This module is the replacement seam for the old pump: a request names a [`Need`], the graph expands it into
//! [`ArtifactKey`] jobs, and the scheduler runs the ready ones. Summary, rendering and program reads are all ordinary
//! artifacts with explicit dependencies — there is no project-wide "pending" counter and no clock that decides whether
//! a module may be read.
//!
//! The graph starts here and is intentionally independent of [`crate::Session`]: the old loader can keep serving
//! requests while the new executor is wired in, but the direction of migration is one-way. A caller migrates from
//! `Session::advance`/`read_a_program` to [`Need`] + a scheduler; it does not grow another compatibility queue.

pub mod engine;
pub mod load;
pub mod loader;
pub mod plan;

pub use engine::DiskExecutor;
pub use load::Workspace;
pub use loader::{ArtifactExecutor, LoadReport, run_ready};
pub use plan::{ArtifactKey, Job, JobState, LoadError, LoadPlan, Need, Priority};

/// **The artifacts a need names before dependencies are known.**
///
/// The project layer expands each of these further: `Members` needs the importing file's summary and, when the file
/// imports a module, that module's `Program`; `Diagnostics` needs the file's `Program` reading. A need never expands to
/// "the whole project".
pub fn roots_of(need: &Need) -> Vec<ArtifactKey> {
    match need {
        Need::Syntax(path) | Need::Names(path) => vec![ArtifactKey::Summary { file: path.clone() }],
        Need::Members(path) => vec![ArtifactKey::Summary { file: path.clone() }],
        Need::Diagnostics(path) => vec![ArtifactKey::Program {
            root: path.clone(),
            configuration: 0,
        }],
    }
}

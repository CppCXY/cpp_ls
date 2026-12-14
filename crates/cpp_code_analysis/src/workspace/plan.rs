//! **The dependency graph behind workspace loading.**
//!
//! Every answer this analysis gives is a function of a small number of *artifacts*: a file's summary, a rendering of
//! a file in one environment, and a translation unit read as a program. The old loader had a queue per artifact and
//! several clocks deciding when a program read was allowed; this graph replaces both with one question:
//!
//! > which artifacts does this need depend on, and which of them are not ready yet?
//!
//! A request never asks "has the whole project loaded?". It asks for a [`Need`], the plan expands that need into
//! artifact dependencies, and the scheduler runs the ready jobs. A module program read is an ordinary artifact, not a
//! comfort step after `pending == 0`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

/// **What a caller needs from one file.** The scheduler's public vocabulary.
///
/// `Members` is deliberately stronger than `Names`: it says the caller is about to ask what a type has, which for an
/// importer means the module's program reading — the included headers have to be rendered in the module unit's
/// environment, not read on their own.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Need {
    /// The file's own summary: declarations, includes, macros.
    Syntax(PathBuf),
    /// The names visible at a cursor in the file.
    Names(PathBuf),
    /// A member list for a type used in the file.
    Members(PathBuf),
    /// The compiler's reading of the file's translation unit.
    Diagnostics(PathBuf),
}

/// **A value loading produces.** Keys are content-addressed, so two asks for one artifact are one job.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ArtifactKey {
    /// A file read on its own.
    Summary { file: PathBuf },
    /// A file rendered in an environment — the environment hash is part of the identity.
    Rendering { file: PathBuf, environment: u64 },
    /// A translation unit read as a program.
    Program { root: PathBuf, configuration: u64 },
    /// A program's reading of one file, filed under the program that produced it.
    ProgramReading { file: PathBuf, program: u64 },
}

/// Why a job is waiting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    /// A request is waiting on it.
    Interactive,
    /// A dependency of an imported module: read it before the project queue finishes.
    Module,
    /// Warming the workspace; nobody is waiting.
    Background,
}

/// The scheduler's state for one artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobState {
    Pending,
    Running,
    Done,
    Failed(LoadError),
}

/// **One artifact and the artifacts it is a function of.**
#[derive(Clone, Debug)]
pub struct Job {
    pub key: ArtifactKey,
    pub priority: Priority,
    pub dependencies: BTreeSet<ArtifactKey>,
    pub state: JobState,
}

/// A failure is attached to the artifact, not to the workspace: one unreadable header does not poison a project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadError {
    pub message: String,
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// **The graph, and the only queue.** Jobs live in key order; ready means "every dependency is `Done`".
#[derive(Default)]
pub struct LoadPlan {
    jobs: BTreeMap<ArtifactKey, Job>,
}

impl LoadPlan {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a job. A duplicate key keeps the **higher** priority and merges dependencies.
    pub fn add(&mut self, key: ArtifactKey, priority: Priority) {
        let job = self.jobs.entry(key.clone()).or_insert_with(|| Job {
            key,
            priority,
            dependencies: BTreeSet::new(),
            state: JobState::Pending,
        });
        if priority < job.priority {
            job.priority = priority;
        }
    }

    /// Record that `job` cannot be built until `dependency` is done.
    pub fn depends_on(&mut self, job: ArtifactKey, dependency: ArtifactKey) {
        if let Some(job) = self.jobs.get_mut(&job) {
            job.dependencies.insert(dependency);
        }
    }

    pub fn state(&self, key: &ArtifactKey) -> Option<&JobState> {
        self.jobs.get(key).map(|job| &job.state)
    }

    /// **The next job to run**, highest priority first and then by key for determinism.
    ///
    /// A job is ready only when every dependency is `Done`. A dependency that failed is *not* ready and never will be:
    /// the caller sees the failure through the dependent artifact instead of a job that spins forever.
    pub fn next_ready(&mut self) -> Option<ArtifactKey> {
        let key = self
            .jobs
            .values()
            .filter(|job| job.state == JobState::Pending)
            .filter(|job| {
                job.dependencies
                    .iter()
                    .all(|dependency| self.state(dependency) == Some(&JobState::Done))
            })
            .min_by_key(|job| (job.priority as u8, job.key.clone()))
            .map(|job| job.key.clone())?;
        if let Some(job) = self.jobs.get_mut(&key) {
            job.state = JobState::Running;
        }
        Some(key)
    }

    pub fn finish(&mut self, key: &ArtifactKey) {
        if let Some(job) = self.jobs.get_mut(key) {
            job.state = JobState::Done;
        }
    }

    pub fn fail(&mut self, key: &ArtifactKey, error: LoadError) {
        if let Some(job) = self.jobs.get_mut(key) {
            job.state = JobState::Failed(error.clone());
        }
        // **A dependent of a failed artifact cannot become ready.** Mark it failed now rather than leaving a pending
        // job that no scheduler round can ever advance; a caller reading the dependent sees the same cause.
        let dependents: Vec<ArtifactKey> = self
            .jobs
            .values()
            .filter(|job| job.dependencies.contains(key))
            .map(|job| job.key.clone())
            .collect();
        for dependent in dependents {
            self.fail(
                &dependent,
                LoadError {
                    message: format!("{dependent:?} depends on {key:?}, which failed"),
                },
            );
        }
    }

    /// Is any job still `Pending` or `Running`?
    pub fn is_active(&self) -> bool {
        self.jobs
            .values()
            .any(|job| matches!(job.state, JobState::Pending | JobState::Running))
    }

    pub fn len(&self) -> usize {
        self.jobs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// Every artifact whose state is `Failed`, including dependents a failed dependency terminated.
    pub fn failed_keys(&self) -> impl Iterator<Item = (&ArtifactKey, &LoadError)> {
        self.jobs.iter().filter_map(|(key, job)| match &job.state {
            JobState::Failed(error) => Some((key, error)),
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(name: &str) -> ArtifactKey {
        ArtifactKey::Summary {
            file: PathBuf::from(name),
        }
    }

    fn program(name: &str) -> ArtifactKey {
        ArtifactKey::Program {
            root: PathBuf::from(name),
            configuration: 1,
        }
    }

    #[test]
    fn dependencies_order_the_jobs_and_duplicates_do_not_multiply_them() {
        let mut plan = LoadPlan::new();
        plan.add(program("json.cppm"), Priority::Module);
        plan.add(summary("json.hpp"), Priority::Module);
        plan.depends_on(program("json.cppm"), summary("json.hpp"));
        plan.add(program("json.cppm"), Priority::Interactive);

        assert_eq!(plan.len(), 2);
        assert_eq!(plan.next_ready(), Some(summary("json.hpp")));
        plan.finish(&summary("json.hpp"));
        assert_eq!(plan.next_ready(), Some(program("json.cppm")));
        plan.finish(&program("json.cppm"));
        assert!(!plan.is_active());
    }

    #[test]
    fn a_failed_dependency_stops_its_dependents_instead_of_looping() {
        let mut plan = LoadPlan::new();
        plan.add(summary("missing.h"), Priority::Background);
        plan.add(program("a.cpp"), Priority::Module);
        plan.depends_on(program("a.cpp"), summary("missing.h"));

        assert_eq!(plan.next_ready(), Some(summary("missing.h")));
        plan.fail(
            &summary("missing.h"),
            LoadError {
                message: "unreadable".to_string(),
            },
        );
        assert_eq!(plan.next_ready(), None);
        assert!(!plan.is_active());
    }

    #[test]
    fn the_highest_priority_ready_job_goes_first() {
        let mut plan = LoadPlan::new();
        plan.add(summary("background.h"), Priority::Background);
        plan.add(summary("module.hpp"), Priority::Module);
        plan.add(summary("cursor.cpp"), Priority::Interactive);

        assert_eq!(plan.next_ready(), Some(summary("cursor.cpp")));
    }
}

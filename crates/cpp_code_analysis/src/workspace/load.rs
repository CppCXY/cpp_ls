//! **The workspace object the request paths will move to.** A `Workspace` owns a plan and an artifact executor; a
//! request adds a [`Need`](super::Need) to the plan, and a scheduler round runs every artifact that need discovered.
//!
//! This type deliberately does not know `Session`, `SummaryStore` or the LSP. Those become the executor's
//! implementation during the migration; a request handler only ever sees `request` and `run`.

use super::ArtifactKey;
use super::loader::{ArtifactExecutor, LoadReport, run_ready};
use super::plan::{LoadPlan, Need, Priority};
use super::roots_of;

pub struct Workspace<E> {
    plan: LoadPlan,
    executor: E,
}

impl<E: ArtifactExecutor> Workspace<E> {
    pub fn new(executor: E) -> Self {
        Self {
            plan: LoadPlan::new(),
            executor,
        }
    }

    /// **Add everything this need depends on.** The project executor is expected to register the deeper
    /// dependencies in `dependencies_of` before the next `run`; the roots are enough to start the walk.
    pub fn request(&mut self, need: Need, priority: Priority) {
        for root in roots_of(&need) {
            self.plan.add(root, priority);
        }
    }

    /// **A member query, with its module dependency made explicit.**
    ///
    /// `program` is the interface unit whose translation unit supplies the type — `json.cppm` for an importer of
    /// `nlohmann.json`. There is no fallback to the importing file's raw header summary: the program is a job, and the
    /// query is only answered after it is `Done`.
    pub fn request_members(
        &mut self,
        file: std::path::PathBuf,
        program: Option<std::path::PathBuf>,
        priority: Priority,
    ) {
        let summary = ArtifactKey::Summary { file: file.clone() };
        self.plan.add(summary.clone(), priority);
        let Some(program) = program else {
            return;
        };
        let program_key = ArtifactKey::Program {
            root: program,
            configuration: 0,
        };
        self.plan.add(program_key.clone(), Priority::Module);
        self.plan.depends_on(program_key, summary);
    }

    /// Add a job and its dependencies explicitly. This is the seam a project loader uses to describe a module
    /// program reading: `Program(json.cppm)` depends on the summaries of its include closure.
    pub fn add(
        &mut self,
        key: ArtifactKey,
        priority: Priority,
        dependencies: impl IntoIterator<Item = ArtifactKey>,
    ) {
        self.plan.add(key.clone(), priority);
        for dependency in dependencies {
            self.plan.add(dependency.clone(), priority);
            self.plan.depends_on(key.clone(), dependency);
        }
    }

    /// Run every artifact that is ready now. Returns the failures of this round only.
    pub fn run(&mut self) -> LoadReport {
        let mut report = LoadReport::default();
        run_ready(&mut self.plan, &mut self.executor, &mut report);
        report
    }

    pub fn plan(&self) -> &LoadPlan {
        &self.plan
    }

    pub fn executor(&self) -> &E {
        &self.executor
    }

    pub fn executor_mut(&mut self) -> &mut E {
        &mut self.executor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace;
    use crate::workspace::{ArtifactExecutor, ArtifactKey, LoadError};
    use std::path::PathBuf;

    struct Records(Vec<ArtifactKey>);

    impl ArtifactExecutor for Records {
        fn execute(&mut self, key: &ArtifactKey) -> Result<(), LoadError> {
            self.0.push(key.clone());
            Ok(())
        }
    }

    #[test]
    fn a_request_becomes_a_plan_and_runs_in_artifact_order() {
        let mut workspace = Workspace::new(Records(Vec::new()));
        workspace.request(
            Need::Members(PathBuf::from("json_demo.cpp")),
            Priority::Interactive,
        );
        workspace.add(
            ArtifactKey::Program {
                root: PathBuf::from("json.cppm"),
                configuration: 7,
            },
            Priority::Module,
            [ArtifactKey::Summary {
                file: PathBuf::from("json.hpp"),
            }],
        );

        let report = workspace.run();

        assert!(report.is_clean());
        assert_eq!(report.completed, 3);
        assert_eq!(workspace.executor().0.len(), 3);
    }

    #[test]
    fn a_member_query_makes_the_module_program_a_dependency() {
        let mut workspace = Workspace::new(Records(Vec::new()));
        workspace.request_members(
            PathBuf::from("json_demo.cpp"),
            Some(PathBuf::from("json.cppm")),
            Priority::Interactive,
        );

        assert_eq!(workspace.plan().len(), 2);
        assert!(
            workspace.plan().state(&ArtifactKey::Summary {
                file: PathBuf::from("json_demo.cpp"),
            }) == Some(&workspace::JobState::Pending)
        );
        assert!(
            workspace.plan().state(&ArtifactKey::Program {
                root: PathBuf::from("json.cppm"),
                configuration: 0,
            }) == Some(&workspace::JobState::Pending)
        );
    }
}

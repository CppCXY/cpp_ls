//! **The one executor loop.** It knows nothing about files, modules or rendering; it takes the next ready artifact from
//! a [`LoadPlan`](super::LoadPlan), asks an [`ArtifactExecutor`] to produce it, and records the outcome. The project
//! layer supplies the dependencies and the executor; the scheduler supplies order and failure propagation.

use std::collections::BTreeMap;

use super::{ArtifactKey, LoadError, LoadPlan};

/// What producing one artifact can do.
pub trait ArtifactExecutor {
    fn execute(&mut self, key: &ArtifactKey) -> Result<(), LoadError>;
}

/// What one drain of the loop did.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct LoadReport {
    pub completed: usize,
    pub failed: BTreeMap<ArtifactKey, LoadError>,
}

impl LoadReport {
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }
}

/// **Run every ready artifact once, in graph order.**
///
/// A failure is recorded against its artifact and the loop continues: the rest of the workspace is still readable, and
/// dependents of the failure are terminated by [`LoadPlan::fail`] rather than retried forever. The caller decides
/// whether a partial report is acceptable for the query it is answering.
pub fn run_ready(
    plan: &mut LoadPlan,
    executor: &mut dyn ArtifactExecutor,
    report: &mut LoadReport,
) {
    while let Some(key) = plan.next_ready() {
        match executor.execute(&key) {
            Ok(()) => {
                plan.finish(&key);
                report.completed += 1;
            }
            Err(error) => {
                plan.fail(&key, error.clone());
                report.failed.insert(key, error);
            }
        }
    }
    // A dependent terminated by a failure is part of the report too; a caller that only counted the executor's own
    // errors would see one unreadable file and silently miss every answer that was lost with it.
    for (key, error) in plan.failed_keys() {
        report
            .failed
            .entry(key.clone())
            .or_insert_with(|| error.clone());
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::workspace::{ArtifactKey, Priority};

    struct Fake {
        seen: Vec<ArtifactKey>,
        fail: Option<&'static str>,
    }

    impl ArtifactExecutor for Fake {
        fn execute(&mut self, key: &ArtifactKey) -> Result<(), LoadError> {
            if self.fail.is_some_and(
                |fail| matches!(key, ArtifactKey::Summary { file } if file.ends_with(fail)),
            ) {
                return Err(LoadError {
                    message: "unreadable".to_string(),
                });
            }
            self.seen.push(key.clone());
            Ok(())
        }
    }

    fn summary(name: &str) -> ArtifactKey {
        ArtifactKey::Summary {
            file: PathBuf::from(name),
        }
    }

    #[test]
    fn it_runs_dependencies_first_and_reports_a_failure_without_spinning() {
        let mut plan = LoadPlan::new();
        plan.add(summary("a.h"), Priority::Background);
        plan.add(summary("b.cpp"), Priority::Interactive);
        plan.depends_on(summary("b.cpp"), summary("a.h"));
        let mut fake = Fake {
            seen: Vec::new(),
            fail: Some("a.h"),
        };
        let mut report = LoadReport::default();

        run_ready(&mut plan, &mut fake, &mut report);

        assert_eq!(report.completed, 0);
        assert_eq!(report.failed.len(), 2);
        assert!(fake.seen.is_empty());
        assert!(!plan.is_active());
    }
}

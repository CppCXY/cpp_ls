//! **The first real artifact executor.** It maps the new graph's artifacts onto the pure operations the old session
//! already has: a summary step, a cook, and a unit read. It is deliberately thin — the scheduler owns order, retries and
//! failure; this type only knows how to produce one artifact.
//!
//! The migration target is for this file to grow the rendering/program dependency construction and for the old pump to
//! disappear. There is no second queue here: a `Summary` job is one `index_one`, a `Rendering` job is one `cook`, and a
//! `Program` job is one closure read plus one `read_the_unit`.

use std::path::{Path, PathBuf};

use crate::DiskFiles;
use crate::index::worklist::Priority as IndexPriority;
use crate::session::Session;
use crate::workspace::{ArtifactExecutor, ArtifactKey, LoadError, LoadReport, Priority, Workspace};

/// The executor the LSP's disk-backed workspace will use.
pub struct DiskExecutor {
    session: Session<DiskFiles>,
}

/// **Build a unit's closure before reading it.** `read_the_closure_of` schedules the includes; the unit read needs
/// their summaries, so it advances the closure's own rounds before returning. It used to then drain **all** of
/// `session.pending()`, which could parse every other project file a request merely happened to have queued; the
/// closure walk already stops when every include reachable from this root has its summary. This is the one place
/// the new executor still uses the session's index queue, and it disappears when closure membership becomes graph
/// jobs.
fn read_program(session: &mut Session<DiskFiles>, root: &Path) -> Result<(), LoadError> {
    session.read_the_closure_of(root);
    session
        .read_the_unit(root)
        .map(|_| ())
        .ok_or_else(|| LoadError {
            message: format!("could not read {} as a program", root.display()),
        })
}

impl DiskExecutor {
    pub fn new(session: Session<DiskFiles>) -> Self {
        Self { session }
    }

    pub fn session(&self) -> &Session<DiskFiles> {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut Session<DiskFiles> {
        &mut self.session
    }

    pub fn into_session(self) -> Session<DiskFiles> {
        self.session
    }

    fn summary(&mut self, file: &Path) -> Result<(), LoadError> {
        let _ = self
            .session
            .index_one(file.to_path_buf(), IndexPriority::Open, 0, None, false);
        Ok(())
    }
}

impl ArtifactExecutor for DiskExecutor {
    fn execute(&mut self, key: &ArtifactKey) -> Result<(), LoadError> {
        match key {
            ArtifactKey::Summary { file } => self.summary(file),
            ArtifactKey::Rendering { file, .. } => {
                self.session
                    .cook(file)
                    .map(|_| ())
                    .ok_or_else(|| LoadError {
                        message: format!("could not render {}", file.display()),
                    })
            }
            ArtifactKey::Program { root, .. } | ArtifactKey::ProgramReading { file: root, .. } => {
                read_program(&mut self.session, root)
            }
        }
    }
}

/// **The same executor over a borrowed session.** A request that already holds the workspace session uses this rather
/// than moving the session into a new owner: the plan runs, then the borrow ends and the query reads the artifacts the
/// run filed.
pub struct SessionExecutor<'a> {
    session: &'a mut Session<DiskFiles>,
}

impl<'a> SessionExecutor<'a> {
    pub fn new(session: &'a mut Session<DiskFiles>) -> Self {
        Self { session }
    }
}

impl ArtifactExecutor for SessionExecutor<'_> {
    fn execute(&mut self, key: &ArtifactKey) -> Result<(), LoadError> {
        match key {
            ArtifactKey::Summary { file } => {
                let _ = self
                    .session
                    .index_one(file.clone(), IndexPriority::Open, 0, None, false);
                Ok(())
            }
            ArtifactKey::Rendering { file, .. } => {
                self.session
                    .cook(file)
                    .map(|_| ())
                    .ok_or_else(|| LoadError {
                        message: format!("could not render {}", file.display()),
                    })
            }
            ArtifactKey::Program { root, .. } | ArtifactKey::ProgramReading { file: root, .. } => {
                read_program(self.session, root)
            }
        }
    }
}

impl Session<DiskFiles> {
    /// **Whether a member query's artifacts are already in the session.** The common completion asks this while
    /// holding only the read lock: a summary is all a file with no external module import needs, and a program
    /// already read is the module artifact.
    pub fn members_are_ready(&self, file: &Path) -> bool {
        if self.index().summary(file).is_none() {
            return false;
        }
        match self.external_module_interfaces_for(file).into_iter().next() {
            None => true,
            Some(module) => self.index().the_program_that_read(&module).is_some(),
        }
    }

    /// **Load what a member query needs through the new graph.** The caller names the import's interface unit when
    /// there is one; the graph then treats the program read as a dependency, not as an optional background step.
    pub fn ensure_members(&mut self, file: &Path, module_interface: Option<PathBuf>) -> LoadReport {
        if self.members_are_ready(file) {
            return LoadReport::default();
        }
        // **A program already read is the artifact.** Without this check every completion would re-read the module,
        // because the new `Workspace` is a request-scoped plan rather than another global queue.
        if module_interface
            .as_deref()
            .is_some_and(|module| self.index().the_program_that_read(module).is_some())
        {
            return LoadReport::default();
        }
        if let Some(module) = module_interface.as_deref() {
            self.record_module_interface_for(file, module);
        }
        let mut workspace = Workspace::new(SessionExecutor::new(self));
        workspace.request_members(file.to_path_buf(), module_interface, Priority::Interactive);
        workspace.run()
    }
}

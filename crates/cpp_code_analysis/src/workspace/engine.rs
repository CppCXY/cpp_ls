//! **The first real artifact executor.** It maps the new graph's artifacts onto the pure operations the old session
//! already has: a summary step, a cook, and a unit read. It is deliberately thin — the scheduler owns order, retries and
//! failure; this type only knows how to produce one artifact.
//!
//! The migration target is for this file to grow the rendering/program dependency construction and for the old pump to
//! disappear. There is no second queue here: a `Summary` job is one `index_one`, a `Rendering` job is one `cook`, and a
//! `Program` job is one closure read plus one `read_the_unit`.

use std::path::Path;

use crate::DiskFiles;
use crate::index::worklist::Priority as IndexPriority;
use crate::session::Session;
use crate::workspace::{ArtifactExecutor, ArtifactKey, LoadError};

/// The executor the LSP's disk-backed workspace will use.
pub struct DiskExecutor {
    session: Session<DiskFiles>,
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
                self.session.read_the_closure_of(root);
                self.session
                    .read_the_unit(root)
                    .map(|_| ())
                    .ok_or_else(|| LoadError {
                        message: format!("could not read {} as a program", root.display()),
                    })
            }
        }
    }
}

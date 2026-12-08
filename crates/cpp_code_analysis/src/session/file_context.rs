//! **How one file is analysed** — the compiler, the command, the environment and the header context behind it.
//!
//! Every answer about a file — a diagnostic, a hover, an include that did not resolve — is a function of the same few
//! facts: which compiler's headers and macros it is read with, which command line named that compiler, and, for a
//! header, which translation unit gives it its environment. When one of those is wrong the symptom is always a
//! *different* answer (a name nobody declares, a branch nobody takes), and the first question a reader asks is "why is
//! this file read like this". This module is that answer, collected in one place.
//!
//! `cppls/fileContext` is the protocol surface; the VS Code command behind it renders it as a page. Nothing here is
//! new analysis — every field is already decided by [`Session::config_for_file`], [`Session::toolchain`],
//! [`Session::discovery`] and the header-context queries; the point is that they are answerable **together**.

use super::*;

/// One `-I` the file is read with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContextIncludePath {
    pub directory: PathBuf,
    /// Is this a system directory (`-isystem`, or the toolchain's own)?
    pub system: bool,
}

/// **The compiler whose headers, macros and standard the file is read with** — and how it was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContextCompiler {
    /// The compiler that was asked, as it was found. `None` when no compiler could be asked at all.
    pub path: Option<PathBuf>,
    /// Its version line, when it printed one.
    pub version: Option<String>,
    /// How it was chosen, as [`ToolchainSource::words`] words it.
    pub source: &'static str,
    /// Something a user should know about this answer, when there is something — see [`Toolchain::note`].
    pub note: Option<String>,
}

/// **Why a header is read in the unit it is read in.**
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderContextOrigin {
    /// The reader chose it (`textDocument/switchHeaderContext`), and the choice is persisted.
    Choice,
    /// `[header_context]` in the project's configuration.
    Configuration,
    /// The source beside it, with the same stem.
    Sibling,
    /// A file that `#include`s it, resolved through the include graph.
    Includer,
}

/// **The header context of a file that has one.**
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContextHeader {
    /// The translation unit the file is read in.
    pub unit: PathBuf,
    pub origin: HeaderContextOrigin,
    /// How many units could read it — the picker's list length, without the list.
    pub candidates: usize,
}

/// **The whole of "why is this file read like this"**, in one answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContext {
    pub path: PathBuf,
    /// The language the file is read as: ordinary C/C++, CUDA, Unreal or Ascend C.
    pub language: ProjectLanguage,
    /// The C/C++ family the language configuration decides, when it decides one.
    pub family: Option<features::Family>,
    /// The standard in force, spelled as a command writes it (`c++20`) — the file's own, or the project's.
    pub standard: Option<String>,
    pub include_paths: Vec<FileContextIncludePath>,
    /// The command-line macros, as `NAME` or `NAME=VALUE`.
    pub defines: Vec<String>,
    pub undefines: Vec<String>,
    pub compiler: Option<FileContextCompiler>,
    /// The compilation database the file's command came from, when there was one.
    pub database: Option<PathBuf>,
    /// The command line the file is read with, when a database names one — the file's own, or its header context's.
    pub arguments: Option<Vec<String>>,
    /// The directory that command runs in.
    pub directory: Option<PathBuf>,
    /// The header context, for a header a unit reads.
    pub header: Option<FileContextHeader>,
}

impl<F: FileProvider + Clone> Session<F> {
    /// **How `path` is analysed** — the answer to "why is this file read like this".
    ///
    /// The fields are the ones the rest of the session already agrees on: the per-file configuration
    /// ([`Session::config_for_file`]) decides include paths, defines and the standard; the toolchain says whose headers
    /// and macros those are; the discovery says which database named the command; and the header-context queries say
    /// which unit a header is read through and why.
    pub fn file_context(&self, path: &Path) -> FileContext {
        let per_file = self.config_for_file(path);
        let config = &per_file.config;
        let header = self.the_header_context_of(path);
        // **The header's own command does not exist** — a header is compiled by the unit that includes it, so the
        // command line to report is that unit's. The file's own is preferred when a database happens to name it.
        let (arguments, directory) = self
            .the_command_line_of(path)
            .or_else(|| {
                header
                    .as_ref()
                    .and_then(|header| self.the_command_line_of(&header.unit))
            })
            .map(|(arguments, directory)| (Some(arguments), directory))
            .unwrap_or((None, None));
        FileContext {
            path: path.to_path_buf(),
            language: per_file.family,
            family: per_file.language.family(),
            // **The command's standard if it states one**, and otherwise the highest standard the language
            // configuration enables — which is what the parse actually reads the file as.
            standard: config.standard.as_deref().map(str::to_string).or_else(|| {
                per_file
                    .language
                    .standards()
                    .max_by_key(|standard| standard.rank())
                    .map(|standard| standard.to_string())
            }),
            include_paths: config
                .include_paths
                .iter()
                .map(|include| FileContextIncludePath {
                    directory: include.directory.clone(),
                    system: include.is_system,
                })
                .collect(),
            defines: config
                .defines
                .iter()
                .map(|define| match &define.value {
                    Some(value) => format!("{}={value}", define.name),
                    None => define.name.to_string(),
                })
                .collect(),
            undefines: config
                .undefines
                .iter()
                .map(|name| name.to_string())
                .collect(),
            compiler: self.toolchain().map(|toolchain| FileContextCompiler {
                path: toolchain.compiler.clone(),
                version: toolchain.version.clone(),
                source: toolchain.source.words(),
                note: toolchain.note.clone(),
            }),
            database: self
                .discovery()
                .database
                .as_ref()
                .map(|database| database.path.clone()),
            arguments,
            directory,
            header,
        }
    }

    /// **The header context of `path`, when it is a header a unit reads** — see [`Session::header_context_sites`].
    fn the_header_context_of(&self, path: &Path) -> Option<FileContextHeader> {
        // A file whose extension states its own family is its own translation unit: no context to report.
        if CompilerConfig::states_its_own_family(path) {
            return None;
        }
        let unit = self
            .the_unit_that_reads(path)
            .filter(|unit| queue_key(unit) != queue_key(path))?;
        let candidates = self.header_context_sites(path).len();
        // **The rules are asked in the order `the_unit_that_reads` applies them**, so the reason reported is the one
        // that actually decided the answer: the reader's choice, then the configuration, then the sibling, then the
        // include graph.
        let origin = if self.chosen_header_context(path).is_some() {
            HeaderContextOrigin::Choice
        } else if self.configured_header_context(path).is_some() {
            HeaderContextOrigin::Configuration
        } else if self.the_source_beside_a_header(path).is_some() {
            HeaderContextOrigin::Sibling
        } else {
            HeaderContextOrigin::Includer
        };
        Some(FileContextHeader {
            unit,
            origin,
            candidates,
        })
    }

    /// **The command line a compilation database has for `path`**, with the directory it runs in.
    fn the_command_line_of(&self, path: &Path) -> Option<(Vec<String>, Option<PathBuf>)> {
        self.discovery()
            .database
            .as_ref()
            .and_then(|database| database.commands.command_for(path))
            .map(|command| (command.arguments.clone(), command.directory.clone()))
    }
}

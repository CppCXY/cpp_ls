//! **Which files a run checks** — the project's translation units, or the headers too, and never a build tree.
//!
//! The walk is the tool's own rather than the session's scan: the session's file list is what the *editor* owns, and it
//! is shaped by the compile database (a header is not a translation unit). A check run wants the source files a build
//! would compile, and `--headers` adds the headers that no build compiles on their own.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use cpp_code_analysis::{PathPattern, ProjectConfig, WatchFilter};
const SOURCES: &[&str] = &["c", "cc", "cpp", "cxx", "c++", "m", "mm"];

/// The extensions a header is written with.
const HEADERS: &[&str] = &[
    "h", "hh", "hpp", "hxx", "h++", "inl", "ipp", "tpp", "ixx", "cppm",
];

/// Directories no check run should walk into: build output, VCS data, the analysis's own cache.
const SKIPPED: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".cppls",
    "target",
    "build",
    "out",
    "node_modules",
    ".vs",
    ".vscode",
    ".idea",
];

/// **The project's own idea of what is not source**, as the filter a session reads through.
///
/// `[workspace] exclude` is what an editor already hides, and a check run that walked past it reported a **vendored
/// dependency's** sources as the project's findings: measured on `cpp_modules` with libuv beside it, `libuv/**` was
/// **546** findings about `<unistd.h>` and `if` bindings in a Linux-only file nobody here edits. The filter is the
/// same type the session builds (`[workspace] exclude` is applied by `apply_project_config`), so the checker and the
/// editor cannot disagree about which files a project has.
pub fn the_projects_filter(root: &Path, config: &ProjectConfig) -> WatchFilter {
    let mut filter = WatchFilter::new(root);
    for pattern in &config.workspace.exclude {
        if let Ok(pattern) = PathPattern::new(pattern) {
            filter = filter.ignore_pattern(pattern);
        }
    }
    if let Some(cache_dir) = &config.index.cache_dir {
        filter = filter.with_cache_directory(cache_dir);
    }
    filter
}

/// **The files to check** — the project's translation units, in a stable order — with the **project's** exclusions
/// applied as well as the run's `--exclude` words.
///
/// The walk is the tool's own rather than the session's scan: the session's file list is what the *editor* owns, and it
/// is shaped by the compile database (a header is not a translation unit). A check run wants the source files a build
/// would compile, and `--headers` adds the headers that no build compiles on their own.
///
/// The difference from a bare walk is which files the project *has*: `[workspace] exclude` names the trees that are not
/// source (a vendored dependency, a generated directory), and the filter is matched at the **file** rather than at the
/// directory because a pattern may name one file (`*.generated.h`) as easily as a tree.
pub fn discover_with(
    root: &Path,
    headers: bool,
    exclude: &[String],
    project: &WatchFilter,
) -> Vec<PathBuf> {
    let mut extensions: BTreeSet<&str> = SOURCES.iter().copied().collect();
    if headers {
        extensions.extend(HEADERS.iter().copied());
    }

    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                // **A path substring skips a subtree**, because the directories a project wants ignored are not all
                // named the same: `build`, `cmake-build-debug`, `third_party/godot-cpp`.
                if SKIPPED.iter().any(|skipped| *skipped == name)
                    || exclude
                        .iter()
                        .any(|excluded| path.to_string_lossy().contains(excluded.as_str()))
                {
                    continue;
                }
                stack.push(path);
                continue;
            }
            let extension = path
                .extension()
                .map(|extension| extension.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            // **A file the project excludes is not this project's file.** The match is at the file because a pattern
            // may name one (`*.generated.h`), and the same filter is what the editor reads through — see
            // [`the_projects_filter`].
            if extensions.contains(extension.as_str()) && !project.is_ignored(&path) {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

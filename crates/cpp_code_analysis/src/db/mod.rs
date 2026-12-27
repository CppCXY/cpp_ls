//! **The calculation database** — Salsa owns the derived values, and the caller owns the inputs.
//!
//! This is the first layer of the migration away from a shared mutable `Session`. An input is the immutable
//! text/path/open-state of one file; a tracked function computes the pure written-layer reading of that input.
//! No query here takes a lock, performs IO, or mutates a cache. The database's own revision tracking is what makes
//! an unmodified input return its previous answer without parsing/tokenizing again.
//!
//! The module deliberately starts below the include graph. A rendering, a unit, or a closure has cyclic and
//! order-dependent inputs; those are constructed by the driver and posted as inputs, not expressed as recursive
//! Salsa queries. Only pure derivations belong here.

use crate::CookedFile;
use crate::ExpressionType;
use crate::FactGuard;
use crate::FileProvider;
use crate::HeaderTarget;
use crate::IncludeVisibility;
use crate::Known;
use crate::MacroReferences;
use crate::MemberList;
use crate::ProjectDefinition;
use crate::ProjectDefinitions;
use crate::ProjectMember;
use crate::ProjectSymbol;
use crate::ReferenceBudget;
use crate::SymbolReferences;
use crate::SymbolToFind;
use crate::VfsFile;
use crate::file;
use crate::folding;
use crate::include;
use crate::index;
use crate::sema;
use crate::signature;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use salsa::Setter;

use cpp_parser::LexerConfig;
use cpp_parser::LineIndex;
use cpp_parser::MacroEnvironment;
use cpp_parser::lex;
use cpp_toolchain::FileId;
use cpp_toolchain::include::config::CompilerConfig;
use cpp_toolchain::preprocess::cooked::RenderedCooked;

use crate::DeclFact;
use crate::DeclKind;
use crate::DeclModifiers;
use crate::FileSummary;
use crate::ProjectMacro;
use crate::SummaryKey;
use crate::file::view::FileView;
use crate::file::view::ParsedView;
use crate::file::view::TokensOf;
use crate::file::view::WrittenFile;
use crate::index::params::ParameterFact;
use crate::index::project::TypeIndex;
use crate::index::project::{FactRef, VisibleDeclaration};
use crate::index::types::ComputedType;
use crate::preprocess::directive::SpannedDirective;
use crate::preprocess::directive::scan_directives;
use crate::summarize;

/// Run a snapshot query body, translating Salsa's cancellation unwind into `Err(())` so a request can answer
/// `ContentModified` instead of turning an ordinary concurrent write into an internal error.
pub fn catch_snapshot_cancellation<R>(f: impl FnOnce() -> R) -> Result<R, ()> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(value) => Ok(value),
        Err(payload) => {
            if payload.is::<salsa::Cancelled>() {
                Err(())
            } else {
                std::panic::resume_unwind(payload)
            }
        }
    }
}

/// The query interface every consumer uses. It is a Salsa database so snapshots and revision tracking come with it;
/// callers only ever receive `&dyn CppDb`, never `&mut Session`.
#[salsa::db]
pub trait CppDb: salsa::Database {}

/// The concrete database owned by the analysis host. Cloning it is Salsa's cheap snapshot for read-only work.
///
/// **A snapshot is a transaction boundary, not a long-lived cache.** In Salsa 0.29 a cloned database prevents an
/// input write until every clone is dropped. Keep snapshots request-scoped and cancellable; a long-running query
/// that holds one still blocks the next edit. Salsa removes our gate and lock-ordering protocol, not the need to
/// bound how long a request holds its snapshot.
#[salsa::db]
#[derive(Clone, Default)]
pub struct RootDatabase {
    storage: salsa::Storage<Self>,
}

#[salsa::db]
impl salsa::Database for RootDatabase {}

#[salsa::db]
impl CppDb for RootDatabase {}

#[derive(Clone, Default)]
pub struct WorkspaceStatus {
    root: PathBuf,
    pending: usize,
    unreal: bool,
}

/// **A read-only database view plus the input handles current at that revision.** A caller takes this once for a
/// request and passes `snapshot.db()` to tracked functions; `source` maps the stable runtime `FileId` to its Salsa
/// input without looking up a path.
pub struct CppSnapshot {
    db: RootDatabase,
    sources: Arc<HashMap<FileId, SourceFileInput>>,
    renderings: Arc<HashMap<FileId, RenderingInput>>,
    /// Which of those rendering inputs hold a live value. The bounded input cache clears an evicted input's
    /// value without removing its handle; a snapshot must not serve that cleared value as an empty file.
    rendering_live: HashSet<FileId>,
    summaries: Arc<HashMap<String, FileSummaryInput>>,
    cooked: Arc<HashMap<(String, Option<u64>), CookedReadingInput>>,
    unit_closures: Arc<HashMap<String, UnitClosureInput>>,
    unit_closures_table: Option<UnitClosuresInput>,
    root_macros: Option<RootMacrosInput>,
    default_macros: Option<DefaultMacrosInput>,
    workspace_files: Option<WorkspaceFilesInput>,
    workspace_file_map: Option<WorkspaceFileMapInput>,
    workspace_identity: Option<WorkspaceIdentityInput>,
    formatter: Option<FormatterInput>,
    code_lens_config: Option<CodeLensConfigInput>,
    module_interface_overrides: Option<ModuleInterfaceOverridesInput>,
    workspace_status: WorkspaceStatus,
    workspace_cooked_map: Option<WorkspaceCookedMapInput>,
    cooked_states: Arc<HashMap<String, CookedReadingsEntry>>,
    declaration_shapes: Arc<HashMap<String, DeclarationShapeInput>>,
    cooked_shapes: Arc<HashMap<(String, u32), CookedShapeInput>>,
    /// Original project spellings for normalized path keys, mirrored from Session's `project_paths`.
    project_paths: Arc<HashMap<String, PathBuf>>,
    /// The project configuration report the session was built with.
    project_config: Arc<crate::ConfigReport>,
    /// Per-file language config and toolchain predefined macros, published for snapshot semantic classification.
    language_by_path: Arc<HashMap<String, cpp_parser::features::LanguageConfig>>,
    project_language: cpp_parser::ProjectLanguage,
    predefined_macros: Arc<HashMap<String, String>>,
    /// Per-header context choices, keyed by normalized header path.
    header_context_overrides: Arc<HashMap<String, PathBuf>>,
    /// The `FileProvider` map over this snapshot's sources, built on first use. References and macro-reference
    /// search both build the whole map before running; per request it is the same map every time.
    snapshot_files_cache: std::sync::OnceLock<Arc<SnapshotFiles>>,
}

impl CppSnapshot {
    pub fn db(&self) -> &RootDatabase {
        &self.db
    }

    fn snapshot_files(&self) -> Arc<SnapshotFiles> {
        Arc::clone(self.snapshot_files_cache.get_or_init(|| {
            let mut texts = HashMap::new();
            for input in self.sources.values() {
                texts.insert(
                    index::project::normalize(input.path(self.db())),
                    Arc::clone(input.text(self.db())),
                );
            }
            Arc::new(SnapshotFiles { texts })
        }))
    }

    pub fn source(&self, id: FileId) -> Option<SourceFileInput> {
        self.sources.get(&id).copied()
    }

    /// The per-file rendering input handle, **only while the input carries a live rendering**. The handle itself
    /// remains after the bounded input cache clears an unused rendering value (it then carries an empty
    /// `RenderedCooked`), so the handle is not what a reader may ask for: `parsed_rendering` on a cleared input
    /// would answer an empty `FileView`, which snapshot handlers treated as a real, empty file. Evicted inputs
    /// answer `None` here — the missing rendering, never a made-up empty one. Reinstall it via `put_rendering`
    /// (the Session's cook cache does this on demand); then this returns `Some` again.
    pub fn rendering(&self, id: FileId) -> Option<RenderingInput> {
        self.rendering_live
            .contains(&id)
            .then(|| self.renderings.get(&id).copied())?
    }

    /// The FileId registered for a client path, read from the snapshot's immutable identity table.
    pub fn file_id_for_path(&self, path: &Path) -> Option<FileId> {
        let input = self.workspace_identity_input()?;
        let identity = workspace_identity(self.db(), input);
        identity
            .by_path
            .get(&index::project::normalize(path))
            .copied()
    }

    /// The parsed FileView of a published rendering, without taking the Session read lock.
    pub fn view_of(&self, id: FileId) -> Option<FileView> {
        let input = self.rendering(id)?;
        let parsed = parsed_rendering(self.db(), input);
        Some(FileView::from_parsed(parsed.clone()))
    }

    pub fn view(&self, path: &Path) -> Option<FileView> {
        self.view_of(self.file_id_for_path(path)?)
    }

    /// The VFS-shaped snapshot of one published source: id, path, text and its line index.
    ///
    /// The line index comes from the tracked [`line_index`] query, not from a fresh parse: handlers ask for a
    /// `VfsFile` once per result location, so rebuilding the index here made every location O(file bytes).
    pub fn file(&self, id: FileId) -> Option<VfsFile> {
        let input = self.source(id)?;
        let text = Arc::clone(input.text(self.db()));
        Some(VfsFile {
            id: input.id(self.db()),
            path: input.path(self.db()).clone(),
            line_index: line_index(self.db(), input).clone(),
            text,
            open: input.open(self.db()),
        })
    }

    pub fn written_file(&self, id: FileId) -> Option<WrittenFile> {
        let input = self.source(id)?;
        Some(written_file(self.db(), input).clone())
    }

    pub fn folding_ranges(&self, id: FileId) -> Option<Vec<folding::Fold>> {
        let written = self.written_file(id)?;
        Some(folding::folding_ranges_with_directives(
            &written.tokens.source,
            &written.tokens.tokens,
            &written.directives,
        ))
    }

    pub fn formatting_formatter(&self) -> Option<String> {
        Some(self.formatter?.formatter(self.db()).clone())
    }

    /// The project configuration report this snapshot was built from.
    pub fn project_config(&self) -> Arc<crate::ConfigReport> {
        Arc::clone(&self.project_config)
    }

    /// The per-file language configuration published at Session install (the input Semantic classification's
    /// predefined-macro check used to read from Session's per-file config memo).
    pub fn language_config_for(&self, path: &Path) -> Option<cpp_parser::features::LanguageConfig> {
        self.language_by_path
            .get(path.to_string_lossy().as_ref())
            .cloned()
    }

    /// **A macro predefined by the standard or the toolchain**, with the same three sources
    /// `Session::predefined_macro` checks (standard's own, position-dependent, toolchain -dM table).
    pub fn predefined_macro(&self, name: &str, path: &Path) -> Option<String> {
        let language = self.language_config_for(path)?;
        if let Some(value) = crate::session::the_standards_own_macro(name, &language) {
            return Some(value);
        }
        if crate::session::a_macro_whose_value_depends_on_the_use(name) {
            return Some(String::new());
        }
        self.predefined_macros.get(name).cloned()
    }

    pub fn project_language(&self) -> cpp_parser::ProjectLanguage {
        self.project_language
    }

    /// **The macro names in force where a file is read** — the snapshot counterpart of
    /// `ProjectIndex::macro_names_in_force`.
    pub fn macro_names_in_force(&self, path: &Path) -> Option<Arc<HashSet<String>>> {
        let workspace = self.workspace_file_map_input()?;
        let root = PathKey::new(self.db(), index::project::normalize(path));
        Some(workspace_macro_names_in_force(
            self.db(),
            workspace,
            self.root_macros?,
            self.default_macros?,
            self.module_interface_overrides?,
            root,
        ))
    }

    pub fn pending(&self) -> usize {
        self.workspace_status.pending
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_status.root
    }

    pub fn unreal_enabled(&self) -> bool {
        self.workspace_status.unreal
    }

    pub fn visible_walk(&self, from: &Path) -> Option<Arc<VisibilityWalkResult>> {
        let workspace_files = self.workspace_files_input()?;
        let workspace = self.workspace_file_map_input()?;
        let unit_closures = self.unit_closures_table_input()?;
        let root = PathKey::new(self.db(), index::project::normalize(from));
        Some(workspace_visibility_walk(
            self.db(),
            workspace_files,
            workspace,
            unit_closures,
            self.root_macros?,
            self.default_macros?,
            self.module_interface_overrides?,
            root,
        ))
    }

    /// The ordered include/module closure of `from`, without an implicit host snapshot.
    pub fn visible_files(&self, from: &Path) -> Option<Vec<(String, IncludeVisibility)>> {
        let from = index::project::normalize(from);
        let walk = self.visible_walk(Path::new(&from))?;
        let mut order = Vec::with_capacity(walk.seen.visibility.len() + 1);
        order.push((from.clone(), IncludeVisibility::Unconditional));
        order.extend(
            walk.seen
                .visibility
                .iter()
                .filter(|(path, _)| **path != from)
                .map(|(path, visibility)| (path.clone(), *visibility)),
        );
        Some(order)
    }

    pub fn visible_declarations_named(
        &self,
        visible_from: &Path,
        names: &[&str],
        accepts: &impl Fn(&DeclFact) -> bool,
    ) -> Vec<index::project::VisibleDeclaration> {
        index::project::visible_declarations_with(
            self,
            visible_from,
            accepts,
            usize::MAX,
            index::project::Narrow::Named(names),
            false,
        )
    }

    pub fn fact_ref_matching(
        &self,
        path: &Path,
        fact: &DeclFact,
    ) -> Option<index::project::FactRef> {
        let file = self.file_id_of_path(path)?;
        let key = index::project::normalize(path);
        // **The summary first**, because it is the arena that outlives a cook — a file cooked again replaces its
        // readings in place, while the summary is what a query without a program falls back to.
        let summary = self
            .file_summary_input(&key)
            .map(|input| file_summary(self.db(), input));
        let summary = summary.as_deref();
        let cooked_state = self.cooked_state(key);
        let readings: Vec<(u32, &[DeclFact])> = cooked_state
            .as_ref()
            .map(|readings| {
                readings
                    .every()
                    .map(|(reading, cooked)| (reading, cooked.declarations.as_slice()))
                    .collect()
            })
            .unwrap_or_default();
        let arenas = || {
            summary
                .map(|summary| (0u32, summary.declarations.as_slice()))
                .into_iter()
                .chain(readings.iter().copied())
        };

        for (reading, facts) in arenas() {
            if let Some(at) = facts
                .iter()
                .position(|candidate| std::ptr::eq(candidate, fact))
            {
                return Some(index::project::FactRef {
                    file,
                    reading,
                    fact: index::project::DeclFactId::from_index(at),
                });
            }
        }
        for (reading, facts) in arenas() {
            if let Some(at) = facts.iter().position(|candidate| candidate == fact) {
                return Some(index::project::FactRef {
                    file,
                    reading,
                    fact: index::project::DeclFactId::from_index(at),
                });
            }
        }
        let named = |candidate: &DeclFact| {
            candidate.name == fact.name
                && candidate.name_range == fact.name_range
                && candidate.kind == fact.kind
                && candidate.scope == fact.scope
        };
        for (reading, facts) in arenas() {
            if let Some(at) = facts.iter().position(named) {
                return Some(index::project::FactRef {
                    file,
                    reading,
                    fact: index::project::DeclFactId::from_index(at),
                });
            }
        }
        let at_the_site = |candidate: &DeclFact| {
            candidate.name == fact.name && candidate.name_range == fact.name_range
        };
        for (reading, facts) in arenas() {
            if let Some(at) = facts.iter().position(at_the_site) {
                return Some(index::project::FactRef {
                    file,
                    reading,
                    fact: index::project::DeclFactId::from_index(at),
                });
            }
        }
        // **A shape whose ranges are in a rendering's coordinates, not the file's.** A binding-derived fact comes
        // from the tree the cursor is in, and a rendering's whitespace is not the file's — the cook collapses it, so
        // an offset from that tree can name a different place in the file. The declaration's own identity is still
        // exact, so the arena entry is found by comparing the fields that make it the declaration it is. Only a
        // **unique** match counts: two candidates that agree in every one of these fields are two declarations this
        // cannot tell apart, and answering either would be a guess.
        let by_identity = |candidate: &DeclFact| {
            candidate.name == fact.name
                && candidate.kind == fact.kind
                && candidate.scope == fact.scope
                && candidate.parameter_list() == fact.parameter_list()
                && candidate.type_of == fact.type_of
                && candidate.returns == fact.returns
                && candidate.requires_clause() == fact.requires_clause()
                && candidate.parameters() == fact.parameters()
                && candidate.modifiers == fact.modifiers
        };
        // Only a **unique** match counts: two declarations in one arena that agree in every one of these fields are
        // two this cannot tell apart, and answering either would be a guess. The same declaration read twice — the
        // file's summary and its cooked reading — is one declaration, so the first arena that holds it answers.
        let mut chosen: Option<(u32, usize)> = None;
        for (reading, facts) in arenas() {
            let mut matching = facts
                .iter()
                .enumerate()
                .filter(|(_, candidate)| by_identity(candidate))
                .map(|(at, _)| at);
            let Some(at) = matching.next() else {
                continue;
            };
            if matching.next().is_some() {
                return None;
            }
            chosen.get_or_insert((reading, at));
        }
        chosen.map(|(reading, at)| index::project::FactRef {
            file,
            reading,
            fact: index::project::DeclFactId::from_index(at),
        })
    }

    fn definition_from_binding(
        &self,
        path: &Path,
        binding: crate::Binding,
        scope: Option<String>,
        local: bool,
        to_file: &dyn Fn(usize) -> Option<usize>,
    ) -> Option<ProjectDefinition> {
        let mut shaped = index::project::fact_from_a_binding(binding, scope, local);
        if let Some(start) = to_file(shaped.name_range.start_offset) {
            shaped.name_range = cpp_parser::SourceRange::new(start, shaped.name_range.length);
        }
        if let Some(start) = to_file(shaped.range.start_offset) {
            shaped.range = cpp_parser::SourceRange::new(start, shaped.range.length);
        }
        let reference = self.fact_ref_matching(path, &shaped)?;
        Some(ProjectDefinition {
            file: reference.file,
            fact: reference,
        })
    }

    pub fn members_of(&self, view: &FileView, written_type: &str) -> Option<Known<MemberList>> {
        if self.unreal_enabled() || written_type.is_empty() || written_type.contains('<') {
            return None;
        }
        // **The direct, non-template case** is a scoped declaration query. Bases, template substitution and
        // generated members still live in the member walk; when this conservative list has no entry the
        // caller falls back to Session rather than receiving an incomplete list.
        let declarations = index::project::visible_declarations_with(
            self,
            &view.path,
            &|fact: &DeclFact| fact.scope.as_deref() == Some(written_type) && !fact.local,
            usize::MAX,
            index::project::Narrow::Scoped(written_type),
            false,
        );
        if declarations.is_empty() {
            return None;
        }
        let members = declarations
            .into_iter()
            .map(|declaration| ProjectMember {
                fact: declaration.reference,
                substitution: None,
                declared_in: written_type.to_string(),
                depth: 0,
                ambiguous: false,
            })
            .collect();
        Some(Known::Yes(MemberList {
            members,
            unlisted: Vec::new(),
        }))
    }

    pub fn code_lens_config(&self) -> Option<Option<bool>> {
        Some(self.code_lens_config?.enabled(self.db()))
    }

    /// Exact inactive spans and the assumed-undefined count from the published rendering.
    pub fn inactive_regions(&self, id: FileId) -> Option<(Vec<cpp_parser::SourceRange>, usize)> {
        let input = self.rendering(id)?;
        let rendered = &input.rendered(self.db()).0;
        Some((rendered.inactive_exact.clone(), rendered.assumed_undefined))
    }

    pub fn summary(&self, path: &Path) -> Option<Arc<FileSummary>> {
        let input = self.file_summary_input(&index::project::normalize(path))?;
        Some(file_summary(self.db(), input))
    }

    pub fn module_interfaces(&self) -> Arc<HashMap<String, String>> {
        let Some(workspace) = self.workspace_file_map_input() else {
            return Arc::new(HashMap::new());
        };
        if let Some(overrides) = self.module_interface_overrides {
            return workspace_module_interfaces(self.db(), workspace, overrides);
        }
        let mut interfaces = HashMap::new();
        for (path, input) in workspace.files(self.db()).iter() {
            let summary = file_summary(self.db(), *input);
            if summary.modules.is_interface
                && let Some(module) = &summary.modules.module
            {
                let full = match &summary.modules.partition {
                    Some(partition) => format!("{module}:{partition}"),
                    None => module.to_string(),
                };
                interfaces.insert(full, path.clone());
            }
        }
        Arc::new(interfaces)
    }

    /// Workspace symbol search over the snapshot's Salsa-published posting and spelling inputs.
    pub fn symbols_matching(&self, query: &str, limit: usize) -> Option<Vec<ProjectSymbol>> {
        let workspace = self.workspace_files_input()?;
        let cooked = self.workspace_cooked_map_input()?;
        let names = workspace_symbol_spellings(self.db(), workspace, cooked);
        Some(index::project::symbols_matching_with(
            &names,
            |spelling| {
                let wanted = NameKey::new(self.db(), spelling.to_string());
                workspace_postings_for_name(self.db(), workspace, cooked, wanted)
                    .as_ref()
                    .clone()
            },
            |posting| self.resolve_posting(posting),
            |file| self.default_reading_for(file),
            query,
            limit,
        ))
    }

    pub fn definition_by_name(&self, name: &str, from: &Path) -> Option<Known<ProjectDefinition>> {
        self.workspace_files_input()?;
        Some(index::project::definition_with(self, name, from))
    }

    pub fn definitions_by_name(
        &self,
        name: &str,
        from: &Path,
    ) -> Option<Known<ProjectDefinitions>> {
        self.workspace_files_input()?;
        Some(index::project::definitions_with(self, name, from))
    }

    pub fn definitions_in_scope(
        &self,
        name: &str,
        from: &Path,
    ) -> Option<Known<ProjectDefinitions>> {
        self.workspace_files_input()?;
        Some(index::project::definitions_in_scope_with(self, name, from))
    }

    pub fn definition_where_written(
        &self,
        written: &str,
        in_scope: Option<&str>,
        visible_from: &Path,
    ) -> Option<Known<ProjectDefinition>> {
        self.workspace_files_input()?;
        Some(index::project::definition_where_written_with(
            self,
            written,
            in_scope,
            visible_from,
        ))
    }

    pub fn kind_of(
        &self,
        name: &str,
        visible_from: &Path,
    ) -> Option<Known<index::project::IndexedKind>> {
        self.workspace_files_input()?;
        Some(index::project::kind_of_with(self, name, visible_from))
    }

    pub fn definition_parts(&self, definition: &ProjectDefinition) -> Option<(PathBuf, DeclFact)> {
        Some((
            self.path_of_file_id(definition.file)?,
            self.fact_of_ref(definition.fact)?,
        ))
    }

    fn path_of_file_id(&self, file: FileId) -> Option<PathBuf> {
        let identity = workspace_identity(self.db(), self.workspace_identity_input()?);
        let key = identity.by_id.get(&file).cloned().or_else(|| {
            index::project::fallback_sequence(file)
                .and_then(|sequence| identity.order.get(&sequence).cloned())
        })?;
        if let Some(spelled) = self.project_paths.get(&key) {
            return Some(spelled.clone());
        }
        Some(match self.file_summary_input(&key) {
            Some(input) => file_summary(self.db(), input).path.clone(),
            None => PathBuf::from(key),
        })
    }

    /// Resolve one index fact directly from the snapshot's published summary/cooked inputs. Synthetic and view-only
    /// facts do not live in those inputs; callers that need them still use the Session path.
    pub fn fact_of_ref(&self, reference: index::project::FactRef) -> Option<DeclFact> {
        if reference.reading == index::project::FactRef::SYNTHETIC_READING {
            return None;
        }
        let path = self.path_of_file_id(reference.file)?;
        let key = index::project::normalize(&path);
        if reference.reading == 0 {
            let input = self.file_summary_input(&key)?;
            return file_summary(self.db(), input)
                .declarations
                .get(reference.fact.index())
                .cloned();
        }
        let input = self.cooked_readings_state_input(&key)?;
        cooked_readings_state(self.db(), input)
            .reading(reference.reading)?
            .declarations
            .get(reference.fact.index())
            .cloned()
    }

    pub fn member_name(&self, member: &ProjectMember) -> String {
        self.fact_of_ref(member.fact)
            .map_or_else(String::new, |fact| fact.name.to_string())
    }

    pub fn member_type_spelling(&self, member: &ProjectMember) -> Option<String> {
        let fact = self.fact_of_ref(member.fact)?;
        let written = fact.type_of.computed()?.to_string();
        Some(match &member.substitution {
            Some(substitution) => substitution.applied_to_spelling(&written, &fact),
            None => written,
        })
    }

    pub fn member_returns_spelling(&self, member: &ProjectMember) -> Option<String> {
        let fact = self.fact_of_ref(member.fact)?;
        let written = fact.returns.computed()?.to_string();
        Some(match &member.substitution {
            Some(substitution) => substitution.applied_to_spelling(&written, &fact),
            None => written,
        })
    }

    pub fn files_defining_macro(&self, name: &str) -> Option<Vec<PathBuf>> {
        let workspace = self.workspace_files_input()?;
        let wanted = NameKey::new(self.db(), name.to_string());
        Some(
            workspace_files_defining_macro(self.db(), workspace, wanted)
                .as_ref()
                .clone(),
        )
    }

    pub fn every_fact_named(&self, name: &str) -> Option<Vec<(PathBuf, DeclFact)>> {
        let workspace = self.workspace_files_input()?;
        let cooked = self.workspace_cooked_map_input()?;
        let wanted = NameKey::new(self.db(), name.to_string());
        Some(
            workspace_every_fact_named(self.db(), workspace, cooked, wanted)
                .as_ref()
                .clone(),
        )
    }

    pub fn includers_of(&self, path: &Path) -> Option<Vec<PathBuf>> {
        let workspace = self.workspace_file_map_input()?;
        let included_by = workspace_included_by(self.db(), workspace);
        Some(
            included_by
                .get(&index::project::normalize(path))
                .map(|includers| includers.iter().map(PathBuf::from).collect())
                .unwrap_or_default(),
        )
    }

    fn resolve_posting(
        &self,
        posting: index::names::Posting,
    ) -> Option<(Arc<FileSummary>, DeclFact)> {
        let identity = workspace_identity(self.db(), self.workspace_identity_input()?);
        let key = identity.order.get(&posting.file)?;
        let input = self.file_summary_input(key)?;
        let summary = file_summary(self.db(), input);
        let fact = if posting.reading == 0 {
            summary.declarations.get(posting.index())?.clone()
        } else {
            let input = self.cooked_readings_state_input(key)?;
            cooked_readings_state(self.db(), input)
                .reading(posting.reading)?
                .declarations
                .get(posting.index())?
                .clone()
        };
        Some((summary, fact))
    }

    fn default_reading_for(&self, sequence: u32) -> u32 {
        self.reading_for(sequence, None)
    }

    pub fn reading_for(&self, sequence: u32, asking: Option<u64>) -> u32 {
        let Some(identity) = self
            .workspace_identity_input()
            .map(|input| workspace_identity(self.db(), input))
        else {
            return 0;
        };
        let Some(key) = identity.order.get(&sequence) else {
            return 0;
        };
        let Some(input) = self.cooked_readings_state_input(key) else {
            return 0;
        };
        cooked_readings_state(self.db(), input).reading_for(asking)
    }

    pub fn program_that_read(&self, path: &Path) -> Option<u64> {
        let module_interfaces = self.module_interfaces();
        if let Some(summary) = self.summary(path) {
            for imported in &summary.modules.imports {
                let Some(interface) = module_interfaces.get(imported.target.as_ref()) else {
                    continue;
                };
                if let Some(program) = self
                    .cooked_state(index::project::normalize(Path::new(interface)))
                    .and_then(|readings| readings.asking_program())
                {
                    return Some(program);
                }
            }
        }
        self.cooked_state(index::project::normalize(path))
            .and_then(|readings| readings.asking_program())
    }

    fn cooked_state(&self, key: String) -> Option<Arc<index::project::Readings>> {
        let input = self.cooked_readings_state_input(&key)?;
        Some(cooked_readings_state(self.db(), input))
    }

    pub fn file_id_of_path(&self, path: &Path) -> Option<FileId> {
        let identity = self
            .workspace_identity_input()
            .map(|input| workspace_identity(self.db(), input))?;
        let path = index::project::normalize(path);
        if let Some(id) = identity.by_path.get(&path) {
            return Some(*id);
        }
        let sequence = identity.sequence.get(&path).copied()?;
        index::project::fallback_file_id(sequence)
    }

    pub fn all_summaries(&self) -> Option<Vec<(PathBuf, Arc<FileSummary>)>> {
        self.workspace_files_input()?;
        let identity = workspace_identity(self.db(), self.workspace_identity_input()?);
        let mut summaries = Vec::new();
        for key in identity.order.values() {
            let input = self.file_summary_input(key)?;
            let summary = file_summary(self.db(), input);
            summaries.push((summary.path.clone(), summary));
        }
        Some(summaries)
    }

    pub fn definitions_at(
        &self,
        view: &FileView,
        offset: file::coordinates::ReadingOffset,
    ) -> Option<Known<ProjectDefinitions>> {
        self.workspace_files_input()?;
        let offset = offset.get();
        if sema::resolve::member_access_at(&view.root, offset).is_some() {
            return None;
        }
        let name = match sema::resolve::definitions_at(&view.scopes, &view.root, offset) {
            Known::Yes(mut candidates) => {
                if candidates.len() != 1 {
                    return None;
                }
                let binding = candidates.remove(0);
                let scope = index::project::the_scope_of_the_answer(
                    &view.scopes,
                    &view.root,
                    offset,
                    &binding,
                );
                let local = view.scopes.declares_a_local(binding.scope);
                let name = binding.name.text().to_string();
                let to_file = |at: usize| {
                    view.file_offset_of(file::coordinates::ReadingOffset::new(at))
                        .map(|in_the_file| in_the_file.get())
                };
                return Some(
                    match self.definition_from_binding(&view.path, binding, scope, local, &to_file)
                    {
                        Some(found) => Known::Yes(ProjectDefinitions::one(found)),
                        None => Known::Unknown(crate::UnknownReason::NotDeclaredHere(Box::from(
                            name.as_str(),
                        ))),
                    },
                );
            }
            Known::Unknown(crate::UnknownReason::NotDeclaredHere(name)) => name,
            _ => return None,
        };
        let qualified_definition =
            index::project::inside_a_definition_written_with_a_qualifier(&view.root, offset);
        let answer = if qualified_definition {
            index::project::definitions_with(self, &name, &view.path)
        } else {
            index::project::definitions_in_scope_with(self, &name, &view.path)
        };
        let Known::Yes(mut definitions) = answer else {
            return None;
        };
        definitions.found.retain(|definition| {
            let Some(declared_in) = self.path_of_file_id(definition.file) else {
                return false;
            };
            let Some(fact) = self.fact_of_ref(definition.fact) else {
                return false;
            };
            declared_in != view.path || fact.name_range.start_offset <= offset
        });
        if definitions.found.is_empty() {
            return Some(Known::No);
        }
        Some(Known::Yes(definitions))
    }

    pub fn returns_spelling_of(&self, fact: &DeclFact) -> Option<String> {
        fact.returns.computed().map(|spelling| spelling.to_string())
    }

    /// **The full type engine on published snapshot inputs.** The `TypeIndex` implementation above lets
    /// `type_of_expression_memoed` run unchanged over `&CppSnapshot`; the declaring closure reads other files through
    /// `CppSnapshot::view`. This replaces the earlier hand-written simple-expression subset with the same answer
    /// `Session::type_at` gives (including members, templates, overloads and aliases), for every expression the
    /// published snapshot can see.
    pub fn type_at(
        &self,
        view: &FileView,
        offset: file::coordinates::ReadingOffset,
    ) -> Option<Known<ExpressionType>> {
        let memo = index::project::TypeMemo::sharing(view.shapes());
        Some(self.type_at_with(&memo, view, offset))
    }

    /// [`CppSnapshot::type_at`] with a request-shared [`index::project::TypeMemo`], the same shape
    /// `Session::type_at_with` has. Inlay hints share one memo over many expressions of a view.
    pub fn type_at_with(
        &self,
        memo: &index::project::TypeMemo,
        view: &FileView,
        offset: file::coordinates::ReadingOffset,
    ) -> Known<ExpressionType> {
        let Some(expression) = sema::resolve::expression_at(&view.root, offset.get()) else {
            return Known::No;
        };
        let written = expression.text().to_string().trim().to_string();
        match index::project::type_of_expression_memoed(
            memo,
            memo.shapes(),
            self,
            &mut |path| self.view(path),
            &view.scopes,
            &view.root,
            &view.path,
            &expression,
            0,
        ) {
            Known::Yes((type_of, file)) => Known::Yes(ExpressionType {
                expression: written,
                type_of: type_of.to_string(),
                type_value: Some(type_of),
                file,
            }),
            Known::Unknown(reason) => Known::Unknown(reason),
            Known::No => Known::No,
        }
    }

    pub fn header_at(
        &self,
        view: &FileView,
        offset: file::coordinates::FileOffset,
    ) -> Option<Known<HeaderTarget>> {
        self.workspace_files_input()?;
        let source = view.written_text().unwrap_or(view.source.as_ref());
        Some(index::project::header_at_in_summary(
            self.summary(&view.path),
            offset.get(),
            source,
        ))
    }

    fn project_file_exists(&self, path: &Path) -> bool {
        path.exists() || self.summary(path).is_some() || self.file_id_of_path(path).is_some()
    }

    /// The Session's original spelling of a project path when it is known.
    pub fn project_path(&self, path: &Path) -> PathBuf {
        self.project_paths
            .get(&index::project::normalize(path))
            .cloned()
            .unwrap_or_else(|| path.to_path_buf())
    }

    fn configured_header_context(&self, path: &Path) -> Option<PathBuf> {
        let config = self.project_config();
        let root = self.workspace_root();
        let relative = path
            .strip_prefix(root)
            .ok()
            .map(|inside| inside.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| path.to_string_lossy().replace('\\', "/"));
        let written = config
            .config
            .header_context
            .iter()
            .find(|(header, _)| {
                let header = header.replace('\\', "/");
                header == relative
                    || path == Path::new(header.as_str())
                    || header == path.to_string_lossy().replace('\\', "/")
            })
            .map(|(_, source)| source.clone())?;
        let chosen = PathBuf::from(written.replace('\\', "/"));
        let chosen = if chosen.is_absolute() {
            chosen
        } else {
            root.join(chosen)
        };
        self.project_file_exists(&chosen).then_some(chosen)
    }

    fn source_beside_a_header(&self, path: &Path) -> Option<PathBuf> {
        if !matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("h" | "hh" | "hpp" | "hxx" | "h++")
        ) {
            return None;
        }
        let stem = path.file_stem()?;
        for extension in ["cpp", "cc", "cxx", "c++", "c"] {
            let candidate =
                path.with_file_name(format!("{}.{}", stem.to_string_lossy(), extension));
            if self.project_file_exists(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    /// The chosen translation unit for a header, using published overrides, project config,
    /// sibling source and the snapshot include graph.
    pub fn header_context_of(&self, path: &Path) -> Option<PathBuf> {
        let key = index::project::normalize(path);
        if let Some(chosen) = self.header_context_overrides.get(&key) {
            if self.project_file_exists(chosen) {
                return Some(chosen.clone());
            }
        }
        if let Some(chosen) = self.configured_header_context(path) {
            return Some(chosen);
        }
        if let Some(sibling) = self.source_beside_a_header(path) {
            return Some(sibling);
        }
        let project: HashSet<String> = self
            .all_summaries()
            .unwrap_or_default()
            .into_iter()
            .map(|(path, _)| index::project::normalize(&path))
            .collect();
        let mut seen: HashSet<PathBuf> = HashSet::from([path.to_path_buf()]);
        let mut level = self.includers_of(path).unwrap_or_default();
        while !level.is_empty() {
            level.sort();
            level.dedup();
            if let Some(root) = level.iter().find(|candidate| {
                project.contains(&index::project::normalize(candidate))
                    && self.includers_of(candidate).unwrap_or_default().is_empty()
            }) {
                return Some(root.clone());
            }
            let mut next: Vec<PathBuf> = Vec::new();
            for includer in &level {
                if !seen.insert(includer.clone()) {
                    continue;
                }
                next.extend(self.includers_of(includer).unwrap_or_default());
            }
            level = next;
        }
        None
    }

    /// The units that can read a header, in the Session's chosen-first order, with include ranges.
    pub fn header_context_sites(&self, file: &Path) -> Vec<crate::HeaderContextSite> {
        if CompilerConfig::states_its_own_family(file) {
            return Vec::new();
        }
        let mut units: Vec<PathBuf> = Vec::new();
        if let Some(chosen) = self.configured_header_context(file) {
            units.push(chosen);
        }
        if let Some(sibling) = self.source_beside_a_header(file) {
            units.push(sibling);
        }
        let mut includers = self.includers_of(file).unwrap_or_default();
        includers.sort();
        units.extend(includers);
        let mut seen: HashSet<String> = HashSet::new();
        let mut sites: Vec<crate::HeaderContextSite> = Vec::new();
        for includer in units {
            let key = index::project::normalize(&includer);
            if key == index::project::normalize(file) || !seen.insert(key) {
                continue;
            }
            let at = self.summary(&includer).and_then(|summary| {
                let wanted = index::project::normalize(file);
                summary
                    .includes
                    .iter()
                    .find(|include| {
                        include
                            .resolved
                            .as_deref()
                            .is_some_and(|resolved| index::project::normalize(resolved) == wanted)
                    })
                    .map(|include| include.range)
            });
            sites.push(crate::HeaderContextSite { includer, at });
        }
        if let Some(chosen) = self.header_context_of(file)
            && let Some(at) = sites.iter().position(|site| {
                index::project::normalize(&site.includer) == index::project::normalize(&chosen)
            })
        {
            let chosen = sites.remove(at);
            sites.insert(0, chosen);
        }
        sites
    }

    /// **What an import names, if its module interface is in the snapshot.**
    pub fn module_unit_at(
        &self,
        view: &FileView,
        offset: file::coordinates::ReadingOffset,
    ) -> Option<crate::ModuleUnitTarget> {
        let summary = self.summary(&view.path)?;
        let info = crate::ModuleInfo::from_tree(&view.root);
        let (position, import) = info.imports.iter().enumerate().find(|(_, import)| {
            let at = offset.get();
            import.range.start_offset <= at && at < import.range.end_offset()
        })?;
        match &import.target {
            crate::ImportTarget::Partition(name) => {
                let nth = info.imports[..position]
                    .iter()
                    .filter(|earlier| earlier.target.partition_name().is_some())
                    .count();
                let file = summary.modules.partitions.get(nth)?.target.clone();
                let owner = summary.modules.module.as_deref().unwrap_or_default();
                Some(crate::ModuleUnitTarget {
                    file,
                    name: format!("{owner}:{name}"),
                })
            }
            crate::ImportTarget::Module(name) => {
                let interfaces = self.module_interfaces();
                let file = interfaces.get(name.as_ref()).map(PathBuf::from)?;
                Some(crate::ModuleUnitTarget {
                    file,
                    name: name.to_string(),
                })
            }
            crate::ImportTarget::HeaderUnit { .. } => None,
        }
    }

    pub fn symbol_references_of(
        &self,
        fact: &DeclFact,
        file: PathBuf,
        budget: ReferenceBudget,
    ) -> Option<Known<SymbolReferences>> {
        self.workspace_files_input()?;
        let files = self.snapshot_files();
        let symbol = SymbolToFind::of(fact, file);
        Some(index::references::symbol_references_with(
            files.as_ref(),
            |name| self.every_fact_named(name).unwrap_or_default(),
            |name, from| self.files_declaring_paths(name, from),
            |path| self.importers_of_the_module_of(path).unwrap_or_default(),
            |path| self.includers_of(path).unwrap_or_default(),
            &symbol,
            budget,
        ))
    }

    fn files_declaring_paths(&self, name: &str, visible_from: &Path) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .files_declaring(name, visible_from)
            .into_iter()
            .map(|declaration| declaration.file)
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    pub fn files_declaring(
        &self,
        name: &str,
        visible_from: &Path,
    ) -> Vec<index::project::VisibleDeclaration> {
        index::project::files_declaring_with(self, name, visible_from)
    }

    pub fn importers_of_the_module_of(&self, path: &Path) -> Option<Vec<PathBuf>> {
        let summary = self.summary(path)?;
        let Some(module) = summary.modules.module.as_deref() else {
            return Some(Vec::new());
        };
        let summaries = self.all_summaries()?;
        Some(
            summaries
                .into_iter()
                .filter(|(_, other)| {
                    other
                        .modules
                        .imports
                        .iter()
                        .any(|imported| imported.target.as_ref() == module)
                })
                .map(|(path, _)| path)
                .collect(),
        )
    }

    pub fn macro_references_at_written(
        &self,
        written: &TokensOf,
        offset: file::coordinates::FileOffset,
    ) -> Option<Known<MacroReferences>> {
        self.workspace_files_input()?;
        let at = offset.get();
        let token = written.tokens.iter().find(|token| {
            token.kind == cpp_parser::CppTokenKind::Identifier
                && token.range.start_offset <= at
                && at < token.range.end_offset()
        })?;
        let name = written
            .source
            .get(token.range.start_offset..token.range.end_offset())?;
        let files = self.snapshot_files();
        Some(index::references::macro_references_with(
            files.as_ref(),
            |name| self.files_defining_macro(name).unwrap_or_default(),
            |path| self.includers_of(path).unwrap_or_default(),
            |path| self.summary(path),
            |name, path| {
                self.macro_environment(name, path).unwrap_or_else(|| {
                    index::project::MacroEnvironment {
                        name: name.to_string(),
                        candidates: Vec::new(),
                    }
                })
            },
            name,
            ReferenceBudget::default(),
        ))
    }

    pub fn macro_signature_at(
        &self,
        written: &TokensOf,
        offset: file::coordinates::FileOffset,
    ) -> Option<signature::CallSignature> {
        self.workspace_files_input()?;
        signature::a_macro_signature_with(
            &|name, path, at| self.macro_definition(name, path, at).unwrap_or(Known::No),
            &written.source,
            &written.path,
            offset.get(),
            &mut |path| self.view(path),
        )
    }

    pub fn macro_environment(
        &self,
        name: &str,
        visible_from: &Path,
    ) -> Option<index::project::MacroEnvironment> {
        let workspace_files = self.workspace_files_input()?;
        let workspace = self.workspace_file_map_input()?;
        let root = PathKey::new(self.db(), index::project::normalize(visible_from));
        let wanted = NameKey::new(self.db(), name.to_string());
        Some(
            workspace_macro_environment(
                self.db(),
                workspace_files,
                workspace,
                self.root_macros?,
                self.default_macros?,
                self.module_interface_overrides?,
                root,
                wanted,
            )
            .as_ref()
            .clone(),
        )
    }

    pub fn macros_at(&self, path: &Path, offset: usize) -> include::graph::Marked {
        let Some(workspace) = self.workspace_file_map_input() else {
            return include::graph::Marked::default();
        };
        let (Some(root_macros), Some(default_macros), Some(overrides)) = (
            self.root_macros,
            self.default_macros,
            self.module_interface_overrides,
        ) else {
            return include::graph::Marked::default();
        };
        let root = PathKey::new(self.db(), index::project::normalize(path));
        workspace_macro_state_at(
            self.db(),
            workspace,
            root_macros,
            default_macros,
            overrides,
            root,
            offset,
        )
        .as_ref()
        .clone()
    }

    pub fn macro_definition(
        &self,
        name: &str,
        visible_from: &Path,
        offset: usize,
    ) -> Option<Known<crate::ProjectMacro>> {
        let environment = self.macro_environment(name, visible_from)?;
        Some(match environment.at(offset) {
            Known::Yes(found) => Known::Yes(crate::ProjectMacro {
                file: found.file.clone(),
                fact: found.fact.clone(),
            }),
            Known::Unknown(reason) => Known::Unknown(reason),
            Known::No => Known::No,
        })
    }

    pub fn signatures_at(
        &self,
        view: &FileView,
        offset: file::coordinates::ReadingOffset,
    ) -> Option<Vec<signature::CallSignature>> {
        signature::signatures_at_in_snapshot(self, view, offset.get())
    }

    pub fn file_summary_input(&self, path: &str) -> Option<FileSummaryInput> {
        self.summaries.get(path).copied()
    }

    pub fn cooked_readings(&self, path: &str) -> Vec<CookedReadingInput> {
        self.cooked
            .iter()
            .filter(|((held, _), _)| held == path)
            .map(|(_, input)| *input)
            .collect()
    }

    pub fn unit_closure_input(&self, module: &str) -> Option<UnitClosureInput> {
        self.unit_closures.get(module).copied()
    }

    pub fn unit_closures_table_input(&self) -> Option<UnitClosuresInput> {
        self.unit_closures_table
    }

    pub fn root_macros_input(&self) -> Option<RootMacrosInput> {
        self.root_macros
    }

    pub fn default_macros_value(&self) -> Option<Arc<include::graph::Marked>> {
        let input = self.default_macros?;
        Some(default_macros(self.db(), input))
    }

    pub fn workspace_files_input(&self) -> Option<WorkspaceFilesInput> {
        self.workspace_files
    }

    pub fn workspace_file_map_input(&self) -> Option<WorkspaceFileMapInput> {
        self.workspace_file_map
    }

    pub fn workspace_identity_input(&self) -> Option<WorkspaceIdentityInput> {
        self.workspace_identity
    }

    pub fn workspace_cooked_map_input(&self) -> Option<WorkspaceCookedMapInput> {
        self.workspace_cooked_map
    }

    pub fn cooked_readings_state_input(&self, path: &str) -> Option<CookedReadingsInput> {
        self.cooked_states
            .get(path)
            .filter(|entry| entry.active)
            .map(|entry| entry.input)
    }

    pub fn cooked_readings_states(&self) -> Vec<Arc<index::project::Readings>> {
        self.cooked_states
            .values()
            .filter(|entry| entry.active)
            .map(|entry| Arc::clone(&entry.input.state(self.db()).0))
            .collect()
    }

    pub fn declaration_shape_input(&self, path: &str) -> Option<DeclarationShapeInput> {
        self.declaration_shapes.get(path).copied()
    }

    pub fn cooked_shape_input(&self, path: &str, reading: u32) -> Option<CookedShapeInput> {
        self.cooked_shapes
            .get(&(path.to_string(), reading))
            .copied()
    }
}

impl index::project::VisibilityReader for CppSnapshot {
    fn asking_program(&self, path: &Path) -> Option<u64> {
        self.program_that_read(path)
    }

    fn visible_walk(
        &self,
        from: &Path,
    ) -> (
        Arc<index::project::macro_walk::Seen>,
        Arc<Vec<(u32, IncludeVisibility)>>,
    ) {
        match CppSnapshot::visible_walk(self, from) {
            Some(walk) => (Arc::clone(&walk.seen), Arc::clone(&walk.files)),
            None => (
                Arc::new(index::project::macro_walk::Seen::default()),
                Arc::new(Vec::new()),
            ),
        }
    }

    fn identity(&self) -> Option<Arc<WorkspaceIdentity>> {
        self.workspace_identity_input()
            .map(|input| workspace_identity(self.db(), input))
    }

    fn postings_for_name(&self, name: &str) -> Vec<index::names::Posting> {
        let (Some(workspace), Some(cooked)) = (
            self.workspace_files_input(),
            self.workspace_cooked_map_input(),
        ) else {
            return Vec::new();
        };
        let wanted = NameKey::new(self.db(), name.to_string());
        workspace_postings_for_name(self.db(), workspace, cooked, wanted)
            .as_ref()
            .clone()
    }

    fn postings_for_scope(&self, scope: &str) -> Vec<index::names::Posting> {
        let (Some(workspace), Some(cooked)) = (
            self.workspace_files_input(),
            self.workspace_cooked_map_input(),
        ) else {
            return Vec::new();
        };
        let wanted = ScopeKey::new(self.db(), scope.to_string());
        workspace_postings_for_scope(self.db(), workspace, cooked, wanted)
            .as_ref()
            .clone()
    }

    fn summary_at_key(&self, key: &str) -> Option<Arc<FileSummary>> {
        self.file_summary_input(key)
            .map(|input| file_summary(self.db(), input))
    }

    fn reading_for(&self, file: u32, asking: Option<u64>) -> u32 {
        CppSnapshot::reading_for(self, file, asking)
    }

    fn cooked_state_of(&self, key: &str) -> Option<Arc<index::project::Readings>> {
        self.cooked_state(key.to_string())
    }

    fn file_id_of(&self, path: &Path) -> Option<FileId> {
        self.file_id_of_path(path)
    }

    fn macros_at(&self, path: &Path, offset: usize) -> include::graph::Marked {
        self.macros_at(path, offset)
    }

    fn fact(&self, reference: index::project::FactRef) -> Option<DeclFact> {
        self.fact_of_ref(reference)
    }
}

struct SnapshotFiles {
    texts: HashMap<String, Arc<str>>,
}

impl FileProvider for SnapshotFiles {
    fn read(&self, path: &Path) -> Option<String> {
        self.texts
            .get(&index::project::normalize(path))
            .map(|text| text.to_string())
    }

    fn exists(&self, path: &Path) -> bool {
        self.texts.contains_key(&index::project::normalize(path))
    }
}

/// **The sole owner of mutable database state.** One writer calls `put_source`; readers receive [`CppSnapshot`].
///
/// `put_source` updates only fields that actually changed, so an ordinary edit does not create a new revision for
/// every file. The maps are owned here; snapshots share the `Arc<HashMap>` and a Salsa database clone. See
/// [`RootDatabase`] for the snapshot/write-ordering contract.
pub struct CppDatabaseHost {
    db: RootDatabase,
    sources: Arc<HashMap<FileId, SourceFileInput>>,
    /// One rendering input per file, overwritten in place when the cook cache replaces the rendering. Keeping
    /// one input per file avoids retaining every historical rendering while still giving Salsa a stable key.
    renderings: Arc<HashMap<FileId, RenderingInput>>,
    /// The written-text content hash each live RenderingInput was made from. Used by the controller to avoid
    /// serving a rendering after its source text changed; eviction removes the entry with the value.
    rendering_hashes: HashMap<FileId, u64>,
    /// File ids whose rendering input currently carries a live `RenderedCooked` value. Cleared when the bounded
    /// cache evicts; a snapshot copies it as a plain small set (at most 32 ids).
    rendering_live: HashSet<FileId>,
    /// Macro environments published by the controller, keyed like the old cache by (path spelling, written-text
    /// hash). One input per key; the value is immutable and replaced only when the hash/path key changes.
    macro_environments: HashMap<(PathBuf, u64), MacroEnvironmentInput>,
    /// The ProjectIndex summaries published into Salsa, keyed by normalized path. This is the first slice of the
    /// ProjectIndex dissolution: definitions/name/visibility queries can read FileSummaryInput instead of walking
    /// the mutable summary map.
    file_summaries: Arc<HashMap<String, FileSummaryInput>>,
    /// Cooked readings keyed by (normalized path, program). `None` is the file cooked on its own; `reading`
    /// preserves the existing NameIndex posting id. Values are shared Arcs, so publishing never clones declarations.
    cooked_readings: Arc<HashMap<(String, Option<u64>), CookedReadingInput>>,
    unit_closures: Arc<HashMap<String, UnitClosureInput>>,
    unit_closures_table: Option<UnitClosuresInput>,
    root_macros: Option<RootMacrosInput>,
    default_macros: Option<DefaultMacrosInput>,
    workspace_files: Option<WorkspaceFilesInput>,
    workspace_file_map: Option<WorkspaceFileMapInput>,
    workspace_identity: Option<WorkspaceIdentityInput>,
    /// The writer-side identity tables. Mutations touch these owned maps O(1) and mark the published Salsa input
    /// dirty; the next snapshot (or explicit read) publishes one Arc copy. Deep-copying the Arc tables on every
    /// registration was O(N²) for N files.
    workspace_identity_work: WorkspaceIdentityWork,
    workspace_identity_dirty: bool,
    formatter: Option<FormatterInput>,
    code_lens_config: Option<CodeLensConfigInput>,
    workspace_cooked_map: Option<WorkspaceCookedMapInput>,
    cooked_states: Arc<HashMap<String, CookedReadingsEntry>>,
    declaration_shapes: Arc<HashMap<String, DeclarationShapeInput>>,
    cooked_shapes: Arc<HashMap<(String, u32), CookedShapeInput>>,
    module_interface_overrides: Option<ModuleInterfaceOverridesInput>,
    workspace_status: WorkspaceStatus,
    /// **The live rendering inputs in use order.** A Salsa input cannot be dropped, so the value it carries has
    /// to be cleared when the view exceeds this small bound; otherwise every file ever viewed would keep its
    /// `RenderedCooked` alive for the life of the session. The Session's cook cache still owns the canonical
    /// rendering; this only bounds the Salsa input layer.
    rendering_order: VecDeque<FileId>,
    /// Last text Arc handed to each input, for O(1) no-change detection. The VFS also stores the same `Arc<str>`,
    /// so an unchanged file is recognized by pointer equality without rescanning its bytes.
    texts: HashMap<FileId, Arc<str>>,
    /// Original project spellings for normalized path keys (Session::project_path_spellings).
    project_paths: Arc<HashMap<String, PathBuf>>,
    /// The project configuration report the live session was built with.
    project_config: Arc<crate::ConfigReport>,
    /// Per-file language config and toolchain predefined macros, published for snapshot semantic classification.
    language_by_path: Arc<HashMap<String, cpp_parser::features::LanguageConfig>>,
    project_language: cpp_parser::ProjectLanguage,
    predefined_macros: Arc<HashMap<String, String>>,
    /// Per-header context choices, keyed by normalized header path.
    header_context_overrides: Arc<HashMap<String, PathBuf>>,
}

impl std::fmt::Debug for CppDatabaseHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CppDatabaseHost")
    }
}

impl Default for CppDatabaseHost {
    fn default() -> Self {
        let db = RootDatabase::default();
        let root_macros = Some(RootMacrosInput::new(&db, Arc::new(HashMap::new())));
        // **The empty table is unknown, not a complete empty world.** `Marked::default()` is the "everything is
        // known and nothing is defined" answer; a brand-new host has heard no compilation, so it must be the
        // conservative `incomplete()` state — the same state `ProjectIndex::new` starts from. Read methods no
        // longer republish their own table, so the host's initial value has to agree with the index's.
        let default_macros = Some(DefaultMacrosInput::new(
            &db,
            Arc::new(include::graph::Marked::default().incomplete()),
        ));
        let module_interface_overrides = Some(ModuleInterfaceOverridesInput::new(
            &db,
            Arc::new(HashMap::new()),
        ));
        let unit_closures_table = Some(UnitClosuresInput::new(&db, Arc::new(HashMap::new())));
        Self {
            db,
            sources: Arc::new(HashMap::new()),
            renderings: Arc::new(HashMap::new()),
            rendering_hashes: HashMap::new(),
            rendering_live: HashSet::new(),
            macro_environments: HashMap::new(),
            file_summaries: Arc::new(HashMap::new()),
            cooked_readings: Arc::new(HashMap::new()),
            unit_closures: Arc::new(HashMap::new()),
            unit_closures_table,
            root_macros,
            default_macros,
            workspace_files: None,
            workspace_file_map: None,
            workspace_identity: None,
            workspace_identity_work: WorkspaceIdentityWork::default(),
            workspace_identity_dirty: false,
            formatter: None,
            code_lens_config: None,
            workspace_cooked_map: None,
            cooked_states: Arc::new(HashMap::new()),
            declaration_shapes: Arc::new(HashMap::new()),
            cooked_shapes: Arc::new(HashMap::new()),
            module_interface_overrides,
            workspace_status: WorkspaceStatus::default(),
            rendering_order: VecDeque::new(),
            texts: HashMap::new(),
            project_paths: Arc::new(HashMap::new()),
            project_config: Arc::new(crate::ConfigReport::none()),
            language_by_path: Arc::new(HashMap::new()),
            project_language: cpp_parser::ProjectLanguage::Cpp,
            predefined_macros: Arc::new(HashMap::new()),
            header_context_overrides: Arc::new(HashMap::new()),
        }
    }
}

impl CppDatabaseHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// The read-only view a request uses. The returned database clone prevents a concurrent input write until it
    /// is dropped — keep it request-scoped.
    pub fn snapshot(&mut self) -> CppSnapshot {
        self.flush_workspace_identity();
        CppSnapshot {
            db: self.db.clone(),
            sources: Arc::clone(&self.sources),
            renderings: Arc::clone(&self.renderings),
            rendering_live: self.rendering_live.clone(),
            summaries: Arc::clone(&self.file_summaries),
            cooked: Arc::clone(&self.cooked_readings),
            unit_closures: Arc::clone(&self.unit_closures),
            unit_closures_table: self.unit_closures_table,
            root_macros: self.root_macros,
            default_macros: self.default_macros,
            workspace_files: self.workspace_files,
            workspace_file_map: self.workspace_file_map,
            workspace_identity: self.workspace_identity,
            formatter: self.formatter,
            code_lens_config: self.code_lens_config,
            module_interface_overrides: self.module_interface_overrides,
            workspace_status: self.workspace_status.clone(),
            workspace_cooked_map: self.workspace_cooked_map,
            cooked_states: Arc::clone(&self.cooked_states),
            declaration_shapes: Arc::clone(&self.declaration_shapes),
            cooked_shapes: Arc::clone(&self.cooked_shapes),
            project_paths: Arc::clone(&self.project_paths),
            project_config: Arc::clone(&self.project_config),
            language_by_path: Arc::clone(&self.language_by_path),
            project_language: self.project_language,
            predefined_macros: Arc::clone(&self.predefined_macros),
            header_context_overrides: Arc::clone(&self.header_context_overrides),
            snapshot_files_cache: std::sync::OnceLock::new(),
        }
    }

    /// The input handle for a loaded file, if the update path has mirrored it.
    pub fn source(&self, id: FileId) -> Option<SourceFileInput> {
        self.sources.get(&id).copied()
    }

    /// The rendering input when the published value is exactly this rendering Arc. A read path uses this instead
    /// of installing a value itself: a rendering first built inside a read query is not a Salsa input until the
    /// next controller update publishes it.
    pub fn published_rendering(
        &self,
        id: FileId,
        rendered: &Arc<RenderedCooked>,
    ) -> Option<RenderingInput> {
        let input = self.renderings.get(&id).copied()?;
        Arc::ptr_eq(&input.rendered(&self.db).0, rendered).then_some(input)
    }

    pub fn note_rendering_hash(&mut self, id: FileId, text_hash: u64) {
        self.rendering_hashes.insert(id, text_hash);
    }

    pub fn put_macro_environment(
        &mut self,
        path: &Path,
        text_hash: u64,
        environment: Arc<MacroEnvironment>,
    ) -> MacroEnvironmentInput {
        let key = (path.to_path_buf(), text_hash);
        if let Some(input) = self.macro_environments.get(&key).copied() {
            if !Arc::ptr_eq(&input.environment(&self.db).0, &environment) {
                input
                    .set_environment(&mut self.db)
                    .to(SharedMacroEnvironment(environment));
            }
            input
        } else {
            let input = MacroEnvironmentInput::new(
                &self.db,
                text_hash,
                SharedMacroEnvironment(environment),
            );
            self.macro_environments.insert(key, input);
            input
        }
    }

    pub fn put_file_summary(
        &mut self,
        path: String,
        file: FileId,
        summary: Arc<FileSummary>,
    ) -> FileSummaryInput {
        if let Some(input) = self.file_summaries.get(&path).copied() {
            if !Arc::ptr_eq(&input.summary(&self.db).0, &summary) {
                input
                    .set_summary(&mut self.db)
                    .to(SharedFileSummary(summary));
            }
            if input.file(&self.db) != file {
                input.set_file(&mut self.db).to(file);
            }
            input
        } else {
            let input = FileSummaryInput::new(&self.db, file, SharedFileSummary(summary));
            Arc::make_mut(&mut self.file_summaries).insert(path, input);
            input
        }
    }

    pub fn forget_file_summary(&mut self, path: &str) {
        Arc::make_mut(&mut self.file_summaries).remove(path);
    }

    pub fn publish_workspace_files(&mut self, ordered: &[(u32, String)]) {
        let entries: Vec<(u32, String, FileSummaryInput)> = ordered
            .iter()
            .filter_map(|(sequence, path)| {
                self.file_summaries
                    .get(path)
                    .copied()
                    .map(|input| (*sequence, path.clone(), input))
            })
            .collect();
        let files: Arc<Vec<FileSummaryInput>> =
            Arc::new(entries.iter().map(|(_, _, input)| *input).collect());
        let sequences: Arc<Vec<u32>> = Arc::new(entries.iter().map(|(seq, _, _)| *seq).collect());
        let paths: Arc<Vec<String>> =
            Arc::new(entries.into_iter().map(|(_, path, _)| path).collect());
        if let Some(input) = self.workspace_files {
            // **Content, not pointer identity.** `files`/`sequences`/`paths` are built fresh on every call, so
            // `Arc::ptr_eq` was always false and every summary update reset all three inputs to a new revision —
            // invalidating every workspace-wide query (`workspace_visibility_walk`, postings, symbol spellings…)
            // even when the file list had not changed. Salsa's input setter always records the current revision, so
            // an unchanged table must not reach it at all.
            if input.files(&self.db).as_ref().as_slice() != files.as_slice() {
                input.set_files(&mut self.db).to(files);
            }
            if input.sequences(&self.db).as_ref().as_slice() != sequences.as_slice() {
                input.set_sequences(&mut self.db).to(sequences);
            }
            if input.paths(&self.db).as_ref().as_slice() != paths.as_slice() {
                input.set_paths(&mut self.db).to(paths);
            }
        } else {
            self.workspace_files =
                Some(WorkspaceFilesInput::new(&self.db, files, sequences, paths));
        }
        let map = Arc::clone(&self.file_summaries);
        if let Some(input) = self.workspace_file_map {
            if input.files(&self.db).as_ref() != map.as_ref() {
                input.set_files(&mut self.db).to(map);
            }
        } else {
            self.workspace_file_map = Some(WorkspaceFileMapInput::new(&self.db, map));
        }
        self.refresh_workspace_cooked_map();
    }

    pub fn put_declaration_shape(&mut self, path: String, shape: u64) {
        let map = Arc::make_mut(&mut self.declaration_shapes);
        if let Some(input) = map.get(&path).copied() {
            if input.shape(&self.db) != shape {
                input.set_shape(&mut self.db).to(shape);
            }
        } else {
            map.insert(path, DeclarationShapeInput::new(&self.db, shape));
        }
    }

    pub fn put_cooked_shape(&mut self, path: String, reading: u32, shape: u64) {
        let map = Arc::make_mut(&mut self.cooked_shapes);
        let key = (path, reading);
        if let Some(input) = map.get(&key).copied() {
            if input.shape(&self.db) != shape {
                input.set_shape(&mut self.db).to(shape);
            }
        } else {
            map.insert(key, CookedShapeInput::new(&self.db, shape));
        }
    }

    pub fn module_interface_overrides_input(&mut self) -> ModuleInterfaceOverridesInput {
        if let Some(input) = self.module_interface_overrides {
            input
        } else {
            let input = ModuleInterfaceOverridesInput::new(&self.db, Arc::new(HashMap::new()));
            self.module_interface_overrides = Some(input);
            input
        }
    }

    pub fn record_module_interface_override(&mut self, name: String, path: String) {
        let input = self.module_interface_overrides_input();
        let mut map = input.overrides(&self.db).as_ref().clone();
        map.insert(name, path);
        let map = Arc::new(map);
        if input.overrides(&self.db).as_ref() != map.as_ref() {
            input.set_overrides(&mut self.db).to(map);
        }
    }

    pub fn forget_module_interface_overrides_for(&mut self, path: &str) {
        let Some(input) = self.module_interface_overrides else {
            return;
        };
        let mut map = input.overrides(&self.db).as_ref().clone();
        let before = map.len();
        map.retain(|_, declaring| declaring != path);
        if map.len() != before {
            input.set_overrides(&mut self.db).to(Arc::new(map));
        }
    }

    /// Publish the writer-side identity tables when they changed. One Arc copy per snapshot that sees a change
    /// (not one per registered file).
    fn flush_workspace_identity(&mut self) {
        if !self.workspace_identity_dirty {
            return;
        }
        let shared = SharedWorkspaceIdentity(Arc::new(self.workspace_identity_work.to_identity()));
        match self.workspace_identity {
            Some(input) => {
                input.set_identity(&mut self.db).to(shared);
            }
            None => {
                self.workspace_identity = Some(WorkspaceIdentityInput::new(&self.db, shared));
            }
        }
        self.workspace_identity_dirty = false;
    }

    pub fn publish_formatter(&mut self, formatter: &str) {
        if let Some(input) = self.formatter {
            if input.formatter(&self.db) == formatter {
                return;
            }
            input.set_formatter(&mut self.db).to(formatter.to_string());
        } else {
            let input = FormatterInput::new(&self.db, formatter.to_string());
            self.formatter = Some(input);
        }
    }

    pub fn publish_workspace_status(&mut self, root: &Path, pending: usize, unreal: bool) {
        self.workspace_status = WorkspaceStatus {
            root: root.to_path_buf(),
            pending,
            unreal,
        };
    }

    pub fn publish_code_lens_config(&mut self, enabled: Option<bool>) {
        if let Some(input) = self.code_lens_config {
            if input.enabled(&self.db) == enabled {
                return;
            }
            input.set_enabled(&mut self.db).to(enabled);
        } else {
            self.code_lens_config = Some(CodeLensConfigInput::new(&self.db, enabled));
        }
    }

    /// The writer's insertion-ordered `(sequence, path)` list for `publish_workspace_files`, without publishing
    /// the identity input (used by the summary insertion path so one file's registration does not flush an O(N)
    /// identity snapshot).
    pub fn workspace_order(&self) -> Vec<(u32, String)> {
        self.workspace_identity_work
            .order
            .iter()
            .map(|(sequence, path)| (*sequence, path.clone()))
            .collect()
    }

    /// The FileId the writer has registered for a normalized path, from the working table (no snapshot).
    pub fn workspace_file_id(&self, path: &str) -> Option<FileId> {
        self.workspace_identity_work.by_path.get(path).copied()
    }

    pub fn register_workspace_file_id(&mut self, path: &str, id: FileId) -> bool {
        // **The answer without copying the maps.** Registration runs for every file a session loads (and again when
        // an edit re-registers its id); the working tables are plain maps now, so an accepted pair is O(1) and the
        // published Salsa input is only rebuilt at the next snapshot (`flush_workspace_identity`).
        if index::project::fallback_sequence(id).is_some() {
            return false;
        }
        if let Some(&known) = self.workspace_identity_work.by_path.get(path) {
            return known == id;
        }
        if let Some(known) = self.workspace_identity_work.by_id.get(&id) {
            return known == path;
        }
        self.workspace_identity_work
            .by_path
            .insert(path.to_string(), id);
        self.workspace_identity_work
            .by_id
            .insert(id, path.to_string());
        self.workspace_identity_dirty = true;
        true
    }

    /// Mirror the Session's original project path spellings into snapshot readers.
    pub fn publish_project_paths(&mut self, paths: Arc<HashMap<String, PathBuf>>) {
        self.project_paths = paths;
    }

    /// Mirror the Session's project configuration report into snapshot readers.
    pub fn publish_project_config(&mut self, config: Arc<crate::ConfigReport>) {
        self.project_config = config;
    }
    /// Publish the per-file language configs and the toolchain's predefined macro table for snapshot semantic
    /// classification (the two inputs `Session::classified_names` used to read from the Session).
    pub fn publish_semantic_inputs(
        &mut self,
        languages: Arc<HashMap<String, cpp_parser::features::LanguageConfig>>,
        project_language: cpp_parser::ProjectLanguage,
        predefined_macros: Arc<HashMap<String, String>>,
    ) {
        self.language_by_path = languages;
        self.project_language = project_language;
        self.predefined_macros = predefined_macros;
    }

    /// Mirror the Session's chosen header contexts into snapshot readers.
    pub fn publish_header_context_overrides(&mut self, overrides: Arc<HashMap<String, PathBuf>>) {
        self.header_context_overrides = overrides;
    }

    /// **Forget the VFS ids of the workspace being replaced, keeping its path order.** A reload builds a fresh
    /// session whose VFS starts its ids again from zero; the host's previous id -> path pairs would otherwise
    /// reject every new registration as a conflict, leaving snapshot readers with fallback ids that name no
    /// published source. Sequences and order survive because they identify paths, not a particular VFS generation.
    pub fn reset_workspace_file_ids(&mut self) {
        if !self.workspace_identity_work.by_path.is_empty()
            || !self.workspace_identity_work.by_id.is_empty()
        {
            self.workspace_identity_work.by_path.clear();
            self.workspace_identity_work.by_id.clear();
            self.workspace_identity_dirty = true;
        }
    }

    pub fn assign_workspace_sequence(&mut self, path: &str) -> u32 {
        if let Some(&sequence) = self.workspace_identity_work.sequence.get(path) {
            return sequence;
        }
        let sequence = self.workspace_identity_work.next_sequence;
        self.workspace_identity_work.next_sequence += 1;
        self.workspace_identity_work
            .sequence
            .insert(path.to_string(), sequence);
        self.workspace_identity_work
            .order
            .insert(sequence, path.to_string());
        self.workspace_identity_dirty = true;
        sequence
    }

    pub fn put_cooked_reading(
        &mut self,
        path: String,
        file: FileId,
        program: Option<u64>,
        reading: u32,
        cooked: Arc<CookedFile>,
    ) -> CookedReadingInput {
        let key = (path, program);
        let input = if let Some(input) = self.cooked_readings.get(&key).copied() {
            if !Arc::ptr_eq(&input.cooked(&self.db).0, &cooked) {
                input.set_cooked(&mut self.db).to(SharedCookedFile(cooked));
            }
            if input.reading(&self.db) != reading {
                input.set_reading(&mut self.db).to(reading);
            }
            if input.file(&self.db) != file {
                input.set_file(&mut self.db).to(file);
            }
            input
        } else {
            let input =
                CookedReadingInput::new(&self.db, file, program, reading, SharedCookedFile(cooked));
            Arc::make_mut(&mut self.cooked_readings).insert(key, input);
            input
        };
        self.refresh_workspace_cooked_map();
        input
    }

    pub fn forget_cooked_readings(&mut self, path: &str) {
        Arc::make_mut(&mut self.cooked_readings).retain(|(held, _), _| held != path);
        if let Some(entry) = Arc::make_mut(&mut self.cooked_states).get_mut(path) {
            entry.active = false;
        }
        self.refresh_workspace_cooked_map();
    }

    pub fn put_cooked_readings_state(
        &mut self,
        path: String,
        state: Arc<index::project::Readings>,
    ) -> CookedReadingsInput {
        let map = Arc::make_mut(&mut self.cooked_states);
        if let Some(entry) = map.get_mut(&path) {
            if !Arc::ptr_eq(&entry.input.state(&self.db).0, &state) {
                entry
                    .input
                    .set_state(&mut self.db)
                    .to(SharedCookedReadings(state));
            }
            entry.active = true;
            return entry.input;
        }
        let input = CookedReadingsInput::new(&self.db, SharedCookedReadings(state));
        map.insert(
            path,
            CookedReadingsEntry {
                input,
                active: true,
            },
        );
        input
    }

    fn refresh_workspace_cooked_map(&mut self) {
        let mut by_path: HashMap<String, Vec<CookedReadingInput>> = HashMap::new();
        for ((path, _), input) in self.cooked_readings.iter() {
            by_path.entry(path.clone()).or_default().push(*input);
        }
        for readings in by_path.values_mut() {
            readings.sort_by_key(|input| input.reading(&self.db));
        }
        let map = Arc::new(by_path);
        if let Some(input) = self.workspace_cooked_map {
            if input.by_path(&self.db).as_ref() != map.as_ref() {
                input.set_by_path(&mut self.db).to(map);
            }
        } else {
            self.workspace_cooked_map = Some(WorkspaceCookedMapInput::new(&self.db, map));
        }
    }

    pub fn put_unit_closure(
        &mut self,
        module: String,
        files: Arc<Vec<String>>,
    ) -> UnitClosureInput {
        let input = if let Some(input) = self.unit_closures.get(&module).copied() {
            if input.files(&self.db).as_ref() != files.as_ref() {
                input.set_files(&mut self.db).to(files);
            }
            input
        } else {
            let input = UnitClosureInput::new(&self.db, files);
            Arc::make_mut(&mut self.unit_closures).insert(module, input);
            input
        };
        let closures = Arc::clone(&self.unit_closures);
        if let Some(table) = self.unit_closures_table {
            if table.closures(&self.db).as_ref() != closures.as_ref() {
                table.set_closures(&mut self.db).to(closures);
            }
        } else {
            self.unit_closures_table = Some(UnitClosuresInput::new(&self.db, closures));
        }
        input
    }

    pub fn unit_closures_table_input_or_empty(&mut self) -> UnitClosuresInput {
        if let Some(table) = self.unit_closures_table {
            table
        } else {
            let table = UnitClosuresInput::new(&self.db, Arc::new(HashMap::new()));
            self.unit_closures_table = Some(table);
            table
        }
    }

    pub fn put_root_macros(
        &mut self,
        macros: Arc<HashMap<String, include::graph::Marked>>,
    ) -> RootMacrosInput {
        if let Some(input) = self.root_macros {
            if !Arc::ptr_eq(input.macros(&self.db), &macros) {
                input.set_macros(&mut self.db).to(macros);
            }
            input
        } else {
            let input = RootMacrosInput::new(&self.db, macros);
            self.root_macros = Some(input);
            input
        }
    }

    pub fn root_macros_input_or_empty(&mut self) -> RootMacrosInput {
        if let Some(input) = self.root_macros {
            input
        } else {
            let input = RootMacrosInput::new(&self.db, Arc::new(HashMap::new()));
            self.root_macros = Some(input);
            input
        }
    }

    pub fn put_default_macros(&mut self, macros: &include::graph::Marked) {
        let macros = Arc::new(macros.clone());
        if let Some(input) = self.default_macros {
            if input.macros(&self.db).as_ref() != macros.as_ref() {
                input.set_macros(&mut self.db).to(macros);
            }
        } else {
            self.default_macros = Some(DefaultMacrosInput::new(&self.db, macros));
        }
    }

    pub fn default_macros_input(&mut self) -> DefaultMacrosInput {
        if let Some(input) = self.default_macros {
            input
        } else {
            let input =
                DefaultMacrosInput::new(&self.db, Arc::new(include::graph::Marked::default()));
            self.default_macros = Some(input);
            input
        }
    }

    pub fn known_macro_environment(
        &self,
        path: &Path,
        text_hash: u64,
    ) -> Option<Arc<MacroEnvironment>> {
        let input = self
            .macro_environments
            .get(&(path.to_path_buf(), text_hash))
            .copied()?;
        Some(Arc::clone(&input.environment(&self.db).0))
    }

    pub fn macro_environment_input(
        &self,
        path: &Path,
        text_hash: u64,
    ) -> Option<MacroEnvironmentInput> {
        self.macro_environments
            .get(&(path.to_path_buf(), text_hash))
            .copied()
    }

    pub fn published_rendering_hash(&self, id: FileId) -> Option<u64> {
        self.rendering_hashes.get(&id).copied()
    }

    /// **The rendering currently published for this written-text hash**, if any. This is the Salsa-backed lookup
    /// the Session uses before its legacy cook-cache fallback; a stale hash never returns the previous rendering.
    pub fn known_rendering(&self, id: FileId, text_hash: u64) -> Option<Arc<RenderedCooked>> {
        if self.rendering_hashes.get(&id).copied() != Some(text_hash) {
            return None;
        }
        let input = self.renderings.get(&id).copied()?;
        Some(Arc::clone(&input.rendered(&self.db).0))
    }

    /// **Install the current rendering for one file and return its parse input.** The input is overwritten in place
    /// when a newer rendering is installed, so Salsa invalidates that file's parse without accumulating one input
    /// per edit. `rendered` is shared by the cook cache and this input; its Arc identity is the rendering identity.
    /// Beyond 32 live files, the oldest unused input has its rendering value cleared to keep memory bounded.
    pub fn put_rendering(
        &mut self,
        id: FileId,
        rendered: Arc<RenderedCooked>,
        config: Arc<CompilerConfig>,
    ) -> Option<RenderingInput> {
        let file = *self.sources.get(&id)?;
        if let Some(input) = self.renderings.get(&id).copied() {
            self.rendering_live.insert(id);
            let same_rendered = Arc::ptr_eq(&input.rendered(&self.db).0, &rendered);
            // **Identity, not deep equality.** `CompilerConfig` owns a compilation database and every flag; the
            // per-file config is an Arc memoized by Session, so pointer equality answers in one word. Comparing
            // the contents on every view would make the memo hit pay for the configuration it already shares.
            let same_config = Arc::ptr_eq(input.config(&self.db), &config);
            if !same_rendered {
                input
                    .set_rendered(&mut self.db)
                    .to(SharedRendering(rendered));
            }
            if !same_config {
                input.set_config(&mut self.db).to(config);
            }
            self.remember_rendering_order(id);
            self.clear_renderings_over_budget(id);
            Some(input)
        } else {
            let input = add_rendering_input(&self.db, file, rendered, config);
            Arc::make_mut(&mut self.renderings).insert(id, input);
            self.rendering_live.insert(id);
            self.rendering_order.push_back(id);
            self.clear_renderings_over_budget(id);
            Some(input)
        }
    }

    fn remember_rendering_order(&mut self, id: FileId) {
        self.rendering_order.retain(|held| *held != id);
        self.rendering_order.push_back(id);
    }

    /// Keep the Salsa rendering inputs bounded; an evicted input keeps its small handle but carries an empty
    /// rendering, so `Session::view` still finds its rendering in the cook cache and reinstalls it on demand.
    fn clear_renderings_over_budget(&mut self, current: FileId) {
        // Match the 32 open documents pinned by `Session::open_renderings`: fewer would evict an open file's
        // rendering whenever more than that many documents were viewed in sequence.
        const MAX_RENDERED_INPUTS: usize = 32;
        while self.rendering_order.len() > MAX_RENDERED_INPUTS {
            let Some(victim) = self.rendering_order.pop_front() else {
                break;
            };
            if victim == current {
                self.rendering_order.push_back(victim);
                continue;
            }
            if let Some(input) = self.renderings.get(&victim).copied() {
                input
                    .set_rendered(&mut self.db)
                    .to(SharedRendering(Arc::new(RenderedCooked::default())));
            }
            self.rendering_hashes.remove(&victim);
            self.rendering_live.remove(&victim);
        }
    }

    /// Insert or update one source file. Passing the VFS's own `Arc<str>` makes the common unchanged case a
    /// pointer check; only a changed field calls a Salsa setter.
    pub fn put_source(
        &mut self,
        id: FileId,
        path: &Path,
        text: Arc<str>,
        open: bool,
    ) -> SourceFileInput {
        if let Some(input) = self.sources.get(&id).copied() {
            let same_path = input.path(&self.db).as_path() == path;
            let same_open = input.open(&self.db) == open;
            let same_text = self.texts.get(&id).is_some_and(|previous| {
                Arc::ptr_eq(previous, &text) || previous.as_ref() == text.as_ref()
            });
            if !same_path {
                input.set_path(&mut self.db).to(path.to_path_buf());
            }
            if !same_open {
                input.set_open(&mut self.db).to(open);
            }
            if !same_text {
                input.set_text(&mut self.db).to(Arc::clone(&text));
            }
            if same_text {
                // Content did not change but the caller may hold a fresh equivalent Arc; keep the pointer that
                // matches what the VFS will pass next time.
                self.texts.insert(id, text);
            } else {
                self.texts.insert(id, Arc::clone(&text));
            }
            input
        } else {
            let input = add_source_file(&self.db, id, path, Arc::clone(&text), open);
            Arc::make_mut(&mut self.sources).insert(id, input);
            self.texts.insert(id, text);
            input
        }
    }
}

/// **One written file as an input**: the text the reader sees, its stable identity, and whether it is a buffer.
///
/// Updating `text` through the Salsa setter replaces this file's input and invalidates only queries that read it.
/// Paths/FileIds are metadata here; they are not lookup keys of a shared VFS.
#[salsa::input]
pub struct SourceFileInput {
    /// The runtime identity that every index fact and request names. Kept on the input so a consumer that has
    /// only a file input can recover the id without a path lookup.
    #[returns(copy)]
    pub id: FileId,
    #[returns(ref)]
    pub path: PathBuf,
    #[returns(ref)]
    pub text: Arc<str>,
    #[returns(copy)]
    pub open: bool,
}

/// Add a file input. The caller keeps the returned handle as the handle for that file (typically beside its VFS
/// entry); an update is `file.set_text(&mut db).to(new_text)`.
pub fn add_source_file(
    db: &dyn CppDb,
    id: FileId,
    path: impl Into<PathBuf>,
    text: Arc<str>,
    open: bool,
) -> SourceFileInput {
    SourceFileInput::new(db, id, path.into(), text, open)
}

/// **A rendering shared between the cook cache and Salsa.** Identity is the `Arc`, not the bytes: the cook
/// already invalidates/replaces a rendering by identity, and comparing megabytes of rendered text just to decide
/// whether a memo is current would erase the point of caching.
#[derive(Clone)]
pub struct SharedRendering(pub Arc<RenderedCooked>);

impl PartialEq for SharedRendering {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedRendering {}

impl std::ops::Deref for SharedRendering {
    type Target = RenderedCooked;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A macro environment shared by the cook cache and a Salsa input, identified by Arc pointer just like a
/// rendering (the environment is immutable once built).
#[derive(Clone)]
pub struct SharedMacroEnvironment(pub Arc<MacroEnvironment>);

impl PartialEq for SharedMacroEnvironment {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedMacroEnvironment {}

impl std::ops::Deref for SharedMacroEnvironment {
    type Target = MacroEnvironment;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[salsa::input]
pub struct MacroEnvironmentInput {
    #[returns(copy)]
    pub text_hash: u64,
    #[returns(ref)]
    pub environment: SharedMacroEnvironment,
}

#[salsa::tracked(returns(clone))]
pub fn macro_environment(db: &dyn CppDb, input: MacroEnvironmentInput) -> Arc<MacroEnvironment> {
    Arc::clone(&input.environment(db).0)
}

/// A `FileSummary` shared between the indexer/controller and a Salsa input. A summary is immutable once built;
/// identity equality is the Arc pointer and a changed summary is published as a new Arc.
#[derive(Clone)]
pub struct SharedFileSummary(pub Arc<FileSummary>);

impl PartialEq for SharedFileSummary {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedFileSummary {}

impl std::ops::Deref for SharedFileSummary {
    type Target = FileSummary;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// **The first ProjectIndex aggregate moved to the Salsa side**: a summary is an immutable input keyed by FileId.
/// Definition/name/visibility queries read summaries through this input instead of owning the summary map inside
/// `ProjectIndex`.
#[salsa::input]
pub struct FileSummaryInput {
    #[returns(copy)]
    pub file: FileId,
    #[returns(ref)]
    pub summary: SharedFileSummary,
}

#[salsa::tracked(returns(clone))]
pub fn file_summary(db: &dyn CppDb, input: FileSummaryInput) -> Arc<FileSummary> {
    Arc::clone(&input.summary(db).0)
}

/// The macro names this file **defines** (not uses), derived from its Salsa summary input. This is the first
/// per-file name query: macro-definer lookups no longer need a globally mutable posting table.
#[salsa::tracked(returns(clone))]
pub fn macro_definition_names(db: &dyn CppDb, input: FileSummaryInput) -> Arc<HashSet<String>> {
    let summary = input.summary(db);
    Arc::new(
        summary
            .macros
            .iter()
            .filter(|fact| fact.kind.is_definition())
            .map(|fact| fact.name.to_string())
            .collect(),
    )
}

/// Per-file declaration postings derived from one Salsa reading. Names are bare names; `by_scope` is keyed by the
/// scope spelling. Values are indices into that reading's `declarations`, so no fact is duplicated in the index.
#[derive(Default, PartialEq, Eq)]
pub struct FileNamePostings {
    pub by_name: HashMap<String, Vec<u32>>,
    pub by_scope: HashMap<String, Vec<u32>>,
}

fn name_postings_of(facts: &[DeclFact]) -> Arc<FileNamePostings> {
    let mut postings = FileNamePostings::default();
    for (index, fact) in facts.iter().enumerate() {
        let index = index as u32;
        if !fact.local {
            postings
                .by_name
                .entry(fact.name.to_string())
                .or_default()
                .push(index);
        }
        if let Some(scope) = &fact.scope {
            postings
                .by_scope
                .entry(scope.to_string())
                .or_default()
                .push(index);
        }
    }
    Arc::new(postings)
}

#[salsa::tracked(returns(clone))]
pub fn summary_name_postings(db: &dyn CppDb, input: FileSummaryInput) -> Arc<FileNamePostings> {
    name_postings_of(&input.summary(db).declarations)
}

#[salsa::tracked(returns(clone))]
pub fn cooked_name_postings(db: &dyn CppDb, input: CookedReadingInput) -> Arc<FileNamePostings> {
    name_postings_of(&input.cooked(db).declarations)
}

/// Interned bare declaration name — the query key for name-level lookups.
#[salsa::interned(unsafe(no_lifetime), revisions = usize::MAX, debug)]
pub struct NameKey {
    #[returns(ref)]
    pub name: String,
}

#[salsa::interned(unsafe(no_lifetime), revisions = usize::MAX, debug)]
pub struct PathKey {
    #[returns(ref)]
    pub text: String,
}

#[salsa::interned(unsafe(no_lifetime), revisions = usize::MAX, debug)]
pub struct ScopeKey {
    #[returns(ref)]
    pub text: String,
}

#[salsa::tracked(returns(clone))]
pub fn summary_postings_named(
    db: &dyn CppDb,
    input: FileSummaryInput,
    name: NameKey,
) -> Arc<Vec<u32>> {
    Arc::new(
        summary_name_postings(db, input)
            .by_name
            .get(name.name(db).as_str())
            .cloned()
            .unwrap_or_default(),
    )
}

#[salsa::tracked(returns(clone))]
pub fn cooked_postings_named(
    db: &dyn CppDb,
    input: CookedReadingInput,
    name: NameKey,
) -> Arc<Vec<u32>> {
    Arc::new(
        cooked_name_postings(db, input)
            .by_name
            .get(name.name(db).as_str())
            .cloned()
            .unwrap_or_default(),
    )
}

#[derive(Clone)]
pub struct SharedCookedFile(pub Arc<CookedFile>);

impl PartialEq for SharedCookedFile {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedCookedFile {}

impl std::ops::Deref for SharedCookedFile {
    type Target = CookedFile;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// One cooked reading in Salsa: a file read in a program (`Some(program)`) or on its own (`None`). `reading`
/// is the old posting id (`1` own, `2..` a program position), kept until NameIndex is deleted.
#[salsa::input]
pub struct CookedReadingInput {
    #[returns(copy)]
    pub file: FileId,
    #[returns(copy)]
    pub program: Option<u64>,
    #[returns(copy)]
    pub reading: u32,
    #[returns(ref)]
    pub cooked: SharedCookedFile,
}

#[salsa::tracked(returns(clone))]
pub fn cooked_reading(db: &dyn CppDb, input: CookedReadingInput) -> Arc<CookedFile> {
    Arc::clone(&input.cooked(db).0)
}

#[salsa::input]
pub struct UnitClosureInput {
    #[returns(ref)]
    pub files: Arc<Vec<String>>,
}

#[salsa::tracked(returns(clone))]
pub fn unit_closure(db: &dyn CppDb, input: UnitClosureInput) -> Arc<Vec<String>> {
    Arc::clone(input.files(db))
}

#[salsa::input]
pub struct UnitClosuresInput {
    #[returns(ref)]
    pub closures: Arc<HashMap<String, UnitClosureInput>>,
}

#[salsa::input]
pub struct RootMacrosInput {
    #[returns(ref)]
    pub macros: Arc<HashMap<String, include::graph::Marked>>,
}

#[salsa::tracked(returns(clone))]
pub fn root_macros(
    db: &dyn CppDb,
    input: RootMacrosInput,
) -> Arc<HashMap<String, include::graph::Marked>> {
    Arc::clone(input.macros(db))
}

#[salsa::input]
pub struct DefaultMacrosInput {
    #[returns(ref)]
    pub macros: Arc<include::graph::Marked>,
}

#[salsa::tracked(returns(clone))]
pub fn default_macros(db: &dyn CppDb, input: DefaultMacrosInput) -> Arc<include::graph::Marked> {
    Arc::clone(input.macros(db))
}

#[salsa::input]
pub struct WorkspaceFilesInput {
    #[returns(ref)]
    pub files: Arc<Vec<FileSummaryInput>>,
    #[returns(ref)]
    pub sequences: Arc<Vec<u32>>,
    #[returns(ref)]
    pub paths: Arc<Vec<String>>,
}

/// Pure workspace-wide macro-definer lookup over the published file table and per-file macro-name queries.
#[salsa::tracked(returns(clone))]
pub fn workspace_files_defining_macro(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    name: NameKey,
) -> Arc<Vec<PathBuf>> {
    let wanted = name.name(db);
    Arc::new(
        workspace
            .files(db)
            .iter()
            .filter(|input| macro_definition_names(db, **input).contains(wanted.as_str()))
            .map(|input| file_summary(db, *input).path.clone())
            .collect(),
    )
}

#[salsa::input]
pub struct WorkspaceFileMapInput {
    #[returns(ref)]
    pub files: Arc<HashMap<String, FileSummaryInput>>,
}

#[salsa::input]
pub struct FormatterInput {
    #[returns(ref)]
    pub formatter: String,
}

#[salsa::input]
pub struct CodeLensConfigInput {
    #[returns(copy)]
    pub enabled: Option<bool>,
}

/// Stable workspace identity tables shared with snapshot readers: path ↔ insertion sequence and path ↔ VFS FileId.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct WorkspaceIdentity {
    pub(crate) order: Arc<BTreeMap<u32, String>>,
    pub(crate) sequence: Arc<HashMap<String, u32>>,
    pub(crate) next_sequence: u32,
    pub(crate) by_path: Arc<HashMap<String, FileId>>,
    pub(crate) by_id: Arc<HashMap<FileId, String>>,
}

impl WorkspaceIdentity {
    pub(crate) fn register_file_id(&mut self, path: &str, id: FileId) -> bool {
        if index::project::fallback_sequence(id).is_some() {
            return false;
        }
        if let Some(&known) = self.by_path.get(path) {
            return known == id;
        }
        if let Some(known) = self.by_id.get(&id) {
            return known == path;
        }
        Arc::make_mut(&mut self.by_path).insert(path.to_string(), id);
        Arc::make_mut(&mut self.by_id).insert(id, path.to_string());
        true
    }

    pub(crate) fn assign_sequence(&mut self, path: &str) -> u32 {
        let sequence = match self.sequence.get(path) {
            Some(&known) => known,
            None => {
                let sequence = self.next_sequence;
                self.next_sequence += 1;
                Arc::make_mut(&mut self.sequence).insert(path.to_string(), sequence);
                sequence
            }
        };
        Arc::make_mut(&mut self.order).insert(sequence, path.to_string());
        sequence
    }
}

/// The writer's mutable identity tables, published to the Salsa input only by `CppDatabaseHost::snapshot`.
#[derive(Debug, Default)]
struct WorkspaceIdentityWork {
    order: BTreeMap<u32, String>,
    sequence: HashMap<String, u32>,
    next_sequence: u32,
    by_path: HashMap<String, FileId>,
    by_id: HashMap<FileId, String>,
}

impl WorkspaceIdentityWork {
    fn to_identity(&self) -> WorkspaceIdentity {
        WorkspaceIdentity {
            order: Arc::new(self.order.clone()),
            sequence: Arc::new(self.sequence.clone()),
            next_sequence: self.next_sequence,
            by_path: Arc::new(self.by_path.clone()),
            by_id: Arc::new(self.by_id.clone()),
        }
    }
}

#[derive(Clone)]
pub struct SharedWorkspaceIdentity(pub(crate) Arc<WorkspaceIdentity>);

impl PartialEq for SharedWorkspaceIdentity {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedWorkspaceIdentity {}

#[salsa::input]
pub struct WorkspaceIdentityInput {
    #[returns(ref)]
    pub identity: SharedWorkspaceIdentity,
}

#[salsa::tracked(returns(clone))]
pub fn workspace_identity(db: &dyn CppDb, input: WorkspaceIdentityInput) -> Arc<WorkspaceIdentity> {
    Arc::clone(&input.identity(db).0)
}

/// Pure transitive include closure over the published workspace summary-input table. This is the condition-free
/// reachability subset of visibility; module edges and guards stay in the remaining controller-side walk.
#[salsa::tracked(returns(clone))]
pub fn include_closure(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
    root: PathKey,
) -> Arc<HashSet<String>> {
    let files = workspace.files(db);
    let mut seen = HashSet::new();
    let mut pending = vec![root.text(db).clone()];
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let Some(input) = files.get(&path).copied() else {
            continue;
        };
        let summary = file_summary(db, input);
        for include in &summary.includes {
            if let Some(target) = &include.resolved {
                let next = file::paths::normalize_path(target, cfg!(windows));
                if !seen.contains(&next) {
                    pending.push(next);
                }
            }
        }
    }
    Arc::new(seen)
}

/// Pure reverse-include map over the workspace summary inputs: normalized target path -> sorted direct includers.
#[salsa::tracked(returns(clone))]
pub fn workspace_included_by(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
) -> Arc<HashMap<String, BTreeSet<String>>> {
    let mut included_by: HashMap<String, BTreeSet<String>> = HashMap::new();
    for (includer, input) in workspace.files(db).iter() {
        for include in &file_summary(db, *input).includes {
            if let Some(target) = &include.resolved {
                let target = file::paths::normalize_path(target, cfg!(windows));
                included_by
                    .entry(target)
                    .or_default()
                    .insert(includer.clone());
            }
        }
    }
    Arc::new(included_by)
}

const REVERSE_INCLUDE_DEPTH: usize = 128;

/// Pure transitive reverse-include query: every file that directly or indirectly includes `root`, in the same
/// breadth-first order the controller used. The root itself is not in the answer.
#[salsa::tracked(returns(clone))]
pub fn workspace_dependents_of(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
    root: PathKey,
) -> Arc<Vec<PathBuf>> {
    let included_by = workspace_included_by(db, workspace);
    let start = root.text(db).clone();
    let mut seen: HashSet<String> = HashSet::from([start.clone()]);
    let mut pending: VecDeque<(String, usize)> = VecDeque::from([(start, 0)]);
    let mut dependents = Vec::new();
    while let Some((current, depth)) = pending.pop_front() {
        if depth >= REVERSE_INCLUDE_DEPTH {
            continue;
        }
        let Some(includers) = included_by.get(&current) else {
            continue;
        };
        for includer in includers {
            if !seen.insert(includer.clone()) {
                continue;
            }
            dependents.push(PathBuf::from(includer));
            pending.push_back((includer.clone(), depth + 1));
        }
    }
    Arc::new(dependents)
}

#[salsa::input]
pub struct WorkspaceCookedMapInput {
    #[returns(ref)]
    pub by_path: Arc<HashMap<String, Vec<CookedReadingInput>>>,
}

#[derive(Clone)]
pub struct SharedCookedReadings(pub(crate) Arc<index::project::Readings>);

impl PartialEq for SharedCookedReadings {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for SharedCookedReadings {}

#[salsa::input]
pub struct CookedReadingsInput {
    #[returns(ref)]
    pub state: SharedCookedReadings,
}

#[salsa::tracked(returns(clone))]
pub fn cooked_readings_state(
    db: &dyn CppDb,
    input: CookedReadingsInput,
) -> Arc<index::project::Readings> {
    Arc::clone(&input.state(db).0)
}

#[derive(Clone)]
struct CookedReadingsEntry {
    input: CookedReadingsInput,
    active: bool,
}

/// Pure workspace-wide fact lookup over the ordered summary inputs and current cooked-reading inputs. The returned
/// facts are owned and ordered as summary + cooked reading ids per file, then file insertion order.
#[salsa::tracked(returns(clone))]
pub fn workspace_every_fact_named(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    cooked: WorkspaceCookedMapInput,
    name: NameKey,
) -> Arc<Vec<(PathBuf, DeclFact)>> {
    let mut found = Vec::new();
    for (input, path) in workspace.files(db).iter().zip(workspace.paths(db).iter()) {
        let summary = file_summary(db, *input);
        for index in summary_postings_named(db, *input, name).iter() {
            if let Some(fact) = summary.declarations.get(*index as usize) {
                found.push((summary.path.clone(), fact.clone()));
            }
        }
        if let Some(readings) = cooked.by_path(db).get(path.as_str()) {
            for reading_input in readings {
                let reading = cooked_reading(db, *reading_input);
                for index in cooked_postings_named(db, *reading_input, name).iter() {
                    if let Some(fact) = reading.declarations.get(*index as usize) {
                        found.push((summary.path.clone(), fact.clone()));
                    }
                }
            }
        }
    }
    Arc::new(found)
}

#[salsa::tracked(returns(copy))]
pub fn workspace_name_postings(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    cooked: WorkspaceCookedMapInput,
    name: NameKey,
) -> usize {
    let mut total = 0;
    for (input, path) in workspace.files(db).iter().zip(workspace.paths(db).iter()) {
        total += summary_postings_named(db, *input, name).len();
        if let Some(readings) = cooked.by_path(db).get(path.as_str()) {
            for reading in readings {
                total += cooked_postings_named(db, *reading, name).len();
            }
        }
    }
    total
}

#[salsa::tracked(returns(copy))]
pub fn workspace_scope_postings(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    cooked: WorkspaceCookedMapInput,
    scope: ScopeKey,
) -> usize {
    let wanted = scope.text(db);
    let mut total = 0;
    for (input, path) in workspace.files(db).iter().zip(workspace.paths(db).iter()) {
        total += summary_name_postings(db, *input)
            .by_scope
            .get(wanted.as_str())
            .map_or(0, Vec::len);
        if let Some(readings) = cooked.by_path(db).get(path.as_str()) {
            for reading in readings {
                total += cooked_name_postings(db, *reading)
                    .by_scope
                    .get(wanted.as_str())
                    .map_or(0, Vec::len);
            }
        }
    }
    total
}

#[salsa::tracked(returns(copy))]
pub fn workspace_distinct_names(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    cooked: WorkspaceCookedMapInput,
) -> usize {
    let mut names = HashSet::new();
    for (input, path) in workspace.files(db).iter().zip(workspace.paths(db).iter()) {
        names.extend(summary_name_postings(db, *input).by_name.keys().cloned());
        if let Some(readings) = cooked.by_path(db).get(path.as_str()) {
            for reading in readings {
                names.extend(cooked_name_postings(db, *reading).by_name.keys().cloned());
            }
        }
    }
    names.len()
}

#[salsa::tracked(returns(clone))]
pub fn workspace_postings_for_name(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    cooked: WorkspaceCookedMapInput,
    name: NameKey,
) -> Arc<Vec<index::names::Posting>> {
    let mut postings = Vec::new();
    for ((sequence, input), path) in workspace
        .sequences(db)
        .iter()
        .zip(workspace.files(db).iter())
        .zip(workspace.paths(db).iter())
    {
        for index in summary_postings_named(db, *input, name).iter() {
            postings.push(index::names::Posting::from_parts(*sequence, 0, *index));
        }
        if let Some(readings) = cooked.by_path(db).get(path.as_str()) {
            for reading_input in readings {
                let reading = reading_input.reading(db);
                for index in cooked_postings_named(db, *reading_input, name).iter() {
                    postings.push(index::names::Posting::from_parts(
                        *sequence, reading, *index,
                    ));
                }
            }
        }
    }
    postings.sort_unstable();
    postings.dedup();
    Arc::new(postings)
}

#[salsa::tracked(returns(clone))]
pub fn workspace_postings_for_scope(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    cooked: WorkspaceCookedMapInput,
    scope: ScopeKey,
) -> Arc<Vec<index::names::Posting>> {
    let wanted = scope.text(db);
    let mut postings = Vec::new();
    for ((sequence, input), path) in workspace
        .sequences(db)
        .iter()
        .zip(workspace.files(db).iter())
        .zip(workspace.paths(db).iter())
    {
        if let Some(indices) = summary_name_postings(db, *input)
            .by_scope
            .get(wanted.as_str())
        {
            for index in indices {
                postings.push(index::names::Posting::from_parts(*sequence, 0, *index));
            }
        }
        if let Some(readings) = cooked.by_path(db).get(path.as_str()) {
            for reading_input in readings {
                let reading = reading_input.reading(db);
                if let Some(indices) = cooked_name_postings(db, *reading_input)
                    .by_scope
                    .get(wanted.as_str())
                {
                    for index in indices {
                        postings.push(index::names::Posting::from_parts(
                            *sequence, reading, *index,
                        ));
                    }
                }
            }
        }
    }
    postings.sort_unstable();
    postings.dedup();
    Arc::new(postings)
}

/// Pure workspace-wide lowercase spelling buckets, built from the same summary+cooked posting inputs.
#[salsa::tracked(returns(clone))]
pub fn workspace_symbol_spellings(
    db: &dyn CppDb,
    workspace: WorkspaceFilesInput,
    cooked: WorkspaceCookedMapInput,
) -> Arc<BTreeMap<Box<str>, Vec<Box<str>>>> {
    let mut spellings: BTreeMap<Box<str>, Vec<Box<str>>> = BTreeMap::new();
    let mut add = |name: &str| {
        let key = index::names::lowercase(name).into_boxed_str();
        let spelling: Box<str> = name.into();
        let bucket = spellings.entry(key).or_default();
        if !bucket.contains(&spelling) {
            bucket.push(spelling);
        }
    };
    for (input, path) in workspace.files(db).iter().zip(workspace.paths(db).iter()) {
        for name in summary_name_postings(db, *input).by_name.keys() {
            add(name);
        }
        if let Some(readings) = cooked.by_path(db).get(path.as_str()) {
            for reading in readings {
                for name in cooked_name_postings(db, *reading).by_name.keys() {
                    add(name);
                }
            }
        }
    }
    for bucket in spellings.values_mut() {
        bucket.sort();
    }
    Arc::new(spellings)
}

/// Pure per-summary digest of everything a visibility/macro walk reads from that summary (include targets and
/// guards, conditional branches, macro facts, module metadata). Replaces the mutable `ProjectIndex.walk_inputs` map.
#[salsa::tracked(returns(copy))]
pub fn summary_walk_inputs(db: &dyn CppDb, input: FileSummaryInput) -> u64 {
    index::project::macro_walk::the_walk_inputs_of(&file_summary(db, input))
}

#[salsa::input]
pub struct DeclarationShapeInput {
    #[returns(copy)]
    pub shape: u64,
}

#[salsa::tracked(returns(copy))]
pub fn declaration_shape_of(db: &dyn CppDb, input: DeclarationShapeInput) -> u64 {
    input.shape(db)
}

#[salsa::input]
pub struct CookedShapeInput {
    #[returns(copy)]
    pub shape: u64,
}

#[salsa::tracked(returns(copy))]
pub fn cooked_shape_of(db: &dyn CppDb, input: CookedShapeInput) -> u64 {
    input.shape(db)
}

#[salsa::input]
pub struct ModuleInterfaceOverridesInput {
    #[returns(ref)]
    pub overrides: Arc<HashMap<String, String>>,
}

/// Pure module-name -> interface-unit map: manual session records combined with interface summaries from the
/// published workspace table. Summary interfaces win over an older manual name record (matching insert_at's old
/// overwrite order), and inserting a summary drops manual records that pointed at that path.
#[salsa::tracked(returns(clone))]
pub fn workspace_module_interfaces(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
    overrides: ModuleInterfaceOverridesInput,
) -> Arc<HashMap<String, String>> {
    let mut interfaces = overrides.overrides(db).as_ref().clone();
    for (path, input) in workspace.files(db).iter() {
        let summary = file_summary(db, *input);
        if summary.modules.is_interface
            && let Some(module) = &summary.modules.module
        {
            let full = match &summary.modules.partition {
                Some(partition) => format!("{module}:{partition}"),
                None => module.to_string(),
            };
            interfaces.insert(full, path.clone());
        }
    }
    Arc::new(interfaces)
}

#[salsa::tracked(returns(clone))]
pub fn workspace_private_fragment_only_files(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
    overrides: ModuleInterfaceOverridesInput,
    module: PathKey,
) -> Option<Arc<HashSet<String>>> {
    let interfaces = workspace_module_interfaces(db, workspace, overrides);
    let interface = interfaces.get(module.text(db))?;
    let files = workspace.files(db);
    let summary = file_summary(db, *files.get(interface)?);
    let start = summary.modules.private_fragment_start? as usize;
    let mut public_roots = Vec::new();
    let mut private_roots = Vec::new();
    for include in &summary.includes {
        let Some(target) = &include.resolved else {
            continue;
        };
        if include.range.start_offset >= start {
            private_roots.push(target.clone());
        } else {
            public_roots.push(target.clone());
        }
    }
    let closure_from = |roots: &[PathBuf]| -> HashSet<String> {
        let mut seen = HashSet::new();
        for root in roots {
            let key = PathKey::new(db, file::paths::normalize_path(root, cfg!(windows)));
            seen.extend(include_closure(db, workspace, key).iter().cloned());
        }
        seen
    };
    let public = closure_from(&public_roots);
    let private = closure_from(&private_roots);
    Some(Arc::new(
        private
            .into_iter()
            .filter(|file| !public.contains(file))
            .collect(),
    ))
}

/// Pure "certainly in the translation unit" set: the root and every file reached from it through unconditional
/// includes (guarded includes excluded). Mirrors `ProjectIndex::certainly_in_the_translation_unit`.
#[salsa::tracked(returns(clone))]
pub fn workspace_certain_in_translation_unit(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
    root: PathKey,
) -> Arc<HashSet<String>> {
    let files = workspace.files(db);
    let start = root.text(db).clone();
    let mut certain = HashSet::from([start.clone()]);
    let mut pending = vec![start];
    while let Some(current) = pending.pop() {
        let Some(input) = files.get(&current).copied() else {
            continue;
        };
        for include in &file_summary(db, input).includes {
            if include.guard != FactGuard::Unconditional {
                continue;
            }
            let Some(resolved) = &include.resolved else {
                continue;
            };
            let next = file::paths::normalize_path(resolved, cfg!(windows));
            if certain.insert(next.clone()) {
                pending.push(next);
            }
        }
    }
    Arc::new(certain)
}

/// First pure macro-evaluator query: every macro name in force in `root`, computed by running the same
/// source-parameterized `macro_candidates_with` state machine over Salsa summary/module inputs instead of a
/// controller-built summary closure. No host input write or fingerprint validation happens in this query.
#[salsa::tracked(returns(clone))]
pub fn workspace_macro_names_in_force(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
    root_macros: RootMacrosInput,
    default_macros: DefaultMacrosInput,
    overrides: ModuleInterfaceOverridesInput,
    root: PathKey,
) -> Arc<HashSet<String>> {
    let text = root.text(db).clone();
    let certain = workspace_certain_in_translation_unit(db, workspace, root);
    let interfaces = workspace_module_interfaces(db, workspace, overrides);
    let files = workspace.files(db);
    let lookup = |path: &str| {
        files
            .get(path)
            .copied()
            .map(|input| file_summary(db, input))
    };
    let sources = index::project::macro_walk::MacroWalkSources {
        summary: &lookup,
        module_interfaces: interfaces.as_ref(),
    };
    let mut state = root_macros
        .macros(db)
        .get(&text)
        .cloned()
        .unwrap_or_else(|| default_macros.macros(db).as_ref().clone());
    let mut names = HashSet::new();
    let mut visited = HashSet::new();
    index::project::ProjectIndex::macro_candidates_with(
        &sources,
        Path::new(&text),
        &mut Vec::new(),
        false,
        &mut visited,
        &certain,
        &mut index::project::macro_walk::Collecting::Names(&mut names),
        &mut state,
        None,
    );
    Arc::new(names)
}

/// Pure macro state at one offset: same source-parameterized evaluator state machine with `Collecting::Nothing`
/// and `upto = Some(offset)`, returning the final `Marked` table. Replaces the host `macro_states` cache write path.
#[salsa::tracked(returns(clone))]
pub fn workspace_macro_state_at(
    db: &dyn CppDb,
    workspace: WorkspaceFileMapInput,
    root_macros: RootMacrosInput,
    default_macros: DefaultMacrosInput,
    overrides: ModuleInterfaceOverridesInput,
    root: PathKey,
    offset: usize,
) -> Arc<include::graph::Marked> {
    let text = root.text(db).clone();
    let certain = workspace_certain_in_translation_unit(db, workspace, root);
    let interfaces = workspace_module_interfaces(db, workspace, overrides);
    let files = workspace.files(db);
    let lookup = |path: &str| {
        files
            .get(path)
            .copied()
            .map(|input| file_summary(db, input))
    };
    let sources = index::project::macro_walk::MacroWalkSources {
        summary: &lookup,
        module_interfaces: interfaces.as_ref(),
    };
    let mut state = root_macros
        .macros(db)
        .get(&text)
        .cloned()
        .unwrap_or_else(|| default_macros.macros(db).as_ref().clone());
    let mut visited = HashSet::new();
    index::project::ProjectIndex::macro_candidates_with(
        &sources,
        Path::new(&text),
        &mut Vec::new(),
        false,
        &mut visited,
        &certain,
        &mut index::project::macro_walk::Collecting::Nothing,
        &mut state,
        Some(offset),
    );
    Arc::new(state)
}

/// Pure per-name macro environment: runs the same `macro_candidates_with` evaluator with `Collecting::Name`.
/// Equivalent to the old controller macro-walk cache, with no host input write and no single-flight stamping.
#[salsa::tracked(returns(clone))]
pub fn workspace_macro_environment(
    db: &dyn CppDb,
    workspace_files: WorkspaceFilesInput,
    workspace: WorkspaceFileMapInput,
    root_macros: RootMacrosInput,
    default_macros: DefaultMacrosInput,
    overrides: ModuleInterfaceOverridesInput,
    root: PathKey,
    name: NameKey,
) -> Arc<index::project::MacroEnvironment> {
    let text = root.text(db).clone();
    let wanted = name.name(db);
    let root_table = root_macros.macros(db).get(&text);
    let default_table = default_macros.macros(db);
    if workspace_files_defining_macro(db, workspace_files, name).is_empty()
        && !default_table.names_the_compilation(wanted)
        && !root_table.is_some_and(|macros| macros.names_the_compilation(wanted))
    {
        return Arc::new(index::project::MacroEnvironment {
            name: wanted.clone(),
            candidates: Vec::new(),
        });
    }
    let certain = workspace_certain_in_translation_unit(db, workspace, root);
    let interfaces = workspace_module_interfaces(db, workspace, overrides);
    let files = workspace.files(db);
    let lookup = |path: &str| {
        files
            .get(path)
            .copied()
            .map(|input| file_summary(db, input))
    };
    let sources = index::project::macro_walk::MacroWalkSources {
        summary: &lookup,
        module_interfaces: interfaces.as_ref(),
    };
    let mut state = root_table
        .cloned()
        .unwrap_or_else(|| default_table.as_ref().clone());
    let mut candidates = Vec::new();
    let mut visited = HashSet::new();
    index::project::ProjectIndex::macro_candidates_with(
        &sources,
        Path::new(&text),
        &mut Vec::new(),
        false,
        &mut visited,
        &certain,
        &mut index::project::macro_walk::Collecting::Name(wanted, &mut candidates),
        &mut state,
        None,
    );
    Arc::new(index::project::MacroEnvironment {
        name: wanted.clone(),
        candidates,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibilityWalkResult {
    pub(crate) seen: Arc<index::project::macro_walk::Seen>,
    pub(crate) files: Arc<Vec<(u32, IncludeVisibility)>>,
}

/// Pure visibility walk: runs the same `macro_candidates_with` evaluator with `Collecting::Visibility`, then the
/// module frontier (unit closures + private-fragment filtering) and finally sequence-sorted files. Replaces the
/// controller-side `visibility_walks` input cache, its single-flight claim/stamp and fingerprint validation for
/// this answer.
#[salsa::tracked(returns(clone))]
pub fn workspace_visibility_walk(
    db: &dyn CppDb,
    workspace_files: WorkspaceFilesInput,
    workspace: WorkspaceFileMapInput,
    unit_closures: UnitClosuresInput,
    root_macros: RootMacrosInput,
    default_macros: DefaultMacrosInput,
    overrides: ModuleInterfaceOverridesInput,
    root: PathKey,
) -> Arc<VisibilityWalkResult> {
    let text = root.text(db).clone();
    let certain = workspace_certain_in_translation_unit(db, workspace, root);
    let interfaces = workspace_module_interfaces(db, workspace, overrides);
    let files = workspace.files(db);
    let lookup = |path: &str| {
        files
            .get(path)
            .copied()
            .map(|input| file_summary(db, input))
    };
    let macro_sources = index::project::macro_walk::MacroWalkSources {
        summary: &lookup,
        module_interfaces: interfaces.as_ref(),
    };
    let unit_closure = |module: &str| {
        unit_closures
            .closures(db)
            .get(module)
            .copied()
            .map(|input| unit_closure(db, input))
    };
    let private_fragment = |module: &str| {
        let key = PathKey::new(db, module.to_string());
        workspace_private_fragment_only_files(db, workspace, overrides, key)
            .map(|files| files.as_ref().clone())
    };
    let visibility_sources = index::project::macro_walk::VisibilitySources {
        macro_sources: &macro_sources,
        unit_closure: &unit_closure,
        private_fragment_only: &private_fragment,
    };
    let root_table = root_macros.macros(db).get(&text);
    let default_table = default_macros.macros(db);
    let mut state = root_table
        .cloned()
        .unwrap_or_else(|| default_table.as_ref().clone());
    let mut seen = index::project::macro_walk::Seen::new(&text);
    index::project::ProjectIndex::macro_candidates_with(
        &macro_sources,
        Path::new(&text),
        &mut Vec::new(),
        false,
        &mut HashSet::new(),
        &certain,
        &mut index::project::macro_walk::Collecting::Visibility(&mut seen),
        &mut state,
        None,
    );
    let mut module_seen = HashSet::new();
    index::project::ProjectIndex::add_the_closures_behind_the_imports_with(
        &visibility_sources,
        Path::new(&text),
        &mut seen,
        false,
    );
    while let Some(reached) = seen.module_work.pop() {
        if !module_seen.insert(reached.clone()) {
            continue;
        }
        index::project::ProjectIndex::add_the_closures_behind_the_imports_with(
            &visibility_sources,
            Path::new(&reached),
            &mut seen,
            true,
        );
        let mut module_state = root_macros
            .macros(db)
            .get(&reached)
            .cloned()
            .unwrap_or_else(|| default_table.as_ref().clone());
        index::project::ProjectIndex::walk_the_module_edges_with(
            &macro_sources,
            Path::new(&reached),
            &mut seen,
            &mut module_state,
            &mut module_seen,
        );
    }
    let sequences: HashMap<&str, u32> = workspace_files
        .paths(db)
        .iter()
        .map(String::as_str)
        .zip(workspace_files.sequences(db).iter().copied())
        .collect();
    let mut files_out: Vec<(u32, IncludeVisibility)> = seen
        .visibility
        .iter()
        .filter_map(|(path, visibility)| Some((*sequences.get(path.as_str())?, *visibility)))
        .collect();
    files_out.sort_unstable_by_key(|(sequence, _)| *sequence);
    files_out.dedup_by_key(|(sequence, _)| *sequence);
    Arc::new(VisibilityWalkResult {
        seen: Arc::new(seen),
        files: Arc::new(files_out),
    })
}

/// **The input of one parse**: the file text entry, the rendering made from it, and the per-file compiler
/// configuration. It is an input rather than a query argument because Salsa only interns `Eq` query arguments,
/// and a rendering deliberately has identity equality (see [`SharedRendering`]).
#[salsa::input]
pub struct RenderingInput {
    #[returns(copy)]
    pub file: SourceFileInput,
    #[returns(ref)]
    pub rendered: SharedRendering,
    #[returns(ref)]
    pub config: Arc<CompilerConfig>,
}

/// Add one rendering input. The caller keeps its handle beside the rendering cache (there is one input per
/// rendering revision, not one per request).
pub fn add_rendering_input(
    db: &dyn CppDb,
    file: SourceFileInput,
    rendered: Arc<RenderedCooked>,
    config: Arc<CompilerConfig>,
) -> RenderingInput {
    RenderingInput::new(db, file, SharedRendering(rendered), config)
}

/// **The line index of the input text.** A derived value: rebuilt when the text changes, reused otherwise.
///
/// `no_eq` is deliberate: `LineIndex` is an index, not a comparable document; there is no cheaper equality than
/// the text revision Salsa already tracks.
#[salsa::tracked(returns(ref))]
pub fn line_index(db: &dyn CppDb, file: SourceFileInput) -> Arc<LineIndex> {
    Arc::new(LineIndex::parse(file.text(db).as_ref()))
}

/// **The written token stream of one file** — lexed once per text revision and shared by every request.
///
/// The result is an owned `TokensOf` whose big fields are `Arc`s; returning it by reference keeps request code from
/// copying the text, the line index, or the token array.
#[salsa::tracked(returns(ref))]
pub fn tokens_of(db: &dyn CppDb, file: SourceFileInput) -> TokensOf {
    let text = file.text(db);
    let (tokens, _) = lex(text.as_ref(), &LexerConfig::default());
    TokensOf {
        path: file.path(db).clone(),
        source: Arc::clone(text),
        line_index: Arc::clone(line_index(db, file)),
        open: file.open(db),
        tokens: Arc::from(tokens),
    }
}

/// **The preprocessor directives in the written token stream.** The scanner is the same one every caller already
/// uses; moving it behind Salsa means one scan per text revision instead of one per hover/request.
#[salsa::tracked(returns(ref))]
pub fn directives(db: &dyn CppDb, file: SourceFileInput) -> Arc<[SpannedDirective]> {
    let written = tokens_of(db, file);
    Arc::from(scan_directives(
        written.source.as_ref(),
        written.tokens.as_ref(),
    ))
}

/// **The written file bundle** used by the preprocessor and appearance queries: tokens + directives.
#[salsa::tracked(returns(ref))]
pub fn written_file(db: &dyn CppDb, file: SourceFileInput) -> WrittenFile {
    WrittenFile {
        tokens: tokens_of(db, file).clone(),
        directives: Arc::clone(directives(db, file)),
    }
}

/// **The semantic `FileView` of a rendering**, parsed once per `(rendering, configuration)`. This is the first
/// expensive derived value behind Salsa rather than a per-request map.
///
/// The query reconstructs the tiny `VfsFile` descriptor from the input + line-index query; it does not touch a VFS
/// lock. All returned text/tree/index fields are shared `Arc`s, so a memo hit clones only references.
#[salsa::tracked(returns(ref), no_eq)]
pub fn parsed_rendering(db: &dyn CppDb, input: RenderingInput) -> ParsedView {
    let source = input.file(db);
    let pieces = file::view::RenderingFile {
        id: source.id(db),
        path: source.path(db).as_path(),
        text: source.text(db),
        line_index: line_index(db, source),
        open: source.open(db),
    };
    FileView::parse_rendering_from_pieces(pieces, input.rendered(db), input.config(db))
        .into_parsed()
}

/// **The summary of a rendering's text.** This is the first summary-layer value under Salsa: it is a pure
/// function of the RenderingInput (the rendered text + path), replacing the old
/// `(path, content-hash) -> Arc<FileSummary>` mutex LRU used for facts split by a directive.
#[salsa::tracked(returns(ref))]
pub fn rendering_summary(db: &dyn CppDb, input: RenderingInput) -> FileSummary {
    let source = input.file(db);
    summarize(
        source.path(db),
        &input.rendered(db).text,
        SummaryKey::new(0, 0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use salsa::Setter;

    fn database_with(text: &str) -> (RootDatabase, SourceFileInput) {
        let db = RootDatabase::default();
        let file = add_source_file(&db, FileId::new(0), "/p/a.cpp", Arc::from(text), false);
        (db, file)
    }

    #[test]
    fn the_written_layer_is_derived_from_the_input_and_changes_with_it() {
        let (mut db, file) = database_with("int a;\n");

        {
            let tokens = tokens_of(&db, file);
            assert_eq!(&*tokens.source, "int a;\n");
            assert_eq!(
                tokens
                    .tokens
                    .iter()
                    .filter(|token| !cpp_parser::is_trivia(token.kind))
                    .count(),
                3,
                "int, a, ;"
            );
            let written = written_file(&db, file);
            assert!(written.tokens.path.ends_with("a.cpp"));
            assert!(written.directives.is_empty());
            assert_eq!(line_index(&db, file).line_count(), 2);
        }

        file.set_text(&mut db).to(Arc::from("int b;\nint c;\n"));
        assert_eq!(&*tokens_of(&db, file).source, "int b;\nint c;\n");
        assert_eq!(line_index(&db, file).line_count(), 3);
    }

    #[test]
    fn a_clone_is_a_read_only_snapshot_and_must_end_before_an_input_write() {
        let (mut db, file) = database_with("int old_name;\n");
        let snapshot = db.clone();
        assert!(tokens_of(&snapshot, file).source.contains("old_name"));
        // Salsa 0.29 serializes a write against outstanding snapshots: holding `snapshot` across this setter
        // blocks the writer. That is the transaction boundary every request must keep short/cancellable.
        drop(snapshot);
        file.set_text(&mut db).to(Arc::from("int new_name;\n"));
        assert!(tokens_of(&db, file).source.contains("new_name"));
    }

    #[test]
    fn the_host_publishes_a_snapshot_with_its_source_handles() {
        let mut host = CppDatabaseHost::new();
        let id = FileId::new(7);
        host.put_source(
            id,
            Path::new("/p/seven.cpp"),
            Arc::from("int seven;"),
            false,
        );

        let first = host.snapshot();
        let file = first
            .source(id)
            .expect("the snapshot carries the input handle");
        assert_eq!(&*tokens_of(first.db(), file).source, "int seven;");
        drop(first);

        host.put_source(
            id,
            Path::new("/p/seven.cpp"),
            Arc::from("int changed;"),
            true,
        );
        let second = host.snapshot();
        let file = second.source(id).expect("the same FileId is still mapped");
        let tokens = tokens_of(second.db(), file);
        assert_eq!(&*tokens.source, "int changed;");
        assert!(tokens.open);
    }

    #[test]
    fn a_rendering_parse_is_a_shareable_salsa_value() {
        let (db, file) = database_with("int x;\n");
        let input = add_rendering_input(
            &db,
            file,
            Arc::new(RenderedCooked::default()),
            Arc::new(CompilerConfig::default()),
        );
        let parsed = parsed_rendering(&db, input);
        assert_eq!(parsed.file, FileId::new(0));
        assert_eq!(&*parsed.source, "");
        assert!(
            parsed
                .written
                .as_deref()
                .is_some_and(|text| text.contains("int x"))
        );
    }

    #[test]
    fn one_rendering_input_is_reused_for_a_file() {
        let mut host = CppDatabaseHost::new();
        let id = FileId::new(11);
        host.put_source(
            id,
            Path::new("/p/eleven.cpp"),
            Arc::from("int eleven;"),
            false,
        );
        let first = host
            .put_rendering(
                id,
                Arc::new(RenderedCooked::default()),
                Arc::new(CompilerConfig::default()),
            )
            .expect("the source exists");

        let rendered = Arc::new(RenderedCooked::default());
        let second = host
            .put_rendering(id, rendered, Arc::new(CompilerConfig::default()))
            .expect("the source exists");
        assert!(
            first == second,
            "the per-file input is overwritten in place"
        );
        let snapshot = host.snapshot();
        let parsed = parsed_rendering(snapshot.db(), second);
        assert_eq!(parsed.file, id);
        assert!(
            parsed
                .written
                .as_deref()
                .is_some_and(|text| text.contains("eleven"))
        );
    }

    #[test]
    fn rendering_summary_is_derived_from_the_rendering_input() {
        let (db, file) = database_with("int written;\n");
        let mut rendered = RenderedCooked::default();
        rendered.text = "int eleven;".to_string();
        let input = add_rendering_input(
            &db,
            file,
            Arc::new(rendered),
            Arc::new(CompilerConfig::default()),
        );
        let summary = rendering_summary(&db, input);
        assert!(
            summary
                .declarations
                .iter()
                .any(|fact| fact.name == "eleven"),
            "the Salsa summary is of the rendered text, not the written text"
        );
    }

    #[test]
    fn replacing_a_files_rendering_invalidates_both_derived_queries() {
        let mut host = CppDatabaseHost::new();
        let id = FileId::new(12);
        host.put_source(
            id,
            Path::new("/p/twelve.cpp"),
            Arc::from("int written;"),
            false,
        );
        let config = Arc::new(CompilerConfig::default());
        let first = Arc::new({
            let mut rendered = RenderedCooked::default();
            rendered.text = "int first;".to_string();
            rendered
        });
        let input = host
            .put_rendering(id, Arc::clone(&first), Arc::clone(&config))
            .expect("the source exists");
        let (first_tree, first_summary) = {
            let snapshot = host.snapshot();
            let parsed = parsed_rendering(snapshot.db(), input);
            let summary = rendering_summary(snapshot.db(), input);
            (
                Arc::clone(&parsed.tree),
                summary.declarations.iter().any(|fact| fact.name == "first"),
            )
        };
        assert!(first_summary);

        let again = host
            .put_rendering(id, Arc::clone(&first), Arc::clone(&config))
            .expect("the source exists");
        assert!(
            again == input,
            "the same rendering keeps the same input revision"
        );
        {
            let snapshot = host.snapshot();
            assert!(
                Arc::ptr_eq(&first_tree, &parsed_rendering(snapshot.db(), input).tree),
                "the same rendering is a memo hit"
            );
        }

        let second = Arc::new({
            let mut rendered = RenderedCooked::default();
            rendered.text = "int second;".to_string();
            rendered
        });
        let input = host
            .put_rendering(id, second, Arc::clone(&config))
            .expect("the source exists");
        let snapshot = host.snapshot();
        let parsed = parsed_rendering(snapshot.db(), input);
        let summary = rendering_summary(snapshot.db(), input);
        assert!(!Arc::ptr_eq(&first_tree, &parsed.tree));
        assert!(
            summary
                .declarations
                .iter()
                .any(|fact| fact.name == "second")
        );
        assert!(!summary.declarations.iter().any(|fact| fact.name == "first"));
    }

    /// **Publishing the same workspace table again does not replace the Salsa input value.** These tables are built
    /// fresh on every summary publication; comparing their `Arc` pointers used to be always-false and reset a global
    /// input revision on every edit, invalidating every workspace-wide query. Equal content must not reach the setter.
    #[test]
    fn republishing_an_unchanged_workspace_table_keeps_the_input_value() {
        let mut host = CppDatabaseHost::new();
        host.publish_workspace_files(&[]);
        let input = host
            .workspace_files
            .expect("the first publication creates the input");
        let (files, sequences, paths) = {
            let snapshot = host.snapshot();
            let db = snapshot.db();
            (
                Arc::clone(input.files(db)),
                Arc::clone(input.sequences(db)),
                Arc::clone(input.paths(db)),
            )
        };
        host.publish_workspace_files(&[]);
        let snapshot = host.snapshot();
        let db = snapshot.db();
        assert!(
            Arc::ptr_eq(&files, input.files(db))
                && Arc::ptr_eq(&sequences, input.sequences(db))
                && Arc::ptr_eq(&paths, input.paths(db)),
            "an equal table must not be published as a new revision"
        );
    }

    #[test]
    fn salsa_rendering_inputs_are_bounded() {
        let mut host = CppDatabaseHost::new();
        let config = Arc::new(CompilerConfig::default());
        for number in 0..33u32 {
            let id = FileId::new(number);
            host.put_source(
                id,
                Path::new("/p/bounded.cpp"),
                Arc::from("int written;"),
                false,
            );
            let mut rendered = RenderedCooked::default();
            rendered.text = format!("int value_{number};");
            host.put_rendering(id, Arc::new(rendered), Arc::clone(&config))
                .expect("the source exists");
        }
        let snapshot = host.snapshot();
        assert!(
            snapshot.rendering(FileId::new(0)).is_none(),
            "an evicted rendering is not a view: the snapshot must answer missing, not an empty file"
        );
        assert!(
            snapshot.view_of(FileId::new(0)).is_none(),
            "and the view entry point must agree"
        );
        let oldest = snapshot
            .renderings
            .get(&FileId::new(0))
            .copied()
            .expect("the input handle remains");
        assert!(
            parsed_rendering(snapshot.db(), oldest).source.is_empty(),
            "the oldest rendering value is cleared instead of retaining every file ever viewed"
        );
        let newest = snapshot
            .rendering(FileId::new(32))
            .expect("the newest handle exists");
        assert!(
            parsed_rendering(snapshot.db(), newest)
                .source
                .contains("value_32")
        );
        drop(snapshot);

        let mut again = RenderedCooked::default();
        again.text = "int reinstalled;".to_string();
        let reinstalled = host
            .put_rendering(FileId::new(0), Arc::new(again), Arc::clone(&config))
            .expect("the source and input handle still exist");
        let snapshot = host.snapshot();
        assert!(
            parsed_rendering(snapshot.db(), reinstalled)
                .source
                .contains("reinstalled"),
            "an evicted file gets a fresh rendering value when viewed again"
        );
    }

    #[test]
    fn published_rendering_lookup_is_validated_by_written_text_hash() {
        let mut host = CppDatabaseHost::new();
        let id = FileId::new(21);
        host.put_source(
            id,
            Path::new("/p/twenty_one.cpp"),
            Arc::from("int old;"),
            false,
        );
        let rendered = Arc::new({
            let mut rendered = RenderedCooked::default();
            rendered.text = "int published;".to_string();
            rendered
        });
        host.put_rendering(
            id,
            Arc::clone(&rendered),
            Arc::new(CompilerConfig::default()),
        )
        .expect("the source exists");
        host.note_rendering_hash(id, 42);
        assert!(Arc::ptr_eq(
            &host
                .known_rendering(id, 42)
                .expect("the matching hash hits"),
            &rendered
        ));
        assert!(
            host.known_rendering(id, 43).is_none(),
            "a changed written-text hash does not return the old rendering"
        );
    }

    #[test]
    fn salsa_cancellation_is_mapped_to_a_cancelled_snapshot_query() {
        let result: Result<(), ()> = catch_snapshot_cancellation(|| {
            std::panic::resume_unwind(Box::new(salsa::Cancelled::Local))
        });
        assert!(result.is_err());
    }
}

impl crate::index::project::TypeIndex for CppSnapshot {
    fn member_name(&self, member: &ProjectMember) -> String {
        CppSnapshot::member_name(self, member)
    }
    fn files_declaring(&self, name: &str, visible_from: &Path) -> Vec<VisibleDeclaration> {
        CppSnapshot::files_declaring(self, name, visible_from)
    }
    fn definition(&self, name: &str, visible_from: &Path) -> Known<ProjectDefinition> {
        index::project::definition_with(self, name, visible_from)
    }
    fn type_spelling_of(&self, fact: &DeclFact) -> Option<smol_str::SmolStr> {
        fact.type_of
            .computed()
            .map(|computed| smol_str::SmolStr::new(computed.to_string()))
    }
    fn definition_fact(&self, definition: &ProjectDefinition) -> Option<DeclFact> {
        self.fact(definition.fact)
    }
    fn definitions(&self, name: &str, visible_from: &Path) -> Known<ProjectDefinitions> {
        index::project::definitions_with(self, name, visible_from)
    }
    fn computed_type_of(&self, fact: &DeclFact) -> Option<ComputedType> {
        fact.type_of.as_computed()
    }
    fn member_fact(&self, member: &ProjectMember) -> Option<DeclFact> {
        self.fact(member.fact)
    }
    fn template_parameters_for(
        &self,
        class: &str,
        visible_from: &Path,
        arguments: &[String],
    ) -> Vec<String> {
        self.snapshot_the_template_for(class, visible_from, arguments)
            .map(|(parameters, _)| parameters)
            .unwrap_or_default()
    }
    fn definition_path(&self, definition: &ProjectDefinition) -> Option<PathBuf> {
        self.path_of(definition.file)
    }
    fn parameter_type(&self, parameter: &ParameterFact) -> Option<ComputedType> {
        parameter.type_of.as_computed()
    }
    fn template_parameter_defaults_for(
        &self,
        class: &str,
        visible_from: &Path,
        arguments: &[String],
    ) -> Vec<String> {
        self.snapshot_the_template_for(class, visible_from, arguments)
            .map(|(_, defaults)| defaults)
            .unwrap_or_default()
    }
    fn fact_ref_matching(&self, path: &Path, fact: &DeclFact) -> Option<FactRef> {
        CppSnapshot::fact_ref_matching(self, path, fact)
    }
    fn summary(&self, path: &Path) -> Option<Arc<FileSummary>> {
        CppSnapshot::summary(self, path)
    }
    fn member_kind(&self, member: &ProjectMember) -> Option<DeclKind> {
        Some(self.fact(member.fact)?.kind)
    }
    fn parameter_facts_of(&self, file: &Path, fact: &DeclFact) -> Arc<[ParameterFact]> {
        let key = index::project::normalize(file);
        let summary = self.summary(Path::new(&key));
        if fact.parameters.is_none() {
            let Some(summary) = summary else {
                return crate::index::params::no_parameters().clone();
            };
            return summary
                .declarations
                .iter()
                .find(|candidate| {
                    candidate.name == fact.name
                        && candidate.name_range == fact.name_range
                        && candidate.kind == fact.kind
                })
                .map_or_else(
                    || crate::index::params::no_parameters().clone(),
                    |candidate| summary.parameter_facts(candidate),
                );
        }
        if let Some(readings) = self.cooked_state(key.clone()) {
            for (_, reading) in readings.every() {
                if reading.declarations.iter().any(|candidate| {
                    candidate.name == fact.name
                        && candidate.name_range == fact.name_range
                        && candidate.kind == fact.kind
                }) && let Some(parameters) = reading.parameters.shared(fact.parameters)
                {
                    return parameters;
                }
            }
        }
        let Some(summary) = summary else {
            return crate::index::params::no_parameters().clone();
        };
        if summary
            .declarations
            .iter()
            .any(|candidate| std::ptr::eq(candidate, fact))
        {
            return summary.parameter_facts(fact);
        }
        summary
            .declarations
            .iter()
            .find(|candidate| {
                candidate.name == fact.name && candidate.name_range == fact.name_range
            })
            .map_or_else(
                || crate::index::params::no_parameters().clone(),
                |candidate| summary.parameter_facts(candidate),
            )
    }
    fn member_path(&self, member: &ProjectMember) -> Option<PathBuf> {
        self.path_of(member.fact.file)
    }
    fn member_display_fact(&self, member: &ProjectMember) -> Option<DeclFact> {
        let fact = self.fact_of_ref(member.fact)?;
        if member.substitution.is_none() {
            return Some(fact);
        }
        let mut shown = fact;
        shown.type_of = self
            .member_computed_type(member)
            .map_or(crate::DeclaredType::None, |computed| {
                crate::DeclaredType::Computed(Arc::new(computed))
            });
        let returns = self.fact_of_ref(member.fact).and_then(|fact| {
            let base = fact.returns.as_computed()?;
            Some(match &member.substitution {
                Some(substitution) => base.substituted_by_bindings(&substitution.bindings),
                None => base,
            })
        });
        shown.returns = returns.map_or(crate::DeclaredType::None, |computed| {
            crate::DeclaredType::Computed(Arc::new(computed))
        });
        if let Some(parameters) = self.member_parameter_list(member) {
            shown.detail_mut().parameter_list = Some(parameters.into());
        }
        Some(shown)
    }
    fn member_computed_type(&self, member: &ProjectMember) -> Option<ComputedType> {
        let fact = self.fact_of_ref(member.fact)?;
        let base = fact.type_of.as_computed()?;
        Some(match &member.substitution {
            Some(substitution) => base.substituted_by_bindings(&substitution.bindings),
            None => base,
        })
    }
    fn intern_a_view_fact(
        &self,
        path: &Path,
        fact: DeclFact,
        parameters: Box<[ParameterFact]>,
    ) -> FactRef {
        let _ = parameters;
        if let Some(reference) = self.fact_ref_matching(path, &fact) {
            return reference;
        }
        let file = self
            .file_id_of_path(path)
            .unwrap_or_else(|| FileId::new(u32::MAX - 1));
        index::project::FactRef {
            file,
            reading: index::project::FactRef::SYNTHETIC_READING,
            fact: index::project::DeclFactId::from_index(0),
        }
    }
    fn declarations_in_reachable(
        &self,
        scope: &str,
        visible_from: &Path,
    ) -> Vec<VisibleDeclaration> {
        index::project::visible_declarations_with(
            self,
            visible_from,
            &|fact: &DeclFact| fact.scope.as_deref() == Some(scope),
            usize::MAX,
            index::project::Narrow::Scoped(scope),
            true,
        )
    }
    fn fact(&self, reference: FactRef) -> Option<DeclFact> {
        self.fact_of_ref(reference)
    }
    fn definition_parts(&self, definition: &ProjectDefinition) -> Option<(DeclFact, PathBuf)> {
        CppSnapshot::definition_parts(self, definition).map(|(file, fact)| (fact, file))
    }
    fn member_type_spelling(&self, member: &ProjectMember) -> Option<String> {
        CppSnapshot::member_type_spelling(self, member)
    }
    fn scope_names_a_class(&self, scope: &str, visible_from: &Path) -> bool {
        index::project::scope_names_a_class_with(self, scope, visible_from)
    }
    fn returns_spelling_of(&self, fact: &DeclFact) -> Option<smol_str::SmolStr> {
        CppSnapshot::returns_spelling_of(self, fact).map(Into::into)
    }
    fn computed_returns_of(&self, fact: &DeclFact) -> Option<ComputedType> {
        fact.returns.as_computed()
    }
    fn parameter_types_of(&self, file: &Path, fact: &DeclFact) -> Vec<ComputedType> {
        self.parameter_facts_of(file, fact)
            .iter()
            .filter_map(|parameter| parameter.type_of.as_computed())
            .collect()
    }
    fn template_parameters_of(&self, class: &str, visible_from: &Path) -> Vec<String> {
        let bare = class.strip_prefix("::").unwrap_or(class);
        let last = bare.rsplit("::").next().unwrap_or(bare);
        let mut candidates = self.files_declaring(class, visible_from);
        if candidates.is_empty() {
            candidates = self.files_declaring(last, visible_from);
        }
        candidates
            .iter()
            .map(|found| found.fact.parameters())
            .find(|parameters| !parameters.is_empty())
            .map(|parameters| parameters.iter().map(ToString::to_string).collect())
            .unwrap_or_default()
    }
    fn definitions_in_scope(&self, name: &str, visible_from: &Path) -> Known<ProjectDefinitions> {
        CppSnapshot::definitions_in_scope(self, name, visible_from).unwrap_or(Known::Unknown(
            crate::UnknownReason::NotDeclaredHere(Box::from(name.to_string())),
        ))
    }
    fn every_fact_named(&self, name: &str) -> Vec<(PathBuf, DeclFact)> {
        CppSnapshot::every_fact_named(self, name).unwrap_or_default()
    }
    fn member_parameter_list(&self, member: &ProjectMember) -> Option<String> {
        let fact = self.fact_of_ref(member.fact)?;
        let written = fact.parameter_list()?.to_string();
        Some(match &member.substitution {
            Some(substitution) => substitution.applied_to_spelling(&written, &fact),
            None => written,
        })
    }
    fn member_returns_spelling(&self, member: &ProjectMember) -> Option<String> {
        CppSnapshot::member_returns_spelling(self, member)
    }
    fn member_modifiers(&self, member: &ProjectMember) -> Option<DeclModifiers> {
        Some(self.fact(member.fact)?.modifiers)
    }
    fn macro_definition(
        &self,
        name: &str,
        visible_from: &Path,
        offset: usize,
    ) -> Known<ProjectMacro> {
        CppSnapshot::macro_definition(self, name, visible_from, offset).unwrap_or(Known::Unknown(
            crate::UnknownReason::NotDeclaredHere(Box::from(name.to_string())),
        ))
    }
    fn path_of(&self, file: FileId) -> Option<PathBuf> {
        let identity = crate::db::workspace_identity(self.db(), self.workspace_identity_input()?);
        if let Some(key) = identity.by_id.get(&file) {
            return Some(match self.summary(Path::new(key)) {
                Some(summary) => summary.path.clone(),
                None => PathBuf::from(key),
            });
        }
        let key = identity
            .order
            .get(&index::project::fallback_sequence(file)?)?;
        match self.summary(Path::new(key)) {
            Some(summary) => Some(summary.path.clone()),
            None => Some(PathBuf::from(key)),
        }
    }
    fn compiler_builtin(
        &self,
        name: &str,
        argument_count: Option<usize>,
    ) -> Option<&'static index::builtins::BuiltinFunction> {
        let _ = (name, argument_count);
        None
    }
    fn kind_of(&self, name: &str, visible_from: &Path) -> Known<index::project::IndexedKind> {
        CppSnapshot::kind_of(self, name, visible_from).unwrap_or(Known::Unknown(
            crate::UnknownReason::NotDeclaredHere(Box::from(name.to_string())),
        ))
    }
}

impl CppSnapshot {
    /// **The semantic name classification over snapshot inputs.** Same implementation as the Session path
    /// (`classified_names_with`) with this snapshot as the `ClassificationContext`: type answers through its
    /// TypeIndex impl, per-file language/predefined macros/macro names from the published semantic inputs.
    pub fn classified_names(&self, view: &FileView) -> Vec<crate::semantic::Name> {
        crate::session::classified_names_with(self, view)
    }
}

impl crate::session::ClassificationContext for CppSnapshot {
    fn type_index(&self) -> &dyn crate::index::project::TypeIndex {
        self
    }
    fn classified_project_language(&self) -> cpp_parser::ProjectLanguage {
        self.project_language()
    }
    fn classified_file_language(&self, path: &Path) -> cpp_parser::features::LanguageConfig {
        self.language_config_for(path).unwrap_or_default()
    }
    fn classified_definition_by_name(&self, name: &str, path: &Path) -> Known<ProjectDefinition> {
        self.definition_by_name(name, path)
            .unwrap_or(Known::Unknown(crate::UnknownReason::NotDeclaredHere(
                Box::from(name.to_string()),
            )))
    }
    fn classified_predefined_macro(&self, name: &str, path: &Path) -> Option<String> {
        CppSnapshot::predefined_macro(self, name, path)
    }
    fn classified_written_file(&self, path: &Path) -> Option<WrittenFile> {
        self.file_id_for_path(path)
            .and_then(|id| self.written_file(id))
    }
    fn classified_macro_names_in_force(&self, path: &Path) -> HashSet<String> {
        self.macro_names_in_force(path)
            .map(|names| (*names).clone())
            .unwrap_or_default()
    }
    fn classified_definition_fact(&self, definition: &ProjectDefinition) -> Option<DeclFact> {
        self.definition_fact(definition)
    }
}

impl CppSnapshot {
    fn snapshot_the_template_for(
        &self,
        class: &str,
        visible_from: &Path,
        arguments: &[String],
    ) -> Option<(Vec<String>, Vec<String>)> {
        let bare = class.strip_prefix("::").unwrap_or(class);
        let last = bare.rsplit("::").next().unwrap_or(bare);
        let mut candidates = self.files_declaring(class, visible_from);
        if candidates.is_empty() {
            candidates = self.files_declaring(last, visible_from);
        }
        let of_the_same_arity = |found: &&VisibleDeclaration| {
            let pattern = found.fact.pattern().unwrap_or_default();
            let slots = index::project::arguments_in_a_spelling(pattern).unwrap_or_default();
            slots.len() == arguments.len()
                && index::project::lists_usable_parameter_names(found.fact.parameters())
        };
        candidates
            .iter()
            .filter(of_the_same_arity)
            .find(|found| {
                index::project::a_pattern_matches(
                    found.fact.pattern(),
                    found.fact.parameters(),
                    Some(arguments),
                )
            })
            .or_else(|| {
                candidates
                    .iter()
                    .filter(|found| {
                        index::project::lists_usable_parameter_names(found.fact.parameters())
                    })
                    .max_by_key(|found| found.fact.parameters().len())
            })
            .map(|found| {
                (
                    found
                        .fact
                        .parameters()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    found
                        .fact
                        .parameter_defaults()
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                )
            })
    }
}

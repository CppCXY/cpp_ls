//! **The module rules**: the names of a module, the units that may be imported, and where `export` may stand.
//!
//! A C++20 module is more than a renamed header. The module graph has to have one primary interface unit; a module
//! may not import itself through a cycle; an implementation unit is not importable; a partition belongs to the
//! module that declares it; and `export` has forms that are legal only in an interface unit and only before the
//! private module fragment. These are rules about the translation unit's module structure rather than about types,
//! so they run beside the type checks.
//!
//! **The scanner supplies the resolutions** for imports the index could not answer. Without that answer this file
//! cannot tell "the conventional file exists but declares another module" from "nothing in the project declares
//! this module" — the first is a mistake, the second may be a module built outside the project.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;

use cpp_parser::CppAstNode;
use cpp_parser::CppModuleDecl;
use cpp_parser::CppTokenKind;
use cpp_parser::source_range;

use crate::ImportOutcome;
use crate::ImportTarget;
use crate::ModuleInfo;
use crate::ModuleUnit;

use super::{Check, CheckContext, DiagnosticCode};

/// **`module-interface-duplicate`, `module-import-cycle`, `module-import-implementation`,
/// `module-name-mismatch`, `module-partition-mismatch`, `module-export-misplaced` and
/// `module-header-unit-not-found` / `module-header-unit-is-module`** — see the module documentation.
pub struct ModuleSemantics;

impl Check for ModuleSemantics {
    const CODES: &'static [DiagnosticCode] = &[
        DiagnosticCode::ModuleInterfaceDuplicate,
        DiagnosticCode::ModuleImportCycle,
        DiagnosticCode::ModuleImportImplementation,
        DiagnosticCode::ModuleNameMismatch,
        DiagnosticCode::ModulePartitionMismatch,
        DiagnosticCode::ModuleExportMisplaced,
        DiagnosticCode::ModuleHeaderUnitNotFound,
        DiagnosticCode::ModuleHeaderUnitIsModule,
    ];

    fn check(context: &mut CheckContext<'_>) {
        let info = ModuleInfo::from_tree(&context.view.root);
        let index = context.model.index();

        uniqueness_and_cycles(context, &info, index);
        import_resolutions(context, &info, index);
        export_placement(context, &info);
    }
}

/// **One primary interface per module, with no import cycle returning to the module.**
fn uniqueness_and_cycles(
    context: &CheckContext<'_>,
    info: &ModuleInfo,
    index: &crate::ProjectIndex,
) {
    let Some(module) = info.module_name.as_deref() else {
        return;
    };
    let Some(declaration) = context.own::<CppModuleDecl>().next() else {
        return;
    };
    let declaration_range = source_range(declaration.syntax().text_range());

    if info.unit == Some(ModuleUnit::InterfaceUnit) {
        let also: BTreeSet<String> = index
            .summaries()
            .filter(|other| {
                other.path != context.summary.path
                    && other.modules.is_interface
                    && other.modules.partition.is_none()
                    && other.modules.module.as_deref() == Some(module)
            })
            .map(|other| other.path.display().to_string())
            .collect();
        if !also.is_empty() {
            let others = also
                .iter()
                .map(|path| format!("`{path}`"))
                .collect::<Vec<_>>()
                .join(", ");
            context.add(
                DiagnosticCode::ModuleInterfaceDuplicate,
                declaration_range,
                module.to_string(),
                format!(
                    "module `{module}` has more than one primary interface unit; also declared by {others}"
                ),
            );
        }
    }

    // **The graph is made of interface units.** An implementation unit imports to do its work, and an implementation
    // cycle through one is not an interface cycle; the rule this reports is the module interface that cannot be
    // built because the module is imported into itself.
    if info.unit.is_some_and(ModuleUnit::is_interface) {
        let mut graph: HashMap<String, Vec<String>> = HashMap::new();
        for summary in index.summaries() {
            if !summary.modules.is_interface {
                continue;
            }
            let Some(owner) = summary.modules.module.as_deref() else {
                continue;
            };
            let targets = graph.entry(owner.to_string()).or_default();
            for imported in &summary.modules.imports {
                if index.the_guard_is_taken(&summary.path, imported.guard, imported.at as usize) {
                    let target = imported.target.to_string();
                    if !targets.contains(&target) {
                        targets.push(target);
                    }
                }
            }
        }

        for imported in &info.imports {
            let ImportTarget::Module(target) = &imported.target else {
                continue;
            };
            let Some(path) = path_between(&graph, target, module) else {
                continue;
            };
            let mut sequence = vec![module.to_string()];
            sequence.extend(path);
            let sequence = sequence
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(" -> ");
            context.add(
                DiagnosticCode::ModuleImportCycle,
                imported.range,
                target.to_string(),
                format!("module import cycle: {sequence}"),
            );
        }
    }
}

/// **What the scanner found for an import the index could not resolve.**
fn import_resolutions(context: &CheckContext<'_>, info: &ModuleInfo, index: &crate::ProjectIndex) {
    let mut primary_interfaces: HashSet<String> = HashSet::new();
    let mut primary_implementations: HashSet<String> = HashSet::new();
    let mut partition_interfaces: HashSet<(String, String)> = HashSet::new();
    let mut partition_implementations: HashSet<(String, String)> = HashSet::new();

    for summary in index.summaries() {
        let Some(module) = summary.modules.module.as_deref() else {
            continue;
        };
        match summary.modules.partition.as_deref() {
            None if summary.modules.is_interface => {
                primary_interfaces.insert(module.to_string());
            }
            None => {
                primary_implementations.insert(module.to_string());
            }
            Some(partition) if summary.modules.is_interface => {
                partition_interfaces.insert((module.to_string(), partition.to_string()));
            }
            Some(partition) => {
                partition_implementations.insert((module.to_string(), partition.to_string()));
            }
        }
    }

    let own_module = info.module_name.as_deref();
    for resolution in context.module_imports {
        match &resolution.outcome {
            ImportOutcome::Resolved(file) => {
                let ImportTarget::HeaderUnit { name, is_angle } = &resolution.target else {
                    continue;
                };
                let Some(path) = index.path_of(*file) else {
                    continue;
                };
                let Some(target) = index.summary(path) else {
                    continue;
                };
                let Some(module) = target.modules.module.as_deref() else {
                    continue;
                };
                let kind = match (
                    target.modules.is_interface,
                    target.modules.partition.is_some(),
                ) {
                    (true, true) => "a module partition interface unit",
                    (true, false) => "a module interface unit",
                    (false, true) => "a module partition implementation unit",
                    (false, false) => "a module implementation unit",
                };
                let spelling = if *is_angle {
                    format!("<{name}>")
                } else {
                    format!("\"{name}\"")
                };
                context.add(
                    DiagnosticCode::ModuleHeaderUnitIsModule,
                    resolution.range,
                    name.to_string(),
                    format!(
                        "`import {spelling};` names `{}`, {kind} of module `{module}`, not a header — import the module by name or `#include` the file",
                        path.display()
                    ),
                );
            }
            ImportOutcome::UnknownModule { name } => {
                // The index already knows whether an interface exists; the scanner reached the same conclusion
                // through the naming convention. If it found nothing but an implementation unit in the project
                // declares the module, that implementation is what the user is trying to import.
                if !primary_interfaces.contains(name.as_ref())
                    && primary_implementations.contains(name.as_ref())
                {
                    context.add(
                        DiagnosticCode::ModuleImportImplementation,
                        resolution.range,
                        name.to_string(),
                        format!(
                            "module `{name}` has no interface unit; an implementation unit cannot be imported"
                        ),
                    );
                }
            }
            ImportOutcome::UnknownPartition { partition, .. } => {
                if let Some(module) = own_module
                    && !partition_interfaces.contains(&(module.to_string(), partition.to_string()))
                    && partition_implementations
                        .contains(&(module.to_string(), partition.to_string()))
                {
                    context.add(
                        DiagnosticCode::ModuleImportImplementation,
                        resolution.range,
                        format!("{module}:{partition}"),
                        format!(
                            "partition `:{partition}` of module `{module}` has no interface unit; its implementation unit cannot be imported"
                        ),
                    );
                }
            }
            ImportOutcome::NotAnInterface { name, tried, unit } => {
                if unit.is_interface() {
                    // The conventional file exists and is an interface — of the wrong kind of unit (a partition
                    // interface offered for a primary import). The name is not the unit the import asks for.
                    context.add(
                        DiagnosticCode::ModuleNameMismatch,
                        resolution.range,
                        name.to_string(),
                        format!(
                            "`{}` is a {}, not the primary interface for `{name}`",
                            tried.display(),
                            unit.describe()
                        ),
                    );
                } else {
                    context.add(
                        DiagnosticCode::ModuleImportImplementation,
                        resolution.range,
                        name.to_string(),
                        format!(
                            "import of `{name}` resolved only to `{}`, a {}; an import needs an interface unit",
                            tried.display(),
                            unit.describe()
                        ),
                    );
                }
            }
            ImportOutcome::NotDeclaredHere { name, tried } => {
                context.add(
                    DiagnosticCode::ModuleNameMismatch,
                    resolution.range,
                    name.to_string(),
                    format!(
                        "`{}` was tried for module `{name}` but does not declare it",
                        tried.display()
                    ),
                );
            }
            ImportOutcome::PartitionMismatch {
                module,
                partition,
                tried,
            } => {
                context.add(
                    DiagnosticCode::ModulePartitionMismatch,
                    resolution.range,
                    format!("{module}:{partition}"),
                    format!(
                        "`{}` is a unit of `{module}` but is not partition `:{partition}`",
                        tried.display()
                    ),
                );
            }
            ImportOutcome::NoModuleToPartition => {
                if let ImportTarget::Partition(partition) = &resolution.target {
                    context.add(
                        DiagnosticCode::ModulePartitionMismatch,
                        resolution.range,
                        partition.to_string(),
                        format!("`import :{partition};` appears in a file that declares no module"),
                    );
                }
            }
            ImportOutcome::UnknownHeaderUnit { name, searched } => {
                let message = if searched.is_empty() {
                    format!(
                        "cannot build a header unit for `{name}`: no include directories are configured to search"
                    )
                } else {
                    let shown = searched
                        .iter()
                        .take(4)
                        .map(|path| format!("`{}`", path.display()))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let more = searched.len().saturating_sub(4);
                    if more > 0 {
                        format!(
                            "cannot find a header for unit `{name}` (looked in {shown}, and {more} more place(s))"
                        )
                    } else {
                        format!("cannot find a header for unit `{name}` (looked in {shown})")
                    }
                };
                context.add(
                    DiagnosticCode::ModuleHeaderUnitNotFound,
                    resolution.range,
                    name.to_string(),
                    message,
                );
            }
        }
    }
}

/// **Where an `export` token may stand.**
///
/// The token is the unit of the rule: `export` can prefix a declaration, a namespace, an import or the module
/// declaration itself, and the parser permits several of those shapes. A module implementation unit has no exported
/// declarations; a private module fragment is outside the interface; and nothing may be exported before the module
/// declaration that gives the file its module purview.
fn export_placement(context: &CheckContext<'_>, info: &ModuleInfo) {
    let module_declaration_start = context
        .own::<CppModuleDecl>()
        .next()
        .map(|declaration| source_range(declaration.syntax().text_range()).start_offset);
    let implementation_unit = info.unit.is_some_and(|unit| !unit.is_interface());
    let has_a_module = info.module_name.is_some();

    for token in context.own_tokens() {
        if token.kind != CppTokenKind::ExportKeyword {
            continue;
        }
        let at = token.range.start_offset;
        let message = if implementation_unit {
            "`export` is not allowed in a module implementation unit — only an interface unit exports declarations"
        } else if info
            .private_fragment_start
            .is_some_and(|start| at >= start as usize)
        {
            "`export` is not allowed in a private module fragment"
        } else if has_a_module && module_declaration_start.is_some_and(|start| at < start) {
            "`export` is not allowed before the module declaration"
        } else {
            continue;
        };
        context.add(
            DiagnosticCode::ModuleExportMisplaced,
            token.range,
            "export",
            message,
        );
    }
}

/// **A path from `start` to `goal` through module import edges**, if one exists.
///
/// Bounded by the files' own edges: a visited module is not entered twice, so a cycle in the graph terminates.
fn path_between(
    graph: &HashMap<String, Vec<String>>,
    start: &str,
    goal: &str,
) -> Option<Vec<String>> {
    fn walk(
        graph: &HashMap<String, Vec<String>>,
        current: &str,
        goal: &str,
        seen: &mut HashSet<String>,
    ) -> Option<Vec<String>> {
        if current == goal {
            return Some(vec![current.to_string()]);
        }
        if !seen.insert(current.to_string()) {
            return None;
        }
        for next in graph.get(current).into_iter().flatten() {
            if let Some(mut path) = walk(graph, next, goal, seen) {
                path.insert(0, current.to_string());
                return Some(path);
            }
        }
        None
    }

    walk(graph, start, goal, &mut HashSet::new())
}
